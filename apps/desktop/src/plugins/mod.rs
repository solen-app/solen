//! 插件页（设计文档 5.14）：仓库浏览、已安装与有更新视图、按关键词或网址查找、类型筛选、详情、通用设置项、
//! 安全 README 渲染、重合主机切换、安装/更新/启用确认面板与本地/GitHub 外部安装。

mod confirm;
mod detail;
mod external;
mod list;
mod navigation;
mod readme;
mod repos;
pub(crate) mod text;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, Task, Window, div, px,
};
use solen_app::plugin::{HostCompat, HostOverlap, Listing, OptionItem, SettingKind};
use solen_app::{
    Accept, BrowseOutcome, Inspection, InstallFrom, PluginFlowPhase, PluginFlowSnapshot,
    PluginInfo, PluginRepo, PluginSource, PluginState, RepoIndex, SiteChoice,
};

use self::confirm::ConfirmModal;
use self::external::ExternalModal;
use self::repos::ReposModal;
use self::text::Category;
use crate::plugin_ui::{self, FlowKind, FlowViewInputs};
use crate::tasks::{Tasks, TasksEvent};
use crate::theme;

/// 左栏在宽窗口下的基准宽与最窄宽；左右留白。
const LIST_WIDTH: f32 = 476.;
const LIST_MIN: f32 = 380.;
const SIDE: f32 = 20.;
const COLUMN_GAP: f32 = 28.;

/// 发给主窗口的事件。
pub enum PluginsEvent {
    Dismissed,
    BrowseFinished(BrowseOutcome),
    OpenInPlaces {
        plugin_id: String,
        account_id: Option<String>,
    },
}

/// 详情右栏正在进行的插件交互会话（`L2` 登录或 `L3` 浏览）。
pub(super) struct ActiveDetailFlow {
    pub plugin_id: String,
    pub kind: FlowKind,
    pub entry_key: Option<String>,
    pub fallback_title: String,
    pub snapshot: PluginFlowSnapshot,
    pub inputs: Option<FlowViewInputs>,
    navigation: navigation::Navigation,
    _watcher: Task<()>,
    _qr_ticker: Task<()>,
}

/// 打开插件页时的定位目标（任务舞台「查看」或失败页「打开插件设置」）。
#[derive(Debug, Clone)]
pub struct PluginTarget {
    pub id: String,
    /// 为 true 时定位并高亮该插件的设置区域
    pub settings: bool,
}

/// 左栏三个视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewTab {
    Repo,
    Installed,
    Updates,
}

impl ViewTab {
    fn id(self) -> &'static str {
        match self {
            ViewTab::Repo => "plugins-tab-repo",
            ViewTab::Installed => "plugins-tab-installed",
            ViewTab::Updates => "plugins-tab-updates",
        }
    }
}

/// 仓库索引加载状态。
pub(super) enum IndexState {
    Loading,
    Ready(Vec<RepoIndex>),
}

/// 选中插件 README 的加载状态。
pub(super) enum ReadmeState {
    Loading,
    Ready(Option<String>),
    Failed(String),
}

/// `choice` 设置项可选项的加载状态。
pub(super) enum ChoiceState {
    Loading,
    Ready(Vec<OptionItem>),
    Failed(String),
}

/// 盖在插件页上的模态面板。
enum Modal {
    Confirm(Box<ConfirmModal>),
    External(Box<ExternalModal>),
    Repos(Box<ReposModal>),
}

/// 选中的插件（在多仓库中按可选仓库名区分同编号插件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SelectedPlugin {
    pub id: String,
    pub repository: Option<String>,
}

impl SelectedPlugin {
    pub fn same(&self, other: &Self) -> bool {
        self.id == other.id
            && match (self.repository.as_deref(), other.repository.as_deref()) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// 左栏列表中的一项（可能只来自仓库索引、只来自已安装、或两者皆有）。
pub(super) struct PluginItem<'a> {
    pub id: &'a str,
    pub name: &'a str,
    /// 该条目对应的仓库名（来自仓库索引时为 Some）
    pub repository: Option<&'a str>,
    /// 本行对应的已安装信息（若同名插件装自其他来源，此处为 None，由 `installed_elsewhere` 标明）
    pub installed: Option<&'a PluginInfo>,
    /// 同编号插件已从其他来源安装
    pub installed_elsewhere: bool,
    pub listing: Option<&'a Listing>,
}

pub struct PluginsView {
    pub(super) tasks: Entity<Tasks>,
    pub(super) host_compat: HostCompat,
    pub(super) installed: Vec<PluginInfo>,
    pub(super) sites: Vec<SiteChoice>,
    pub(super) repos: Vec<PluginRepo>,
    pub(super) index: IndexState,
    /// 后台是否正在拉取最新仓库索引（已有列表时不回退到加载态，避免闪烁）
    pub(super) refreshing_index: bool,
    pub(super) tab: ViewTab,
    /// 仓库视图中按单个仓库筛选；`None` 表示全部仓库
    pub(super) repo_filter: Option<String>,
    pub(super) category: Category,
    pub(super) search: Entity<InputState>,
    pub(super) search_query: String,
    pub(super) selected: Option<SelectedPlugin>,
    /// 从任务失败页「打开插件设置」跳进来时，记录高亮设置区的插件编号
    pub(super) focus_settings_for: Option<String>,
    /// 单栏模式下正处于详情视图
    pub(super) single_viewing: bool,
    /// 当前选中插件的「支持的网站」是否已展开全部
    pub(super) expanded_hosts: bool,
    /// 等待二次点击确认卸载的插件编号
    pub(super) confirm_uninstall: Option<String>,
    /// 等待二次确认退出登录的账号：`(插件编号, 账号编号, 正在使用该账号的任务数)`
    pub(super) confirm_logout: Option<(String, String, usize)>,
    /// 详情页最近一次操作的成功提示：`(插件编号, 提示文案)`
    pub(super) detail_notice: Option<(String, String)>,
    /// 详情页最近一次操作的失败原因
    pub(super) detail_error: Option<String>,
    /// 详情右栏当前打开的原生交互会话（`L2` / `L3`）
    pub(super) active_flow: Option<ActiveDetailFlow>,
    /// 本次打开插件页期间发起或挂载过单飞 `login` 的插件集合（关闭插件页且无舞台任务接管时统一取消回收）
    pub(super) touched_logins: BTreeSet<String>,
    /// 当前选中插件的 README 加载状态：`(选中目标, 上次取用的地址, 状态)`
    pub(super) readme: Option<(SelectedPlugin, Option<String>, ReadmeState)>,
    /// `string` / `secret` 设置项的输入框实体：`(插件编号, 设置键)`
    pub(super) settings_inputs: HashMap<(String, String), Entity<InputState>>,
    /// 设置项输入框的回车订阅
    settings_subs: HashMap<(String, String), Subscription>,
    /// 设置项最近一次保存失败的原因
    pub(super) settings_errors: HashMap<(String, String), String>,
    /// `choice` 设置项的动态可选项加载状态
    pub(super) choice_options: HashMap<(String, String), ChoiceState>,
    /// 正在检查待安装/待更新插件包：`(操作标识, 后台任务)`
    pub(super) inspecting: Option<(String, Task<()>)>,
    /// 盖在插件页上的确认面板或外部安装面板
    modal: Option<Modal>,
    pub(super) modal_focus: FocusHandle,
    _tasks_sub: Subscription,
    _search_sub: Subscription,
    _index_task: Task<()>,
    _readme_task: Task<()>,
    _flow_submit_task: Task<()>,
    _release_sub: Subscription,
    _choice_tasks: HashMap<(String, String), Task<()>>,
}

impl EventEmitter<PluginsEvent> for PluginsView {}

impl PluginsView {
    /// 当前插件页是否打开了原生登录/浏览交互会话或模态弹窗（供剪贴板监听判断是否应抑制自动建单）。
    pub(crate) fn has_active_flow_or_modal(&self) -> bool {
        self.active_flow.is_some() || self.modal.is_some()
    }

