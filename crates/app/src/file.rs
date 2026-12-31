//! 本地文件安全打开、文件下载防 HTML 伪装预检、已下载区间的逐字节比对与流媒体已下分片只读复核。

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{SeekFrom, Write as _};
use std::num::NonZeroU64;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use hs_m3u8_core::{
    CancellationToken, Engine, Error as CoreError, FileInfo, FileOutput, FileProgress, FileRequest,
    HttpErrorKind, Job, JobRequest, MergedFile, OutputOptions, Proxy, Resource, Source, Target,
    Url, WorkDirProblem,
};
use reqwest::cookie::CookieStore as _;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_RANGE, COOKIE, HeaderName, HeaderValue, IF_RANGE, LOCATION, RANGE,
    SET_COOKIE,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use solen_relay::SpeedLimit;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::watch;

/// 严格全量复核时的单次比对窗口上限（4 MiB）。
const FULL_VERIFY_WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// 单次抽样或尾块比对窗口大小（64 KiB）。
const SAMPLE_WINDOW_BYTES: u64 = 64 * 1024;

/// 二/三级续传抽样比对的最大窗口数（8 × 64 KiB = 512 KiB，<= 512 KiB 已下载数据全覆盖）。
const MAX_SAMPLE_WINDOWS: usize = 8;

/// 换源核对通过后免于紧随启动时重复校验的有效期。
pub(crate) const VERIFIED_RESUME_TTL: Duration = Duration::from_secs(60);

/// 嗅探无明确 MIME 的响应是否为 HTML 错误页/登录页的流式首部读取上限（4 KiB）。
const HTML_SNIFF_STREAM_BYTES: usize = 4 * 1024;

/// 嗅探 HTML 文档头部的最大前缀字节数。
const HTML_SNIFF_HEAD_BYTES: usize = 512;

/// 受控单段 HTTP 请求手动跟随重定向的最大跳数（与核心保持一致）。
const MAX_CONTROLLED_REDIRECTS: usize = 10;

/// 服务器对默认 `Accept` 返回 `406 Not Acceptable` 时回退使用的网页导航 `Accept` 请求头（与核心 `navigating()` 一致）。
pub(crate) const NAVIGATING_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";

#[cfg(target_os = "macos")]
const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
#[cfg(target_os = "windows")]
const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const DEFAULT_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

/// 不跟随符号链接，打开 FIFO 时不等待写入者。读取前须用句柄的元数据确认是普通文件。
pub(crate) fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW 拒绝打开符号链接；O_NONBLOCK 防止打开命名管道时阻塞线程。
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开重解析点本身而不跟随目标，后续 `file.metadata().file_type().is_file()` 会将其拒掉。
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}

/// 响应 `Content-Type` 是否声明为 HTML / XHTML 文档。
pub(crate) fn is_html_mime(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(essence.as_str(), "text/html" | "application/xhtml+xml")
}

/// `Content-Type` 是否缺失或为可能包裹 HTML 错误页的泛化类型。
pub(crate) fn is_ambiguous_mime(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return true;
    };
    let essence = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "" | "application/octet-stream" | "binary/octet-stream" | "text/plain"
    )
}

/// 目标文件本身是否预期就是 HTML 文档（按新建时认出的 `Content-Type` 或目标文件扩展名判断）。
pub(crate) fn is_html_expected(path: &Path, expected_content_type: Option<&str>) -> bool {
    if expected_content_type.is_some_and(is_html_mime) {
        return true;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "html" | "htm" | "xhtml"))
}

/// 嗅探响应首部字节是否为 HTML / XHTML 文档（忽略 UTF-8 BOM 与前导 ASCII 空白）。
pub(crate) fn looks_like_html_bytes(bytes: &[u8]) -> bool {
    let stripped = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let trimmed = stripped
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &stripped[idx..]);
    if trimmed.is_empty() {
        return false;
    }
    let head = &trimmed[..trimmed.len().min(HTML_SNIFF_HEAD_BYTES)];
    let lower: Vec<u8> = head.iter().map(u8::to_ascii_lowercase).collect();
    if lower.starts_with(b"<!doctype html") || lower.starts_with(b"<html") {
        return true;
    }
    if (lower.starts_with(b"<?xml") || lower.starts_with(b"<!--"))
        && (contains_subslice(&lower, b"<html") || contains_subslice(&lower, b"<!doctype html"))
    {
        return true;
    }
    false
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// 提取强 ETag（弱验证器 `W/` 不能用于字节范围等价性核对）。
pub(crate) fn strong_etag(etag: Option<&str>) -> Option<&str> {
    let trimmed = etag?.trim();
    let opaque = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    opaque
        .bytes()
        .all(|b| matches!(b, 0x21 | 0x23..=0x7e | 0x80..=0xff))
        .then_some(trimmed)
}

/// 计算字符串的小写十六进制 SHA-256（与 `hs-m3u8-core` `job.json` 的 `url_digest` 算法一致）。
pub(crate) fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 本地文件任务目录（`<work_dir>`）中的已落盘状态快照。
#[derive(Debug, Default)]
pub(crate) struct LocalFileState {
    pub has_record: bool,
    pub recorded_length: Option<u64>,
    pub recorded_etag: Option<String>,
    pub recorded_last_modified: Option<String>,
    pub downloaded_bytes: u64,
    pub(crate) ranges: Vec<Range<u64>>,
    url_digest: Option<String>,
    has_identity: bool,
}

/// 目录或记录尚未创建时返回默认空状态。
/// 记录存在但格式损坏或读取失败时如实返回错误。
pub(crate) fn read_local_file_state(work_dir: &Path) -> Result<LocalFileState, String> {
    let job_path = work_dir.join("job.json");
    if !job_path
        .try_exists()
        .map_err(|e| format!("检查 {} 失败：{e}", job_path.display()))?
    {
        return Ok(LocalFileState::default());
    }
    let job_bytes =
        fs::read(&job_path).map_err(|e| format!("读取 {} 失败：{e}", job_path.display()))?;
    let job_val: Value = serde_json::from_slice(&job_bytes)
        .map_err(|e| format!("解析 {} 失败：{e}", job_path.display()))?;
    if job_val.get("kind").and_then(Value::as_str) != Some("file") {
        return Err(format!("{} 不是文件任务目录", work_dir.display()));
    }
    let recorded_length = match job_val.get("length") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| format!("{} 中的 length 非法", job_path.display()))?,
        ),
    };
    let recorded_etag = job_val
        .get("etag")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let recorded_last_modified = job_val
        .get("last_modified")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let ranges_path = work_dir.join("ranges.json");
    let mut downloaded_bytes = 0u64;
    let mut ranges: Vec<Range<u64>> = Vec::new();
    if ranges_path
        .try_exists()
        .map_err(|e| format!("检查 {} 失败：{e}", ranges_path.display()))?
    {
        let ranges_bytes = fs::read(&ranges_path)
            .map_err(|e| format!("读取 {} 失败：{e}", ranges_path.display()))?;
        let ranges_val: Value = serde_json::from_slice(&ranges_bytes)
            .map_err(|e| format!("解析 {} 失败：{e}", ranges_path.display()))?;
        let arr = ranges_val
            .get("ranges")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{} 缺少 ranges 数组", ranges_path.display()))?;
        for item in arr {
            let pair = item
                .as_array()
                .filter(|a| a.len() == 2)
                .ok_or_else(|| format!("{} 范围项格式错误", ranges_path.display()))?;
            let start = pair[0]
                .as_u64()
                .ok_or_else(|| format!("{} 范围起点无效", ranges_path.display()))?;
            let end = pair[1]
                .as_u64()
                .ok_or_else(|| format!("{} 范围终点无效", ranges_path.display()))?;
            if end <= start {
                return Err(format!("{} 含空或倒置范围", ranges_path.display()));
            }
            if ranges.last().is_some_and(|prev| prev.end > start)
                || recorded_length.is_some_and(|len| end > len)
            {
                return Err(format!("{} 区间次序或边界错误", ranges_path.display()));
            }
            downloaded_bytes += end - start;
            ranges.push(start..end);
        }
    }

    Ok(LocalFileState {
        has_record: true,
        recorded_length,
        recorded_etag,
        recorded_last_modified,
        downloaded_bytes,
        ranges,
        url_digest: job_val
            .get("url_digest")
            .and_then(Value::as_str)
            .map(str::to_owned),
        has_identity: job_val.get("identity_digest").is_some_and(Value::is_string),
    })
}

