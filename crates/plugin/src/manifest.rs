//! 插件清单（`plugin.json`）与声明式认领规则的解析和静态校验。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

use crate::compat::{
    HostCompat, IncompatReason, MIN_CAPABILITY_SOLEN_VERSION, MIN_INSTANCE_PRESETS_SOLEN_VERSION,
    MIN_PROTOCOL_V3_SOLEN_VERSION, SolenVersion,
};
use crate::contracts::{CONTRACT_VERSION_1, ProvidesSpec};

/// 插件协议第 1 版（向后兼容旧版插件）。
pub const PROTOCOL_VERSION: u32 = 1;
/// 插件协议第 2 版（支持多路复用会话、原生界面与账号生命周期）。
pub const PROTOCOL_V2: u32 = 2;
/// 插件协议第 3 版（支持 `provides` 契约协商、位置与通用列表/搜索能力）。
pub const PROTOCOL_V3: u32 = 3;
/// 原生插件界面协议第 1 版。
pub const UI_PROTOCOL_V1: u32 = 1;
/// 原生插件界面协议第 2 版，支持资源导航、多选与内嵌头像。
pub const UI_PROTOCOL_V2: u32 = 2;
pub(crate) const UI_VERSIONS: [u32; 2] = [UI_PROTOCOL_V1, UI_PROTOCOL_V2];

/// `ui.entries` 允许声明的最大浏览入口个数。
const MAX_UI_ENTRIES: usize = 16;
/// `ui.entries[].label` 允许的最大字节长度。
const MAX_UI_ENTRY_LABEL_LEN: usize = 64;

/// 插件编号的最大字节长度。
const MAX_ID_LEN: usize = 64;

/// 清单或认领规则不合法。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ManifestError(pub String);

/// 从目录或 JSON 加载插件时的错误：区分与当前宿主不兼容和清单本身不合法。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadError {
    /// 清单声明了当前宿主不满足的版本、协议、界面版本或运行时要求。
    #[error("{0}")]
    Incompatible(IncompatReason),
    /// 清单语法、字段值、能力下限、入口文件或认领规则不合法。
    #[error("{0}")]
    Manifest(#[from] ManifestError),
}

/// 插件提供的显示文本。键与设置值、媒体标题、权限和诊断信息均不参与翻译。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<String, String>")]
pub struct Translations(std::sync::Arc<BTreeMap<String, String>>);

impl TryFrom<BTreeMap<String, String>> for Translations {
    type Error = ManifestError;

    fn try_from(entries: BTreeMap<String, String>) -> Result<Self, ManifestError> {
        for (tag, text) in &entries {
            if !matches!(tag.as_str(), "en" | "zh-Hans" | "zh-Hant") {
                return Err(ManifestError(format!("不支持的语言标识 {tag}")));
            }
            if text.trim().is_empty() || text.chars().any(char::is_control) {
                return Err(ManifestError(format!("{tag} 译文为空或含控制字符")));
            }
        }
        Ok(Self(entries.into()))
    }
}

impl Translations {
    /// 索引解析专用：保留当前支持的语言键并校验其非空且不含控制字符，忽略未来版本新增的未知语言键。
    pub(crate) fn from_map_lossy(entries: BTreeMap<String, String>) -> Result<Self, ManifestError> {
        let mut filtered = BTreeMap::new();
        for (tag, text) in entries {
            if !matches!(tag.as_str(), "en" | "zh-Hans" | "zh-Hant") {
                continue;
            }
            if text.trim().is_empty() || text.chars().any(char::is_control) {
                return Err(ManifestError(format!("{tag} 译文为空或含控制字符")));
            }
            filtered.insert(tag, text);
        }
        Ok(Self(filtered.into()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, tag: &str) -> Option<&str> {
        self.0.get(tag).map(String::as_str)
    }
}

impl ManifestError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// 插件声明实现的操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Resolve,
    Download,
    Claim,
    Options,
    Key,
    Segment,
    Search,
    Login,
    Browse,
    Logout,
    Cleanup,
    #[serde(rename = "claims.resolve_url")]
    ClaimsResolveUrl,
    #[serde(rename = "video.categories")]
    VideoCategories,
    #[serde(rename = "video.search")]
    VideoSearch,
    #[serde(rename = "video.browse")]
    VideoBrowse,
    #[serde(rename = "video.detail")]
    VideoDetail,
    #[serde(rename = "video.resolve")]
    VideoResolve,
    #[serde(rename = "video.validate_instance")]
    VideoValidateInstance,
    #[serde(rename = "torrent.search")]
    TorrentSearch,
    #[serde(rename = "torrent.files")]
    TorrentFiles,
    #[serde(rename = "torrent.validate_instance")]
    TorrentValidateInstance,
    #[serde(rename = "storage.roots")]
    StorageRoots,
    #[serde(rename = "storage.list")]
    StorageList,
    #[serde(rename = "storage.resolve")]
    StorageResolve,
    #[serde(rename = "generic.search")]
    GenericSearch,
    #[serde(rename = "generic.list")]
    GenericList,
    #[serde(rename = "postprocess.run")]
    PostprocessRun,
    #[serde(rename = "cloud.offload")]
    CloudOffload,
    #[serde(rename = "cloud.poll")]
    CloudPoll,
    #[serde(rename = "cloud.files")]
    CloudFiles,
    #[serde(rename = "cloud.link")]
    CloudLink,
    #[serde(rename = "cloud.cleanup")]
    CloudCleanup,
}

impl Op {
    /// 协议中的字段值。
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Resolve => "resolve",
            Op::Download => "download",
            Op::Claim => "claim",
            Op::Options => "options",
            Op::Key => "key",
            Op::Segment => "segment",
            Op::Search => "search",
            Op::Login => "login",
            Op::Browse => "browse",
            Op::Logout => "logout",
            Op::Cleanup => "cleanup",
            Op::ClaimsResolveUrl => "claims.resolve_url",
            Op::VideoCategories => "video.categories",
            Op::VideoSearch => "video.search",
            Op::VideoBrowse => "video.browse",
            Op::VideoDetail => "video.detail",
            Op::VideoResolve => "video.resolve",
            Op::VideoValidateInstance => "video.validate_instance",
            Op::TorrentSearch => "torrent.search",
            Op::TorrentFiles => "torrent.files",
            Op::TorrentValidateInstance => "torrent.validate_instance",
            Op::StorageRoots => "storage.roots",
            Op::StorageList => "storage.list",
            Op::StorageResolve => "storage.resolve",
            Op::GenericSearch => "generic.search",
            Op::GenericList => "generic.list",
            Op::PostprocessRun => "postprocess.run",
            Op::CloudOffload => "cloud.offload",
            Op::CloudPoll => "cloud.poll",
            Op::CloudFiles => "cloud.files",
            Op::CloudLink => "cloud.link",
            Op::CloudCleanup => "cloud.cleanup",
        }
    }

    /// 从字符串解析宿主认识的业务操作名称。
    pub fn parse_known(raw: &str) -> Option<Self> {
        match raw {
            "resolve" => Some(Op::Resolve),
            "download" => Some(Op::Download),
            "claim" => Some(Op::Claim),
            "options" => Some(Op::Options),
            "key" => Some(Op::Key),
            "segment" => Some(Op::Segment),
            "search" => Some(Op::Search),
            "login" => Some(Op::Login),
            "browse" => Some(Op::Browse),
            "logout" => Some(Op::Logout),
            "cleanup" => Some(Op::Cleanup),
            "claims.resolve_url" => Some(Op::ClaimsResolveUrl),
            "video.categories" => Some(Op::VideoCategories),
            "video.search" => Some(Op::VideoSearch),
            "video.browse" => Some(Op::VideoBrowse),
            "video.detail" => Some(Op::VideoDetail),
            "video.resolve" => Some(Op::VideoResolve),
            "video.validate_instance" => Some(Op::VideoValidateInstance),
            "torrent.search" => Some(Op::TorrentSearch),
            "torrent.files" => Some(Op::TorrentFiles),
            "torrent.validate_instance" => Some(Op::TorrentValidateInstance),
            "storage.roots" => Some(Op::StorageRoots),
            "storage.list" => Some(Op::StorageList),
            "storage.resolve" => Some(Op::StorageResolve),
            "generic.search" => Some(Op::GenericSearch),
            "generic.list" => Some(Op::GenericList),
            "postprocess.run" => Some(Op::PostprocessRun),
            "cloud.offload" => Some(Op::CloudOffload),
            "cloud.poll" => Some(Op::CloudPoll),
            "cloud.files" => Some(Op::CloudFiles),
            "cloud.link" => Some(Op::CloudLink),
            "cloud.cleanup" => Some(Op::CloudCleanup),
            _ => None,
        }
    }

    /// 是否为仅在 `protocol >= 2` 中可用的操作。
    pub fn requires_protocol_v2(self) -> bool {
        matches!(self, Op::Login | Op::Browse | Op::Logout | Op::Cleanup)
    }

    /// 是否为仅在 `protocol >= 3` 中可用的契约操作。
    pub fn requires_protocol_v3(self) -> bool {
        matches!(
            self,
            Op::ClaimsResolveUrl
                | Op::VideoCategories
                | Op::VideoSearch
                | Op::VideoBrowse
                | Op::VideoDetail
                | Op::VideoResolve
                | Op::VideoValidateInstance
                | Op::TorrentSearch
                | Op::TorrentFiles
                | Op::TorrentValidateInstance
                | Op::StorageRoots
                | Op::StorageList
                | Op::StorageResolve
                | Op::GenericSearch
                | Op::GenericList
                | Op::PostprocessRun
                | Op::CloudOffload
                | Op::CloudPoll
                | Op::CloudFiles
                | Op::CloudLink
                | Op::CloudCleanup
        )
    }
}