    pub fn new(
        tasks: Entity<Tasks>,
        target: Option<PluginTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (host_compat, installed, sites, repos, cached_indexes) = {
            let service = tasks.read(cx).service();
            (
                service.host_compat(),
                service.plugins(),
                service.plugin_sites(),
                service.plugin_repos(),
                service.cached_plugin_indexes(),
            )
        };
        let search = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "搜索插件，或粘贴网址查找支持的插件",
                    "搜尋外掛，或貼上網址查找支援的外掛",
                    "Search plugins or paste a URL"
                )
            })
        });
        let search_sub = cx.subscribe_in(
            &search,
            window,
            |this: &mut Self, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    this.search_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let tasks_sub = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, window, cx| match event {
                TasksEvent::PluginsChanged => this.refresh_installed(window, cx),
                TasksEvent::PluginReposChanged => {
                    this.repos = this.tasks.read(cx).service().plugin_repos();
                    if let Some(filter) = &this.repo_filter
                        && !this
                            .repos
                            .iter()
                            .any(|repo| repo.repository.eq_ignore_ascii_case(filter))
                    {
                        this.repo_filter = None;
                    }
                    this.load_index(this.refreshing_index, false, window, cx);
                }
                _ => {}
            },
        );
        cx.observe_global_in::<crate::i18n::LocaleChanged>(
            window,
            |this: &mut Self, window, cx| {
                if let Some(selected) = this.selected.clone() {
                    this.sync_settings_for(&selected.id, window, cx);
                }
            },
        )
        .detach();
        let release_sub = cx.on_release(|this: &mut Self, cx| {
            let service = this.tasks.read(cx).service().clone();
            if let Some(active) = this.active_flow.take() {
                match active.kind {
                    FlowKind::Browse => {
                        drop(service.cancel_plugin_browse(&active.snapshot.flow_id));
                    }
                    FlowKind::Login => {
                        this.touched_logins.insert(active.plugin_id);
                    }
                }
            }
            for pid in std::mem::take(&mut this.touched_logins) {
                drop(service.cancel_plugin_login(&pid, None));
            }
        });
        let default_tab = if target.is_none() && !installed.is_empty() {
            ViewTab::Installed
        } else {
            ViewTab::Repo
        };
        let default_selected = (target.is_none() && default_tab == ViewTab::Installed)
            .then(|| installed.first().map(|p| p.id.clone()))
            .flatten();
        let initial_index = if cached_indexes.is_empty() {
            IndexState::Loading
        } else {
            IndexState::Ready(cached_indexes)
        };
        let mut view = PluginsView {
            tasks,
            host_compat,
            installed,
            sites,
            repos,
            index: initial_index,
            refreshing_index: false,
            tab: default_tab,
            repo_filter: None,
            category: Category::All,
            search,
            search_query: String::new(),
            selected: None,
            focus_settings_for: None,
            single_viewing: false,
            expanded_hosts: false,
            confirm_uninstall: None,
            confirm_logout: None,
            detail_notice: None,
            detail_error: None,
            active_flow: None,
            touched_logins: BTreeSet::new(),
            readme: None,
            settings_inputs: HashMap::new(),
            settings_subs: HashMap::new(),
            settings_errors: HashMap::new(),
            choice_options: HashMap::new(),
            inspecting: None,
            modal: None,
            modal_focus: cx.focus_handle(),
            _tasks_sub: tasks_sub,
            _search_sub: search_sub,
            _index_task: Task::ready(()),
            _readme_task: Task::ready(()),
            _flow_submit_task: Task::ready(()),
            _release_sub: release_sub,
            _choice_tasks: HashMap::new(),
        };
        if let Some(target) = target {
            view.select_plugin(target, window, cx);
        } else if let Some(first_id) = default_selected {
            view.pick_selected(first_id, None, window, cx);
        }
        // 每次打开插件页自动在后台强制更新最新索引；已有缓存时保留列表零白屏，失败时不冲掉已有缓存
        view.load_index(true, true, window, cx);
        view
    }

    /// 定位到指定插件（供任务舞台「查看」或失败舞台「打开插件设置」使用）。
    pub fn select_plugin(
        &mut self,
        target: PluginTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_installed = self.installed.iter().any(|info| info.id == target.id);
        if is_installed && target.settings {
            self.tab = ViewTab::Installed;
        } else if !is_installed {
            self.tab = ViewTab::Repo;
        }
        self.focus_settings_for = target.settings.then(|| target.id.clone());
        self.single_viewing = true;
        self.pick_selected(target.id, None, window, cx);
    }

    /// 从「位置」左栏的「添加」或「管理」联动进入插件管理：
    /// 自动筛选到「位置与存储」分类，并优先定位可添加账号或已安装的位置插件。
    pub fn focus_places_plugins(
        &mut self,
        add_account_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.category = Category::PlacesStorage;
        self.focus_settings_for = None;
        let place_installed: Vec<&PluginInfo> = self
            .installed
            .iter()
            .filter(|info| Category::PlacesStorage.matches(info.provides.as_ref(), &info.ops))
            .collect();
        if add_account_mode {
            let candidate = place_installed
                .iter()
                .find(|info| {
                    info.ops.contains(&solen_app::plugin::Op::Login) && info.accounts.is_empty()
                })
                .or_else(|| {
                    place_installed
                        .iter()
                        .find(|info| info.ops.contains(&solen_app::plugin::Op::Login))
                })
                .copied();
            if let Some(info) = candidate {
                let target_id = info.id.clone();
                self.tab = ViewTab::Installed;
                self.single_viewing = true;
                self.pick_selected(target_id, None, window, cx);
                return;
            }
            self.tab = ViewTab::Repo;
            self.single_viewing = false;
            if let Some(first) = self.first_visible(cx) {
                self.pick_selected(first.id, first.repository, window, cx);
            } else {
                cx.notify();
            }
        } else if let Some(first_installed) = place_installed.first() {
            let target_id = first_installed.id.clone();
            self.tab = ViewTab::Installed;
            self.single_viewing = false;
            self.pick_selected(target_id, None, window, cx);
        } else {
            self.tab = ViewTab::Repo;
            self.single_viewing = false;
            if let Some(first) = self.first_visible(cx) {
                self.pick_selected(first.id, first.repository, window, cx);
            } else {
                cx.notify();
            }
        }
    }

    /// 直接定位到已安装插件并启动其浏览流（供首页新建舞台的插件快捷入口直达）。
    pub fn start_plugin_browse(
        &mut self,
        plugin_id: String,
        entry_key: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab = ViewTab::Installed;
        self.focus_settings_for = None;
        self.single_viewing = true;
        self.pick_selected(plugin_id.clone(), None, window, cx);
        self.start_browse_flow(plugin_id, entry_key, label, window, cx);
    }

    /// 如果插件页上盖着确认面板、外部安装面板或正在进行详情内交互流，则先关闭/取消它并返回 true；否则返回 false 交由主窗口关闭插件页。
    pub fn dismiss_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.modal.take().is_some() {
            self.inspecting = None;
            cx.notify();
            return true;
        }
        if crate::shell::single_column(window)
            && self
                .active_flow
                .as_mut()
                .is_some_and(ActiveDetailFlow::back_to_list)
        {
            cx.notify();
            return true;
        }
        if self.active_flow.is_some() {
            self.cancel_active_flow(window, cx);
            return true;
        }
        if self.confirm_logout.take().is_some() {
            cx.notify();
            return true;
        }
        if self.confirm_uninstall.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    /// 拉取全部已配置插件仓库的索引（`refresh` 为 true 时跳过一小时缓存强制重取；
    /// `preserve_on_error` 为 true 时，后台静默刷新若单仓失败但此前已有成功缓存则保留旧列表不覆盖成报错）。
    pub(super) fn load_index(
        &mut self,
        refresh: bool,
        preserve_on_error: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refreshing_index = true;
        if !matches!(self.index, IndexState::Ready(_)) {
            self.index = IndexState::Loading;
        }
        let handle = self.tasks.read(cx).service().plugin_indexes(refresh);
        self._index_task = cx.spawn_in(window, async move |this, cx| {
            let fetched = handle.await;
            let _closed = this.update_in(cx, |this, window, cx| {
                this.refreshing_index = false;
                this.repos = this.tasks.read(cx).service().plugin_repos();
                let mut result = match fetched {
                    Ok(list) => list,
                    Err(join) => this
                        .repos
                        .iter()
                        .cloned()
                        .map(|repo| RepoIndex {
                            repo,
                            result: Err(tr_format!(
                                "获取插件仓库索引时出错：{join}",
                                "獲取外掛儲存庫索引時出錯：{join}",
                                "Could not fetch the plugin index. {join}"
                            )),
                        })
                        .collect(),
                };
                if preserve_on_error && let IndexState::Ready(previous) = &this.index {
                    for entry in &mut result {
                        if entry.result.is_err()
                            && let Some(prev) = previous.iter().find(|old| {
                                old.repo
                                    .repository
                                    .eq_ignore_ascii_case(&entry.repo.repository)
                                    && old.result.is_ok()
                            })
                        {
                            entry.result = prev.result.clone();
                        }
                    }
                }
                this.index = IndexState::Ready(result);
                // 索引就绪后同步一次已装列表（`update` 字段会随索引重算）
                this.refresh_installed(window, cx);
                if this.selected.is_none()
                    && let Some(first) = this.first_visible(cx)
                {
                    this.pick_selected(first.id, first.repository, window, cx);
                } else if let Some(sel) = this.selected.clone() {
                    this.ensure_readme(&sel, false, cx);
                }
                cx.notify();
            });
        });
        cx.notify();
    }

    /// 刷新已装插件与重合主机快照，并按需同步设置输入框与动态可选项。
    pub(super) fn refresh_installed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (installed, sites) = {
            let service = self.tasks.read(cx).service();
            (service.plugins(), service.plugin_sites())
        };
        self.installed = installed;
        self.sites = sites;
        if let Some(sel) = self.selected.clone() {
            self.sync_settings_for(&sel.id, window, cx);
            self.ensure_choices_for(&sel.id, false, cx);
            self.ensure_readme(&sel, false, cx);
        }
        cx.notify();
    }

    /// 选中插件 `id`（来自特定仓库时带 `repository`），并准备它的设置输入框、动态选项与 README。
    pub(super) fn pick_selected(
        &mut self,
        id: String,
        repository: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = SelectedPlugin {
            id: id.clone(),
            repository,
        };
        let changed = self.selected.as_ref().is_none_or(|prev| !prev.same(&next));
        self.selected = Some(next.clone());
        if changed {
            if self.active_flow.as_ref().is_some_and(|f| f.plugin_id != id) {
                self.detach_or_cancel_flow_on_switch(window, cx);
            }
            self.expanded_hosts = false;
            self.confirm_uninstall = None;
            self.confirm_logout = None;
            self.detail_notice = None;
            self.detail_error = None;
            if self.focus_settings_for.as_deref() != Some(id.as_str()) {
                self.focus_settings_for = None;
            }
        }
        self.sync_settings_for(&id, window, cx);
        self.ensure_choices_for(&id, false, cx);
        self.ensure_readme(&next, false, cx);
        cx.notify();
    }

    /// 在指定仓库的索引中查找插件 `id`。
    pub(super) fn listing_in_repo<'a>(
        &'a self,
        id: &str,
        repository: &str,
    ) -> Option<(&'a str, &'a Listing)> {
        let IndexState::Ready(list) = &self.index else {
            return None;
        };
        list.iter()
            .find(|entry| entry.repo.repository.eq_ignore_ascii_case(repository))
            .and_then(|entry| {
                entry
                    .result
                    .as_ref()
                    .ok()
                    .and_then(|idx| idx.get(id))
                    .map(|listing| (entry.repo.repository.as_str(), listing))
            })
    }

    /// 仅为已安装且来源为已配置插件仓库的插件查找其自身来源仓库索引；本地、GitHub 或已移除仓库来源返回 `None`。
    pub(super) fn listing_for_installed<'a>(
        &'a self,
        info: &PluginInfo,
    ) -> Option<(&'a str, &'a Listing)> {
        match &info.source {
            Some(PluginSource::Repo { repository, .. }) => {
                self.listing_in_repo(&info.id, repository)
            }
            _ => None,
        }
    }

    /// 在仓库索引中查找插件 `id`：给出 `repository` 时只在该仓库找；否则若本机已安装则仅查其自身来源仓库，未安装才按仓库先后查找。
    pub(super) fn listing_for<'a>(
        &'a self,
        id: &str,
        repository: Option<&str>,
    ) -> Option<(&'a str, &'a Listing)> {
        if let Some(target_repo) = repository {
            return self.listing_in_repo(id, target_repo);
        }
        if let Some(info) = self.installed_info(id) {
            return self.listing_for_installed(info);
        }
        let IndexState::Ready(list) = &self.index else {
            return None;
        };
        for entry in list {
            if let Ok(idx) = &entry.result
                && let Some(listing) = idx.get(id)
            {
                return Some((entry.repo.repository.as_str(), listing));
            }
        }
        None
    }

    /// 区分当前选中项对应的本机已装插件：返回 `(同来源已安装, 其他来源已安装)`。
    pub(super) fn split_installed<'a>(
        &'a self,
        sel: &SelectedPlugin,
    ) -> (Option<&'a PluginInfo>, Option<&'a PluginInfo>) {
        let Some(info) = self.installed_info(&sel.id) else {
            return (None, None);
        };
        let Some(repo) = sel.repository.as_deref() else {
            return (Some(info), None);
        };
        let same = match &info.source {
            Some(PluginSource::Repo { repository, .. }) => repository.eq_ignore_ascii_case(repo),
            None => true,
            Some(PluginSource::GitHub { .. } | PluginSource::Local { .. }) => false,
        };
        if same {
            (Some(info), None)
        } else {
            (None, Some(info))
        }
    }

    /// 在已装列表中查找插件 `id`。
    pub(super) fn installed_info(&self, id: &str) -> Option<&PluginInfo> {
        self.installed.iter().find(|info| info.id == id)
    }

    /// 插件 `id` 给人看的名字（优先已装清单，其次仓库索引，再次编号）。
    pub(super) fn plugin_name(&self, id: &str) -> String {
        self.installed_info(id)
            .map(|info| crate::i18n::plugin(&info.name, &info.name_i18n).to_owned())
            .or_else(|| {
                self.listing_for(id, None)
                    .map(|(_, l)| crate::i18n::plugin(&l.name, &l.name_i18n).to_owned())
            })
            .unwrap_or_else(|| id.to_owned())
    }

    /// 按当前视图、筛选与搜索（或按网址匹配）汇总可见列表；返回 `(条目, 若按网址查找时的 (主机, 是否 DRM))`。
    pub(super) fn visible_items<'a>(
        &'a self,
        cx: &gpui_kit::App,
    ) -> (Vec<PluginItem<'a>>, Option<(String, bool)>) {
        if let Some(url) = text::parse_search_url(&self.search_query) {
            let host = url.host_str().unwrap_or_default().to_owned();
            let matched = self.tasks.read(cx).service().match_plugins(&url);
            let mut items = Vec::new();
            let mut seen_repo_keys: BTreeSet<(String, String)> = BTreeSet::new();
            for id in &matched.installed {
                if let Some(info) = self.installed_info(id) {
                    let found = self.listing_for_installed(info);
                    if let Some((repo, _)) = found {
                        seen_repo_keys.insert((repo.to_ascii_lowercase(), id.clone()));
                    }
                    let item = PluginItem {
                        id: &info.id,
                        name: crate::i18n::plugin(&info.name, &info.name_i18n),
                        repository: found.map(|(repo, _)| repo),
                        installed: Some(info),
                        installed_elsewhere: false,
                        listing: found.map(|(_, l)| l),
                    };
                    if self.matches_tab_and_category(&item) {
                        items.push(item);
                    }
                }
            }
            for hit in &matched.repo_plugins {
                let key = (hit.repository.to_ascii_lowercase(), hit.id.clone());
                if !seen_repo_keys.insert(key) {
                    continue;
                }
                if let Some((repo, listing)) = self.listing_for(&hit.id, Some(&hit.repository)) {
                    let item = self.build_repo_item(repo, listing);
                    if self.matches_tab_and_category(&item) {
                        items.push(item);
                    }
                }
            }
            return (items, Some((host, matched.drm)));
        }

        let mut items: Vec<PluginItem<'a>> = Vec::new();
        let mut shown_installed: BTreeSet<&'a str> = BTreeSet::new();
        match self.tab {
            ViewTab::Repo => {
                if let IndexState::Ready(list) = &self.index {
                    for entry in list {
                        if let Some(filter) = &self.repo_filter
                            && !entry.repo.repository.eq_ignore_ascii_case(filter)
                        {
                            continue;
                        }
                        if let Ok(idx) = &entry.result {
                            for listing in &idx.plugins {
                                let item =
                                    self.build_repo_item(entry.repo.repository.as_str(), listing);
                                if item.installed.is_some() {
                                    shown_installed.insert(item.id);
                                }
                                items.push(item);
                            }
                        }
                    }
                }
                // 未按单个仓库筛选时，同时列出非仓库来源（或来源仓库已移除/未加载）的已装插件
                if self.repo_filter.is_none() {
                    for info in &self.installed {
                        if shown_installed.insert(info.id.as_str()) {
                            let found = self.listing_for_installed(info);
                            items.push(PluginItem {
                                id: &info.id,
                                name: crate::i18n::plugin(&info.name, &info.name_i18n),
                                repository: found.map(|(repo, _)| repo),
                                installed: Some(info),
                                installed_elsewhere: false,
                                listing: found.map(|(_, l)| l),
                            });
                        }
                    }
                }
            }
            ViewTab::Installed => {
                for info in &self.installed {
                    let found = self.listing_for_installed(info);
                    items.push(PluginItem {
                        id: &info.id,
                        name: crate::i18n::plugin(&info.name, &info.name_i18n),
                        repository: found.map(|(repo, _)| repo),
                        installed: Some(info),
                        installed_elsewhere: false,
                        listing: found.map(|(_, l)| l),
                    });
                }
            }
            ViewTab::Updates => {
                for info in &self.installed {
                    if info.update.is_some() {
                        let found = self.listing_for_installed(info);
                        items.push(PluginItem {
                            id: &info.id,
                            name: crate::i18n::plugin(&info.name, &info.name_i18n),
                            repository: found.map(|(repo, _)| repo),
                            installed: Some(info),
                            installed_elsewhere: false,
                            listing: found.map(|(_, l)| l),
                        });
                    }
                }
            }
        }

        let query = self.search_query.trim().to_ascii_lowercase();
        items.retain(|item| {
            self.matches_category(item) && (query.is_empty() || matches_text_query(item, &query))
        });
        (items, None)
    }

    /// 由某个仓库索引条目构造列表项：只有同来源仓库（或首次安装中尚未落库）才直接关联 `installed`。
    fn build_repo_item<'a>(&'a self, repo: &'a str, listing: &'a Listing) -> PluginItem<'a> {
        let info = self.installed_info(&listing.id);
        let (installed, installed_elsewhere) = match info {
            Some(info) => {
                let same_source = match &info.source {
                    Some(PluginSource::Repo { repository, .. }) => {
                        repository.eq_ignore_ascii_case(repo)
                    }
                    None => true,
                    Some(PluginSource::GitHub { .. } | PluginSource::Local { .. }) => false,
                };
                if same_source {
                    (Some(info), false)
                } else {
                    (None, true)
                }
            }
            None => (None, false),
        };
        let name = installed.map_or_else(
            || {
                let (n, i18n) = listing
                    .default_release(&self.host_compat)
                    .ok()
                    .map_or((listing.name.as_str(), &listing.name_i18n), |rel| {
                        rel.display_name(listing)
                    });
                crate::i18n::plugin(n, i18n)
            },
            |i| crate::i18n::plugin(&i.name, &i.name_i18n),
        );
        PluginItem {
            id: &listing.id,
            name,
            repository: Some(repo),
            installed,
            installed_elsewhere,
            listing: Some(listing),
        }
    }

    fn matches_tab_and_category(&self, item: &PluginItem<'_>) -> bool {
        let in_tab = match self.tab {
            ViewTab::Repo => match (&self.repo_filter, item.repository) {
                (Some(filter), Some(repo)) => repo.eq_ignore_ascii_case(filter),
                (Some(_), None) => false,
                (None, _) => true,
            },
            ViewTab::Installed => item.installed.is_some(),
            ViewTab::Updates => item.installed.is_some_and(|info| info.update.is_some()),
        };
        in_tab && self.matches_category(item)
    }

    fn matches_category(&self, item: &PluginItem<'_>) -> bool {
        let default_rel = item
            .listing
            .and_then(|listing| listing.default_release(&self.host_compat).ok());
        let provides = item
            .installed
            .and_then(|info| info.provides.as_ref())
            .or_else(|| default_rel.and_then(|rel| rel.provides.as_ref()));
        let ops = item
            .installed
            .filter(|info| !info.ops.is_empty())
            .map(|info| info.ops.as_slice())
            .or_else(|| {
                item.listing.map(|listing| {
                    default_rel.map_or(listing.ops.as_slice(), |rel| rel.ops.as_slice())
                })
            })
            .unwrap_or(&[]);
        self.category.matches(provides, ops)
    }

    fn first_visible(&self, cx: &gpui_kit::App) -> Option<SelectedPlugin> {
        let (items, _) = self.visible_items(cx);
        items.first().map(|item| SelectedPlugin {
            id: item.id.to_owned(),
            repository: item.repository.map(str::to_owned),
        })
    }

    /// 发起「检查并安装」：先调 `inspect_plugin`，成功后弹出安装确认面板（P2）。
    pub(super) fn begin_install(
        &mut self,
        id: String,
        from: InstallFrom,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.detail_error = None;
        let handle = self.tasks.read(cx).service().inspect_plugin(from.clone());
        let tag = id.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(inspection)) => Ok(inspection),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "检查插件信息时出错：{join}",
                    "檢查外掛資訊時出錯：{join}",
                    "Plugin check failed. {join}"
                )),
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                this.inspecting = None;
                match result {
                    Ok(inspection) => {
                        this.open_install_confirm(from, inspection, window, cx);
                    }
                    Err(reason) => {
                        this.detail_error = Some(reason);
                    }
                }
                cx.notify();
            });
        });
        self.inspecting = Some((tag, task));
        cx.notify();
    }

    /// 发起「更新」：先检查新版；若无新增权限且无新重合主机则直接更新，否则弹出更新确认面板。
    pub(super) fn begin_update(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.detail_error = None;
        let Some(info) = self.installed_info(&id).cloned() else {
            return;
        };
        let from = match &info.source {
            Some(PluginSource::Repo {
                repository,
                channel,
            }) => InstallFrom::Repo {
                repository: Some(repository.clone()),
                id: id.clone(),
                channel: Some(channel.clone()),
            },
            Some(PluginSource::GitHub {
                repository,
                tag,
                path,
            }) => InstallFrom::GitHub {
                repository: repository.clone(),
                tag: tag.clone(),
                path: path.clone(),
            },
            Some(PluginSource::Local { dir }) => InstallFrom::Local(dir.clone()),
            None => InstallFrom::Repo {
                repository: None,
                id: id.clone(),
                channel: None,
            },
        };
        let handle = self.tasks.read(cx).service().inspect_plugin(from);
        let tag = id.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(inspection)) => Ok(inspection),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "检查插件更新时出错：{join}",
                    "檢查外掛更新時出錯：{join}",
                    "Update check failed. {join}"
                )),
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                this.inspecting = None;
                match result {
                    Ok(inspection) => {
                        this.handle_update_inspection(id, info, inspection, window, cx);
                    }
                    Err(reason) => {
                        this.detail_error = Some(reason);
                    }
                }
                cx.notify();
            });
        });
        self.inspecting = Some((tag, task));
        cx.notify();
    }

    fn handle_update_inspection(
        &mut self,
        id: String,
        current: PluginInfo,
        inspection: Inspection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let granted: BTreeSet<_> = current.permissions.iter().copied().collect();
        let new_permissions: Vec<_> = inspection
            .permissions
            .iter()
            .copied()
            .filter(|perm| !granted.contains(perm))
            .collect();
        let existing_hosts: BTreeSet<String> = self
            .sites
            .iter()
            .filter(|site| site.plugins.iter().any(|plugin| plugin == &id))
            .map(|site| site.host.clone())
            .collect();
        let new_overlaps: Vec<HostOverlap> = inspection
            .overlaps
            .iter()
            .filter(|overlap| !existing_hosts.contains(&overlap.pattern.as_pattern_str()))
            .cloned()
            .collect();
        let needs_confirm = !new_permissions.is_empty()
            || !new_overlaps.is_empty()
            || current.update.as_ref().is_some_and(|avail| avail.confirm);
        if needs_confirm {
            let overlaps = if new_overlaps.is_empty() {
                inspection.overlaps.clone()
            } else {
                new_overlaps
            };
            let sites = default_overlap_picks(&overlaps, &id);
            self.modal = Some(Modal::Confirm(Box::new(ConfirmModal::Update {
                id,
                old_version: current.version.unwrap_or_default(),
                inspection,
                new_permissions,
                overlaps,
                sites,
                error: None,
            })));
            self.modal_focus.focus(window, cx);
        } else if let Err(error) = self
            .tasks
            .read(cx)
            .service()
            .update_plugin(&id, Accept::default())
        {
            self.detail_error = Some(crate::i18n::error(&error));
        }
    }

    /// 停用或启用插件：启用前检查新重合主机，若有新重合主机则弹出确认面板。
    pub(super) fn toggle_enabled(
        &mut self,
        id: String,
        enable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.detail_error = None;
        if enable {
            match self.tasks.read(cx).service().plugin_enable_overlaps(&id) {
                Ok(overlaps) if !overlaps.is_empty() => {
                    let sites = default_overlap_picks(&overlaps, &id);
                    self.modal = Some(Modal::Confirm(Box::new(ConfirmModal::Enable {
                        id,
                        overlaps,
                        sites,
                        error: None,
                    })));
                    self.modal_focus.focus(window, cx);
                    cx.notify();
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    self.detail_error = Some(crate::i18n::error(&error));
                    cx.notify();
                    return;
                }
            }
        }
        if let Err(error) =
            self.tasks
                .read(cx)
                .service()
                .set_plugin_enabled(&id, enable, &BTreeMap::new())
        {
            self.detail_error = Some(crate::i18n::error(&error));
        }
        cx.notify();
    }

    /// 弹出安装确认面板（P2）。
    pub(super) fn open_install_confirm(
        &mut self,
        from: InstallFrom,
        inspection: Inspection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sites = default_overlap_picks(&inspection.overlaps, &inspection.id);
        self.modal = Some(Modal::Confirm(Box::new(ConfirmModal::Install {
            from,
            inspection,
            sites,
            error: None,
        })));
        self.modal_focus.focus(window, cx);
        cx.notify();
    }

    /// 打开「从本地目录或 GitHub 安装」面板。
    pub(super) fn open_external_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = Some(Modal::External(Box::new(ExternalModal::new(window, cx))));
        self.modal_focus.focus(window, cx);
        cx.notify();
    }

    /// 为已装插件 `id` 准备或同步 `string` / `secret` 设置项输入框。
    fn sync_settings_for(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(info) = self.installed_info(id).cloned() else {
            return;
        };
        for setting in &info.settings {
            let key = (id.to_owned(), setting.def.key.clone());
            match &setting.def.kind {
                SettingKind::String { .. } => {
                    let text = setting.value.as_str().unwrap_or_default().to_owned();
                    if !self.settings_inputs.contains_key(&key) {
                        let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
                        let (pid, skey) = key.clone();
                        let sub = cx.subscribe_in(
                            &input,
                            window,
                            move |this: &mut Self, _, event: &InputEvent, _, cx| {
                                if matches!(event, InputEvent::PressEnter { .. }) {
                                    this.save_string_setting(&pid, &skey, cx);
                                }
                            },
                        );
                        self.settings_inputs.insert(key.clone(), input);
                        self.settings_subs.insert(key, sub);
                    }
                }
                SettingKind::Secret => {
                    let has_value = setting.value.as_bool().unwrap_or(false);
                    let placeholder = if has_value {
                        tr!(
                            "已设置，输入新值以替换",
                            "已設定，輸入新值以替換",
                            "Saved. Enter a new value to replace it."
                        )
                    } else {
                        tr!("输入密钥", "輸入金鑰", "Enter a secret")
                    };
                    if let Some(input) = self.settings_inputs.get(&key) {
                        input.update(cx, |input, cx| {
                            input.set_placeholder(placeholder, window, cx)
                        });
                    } else {
                        let input = cx.new(|cx| {
                            InputState::new(window, cx)
                                .placeholder(placeholder)
                                .masked(true)
                        });
                        let (pid, skey) = key.clone();
                        let sub = cx.subscribe_in(
                            &input,
                            window,
                            move |this: &mut Self, _, event: &InputEvent, window, cx| {
                                if matches!(event, InputEvent::PressEnter { .. }) {
                                    this.save_secret_setting(&pid, &skey, window, cx);
                                }
                            },
                        );
                        self.settings_inputs.insert(key.clone(), input);
                        self.settings_subs.insert(key, sub);
                    }
                }
                SettingKind::Bool { .. }
                | SettingKind::Enum { .. }
                | SettingKind::Choice { .. } => {}
            }
        }
    }

    /// 为插件 `id` 加载尚未加载的 `choice` 设置项可选项（`force` 为 true 时重新查询）。
    pub(super) fn ensure_choices_for(&mut self, id: &str, force: bool, cx: &mut Context<Self>) {
        let Some(info) = self.installed_info(id).cloned() else {
            return;
        };
        if !info.enabled
            || !matches!(
                info.state,
                PluginState::Ready | PluginState::UpdateFailed(_)
            )
        {
            return;
        }
        for setting in &info.settings {
            if !matches!(setting.def.kind, SettingKind::Choice { .. }) {
                continue;
            }
            let pair = (id.to_owned(), setting.def.key.clone());
            if !force && self.choice_options.contains_key(&pair) {
                continue;
            }
            self.choice_options
                .insert(pair.clone(), ChoiceState::Loading);
            let handle = self
                .tasks
                .read(cx)
                .service()
                .plugin_options(id, &setting.def.key);
            let target_key = pair.clone();
            let task = cx.spawn(async move |this, cx| {
                let result = match handle.await {
                    Ok(Ok(options)) => Ok(options),
                    Ok(Err(error)) => Err(crate::i18n::error(&error)),
                    Err(join) => Err(tr_format!(
                        "读取可选项时出错：{join}",
                        "讀取可選項時出錯：{join}",
                        "Could not load options. {join}"
                    )),
                };
                let _closed = this.update(cx, |this, cx| {
                    let state = match result {
                        Ok(options) => ChoiceState::Ready(options),
                        Err(reason) => ChoiceState::Failed(reason),
                    };
                    this.choice_options.insert(target_key, state);
                    cx.notify();
                });
            });
            self._choice_tasks.insert(pair, task);
        }
    }

    /// 按需拉取选中插件的 README（仓库按 `readme_url`，本地/GitHub 读包内 `README.md`）。
    pub(super) fn ensure_readme(
        &mut self,
        sel: &SelectedPlugin,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let id = sel.id.as_str();
        let (installed_same, _) = self.split_installed(sel);
        let current_channel = installed_same.and_then(|info| match &info.source {
            Some(PluginSource::Repo { channel, .. }) => Some(channel.as_str()),
            _ => None,
        });
        let url_str = self
            .listing_for(id, sel.repository.as_deref())
            .and_then(|(_, listing)| {
                let channel = current_channel.unwrap_or(&listing.default_channel);
                listing
                    .select_release(channel, &self.host_compat)
                    .ok()
                    .and_then(|rel| rel.effective_readme_url(listing))
                    .or(listing.readme_url.as_deref())
                    .map(str::to_owned)
            });
        if !force
            && let Some((cached_sel, cached_url, _)) = &self.readme
            && cached_sel.same(sel)
            && cached_url == &url_str
        {
            return;
        }
        // 查看其他来源的同名仓库条目且未提供 readme_url 时，不得回退读取本机其他来源插件的 README.md
        if url_str.is_none() && installed_same.is_none() {
            self.readme = Some((sel.clone(), None, ReadmeState::Ready(None)));
            return;
        }
        let parsed = match &url_str {
            Some(raw) => match hs_m3u8_core::Url::parse(raw) {
                Ok(url) => Some(url),
                Err(_) => {
                    self.readme = Some((
                        sel.clone(),
                        url_str,
                        ReadmeState::Failed(
                            tr!(
                                "仓库索引中的说明文档地址无效",
                                "儲存庫索引中的說明文件位址無效",
                                "Invalid documentation URL in repository index"
                            )
                            .to_owned(),
                        ),
                    ));
                    return;
                }
            },
            None => None,
        };
        let target_sel = sel.clone();
        let target_url = url_str.clone();
        self.readme = Some((target_sel.clone(), target_url.clone(), ReadmeState::Loading));
        let handle = self.tasks.read(cx).service().plugin_readme(id, parsed);
        self._readme_task = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(body)) => Ok(body),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "读取说明文档时出错：{join}",
                    "讀取說明文件時出錯：{join}",
                    "Could not load documentation. {join}"
                )),
            };
            let _closed = this.update(cx, |this, cx| {
                if this
                    .selected
                    .as_ref()
                    .is_some_and(|cur| cur.same(&target_sel))
                {
                    let state = match result {
                        Ok(body) => ReadmeState::Ready(body),
                        Err(reason) => ReadmeState::Failed(reason),
                    };
                    this.readme = Some((target_sel, target_url, state));
                    cx.notify();
                }
            });
        });
    }

    /// 保存 `string` 类型设置项。
    pub(super) fn save_string_setting(&mut self, id: &str, key: &str, cx: &mut Context<Self>) {
        let pair = (id.to_owned(), key.to_owned());
        let Some(input) = self.settings_inputs.get(&pair) else {
            return;
        };
        let value = input.read(cx).value().to_string();
        self.save_setting_value(id, key, serde_json::Value::String(value), cx);
    }

    /// 保存 `secret` 类型设置项（保存成功后清空输入框）。
    pub(super) fn save_secret_setting(
        &mut self,
        id: &str,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pair = (id.to_owned(), key.to_owned());
        let Some(input) = self.settings_inputs.get(&pair).cloned() else {
            return;
        };
        let value = input.read(cx).value().to_string();
        if value.is_empty() {
            self.settings_errors.insert(
                pair,
                tr!(
                    "请输入密钥，或点击「清除」移除已存的值",
                    "請輸入金鑰，或按一下「清除」移除已存的值",
                    "Enter a secret or select Clear to remove the saved value."
                )
                .to_owned(),
            );
            cx.notify();
            return;
        }
        if self.save_setting_value(id, key, serde_json::Value::String(value), cx) {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// 保存任意类型的设置项，成功返回 true。
    pub(super) fn save_setting_value(
        &mut self,
        id: &str,
        key: &str,
        value: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> bool {
        let pair = (id.to_owned(), key.to_owned());
        match self
            .tasks
            .read(cx)
            .service()
            .set_plugin_setting(id, key, value)
        {
            Ok(()) => {
                self.settings_errors.remove(&pair);
                cx.notify();
                true
            }
            Err(error) => {
                self.settings_errors
                    .insert(pair, crate::i18n::error(&error));
                cx.notify();
                false
            }
        }
    }

    /// 在插件详情页打开或挂载单飞 `login` 交互流（`L2`）。
    pub(super) fn start_login_flow(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.detail_error = None;
        self.detail_notice = None;
        self.confirm_logout = None;
        let rx = match self
            .tasks
            .read(cx)
            .service()
            .open_plugin_login(&plugin_id, true)
        {
            Ok(rx) => rx,
            Err(err) => {
                self.detail_error = Some(crate::i18n::error(&err));
                cx.notify();
                return;
            }
        };
        self.touched_logins.insert(plugin_id.clone());
        let fallback_title = tr!("登录账号", "登入帳號", "Sign in").to_owned();
        self.bind_detail_flow(
            DetailFlowMeta {
                plugin_id,
                kind: FlowKind::Login,
                entry_key: None,
                fallback_title,
            },
            rx,
            window,
            cx,
        );
    }

    /// 在插件详情页打开指定入口的 `browse` 交互流（`L3`）。
    pub(super) fn start_browse_flow(
        &mut self,
        plugin_id: String,
        entry_key: String,
        fallback_title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.detail_error = None;
        self.detail_notice = None;
        self.confirm_logout = None;
        if self
            .installed
            .iter()
            .find(|info| info.id == plugin_id)
            .and_then(|info| solen_app::PluginAccountInfo::for_browse(&info.accounts))
            .is_some_and(|account| {
                self.tasks
                    .read(cx)
                    .service()
                    .plugin_account_signing_out(&plugin_id, &account.account_id)
            })
        {
            cx.notify();
            return;
        }
        let rx = match self
            .tasks
            .read(cx)
            .service()
            .open_plugin_browse(&plugin_id, &entry_key)
        {
            Ok(rx) => rx,
            Err(err) => {
                self.detail_error = Some(crate::i18n::error(&err));
                cx.notify();
                return;
            }
        };
        self.bind_detail_flow(
            DetailFlowMeta {
                plugin_id,
                kind: FlowKind::Browse,
                entry_key: Some(entry_key),
                fallback_title,
            },
            rx,
            window,
            cx,
        );
    }

    fn bind_detail_flow(
        &mut self,
        meta: DetailFlowMeta,
        mut rx: tokio::sync::watch::Receiver<PluginFlowSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.detach_or_cancel_flow_on_switch(window, cx);
        // 交互流程及其错误页属于插件详情，窗口切换为单栏时保持在该页面。
        self.single_viewing = true;
        let initial = rx.borrow_and_update().clone();
        let flow_id = initial.flow_id.clone();
        let mut inputs = None;
        FlowViewInputs::sync(
            &mut inputs,
            Some(&initial),
            window,
            cx,
            Self::submit_active_flow,
        );
        let watcher = cx.spawn_in(window, async move |this, cx| {
            while rx.changed().await.is_ok() {
                let next = rx.borrow_and_update().clone();
                let keep = this.update_in(cx, |this, window, cx| {
                    this.on_detail_flow_updated(&flow_id, next, window, cx)
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        });
        let qr_flow_id = initial.flow_id.clone();
        let qr_ticker = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(plugin_ui::QR_TICK_INTERVAL)
                    .await;
                let keep = this.update_in(cx, |this, _, cx| {
                    let Some(active) = &this.active_flow else {
                        return false;
                    };
                    if active.snapshot.flow_id != qr_flow_id {
                        return false;
                    }
                    if plugin_ui::needs_qr_countdown_tick(&active.snapshot, Instant::now()) {
                        cx.notify();
                    }
                    true
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        });
        let mut active = ActiveDetailFlow {
            navigation: navigation::Navigation::default(),
            plugin_id: meta.plugin_id,
            kind: meta.kind,
            entry_key: meta.entry_key,
            fallback_title: meta.fallback_title,
            snapshot: initial,
            inputs,
            _watcher: watcher,
            _qr_ticker: qr_ticker,
        };
        active.sync_navigation(window, cx);
        self.active_flow = Some(active);
        cx.notify();
    }

    fn on_detail_flow_updated(
        &mut self,
        flow_id: &str,
        mut next: PluginFlowSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let matches_active = self
            .active_flow
            .as_ref()
            .is_some_and(|a| a.snapshot.flow_id == flow_id);
        if !matches_active {
            return false;
        }
        match &next.phase {
            PluginFlowPhase::LoginDone { resumed_tasks, .. } => {
                let resumed = *resumed_tasks;
                let pid = next.plugin_id.clone();
                self.touched_logins.remove(&pid);
                if let Some(mut finished) = self.active_flow.take()
                    && let Some(mut inp) = finished.inputs.take()
                {
                    inp.wipe_all(window, cx);
                }
                if resumed > 0 {
                    self.detail_notice = Some((
                        pid,
                        tr_format!(
                            "{resumed} 个任务已继续",
                            "{resumed} 個任務已繼續",
                            "{resumed} tasks resumed"
                        ),
                    ));
                }
                self.refresh_installed(window, cx);
                false
            }
            PluginFlowPhase::BrowseDone(outcome) => {
                let outcome = outcome.clone();
                if let Some(mut finished) = self.active_flow.take()
                    && let Some(mut inp) = finished.inputs.take()
                {
                    inp.wipe_all(window, cx);
                }
                cx.emit(PluginsEvent::BrowseFinished(outcome));
                cx.notify();
                false
            }
            PluginFlowPhase::Cancelled { timed_out } => {
                let timed_out = *timed_out;
                if let Some(mut finished) = self.active_flow.take()
                    && let Some(mut inp) = finished.inputs.take()
                {
                    inp.wipe_all(window, cx);
                }
                if timed_out {
                    self.detail_error = Some(
                        tr!(
                            "插件取消会话超时，已重置该插件子进程",
                            "外掛取消工作階段逾時，已重設該外掛子處理序",
                            "Plugin session cancel timed out. The worker process was reset."
                        )
                        .to_owned(),
                    );
                }
                cx.notify();
                false
            }
            PluginFlowPhase::Opening
            | PluginFlowPhase::Showing { .. }
            | PluginFlowPhase::Failed { .. } => {
                if let Some(active) = self.active_flow.as_mut() {
                    // 首栏更新可能在本地点击后、服务登记动作前送达。同一版视图仍须禁止重复点击。
                    if active.kind == FlowKind::Browse
                        && let PluginFlowPhase::Showing {
                            view: previous,
                            busy_action: Some(action),
                            ..
                        } = &active.snapshot.phase
                        && let PluginFlowPhase::Showing {
                            view,
                            busy_action,
                            inline_error: None,
                            ..
                        } = &mut next.phase
                        && previous.rev == view.rev
                        && busy_action.is_none()
                    {
                        *busy_action = Some(action.clone());
                    }
                    active
                        .navigation
                        .advance(&active.snapshot.phase, &next.phase);
                    active.snapshot = next;
                    active.sync_navigation(window, cx);
                    FlowViewInputs::sync(
                        &mut active.inputs,
                        Some(&active.snapshot),
                        window,
                        cx,
                        Self::submit_active_flow,
                    );
                }
                cx.notify();
                true
            }
        }
    }

    pub(super) fn select_flow_value(
        &mut self,
        key: String,
        value: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if let Some(active) = self.active_flow.as_mut()
            && let Some(inputs) = active.inputs.as_mut()
        {
            inputs.set_value(key, value);
            cx.notify();
        }
    }

    pub(super) fn submit_active_flow(
        &mut self,
        action: &plugin_ui::FlowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = self.active_flow.as_mut() else {
            return;
        };
        let PluginFlowPhase::Showing {
            view, busy_action, ..
        } = &mut active.snapshot.phase
        else {
            return;
        };
        if busy_action.is_some() || !action.matches(&active.snapshot.flow_id, view.rev) {
            return;
        }
        let values = active
            .inputs
            .as_mut()
            .map(|inp| inp.collect_for_action(view, &action.id, window, cx))
            .unwrap_or_default();
        let rev = action.rev;
        let plugin_id = &active.plugin_id;
        let flow_id = action.flow_id.clone();
        // 同一点击周期内就禁止重复提交，不等插件进程收到请求。
        if active.kind == FlowKind::Browse {
            *busy_action = Some(action.id.clone());
        }
        let kind = active.kind;
        let service = self.tasks.read(cx).service().clone();
        let handle = match kind {
            FlowKind::Login => {
                service.submit_plugin_login(plugin_id, &flow_id, rev, &action.id, values)
            }
            FlowKind::Browse => service.submit_plugin_browse(&flow_id, rev, &action.id, values),
        };
        self._flow_submit_task = cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _closed = this.update(cx, |this, cx| {
                if let Some(active) = this.active_flow.as_mut()
                    && active.snapshot.flow_id == flow_id
                    && let PluginFlowPhase::Showing {
                        view,
                        busy_action,
                        inline_error,
                        ..
                    } = &mut active.snapshot.phase
                    && view.rev == rev
                {
                    let failure = match result {
                        Ok(Ok(())) => None,
                        Ok(Err(err)) => Some(crate::i18n::error(&err)),
                        Err(join) => Some(join.to_string()),
                    };
                    if let Some(error) = failure {
                        *busy_action = None;
                        *inline_error = Some(error);
                    }
                }
                cx.notify();
            });
        });
        cx.notify();
    }

    pub(super) fn reopen_active_flow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prev) = self.active_flow.take() else {
            return;
        };
        let plugin_id = prev.plugin_id;
        let kind = prev.kind;
        let entry_key = prev.entry_key;
        let fallback_title = prev.fallback_title;
        let flow_id = prev.snapshot.flow_id;
        if let Some(mut inp) = prev.inputs {
            inp.wipe_all(window, cx);
        }
        let service = self.tasks.read(cx).service().clone();
        match kind {
            FlowKind::Login => {
                let cancel_handle = service.cancel_plugin_login(&plugin_id, Some(&flow_id));
                self._flow_submit_task = cx.spawn_in(window, async move |this, cx| {
                    let _ = cancel_handle.await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.start_login_flow(plugin_id, window, cx);
                    });
                });
            }
            FlowKind::Browse => {
                drop(service.cancel_plugin_browse(&flow_id));
                if let Some(entry_key) = entry_key {
                    self.start_browse_flow(plugin_id, entry_key, fallback_title, window, cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn cancel_active_flow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut prev) = self.active_flow.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        let service = self.tasks.read(cx).service();
        match prev.kind {
            FlowKind::Login => {
                self.touched_logins.remove(&prev.plugin_id);
                drop(service.cancel_plugin_login(&prev.plugin_id, Some(&prev.snapshot.flow_id)));
            }
            FlowKind::Browse => {
                drop(service.cancel_plugin_browse(&prev.snapshot.flow_id));
            }
        }
        cx.notify();
    }

    /// 关闭插件页或切换到设置页前执行同步擦除与后台会话回收：
    /// 1. 立即擦除当前活跃视图输入框中的敏感凭据缓冲；
    /// 2. 取消任何未完成的 `browse` 会话；
    /// 3. 对本页打开过的 `login` 会话，除主窗口当前选中任务正处于 `Offer::AccountRequired` 等待接管的插件外，全部取消释放。
    pub(crate) fn cleanup_before_close(
        &mut self,
        keep_stage_login_plugin: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service().clone();
        if let Some(mut prev) = self.active_flow.take() {
            if let Some(mut inp) = prev.inputs.take() {
                inp.wipe_all(window, cx);
            }
            match prev.kind {
                FlowKind::Browse => {
                    drop(service.cancel_plugin_browse(&prev.snapshot.flow_id));
                }
                FlowKind::Login => {
                    self.touched_logins.insert(prev.plugin_id);
                }
            }
        }
        let touched = std::mem::take(&mut self.touched_logins);
        for pid in touched {
            if keep_stage_login_plugin != Some(pid.as_str()) {
                drop(service.cancel_plugin_login(&pid, None));
            }
        }
    }

    fn detach_or_cancel_flow_on_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut prev) = self.active_flow.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        if prev.kind == FlowKind::Browse {
            drop(
                self.tasks
                    .read(cx)
                    .service()
                    .cancel_plugin_browse(&prev.snapshot.flow_id),
            );
        }
    }

    /// 请求退出登录指定账号：若当前有正在使用该账号的任务则先展示影响提示要求二次确认，否则直接退出。
    pub(super) fn request_logout_account(
        &mut self,
        plugin_id: String,
        account_id: String,
        cx: &mut Context<Self>,
    ) {
        self.detail_error = None;
        self.detail_notice = None;
        let result = self
            .tasks
            .read(cx)
            .service()
            .active_tasks_using_account(&plugin_id, &account_id);
        let active_count = match result {
            Ok(count) => count,
            Err(err) => {
                self.detail_error = Some(crate::i18n::error(&err));
                cx.notify();
                return;
            }
        };
        if active_count > 0 {
            self.confirm_logout = Some((plugin_id, account_id, active_count));
            cx.notify();
            return;
        }
        self.execute_logout_account(plugin_id, account_id, cx);
    }

    pub(super) fn execute_logout_account(
        &mut self,
        plugin_id: String,
        account_id: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm_logout = None;
        self.detail_error = None;
        let service = self.tasks.read(cx).service();
        if service.plugin_account_signing_out(&plugin_id, &account_id) {
            cx.notify();
            return;
        }
        let handle = service.logout_plugin_account(&plugin_id, &account_id);
        // 退出可能晚于详情页关闭，失败提示由主窗口接收。
        let tasks = self.tasks.clone();
        cx.spawn(async move |_, cx| {
            let reason = match handle.await {
                Ok(Ok(())) => return,
                Ok(Err(err)) => crate::i18n::error(&err),
                Err(join) => join.to_string(),
            };
            let message = tr_format!(
                "{plugin_id} 退出登录失败。{reason}",
                "{plugin_id} 登出失敗。{reason}",
                "Could not sign out of {plugin_id}. {reason}"
            );
            tasks.update(cx, |tasks, cx| tasks.tell(message, cx));
        })
        .detach();
        cx.notify();
    }
}

