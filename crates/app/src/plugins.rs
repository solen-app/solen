//! 插件在服务层的公开类型：装在哪来、此刻的状态、给界面与控制协议的信息、安装前要确认的与确认了的。插件的进程、
//! 认领与安装在 `solen-plugin`，状态与排程在服务里（[`crate::Handle::plugins`] 等）。

use std::collections::BTreeMap;
use std::path::PathBuf;

use hs_m3u8_core::Url;
use solen_plugin::{
    AccountMeta, AccountReason, HostOverlap, HostPattern, Index, InstallProgress, Isolation, Op,
    Permission, ProvidesSpec, SettingDef, UiEntry, UiView,
};

use crate::{AccountWaitTarget, Error};

/// 默认的插件仓库（`<所有者>/<仓库>`）。
pub const DEFAULT_REPOSITORY: &str = "solen-app/plugins";

/// 默认官方插件仓库的边缘缓存镜像根地址（须以 `/` 结尾）。
pub const OFFICIAL_PLUGIN_MIRROR_BASE: &str = "https://solenapp.org/mirror/plugins/";

/// 默认官方插件仓库在 GitHub Releases 上的路径前缀。
const OFFICIAL_RELEASE_PREFIX: &str = "/solen-app/plugins/releases/download/";

/// 校验官方插件包 Release 标签名是否符合镜像路由白名单（对齐 `solen-site/delivery/plugin-mirror.js`）。
fn is_valid_mirror_package_tag(tag: &str) -> bool {
    if tag == "index" || !(5..=200).contains(&tag.len()) {
        return false;
    }
    let bytes = tag.as_bytes();
    let is_lower_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let is_alnum = |b: u8| b.is_ascii_alphanumeric();
    let is_part_12 = |slice: &[u8]| {
        !slice.is_empty()
            && is_lower_alnum(slice[0])
            && slice[1..]
                .iter()
                .all(|&b| is_lower_alnum(b) || b == b'_' || b == b'-')
    };
    let is_part_3 = |slice: &[u8]| {
        !slice.is_empty()
            && is_alnum(slice[0])
            && slice[1..]
                .iter()
                .all(|&b| is_alnum(b) || b == b'.' || b == b'_' || b == b'-')
    };
    let dashes: Vec<usize> = bytes
        .iter()
        .enumerate()
        .filter_map(|(idx, &b)| (b == b'-').then_some(idx))
        .collect();
    for (ai, &i) in dashes.iter().enumerate() {
        if i == 0 || !is_part_12(&bytes[..i]) {
            continue;
        }
        for &j in &dashes[ai + 1..] {
            if j <= i + 1 || j + 1 >= bytes.len() {
                continue;
            }
            if is_part_12(&bytes[i + 1..j]) && is_part_3(&bytes[j + 1..]) {
                return true;
            }
        }
    }
    false
}

/// 将默认官方插件仓库（`solen-app/plugins`）的公开索引或插件包地址映射为 `solenapp.org` 边缘缓存镜像地址。
///
/// 仅匹配官方仓库白名单路径（公开索引与官方插件包及其 `.minisig` 签名），绝不映射第三方仓库、PyPI 依赖库或任意带查询串的地址。
pub fn official_plugin_mirror_url(
    url: &Url,
    primary_index: &Url,
    mirror_base: &Url,
) -> Option<Url> {
    if url.as_str().starts_with(mirror_base.as_str())
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path();
    if path.contains('%') || path.contains("..") || path.contains('\\') || path.contains("//") {
        return None;
    }
    let same_origin_as_primary = url.scheme() == primary_index.scheme()
        && url.host_str() == primary_index.host_str()
        && url.port_or_known_default() == primary_index.port_or_known_default();
    let is_github_official =
        url.scheme() == "https" && url.host_str() == Some("github.com") && url.port().is_none();

    if (is_github_official || same_origin_as_primary)
        && let Some(rest) = path.strip_prefix(OFFICIAL_RELEASE_PREFIX)
    {
        if matches!(
            rest,
            "index/index-v2.json"
                | "index/index.json"
                | "index/index-v2.json.minisig"
                | "index/index.json.minisig"
        ) {
            return mirror_base.join(rest).ok();
        }
        if let Some((tag, asset)) = rest.split_once('/')
            && !asset.contains('/')
            && is_valid_mirror_package_tag(tag)
            && (asset == format!("{tag}.zip") || asset == format!("{tag}.zip.minisig"))
        {
            return mirror_base.join(&format!("{tag}/{asset}")).ok();
        }
        return None;
    }

    if same_origin_as_primary {
        let primary_dir = primary_index
            .path()
            .rsplit_once('/')
            .map(|(prefix, _)| prefix)
            .unwrap_or("");
        if let Some((dir, file)) = path.rsplit_once('/')
            && dir == primary_dir
            && matches!(file, "index-v2.json" | "index.json")
        {
            return mirror_base.join(&format!("index/{file}")).ok();
        }
    }
    None
}

