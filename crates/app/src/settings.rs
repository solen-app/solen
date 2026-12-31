//! 应用的设置，与任务一起存在任务存储里。

use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::path::PathBuf;

use hs_m3u8_core::Proxy;

use crate::browser::BrowserSettings;
use crate::category::CategoryRules;
use crate::checksum::ChecksumMode;
use crate::schedule::DownloadSchedule;

/// 重名文件的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplicatePolicy {
    /// 自动在主名后编号（` 2`、` 3`……），默认
    #[default]
    AutoNumber,
    /// 停在「等你处理」询问用户（另存为、覆盖或改名）
    Ask,
}

impl DuplicatePolicy {
    pub fn code(self) -> &'static str {
        match self {
            DuplicatePolicy::AutoNumber => "auto-number",
            DuplicatePolicy::Ask => "ask",
        }
    }

    pub fn parse(code: &str) -> Option<DuplicatePolicy> {
        match code {
            "auto-number" => Some(DuplicatePolicy::AutoNumber),
            "ask" => Some(DuplicatePolicy::Ask),
            _ => None,
        }
    }
}

/// 应用自动更新策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateMode {
    /// 自动检查更新并趁队列空闲时在后台静默预下载与验签，就绪后顶栏提示重启生效（默认）
    #[default]
    AutoPrepare,
    /// 自动接收新版本通知并提示，不自动下载安装包
    NotifyOnly,
    /// 不自动检查，不建立更新广播或条件检查连接
    Manual,
}

impl UpdateMode {
    pub fn code(self) -> &'static str {
        match self {
            UpdateMode::AutoPrepare => "auto-prepare",
            UpdateMode::NotifyOnly => "notify-only",
            UpdateMode::Manual => "manual",
        }
    }

    pub fn parse(code: &str) -> Option<UpdateMode> {
        match code {
            "auto-prepare" => Some(UpdateMode::AutoPrepare),
            "notify-only" => Some(UpdateMode::NotifyOnly),
            "manual" => Some(UpdateMode::Manual),
            _ => None,
        }
    }

    /// 是否允许自动检查更新（`AutoPrepare` 与 `NotifyOnly` 均允许）。
    pub fn checks_automatically(self) -> bool {
        !matches!(self, UpdateMode::Manual)
    }

    /// 是否允许在空闲时后台静默预下载与验签。
    pub fn auto_prepares(self) -> bool {
        matches!(self, UpdateMode::AutoPrepare)
    }
}

/// 边下边播使用的播放器偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamPlayerMode {
    /// 随包内置的 Solen 双主题无边框播放器（默认）
    #[default]
    BuiltIn,
    /// 调用本机已安装的外部播放器（自动检测 IINA、PotPlayer、VLC、mpv）
    External,
}

impl StreamPlayerMode {
    pub fn code(self) -> &'static str {
        match self {
            StreamPlayerMode::BuiltIn => "builtin",
            StreamPlayerMode::External => "external",
        }
    }

    pub fn parse(code: &str) -> Option<StreamPlayerMode> {
        match code {
            "builtin" => Some(StreamPlayerMode::BuiltIn),
            "external" => Some(StreamPlayerMode::External),
            _ => None,
        }
    }
}

