//! 浏览器扩展的通用模型、接管规则、敏感头剥离、三端 Native Messaging 自动注册与连接状态。
//!
//! 扩展与主程序通过 Native Messaging 通信：
//! - 清单 `"path"` 直接指向 `solen` 主程序二进制（不带命令行参数），由主程序入口识别浏览器传入的调用参数进入轻量
//!   无界面桥接模式，再通过仅本用户可读的本机 IPC 通道与运行中的 Solen 主实例通信。
//! - 接管规则保存在应用设置里，扩展经 Native Messaging 读取；私密窗口的敏感请求头不落盘。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Error;

/// Native Messaging 宿主名（Chrome / Edge / Firefox 共用，三端一致）。
pub const NATIVE_HOST_NAME: &str = "org.solenapp.solen";

/// Chromium（Chrome / Edge）固定扩展 ID（与独立仓库 `solen-app/extension/contract.json`
/// 及确定性 RSA 公钥保持一致，32 位 `a`–`p` 字符）。
pub const CHROMIUM_EXTENSION_ID: &str = "pmollacndcnpihhfnhlmakahlehhinhg";

/// Chrome 应用商店分配的正式上架扩展 ID（商店包要求移除 `manifest.json` 的 `key` 字段）。
pub const CHROME_WEB_STORE_EXTENSION_ID: &str = "coiiepkdgdmgpcjhcnlicfaankpkonli";

/// Microsoft Edge 加载项商店分配的正式上架扩展 CRX ID。
pub const EDGE_ADDONS_EXTENSION_ID: &str = "ohlknknbajjhbgeinagempjhnpmbpblb";

/// 桌面端内置允许通过 Native Messaging 连接的全部 Chromium 扩展 ID。
pub const BUILTIN_CHROMIUM_EXTENSION_IDS: [&str; 3] = [
    CHROMIUM_EXTENSION_ID,
    CHROME_WEB_STORE_EXTENSION_ID,
    EDGE_ADDONS_EXTENSION_ID,
];

/// Firefox 扩展固定 ID（`browser_specific_settings.gecko.id`）。
pub const FIREFOX_EXTENSION_ID: &str = "browser-extension@solenapp.org";

/// 本版应用要求的最低浏览器扩展版本号（低于此版本时界面提示升级）。
pub const MIN_EXTENSION_VERSION: &str = "0.7.1";

/// 默认自动接管的最小文件大小：2 MB（与设计稿 E2 一致，采用十进制 2_000_000 还是二进制 2 MiB？
/// 界面统一使用 1000 进制显示，2 MB = 2_000_000 字节；允许 0 表示不限制最小大小）。
pub const DEFAULT_MIN_SIZE_BYTES: u64 = 2_000_000;

/// 支持的浏览器种类（Chrome、Edge、Firefox 与 macOS Safari）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserKind {
    Chrome,
    Edge,
    Firefox,
    Safari,
}

impl BrowserKind {
    /// 全部支持的浏览器（按界面展示顺序）。
    pub const ALL: [BrowserKind; 4] = [
        BrowserKind::Chrome,
        BrowserKind::Edge,
        BrowserKind::Firefox,
        BrowserKind::Safari,
    ];

    /// 使用 Native Messaging 清单文件/注册表注册的浏览器。
    pub const NATIVE_MANIFEST_BROWSERS: [BrowserKind; 3] =
        [BrowserKind::Chrome, BrowserKind::Edge, BrowserKind::Firefox];

    /// 存储与协议中的小写编码。
    pub fn code(self) -> &'static str {
        match self {
            BrowserKind::Chrome => "chrome",
            BrowserKind::Edge => "edge",
            BrowserKind::Firefox => "firefox",
            BrowserKind::Safari => "safari",
        }
    }

    /// 按编码解析（不区分 ASCII 大小写）。
    pub fn parse(code: &str) -> Option<BrowserKind> {
        match code.trim().to_ascii_lowercase().as_str() {
            "chrome" => Some(BrowserKind::Chrome),
            "edge" => Some(BrowserKind::Edge),
            "firefox" => Some(BrowserKind::Firefox),
            "safari" => Some(BrowserKind::Safari),
            _ => None,
        }
    }

    /// 面向用户的浏览器名称（专有名词，三语一致）。
    pub fn display_name(self) -> &'static str {
        match self {
            BrowserKind::Chrome => "Chrome",
            BrowserKind::Edge => "Edge",
            BrowserKind::Firefox => "Firefox",
            BrowserKind::Safari => "Safari",
        }
    }

    /// 对应浏览器扩展商店安装页地址（Safari 扩展内置于 macOS 安装包，指向官网下载页）。
    pub fn store_url(self) -> &'static str {
        match self {
            BrowserKind::Chrome => "https://solenapp.org/extensions/chrome",
            BrowserKind::Edge => "https://solenapp.org/extensions/edge",
            BrowserKind::Firefox => "https://solenapp.org/extensions/firefox",
            BrowserKind::Safari => "https://solenapp.org/download",
        }
    }

    /// 是否使用 Chromium Native Messaging 清单格式（`allowed_origins`）。
    pub fn is_chromium(self) -> bool {
        matches!(self, BrowserKind::Chrome | BrowserKind::Edge)
    }

    /// 是否通过系统 Native Messaging 清单文件/注册表注册（Safari 通过 `.app/Contents/PlugIns/*.appex` 内置发现）。
    pub fn uses_native_messaging_manifest(self) -> bool {
        !matches!(self, BrowserKind::Safari)
    }
}

/// 浏览器扩展接管规则，保存在应用设置中，扩展经 Native Messaging 读取。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSettings {
    /// 是否自动接管浏览器发起的幂等 GET 下载
    pub auto_takeover: bool,
    /// 自动接管的最小文件大小（字节，0 表示不限；默认 2 MB）
    pub min_size_bytes: u64,
    /// 自动接管的文件扩展名列表（小写、无前导点、已去重）
    pub extensions: Vec<String>,
    /// 不接管的站点主机列表（小写、已去重；填 `example.com` 同时匹配 `*.example.com`）
    pub excluded_sites: Vec<String>,
}

impl BrowserSettings {
    /// 默认接管的文件扩展名列表。
    pub fn default_extensions() -> Vec<String> {
        [
            "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "dmg", "pkg", "exe", "msi", "deb",
            "rpm", "appimage", "iso", "img", "apk", "mp4", "mkv", "webm", "mov", "avi", "flv",
            "ts", "mp3", "m4a", "opus", "flac", "wav", "pdf", "epub",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    /// 规范化当前设置中的扩展名与站点列表（去空白、小写、去重，过滤空项）。
    pub fn normalized(&self) -> Result<BrowserSettings, Error> {
        let extensions = normalize_extensions(&self.extensions)?;
        let excluded_sites = normalize_excluded_sites(&self.excluded_sites)?;
        Ok(BrowserSettings {
            auto_takeover: self.auto_takeover,
            min_size_bytes: self.min_size_bytes,
            extensions,
            excluded_sites,
        })
    }

    /// 校验站点或下载链接是否在「不接管的网站」列表中。
    pub fn is_site_excluded(&self, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        self.excluded_sites.iter().any(|pattern| {
            host == *pattern
                || host
                    .strip_suffix(pattern.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
    }

    /// 判断给定的文件名或扩展名是否在接管列表中（列表为空时不按扩展名过滤，全部放行由其他条件决定）。
    pub fn matches_extension(&self, filename_or_ext: &str) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        let lower = filename_or_ext.trim().to_ascii_lowercase();
        let ext = lower
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .unwrap_or(lower.as_str());
        !ext.is_empty() && self.extensions.iter().any(|allowed| allowed == ext)
    }
}

impl Default for BrowserSettings {
    fn default() -> Self {
        BrowserSettings {
            auto_takeover: true,
            min_size_bytes: DEFAULT_MIN_SIZE_BYTES,
            extensions: BrowserSettings::default_extensions(),
            excluded_sites: Vec::new(),
        }
    }
}

/// 规范化扩展名列表：去掉前导点与首尾空白，转小写并保序去重；含路径分隔符或非法字符时报错。
pub fn normalize_extensions<S: AsRef<str>>(items: &[S]) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in items {
        let trimmed = raw.as_ref().trim().trim_start_matches('.');
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'_'))
        {
            return Err(Error::InvalidInput(format!(
                "文件扩展名包含非法字符：{trimmed}"
            )));
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    Ok(out)
}

/// 从空格或逗号分隔文本解析扩展名列表（同 `parse_extensions` 风格，但校验非法字符）。
pub fn parse_browser_extensions(text: &str) -> Result<Vec<String>, Error> {
    let raw: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；'))
        .filter(|s| !s.is_empty())
        .collect();
    normalize_extensions(&raw)
}

/// 规范化「不接管的网站」主机列表：支持用户直接贴完整 URL、带 `*.` 前缀或纯主机名，统一提取小写主机名并去重。
pub fn normalize_excluded_sites<S: AsRef<str>>(items: &[S]) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in items {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        let host = parse_site_host(trimmed)?;
        if seen.insert(host.clone()) {
            out.push(host);
        }
    }
    Ok(out)
}

/// 将单条站点输入解析为规范化小写主机名（不含协议、端口、路径或通配符前缀）。
pub fn parse_site_host(input: &str) -> Result<String, Error> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput("站点地址不能为空".to_owned()));
    }
    let host = if trimmed.contains("://") {
        let parsed = hs_m3u8_core::Url::parse(trimmed)
            .map_err(|_| Error::InvalidInput(format!("站点地址无效：{trimmed}")))?;
        parsed
            .host_str()
            .ok_or_else(|| Error::InvalidInput(format!("站点地址缺少主机名：{trimmed}")))?
            .to_owned()
    } else {
        let stripped = trimmed
            .strip_prefix("*.")
            .or_else(|| trimmed.strip_prefix('.'))
            .unwrap_or(trimmed);
        let without_path = stripped
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(stripped)
            .trim();
        // 去掉可选端口（IPv6 用 `[...]` 包裹）
        let host_part = if let Some(rest) = without_path.strip_prefix('[') {
            rest.split_once(']')
                .map(|(h, _)| h)
                .ok_or_else(|| Error::InvalidInput(format!("站点主机名无效：{trimmed}")))?
        } else {
            without_path
                .split_once(':')
                .map_or(without_path, |(h, _)| h)
        };
        host_part.to_owned()
    };
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.contains("..")
        || normalized.starts_with('-')
        || normalized.ends_with('-')
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return Err(Error::InvalidInput(format!("站点主机名无效：{trimmed}")));
    }
    Ok(normalized)
}