/// 一个已配置的插件仓库（内置默认仓库或用户添加的第三方仓库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRepo {
    /// GitHub 仓库（`<所有者>/<仓库>`）
    pub repository: String,
    /// 是否为应用内置的默认官方仓库（不可移除）
    pub builtin: bool,
    /// 添加时刻（Unix 秒；默认仓库为 0）
    pub added_at: i64,
}

/// 单个插件仓库的索引拉取结果（[`crate::Handle::plugin_indexes`]）。
#[derive(Debug, Clone, PartialEq)]
pub struct RepoIndex {
    pub repo: PluginRepo,
    pub result: Result<Index, String>,
}

/// 解析用户输入的 GitHub 仓库地址，支持 `<owner>/<repo>` 或 `https://github.com/<owner>/<repo>[.git]`，规整为 `<owner>/<repo>`。
pub fn parse_github_repository(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(crate::RepositoryError::Empty.into());
    }
    let repo = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let url = Url::parse(trimmed)
            .map_err(|error| crate::RepositoryError::Parse(error.to_string()))?;
        let host = url.host_str().unwrap_or_default();
        if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com")
        {
            return Err(crate::RepositoryError::Host.into());
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(crate::RepositoryError::Query.into());
        }
        let segments: Vec<&str> = url
            .path()
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let [owner, name] = segments.as_slice() else {
            return Err(crate::RepositoryError::Format.into());
        };
        let name = name.strip_suffix(".git").unwrap_or(name);
        format!("{owner}/{name}")
    } else {
        trimmed
            .trim_matches('/')
            .strip_suffix(".git")
            .unwrap_or(trimmed.trim_matches('/'))
            .to_owned()
    };
    validate_repository(&repo)?;
    Ok(repo)
}

/// 校验 GitHub 仓库地址：`<所有者>/<仓库>` 两段，不含额外斜杠或 `..`。
pub(crate) fn validate_repository(repository: &str) -> Result<(), Error> {
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && part != "."
            && part != ".."
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let ok = match repository.split_once('/') {
        Some((owner, name)) => valid_part(owner) && valid_part(name),
        None => false,
    };
    if ok {
        Ok(())
    } else {
        Err(crate::RepositoryError::Format.into())
    }
}

/// 一个装上的插件从哪来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    /// 插件仓库 `repository`（`<所有者>/<仓库>`）的渠道 `channel`：查新版、自动更新照它
    Repo { repository: String, channel: String },
    /// GitHub 仓库 `repository` 的标签 `tag`，插件在仓库里的 `path`（空为仓库根）：不查新版
    GitHub {
        repository: String,
        tag: String,
        path: String,
    },
    /// 本地目录（装时复制进来）：不查新版，更新即从它重新复制
    Local { dir: PathBuf },
}