/// 判断字符串是否为禁止写入业务 `ops` 的底层传输控制原语。
pub(crate) fn is_transport_primitive(raw: &str) -> bool {
    matches!(raw, "hello" | "cancel" | "control" | "shutdown")
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 随应用提供的运行时种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    Python,
    QuickJs,
}

impl RuntimeKind {
    /// `hello.runtimes` 中的键名。
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeKind::Python => "python",
            RuntimeKind::QuickJs => "quickjs",
        }
    }
}

impl fmt::Display for RuntimeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_runtimes() -> Vec<RuntimeKind> {
    vec![RuntimeKind::Python]
}

/// 插件向用户申请的权限。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Permission {
    /// 读取本机浏览器的登录信息（需访问浏览器数据目录与系统钥匙串，进程不隔离）。
    #[serde(rename = "browser-cookies")]
    BrowserCookies,
    /// 允许认领规则不限定主机（`"any_host": true`）。
    #[serde(rename = "any-host")]
    AnyHost,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::BrowserCookies => "browser-cookies",
            Permission::AnyHost => "any-host",
        }
    }

    /// 从字符串解析宿主认识的权限名称。
    pub fn parse_known(raw: &str) -> Option<Self> {
        match raw {
            "browser-cookies" => Some(Permission::BrowserCookies),
            "any-host" => Some(Permission::AnyHost),
            _ => None,
        }
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 插件进程不启用操作系统沙盒隔离的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnisolatedReason {
    /// 清单声明了 `browser-cookies` 权限，需访问本机浏览器数据目录与系统钥匙串/密钥环。
    BrowserCookiesPermission,
    /// 当前运行环境不支持子进程沙盒隔离。
    Platform(solen_sandbox::UnsupportedReason),
}

impl fmt::Display for UnisolatedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnisolatedReason::BrowserCookiesPermission => f.write_str("需读取本机浏览器的登录信息"),
            UnisolatedReason::Platform(reason) => reason.fmt(f),
        }
    }
}

/// 插件子进程在当前机器上的隔离运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// 在沙盒与责任链隔离下运行（只读运行时与插件包、只写专属数据目录与下载任务目录、仅允许联网）。
    Isolated(solen_sandbox::Backend),
    /// 未启用沙盒隔离及具体原因。
    Unisolated(UnisolatedReason),
}

impl Isolation {
    /// 是否在操作系统沙盒隔离下运行。
    pub fn is_isolated(self) -> bool {
        matches!(self, Isolation::Isolated(_))
    }
}

impl fmt::Display for Isolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Isolation::Isolated(_) => f.write_str("隔离 · 只能联网"),
            Isolation::Unisolated(reason) => write!(f, "未隔离 · {reason}"),
        }
    }
}

/// 协议 2 会话模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// 池化单飞请求/响应进程（省略 `session` 时的默认模式）。
    #[default]
    Stateless,
    /// 常驻单进程全双工按 `id` 多路复用。
    Multiplex,
}

impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionMode::Stateless => "stateless",
            SessionMode::Multiplex => "multiplex",
        }
    }
}

/// `mode: "multiplex"` 下的隔离与驻留粒度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    /// 按账号隔离（每个已登录账号独立目录与进程，登录在临时槽运行）。
    Account,
    /// 按插件单实例共享进程（多账号数据存在同一目录内，由请求顶层 `account_id` 区分）。
    Plugin,
}

impl SessionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionScope::Account => "account",
            SessionScope::Plugin => "plugin",
        }
    }
}

/// 清单中的 `session` 声明（仅 `protocol >= 2` 可用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSpec {
    pub mode: SessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SessionScope>,
}

/// `ui.entries[].op` 允许的操作种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiEntryOp {
    Browse,
}

/// 插件详情页暴露的浏览入口定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiEntry {
    pub key: String,
    pub op: UiEntryOp,
    pub label: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub label_i18n: Translations,
    /// 为 true 时该入口需要已登录的有效账号；宿主未登录时直接置灰并跳过匿名拉起。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_account: bool,
}

/// 清单中的 `ui` 声明（仅 `protocol >= 2` 可用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiSpec {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<UiEntry>,
}

/// 更新渠道的依赖解析规则。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSpec {
    /// 解析依赖时是否接收预发布版本。
    #[serde(default)]
    pub prerelease: bool,
}

/// `enum` 类型设置项的固定候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnumOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub label_i18n: crate::Translations,
}

/// 插件声明的一项设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingDef {
    pub key: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub title_i18n: crate::Translations,
    #[serde(flatten)]
    pub kind: SettingKind,
}

impl<'de> Deserialize<'de> for SettingDef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawSettingDef {
            key: String,
            title: String,
            #[serde(default)]
            title_i18n: crate::Translations,
            #[serde(rename = "type")]
            kind_type: String,
            default: Option<serde_json::Value>,
            options: Option<Vec<EnumOption>>,
        }

        let raw = RawSettingDef::deserialize(deserializer)?;
        let kind = match raw.kind_type.as_str() {
            "string" => {
                if raw.options.is_some() {
                    return Err(serde::de::Error::custom(
                        "string 类型设置项不允许携带 options 字段",
                    ));
                }
                let default = match raw.default {
                    None => String::new(),
                    Some(serde_json::Value::String(s)) => s,
                    Some(_) => {
                        return Err(serde::de::Error::custom(
                            "string 类型设置项的 default 须为字符串",
                        ));
                    }
                };
                SettingKind::String { default }
            }
            "secret" => {
                if raw.default.is_some() || raw.options.is_some() {
                    return Err(serde::de::Error::custom(
                        "secret 类型设置项不允许携带 default 或 options 字段",
                    ));
                }
                SettingKind::Secret
            }
            "bool" => {
                if raw.options.is_some() {
                    return Err(serde::de::Error::custom(
                        "bool 类型设置项不允许携带 options 字段",
                    ));
                }
                let default = match raw.default {
                    None => false,
                    Some(serde_json::Value::Bool(b)) => b,
                    Some(_) => {
                        return Err(serde::de::Error::custom(
                            "bool 类型设置项的 default 须为布尔值",
                        ));
                    }
                };
                SettingKind::Bool { default }
            }
            "enum" => {
                let options = raw
                    .options
                    .ok_or_else(|| serde::de::Error::missing_field("options"))?;
                let default = match raw.default {
                    Some(serde_json::Value::String(s)) => s,
                    None => return Err(serde::de::Error::missing_field("default")),
                    Some(_) => {
                        return Err(serde::de::Error::custom(
                            "enum 类型设置项的 default 须为字符串",
                        ));
                    }
                };
                SettingKind::Enum { options, default }
            }
            "choice" => {
                if raw.options.is_some() {
                    return Err(serde::de::Error::custom(
                        "choice 类型设置项不允许携带静态 options 字段",
                    ));
                }
                let default = match raw.default {
                    None => String::new(),
                    Some(serde_json::Value::String(s)) => s,
                    Some(_) => {
                        return Err(serde::de::Error::custom(
                            "choice 类型设置项的 default 须为字符串",
                        ));
                    }
                };
                SettingKind::Choice { default }
            }
            other => {
                return Err(serde::de::Error::unknown_variant(
                    other,
                    &["string", "secret", "bool", "enum", "choice"],
                ));
            }
        };
        Ok(SettingDef {
            key: raw.key,
            title: raw.title,
            title_i18n: raw.title_i18n,
            kind,
        })
    }
}

/// 设置项的值类型与默认值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SettingKind {
    String {
        #[serde(default)]
        default: String,
    },
    Secret,
    Bool {
        #[serde(default)]
        default: bool,
    },
    Enum {
        options: Vec<EnumOption>,
        default: String,
    },
    /// 可选项在运行时经插件的 `options` 操作查询。
    Choice {
        #[serde(default)]
        default: String,
    },
}

impl SettingDef {
    /// 未在存储中配置时传给 `hello.settings` 的初始 JSON 值。
    pub fn default_json(&self) -> serde_json::Value {
        match &self.kind {
            SettingKind::String { default }
            | SettingKind::Enum { default, .. }
            | SettingKind::Choice { default } => serde_json::Value::String(default.clone()),
            SettingKind::Secret => serde_json::Value::String(String::new()),
            SettingKind::Bool { default } => serde_json::Value::Bool(*default),
        }
    }
}

/// 认领规则中的主机模式：精确主机或 `*.` 开头的各级子域。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostPattern {
    /// 精确匹配该主机（小写 ASCII / Punycode），如 `youtube.com`。
    Exact(String),
    /// 匹配该域名的各级子域（不含域名本身），清单写作 `*.youtube.com`，内部存 `youtube.com`。
    Subdomains(String),
}

