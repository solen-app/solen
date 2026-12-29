//! 插件协议第 1 / 2 版的领域类型、线上 JSON 转换与错误分类。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

use crate::manifest::{Op, SessionMode};
use crate::ui::AccountReason;

/// `key` 操作接收的密钥接口原始响应字节上限（64 KiB）。
pub const KEY_RAW_LIMIT: usize = 64 * 1024;

/// 不作为媒体格式扩展名放行的词：下载临时后缀或常见可执行脚本/二进制后缀。
const UNSAFE_EXTENSIONS: &[&str] = &[
    "app",
    "bat",
    "cmd",
    "com",
    "command",
    "cpl",
    "description",
    "dll",
    "dmg",
    "exe",
    "hta",
    "jar",
    "js",
    "jse",
    "json",
    "lnk",
    "meta",
    "msc",
    "msi",
    "msp",
    "orig",
    "part",
    "pif",
    "pkg",
    "ps1",
    "py",
    "pyc",
    "reg",
    "scr",
    "sh",
    "so",
    "sys",
    "temp",
    "tmp",
    "uncut",
    "unknown_video",
    "vb",
    "vbe",
    "vbs",
    "wsf",
    "wsh",
    "ytdl",
];

/// 判断小写无点号扩展名是否属于禁止作为媒体或后处理输出的不安全扩展名。
pub fn is_unsafe_extension(lower_ext: &str) -> bool {
    UNSAFE_EXTENSIONS.contains(&lower_ext)
}

/// 发往网站或由插件带回的一条 Cookie。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cookie {
    /// 域名；`include_subdomains` 为真时覆盖各级子域。
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    /// 是否仅经 HTTPS 发送。
    pub secure: bool,
    /// 过期时刻（Unix 秒）；`None` 表示会话 Cookie。
    pub expires: Option<i64>,
    pub name: String,
    pub value: String,
}

/// 一次 `resolve` 请求的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveRequest {
    pub url: Url,
    /// 随请求传入插件进程的 Cookie，只走标准输入，不落盘。
    pub cookies: Vec<Cookie>,
    /// 已定下任务重新解析时传入期望的媒体编号：插件据此刷新已知条目的直链。
    pub expected_id: Option<String>,
    /// 协议 2 指定本次解析使用的已登录账号编号（无账号或匿名时为 `None`）。
    pub account_id: Option<String>,
}

impl ResolveRequest {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            cookies: Vec::new(),
            expected_id: None,
            account_id: None,
        }
    }

    /// 构造交给同一插件 `download` 操作的请求：若 `media` 给出了解析后属于该站点的 Cookie，优先复用它们以避免重复读取浏览器钥匙串。
    pub fn for_download(&self, media: &Media) -> DownloadRequest {
        let cookies = if media.cookies.is_empty() {
            self.cookies.clone()
        } else {
            media.cookies.clone()
        };
        DownloadRequest {
            url: self.url.clone(),
            cookies,
            media_id: media.id.clone(),
            account_id: self.account_id.clone(),
            speed_limit: None,
            task_id: None,
        }
    }
}

/// 一次 `download` 请求的网页来源、媒体编号、账号与限速上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    pub url: Url,
    pub cookies: Vec<Cookie>,
    /// `resolve` 返回的 `media.id`，供协议 2 插件精确拉取对应资源。
    pub media_id: String,
    /// 协议 2 指定本次下载使用的已登录账号编号。
    pub account_id: Option<String>,
    /// 宿主为该单路请求分配的字节每秒上限（`None` 表示不单独限速）。
    pub speed_limit: Option<u64>,
    /// 关联宿主任务编号（供 `multiplex` 模式追踪暂存目录 I/O 收尾与动态限速路由）。
    pub task_id: Option<i64>,
}

impl DownloadRequest {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            cookies: Vec::new(),
            media_id: String::new(),
            account_id: None,
            speed_limit: None,
            task_id: None,
        }
    }
}

/// 一次 `key` 回调请求的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRequest<'a> {
    /// 来源网页地址。
    pub url: &'a Url,
    /// HLS 密钥接口地址。
    pub key_url: &'a Url,
    /// 密钥接口返回的原始字节（不得超过 [`KEY_RAW_LIMIT`]）。
    pub raw: &'a [u8],
    /// 十六进制 IV；未知时为 `None`（线上序列化为 `null`）。
    pub iv: Option<&'a str>,
}