/// 应用的设置。
#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    /// 新建任务默认保存到的目录（绝对路径）；没设过时为 None，由界面取系统的默认目录
    pub folder: Option<PathBuf>,
    /// 探测与开始任务时请求经的代理；任务开始后不随设置改变，暂停再继续后才换
    pub proxy: Proxy,
    pub theme: Theme,
    /// None 跟随系统首选语言。
    pub language: Option<crate::Language>,
    /// BT 任务下完之后做不做种
    pub seeding: Seeding,
    /// 整个 BT 会话的上传限速，字节每秒；None 为不限
    pub upload_limit: Option<NonZeroU32>,
    /// 是否自动检查更新（与 `update_mode != UpdateMode::Manual` 保持一致，向后兼容旧接口与插件检查）
    pub check_updates: bool,
    /// 三档应用更新策略（自动预下载更新 / 仅提示不自动下载 / 不自动检查）
    pub update_mode: UpdateMode,
    /// BT 的节点连接、tracker 与 DHT 经的 SOCKS5 代理（`socks5://` 或 `socks5h://`，带端口，可带用户名与密码）；None
    /// 为直连。与 `proxy` 无关：那个只管 HTTP 的请求
    pub torrent_proxy: Option<hs_m3u8_core::Url>,
    /// BT 监听端口（1024–65535）；None 表示尚未固定，首次启动 BT 会话时随机挑选并持久化沿用
    pub torrent_port: Option<u16>,
    /// 自定义 DHT 引导节点列表（`主机:端口`）；为空时使用内置多组引导节点
    pub dht_bootstrap_nodes: Vec<String>,
    /// 网页视频与直链流媒体的画质取向（见 [`crate::web::choices`] 与 [`hs_m3u8_core::hls::VariantOrder`]）
    pub web_preference: crate::web::Preference,
    /// 画质短边上限，像素（如 1080；竖屏视频按短边比）；None 为不限。所有候选均高于上限时自动回退选最低档
    pub max_height: Option<NonZeroU32>,
    /// 没有要选的任务（单个文件、只有一档的 HLS、直播、单文件种子）开始前先停下确认（[`crate::Ask::Confirm`]）；为否
    /// 时它们粘贴后直接开始，存到建任务时给的保存目录
    pub confirm_before_start: bool,
    /// 同时最多开几个内置网页（在网页里找视频流的任务各占一个），1 到 3
    pub web_pages: u8,
    /// 打开应用时开控制协议（见 solen-control）
    pub control_enabled: bool,
    /// 控制协议监听的端口
    pub control_port: NonZeroU16,
    /// 是否开启本机 aria2 JSON-RPC 2.0 兼容层（默认关闭，开启时仅绑定 127.0.0.1 并强制 token 鉴权）
    pub aria2_enabled: bool,
    /// 本机 aria2 JSON-RPC 2.0 监听端口（默认 6800）
    pub aria2_port: NonZeroU16,
    /// 是否开启本机分权 MCP Server（默认关闭，开启时仅绑定 127.0.0.1 并强制独立高熵 Bearer Token 鉴权）
    pub mcp_enabled: bool,
    /// 本机 MCP Server 监听端口（默认 27681）
    pub mcp_port: NonZeroU16,
    /// MCP 分权开关 1：允许查询任务列表、单任务进度与汇总状态（返回数据全程脱敏；默认关闭）
    pub mcp_allow_query: bool,
    /// MCP 分权开关 2：允许调用已启用插件契约执行搜索、列表、详情与网址解析（强制排除 adult 实例；默认关闭）
    pub mcp_allow_search: bool,
    /// MCP 分权开关 3：允许创建下载任务（强制幂等键与归一化 URL 在途查重；默认关闭）
    pub mcp_allow_create: bool,
    /// MCP 创建下载附加开关：允许下载私有局域网（RFC1918 / CGNAT / ULA）地址（默认关闭；回环与云元数据始终拦截）
    pub mcp_allow_lan: bool,
    /// MCP 显式授权可访问的私有存储/已登录账号白名单（格式为 `<plugin_id>` 或 `<plugin_id>:<account_id>`；默认空）
    pub mcp_storage_grants: Vec<String>,
    /// 同时下载任务数上限（1 到 10，默认 3）；超出上限的任务进入排队
    pub max_concurrent: u8,
    /// 全局下载限速，字节每秒；None 为不限（直播录制不受此限速约束，但计入总速度）
    pub download_limit: Option<NonZeroU64>,
    /// 是否按文件/任务类型自动归入对应子目录
    pub categorize: bool,
    /// 各类型的扩展名与目录规则
    pub categories: CategoryRules,
    /// 目标文件重名时的处理方式
    pub on_duplicate: DuplicatePolicy,
    /// 单输出文件完成后的哈希校验策略
    pub checksum: ChecksumMode,
    /// 是否监听系统剪贴板中的下载链接、磁力链接与 curl 命令（默认关闭，关闭时不读取系统剪贴板）
    pub clipboard_monitor: bool,
    /// 应用退居后台或最小化时，是否在关键节点发送系统原生通知（默认开启）
    pub system_notifications: bool,
    /// 浏览器扩展的自动接管与过滤规则
    pub browser: BrowserSettings,
    /// 分时段并发数与全局限速计划
    pub schedule: DownloadSchedule,
    /// 边下边播播放器偏好（内置播放器或外部播放器）
    pub stream_player: StreamPlayerMode,
    /// 点播视频必选音轨语言标签（规范化 BCP 47，如 `zh`、`zh-Hans`、`zh-Hant`、`en`、`ja`）；源流缺失任一项时停在选轨页提示，不静默替换
    pub required_audio_languages: Vec<String>,
    /// 点播视频必选字幕语言标签（规范化 BCP 47）；源流缺失任一项时停在选轨页提示，不静默替换
    pub required_subtitle_languages: Vec<String>,
}