/// 请求头名是否属于敏感登录/鉴权凭据（私密窗口下载严禁写入 SQLite、日志或事件）。
pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "cookie"
            | "cookie2"
            | "set-cookie"
            | "authorization"
            | "proxy-authorization"
            | "x-auth-token"
            | "x-access-token"
            | "x-api-key"
            | "x-session-token"
            | "x-csrf-token"
            | "x-xsrf-token"
    )
}

/// HTTP 请求头键值对列表。
pub type HeaderList = Vec<(String, String)>;

/// 将请求头拆分为 `(可持久化非敏感头, 仅限内存的敏感头)`。
pub fn split_sensitive_headers(headers: &[(String, String)]) -> (HeaderList, HeaderList) {
    let mut persistent = Vec::new();
    let mut ephemeral = Vec::new();
    for (name, value) in headers {
        if is_sensitive_header_name(name) {
            ephemeral.push((name.clone(), value.clone()));
        } else {
            persistent.push((name.clone(), value.clone()));
        }
    }
    (persistent, ephemeral)
}

/// 合并持久化头与内存敏感头（同名时以内存敏感头为准）。
pub fn merge_ephemeral_headers(
    persistent: &[(String, String)],
    ephemeral: &[(String, String)],
) -> Vec<(String, String)> {
    if ephemeral.is_empty() {
        return persistent.to_vec();
    }
    let mut merged: Vec<(String, String)> = persistent
        .iter()
        .filter(|(name, _)| {
            !ephemeral
                .iter()
                .any(|(eph, _)| eph.eq_ignore_ascii_case(name))
        })
        .cloned()
        .collect();
    merged.extend(ephemeral.iter().cloned());
    merged
}

/// 比较三段语义版本号（`major.minor.patch`，允许带 `-prerelease` / `+build` 后缀），
/// 返回 `version < minimum` 时为 `true`（无法解析的版本也视为过旧）。
pub fn is_extension_version_outdated(version: &str, minimum: &str) -> bool {
    let Some(v) = parse_semver_triple(version) else {
        return true;
    };
    let Some(min) = parse_semver_triple(minimum) else {
        return false;
    };
    v < min
}

fn parse_semver_triple(raw: &str) -> Option<(u32, u32, u32)> {
    let core = raw.trim().split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Native Messaging 清单的注册状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserRegistration {
    /// 清单已就位且指向当前可执行文件与正确扩展 ID
    Registered,
    /// 未注册或清单已过时/损坏
    NotRegistered(RegistrationIssue),
}

/// 未注册或注册校验失败的结构化原因（供各端按语言渲染）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationIssue {
    /// 没有找到 Native Messaging 清单或注册表项
    MissingManifest,
    /// 清单指向的可执行文件路径与当前程序不一致
    PathMismatch,
    /// 清单内容不是合法 JSON 或缺少必需字段 / 扩展 ID
    InvalidManifest,
    /// 读写清单或注册表失败（附系统错误详情）
    Io(String),
}

/// 运行期间记录的某浏览器扩展最近一次活跃连接信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserConnection {
    /// 扩展上报的版本号
    pub version: String,
    /// 最近一次收到扩展消息的 Unix 时间戳（秒）
    pub last_seen: i64,
    /// 扩展协商的 Native Messaging 协议版本（旧版扩展默认 1，v0.8.0+ 为 2）
    pub protocol_version: u32,
    /// 扩展是否声明支持按注册域授权读取普通窗口站点 Cookie（`site_cookies`）
    pub site_cookies: bool,
}

/// 单个浏览器的完整状态（用于设置页 E2、待机页 A1 与控制协议）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserStatus {
    pub browser: BrowserKind,
    pub installed: bool,
    pub registration: BrowserRegistration,
    pub connection: Option<BrowserConnection>,
    pub version_outdated: bool,
}

impl BrowserStatus {
    /// 该浏览器是否处于有效已连接状态（已连上且版本满足最低要求）。
    pub fn is_connected(&self) -> bool {
        self.connection.is_some() && !self.version_outdated
    }

    /// 该浏览器是否已连接且支持按站点授权读取普通窗口 Cookie（`>= v0.8.0`）。
    pub fn supports_site_cookies(&self) -> bool {
        self.is_connected()
            && self
                .connection
                .as_ref()
                .is_some_and(|conn| conn.site_cookies)
    }
}

/// 扩展按站点授权回传的单条普通窗口 Cookie（仅驻留内存，绝不落盘）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCookieItem {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub session: bool,
    #[serde(default)]
    pub expiration_date: Option<f64>,
}

/// 宿主向已连接浏览器扩展发出的待授权站点 Cookie 查询。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCookieQuery {
    pub request_id: String,
    pub task_id: crate::TaskId,
    /// 向用户展示的授权范围（HTTPS 为可注册域 `eTLD+1`，IP/localhost/HTTP 为精确源）
    pub site: String,
    pub url: hs_m3u8_core::Url,
    pub source_url: Option<hs_m3u8_core::Url>,
}

/// 浏览器扩展回传的站点 Cookie 授权与读取结果。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCookieResult {
    pub request_id: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub site: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub cookies: Vec<ExtensionCookieItem>,
    #[serde(default)]
    pub cookie_header: String,
}

/// 扩展按站点授权读取普通窗口 Cookie 的任务级状态变化（供界面提示与控制协议广播）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionCookieState {
    /// 已在宿主登记请求，等待扩展同步或用户点击扩展图标确认
    Requested { request_id: String, site: String },
    /// 扩展已收到请求并点亮角标，等待用户在扩展弹窗点击允许或拒绝
    AwaitingApproval { request_id: String, site: String },
    /// 已将授权普通窗口 Cookie 注入内存并自动恢复任务
    Applied { site: String, count: usize },
    /// 扩展已授权但普通窗口当前没有该站点的登录 Cookie
    Empty { site: String },
    /// 用户拒绝、站点撤销授权或因安全边界被拦截
    Denied { site: String, reason: String },
}

/// 计算面向用户的站点授权范围标签（与扩展 `parseCookieAuthTarget` 对齐）：
/// - `https:` 且存在合法可注册域 `eTLD+1`：返回可注册域（如 `bilibili.com`）；
/// - `https:` 下的 `localhost` / IP / 纯公共后缀，或 `http:`：返回精确同源 `origin`。
pub fn cookie_auth_site_label(url: &hs_m3u8_core::Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let raw_host = url.host_str()?;
    let host = raw_host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let origin = url.origin().ascii_serialization().to_ascii_lowercase();
    let exact_only =
        host == "localhost" || host.contains(':') || host.parse::<std::net::Ipv4Addr>().is_ok();
    if url.scheme() == "https"
        && !exact_only
        && let Some(domain) = psl::domain_str(&host)
        && psl::suffix_str(&host) != Some(host.as_str())
    {
        return Some(domain.to_owned());
    }
    Some(origin)
}

fn cookie_path_matches(request_path: &str, cookie_path: &str) -> bool {
    let req_path = if request_path.starts_with('/') {
        request_path
    } else {
        "/"
    };
    let c_path = if cookie_path.starts_with('/') {
        cookie_path
    } else {
        "/"
    };
    if req_path == c_path {
        return true;
    }
    if let Some(rest) = req_path.strip_prefix(c_path) {
        return c_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

fn current_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn is_exact_only_cookie_domain(domain: &str) -> bool {
    domain == "localhost"
        || domain.contains(':')
        || domain.parse::<std::net::Ipv4Addr>().is_ok()
        || psl::domain_str(domain).is_none()
        || psl::suffix_str(domain) == Some(domain)
}

fn is_valid_cookie_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b';' | b'=' | b'\\'))
}