impl HostPattern {
    /// 解析并规范化主机模式；含协议、端口、路径、空标签或额外通配符时报错。
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let (wildcard, domain) = match raw.strip_prefix("*.") {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        if domain.is_empty()
            || domain.contains('*')
            || domain.contains('/')
            || domain.contains(':')
            || domain.contains('?')
            || domain.contains('#')
            || domain.contains('@')
            || domain.starts_with('.')
            || domain.ends_with('.')
            || domain.contains("..")
            || domain.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Err(ManifestError::new(format!("主机模式 {raw:?} 不合法")));
        }
        let parsed = Url::parse(&format!("https://{domain}/"))
            .map_err(|error| ManifestError::new(format!("主机模式 {raw:?} 无法解析：{error}")))?;
        let Some(canonical) = parsed.host_str() else {
            return Err(ManifestError::new(format!("主机模式 {raw:?} 缺少主机名")));
        };
        let is_ip = canonical.starts_with('[') || canonical.parse::<std::net::IpAddr>().is_ok();
        if is_ip && wildcard {
            return Err(ManifestError::new(format!(
                "IP 地址不能使用子域通配：{raw:?}"
            )));
        }
        let canonical = canonical.to_ascii_lowercase();
        Ok(if wildcard {
            HostPattern::Subdomains(canonical)
        } else {
            HostPattern::Exact(canonical)
        })
    }

    /// 清单与 `site_plugin` 表中的规范字符串写法（如 `example.com` 或 `*.example.com`）。
    pub fn as_pattern_str(&self) -> String {
        match self {
            HostPattern::Exact(host) => host.clone(),
            HostPattern::Subdomains(domain) => format!("*.{domain}"),
        }
    }

    /// 规范化后的小写主机 `host` 是否命中此模式。
    pub fn matches_host(&self, host: &str) -> bool {
        match self {
            HostPattern::Exact(exact) => host == exact,
            HostPattern::Subdomains(domain) => is_subdomain_of(host, domain),
        }
    }

    /// 两个主机模式的交集：非空时仍是一个精确主机或子域通配模式。
    pub fn intersection(&self, other: &Self) -> Option<HostPattern> {
        match (self, other) {
            (HostPattern::Exact(a), HostPattern::Exact(b)) => {
                (a == b).then(|| HostPattern::Exact(a.clone()))
            }
            (HostPattern::Exact(exact), HostPattern::Subdomains(domain))
            | (HostPattern::Subdomains(domain), HostPattern::Exact(exact)) => {
                is_subdomain_of(exact, domain).then(|| HostPattern::Exact(exact.clone()))
            }
            (HostPattern::Subdomains(a), HostPattern::Subdomains(b)) => {
                if a == b || is_subdomain_of(a, b) {
                    Some(HostPattern::Subdomains(a.clone()))
                } else if is_subdomain_of(b, a) {
                    Some(HostPattern::Subdomains(b.clone()))
                } else {
                    None
                }
            }
        }
    }
}

impl fmt::Display for HostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_pattern_str())
    }
}

impl Serialize for HostPattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_pattern_str())
    }
}

impl<'de> Deserialize<'de> for HostPattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        HostPattern::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// `host` 是否为 `domain` 的严格子域（`a.b.com` 是 `b.com` 的子域，`b.com` 自身不是）。
pub(crate) fn is_subdomain_of(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .and_then(|prefix| prefix.strip_suffix('.'))
        .is_some_and(|sub| !sub.is_empty())
}

/// 认领规则中的拒绝原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refuse {
    /// 网站内容受 DRM 加密保护，不提供下载。
    Drm,
}

/// 一条声明式网址认领规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRule {
    /// 匹配的主机列表；`any_host` 为假时必填。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostPattern>,
    /// 匹配任意主机（需插件声明 `any-host` 权限且给出 `pattern`）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub any_host: bool,
    /// 网址正则（`fancy-regex` 语法）；省略时匹配 `hosts` 下的全部 http(s) 网址。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// 命中后直接拒绝的原因（如 `"drm"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refuse: Option<Refuse>,
    /// 正则在宿主侧存在差异，插件已安装时需向进程的 `claim` 操作确认。
    #[serde(default, skip_serializing_if = "is_false")]
    pub ask: bool,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// 清单里 `claims` 字段的两种写法：内联数组，或包内 JSON 文件的相对路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClaimsSource {
    Inline(Vec<ClaimRule>),
    File(String),
}

impl Default for ClaimsSource {
    fn default() -> Self {
        ClaimsSource::Inline(Vec::new())
    }
}

/// 插件清单（`plugin.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub protocol: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_solen_version: Option<SolenVersion>,
    pub name: String,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub name_i18n: crate::Translations,
    /// 可选短徽标（1–4 个 ASCII 字母或数字，如 `TG`、`S3`），供紧凑轨道槽位展示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    /// 可选插件包内光栅图标相对路径（仅允许 `.png` / `.jpg` / `.jpeg` / `.webp`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub description_i18n: crate::Translations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub entry: String,
    pub ops: Vec<Op>,
    #[serde(default = "default_runtimes")]
    pub runtimes: Vec<RuntimeKind>,
    /// 允许通过 `host.http` 访问的域名白名单（未声明 `any-host` 权限时生效）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<HostPattern>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<Permission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: BTreeMap<String, ChannelSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<SettingDef>,
    #[serde(default)]
    pub claims: ClaimsSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<UiSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provides: Option<ProvidesSpec>,
}

/// 目录中已读出并完成静态校验（含外部 `claims` 文件与正则编译）的插件定义。
#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub rules: Vec<ClaimRule>,
}

impl Manifest {
    /// 解析 JSON 文本并校验清单自身字段（外部 `claims` 文件在 [`LoadedPlugin::load`] 中读取校验）。
    pub fn parse_json(json: &str) -> Result<Self, ManifestError> {
        inspect_raw_manifest(json, None).map_err(|error| match error {
            LoadError::Manifest(err) => err,
            LoadError::Incompatible(reason) => ManifestError::new(reason.to_string()),
        })?;
        let manifest: Manifest = serde_json::from_str(json)
            .map_err(|error| ManifestError::new(format!("plugin.json 解析失败：{error}")))?;
        manifest.validate_self()?;
        if let ClaimsSource::Inline(rules) = &manifest.claims {
            manifest.validate_rules(rules)?;
        }
        Ok(manifest)
    }

    /// 结合当前宿主兼容要求解析清单：在严格字段反序列化前先核对 `min_solen_version`、`protocol`、`ui.version` 与 `runtimes`。
    pub fn parse_json_for_host(json: &str, host: &HostCompat) -> Result<Self, LoadError> {
        inspect_raw_manifest(json, Some(host))?;
        let manifest: Manifest = serde_json::from_str(json)
            .map_err(|error| ManifestError::new(format!("plugin.json 解析失败：{error}")))?;
        manifest.validate_self()?;
        if let ClaimsSource::Inline(rules) = &manifest.claims {
            manifest.validate_rules(rules)?;
        }
        Ok(manifest)
    }

    /// 清单生效的会话模式与隔离粒度（省略 `session` 时默认为 `stateless`）。
    pub fn effective_session(&self) -> (SessionMode, Option<SessionScope>) {
        match self.session {
            Some(spec) => (spec.mode, spec.scope),
            None => (SessionMode::Stateless, None),
        }
    }

    /// 是否为纯 QuickJS-NG 插件（`runtimes` 仅含 `"quickjs"`，不依赖 CPython）。
    pub fn is_quickjs_only(&self) -> bool {
        self.runtimes.contains(&RuntimeKind::QuickJs)
            && !self.runtimes.contains(&RuntimeKind::Python)
    }

    /// 清单声明的界面协议版本（未声明 `ui` 时为 `None`）。
    pub fn ui_version(&self) -> Option<u32> {
        self.ui.as_ref().map(|ui| ui.version)
    }

    /// 此清单实际用到的能力要求的最低 Solen 版本；纯 0.6.x 兼容的协议 1 清单返回 `None`。
    pub fn required_min_solen_version(&self) -> Option<SolenVersion> {
        if self
            .provides
            .as_ref()
            .is_some_and(ProvidesSpec::uses_instance_presets)
        {
            return Some(MIN_INSTANCE_PRESETS_SOLEN_VERSION);
        }
        if self.protocol >= PROTOCOL_V3
            || self.provides.is_some()
            || !self.network.is_empty()
            || self.is_quickjs_only()
            || self.ops.iter().any(|op| op.requires_protocol_v3())
        {
            return Some(MIN_PROTOCOL_V3_SOLEN_VERSION);
        }
        let uses_i18n = !self.name_i18n.is_empty()
            || !self.description_i18n.is_empty()
            || self.settings.iter().any(|setting| {
                !setting.title_i18n.is_empty()
                    || match &setting.kind {
                        SettingKind::Enum { options, .. } => {
                            options.iter().any(|opt| !opt.label_i18n.is_empty())
                        }
                        _ => false,
                    }
            })
            || self
                .ui
                .as_ref()
                .is_some_and(|ui| ui.entries.iter().any(|e| !e.label_i18n.is_empty()))
            || self.provides.as_ref().is_some_and(ProvidesSpec::uses_i18n);
        if self.protocol >= 2
            || self.ui.is_some()
            || self.session.is_some()
            || uses_i18n
            || self.min_solen_version.is_some()
        {
            Some(MIN_CAPABILITY_SOLEN_VERSION)
        } else {
            None
        }
    }

    /// 清单是否可被 0.6.x 旧宿主解析安装（仅协议 1 且不含 `min_solen_version`、`ui`、`session`、译文字段等 0.7.0 新增字段）。
    pub fn is_legacy_compatible(&self) -> bool {
        self.required_min_solen_version().is_none()
    }