impl Settings {
    /// [`Settings::web_pages`] 能取的值。
    pub const WEB_PAGES: std::ops::RangeInclusive<u8> = 1..=3;
    /// [`Settings::max_concurrent`] 能取的值。
    pub const MAX_CONCURRENT: std::ops::RangeInclusive<u8> = 1..=10;
    /// [`Settings::torrent_port`] 能取的值。
    pub const TORRENT_PORT: std::ops::RangeInclusive<u16> = 1024..=65535;
    /// 没设过时的 [`Settings::control_port`]：在各平台自动分配的端口范围之外，不与临时连接相撞。
    pub const CONTROL_PORT: NonZeroU16 = NonZeroU16::new(27680).unwrap();
    /// 没设过时的 [`Settings::aria2_port`]：标准 aria2 RPC 默认端口。
    pub const ARIA2_PORT: NonZeroU16 = NonZeroU16::new(6800).unwrap();
    /// 没设过时的 [`Settings::mcp_port`]：本机分权 MCP Server 默认端口。
    pub const MCP_PORT: NonZeroU16 = NonZeroU16::new(27681).unwrap();

    /// 按「按类型分目录」规则计算任务的实际保存目录；未开启或 `auto_categorize` 为 false 时返回 `base`。
    pub fn resolve_folder(
        &self,
        base: &std::path::Path,
        auto_categorize: bool,
        category: crate::Category,
    ) -> PathBuf {
        if !self.categorize || !auto_categorize {
            return base.to_path_buf();
        }
        let lang = self.language.unwrap_or_else(crate::Language::system);
        self.categories.folder_for(category, base, lang)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            folder: None,
            proxy: Proxy::Direct,
            theme: Theme::Eclipse,
            language: None,
            seeding: Seeding::default(),
            upload_limit: None,
            check_updates: true,
            update_mode: UpdateMode::AutoPrepare,
            torrent_proxy: None,
            torrent_port: None,
            dht_bootstrap_nodes: Vec::new(),
            web_preference: crate::web::Preference::Compatible,
            max_height: None,
            confirm_before_start: false,
            web_pages: 2,
            control_enabled: false,
            control_port: Settings::CONTROL_PORT,
            aria2_enabled: false,
            aria2_port: Settings::ARIA2_PORT,
            mcp_enabled: false,
            mcp_port: Settings::MCP_PORT,
            mcp_allow_query: false,
            mcp_allow_search: false,
            mcp_allow_create: false,
            mcp_allow_lan: false,
            mcp_storage_grants: Vec::new(),
            max_concurrent: 3,
            download_limit: None,
            categorize: false,
            categories: CategoryRules::default(),
            on_duplicate: DuplicatePolicy::AutoNumber,
            checksum: ChecksumMode::Sha256,
            clipboard_monitor: false,
            system_notifications: true,
            browser: BrowserSettings::default(),
            schedule: DownloadSchedule::default(),
            stream_player: StreamPlayerMode::BuiltIn,
            required_audio_languages: Vec::new(),
            required_subtitle_languages: Vec::new(),
        }
    }
}

/// BT 任务下完之后做不做种、做到什么时候停。分享率为累计上传的与选了的文件的字节数之比，累计上传与做种时长都含之前
/// 各次运行的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seeding {
    /// 下完即停
    Off,
    /// 做种，任一条件到了即停；都为 None 时一直做到手动停
    Until {
        /// 分享率的百分数：100 为 1.0
        ratio_percent: Option<NonZeroU32>,
        /// 累计做种的分钟数
        minutes: Option<NonZeroU32>,
    },
}