fn is_valid_cookie_value(s: &str) -> bool {
    s.bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b';' && b != b'\\')
}

fn is_valid_cookie_path(s: &str) -> bool {
    s.bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b';' && b != b'\\')
}

/// 校验服务端在重定向或响应中下发的单条 `Set-Cookie`：
/// 拦截公共后缀超域 Cookie、非匹配域名、明文 `Secure` 以及不合法的 `__Secure-` / `__Host-` 前缀。
fn validate_incoming_set_cookie(url: &hs_m3u8_core::Url, raw: &str) -> bool {
    if !raw
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
    {
        return false;
    }
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let req_host = raw_host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if req_host.is_empty() {
        return false;
    }
    let mut parts = raw.split(';');
    let Some(first) = parts.next().map(str::trim) else {
        return false;
    };
    let Some((raw_name, _)) = first.split_once('=') else {
        return false;
    };
    let name = raw_name.trim();
    if !is_valid_cookie_name(name) {
        return false;
    }

    let mut has_domain_attr = false;
    let mut domain_attr: Option<String> = None;
    let mut path_attr: Option<String> = None;
    let mut has_secure = false;
    for part in parts {
        let attr = part.trim();
        if attr.is_empty() {
            continue;
        }
        if let Some((k, v)) = attr.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("domain") {
                has_domain_attr = true;
                if !v.is_empty() {
                    domain_attr = Some(v.to_owned());
                }
            } else if k.eq_ignore_ascii_case("path") {
                path_attr = Some(v.to_owned());
            }
        } else if attr.eq_ignore_ascii_case("secure") {
            has_secure = true;
        }
    }

    let is_https = url.scheme() == "https";
    if has_secure && !is_https {
        return false;
    }
    if name.starts_with("__Secure-") && (!is_https || !has_secure) {
        return false;
    }
    if name.starts_with("__Host-")
        && (!is_https || !has_secure || has_domain_attr || path_attr.as_deref() != Some("/"))
    {
        return false;
    }
    if let Some(raw_dom) = domain_attr {
        let cookie_domain = raw_dom
            .trim_start_matches('.')
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if cookie_domain.is_empty() || is_exact_only_cookie_domain(&cookie_domain) {
            return false;
        }
        if req_host != cookie_domain && !req_host.ends_with(&format!(".{cookie_domain}")) {
            return false;
        }
    }
    true
}