    /// 校验除外部认领文件内容外的清单字段与约束。
    pub fn validate_self(&self) -> Result<(), ManifestError> {
        if !matches!(self.protocol, PROTOCOL_VERSION | PROTOCOL_V2 | PROTOCOL_V3) {
            return Err(ManifestError::new(format!(
                "不支持的插件协议版本 {}（当前支持 {}、{}、{}）",
                self.protocol, PROTOCOL_VERSION, PROTOCOL_V2, PROTOCOL_V3
            )));
        }
        if self.protocol < PROTOCOL_V2 && (self.ui.is_some() || self.session.is_some()) {
            return Err(ManifestError::new(
                "protocol < 2 的插件清单禁止声明 ui 或 session",
            ));
        }
        if self.protocol < PROTOCOL_V3 && self.provides.is_some() {
            return Err(ManifestError::new(
                "protocol < 3 的插件清单禁止声明 provides",
            ));
        }
        if let Some(min_ver) = self.min_solen_version
            && min_ver < MIN_CAPABILITY_SOLEN_VERSION
        {
            return Err(ManifestError::new(format!(
                "min_solen_version 不能低于 {MIN_CAPABILITY_SOLEN_VERSION}（0.6.x 无法解析该字段，兼容旧版请省略）"
            )));
        }
        if let Some(required) = self.required_min_solen_version() {
            match self.min_solen_version {
                Some(declared) if declared >= required => {}
                Some(declared) => {
                    return Err(ManifestError::new(format!(
                        "清单使用了需要 Solen {required} 及以上版本的能力，min_solen_version（{declared}）不能低于 {required}"
                    )));
                }
                None => {
                    return Err(ManifestError::new(format!(
                        "清单使用了需要 Solen {required} 及以上版本的能力，必须声明 min_solen_version（不低于 {required}）"
                    )));
                }
            }
        }
        validate_identifier(&self.id, "插件编号 id")?;
        if self.name.trim().is_empty() {
            return Err(ManifestError::new("插件名称 name 不能为空"));
        }
        if let Some(badge) = &self.badge
            && (badge.is_empty()
                || badge.len() > 4
                || !badge.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(ManifestError::new(
                "badge 存在时须为 1–4 个 ASCII 字母或数字",
            ));
        }
        if let Some(icon) = &self.icon {
            validate_rel_path(icon, "icon")?;
            let allowed_ext = std::path::Path::new(icon)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "png" | "jpg" | "jpeg" | "webp"
                    )
                });
            if !allowed_ext {
                return Err(ManifestError::new(
                    "icon 仅支持 .png / .jpg / .jpeg / .webp 光栅图片",
                ));
            }
        }
        validate_version(&self.version)?;
        if let Some(desc) = &self.description
            && desc.trim().is_empty()
        {
            return Err(ManifestError::new("description 存在时不能为空"));
        }
        if let Some(author) = &self.author
            && author.trim().is_empty()
        {
            return Err(ManifestError::new("author 存在时不能为空"));
        }
        validate_rel_path(&self.entry, "entry")?;
        if self.runtimes.is_empty() {
            return Err(ManifestError::new("runtimes 不能为空"));
        }
        ensure_unique(&self.runtimes, "runtimes")?;
        ensure_unique(&self.network, "network")?;
        for pattern in &self.network {
            validate_manifest_network_pattern(pattern)?;
        }
        let entry_ext = std::path::Path::new(&self.entry)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        if self.is_quickjs_only() {
            if !matches!(entry_ext.as_deref(), Some("js" | "mjs")) {
                return Err(ManifestError::new(format!(
                    "纯 QuickJS 插件入口文件 {} 须为 .js 或 .mjs 脚本",
                    self.entry
                )));
            }
            if !self.requires.is_empty() {
                return Err(ManifestError::new(
                    "纯 QuickJS 插件不得声明 Python 依赖 requires",
                ));
            }
            if self.follow.is_some() {
                return Err(ManifestError::new(
                    "纯 QuickJS 插件不得声明 Python 上游跟随 follow",
                ));
            }
        } else if entry_ext.as_deref() != Some("py") {
            return Err(ManifestError::new(format!(
                "入口文件 {} 须为 .py 脚本",
                self.entry
            )));
        }
        if self.ops.is_empty() {
            return Err(ManifestError::new("ops 至少要声明一项操作"));
        }
        ensure_unique(&self.ops, "ops")?;
        if self.protocol < PROTOCOL_V2 {
            for op in &self.ops {
                if op.requires_protocol_v2() {
                    return Err(ManifestError::new(format!(
                        "操作 {op} 仅在 protocol >= 2 时可用"
                    )));
                }
            }
        }
        if self.protocol < PROTOCOL_V3 {
            for op in &self.ops {
                if op.requires_protocol_v3() {
                    return Err(ManifestError::new(format!(
                        "操作 {op} 仅在 protocol >= 3 时可用"
                    )));
                }
            }
        }
        ensure_unique(&self.permissions, "permissions")?;

        // 校验 session 与 ops 的组合约束
        if let Some(session) = &self.session {
            match session.mode {
                SessionMode::Stateless => {
                    if session.scope.is_some() {
                        return Err(ManifestError::new(
                            "session.mode 为 stateless 时禁止声明 scope",
                        ));
                    }
                }
                SessionMode::Multiplex => {
                    let Some(scope) = session.scope else {
                        return Err(ManifestError::new(
                            "session.mode 为 multiplex 时必须显式声明 scope（account 或 plugin）",
                        ));
                    };
                    if scope == SessionScope::Account && !self.ops.contains(&Op::Login) {
                        return Err(ManifestError::new(
                            "session.scope 为 account 时 ops 必须包含 login",
                        ));
                    }
                }
            }
        }

        // 校验 ui 与 ops 的双向一致性
        if let Some(ui) = &self.ui {
            if !UI_VERSIONS.contains(&ui.version) {
                return Err(ManifestError::new(format!(
                    "不支持的界面协议版本 {}（当前支持 {UI_VERSIONS:?}）",
                    ui.version
                )));
            }
            if ui.entries.len() > MAX_UI_ENTRIES {
                return Err(ManifestError::new(format!(
                    "ui.entries 最多允许 {MAX_UI_ENTRIES} 项，当前为 {} 项",
                    ui.entries.len()
                )));
            }
            let mut entry_keys = BTreeSet::new();
            for entry in &ui.entries {
                validate_identifier(&entry.key, "ui.entries[].key")?;
                if !entry_keys.insert(entry.key.as_str()) {
                    return Err(ManifestError::new(format!(
                        "ui.entries 中 key 重复：{}",
                        entry.key
                    )));
                }
                let trimmed = entry.label.trim();
                if trimmed.is_empty()
                    || entry.label.len() > MAX_UI_ENTRY_LABEL_LEN
                    || entry.label.chars().any(char::is_control)
                {
                    return Err(ManifestError::new(format!(
                        "ui.entries[{}] 的 label 不能为空、不能含控制字符且不超过 {MAX_UI_ENTRY_LABEL_LEN} 字节",
                        entry.key
                    )));
                }
            }
        }

        let has_login = self.ops.contains(&Op::Login);
        let has_browse = self.ops.contains(&Op::Browse);
        let has_logout = self.ops.contains(&Op::Logout);
        let has_cleanup = self.ops.contains(&Op::Cleanup);
        let is_account_scope = matches!(
            self.session,
            Some(SessionSpec {
                mode: SessionMode::Multiplex,
                scope: Some(SessionScope::Account),
            })
        );

        if (has_login || has_browse) && self.ui.is_none() {
            return Err(ManifestError::new(
                "声明 login 或 browse 操作时必须同时声明 ui.version",
            ));
        }
        let browse_entry_count = self.ui.as_ref().map_or(0, |ui| {
            ui.entries
                .iter()
                .filter(|e| e.op == UiEntryOp::Browse)
                .count()
        });
        if has_browse && browse_entry_count == 0 {
            return Err(ManifestError::new(
                "ops 声明 browse 时，ui.entries 必须至少包含一个 op 为 browse 的入口",
            ));
        }
        if browse_entry_count > 0 && !has_browse {
            return Err(ManifestError::new(
                "ui.entries 包含 browse 入口时，ops 必须声明 browse",
            ));
        }
        let any_entry_requires_account = self
            .ui
            .as_ref()
            .is_some_and(|ui| ui.entries.iter().any(|e| e.requires_account));
        if any_entry_requires_account && !has_login {
            return Err(ManifestError::new(
                "ui.entries 声明 requires_account 时，ops 必须包含 login",
            ));
        }
        if has_logout && !has_login {
            return Err(ManifestError::new("ops 声明 logout 时必须同时声明 login"));
        }
        if has_login && !is_account_scope && !has_logout {
            return Err(ManifestError::new(
                "非 scope: \"account\" 的插件声明 login 时，ops 必须同时包含 logout 以清理自管凭据",
            ));
        }
        if has_cleanup && !self.ops.contains(&Op::Download) {
            return Err(ManifestError::new(
                "ops 声明 cleanup 时必须同时声明 download",
            ));
        }

        if let Some(provides) = &self.provides {
            provides.validate()?;
            if let Some(claims_spec) = &provides.claims {
                let expanded = claims_spec.to_claim_rules();
                validate_claim_rules(&expanded, &self.permissions, &self.ops)?;
            }
            if provides.storage.is_some() {
                for required in [Op::StorageRoots, Op::StorageList, Op::StorageResolve] {
                    if !self.ops.contains(&required) {
                        return Err(ManifestError::new(format!(
                            "provides.storage 要求 ops 包含 {required}"
                        )));
                    }
                }
            }
            if let Some(generic) = &provides.generic {
                if generic.search.is_some() && !self.ops.contains(&Op::GenericSearch) {
                    return Err(ManifestError::new(
                        "provides.generic.search 要求 ops 包含 generic.search",
                    ));
                }
                if !generic.lists.is_empty() && !self.ops.contains(&Op::GenericList) {
                    return Err(ManifestError::new(
                        "provides.generic.lists 要求 ops 包含 generic.list",
                    ));
                }
                if generic.lists.iter().any(|entry| entry.requires_account) && !has_login {
                    return Err(ManifestError::new(
                        "provides.generic.lists 声明 requires_account 时，ops 必须包含 login",
                    ));
                }
            }
            if let Some(video) = &provides.video {
                for required in [Op::VideoDetail, Op::VideoResolve] {
                    if !self.ops.contains(&required) {
                        return Err(ManifestError::new(format!(
                            "provides.video 要求 ops 包含 {required}"
                        )));
                    }
                }
                if video.search && !self.ops.contains(&Op::VideoSearch) {
                    return Err(ManifestError::new(
                        "provides.video.search 为 true 时要求 ops 包含 video.search",
                    ));
                }
                if video.browse {
                    for required in [Op::VideoCategories, Op::VideoBrowse] {
                        if !self.ops.contains(&required) {
                            return Err(ManifestError::new(format!(
                                "provides.video.browse 为 true 时要求 ops 包含 {required}"
                            )));
                        }
                    }
                }
                if video.instances.is_some() && !self.ops.contains(&Op::VideoValidateInstance) {
                    return Err(ManifestError::new(
                        "provides.video.instances 要求 ops 包含 video.validate_instance",
                    ));
                }
            }
            if let Some(torrent) = &provides.torrent {
                if torrent.search && !self.ops.contains(&Op::TorrentSearch) {
                    return Err(ManifestError::new(
                        "provides.torrent.search 为 true 时要求 ops 包含 torrent.search",
                    ));
                }
                if torrent.files && !self.ops.contains(&Op::TorrentFiles) {
                    return Err(ManifestError::new(
                        "provides.torrent.files 为 true 时要求 ops 包含 torrent.files",
                    ));
                }
                if torrent.instances.is_some() && !self.ops.contains(&Op::TorrentValidateInstance) {
                    return Err(ManifestError::new(
                        "provides.torrent.instances 要求 ops 包含 torrent.validate_instance",
                    ));
                }
            }
            if provides.postprocess.is_some() && !self.ops.contains(&Op::PostprocessRun) {
                return Err(ManifestError::new(
                    "provides.postprocess 要求 ops 包含 postprocess.run",
                ));
            }
            if provides.cloud.is_some() {
                for required in [
                    Op::CloudOffload,
                    Op::CloudPoll,
                    Op::CloudFiles,
                    Op::CloudLink,
                ] {
                    if !self.ops.contains(&required) {
                        return Err(ManifestError::new(format!(
                            "provides.cloud 要求 ops 包含 {required}"
                        )));
                    }
                }
            }
        }

        for req in &self.requires {
            if req.trim().is_empty() {
                return Err(ManifestError::new("requires 中不能有空项"));
            }
        }
        for channel in self.channels.keys() {
            validate_identifier(channel, "渠道名")?;
        }
        let mut setting_keys = BTreeSet::new();
        for setting in &self.settings {
            validate_identifier(&setting.key, "设置项 key")?;
            if !setting_keys.insert(setting.key.as_str()) {
                return Err(ManifestError::new(format!(
                    "设置项 key 重复：{}",
                    setting.key
                )));
            }
            if setting.title.trim().is_empty() {
                return Err(ManifestError::new(format!(
                    "设置项 {} 的 title 不能为空",
                    setting.key
                )));
            }
            match &setting.kind {
                SettingKind::Enum { options, default } => {
                    if options.is_empty() {
                        return Err(ManifestError::new(format!(
                            "枚举设置项 {} 的 options 不能为空",
                            setting.key
                        )));
                    }
                    let mut values = BTreeSet::new();
                    for opt in options {
                        if opt.label.trim().is_empty() {
                            return Err(ManifestError::new(format!(
                                "枚举设置项 {} 的选项名称不能为空",
                                setting.key
                            )));
                        }
                        if !values.insert(opt.value.as_str()) {
                            return Err(ManifestError::new(format!(
                                "枚举设置项 {} 的选项值重复：{}",
                                setting.key, opt.value
                            )));
                        }
                    }
                    if !values.contains(default.as_str()) {
                        return Err(ManifestError::new(format!(
                            "枚举设置项 {} 的默认值 {:?} 不在 options 中",
                            setting.key, default
                        )));
                    }
                }
                SettingKind::Choice { .. } => {
                    if !self.ops.contains(&Op::Options) {
                        return Err(ManifestError::new(format!(
                            "设置项 {} 使用 choice 类型时，ops 须包含 options",
                            setting.key
                        )));
                    }
                }
                SettingKind::String { .. } | SettingKind::Secret | SettingKind::Bool { .. } => {}
            }
        }
        if let ClaimsSource::File(path) = &self.claims {
            validate_rel_path(path, "claims")?;
        }
        if let Some(build) = &self.build {
            validate_rel_path(build, "build")?;
        }
        if let Some(follow) = &self.follow {
            let target = canonical_package_name(follow);
            if target.is_empty() {
                return Err(ManifestError::new("follow 包名不能为空"));
            }
            let declared = self
                .requires
                .iter()
                .any(|req| requirement_package_name(req) == target);
            if !declared {
                return Err(ManifestError::new(format!(
                    "follow 指定的包 {follow:?} 未在 requires 中声明"
                )));
            }
        }
        Ok(())
    }

    /// 校验认领规则集合与清单权限、操作声明的一致性，并编译检查每条正则。
    pub fn validate_rules(&self, rules: &[ClaimRule]) -> Result<(), ManifestError> {
        validate_claim_rules(rules, &self.permissions, &self.ops)
    }

    /// 合并已存设置值（缺少的键按清单默认值补齐，多余的键忽略）为发给 `hello.settings` 的对象。
    pub fn effective_settings(
        &self,
        stored: &BTreeMap<String, serde_json::Value>,
    ) -> BTreeMap<String, serde_json::Value> {
        self.settings
            .iter()
            .map(|def| {
                let value = stored
                    .get(&def.key)
                    .cloned()
                    .unwrap_or_else(|| def.default_json());
                (def.key.clone(), value)
            })
            .collect()
    }

    /// 该插件在当前机器上启动子进程时的隔离方式，见 [`Isolation::of`]。
    pub fn isolation(&self) -> Isolation {
        Isolation::of(&self.permissions)
    }

    /// 该插件在指定数据目录 `data_path` 上启动子进程时的实际隔离方式，见 [`Isolation::of_in`]。
    pub fn isolation_in(&self, data_path: Option<&Path>) -> Isolation {
        Isolation::of_in(&self.permissions, data_path)
    }
}