/// 在已通过多重身份核对后，原子更新文件任务目录 `job.json` 中的 `url_digest` 与新地址验证器，保留既有已下数据与范围；
/// 返回改写前的原始 `job.json` 字节以便在锁交接阶段若任务刚被取消时无损回滚。
pub(crate) fn rewrite_file_workdir_source(
    work_dir: &Path,
    new_url: &Url,
    new_etag: Option<&str>,
    new_last_modified: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let job_path = work_dir.join("job.json");
    if !job_path
        .try_exists()
        .map_err(|e| format!("检查 {} 失败：{e}", job_path.display()))?
    {
        return Ok(None);
    }
    let job_bytes =
        fs::read(&job_path).map_err(|e| format!("读取 {} 失败：{e}", job_path.display()))?;
    let mut job_val: Value = serde_json::from_slice(&job_bytes)
        .map_err(|e| format!("解析 {} 失败：{e}", job_path.display()))?;
    let obj = job_val
        .as_object_mut()
        .ok_or_else(|| format!("{} 不是 JSON 对象", job_path.display()))?;
    if obj.get("kind").and_then(Value::as_str) != Some("file") {
        return Err(format!("{} 不是文件任务记录", job_path.display()));
    }
    // 换源后依据新来源的验证器续传，不沿用先前的内容担保。
    obj.insert("identity_digest".to_owned(), Value::Null);
    obj.insert(
        "url_digest".to_owned(),
        Value::String(sha256_hex(new_url.as_str())),
    );
    obj.insert(
        "etag".to_owned(),
        match strong_etag(new_etag) {
            Some(etag) => Value::String(etag.to_owned()),
            None => Value::Null,
        },
    );
    obj.insert(
        "last_modified".to_owned(),
        match new_last_modified.map(str::trim).filter(|s| !s.is_empty()) {
            Some(lm) => Value::String(lm.to_owned()),
            None => Value::Null,
        },
    );
    let serialized = serde_json::to_vec(&job_val)
        .map_err(|e| format!("序列化 {} 失败：{e}", job_path.display()))?;
    write_job_json_atomic(work_dir, &serialized)?;
    Ok(Some(job_bytes))
}

/// 将 `job.json` 原子恢复为换源改写前的原始字节。
pub(crate) fn restore_file_workdir_job(work_dir: &Path, prev_bytes: &[u8]) -> Result<(), String> {
    write_job_json_atomic(work_dir, prev_bytes)
}

fn write_job_json_atomic(work_dir: &Path, bytes: &[u8]) -> Result<(), String> {
    let job_path = work_dir.join("job.json");
    let mut part = tempfile::NamedTempFile::new_in(work_dir)
        .map_err(|e| format!("在 {} 创建临时记录失败：{e}", work_dir.display()))?;
    part.write_all(bytes)
        .and_then(|()| part.as_file().sync_all())
        .map_err(|e| format!("写入 {} 失败：{e}", part.path().display()))?;
    part.persist(&job_path)
        .map_err(|e| format!("原子替换 {} 失败：{e}", job_path.display()))?;
    Ok(())
}

/// 断点续传与换源复核所采用的校验器强度分级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifyTier {
    /// 一级：同 URL + 强 ETag 一致，RFC 9110 `If-Range` 仅校验末尾 `<= 64 KiB` 尾块。
    StrongSameUrl,
    /// 二级：跨地址强 ETag 一致或任务带有预设哈希，轻量抽样（`<= 512 KiB`）并在完成后哈希终验。
    SampledStrong,
    /// 三级：无强校验器且无预设哈希，多点抽样核对（`<= 512 KiB`）并在界面提示核对文件哈希。
    SampledWeak,
    /// 用户显式请求的严格全量复核：逐字节核对全部已落盘区间。
    StrictFull,
}

/// 调用 `verify_saved_ranges` 时的上游校验器上下文。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VerifyContext<'a> {
    pub expected_etag: Option<&'a str>,
    pub has_expected_checksum: bool,
    pub strict_full: bool,
}