/// 要装的插件从哪取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallFrom {
    /// 仓库里编号为 `id` 的插件：`repository` 为 None 时取默认仓库，渠道为 `channel`（None 为索引给的默认渠道，已装的为它在用的渠道）
    Repo {
        repository: Option<String>,
        id: String,
        channel: Option<String>,
    },
    /// GitHub 仓库 `repository`（`<所有者>/<仓库>`）的标签 `tag`，插件在仓库里的 `path`（以 `/` 分隔，空为仓库根）
    GitHub {
        repository: String,
        tag: String,
        path: String,
    },
    /// 本地目录（绝对路径）
    Local(PathBuf),
}

/// 安装时用户确认了的：清单的权限须都在 `permissions` 里（更新时只看多出来的）；`sites` 为新出现的重合主机（主机模式
/// 的写法，见 [`solen_plugin::HostPattern`]）各用哪个插件，没写的用新装的这个。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Accept {
    pub permissions: Vec<Permission>,
    pub sites: BTreeMap<String, String>,
}

/// 插件此刻的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginState {
    /// 还没装（旧版本带过来的，等着从仓库装）
    Pending,
    /// 第一次装（或没装成后再装）：这期间不能用
    Installing(InstallProgress),
    /// 装好了
    Ready,
    /// 装好了、照常在用，正在换版本（更新、换回、重装）
    Updating(InstallProgress),
    /// 还没装上：上次装的原因
    Failed(String),
    /// 装好了、照常在用，上次换版本没成：做的是什么与原因
    UpdateFailed(String),
    /// 装好了而起不来（文件缺了、自检不过）：原因；要重装
    Broken(String),
}

impl PluginState {
    /// 在装或在换版本。
    pub fn busy(&self) -> bool {
        matches!(self, PluginState::Installing(_) | PluginState::Updating(_))
    }
}

/// 渠道上有比在用的新的版本（取到索引时）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    pub version: String,
    /// 多出了权限或新出现了重合主机：自动更新不装它，要用户确认
    pub confirm: bool,
    /// 是换回上一版时换下的那一版：自动更新不装它
    pub skipped: bool,
}

/// 一项设置与它此刻的值。
#[derive(Debug, Clone, PartialEq)]
pub struct SettingValue {
    pub def: SettingDef,
    /// 照清单的类型（没设过时为默认值）；`secret` 不给出内容，为布尔值：填了没有
    pub value: serde_json::Value,
}

/// 插件已登录账号的本地状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginAccountState {
    Active,
    Expired,
}

impl PluginAccountState {
    pub fn code(self) -> &'static str {
        match self {
            PluginAccountState::Active => "active",
            PluginAccountState::Expired => "expired",
        }
    }

    pub(crate) fn parse(code: &str) -> Option<Self> {
        match code {
            "active" => Some(PluginAccountState::Active),
            "expired" => Some(PluginAccountState::Expired),
            _ => None,
        }
    }
}

/// 插件在 `plugin_account` 表中持久化的非敏感账号元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAccountInfo {
    pub account_id: String,
    pub name: String,
    pub handle: Option<String>,
    pub detail: Option<String>,
    pub detail_i18n: solen_plugin::Translations,
    pub is_default: bool,
    pub state: PluginAccountState,
    pub logged_in_at: i64,
}

impl PluginAccountInfo {
    /// 浏览只使用有效的默认账号，登录过期时由用户决定是否切换账号。
    pub fn for_browse(accounts: &[Self]) -> Option<&Self> {
        accounts
            .iter()
            .find(|account| account.is_default && account.state == PluginAccountState::Active)
    }
}