/// 一次 `segment` 回调请求的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRequest<'a> {
    /// 来源网页地址。
    pub url: &'a Url,
    /// 分片或 init 段地址。
    pub segment_url: &'a Url,
    /// 分片序号；未知时为 `None`（线上序列化为 `null`）。
    pub sequence: Option<u64>,
    /// 是否为 `EXT-X-MAP` init 段。
    pub init: bool,
    /// 宿主写入原始分片字节的临时文件路径（位于 `HookSession` 放行的目录内）。
    pub input: &'a Path,
    /// 插件写出处理后分片字节的临时文件路径（位于同一目录内）。
    pub output: &'a Path,
}

/// `resolve` 操作的三种成功结果。
#[derive(Debug, Clone, PartialEq)]
pub enum ResolveOutput {
    /// 单个媒体资源及其各档格式。
    Media(Box<Media>),
    /// 真正的下载目标在另一个地址（播放列表、文件或磁力链接）。
    Redirect(Redirect),
    /// 播放列表或多段视频的条目列表。
    Entries(Vec<Entry>),
}

/// `resolve` 返回的重定向目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// 插件附带的期望文件校验值（规范化为 `sha256:<64位小写hex>` 或 `md5:<32位小写hex>`）。
    pub expected_checksum: Option<String>,
}

/// 一个网页地址解析出的媒体资源。
#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    /// 来源站点标识（多站点插件用于区分不同站点，如 `Youtube`、`BiliBili`；省略时由宿主按插件编号填充）。
    pub source: String,
    /// 媒体在所属来源下的唯一编号。
    pub id: String,
    pub title: String,
    /// 插件规范化后的网页地址。
    pub page_url: Option<String>,
    /// 时长（秒）；直播或未知时为 `None`。
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub live: Live,
    pub uploader: Option<String>,
    /// 可下载的格式，按插件给出的顺序排列。
    pub formats: Vec<Format>,
    /// 可下载的文本字幕轨（人工字幕与原始自动字幕，按插件给出的顺序排列）。
    pub subtitles: Vec<SubtitleTrack>,
    /// 是否有部分格式因 DRM 保护被插件滤除。
    pub has_drm: bool,
    /// 插件诊断警告。
    pub warnings: Vec<String>,
    /// 插件因网站改版或挑战未过未能取全格式（宿主可据此尝试更新插件后重试）。
    pub incomplete: bool,
    /// 解析后属于该站点可注册域名的 Cookie。
    pub cookies: Vec<Cookie>,
    /// 插件附带的期望文件校验值（规范化为 `sha256:<64位小写hex>` 或 `md5:<32位小写hex>`）。
    pub expected_checksum: Option<String>,
}

impl Media {
    /// 查找与 `key` 完全匹配的格式。
    pub fn find(&self, key: &FormatKey) -> Option<&Format> {
        self.formats.iter().find(|format| format.key() == *key)
    }
}

/// 单条可由宿主直接拉取的单文件文本字幕轨（`.srt` / `.vtt` / `.ass` / `.ssa`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// 语言标识（如 `zh-Hans`、`zh-Hant`、`en`、`ja`）。
    pub language: String,
    /// 可选的人类可读语言名称（如 `English`、`中文（简体）`）。
    pub name: Option<String>,
    /// 是否为站点自动生成字幕。
    pub auto: bool,
    /// 小写文本字幕扩展名（白名单：`srt`、`vtt`、`ass`、`ssa`）。
    pub ext: String,
    /// 经严格校验的 `http(s)://` 单文件直链。
    pub url: String,
    /// 请求字幕时附加的请求头（已剔除 `Cookie`）。
    pub headers: Vec<(String, String)>,
    /// 发往 `url` 时附带的同源 `Cookie` 请求头值。
    pub cookie: Option<String>,
}

/// 媒体的直播状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Live {
    #[default]
    No,
    Now,
    Upcoming,
    Processing,
    Recorded,
}

/// 一个格式中的单路视频或音频信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Track {
    /// 明确不含该路流。
    Absent,
    /// 站点未标明（单文件封装常见，可能包含该路流）。
    Unknown,
    /// 编码名称，如 `avc1.640028`、`vp09.00.40.08`、`opus`、`mp4a.40.2`。
    Codec(String),
}

impl Track {
    /// 可能包含该路流（`Unknown` 或 `Codec`）。
    pub fn maybe(&self) -> bool {
        !matches!(self, Track::Absent)
    }
}