/// 换源提交时已通过复核的一次性票据，避免紧随其后的启动预检重复拉取网络数据。
#[derive(Debug, Clone)]
pub(crate) struct VerifiedResumeTicket {
    pub url_digest: String,
    pub etag: Option<String>,
    pub length: Option<u64>,
    pub downloaded_bytes: u64,
    pub tier: VerifyTier,
    pub verified_at: std::time::Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangeCheck {
    Verified(VerifyTier),
    Changed,
    Html,
    NoRanges,
    SizeChanged { expected: u64, actual: Option<u64> },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ControlledClientKey {
    proxy_url: Option<String>,
    connect_timeout_ms: u64,
    insecure: bool,
}

static CONTROLLED_CLIENTS: OnceLock<Mutex<HashMap<ControlledClientKey, reqwest::Client>>> =
    OnceLock::new();

/// 获取或复用无状态受控 `reqwest::Client`（不挂载全局 Cookie 提供器，Cookie 由单次请求的局部 `Jar` 显式注入），
/// 避免在 Windows 等平台上每次文件预检重复读取系统根证书库并得以复用 HTTP keep-alive 连接池。
fn controlled_client(source: &Source) -> Result<reqwest::Client, CoreError> {
    let connect_timeout_ms = source
        .http
        .timeouts
        .connect
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let cache_key = match &source.http.proxy {
        Proxy::Direct => Some(ControlledClientKey {
            proxy_url: None,
            connect_timeout_ms,
            insecure: source.http.insecure,
        }),
        Proxy::Url(url) => Some(ControlledClientKey {
            proxy_url: Some(url.as_str().to_owned()),
            connect_timeout_ms,
            insecure: source.http.insecure,
        }),
        Proxy::System => match hs_m3u8_core::system_proxy()? {
            None => Some(ControlledClientKey {
                proxy_url: None,
                connect_timeout_ms,
                insecure: source.http.insecure,
            }),
            Some(system) => {
                return build_controlled_client_raw(
                    source,
                    Some(reqwest::Proxy::custom(move |url| {
                        system.proxy_for(url).cloned()
                    })),
                );
            }
        },
    };

    let key = cache_key.expect("非动态系统代理分支均已构造缓存键");
    let cache = CONTROLLED_CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(existing) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(existing);
    }

    let reqwest_proxy = match &key.proxy_url {
        Some(raw) => Some(
            reqwest::Proxy::all(raw)
                .map_err(|e| CoreError::InvalidInput(format!("代理地址不可用：{e}")))?,
        ),
        None => None,
    };
    let built = build_controlled_client_raw(source, reqwest_proxy)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 16 {
        guard.clear();
    }
    guard.insert(key, built.clone());
    Ok(built)
}

fn build_controlled_client_raw(
    source: &Source,
    proxy: Option<reqwest::Proxy>,
) -> Result<reqwest::Client, CoreError> {
    let builder = reqwest::Client::builder()
        .referer(false)
        .connect_timeout(source.http.timeouts.connect)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .redirect(reqwest::redirect::Policy::none())
        .tls_danger_accept_invalid_certs(source.http.insecure);
    let builder = match proxy {
        Some(p) => builder.proxy(p),
        None => builder.no_proxy(),
    };
    builder
        .build()
        .map_err(|e| CoreError::HttpClientInit(e.to_string()))
}

fn map_reqwest_error(url: &Url, err: reqwest::Error) -> CoreError {
    let kind = if err.is_timeout() {
        HttpErrorKind::Timeout
    } else if err.is_connect() {
        HttpErrorKind::Connect(err.without_url().to_string())
    } else {
        HttpErrorKind::Transport(err.without_url().to_string())
    };
    CoreError::Http {
        url: Box::new(url.clone()),
        kind,
        retry_after: None,
    }
}

async fn send_controlled_get_once(
    source: &Source,
    scoped_cookies: Option<&crate::browser::ScopedCookieStore>,
    range: Option<(u64, u64)>,
    if_range: Option<&str>,
    navigate: bool,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, CoreError> {
    let fallback_jar = scoped_cookies.is_none().then(|| {
        let jar = reqwest::cookie::Jar::default();
        let cookie_attrs = if source.url.scheme() == "https" {
            "Path=/; Secure"
        } else {
            "Path=/"
        };
        for (name, value) in &source.http.headers {
            if name.eq_ignore_ascii_case("cookie") {
                for raw_pair in value.split(';') {
                    let pair = raw_pair.trim();
                    if !pair.is_empty() && pair.contains('=') {
                        jar.add_cookie_str(&format!("{pair}; {cookie_attrs}"), &source.url);
                    }
                }
            }
        }
        jar
    });

    let client = controlled_client(source)?;
    let initial_url = source.url.clone();
    let initial_origin = initial_url.origin();
    let mut current_url = initial_url.clone();

    let mut effective_headers = source.http.headers.clone();
    if navigate {
        add_navigating_headers(&initial_url, &mut effective_headers);
    }

    for hop in 0..=MAX_CONTROLLED_REDIRECTS {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let mut req = client.get(current_url.as_str());
        req = req.header(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        if !has_user_agent_header(&effective_headers) {
            req = req.header(reqwest::header::USER_AGENT, DEFAULT_UA);
        }
        let same_origin = current_url.origin() == initial_origin;
        for (name, value) in &effective_headers {
            if name.eq_ignore_ascii_case("cookie")
                || name.eq_ignore_ascii_case("accept-encoding")
                || name.eq_ignore_ascii_case("range")
                || name.eq_ignore_ascii_case("if-range")
            {
                continue;
            }
            if !same_origin && crate::browser::is_sensitive_header_name(name) {
                continue;
            }
            let h_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| CoreError::InvalidInput(format!("非法请求头名：{name}")))?;
            let h_val = HeaderValue::from_str(value)
                .map_err(|_| CoreError::InvalidInput(format!("非法请求头值：{name}")))?;
            req = req.header(h_name, h_val);
        }
        let cookie_val = match scoped_cookies {
            Some(store) => store.cookie_header_value(&current_url),
            None => fallback_jar
                .as_ref()
                .and_then(|jar| jar.cookies(&current_url)),
        };
        if let Some(cookie_val) = cookie_val {
            req = req.header(COOKIE, cookie_val);
        }
        if let Some((start, end_inclusive)) = range {
            let range_val = format!("bytes={start}-{end_inclusive}");
            let h_val =
                HeaderValue::from_str(&range_val).expect("ASCII 字节范围请求头构造不会失败");
            req = req.header(RANGE, h_val);
            if let Some(validator) = if_range
                && let Ok(if_range_val) = HeaderValue::from_bytes(validator.as_bytes())
            {
                req = req.header(IF_RANGE, if_range_val);
            }
        }

        let send_fut = tokio::time::timeout(source.http.timeouts.request, req.send());
        let sent = cancel
            .run_until_cancelled(send_fut)
            .await
            .ok_or(CoreError::Cancelled)?;
        let resp = match sent {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => return Err(map_reqwest_error(&current_url, err)),
            Err(_) => {
                return Err(CoreError::Http {
                    url: Box::new(current_url),
                    kind: HttpErrorKind::Timeout,
                    retry_after: None,
                });
            }
        };

        let code = resp.status().as_u16();
        if matches!(code, 301 | 302 | 303 | 307 | 308) {
            let mut set_cookies = resp.headers().get_all(SET_COOKIE).iter();
            match scoped_cookies {
                Some(store) => store.absorb_set_cookies(&current_url, &mut set_cookies),
                None => {
                    if let Some(jar) = &fallback_jar {
                        jar.set_cookies(&mut set_cookies, &current_url);
                    }
                }
            }
            if hop == MAX_CONTROLLED_REDIRECTS {
                return Err(CoreError::Http {
                    url: Box::new(current_url),
                    kind: HttpErrorKind::Redirect("重定向次数超过 10 次".to_owned()),
                    retry_after: None,
                });
            }
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(CoreError::Http {
                    url: Box::new(current_url),
                    kind: HttpErrorKind::Redirect("重定向响应缺少 Location 头".to_owned()),
                    retry_after: None,
                });
            };
            let next_url = current_url.join(loc).map_err(|e| CoreError::Http {
                url: Box::new(current_url.clone()),
                kind: HttpErrorKind::Redirect(format!("Location 地址无效：{e}")),
                retry_after: None,
            })?;
            if !matches!(next_url.scheme(), "http" | "https") {
                return Err(CoreError::Http {
                    url: Box::new(current_url),
                    kind: HttpErrorKind::Redirect(format!(
                        "不允许重定向到协议 {}",
                        next_url.scheme()
                    )),
                    retry_after: None,
                });
            }
            current_url = next_url;
            continue;
        }
        return Ok(resp);
    }
    unreachable!("上方循环已在超限时返回 Redirect 错误")
}

async fn send_controlled_get(
    source: &Source,
    scoped_cookies: Option<&crate::browser::ScopedCookieStore>,
    range: Option<(u64, u64)>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, CoreError> {
    send_controlled_get_with_if_range(source, scoped_cookies, range, None, cancel).await
}

async fn send_controlled_get_with_if_range(
    source: &Source,
    scoped_cookies: Option<&crate::browser::ScopedCookieStore>,
    range: Option<(u64, u64)>,
    if_range: Option<&str>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, CoreError> {
    let can_retry_406 = !has_accept_header(&source.http.headers);
    let resp =
        send_controlled_get_once(source, scoped_cookies, range, if_range, false, cancel).await?;
    if resp.status().as_u16() == 406 && can_retry_406 {
        drop(resp);
        return send_controlled_get_once(source, scoped_cookies, range, if_range, true, cancel)
            .await;
    }
    Ok(resp)
}

/// 从流式响应中至多读取前 `max_bytes` 字节后立即丢弃连接（不下载后续主体）。
async fn read_stream_prefix(
    mut resp: reqwest::Response,
    url: &Url,
    max_bytes: usize,
    idle_timeout: Duration,
    limits: Option<(&SpeedLimit, &SpeedLimit)>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, CoreError> {
    let mut out = Vec::with_capacity(max_bytes.min(HTML_SNIFF_STREAM_BYTES));
    while out.len() < max_bytes {
        let next = cancel
            .run_until_cancelled(tokio::time::timeout(idle_timeout, resp.chunk()))
            .await
            .ok_or(CoreError::Cancelled)?;
        match next {
            Ok(Ok(Some(chunk))) => {
                let remain = max_bytes - out.len();
                let take = chunk.len().min(remain);
                if let Some((global, task)) = limits {
                    cancel
                        .run_until_cancelled(global.throttle(task, take))
                        .await
                        .ok_or(CoreError::Cancelled)?;
                }
                out.extend_from_slice(&chunk[..take]);
                if out.len() >= max_bytes {
                    break;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(err)) => return Err(map_reqwest_error(url, err)),
            Err(_) => {
                return Err(CoreError::Http {
                    url: Box::new(url.clone()),
                    kind: HttpErrorKind::Timeout,
                    retry_after: None,
                });
            }
        }
    }
    Ok(out)
}

/// 解析 HTTP `Content-Range: bytes <start>-<end>/<total|*>` 响应头。
fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = raw.trim();
    let rest = trimmed
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("bytes"))
        .and_then(|_| trimmed.get(5..))?
        .trim_start();
    let (span, total_part) = rest.split_once('/')?;
    let (start_str, end_str) = span.trim().split_once('-')?;
    let start: u64 = start_str.trim().parse().ok()?;
    let end: u64 = end_str.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = match total_part.trim() {
        "*" => None,
        n => Some(n.parse().ok()?),
    };
    Some((start, end, total))
}

/// 预览与媒体信息探测复用直链的代理、请求头与重定向规则，只读指定范围。
pub(crate) async fn media_bytes(
    source: &Source,
    info: &FileInfo,
    start: u64,
    limit: usize,
) -> Result<Vec<u8>, CoreError> {
    let changed = || CoreError::NotExpected {
        url: Box::new(source.url.clone()),
    };
    let end = start
        .checked_add(limit as u64)
        .ok_or_else(changed)?
        .min(info.length.unwrap_or(u64::MAX));
    if start >= end || (start != 0 && !info.accepts_ranges) {
        return Err(changed());
    }
    let cancel = CancellationToken::new();
    let response = send_controlled_get(
        source,
        None,
        info.accepts_ranges.then_some((start, end - 1)),
        &cancel,
    )
    .await?;
    let header = |key| response.headers().get(key).and_then(|v| v.to_str().ok());
    if let Some(etag) = strong_etag(info.etag.as_deref())
        && header(reqwest::header::ETAG).is_some_and(|current| current != etag)
    {
        return Err(changed());
    }
    let mut wanted = end - start;
    match response.status().as_u16() {
        200 if start == 0
            && !response
                .content_length()
                .zip(info.length)
                .is_some_and(|(a, b)| a != b) => {}
        206 => {
            let (first, last, total) = header(CONTENT_RANGE)
                .and_then(parse_content_range)
                .ok_or_else(changed)?;
            if first != start || last >= end || total.zip(info.length).is_some_and(|(a, b)| a != b)
            {
                return Err(changed());
            }
            wanted = last - first + 1;
        }
        200 => return Err(changed()),
        code => {
            return Err(CoreError::Http {
                url: Box::new(source.url.clone()),
                kind: HttpErrorKind::Status(code),
                retry_after: None,
            });
        }
    }
    let bytes = read_stream_prefix(
        response,
        &source.url,
        wanted as usize,
        source.http.timeouts.read_idle,
        None,
        &cancel,
    )
    .await?;
    if bytes.is_empty() || (info.length.is_some() && bytes.len() as u64 != wanted) {
        return Err(changed());
    }
    Ok(bytes)
}

/// 对缺失或泛化 MIME 的响应执行流式首部嗅探（至多读取前 `4 KiB` 即关闭连接，不限总响应长度），
/// 拦截未声明 `text/html` 的任意大小或 `Transfer-Encoding: chunked` HTML 登录页/拦截页。
pub(crate) async fn sniff_ambiguous_html(
    source: &Source,
    scoped_cookies: Option<&crate::browser::ScopedCookieStore>,
    info: &FileInfo,
    cancel: &CancellationToken,
) -> Result<bool, CoreError> {
    if info.length == Some(0) {
        return Ok(false);
    }
    let range = info.accepts_ranges.then(|| {
        let end = info
            .length
            .map_or((HTML_SNIFF_STREAM_BYTES - 1) as u64, |len| {
                len.saturating_sub(1)
                    .min((HTML_SNIFF_STREAM_BYTES - 1) as u64)
            });
        (0, end)
    });
    let mut resp = send_controlled_get(source, scoped_cookies, range, cancel).await?;
    let mut code = resp.status().as_u16();
    if range.is_some() && matches!(code, 400 | 416 | 501) {
        drop(resp);
        resp = send_controlled_get(source, scoped_cookies, None, cancel).await?;
        code = resp.status().as_u16();
    }
    if !matches!(code, 200 | 206) {
        return Err(CoreError::Http {
            url: Box::new(source.url.clone()),
            kind: HttpErrorKind::Status(code),
            retry_after: None,
        });
    }
    let prefix = read_stream_prefix(
        resp,
        &source.url,
        HTML_SNIFF_STREAM_BYTES,
        source.http.timeouts.read_idle,
        None,
        cancel,
    )
    .await?;
    Ok(looks_like_html_bytes(&prefix))
}

/// 按校验器强度决定本次续传/换源复核所采用的级别。
fn determine_verify_tier(
    local: &LocalFileState,
    source: &Source,
    info: &FileInfo,
    ctx: VerifyContext<'_>,
) -> VerifyTier {
    if ctx.strict_full {
        return VerifyTier::StrictFull;
    }
    let same_url = local
        .url_digest
        .as_deref()
        .is_some_and(|recorded| recorded == sha256_hex(source.url.as_str()));
    let expected_strong = strong_etag(local.recorded_etag.as_deref().or(ctx.expected_etag));
    let actual_strong = strong_etag(info.etag.as_deref());
    let strong_etag_matched = matches!(
        (expected_strong, actual_strong),
        (Some(exp), Some(act)) if exp == act
    );
    if same_url && strong_etag_matched {
        VerifyTier::StrongSameUrl
    } else if strong_etag_matched || ctx.has_expected_checksum {
        VerifyTier::SampledStrong
    } else {
        VerifyTier::SampledWeak
    }
}

/// 将逻辑坐标 `[logical_start, logical_end)` 映射到 `ranges` 中的真实文件区间并追加到 `out`。
fn map_logical_window(
    ranges: &[Range<u64>],
    mut logical_start: u64,
    mut logical_end: u64,
    out: &mut Vec<Range<u64>>,
) {
    let mut cursor = 0u64;
    for r in ranges {
        let len = r.end.saturating_sub(r.start);
        let seg_end = cursor + len;
        if logical_start < seg_end && logical_end > cursor {
            let take_start = logical_start.max(cursor) - cursor;
            let take_end = logical_end.min(seg_end) - cursor;
            let real = (r.start + take_start)..(r.start + take_end);
            if !real.is_empty() {
                if let Some(prev) = out.last_mut()
                    && prev.end >= real.start
                {
                    prev.end = prev.end.max(real.end);
                } else {
                    out.push(real);
                }
            }
            logical_start = seg_end;
            if logical_start >= logical_end {
                break;
            }
        }
        cursor = seg_end;
    }
    let _ = &mut logical_end;
}

/// 在已落盘的 `ranges` 中构造最多 `max_windows` 个、每窗不超过 `window_bytes` 的抽样核对区间：
/// - 已下载总字节不超过 `max_windows * window_bytes` 时全覆盖；
/// - 超出上限时在逻辑已下字节空间均匀布点（必含首窗与尾窗），不触碰稀疏空洞。
fn build_sample_windows(
    ranges: &[Range<u64>],
    window_bytes: u64,
    max_windows: usize,
) -> Vec<Range<u64>> {
    if ranges.is_empty() || window_bytes == 0 || max_windows == 0 {
        return Vec::new();
    }
    let total_saved: u64 = ranges.iter().map(|r| r.end.saturating_sub(r.start)).sum();
    if total_saved == 0 {
        return Vec::new();
    }
    let budget = window_bytes.saturating_mul(max_windows as u64);
    if total_saved <= budget {
        let mut out = Vec::new();
        for r in ranges {
            let mut pos = r.start;
            while pos < r.end {
                let end = pos.saturating_add(window_bytes).min(r.end);
                out.push(pos..end);
                pos = end;
            }
        }
        return out;
    }
    let mut out = Vec::new();
    let max_start = total_saved.saturating_sub(window_bytes);
    let slots = max_windows as u64;
    for i in 0..slots {
        let logical_start = if slots <= 1 {
            0
        } else if i + 1 == slots {
            max_start
        } else {
            ((u128::from(max_start) * u128::from(i)) / u128::from(slots - 1)) as u64
        };
        let logical_end = logical_start.saturating_add(window_bytes).min(total_saved);
        map_logical_window(ranges, logical_start, logical_end, &mut out);
    }
    out
}

/// `verify_saved_ranges` 的调用选项，避免长参数列表并保持校验器上下文与限速通道语义清晰。
pub(crate) struct VerifyRequest<'a> {
    pub work_dir: &'a Path,
    pub local: &'a LocalFileState,
    pub source: &'a Source,
    pub scoped_cookies: Option<&'a crate::browser::ScopedCookieStore>,
    pub info: &'a FileInfo,
    pub ctx: VerifyContext<'a>,
    pub chunk_size: Option<NonZeroU64>,
    pub limits: (&'a SpeedLimit, &'a SpeedLimit),
    pub cancel: &'a CancellationToken,
}

/// 按校验器强度分级核对已落盘数据，不读取稀疏文件中未下载的空洞：
/// - 一级（同 URL + 强 ETag 一致）：校验本地各区间尾块可读，并对末区间尾部 `<= 64 KiB` 发 1 次 `If-Range` 请求；
/// - 二级（跨地址强 ETag 一致或有预设哈希）：首/中/尾及内部锚点轻量抽样（`<= 512 KiB`）；
/// - 三级（无强校验器且无预设哈希）：多点抽样核对（`<= 512 KiB`），由调用方提示用户完成后核对哈希。
pub(crate) async fn verify_saved_ranges(req: VerifyRequest<'_>) -> Result<RangeCheck, CoreError> {
    let VerifyRequest {
        work_dir,
        local,
        source,
        scoped_cookies,
        info,
        ctx,
        chunk_size,
        limits,
        cancel,
    } = req;
    let Some(last) = local.ranges.last() else {
        return Ok(RangeCheck::Verified(VerifyTier::StrongSameUrl));
    };
    let Some(total) = info.length.filter(|&len| len >= last.end) else {
        return Ok(RangeCheck::SizeChanged {
            expected: local.recorded_length.unwrap_or(last.end),
            actual: info.length,
        });
    };
    let tier = determine_verify_tier(local, source, info, ctx);
    let path = work_dir.join("data");
    let input = path.clone();
    let disk = |cause| CoreError::Io {
        action: "读取已下载的文件区间",
        path: path.clone(),
        cause,
    };
    let handle = tokio::task::spawn_blocking(move || {
        let file = open_no_follow(&input)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("下载数据不是普通文件"));
        }
        Ok(file)
    })
    .await
    .expect("打开已下载文件的任务不会 panic")
    .map_err(disk)?;
    let mut data = tokio::fs::File::from_std(handle);
    let mut saved = Vec::new();
    let etag = strong_etag(info.etag.as_deref());
    let window = if tier == VerifyTier::StrictFull {
        chunk_size.map_or(FULL_VERIFY_WINDOW_BYTES, |size| {
            size.get().min(FULL_VERIFY_WINDOW_BYTES)
        })
    } else {
        chunk_size.map_or(SAMPLE_WINDOW_BYTES, |size| {
            size.get().min(SAMPLE_WINDOW_BYTES)
        })
    };

