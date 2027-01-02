//! 「浏览」原生功能区（插件平铺总览 + 单插件专属页原地闭环）、`⌘K` 粘贴与搜索统一浮层及按数据类型复用的契约视图控制器。

pub mod attr;
pub mod cmdk;
pub mod dataset;
pub mod image_cache;
pub mod login;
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

use self::cmdk::{
    CmdKPasteState, CmdKScope, CmdKSearchHit, CmdKState, FailedSearchSource, parse_single_http_url,
};
use self::dataset::{
    BreadcrumbTarget, DatasetBody, DatasetHost, DatasetOrigin, DatasetState, FocusedRowAction,
    StorageFolderInit, StorageViewMode,
};
use self::image_cache::{ContractImageCache, decode_proxied_image};
use self::login::InlineLoginState;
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
    /// 在下载功能区定位并选中刚由 `⌘K` 创建入队的任务。
    RevealTask(TaskId),
    /// 从 `⌘K` 打开一部影视作品详情页。
    OpenVideoWork(Box<solen_app::MergedVideoWork>),
    /// 从 `⌘K` 为磁力条目开启边下边播。
    StartStreamTask { task_id: TaskId, title: String },
    /// 向主窗口通知条发送反馈消息。
    Tell(String),
}

/// 跨源与页内远端搜索统一防抖时长（毫秒）：避免半截击键高频消耗上游匿名 API 配额。
const SEARCH_DEBOUNCE_MS: u64 = 350;

/// 「浏览」功能区内的页面路由。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BrowseRoute {
    /// 外层平铺总览页：顶部范围下拉 + 搜索/网址框、常用收藏胶囊、已启用可浏览插件平铺网格。
    #[default]
    Overview,
    /// 点击某个插件后进入的单插件专属页面（搜索、目录/列表浏览、账号切换与原地登录全部页内闭环）。
    Plugin { plugin_id: String },
}

/// 平铺总览页插件卡片分类筛选。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BrowsePluginCategory {
    #[default]
    All,
    Storage,
    Generic,
}

impl BrowsePluginCategory {
    pub const ALL: [Self; 3] = [Self::All, Self::Storage, Self::Generic];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => tr!("全部", "全部", "All"),
            Self::Storage => tr!("存储与网盘", "儲存與網碟", "Storage"),
            Self::Generic => tr!("列表与搜索", "清單與搜尋", "Lists & search"),
        }
    }

    pub fn matches(self, provides: &solen_app::plugin::ProvidesSpec) -> bool {
        match self {
            Self::All => provides.contributes_places(),
            Self::Storage => provides.storage.is_some(),
            Self::Generic => provides
                .generic
                .as_ref()
                .is_some_and(|g| !g.lists.is_empty() || g.search.is_some()),
        }
    }
}