/// 格式流的传输协议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    /// HTTP(S) 单文件。
    Http,
    /// HLS（M3U8）播放列表。
    Hls,
    /// DASH 分片流。
    Dash,
    /// 其他协议标识（如 `rtmp`、`ism`、`sabr`）。
    Other(String),
}

/// 格式由谁执行下载。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadBy {
    /// HTTP 与无特殊限制的 HLS 由宿主自身引擎下载。
    #[default]
    Auto,
    /// 宿主引擎无法直接下载（如需要浏览器 TLS 指纹模拟、DASH 分片、内联密钥等），交回插件的 `download` 操作。
    Plugin,
}

/// HLS 下载过程中需要回调插件的钩子种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    Key,
    Segment,
}

/// 格式的字节大小。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub bytes: u64,
    pub exact: bool,
}

/// 一个可下载的媒体格式。
#[derive(Debug, Clone, PartialEq)]
pub struct Format {
    pub id: String,
    pub url: String,
    pub protocol: Protocol,
    /// 经白名单与字符校验过的安全文件扩展名（仅小写/大写 ASCII 字母与数字，无点号）。
    pub ext: Option<String>,
    pub video: Track,
    pub audio: Track,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    /// 总码率（kbit/s）。
    pub bitrate: Option<f64>,
    pub size: Option<Size>,
    pub note: Option<String>,
    pub language: Option<String>,
    /// 音轨语言优先级：数值越大越接近原声（`None` 为站点未标明）。
    pub language_preference: Option<i32>,
    pub dynamic_range: Option<String>,
    /// 请求 `url` 时的附加请求头（不含 `Cookie`）。
    pub headers: Vec<(String, String)>,
    /// 请求 `url` 时的 `Cookie` 头内容。
    pub cookie: Option<String>,
    /// DASH 等分片流的可选原始清单 `http(s)://` 地址（向后兼容扩展字段；供新宿主由 Rust 引擎并发接管）。
    pub manifest_url: Option<String>,
    /// 对应 `manifest_url` 域名的独立 `Cookie` 头内容（与媒体分段域严格隔离，防跨站泄漏）。
    pub manifest_cookie: Option<String>,
    /// 单次分段请求的最大字节数（`None` 表示不限）。
    pub chunk_size: Option<u64>,
    /// 最早可开始下载的时刻（Unix 秒）。
    pub available_at: Option<i64>,
    /// 下载执行方。
    pub download: DownloadBy,
    /// HLS 下载时需回调插件的钩子。
    pub hooks: Vec<HookKind>,
    /// 追加到每个 HLS 分片请求地址上的查询参数串。
    pub segment_query: Option<String>,
    /// 追加到每个 HLS 密钥请求地址上的查询参数串。
    pub key_query: Option<String>,
}

/// 重新解析后用于唯一定位同一格式的属性集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatKey {
    pub id: String,
    pub ext: Option<String>,
    pub video: Track,
    pub audio: Track,
    pub height: Option<u32>,
    pub language: Option<String>,
    /// 确切字节大小；估算值或未知时为 `None`。
    pub size: Option<u64>,
}

impl Format {
    pub fn key(&self) -> FormatKey {
        FormatKey {
            id: self.id.clone(),
            ext: self.ext.clone(),
            video: self.video.clone(),
            audio: self.audio.clone(),
            height: self.height,
            language: self.language.clone(),
            size: self.size.filter(|size| size.exact).map(|size| size.bytes),
        }
    }
}

/// 播放列表或浏览结果中的一个条目。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_lenient")]
    pub size: Option<u64>,
    #[serde(default)]
    pub expected_checksum: Option<String>,
}