impl Default for Seeding {
    /// 分享率 1.0（传回与下的一样多）或做种 24 小时，先到为准。
    fn default() -> Self {
        Seeding::Until {
            ratio_percent: NonZeroU32::new(100),
            minutes: NonZeroU32::new(24 * 60),
        }
    }
}

impl Seeding {
    /// 累计上传 `uploaded` 字节、做种 `seconds` 秒、选了的文件共 `wanted` 字节时，到了停的条件没有；不做种时总是到了。
    pub fn reached(self, uploaded: u64, wanted: u64, seconds: u64) -> bool {
        match self {
            Seeding::Off => true,
            Seeding::Until {
                ratio_percent,
                minutes,
            } => {
                let ratio = ratio_percent.is_some_and(|percent| {
                    u128::from(uploaded) * 100 >= u128::from(wanted) * u128::from(percent.get())
                });
                let time = minutes.is_some_and(|minutes| seconds >= u64::from(minutes.get()) * 60);
                ratio || time
            }
        }
    }
}

/// 外观主题：窗口背景的光与界面的强调色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    /// 日蚀：青色的光，外缘偏深蓝
    Eclipse,
    /// 血月：火红的光，外缘偏暗红
    BloodMoon,
}

/// 自定义 DHT 引导节点格式错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DhtBootstrapError {
    #[error("DHT 引导节点格式应为「主机:端口」：{0}")]
    Format(String),
    #[error("DHT 引导节点 IPv6 地址无效：{0}")]
    Ipv6(String),
    #[error("DHT 引导节点主机无效：{0}")]
    Host(String),
    #[error("DHT 引导节点端口应在 1 到 65535 之间：{0}")]
    Port(String),
}