/// 宿主侧二次纵深校验扩展回传的普通窗口 Cookie，并转换为 `(展示站点, Cookie 请求头, 插件结构化 Cookie 列表)`。
///
/// 安全约束：
/// - 拒绝 `https -> http` 协议降级；
/// - 拒绝在 `http:` 目标上携带 `secure`、`__Secure-` 或 `__Host-` Cookie；
/// - 拒绝跨域或公共后缀 Cookie 注入；
/// - 拒绝任何控制字符或非法请求头字节。
pub fn validate_and_convert_extension_cookies(
    target_url: &hs_m3u8_core::Url,
    source_url: Option<&hs_m3u8_core::Url>,
    result: &ExtensionCookieResult,
) -> Result<(String, String, Vec<solen_plugin::Cookie>), String> {
    let site = cookie_auth_site_label(target_url)
        .ok_or_else(|| "当前任务地址不支持读取站点 Cookie".to_owned())?;
    let is_https = target_url.scheme() == "https";
    if !is_https && source_url.is_some_and(|src| src.scheme() == "https") {
        return Err("已拦截 HTTPS 到 HTTP 的明文降级 Cookie 传递".to_owned());
    }
    let target_host = target_url
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let req_path = target_url.path();
    let now = current_unix_secs();

    if result.cookies.is_empty() && result.cookie_header.trim().is_empty() {
        return Ok((site, String::new(), Vec::new()));
    }

    let mut plugin_cookies = Vec::new();
    let mut header_pairs = Vec::new();
    let mut rejected_cross_domain = 0usize;
    let mut rejected_insecure = 0usize;

    for item in &result.cookies {
        let name = item.name.trim();
        let value = item.value.as_str();
        if !is_valid_cookie_name(name)
            || !is_valid_cookie_value(value)
            || !is_valid_cookie_path(&item.path)
        {
            continue;
        }
        if (!is_https
            && (item.secure || name.starts_with("__Secure-") || name.starts_with("__Host-")))
            || (name.starts_with("__Secure-") && (!is_https || !item.secure))
        {
            rejected_insecure += 1;
            continue;
        }
        let raw_domain_input = item.domain.trim();
        let host_only = !raw_domain_input.starts_with('.');
        let path_preview = if item.path.starts_with('/') {
            item.path.as_str()
        } else {
            "/"
        };
        if name.starts_with("__Host-")
            && (!is_https || !item.secure || !host_only || path_preview != "/")
        {
            rejected_insecure += 1;
            continue;
        }
        let domain = raw_domain_input
            .trim_start_matches('.')
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if domain.is_empty() {
            rejected_cross_domain += 1;
            continue;
        }
        let exact_only = is_exact_only_cookie_domain(&domain);
        let domain_ok = if host_only || exact_only {
            target_host == domain
        } else {
            target_host == domain || target_host.ends_with(&format!(".{domain}"))
        };
        if !domain_ok {
            rejected_cross_domain += 1;
            continue;
        }
        let path = if item.path.starts_with('/') {
            item.path.clone()
        } else {
            "/".to_owned()
        };
        if !cookie_path_matches(req_path, &path) {
            continue;
        }
        let expires = if item.session {
            None
        } else if let Some(v) = item.expiration_date {
            if !v.is_finite() {
                continue;
            }
            let exp = v.trunc() as i64;
            if exp <= now {
                continue;
            }
            Some(exp)
        } else {
            None
        };
        header_pairs.push(format!("{name}={value}"));
        plugin_cookies.push(solen_plugin::Cookie {
            domain,
            include_subdomains: !host_only && !exact_only,
            path,
            secure: item.secure,
            expires,
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }

    if plugin_cookies.is_empty() && !result.cookies.is_empty() {
        if rejected_insecure > 0 {
            return Err("已拦截不安全的 HTTPS Cookie 明文传递".to_owned());
        }
        if rejected_cross_domain > 0 {
            return Err("扩展返回的 Cookie 与当前站点域名不匹配".to_owned());
        }
        return Ok((site, String::new(), Vec::new()));
    }

    let cookie_header = if !header_pairs.is_empty() {
        header_pairs.join("; ")
    } else {
        let trimmed = result.cookie_header.trim().to_owned();
        if !trimmed.is_empty() {
            let exact_only = !is_https
                || target_host == "localhost"
                || target_host.contains(':')
                || target_host.parse::<std::net::Ipv4Addr>().is_ok()
                || psl::domain_str(&target_host).is_none()
                || psl::suffix_str(&target_host) == Some(target_host.as_str());
            let fallback_domain = if exact_only {
                target_host.clone()
            } else {
                psl::domain_str(&target_host)
                    .unwrap_or(&target_host)
                    .to_owned()
            };
            for pair in trimmed.split(';') {
                let Some((k, v)) = pair.trim().split_once('=') else {
                    continue;
                };
                let name = k.trim();
                let value = v.trim();
                if !is_valid_cookie_name(name) || !is_valid_cookie_value(value) {
                    continue;
                }
                if !is_https && (name.starts_with("__Secure-") || name.starts_with("__Host-")) {
                    return Err("已拦截不安全的 HTTPS Cookie 明文传递".to_owned());
                }
                plugin_cookies.push(solen_plugin::Cookie {
                    domain: fallback_domain.clone(),
                    include_subdomains: !exact_only,
                    path: "/".to_owned(),
                    secure: is_https,
                    expires: None,
                    name: name.to_owned(),
                    value: value.to_owned(),
                });
            }
        }
        trimmed
    };

    if !cookie_header.is_empty() {
        hs_m3u8_core::check_option_header("Cookie", &cookie_header)
            .map_err(|err| format!("扩展返回的 Cookie 含非法字符：{err}"))?;
    }
    Ok((site, cookie_header, plugin_cookies))
}

/// 校验目标 URL 是否仍在扩展授权站点边界内且未发生 HTTPS 到 HTTP 的明文降级。
pub fn extension_site_matches_url(
    authorized_site: &str,
    authorized_https: bool,
    target_url: &hs_m3u8_core::Url,
) -> bool {
    if authorized_https && target_url.scheme() != "https" {
        return false;
    }
    cookie_auth_site_label(target_url).as_deref() == Some(authorized_site)
}

/// 按当前请求目标 URL 实时过滤内存扩展 Cookie（防跨站重定向、防兄弟子域 host-only 越权、防 HTTPS 降级与路径不匹配）。
pub fn filter_extension_cookies_for_url(
    authorized_site: &str,
    authorized_https: bool,
    target_url: &hs_m3u8_core::Url,
    cookies: &[solen_plugin::Cookie],
) -> (String, Vec<solen_plugin::Cookie>) {
    if cookies.is_empty()
        || !extension_site_matches_url(authorized_site, authorized_https, target_url)
    {
        return (String::new(), Vec::new());
    }
    let Some(raw_host) = target_url.host_str() else {
        return (String::new(), Vec::new());
    };
    let target_host = raw_host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let is_https = target_url.scheme() == "https";
    let req_path = target_url.path();
    let mut matched = Vec::new();
    let mut pairs = Vec::new();
    for cookie in cookies {
        if cookie.secure && !is_https {
            continue;
        }
        if (cookie.name.starts_with("__Secure-") || cookie.name.starts_with("__Host-"))
            && (!is_https || !cookie.secure)
        {
            continue;
        }
        let domain_ok = if cookie.include_subdomains {
            target_host == cookie.domain || target_host.ends_with(&format!(".{}", cookie.domain))
        } else {
            target_host == cookie.domain
        };
        if !domain_ok || !cookie_path_matches(req_path, &cookie.path) {
            continue;
        }
        pairs.push(format!("{}={}", cookie.name, cookie.value));
        matched.push(cookie.clone());
    }
    (pairs.join("; "), matched)
}

/// 校验扩展单条下载交接附带的结构化 Cookie 列表，返回全部通过纵深安全边界校验的条目。
///
/// 安全约束（与 `validate_and_convert_extension_cookies` 一致）：
/// - 拦截 `https -> http` 明文降级；
/// - 拦截 `http:` 目标上的 `secure` / `__Secure-` / `__Host-` Cookie；
/// - 拦截非法控制字符、非可见 ASCII、公共后缀与跨域越权 Cookie。
pub fn validate_browser_scoped_cookies(
    target_url: &hs_m3u8_core::Url,
    source_url: Option<&hs_m3u8_core::Url>,
    items: &[ExtensionCookieItem],
) -> Vec<solen_plugin::Cookie> {
    if items.is_empty() || !matches!(target_url.scheme(), "http" | "https") {
        return Vec::new();
    }
    let is_https = target_url.scheme() == "https";
    if !is_https && source_url.is_some_and(|src| src.scheme() == "https") {
        return Vec::new();
    }
    let Some(raw_host) = target_url.host_str() else {
        return Vec::new();
    };
    let target_host = raw_host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if target_host.is_empty() {
        return Vec::new();
    }
    let req_path = target_url.path();
    let now = current_unix_secs();

    let mut out = Vec::new();
    for item in items {
        let name = item.name.trim();
        let value = item.value.as_str();
        if !is_valid_cookie_name(name)
            || !is_valid_cookie_value(value)
            || !is_valid_cookie_path(&item.path)
        {
            continue;
        }
        if (!is_https
            && (item.secure || name.starts_with("__Secure-") || name.starts_with("__Host-")))
            || (name.starts_with("__Secure-") && (!is_https || !item.secure))
        {
            continue;
        }
        let raw_domain_input = item.domain.trim();
        let host_only = !raw_domain_input.starts_with('.');
        let path_preview = if item.path.starts_with('/') {
            item.path.as_str()
        } else {
            "/"
        };
        if name.starts_with("__Host-")
            && (!is_https || !item.secure || !host_only || path_preview != "/")
        {
            continue;
        }
        let domain = raw_domain_input
            .trim_start_matches('.')
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if domain.is_empty() {
            continue;
        }
        let exact_only = is_exact_only_cookie_domain(&domain);
        let domain_ok = if host_only || exact_only {
            target_host == domain
        } else {
            target_host == domain || target_host.ends_with(&format!(".{domain}"))
        };
        if !domain_ok {
            continue;
        }
        let path = path_preview.to_owned();
        if !cookie_path_matches(req_path, &path) {
            continue;
        }
        let expires = if item.session {
            None
        } else if let Some(v) = item.expiration_date {
            if !v.is_finite() {
                continue;
            }
            let exp = v.trunc() as i64;
            if exp <= now {
                continue;
            }
            Some(exp)
        } else {
            None
        };
        out.push(solen_plugin::Cookie {
            domain,
            include_subdomains: !host_only && !exact_only,
            path,
            secure: item.secure,
            expires,
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }
    out
}

/// 按 RFC 6265 域作用域管理任务级 Cookie 的纯内存存储（同时服务 `hs-m3u8` 与 `file.rs`）：
/// - 保留浏览器扩展提供的 `Domain=.example.com` 作用域，支持同站跨子域 302 重定向续带登录态；
/// - 严格隔离 `host-only` Cookie（绝不发往兄弟子域）、跨站域名与 HTTPS→HTTP 明文降级；
/// - 吸收重定向链路中服务端新下发的 `Set-Cookie`。
pub struct ScopedCookieStore {
    authorized_https: bool,
    jar: reqwest::cookie::Jar,
}

impl ScopedCookieStore {
    /// 由初始 URL、已校验结构化 Cookie 与回退 `Cookie` 请求头构造作用域 Cookie 存储。
    pub fn from_browser_cookies(
        initial_url: &hs_m3u8_core::Url,
        scoped_cookies: &[solen_plugin::Cookie],
        fallback_headers: &[(String, String)],
    ) -> Self {
        let is_https = initial_url.scheme() == "https";
        let now = current_unix_secs();
        let jar = reqwest::cookie::Jar::default();
        let mut covered = BTreeSet::new();
        let target_host = initial_url
            .host_str()
            .unwrap_or_default()
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();

        for cookie in scoped_cookies {
            if !is_valid_cookie_name(&cookie.name)
                || !is_valid_cookie_value(&cookie.value)
                || !is_valid_cookie_path(&cookie.path)
            {
                continue;
            }
            if cookie.secure && !is_https {
                continue;
            }
            if (cookie.name.starts_with("__Secure-") || cookie.name.starts_with("__Host-"))
                && (!is_https || !cookie.secure)
            {
                continue;
            }
            let exact_only = is_exact_only_cookie_domain(&cookie.domain);
            let path = if cookie.path.starts_with('/') {
                cookie.path.as_str()
            } else {
                "/"
            };
            if cookie.name.starts_with("__Host-") && (cookie.include_subdomains || path != "/") {
                continue;
            }
            let domain_ok = if cookie.include_subdomains && !exact_only {
                target_host == cookie.domain
                    || target_host.ends_with(&format!(".{}", cookie.domain))
            } else {
                target_host == cookie.domain
            };
            if !domain_ok {
                continue;
            }
            let max_age_attr = if let Some(exp) = cookie.expires {
                if exp <= now {
                    continue;
                }
                format!("; Max-Age={}", exp - now)
            } else {
                String::new()
            };
            let secure_attr = if cookie.secure || is_https {
                "; Secure"
            } else {
                ""
            };
            let line = if cookie.include_subdomains && !exact_only {
                format!(
                    "{}={}; Domain={}; Path={}{}{}",
                    cookie.name, cookie.value, cookie.domain, path, secure_attr, max_age_attr
                )
            } else {
                format!(
                    "{}={}; Path={}{}{}",
                    cookie.name, cookie.value, path, secure_attr, max_age_attr
                )
            };
            jar.add_cookie_str(&line, initial_url);
            covered.insert((cookie.name.clone(), cookie.value.clone()));
        }

        let fallback_attrs = if is_https { "Path=/; Secure" } else { "Path=/" };
        for (name, value) in fallback_headers {
            if !name.eq_ignore_ascii_case("cookie") {
                continue;
            }
            for raw_pair in value.split(';') {
                let pair = raw_pair.trim();
                let Some((k, v)) = pair.split_once('=') else {
                    continue;
                };
                let k_trim = k.trim();
                let v_trim = v.trim();
                if !is_valid_cookie_name(k_trim)
                    || !is_valid_cookie_value(v_trim)
                    || (!is_https
                        && (k_trim.starts_with("__Secure-") || k_trim.starts_with("__Host-")))
                    || covered.contains(&(k_trim.to_owned(), v_trim.to_owned()))
                {
                    continue;
                }
                jar.add_cookie_str(&format!("{k_trim}={v_trim}; {fallback_attrs}"), initial_url);
            }
        }

        ScopedCookieStore {
            authorized_https: is_https,
            jar,
        }
    }

    /// 计算发往 `url` 的 `Cookie` 请求头原始 `HeaderValue`（供 `file.rs` 受控请求复用）。
    pub fn cookie_header_value(
        &self,
        url: &hs_m3u8_core::Url,
    ) -> Option<reqwest::header::HeaderValue> {
        if self.authorized_https && url.scheme() != "https" {
            return None;
        }
        reqwest::cookie::CookieStore::cookies(&self.jar, url)
    }

    /// 吸收响应中发往 `url` 的 `Set-Cookie` 响应头集合。
    pub fn absorb_set_cookies(
        &self,
        url: &hs_m3u8_core::Url,
        headers: &mut dyn Iterator<Item = &reqwest::header::HeaderValue>,
    ) {
        if self.authorized_https && url.scheme() != "https" {
            return;
        }
        let accepted: Vec<&reqwest::header::HeaderValue> = headers
            .filter(|raw| {
                raw.to_str()
                    .ok()
                    .is_some_and(|text| validate_incoming_set_cookie(url, text))
            })
            .collect();
        if !accepted.is_empty() {
            reqwest::cookie::CookieStore::set_cookies(&self.jar, &mut accepted.into_iter(), url);
        }
    }
}

impl hs_m3u8_core::CookieStore for ScopedCookieStore {
    fn cookies(&self, url: &hs_m3u8_core::Url) -> Option<hs_m3u8_core::CookieHeader> {
        let raw = self.cookie_header_value(url)?;
        let text = raw.to_str().ok()?;
        hs_m3u8_core::CookieHeader::new(text).ok()
    }

    fn set_cookies(&self, url: &hs_m3u8_core::Url, set_cookie: &[&str]) {
        if self.authorized_https && url.scheme() != "https" {
            return;
        }
        let values: Vec<reqwest::header::HeaderValue> = set_cookie
            .iter()
            .filter(|raw| validate_incoming_set_cookie(url, raw))
            .filter_map(|raw| reqwest::header::HeaderValue::from_str(raw).ok())
            .collect();
        if !values.is_empty() {
            reqwest::cookie::CookieStore::set_cookies(&self.jar, &mut values.iter(), url);
        }
    }
}

/// 扩展提交单条下载的参数（由 Native Messaging 桥接传入 `Service::add_from_browser`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSubmission {
    pub browser: BrowserKind,
    pub url: hs_m3u8_core::Url,
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<solen_plugin::Cookie>,
    pub folder: PathBuf,
    pub source_page: Option<hs_m3u8_core::Url>,
    pub filename: Option<String>,
    pub incognito: bool,
    pub auto_categorize: bool,
}

/// 浏览器扩展 Native Messaging 允许的 Chromium 扩展 ID 列表（内置离线/商店 ID + 额外商店 ID）。
pub fn allowed_chromium_origins(extra_ids: &[&str]) -> Vec<String> {
    let mut origins = Vec::with_capacity(BUILTIN_CHROMIUM_EXTENSION_IDS.len() + extra_ids.len());
    for id in BUILTIN_CHROMIUM_EXTENSION_IDS {
        origins.push(format!("chrome-extension://{id}/"));
    }
    for id in extra_ids {
        let id = id.trim();
        if is_valid_chromium_extension_id(id) {
            let origin = format!("chrome-extension://{id}/");
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }
    origins
}

/// 校验字符串是否为合法 32 位 Chromium 扩展 ID（字符限定 `a`–`p`）。
pub fn is_valid_chromium_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'a'..=b'p'))
}

/// 生成 Native Messaging 宿主清单 JSON（`path` 仅含纯可执行文件路径，绝不附带命令行参数）。
pub fn build_native_manifest_json(
    browser: BrowserKind,
    host_exe: &Path,
    extra_chromium_ids: &[&str],
) -> Result<String, Error> {
    let exe_str = host_exe.to_str().ok_or_else(|| {
        Error::InvalidInput(format!("程序路径不是 UTF-8：{}", host_exe.display()))
    })?;
    let value = if browser.is_chromium() {
        serde_json::json!({
            "name": NATIVE_HOST_NAME,
            "description": "Solen Native Messaging Host",
            "path": exe_str,
            "type": "stdio",
            "allowed_origins": allowed_chromium_origins(extra_chromium_ids),
        })
    } else {
        serde_json::json!({
            "name": NATIVE_HOST_NAME,
            "description": "Solen Native Messaging Host",
            "path": exe_str,
            "type": "stdio",
            "allowed_extensions": [FIREFOX_EXTENSION_ID],
        })
    };
    serde_json::to_string_pretty(&value)
        .map(|s| format!("{s}\n"))
        .map_err(|error| Error::InvalidInput(format!("序列化 Native Messaging 清单失败：{error}")))
}

/// 校验已有 Native Messaging 清单 JSON 是否合法且指向当前可执行文件 `expected_exe`。
pub fn validate_native_manifest_json(
    browser: BrowserKind,
    content: &str,
    expected_exe: &Path,
) -> BrowserRegistration {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(content) else {
        return BrowserRegistration::NotRegistered(RegistrationIssue::InvalidManifest);
    };
    let name_ok = parsed
        .get("name")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|n| n == NATIVE_HOST_NAME);
    let type_ok = parsed
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|t| t == "stdio");
    if !name_ok || !type_ok {
        return BrowserRegistration::NotRegistered(RegistrationIssue::InvalidManifest);
    }
    let Some(path_str) = parsed.get("path").and_then(serde_json::Value::as_str) else {
        return BrowserRegistration::NotRegistered(RegistrationIssue::InvalidManifest);
    };
    let id_ok = if browser.is_chromium() {
        parsed
            .get("allowed_origins")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|arr| {
                BUILTIN_CHROMIUM_EXTENSION_IDS.iter().all(|id| {
                    let expected_origin = format!("chrome-extension://{id}/");
                    arr.iter()
                        .any(|item| item.as_str() == Some(expected_origin.as_str()))
                })
            })
    } else {
        parsed
            .get("allowed_extensions")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|item| item.as_str() == Some(FIREFOX_EXTENSION_ID))
            })
    };
    if !id_ok {
        return BrowserRegistration::NotRegistered(RegistrationIssue::InvalidManifest);
    }
    let manifest_exe = Path::new(path_str);
    if !same_executable(manifest_exe, expected_exe) {
        return BrowserRegistration::NotRegistered(RegistrationIssue::PathMismatch);
    }
    BrowserRegistration::Registered
}