impl Isolation {
    /// 声明了权限 `permissions` 的插件在当前机器上启动子进程时的隔离方式：未声明 `browser-cookies` 且当前系统支持
    /// 沙盒时一律隔离。
    pub fn of(permissions: &[Permission]) -> Isolation {
        Self::of_in(permissions, None)
    }

    /// 声明了权限 `permissions` 的插件在给定数据目录 `data_path` 上的实际隔离方式（Windows 下额外核对目标磁盘是否支持持久文件权限）。
    pub fn of_in(permissions: &[Permission], data_path: Option<&Path>) -> Isolation {
        if permissions.contains(&Permission::BrowserCookies) {
            return Isolation::Unisolated(UnisolatedReason::BrowserCookiesPermission);
        }
        let sup = match data_path {
            Some(path) => solen_sandbox::support_for_path(path),
            None => solen_sandbox::support(),
        };
        match sup {
            solen_sandbox::Support::Supported(backend) => Isolation::Isolated(backend),
            solen_sandbox::Support::Unsupported(reason) => {
                Isolation::Unisolated(UnisolatedReason::Platform(reason))
            }
        }
    }
}

impl LoadedPlugin {
    /// 从本地目录加载插件：读取 `plugin.json`、核对入口脚本存在、加载并校验认领规则。
    pub fn load(dir: &Path) -> Result<Self, ManifestError> {
        Self::load_inner(dir, None).map_err(|error| match error {
            LoadError::Manifest(err) => err,
            LoadError::Incompatible(reason) => ManifestError::new(reason.to_string()),
        })
    }

    /// 从本地目录加载插件并在安装依赖、启动进程之前核对与 `host` 的兼容性。
    pub fn load_for_host(dir: &Path, host: &HostCompat) -> Result<Self, LoadError> {
        Self::load_inner(dir, Some(host))
    }

    fn load_inner(dir: &Path, host: Option<&HostCompat>) -> Result<Self, LoadError> {
        let dir = std::path::absolute(dir).map_err(|error| {
            ManifestError::new(format!("规整插件目录 {} 失败：{error}", dir.display()))
        })?;
        let manifest_path = dir.join("plugin.json");
        let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
            ManifestError::new(format!("读取 {} 失败：{error}", manifest_path.display()))
        })?;
        inspect_raw_manifest(&text, host)?;
        let manifest: Manifest = serde_json::from_str(&text).map_err(|error| {
            ManifestError::new(format!("{} 解析失败：{error}", manifest_path.display()))
        })?;
        manifest.validate_self()?;
        let entry_path = resolve_rel_path(&dir, &manifest.entry);
        if !entry_path.is_file() {
            return Err(
                ManifestError::new(format!("入口脚本不存在：{}", entry_path.display())).into(),
            );
        }
        if manifest.is_quickjs_only() {
            crate::host_ops::scan_quickjs_package_sources(&dir).map_err(ManifestError::new)?;
        }
        let mut rules = match &manifest.claims {
            ClaimsSource::Inline(rules) => rules.clone(),
            ClaimsSource::File(rel) => {
                let claims_path = resolve_rel_path(&dir, rel);
                let claims_text = std::fs::read_to_string(&claims_path).map_err(|error| {
                    ManifestError::new(format!(
                        "读取认领文件 {} 失败：{error}",
                        claims_path.display()
                    ))
                })?;
                serde_json::from_str::<Vec<ClaimRule>>(&claims_text).map_err(|error| {
                    ManifestError::new(format!("{} 解析失败：{error}", claims_path.display()))
                })?
            }
        };
        if let Some(claims_spec) = manifest.provides.as_ref().and_then(|p| p.claims.as_ref()) {
            rules.extend(claims_spec.to_claim_rules());
        }
        manifest.validate_rules(&rules)?;
        Ok(LoadedPlugin {
            dir,
            manifest,
            rules,
        })
    }

    /// 入口脚本的绝对路径。
    pub fn entry_path(&self) -> PathBuf {
        resolve_rel_path(&self.dir, &self.manifest.entry)
    }
}