/// 校验并规范化插件给出的期望哈希值：支持 `sha256:`（64 位）、`sha1:`（40 位）、`gcid:`（40 位）与 `md5:`（32 位），
/// 无前缀时按 64 位 SHA-256 或 32 位 MD5 识别；返回小写 `算法:十六进制`。
pub fn normalize_expected_checksum(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let (explicit_algo, body) = if let Some(rest) = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .or_else(|| trimmed.strip_prefix("sha-256:"))
        .or_else(|| trimmed.strip_prefix("SHA-256:"))
    {
        (Some("sha256"), rest.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("sha1:")
        .or_else(|| trimmed.strip_prefix("SHA1:"))
        .or_else(|| trimmed.strip_prefix("sha-1:"))
        .or_else(|| trimmed.strip_prefix("SHA-1:"))
    {
        (Some("sha1"), rest.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("gcid:")
        .or_else(|| trimmed.strip_prefix("GCID:"))
    {
        (Some("gcid"), rest.trim())
    } else if let Some(rest) = trimmed
        .strip_prefix("md5:")
        .or_else(|| trimmed.strip_prefix("MD5:"))
    {
        (Some("md5"), rest.trim())
    } else {
        (None, trimmed)
    };
    if !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex = body.to_ascii_lowercase();
    match (explicit_algo, hex.len()) {
        (Some("sha256") | None, 64) => Some(format!("sha256:{hex}")),
        (Some("sha1"), 40) => Some(format!("sha1:{hex}")),
        (Some("gcid"), 40) => Some(format!("gcid:{hex}")),
        (Some("md5") | None, 32) => Some(format!("md5:{hex}")),
        _ => None,
    }
}

fn deserialize_opt_u64_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(num)) => {
            num.as_u64().or_else(|| num.as_f64().and_then(whole))
        }
        _ => None,
    })
}

/// 插件进程 `claim` 操作的答复。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimAnswer {
    /// 插件支持解析该网址。
    Claim,
    /// 该网址受 DRM 保护，不可下载。
    Drm,
    /// 插件不支持该网址。
    None,
}

/// `options` 操作返回的一个动态设置候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionItem {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub label_i18n: crate::Translations,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub reason_i18n: crate::Translations,
}

fn default_true() -> bool {
    true
}

/// `search` 操作返回的一条搜索结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchItem {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub published_at: Option<i64>,
}

/// `search` 操作的响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchOutput {
    pub items: Vec<SearchItem>,
    #[serde(default)]
    pub has_more: bool,
}

/// `hello` 握手成功时插件返回的元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAck {
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub protocol: Option<u32>,
    pub ops: Vec<Op>,
    #[serde(default)]
    pub ui_version: Option<u32>,
    #[serde(default)]
    pub session: Option<SessionMode>,
    /// 协议 3 握手协商生效的契约版本映射（`claims` / `storage` / `generic` 等）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contracts: BTreeMap<String, u32>,
    /// 跟随上游包发版的插件可附带当前安装的底层包规范化版本号。
    #[serde(default)]
    pub package_version: Option<String>,
}

/// 连接层可区分的故障细类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionFault {
    /// 连接建立后在握手或读取阶段被对端重置或中断。
    Reset,
    /// 建立连接超时。
    Unreachable,
    /// 代理服务器报错或要求认证（407）。
    Proxy,
}

/// 读取浏览器 Cookie 失败的细类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookieReason {
    Missing,
    Denied,
    Encrypted,
    Locked,
    Keychain,
    Keyring,
    /// 等待系统钥匙串或密钥环授权超时（由宿主判定）。
    Stalled,
    #[serde(other)]
    Other,
}

/// 插件调用返回的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginError {
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    Login(String),
    /// 协议 2 原生账号鉴权缺失、失效或无权限（触发任务停在 `account_required` 引导登录）。
    #[error("{message}")]
    AccountRequired {
        reason: AccountReason,
        account_id: Option<String>,
        message: String,
    },
    #[error("{message}")]
    Cookies {
        reason: CookieReason,
        message: String,
    },
    #[error("{0}")]
    Geo(String),
    #[error("{0}")]
    Blocked(String),
    #[error("{0}")]
    RateLimited(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Drm(String),
    #[error("{0}")]
    Network(String),
    #[error("{detail}")]
    Connection {
        fault: ConnectionFault,
        direct: bool,
        detail: String,
    },
    #[error("{0}")]
    Changed(String),
    #[error("{0}")]
    Disk(String),
    #[error("{0}")]
    Other(String),
    /// 插件正在更新或换下（`Runner::wait_idle` 之后）。
    #[error("插件正在更换版本，请稍后再试")]
    Replacing,
    #[error("插件操作超过 {0} 秒未完成")]
    TimedOut(u64),
    /// 插件进程意外退出或返回了不符合协议的消息。
    #[error("插件进程异常：{0}")]
    Crashed(String),
    /// 同共享 `multiplex` 进程内其他请求超时或取消无响应触发整进程强杀，波及当前健康在途请求。
    #[error("共享插件进程因其他请求异常重置：{0}")]
    CollateralReset(String),
    /// 插件文件缺失、无法启动或 `hello` 自检失败。
    #[error("插件无法运行：{0}")]
    Broken(String),
    /// 系统暂时无法创建子进程（句柄耗尽、内存不足等）。
    #[error("无法启动插件进程：{0}")]
    System(String),
    /// 系统代理配置读取失败。
    #[error("{0}")]
    Proxy(String),
    #[error("已取消")]
    Cancelled,
}