/// 解析与校验自定义 DHT 引导节点列表：每项须为 `主机:端口`（IPv6 为 `[地址]:端口`），端口在 `1..=65535`，
/// 自动去首尾空白与去重；任一项格式无效或主机含非法字符时返回 [`DhtBootstrapError`]。
pub fn normalize_dht_bootstrap_nodes<S: AsRef<str>>(
    nodes: &[S],
) -> Result<Vec<String>, DhtBootstrapError> {
    let mut out = Vec::new();
    for raw in nodes {
        let entry = raw.as_ref().trim();
        if entry.is_empty() {
            continue;
        }
        let (host, port) = parse_dht_bootstrap_node(entry)?;
        let normalized = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        if !out.iter().any(|existing| existing == &normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// 从多行或逗号分隔文本解析自定义 DHT 引导节点列表。
pub fn parse_dht_bootstrap_text(text: &str) -> Result<Vec<String>, DhtBootstrapError> {
    let raw: Vec<&str> = text
        .split(['\n', '\r', ',', '，', ';', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    normalize_dht_bootstrap_nodes(&raw)
}

/// 校验并规范化 MCP 显式授权访问的私有存储/账号条目（`<plugin_id>` 或 `<plugin_id>:<account_id>`）：
/// 去首尾空白、禁止空段与控制字符、按字典序排序去重。
pub fn normalize_mcp_storage_grants<S: AsRef<str>>(grants: &[S]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for raw in grants {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > 192 || trimmed.chars().any(char::is_control) {
            return Err(format!("无效的 MCP 存储授权项：{trimmed}"));
        }
        if let Some((plugin_id, account_id)) = trimmed.split_once(':') {
            if plugin_id.is_empty() || account_id.is_empty() || account_id.contains(':') {
                return Err(format!("无效的 MCP 账号授权格式：{trimmed}"));
            }
            solen_plugin::validate_account_id(account_id)?;
        }
        out.push(trimmed.to_owned());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// 解析单个 DHT 引导节点（`主机:端口` 或 `[IPv6]:端口`），返回 `(host, port)`。
pub fn parse_dht_bootstrap_node(entry: &str) -> Result<(String, u16), DhtBootstrapError> {
    let entry = entry.trim();
    let (host, port_str) = if let Some(rest) = entry.strip_prefix('[') {
        let (host, tail) = rest
            .split_once("]:")
            .ok_or_else(|| DhtBootstrapError::Format(entry.to_owned()))?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(DhtBootstrapError::Ipv6(entry.to_owned()));
        }
        (host, tail)
    } else {
        let (host, port) = entry
            .rsplit_once(':')
            .ok_or_else(|| DhtBootstrapError::Format(entry.to_owned()))?;
        if host.is_empty()
            || host.contains(':')
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(DhtBootstrapError::Host(entry.to_owned()));
        }
        (host, port)
    };
    let port: u16 = port_str
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| DhtBootstrapError::Port(entry.to_owned()))?;
    Ok((host.to_ascii_lowercase(), port))
}

/// 常见语言主标签映射：(规范短码, ISO 639-2/T, ISO 639-2/B)
const TRACK_LANG_ALIASES: &[(&str, &str, &str)] = &[
    ("zh", "zho", "chi"),
    ("en", "eng", "eng"),
    ("ja", "jpn", "jpn"),
    ("ko", "kor", "kor"),
    ("fr", "fra", "fre"),
    ("de", "deu", "ger"),
    ("es", "spa", "spa"),
    ("pt", "por", "por"),
    ("ru", "rus", "rus"),
    ("it", "ita", "ita"),
    ("ar", "ara", "ara"),
    ("hi", "hin", "hin"),
    ("th", "tha", "tha"),
    ("vi", "vie", "vie"),
    ("id", "ind", "ind"),
    ("ms", "msa", "may"),
    ("nl", "nld", "dut"),
    ("pl", "pol", "pol"),
    ("tr", "tur", "tur"),
    ("uk", "ukr", "ukr"),
    ("sv", "swe", "swe"),
    ("no", "nor", "nor"),
    ("da", "dan", "dan"),
    ("fi", "fin", "fin"),
    ("cs", "ces", "cze"),
    ("el", "ell", "gre"),
    ("he", "heb", "heb"),
    ("hu", "hun", "hun"),
    ("ro", "ron", "rum"),
    ("sk", "slk", "slo"),
    ("bg", "bul", "bul"),
    ("fa", "fas", "per"),
    ("yue", "yue", "yue"),
    ("cmn", "cmn", "cmn"),
];

fn canonical_primary_lang(subtag: &str) -> String {
    let lower = subtag.to_ascii_lowercase();
    for &(short, iso2t, iso2b) in TRACK_LANG_ALIASES {
        if lower == short || lower == iso2t || lower == iso2b {
            return short.to_owned();
        }
    }
    lower
}

/// 必选音轨/字幕语言标签解析错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrackLanguageError {
    #[error("语言标签不能为空")]
    Empty,
    #[error("语言标签过长：{0}")]
    TooLong(String),
    #[error("无效的语言标签：{0}")]
    InvalidTag(String),
    #[error("无效的主语言代码：{0}")]
    InvalidPrimary(String),
    #[error("必选语言最多设置 16 项（当前 {0} 项）")]
    TooMany(usize),
}

/// 规范化单个轨道必选语言标签（BCP 47 / ISO 639），如 `zho` → `zh`、`zh_CN` → `zh-Hans`、`zh-TW` → `zh-Hant`。
pub fn normalize_track_language_tag(raw: &str) -> Result<String, TrackLanguageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TrackLanguageError::Empty);
    }
    if trimmed.len() > 32 {
        return Err(TrackLanguageError::TooLong(trimmed.to_owned()));
    }
    let lower_whole = trimmed.to_ascii_lowercase();
    if lower_whole == "chs" {
        return Ok("zh-Hans".to_owned());
    }
    if lower_whole == "cht" {
        return Ok("zh-Hant".to_owned());
    }
    let parts: Vec<&str> = trimmed.split(['-', '_']).collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || p.len() > 8 || !p.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(TrackLanguageError::InvalidTag(trimmed.to_owned()));
    }
    let first = parts[0].to_ascii_lowercase();
    if first == "und"
        || !(2..=3).contains(&first.len())
        || !first.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return Err(TrackLanguageError::InvalidPrimary(trimmed.to_owned()));
    }
    let primary = canonical_primary_lang(&first);
    if parts.len() == 1 {
        return Ok(primary);
    }
    let rest_lower: Vec<String> = parts[1..].iter().map(|s| s.to_ascii_lowercase()).collect();
    if primary == "zh" {
        if rest_lower
            .iter()
            .any(|s| matches!(s.as_str(), "hans" | "cn" | "sg" | "chs"))
        {
            return Ok("zh-Hans".to_owned());
        }
        if rest_lower
            .iter()
            .any(|s| matches!(s.as_str(), "hant" | "tw" | "hk" | "mo" | "cht"))
        {
            return Ok("zh-Hant".to_owned());
        }
    }
    let mut formatted = primary;
    for sub in &rest_lower {
        formatted.push('-');
        if sub.len() == 4 && sub.bytes().all(|b| b.is_ascii_alphabetic()) {
            let mut chars = sub.chars();
            if let Some(c) = chars.next() {
                formatted.push(c.to_ascii_uppercase());
                formatted.push_str(chars.as_str());
            }
        } else if sub.len() == 2 && sub.bytes().all(|b| b.is_ascii_alphabetic()) {
            formatted.push_str(&sub.to_ascii_uppercase());
        } else {
            formatted.push_str(sub);
        }
    }
    Ok(formatted)
}