/// 校验清单 `network` 白名单项：禁止插件作者自声明 `localhost` 或回环/私网/链路本地/未指定 IP，
/// 防止绕过宿主 SSRF 防护（自建内网服务须由用户在插件设置或实例字段中亲自配置）。
fn validate_manifest_network_pattern(pattern: &HostPattern) -> Result<(), ManifestError> {
    let raw = match pattern {
        HostPattern::Exact(h) | HostPattern::Subdomains(h) => h.trim_end_matches('.'),
    };
    let lower = raw.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "metadata"
        || lower == "metadata.google.internal"
        || lower == "metadata.goog"
        || lower == "instance-data"
    {
        return Err(ManifestError::new(format!(
            "清单 network 白名单禁止声明本机或云元数据主机：{raw}"
        )));
    }
    let unbracketed = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>()
        && !crate::host_ops::is_public_unicast_ip(ip)
    {
        return Err(ManifestError::new(format!(
            "清单 network 白名单禁止声明非公网 IP 地址：{raw}"
        )));
    }
    Ok(())
}

/// 原始 `plugin.json` 兼容预检结果：返回该清单是否可由 0.6.x 旧宿主解析安装。
///
/// 在严格 `Manifest` 反序列化之前运行，以便对高版本 Solen、协议 2、不兼容界面协议或未来新字段给出明确的兼容性错误。
pub(crate) fn inspect_raw_manifest(
    json: &str,
    host: Option<&HostCompat>,
) -> Result<bool, LoadError> {
    let raw: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| ManifestError::new(format!("plugin.json 解析失败：{error}")))?;
    let Some(obj) = raw.as_object() else {
        return Err(ManifestError::new("plugin.json 顶层须为 JSON 对象").into());
    };
    let Some(protocol_val) = obj.get("protocol") else {
        return Err(ManifestError::new("plugin.json 缺少必填字段 protocol").into());
    };
    let Some(protocol) = protocol_val
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
    else {
        return Err(ManifestError::new("plugin.json 的 protocol 须为正整数").into());
    };
    if protocol == 0 {
        return Err(ManifestError::new("plugin.json 的 protocol 须为正整数").into());
    }

    let has_min_key = obj.contains_key("min_solen_version");
    let min_solen_version = match obj.get("min_solen_version") {
        None => None,
        Some(value) => {
            let Some(text) = value.as_str() else {
                return Err(
                    ManifestError::new("min_solen_version 须为 主.次.修订 格式的字符串").into(),
                );
            };
            let parsed = SolenVersion::parse(text)?;
            if parsed < MIN_CAPABILITY_SOLEN_VERSION {
                return Err(ManifestError::new(format!(
                    "min_solen_version 不能低于 {MIN_CAPABILITY_SOLEN_VERSION}（0.6.x 无法解析该字段，兼容旧版请省略）"
                ))
                .into());
            }
            Some(parsed)
        }
    };

    let has_ui_key = obj.contains_key("ui");
    let has_session_key = obj.contains_key("session");
    let has_provides_key = obj.contains_key("provides");
    let has_network_key = obj.contains_key("network");
    if protocol < PROTOCOL_V2 && (has_ui_key || has_session_key) {
        return Err(
            ManifestError::new("protocol < 2 的插件清单禁止携带 ui 或 session 字段").into(),
        );
    }
    if protocol < PROTOCOL_V3 && has_provides_key {
        return Err(ManifestError::new("protocol < 3 的插件清单禁止携带 provides 字段").into());
    }

    let declared_contracts = extract_provides_versions(obj)?;

    let ui_version = match obj.get("ui") {
        None => None,
        Some(value) => {
            let Some(ui_obj) = value.as_object() else {
                return Err(ManifestError::new("plugin.json 的 ui 须为 JSON 对象").into());
            };
            let Some(version) = ui_obj
                .get("version")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v >= 1)
            else {
                return Err(ManifestError::new("plugin.json 的 ui.version 须为正整数").into());
            };
            Some(version)
        }
    };

    let raw_ops = extract_string_array_field(obj, "ops", true)?;
    for op_name in &raw_ops {
        if is_transport_primitive(op_name) {
            return Err(
                ManifestError::new(format!("传输层协议原语 {op_name:?} 禁止写入业务 ops")).into(),
            );
        }
    }
    let raw_permissions = extract_string_array_field(obj, "permissions", false)?;

    let uses_i18n = raw_manifest_uses_i18n(obj);
    if protocol >= PROTOCOL_V3 {
        match min_solen_version {
            Some(declared) if declared >= MIN_PROTOCOL_V3_SOLEN_VERSION => {}
            Some(declared) => {
                return Err(ManifestError::new(format!(
                    "插件协议第 {protocol} 版要求 min_solen_version 不低于 {MIN_PROTOCOL_V3_SOLEN_VERSION}（当前声明 {declared}）"
                ))
                .into());
            }
            None => {
                return Err(ManifestError::new(format!(
                    "插件协议第 {protocol} 版必须声明 min_solen_version（不低于 {MIN_PROTOCOL_V3_SOLEN_VERSION}）"
                ))
                .into());
            }
        }
    } else if protocol >= 2 && min_solen_version.is_none() {
        return Err(ManifestError::new(format!(
            "插件协议第 {protocol} 版必须声明 min_solen_version（不低于 {MIN_CAPABILITY_SOLEN_VERSION}）"
        ))
        .into());
    }
    if (has_ui_key || has_session_key) && min_solen_version.is_none() {
        return Err(ManifestError::new(format!(
            "清单声明了 ui 或 session，必须声明 min_solen_version（不低于 {MIN_CAPABILITY_SOLEN_VERSION}）"
        ))
        .into());
    }
    if uses_i18n && min_solen_version.is_none() {
        return Err(ManifestError::new(format!(
            "清单使用了多语言译文字段，必须声明 min_solen_version（不低于 {MIN_CAPABILITY_SOLEN_VERSION}）"
        ))
        .into());
    }

    if let Some(host) = host {
        let raw_runtimes = match obj.get("runtimes") {
            None => vec!["python".to_owned()],
            Some(_) => extract_string_array_field(obj, "runtimes", false)?,
        };
        host.check_all(min_solen_version, protocol, ui_version, &raw_runtimes)
            .map_err(LoadError::Incompatible)?;
        if !declared_contracts.is_empty() {
            host.check_raw_contracts(&declared_contracts)
                .map_err(LoadError::Incompatible)?;
        }
    }

    // 阶段一枚举白名单预检：未知操作或权限名称统一归类为不兼容（UnsupportedCapability），
    // 不漏入阶段二 serde 反序列化报损坏。
    for op_name in &raw_ops {
        if Op::parse_known(op_name).is_none() {
            return Err(LoadError::Incompatible(
                IncompatReason::UnsupportedCapability {
                    detail: format!("操作 {op_name}"),
                },
            ));
        }
    }
    for perm_name in &raw_permissions {
        if Permission::parse_known(perm_name).is_none() {
            return Err(LoadError::Incompatible(
                IncompatReason::UnsupportedCapability {
                    detail: format!("权限 {perm_name}"),
                },
            ));
        }
    }

    Ok(protocol == 1
        && !has_min_key
        && !has_ui_key
        && !has_session_key
        && !has_provides_key
        && !has_network_key
        && !uses_i18n)
}

fn extract_provides_versions(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, u32>, LoadError> {
    let Some(value) = obj.get("provides") else {
        return Ok(BTreeMap::new());
    };
    let Some(provides) = value.as_object() else {
        return Err(ManifestError::new("plugin.json 的 provides 须为 JSON 对象").into());
    };
    let mut out = BTreeMap::new();
    for (name, spec) in provides {
        let Some(spec_obj) = spec.as_object() else {
            return Err(ManifestError::new(format!(
                "plugin.json 的 provides.{name} 须为 JSON 对象"
            ))
            .into());
        };
        let version = match spec_obj.get("version") {
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n >= 1)
                .ok_or_else(|| {
                    ManifestError::new(format!("plugin.json 的 provides.{name}.version 须为正整数"))
                })?,
            None if name == "claims" => CONTRACT_VERSION_1,
            None => {
                return Err(ManifestError::new(format!(
                    "plugin.json 的 provides.{name} 缺少必填字段 version"
                ))
                .into());
            }
        };
        out.insert(name.clone(), version);
    }
    Ok(out)
}

fn extract_string_array_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    required: bool,
) -> Result<Vec<String>, LoadError> {
    let Some(value) = obj.get(field) else {
        if required {
            return Err(ManifestError::new(format!("plugin.json 缺少必填字段 {field}")).into());
        }
        return Ok(Vec::new());
    };
    let Some(arr) = value.as_array() else {
        return Err(ManifestError::new(format!("plugin.json 的 {field} 须为字符串数组")).into());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(text) = item.as_str() else {
            return Err(
                ManifestError::new(format!("plugin.json 的 {field} 元素须为字符串")).into(),
            );
        };
        out.push(text.to_owned());
    }
    Ok(out)
}