/// 线上错误对象。
#[derive(Debug, Deserialize)]
pub(crate) struct WireError {
    pub kind: String,
    pub message: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
}

impl WireError {
    /// 账号授权错误会作为交互提示保存，须在错误分类之前移除代理信息。
    pub(crate) fn redact_proxy(&mut self, proxy: &str) {
        if !proxy.is_empty() {
            self.message = self
                .message
                .replace(proxy.trim_end_matches('/'), "<redacted>");
            if let Some(reason) = &mut self.reason {
                *reason = reason.replace(proxy.trim_end_matches('/'), "<redacted>");
            }
        }
    }

    pub(crate) fn into_plugin_error(self, direct: bool) -> PluginError {
        let message = self.message;
        match self.kind.as_str() {
            "unsupported" => PluginError::Unsupported(message),
            "login" => PluginError::Login(message),
            "account_required" => {
                let reason = match self.reason.as_deref() {
                    Some("missing") | None => AccountReason::Missing,
                    Some("expired") => AccountReason::Expired,
                    Some("forbidden") => AccountReason::Forbidden,
                    Some(other) => {
                        return PluginError::Crashed(format!(
                            "account_required 的 reason {other:?} 不合法"
                        ));
                    }
                };
                let account_id = self
                    .account_id
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                if let Some(id) = &account_id
                    && let Err(problem) = crate::ui::validate_account_id(id)
                {
                    return PluginError::Crashed(format!(
                        "account_required 的 account_id 不合法：{problem}"
                    ));
                }
                PluginError::AccountRequired {
                    reason,
                    account_id,
                    message,
                }
            }
            "cookies" => {
                let reason = match self.reason.as_deref() {
                    Some("missing") => CookieReason::Missing,
                    Some("denied") => CookieReason::Denied,
                    Some("encrypted") => CookieReason::Encrypted,
                    Some("locked") => CookieReason::Locked,
                    Some("keychain") => CookieReason::Keychain,
                    Some("keyring") => CookieReason::Keyring,
                    Some("stalled") => CookieReason::Stalled,
                    _ => CookieReason::Other,
                };
                PluginError::Cookies { reason, message }
            }
            "geo" => PluginError::Geo(message),
            "blocked" => PluginError::Blocked(message),
            "rate_limited" => PluginError::RateLimited(message),
            "unavailable" => PluginError::Unavailable(message),
            "drm" => PluginError::Drm(message),
            "network" => PluginError::Network(message),
            "reset" => PluginError::Connection {
                fault: ConnectionFault::Reset,
                direct,
                detail: message,
            },
            "unreachable" => PluginError::Connection {
                fault: ConnectionFault::Unreachable,
                direct,
                detail: message,
            },
            "proxy" => PluginError::Connection {
                fault: ConnectionFault::Proxy,
                direct,
                detail: message,
            },
            "changed" => PluginError::Changed(message),
            "disk" => PluginError::Disk(message),
            _ => PluginError::Other(message),
        }
    }
}

/// 将 `FormatKey` 序列化为 `download` 请求中的 `format` 对象。
pub(crate) fn format_key_wire(key: &FormatKey) -> serde_json::Value {
    fn track_wire(track: &Track) -> Option<&str> {
        match track {
            Track::Absent => Some("none"),
            Track::Unknown => None,
            Track::Codec(codec) => Some(codec.as_str()),
        }
    }
    serde_json::json!({
        "id": key.id,
        "ext": key.ext,
        "video": track_wire(&key.video),
        "audio": track_wire(&key.audio),
        "height": key.height,
        "language": key.language,
        "size": key.size,
    })
}

/// `resolve` 成功响应的线上结构：三选一（`media`、`redirect`、`entries`）。
#[derive(Deserialize)]
pub(crate) struct WireResolveOk {
    pub media: Option<WireMedia>,
    pub redirect: Option<WireRedirect>,
    pub entries: Option<Vec<Entry>>,
}

