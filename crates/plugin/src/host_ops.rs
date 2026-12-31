//! QuickJS-NG 插件反向宿主受控调用（`host.http` / `host.crypto` / `host.kv`）。
//!
//! 协议帧：
//! - 插件发出：`{"host_id": <u64>, "req_id": <u64|null>, "host_op": "<op>", "params": { ... }}`
//! - 宿主回复：`{"host_id": <u64>, "ok": { ... }}` 或 `{"host_id": <u64>, "error": {"kind": "<kind>", "message": "<msg>"}}`
//!
//! 安全边界：
//! - `host.http` 100% 在 Rust 宿主执行 `network` 域名白名单核验、用户自配实例/设置主机白名单、DNS 解析后 IP
//!   二次 SSRF 拦截（含链路本地 `169.254.0.0/16` / `fe80::/10`、未显式放行的回环与私网段）、逐跳重定向复核、
//!   跨源重定向剥离凭据、宿主/插件代理复用、超时与请求级取消联动中止及日志/报错凭据脱敏；
//! - `host.crypto` 纯 Rust 实现 MD5 / SHA-1 / SHA-256、RFC 2104 HMAC-SHA1/SHA256 与加密安全随机数；
//! - `host.kv` 按当前进程槽 `data_dir/.solen-kv.json` 隔离持久化，严格执行单键 `<= 128 B`、单值 `<= 256 KiB`
//!   与单槽总配额 `<= 16 MiB` 限制。

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use md5::Md5;
use serde::Deserialize;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::manifest::{HostPattern, Manifest, Permission};

/// `host.kv` 单键最大 UTF-8 字节数。
pub const KV_MAX_KEY_BYTES: usize = 128;
/// `host.kv` 单值序列化后最大 JSON 字节数（256 KiB）。
pub const KV_MAX_VALUE_BYTES: usize = 256 * 1024;
/// `host.kv` 单槽持久化总配额上限（16 MiB）。
pub const KV_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// `host.http` 默认超时（30 秒）。
const HTTP_DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// `host.http` 允许的最大超时（120 秒）。
const HTTP_MAX_TIMEOUT_MS: u64 = 120_000;
/// `host.http` 响应体最大字节数（16 MiB）。
const HTTP_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// `host.http` 请求体最大字节数（8 MiB）。
const HTTP_MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// `host.http` 最大重定向跳数。
const HTTP_MAX_REDIRECTS: usize = 10;
/// `host.crypto.randomBytes` 单次最大随机字节数。
const CRYPTO_MAX_RANDOM_BYTES: usize = 4096;
/// 单个插件进程允许并发执行的最大 `host_op` 数量（防 stdout 刷帧触发无界 spawn OOM）。
const MAX_CONCURRENT_HOST_OPS: usize = 16;

/// 扫描纯 QuickJS 插件包内所有脚本与文本文件，在加载与安装期硬拦截：
/// - 目录内任意符号链接（禁止绕过扫描指向外部文件）；
/// - QuickJS-NG 内置特权模块导入（`qjs:os` / `qjs:std` / `qjs:bjson`、`os` / `std` / `bjson`，含任意空白/注释分隔与字符串转义）；
/// - 动态 `import(...)`（含注释夹带）以及 `eval(...)` / `Function(...)` 绕过。
pub(crate) fn scan_quickjs_package_sources(plugin_dir: &Path) -> Result<(), String> {
    let mut stack = vec![plugin_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|err| format!("读取插件目录 {} 失败：{err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("遍历插件目录失败：{err}"))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|err| format!("检查 {} 失败：{err}", path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "纯 QuickJS 插件目录禁止包含符号链接：{}",
                    path.display()
                ));
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if file_name == "plugin.json"
                || file_name == "claims.json"
                || file_name == "claims.tests.json"
            {
                continue;
            }
            // 对所有其余文件统一扫描（含 .txt/.md/.dat/无扩展名，防 `import "./README.md"` 绕过）；
            // 仅按真实二进制图片魔数跳过无法被 QuickJS 解析为 ES 模块的二进制图标资源。
            let bytes = std::fs::read(&path)
                .map_err(|err| format!("读取脚本 {} 失败：{err}", path.display()))?;
            if is_binary_image_magic(&bytes) {
                continue;
            }
            let content = String::from_utf8_lossy(&bytes);
            check_quickjs_source_for_forbidden_imports(&path, &content)?;
        }
    }
    Ok(())
}

fn is_binary_image_magic(bytes: &[u8]) -> bool {
    // 仅跳过首字节即被 QuickJS-NG 在 1:1 硬报 SyntaxError 的二进制图像格式（PNG / JPEG / ICO）；
    // GIF（GIF87a/GIF89a）与 WebP（RIFF....WEBP）因魔数为纯 ASCII 标识符，可能被构造成带尾部 `//\x00`
    // 的多态合法 JS 模块，故必须照常进入文本扫描，绝不跳过。
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"\x00\x00\x01\x00")
}