fn same_executable(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// 内置于 macOS `Solen.app/Contents/PlugIns/` 的 Safari Web Extension 包名。
pub const SAFARI_APPEX_NAME: &str = "SolenSafariExtension.appex";

/// 若 `host_exe` 位于 macOS `.app/Contents/MacOS/<bin>` 内，返回同 bundle 下的内置 Safari `.appex` 路径。
pub fn bundled_safari_extension_path(host_exe: &Path) -> Option<PathBuf> {
    let macos_dir = host_exe.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    Some(contents_dir.join("PlugIns").join(SAFARI_APPEX_NAME))
}

/// 检查当前可执行文件所在 `.app` bundle 是否包含有效的内置 Safari Web Extension（`.appex`）。
pub fn inspect_safari_bundle(host_exe: &Path) -> BrowserRegistration {
    let Some(appex_dir) = bundled_safari_extension_path(host_exe) else {
        return BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest);
    };
    if appex_dir.join("Contents").join("Info.plist").is_file() {
        BrowserRegistration::Registered
    } else {
        BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest)
    }
}

/// Unix 平台（macOS / Linux）各浏览器的 Native Messaging 清单文件路径。
pub fn unix_manifest_path(browser: BrowserKind, home: &Path, macos: bool) -> PathBuf {
    let filename = format!("{NATIVE_HOST_NAME}.json");
    if macos {
        let app_support = home.join("Library").join("Application Support");
        match browser {
            BrowserKind::Chrome => app_support
                .join("Google")
                .join("Chrome")
                .join("NativeMessagingHosts")
                .join(filename),
            BrowserKind::Edge => app_support
                .join("Microsoft Edge")
                .join("NativeMessagingHosts")
                .join(filename),
            BrowserKind::Firefox => app_support
                .join("Mozilla")
                .join("NativeMessagingHosts")
                .join(filename),
            BrowserKind::Safari => PathBuf::new(),
        }
    } else {
        match browser {
            BrowserKind::Chrome => home
                .join(".config")
                .join("google-chrome")
                .join("NativeMessagingHosts")
                .join(filename),
            BrowserKind::Edge => home
                .join(".config")
                .join("microsoft-edge")
                .join("NativeMessagingHosts")
                .join(filename),
            BrowserKind::Firefox => home
                .join(".mozilla")
                .join("native-messaging-hosts")
                .join(filename),
            BrowserKind::Safari => PathBuf::new(),
        }
    }
}

/// Windows 平台存放在应用数据目录内的清单文件路径（遵循程序旁 `data/` 便携规则）。
pub fn windows_manifest_path(browser: BrowserKind, data_dir: &Path) -> PathBuf {
    let suffix = if browser.is_chromium() {
        "chromium"
    } else {
        "firefox"
    };
    data_dir
        .join("native-messaging")
        .join(format!("{NATIVE_HOST_NAME}.{suffix}.json"))
}

/// Windows `HKCU` 下各浏览器的 Native Messaging 注册表子键路径。
pub fn windows_registry_subkey(browser: BrowserKind) -> String {
    let prefix = match browser {
        BrowserKind::Chrome => r"Software\Google\Chrome\NativeMessagingHosts",
        BrowserKind::Edge => r"Software\Microsoft\Edge\NativeMessagingHosts",
        BrowserKind::Firefox => r"Software\Mozilla\NativeMessagingHosts",
        BrowserKind::Safari => return String::new(),
    };
    format!(r"{prefix}\{NATIVE_HOST_NAME}")
}

