//! 插件页（设计文档 5.14）：仓库浏览、已安装与有更新视图、按关键词或网址查找、类型筛选、详情、通用设置项、
//! 安全 README 渲染、重合主机切换、安装/更新/启用确认面板与本地/GitHub 外部安装。

mod confirm;
mod detail;
mod external;
mod list;
mod readme;
mod text;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, Task, Window, div, px,
};
use solen_app::plugin::{HostOverlap, Index, Listing, OptionItem, SettingKind};
use solen_app::{
    Accept, Inspection, InstallFrom, PluginInfo, PluginSource, PluginState, SiteChoice,
};

use self::confirm::ConfirmModal;
use self::external::ExternalModal;
use self::text::Category;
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
    Ready(Index),
    Failed(String),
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
}

/// 左栏列表中的一项（可能只来自仓库索引、只来自已安装、或两者皆有）。
pub(super) struct PluginItem<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub installed: Option<&'a PluginInfo>,
    pub listing: Option<&'a Listing>,
}

pub struct PluginsView {
    pub(super) tasks: Entity<Tasks>,
    pub(super) installed: Vec<PluginInfo>,
    pub(super) sites: Vec<SiteChoice>,
    pub(super) index: IndexState,
    pub(super) tab: ViewTab,
    pub(super) category: Category,
    pub(super) search: Entity<InputState>,
    pub(super) search_query: String,
    pub(super) selected: Option<String>,
    /// 从任务失败页「打开插件设置」跳进来时，记录高亮设置区的插件编号
    pub(super) focus_settings_for: Option<String>,
    /// 单栏模式下正处于详情视图
    pub(super) single_viewing: bool,
    /// 当前选中插件的「支持的网站」是否已展开全部
    pub(super) expanded_hosts: bool,
    /// 等待二次点击确认卸载的插件编号
    pub(super) confirm_uninstall: Option<String>,
    /// 详情页最近一次操作的失败原因
    pub(super) detail_error: Option<String>,
    /// 当前选中插件的 README 加载状态：`(插件编号, 上次取用的地址, 状态)`
    pub(super) readme: Option<(String, Option<String>, ReadmeState)>,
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
    _choice_tasks: HashMap<(String, String), Task<()>>,
}

impl EventEmitter<PluginsEvent> for PluginsView {}