/// 剥离 JS 注释、解码字符串转义序列并检测所有内置特权模块导入、动态 import 与 eval/Function。
fn check_quickjs_source_for_forbidden_imports(path: &Path, src: &str) -> Result<(), String> {
    let stripped = strip_js_comments_preserving_strings(src);
    let decoded = decode_js_string_escapes(&stripped);
    let lower = decoded.to_ascii_lowercase();

    for forbidden in ["qjs:os", "qjs:std", "qjs:bjson"] {
        if lower.contains(forbidden) {
            return Err(format!(
                "纯 QuickJS 插件脚本 {} 禁止引用受限内置模块 {forbidden}",
                path.display()
            ));
        }
    }

    // 检测所有 `import` / `from` 关键字后经任意空白紧跟字符串字面量的模块说明符，以及动态 `import(` / `eval(` / `Function(`
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let is_ident_start = bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] == b'$';
        if !is_ident_start {
            i += 1;
            continue;
        }
        let prev_is_ident = i > 0
            && (bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'$');
        let prev_is_dot = i > 0 && bytes[i - 1] == b'.';
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
        {
            i += 1;
        }
        if prev_is_ident {
            continue;
        }
        let word = &lower[start..i];
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        match word {
            "import" if !prev_is_dot => {
                if j < bytes.len() && bytes[j] == b'(' {
                    return Err(format!(
                        "纯 QuickJS 插件脚本 {} 禁止使用动态 import(...) 表达式",
                        path.display()
                    ));
                }
                if let Some(spec) = extract_quoted_specifier(&lower[j..])
                    && is_forbidden_builtin_specifier(&spec)
                {
                    return Err(format!(
                        "纯 QuickJS 插件脚本 {} 禁止导入内置模块 {spec}",
                        path.display()
                    ));
                }
            }
            "from" if !prev_is_dot => {
                if let Some(spec) = extract_quoted_specifier(&lower[j..])
                    && is_forbidden_builtin_specifier(&spec)
                {
                    return Err(format!(
                        "纯 QuickJS 插件脚本 {} 禁止导入内置模块 {spec}",
                        path.display()
                    ));
                }
            }
            "eval" => {
                if j < bytes.len() && bytes[j] == b'(' {
                    return Err(format!(
                        "纯 QuickJS 插件脚本 {} 禁止调用 eval(...)",
                        path.display()
                    ));
                }
            }
            "function" => {
                // 拦截解码后源码中的 `Function(...)` / `globalThis.Function(...)` 构造器
                // （注意必须索引同偏移空间的 `decoded`，绝不索引未解码的 `stripped`）
                if decoded.get(start..i) == Some("Function") && j < bytes.len() && bytes[j] == b'('
                {
                    return Err(format!(
                        "纯 QuickJS 插件脚本 {} 禁止调用 Function(...) 构造器",
                        path.display()
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn is_forbidden_builtin_specifier(spec: &str) -> bool {
    let trimmed = spec.trim();
    matches!(
        trimmed,
        "os" | "std" | "bjson" | "qjs:os" | "qjs:std" | "qjs:bjson"
    ) || trimmed.starts_with("qjs:")
}

fn extract_quoted_specifier(rest: &str) -> Option<String> {
    let mut chars = rest.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    for ch in chars {
        if ch == quote {
            return Some(out);
        }
        if ch == '\n' || ch == '\r' {
            return None;
        }
        out.push(ch);
    }
    None
}

/// 将 JS 单行/块级注释替换为空格（保留字符串字面量与模板字面量内容），消除 `import/**/(` 注释绕过。
fn strip_js_comments_preserving_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\'
                && let Some(next_ch) = src[i + 1..].chars().next()
            {
                out.push('\\');
                out.push(next_ch);
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == q {
                in_quote = None;
            }
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            out.push(' ');
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push(' ');
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 解码 JS 字符串中的 `\xNN`、`\uNNNN`、`\u{...}`、行续接（`\\\n`）及 `NonEscapeCharacter`（如 `\o\s`），
/// 全程按 UTF-8 字符边界安全切片防止多字节字符触发 panic。
fn decode_js_string_escapes(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\'
            && let Some(next_ch) = src[i + 1..].chars().next()
        {
            match next_ch {
                'x' => {
                    if let Some(hex) = src.get(i + 2..i + 4)
                        && let Ok(code) = u8::from_str_radix(hex, 16)
                        && let Some(ch) = char::from_u32(u32::from(code))
                    {
                        out.push(ch);
                        i += 4;
                        continue;
                    }
                }
                'u' if bytes.get(i + 2) == Some(&b'{') => {
                    if let Some(rest) = src.get(i + 3..)
                        && let Some(end_rel) = rest.find('}')
                        && let Ok(code) = u32::from_str_radix(&rest[..end_rel], 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                        i += 3 + end_rel + 1;
                        continue;
                    }
                }
                'u' => {
                    if let Some(hex) = src.get(i + 2..i + 6)
                        && let Ok(code) = u32::from_str_radix(hex, 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                        i += 6;
                        continue;
                    }
                }
                '\r' if in_quote.is_some() => {
                    i += if bytes.get(i + 2) == Some(&b'\n') {
                        3
                    } else {
                        2
                    };
                    continue;
                }
                '\n' | '\u{2028}' | '\u{2029}' if in_quote.is_some() => {
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
                c if in_quote.is_some()
                    && !matches!(
                        c,
                        'n' | 'r' | 't' | 'b' | 'f' | 'v' | '0'
                            ..='7' | 'x' | 'u' | '\\' | '\'' | '"'
                    ) =>
                {
                    // ECMAScript NonEscapeCharacter：字符串内 `\o\s` 等价于 `os`
                    out.push(c);
                    i += 1 + c.len_utf8();
                    continue;
                }
                _ => {}
            }
            out.push('\\');
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 插件发往宿主的反向受控调用帧。
#[derive(Debug, Deserialize)]
pub(crate) struct HostOpFrame {
    pub host_id: u64,
    #[serde(default)]
    pub req_id: Option<u64>,
    pub host_op: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// 单个插件进程槽的 `host.*` 执行上下文。
#[derive(Clone)]
pub(crate) struct HostOpsContext {
    pub network_allowlist: Vec<HostPattern>,
    pub allow_any_host: bool,
    pub configured_hosts: BTreeSet<String>,
    pub slot_data_dir: PathBuf,
    pub kv_lock: Arc<Mutex<()>>,
    pub op_permits: Arc<tokio::sync::Semaphore>,
}

fn global_kv_lock_for(slot_data_dir: &Path) -> Arc<Mutex<()>> {
    static GLOBAL_KV_LOCKS: OnceLock<std::sync::Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> =
        OnceLock::new();
    let canonical =
        std::fs::canonicalize(slot_data_dir).unwrap_or_else(|_| slot_data_dir.to_path_buf());
    let map = GLOBAL_KV_LOCKS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .entry(canonical)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

impl HostOpsContext {
    /// 从清单、**用户实际保存的设置**（绝不含 `manifest.settings[*].default`）及槽数据目录构造执行上下文，
    /// 并按规范化槽数据目录共享进程级全局 `kv_lock`，消除无状态多 Worker 或插件热更新切换期并发丢写竞态。
    pub fn new_with_kv_lock(
        manifest: &Manifest,
        user_settings: &BTreeMap<String, serde_json::Value>,
        slot_data_dir: PathBuf,
        _kv_lock: Arc<Mutex<()>>,
    ) -> Self {
        let kv_lock = global_kv_lock_for(&slot_data_dir);
        let mut configured_hosts = BTreeSet::new();
        for value in user_settings.values() {
            collect_hosts_from_json(value, &mut configured_hosts);
        }
        Self {
            network_allowlist: manifest.network.clone(),
            allow_any_host: manifest.permissions.contains(&Permission::AnyHost),
            configured_hosts,
            slot_data_dir,
            kv_lock,
            op_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_HOST_OPS)),
        }
    }

    /// 在 `tokio::spawn` 之前尝试非阻塞获取并发执行许可（满额返回 `None`，彻底阻断 stdout 刷帧无界 spawn OOM）。
    pub fn try_acquire_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.op_permits).try_acquire_owned().ok()
    }

    /// 构造并发满额时的标准拒绝帧。
    pub fn busy_reply(host_id: u64) -> serde_json::Value {
        serde_json::json!({
            "host_id": host_id,
            "error": {
                "kind": "quota",
                "message": "并发 host_op 调用数已达上限，请稍后重试",
            }
        })
    }

    /// 在已持有并发许可的前提下执行一条 `host_op` 反向调用。
    pub async fn execute_with_permit(
        &self,
        _permit: tokio::sync::OwnedSemaphorePermit,
        frame: HostOpFrame,
        proxy: Option<&str>,
        request_hosts: &BTreeSet<String>,
        cancel: CancellationToken,
    ) -> serde_json::Value {
        self.execute_inner(frame, proxy, request_hosts, cancel)
            .await
    }

    /// 串行单帧执行入口（供 `hello` 握手阶段使用）。
    pub async fn execute(
        &self,
        frame: HostOpFrame,
        proxy: Option<&str>,
        request_hosts: &BTreeSet<String>,
        cancel: CancellationToken,
    ) -> serde_json::Value {
        let Some(permit) = self.try_acquire_permit() else {
            return Self::busy_reply(frame.host_id);
        };
        self.execute_with_permit(permit, frame, proxy, request_hosts, cancel)
            .await
    }

    async fn execute_inner(
        &self,
        frame: HostOpFrame,
        proxy: Option<&str>,
        request_hosts: &BTreeSet<String>,
        cancel: CancellationToken,
    ) -> serde_json::Value {
        let host_id = frame.host_id;
        let outcome = match frame.host_op.as_str() {
            "http.request" | "host.http.request" => {
                self.op_http_request(frame.params, proxy, request_hosts, cancel)
                    .await
            }
            "crypto.digest" | "host.crypto.digest" => op_crypto_digest(frame.params),
            "crypto.hmac" | "host.crypto.hmac" => op_crypto_hmac(frame.params),
            "crypto.randomBytes" | "host.crypto.randomBytes" => {
                op_crypto_random_bytes(frame.params)
            }
            "kv.get" | "host.kv.get" => self.op_kv_get(frame.params).await,
            "kv.set" | "host.kv.set" => self.op_kv_set(frame.params).await,
            "kv.delete" | "host.kv.delete" => self.op_kv_delete(frame.params).await,
            "kv.list" | "host.kv.list" => self.op_kv_list(frame.params).await,
            other => Err(HostOpError::new(
                "unsupported",
                format!("未知的 host_op：{other}"),
            )),
        };
        match outcome {
            Ok(ok) => serde_json::json!({ "host_id": host_id, "ok": ok }),
            Err(err) => serde_json::json!({
                "host_id": host_id,
                "error": {
                    "kind": err.kind,
                    "message": sanitize_error_message(&err.message, proxy),
                }
            }),
        }
    }

    async fn op_http_request(
        &self,
        params: serde_json::Value,
        proxy: Option<&str>,
        request_hosts: &BTreeSet<String>,
        cancel: CancellationToken,
    ) -> Result<serde_json::Value, HostOpError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct HttpReqParams {
            url: String,
            #[serde(default = "default_method")]
            method: String,
            #[serde(default)]
            headers: BTreeMap<String, String>,
            #[serde(default)]
            body: Option<String>,
            #[serde(default)]
            body_base64: Option<String>,
            #[serde(default)]
            timeout_ms: Option<u64>,
            #[serde(default = "default_true")]
            follow_redirects: bool,
            #[serde(default = "default_response_type")]
            response_type: String,
        }
        fn default_method() -> String {
            "GET".to_owned()
        }
        fn default_true() -> bool {
            true
        }
        fn default_response_type() -> String {
            "text".to_owned()
        }

        let req: HttpReqParams = serde_json::from_value(params).map_err(|err| {
            HostOpError::new("invalid_input", format!("http.request 参数错误：{err}"))
        })?;

        let method = reqwest::Method::from_bytes(req.method.trim().to_ascii_uppercase().as_bytes())
            .map_err(|_| {
                HostOpError::new(
                    "invalid_input",
                    format!("不支持的 HTTP 方法：{}", req.method),
                )
            })?;
        if !matches!(
            method,
            reqwest::Method::GET
                | reqwest::Method::POST
                | reqwest::Method::PUT
                | reqwest::Method::DELETE
                | reqwest::Method::HEAD
                | reqwest::Method::PATCH
                | reqwest::Method::OPTIONS
        ) {
            return Err(HostOpError::new(
                "invalid_input",
                format!("不允许的 HTTP 方法：{method}"),
            ));
        }

        let response_type = req.response_type.to_ascii_lowercase();
        if !matches!(response_type.as_str(), "text" | "json" | "bytes") {
            return Err(HostOpError::new(
                "invalid_input",
                format!("不支持的 responseType：{}", req.response_type),
            ));
        }

        let timeout_ms = req
            .timeout_ms
            .unwrap_or(HTTP_DEFAULT_TIMEOUT_MS)
            .clamp(100, HTTP_MAX_TIMEOUT_MS);
        let timeout = Duration::from_millis(timeout_ms);

        let body_bytes: Option<Vec<u8>> = match (req.body, req.body_base64) {
            (Some(_), Some(_)) => {
                return Err(HostOpError::new(
                    "invalid_input",
                    "body 与 bodyBase64 不能同时提供",
                ));
            }
            (Some(text), None) => {
                if text.len() > HTTP_MAX_REQUEST_BYTES {
                    return Err(HostOpError::new("invalid_input", "请求体超过大小上限"));
                }
                Some(text.into_bytes())
            }
            (None, Some(b64)) => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .map_err(|err| {
                        HostOpError::new("invalid_input", format!("bodyBase64 解码失败：{err}"))
                    })?;
                if decoded.len() > HTTP_MAX_REQUEST_BYTES {
                    return Err(HostOpError::new("invalid_input", "请求体超过大小上限"));
                }
                Some(decoded)
            }
            (None, None) => None,
        };

        let mut current_url = Url::parse(req.url.trim())
            .map_err(|err| HostOpError::new("invalid_input", format!("无效的 URL：{err}")))?;
        if let Some(raw_h) = current_url.host_str()
            && raw_h.ends_with('.')
        {
            let trimmed = raw_h.trim_end_matches('.').to_owned();
            let _ = current_url.set_host(Some(&trimmed));
        }
        let mut current_method = method;
        let mut current_body = body_bytes;
        let initial_origin = url_origin(&current_url);
        let proxy_trimmed = proxy.map(str::trim).filter(|s| !s.is_empty());

        let fut = async {
            let mut hops = 0usize;
            loop {
                let checked = self
                    .validate_and_resolve_url(&current_url, request_hosts, proxy_trimmed.is_some())
                    .await?;
                // 若 URL 含尾点 FQDN（如 `example.com.`），同步规范化掉尾点使 reqwest resolve_to_addrs 键名 100% 匹配
                if let Some(raw_h) = current_url.host_str()
                    && raw_h.ends_with('.')
                {
                    let trimmed = raw_h.trim_end_matches('.').to_owned();
                    let _ = current_url.set_host(Some(&trimmed));
                }
                let mut builder = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(timeout);
                if let Some(proxy_url) = proxy_trimmed {
                    let req_proxy = reqwest::Proxy::all(proxy_url)
                        .map_err(|err| HostOpError::new("proxy", format!("代理配置无效：{err}")))?;
                    builder = builder.proxy(req_proxy);
                } else if let Some((host, addrs)) = checked {
                    builder = builder.resolve_to_addrs(&host, &addrs);
                }
                let client = builder.build().map_err(|err| {
                    HostOpError::new("network", format!("创建 HTTP 客户端失败：{err}"))
                })?;

                let same_origin = url_origin(&current_url) == initial_origin;
                let mut req_builder = client.request(current_method.clone(), current_url.clone());
                for (name, value) in &req.headers {
                    let trimmed_name = name.trim();
                    if is_forbidden_http_header(trimmed_name) {
                        return Err(HostOpError::new(
                            "invalid_input",
                            format!("host.http 禁止插件覆盖受控请求头：{trimmed_name}"),
                        ));
                    }
                    if !same_origin
                        && (trimmed_name.eq_ignore_ascii_case("authorization")
                            || trimmed_name.eq_ignore_ascii_case("cookie"))
                    {
                        continue;
                    }
                    let header_name = reqwest::header::HeaderName::from_bytes(
                        trimmed_name.as_bytes(),
                    )
                    .map_err(|_| {
                        HostOpError::new("invalid_input", format!("不合法的请求头名称：{name}"))
                    })?;
                    let header_val =
                        reqwest::header::HeaderValue::from_str(value).map_err(|_| {
                            HostOpError::new("invalid_input", format!("请求头 {name} 包含非法字符"))
                        })?;
                    req_builder = req_builder.header(header_name, header_val);
                }
                if let Some(bytes) = &current_body {
                    req_builder = req_builder.body(bytes.clone());
                }

                let mut resp = req_builder.send().await.map_err(classify_reqwest_error)?;
                let status = resp.status();
                if req.follow_redirects
                    && matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
                    && let Some(loc) = resp
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                {
                    hops += 1;
                    if hops > HTTP_MAX_REDIRECTS {
                        return Err(HostOpError::new("network", "重定向次数超过上限"));
                    }
                    current_url = current_url.join(loc).map_err(|err| {
                        HostOpError::new("network", format!("重定向目标地址无效：{err}"))
                    })?;
                    if status.as_u16() == 303
                        || ((status.as_u16() == 301 || status.as_u16() == 302)
                            && current_method == reqwest::Method::POST)
                    {
                        current_method = reqwest::Method::GET;
                        current_body = None;
                    }
                    continue;
                }

                let final_url = resp.url().to_string();
                let mut resp_headers = BTreeMap::new();
                for (name, value) in resp.headers() {
                    if let Ok(text) = value.to_str() {
                        let key = name.as_str().to_ascii_lowercase();
                        resp_headers
                            .entry(key)
                            .and_modify(|existing: &mut String| {
                                existing.push_str(", ");
                                existing.push_str(text);
                            })
                            .or_insert_with(|| text.to_owned());
                    }
                }

                let mut collected = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(classify_reqwest_error)? {
                    if collected.len().saturating_add(chunk.len()) > HTTP_MAX_RESPONSE_BYTES {
                        return Err(HostOpError::new(
                            "network",
                            format!("响应体超过 {HTTP_MAX_RESPONSE_BYTES} 字节上限"),
                        ));
                    }
                    collected.extend_from_slice(&chunk);
                }

                let mut out = serde_json::Map::new();
                out.insert(
                    "status".to_owned(),
                    serde_json::Value::from(status.as_u16()),
                );
                out.insert(
                    "headers".to_owned(),
                    serde_json::to_value(resp_headers).expect("headers 可序列化"),
                );
                out.insert("url".to_owned(), serde_json::Value::String(final_url));
                match response_type.as_str() {
                    "bytes" => {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&collected);
                        out.insert("bodyBase64".to_owned(), serde_json::Value::String(b64));
                    }
                    "json" => {
                        let parsed: serde_json::Value = serde_json::from_slice(&collected)
                            .map_err(|err| {
                                HostOpError::new("other", format!("响应不是合法 JSON：{err}"))
                            })?;
                        out.insert("json".to_owned(), parsed);
                    }
                    _ => {
                        let text = String::from_utf8_lossy(&collected).into_owned();
                        out.insert("text".to_owned(), serde_json::Value::String(text));
                    }
                }
                return Ok(serde_json::Value::Object(out));
            }
        };

        tokio::select! {
            timed = tokio::time::timeout(timeout, fut) => {
                match timed {
                    Ok(res) => res,
                    Err(_) => Err(HostOpError::new("network", format!("请求超过总时限 {}ms", timeout.as_millis()))),
                }
            }
            () = cancel.cancelled() => Err(HostOpError::new("cancelled", "请求已取消")),
        }
    }

    /// 核验 URL 协议、域名白名单与 SSRF 地址防护；直连时返回已校验并锁定的 `(host, addrs)` 防 DNS Rebinding。
    async fn validate_and_resolve_url(
        &self,
        url: &Url,
        request_hosts: &BTreeSet<String>,
        using_proxy: bool,
    ) -> Result<Option<(String, Vec<SocketAddr>)>, HostOpError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(HostOpError::new(
                "forbidden",
                format!(
                    "host.http 仅允许 http/https 协议，已拒绝 {}://",
                    url.scheme()
                ),
            ));
        }
        let Some(raw_host) = url.host_str() else {
            return Err(HostOpError::new("invalid_input", "URL 缺少主机名"));
        };
        let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return Err(HostOpError::new("invalid_input", "URL 缺少有效主机名"));
        }
        let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');

        // 仅当用户显式配置了本机/局域网私网实例地址，且当前请求精确匹配该 (scheme, host, port) 时才豁免私网/回环段
        let explicit_local_origin = self.is_user_configured_local_origin(url, request_hosts);
        if !self.allow_any_host && !self.is_host_allowed(&host, request_hosts) {
            return Err(HostOpError::new(
                "forbidden",
                format!("主机 {host} 不在插件 network 白名单或已配置实例主机中"),
            ));
        }

        // 字面 IP 地址立即做 SSRF 核验
        if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
            check_ip_ssrf(ip, explicit_local_origin)?;
            let port = url.port_or_known_default().unwrap_or(80);
            return Ok((!using_proxy).then(|| (host, vec![SocketAddr::new(ip, port)])));
        }

        // 永久拦截已知云元数据主机名
        if is_cloud_metadata_hostname(&host) {
            return Err(HostOpError::new(
                "forbidden",
                format!("已拦截云元数据敏感主机：{host}"),
            ));
        }

        // 禁止未显式放行的 localhost / *.localhost 及内网重绑定域名
        if (host == "localhost"
            || host.ends_with(".localhost")
            || is_proxy_internal_hostname(&host))
            && !explicit_local_origin
        {
            return Err(HostOpError::new(
                "forbidden",
                format!("已拦截未显式授权的本机回环或内网主机：{host}"),
            ));
        }

        let port = url.port_or_known_default().unwrap_or(80);
        if is_rfc2606_reserved_host(&host) {
            if using_proxy {
                return Ok(None);
            }
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|err| HostOpError::new("network", format!("解析主机 {host} 失败：{err}")))?
                .collect();
            for addr in &addrs {
                check_ip_ssrf(addr.ip(), explicit_local_origin)?;
            }
            return Ok(Some((host, addrs)));
        }

        // 无论直连或走系统/自定义代理，均强制执行本地 DNS 解析与全地址 SSRF 核验（fail-closed）
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|err| HostOpError::new("network", format!("解析主机 {host} 失败：{err}")))?
            .collect();
        if addrs.is_empty() {
            return Err(HostOpError::new(
                "network",
                format!("主机 {host} 未解析到任何 IP 地址"),
            ));
        }
        for addr in &addrs {
            check_ip_ssrf(addr.ip(), explicit_local_origin)?;
        }
        if using_proxy {
            Ok(None)
        } else {
            Ok(Some((host, addrs)))
        }
    }

    fn is_host_allowed(&self, host: &str, request_hosts: &BTreeSet<String>) -> bool {
        if self
            .network_allowlist
            .iter()
            .any(|pattern| pattern.matches_host(host))
        {
            return true;
        }
        self.configured_hosts.contains(host) || request_hosts.contains(host)
    }

    /// 严格仅认可用户亲自配置的本机/局域网私网实例 `(scheme, host, port)`，绝不跨端口豁免，亦绝不把公网域名视作内网豁免。
    fn is_user_configured_local_origin(&self, url: &Url, request_hosts: &BTreeSet<String>) -> bool {
        let Some(token) = local_origin_token(url) else {
            return false;
        };
        self.configured_hosts.contains(&token) || request_hosts.contains(&token)
    }

    fn kv_file_path(&self) -> PathBuf {
        self.slot_data_dir.join(".solen-kv.json")
    }

    async fn op_kv_get(&self, params: serde_json::Value) -> Result<serde_json::Value, HostOpError> {
        let key = extract_kv_key(&params)?;
        let _guard = self.kv_lock.lock().await;
        let path = self.kv_file_path();
        let val = tokio::task::spawn_blocking(move || {
            let store = load_kv_store(&path)?;
            Ok::<_, HostOpError>(store.get(&key).cloned().unwrap_or(serde_json::Value::Null))
        })
        .await
        .map_err(|err| HostOpError::new("disk", format!("读取 KV 失败：{err}")))??;
        Ok(serde_json::json!({ "value": val }))
    }

    async fn op_kv_set(&self, params: serde_json::Value) -> Result<serde_json::Value, HostOpError> {
        let key = extract_kv_key(&params)?;
        let value = params
            .get("value")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let _guard = self.kv_lock.lock().await;
        let path = self.kv_file_path();
        tokio::task::spawn_blocking(move || {
            let serialized_val = serde_json::to_vec(&value).map_err(|err| {
                HostOpError::new("invalid_input", format!("KV 值无法序列化：{err}"))
            })?;
            if serialized_val.len() > KV_MAX_VALUE_BYTES {
                return Err(HostOpError::new(
                    "quota",
                    format!(
                        "KV 单值大小（{} 字节）超过上限（{} 字节）",
                        serialized_val.len(),
                        KV_MAX_VALUE_BYTES
                    ),
                ));
            }
            let mut store = load_kv_store(&path)?;
            store.insert(key, value);
            let encoded = serde_json::to_vec(&store)
                .map_err(|err| HostOpError::new("disk", format!("序列化 KV 存储失败：{err}")))?;
            if encoded.len() > KV_MAX_TOTAL_BYTES {
                return Err(HostOpError::new(
                    "quota",
                    format!(
                        "KV 单槽总大小（{} 字节）超过上限（{} 字节）",
                        encoded.len(),
                        KV_MAX_TOTAL_BYTES
                    ),
                ));
            }
            save_kv_store(&path, &encoded)?;
            Ok::<_, HostOpError>(())
        })
        .await
        .map_err(|err| HostOpError::new("disk", format!("写入 KV 失败：{err}")))??;
        Ok(serde_json::json!({}))
    }

    async fn op_kv_delete(
        &self,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, HostOpError> {
        let key = extract_kv_key(&params)?;
        let _guard = self.kv_lock.lock().await;
        let path = self.kv_file_path();
        let deleted = tokio::task::spawn_blocking(move || {
            let mut store = load_kv_store(&path)?;
            let deleted = store.remove(&key).is_some();
            if deleted {
                let encoded = serde_json::to_vec(&store).map_err(|err| {
                    HostOpError::new("disk", format!("序列化 KV 存储失败：{err}"))
                })?;
                save_kv_store(&path, &encoded)?;
            }
            Ok::<_, HostOpError>(deleted)
        })
        .await
        .map_err(|err| HostOpError::new("disk", format!("删除 KV 失败：{err}")))??;
        Ok(serde_json::json!({ "deleted": deleted }))
    }

    async fn op_kv_list(
        &self,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, HostOpError> {
        let prefix = match params.get("prefix") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => {
                if s.len() > KV_MAX_KEY_BYTES || s.chars().any(char::is_control) {
                    return Err(HostOpError::new("invalid_input", "KV prefix 不合法"));
                }
                Some(s.clone())
            }
            Some(_) => {
                return Err(HostOpError::new("invalid_input", "KV prefix 必须为字符串"));
            }
        };
        let _guard = self.kv_lock.lock().await;
        let path = self.kv_file_path();
        let keys = tokio::task::spawn_blocking(move || {
            let store = load_kv_store(&path)?;
            let keys: Vec<String> = store
                .keys()
                .filter(|k| prefix.as_deref().is_none_or(|p| k.starts_with(p)))
                .cloned()
                .collect();
            Ok::<_, HostOpError>(keys)
        })
        .await
        .map_err(|err| HostOpError::new("disk", format!("列举 KV 失败：{err}")))??;
        Ok(serde_json::json!({ "keys": keys }))
    }
}