/// 探测本机已安装的浏览器。
pub fn detect_installed_browsers() -> Vec<BrowserKind> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        detect_installed_macos(home.as_deref(), Path::new("/Applications"))
    }
    #[cfg(target_os = "linux")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let path_env = std::env::var_os("PATH");
        detect_installed_linux(home.as_deref(), path_env.as_deref())
    }
    #[cfg(target_os = "windows")]
    {
        detect_installed_windows()
    }
}

/// macOS 浏览器安装探测（可注入 `home` 与 `/Applications` 路径供测试）。
pub fn detect_installed_macos(home: Option<&Path>, applications_dir: &Path) -> Vec<BrowserKind> {
    let mut installed = Vec::new();
    for browser in BrowserKind::ALL {
        if browser == BrowserKind::Safari {
            let has_safari = applications_dir.join("Safari.app").exists()
                || (applications_dir == Path::new("/Applications")
                    && Path::new(
                        "/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app",
                    )
                    .exists());
            if has_safari {
                installed.push(BrowserKind::Safari);
            }
            continue;
        }
        let app_name = match browser {
            BrowserKind::Chrome => "Google Chrome.app",
            BrowserKind::Edge => "Microsoft Edge.app",
            BrowserKind::Firefox => "Firefox.app",
            BrowserKind::Safari => unreachable!(),
        };
        let profile_rel = match browser {
            BrowserKind::Chrome => "Library/Application Support/Google/Chrome",
            BrowserKind::Edge => "Library/Application Support/Microsoft Edge",
            BrowserKind::Firefox => "Library/Application Support/Firefox",
            BrowserKind::Safari => unreachable!(),
        };
        let has_system_app = applications_dir.join(app_name).exists();
        let has_user_app = home.is_some_and(|h| h.join("Applications").join(app_name).exists());
        let has_profile = home.is_some_and(|h| h.join(profile_rel).exists());
        if has_system_app || has_user_app || has_profile {
            installed.push(browser);
        }
    }
    installed
}

/// Linux 浏览器安装探测（可注入 `home` 与 `PATH` 供测试）。
pub fn detect_installed_linux(
    home: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Vec<BrowserKind> {
    let mut installed = Vec::new();
    let bins: Vec<PathBuf> = path_env
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    let has_bin = |names: &[&str]| {
        bins.iter()
            .any(|dir| names.iter().any(|name| dir.join(name).is_file()))
    };
    for browser in BrowserKind::NATIVE_MANIFEST_BROWSERS {
        let (candidates, profile_rel): (&[&str], &str) = match browser {
            BrowserKind::Chrome => (
                &["google-chrome", "google-chrome-stable"],
                ".config/google-chrome",
            ),
            BrowserKind::Edge => (
                &["microsoft-edge", "microsoft-edge-stable"],
                ".config/microsoft-edge",
            ),
            BrowserKind::Firefox => (&["firefox", "firefox-esr"], ".mozilla/firefox"),
            BrowserKind::Safari => continue,
        };
        let has_profile = home.is_some_and(|h| h.join(profile_rel).exists());
        if has_bin(candidates) || has_profile {
            installed.push(browser);
        }
    }
    installed
}

#[cfg(target_os = "windows")]
fn detect_installed_windows() -> Vec<BrowserKind> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};

    let has_app_path = |exe: &str| -> bool {
        let subkey = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(&subkey, KEY_READ)
            .is_ok()
            || RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey_with_flags(&subkey, KEY_READ)
                .is_ok()
    };
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
    let program_files = [
        std::env::var_os("PROGRAMFILES").map(PathBuf::from),
        std::env::var_os("PROGRAMFILES(X86)").map(PathBuf::from),
    ];
    let mut installed = Vec::new();
    for browser in BrowserKind::NATIVE_MANIFEST_BROWSERS {
        let found = match browser {
            BrowserKind::Chrome => {
                has_app_path("chrome.exe")
                    || program_files
                        .iter()
                        .flatten()
                        .any(|dir| dir.join(r"Google\Chrome\Application\chrome.exe").is_file())
                    || local
                        .as_deref()
                        .is_some_and(|dir| dir.join(r"Google\Chrome\User Data").is_dir())
            }
            BrowserKind::Edge => {
                has_app_path("msedge.exe")
                    || program_files
                        .iter()
                        .flatten()
                        .any(|dir| dir.join(r"Microsoft\Edge\Application\msedge.exe").is_file())
                    || local
                        .as_deref()
                        .is_some_and(|dir| dir.join(r"Microsoft\Edge\User Data").is_dir())
            }
            BrowserKind::Firefox => {
                has_app_path("firefox.exe")
                    || program_files
                        .iter()
                        .flatten()
                        .any(|dir| dir.join(r"Mozilla Firefox\firefox.exe").is_file())
                    || roaming
                        .as_deref()
                        .is_some_and(|dir| dir.join(r"Mozilla\Firefox").is_dir())
            }
            BrowserKind::Safari => false,
        };
        if found {
            installed.push(browser);
        }
    }
    installed
}

/// 检查指定浏览器的 Native Messaging 注册状态（当前平台默认位置）。
pub fn inspect_registration(
    browser: BrowserKind,
    host_exe: &Path,
    data_dir: &Path,
) -> BrowserRegistration {
    if browser == BrowserKind::Safari {
        return inspect_safari_bundle(host_exe);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = data_dir;
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return BrowserRegistration::NotRegistered(RegistrationIssue::Io(
                "找不到用户主目录".to_owned(),
            ));
        };
        inspect_unix_registration(browser, &home, true, host_exe)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = data_dir;
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return BrowserRegistration::NotRegistered(RegistrationIssue::Io(
                "找不到用户主目录".to_owned(),
            ));
        };
        inspect_unix_registration(browser, &home, false, host_exe)
    }
    #[cfg(target_os = "windows")]
    {
        inspect_windows_registration(browser, host_exe, data_dir)
    }
}

/// 在指定 `home` 下检查 Unix（macOS / Linux）Native Messaging 注册状态。
pub fn inspect_unix_registration(
    browser: BrowserKind,
    home: &Path,
    macos: bool,
    host_exe: &Path,
) -> BrowserRegistration {
    let path = unix_manifest_path(browser, home, macos);
    match fs::read_to_string(&path) {
        Ok(content) => validate_native_manifest_json(browser, &content, host_exe),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest)
        }
        Err(error) => BrowserRegistration::NotRegistered(RegistrationIssue::Io(error.to_string())),
    }
}

/// 为指定浏览器注册用户级 Native Messaging 清单（当前平台）。
/// Safari 扩展内置于 `Solen.app/Contents/PlugIns/`，无需写 Native Messaging 清单。
pub fn register_native_host(
    browser: BrowserKind,
    host_exe: &Path,
    data_dir: &Path,
) -> Result<PathBuf, Error> {
    if browser == BrowserKind::Safari {
        return bundled_safari_extension_path(host_exe)
            .filter(|appex| appex.join("Contents").join("Info.plist").is_file())
            .ok_or_else(|| Error::InvalidInput("当前运行实例不含内置 Safari 扩展包".to_owned()));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = data_dir;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| Error::InvalidInput("找不到用户主目录".to_owned()))?;
        register_unix_native_host(browser, &home, true, host_exe)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = data_dir;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| Error::InvalidInput("找不到用户主目录".to_owned()))?;
        register_unix_native_host(browser, &home, false, host_exe)
    }
    #[cfg(target_os = "windows")]
    {
        register_windows_native_host(browser, host_exe, data_dir)
    }
}

/// 在指定 `home` 下写入 Unix（macOS / Linux）Native Messaging 清单文件。
pub fn register_unix_native_host(
    browser: BrowserKind,
    home: &Path,
    macos: bool,
    host_exe: &Path,
) -> Result<PathBuf, Error> {
    let manifest_path = unix_manifest_path(browser, home, macos);
    let content = build_native_manifest_json(browser, host_exe, &[])?;
    write_manifest_atomic(&manifest_path, &content)?;
    Ok(manifest_path)
}

#[cfg(target_os = "windows")]
fn inspect_windows_registration(
    browser: BrowserKind,
    host_exe: &Path,
    data_dir: &Path,
) -> BrowserRegistration {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

    let subkey = windows_registry_subkey(browser);
    let key = match RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(&subkey, KEY_READ) {
        Ok(key) => key,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest);
        }
        Err(error) => {
            return BrowserRegistration::NotRegistered(RegistrationIssue::Io(error.to_string()));
        }
    };
    let manifest_path: String = match key.get_value("") {
        Ok(val) => val,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest);
        }
        Err(error) => {
            return BrowserRegistration::NotRegistered(RegistrationIssue::Io(error.to_string()));
        }
    };
    let path = PathBuf::from(&manifest_path);
    // 核对注册表指向的清单路径与当前 data_dir 下的期望路径一致（防止便携模式与安装模式切换后静默沿用旧清单）
    let expected_manifest = windows_manifest_path(browser, data_dir);
    if !same_executable(&path, &expected_manifest) {
        return BrowserRegistration::NotRegistered(RegistrationIssue::PathMismatch);
    }
    match fs::read_to_string(&path) {
        Ok(content) => validate_native_manifest_json(browser, &content, host_exe),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest)
        }
        Err(error) => BrowserRegistration::NotRegistered(RegistrationIssue::Io(error.to_string())),
    }
}

