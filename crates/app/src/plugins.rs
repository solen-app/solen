//! 插件在服务层的公开类型：装在哪来、此刻的状态、给界面与控制协议的信息、安装前要确认的与确认了的。插件的进程、
//! 认领与安装在 `solen-plugin`，状态与排程在服务里（[`crate::Handle::plugins`] 等）。

use std::collections::BTreeMap;
use std::path::PathBuf;

use solen_plugin::{
    HostOverlap, HostPattern, InstallProgress, Isolation, Op, Permission, SettingDef,
};

/// 默认的插件仓库（`<所有者>/<仓库>`）。
pub const DEFAULT_REPOSITORY: &str = "solen-app/plugins";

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
    /// 默认仓库里编号为 `id` 的插件，渠道为 `channel`（None 为索引给的默认渠道，已装的为它在用的渠道）
    Repo { id: String, channel: Option<String> },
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
    /// 清单里的作者；还没装上或未声明时为 None
    pub author: Option<String>,
    /// 清单里的一句说明；还没装上或未声明时为 None
    pub description: Option<String>,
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

/// 按网址查询支持它的插件的结果（[`crate::Handle::match_plugins`]）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginUrlMatch {
    /// 已装且启用的插件中认领该网址的编号
    pub installed: Vec<String>,
    /// 仓库索引中认领该网址的插件编号（不含已出现在 `installed` 中的）
    pub repo: Vec<String>,
    /// 是否命中了标为 DRM 拒绝的规则
    pub drm: bool,
}

/// 安装前要用户确认的（[`crate::Handle::inspect_plugin`]）。
#[derive(Debug, Clone, PartialEq)]
pub struct Inspection {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: Option<String>,
    pub description: Option<String>,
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
