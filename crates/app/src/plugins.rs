//! 插件在服务层的公开类型：装在哪来、此刻的状态、给界面与控制协议的信息、安装前要确认的与确认了的。插件的进程、
//! 认领与安装在 `solen-plugin`，状态与排程在服务里（[`crate::Handle::plugins`] 等）。

use std::collections::BTreeMap;
use std::path::PathBuf;

use hs_m3u8_core::Url;
use solen_plugin::{
    HostOverlap, HostPattern, Index, InstallProgress, Isolation, Op, Permission, SettingDef,
};

use crate::Error;

/// 默认的插件仓库（`<所有者>/<仓库>`）。
pub const DEFAULT_REPOSITORY: &str = "solen-app/plugins";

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
        return Err(Error::InvalidInput(
            "请填写 GitHub 仓库地址（<所有者>/<仓库>）".to_owned(),
        ));
    }
    let repo = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let url = Url::parse(trimmed)
            .map_err(|error| Error::InvalidInput(format!("仓库地址无法解析：{error}")))?;
        let host = url.host_str().unwrap_or_default();
        if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com")
        {
            return Err(Error::InvalidInput(
                "仅支持 GitHub 仓库地址（github.com/<所有者>/<仓库>）".to_owned(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(Error::InvalidInput(
                "GitHub 仓库地址不能包含查询参数或片段".to_owned(),
            ));
        }
        let segments: Vec<&str> = url
            .path()
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let [owner, name] = segments.as_slice() else {
            return Err(Error::InvalidInput(
                "GitHub 仓库地址应为 https://github.com/<所有者>/<仓库>".to_owned(),
            ));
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
        Err(Error::InvalidInput(format!(
            "GitHub 仓库 {repository:?} 应为 <所有者>/<仓库>"
        )))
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

/// 一个装上（或等着装）的插件。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginInfo {
    pub id: String,
    /// 清单的名字；还没装上时为索引里的，索引里也没有时为编号
    pub name: String,
    pub name_i18n: solen_plugin::Translations,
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