    let windows: Vec<Range<u64>> = if tier == VerifyTier::StrictFull {
        local.ranges.clone()
    } else if tier == VerifyTier::StrongSameUrl {
        // 一级：先确认所有已写连续区间的本地尾块完整可读，再仅对最后一个区间的末尾 <= 64 KiB 发起 1 次 If-Range 校验。
        for r in &local.ranges {
            let tail_len = (r.end - r.start).min(window);
            let tail_start = r.end - tail_len;
            data.seek(SeekFrom::Start(tail_start)).await.map_err(disk)?;
            saved.resize(tail_len as usize, 0);
            data.read_exact(&mut saved).await.map_err(disk)?;
        }
        let tail_len = (last.end - last.start).min(window);
        std::iter::once((last.end - tail_len)..last.end).collect()
    } else {
        build_sample_windows(&local.ranges, window, MAX_SAMPLE_WINDOWS)
    };
    let if_range = (tier == VerifyTier::StrongSameUrl)
        .then_some(etag)
        .flatten();

    for range in windows {
        let mut start = range.start;
        data.seek(SeekFrom::Start(start)).await.map_err(disk)?;
        while start < range.end {
            let end = start + (range.end - start).min(window) - 1;
            let resp = send_controlled_get_with_if_range(
                source,
                scoped_cookies,
                Some((start, end)),
                if_range,
                cancel,
            )
            .await?;
            let status = resp.status().as_u16();
            if !matches!(status, 200 | 206) {
                return Err(CoreError::Http {
                    url: Box::new(source.url.clone()),
                    kind: HttpErrorKind::Status(status),
                    retry_after: None,
                });
            }
            let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok());
            if !info.content_type.as_deref().is_some_and(is_html_mime)
                && header(reqwest::header::CONTENT_TYPE).is_some_and(is_html_mime)
            {
                return Ok(RangeCheck::Html);
            }
            if status == 200 {
                let head = read_stream_prefix(
                    resp,
                    &source.url,
                    HTML_SNIFF_STREAM_BYTES,
                    source.http.timeouts.read_idle,
                    Some(limits),
                    cancel,
                )
                .await?;
                return Ok(if looks_like_html_bytes(&head) {
                    RangeCheck::Html
                } else if if_range.is_some() {
                    // RFC 9110 §13.1.5: If-Range 条件未满足时服务器回 200 整文件，表明资源已变化。
                    RangeCheck::Changed
                } else {
                    RangeCheck::NoRanges
                });
            }
            let Some((first, last, actual)) = header(CONTENT_RANGE).and_then(parse_content_range)
            else {
                return Ok(RangeCheck::NoRanges);
            };
            if actual != Some(total) {
                return Ok(RangeCheck::SizeChanged {
                    expected: total,
                    actual,
                });
            }
            if first != start || last > end {
                return Ok(RangeCheck::NoRanges);
            }
            // 服务器可限制单次响应长度，下一次请求紧接实际返回区间。
            let len = last - first + 1;
            if etag.is_some_and(|expected| {
                header(reqwest::header::ETAG).is_some_and(|new| new != expected)
            }) || (etag.is_none()
                && info.last_modified.as_deref().is_some_and(|expected| {
                    header(reqwest::header::LAST_MODIFIED).is_some_and(|new| new != expected)
                }))
            {
                return Ok(RangeCheck::Changed);
            }
            let remote = read_stream_prefix(
                resp,
                &source.url,
                len as usize + 1,
                source.http.timeouts.read_idle,
                Some(limits),
                cancel,
            )
            .await?;
            if remote.len() != len as usize {
                return Err(CoreError::Incomplete {
                    url: Box::new(source.url.clone()),
                });
            }
            saved.resize(remote.len(), 0);
            data.read_exact(&mut saved).await.map_err(disk)?;
            if saved != remote {
                return Ok(RangeCheck::Changed);
            }
            start += len;
        }
    }
    Ok(RangeCheck::Verified(tier))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum HlsVerifyTarget {
    LocalHls,
    Merged(hs_m3u8_core::remux::Container),
}