#[cfg(target_os = "windows")]
fn register_windows_native_host(
    browser: BrowserKind,
    host_exe: &Path,
    data_dir: &Path,
) -> Result<PathBuf, Error> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let manifest_path = windows_manifest_path(browser, data_dir);
    let content = build_native_manifest_json(browser, host_exe, &[])?;
    write_manifest_atomic(&manifest_path, &content)?;
    let manifest_str = manifest_path.to_str().ok_or_else(|| {
        Error::InvalidInput(format!("清单路径不是 UTF-8：{}", manifest_path.display()))
    })?;
    let subkey = windows_registry_subkey(browser);
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(&subkey)
        .map_err(|cause| Error::Io {
            action: crate::IoAction::Create,
            path: PathBuf::from(&subkey),
            cause,
        })?;
    key.set_value("", &manifest_str)
        .map_err(|cause| Error::Io {
            action: crate::IoAction::Create,
            path: PathBuf::from(&subkey),
            cause,
        })?;
    Ok(manifest_path)
}

/// 原子写入 Native Messaging 清单文件（父目录不存在时自动创建）。
pub fn write_manifest_atomic(path: &Path, content: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|cause| Error::Io {
            action: crate::IoAction::Create,
            path: parent.to_path_buf(),
            cause,
        })?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".{}.tmp", std::process::id()));
    let temp_path = PathBuf::from(temp);
    fs::write(&temp_path, content.as_bytes()).map_err(|cause| Error::Io {
        action: crate::IoAction::Create,
        path: temp_path.clone(),
        cause,
    })?;
    fs::rename(&temp_path, path).map_err(|cause| {
        let _cleaned = fs::remove_file(&temp_path);
        Error::Io {
            action: crate::IoAction::Create,
            path: path.to_path_buf(),
            cause,
        }
    })?;
    Ok(())
}