fn raw_manifest_uses_i18n(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    if obj.contains_key("name_i18n") || obj.contains_key("description_i18n") {
        return true;
    }
    if let Some(entries) = obj
        .get("ui")
        .and_then(serde_json::Value::as_object)
        .and_then(|ui| ui.get("entries"))
        .and_then(serde_json::Value::as_array)
        && entries
            .iter()
            .filter_map(serde_json::Value::as_object)
            .any(|entry| entry.contains_key("label_i18n"))
    {
        return true;
    }
    let Some(settings) = obj.get("settings").and_then(serde_json::Value::as_array) else {
        return false;
    };
    for setting in settings {
        let Some(setting_obj) = setting.as_object() else {
            continue;
        };
        if setting_obj.contains_key("title_i18n") {
            return true;
        }
        if let Some(options) = setting_obj
            .get("options")
            .and_then(serde_json::Value::as_array)
            && options
                .iter()
                .filter_map(serde_json::Value::as_object)
                .any(|opt| opt.contains_key("label_i18n"))
        {
            return true;
        }
    }
    false
}

/// 校验认领规则集合 `rules` 与声明的权限 `permissions`、操作 `ops` 一致，并编译检查每条正则（清单与仓库索引共用）。
pub(crate) fn validate_claim_rules(
    rules: &[ClaimRule],
    permissions: &[Permission],
    ops: &[Op],
) -> Result<(), ManifestError> {
    let has_any_host = permissions.contains(&Permission::AnyHost);
    let has_claim_op = ops.contains(&Op::Claim);
    let has_resolve_op = ops.contains(&Op::Resolve) || ops.contains(&Op::ClaimsResolveUrl);

    for (index, rule) in rules.iter().enumerate() {
        if rule.any_host {
            if !has_any_host {
                return Err(ManifestError::new(format!(
                    "第 {} 条认领规则使用了 any_host，但 permissions 未声明 any-host",
                    index + 1
                )));
            }
            if !rule.hosts.is_empty() {
                return Err(ManifestError::new(format!(
                    "第 {} 条认领规则同时指定了 any_host 与 hosts",
                    index + 1
                )));
            }
            if rule.pattern.as_deref().is_none_or(str::is_empty) {
                return Err(ManifestError::new(format!(
                    "第 {} 条认领规则使用 any_host 时必须提供非空 pattern",
                    index + 1
                )));
            }
        } else if rule.hosts.is_empty() {
            return Err(ManifestError::new(format!(
                "第 {} 条认领规则缺少 hosts",
                index + 1
            )));
        }
        if rule.ask && !has_claim_op {
            return Err(ManifestError::new(format!(
                "第 {} 条认领规则标记了 ask，但 ops 未声明 claim",
                index + 1
            )));
        }
        if rule.refuse.is_none() && !has_resolve_op {
            return Err(ManifestError::new(format!(
                "第 {} 条认领规则认领网址，但 ops 未声明 resolve",
                index + 1
            )));
        }
        if let Some(pattern) = &rule.pattern {
            if pattern.is_empty() {
                return Err(ManifestError::new(format!(
                    "第 {} 条认领规则的 pattern 不能为空串（全站匹配请省略 pattern）",
                    index + 1
                )));
            }
            fancy_regex::Regex::new(pattern).map_err(|error| {
                ManifestError::new(format!(
                    "第 {} 条认领规则的正则无法编译：{error}",
                    index + 1
                ))
            })?;
        }
    }
    Ok(())
}

/// 将经 [`validate_rel_path`] 校验过的 `/` 分隔相对路径拼到 `dir` 下。
pub(crate) fn resolve_rel_path(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(dir.to_path_buf(), |acc, part| acc.join(part))
}

pub(crate) fn validate_identifier(value: &str, what: &str) -> Result<(), ManifestError> {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(ManifestError::new(format!("{what} 不能为空")));
    };
    if value.len() > MAX_ID_LEN
        || !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
    {
        return Err(ManifestError::new(format!(
            "{what} {value:?} 不合法：须以小写字母或数字开头，仅含小写字母、数字、-、_，长度不超过 {MAX_ID_LEN}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_version(version: &str) -> Result<(), ManifestError> {
    if version.is_empty()
        || version.len() > MAX_ID_LEN
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
    {
        return Err(ManifestError::new(format!("版本号 {version:?} 不合法")));
    }
    Ok(())
}

/// 校验包内相对路径：以 `/` 分隔，不含空段、`.`、`..`、反斜杠或控制字符。
pub fn validate_rel_path(path: &str, field: &str) -> Result<(), ManifestError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return Err(ManifestError::new(format!(
            "{field} 路径 {path:?} 须为包内相对路径"
        )));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ManifestError::new(format!(
                "{field} 路径 {path:?} 不能包含空段、. 或 .."
            )));
        }
    }
    Ok(())
}

fn ensure_unique<T: Ord + fmt::Display>(items: &[T], field: &str) -> Result<(), ManifestError> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item) {
            return Err(ManifestError::new(format!("{field} 中存在重复项：{item}")));
        }
    }
    Ok(())
}