/// 从单条业务请求 JSON（尤其是 `instance.fields`）中提取用户亲自配置的实例 URL 主机集合。
pub(crate) fn extract_request_instance_hosts(payload: &serde_json::Value) -> BTreeSet<String> {
    let mut hosts = BTreeSet::new();
    if let Some(instance) = payload.get("instance") {
        collect_hosts_from_json(instance, &mut hosts);
    }
    if let Some(fields) = payload.get("fields") {
        collect_hosts_from_json(fields, &mut hosts);
    }
    hosts
}

fn collect_hosts_from_json(val: &serde_json::Value, out: &mut BTreeSet<String>) {
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                && let Ok(parsed) = Url::parse(trimmed)
                && let Some(raw_host) = parsed.host_str()
            {
                let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
                out.insert(host);
                if let Some(origin_tok) = local_origin_token(&parsed) {
                    out.insert(origin_tok);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_hosts_from_json(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                collect_hosts_from_json(item, out);
            }
        }
        _ => {}
    }
}

fn is_explicit_local_host_str(host: &str) -> bool {
    if host.is_empty() || is_cloud_metadata_hostname(host) {
        return false;
    }
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return check_ip_ssrf(ip, false).is_err() && check_ip_ssrf(ip, true).is_ok();
    }
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
}