/// 一个装上（或等着装）的插件。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginInfo {
    pub id: String,
    /// 清单声明的协议版本（未安装时默认 1）
    pub protocol: u32,
    /// 清单的名字；还没装上时为索引里的，索引里也没有时为编号
    pub name: String,
    pub name_i18n: solen_plugin::Translations,
    /// 清单声明的可选短徽标（1–4 个 ASCII 字母数字，如 `TG`）
    pub badge: Option<String>,
    /// 插件是否声明了包内光栅图标（存在时可经受控哨兵 `icon://manifest` 安全加载）
    pub has_icon: bool,
    /// 当前是否持有纯内存浏览器站点 Cookie（来自浏览器扩展或本机浏览器读取）
    pub has_browser_cookies: bool,
    /// 当前纯内存浏览器站点 Cookie 的来源标签（如 `"extension"`、`"Chrome"`、`"Safari"`）
    pub browser_cookie_source: Option<String>,
    /// 经浏览器扩展同步时记录的授权站点标签（供设置页展示与按站点精准撤销）
    pub browser_cookie_site: Option<String>,
    /// 清单里的作者；还没装上或未声明时为 None
    pub author: Option<String>,
    /// 清单里的一句说明；还没装上或未声明时为 None
    pub description: Option<String>,
    pub description_i18n: solen_plugin::Translations,
    /// 在用的版本；还没装上时为 None
    pub version: Option<String>,
    /// 从哪装的；这次运行里第一次装、还没装上（在装或没装成，还没记进存储）时为 None
    pub source: Option<PluginSource>,
    /// 装的那一版出自哪个提交（仓库与 GitHub 的）
    pub commit: Option<String>,
    pub enabled: bool,
    pub auto_update: bool,
    /// 留着可以换回的上一版
    pub previous: Option<String>,
    pub state: PluginState,
    /// 进程在这台机器上怎么运行；还没装上时为 None
    pub isolation: Option<Isolation>,
    pub ops: Vec<Op>,
    pub permissions: Vec<Permission>,
    /// 跟随上游发版的包名（清单声明的）
    pub follow: Option<String>,
    /// 认领规则里声明的网站主机模式（不含 DRM 拒绝规则，按先后去重）
    pub hosts: Vec<HostPattern>,
    /// 是否有非拒绝的任意主机认领规则（`any_host: true`）
    pub any_host: bool,
    pub settings: Vec<SettingValue>,
    /// 清单 `ui.entries` 声明的附加浏览入口
    pub ui_entries: Vec<UiEntry>,
    /// 协议第 3 版声明的 `provides` 契约能力（存在时上层据此隐藏旧插件管理浏览按钮）
    pub provides: Option<ProvidesSpec>,
    /// 已登录的账号列表（只读非敏感元数据）
    pub accounts: Vec<PluginAccountInfo>,
    /// 渠道上的新版（只对仓库的插件，取到过索引时）
    pub update: Option<Available>,
}

/// 仓库索引中命中某网址的一条候选插件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPluginMatch {
    pub repository: String,
    pub id: String,
}

/// 按网址查询支持它的插件的结果（[`crate::Handle::match_plugins`]）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginUrlMatch {
    /// 已装且启用的插件中认领该网址的编号
    pub installed: Vec<String>,
    /// 各已配置仓库索引中认领该网址的插件编号（去重，不含已出现在 `installed` 中的）
    pub repo: Vec<String>,
    /// 各已配置仓库索引中认领该网址的精确 `(仓库, 插件编号)` 列表
    pub repo_plugins: Vec<RepoPluginMatch>,
    /// 是否命中了标为 DRM 拒绝的规则
    pub drm: bool,
}

/// 安装前要用户确认的（[`crate::Handle::inspect_plugin`]）。
#[derive(Debug, Clone, PartialEq)]
pub struct Inspection {
    pub id: String,
    pub name: String,
    pub name_i18n: solen_plugin::Translations,
    pub version: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub description_i18n: solen_plugin::Translations,
    pub source: PluginSource,
    pub commit: Option<String>,
    pub ops: Vec<Op>,
    pub provides: Option<ProvidesSpec>,
    pub permissions: Vec<Permission>,
    /// 跟随的上游包：它的新版本不经仓库维护者审阅即上架
    pub follow: Option<String>,
    pub isolation: Isolation,
    /// 这个平台要装的依赖库的个数与总字节数；应用不发布这个平台而仓库插件有依赖时为 None
    pub dependencies: Option<(u64, u64)>,
    /// 与已启用的插件重合的主机：各自的候选里有它
    pub overlaps: Vec<HostOverlap>,
    /// 已装着的版本
    pub installed: Option<String>,
}