/// 校验、规范化并保序去重必选轨道语言标签列表（最多 16 项）。
pub fn normalize_track_languages<S: AsRef<str>>(
    tags: &[S],
) -> Result<Vec<String>, TrackLanguageError> {
    let mut out = Vec::new();
    for raw in tags {
        let s = raw.as_ref().trim();
        if s.is_empty() {
            continue;
        }
        let normalized = normalize_track_language_tag(s)?;
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&normalized))
        {
            out.push(normalized);
        }
    }
    if out.len() > 16 {
        return Err(TrackLanguageError::TooMany(out.len()));
    }
    Ok(out)
}

/// 从逗号、分号、空格或换行分隔的输入文本解析必选轨道语言标签列表。
pub fn parse_track_languages_text(text: &str) -> Result<Vec<String>, TrackLanguageError> {
    let parts: Vec<&str> = text
        .split(['\n', '\r', ',', '，', ';', '；', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    normalize_track_languages(&parts)
}

/// 判断候选轨道语言 `candidate` 是否满足必选语言 `required`：
/// - `required` 仅含主语言（如 `zh`、`en`、`ja`）时匹配同主语言的任意变体（含 ISO 639-2 `zho`/`chi`/`eng`/`jpn` 及 `zh-Hans`/`zh-Hant`）；
/// - `required` 含简繁或地区子标签（如 `zh-Hans` vs `zh-Hant`）时严格核对对应子标签家族，绝不拿简体充当繁体或静默跨语言替换。
pub fn track_language_matches(required: &str, candidate: Option<&str>) -> bool {
    let Some(cand_raw) = candidate.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(req_norm) = normalize_track_language_tag(required) else {
        return false;
    };
    let cand_parts: Vec<String> = cand_raw
        .split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let Some(cand_first) = cand_parts.first() else {
        return false;
    };
    if cand_first == "und" {
        return false;
    }
    let req_parts: Vec<String> = req_norm.split('-').map(str::to_ascii_lowercase).collect();
    let req_primary = &req_parts[0];
    let cand_primary = canonical_primary_lang(cand_first);
    let primary_ok = cand_primary == *req_primary
        || (req_primary == "zh" && req_parts.len() == 1 && cand_primary == "cmn");
    if !primary_ok {
        return false;
    }
    if req_parts.len() == 1 {
        return true;
    }
    let cand_subs = &cand_parts[1..];
    if req_norm.eq_ignore_ascii_case("zh-Hans") {
        return cand_subs
            .iter()
            .any(|s| matches!(s.as_str(), "hans" | "cn" | "sg" | "chs"))
            || cand_raw.eq_ignore_ascii_case("chs");
    }
    if req_norm.eq_ignore_ascii_case("zh-Hant") {
        return cand_subs
            .iter()
            .any(|s| matches!(s.as_str(), "hant" | "tw" | "hk" | "mo" | "cht"))
            || cand_raw.eq_ignore_ascii_case("cht");
    }
    req_parts[1..]
        .iter()
        .all(|wanted| cand_subs.iter().any(|found| found == wanted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn until(ratio_percent: u32, minutes: u32) -> Seeding {
        Seeding::Until {
            ratio_percent: NonZeroU32::new(ratio_percent),
            minutes: NonZeroU32::new(minutes),
        }
    }

    #[test]
    fn seeding_stops_at_whichever_comes_first() {
        let wanted = 1_000;
        // 默认：分享率 1.0 或 24 小时
        let default = Seeding::default();
        assert!(!default.reached(999, wanted, 24 * 3600 - 1));
        assert!(default.reached(1_000, wanted, 0));
        assert!(default.reached(0, wanted, 24 * 3600));
        // 只按分享率（150%）：时长再长也不停
        let ratio = until(150, 0);
        assert!(!ratio.reached(1_499, wanted, u64::MAX));
        assert!(ratio.reached(1_500, wanted, 0));
        // 都不限：一直做；不做种：总是到了
        assert!(!until(0, 0).reached(u64::MAX, wanted, u64::MAX));
        assert!(Seeding::Off.reached(0, wanted, 0));
        // 大数不溢出
        assert!(!until(u32::MAX, 0).reached(u64::MAX, u64::MAX, 0));
    }

    #[test]
    fn dht_bootstrap_nodes_parse_dedup_and_reject_invalid_entries() {
        let parsed = parse_dht_bootstrap_text(
            "DHT.Libtorrent.Org:25401, router.bt.ouinet.work:6881\n[2001:db8::1]:6881\ndht.libtorrent.org:25401",
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                "dht.libtorrent.org:25401",
                "router.bt.ouinet.work:6881",
                "[2001:db8::1]:6881",
            ]
        );
        assert!(parse_dht_bootstrap_text("").unwrap().is_empty());
        assert!(parse_dht_bootstrap_text("no-port").is_err());
        assert!(parse_dht_bootstrap_text("host:0").is_err());
        assert!(parse_dht_bootstrap_text("bad host:6881").is_err());
        assert!(parse_dht_bootstrap_text("[not-ipv6]:6881").is_err());
    }

    #[test]
    fn stream_player_mode_round_trips_codes() {
        assert_eq!(StreamPlayerMode::default(), StreamPlayerMode::BuiltIn);
        assert_eq!(StreamPlayerMode::BuiltIn.code(), "builtin");
        assert_eq!(StreamPlayerMode::External.code(), "external");
        assert_eq!(
            StreamPlayerMode::parse("builtin"),
            Some(StreamPlayerMode::BuiltIn)
        );
        assert_eq!(
            StreamPlayerMode::parse("external"),
            Some(StreamPlayerMode::External)
        );
        assert_eq!(StreamPlayerMode::parse("unknown"), None);
    }

    #[test]
    fn track_language_normalization_and_matching_distinguish_scripts_and_iso_codes() {
        let parsed = parse_track_languages_text("zho, zh_TW, ENG, jpn, zh-cn, zh-Hant").unwrap();
        assert_eq!(parsed, vec!["zh", "zh-Hant", "en", "ja", "zh-Hans"]);

        assert!(track_language_matches("zh", Some("zho")));
        assert!(track_language_matches("zh", Some("chi")));
        assert!(track_language_matches("zh", Some("zh-Hans")));
        assert!(track_language_matches("zh", Some("zh-TW")));
        assert!(track_language_matches("en", Some("eng")));
        assert!(track_language_matches("ja", Some("jpn")));

        // 明确指定繁中时绝不匹配简中或未标简繁的泛 zh
        assert!(track_language_matches("zh-Hant", Some("zh-TW")));
        assert!(track_language_matches("zh-Hant", Some("zh-Hant-HK")));
        assert!(!track_language_matches("zh-Hant", Some("zh-Hans")));
        assert!(!track_language_matches("zh-Hant", Some("zh-CN")));
        assert!(!track_language_matches("zh-Hant", Some("zh")));
        assert!(!track_language_matches("ja", Some("en")));
        assert!(!track_language_matches("en", Some("und")));
        assert!(!track_language_matches("en", None));
    }
}
