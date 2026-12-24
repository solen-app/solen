//! 「位置」原生功能区、`⌘K` 粘贴与搜索统一浮层及按数据类型复用的契约视图控制器。

pub mod attr;
pub mod cmdk;
pub mod dataset;
pub mod image_cache;
pub mod sidebar;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _,
    FontWeight, InteractiveElement as _, MouseButton, ParentElement as _, PathPromptOptions,
    Styled as _, Subscription, Window, div, px,
};
use solen_app::plugin::{
    ContainerRef, ContractDownloadItem, GenericFilterKind, GenericPage, StorageEntry, StorageRoot,
    StorageRootKind,
};
use solen_app::{
    BulkDownloadSource, ContainerPreview, NewPinnedPlace, NewRecentPlace, PasteResolution,
    PinnedPlace, PlaceAccountListEntry, PlaceAccountRow, PlaceDownloadItem, PlaceIconKind,
    PlaceTargetKind, PlacesSidebar, RecentPlace, TaskId, WorkspaceCapabilities,
};

use self::cmdk::{CmdKPasteState, CmdKScope, CmdKSearchHit, CmdKState, parse_single_http_url};
use self::dataset::{
    BreadcrumbTarget, DatasetBody, DatasetHost, DatasetOrigin, DatasetState, FocusedRowAction,
    StorageFolderInit,
};
use self::image_cache::{ContractImageCache, decode_proxied_image};
use self::sidebar::BulkModalState;
use crate::tasks::{Tasks, TasksEvent};
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size};
use crate::{format, i18n, theme};

/// 顶层功能区分段（0 个契约插件时固定为 `Download` 且隐藏分段栏）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkspaceSection {
    #[default]
    Download,
    Video,
    Places,
}

/// `PlacesState` 向外层 `Shell` 发出的协同事件。
#[derive(Debug, Clone)]
pub enum PlacesEvent {
    /// 切换顶层功能区（如从 `⌘K` 打开某个位置或进入目录）。
    SwitchSection(WorkspaceSection),
    /// 打开插件管理并聚焦至「位置与存储」相关插件（`add_account` 为 true 时聚焦账号登录）。
    OpenPluginsForPlaces { add_account: bool },
    /// 打开插件管理并定位到指定插件详情页。
    OpenPluginDetail { plugin_id: String },
    /// 按普通链接或旧版协议 1/2 插件提交常规下载任务（跳过协议 3 粘贴预检）。
    SubmitPlainLink {
        url: String,
        preferred_plugin: Option<String>,
    },
    /// 向主窗口通知条发送反馈消息。
    Tell(String),
}

/// 位置左栏当前选中的行标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PlacesSelection {
    Pinned(i64),
    Account(String, Option<String>),
    Recent(i64),
}

/// 账户下切换多个 `generic.lists` 页签的请求参数。
#[derive(Debug, Clone)]
pub struct AccountGenericListReq {
    pub plugin_id: String,
    pub plugin_name: String,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    pub lists: Vec<PlaceAccountListEntry>,
    pub list_id: String,
}

/// 从搜索结果直接打开某个独立 `generic` 页面目标的请求参数。
#[derive(Debug, Clone)]
pub struct StandaloneGenericReq {
    pub plugin_id: String,
    pub plugin_name: String,
    pub account_id: Option<String>,
    pub target: String,
    pub title: String,
}

/// 直接入队单个契约下载条目的请求参数。
#[derive(Debug, Clone)]
pub struct DirectSingleReq {
    pub plugin_id: Option<String>,
    pub account_id: Option<String>,
    pub item: PlaceDownloadItem,
    pub display_name: String,
    pub size: Option<u64>,
    pub close_cmdk: bool,
}

/// 导航进入存储源子目录的目标参数。
#[derive(Debug, Clone)]
pub struct StorageDirNav {
    pub root: String,
    pub root_name: String,
    pub root_kind: StorageRootKind,
    pub path: String,
}

/// 单文件直下入队后的底部非阻断可撤销提示条。
#[derive(Debug, Clone)]
pub struct UndoToast {
    pub seq: u64,
    pub task_ids: Vec<TaskId>,
    pub title: String,
    pub detail: String,
}