/// 任务停下等用户装插件时的可选项（[`crate::Offer::Components`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginOffer {
    pub id: String,
    pub name: String,
    pub name_i18n: solen_plugin::Translations,
    /// 要装的版本；坏了要重装的为在用的
    pub version: Option<String>,
    /// 来自哪个插件仓库；从 GitHub、本地目录装的为 None
    pub repository: Option<String>,
    pub permissions: Vec<Permission>,
    pub isolation: Isolation,
    pub follow: Option<String>,
    /// 插件包与这个平台要装的依赖库的总字节数；不知道时为 None
    pub size: Option<u64>,
    pub state: OfferState,
}

/// 停下等装的插件是怎么回事。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferState {
    /// 仓库里有，还没装
    Missing,
    /// 上次没装成：原因
    Failed(String),
    /// 装着而起不来：原因；要重装
    Broken(String),
}

/// 几个已启用的插件都按主机认领的重合主机（[`crate::Handle::plugin_sites`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteChoice {
    /// 主机模式的写法（如 `example.com`、`*.example.com`）
    pub host: String,
    /// 当前选用的插件编号
    pub chosen: String,
    /// 覆盖该模式的所有已启用插件编号
    pub plugins: Vec<String>,
}

/// 登录了不匹配等待目标的其他账号时的结构化附加提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountMismatchNotice {
    /// 任务绑定了特定账号 `expected_id`，刚刚登录的是 `logged_in_name`。
    BoundToSpecific {
        logged_in_name: String,
        expected_id: String,
    },
    /// 刚刚登录的 `logged_in_name` 无权访问此内容，需登录其他有权账号。
    AccountForbidden { logged_in_name: String },
}

impl AccountMismatchNotice {
    pub fn format(&self, lang: crate::Language) -> String {
        match (self, lang) {
            (
                Self::BoundToSpecific {
                    logged_in_name,
                    expected_id,
                },
                crate::Language::Hans,
            ) => format!(
                "已登录 {logged_in_name}，但此任务绑定账号 {expected_id}，请登录原账号后继续"
            ),
            (
                Self::BoundToSpecific {
                    logged_in_name,
                    expected_id,
                },
                crate::Language::Hant,
            ) => format!(
                "已登入 {logged_in_name}，但此任務綁定帳號 {expected_id}，請登入原帳號後繼續"
            ),
            (
                Self::BoundToSpecific {
                    logged_in_name,
                    expected_id,
                },
                crate::Language::English,
            ) => format!(
                "Signed in as {logged_in_name}, but this task is bound to account {expected_id}. Sign in to the original account to continue."
            ),
            (Self::AccountForbidden { logged_in_name }, crate::Language::Hans) => {
                format!("账号 {logged_in_name} 无权访问此内容，请登录有权访问的其他账号")
            }
            (Self::AccountForbidden { logged_in_name }, crate::Language::Hant) => {
                format!("帳號 {logged_in_name} 無權存取此內容，請登入有權存取的其他帳號")
            }
            (Self::AccountForbidden { logged_in_name }, crate::Language::English) => format!(
                "Account {logged_in_name} cannot access this content. Sign in with another authorized account."
            ),
        }
    }
}

/// 任务因 `account_required` 暂停等待插件账号登录时的非敏感状态摘要（[`crate::Offer::AccountRequired`]）。
///
/// 不包含任何交互视图、二维码 `payload` 或输入字段，可安全用于舞台引导与跨重启恢复。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountOffer {
    pub plugin: String,
    pub name: String,
    pub name_i18n: solen_plugin::Translations,
    pub version: Option<String>,
    pub source: Option<PluginSource>,
    pub commit: Option<String>,
    pub reason: AccountReason,
    pub target: AccountWaitTarget,
    pub message: String,
    pub prompt: Option<crate::AccountWaitPrompt>,
    /// 最近一次登录了其他不匹配账号时的附加提示（按生效语言格式化的文本，供控制协议等直接使用）。
    pub notice: Option<String>,
    /// 结构化不匹配原因（供桌面端在运行期动态切换语言时即时重绘三语文案）。
    pub mismatch: Option<Box<AccountMismatchNotice>>,
}