fn local_origin_token(url: &Url) -> Option<String> {
    let scheme = url.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if !is_explicit_local_host_str(&host) {
        return None;
    }
    let port = url.port_or_known_default()?;
    Some(format!("origin://{scheme}://{host}:{port}"))
}

fn is_forbidden_http_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn is_rfc2606_reserved_host(host: &str) -> bool {
    matches!(
        host,
        "test" | "example" | "invalid" | "example.com" | "example.org" | "example.net"
    ) || host.ends_with(".test")
        || host.ends_with(".example")
        || host.ends_with(".invalid")
        || host.ends_with(".example.com")
        || host.ends_with(".example.org")
        || host.ends_with(".example.net")
}

struct HostOpError {
    kind: &'static str,
    message: String,
}

impl HostOpError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

fn url_origin(url: &Url) -> (String, Option<String>, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().map(str::to_ascii_lowercase),
        url.port_or_known_default(),
    )
}

fn unwrap_embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let segs = v6.segments();
    // NAT64 well-known prefix 64:ff9b::/96
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        return Some(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ));
    }
    // 6to4 2002::/16
    if segs[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        ));
    }
    // Teredo 2001:0000::/32 (client IPv4 is bitwise NOT of last 32 bits)
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let client = Ipv4Addr::new(
            ((segs[6] >> 8) as u8) ^ 0xff,
            (segs[6] as u8) ^ 0xff,
            ((segs[7] >> 8) as u8) ^ 0xff,
            (segs[7] as u8) ^ 0xff,
        );
        return Some(client);
    }
    // Deprecated IPv4-compatible ::a.b.c.d (excluding :: and ::1)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_unspecified() && !v6.is_loopback() {
        return Some(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ));
    }
    None
}