/// PEP 503 包名规范化：连续的 `-`、`_`、`.` 归一为单个 `-` 并转小写。
fn canonical_package_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !out.is_empty() {
                prev_sep = true;
            }
        } else {
            if prev_sep {
                out.push('-');
                prev_sep = false;
            }
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

/// 从 pip 依赖声明（如 `httpx[http2,socks]>=0.28`）提取规范化包名。
fn requirement_package_name(spec: &str) -> String {
    let prefix: String = spec
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    canonical_package_name(&prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_translations_preserve_values_and_validate_language_and_text() {
        use serde_json::{from_value, json, to_value};
        let original = json!({"value":"a", "label":"线路"});
        let mut input = original.clone();
        let option: EnumOption = from_value(input.clone()).unwrap();
        assert_eq!(to_value(option).unwrap(), original);
        input["label_i18n"] = json!({"en":"Route","zh-Hant":"線路"});
        let option: EnumOption = from_value(input.clone()).unwrap();
        assert_eq!(option.label_i18n.get("en"), Some("Route"));
        assert_eq!(option.label_i18n.get("zh-Hans"), None);
        assert_eq!(to_value(option).unwrap(), input);
        for invalid in [
            json!({"zh":"线路"}),
            json!({"en":"  "}),
            json!({"en":"a\nb"}),
        ] {
            input["label_i18n"] = invalid;
            assert!(from_value::<EnumOption>(input.clone()).is_err());
        }
    }

    #[test]
    fn minimal_manifest_parses_and_validates() {
        let manifest = Manifest::parse_json(
            r#"{
                "protocol": 1,
                "id": "example",
                "name": "示例站",
                "version": "1.0.0",
                "entry": "main.py",
                "ops": ["resolve"],
                "claims": [
                    { "hosts": ["example.com", "*.example.org"], "pattern": "^https?://[^/]+/v/\\d+" }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(manifest.runtimes, vec![RuntimeKind::Python]);
        assert!(manifest.permissions.is_empty());
    }

    #[test]
    fn rejects_invalid_paths_permissions_and_patterns() {
        let traversal = r#"{
            "protocol": 1, "id": "bad", "name": "Bad", "version": "1.0.0",
            "entry": "../main.py", "ops": ["resolve"]
        }"#;
        assert!(Manifest::parse_json(traversal).is_err());

        let unpermitted_any_host = r#"{
            "protocol": 1, "id": "bad", "name": "Bad", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"],
            "claims": [{ "any_host": true, "pattern": "^https://x/" }]
        }"#;
        assert!(Manifest::parse_json(unpermitted_any_host).is_err());

        let ask_without_claim_op = r#"{
            "protocol": 1, "id": "bad", "name": "Bad", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"],
            "claims": [{ "hosts": ["example.com"], "ask": true }]
        }"#;
        assert!(Manifest::parse_json(ask_without_claim_op).is_err());

        let choice_without_options_op = r#"{
            "protocol": 1, "id": "bad", "name": "Bad", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"],
            "settings": [{ "key": "browser", "title": "浏览器", "type": "choice" }]
        }"#;
        assert!(Manifest::parse_json(choice_without_options_op).is_err());

        let broken_regex = r#"{
            "protocol": 1, "id": "bad", "name": "Bad", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"],
            "claims": [{ "hosts": ["example.com"], "pattern": "(" }]
        }"#;
        assert!(Manifest::parse_json(broken_regex).is_err());
    }

    #[test]
    fn host_pattern_matching_and_intersection_preserve_subdomain_boundaries() {
        let exact = HostPattern::parse("Example.COM").unwrap();
        let sub = HostPattern::parse("*.example.com").unwrap();
        let deeper = HostPattern::parse("*.v.example.com").unwrap();
        let sub_exact = HostPattern::parse("a.v.example.com").unwrap();

        assert!(exact.matches_host("example.com"));
        assert!(!exact.matches_host("www.example.com"));
        assert!(!sub.matches_host("example.com"));
        assert!(sub.matches_host("www.example.com"));
        assert!(sub.matches_host("a.v.example.com"));
        assert!(!sub.matches_host("badexample.com"));

        assert_eq!(exact.intersection(&sub), None);
        assert_eq!(sub.intersection(&deeper), Some(deeper.clone()));
        assert_eq!(sub.intersection(&sub_exact), Some(sub_exact.clone()));
        assert_eq!(deeper.intersection(&sub_exact), Some(sub_exact));
    }

    #[test]
    fn min_solen_version_capability_rules_and_host_compat_precheck() {
        let legacy = Manifest::parse_json(
            r#"{
                "protocol": 1, "id": "legacy", "name": "旧插件", "version": "1.0.0",
                "entry": "main.py", "ops": ["resolve"]
            }"#,
        )
        .unwrap();
        assert!(legacy.is_legacy_compatible());
        assert_eq!(legacy.min_solen_version, None);

        // 三语协议 1 插件必须声明 min_solen_version >= 0.7.0
        let i18n_without_min = r#"{
            "protocol": 1, "id": "i18n", "name": "三语", "name_i18n": { "en": "i18n" },
            "version": "1.0.0", "entry": "main.py", "ops": ["resolve"]
        }"#;
        assert!(Manifest::parse_json(i18n_without_min).is_err());

        // 空译文对象在 0.6.x 中也会因 deny_unknown_fields 失败，必须要求 min_solen_version
        let empty_i18n_without_min = r#"{
            "protocol": 1, "id": "i18n", "name": "三语", "name_i18n": {},
            "version": "1.0.0", "entry": "main.py", "ops": ["resolve"]
        }"#;
        assert!(Manifest::parse_json(empty_i18n_without_min).is_err());

        // min_solen_version 低于 0.7.0 须拒绝（0.6.x 无法解析该字段）
        let below_070 = r#"{
            "protocol": 1, "id": "low", "min_solen_version": "0.6.1", "name": "低版本",
            "version": "1.0.0", "entry": "main.py", "ops": ["resolve"]
        }"#;
        assert!(Manifest::parse_json(below_070).is_err());

        // 带三语和 min_solen_version: 0.7.0 的协议 1 清单合法且不归入旧版兼容
        let i18n_070 = Manifest::parse_json(
            r#"{
                "protocol": 1, "id": "i18n", "min_solen_version": "0.7.0",
                "name": "三语", "name_i18n": { "en": "i18n" },
                "version": "1.0.0", "entry": "main.py", "ops": ["resolve"]
            }"#,
        )
        .unwrap();
        assert!(!i18n_070.is_legacy_compatible());
        assert_eq!(i18n_070.min_solen_version, Some(SolenVersion::new(0, 7, 0)));

        // 宿主兼容预检在 deny_unknown_fields 之前报告版本、协议与界面协议不兼容
        let host_070 = HostCompat {
            solen_version: SolenVersion::new(0, 7, 0),
            protocols: vec![1],
            ui_versions: vec![],
            runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
            contracts: BTreeMap::new(),
        };
        let future_071 = r#"{
            "protocol": 1, "id": "future", "min_solen_version": "0.7.1",
            "name": "未来", "version": "1.0.0", "entry": "main.py", "ops": ["resolve"],
            "future_unknown_field": true
        }"#;
        assert_eq!(
            Manifest::parse_json_for_host(future_071, &host_070),
            Err(LoadError::Incompatible(IncompatReason::SolenVersion {
                required: SolenVersion::new(0, 7, 1),
                current: SolenVersion::new(0, 7, 0),
            }))
        );

        let host_p2_no_ui = HostCompat {
            solen_version: SolenVersion::new(0, 7, 0),
            protocols: vec![1, 2],
            ui_versions: vec![1],
            runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
            contracts: BTreeMap::new(),
        };
        let ui_incompat = r#"{
            "protocol": 2, "id": "ui", "min_solen_version": "0.7.0",
            "name": "界面", "version": "1.0.0", "entry": "main.py", "ops": ["resolve"],
            "ui": { "version": 2, "entries": [] }
        }"#;
        assert_eq!(
            Manifest::parse_json_for_host(ui_incompat, &host_p2_no_ui),
            Err(LoadError::Incompatible(IncompatReason::UiVersion {
                required: 2,
                supported: vec![1],
            }))
        );

        // protocol < 2 携带 ui 或 session 一律在阶段一按清单格式错误拒绝
        for invalid_v1 in [
            r#"{
                "protocol": 1, "id": "p1ui", "min_solen_version": "0.7.0",
                "name": "非法", "version": "1.0.0", "entry": "main.py", "ops": ["resolve"],
                "ui": { "version": 1, "entries": [] }
            }"#,
            r#"{
                "protocol": 1, "id": "p1sess", "min_solen_version": "0.7.0",
                "name": "非法", "version": "1.0.0", "entry": "main.py", "ops": ["resolve"],
                "session": { "mode": "stateless" }
            }"#,
        ] {
            assert!(
                matches!(
                    Manifest::parse_json_for_host(invalid_v1, &host_p2_no_ui),
                    Err(LoadError::Manifest(_))
                ),
                "{invalid_v1}"
            );
        }

        // 未知 ops 与未知 permissions 在阶段一返回 UnsupportedCapability，而非漏入阶段二
        let unknown_op = r#"{
            "protocol": 2, "id": "unkop", "min_solen_version": "0.7.0",
            "name": "未知操作", "version": "1.0.0", "entry": "main.py",
            "ops": ["resolve", "future_magic_op"]
        }"#;
        assert_eq!(
            Manifest::parse_json_for_host(unknown_op, &host_p2_no_ui),
            Err(LoadError::Incompatible(
                IncompatReason::UnsupportedCapability {
                    detail: "操作 future_magic_op".to_owned(),
                }
            ))
        );
        let unknown_perm = r#"{
            "protocol": 2, "id": "unkperm", "min_solen_version": "0.7.0",
            "name": "未知权限", "version": "1.0.0", "entry": "main.py",
            "ops": ["resolve"], "permissions": ["future-perm"]
        }"#;
        assert_eq!(
            Manifest::parse_json_for_host(unknown_perm, &host_p2_no_ui),
            Err(LoadError::Incompatible(
                IncompatReason::UnsupportedCapability {
                    detail: "权限 future-perm".to_owned(),
                }
            ))
        );

        // 非 scope: "account" 插件声明 login 时 ops 必含 logout
        let stateless_login_no_logout = r#"{
            "protocol": 2, "id": "gh", "min_solen_version": "0.7.0",
            "name": "GH", "version": "1.0.0", "entry": "main.py",
            "ops": ["resolve", "login"], "ui": { "version": 1 }
        }"#;
        assert!(Manifest::parse_json(stateless_login_no_logout).is_err());

        let plugin_scope_login_with_logout = r#"{
            "protocol": 2, "id": "gh", "min_solen_version": "0.7.0",
            "name": "GH", "version": "1.0.0", "entry": "main.py",
            "ops": ["resolve", "login", "logout", "browse"],
            "ui": { "version": 1, "entries": [
                { "key": "releases", "op": "browse", "label": "浏览发行版" },
                { "key": "starred", "op": "browse", "label": "已星标仓库", "requires_account": true }
            ] },
            "session": { "mode": "multiplex", "scope": "plugin" }
        }"#;
        let parsed_v2 = Manifest::parse_json(plugin_scope_login_with_logout).unwrap();
        assert!(!parsed_v2.is_legacy_compatible());
        let entries = &parsed_v2.ui.as_ref().unwrap().entries;
        assert!(!entries[0].requires_account);
        assert!(entries[1].requires_account);
        assert_eq!(
            parsed_v2.effective_session(),
            (SessionMode::Multiplex, Some(SessionScope::Plugin))
        );

        let requires_account_without_login = r#"{
            "protocol": 2, "id": "gh", "min_solen_version": "0.7.0",
            "name": "GH", "version": "1.0.0", "entry": "main.py",
            "ops": ["resolve", "browse"],
            "ui": { "version": 1, "entries": [
                { "key": "starred", "op": "browse", "label": "已星标仓库", "requires_account": true }
            ] }
        }"#;
        assert!(Manifest::parse_json(requires_account_without_login).is_err());

        let proto2_no_min = r#"{
            "protocol": 2, "id": "p2", "name": "协议2", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"]
        }"#;
        assert!(matches!(
            Manifest::parse_json_for_host(proto2_no_min, &host_070),
            Err(LoadError::Manifest(_))
        ));

        let proto_zero = r#"{
            "protocol": 0, "id": "p0", "name": "协议0", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"]
        }"#;
        assert!(matches!(
            Manifest::parse_json_for_host(proto_zero, &host_070),
            Err(LoadError::Manifest(_))
        ));

        let proto2_with_min = r#"{
            "protocol": 2, "id": "p2", "min_solen_version": "0.7.0",
            "name": "协议2", "version": "1.0.0", "entry": "main.py", "ops": ["resolve"],
            "ui": { "version": 1 }
        }"#;
        assert_eq!(
            Manifest::parse_json_for_host(proto2_with_min, &host_070),
            Err(LoadError::Incompatible(IncompatReason::Protocol {
                required: 2,
                supported: vec![1],
            }))
        );

        let presets_below_090 = r#"{
            "protocol": 3, "id": "torznab", "min_solen_version": "0.8.2",
            "name": "Torznab", "version": "0.2.0", "entry": "main.py",
            "ops": ["torrent.search", "torrent.validate_instance"],
            "provides": {
                "torrent": {
                    "version": 1,
                    "instances": {
                        "fields": [{ "key": "api", "type": "text", "label": "API", "value": "" }],
                        "presets": [{ "id": "knaben", "name": "Knaben", "fields": { "api": "https://api.knaben.org/v1" } }]
                    }
                }
            }
        }"#;
        assert!(Manifest::parse_json(presets_below_090).is_err());

        let presets_090 = presets_below_090.replace("\"0.8.2\"", "\"0.9.0\"");
        let parsed_presets = Manifest::parse_json(&presets_090).unwrap();
        assert_eq!(
            parsed_presets.required_min_solen_version(),
            Some(SolenVersion::new(0, 9, 0))
        );
    }
}