#[derive(Deserialize)]
pub(crate) struct WireRedirect {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub expected_checksum: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireMedia {
    #[serde(default)]
    pub source: Option<String>,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub page_url: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub live: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub formats: Vec<WireFormat>,
    #[serde(default)]
    pub subtitles: Vec<WireSubtitleTrack>,
    #[serde(default)]
    pub has_drm: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    #[serde(default)]
    pub expected_checksum: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireFormat {
    pub id: String,
    pub url: String,
    pub protocol: String,
    #[serde(default)]
    pub ext: Option<String>,
    #[serde(default)]
    pub video: Option<String>,
    #[serde(default)]
    pub audio: Option<String>,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub bitrate: Option<f64>,
    #[serde(default)]
    pub size: Option<WireSize>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub language_preference: Option<f64>,
    #[serde(default)]
    pub dynamic_range: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
    #[serde(default)]
    pub manifest_cookie: Option<String>,
    #[serde(default)]
    pub chunk_size: Option<f64>,
    #[serde(default)]
    pub available_at: Option<f64>,
    #[serde(default)]
    pub download: DownloadBy,
    #[serde(default)]
    pub hooks: Vec<HookKind>,
    #[serde(default)]
    pub segment_query: Option<String>,
    #[serde(default)]
    pub key_query: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireSubtitleTrack {
    pub language: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub auto: bool,
    pub ext: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookie: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WireSize {
    pub bytes: f64,
    #[serde(default = "default_true")]
    pub exact: bool,
}

impl WireResolveOk {
    pub(crate) fn into_output(self, plugin_id: &str) -> Result<ResolveOutput, String> {
        match (self.media, self.redirect, self.entries) {
            (Some(media), None, None) => {
                Ok(ResolveOutput::Media(Box::new(media.into_media(plugin_id))))
            }
            (None, Some(redirect), None) => Ok(ResolveOutput::Redirect(Redirect {
                url: redirect.url,
                headers: redirect.headers.into_iter().collect(),
                expected_checksum: redirect
                    .expected_checksum
                    .as_deref()
                    .and_then(normalize_expected_checksum),
            })),
            (None, None, Some(entries)) => Ok(ResolveOutput::Entries(entries)),
            _ => Err("resolve 的 ok 须恰好包含 media、redirect、entries 之一".to_owned()),
        }
    }
}

impl WireMedia {
    fn into_media(self, plugin_id: &str) -> Media {
        let source = self
            .source
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| plugin_id.to_owned());
        Media {
            source,
            id: self.id,
            title: self.title,
            page_url: self.page_url,
            duration: self.duration.filter(|d| d.is_finite() && *d >= 0.0),
            thumbnail: self.thumbnail,
            live: match self.live.as_deref() {
                Some("live") => Live::Now,
                Some("upcoming") => Live::Upcoming,
                Some("processing") => Live::Processing,
                Some("recorded") => Live::Recorded,
                _ => Live::No,
            },
            uploader: self.uploader,
            formats: self
                .formats
                .into_iter()
                .map(WireFormat::into_format)
                .collect(),
            subtitles: self
                .subtitles
                .into_iter()
                .filter_map(WireSubtitleTrack::into_track)
                .take(MAX_SUBTITLE_TRACKS)
                .collect(),
            has_drm: self.has_drm,
            warnings: self.warnings,
            incomplete: self.incomplete,
            cookies: self.cookies,
            expected_checksum: self
                .expected_checksum
                .as_deref()
                .and_then(normalize_expected_checksum),
        }
    }
}

impl WireFormat {
    fn into_format(self) -> Format {
        let size = self.size.and_then(|size| {
            whole(size.bytes).map(|bytes| Size {
                bytes,
                exact: size.exact,
            })
        });
        Format {
            id: self.id,
            url: self.url,
            protocol: match self.protocol.as_str() {
                "http" => Protocol::Http,
                "hls" => Protocol::Hls,
                "dash" => Protocol::Dash,
                other => Protocol::Other(other.to_owned()),
            },
            ext: sanitize_ext(self.ext),
            video: parse_track(self.video),
            audio: parse_track(self.audio),
            width: self
                .width
                .and_then(whole)
                .and_then(|w| u32::try_from(w).ok()),
            height: self
                .height
                .and_then(whole)
                .and_then(|h| u32::try_from(h).ok()),
            fps: self.fps.filter(|v| v.is_finite() && *v > 0.0),
            bitrate: self.bitrate.filter(|v| v.is_finite() && *v >= 0.0),
            size,
            note: self.note,
            language: self.language,
            language_preference: self
                .language_preference
                .filter(|p| p.is_finite())
                .map(|p| p.round() as i32),
            dynamic_range: self.dynamic_range,
            headers: self
                .headers
                .into_iter()
                .filter(|(name, _)| !name.eq_ignore_ascii_case("cookie"))
                .collect(),
            cookie: self.cookie.filter(|cookie| !cookie.is_empty()),
            manifest_url: sanitize_http_url(self.manifest_url),
            manifest_cookie: self.manifest_cookie.filter(|cookie| !cookie.is_empty()),
            chunk_size: self.chunk_size.and_then(whole).filter(|size| *size > 0),
            available_at: self
                .available_at
                .filter(|at| at.is_finite())
                .map(|at| at as i64),
            download: self.download,
            hooks: self.hooks,
            segment_query: self.segment_query.filter(|q| !q.is_empty()),
            key_query: self.key_query.filter(|q| !q.is_empty()),
        }
    }
}

/// 单个媒体允许透出的最大字幕轨条数。
const MAX_SUBTITLE_TRACKS: usize = 64;
/// 宿主可直接解析与封装的文本字幕扩展名白名单。
const ALLOWED_SUBTITLE_EXTS: &[&str] = &["srt", "vtt", "ass", "ssa"];

impl WireSubtitleTrack {
    fn into_track(self) -> Option<SubtitleTrack> {
        let language = self.language.trim();
        if language.is_empty() || language.len() > 64 || language.chars().any(char::is_control) {
            return None;
        }
        let ext = self.ext.trim().to_ascii_lowercase();
        if !ALLOWED_SUBTITLE_EXTS.contains(&ext.as_str()) {
            return None;
        }
        let url = sanitize_http_url(Some(self.url))?;
        let name = self.name.and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control))
                .then(|| trimmed.to_owned())
        });
        let headers = self
            .headers
            .into_iter()
            .filter_map(|(k, v)| {
                let key = k.trim();
                if key.is_empty()
                    || key.eq_ignore_ascii_case("cookie")
                    || key.chars().any(char::is_control)
                    || v.chars().any(char::is_control)
                {
                    return None;
                }
                Some((key.to_owned(), v))
            })
            .collect();
        let cookie = self
            .cookie
            .filter(|c| !c.is_empty() && !c.chars().any(char::is_control));
        Some(SubtitleTrack {
            language: language.to_owned(),
            name,
            auto: self.auto,
            ext,
            url,
            headers,
            cookie,
        })
    }
}