/// 检查目标 IP 是否属于云元数据/链路本地/未授权回环/未授权私网段。
fn check_ip_ssrf(ip: IpAddr, explicit_exact: bool) -> Result<(), HostOpError> {
    let normalized = match ip {
        IpAddr::V6(v6) => match unwrap_embedded_ipv4(v6) {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    };
    match normalized {
        IpAddr::V4(v4) => {
            // 始终拦截链路本地（含 AWS/GCP/Azure 元数据 169.254.169.254）、未指定地址、多播与广播
            if v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() {
                return Err(HostOpError::new(
                    "forbidden",
                    format!("已拦截受限网络地址（链路本地/元数据/特殊段）：{v4}"),
                ));
            }
            if (v4.is_loopback() || v4.is_private() || is_shared_cgnat(v4)) && !explicit_exact {
                return Err(HostOpError::new(
                    "forbidden",
                    format!("已拦截未显式授权的本机或私网地址：{v4}"),
                ));
            }
        }
        IpAddr::V6(v6) => {
            if is_ipv6_link_local(v6) || v6.is_unspecified() || v6.is_multicast() {
                return Err(HostOpError::new(
                    "forbidden",
                    format!("已拦截受限 IPv6 地址（链路本地/特殊段）：{v6}"),
                ));
            }
            if (v6.is_loopback() || is_ipv6_unique_local(v6)) && !explicit_exact {
                return Err(HostOpError::new(
                    "forbidden",
                    format!("已拦截未显式授权的本机或私网 IPv6 地址：{v6}"),
                ));
            }
        }
    }
    Ok(())
}

fn is_shared_cgnat(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ipv6_unique_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn classify_reqwest_error(err: reqwest::Error) -> HostOpError {
    if err.is_timeout() {
        HostOpError::new("network", format!("请求超时：{err}"))
    } else if err.is_connect() {
        HostOpError::new("unreachable", format!("无法建立网络连接：{err}"))
    } else {
        HostOpError::new("network", format!("网络请求失败：{err}"))
    }
}

/// 判断 IP 是否为可公开路由的单播公网地址（用于 `manifest.network` 校验与 SSRF 防护）。
pub(crate) fn is_public_unicast_ip(ip: IpAddr) -> bool {
    check_ip_ssrf(ip, false).is_ok()
}

fn is_cloud_metadata_hostname(host: &str) -> bool {
    matches!(
        host,
        "metadata.google.internal" | "metadata.goog" | "metadata" | "instance-data"
    )
}

fn is_proxy_internal_hostname(host: &str) -> bool {
    host.ends_with(".internal")
        || host.ends_with(".local")
        || host.ends_with(".nip.io")
        || host.ends_with(".sslip.io")
        || host.ends_with(".xip.io")
}

/// 对报错文本执行凭据、代理口令与 URL 查询参数/片段脱敏（防 `access_token` / `sig` 等明文回显）。
fn sanitize_error_message(message: &str, proxy: Option<&str>) -> String {
    let mut cleaned = message.to_owned();
    if let Some(proxy_raw) = proxy.filter(|s| !s.is_empty()) {
        cleaned = cleaned.replace(proxy_raw, "<redacted-proxy>");
        if let Ok(parsed) = Url::parse(proxy_raw) {
            if let Some(pass) = parsed.password()
                && !pass.is_empty()
            {
                cleaned = cleaned.replace(pass, "<redacted>");
            }
            if !parsed.username().is_empty() {
                cleaned = cleaned.replace(parsed.username(), "<redacted>");
            }
        }
    }
    // 剥离 URL 中的 userinfo（scheme://user:pass@host）及查询参数/片段（?... / #...）
    let mut out = String::with_capacity(cleaned.len());
    let mut rest = cleaned.as_str();
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let url_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(rest.len());
        let url_tail = &rest[..url_end];
        let auth_end = url_tail.find(['/', '?', '#']).unwrap_or(url_tail.len());
        let authority = &url_tail[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        let after_auth = &url_tail[auth_end..];
        if let Some(q_pos) = after_auth.find(['?', '#']) {
            out.push_str(&after_auth[..q_pos]);
            out.push_str("?<redacted>");
        } else {
            out.push_str(after_auth);
        }
        rest = &rest[url_end..];
    }
    out.push_str(rest);
    out
}

fn decode_binary_param(
    val: Option<&serde_json::Value>,
    label: &str,
) -> Result<Vec<u8>, HostOpError> {
    let Some(val) = val else {
        return Err(HostOpError::new("invalid_input", format!("缺少 {label}")));
    };
    match val {
        serde_json::Value::String(s) => Ok(s.as_bytes().to_vec()),
        serde_json::Value::Object(map) => {
            if let Some(utf8) = map.get("utf8").and_then(serde_json::Value::as_str) {
                Ok(utf8.as_bytes().to_vec())
            } else if let Some(b64) = map.get("base64").and_then(serde_json::Value::as_str) {
                base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .map_err(|err| {
                        HostOpError::new("invalid_input", format!("{label}.base64 无效：{err}"))
                    })
            } else if let Some(hex_str) = map.get("hex").and_then(serde_json::Value::as_str) {
                decode_hex(hex_str).map_err(|err| {
                    HostOpError::new("invalid_input", format!("{label}.hex 无效：{err}"))
                })
            } else {
                Err(HostOpError::new(
                    "invalid_input",
                    format!("{label} 须包含 utf8 / base64 / hex 之一"),
                ))
            }
        }
        _ => Err(HostOpError::new(
            "invalid_input",
            format!("{label} 类型不合法"),
        )),
    }
}

fn decode_hex(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err("十六进制长度须为偶数".to_owned());
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (chunks, _) = bytes.as_chunks::<2>();
    for &[h, l] in chunks {
        let hi = hex_nibble(h).ok_or_else(|| "包含非十六进制字符".to_owned())?;
        let lo = hex_nibble(l).ok_or_else(|| "包含非十六进制字符".to_owned())?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn op_crypto_digest(params: serde_json::Value) -> Result<serde_json::Value, HostOpError> {
    let algo = params
        .get("algorithm")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| HostOpError::new("invalid_input", "crypto.digest 缺少 algorithm"))?
        .to_ascii_lowercase();
    let data = decode_binary_param(params.get("data"), "data")?;
    let hex = match algo.as_str() {
        "md5" => hex_lower(&Md5::digest(&data)),
        "sha1" | "sha-1" => hex_lower(&Sha1::digest(&data)),
        "sha256" | "sha-256" => hex_lower(&Sha256::digest(&data)),
        other => {
            return Err(HostOpError::new(
                "invalid_input",
                format!("不支持的摘要算法：{other}"),
            ));
        }
    };
    Ok(serde_json::json!({ "hex": hex }))
}

fn op_crypto_hmac(params: serde_json::Value) -> Result<serde_json::Value, HostOpError> {
    let algo = params
        .get("algorithm")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| HostOpError::new("invalid_input", "crypto.hmac 缺少 algorithm"))?
        .to_ascii_lowercase();
    let key = decode_binary_param(params.get("key"), "key")?;
    let data = decode_binary_param(params.get("data"), "data")?;
    let mac = match algo.as_str() {
        "sha1" | "sha-1" => hmac_sha1(&key, &data).to_vec(),
        "sha256" | "sha-256" => hmac_sha256(&key, &data).to_vec(),
        other => {
            return Err(HostOpError::new(
                "invalid_input",
                format!("不支持的 HMAC 算法：{other}"),
            ));
        }
    };
    let hex = hex_lower(&mac);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&mac);
    Ok(serde_json::json!({ "hex": hex, "base64": b64 }))
}

fn op_crypto_random_bytes(params: serde_json::Value) -> Result<serde_json::Value, HostOpError> {
    let length = params
        .get("length")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| HostOpError::new("invalid_input", "crypto.randomBytes 缺少有效 length"))?;
    if length == 0 || length > CRYPTO_MAX_RANDOM_BYTES {
        return Err(HostOpError::new(
            "invalid_input",
            format!("randomBytes 长度须在 1..={CRYPTO_MAX_RANDOM_BYTES} 之间"),
        ));
    }
    let mut buf = vec![0u8; length];
    getrandom::fill(&mut buf)
        .map_err(|err| HostOpError::new("other", format!("生成随机字节失败：{err}")))?;
    Ok(serde_json::json!({ "hex": hex_lower(&buf) }))
}