/// 「位置」功能区与 `⌘K` 浮层的状态实体。
pub struct PlacesState {
    tasks: Entity<Tasks>,
    home: Option<PathBuf>,
    capabilities: WorkspaceCapabilities,
    plugin_names: BTreeMap<String, String>,
    pub(super) sidebar: PlacesSidebar,
    pub(super) selection: Option<PlacesSelection>,
    pub(super) editing_pins: bool,
    pub(super) single_viewing_stage: bool,
    pub(super) stage_dataset: Option<DatasetState>,
    pub(super) cmdk_dataset: Option<DatasetState>,
    pub(super) stage_filter_input: Entity<InputState>,
    pub(super) images: ContractImageCache,
    image_pump_scheduled: bool,
    pub(super) bulk_modal: Option<BulkModalState>,
    pub(super) bulk_modal_focus: FocusHandle,
    bulk_req_seq: u64,
    active_bulk_plan_id: Option<String>,
    pub(super) cmdk: CmdKState,
    suppress_cmdk_input_change: bool,
    cmdk_prev_focus: Option<FocusHandle>,
    undo_toast: Option<UndoToast>,
    toast_seq: u64,
    next_seq: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PlacesEvent> for PlacesState {}

impl PlacesState {
    pub fn new(
        tasks: Entity<Tasks>,
        home: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let capabilities = tasks.read(cx).service().workspace_capabilities();
        let plugin_names = collect_plugin_names(tasks.read(cx).service());
        let sidebar = tasks
            .read(cx)
            .service()
            .places_sidebar()
            .unwrap_or_default();

        let stage_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!("筛选当前目录", "篩選目前目錄", "Filter current view")
            })
        });
        let cmdk_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!("筛选预览列表", "篩選預覽清單", "Filter preview")
            })
        });
        let cmdk_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "粘贴链接，或搜索位置与来源…",
                    "貼上連結，或搜尋位置與來源…",
                    "Paste a URL, or search places & sources…"
                )
            })
        });

        let sub_tasks = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, window, cx| match event {
                TasksEvent::PluginsChanged => {
                    this.refresh_capabilities_and_sidebar(window, cx);
                }
                TasksEvent::Configured(_) => {
                    this.stage_filter_input.update(cx, |input, cx| {
                        input.set_placeholder(
                            tr!("筛选当前目录", "篩選目前目錄", "Filter current view"),
                            window,
                            cx,
                        );
                    });
                    this.cmdk.filter_input.update(cx, |input, cx| {
                        input.set_placeholder(
                            tr!("筛选预览列表", "篩選預覽清單", "Filter preview"),
                            window,
                            cx,
                        );
                    });
                    this.cmdk.input.update(cx, |input, cx| {
                        input.set_placeholder(
                            tr!(
                                "粘贴链接，或搜索位置与来源…",
                                "貼上連結，或搜尋位置與來源…",
                                "Paste a URL, or search places & sources…"
                            ),
                            window,
                            cx,
                        );
                    });
                    this.refresh_capabilities_and_sidebar(window, cx);
                }
                _ => {}
            },
        );

        let sub_stage_filter = cx.subscribe(
            &stage_filter_input,
            |this: &mut Self, input, event: &InputEvent, cx| {
                if this.bulk_modal.is_some() {
                    return;
                }
                if matches!(event, InputEvent::Change)
                    && let Some(ds) = &mut this.stage_dataset
                {
                    ds.filter_query = input.read(cx).value().to_string();
                    ds.focused_row = 0;
                    cx.notify();
                }
            },
        );

        let sub_cmdk_filter = cx.subscribe(
            &cmdk_filter_input,
            |this: &mut Self, input, event: &InputEvent, cx| {
                if this.bulk_modal.is_some() {
                    return;
                }
                if matches!(event, InputEvent::Change)
                    && let Some(ds) = &mut this.cmdk_dataset
                {
                    ds.filter_query = input.read(cx).value().to_string();
                    ds.focused_row = 0;
                    cx.notify();
                }
            },
        );

        let sub_cmdk_input = cx.subscribe_in(
            &cmdk_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| {
                if this.bulk_modal.is_some() {
                    return;
                }
                match event {
                    InputEvent::Change => {
                        if this.suppress_cmdk_input_change {
                            return;
                        }
                        let next_q = input.read(cx).value().to_string();
                        this.on_cmdk_query_changed(next_q, window, cx);
                    }
                    InputEvent::PressEnter { secondary, .. } => {
                        this.confirm_cmdk_primary(*secondary, window, cx);
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                }
            },
        );

        let bulk_modal_focus = cx.focus_handle();

        Self {
            tasks,
            home,
            capabilities,
            plugin_names,
            sidebar,
            selection: None,
            editing_pins: false,
            single_viewing_stage: false,
            stage_dataset: None,
            cmdk_dataset: None,
            stage_filter_input,
            images: ContractImageCache::default(),
            image_pump_scheduled: false,
            bulk_modal: None,
            bulk_modal_focus,
            bulk_req_seq: 0,
            active_bulk_plan_id: None,
            cmdk: CmdKState {
                open: false,
                input: cmdk_input,
                filter_input: cmdk_filter_input,
                query: String::new(),
                scope: CmdKScope::All,
                paste: None,
                remote_hits: Vec::new(),
                search_total_sources: 0,
                search_done_sources: 0,
                search_failed_sources: 0,
                focused_hit: 0,
                inspect_seq: 0,
                search_seq: 0,
            },
            suppress_cmdk_input_change: false,
            cmdk_prev_focus: None,
            undo_toast: None,
            toast_seq: 0,
            next_seq: 1,
            _subscriptions: vec![sub_tasks, sub_stage_filter, sub_cmdk_filter, sub_cmdk_input],
        }
    }

    pub fn capabilities(&self) -> WorkspaceCapabilities {
        self.capabilities
    }

    pub fn is_cmdk_open(&self) -> bool {
        self.cmdk.open
    }

    pub fn has_bulk_modal(&self) -> bool {
        self.bulk_modal.is_some()
    }

    pub fn any_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.cmdk.open
            || self
                .stage_filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .cmdk
                .filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    /// 刷新功能区能力与位置左栏快照（在插件安装、启停、账号增删后自动触发）。
    pub fn refresh_capabilities_and_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service().clone();
        self.capabilities = service.workspace_capabilities();
        self.plugin_names = collect_plugin_names(&service);
        if let Ok(sidebar) = service.places_sidebar() {
            self.sidebar = sidebar;
        }
        if self.sidebar.pinned.is_empty() {
            self.editing_pins = false;
        }
        // 若当前舞台所属插件已被停用或卸载，清空旧舞台并尝试切到首个可用入口
        if let Some(ds) = &self.stage_dataset {
            let still_active = service
                .plugins()
                .into_iter()
                .any(|p| p.id == ds.plugin_id && p.enabled);
            if !still_active {
                self.stage_dataset = None;
                self.selection = None;
                if self.capabilities.has_places {
                    self.ensure_initial_place_loaded(window, cx);
                }
            }
        }
        cx.notify();
    }

    /// 初次进入「位置」功能区且右侧舞台为空时，默认打开首条「常用」或首条「账户」。
    pub fn ensure_initial_place_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage_dataset.is_some() {
            return;
        }
        if let Some(pin) = self.sidebar.pinned.first().cloned() {
            self.open_pinned_place(&pin, window, cx);
        } else if let Some(acc) = self.sidebar.accounts.first().cloned() {
            self.open_account_row(&acc, window, cx);
        } else if let Some(rec) = self.sidebar.recent.first().cloned() {
            self.open_recent_place(&rec, window, cx);
        }
    }

    /// 从插件管理点击「在位置中打开 →」直达对应插件/账号的位置舞台。
    pub fn open_plugin_in_places(
        &mut self,
        plugin_id: String,
        account_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_capabilities_and_sidebar(window, cx);
        let matched = self
            .sidebar
            .accounts
            .iter()
            .find(|row| {
                row.plugin_id == plugin_id && (account_id.is_none() || row.account_id == account_id)
            })
            .or_else(|| {
                self.sidebar
                    .accounts
                    .iter()
                    .find(|row| row.plugin_id == plugin_id)
            })
            .cloned();
        if let Some(acc) = matched {
            self.single_viewing_stage = true;
            self.open_account_row(&acc, window, cx);
        } else {
            self.ensure_initial_place_loaded(window, cx);
        }
        cx.notify();
    }

    pub(super) fn dataset_for(&self, host: DatasetHost) -> Option<&DatasetState> {
        match host {
            DatasetHost::PlacesStage => self.stage_dataset.as_ref(),
            DatasetHost::CmdKPreview => self.cmdk_dataset.as_ref(),
        }
    }

    pub(super) fn dataset_for_mut(&mut self, host: DatasetHost) -> Option<&mut DatasetState> {
        match host {
            DatasetHost::PlacesStage => self.stage_dataset.as_mut(),
            DatasetHost::CmdKPreview => self.cmdk_dataset.as_mut(),
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        s
    }

    pub(super) fn plugin_display_name(&self, plugin_id: &str) -> String {
        self.plugin_names
            .get(plugin_id)
            .cloned()
            .unwrap_or_else(|| plugin_id.to_owned())
    }

    pub(super) fn effective_dest_display(&self, custom: Option<&Path>, cx: &App) -> String {
        let folder = custom.unwrap_or_else(|| self.tasks.read(cx).folder().as_path());
        format::path(folder, self.home.as_deref())
    }

    fn reset_filter_input_for(
        &mut self,
        host: DatasetHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match host {
            DatasetHost::PlacesStage => &self.stage_filter_input,
            DatasetHost::CmdKPreview => &self.cmdk.filter_input,
        };
        input.update(cx, |st, cx| {
            if !st.value().is_empty() {
                st.set_value("", window, cx);
            }
        });
    }

    pub(super) fn clear_dataset_filter(
        &mut self,
        host: DatasetHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filter_input_for(host, window, cx);
        if let Some(ds) = self.dataset_for_mut(host) {
            ds.filter_query.clear();
            ds.focused_row = 0;
        }
        cx.notify();
    }

    // ---------------- ⌘K 统一浮层控制 ----------------

    /// 打开 `⌘K` 统一浮层；默认搜索范围跟随当前所在功能区（`Places` 内默认为「位置」，`Download` 内默认为「全部」）。
    pub fn open_cmdk(
        &mut self,
        section: WorkspaceSection,
        initial_text: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.cmdk.open {
            self.cmdk_prev_focus = window.focused(cx);
        }
        self.cmdk.open = true;
        self.cmdk.scope = if section == WorkspaceSection::Places && self.capabilities.has_places {
            CmdKScope::Places
        } else {
            CmdKScope::All
        };
        self.cmdk.focused_hit = 0;
        let query = initial_text.unwrap_or_default();
        self.set_cmdk_input_text(&query, window, cx);
        self.on_cmdk_query_changed(query, window, cx);
        self.cmdk
            .input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// 由下载页粘贴栏、拖拽或剪贴板已完成 `inspect_paste` 后直接带解析结果打开 `⌘K` 浮层（零重复 RPC）。
    pub fn open_cmdk_with_paste_resolution(
        &mut self,
        url: String,
        resolution: PasteResolution,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.cmdk.open {
            self.cmdk_prev_focus = window.focused(cx);
        }
        self.cmdk.open = true;
        self.cmdk.query = url.clone();
        self.cmdk.inspect_seq = self.cmdk.inspect_seq.wrapping_add(1);
        self.cmdk.search_seq = self.cmdk.search_seq.wrapping_add(1);
        self.cmdk.remote_hits.clear();
        self.cmdk.search_total_sources = 0;
        self.cmdk.search_done_sources = 0;
        self.cmdk.search_failed_sources = 0;
        self.set_cmdk_input_text(&url, window, cx);
        self.apply_cmdk_paste_resolution(resolution, window, cx);
        self.cmdk
            .input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub fn close_cmdk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.cmdk.open {
            return;
        }
        if matches!(
            self.bulk_modal,
            Some(
                BulkModalState::Preparing { .. }
                    | BulkModalState::Ready { .. }
                    | BulkModalState::Failed { .. }
            )
        ) {
            self.cancel_bulk_modal(cx);
        }
        self.cmdk.open = false;
        self.cmdk.paste = None;
        self.cmdk_dataset = None;
        self.cmdk.inspect_seq = self.cmdk.inspect_seq.wrapping_add(1);
        self.cmdk.search_seq = self.cmdk.search_seq.wrapping_add(1);
        if let Some(prev) = self.cmdk_prev_focus.take() {
            prev.focus(window, cx);
        }
        cx.notify();
    }

    fn set_cmdk_input_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.suppress_cmdk_input_change = true;
        let val = text.to_owned();
        self.cmdk.input.update(cx, |st, cx| {
            st.set_value(val, window, cx);
        });
        self.suppress_cmdk_input_change = false;
    }

    pub(super) fn clear_cmdk_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_cmdk_input_text("", window, cx);
        self.on_cmdk_query_changed(String::new(), window, cx);
        self.cmdk
            .input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    fn on_cmdk_query_changed(
        &mut self,
        next_query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cmdk.query = next_query.clone();
        self.cmdk.focused_hit = 0;
        if let Some(url) = parse_single_http_url(&next_query) {
            let url_owned = url.to_owned();
            self.cmdk.search_seq = self.cmdk.search_seq.wrapping_add(1);
            self.cmdk.remote_hits.clear();
            self.cmdk.search_total_sources = 0;
            self.cmdk.search_done_sources = 0;
            self.cmdk.search_failed_sources = 0;
            self.trigger_cmdk_inspect(url_owned, None, window, cx);
        } else {
            self.cmdk.paste = None;
            self.cmdk_dataset = None;
            self.cmdk.inspect_seq = self.cmdk.inspect_seq.wrapping_add(1);
            self.trigger_cmdk_search(next_query, cx);
        }
        cx.notify();
    }

    pub(super) fn trigger_cmdk_inspect(
        &mut self,
        url: String,
        preferred_plugin: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cmdk.inspect_seq = self.cmdk.inspect_seq.wrapping_add(1);
        let seq = self.cmdk.inspect_seq;
        self.cmdk.paste = Some(CmdKPasteState::Inspecting { url: url.clone() });
        self.cmdk_dataset = None;
        let handle = self
            .tasks
            .read(cx)
            .service()
            .inspect_paste(&url, preferred_plugin);
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update_in(cx, move |this, window, cx| {
                if !this.cmdk.open || this.cmdk.inspect_seq != seq {
                    return;
                }
                match res {
                    Ok(Ok(resolution)) => {
                        this.apply_cmdk_paste_resolution(resolution, window, cx);
                    }
                    Ok(Err(error)) => {
                        this.cmdk.paste = Some(CmdKPasteState::Failed {
                            url,
                            message: i18n::error(&error),
                        });
                    }
                    Err(join_err) => {
                        this.cmdk.paste = Some(CmdKPasteState::Failed {
                            url,
                            message: join_err.to_string(),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn apply_cmdk_paste_resolution(
        &mut self,
        resolution: PasteResolution,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filter_input_for(DatasetHost::CmdKPreview, window, cx);
        self.cmdk_dataset = None;
        match &resolution {
            PasteResolution::OpenContainer {
                url,
                plugin_id,
                account_id,
                container,
                preview,
            } => {
                let seq = self.alloc_seq();
                let pname = self.plugin_name_from_ctx(plugin_id, cx);
                let origin = DatasetOrigin {
                    request_seq: seq,
                    plugin_id: plugin_id.clone(),
                    plugin_name: pname.clone(),
                    account_id: account_id.clone(),
                    account_label: None,
                };
                let mut built = match (container, preview.as_ref()) {
                    (ContainerRef::Storage(st_ref), ContainerPreview::Storage(out)) => {
                        let trimmed = st_ref.path.trim_matches('/');
                        let root_name = if trimmed.is_empty() {
                            st_ref.root.clone()
                        } else {
                            trimmed
                                .rsplit_once('/')
                                .map_or_else(|| trimmed.to_owned(), |(_, leaf)| leaf.to_owned())
                        };
                        Some(DatasetState::from_storage_output(
                            origin,
                            StorageFolderInit {
                                root: st_ref.root.clone(),
                                root_name,
                                root_kind: StorageRootKind::Folder,
                                has_multiple_roots: false,
                                path: st_ref.path.clone(),
                            },
                            out.clone(),
                        ))
                    }
                    (ContainerRef::Generic(gen_ref), ContainerPreview::Generic(page)) => {
                        Some(DatasetState::from_generic_page(
                            origin,
                            gen_ref.target.clone(),
                            Vec::new(),
                            (**page).clone(),
                        ))
                    }
                    (
                        container_ref,
                        ContainerPreview::Error {
                            message,
                            account_required,
                        },
                    ) => {
                        let title = match container_ref {
                            ContainerRef::Storage(s) => s.root.clone(),
                            ContainerRef::Generic(g) => g.target.clone(),
                            ContainerRef::Video(v) => v.work_id.clone(),
                        };
                        let mut ds = DatasetState::new_loading(origin, title.clone());
                        ds.body = DatasetBody::Error {
                            title,
                            message: message.clone(),
                            account_required: *account_required,
                        };
                        Some(ds)
                    }
                    _ => None,
                };
                let is_non_account_paste = match container {
                    ContainerRef::Generic(g) => g.account.is_none(),
                    ContainerRef::Storage(s) => {
                        s.account.is_none()
                            && !self.plugin_storage_requires_account(plugin_id, cx)
                            && !self.is_public_account_root(plugin_id, &s.path)
                    }
                    ContainerRef::Video(_) => false,
                };
                if let Some(ds) = &mut built {
                    ds.from_pasted_url = Some(url.clone());
                    ds.is_non_account_paste = is_non_account_paste;
                }
                self.cmdk_dataset = built;
            }
            PasteResolution::DownloadBatch {
                url,
                plugin_id,
                account_id,
                items,
            } => {
                let seq = self.alloc_seq();
                let pname = self.plugin_name_from_ctx(plugin_id, cx);
                let mut ds = DatasetState::from_download_batch(
                    DatasetOrigin {
                        request_seq: seq,
                        plugin_id: plugin_id.clone(),
                        plugin_name: pname.clone(),
                        account_id: account_id.clone(),
                        account_label: None,
                    },
                    pname,
                    Some(url.clone()),
                    items.clone(),
                );
                ds.from_pasted_url = Some(url.clone());
                self.cmdk_dataset = Some(ds);
            }
            _ => {}
        }
        self.cmdk.paste = Some(CmdKPasteState::Resolved {
            resolution: Box::new(resolution),
            focused_candidate: 0,
        });
    }

    fn trigger_cmdk_search(&mut self, raw_query: String, cx: &mut Context<Self>) {
        self.cmdk.search_seq = self.cmdk.search_seq.wrapping_add(1);
        let seq = self.cmdk.search_seq;
        self.cmdk.remote_hits.clear();
        self.cmdk.search_total_sources = 0;
        self.cmdk.search_done_sources = 0;
        self.cmdk.search_failed_sources = 0;

        let trimmed = raw_query.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }

        let service = self.tasks.read(cx).service().clone();
        let searchable_sources: Vec<SearchableSource> = service
            .plugins()
            .into_iter()
            .filter(|info| info.enabled && matches!(info.state, solen_app::PluginState::Ready))
            .filter_map(|info| {
                let search_spec = info
                    .provides
                    .as_ref()
                    .and_then(|p| p.generic.as_ref())
                    .and_then(|g| g.search.as_ref())?;
                let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();
                let default_account = info
                    .accounts
                    .iter()
                    .find(|a| a.is_default)
                    .or_else(|| info.accounts.first())
                    .map(|a| a.account_id.clone());
                let mut default_filters = BTreeMap::new();
                for f in &search_spec.filters {
                    if let Some(val) = &f.value {
                        default_filters.insert(f.id.clone(), val.clone());
                    } else if f.kind == GenericFilterKind::Select
                        && let Some(first_opt) = f.options.first()
                    {
                        default_filters.insert(
                            f.id.clone(),
                            serde_json::Value::String(first_opt.id.clone()),
                        );
                    }
                }
                Some(SearchableSource {
                    plugin_id: info.id,
                    plugin_name: pname,
                    account_id: default_account,
                    filters: default_filters,
                })
            })
            .collect();

        self.cmdk.search_total_sources = searchable_sources.len();
        if searchable_sources.is_empty() {
            return;
        }
        // 真正的输入防抖：先等待 160ms 无新按键后再向各插件发起 generic_search RPC，避免连续击键打爆上游配额
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(160))
                .await;
            let _gone = this.update(cx, move |this, cx| {
                if !this.cmdk.open || this.cmdk.search_seq != seq || this.cmdk.paste.is_some() {
                    return;
                }
                this.dispatch_debounced_cmdk_searches(seq, trimmed, searchable_sources, cx);
            });
        })
        .detach();
    }

    fn dispatch_debounced_cmdk_searches(
        &mut self,
        seq: u64,
        trimmed: String,
        searchable_sources: Vec<SearchableSource>,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service().clone();
        for src in searchable_sources {
            let pid = src.plugin_id;
            let pname = src.plugin_name;
            let acc_id = src.account_id;
            let handle =
                service.generic_search(&pid, acc_id.clone(), trimmed.clone(), src.filters, None);
            cx.spawn(async move |this, cx| {
                let res = handle.await;
                let _gone = this.update(cx, move |this, cx| {
                    if !this.cmdk.open || this.cmdk.search_seq != seq || this.cmdk.paste.is_some() {
                        return;
                    }
                    this.cmdk.search_done_sources += 1;
                    match res {
                        Ok(Ok(page)) => {
                            for sec in page.sections {
                                for item in sec.items {
                                    this.cmdk.remote_hits.push(CmdKSearchHit::RemoteGeneric {
                                        plugin_id: pid.clone(),
                                        plugin_name: pname.clone(),
                                        account_id: acc_id.clone(),
                                        item,
                                    });
                                }
                            }
                        }
                        Ok(Err(_)) | Err(_) => {
                            this.cmdk.search_failed_sources += 1;
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub(super) fn available_cmdk_scopes(&self) -> Vec<CmdKScope> {
        let mut scopes = vec![CmdKScope::All];
        if self.capabilities.has_places {
            scopes.push(CmdKScope::Places);
        }
        if self.capabilities.has_search {
            scopes.push(CmdKScope::Other);
        }
        scopes
    }

    pub fn cycle_cmdk_scope(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !self.cmdk.open || self.cmdk.paste.is_some() || self.bulk_modal.is_some() {
            return;
        }
        let scopes = self.available_cmdk_scopes();
        if scopes.len() <= 1 {
            return;
        }
        let pos = scopes
            .iter()
            .position(|s| *s == self.cmdk.scope)
            .unwrap_or(0);
        let next = if forward {
            (pos + 1) % scopes.len()
        } else {
            (pos + scopes.len() - 1) % scopes.len()
        };
        self.cmdk.scope = scopes[next];
        self.cmdk.focused_hit = 0;
        cx.notify();
    }

    pub(super) fn collect_cmdk_hits(&self, scope: CmdKScope) -> Vec<CmdKSearchHit> {
        let q = self.cmdk.query.trim().to_ascii_lowercase();
        let mut hits = Vec::new();

        if matches!(scope, CmdKScope::All | CmdKScope::Places) {
            for pin in &self.sidebar.pinned {
                if q.is_empty()
                    || pin.title.to_ascii_lowercase().contains(&q)
                    || pin
                        .subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                {
                    hits.push(CmdKSearchHit::Pinned(pin.clone()));
                }
            }
            for acc in &self.sidebar.accounts {
                let ptitle = i18n::plugin(&acc.plugin_name, &acc.plugin_name_i18n);
                if q.is_empty()
                    || ptitle.to_ascii_lowercase().contains(&q)
                    || acc
                        .account_name
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                    || acc
                        .account_handle
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                {
                    hits.push(CmdKSearchHit::Account(acc.clone()));
                }
            }
            for rec in &self.sidebar.recent {
                if q.is_empty()
                    || rec.title.to_ascii_lowercase().contains(&q)
                    || rec
                        .subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                {
                    hits.push(CmdKSearchHit::Recent(rec.clone()));
                }
            }
            // 若当前位置舞台打开了某个存储目录且输入了搜索词，同时匹配当前目录内条目
            if !q.is_empty()
                && let Some(ds) = &self.stage_dataset
                && let DatasetBody::StorageFolder {
                    root,
                    root_name,
                    root_kind,
                    entries,
                    ..
                } = &ds.body
            {
                for entry in entries {
                    if entry.name.to_ascii_lowercase().contains(&q) {
                        if entry.dir {
                            hits.push(CmdKSearchHit::StageStorageDir {
                                plugin_name: ds.plugin_name.clone(),
                                root: root.clone(),
                                root_name: root_name.clone(),
                                root_kind: *root_kind,
                                path: entry.path.clone(),
                                name: entry.name.clone(),
                            });
                        } else {
                            hits.push(CmdKSearchHit::StageStorageFile {
                                plugin_id: ds.plugin_id.clone(),
                                plugin_name: ds.plugin_name.clone(),
                                account_id: ds.account_id.clone(),
                                root: root.clone(),
                                path: entry.path.clone(),
                                name: entry.name.clone(),
                                size: entry.size,
                            });
                        }
                    }
                }
            }
        }

        if matches!(scope, CmdKScope::All | CmdKScope::Other) {
            hits.extend(self.cmdk.remote_hits.iter().cloned());
        }
        hits
    }

    pub(super) fn submit_plain_from_cmdk(
        &mut self,
        url: String,
        preferred_plugin: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_cmdk(window, cx);
        cx.emit(PlacesEvent::SubmitPlainLink {
            url,
            preferred_plugin,
        });
    }

    /// 在 `⌘K` 容器预览点击「在位置中打开」：零拷贝将预览数据移交位置主舞台，并仅在非账户级粘贴目标时记入「最近打开」。
    pub(super) fn open_cmdk_container_in_places(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.capabilities.has_places {
            return;
        }
        let Some(ds) = self.cmdk_dataset.take() else {
            return;
        };

        let mut new_selection = None;
        if ds.is_non_account_paste
            && let Some(desc) = ds.pin_descriptor()
            && let Ok(rec) = self
                .tasks
                .read(cx)
                .service()
                .record_recent_place(NewRecentPlace {
                    plugin_id: ds.plugin_id.clone(),
                    target_kind: desc.target_kind,
                    root: desc.root,
                    path_or_target: desc.path_or_target,
                    title: desc.title,
                    subtitle: desc.subtitle,
                    icon_kind: desc.icon_kind,
                })
        {
            new_selection = Some(PlacesSelection::Recent(rec.id));
        }
        if let Ok(sidebar) = self.tasks.read(cx).service().places_sidebar() {
            self.sidebar = sidebar;
        }
        self.reset_filter_input_for(DatasetHost::PlacesStage, window, cx);
        if let Some(sel) = new_selection {
            self.selection = Some(sel);
        } else if !ds.is_non_account_paste
            && self
                .sidebar
                .accounts
                .iter()
                .any(|row| row.plugin_id == ds.plugin_id && row.account_id == ds.account_id)
        {
            self.selection = Some(PlacesSelection::Account(
                ds.plugin_id.clone(),
                ds.account_id.clone(),
            ));
        } else {
            self.selection = None;
        }
        self.single_viewing_stage = true;
        self.stage_dataset = Some(ds);
        self.close_cmdk(window, cx);
        cx.emit(PlacesEvent::SwitchSection(WorkspaceSection::Places));
        cx.notify();
    }

    fn plugin_storage_requires_account(&self, plugin_id: &str, cx: &App) -> bool {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|p| p.id == plugin_id)
            .and_then(|p| p.provides)
            .and_then(|prov| prov.storage)
            .is_some_and(|st| st.accounts)
    }

    fn is_public_account_root(&self, plugin_id: &str, path: &str) -> bool {
        path.trim_matches('/').is_empty()
            && self
                .sidebar
                .accounts
                .iter()
                .any(|row| row.plugin_id == plugin_id && row.account_id.is_none())
    }

    fn default_active_account_for(&self, plugin_id: &str, cx: &App) -> Option<String> {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|p| p.id == plugin_id)
            .and_then(|p| {
                p.accounts
                    .iter()
                    .find(|a| a.is_default && a.state == solen_app::PluginAccountState::Active)
                    .or_else(|| {
                        p.accounts
                            .iter()
                            .find(|a| a.state == solen_app::PluginAccountState::Active)
                    })
                    .map(|a| a.account_id.clone())
            })
    }

    /// `⌘K` 中按下 `Enter` 或 `⌘↵`（`force_enqueue = true`）。
    pub(super) fn confirm_cmdk_primary(
        &mut self,
        force_enqueue: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.cmdk.open || self.bulk_modal.is_some() {
            return;
        }
        if let Some(paste_state) = self.cmdk.paste.clone() {
            if let CmdKPasteState::Resolved {
                resolution,
                focused_candidate,
            } = paste_state
            {
                match *resolution {
                    PasteResolution::DirectDownload {
                        url,
                        plugin_id,
                        account_id,
                        item,
                    } => {
                        let title = item.title.clone().unwrap_or(url);
                        self.enqueue_direct_single(
                            DirectSingleReq {
                                plugin_id: Some(plugin_id),
                                account_id,
                                item: PlaceDownloadItem::Direct {
                                    title: item.title,
                                    url: item.url,
                                    headers: item.headers,
                                    expected_checksum: item.expected_checksum,
                                },
                                display_name: title,
                                size: item.size,
                                close_cmdk: true,
                            },
                            window,
                            cx,
                        );
                    }
                    PasteResolution::OpenContainer { .. }
                    | PasteResolution::DownloadBatch { .. } => {
                        let selected_count = self
                            .cmdk_dataset
                            .as_ref()
                            .map_or(0, |ds| ds.selected_downloads().1);
                        if selected_count > 0 {
                            self.enqueue_selected_from_dataset(
                                DatasetHost::CmdKPreview,
                                true,
                                window,
                                cx,
                            );
                        } else if force_enqueue {
                            if let Some(FocusedRowAction::DownloadSingle {
                                plugin_id,
                                account_id,
                                item,
                                display_name,
                                size,
                            }) = self
                                .cmdk_dataset
                                .as_ref()
                                .and_then(|ds| ds.current_focused_action())
                            {
                                self.enqueue_direct_single(
                                    DirectSingleReq {
                                        plugin_id,
                                        account_id,
                                        item,
                                        display_name,
                                        size,
                                        close_cmdk: true,
                                    },
                                    window,
                                    cx,
                                );
                            } else if let Some((_, bulk_src)) = self
                                .cmdk_dataset
                                .as_ref()
                                .and_then(|ds| ds.bulk_download_action())
                            {
                                self.start_bulk_prepare(bulk_src, window, cx);
                            }
                        } else {
                            self.execute_focused_dataset_row(DatasetHost::CmdKPreview, window, cx);
                        }
                    }
                    PasteResolution::Ambiguous {
                        url,
                        candidates,
                        allow_plain_download,
                    } => {
                        let total = candidates.len() + usize::from(allow_plain_download);
                        if total == 0 {
                            return;
                        }
                        let idx = focused_candidate.min(total - 1);
                        if let Some(cand) = candidates.get(idx) {
                            if cand.has_provides {
                                self.trigger_cmdk_inspect(
                                    url,
                                    Some(cand.plugin_id.clone()),
                                    window,
                                    cx,
                                );
                            } else {
                                self.submit_plain_from_cmdk(
                                    url,
                                    Some(cand.plugin_id.clone()),
                                    window,
                                    cx,
                                );
                            }
                        } else {
                            self.submit_plain_from_cmdk(url, None, window, cx);
                        }
                    }
                    PasteResolution::LegacyPlugin { url, plugin_id } => {
                        self.submit_plain_from_cmdk(url, Some(plugin_id), window, cx);
                    }
                    PasteResolution::PlainUrl { url } => {
                        self.submit_plain_from_cmdk(url, None, window, cx);
                    }
                    PasteResolution::Drm { .. } => {}
                }
            }
            return;
        }

        let hits = self.collect_cmdk_hits(self.cmdk.scope);
        if hits.is_empty() {
            return;
        }
        let idx = self.cmdk.focused_hit.min(hits.len() - 1);
        if let Some(hit) = hits.into_iter().nth(idx) {
            self.activate_cmdk_hit(hit, window, cx);
        }
    }

    // ---------------- 键盘导航与 Esc 分层收起 ----------------

    /// 按优先级关闭最顶层位置弹窗/浮层/选择状态；有消费时返回 `true`。
    pub fn dismiss_top_layer(
        &mut self,
        section: WorkspaceSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.bulk_modal.is_some() {
            self.dismiss_bulk_modal(window, cx);
            return true;
        }
        if self.cmdk.open {
            self.close_cmdk(window, cx);
            return true;
        }
        if section != WorkspaceSection::Places {
            return false;
        }
        if let Some(ds) = &mut self.stage_dataset {
            let cleared_checks = match &mut ds.body {
                DatasetBody::StorageFolder { checked_paths, .. } if !checked_paths.is_empty() => {
                    checked_paths.clear();
                    true
                }
                DatasetBody::Generic { checked_ids, .. } if !checked_ids.is_empty() => {
                    checked_ids.clear();
                    true
                }
                DatasetBody::DownloadBatch {
                    checked_indices, ..
                } if !checked_indices.is_empty() => {
                    checked_indices.clear();
                    true
                }
                _ => false,
            };
            if cleared_checks {
                cx.notify();
                return true;
            }
            if !ds.filter_query.is_empty() {
                self.clear_dataset_filter(DatasetHost::PlacesStage, window, cx);
                return true;
            }
        }
        if self.single_viewing_stage {
            self.single_viewing_stage = false;
            cx.notify();
            return true;
        }
        false
    }

    /// 键盘上下方向键移动 `⌘K` 或位置舞台当前行焦点。
    pub fn step_focus_key(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        if self.bulk_modal.is_some() {
            return true;
        }
        if self.cmdk.open {
            if let Some(CmdKPasteState::Resolved {
                resolution,
                focused_candidate,
            }) = &mut self.cmdk.paste
            {
                match resolution.as_ref() {
                    PasteResolution::Ambiguous {
                        candidates,
                        allow_plain_download,
                        ..
                    } => {
                        let total = candidates.len() + usize::from(*allow_plain_download);
                        if total > 0 {
                            let cur = (*focused_candidate).min(total - 1);
                            *focused_candidate = if down {
                                (cur + 1).min(total - 1)
                            } else {
                                cur.saturating_sub(1)
                            };
                            cx.notify();
                        }
                        return true;
                    }
                    PasteResolution::OpenContainer { .. }
                    | PasteResolution::DownloadBatch { .. } => {
                        if let Some(ds) = &mut self.cmdk_dataset
                            && ds.step_focus(down)
                        {
                            cx.notify();
                        }
                        return true;
                    }
                    _ => return true,
                }
            }
            let hits_len = self.collect_cmdk_hits(self.cmdk.scope).len();
            if hits_len > 0 {
                let cur = self.cmdk.focused_hit.min(hits_len - 1);
                self.cmdk.focused_hit = if down {
                    (cur + 1).min(hits_len - 1)
                } else {
                    cur.saturating_sub(1)
                };
                cx.notify();
            }
            return true;
        }

        if let Some(ds) = &mut self.stage_dataset
            && ds.step_focus(down)
        {
            cx.notify();
            return true;
        }
        false
    }

    /// 键盘 `Enter` 主操作（在 `⌘K` 或位置舞台内激活当前聚焦行）。
    pub fn primary_key(
        &mut self,
        force_enqueue: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.bulk_modal.is_some() {
            return true;
        }
        if self.cmdk.open {
            self.confirm_cmdk_primary(force_enqueue, window, cx);
            return true;
        }
        self.execute_focused_dataset_row(DatasetHost::PlacesStage, window, cx)
    }

    /// 键盘 `⌘A` / `Ctrl+A` 全选当前可见可下载项。
    pub fn select_all_key(&mut self, cx: &mut Context<Self>) -> bool {
        if self.bulk_modal.is_some() {
            return false;
        }
        if self.cmdk.open {
            if let Some(ds) = &mut self.cmdk_dataset {
                ds.toggle_select_all_visible();
                cx.notify();
                return true;
            }
            return false;
        }
        if let Some(ds) = &mut self.stage_dataset {
            ds.toggle_select_all_visible();
            cx.notify();
            return true;
        }
        false
    }

    fn execute_focused_dataset_row(
        &mut self,
        host: DatasetHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(action) = self
            .dataset_for(host)
            .and_then(|ds| ds.current_focused_action())
        else {
            return false;
        };
        match action {
            FocusedRowAction::OpenStorageRoot(root) => {
                self.enter_storage_root(host, root, true, window, cx);
            }
            FocusedRowAction::EnterStorageDir {
                root,
                root_name,
                root_kind,
                path,
            } => {
                self.navigate_storage_dir(
                    host,
                    StorageDirNav {
                        root,
                        root_name,
                        root_kind,
                        path,
                    },
                    window,
                    cx,
                );
            }
            FocusedRowAction::DownloadSingle {
                plugin_id,
                account_id,
                item,
                display_name,
                size,
            } => {
                self.enqueue_direct_single(
                    DirectSingleReq {
                        plugin_id,
                        account_id,
                        item,
                        display_name,
                        size,
                        close_cmdk: host == DatasetHost::CmdKPreview,
                    },
                    window,
                    cx,
                );
            }
            FocusedRowAction::OpenGenericTarget {
                target,
                crumb_label,
            } => {
                self.navigate_generic_target(host, target, Some(crumb_label), window, cx);
            }
        }
        true
    }

    // ---------------- 位置数据异步加载 ----------------

    fn plugin_name_from_ctx(&self, plugin_id: &str, cx: &App) -> String {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|p| p.id == plugin_id)
            .map(|p| i18n::plugin(&p.name, &p.name_i18n).to_owned())
            .unwrap_or_else(|| plugin_id.to_owned())
    }

    pub(super) fn open_account_row(
        &mut self,
        acc: &PlaceAccountRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = Some(PlacesSelection::Account(
            acc.plugin_id.clone(),
            acc.account_id.clone(),
        ));
        self.reset_filter_input_for(DatasetHost::PlacesStage, window, cx);
        let plugin_name = i18n::plugin(&acc.plugin_name, &acc.plugin_name_i18n).to_owned();
        let account_label = acc
            .account_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| acc.account_handle.clone());

        if acc.has_storage {
            let seq = self.alloc_seq();
            let title = account_label.clone().unwrap_or_else(|| plugin_name.clone());
            self.stage_dataset = Some(DatasetState::new_loading(
                DatasetOrigin {
                    request_seq: seq,
                    plugin_id: acc.plugin_id.clone(),
                    plugin_name: plugin_name.clone(),
                    account_id: acc.account_id.clone(),
                    account_label: account_label.clone(),
                },
                title.clone(),
            ));
            let pid = acc.plugin_id.clone();
            let aid = acc.account_id.clone();
            let handle = self
                .tasks
                .read(cx)
                .service()
                .storage_roots(&pid, aid.clone());
            cx.spawn_in(window, async move |this, cx| {
                let res = handle.await;
                let _gone = this.update_in(cx, move |this, window, cx| {
                    if this
                        .stage_dataset
                        .as_ref()
                        .is_none_or(|ds| ds.request_seq != seq)
                    {
                        return;
                    }
                    match res {
                        Ok(Ok(mut roots)) => {
                            if roots.len() == 1 {
                                let single_root = roots.swap_remove(0);
                                this.enter_storage_root(
                                    DatasetHost::PlacesStage,
                                    single_root,
                                    false,
                                    window,
                                    cx,
                                );
                            } else if let Some(ds) = &mut this.stage_dataset {
                                ds.body = DatasetBody::StorageRoots {
                                    roots,
                                    kind_filter: None,
                                };
                            }
                        }
                        Ok(Err(error)) => {
                            if let Some(ds) = &mut this.stage_dataset {
                                ds.body = DatasetBody::Error {
                                    title,
                                    message: i18n::error(&error),
                                    account_required: is_auth_error(&error),
                                };
                            }
                        }
                        Err(join_err) => {
                            if let Some(ds) = &mut this.stage_dataset {
                                ds.body = DatasetBody::Error {
                                    title,
                                    message: join_err.to_string(),
                                    account_required: false,
                                };
                            }
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        } else if let Some(first_list) = acc.generic_lists.first() {
            self.open_account_generic_list(
                AccountGenericListReq {
                    plugin_id: acc.plugin_id.clone(),
                    plugin_name,
                    account_id: acc.account_id.clone(),
                    account_label,
                    lists: acc.generic_lists.clone(),
                    list_id: first_list.id.clone(),
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn open_account_generic_list(
        &mut self,
        req: AccountGenericListReq,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filter_input_for(DatasetHost::PlacesStage, window, cx);
        let seq = self.alloc_seq();
        let list_title = req
            .lists
            .iter()
            .find(|l| l.id == req.list_id)
            .map(|l| i18n::plugin(&l.title, &l.title_i18n).to_owned())
            .unwrap_or_else(|| req.plugin_name.clone());
        let mut loading = DatasetState::new_loading(
            DatasetOrigin {
                request_seq: seq,
                plugin_id: req.plugin_id.clone(),
                plugin_name: req.plugin_name.clone(),
                account_id: req.account_id.clone(),
                account_label: req.account_label.clone(),
            },
            list_title.clone(),
        );
        loading.account_lists = req.lists.clone();
        loading.active_list_id = Some(req.list_id.clone());
        self.stage_dataset = Some(loading);

        let target = format!("list:{}", req.list_id);
        let fallback_target = req.list_id.clone();
        let pid = req.plugin_id;
        let pname = req.plugin_name;
        let aid = req.account_id;
        let albl = req.account_label;
        let lists = req.lists;
        let lid = req.list_id;
        let service = self.tasks.read(cx).service().clone();
        let handle = service.generic_list(&pid, aid.clone(), target.clone(), None);

        cx.spawn_in(window, async move |this, cx| {
            let first = handle.await;
            let (used_target, final_res): (String, Result<GenericPage, (String, bool)>) =
                match first {
                    Ok(Ok(page)) => (target, Ok(page)),
                    Ok(Err(_)) => {
                        let retry = service
                            .generic_list(&pid, aid.clone(), fallback_target.clone(), None)
                            .await;
                        match retry {
                            Ok(Ok(page)) => (fallback_target, Ok(page)),
                            Ok(Err(err)) => (
                                fallback_target,
                                Err((i18n::error(&err), is_auth_error(&err))),
                            ),
                            Err(e) => (fallback_target, Err((e.to_string(), false))),
                        }
                    }
                    Err(e) => (target, Err((e.to_string(), false))),
                };
            let _gone = this.update(cx, move |this, cx| {
                if this
                    .stage_dataset
                    .as_ref()
                    .is_none_or(|ds| ds.request_seq != seq)
                {
                    return;
                }
                match final_res {
                    Ok(page) => {
                        let mut ds = DatasetState::from_generic_page(
                            DatasetOrigin {
                                request_seq: seq,
                                plugin_id: pid,
                                plugin_name: pname,
                                account_id: aid,
                                account_label: albl,
                            },
                            used_target,
                            Vec::new(),
                            page,
                        );
                        ds.account_lists = lists;
                        ds.active_list_id = Some(lid);
                        this.stage_dataset = Some(ds);
                    }
                    Err((message, account_required)) => {
                        if let Some(ds) = &mut this.stage_dataset {
                            ds.body = DatasetBody::Error {
                                title: list_title,
                                message,
                                account_required,
                            };
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn open_standalone_generic_target(
        &mut self,
        req: StandaloneGenericReq,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filter_input_for(DatasetHost::PlacesStage, window, cx);
        self.selection = None;
        let seq = self.alloc_seq();
        self.stage_dataset = Some(DatasetState::new_loading(
            DatasetOrigin {
                request_seq: seq,
                plugin_id: req.plugin_id.clone(),
                plugin_name: req.plugin_name.clone(),
                account_id: req.account_id.clone(),
                account_label: None,
            },
            req.title.clone(),
        ));
        let handle = self.tasks.read(cx).service().generic_list(
            &req.plugin_id,
            req.account_id.clone(),
            req.target.clone(),
            None,
        );
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                if this
                    .stage_dataset
                    .as_ref()
                    .is_none_or(|ds| ds.request_seq != seq)
                {
                    return;
                }
                match res {
                    Ok(Ok(page)) => {
                        this.stage_dataset = Some(DatasetState::from_generic_page(
                            DatasetOrigin {
                                request_seq: seq,
                                plugin_id: req.plugin_id,
                                plugin_name: req.plugin_name,
                                account_id: req.account_id,
                                account_label: None,
                            },
                            req.target,
                            Vec::new(),
                            page,
                        ));
                    }
                    Ok(Err(error)) => {
                        if let Some(ds) = &mut this.stage_dataset {
                            ds.body = DatasetBody::Error {
                                title: req.title,
                                message: i18n::error(&error),
                                account_required: is_auth_error(&error),
                            };
                        }
                    }
                    Err(join_err) => {
                        if let Some(ds) = &mut this.stage_dataset {
                            ds.body = DatasetBody::Error {
                                title: req.title,
                                message: join_err.to_string(),
                                account_required: false,
                            };
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn open_pinned_place(
        &mut self,
        pin: &PinnedPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = Some(PlacesSelection::Pinned(pin.id));
        let root_kind = match pin.icon_kind {
            PlaceIconKind::Chat => StorageRootKind::Chat,
            PlaceIconKind::Group => StorageRootKind::Group,
            PlaceIconKind::Topic => StorageRootKind::Topic,
            _ => StorageRootKind::Folder,
        };
        self.open_stored_target(
            StoredTargetReq {
                plugin_id: pin.plugin_id.clone(),
                account_id: pin.account_id.clone(),
                target_kind: pin.target_kind,
                root: pin.root.clone(),
                root_kind,
                path_or_target: pin.path_or_target.clone(),
                title: pin.title.clone(),
                subtitle: pin.subtitle.clone(),
            },
            window,
            cx,
        );
    }

    /// 当未安装任何 `Places` 插件（仅启用纯搜索/认领类插件）时，直接在 `⌘K` 内展开 `generic` 页面供浏览与入队。
    pub(super) fn open_generic_target_in_cmdk(
        &mut self,
        req: StandaloneGenericReq,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filter_input_for(DatasetHost::CmdKPreview, window, cx);
        let seq = self.alloc_seq();
        let origin = DatasetOrigin {
            request_seq: seq,
            plugin_id: req.plugin_id.clone(),
            plugin_name: req.plugin_name.clone(),
            account_id: req.account_id.clone(),
            account_label: None,
        };
        let is_non_account = req.account_id.is_none();
        let mut init_loading = DatasetState::new_loading(origin.clone(), req.title.clone());
        init_loading.is_non_account_paste = is_non_account;
        self.cmdk_dataset = Some(init_loading);
        self.cmdk.paste = Some(CmdKPasteState::Resolved {
            resolution: Box::new(PasteResolution::OpenContainer {
                url: req.target.clone(),
                plugin_id: req.plugin_id.clone(),
                account_id: req.account_id.clone(),
                container: ContainerRef::Generic(solen_app::plugin::GenericContainerRef {
                    account: req.account_id.clone(),
                    target: req.target.clone(),
                }),
                preview: Box::new(ContainerPreview::Error {
                    message: String::new(),
                    account_required: false,
                }),
            }),
            focused_candidate: 0,
        });
        let handle = self.tasks.read(cx).service().generic_list(
            &req.plugin_id,
            req.account_id,
            req.target.clone(),
            None,
        );
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                if this
                    .cmdk_dataset
                    .as_ref()
                    .is_none_or(|ds| ds.request_seq != seq)
                {
                    return;
                }
                match res {
                    Ok(Ok(page)) => {
                        let mut next_ds =
                            DatasetState::from_generic_page(origin, req.target, Vec::new(), page);
                        next_ds.is_non_account_paste = is_non_account;
                        this.cmdk_dataset = Some(next_ds);
                    }
                    Ok(Err(error)) => {
                        if let Some(ds) = &mut this.cmdk_dataset {
                            ds.body = DatasetBody::Error {
                                title: req.title,
                                message: i18n::error(&error),
                                account_required: is_auth_error(&error),
                            };
                        }
                    }
                    Err(join_err) => {
                        if let Some(ds) = &mut this.cmdk_dataset {
                            ds.body = DatasetBody::Error {
                                title: req.title,
                                message: join_err.to_string(),
                                account_required: false,
                            };
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn open_recent_place(
        &mut self,
        rec: &RecentPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = Some(PlacesSelection::Recent(rec.id));
        let root_kind = match rec.icon_kind {
            PlaceIconKind::Chat => StorageRootKind::Chat,
            PlaceIconKind::Group => StorageRootKind::Group,
            PlaceIconKind::Topic => StorageRootKind::Topic,
            _ => StorageRootKind::Folder,
        };
        let fallback_account = match rec.target_kind {
            PlaceTargetKind::Generic => self.default_active_account_for(&rec.plugin_id, cx),
            PlaceTargetKind::Storage => None,
        };
        self.open_stored_target(
            StoredTargetReq {
                plugin_id: rec.plugin_id.clone(),
                account_id: fallback_account,
                target_kind: rec.target_kind,
                root: rec.root.clone(),
                root_kind,
                path_or_target: rec.path_or_target.clone(),
                title: rec.title.clone(),
                subtitle: rec.subtitle.clone(),
            },
            window,
            cx,
        );
    }

    fn open_stored_target(
        &mut self,
        req: StoredTargetReq,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filter_input_for(DatasetHost::PlacesStage, window, cx);
        let seq = self.alloc_seq();
        let pname = self.plugin_name_from_ctx(&req.plugin_id, cx);
        let origin = DatasetOrigin {
            request_seq: seq,
            plugin_id: req.plugin_id.clone(),
            plugin_name: pname,
            account_id: req.account_id.clone(),
            account_label: req.subtitle.clone(),
        };
        self.stage_dataset = Some(DatasetState::new_loading(origin.clone(), req.title.clone()));
        let service = self.tasks.read(cx).service().clone();

        match req.target_kind {
            PlaceTargetKind::Storage => {
                let root = req.root.unwrap_or_default();
                let path = req.path_or_target;
                let title = req.title;
                let root_kind = req.root_kind;
                let handle = service.storage_list(
                    &req.plugin_id,
                    req.account_id,
                    root.clone(),
                    path.clone(),
                    None,
                );
                cx.spawn_in(window, async move |this, cx| {
                    let res = handle.await;
                    let _gone = this.update(cx, move |this, cx| {
                        if this
                            .stage_dataset
                            .as_ref()
                            .is_none_or(|ds| ds.request_seq != seq)
                        {
                            return;
                        }
                        match res {
                            Ok(Ok(out)) => {
                                this.stage_dataset = Some(DatasetState::from_storage_output(
                                    origin,
                                    StorageFolderInit {
                                        root,
                                        root_name: title,
                                        root_kind,
                                        has_multiple_roots: false,
                                        path,
                                    },
                                    out,
                                ));
                            }
                            Ok(Err(error)) => {
                                if let Some(ds) = &mut this.stage_dataset {
                                    ds.body = DatasetBody::Error {
                                        title,
                                        message: i18n::error(&error),
                                        account_required: is_auth_error(&error),
                                    };
                                }
                            }
                            Err(join_err) => {
                                if let Some(ds) = &mut this.stage_dataset {
                                    ds.body = DatasetBody::Error {
                                        title,
                                        message: join_err.to_string(),
                                        account_required: false,
                                    };
                                }
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            PlaceTargetKind::Generic => {
                let target = req.path_or_target;
                let title = req.title;
                let handle =
                    service.generic_list(&req.plugin_id, req.account_id, target.clone(), None);
                cx.spawn_in(window, async move |this, cx| {
                    let res = handle.await;
                    let _gone = this.update(cx, move |this, cx| {
                        if this
                            .stage_dataset
                            .as_ref()
                            .is_none_or(|ds| ds.request_seq != seq)
                        {
                            return;
                        }
                        match res {
                            Ok(Ok(page)) => {
                                this.stage_dataset = Some(DatasetState::from_generic_page(
                                    origin,
                                    target,
                                    Vec::new(),
                                    page,
                                ));
                            }
                            Ok(Err(error)) => {
                                if let Some(ds) = &mut this.stage_dataset {
                                    ds.body = DatasetBody::Error {
                                        title,
                                        message: i18n::error(&error),
                                        account_required: is_auth_error(&error),
                                    };
                                }
                            }
                            Err(join_err) => {
                                if let Some(ds) = &mut this.stage_dataset {
                                    ds.body = DatasetBody::Error {
                                        title,
                                        message: join_err.to_string(),
                                        account_required: false,
                                    };
                                }
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    pub(super) fn enter_storage_root(
        &mut self,
        host: DatasetHost,
        root: StorageRoot,
        has_multiple_roots: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_storage_folder(
            host,
            StorageDirNav {
                root: root.id,
                root_name: root.name,
                root_kind: root.kind,
                path: String::new(),
            },
            Some(has_multiple_roots),
            window,
            cx,
        );
    }

    pub(super) fn navigate_storage_dir(
        &mut self,
        host: DatasetHost,
        nav: StorageDirNav,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_storage_folder(host, nav, None, window, cx);
    }

    fn load_storage_folder(
        &mut self,
        host: DatasetHost,
        nav: StorageDirNav,
        override_multi_roots: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prev) = self.dataset_for(host).cloned() else {
            return;
        };
        let multi_roots = override_multi_roots.unwrap_or(match &prev.body {
            DatasetBody::StorageFolder {
                has_multiple_roots, ..
            } => *has_multiple_roots,
            DatasetBody::StorageRoots { roots, .. } => roots.len() > 1,
            _ => false,
        });
        self.reset_filter_input_for(host, window, cx);
        let seq = self.alloc_seq();
        let origin = DatasetOrigin {
            request_seq: seq,
            plugin_id: prev.plugin_id.clone(),
            plugin_name: prev.plugin_name.clone(),
            account_id: prev.account_id.clone(),
            account_label: prev.account_label.clone(),
        };
        let mut loading = DatasetState::new_loading(origin.clone(), nav.root_name.clone());
        loading.custom_folder = prev.custom_folder.clone();
        loading.from_pasted_url = prev.from_pasted_url.clone();
        loading.is_non_account_paste = prev.is_non_account_paste;
        if let Some(slot) = self.dataset_for_mut(host) {
            *slot = loading;
        }

        let handle = self.tasks.read(cx).service().storage_list(
            &prev.plugin_id,
            prev.account_id,
            nav.root.clone(),
            nav.path.clone(),
            None,
        );
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                if this
                    .dataset_for(host)
                    .is_none_or(|ds| ds.request_seq != seq)
                {
                    return;
                }
                match res {
                    Ok(Ok(out)) => {
                        let mut next_ds = DatasetState::from_storage_output(
                            origin,
                            StorageFolderInit {
                                root: nav.root,
                                root_name: nav.root_name,
                                root_kind: nav.root_kind,
                                has_multiple_roots: multi_roots,
                                path: nav.path,
                            },
                            out,
                        );
                        next_ds.custom_folder = prev.custom_folder;
                        next_ds.from_pasted_url = prev.from_pasted_url;
                        next_ds.is_non_account_paste = prev.is_non_account_paste;
                        if let Some(slot) = this.dataset_for_mut(host) {
                            *slot = next_ds;
                        }
                    }
                    Ok(Err(error)) => {
                        if let Some(slot) = this.dataset_for_mut(host) {
                            slot.body = DatasetBody::Error {
                                title: nav.root_name,
                                message: i18n::error(&error),
                                account_required: is_auth_error(&error),
                            };
                        }
                    }
                    Err(join_err) => {
                        if let Some(slot) = this.dataset_for_mut(host) {
                            slot.body = DatasetBody::Error {
                                title: nav.root_name,
                                message: join_err.to_string(),
                                account_required: false,
                            };
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn load_more_storage(
        &mut self,
        host: DatasetHost,
        cursor: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((seq, pid, aid, root, path)) = self.dataset_for_mut(host).and_then(|ds| {
            if let DatasetBody::StorageFolder {
                root,
                path,
                loading_more,
                ..
            } = &mut ds.body
            {
                if *loading_more {
                    return None;
                }
                *loading_more = true;
                Some((
                    ds.request_seq,
                    ds.plugin_id.clone(),
                    ds.account_id.clone(),
                    root.clone(),
                    path.clone(),
                ))
            } else {
                None
            }
        }) else {
            return;
        };

        let handle =
            self.tasks
                .read(cx)
                .service()
                .storage_list(&pid, aid, root, path, Some(cursor));
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                let Some(ds) = this.dataset_for_mut(host) else {
                    return;
                };
                if ds.request_seq != seq {
                    return;
                }
                if let DatasetBody::StorageFolder {
                    entries,
                    next_cursor,
                    loading_more,
                    ..
                } = &mut ds.body
                {
                    *loading_more = false;
                    match res {
                        Ok(Ok(out)) => {
                            append_unique_storage_entries(entries, out.entries);
                            *next_cursor = out.next;
                        }
                        Ok(Err(err)) => {
                            cx.emit(PlacesEvent::Tell(i18n::error(&err)));
                        }
                        Err(err) => {
                            cx.emit(PlacesEvent::Tell(err.to_string()));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn navigate_generic_target(
        &mut self,
        host: DatasetHost,
        target: String,
        crumb_label: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prev) = self.dataset_for(host).cloned() else {
            return;
        };
        let mut next_history = match &prev.body {
            DatasetBody::Generic {
                target: cur_target,
                history,
                page,
                ..
            } => {
                let mut h = history.clone();
                if crumb_label.is_some() && page.path.is_empty() && cur_target != &target {
                    h.push((page.title.clone(), cur_target.clone()));
                }
                h
            }
            _ => Vec::new(),
        };
        if let Some(pos) = next_history.iter().position(|(_, t)| t == &target) {
            next_history.truncate(pos);
        }

        self.reset_filter_input_for(host, window, cx);
        let seq = self.alloc_seq();
        let origin = DatasetOrigin {
            request_seq: seq,
            plugin_id: prev.plugin_id.clone(),
            plugin_name: prev.plugin_name.clone(),
            account_id: prev.account_id.clone(),
            account_label: prev.account_label.clone(),
        };
        let loading_title = crumb_label.unwrap_or_else(|| prev.plugin_name.clone());
        let mut loading = DatasetState::new_loading(origin.clone(), loading_title.clone());
        loading.account_lists = prev.account_lists.clone();
        loading.active_list_id = prev.active_list_id.clone();
        loading.custom_folder = prev.custom_folder.clone();
        loading.from_pasted_url = prev.from_pasted_url.clone();
        loading.is_non_account_paste = prev.is_non_account_paste;
        if let Some(slot) = self.dataset_for_mut(host) {
            *slot = loading;
        }

        let handle = self.tasks.read(cx).service().generic_list(
            &prev.plugin_id,
            prev.account_id,
            target.clone(),
            None,
        );
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                if this
                    .dataset_for(host)
                    .is_none_or(|ds| ds.request_seq != seq)
                {
                    return;
                }
                match res {
                    Ok(Ok(page)) => {
                        let mut next_ds =
                            DatasetState::from_generic_page(origin, target, next_history, page);
                        next_ds.account_lists = prev.account_lists;
                        next_ds.active_list_id = prev.active_list_id;
                        next_ds.custom_folder = prev.custom_folder;
                        next_ds.from_pasted_url = prev.from_pasted_url;
                        next_ds.is_non_account_paste = prev.is_non_account_paste;
                        if let Some(slot) = this.dataset_for_mut(host) {
                            *slot = next_ds;
                        }
                    }
                    Ok(Err(error)) => {
                        if let Some(slot) = this.dataset_for_mut(host) {
                            slot.body = DatasetBody::Error {
                                title: loading_title,
                                message: i18n::error(&error),
                                account_required: is_auth_error(&error),
                            };
                        }
                    }
                    Err(join_err) => {
                        if let Some(slot) = this.dataset_for_mut(host) {
                            slot.body = DatasetBody::Error {
                                title: loading_title,
                                message: join_err.to_string(),
                                account_required: false,
                            };
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn apply_generic_filter_change(
        &mut self,
        host: DatasetHost,
        filter_id: &str,
        value: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(base_target) = self.dataset_for(host).and_then(|ds| {
            if let DatasetBody::Generic { target, .. } = &ds.body {
                Some(encode_filter_into_target(target, filter_id, &value))
            } else {
                None
            }
        }) else {
            return;
        };
        self.navigate_generic_target(host, base_target, None, window, cx);
    }

    pub(super) fn load_more_generic(
        &mut self,
        host: DatasetHost,
        cursor: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((seq, pid, aid, target)) = self.dataset_for_mut(host).and_then(|ds| {
            if let DatasetBody::Generic {
                target,
                loading_more,
                ..
            } = &mut ds.body
            {
                if *loading_more {
                    return None;
                }
                *loading_more = true;
                Some((
                    ds.request_seq,
                    ds.plugin_id.clone(),
                    ds.account_id.clone(),
                    target.clone(),
                ))
            } else {
                None
            }
        }) else {
            return;
        };

        let handle = self
            .tasks
            .read(cx)
            .service()
            .generic_list(&pid, aid, target, Some(cursor));
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                let Some(ds) = this.dataset_for_mut(host) else {
                    return;
                };
                if ds.request_seq != seq {
                    return;
                }
                if let DatasetBody::Generic {
                    page,
                    next_cursor,
                    loading_more,
                    ..
                } = &mut ds.body
                {
                    *loading_more = false;
                    match res {
                        Ok(Ok(more_page)) => {
                            merge_generic_page_sections(page, more_page.sections);
                            *next_cursor = more_page.next_cursor;
                        }
                        Ok(Err(err)) => {
                            cx.emit(PlacesEvent::Tell(i18n::error(&err)));
                        }
                        Err(err) => {
                            cx.emit(PlacesEvent::Tell(err.to_string()));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn navigate_breadcrumb(
        &mut self,
        host: DatasetHost,
        target: BreadcrumbTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            BreadcrumbTarget::AccountRoots => {
                let Some(prev) = self.dataset_for(host).cloned() else {
                    return;
                };
                let acc = self
                    .sidebar
                    .accounts
                    .iter()
                    .find(|a| a.plugin_id == prev.plugin_id && a.account_id == prev.account_id)
                    .cloned();
                if let Some(acc) = acc {
                    self.open_account_row(&acc, window, cx);
                }
            }
            BreadcrumbTarget::StoragePath {
                root,
                root_name,
                root_kind,
                path,
            } => {
                self.navigate_storage_dir(
                    host,
                    StorageDirNav {
                        root,
                        root_name,
                        root_kind,
                        path,
                    },
                    window,
                    cx,
                );
            }
            BreadcrumbTarget::GenericTarget {
                target,
                history_len,
            } => {
                if let Some(ds) = self.dataset_for_mut(host)
                    && let DatasetBody::Generic { history, .. } = &mut ds.body
                {
                    history.truncate(history_len);
                }
                self.navigate_generic_target(host, target, None, window, cx);
            }
        }
    }

    pub(super) fn reload_dataset(
        &mut self,
        host: DatasetHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ds) = self.dataset_for(host).cloned() else {
            return;
        };
        match &ds.body {
            DatasetBody::StorageFolder {
                root,
                root_name,
                root_kind,
                path,
                ..
            } => {
                self.navigate_storage_dir(
                    host,
                    StorageDirNav {
                        root: root.clone(),
                        root_name: root_name.clone(),
                        root_kind: *root_kind,
                        path: path.clone(),
                    },
                    window,
                    cx,
                );
            }
            DatasetBody::Generic { target, .. } => {
                self.navigate_generic_target(host, target.clone(), None, window, cx);
            }
            DatasetBody::StorageRoots { .. } | DatasetBody::Error { .. } => {
                if host == DatasetHost::PlacesStage {
                    match &self.selection {
                        Some(PlacesSelection::Pinned(id)) => {
                            if let Some(pin) =
                                self.sidebar.pinned.iter().find(|p| p.id == *id).cloned()
                            {
                                self.open_pinned_place(&pin, window, cx);
                            }
                        }
                        Some(PlacesSelection::Account(pid, aid)) => {
                            if let Some(acc) = self
                                .sidebar
                                .accounts
                                .iter()
                                .find(|a| &a.plugin_id == pid && &a.account_id == aid)
                                .cloned()
                            {
                                self.open_account_row(&acc, window, cx);
                            }
                        }
                        Some(PlacesSelection::Recent(id)) => {
                            if let Some(rec) =
                                self.sidebar.recent.iter().find(|r| r.id == *id).cloned()
                            {
                                self.open_recent_place(&rec, window, cx);
                            }
                        }
                        None => {}
                    }
                } else if let Some(url) = ds.from_pasted_url {
                    self.trigger_cmdk_inspect(url, Some(ds.plugin_id), window, cx);
                }
            }
            DatasetBody::Loading { .. } | DatasetBody::DownloadBatch { .. } => {}
        }
    }

    // ---------------- 常用固定 / 取消固定 / 最近升级 ----------------

    pub(super) fn matching_pin_id(&self, ds: &DatasetState) -> Option<i64> {
        let desc = ds.pin_descriptor()?;
        self.sidebar
            .pinned
            .iter()
            .find(|p| {
                p.plugin_id == ds.plugin_id
                    && p.account_id == ds.account_id
                    && p.target_kind == desc.target_kind
                    && p.root == desc.root
                    && p.path_or_target == desc.path_or_target
            })
            .map(|p| p.id)
    }

    pub(super) fn pin_current_stage(&mut self, cx: &mut Context<Self>) {
        let Some(ds) = &self.stage_dataset else {
            return;
        };
        let Some(desc) = ds.pin_descriptor() else {
            return;
        };
        match self.tasks.read(cx).service().pin_place(NewPinnedPlace {
            plugin_id: ds.plugin_id.clone(),
            account_id: ds.account_id.clone(),
            target_kind: desc.target_kind,
            root: desc.root,
            path_or_target: desc.path_or_target,
            title: desc.title,
            subtitle: desc.subtitle,
            icon_kind: desc.icon_kind,
        }) {
            Ok(pinned) => {
                if let Ok(sidebar) = self.tasks.read(cx).service().places_sidebar() {
                    self.sidebar = sidebar;
                }
                self.selection = Some(PlacesSelection::Pinned(pinned.id));
                cx.notify();
            }
            Err(error) => cx.emit(PlacesEvent::Tell(i18n::error(&error))),
        }
    }

    pub(super) fn pin_storage_root(
        &mut self,
        plugin_id: &str,
        plugin_name: &str,
        account_id: Option<&str>,
        account_label: Option<&str>,
        root: &StorageRoot,
        cx: &mut Context<Self>,
    ) {
        let icon_kind = match root.kind {
            StorageRootKind::Folder => PlaceIconKind::Folder,
            StorageRootKind::Chat => PlaceIconKind::Chat,
            StorageRootKind::Group => PlaceIconKind::Group,
            StorageRootKind::Topic => PlaceIconKind::Topic,
        };
        let subtitle = Some(
            account_label
                .map(str::to_owned)
                .unwrap_or_else(|| plugin_name.to_owned()),
        );
        match self.tasks.read(cx).service().pin_place(NewPinnedPlace {
            plugin_id: plugin_id.to_owned(),
            account_id: account_id.map(str::to_owned),
            target_kind: PlaceTargetKind::Storage,
            root: Some(root.id.clone()),
            path_or_target: String::new(),
            title: root.name.clone(),
            subtitle,
            icon_kind,
        }) {
            Ok(_) => {
                if let Ok(sidebar) = self.tasks.read(cx).service().places_sidebar() {
                    self.sidebar = sidebar;
                }
                cx.notify();
            }
            Err(error) => cx.emit(PlacesEvent::Tell(i18n::error(&error))),
        }
    }

    pub(super) fn unpin_by_id(&mut self, pin_id: i64, cx: &mut Context<Self>) {
        if let Err(error) = self.tasks.read(cx).service().unpin_place(pin_id) {
            cx.emit(PlacesEvent::Tell(i18n::error(&error)));
            return;
        }
        if self.selection == Some(PlacesSelection::Pinned(pin_id)) {
            self.selection = None;
        }
        if let Ok(sidebar) = self.tasks.read(cx).service().places_sidebar() {
            self.sidebar = sidebar;
        }
        if self.sidebar.pinned.is_empty() {
            self.editing_pins = false;
        }
        cx.notify();
    }

    pub(super) fn promote_recent_to_pinned(&mut self, recent_id: i64, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().pin_recent_place(recent_id) {
            Ok(pinned) => {
                if self.selection == Some(PlacesSelection::Recent(recent_id)) {
                    self.selection = Some(PlacesSelection::Pinned(pinned.id));
                }
                if let Ok(sidebar) = self.tasks.read(cx).service().places_sidebar() {
                    self.sidebar = sidebar;
                }
                cx.notify();
            }
            Err(error) => cx.emit(PlacesEvent::Tell(i18n::error(&error))),
        }
    }

    // ---------------- 三档下载：勾选、单文件直下、批量入队、两阶段整体下载 ----------------

    pub(super) fn toggle_storage_check(
        &mut self,
        host: DatasetHost,
        path: &str,
        shift: bool,
        ordered: &[String],
        cx: &mut Context<Self>,
    ) {
        if let Some(ds) = self.dataset_for_mut(host)
            && let DatasetBody::StorageFolder {
                checked_paths,
                last_checked,
                ..
            } = &mut ds.body
        {
            toggle_set_with_shift(checked_paths, last_checked, path, shift, ordered);
            cx.notify();
        }
    }

    pub(super) fn toggle_generic_check(
        &mut self,
        host: DatasetHost,
        item_id: &str,
        shift: bool,
        ordered: &[String],
        cx: &mut Context<Self>,
    ) {
        if let Some(ds) = self.dataset_for_mut(host)
            && let DatasetBody::Generic {
                checked_ids,
                last_checked,
                ..
            } = &mut ds.body
        {
            toggle_set_with_shift(checked_ids, last_checked, item_id, shift, ordered);
            cx.notify();
        }
    }

    pub(super) fn toggle_batch_index_check(
        &mut self,
        host: DatasetHost,
        idx: usize,
        shift: bool,
        total: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(ds) = self.dataset_for_mut(host)
            && let DatasetBody::DownloadBatch {
                checked_indices,
                last_checked,
                ..
            } = &mut ds.body
        {
            let target_on = !checked_indices.contains(&idx);
            if shift && let Some(anchor) = *last_checked {
                let lo = anchor.min(idx);
                let hi = anchor.max(idx).min(total.saturating_sub(1));
                for i in lo..=hi {
                    if target_on {
                        checked_indices.insert(i);
                    } else {
                        checked_indices.remove(&i);
                    }
                }
            } else if target_on {
                checked_indices.insert(idx);
            } else {
                checked_indices.remove(&idx);
            }
            *last_checked = Some(idx);
            cx.notify();
        }
    }

    pub(super) fn pick_dataset_folder(
        &mut self,
        host: DatasetHost,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择保存目录", "選擇儲存目錄", "Choose destination").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            let _gone = this.update(cx, move |this, cx| {
                if let Ok(Ok(Some(mut paths))) = result
                    && let Some(dir) = paths.pop()
                    && let Some(ds) = this.dataset_for_mut(host)
                {
                    ds.custom_folder = Some(dir);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 供主窗口粘贴分流：当 `inspect_paste` 识别为单文件无歧义 `DirectDownload` 时，直接入队并弹出可撤销提示条。
    pub fn enqueue_direct_resolution(
        &mut self,
        plugin_id: String,
        account_id: Option<String>,
        item: ContractDownloadItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let display_name = item.title.clone().unwrap_or_else(|| item.url.clone());
        self.enqueue_direct_single(
            DirectSingleReq {
                plugin_id: Some(plugin_id),
                account_id,
                item: PlaceDownloadItem::Direct {
                    title: item.title,
                    url: item.url,
                    headers: item.headers,
                    expected_checksum: item.expected_checksum,
                },
                display_name,
                size: item.size,
                close_cmdk: false,
            },
            window,
            cx,
        );
    }

    pub(super) fn enqueue_direct_single(
        &mut self,
        req: DirectSingleReq,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let custom_folder = if req.close_cmdk {
            self.cmdk_dataset
                .as_ref()
                .and_then(|ds| ds.custom_folder.clone())
        } else {
            self.stage_dataset
                .as_ref()
                .and_then(|ds| ds.custom_folder.clone())
        };
        let dest_label = self.effective_dest_display(custom_folder.as_deref(), cx);
        let detail = match req.size {
            Some(sz) if sz > 0 => format!("{} · {dest_label}", format::bytes(sz)),
            _ => dest_label,
        };
        if req.close_cmdk {
            self.close_cmdk(window, cx);
        }

        let auto_categorize = custom_folder.is_none() && self.tasks.read(cx).settings().categorize;
        let handle = self.tasks.read(cx).service().enqueue_place_items(
            req.plugin_id,
            req.account_id,
            vec![req.item],
            custom_folder,
            auto_categorize,
        );
        let title = req.display_name;
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| match res {
                Ok(Ok(ids)) if !ids.is_empty() => {
                    this.show_undo_toast(ids, title, detail, cx);
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    cx.emit(PlacesEvent::Tell(i18n::error(&error)));
                }
                Err(join_err) => {
                    cx.emit(PlacesEvent::Tell(join_err.to_string()));
                }
            });
        })
        .detach();
    }

    pub(super) fn enqueue_selected_from_dataset(
        &mut self,
        host: DatasetHost,
        close_cmdk: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pid, aid, folder, items, count, total_bytes)) =
            self.dataset_for_mut(host).and_then(|ds| {
                let (items, count, total_bytes) = ds.selected_downloads();
                if items.is_empty() {
                    return None;
                }
                match &mut ds.body {
                    DatasetBody::StorageFolder { checked_paths, .. } => checked_paths.clear(),
                    DatasetBody::Generic { checked_ids, .. } => checked_ids.clear(),
                    DatasetBody::DownloadBatch {
                        checked_indices, ..
                    } => checked_indices.clear(),
                    _ => {}
                }
                Some((
                    Some(ds.plugin_id.clone()),
                    ds.account_id.clone(),
                    ds.custom_folder.clone(),
                    items,
                    count,
                    total_bytes,
                ))
            })
        else {
            return;
        };

        let dest_label = self.effective_dest_display(folder.as_deref(), cx);
        if close_cmdk {
            self.close_cmdk(window, cx);
        }
        cx.notify();

        let title = tr_format!(
            "已将 {count} 项加入下载队列",
            "已將 {count} 項加入下載佇列",
            "Added {count} items to queue"
        );
        let detail = if total_bytes > 0 {
            format!("{} · {dest_label}", format::bytes(total_bytes))
        } else {
            dest_label
        };

        let auto_categorize = folder.is_none() && self.tasks.read(cx).settings().categorize;
        let handle = self.tasks.read(cx).service().enqueue_place_items(
            pid,
            aid,
            items,
            folder,
            auto_categorize,
        );
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| match res {
                Ok(Ok(ids)) if !ids.is_empty() => {
                    this.show_undo_toast(ids, title, detail, cx);
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => cx.emit(PlacesEvent::Tell(i18n::error(&error))),
                Err(join_err) => cx.emit(PlacesEvent::Tell(join_err.to_string())),
            });
        })
        .detach();
    }

    pub(super) fn start_bulk_prepare(
        &mut self,
        source: BulkDownloadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_bulk_modal(cx);
        self.bulk_req_seq = self.bulk_req_seq.wrapping_add(1);
        let req_seq = self.bulk_req_seq;
        self.bulk_modal = Some(BulkModalState::Preparing { req_seq });
        self.bulk_modal_focus.focus(window, cx);
        let default_custom = if self.cmdk.open {
            self.cmdk_dataset
                .as_ref()
                .and_then(|ds| ds.custom_folder.clone())
        } else {
            self.stage_dataset
                .as_ref()
                .and_then(|ds| ds.custom_folder.clone())
        };

        let handle = self.tasks.read(cx).service().prepare_bulk_download(source);
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                let still_waiting = matches!(
                    this.bulk_modal,
                    Some(BulkModalState::Preparing { req_seq: cur }) if cur == req_seq
                );
                if !still_waiting {
                    if let Ok(Ok(summary)) = res {
                        let _ = this
                            .tasks
                            .read(cx)
                            .service()
                            .cancel_bulk_download(&summary.plan_id);
                    }
                    return;
                }
                match res {
                    Ok(Ok(summary)) => {
                        this.active_bulk_plan_id = Some(summary.plan_id.clone());
                        this.bulk_modal = Some(BulkModalState::Ready {
                            summary,
                            folder: default_custom,
                        });
                    }
                    Ok(Err(error)) => {
                        this.bulk_modal = Some(BulkModalState::Failed {
                            message: i18n::error(&error),
                        });
                    }
                    Err(join_err) => {
                        this.bulk_modal = Some(BulkModalState::Failed {
                            message: join_err.to_string(),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn pick_bulk_modal_folder(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择保存目录", "選擇儲存目錄", "Choose destination").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            let _gone = this.update(cx, move |this, cx| {
                if let Ok(Ok(Some(mut paths))) = result
                    && let Some(dir) = paths.pop()
                    && let Some(BulkModalState::Ready { folder, .. }) = &mut this.bulk_modal
                {
                    *folder = Some(dir);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn confirm_bulk_modal(
        &mut self,
        plan_id: String,
        source_title: String,
        file_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen_folder = match &self.bulk_modal {
            Some(BulkModalState::Ready { folder, .. }) => folder.clone(),
            _ => None,
        };
        self.bulk_req_seq = self.bulk_req_seq.wrapping_add(1);
        let req_seq = self.bulk_req_seq;
        self.active_bulk_plan_id = Some(plan_id.clone());
        self.bulk_modal = Some(BulkModalState::Confirming {
            req_seq,
            source_title: source_title.clone(),
            file_count,
        });
        let handle = self
            .tasks
            .read(cx)
            .service()
            .confirm_bulk_download(&plan_id, chosen_folder);
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update_in(cx, move |this, window, cx| {
                let is_current_session = matches!(
                    this.bulk_modal,
                    Some(BulkModalState::Confirming { req_seq: cur, .. }) if cur == req_seq
                );
                if is_current_session {
                    this.active_bulk_plan_id = None;
                }
                match res {
                    Ok(Ok(outcome)) => {
                        if is_current_session {
                            this.bulk_modal = None;
                            if this.cmdk.open {
                                this.close_cmdk(window, cx);
                            }
                        }
                        if outcome.enqueued_count > 0 {
                            let n = outcome.enqueued_count;
                            let title = if outcome.cancelled {
                                tr_format!(
                                    "已入队前 {n} 个文件（后续批次已停止）",
                                    "已入隊前 {n} 個檔案（後續批次已停止）",
                                    "Enqueued first {n} files (stopped remaining)"
                                )
                            } else {
                                tr_format!(
                                    "已加入队列 · {source_title}（{n} 项）",
                                    "已加入佇列 · {source_title}（{n} 項）",
                                    "Added {source_title} · {n} files"
                                )
                            };
                            this.show_undo_toast(outcome.task_ids, title, String::new(), cx);
                        }
                    }
                    Ok(Err(error)) if is_current_session => {
                        this.bulk_modal = Some(BulkModalState::Failed {
                            message: i18n::error(&error),
                        });
                    }
                    Err(join_err) if is_current_session => {
                        this.bulk_modal = Some(BulkModalState::Failed {
                            message: join_err.to_string(),
                        });
                    }
                    Ok(Err(_)) | Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn cancel_bulk_modal(&mut self, cx: &mut Context<Self>) {
        self.bulk_req_seq = self.bulk_req_seq.wrapping_add(1);
        if let Some(plan_id) = self.active_bulk_plan_id.take() {
            let _ = self.tasks.read(cx).service().cancel_bulk_download(&plan_id);
        }
        self.bulk_modal = None;
        cx.notify();
    }

    pub(super) fn dismiss_bulk_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_bulk_modal(cx);
        if self.cmdk.open {
            self.cmdk
                .input
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    // ---------------- 可撤销入队提示条与受控图片拉取泵 ----------------

    fn show_undo_toast(
        &mut self,
        task_ids: Vec<TaskId>,
        title: String,
        detail: String,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        let seq = self.toast_seq;
        self.undo_toast = Some(UndoToast {
            seq,
            task_ids,
            title,
            detail,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(7)).await;
            let _gone = this.update(cx, move |this, cx| {
                if this.undo_toast.as_ref().is_some_and(|t| t.seq == seq) {
                    this.undo_toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 渲染窗口底部的非阻断可撤销入队提示条（对齐设计稿 `.toast`）。
    pub fn render_undo_toast(&self, cx: &Context<Self>) -> Option<Div> {
        let toast = self.undo_toast.as_ref()?;
        let ids = toast.task_ids.clone();
        let seq = toast.seq;

        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(24.))
                .flex()
                .justify_center()
                .px(px(16.))
                .child(
                    div()
                        .id("places-undo-toast")
                        .occlude()
                        .max_w(px(580.))
                        .pl(px(16.))
                        .pr(px(12.))
                        .py(px(9.))
                        .rounded(px(CONTROL_RADIUS + 2.))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::alpha(gpui_kit::black(), 0.78))
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .text_size(px(12.8))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(widgets::dot(theme::accent(), 6.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(toast.title.clone()),
                        )
                        .when(!toast.detail.is_empty(), |bar| {
                            bar.child(
                                div()
                                    .max_w(px(190.))
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(toast.detail.clone()),
                            )
                        })
                        .child(
                            Button::new(
                                "places-undo-toast-btn",
                                tr!("撤销", "復原", "Undo"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let tasks = this.tasks.read(cx);
                                    for id in &ids {
                                        tasks.discard(*id);
                                    }
                                    if this.undo_toast.as_ref().is_some_and(|t| t.seq == seq) {
                                        this.undo_toast = None;
                                    }
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        )
    }

    /// 排空已淘汰的缩略图 GPU 纹理，并在本帧结束后按并发预算拉取新入队的受控契约图片。
    pub fn pump_images_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.images.flush_evicted(window);
        let batch = self.images.take_pending_batch();
        if batch.is_empty() {
            return;
        }
        let service = self.tasks.read(cx).service().clone();
        for url in batch {
            let url_clone = url.clone();
            let handle = service.fetch_contract_image(&url_clone);
            cx.spawn_in(window, async move |this, cx| {
                let fetched = handle.await;
                let decoded = match fetched {
                    Ok(Ok(proxied)) => {
                        cx.background_executor()
                            .spawn(async move { decode_proxied_image(&proxied.bytes) })
                            .await
                    }
                    _ => None,
                };
                let _gone = this.update_in(cx, move |this, window, cx| {
                    this.images.finish(url, decoded);
                    this.images.flush_evicted(window);
                    if !this.image_pump_scheduled {
                        this.image_pump_scheduled = true;
                        cx.on_next_frame(window, |this, window, cx| {
                            this.image_pump_scheduled = false;
                            this.pump_images_if_needed(window, cx);
                        });
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

struct SearchableSource {
    plugin_id: String,
    plugin_name: String,
    account_id: Option<String>,
    filters: BTreeMap<String, serde_json::Value>,
}

struct StoredTargetReq {
    plugin_id: String,
    account_id: Option<String>,
    target_kind: PlaceTargetKind,
    root: Option<String>,
    root_kind: StorageRootKind,
    path_or_target: String,
    title: String,
    subtitle: Option<String>,
}

fn collect_plugin_names(service: &solen_app::Service) -> BTreeMap<String, String> {
    service
        .plugins()
        .into_iter()
        .map(|p| {
            let title = i18n::plugin(&p.name, &p.name_i18n).to_owned();
            (p.id, title)
        })
        .collect()
}

fn is_auth_error(error: &solen_app::Error) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("auth")
        || text.contains("login")
        || text.contains("account")
        || text.contains("401")
        || text.contains("403")
        || text.contains("账号")
        || text.contains("登录")
}

fn toggle_set_with_shift(
    checked: &mut BTreeSet<String>,
    last_checked: &mut Option<String>,
    key: &str,
    shift: bool,
    ordered: &[String],
) {
    let target_on = !checked.contains(key);
    if shift
        && let Some(anchor) = last_checked.as_deref()
        && let (Some(a), Some(b)) = (
            ordered.iter().position(|x| x == anchor),
            ordered.iter().position(|x| x == key),
        )
    {
        let (lo, hi) = (a.min(b), a.max(b));
        for item in &ordered[lo..=hi] {
            if target_on {
                checked.insert(item.clone());
            } else {
                checked.remove(item);
            }
        }
    } else if target_on {
        checked.insert(key.to_owned());
    } else {
        checked.remove(key);
    }
    *last_checked = Some(key.to_owned());
}

fn append_unique_storage_entries(existing: &mut Vec<StorageEntry>, incoming: Vec<StorageEntry>) {
    let seen: BTreeSet<String> = existing.iter().map(|e| e.path.clone()).collect();
    for entry in incoming {
        if !seen.contains(&entry.path) {
            existing.push(entry);
        }
    }
}

fn merge_generic_page_sections(
    page: &mut GenericPage,
    incoming: Vec<solen_app::plugin::GenericSection>,
) {
    for inc in incoming {
        if let Some(target_sec) = page
            .sections
            .iter_mut()
            .find(|s| s.title == inc.title && s.view == inc.view)
        {
            let seen: BTreeSet<String> = target_sec.items.iter().map(|i| i.id.clone()).collect();
            for item in inc.items {
                if !seen.contains(&item.id) {
                    target_sec.items.push(item);
                }
            }
        } else {
            page.sections.push(inc);
        }
    }
}

/// 将 `generic` 筛选控件的新值编码进 `target` 查询串（如 `repo:owner/name?type=wheel`），以便插件按标准 `target` 契约重新拉取。
fn encode_filter_into_target(
    base_target: &str,
    filter_id: &str,
    value: &serde_json::Value,
) -> String {
    let (path_part, query_part) = base_target
        .split_once('?')
        .map_or((base_target, ""), |(p, q)| (p, q));
    let mut pairs: Vec<(String, String)> = query_part
        .split('&')
        .filter(|seg| !seg.is_empty())
        .filter_map(|seg| seg.split_once('='))
        .filter(|(k, _)| *k != filter_id)
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();

    let encoded_val = match value {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_owned()),
        serde_json::Value::Array(arr) => {
            let joined: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
            (!joined.is_empty()).then(|| joined.join(","))
        }
        _ => None,
    };
    if let Some(v) = encoded_val {
        pairs.push((filter_id.to_owned(), v));
    }
    if pairs.is_empty() {
        path_part.to_owned()
    } else {
        let qs = pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        format!("{path_part}?{qs}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_http_url_detection_rejects_multiline_and_search_words() {
        assert_eq!(
            parse_single_http_url("  https://github.com/solen-app/solen  "),
            Some("https://github.com/solen-app/solen")
        );
        assert_eq!(
            parse_single_http_url("http://127.0.0.1:8080/dav/movies"),
            Some("http://127.0.0.1:8080/dav/movies")
        );
        assert_eq!(parse_single_http_url("solen release"), None);
        assert_eq!(
            parse_single_http_url("https://a.example/1.mp4\nhttps://a.example/2.mp4"),
            None
        );
        assert_eq!(
            parse_single_http_url("curl 'https://a.example/1.mp4' -H 'Cookie: a=1'"),
            None
        );
        assert_eq!(parse_single_http_url("magnet:?xt=urn:btih:0123"), None);
    }

    #[test]
    fn encode_filter_updates_query_parameter_without_duplicating_keys() {
        let t1 = encode_filter_into_target(
            "repo:solen-app/solen",
            "channel",
            &serde_json::Value::String("stable".to_owned()),
        );
        assert_eq!(t1, "repo:solen-app/solen?channel=stable");

        let t2 = encode_filter_into_target(
            &t1,
            "channel",
            &serde_json::Value::String("beta".to_owned()),
        );
        assert_eq!(t2, "repo:solen-app/solen?channel=beta");

        let t3 = encode_filter_into_target(&t2, "prerelease", &serde_json::Value::Bool(true));
        assert_eq!(t3, "repo:solen-app/solen?channel=beta&prerelease=true");
    }
}