/// 原生插件交互会话（`login` 或 `browse`）在桌面端本地渲染器中的实时快照。
///
/// 仅经进程内 [`crate::Handle`] 专属订阅通道暴露给原生界面，绝不写入存储、日志或远程控制协议事件流。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginFlowSnapshot {
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_name_i18n: solen_plugin::Translations,
    pub plugin_version: Option<String>,
    pub plugin_source: Option<PluginSource>,
    pub plugin_commit: Option<String>,
    /// `browse` 在多账号插件下附注当前选用的默认账号显示名；`login` 为 None。
    pub account_label: Option<String>,
    pub flow_id: String,
    pub phase: PluginFlowPhase,
}

/// 原生插件交互会话当前所处阶段。
#[derive(Debug, Clone, PartialEq)]
pub enum PluginFlowPhase {
    /// 正在向插件发起 `event: "open"` 等待首屏。
    Opening,
    /// 正在展示一步声明式视图。
    Showing {
        view: UiView,
        /// 非空表示正在提交该动作编号，防止重复提交。
        busy_action: Option<String>,
        /// 视图含 `qr` 块时在本机的单调到期时刻。
        qr_expires_at: Option<std::time::Instant>,
        /// 二维码有效秒数已归零（宿主立即隐藏二维码并停止后台 `poll`）。
        qr_expired: bool,
        /// 本地必填项校验未通过时的即时提示。
        inline_error: Option<String>,
        /// 首栏同步和子栏追加彼此独立，暂时失败时保留当前选择。
        group_error: Option<String>,
        navigation_error: Option<String>,
        /// 可见区域触发的请求与导航同步共用会话，各自最多有一个在途请求。
        media_loading: bool,
        media_error: Option<String>,
        avatar_loading: bool,
        avatar_error: Option<String>,
    },
    /// 会话因网络、插件报错、协议违例或请求超时中止。
    Failed {
        message: String,
        timed_out: bool,
        /// 为 true 时表示插件报 `account_required`（登录态缺失或中途过期），界面主按钮直接提供「去登录」。
        account_required: bool,
    },
    /// `login` 成功完成：返回账号非敏感元数据及本次自动匹配恢复的任务数。
    LoginDone {
        account: AccountMeta,
        resumed_tasks: usize,
    },
    /// `browse` 成功完成：返回经宿主校验认领归属后的候选条目列表。
    BrowseDone(BrowseOutcome),
    /// 会话已取消（`timed_out` 为真表示 `event: "cancel"` 5 秒超时触发了进程组回收）。
    Cancelled { timed_out: bool },
}

/// `browse` 返回并经宿主校验过认领归属的单条候选下载项。
#[derive(Debug, Clone, PartialEq)]
pub struct BrowseEntryItem {
    pub url: Url,
    pub id: Option<String>,
    pub title: Option<String>,
    pub duration: Option<f64>,
    pub size: Option<u64>,
    /// 插件附带的期望文件校验值（规范化为 `sha256:<hex>` 或 `md5:<hex>`）。
    pub expected_checksum: Option<String>,
    /// 仅当 `url` 仍由发起本次 `browse` 的同一插件认领时继承本次 `account_id`，其余恒为 `None`。
    pub inherited_account_id: Option<String>,
}

/// 一次 `browse` 交互完成后的宿主侧结果。
#[derive(Debug, Clone, PartialEq)]
pub struct BrowseOutcome {
    pub plugin_id: String,
    /// 插件展示名称（供批量预览 `BatchSource::Plugin` 与默认标题回退）
    pub source_name: String,
    /// 最后一步交互视图的标题（本地化后，用作新建批量预览的默认批次名）
    pub title: Option<String>,
    pub account_id: Option<String>,
    pub entries: Vec<BrowseEntryItem>,
}