/// 平铺总览页顶部的搜索、范围下拉与卡片快筛状态。
pub struct OverviewSearchState {
    /// `None` 表示搜全部可搜索插件；`Some(id)` 表示锁定只搜指定插件。
    pub scope_plugin: Option<String>,
    /// 搜索结果返回后的本地来源过滤（`None` 全部，`Some("__local__")` 常用与最近，`Some(plugin_id)` 仅看该插件结果，零额外请求）。
    pub result_source_filter: Option<String>,
    pub scope_menu_open: bool,
    pub input: Entity<InputState>,
    pub query: String,
    pub category: BrowsePluginCategory,
    pub plugin_filter_input: Entity<InputState>,
    pub plugin_filter_query: String,
    pub remote_hits: Vec<CmdKSearchHit>,
    pub total_sources: usize,
    pub done_sources: usize,
    pub failed_sources: Vec<FailedSearchSource>,
    pub focused_hit: usize,
    pub search_seq: u64,
    pub inspect_seq: u64,
    pub inspecting_url: Option<String>,
    pub inspect_error: Option<String>,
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

/// 多根目录 `storage` 插件的自适应中栏状态（顶部文件夹页签 + 频道/挂载点列表）。
#[derive(Debug, Clone)]
pub struct StorageRailState {
    pub plugin_id: String,
    pub plugin_name: String,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    /// `storage.roots` 返回的全部根节点
    pub roots: Vec<StorageRoot>,
    /// 当前激活的 `Folder` 根节点 id（`None` 表示直接列出顶层非 Folder 根节点）
    pub active_folder_id: Option<String>,
    /// 当选中某个 `Folder` 页签时，通过 `storage.list(folder_id, "")` 加载的该文件夹下条目
    pub folder_entries: Option<Vec<StorageEntry>>,
    pub folder_loading: bool,
    pub folder_req_seq: u64,
    /// 当前在右侧舞台区打开的中栏行键（`root:<id>` 或 `entry:<folder_id>:<path>`）
    pub active_item_key: Option<String>,
}

/// 单文件直下入队后的底部非阻断可撤销提示条。
#[derive(Debug, Clone)]
pub struct UndoToast {
    pub seq: u64,
    pub task_ids: Vec<TaskId>,
    pub title: String,
    pub detail: String,
}

/// 「浏览」功能区与 `⌘K` 浮层的状态实体。
pub struct PlacesState {
    tasks: Entity<Tasks>,
    home: Option<PathBuf>,
    capabilities: WorkspaceCapabilities,
    plugin_names: BTreeMap<String, String>,
    pub(super) browse_visible: bool,
    pub(super) route: BrowseRoute,
    pub(super) overview: OverviewSearchState,
    suppress_overview_input_change: bool,
    pub(super) plugin_switcher_open: bool,
    pub(super) account_menu_open: bool,
    pub(super) active_accounts: BTreeMap<String, String>,
    pub(super) plugin_search_input: Entity<InputState>,
    pub(super) plugin_search_query: String,
    suppress_plugin_search_change: bool,
    plugin_search_seq: u64,
    plugin_url_loading: Option<(u64, Option<DatasetState>)>,
    pub(super) last_plugin_search: BTreeMap<String, (String, BTreeMap<String, serde_json::Value>)>,
    pub(super) inline_login: Option<InlineLoginState>,
    pub(super) inline_login_seq: u64,
    pub(super) inline_login_error: Option<String>,
    pub(super) local_browsers: Vec<solen_app::LocalBrowserProfile>,
    pub(super) browser_cookie_loading: Option<String>,
    browser_cookie_req_seq: u64,
    browser_cookie_abort: Option<tokio::task::AbortHandle>,
    pub(super) storage_rail: Option<StorageRailState>,
    pub(super) storage_rail_filter_input: Entity<InputState>,
    pub(super) storage_rail_filter_query: String,
    pub(super) launcher_open: bool,
    pub(super) launcher_filter_input: Entity<InputState>,
    pub(super) launcher_filter_query: String,
    pub(super) pinned_rail_plugins: Vec<String>,
    pub(super) last_active_plugin: Option<String>,
    pub(super) storage_view_pref: Option<StorageViewMode>,
    pub(super) sidebar: PlacesSidebar,
    pub(super) selection: Option<PlacesSelection>,
    pub(super) editing_pins: bool,
    pub(super) single_viewing_stage: bool,
    pub(super) stage_dataset: Option<DatasetState>,
    pub(super) cmdk_dataset: Option<DatasetState>,
    pub(super) cmdk_vod: Option<cmdk::CmdKVodState>,
    pub(super) cmdk_recent_folders: Vec<PathBuf>,
    pub(super) stage_filter_input: Entity<InputState>,
    pub(super) anchors: widgets::AnchorStore,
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
                    "粘贴链接，或跨插件搜索内容…",
                    "貼上連結，或跨外掛搜尋內容…",
                    "Paste a URL, or search across plugins…"
                )
            })
        });
        let overview_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "搜索内容，或粘贴仓库、模型与网盘链接…",
                    "搜尋內容，或貼上儲存庫、模型與網碟連結…",
                    "Search content, or paste a repository, model, or folder URL…"
                )
            })
        });
        let plugin_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!("筛选插件名称…", "篩選外掛名稱…", "Filter plugins…")
            })
        });
        let plugin_search_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "在此插件中搜索，或粘贴链接…",
                    "在此外掛中搜尋，或貼上連結…",
                    "Search in this plugin, or paste a URL…"
                )
            })
        });
        let storage_rail_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "筛选频道或目录…",
                    "篩選頻道或目錄…",
                    "Filter channels or folders…"
                )
            })
        });
        let launcher_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "搜索全部已安装来源…",
                    "搜尋全部已安裝來源…",
                    "Search all installed sources…"
                )
            })
        });

        let sub_tasks = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, window, cx| match event {
                TasksEvent::PluginsChanged | TasksEvent::VideoStateChanged => {
                    this.refresh_capabilities_and_sidebar(window, cx);
                    this.refresh_cmdk_history_and_favorites(cx);
                }
                TasksEvent::PluginBrowserCookiesApplied { plugin_id } => {
                    this.refresh_capabilities_and_sidebar(window, cx);
                    if matches!(&this.route, BrowseRoute::Plugin { plugin_id: cur } if cur == plugin_id)
                        && this.stage_dataset.is_some()
                    {
                        this.reload_dataset(DatasetHost::PlacesStage, window, cx);
                    }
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
                                "粘贴链接，或跨插件搜索内容…",
                                "貼上連結，或跨外掛搜尋內容…",
                                "Paste a URL, or search across plugins…"
                            ),
                            window,
                            cx,
                        );
                    });
                    this.overview.plugin_filter_input.update(cx, |input, cx| {
                        input.set_placeholder(
                            tr!("筛选插件名称…", "篩選外掛名稱…", "Filter plugins…"),
                            window,
                            cx,
                        );
                    });
                    this.storage_rail_filter_input.update(cx, |input, cx| {
                        input.set_placeholder(
                            tr!(
                                "筛选频道或目录…",
                                "篩選頻道或目錄…",
                                "Filter channels or folders…"
                            ),
                            window,
                            cx,
                        );
                    });
                    this.launcher_filter_input.update(cx, |input, cx| {
                        input.set_placeholder(
                            tr!(
                                "搜索全部已安装来源…",
                                "搜尋全部已安裝來源…",
                                "Search all installed sources…"
                            ),
                            window,
                            cx,
                        );
                    });
                    this.refresh_overview_placeholder(window, cx);
                    this.refresh_plugin_search_placeholder(window, cx);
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

        let sub_overview_input = cx.subscribe_in(
            &overview_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| {
                if this.bulk_modal.is_some() {
                    return;
                }
                match event {
                    InputEvent::Change => {
                        if this.suppress_overview_input_change {
                            return;
                        }
                        let next_q = input.read(cx).value().to_string();
                        this.on_overview_query_changed(next_q, window, cx);
                    }
                    InputEvent::PressEnter { .. } => {
                        this.confirm_overview_primary(window, cx);
                    }
                    InputEvent::Focus => {
                        this.overview.scope_menu_open = false;
                        cx.notify();
                    }
                    InputEvent::Blur => {}
                }
            },
        );

        let sub_plugin_filter = cx.subscribe(
            &plugin_filter_input,
            |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.overview.plugin_filter_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );

        let sub_plugin_search = cx.subscribe_in(
            &plugin_search_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| {
                if this.bulk_modal.is_some() {
                    return;
                }
                match event {
                    InputEvent::Change => {
                        if this.suppress_plugin_search_change {
                            return;
                        }
                        let next_q = input.read(cx).value().to_string();
                        this.on_plugin_search_changed(next_q, false, window, cx);
                    }
                    InputEvent::PressEnter { .. } => {
                        let next_q = input.read(cx).value().to_string();
                        this.on_plugin_search_changed(next_q, true, window, cx);
                    }
                    InputEvent::Focus => {
                        this.plugin_switcher_open = false;
                        this.account_menu_open = false;
                        cx.notify();
                    }
                    InputEvent::Blur => {}
                }
            },
        );

        let sub_storage_rail_filter = cx.subscribe(
            &storage_rail_filter_input,
            |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.storage_rail_filter_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );

        let sub_launcher_filter = cx.subscribe_in(
            &launcher_filter_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.launcher_filter_query = input.read(cx).value().to_string();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let q = this.launcher_filter_query.trim().to_ascii_lowercase();
                    let matched = this
                        .tasks
                        .read(cx)
                        .service()
                        .plugins()
                        .into_iter()
                        .find(|p| {
                            p.enabled
                                && !matches!(p.state, solen_app::PluginState::Broken(_))
                                && p.provides
                                    .as_ref()
                                    .is_some_and(|pr| pr.contributes_places())
                                && (q.is_empty()
                                    || i18n::plugin(&p.name, &p.name_i18n)
                                        .to_ascii_lowercase()
                                        .contains(&q)
                                    || p.id.to_ascii_lowercase().contains(&q))
                        });
                    if let Some(plugin) = matched {
                        this.close_plugin_launcher(window, cx);
                        this.enter_plugin_page(plugin.id, None, false, window, cx);
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );

        let bulk_modal_focus = cx.focus_handle();

        Self {
            tasks,
            home,
            capabilities,
            plugin_names,
            browse_visible: false,
            route: BrowseRoute::Overview,
            overview: OverviewSearchState {
                scope_plugin: None,
                result_source_filter: None,
                scope_menu_open: false,
                input: overview_input,
                query: String::new(),
                category: BrowsePluginCategory::All,
                plugin_filter_input,
                plugin_filter_query: String::new(),
                remote_hits: Vec::new(),
                total_sources: 0,
                done_sources: 0,
                failed_sources: Vec::new(),
                focused_hit: 0,
                search_seq: 0,
                inspect_seq: 0,
                inspecting_url: None,
                inspect_error: None,
            },
            suppress_overview_input_change: false,
            plugin_switcher_open: false,
            account_menu_open: false,
            active_accounts: BTreeMap::new(),
            plugin_search_input,
            plugin_search_query: String::new(),
            suppress_plugin_search_change: false,
            plugin_search_seq: 0,
            plugin_url_loading: None,
            last_plugin_search: BTreeMap::new(),
            inline_login: None,
            inline_login_seq: 0,
            inline_login_error: None,
            local_browsers: Vec::new(),
            browser_cookie_loading: None,
            browser_cookie_req_seq: 0,
            browser_cookie_abort: None,
            storage_rail: None,
            storage_rail_filter_input,
            storage_rail_filter_query: String::new(),
            launcher_open: false,
            launcher_filter_input,
            launcher_filter_query: String::new(),
            pinned_rail_plugins: Vec::new(),
            last_active_plugin: None,
            storage_view_pref: None,
            sidebar,
            selection: None,
            editing_pins: false,
            single_viewing_stage: false,
            stage_dataset: None,
            cmdk_dataset: None,
            cmdk_vod: None,
            cmdk_recent_folders: Vec::new(),
            stage_filter_input,
            anchors: widgets::AnchorStore::new(),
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
                video_raw_hits: Vec::new(),
                torrent_raw_hits: Vec::new(),
                merged_videos: Vec::new(),
                merged_torrents: Vec::new(),
                stream_statuses: Vec::new(),
                stream_running: false,
                stream_cancel: None,
                search_history_enabled: true,
                search_history: Vec::new(),
                isolated_favorites: Vec::new(),
                search_total_sources: 0,
                search_done_sources: 0,
                failed_sources: Vec::new(),
                focused_hit: 0,
                inspect_seq: 0,
                search_seq: 0,
            },
            suppress_cmdk_input_change: false,
            cmdk_prev_focus: None,
            undo_toast: None,
            toast_seq: 0,
            next_seq: 1,
            _subscriptions: vec![
                sub_tasks,
                sub_stage_filter,
                sub_cmdk_filter,
                sub_cmdk_input,
                sub_overview_input,
                sub_plugin_filter,
                sub_plugin_search,
                sub_storage_rail_filter,
                sub_launcher_filter,
            ],
        }
    }

    /// 每帧渲染前轮转双帧在屏图片保护集合，杜绝视口封面被驱逐闪烁。
    pub fn begin_image_frame(&mut self) {
        self.images.begin_render_frame();
    }

    /// 查询受控图片的完整三态（`Ready` / `Loading` / `Failed`）并自动登记到当前帧活跃保护集合。
    pub fn query_or_queue_image(&mut self, url: &str) -> self::image_cache::ImageSlotState {
        self.images.query_or_queue(url)
    }

    /// 供主窗口下载舞台共享查询或入队受控 HTTPS 缩略图。
    pub fn get_or_queue_image(
        &mut self,
        url: &str,
    ) -> Option<std::sync::Arc<gpui_kit::RenderImage>> {
        self.images.get_or_queue(url)
    }

    pub fn is_cmdk_open(&self) -> bool {
        self.cmdk.open
    }

    pub fn has_bulk_modal(&self) -> bool {
        self.bulk_modal.is_some()
    }

    pub fn any_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.cmdk.open
            || self.launcher_open
            || self.inline_login.is_some()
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
            || self
                .overview
                .input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .overview
                .plugin_filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .plugin_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .storage_rail_filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .launcher_filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    /// 由主窗口同步当前是否真正处于无覆层的「浏览」功能区；离开时立即擦除原地登录密码框并作废在途异步任务。
    pub fn set_browse_visible(
        &mut self,
        visible: bool,
        keep_backend_for_plugin: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.browse_visible = visible;
        if !visible {
            self.overview.scope_menu_open = false;
            self.plugin_switcher_open = false;
            self.account_menu_open = false;
            self.launcher_open = false;
            self.invalidate_overview_async();
            self.invalidate_plugin_search_async();
            self.abort_inline_login(keep_backend_for_plugin, window, cx);
        }
    }

    /// `⌘K` 打开期间聚焦其主输入框。
    pub fn focus_cmdk_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cmdk
            .input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// 在「浏览」功能区内响应 `⌘F` / `Ctrl+F`：聚焦当前可见的搜索框（总览页、单插件页或全部插件弹窗）；
    /// 当本机 0 个已启用可浏览插件时返回 `false`，由外层回退唤起 `⌘K`。
    pub fn focus_active_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_browse_plugins(cx).is_empty() {
            return false;
        }
        self.overview.scope_menu_open = false;
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        if self.launcher_open {
            self.launcher_filter_input
                .update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
            return true;
        }
        match &self.route {
            BrowseRoute::Overview => {
                self.overview
                    .input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            BrowseRoute::Plugin { .. } => {
                self.plugin_search_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
        }
        cx.notify();
        true
    }

    pub(super) fn invalidate_overview_async(&mut self) {
        self.overview.search_seq = self.overview.search_seq.wrapping_add(1);
        self.overview.inspect_seq = self.overview.inspect_seq.wrapping_add(1);
        self.overview.inspecting_url = None;
    }

    pub(super) fn invalidate_plugin_search_async(&mut self) {
        self.plugin_search_seq = self.plugin_search_seq.wrapping_add(1);
        if let Some((loading_req_seq, prev_stage)) = self.plugin_url_loading.take()
            && self.stage_dataset.as_ref().is_some_and(|ds| {
                ds.request_seq == loading_req_seq && matches!(ds.body, DatasetBody::Loading { .. })
            })
        {
            self.stage_dataset = prev_stage;
        }
    }

    fn valid_plugin_account(
        &self,
        plugin_id: &str,
        candidate: Option<&str>,
        cx: &App,
    ) -> Option<String> {
        let cand = candidate?;
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|p| p.id == plugin_id)
            .and_then(|p| {
                p.accounts
                    .iter()
                    .any(|a| a.account_id == cand)
                    .then(|| cand.to_owned())
            })
    }

    /// 刷新功能区能力与浏览快照（在插件安装、启停、账号增删后自动触发）。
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
        let all_plugins = service.plugins();
        let active_browse_plugins: BTreeSet<String> = all_plugins
            .iter()
            .filter(|p| {
                p.enabled
                    && !matches!(p.state, solen_app::PluginState::Broken(_))
                    && p.provides
                        .as_ref()
                        .is_some_and(|pr| pr.contributes_places())
            })
            .map(|p| p.id.clone())
            .collect();

        // 修剪已被登出或删除的缓存账号映射
        self.active_accounts.retain(|pid, aid| {
            all_plugins
                .iter()
                .find(|p| &p.id == pid)
                .is_some_and(|p| p.accounts.iter().any(|a| &a.account_id == aid))
        });

        if let Some(scope_pid) = &self.overview.scope_plugin
            && !active_browse_plugins.contains(scope_pid)
        {
            self.overview.scope_plugin = None;
            self.refresh_overview_placeholder(window, cx);
        }
        // 独立核验自适应中栏所属插件及账号是否仍有效，防止登出或禁用后残留私有中栏状态
        let stale_rail = self.storage_rail.as_ref().is_some_and(|rail| {
            !active_browse_plugins.contains(&rail.plugin_id)
                || rail.account_id.as_ref().is_some_and(|aid| {
                    all_plugins
                        .iter()
                        .find(|p| p.id == rail.plugin_id)
                        .is_none_or(|p| !p.accounts.iter().any(|a| &a.account_id == aid))
                })
        });
        if stale_rail {
            self.storage_rail = None;
            self.storage_rail_filter_query.clear();
            self.storage_rail_filter_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
        }

        if let BrowseRoute::Plugin { plugin_id } = &self.route.clone() {
            if !active_browse_plugins.contains(plugin_id) {
                self.return_to_browse_overview(window, cx);
                return;
            }
            // 若当前舞台或中栏绑定的账号已被登出，清空旧私有数据并刷新当前插件专属页状态
            let stale_stage_acc = self.stage_dataset.as_ref().is_some_and(|ds| {
                ds.plugin_id == *plugin_id
                    && ds.account_id.as_ref().is_some_and(|aid| {
                        all_plugins
                            .iter()
                            .find(|p| p.id == *plugin_id)
                            .is_none_or(|p| !p.accounts.iter().any(|a| &a.account_id == aid))
                    })
            });
            if stale_stage_acc || stale_rail {
                self.stage_dataset = None;
                self.selection = None;
                if self.browse_visible && self.inline_login.is_none() {
                    self.enter_plugin_page(plugin_id.clone(), None, false, window, cx);
                    return;
                }
            }
        }
        cx.notify();
    }

    /// 切换到顶栏「浏览」功能区时刷新插件与收藏列表；若当前停在无查询总览态，自动直达上次活跃来源工作台。
    pub fn ensure_initial_place_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_capabilities_and_sidebar(window, cx);
        if matches!(self.route, BrowseRoute::Overview)
            && self.overview.query.trim().is_empty()
            && self.stage_dataset.is_none()
        {
            let plugins = self.tasks.read(cx).service().plugins();
            let browseable: Vec<_> = plugins
                .into_iter()
                .filter(|p| {
                    p.enabled
                        && !matches!(p.state, solen_app::PluginState::Broken(_))
                        && p.provides
                            .as_ref()
                            .is_some_and(|pr| pr.contributes_places())
                })
                .collect();
            let preferred = self
                .last_active_plugin
                .as_ref()
                .filter(|id| browseable.iter().any(|p| &p.id == *id))
                .cloned()
                .or_else(|| {
                    browseable
                        .iter()
                        .find(|p| {
                            p.provides.as_ref().is_some_and(|pr| pr.storage.is_some())
                                && !p.accounts.is_empty()
                        })
                        .map(|p| p.id.clone())
                })
                .or_else(|| browseable.first().map(|p| p.id.clone()));
            if let Some(pid) = preferred {
                self.enter_plugin_page(pid, None, false, window, cx);
            }
        }
    }

    /// 从插件管理或控制协议直达指定插件（及可选账号）的专属浏览页面。
    pub fn open_plugin_in_places(
        &mut self,
        plugin_id: String,
        account_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_capabilities_and_sidebar(window, cx);
        self.enter_plugin_page(plugin_id, account_id, false, window, cx);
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
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        if !self.cmdk.open {
            self.cmdk_prev_focus = window.focused(cx);
        }
        self.cmdk.open = true;
        self.refresh_cmdk_history_and_favorites(cx);
        self.cmdk.scope = match section {
            WorkspaceSection::Places if self.capabilities.has_places => CmdKScope::Places,
            _ => CmdKScope::All,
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
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        if !self.cmdk.open {
            self.cmdk_prev_focus = window.focused(cx);
        }
        self.cmdk.open = true;
        self.cmdk.query = url.clone();
        self.cmdk.inspect_seq = self.cmdk.inspect_seq.wrapping_add(1);
        self.cmdk.search_seq = self.cmdk.search_seq.wrapping_add(1);
        self.cancel_cmdk_cross_source_stream();
        self.cmdk.remote_hits.clear();
        self.cmdk.search_total_sources = 0;
        self.cmdk.search_done_sources = 0;
        self.cmdk.failed_sources.clear();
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
        self.cancel_cmdk_cross_source_stream();
        self.cmdk.open = false;
        self.cmdk.paste = None;
        self.cmdk_dataset = None;
        self.cmdk_vod = None;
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
            self.cancel_cmdk_cross_source_stream();
            self.cmdk.remote_hits.clear();
            self.cmdk.search_total_sources = 0;
            self.cmdk.search_done_sources = 0;
            self.cmdk.failed_sources.clear();
            self.trigger_cmdk_inspect(url_owned, None, window, cx);
        } else {
            self.cmdk.paste = None;
            self.cmdk_dataset = None;
            self.cmdk_vod = None;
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
        self.cmdk_vod = None;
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
        self.cmdk_vod = None;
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
            PasteResolution::LegacyPlugin { url, plugin_id } => {
                self.start_cmdk_vod_probe(url.clone(), Some(plugin_id.clone()), window, cx);
            }
            PasteResolution::PlainUrl { url } => {
                self.start_cmdk_vod_probe(url.clone(), None, window, cx);
            }
            _ => {}
        }
        self.cmdk.paste = Some(CmdKPasteState::Resolved {
            resolution: Box::new(resolution),
            focused_candidate: 0,
        });
    }

    /// 在 `⌘K` 粘贴单条普通链接或旧版视频插件链接时发起零写库纯内存探测，成功即原地挂载统一视频选轨组件。
    pub(super) fn start_cmdk_vod_probe(
        &mut self,
        url: String,
        preferred_plugin: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let seq = self.alloc_seq();
        let service = self.tasks.read(cx).service().clone();
        let probe_url = url.clone();
        let probe_plugin = preferred_plugin.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let handle = service.probe_paste_video(&probe_url, probe_plugin);
            let res = handle.await;
            let _gone = this.update_in(cx, move |this, window, cx| {
                let still_current = matches!(
                    &this.cmdk_vod,
                    Some(cmdk::CmdKVodState::Probing { seq: cur, .. }) if *cur == seq
                );
                if !this.cmdk.open || !still_current {
                    return;
                }
                match res {
                    Ok(Ok(solen_app::PasteVideoProbe::Ready(preview))) => {
                        this.init_cmdk_vod_picker(seq, *preview, window, cx);
                    }
                    _ => {
                        this.cmdk_vod = Some(cmdk::CmdKVodState::FallbackToStage);
                    }
                }
                cx.notify();
            });
        });
        self.cmdk_vod = Some(cmdk::CmdKVodState::Probing { seq, _task: task });
    }

    fn init_cmdk_vod_picker(
        &mut self,
        seq: u64,
        preview: solen_app::PasteVideoPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (base_folder, settings) = {
            let tasks = self.tasks.read(cx);
            (tasks.folder().clone(), tasks.settings().clone())
        };
        let mut picks = crate::stage::Picks::new_with_settings(
            &preview.offer,
            seq,
            base_folder.clone(),
            Some(&settings),
        );
        crate::stage::refresh_folder_with_base(
            &base_folder,
            true,
            &preview.title,
            &preview.offer,
            Some(&settings),
            &mut picks,
        );

        let name_input =
            cx.new(|cx| i18n::input(window, cx, || tr!("文件名", "檔案名稱", "File name")));
        let clip_start_input = cx.new(|cx| i18n::input(window, cx, || "00:00:00"));
        let clip_end_input =
            cx.new(|cx| i18n::input(window, cx, || tr!("留空至结尾", "留空至結尾", "To end")));

        let sub_name = cx.subscribe_in(
            &name_input,
            window,
            move |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let Some(cmdk::CmdKVodState::Ready(picker)) = &mut this.cmdk_vod else {
                        return;
                    };
                    if picker.seq != seq {
                        return;
                    }
                    let val = input.read(cx).value().to_string();
                    let next = (picker.initial_stem.as_ref() != Some(&val)).then_some(val);
                    if picker.custom_name != next {
                        picker.custom_name = next;
                        this.check_cmdk_vod_output(false, window, cx);
                    }
                }
                InputEvent::PressEnter { .. } => {
                    this.submit_cmdk_vod_picker(window, cx);
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );

        let end_for_start = clip_end_input.clone();
        let sub_start = cx.subscribe_in(
            &clip_start_input,
            window,
            move |this: &mut Self, s_in, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let start = s_in.read(cx).value().to_string();
                    let end = end_for_start.read(cx).value().to_string();
                    this.apply_cmdk_vod_pick(
                        crate::stage::Pick::ClipTimes { start, end },
                        window,
                        cx,
                    );
                }
                InputEvent::PressEnter { .. } => {
                    this.submit_cmdk_vod_picker(window, cx);
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );

        let start_for_end = clip_start_input.clone();
        let sub_end = cx.subscribe_in(
            &clip_end_input,
            window,
            move |this: &mut Self, e_in, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let start = start_for_end.read(cx).value().to_string();
                    let end = e_in.read(cx).value().to_string();
                    this.apply_cmdk_vod_pick(
                        crate::stage::Pick::ClipTimes { start, end },
                        window,
                        cx,
                    );
                }
                InputEvent::PressEnter { .. } => {
                    this.submit_cmdk_vod_picker(window, cx);
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );

        self.cmdk_vod = Some(cmdk::CmdKVodState::Ready(Box::new(cmdk::CmdKVodPicker {
            seq,
            preview,
            picks,
            name_input,
            clip_start_input,
            clip_end_input,
            custom_name: None,
            initial_stem: None,
            suffix: String::new(),
            user_expanded: false,
            output_result: None,
            free_space: None,
            check_task: None,
            submitting: false,
            _subs: vec![sub_name, sub_start, sub_end],
        })));
        self.check_cmdk_vod_output(false, window, cx);
    }

    pub(super) fn apply_cmdk_vod_pick(
        &mut self,
        pick: crate::stage::Pick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (base_folder, settings) = {
            let tasks = self.tasks.read(cx);
            (tasks.folder().clone(), tasks.settings().clone())
        };
        let Some(cmdk::CmdKVodState::Ready(picker)) = &mut self.cmdk_vod else {
            return;
        };
        picker.picks.apply(pick, &picker.preview.offer);
        crate::stage::refresh_folder_with_base(
            &base_folder,
            true,
            &picker.preview.title,
            &picker.preview.offer,
            Some(&settings),
            &mut picker.picks,
        );
        self.check_cmdk_vod_output(false, window, cx);
        cx.notify();
    }

    pub(super) fn pick_cmdk_vod_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择", "選擇", "Choose").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picked.await;
            let _gone = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                    let chosen = paths.swap_remove(0);
                    this.apply_cmdk_vod_pick(crate::stage::Pick::Folder(chosen), window, cx);
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => cx.emit(PlacesEvent::Tell(tr_format!(
                    "无法打开目录选择：{error}",
                    "無法開啟目錄選擇：{error}",
                    "Could not open the folder picker. {error}"
                ))),
                Err(_) => {}
            });
        })
        .detach();
    }

    pub(super) fn check_cmdk_vod_output(
        &mut self,
        start_after_check: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = solen_app::Handle::clone(self.tasks.read(cx).service());
        let Some(cmdk::CmdKVodState::Ready(picker)) = &mut self.cmdk_vod else {
            return;
        };
        picker.check_task = None;
        picker.output_result = None;
        picker.free_space = None;
        let answer_res = if start_after_check {
            picker.picks.answer_checked(&picker.preview.offer)
        } else {
            picker.picks.preview_answer(&picker.preview.offer)
        };
        let answer = match answer_res {
            Ok(a) => a,
            Err(reason) => {
                picker.output_result = Some(Err(reason));
                cx.notify();
                return;
            }
        };
        let required = match &picker.preview.offer {
            solen_app::Offer::Confirm(solen_app::Recognized::File(file)) => file.length,
            solen_app::Offer::WebQuality(web) => web
                .choices
                .get(picker.picks.tier)
                .and_then(|c| c.size)
                .filter(|s| s.exact)
                .map(|s| s.bytes),
            _ => None,
        };
        let seq = picker.seq;
        let preview_copy = picker.preview.clone();
        let folder = picker.picks.folder.clone();
        let category_subdir =
            picker.picks.folder_source == crate::stage::FolderSource::CategorySubdir;
        let name = picker.custom_name.clone();
        let is_first = picker.initial_stem.is_none();

        picker.check_task = Some(cx.spawn_in(window, async move |this, cx| {
            if !is_first && !start_after_check {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
            }
            let bg = cx.background_executor().spawn(async move {
                let res = service.preview_probed_output(&preview_copy, &answer, name.as_deref());
                let space = res.as_ref().ok().map(|out| {
                    crate::shell::destination_space(&folder, category_subdir, out.entries, required)
                });
                (res.map_err(|e| i18n::error(&e)), space)
            });
            let (result, space) = bg.await;
            let _gone = this.update_in(cx, move |this, window, cx| {
                let Some(cmdk::CmdKVodState::Ready(picker)) = &mut this.cmdk_vod else {
                    return;
                };
                if picker.seq != seq {
                    return;
                }
                if let Ok(p) = &result {
                    picker.suffix = p.suffix.clone();
                    if picker.custom_name.is_none() && picker.initial_stem.as_ref() != Some(&p.stem)
                    {
                        picker.initial_stem = Some(p.stem.clone());
                        picker.name_input.update(cx, |input, cx| {
                            input.set_value(p.stem.clone(), window, cx);
                        });
                    }
                }
                picker.free_space = space;
                picker.output_result = Some(result);
                if start_after_check && picker.ready() {
                    this.enqueue_cmdk_vod_now(window, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 由控制协议驱动 `⌘K` 选轨浮层的裁切展开与起止时间状态。
    pub fn set_cmdk_vod_clip(
        &mut self,
        open: Option<bool>,
        start: Option<String>,
        end: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cmdk::CmdKVodState::Ready(picker)) = &mut self.cmdk_vod else {
            return;
        };
        if let Some(flag) = open
            && picker.picks.clip_enabled != flag
        {
            picker
                .picks
                .apply(crate::stage::Pick::ToggleClip, &picker.preview.offer);
        }
        if start.is_some() || end.is_some() {
            let next_start = start.unwrap_or_else(|| picker.picks.clip_start_text.clone());
            let next_end = end.unwrap_or_else(|| picker.picks.clip_end_text.clone());
            let has_non_empty = !next_start.trim().is_empty() || !next_end.trim().is_empty();
            if open != Some(false) && has_non_empty && !picker.picks.clip_enabled {
                picker
                    .picks
                    .apply(crate::stage::Pick::ToggleClip, &picker.preview.offer);
            }
            picker
                .clip_start_input
                .update(cx, |st, cx| st.set_value(next_start.clone(), window, cx));
            picker
                .clip_end_input
                .update(cx, |st, cx| st.set_value(next_end.clone(), window, cx));
            picker.picks.apply(
                crate::stage::Pick::ClipTimes {
                    start: next_start,
                    end: next_end,
                },
                &picker.preview.offer,
            );
        }
        self.check_cmdk_vod_output(false, window, cx);
        cx.notify();
    }

    pub(super) fn submit_cmdk_vod_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cmdk::CmdKVodState::Ready(picker)) = &self.cmdk_vod else {
            return;
        };
        if picker.submitting {
            return;
        }
        if let Err(reason) = picker.picks.clip_validation(&picker.preview.offer) {
            cx.emit(PlacesEvent::Tell(reason));
            return;
        }
        if picker.ready() {
            self.check_cmdk_vod_output(true, window, cx);
        }
    }

    fn enqueue_cmdk_vod_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cmdk::CmdKVodState::Ready(picker)) = &mut self.cmdk_vod else {
            return;
        };
        if picker.submitting || !picker.ready() {
            return;
        }
        let answer = match picker.picks.answer_checked(&picker.preview.offer) {
            Ok(a) => a,
            Err(reason) => {
                cx.emit(PlacesEvent::Tell(reason));
                return;
            }
        };
        if picker.picks.folder_source == crate::stage::FolderSource::Manual {
            let manual_folder = picker.picks.folder.clone();
            self.cmdk_recent_folders.retain(|p| p != &manual_folder);
            self.cmdk_recent_folders.insert(0, manual_folder);
            self.cmdk_recent_folders.truncate(3);
        }
        picker.submitting = true;
        let preview = picker.preview.clone();
        let custom_name = picker.custom_name.clone();
        let dest_short = format::path(&picker.picks.folder, self.home.as_deref());
        let display_title = preview.title.clone();
        let created_at = crate::clock::unix_now();
        let service = self.tasks.read(cx).service().clone();
        self.close_cmdk(window, cx);

        let join = service.enqueue_probed_video(preview, answer, custom_name, created_at);
        cx.spawn(async move |this, cx| {
            let res = join.await;
            let _gone = this.update(cx, move |this, cx| match res {
                Ok(Ok(task)) => {
                    this.show_undo_toast(vec![task.id], display_title, dest_short, cx);
                    cx.emit(PlacesEvent::RevealTask(task.id));
                }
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

    fn trigger_cmdk_search(&mut self, raw_query: String, cx: &mut Context<Self>) {
        self.cmdk.search_seq = self.cmdk.search_seq.wrapping_add(1);
        let seq = self.cmdk.search_seq;
        if let Some(cancel) = self.cmdk.stream_cancel.take() {
            cancel.cancel();
        }
        self.cmdk.remote_hits.clear();
        self.cmdk.video_raw_hits.clear();
        self.cmdk.torrent_raw_hits.clear();
        self.cmdk.merged_videos.clear();
        self.cmdk.merged_torrents.clear();
        self.cmdk.stream_statuses.clear();
        self.cmdk.stream_running = false;
        self.cmdk.search_total_sources = 0;
        self.cmdk.search_done_sources = 0;
        self.cmdk.failed_sources.clear();

        let trimmed = raw_query.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }

        let service = self.tasks.read(cx).service().clone();
        let searchable_sources = collect_searchable_sources(&service, None);

        self.cmdk.search_total_sources = searchable_sources.len();
        self.cmdk.stream_running = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;
            let _gone = this.update(cx, move |this, cx| {
                if !this.cmdk.open || this.cmdk.search_seq != seq || this.cmdk.paste.is_some() {
                    return;
                }
                if !searchable_sources.is_empty() {
                    this.dispatch_debounced_cmdk_searches(
                        seq,
                        trimmed.clone(),
                        searchable_sources,
                        cx,
                    );
                }
                this.dispatch_cmdk_cross_source_stream(seq, trimmed, cx);
            });
        })
        .detach();
    }

    fn cancel_cmdk_cross_source_stream(&mut self) {
        if let Some(cancel) = self.cmdk.stream_cancel.take() {
            cancel.cancel();
        }
        self.cmdk.stream_running = false;
        self.cmdk.stream_statuses.clear();
        self.cmdk.video_raw_hits.clear();
        self.cmdk.torrent_raw_hits.clear();
        self.cmdk.merged_videos.clear();
        self.cmdk.merged_torrents.clear();
    }

    fn dispatch_cmdk_cross_source_stream(
        &mut self,
        seq: u64,
        trimmed: String,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service().clone();
        let (mut rx, cancel) = service.start_cross_source_search(trimmed, true, true);
        self.cmdk.stream_cancel = Some(cancel);
        cx.spawn(async move |this, cx| {
            while let Some(chunk) = rx.recv().await {
                let keep_going = this.update(cx, move |this, cx| {
                    if !this.cmdk.open || this.cmdk.search_seq != seq || this.cmdk.paste.is_some() {
                        return false;
                    }
                    match chunk {
                        solen_app::CrossSourceSearchChunk::Started { .. } => {}
                        solen_app::CrossSourceSearchChunk::VideoHits { status, works } => {
                            this.cmdk.stream_statuses.push(status);
                            this.cmdk.video_raw_hits.extend(works);
                            let svc = this.tasks.read(cx).service();
                            let followed: BTreeSet<String> = svc
                                .list_followed_works()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|f| f.merge_key)
                                .collect();
                            let splits = svc.list_video_merge_splits().unwrap_or_default();
                            this.cmdk.merged_videos = solen_app::merge_video_works(
                                this.cmdk.video_raw_hits.clone(),
                                &splits,
                                &followed,
                            );
                        }
                        solen_app::CrossSourceSearchChunk::TorrentHits { status, items } => {
                            this.cmdk.stream_statuses.push(status);
                            this.cmdk.torrent_raw_hits.extend(items);
                            this.cmdk.merged_torrents =
                                solen_app::merge_torrent_hits(this.cmdk.torrent_raw_hits.clone());
                        }
                        solen_app::CrossSourceSearchChunk::Done => {
                            this.cmdk.stream_running = false;
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
            let _ = this.update(cx, move |this, cx| {
                if this.cmdk.search_seq == seq {
                    this.cmdk.stream_running = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_cmdk_history_and_favorites(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        self.cmdk.search_history_enabled = service.search_history_enabled().unwrap_or(true);
        self.cmdk.search_history = service.list_search_history(12).unwrap_or_default();
        self.cmdk.isolated_favorites = service
            .list_isolated_favorites(None, None, None, None)
            .unwrap_or_default();
    }

    pub(super) fn record_current_cmdk_history(&mut self, cx: &mut Context<Self>) {
        let q = self.cmdk.query.trim().to_owned();
        if q.is_empty() || parse_single_http_url(&q).is_some() {
            return;
        }
        let scope = self.cmdk.scope.code();
        let _ = self
            .tasks
            .read(cx)
            .service()
            .record_search_history(&q, scope);
        self.refresh_cmdk_history_and_favorites(cx);
    }

    pub(super) fn delete_cmdk_history_item(&mut self, id: i64, cx: &mut Context<Self>) {
        let _ = self.tasks.read(cx).service().delete_search_history_item(id);
        self.refresh_cmdk_history_and_favorites(cx);
        cx.notify();
    }

    pub(super) fn clear_cmdk_history(&mut self, cx: &mut Context<Self>) {
        let _ = self.tasks.read(cx).service().clear_search_history();
        self.refresh_cmdk_history_and_favorites(cx);
        cx.notify();
    }

    pub(super) fn toggle_cmdk_history_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let _ = self
            .tasks
            .read(cx)
            .service()
            .set_search_history_enabled(enabled);
        self.refresh_cmdk_history_and_favorites(cx);
        cx.notify();
    }

    pub(super) fn delete_isolated_favorite(&mut self, id: i64, cx: &mut Context<Self>) {
        let _ = self.tasks.read(cx).service().delete_isolated_favorite(id);
        self.refresh_cmdk_history_and_favorites(cx);
        cx.notify();
    }

    pub(super) fn open_isolated_favorite(
        &mut self,
        fav: solen_app::IsolatedFavorite,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if fav.contract == "video"
            && let Ok(work) = serde_json::from_str::<solen_app::MergedVideoWork>(&fav.payload_json)
        {
            self.close_cmdk(window, cx);
            cx.emit(PlacesEvent::OpenVideoWork(Box::new(work)));
            return;
        }
        // 其余收藏仅定位与检索，绝不自动触发下载
        let q = fav.title;
        self.set_cmdk_input_text(&q, window, cx);
        self.on_cmdk_query_changed(q, window, cx);
    }

    pub(super) fn enqueue_cmdk_torrent(
        &mut self,
        item: solen_app::MergedTorrentItem,
        sequential_for_stream: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = item.name.clone();
        self.close_cmdk(window, cx);
        let service = self.tasks.read(cx).service().clone();
        let handle = service.enqueue_merged_torrent(item, None, sequential_for_stream);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |_, cx| match res {
                Ok(Ok(task_id)) => {
                    if sequential_for_stream {
                        cx.emit(PlacesEvent::StartStreamTask { task_id, title });
                    } else {
                        cx.emit(PlacesEvent::Tell(tr_format!(
                            "已将磁力任务加入下载队列：{title}",
                            "已將磁力任務加入下載佇列：{title}",
                            "Added magnet task: {title}"
                        )));
                        cx.emit(PlacesEvent::RevealTask(task_id));
                    }
                }
                Ok(Err(err)) => cx.emit(PlacesEvent::Tell(i18n::error(&err))),
                Err(err) => cx.emit(PlacesEvent::Tell(err.to_string())),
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
            let can_login = src.can_login;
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
                        Ok(Err(err)) => {
                            this.cmdk.failed_sources.push(FailedSearchSource {
                                plugin_id: pid,
                                plugin_name: pname,
                                message: i18n::error(&err),
                                can_login,
                            });
                        }
                        Err(join_err) => {
                            this.cmdk.failed_sources.push(FailedSearchSource {
                                plugin_id: pid,
                                plugin_name: pname,
                                message: join_err.to_string(),
                                can_login,
                            });
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub(super) fn available_cmdk_scopes(&self) -> Vec<CmdKScope> {
        vec![
            CmdKScope::All,
            CmdKScope::Video,
            CmdKScope::Torrent,
            CmdKScope::Places,
            CmdKScope::Other,
        ]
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

        if matches!(scope, CmdKScope::All | CmdKScope::Video) {
            for work in &self.cmdk.merged_videos {
                hits.push(CmdKSearchHit::RemoteVideo(Box::new(work.clone())));
            }
        }
        if matches!(scope, CmdKScope::All | CmdKScope::Torrent) {
            for item in &self.cmdk.merged_torrents {
                hits.push(CmdKSearchHit::RemoteTorrent(Box::new(item.clone())));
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
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.route = BrowseRoute::Plugin {
            plugin_id: ds.plugin_id.clone(),
        };
        self.last_active_plugin = Some(ds.plugin_id.clone());
        if self
            .storage_rail
            .as_ref()
            .is_some_and(|r| r.plugin_id != ds.plugin_id || r.account_id != ds.account_id)
        {
            self.storage_rail = None;
        }
        if let Some(aid) = self.valid_plugin_account(&ds.plugin_id, ds.account_id.as_deref(), cx) {
            self.active_accounts.insert(ds.plugin_id.clone(), aid);
        }
        self.refresh_plugin_search_placeholder(window, cx);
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
                        if matches!(self.cmdk_vod, Some(cmdk::CmdKVodState::Ready(_))) {
                            self.submit_cmdk_vod_picker(window, cx);
                        } else {
                            self.submit_plain_from_cmdk(url, Some(plugin_id), window, cx);
                        }
                    }
                    PasteResolution::PlainUrl { url } => {
                        if matches!(self.cmdk_vod, Some(cmdk::CmdKVodState::Ready(_))) {
                            self.submit_cmdk_vod_picker(window, cx);
                        } else {
                            self.submit_plain_from_cmdk(url, None, window, cx);
                        }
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
        if self.launcher_open {
            self.close_plugin_launcher(window, cx);
            return true;
        }
        if self.overview.scope_menu_open || self.plugin_switcher_open || self.account_menu_open {
            self.overview.scope_menu_open = false;
            self.plugin_switcher_open = false;
            self.account_menu_open = false;
            cx.notify();
            return true;
        }
        if self.has_inline_login() {
            self.cancel_inline_login(window, cx);
            return true;
        }
        if matches!(self.route, BrowseRoute::Plugin { .. }) {
            if let Some(ds) = &mut self.stage_dataset {
                let cleared_checks = match &mut ds.body {
                    DatasetBody::StorageFolder { checked_paths, .. }
                        if !checked_paths.is_empty() =>
                    {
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
            if let Some(ds_snap) = self.stage_dataset.clone() {
                let crumbs = self::sidebar::build_breadcrumbs_for(&ds_snap);
                if crumbs.len() >= 2
                    && let Some((_, Some(prev_target))) = crumbs.get(crumbs.len() - 2).cloned()
                {
                    self.navigate_breadcrumb(DatasetHost::PlacesStage, prev_target, window, cx);
                    return true;
                }
            }
            self.return_to_browse_overview(window, cx);
            return true;
        }
        if !self.overview.query.is_empty() {
            self.clear_overview_query(window, cx);
            return true;
        }
        if !self.overview.plugin_filter_query.is_empty() {
            self.overview.plugin_filter_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
            });
            self.overview.plugin_filter_query.clear();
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
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.route = BrowseRoute::Plugin {
            plugin_id: acc.plugin_id.clone(),
        };
        self.last_active_plugin = Some(acc.plugin_id.clone());
        self.storage_rail = None;
        self.storage_rail_filter_query.clear();
        self.storage_rail_filter_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        if let Some(aid) = self.valid_plugin_account(&acc.plugin_id, acc.account_id.as_deref(), cx)
        {
            self.active_accounts.insert(acc.plugin_id.clone(), aid);
        }
        self.refresh_plugin_search_placeholder(window, cx);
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
                                this.storage_rail = None;
                                this.enter_storage_root(
                                    DatasetHost::PlacesStage,
                                    single_root,
                                    false,
                                    window,
                                    cx,
                                );
                            } else if roots.is_empty() {
                                this.storage_rail = None;
                                if let Some(ds) = &mut this.stage_dataset {
                                    ds.body = DatasetBody::StorageRoots {
                                        roots,
                                        kind_filter: None,
                                    };
                                }
                            } else {
                                // 多根目录 storage 插件：常驻自适应中栏（顶部 Folder 页签 + 带头像频道/挂载点列表），
                                // 并自动选中首个非 Folder 根节点（或首个 Folder）直接加载右侧舞台，消除跳页。
                                let initial_root = roots
                                    .iter()
                                    .find(|r| r.kind != StorageRootKind::Folder)
                                    .or_else(|| roots.first())
                                    .cloned();
                                let initial_key =
                                    initial_root.as_ref().map(|r| format!("root:{}", r.id));
                                let (p_id, p_name, a_id, a_label) = this
                                    .stage_dataset
                                    .as_ref()
                                    .map(|ds| {
                                        (
                                            ds.plugin_id.clone(),
                                            ds.plugin_name.clone(),
                                            ds.account_id.clone(),
                                            ds.account_label.clone(),
                                        )
                                    })
                                    .unwrap_or_default();
                                this.storage_rail = Some(StorageRailState {
                                    plugin_id: p_id,
                                    plugin_name: p_name,
                                    account_id: a_id,
                                    account_label: a_label,
                                    roots,
                                    active_folder_id: None,
                                    folder_entries: None,
                                    folder_loading: false,
                                    folder_req_seq: 0,
                                    active_item_key: initial_key,
                                });
                                if let Some(first_root) = initial_root {
                                    this.enter_storage_root(
                                        DatasetHost::PlacesStage,
                                        first_root,
                                        true,
                                        window,
                                        cx,
                                    );
                                }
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
        self.invalidate_plugin_search_async();
        self.storage_rail = None;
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
        let handle = service.generic_list(
            &pid,
            aid.clone(),
            target.clone(),
            solen_app::plugin::GenericListQuery::default(),
            None,
        );

        cx.spawn_in(window, async move |this, cx| {
            let first = handle.await;
            let (used_target, final_res): (String, Result<GenericPage, (String, bool)>) =
                match first {
                    Ok(Ok(page)) => (target, Ok(page)),
                    Ok(Err(_)) => {
                        let retry = service
                            .generic_list(
                                &pid,
                                aid.clone(),
                                fallback_target.clone(),
                                solen_app::plugin::GenericListQuery::default(),
                                None,
                            )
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
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.route = BrowseRoute::Plugin {
            plugin_id: req.plugin_id.clone(),
        };
        if let Some(aid) = self.valid_plugin_account(&req.plugin_id, req.account_id.as_deref(), cx)
        {
            self.active_accounts.insert(req.plugin_id.clone(), aid);
        }
        self.refresh_plugin_search_placeholder(window, cx);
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
            solen_app::plugin::GenericListQuery::default(),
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
            solen_app::plugin::GenericListQuery::default(),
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
        mut req: StoredTargetReq,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.route = BrowseRoute::Plugin {
            plugin_id: req.plugin_id.clone(),
        };
        self.last_active_plugin = Some(req.plugin_id.clone());
        req.account_id = self.valid_plugin_account(&req.plugin_id, req.account_id.as_deref(), cx);
        if self
            .storage_rail
            .as_ref()
            .is_some_and(|r| r.plugin_id != req.plugin_id || r.account_id != req.account_id)
        {
            self.storage_rail = None;
        }
        if let Some(aid) = &req.account_id {
            self.active_accounts
                .insert(req.plugin_id.clone(), aid.clone());
        }
        self.refresh_plugin_search_placeholder(window, cx);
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
                let handle = service.generic_list(
                    &req.plugin_id,
                    req.account_id,
                    target.clone(),
                    solen_app::plugin::GenericListQuery::default(),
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
                        if let Some(pref) = this.storage_view_pref
                            && let DatasetBody::StorageFolder { view_mode, .. } = &mut next_ds.body
                        {
                            *view_mode = pref;
                        }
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
        self.navigate_generic_target_with_query(
            host,
            target,
            solen_app::plugin::GenericListQuery::default(),
            crumb_label,
            window,
            cx,
        );
    }

    pub(super) fn navigate_generic_target_with_query(
        &mut self,
        host: DatasetHost,
        target: String,
        list_query: solen_app::plugin::GenericListQuery,
        crumb_label: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prev) = self.dataset_for(host).cloned() else {
            return;
        };
        let (mut next_history, inherited_parent_search) = match &prev.body {
            DatasetBody::Generic {
                target: cur_target,
                search_origin,
                parent_search,
                history,
                page,
                ..
            } => {
                let mut h = history.clone();
                if crumb_label.is_some()
                    && page.path.is_empty()
                    && !cur_target.trim().is_empty()
                    && cur_target != &target
                {
                    h.push((page.title.clone(), cur_target.clone()));
                }
                let inherited = search_origin.clone().or_else(|| parent_search.clone());
                (h, inherited)
            }
            _ => (Vec::new(), None),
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

        let query_saved = list_query.clone();
        let handle = self.tasks.read(cx).service().generic_list(
            &prev.plugin_id,
            prev.account_id,
            target.clone(),
            list_query,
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
                        if let DatasetBody::Generic {
                            list_query: slot_query,
                            parent_search,
                            ..
                        } = &mut next_ds.body
                        {
                            *slot_query = query_saved;
                            *parent_search = inherited_parent_search;
                        }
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

    pub(super) fn apply_generic_tab_change(
        &mut self,
        host: DatasetHost,
        tab_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.dataset_for(host).and_then(|ds| {
            if let DatasetBody::Generic { target, .. } = &ds.body {
                (!target.trim().is_empty()).then(|| target.clone())
            } else {
                None
            }
        }) else {
            return;
        };
        let next_query = solen_app::plugin::GenericListQuery {
            tab: Some(tab_id),
            filters: BTreeMap::new(),
            sort: None,
        };
        self.navigate_generic_target_with_query(host, target, next_query, None, window, cx);
    }

    pub(super) fn apply_generic_sort_change(
        &mut self,
        host: DatasetHost,
        sort_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, mut next_query)) = self.dataset_for(host).and_then(|ds| {
            if let DatasetBody::Generic {
                target,
                list_query,
                page,
                ..
            } = &ds.body
            {
                if target.trim().is_empty() {
                    return None;
                }
                let mut q = list_query.clone();
                if q.tab.is_none() {
                    q.tab = page.tabs.as_ref().map(|t| t.value.clone());
                }
                Some((target.clone(), q))
            } else {
                None
            }
        }) else {
            return;
        };
        next_query.sort = Some(sort_id);
        self.navigate_generic_target_with_query(host, target, next_query, None, window, cx);
    }

    pub(super) fn apply_generic_filter_change(
        &mut self,
        host: DatasetHost,
        filter_id: &str,
        value: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if host == DatasetHost::PlacesStage
            && let Some(ds) = self.dataset_for(host)
            && let DatasetBody::Generic {
                search_origin: Some((q, filters)),
                ..
            } = &ds.body
        {
            let pid = ds.plugin_id.clone();
            let q = q.clone();
            let mut updated = filters.clone();
            updated.insert(filter_id.to_owned(), value);
            self.run_plugin_generic_search(pid, q, Some(updated), window, cx);
            return;
        }

        let Some((target, mut next_query)) = self.dataset_for(host).and_then(|ds| {
            if let DatasetBody::Generic {
                target,
                list_query,
                page,
                ..
            } = &ds.body
            {
                if target.trim().is_empty() {
                    return None;
                }
                let mut q = list_query.clone();
                if q.tab.is_none() {
                    q.tab = page.tabs.as_ref().map(|t| t.value.clone());
                }
                Some((target.clone(), q))
            } else {
                None
            }
        }) else {
            return;
        };
        next_query.filters.insert(filter_id.to_owned(), value);
        self.navigate_generic_target_with_query(host, target, next_query, None, window, cx);
    }

    pub(super) fn load_more_generic(
        &mut self,
        host: DatasetHost,
        cursor: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((seq, pid, aid, target, list_query, search_origin)) =
            self.dataset_for_mut(host).and_then(|ds| {
                if let DatasetBody::Generic {
                    target,
                    list_query,
                    search_origin,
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
                        list_query.clone(),
                        search_origin.clone(),
                    ))
                } else {
                    None
                }
            })
        else {
            return;
        };

        let service = self.tasks.read(cx).service().clone();
        let handle = if let Some((q, filters)) = search_origin {
            service.generic_search(&pid, aid, q, filters, Some(cursor))
        } else {
            service.generic_list(&pid, aid, target, list_query, Some(cursor))
        };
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
            BreadcrumbTarget::PluginSearch { query, filters } => {
                let pid = self
                    .dataset_for(host)
                    .map(|ds| ds.plugin_id.clone())
                    .or_else(|| match &self.route {
                        BrowseRoute::Plugin { plugin_id } => Some(plugin_id.clone()),
                        BrowseRoute::Overview => None,
                    });
                if let Some(pid) = pid {
                    self.run_plugin_generic_search(pid, query, Some(filters), window, cx);
                }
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
            DatasetBody::Generic {
                target,
                list_query,
                search_origin,
                ..
            } => {
                if host == DatasetHost::PlacesStage
                    && let Some((q, filters)) = search_origin
                {
                    self.run_plugin_generic_search(
                        ds.plugin_id,
                        q.clone(),
                        Some(filters.clone()),
                        window,
                        cx,
                    );
                } else {
                    self.navigate_generic_target_with_query(
                        host,
                        target.clone(),
                        list_query.clone(),
                        None,
                        window,
                        cx,
                    );
                }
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

        let title = if count == 1 {
            tr!(
                "已将 1 项加入下载队列",
                "已將 1 項加入下載佇列",
                "Added 1 item to queue"
            )
            .to_owned()
        } else {
            tr_format!(
                "已将 {count} 项加入下载队列",
                "已將 {count} 項加入下載佇列",
                "Added {count} items to queue"
            )
        };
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
                                if n == 1 {
                                    tr!(
                                        "已入队前 1 个文件（后续批次已停止）",
                                        "已入隊前 1 個檔案（後續批次已停止）",
                                        "Enqueued first 1 file (stopped remaining)"
                                    )
                                    .to_owned()
                                } else {
                                    tr_format!(
                                        "已入队前 {n} 个文件（后续批次已停止）",
                                        "已入隊前 {n} 個檔案（後續批次已停止）",
                                        "Enqueued first {n} files (stopped remaining)"
                                    )
                                }
                            } else if n == 1 {
                                tr_format!(
                                    "已加入队列 · {source_title}（1 项）",
                                    "已加入佇列 · {source_title}（1 項）",
                                    "Added {source_title} · 1 file"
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
        for key in batch {
            let key_clone = key.clone();
            let handle = service.fetch_contract_image(
                key_clone.plugin_id.clone(),
                key_clone.account_id.clone(),
                &key_clone.url,
            );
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
                    this.images.finish(key, decoded);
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
    // ---------------- 浏览总览路由、单插件专属页与页内搜索/登录协同 ----------------

    pub(super) fn plugin_supports_login(&self, plugin_id: &str, cx: &App) -> bool {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .any(|p| p.id == plugin_id && p.ops.contains(&solen_app::plugin::Op::Login))
    }

    pub(super) fn plugin_requires_account_for_browse(&self, plugin_id: &str, cx: &App) -> bool {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|p| p.id == plugin_id)
            .and_then(|p| p.provides)
            .is_some_and(|prov| {
                let storage_anon_ok = prov.storage.as_ref().is_some_and(|s| !s.accounts);
                let generic_anon_ok = prov.generic.as_ref().is_some_and(|g| {
                    g.search.is_some() || g.lists.iter().any(|l| !l.requires_account)
                });
                !storage_anon_ok && !generic_anon_ok
            })
    }

    /// 退回「浏览」外层平铺总览页（安全擦除任何打开的原地登录密码框并取消未完成会话）。
    pub fn return_to_browse_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        self.inline_login_error = None;
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.route = BrowseRoute::Overview;
        self.storage_rail = None;
        self.stage_dataset = None;
        self.selection = None;
        self.single_viewing_stage = false;
        cx.notify();
    }

    /// 切换存储目录的画廊/列表展示模式，并记住用户显式选择。
    pub(super) fn set_storage_view_mode(
        &mut self,
        host: DatasetHost,
        mode: StorageViewMode,
        cx: &mut Context<Self>,
    ) {
        self.storage_view_pref = Some(mode);
        if let Some(ds) = self.dataset_for_mut(host)
            && let DatasetBody::StorageFolder { view_mode, .. } = &mut ds.body
        {
            *view_mode = mode;
        }
        cx.notify();
    }

    /// 刷新本机已安装浏览器资料列表（打开登录下拉菜单时调用，零阻塞、零弹窗）。
    pub(super) fn refresh_local_browsers(&mut self, cx: &Context<Self>) {
        self.local_browsers = self.tasks.read(cx).service().list_local_browser_profiles();
    }

    /// 经已连接的 Solen 浏览器扩展静默同步对应插件网站的普通窗口登录态（零弹窗、纯内存）。
    pub(super) fn sync_plugin_cookies_from_extension(
        &mut self,
        plugin_id: String,
        cx: &mut Context<Self>,
    ) {
        self.account_menu_open = false;
        if let Err(err) = self
            .tasks
            .read(cx)
            .service()
            .request_plugin_extension_cookies(&plugin_id)
        {
            cx.emit(PlacesEvent::Tell(i18n::error(&err)));
        }
        cx.notify();
    }

    /// 由宿主进程受控只读读取本机浏览器中匹配该插件 `hosts` 的站点 Cookie（零网页弹窗，插件仍完全沙箱隔离）。
    pub(super) fn import_plugin_cookies_from_local_browser(
        &mut self,
        plugin_id: String,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.account_menu_open = false;
        if let Some(handle) = self.browser_cookie_abort.take() {
            handle.abort();
        }
        self.browser_cookie_req_seq = self.browser_cookie_req_seq.wrapping_add(1);
        let seq = self.browser_cookie_req_seq;
        self.browser_cookie_loading = Some(plugin_id.clone());
        let service = self.tasks.read(cx).service().clone();
        let pname = self.plugin_display_name(&plugin_id);
        let job = service.import_plugin_local_browser_cookies(&plugin_id, &profile_id);
        self.browser_cookie_abort = Some(job.abort_handle());
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let outcome = job.await;
            let _gone = this.update_in(cx, move |this, window, cx| {
                if this.browser_cookie_req_seq != seq {
                    return;
                }
                this.browser_cookie_abort = None;
                this.browser_cookie_loading = None;
                match outcome {
                    Ok(Ok((label, count))) => {
                        this.refresh_capabilities_and_sidebar(window, cx);
                        if matches!(&this.route, BrowseRoute::Plugin { plugin_id: cur } if cur == &plugin_id)
                            && this.stage_dataset.is_some()
                        {
                            this.reload_dataset(DatasetHost::PlacesStage, window, cx);
                        }
                        cx.emit(PlacesEvent::Tell(tr_format!(
                            "已从 {label} 读取 {pname} 登录态（{count} 条 Cookie，仅驻留内存）",
                            "已從 {label} 讀取 {pname} 登入態（{count} 條 Cookie，僅駐留記憶體）",
                            "Loaded {pname} session from {label} ({count} cookies in memory)"
                        )));
                    }
                    Ok(Err(err)) => {
                        cx.emit(PlacesEvent::Tell(i18n::error(&err)));
                    }
                    Err(err) => {
                        cx.emit(PlacesEvent::Tell(err.to_string()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 清除指定插件的纯内存浏览器登录态。
    pub(super) fn disconnect_browser_login(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.account_menu_open = false;
        if self.browser_cookie_loading.as_deref() == Some(plugin_id.as_str()) {
            if let Some(handle) = self.browser_cookie_abort.take() {
                handle.abort();
            }
            self.browser_cookie_req_seq = self.browser_cookie_req_seq.wrapping_add(1);
            self.browser_cookie_loading = None;
        }
        self.tasks
            .read(cx)
            .service()
            .clear_plugin_browser_cookies(&plugin_id);
        self.refresh_capabilities_and_sidebar(window, cx);
        if matches!(&self.route, BrowseRoute::Plugin { plugin_id: cur } if cur.as_str() == plugin_id.as_str())
            && self.stage_dataset.is_some()
        {
            self.reload_dataset(DatasetHost::PlacesStage, window, cx);
        }
        cx.notify();
    }

    /// 打开全部插件快速切换弹窗。
    pub(super) fn open_plugin_launcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overview.scope_menu_open = false;
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.launcher_open = true;
        self.launcher_filter_query.clear();
        self.launcher_filter_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    /// 关闭全部插件快速切换弹窗。
    pub(super) fn close_plugin_launcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.launcher_open = false;
        self.launcher_filter_query.clear();
        self.launcher_filter_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        cx.notify();
    }

    /// 将指定插件固定到左侧 56px 轨道或取消固定。
    pub(super) fn toggle_rail_pin(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .pinned_rail_plugins
            .iter()
            .position(|id| id == &plugin_id)
        {
            self.pinned_rail_plugins.remove(pos);
        } else {
            self.pinned_rail_plugins.push(plugin_id);
        }
        cx.notify();
    }

    /// 切换自适应中栏顶部的 `Folder` 文件夹页签（`None` 表示全部对话/顶层根）。
    pub(super) fn select_storage_rail_folder(
        &mut self,
        folder_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let req_seq = self.alloc_seq();
        let Some(rail) = &mut self.storage_rail else {
            return;
        };
        if rail.active_folder_id == folder_id && !rail.folder_loading {
            return;
        }
        rail.active_folder_id = folder_id.clone();
        rail.folder_req_seq = req_seq;
        let Some(fid) = folder_id else {
            rail.folder_entries = None;
            rail.folder_loading = false;
            cx.notify();
            return;
        };
        let pid = rail.plugin_id.clone();
        let aid = rail.account_id.clone();
        rail.folder_loading = true;
        rail.folder_entries = None;
        let handle = self.tasks.read(cx).service().storage_list(
            &pid,
            aid.clone(),
            fid.clone(),
            String::new(),
            None,
        );
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                let Some(rail) = &mut this.storage_rail else {
                    return;
                };
                if rail.plugin_id != pid || rail.account_id != aid || rail.folder_req_seq != req_seq
                {
                    return;
                }
                rail.folder_loading = false;
                match res {
                    Ok(Ok(out)) => {
                        rail.folder_entries = Some(out.entries);
                    }
                    _ => {
                        rail.folder_entries = Some(Vec::new());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 点击自适应中栏中的顶层根节点（频道/群组/挂载点），直接加载右侧舞台区。
    pub(super) fn select_storage_rail_root(
        &mut self,
        root: StorageRoot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin_if_missing = if let Some(rail) = &mut self.storage_rail {
            rail.active_item_key = Some(format!("root:{}", root.id));
            self.stage_dataset.is_none().then(|| {
                (
                    rail.plugin_id.clone(),
                    rail.plugin_name.clone(),
                    rail.account_id.clone(),
                    rail.account_label.clone(),
                )
            })
        } else {
            None
        };
        if let Some((plugin_id, plugin_name, account_id, account_label)) = origin_if_missing {
            let seq = self.alloc_seq();
            self.stage_dataset = Some(DatasetState::new_loading(
                DatasetOrigin {
                    request_seq: seq,
                    plugin_id,
                    plugin_name,
                    account_id,
                    account_label,
                },
                root.name.clone(),
            ));
        }
        self.enter_storage_root(DatasetHost::PlacesStage, root, true, window, cx);
    }

    /// 点击自适应中栏中某个 `Folder` 页签下的子条目（如文件夹内的频道），直接加载右侧舞台区。
    pub(super) fn select_storage_rail_folder_entry(
        &mut self,
        folder_id: String,
        entry: StorageEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin_if_missing = if let Some(rail) = &mut self.storage_rail {
            rail.active_item_key = Some(format!("entry:{folder_id}:{}", entry.path));
            self.stage_dataset.is_none().then(|| {
                (
                    rail.plugin_id.clone(),
                    rail.plugin_name.clone(),
                    rail.account_id.clone(),
                    rail.account_label.clone(),
                )
            })
        } else {
            None
        };
        if let Some((plugin_id, plugin_name, account_id, account_label)) = origin_if_missing {
            let seq = self.alloc_seq();
            self.stage_dataset = Some(DatasetState::new_loading(
                DatasetOrigin {
                    request_seq: seq,
                    plugin_id,
                    plugin_name,
                    account_id,
                    account_label,
                },
                entry.name.clone(),
            ));
        }
        self.load_storage_folder(
            DatasetHost::PlacesStage,
            StorageDirNav {
                root: folder_id,
                root_name: entry.name,
                root_kind: StorageRootKind::Chat,
                path: entry.path,
            },
            Some(true),
            window,
            cx,
        );
    }

    /// 从任意报错提示条一键进入指定插件的专属浏览页并原地展开账号登录流。
    pub fn open_plugin_and_start_login(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_cmdk(window, cx);
        self.enter_plugin_page(plugin_id, None, true, window, cx);
        cx.emit(PlacesEvent::SwitchSection(WorkspaceSection::Places));
    }

    /// 原地登录/服务器连接成功后的自动接管：立即刷新账户快照，选中新账号并加载目录或列表。
    pub(super) fn on_inline_login_succeeded(
        &mut self,
        plugin_id: String,
        new_account_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_accounts
            .insert(plugin_id.clone(), new_account_id.clone());
        self.refresh_capabilities_and_sidebar(window, cx);
        self.enter_plugin_page(plugin_id, Some(new_account_id), false, window, cx);
    }

    /// 进入指定插件的专属浏览页面（`force_login` 为 true 时直接展开原地登录表单）。
    pub fn enter_plugin_page(
        &mut self,
        plugin_id: String,
        preferred_account: Option<String>,
        force_login: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        self.abort_inline_login(None, window, cx);
        self.inline_login_error = None;
        self.overview.scope_menu_open = false;
        self.plugin_switcher_open = false;
        self.account_menu_open = false;
        self.route = BrowseRoute::Plugin {
            plugin_id: plugin_id.clone(),
        };
        self.last_active_plugin = Some(plugin_id.clone());
        self.storage_rail = None;
        self.storage_rail_filter_query.clear();
        self.storage_rail_filter_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.single_viewing_stage = true;

        let plugin_info = self
            .tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .find(|p| p.id == plugin_id);

        let valid_preferred = preferred_account.and_then(|cand| {
            plugin_info
                .as_ref()
                .is_some_and(|p| p.accounts.iter().any(|a| a.account_id == cand))
                .then_some(cand)
        });

        let chosen_account = valid_preferred
            .or_else(|| {
                let saved = self.active_accounts.get(&plugin_id)?;
                plugin_info
                    .as_ref()
                    .is_some_and(|p| p.accounts.iter().any(|a| &a.account_id == saved))
                    .then(|| saved.clone())
            })
            .or_else(|| self.default_active_account_for(&plugin_id, cx))
            .or_else(|| {
                plugin_info
                    .as_ref()
                    .and_then(|p| p.accounts.first().map(|a| a.account_id.clone()))
            });

        if let Some(aid) = &chosen_account {
            self.active_accounts.insert(plugin_id.clone(), aid.clone());
        }

        // 同步页内搜索框为该插件上次的搜索词（无则清空）
        let prev_q = self
            .last_plugin_search
            .get(&plugin_id)
            .map(|(q, _)| q.clone())
            .unwrap_or_default();
        self.set_plugin_search_text(&prev_q, window, cx);
        self.refresh_plugin_search_placeholder(window, cx);

        let requires_acc = self.plugin_requires_account_for_browse(&plugin_id, cx);
        let supports_login = plugin_info
            .as_ref()
            .is_some_and(|p| p.ops.contains(&solen_app::plugin::Op::Login));
        let has_search = plugin_info
            .as_ref()
            .and_then(|p| p.provides.as_ref())
            .and_then(|pr| pr.generic.as_ref())
            .is_some_and(|g| g.search.is_some());

        if (force_login || (requires_acc && chosen_account.is_none())) && supports_login {
            self.stage_dataset = None;
            self.selection = None;
            self.start_inline_login(plugin_id, !requires_acc, window, cx);
            return;
        }

        let matched_acc_row = self
            .sidebar
            .accounts
            .iter()
            .find(|row| {
                row.plugin_id == plugin_id
                    && (chosen_account.is_none() || row.account_id == chosen_account)
            })
            .or_else(|| {
                self.sidebar
                    .accounts
                    .iter()
                    .find(|row| row.plugin_id == plugin_id)
            })
            .cloned();

        if let Some(acc_row) = matched_acc_row {
            self.open_account_row(&acc_row, window, cx);
            return;
        }

        if let Some((last_q, last_filters)) = self.last_plugin_search.get(&plugin_id).cloned()
            && !last_q.trim().is_empty()
        {
            self.run_plugin_generic_search(plugin_id, last_q, Some(last_filters), window, cx);
            return;
        }

        self.stage_dataset = None;
        self.selection = None;
        if has_search {
            self.plugin_search_input
                .update(cx, |inp, cx| inp.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn refresh_overview_placeholder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = if let Some(pid) = &self.overview.scope_plugin {
            let pname = self.plugin_display_name(pid);
            tr_format!(
                "在 {pname} 中搜索内容，或粘贴链接…",
                "在 {pname} 中搜尋內容，或貼上連結…",
                "Search in {pname}, or paste a URL…"
            )
        } else {
            tr!(
                "搜索内容，或粘贴仓库、模型与网盘链接…",
                "搜尋內容，或貼上儲存庫、模型與網碟連結…",
                "Search content, or paste a repository, model, or folder URL…"
            )
            .to_owned()
        };
        self.overview.input.update(cx, |inp, cx| {
            inp.set_placeholder(placeholder, window, cx);
        });
    }

    pub(super) fn refresh_plugin_search_placeholder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = match &self.route {
            BrowseRoute::Plugin { plugin_id } => {
                let pname = self.plugin_display_name(plugin_id);
                tr_format!(
                    "在 {pname} 中搜索，或粘贴链接…",
                    "在 {pname} 中搜尋，或貼上連結…",
                    "Search in {pname}, or paste a URL…"
                )
            }
            BrowseRoute::Overview => tr!(
                "在此插件中搜索，或粘贴链接…",
                "在此外掛中搜尋，或貼上連結…",
                "Search in this plugin, or paste a URL…"
            )
            .to_owned(),
        };
        self.plugin_search_input.update(cx, |inp, cx| {
            inp.set_placeholder(placeholder, window, cx);
        });
    }

    fn set_overview_input_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.suppress_overview_input_change = true;
        let val = text.to_owned();
        self.overview.input.update(cx, |inp, cx| {
            inp.set_value(val, window, cx);
        });
        self.suppress_overview_input_change = false;
    }

    pub(super) fn clear_overview_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_overview_input_text("", window, cx);
        self.on_overview_query_changed(String::new(), window, cx);
        self.overview
            .input
            .update(cx, |inp, cx| inp.focus(window, cx));
    }

    pub(super) fn set_overview_scope_plugin(
        &mut self,
        scope_plugin: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overview.scope_plugin = scope_plugin;
        self.overview.result_source_filter = None;
        self.overview.scope_menu_open = false;
        self.refresh_overview_placeholder(window, cx);
        let q = self.overview.query.clone();
        if !q.trim().is_empty() {
            self.on_overview_query_changed(q, window, cx);
        }
        cx.notify();
    }

    fn on_overview_query_changed(
        &mut self,
        next_query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overview.query = next_query.clone();
        self.overview.result_source_filter = None;
        self.overview.focused_hit = 0;
        self.overview.inspect_error = None;

        if let Some(url) = parse_single_http_url(&next_query) {
            let url_owned = url.to_owned();
            self.overview.search_seq = self.overview.search_seq.wrapping_add(1);
            self.overview.remote_hits.clear();
            self.overview.total_sources = 0;
            self.overview.done_sources = 0;
            self.overview.failed_sources.clear();
            self.trigger_overview_url_inspect(url_owned, window, cx);
        } else {
            self.overview.inspect_seq = self.overview.inspect_seq.wrapping_add(1);
            self.overview.inspecting_url = None;
            self.trigger_overview_search(next_query, cx);
        }
        cx.notify();
    }

    fn trigger_overview_url_inspect(
        &mut self,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overview.inspect_seq = self.overview.inspect_seq.wrapping_add(1);
        let seq = self.overview.inspect_seq;
        self.overview.inspecting_url = Some(url.clone());
        self.overview.inspect_error = None;
        let preferred = self.overview.scope_plugin.clone();
        let service = self.tasks.read(cx).service().clone();
        let url_first = url.clone();
        let handle = service.inspect_paste(&url_first, preferred.clone());

        cx.spawn_in(window, async move |this, cx| {
            let mut res = handle.await;
            if preferred.is_some() && matches!(res, Ok(Err(_))) {
                res = service.inspect_paste(&url, None).await;
            }
            let _gone = this.update_in(cx, move |this, window, cx| {
                if this.overview.inspect_seq != seq
                    || !this.browse_visible
                    || this.cmdk.open
                    || this.route != BrowseRoute::Overview
                {
                    return;
                }
                this.overview.inspecting_url = None;
                match res {
                    Ok(Ok(resolution)) => {
                        this.apply_browse_paste_resolution(url, resolution, true, window, cx);
                    }
                    Ok(Err(err)) => {
                        this.overview.inspect_error = Some(i18n::error(&err));
                    }
                    Err(join_err) => {
                        this.overview.inspect_error = Some(join_err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_browse_paste_resolution(
        &mut self,
        raw_url: String,
        resolution: PasteResolution,
        from_overview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match resolution {
            PasteResolution::DirectDownload {
                url,
                plugin_id,
                account_id,
                item,
            } => {
                if from_overview {
                    self.set_overview_input_text("", window, cx);
                    self.overview.query.clear();
                } else {
                    self.set_plugin_search_text("", window, cx);
                }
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
                        close_cmdk: false,
                    },
                    window,
                    cx,
                );
            }
            other @ (PasteResolution::OpenContainer { .. }
            | PasteResolution::DownloadBatch { .. }) => {
                if from_overview {
                    self.set_overview_input_text("", window, cx);
                    self.overview.query.clear();
                } else {
                    self.set_plugin_search_text("", window, cx);
                }
                self.apply_cmdk_paste_resolution(other, window, cx);
                self.cmdk.paste = None;
                self.open_cmdk_container_in_places(window, cx);
            }
            fallback => {
                if from_overview {
                    self.set_overview_input_text("", window, cx);
                    self.overview.query.clear();
                } else {
                    self.set_plugin_search_text("", window, cx);
                }
                self.open_cmdk_with_paste_resolution(raw_url, fallback, window, cx);
            }
        }
    }

    fn trigger_overview_search(&mut self, raw_query: String, cx: &mut Context<Self>) {
        self.overview.search_seq = self.overview.search_seq.wrapping_add(1);
        let seq = self.overview.search_seq;
        self.overview.remote_hits.clear();
        self.overview.total_sources = 0;
        self.overview.done_sources = 0;
        self.overview.failed_sources.clear();

        let trimmed = raw_query.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }

        let service = self.tasks.read(cx).service().clone();
        let searchable_sources =
            collect_searchable_sources(&service, self.overview.scope_plugin.as_deref());
        self.overview.total_sources = searchable_sources.len();
        if searchable_sources.is_empty() {
            return;
        }

        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;
            let _gone = this.update(cx, move |this, cx| {
                if this.overview.search_seq != seq
                    || !this.browse_visible
                    || this.cmdk.open
                    || this.route != BrowseRoute::Overview
                    || this.overview.inspecting_url.is_some()
                {
                    return;
                }
                let service = this.tasks.read(cx).service().clone();
                for src in searchable_sources {
                    let pid = src.plugin_id;
                    let pname = src.plugin_name;
                    let acc_id = src.account_id;
                    let can_login = src.can_login;
                    let handle = service.generic_search(
                        &pid,
                        acc_id.clone(),
                        trimmed.clone(),
                        src.filters,
                        None,
                    );
                    cx.spawn(async move |this, cx| {
                        let res = handle.await;
                        let _gone = this.update(cx, move |this, cx| {
                            if this.overview.search_seq != seq
                                || !this.browse_visible
                                || this.cmdk.open
                                || this.route != BrowseRoute::Overview
                            {
                                return;
                            }
                            this.overview.done_sources += 1;
                            match res {
                                Ok(Ok(page)) => {
                                    for sec in page.sections {
                                        for item in sec.items {
                                            this.overview.remote_hits.push(
                                                CmdKSearchHit::RemoteGeneric {
                                                    plugin_id: pid.clone(),
                                                    plugin_name: pname.clone(),
                                                    account_id: acc_id.clone(),
                                                    item,
                                                },
                                            );
                                        }
                                    }
                                }
                                Ok(Err(err)) => {
                                    this.overview.failed_sources.push(FailedSearchSource {
                                        plugin_id: pid,
                                        plugin_name: pname,
                                        message: i18n::error(&err),
                                        can_login,
                                    });
                                }
                                Err(join_err) => {
                                    this.overview.failed_sources.push(FailedSearchSource {
                                        plugin_id: pid,
                                        plugin_name: pname,
                                        message: join_err.to_string(),
                                        can_login,
                                    });
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                }
            });
        })
        .detach();
    }

    pub(super) fn collect_overview_hits(&self) -> Vec<CmdKSearchHit> {
        let q = self.overview.query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let scope_pid = self.overview.scope_plugin.as_deref();
        let mut out = Vec::new();
        for pin in &self.sidebar.pinned {
            if scope_pid.is_none_or(|pid| pid == pin.plugin_id)
                && (pin.title.to_lowercase().contains(&q)
                    || pin
                        .subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&q)))
            {
                out.push(CmdKSearchHit::Pinned(pin.clone()));
            }
        }
        for rec in &self.sidebar.recent {
            if scope_pid.is_none_or(|pid| pid == rec.plugin_id)
                && rec.title.to_lowercase().contains(&q)
            {
                out.push(CmdKSearchHit::Recent(rec.clone()));
            }
        }
        out.extend(self.overview.remote_hits.iter().cloned());
        out
    }

    pub(super) fn overview_hit_source_key(hit: &CmdKSearchHit) -> &str {
        match hit {
            CmdKSearchHit::RemoteGeneric { plugin_id, .. } => plugin_id.as_str(),
            CmdKSearchHit::RemoteVideo(_) => "__video__",
            CmdKSearchHit::RemoteTorrent(_) => "__torrent__",
            CmdKSearchHit::Pinned(_)
            | CmdKSearchHit::Account(_)
            | CmdKSearchHit::Recent(_)
            | CmdKSearchHit::StageStorageDir { .. }
            | CmdKSearchHit::StageStorageFile { .. } => "__local__",
        }
    }

    pub(super) fn collect_filtered_overview_hits(&self) -> Vec<CmdKSearchHit> {
        let all = self.collect_overview_hits();
        let Some(filter_key) = self.overview.result_source_filter.as_deref() else {
            return all;
        };
        let filtered: Vec<CmdKSearchHit> = all
            .iter()
            .filter(|hit| Self::overview_hit_source_key(hit) == filter_key)
            .cloned()
            .collect();
        if filtered.is_empty() { all } else { filtered }
    }

    fn confirm_overview_primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(url) = parse_single_http_url(&self.overview.query) {
            self.trigger_overview_url_inspect(url.to_owned(), window, cx);
            return;
        }
        let hits = self.collect_filtered_overview_hits();
        if let Some(first) = hits
            .get(self.overview.focused_hit.min(hits.len().saturating_sub(1)))
            .cloned()
        {
            self.activate_cmdk_hit(first, window, cx);
        }
    }

    pub(super) fn set_plugin_search_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.suppress_plugin_search_change = true;
        let val = text.to_owned();
        self.plugin_search_query = val.clone();
        self.plugin_search_input.update(cx, |inp, cx| {
            inp.set_value(val, window, cx);
        });
        self.suppress_plugin_search_change = false;
    }

    pub(super) fn clear_plugin_search_query(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_plugin_search_async();
        self.set_plugin_search_text("", window, cx);
        self.plugin_search_input
            .update(cx, |inp, cx| inp.focus(window, cx));
        cx.notify();
    }

    pub(super) fn on_plugin_search_changed(
        &mut self,
        next_query: String,
        immediate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.plugin_search_query = next_query.clone();
        let BrowseRoute::Plugin { plugin_id } = &self.route else {
            return;
        };
        let pid = plugin_id.clone();

        if let Some(url) = parse_single_http_url(&next_query) {
            let url_owned = url.to_owned();
            self.plugin_search_seq = self.plugin_search_seq.wrapping_add(1);
            let seq = self.plugin_search_seq;
            let pname = self.plugin_display_name(&pid);
            let req_seq = self.alloc_seq();
            let valid_acc = self.valid_plugin_account(
                &pid,
                self.active_accounts.get(&pid).map(String::as_str),
                cx,
            );
            let prev_stage = match self.plugin_url_loading.take() {
                Some((loading_req_seq, prev))
                    if self.stage_dataset.as_ref().is_some_and(|ds| {
                        ds.request_seq == loading_req_seq
                            && matches!(ds.body, DatasetBody::Loading { .. })
                    }) =>
                {
                    prev
                }
                _ => self.stage_dataset.take(),
            };
            self.plugin_url_loading = Some((req_seq, prev_stage));
            self.stage_dataset = Some(DatasetState::new_loading(
                DatasetOrigin {
                    request_seq: req_seq,
                    plugin_id: pid.clone(),
                    plugin_name: pname,
                    account_id: valid_acc,
                    account_label: None,
                },
                url_owned.clone(),
            ));
            let service = self.tasks.read(cx).service().clone();
            let pid_pref = pid.clone();
            let pid_guard = pid;
            let u1 = url_owned.clone();
            cx.spawn_in(window, async move |this, cx| {
                let mut res = service.inspect_paste(&u1, Some(pid_pref)).await;
                if matches!(res, Ok(Err(_))) {
                    res = service.inspect_paste(&url_owned, None).await;
                }
                let _gone = this.update_in(cx, move |this, window, cx| {
                    if this.plugin_search_seq != seq
                        || !this.browse_visible
                        || this.cmdk.open
                        || this.route
                            != (BrowseRoute::Plugin {
                                plugin_id: pid_guard,
                            })
                        || this
                            .stage_dataset
                            .as_ref()
                            .is_none_or(|ds| ds.request_seq != req_seq)
                    {
                        return;
                    }
                    this.plugin_url_loading = None;
                    match res {
                        Ok(Ok(resolution)) => {
                            this.apply_browse_paste_resolution(
                                url_owned, resolution, false, window, cx,
                            );
                        }
                        Ok(Err(err)) => {
                            if let Some(ds) = &mut this.stage_dataset {
                                ds.body = DatasetBody::Error {
                                    title: url_owned,
                                    message: i18n::error(&err),
                                    account_required: is_auth_error(&err),
                                };
                            }
                        }
                        Err(join_err) => {
                            if let Some(ds) = &mut this.stage_dataset {
                                ds.body = DatasetBody::Error {
                                    title: url_owned,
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
            return;
        }

        let trimmed = next_query.trim().to_owned();
        self.invalidate_plugin_search_async();
        let seq = self.plugin_search_seq;
        if trimmed.is_empty() {
            cx.notify();
            return;
        }

        if immediate {
            self.run_plugin_generic_search(pid, trimmed, None, window, cx);
            return;
        }

        let pid_guard = pid.clone();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;
            let _gone = this.update_in(cx, move |this, window, cx| {
                if this.plugin_search_seq != seq
                    || !this.browse_visible
                    || this.cmdk.open
                    || this.route
                        != (BrowseRoute::Plugin {
                            plugin_id: pid_guard,
                        })
                {
                    return;
                }
                this.run_plugin_generic_search(pid, trimmed, None, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn run_plugin_generic_search(
        &mut self,
        plugin_id: String,
        query: String,
        override_filters: Option<BTreeMap<String, serde_json::Value>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.invalidate_plugin_search_async();
        let service = self.tasks.read(cx).service().clone();
        let Some(src) = collect_searchable_sources(&service, Some(&plugin_id))
            .into_iter()
            .next()
        else {
            return;
        };
        let filters = override_filters.unwrap_or_else(|| {
            self.last_plugin_search
                .get(&plugin_id)
                .map(|(_, f)| f.clone())
                .unwrap_or(src.filters)
        });
        let account_id = self
            .valid_plugin_account(
                &plugin_id,
                self.active_accounts.get(&plugin_id).map(String::as_str),
                cx,
            )
            .or(src.account_id);

        self.last_plugin_search
            .insert(plugin_id.clone(), (trimmed.clone(), filters.clone()));
        self.set_plugin_search_text(&trimmed, window, cx);
        self.reset_filter_input_for(DatasetHost::PlacesStage, window, cx);
        self.selection = None;

        let req_seq = self.alloc_seq();
        let origin = DatasetOrigin {
            request_seq: req_seq,
            plugin_id: plugin_id.clone(),
            plugin_name: src.plugin_name.clone(),
            account_id: account_id.clone(),
            account_label: None,
        };
        let loading_title = tr_format!("搜索：{trimmed}", "搜尋：{trimmed}", "Search: {trimmed}");
        self.stage_dataset = Some(DatasetState::new_loading(
            origin.clone(),
            loading_title.clone(),
        ));

        let q_send = trimmed.clone();
        let f_send = filters.clone();
        let handle = service.generic_search(&plugin_id, account_id, q_send, f_send, None);
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _gone = this.update(cx, move |this, cx| {
                if this
                    .stage_dataset
                    .as_ref()
                    .is_none_or(|ds| ds.request_seq != req_seq)
                {
                    return;
                }
                match res {
                    Ok(Ok(page)) => {
                        this.stage_dataset = Some(DatasetState::from_generic_search_page(
                            origin, trimmed, filters, page,
                        ));
                    }
                    Ok(Err(err)) => {
                        if let Some(ds) = &mut this.stage_dataset {
                            ds.body = DatasetBody::Error {
                                title: loading_title,
                                message: i18n::error(&err),
                                account_required: is_auth_error(&err),
                            };
                        }
                    }
                    Err(join_err) => {
                        if let Some(ds) = &mut this.stage_dataset {
                            ds.body = DatasetBody::Error {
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
}

struct SearchableSource {
    plugin_id: String,
    plugin_name: String,
    account_id: Option<String>,
    filters: BTreeMap<String, serde_json::Value>,
    can_login: bool,
}

fn collect_searchable_sources(
    service: &solen_app::Service,
    only_plugin: Option<&str>,
) -> Vec<SearchableSource> {
    service
        .plugins()
        .into_iter()
        .filter(|info| {
            info.enabled
                && matches!(info.state, solen_app::PluginState::Ready)
                && only_plugin.is_none_or(|target| info.id == target)
        })
        .filter_map(|info| {
            let search_spec = info
                .provides
                .as_ref()
                .and_then(|p| p.generic.as_ref())
                .and_then(|g| g.search.as_ref())?;
            let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();
            let can_login = info.ops.contains(&solen_app::plugin::Op::Login);
            let default_account = info
                .accounts
                .iter()
                .find(|a| a.is_default && a.state == solen_app::PluginAccountState::Active)
                .or_else(|| {
                    info.accounts
                        .iter()
                        .find(|a| a.state == solen_app::PluginAccountState::Active)
                })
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
                can_login,
            })
        })
        .collect()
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

/// 从插件清单声明的 `hosts` 中提取用于内置浏览器登录的公开主机列表（非 `api.` 主机优先）。
pub(super) fn plugin_web_hosts(hosts: &[solen_app::plugin::HostPattern]) -> Vec<String> {
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    let mut seen = BTreeSet::new();
    for pat in hosts {
        let host = match pat {
            solen_app::plugin::HostPattern::Exact(h)
            | solen_app::plugin::HostPattern::Subdomains(h) => h.as_str(),
        };
        if !seen.insert(host) {
            continue;
        }
        if host.starts_with("api.") {
            secondary.push(host.to_owned());
        } else {
            primary.push(host.to_owned());
        }
    }
    primary.extend(secondary);
    primary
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
}
