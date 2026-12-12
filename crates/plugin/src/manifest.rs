//! 插件清单（`plugin.json`）与声明式认领规则的解析和静态校验。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

/// 当前支持的插件协议版本。
pub const PROTOCOL_VERSION: u32 = 1;

/// 插件编号的最大字节长度。
const MAX_ID_LEN: usize = 64;

/// 清单或认领规则不合法。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ManifestError(pub String);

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
        }
    }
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingDef {
    pub key: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub title_i18n: crate::Translations,
    #[serde(flatten)]
    pub kind: SettingKind,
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
    pub name: String,
    #[serde(default, skip_serializing_if = "crate::Translations::is_empty")]
    pub name_i18n: crate::Translations,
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
        let manifest: Manifest = serde_json::from_str(json)
            .map_err(|error| ManifestError::new(format!("plugin.json 解析失败：{error}")))?;
        manifest.validate_self()?;
        if let ClaimsSource::Inline(rules) = &manifest.claims {
            manifest.validate_rules(rules)?;
        }
        Ok(manifest)
    }

    /// 校验除外部认领文件内容外的清单字段与约束。
    pub fn validate_self(&self) -> Result<(), ManifestError> {
        if self.protocol != PROTOCOL_VERSION {
            return Err(ManifestError::new(format!(
                "不支持的插件协议版本 {}（当前支持 {}）",
                self.protocol, PROTOCOL_VERSION
            )));
        }
        validate_identifier(&self.id, "插件编号 id")?;
        if self.name.trim().is_empty() {
            return Err(ManifestError::new("插件名称 name 不能为空"));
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
        if !std::path::Path::new(&self.entry)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            return Err(ManifestError::new(format!(
                "入口文件 {} 须为 .py 脚本",
                self.entry
            )));
        }
        if self.ops.is_empty() {
            return Err(ManifestError::new("ops 至少要声明一项操作"));
        }
        ensure_unique(&self.ops, "ops")?;
        if !self.runtimes.contains(&RuntimeKind::Python) {
            return Err(ManifestError::new("runtimes 必须包含 python"));
        }
        ensure_unique(&self.runtimes, "runtimes")?;
        ensure_unique(&self.permissions, "permissions")?;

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
}

impl Isolation {
    /// 声明了权限 `permissions` 的插件在当前机器上启动子进程时的隔离方式：未声明 `browser-cookies` 且当前系统支持
    /// 沙盒时一律隔离。
    pub fn of(permissions: &[Permission]) -> Isolation {
        if permissions.contains(&Permission::BrowserCookies) {
            return Isolation::Unisolated(UnisolatedReason::BrowserCookiesPermission);
        }
        match solen_sandbox::support() {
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
        let dir = std::path::absolute(dir).map_err(|error| {
            ManifestError::new(format!("规整插件目录 {} 失败：{error}", dir.display()))
        })?;
        let manifest_path = dir.join("plugin.json");
        let text = std::fs::read_to_string(&manifest_path).map_err(|error| {
            ManifestError::new(format!("读取 {} 失败：{error}", manifest_path.display()))
        })?;
        let manifest: Manifest = serde_json::from_str(&text).map_err(|error| {
            ManifestError::new(format!("{} 解析失败：{error}", manifest_path.display()))
        })?;
        manifest.validate_self()?;
        let entry_path = resolve_rel_path(&dir, &manifest.entry);
        if !entry_path.is_file() {
            return Err(ManifestError::new(format!(
                "入口脚本不存在：{}",
                entry_path.display()
            )));
        }
        let rules = match &manifest.claims {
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

/// 校验认领规则集合 `rules` 与声明的权限 `permissions`、操作 `ops` 一致，并编译检查每条正则（清单与仓库索引共用）。
pub(crate) fn validate_claim_rules(
    rules: &[ClaimRule],
    permissions: &[Permission],
    ops: &[Op],
) -> Result<(), ManifestError> {
    let has_any_host = permissions.contains(&Permission::AnyHost);
    let has_claim_op = ops.contains(&Op::Claim);
    let has_resolve_op = ops.contains(&Op::Resolve);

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
}