struct DetailFlowMeta {
    plugin_id: String,
    kind: FlowKind,
    entry_key: Option<String>,
    fallback_title: String,
}

impl Render for PluginsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let single = crate::shell::single_column(window);
        let width = f32::from(window.viewport_size().width);
        let list_w = (width * 0.34).clamp(LIST_MIN, LIST_WIDTH);

        let browser = self
            .active_flow
            .as_ref()
            .and_then(ActiveDetailFlow::browser)
            .is_some();
        let content = if browser {
            self.active_flow
                .as_mut()
                .expect("导航视图已打开")
                .begin_avatars(single, cx);
            self.render_detail(single, cx)
        } else if single {
            if self.single_viewing && self.selected.is_some() {
                self.render_detail(true, cx)
            } else {
                self.render_list(None, true, cx)
            }
        } else {
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .child(self.render_list(Some(list_w), false, cx))
                .child(div().w(px(1.)).my(px(16.)).bg(theme::rule()).flex_none())
                .child(self.render_detail(false, cx))
        };

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .child(content)
            .when_some(self.render_modal(width, cx), |page, modal| {
                page.child(modal)
            })
    }
}

/// 为重合主机构造默认选择：默认使用新安装/更新/启用的插件 `favored`。
pub(super) fn default_overlap_picks(
    overlaps: &[HostOverlap],
    favored: &str,
) -> BTreeMap<String, String> {
    overlaps
        .iter()
        .map(|overlap| {
            let pick = if overlap.plugins.iter().any(|id| id == favored) {
                favored.to_owned()
            } else {
                overlap.plugins.first().cloned().unwrap_or_default()
            };
            (overlap.pattern.as_pattern_str(), pick)
        })
        .collect()
}

/// 文本搜索：匹配编号、名称、说明与作者（不区分大小写）。
fn matches_text_query(item: &PluginItem<'_>, query: &str) -> bool {
    let contains = |text: &str| text.to_ascii_lowercase().contains(query);
    if contains(item.id) || contains(item.name) {
        return true;
    }
    let desc = item
        .installed
        .and_then(|info| {
            info.description_i18n
                .get(crate::i18n::current().tag())
                .or(info.description.as_deref())
        })
        .or_else(|| {
            item.listing.and_then(|l| {
                l.description_i18n
                    .get(crate::i18n::current().tag())
                    .or(l.description.as_deref())
            })
        });
    if desc.is_some_and(contains) {
        return true;
    }
    let author = item
        .installed
        .and_then(|info| info.author.as_deref())
        .or_else(|| item.listing.and_then(|l| l.author.as_deref()));
    author.is_some_and(contains)
}