/// 在不修改原 `work_dir` 与数据库的前提下，使用轻量硬链接克隆目录经 `hs_m3u8_core::Engine` 实测复核
/// 已落盘分片（涵盖明文 HLS、AES-128 加密 HLS、ByteRange HLS、fMP4 及直链 DASH）与新来源字节是否一致。
pub(crate) async fn verify_hls_workdir_segments(
    engine: &Engine,
    work_dir: &Path,
    source: &Source,
    audio_only: bool,
    clip: Option<crate::ClipRange>,
    verify_target: HlsVerifyTarget,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    let expected_digest = sha256_hex(source.url.as_str());
    let work_dir_owned = work_dir.to_path_buf();
    let scratch_parent = work_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let scratch = tempfile::tempdir_in(&scratch_parent).map_err(|cause| CoreError::Io {
        action: "创建流媒体分片校验目录",
        path: scratch_parent,
        cause,
    })?;
    let scratch_root = scratch.path();
    let scratch_for_worker = scratch_root.to_owned();

    let has_segments = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let job_path = work_dir_owned.join("job.json");
        if !job_path.try_exists()? {
            return Ok(false);
        }
        let tracks_src = work_dir_owned.join("tracks");
        if !tracks_src.try_exists()? {
            return Ok(false);
        }
        let job_bytes = fs::read(&job_path)?;
        let mut job_val: Value = serde_json::from_slice(&job_bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let Some(obj) = job_val.as_object_mut() else {
            return Ok(false);
        };
        // 强制置入相异的占位 url_digest，确保即使同 URL 更换 Cookie 也触发核心 `verify_completed` 并在通过后改写 `adopt_record`
        obj.insert("url_digest".to_owned(), Value::String("0".repeat(64)));

        let probe_work = scratch_for_worker.join("probe.hsdl");
        fs::create_dir_all(probe_work.join("tracks"))?;
        let mut linked_any_seg = false;
        for track_entry in fs::read_dir(&tracks_src)? {
            let track_entry = track_entry?;
            if !track_entry.file_type()?.is_dir() {
                continue;
            }
            let dst_track = probe_work.join("tracks").join(track_entry.file_name());
            fs::create_dir_all(&dst_track)?;
            let mut segs: Vec<(u64, PathBuf, std::ffi::OsString)> = Vec::new();
            for file_entry in fs::read_dir(track_entry.path())? {
                let file_entry = file_entry?;
                let meta = file_entry.metadata()?;
                if !meta.is_file() {
                    continue;
                }
                let name = file_entry.file_name();
                let name_lossy = name.to_string_lossy();
                if name_lossy.starts_with("init-") && name_lossy.ends_with(".mp4") {
                    link_or_copy(&file_entry.path(), &dst_track.join(&name))?;
                } else if name_lossy.ends_with(".seg") {
                    segs.push((meta.len(), file_entry.path(), name));
                }
            }
            segs.sort_by_key(|(len, _, _)| Reverse(*len));
            for (_, src_seg, name) in segs.into_iter().take(2) {
                link_or_copy(&src_seg, &dst_track.join(name))?;
                linked_any_seg = true;
            }
        }
        if !linked_any_seg {
            return Ok(false);
        }
        fs::write(
            probe_work.join("job.json"),
            serde_json::to_vec(&job_val).expect("序列化 job.json 不会失败"),
        )?;
        Ok(true)
    })
    .await
    .expect("构造流媒体分片校验目录不会 panic")
    .map_err(|e| CoreError::Io {
        action: "准备流媒体分片校验目录",
        path: work_dir.to_path_buf(),
        cause: e,
    })?;

    if !has_segments {
        return Ok(());
    }
    let probe_work = scratch_root.join("probe.hsdl");
    let probe_job_json = probe_work.join("job.json");
    let target = match verify_target {
        HlsVerifyTarget::LocalHls => Target::Hls(scratch_root.join("probe_hls")),
        HlsVerifyTarget::Merged(container) => Target::File(MergedFile {
            path: scratch_root.join("probe.out"),
            container,
        }),
    };

    let mut out_opts = OutputOptions::new(target);
    out_opts.work_dir = Some(probe_work);
    out_opts.overwrite = true;
    let mut req = JobRequest::new(source.clone(), out_opts);
    req.audio_only = audio_only;
    req.clip = clip.map(Into::into);

    let job = engine.start(req)?;
    let control = job.control();
    let waiting = job.wait();
    tokio::pin!(waiting);

    let mut poll = tokio::time::interval(Duration::from_millis(15));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            res = &mut waiting => {
                if hls_probe_adopted(&probe_job_json, &expected_digest) {
                    return Ok(());
                }
                return res.map(|_| ());
            }
            () = cancel.cancelled() => {
                control.cancel();
                let _ = waiting.await;
                return Err(CoreError::Cancelled);
            }
            _ = poll.tick() => {
                if hls_probe_adopted(&probe_job_json, &expected_digest) {
                    control.cancel();
                    let _ = waiting.await;
                    return Ok(());
                }
            }
        }
    }
}

fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => fs::copy(src, dst).map(|_| ()),
    }
}

fn hls_probe_adopted(job_json_path: &Path, expected_digest: &str) -> bool {
    let Ok(bytes) = fs::read(job_json_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    val.get("url_digest").and_then(Value::as_str) == Some(expected_digest)
}

pub(crate) fn has_accept_header(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("accept"))
}

pub(crate) fn has_user_agent_header(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
}

/// 按核心库 `navigating()` 的规则补齐网页导航请求头（不覆盖调用方已显式提供的同名头与 User-Agent）。
pub(crate) fn add_navigating_headers(url: &Url, headers: &mut Vec<(String, String)>) {
    if has_header(headers, "user-agent") {
        return;
    }
    if !has_header(headers, "upgrade-insecure-requests") {
        headers.push(("Upgrade-Insecure-Requests".to_owned(), "1".to_owned()));
    }
    if !has_header(headers, "accept") {
        headers.push(("Accept".to_owned(), NAVIGATING_ACCEPT.to_owned()));
    }
    let has_sec_fetch = headers.iter().any(|(n, _)| {
        n.get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("sec-fetch-"))
    });
    if url.scheme() == "https" && !has_header(headers, "referer") && !has_sec_fetch {
        headers.extend([
            ("Sec-Fetch-Site".to_owned(), "none".to_owned()),
            ("Sec-Fetch-Mode".to_owned(), "navigate".to_owned()),
            ("Sec-Fetch-User".to_owned(), "?1".to_owned()),
            ("Sec-Fetch-Dest".to_owned(), "document".to_owned()),
        ]);
    }
}