/// RFC 2104 HMAC-SHA256（纯 Rust，零额外依赖）。
pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        k_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// RFC 2104 HMAC-SHA1（纯 Rust，零额外依赖）。
pub(crate) fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha1::digest(key);
        k_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha1::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha1::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn extract_kv_key(params: &serde_json::Value) -> Result<String, HostOpError> {
    let key = params
        .get("key")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| HostOpError::new("invalid_input", "KV 操作缺少字符串 key"))?;
    if key.is_empty() || key.len() > KV_MAX_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(HostOpError::new(
            "invalid_input",
            format!("KV key 长度须在 1..={KV_MAX_KEY_BYTES} 字节且不含控制字符"),
        ));
    }
    Ok(key.to_owned())
}

fn load_kv_store(path: &Path) -> Result<BTreeMap<String, serde_json::Value>, HostOpError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| HostOpError::new("disk", format!("读取 KV 数据失败：{err}"))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(HostOpError::new("disk", format!("读取 KV 数据失败：{err}"))),
    }
}

fn save_kv_store(path: &Path, encoded: &[u8]) -> Result<(), HostOpError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| HostOpError::new("disk", format!("创建 KV 目录失败：{err}")))?;
    }
    static KV_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = KV_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, encoded)
        .map_err(|err| HostOpError::new("disk", format!("写入 KV 临时文件失败：{err}")))?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(HostOpError::new("disk", format!("提交 KV 文件失败：{err}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_sigv4_hmac_sha256_official_vector() {
        // AWS Signature Version 4 官方标准测试向量（20150830 / us-east-1 / iam / aws4_request）
        let k_date = hmac_sha256(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20150830");
        let k_region = hmac_sha256(&k_date, b"us-east-1");
        let k_service = hmac_sha256(&k_region, b"iam");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        assert_eq!(
            hex_lower(&k_signing),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
        // RFC 4231 Test Case 2 (Jefe / "what do ya want for nothing?")
        let rfc_sha256 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_lower(&rfc_sha256),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let rfc_sha1 = hmac_sha1(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_lower(&rfc_sha1),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
    }

    #[test]
    fn ssrf_blocks_metadata_loopback_and_private_unless_explicit() {
        let meta: IpAddr = "169.254.169.254".parse().unwrap();
        assert!(check_ip_ssrf(meta, false).is_err());
        assert!(
            check_ip_ssrf(meta, true).is_err(),
            "链路本地元数据地址即使用户配置也禁止访问"
        );

        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(check_ip_ssrf(loopback, false).is_err());
        assert!(check_ip_ssrf(loopback, true).is_ok());

        let private: IpAddr = "192.168.1.10".parse().unwrap();
        assert!(check_ip_ssrf(private, false).is_err());
        assert!(check_ip_ssrf(private, true).is_ok());

        let public: IpAddr = "93.184.216.34".parse().unwrap();
        assert!(check_ip_ssrf(public, false).is_ok());
    }

    #[test]
    fn sanitize_error_redacts_proxy_and_url_userinfo() {
        let msg = "failed via http://alice:secret123@127.0.0.1:7890 to https://bob:pwd@api.example.com/v1";
        let sanitized = sanitize_error_message(msg, Some("http://alice:secret123@127.0.0.1:7890"));
        assert!(!sanitized.contains("secret123"));
        assert!(!sanitized.contains("pwd"));
        assert!(!sanitized.contains("alice"));
        assert!(!sanitized.contains("bob"));
    }
}