/// 一次为所有已安装的浏览器自动注册 Native Messaging 清单，返回各浏览器的检查结果。
pub fn register_all_installed(
    host_exe: &Path,
    data_dir: &Path,
) -> Vec<(BrowserKind, BrowserRegistration)> {
    let installed = detect_installed_browsers();
    let mut results = Vec::with_capacity(installed.len());
    for browser in installed {
        let reg = if !browser.uses_native_messaging_manifest() {
            inspect_registration(browser, host_exe, data_dir)
        } else {
            match register_native_host(browser, host_exe, data_dir) {
                Ok(_) => inspect_registration(browser, host_exe, data_dir),
                Err(error) => {
                    BrowserRegistration::NotRegistered(RegistrationIssue::Io(error.to_string()))
                }
            }
        };
        results.push((browser, reg));
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "solen-browser-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn browser_kind_roundtrip_and_metadata() {
        for kind in BrowserKind::ALL {
            assert_eq!(BrowserKind::parse(kind.code()), Some(kind));
            assert_eq!(
                BrowserKind::parse(&kind.display_name().to_uppercase()),
                Some(kind)
            );
            assert!(kind.store_url().starts_with("https://"));
        }
        assert_eq!(BrowserKind::parse("opera"), None);
        assert!(BrowserKind::Chrome.is_chromium());
        assert!(BrowserKind::Edge.is_chromium());
        assert!(!BrowserKind::Firefox.is_chromium());
        assert!(!BrowserKind::Safari.is_chromium());
        assert!(!BrowserKind::Safari.uses_native_messaging_manifest());
    }

    #[test]
    fn extension_and_site_rules_normalize_and_match() {
        let exts = parse_browser_extensions(" .ZIP, rar  7z ; .MP4 zip ").unwrap();
        assert_eq!(exts, vec!["zip", "rar", "7z", "mp4"]);
        assert!(parse_browser_extensions("bad/ext").is_err());

        let sites = normalize_excluded_sites(&[
            "https://Docs.Google.com/document/d/1",
            "*.example.test",
            "mail.example.test:8443/inbox",
            "docs.google.com",
        ])
        .unwrap();
        assert_eq!(
            sites,
            vec!["docs.google.com", "example.test", "mail.example.test"]
        );
        assert!(parse_site_host("   ").is_err());
        assert!(parse_site_host("bad host").is_err());

        let settings = BrowserSettings {
            auto_takeover: true,
            min_size_bytes: DEFAULT_MIN_SIZE_BYTES,
            extensions: exts,
            excluded_sites: sites,
        };
        assert!(settings.is_site_excluded("docs.google.com"));
        assert!(settings.is_site_excluded("sub.docs.google.com"));
        assert!(settings.is_site_excluded("sub.example.test"));
        assert!(!settings.is_site_excluded("notexample.test"));
        assert!(settings.matches_extension("archive.ZIP"));
        assert!(settings.matches_extension("mp4"));
        assert!(!settings.matches_extension("readme.txt"));
    }

    #[test]
    fn sensitive_headers_split_and_merge() {
        let input = vec![
            ("User-Agent".to_owned(), "Mozilla/5.0".to_owned()),
            ("Cookie".to_owned(), "sid=secret123".to_owned()),
            ("Authorization".to_owned(), "Bearer top-secret".to_owned()),
            ("Referer".to_owned(), "https://example.test/p".to_owned()),
        ];
        let (safe, secret) = split_sensitive_headers(&input);
        assert_eq!(safe.len(), 2);
        assert_eq!(secret.len(), 2);
        assert!(safe.iter().all(|(k, _)| !is_sensitive_header_name(k)));
        let merged = merge_ephemeral_headers(&safe, &secret);
        assert_eq!(merged.len(), 4);
        assert!(
            merged
                .iter()
                .any(|(k, v)| k == "Cookie" && v == "sid=secret123")
        );
    }

    #[test]
    fn version_outdated_comparison() {
        assert!(!is_extension_version_outdated("0.7.0", "0.7.0"));
        assert!(!is_extension_version_outdated("0.7.1", "0.7.0"));
        assert!(!is_extension_version_outdated("1.0.0", "0.7.0"));
        assert!(is_extension_version_outdated("0.6.9", "0.7.0"));
        assert!(is_extension_version_outdated("invalid", "0.7.0"));
    }

    #[test]
    fn native_manifest_build_validate_and_unix_registration() {
        let root = temp_dir("unix-reg");
        let home = root.join("home");
        let exe = root.join("solen");
        fs::write(&exe, b"bin").unwrap();
        let other_exe = root.join("solen-old");
        fs::write(&other_exe, b"old").unwrap();

        assert!(is_valid_chromium_extension_id(CHROMIUM_EXTENSION_ID));
        assert!(is_valid_chromium_extension_id(
            CHROME_WEB_STORE_EXTENSION_ID
        ));
        assert!(is_valid_chromium_extension_id(EDGE_ADDONS_EXTENSION_ID));
        let chromium_origins = allowed_chromium_origins(&[]);
        assert!(chromium_origins.contains(&format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")));
        assert!(chromium_origins.contains(&format!(
            "chrome-extension://{CHROME_WEB_STORE_EXTENSION_ID}/"
        )));
        assert!(
            chromium_origins.contains(&format!("chrome-extension://{EDGE_ADDONS_EXTENSION_ID}/"))
        );
        // 缺少正式商店 ID 的旧清单须判为 InvalidManifest 以触发启动自动更新注册
        let legacy_manifest = serde_json::json!({
            "name": NATIVE_HOST_NAME,
            "description": "Legacy",
            "path": exe.to_str().unwrap(),
            "type": "stdio",
            "allowed_origins": [format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")],
        })
        .to_string();
        assert_eq!(
            validate_native_manifest_json(BrowserKind::Chrome, &legacy_manifest, &exe),
            BrowserRegistration::NotRegistered(RegistrationIssue::InvalidManifest)
        );
        for macos in [true, false] {
            for browser in BrowserKind::NATIVE_MANIFEST_BROWSERS {
                assert_eq!(
                    inspect_unix_registration(browser, &home, macos, &exe),
                    BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest)
                );
                let written = register_unix_native_host(browser, &home, macos, &exe).unwrap();
                assert!(written.is_file());
                let raw = fs::read_to_string(&written).unwrap();
                // 确认 path 字段为纯可执行文件路径，不含命令行参数
                let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(json["path"].as_str(), exe.to_str());
                assert_eq!(json["type"].as_str(), Some("stdio"));
                assert_eq!(json["name"].as_str(), Some(NATIVE_HOST_NAME));
                assert_eq!(
                    inspect_unix_registration(browser, &home, macos, &exe),
                    BrowserRegistration::Registered
                );
                assert_eq!(
                    inspect_unix_registration(browser, &home, macos, &other_exe),
                    BrowserRegistration::NotRegistered(RegistrationIssue::PathMismatch)
                );
            }
        }
        // Windows 路径与注册表键格式校验
        assert!(
            windows_manifest_path(BrowserKind::Chrome, &root)
                .ends_with(format!("native-messaging/{NATIVE_HOST_NAME}.chromium.json"))
        );
        assert!(
            windows_manifest_path(BrowserKind::Firefox, &root)
                .ends_with(format!("native-messaging/{NATIVE_HOST_NAME}.firefox.json"))
        );
        assert!(windows_registry_subkey(BrowserKind::Edge).contains("Microsoft\\Edge"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detect_installed_macos_and_linux_paths() {
        let root = temp_dir("detect");
        let apps = root.join("Applications");
        let home = root.join("home");
        fs::create_dir_all(apps.join("Google Chrome.app")).unwrap();
        fs::create_dir_all(apps.join("Safari.app")).unwrap();
        fs::create_dir_all(home.join("Library/Application Support/Firefox")).unwrap();
        let found_mac = detect_installed_macos(Some(&home), &apps);
        assert_eq!(
            found_mac,
            vec![
                BrowserKind::Chrome,
                BrowserKind::Firefox,
                BrowserKind::Safari
            ]
        );

        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("microsoft-edge"), b"").unwrap();
        fs::create_dir_all(home.join(".mozilla/firefox")).unwrap();
        let found_linux = detect_installed_linux(Some(&home), Some(bin.as_os_str()));
        assert_eq!(found_linux, vec![BrowserKind::Edge, BrowserKind::Firefox]);

        // 内置 Safari .appex 探测
        let fake_exe = root.join("Solen.app/Contents/MacOS/solen");
        fs::create_dir_all(fake_exe.parent().unwrap()).unwrap();
        fs::write(&fake_exe, b"bin").unwrap();
        assert_eq!(
            inspect_safari_bundle(&fake_exe),
            BrowserRegistration::NotRegistered(RegistrationIssue::MissingManifest)
        );
        let appex_plist =
            root.join("Solen.app/Contents/PlugIns/SolenSafariExtension.appex/Contents/Info.plist");
        fs::create_dir_all(appex_plist.parent().unwrap()).unwrap();
        fs::write(&appex_plist, b"<plist/>").unwrap();
        assert_eq!(
            inspect_safari_bundle(&fake_exe),
            BrowserRegistration::Registered
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scoped_cookie_store_preserves_subdomain_scope_and_blocks_leaks() {
        use hs_m3u8_core::CookieStore as _;

        let target = hs_m3u8_core::Url::parse("https://www.example.com/download/123").unwrap();
        let source = hs_m3u8_core::Url::parse("https://www.example.com/files").unwrap();
        let raw_items = vec![
            ExtensionCookieItem {
                name: "sid".to_owned(),
                value: "domain-token".to_owned(),
                domain: ".example.com".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            },
            ExtensionCookieItem {
                name: "www_only".to_owned(),
                value: "host-token".to_owned(),
                domain: "www.example.com".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            },
            ExtensionCookieItem {
                name: "psl_bad".to_owned(),
                value: "leak".to_owned(),
                domain: ".co.uk".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            },
            ExtensionCookieItem {
                name: "cn_bad".to_owned(),
                value: "中文".to_owned(),
                domain: ".example.com".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            },
        ];

        let validated = validate_browser_scoped_cookies(&target, Some(&source), &raw_items);
        assert_eq!(validated.len(), 2);
        assert!(
            validated
                .iter()
                .any(|c| c.name == "sid" && c.include_subdomains)
        );
        assert!(
            validated
                .iter()
                .any(|c| c.name == "www_only" && !c.include_subdomains)
        );

        // HTTPS -> HTTP 降级一律拒绝
        let plain_target = hs_m3u8_core::Url::parse("http://www.example.com/download/123").unwrap();
        assert!(
            validate_browser_scoped_cookies(&plain_target, Some(&source), &raw_items).is_empty()
        );

        let store = ScopedCookieStore::from_browser_cookies(
            &target,
            &validated,
            &[(
                "Cookie".to_owned(),
                "sid=domain-token; extra_host=1".to_owned(),
            )],
        );

        // 原主机携带域 Cookie、host-only Cookie 与回退 host-only Cookie
        let on_www = store
            .cookie_header_value(&target)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(on_www.contains("sid=domain-token"), "{on_www}");
        assert!(on_www.contains("www_only=host-token"), "{on_www}");
        assert!(on_www.contains("extra_host=1"), "{on_www}");

        // 同站跨子域 302 目标：自动携带 Domain=.example.com Cookie，严格隔离 host-only Cookie
        let on_dl = store
            .cookie_header_value(
                &hs_m3u8_core::Url::parse("https://dl.example.com/files/pack.zip").unwrap(),
            )
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(on_dl.contains("sid=domain-token"), "{on_dl}");
        assert!(!on_dl.contains("www_only="), "{on_dl}");
        assert!(!on_dl.contains("extra_host="), "{on_dl}");

        // 跨站域名与 HTTPS -> HTTP 降级目标一律不发任何 Cookie
        assert!(
            store
                .cookie_header_value(
                    &hs_m3u8_core::Url::parse("https://other.org/files/pack.zip").unwrap()
                )
                .is_none()
        );
        assert!(
            store
                .cookie_header_value(
                    &hs_m3u8_core::Url::parse("http://dl.example.com/files/pack.zip").unwrap()
                )
                .is_none()
        );

        // 吸收 302 重定向中服务端新下发的 Set-Cookie
        let dl_url = hs_m3u8_core::Url::parse("https://dl.example.com/step1").unwrap();
        store.set_cookies(&dl_url, &["dl_ticket=step2; Path=/; Secure"]);
        let after_set = store
            .cookie_header_value(&hs_m3u8_core::Url::parse("https://dl.example.com/step2").unwrap())
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(after_set.contains("sid=domain-token"), "{after_set}");
        assert!(after_set.contains("dl_ticket=step2"), "{after_set}");
    }

    #[test]
    fn scoped_cookie_store_blocks_injection_psl_supercookie_and_expired() {
        use hs_m3u8_core::CookieStore as _;

        let target = hs_m3u8_core::Url::parse("https://a.example.co.uk/download").unwrap();
        let source = hs_m3u8_core::Url::parse("https://a.example.co.uk/page").unwrap();

        // 1. 分号 / 反斜杠属性注入与已过期 Cookie 在校验入口与构造器两层均被拦截
        let poisoned_items = vec![
            ExtensionCookieItem {
                name: "__Host-sid".to_owned(),
                value: "tok; Domain=.co.uk; Path=/".to_owned(),
                domain: "a.example.co.uk".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            },
            ExtensionCookieItem {
                name: "path_inject".to_owned(),
                value: "v".to_owned(),
                domain: "a.example.co.uk".to_owned(),
                path: "/; Domain=.co.uk".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            },
            ExtensionCookieItem {
                name: "expired_tok".to_owned(),
                value: "old".to_owned(),
                domain: "a.example.co.uk".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: false,
                expiration_date: Some(1_000.0),
            },
        ];
        assert!(
            validate_browser_scoped_cookies(&target, Some(&source), &poisoned_items).is_empty()
        );

        let direct_poisoned = vec![
            solen_plugin::Cookie {
                domain: "a.example.co.uk".to_owned(),
                include_subdomains: false,
                path: "/".to_owned(),
                secure: true,
                expires: None,
                name: "__Host-sid".to_owned(),
                value: "tok; Domain=.co.uk; Path=/".to_owned(),
            },
            solen_plugin::Cookie {
                domain: "a.example.co.uk".to_owned(),
                include_subdomains: false,
                path: "/".to_owned(),
                secure: true,
                expires: Some(1_000),
                name: "expired_tok".to_owned(),
                value: "old".to_owned(),
            },
        ];
        let store = ScopedCookieStore::from_browser_cookies(&target, &direct_poisoned, &[]);
        assert!(store.cookie_header_value(&target).is_none());
        assert!(
            store
                .cookie_header_value(
                    &hs_m3u8_core::Url::parse("https://b.other.co.uk/download").unwrap()
                )
                .is_none()
        );

        // 2. 服务端 Set-Cookie 注入公共后缀 Domain=.co.uk、跨站 Domain、非法 __Host- 均被拒绝
        store.set_cookies(
            &target,
            &[
                "super=bad; Domain=.co.uk; Path=/; Secure",
                "cross=bad; Domain=.other.co.uk; Path=/; Secure",
                "__Host-bad1=1; Domain=a.example.co.uk; Path=/; Secure",
                "__Host-bad2=1; Path=/download; Secure",
                "__Host-bad3=1; Path=/",
                "__Host-ok=good; Path=/; Secure",
            ],
        );
        let on_a = store
            .cookie_header_value(&target)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(on_a.contains("__Host-ok=good"), "{on_a}");
        assert!(!on_a.contains("super="), "{on_a}");
        assert!(!on_a.contains("cross="), "{on_a}");
        assert!(!on_a.contains("__Host-bad"), "{on_a}");
        assert!(
            store
                .cookie_header_value(
                    &hs_m3u8_core::Url::parse("https://b.other.co.uk/download").unwrap()
                )
                .is_none()
        );
        assert!(
            store
                .cookie_header_value(
                    &hs_m3u8_core::Url::parse("https://sub.example.co.uk/download").unwrap()
                )
                .is_none()
        );
    }
}