impl PluginsView {
    pub fn new(
        tasks: Entity<Tasks>,
        target: Option<PluginTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (installed, sites) = {
            let service = tasks.read(cx).service();
            (service.plugins(), service.plugin_sites())
        };
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("搜索插件，或粘贴网址查找支持的插件")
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
            |this: &mut Self, _, event: &TasksEvent, window, cx| {
                if let TasksEvent::PluginsChanged = event {
                    this.refresh_installed(window, cx);
                }
            },
        );
        let mut view = PluginsView {
            tasks,
            installed,
            sites,
            index: IndexState::Loading,
            tab: ViewTab::Repo,
            category: Category::All,
            search,
            search_query: String::new(),
            selected: None,
            focus_settings_for: None,
            single_viewing: false,
            expanded_hosts: false,
            confirm_uninstall: None,
            detail_error: None,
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
            _choice_tasks: HashMap::new(),
        };
        if let Some(target) = target {
            view.select_plugin(target, window, cx);
        }
        view.load_index(false, window, cx);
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
        self.pick_selected(target.id, window, cx);
    }

    /// 如果插件页上盖着确认面板或外部安装面板，则关掉它并返回 true；否则返回 false 交由主窗口关闭插件页。
    pub fn dismiss_modal(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.modal.take().is_some() {
            self.inspecting = None;
            cx.notify();
            return true;
        }
        if self.confirm_uninstall.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    /// 拉取插件仓库索引（`refresh` 为 true 时跳过一小时缓存强制重取）。
    pub(super) fn load_index(
        &mut self,
        refresh: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.index = IndexState::Loading;
        let handle = self.tasks.read(cx).service().plugin_index(refresh);
        self._index_task = cx.spawn_in(window, async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(index)) => Ok(index),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("获取插件索引时出错：{join}")),
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(index) => {
                        this.index = IndexState::Ready(index);
                        // 索引就绪后同步一次已装列表（`update` 字段会随索引重算）
                        this.refresh_installed(window, cx);
                        if this.selected.is_none()
                            && let Some(first) = this.first_visible_id(cx)
                        {
                            this.pick_selected(first, window, cx);
                        } else if let Some(id) = this.selected.clone() {
                            this.ensure_readme(&id, false, cx);
                        }
                    }
                    Err(reason) => {
                        this.index = IndexState::Failed(reason);
                        if this.selected.is_none()
                            && let Some(first) = this.first_visible_id(cx)
                        {
                            this.pick_selected(first, window, cx);
                        }
                    }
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
        if let Some(id) = self.selected.clone() {
            self.sync_settings_for(&id, window, cx);
            self.ensure_choices_for(&id, false, cx);
            self.ensure_readme(&id, false, cx);
        }
        cx.notify();
    }

    /// 选中插件 `id`，并准备它的设置输入框、动态选项与 README。
    pub(super) fn pick_selected(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.selected.as_deref() != Some(id.as_str());
        self.selected = Some(id.clone());
        if changed {
            self.expanded_hosts = false;
            self.confirm_uninstall = None;
            self.detail_error = None;
            if self.focus_settings_for.as_deref() != Some(id.as_str()) {
                self.focus_settings_for = None;
            }
        }
        self.sync_settings_for(&id, window, cx);
        self.ensure_choices_for(&id, false, cx);
        self.ensure_readme(&id, false, cx);
        cx.notify();
    }

    /// 在仓库索引中查找插件 `id`。
    pub(super) fn listing(&self, id: &str) -> Option<&Listing> {
        match &self.index {
            IndexState::Ready(index) => index.get(id),
            IndexState::Loading | IndexState::Failed(_) => None,
        }
    }

    /// 在已装列表中查找插件 `id`。
    pub(super) fn installed_info(&self, id: &str) -> Option<&PluginInfo> {
        self.installed.iter().find(|info| info.id == id)
    }

    /// 插件 `id` 给人看的名字（优先已装清单，其次仓库索引，再次编号）。
    pub(super) fn plugin_name(&self, id: &str) -> String {
        self.installed_info(id)
            .map(|info| info.name.clone())
            .or_else(|| self.listing(id).map(|listing| listing.name.clone()))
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
            let mut ids: Vec<String> = matched.installed;
            for id in matched.repo {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            let mut items = Vec::new();
            for id in &ids {
                let installed = self.installed_info(id);
                let listing = self.listing(id);
                if let Some(item) = self.build_item(installed, listing)
                    && self.matches_tab_and_category(&item)
                {
                    items.push(item);
                }
            }
            return (items, Some((host, matched.drm)));
        }

        let mut items: Vec<PluginItem<'a>> = Vec::new();
        let mut seen = BTreeSet::new();
        match self.tab {
            ViewTab::Repo => {
                if let IndexState::Ready(index) = &self.index {
                    for listing in &index.plugins {
                        seen.insert(listing.id.as_str());
                        let installed = self.installed_info(&listing.id);
                        if let Some(item) = self.build_item(installed, Some(listing)) {
                            items.push(item);
                        }
                    }
                }
                // 同时列出非仓库来源（GitHub / 本地）的已装插件，避免在默认视图中找不到
                for info in &self.installed {
                    if seen.insert(info.id.as_str())
                        && let Some(item) = self.build_item(Some(info), None)
                    {
                        items.push(item);
                    }
                }
            }
            ViewTab::Installed => {
                for info in &self.installed {
                    let listing = self.listing(&info.id);
                    if let Some(item) = self.build_item(Some(info), listing) {
                        items.push(item);
                    }
                }
            }
            ViewTab::Updates => {
                for info in &self.installed {
                    if info.update.is_some() {
                        let listing = self.listing(&info.id);
                        if let Some(item) = self.build_item(Some(info), listing) {
                            items.push(item);
                        }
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

    fn build_item<'a>(
        &self,
        installed: Option<&'a PluginInfo>,
        listing: Option<&'a Listing>,
    ) -> Option<PluginItem<'a>> {
        match (installed, listing) {
            (Some(info), listing) => Some(PluginItem {
                id: &info.id,
                name: &info.name,
                installed: Some(info),
                listing,
            }),
            (None, Some(listing)) => Some(PluginItem {
                id: &listing.id,
                name: &listing.name,
                installed: None,
                listing: Some(listing),
            }),
            (None, None) => None,
        }
    }

    fn matches_tab_and_category(&self, item: &PluginItem<'_>) -> bool {
        let in_tab = match self.tab {
            ViewTab::Repo => true,
            ViewTab::Installed => item.installed.is_some(),
            ViewTab::Updates => item.installed.is_some_and(|info| info.update.is_some()),
        };
        in_tab && self.matches_category(item)
    }

    fn matches_category(&self, item: &PluginItem<'_>) -> bool {
        let ops = item
            .installed
            .filter(|info| !info.ops.is_empty())
            .map(|info| info.ops.as_slice())
            .or_else(|| item.listing.map(|listing| listing.ops.as_slice()))
            .unwrap_or(&[]);
        self.category.matches(ops)
    }

    fn first_visible_id(&self, cx: &gpui_kit::App) -> Option<String> {
        let (items, _) = self.visible_items(cx);
        items.first().map(|item| item.id.to_owned())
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
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("检查插件信息时出错：{join}")),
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
            Some(PluginSource::Repo { channel, .. }) => InstallFrom::Repo {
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
                id: id.clone(),
                channel: None,
            },
        };
        let handle = self.tasks.read(cx).service().inspect_plugin(from);
        let tag = id.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(inspection)) => Ok(inspection),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("检查插件更新时出错：{join}")),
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
            self.detail_error = Some(error.to_string());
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
                    let name = self.plugin_name(&id);
                    let sites = default_overlap_picks(&overlaps, &id);
                    self.modal = Some(Modal::Confirm(Box::new(ConfirmModal::Enable {
                        id,
                        name,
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
                    self.detail_error = Some(error.to_string());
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
            self.detail_error = Some(error.to_string());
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
                        "已设置，输入新值以替换"
                    } else {
                        "输入密钥"
                    };
                    if !self.settings_inputs.contains_key(&key) {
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
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(join) => Err(format!("读取可选项时出错：{join}")),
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

    /// 按需拉取选中插件 `id` 的 README（仓库按 `readme_url`，本地/GitHub 读包内 `README.md`）。
    pub(super) fn ensure_readme(&mut self, id: &str, force: bool, cx: &mut Context<Self>) {
        let url_str = self
            .listing(id)
            .and_then(|listing| listing.readme_url.clone());
        if !force
            && let Some((cached_id, cached_url, _)) = &self.readme
            && cached_id == id
            && cached_url == &url_str
        {
            return;
        }
        let parsed = match &url_str {
            Some(raw) => match hs_m3u8_core::Url::parse(raw) {
                Ok(url) => Some(url),
                Err(_) => {
                    self.readme = Some((
                        id.to_owned(),
                        url_str,
                        ReadmeState::Failed("仓库索引中的说明文档地址无效".to_owned()),
                    ));
                    return;
                }
            },
            None => None,
        };
        let target_id = id.to_owned();
        let target_url = url_str.clone();
        self.readme = Some((target_id.clone(), target_url.clone(), ReadmeState::Loading));
        let handle = self.tasks.read(cx).service().plugin_readme(id, parsed);
        self._readme_task = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(body)) => Ok(body),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("读取说明文档时出错：{join}")),
            };
            let _closed = this.update(cx, |this, cx| {
                if this.selected.as_deref() == Some(target_id.as_str()) {
                    let state = match result {
                        Ok(body) => ReadmeState::Ready(body),
                        Err(reason) => ReadmeState::Failed(reason),
                    };
                    this.readme = Some((target_id, target_url, state));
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
            self.settings_errors
                .insert(pair, "请输入密钥，或点击「清除」移除已存的值".to_owned());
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
                self.settings_errors.insert(pair, error.to_string());
                cx.notify();
                false
            }
        }
    }
}

impl Render for PluginsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let single = crate::shell::single_column(window);
        let width = f32::from(window.viewport_size().width);
        let list_w = (width * 0.34).clamp(LIST_MIN, LIST_WIDTH);

        let content = if single {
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
        .and_then(|info| info.description.as_deref())
        .or_else(|| item.listing.and_then(|l| l.description.as_deref()));
    if desc.is_some_and(contains) {
        return true;
    }
    let author = item
        .installed
        .and_then(|info| info.author.as_deref())
        .or_else(|| item.listing.and_then(|l| l.author.as_deref()));
    author.is_some_and(contains)
}