/// `preflight_and_start_file` 的校验选项。
pub(crate) struct PreflightOptions<'a> {
    pub expect_non_html: bool,
    pub verify_ctx: VerifyContext<'a>,
    pub ticket: Option<&'a VerifiedResumeTicket>,
    pub scoped_cookies: Option<&'a crate::browser::ScopedCookieStore>,
}

/// 在文件下载或续传正式启动前执行防 HTML 登录页/错误页伪装预检（同时支持 `406` 网页导航请求头自动回退）。
/// - 若上游已变成 HTML 页面、播放列表或不再支持断点续传（`downloaded_bytes > 0 && !accepts_ranges`），立即返回 `CoreError::NotExpected`；
/// - 续传前按校验器强度分级核对已下载区间；若刚在换源流程中通过复核且票据在有效期内且状态一致，免去重复校验。
pub(crate) async fn preflight_and_start_file<G: AsRef<SpeedLimit>>(
    engine: &Engine,
    mut request: FileRequest,
    work_dir: &Path,
    options: PreflightOptions<'_>,
    enter_relay: impl FnOnce() -> G,
    speed: &watch::Receiver<Option<NonZeroU64>>,
    cancel: &CancellationToken,
) -> Result<(Job<FileOutput, FileProgress>, Option<VerifyTier>), CoreError> {
    let PreflightOptions {
        expect_non_html,
        verify_ctx,
        ticket,
        scoped_cookies,
    } = options;
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let work_dir_buf = work_dir.to_path_buf();
    let local = tokio::task::spawn_blocking(move || read_local_file_state(&work_dir_buf))
        .await
        .expect("读取任务目录状态不会 panic")
        .map_err(CoreError::InvalidInput)?;

    let known_len = local
        .recorded_length
        .or_else(|| request.expected.as_ref().and_then(|e| e.length));

    let identified = identify_detecting_406(engine, &mut request.source, cancel).await?;
    let not_expected = || CoreError::NotExpected {
        url: Box::new(request.source.url.clone()),
    };
    let mut verified_tier: Option<VerifyTier> = None;

    match identified {
        Resource::Page { .. } if expect_non_html => return Err(not_expected()),
        Resource::Page { .. } => {}
        Resource::Playlist(_) => return Err(not_expected()),
        Resource::File(info) => {
            if expect_non_html && info.content_type.as_deref().is_some_and(is_html_mime) {
                return Err(not_expected());
            }
            if local.downloaded_bytes > 0 && !info.accepts_ranges {
                return Err(not_expected());
            }
            if expect_non_html
                && is_ambiguous_mime(info.content_type.as_deref())
                && sniff_ambiguous_html(&request.source, scoped_cookies, &info, cancel).await?
            {
                return Err(not_expected());
            }
            if !local.has_record
                && let Some(expected_len) = known_len
                && info.length != Some(expected_len)
            {
                return Err(not_expected());
            }
            let current_url_digest = sha256_hex(request.source.url.as_str());
            // 网页解析器的格式编号只标识选档，核对通过后才能将记录交给新地址。
            let adopt = request.expected.is_none()
                && local.has_record
                && (local.has_identity
                    || local.url_digest.as_deref() != Some(current_url_digest.as_str()));
            if adopt || local.downloaded_bytes > 0 {
                let changed = || CoreError::WorkDir {
                    path: work_dir.to_owned(),
                    problem: WorkDirProblem::FileChanged,
                };
                if local
                    .recorded_length
                    .is_some_and(|len| Some(len) != info.length)
                {
                    return Err(changed());
                }
                let ticket_matches = !adopt
                    && ticket.is_some_and(|t| {
                        t.verified_at.elapsed() <= VERIFIED_RESUME_TTL
                            && t.url_digest == current_url_digest
                            && t.length == info.length
                            && t.etag == info.etag
                            && t.downloaded_bytes == local.downloaded_bytes
                    });
                if !ticket_matches {
                    let matching = {
                        let relay = enter_relay();
                        let mut speed = speed.clone();
                        let task = SpeedLimit::new(*speed.borrow_and_update());
                        let checking = verify_saved_ranges(VerifyRequest {
                            work_dir,
                            local: &local,
                            source: &request.source,
                            scoped_cookies,
                            info: &info,
                            ctx: verify_ctx,
                            chunk_size: request.chunk_size,
                            limits: (relay.as_ref(), &task),
                            cancel,
                        });
                        tokio::pin!(checking);
                        loop {
                            tokio::select! {
                                result = &mut checking => break result?,
                                Ok(()) = speed.changed() => task.set(*speed.borrow_and_update()),
                            }
                        }
                    };
                    match matching {
                        RangeCheck::Verified(tier) => {
                            if local.downloaded_bytes > 0 {
                                verified_tier = Some(tier);
                            }
                        }
                        _ => return Err(changed()),
                    }
                }
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if adopt {
                    let dir = work_dir.to_owned();
                    let url = request.source.url.clone();
                    let etag = info.etag.clone();
                    let modified = info.last_modified.clone();
                    tokio::task::spawn_blocking(move || {
                        rewrite_file_workdir_source(
                            &dir,
                            &url,
                            etag.as_deref(),
                            modified.as_deref(),
                        )
                    })
                    .await
                    .expect("更新分轨下载记录不会 panic")
                    .map_err(CoreError::InvalidInput)?
                    .ok_or_else(|| CoreError::InvalidInput("分轨下载记录已丢失".to_owned()))?;
                }
            }
            if request.expected.is_none() {
                request.expected = Some((&info).into());
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    request.speed_limit = *speed.borrow();
    engine.start_file(request).map(|job| (job, verified_tier))
}

/// 探测来源并识别是否需要补上 406 网页导航 `Accept` 头：若普通请求返回 406 而导航头成功，则将导航头保留到 `source.http.headers`。
pub(crate) async fn identify_detecting_406(
    engine: &Engine,
    source: &mut Source,
    cancel: &CancellationToken,
) -> Result<Resource, CoreError> {
    if !has_accept_header(&source.http.headers) && !has_user_agent_header(&source.http.headers) {
        let mut raw_probe = source.clone();
        raw_probe
            .http
            .headers
            .push(("Accept".to_owned(), "*/*".to_owned()));
        let first = cancel
            .run_until_cancelled(engine.identify(&raw_probe))
            .await
            .ok_or(CoreError::Cancelled)?;
        match first {
            Ok(resource) => return Ok(resource),
            Err(CoreError::Http {
                kind: HttpErrorKind::Status(406),
                ..
            }) => {
                let url = source.url.clone();
                add_navigating_headers(&url, &mut source.http.headers);
            }
            Err(other) => return Err(other),
        }
    }
    cancel
        .run_until_cancelled(engine.identify(source))
        .await
        .ok_or(CoreError::Cancelled)?
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn html_detection_covers_mime_and_body_signatures() {
        assert!(is_html_mime("text/html; charset=utf-8"));
        assert!(is_html_mime("Application/XHTML+XML"));
        assert!(!is_html_mime("application/zip"));

        assert!(is_html_expected(Path::new("/tmp/page.html"), None));
        assert!(is_html_expected(
            Path::new("/tmp/page.bin"),
            Some("text/html; charset=utf-8")
        ));
        assert!(!is_html_expected(
            Path::new("/tmp/archive.zip"),
            Some("application/zip")
        ));

        assert!(looks_like_html_bytes(
            b"  \n<!DOCTYPE html><html><body>Login</body></html>"
        ));
        assert!(looks_like_html_bytes(b"\xEF\xBB\xBF<HTML lang=\"en\">"));
        assert!(looks_like_html_bytes(
            b"<?xml version=\"1.0\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\">"
        ));
        assert!(!looks_like_html_bytes(b"PK\x03\x04\x14\x00\x00\x00"));
        assert!(!looks_like_html_bytes(b"\x00\x00\x00\x18ftypmp42"));
    }

    #[test]
    fn strong_etag_and_content_range_parsing_enforce_strict_bounds() {
        assert_eq!(strong_etag(Some("\"abc123\"")), Some("\"abc123\""));
        assert_eq!(strong_etag(Some("W/\"abc123\"")), None);
        assert_eq!(strong_etag(Some("w/\"abc123\"")), None);
        assert_eq!(strong_etag(Some("   ")), None);
        assert_eq!(strong_etag(Some("v1")), None);
        assert_eq!(strong_etag(Some("\"one\", \"two\"")), None);
        assert_eq!(strong_etag(None), None);

        assert_eq!(
            parse_content_range("bytes 0-65535/42949672960"),
            Some((0, 65535, Some(42_949_672_960)))
        );
        assert_eq!(
            parse_content_range("BYTES 4096-8191/*"),
            Some((4096, 8191, None))
        );
        assert_eq!(parse_content_range("bytes 100-50/1000"), None);
        assert_eq!(parse_content_range("items 0-10/20"), None);
    }

    #[test]
    fn read_and_rewrite_local_workdir_preserves_ranges_and_updates_digest() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let old_url = Url::parse("https://cdn1.example.test/pack.zip?sig=old").unwrap();
        let new_url = Url::parse("https://cdn2.example.test/pack.zip?sig=new").unwrap();

        fs::write(
            dir.join("job.json"),
            serde_json::to_vec(&json!({
                "kind": "file",
                "format_version": 18,
                "url_digest": sha256_hex(old_url.as_str()),
                "length": 100_000u64,
                "etag": "\"v1\"",
                "last_modified": "Wed, 01 Apr 2026 00:00:00 GMT",
                "identity_digest": null,
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("ranges.json"),
            serde_json::to_vec(&json!({
                "format_version": 18,
                "ranges": [[0u64, 4096u64], [8192u64, 12288u64]],
            }))
            .unwrap(),
        )
        .unwrap();
        let mut payload = vec![0u8; 100_000];
        for (i, b) in payload[..4096].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        fs::write(dir.join("data"), &payload).unwrap();

        let state = read_local_file_state(&dir).unwrap();
        assert!(state.has_record);
        assert_eq!(state.recorded_length, Some(100_000));
        assert_eq!(state.downloaded_bytes, 8192);
        assert_eq!(state.ranges, [0..4096, 8192..12288]);

        let prev = rewrite_file_workdir_source(
            &dir,
            &new_url,
            Some("W/\"weak\""),
            Some("Thu, 02 Apr 2026 00:00:00 GMT"),
        )
        .unwrap()
        .expect("已有 job.json 时返回旧字节快照");
        let after = read_local_file_state(&dir).unwrap();
        assert_eq!(after.downloaded_bytes, 8192);
        assert_eq!(after.recorded_etag, None);
        assert_eq!(
            after.recorded_last_modified.as_deref(),
            Some("Thu, 02 Apr 2026 00:00:00 GMT")
        );
        let raw_job: Value =
            serde_json::from_slice(&fs::read(dir.join("job.json")).unwrap()).unwrap();
        assert_eq!(
            raw_job["url_digest"].as_str(),
            Some(sha256_hex(new_url.as_str()).as_str())
        );

        restore_file_workdir_job(&dir, &prev).unwrap();
        let restored: Value =
            serde_json::from_slice(&fs::read(dir.join("job.json")).unwrap()).unwrap();
        assert_eq!(
            restored["url_digest"].as_str(),
            Some(sha256_hex(old_url.as_str()).as_str())
        );
    }

    #[test]
    fn sample_windows_cover_small_files_completely_and_bound_large_sparse_files() {
        let small = [0..100_000, 120_000..200_000];
        let small_windows = build_sample_windows(&small, SAMPLE_WINDOW_BYTES, MAX_SAMPLE_WINDOWS);
        let small_total: u64 = small_windows.iter().map(|r| r.end - r.start).sum();
        assert_eq!(small_total, 180_000);
        assert!(small_windows.iter().all(|w| {
            small
                .iter()
                .any(|orig| w.start >= orig.start && w.end <= orig.end)
        }));

        // 含稀疏空洞的大文件（约 5 MiB 已落盘）
        let large = [0..(2 * 1024 * 1024), (3 * 1024 * 1024)..(6 * 1024 * 1024)];
        let large_windows = build_sample_windows(&large, SAMPLE_WINDOW_BYTES, MAX_SAMPLE_WINDOWS);
        let large_total: u64 = large_windows.iter().map(|r| r.end - r.start).sum();
        assert!(large_total <= SAMPLE_WINDOW_BYTES * MAX_SAMPLE_WINDOWS as u64);
        assert_eq!(large_windows.first().unwrap().start, 0);
        assert_eq!(large_windows.last().unwrap().end, 6 * 1024 * 1024);
        // 严禁落入 2 MiB..3 MiB 稀疏空洞
        assert!(large_windows.iter().all(|w| {
            large
                .iter()
                .any(|orig| w.start >= orig.start && w.end <= orig.end)
        }));
    }
}