/// 仅放行严格合法的 `http://` 或 `https://` 清单地址，拒绝控制字符、反斜杠、userinfo 与非 HTTP 协议。
fn sanitize_http_url(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let valid_http = matches!(parsed.scheme(), "http" | "https")
        && parsed.has_host()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    valid_http.then(|| trimmed.to_owned())
}

/// 过滤来自插件的扩展名：只允许 1..=16 位 ASCII 字母与数字，且不在危险/内部扩展名黑名单中。
fn sanitize_ext(ext: Option<String>) -> Option<String> {
    let ext = ext?;
    if ext.is_empty()
        || ext.len() > 16
        || !ext.chars().all(|c| c.is_ascii_alphanumeric())
        || UNSAFE_EXTENSIONS
            .iter()
            .any(|bad| ext.eq_ignore_ascii_case(bad.trim()))
    {
        return None;
    }
    Some(ext)
}

fn parse_track(codec: Option<String>) -> Track {
    match codec {
        None => Track::Unknown,
        Some(codec) if codec == "none" => Track::Absent,
        Some(codec) => Track::Codec(codec),
    }
}

fn whole(value: f64) -> Option<u64> {
    (value.is_finite() && value >= 0.0).then(|| value.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_media_translates_protocol_v1_fields_and_sanitizes_extensions() {
        let raw: WireResolveOk = serde_json::from_value(serde_json::json!({
            "media": {
                "source": "Youtube",
                "id": "abc",
                "title": "标题",
                "page_url": "https://www.youtube.com/watch?v=abc",
                "duration": 12.5,
                "live": "recorded",
                "has_drm": false,
                "warnings": [],
                "incomplete": false,
                "cookies": [],
                "formats": [
                    {
                        "id": "137",
                        "url": "https://r.googlevideo.com/v",
                        "protocol": "http",
                        "ext": "mp4",
                        "video": "avc1.640028",
                        "audio": "none",
                        "width": 1920,
                        "height": 1080,
                        "fps": 30.0,
                        "bitrate": 4000.0,
                        "size": { "bytes": 1234.4, "exact": false },
                        "language_preference": -1,
                        "dynamic_range": "SDR",
                        "headers": { "User-Agent": "x", "Cookie": "leak=1" },
                        "cookie": "",
                        "chunk_size": 10485760,
                        "available_at": 1763400000
                    },
                    {
                        "id": "bad-ext",
                        "url": "https://e.example/x.m3u8",
                        "protocol": "hls",
                        "ext": "exe",
                        "size": { "bytes": 99, "exact": true },
                        "cookie": "a=b",
                        "download": "plugin",
                        "hooks": ["key"],
                        "segment_query": "token=1"
                    }
                ]
            }
        }))
        .unwrap();

        let ResolveOutput::Media(media) = raw.into_output("example").unwrap() else {
            panic!("应解析为 Media");
        };
        assert_eq!(media.live, Live::Recorded);
        assert_eq!(media.source, "Youtube");
        let [video, hls] = &media.formats[..] else {
            panic!("应有两个格式");
        };
        assert_eq!(video.protocol, Protocol::Http);
        assert_eq!(video.ext.as_deref(), Some("mp4"));
        assert_eq!(video.video, Track::Codec("avc1.640028".to_owned()));
        assert_eq!(video.audio, Track::Absent);
        assert_eq!(
            video.size,
            Some(Size {
                bytes: 1234,
                exact: false
            })
        );
        assert_eq!(
            video.headers,
            vec![("User-Agent".to_owned(), "x".to_owned())]
        );
        assert_eq!(video.cookie, None);
        assert_eq!(video.download, DownloadBy::Auto);

        assert_eq!(hls.protocol, Protocol::Hls);
        assert_eq!(hls.ext, None, "危险扩展名 exe 应被置为 None");
        assert_eq!(hls.download, DownloadBy::Plugin);
        assert_eq!(hls.hooks, vec![HookKind::Key]);
        assert_eq!(hls.segment_query.as_deref(), Some("token=1"));
        assert!(media.subtitles.is_empty());
    }

    #[test]
    fn wire_media_sanitizes_subtitles_and_filters_unsafe_entries() {
        let raw: WireResolveOk = serde_json::from_value(serde_json::json!({
            "media": {
                "source": "Youtube",
                "id": "B1r1grQiLdk",
                "title": "Linguistics",
                "formats": [],
                "subtitles": [
                    {
                        "language": " en ",
                        "name": " English ",
                        "auto": false,
                        "ext": "SRT",
                        "url": "https://subs.example.test/en.srt",
                        "headers": { "Referer": "https://www.youtube.com/", " Cookie ": "leak=1" },
                        "cookie": "sid=1"
                    },
                    {
                        "language": "ja",
                        "auto": true,
                        "ext": "vtt",
                        "url": "https://subs.example.test/ja.vtt"
                    },
                    {
                        "language": "bad-ext",
                        "ext": "json3",
                        "url": "https://subs.example.test/x.json3"
                    },
                    {
                        "language": "bad-url",
                        "ext": "srt",
                        "url": "file:///etc/passwd"
                    },
                    {
                        "language": "bad-userinfo",
                        "ext": "vtt",
                        "url": "https://user:pass@subs.example.test/a.vtt"
                    }
                ]
            }
        }))
        .unwrap();

        let ResolveOutput::Media(media) = raw.into_output("example").unwrap() else {
            panic!("应解析为 Media");
        };
        assert_eq!(media.subtitles.len(), 2);
        assert_eq!(media.subtitles[0].language, "en");
        assert_eq!(media.subtitles[0].name.as_deref(), Some("English"));
        assert!(!media.subtitles[0].auto);
        assert_eq!(media.subtitles[0].ext, "srt");
        assert_eq!(
            media.subtitles[0].headers,
            vec![("Referer".to_owned(), "https://www.youtube.com/".to_owned())]
        );
        assert_eq!(media.subtitles[0].cookie.as_deref(), Some("sid=1"));
        assert_eq!(media.subtitles[1].language, "ja");
        assert!(media.subtitles[1].auto);
        assert_eq!(media.subtitles[1].ext, "vtt");
    }
}
