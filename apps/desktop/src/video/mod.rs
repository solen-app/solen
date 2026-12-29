//! 原生「影视（`provides.video`）」功能区与「影视 / 磁力（`provides.torrent`）」同构多源实例管理器。
//!
//! 严格遵循零内置预设站点边界：主程序不硬编码、不指向任何第三方影视或磁力站点域名，
//! 一切内容均由用户安装的协议第 3 版插件及自配实例驱动。

mod detail;
mod instances_modal;
mod sidebar;
mod wall;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::InputState;
use gpui_kit::{AppContext as _, Context, Entity, EventEmitter, Subscription, Window};
use solen_app::plugin::{TorrentFileEntry, UiField, VideoBrowseQuery, VideoCategoryKind};
use solen_app::{
    BatchImportFormat, BatchImportPreview, FollowedWork, InstanceContractKind, MergedTorrentItem,
    MergedVideoWork, MergedWorkDetail, NewIsolatedFavorite, NewPluginInstance, PluginInfo,
    PluginInstance, PluginState, SourceQueryStatus, TaskId, UpdatePluginInstance,
};

use crate::i18n;
use crate::tasks::{Tasks, TasksEvent};

/// `VideoState` 向主窗口 `Shell` 发出的协同事件。
#[derive(Debug, Clone)]
pub enum VideoEvent {
    /// 打开插件管理页（供用户安装或管理协议 3 影视/磁力适配器插件）。
    OpenPlugins,
    /// 在主窗口底部发送非阻断提示消息。
    Tell(String),
    /// 选中下载队列中的指定任务（如从影视/磁力发起下载或边下边播后）。
    RevealTask(TaskId),
    /// 为指定刚入队的任务启动边下边播。
    StartStreamTask { task_id: TaskId, title: String },
}

/// 影视左栏分类筛选。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum VideoCategoryFilter {
    #[default]
    All,
    Kind(VideoCategoryKind),
    Follow,
}

/// 作品详情页同框双 Tab。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkDetailTab {
    #[default]
    Online,
    Magnet,
}

/// 影视海报墙排序方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoWallSort {
    #[default]
    Latest,
    Rating,
    Sources,
}

impl VideoWallSort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Latest => tr!("最近更新", "最近更新", "Latest"),
            Self::Rating => tr!("评分最高", "評分最高", "Top rated"),
            Self::Sources => tr!("多源优先", "多源優先", "Most sources"),
        }
    }

    pub fn api_code(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Rating => "rating",
            Self::Sources => "hot",
        }
    }
}

/// 作品详情页内的自动关联磁力源状态。
#[derive(Debug, Clone, Default)]
pub struct WorkMagnetState {
    pub loading: bool,
    pub items: Vec<MergedTorrentItem>,
    pub statuses: Vec<SourceQueryStatus>,
    pub error: Option<String>,
    pub expanded_files: BTreeMap<String, Vec<TorrentFileEntry>>,
    pub loading_files_hash: Option<String>,
    pub spec_filter: Option<String>,
}

/// 同构多源实例管理弹窗状态（`video` 与 `torrent` 100% 复用）。
pub struct InstancesModalState {
    pub open: bool,
    pub tab: InstanceContractKind,
    pub selected_plugin_id: Option<String>,
    pub batch_open: bool,
    pub batch_input: Entity<InputState>,
    pub batch_probing: bool,
    pub batch_preview: Option<BatchImportPreview>,
    pub batch_error: Option<String>,
    pub single_open: bool,
    pub single_name_input: Entity<InputState>,
    pub single_url_input: Entity<InputState>,
    pub single_key_input: Entity<InputState>,
    pub single_is_adult: bool,
    pub single_error: Option<String>,
    pub probing_all: bool,
    pub probe_feedback: Option<String>,
}

/// 影视功能区与同构多源实例管理器的实体状态。
pub struct VideoState {
    tasks: Entity<Tasks>,
    pub(super) video_instances: Vec<PluginInstance>,
    pub(super) torrent_instances: Vec<PluginInstance>,
    pub(super) followed_works: Vec<FollowedWork>,
    pub(super) category_filter: VideoCategoryFilter,
    pub(super) source_filter: Option<String>,
    pub(super) sort: VideoWallSort,
    pub(super) wall_loading: bool,
    pub(super) wall_works: Vec<MergedVideoWork>,
    pub(super) wall_statuses: Vec<SourceQueryStatus>,
    pub(super) wall_error: Option<String>,
    pub(super) circuit_dismissed: bool,
    pub(super) active_work: Option<MergedVideoWork>,
    pub(super) detail_loading: bool,
    pub(super) detail_data: Option<MergedWorkDetail>,
    pub(super) detail_error: Option<String>,
    pub(super) work_tab: WorkDetailTab,
    pub(super) active_source_instance_id: Option<String>,
    pub(super) active_line_id: Option<String>,
    pub(super) selected_episodes: BTreeSet<String>,
    pub(super) magnet_state: WorkMagnetState,
    pub(super) modal: InstancesModalState,
    wall_req_seq: u64,
    detail_req_seq: u64,
    magnet_req_seq: u64,
    batch_req_seq: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<VideoEvent> for VideoState {}

pub(super) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl VideoState {
    pub fn new(tasks: Entity<Tasks>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let batch_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "每行粘贴一条接口地址（可选 名称|地址），或粘贴 JSON 数组…",
                    "每行貼上一條介面位址（可選 名稱|位址），或貼上 JSON 陣列…",
                    "Paste one endpoint URL per line (or Name|URL), or a JSON array…"
                )
            })
        });
        let single_name_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "站点显示名（留空自动识别）",
                    "站點顯示名（留空自動識別）",
                    "Display name (optional)"
                )
            })
        });
        let single_url_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "https:// 接口地址",
                    "https:// 介面位址",
                    "https:// endpoint URL"
                )
            })
        });
        let single_key_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "API Key / 令牌（可选，绝不写入日志）",
                    "API Key / 權杖（可選，絕不寫入日誌）",
                    "API Key / Token (optional)"
                )
            })
            .masked(true)
        });

        let sub = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, _window, cx| match event {
                TasksEvent::PluginsChanged | TasksEvent::VideoStateChanged => {
                    this.reload_local_state(cx);
                }
                _ => {}
            },
        );

        let mut state = Self {
            tasks,
            video_instances: Vec::new(),
            torrent_instances: Vec::new(),
            followed_works: Vec::new(),
            category_filter: VideoCategoryFilter::All,
            source_filter: None,
            sort: VideoWallSort::Latest,
            wall_loading: false,
            wall_works: Vec::new(),
            wall_statuses: Vec::new(),
            wall_error: None,
            circuit_dismissed: false,
            active_work: None,
            detail_loading: false,
            detail_data: None,
            detail_error: None,
            work_tab: WorkDetailTab::Online,
            active_source_instance_id: None,
            active_line_id: None,
            selected_episodes: BTreeSet::new(),
            magnet_state: WorkMagnetState::default(),
            modal: InstancesModalState {
                open: false,
                tab: InstanceContractKind::Video,
                selected_plugin_id: None,
                batch_open: false,
                batch_input,
                batch_probing: false,
                batch_preview: None,
                batch_error: None,
                single_open: false,
                single_name_input,
                single_url_input,
                single_key_input,
                single_is_adult: false,
                single_error: None,
                probing_all: false,
                probe_feedback: None,
            },
            wall_req_seq: 0,
            detail_req_seq: 0,
            magnet_req_seq: 0,
            batch_req_seq: 0,
            _subscriptions: vec![sub],
        };
        state.reload_local_state(cx);
        state
    }

    /// 刷新本地存储中的实例列表与追更列表。
    pub fn reload_local_state(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        if let Ok(list) = service.list_plugin_instances(Some(InstanceContractKind::Video)) {
            self.video_instances = list;
        }
        if let Ok(list) = service.list_plugin_instances(Some(InstanceContractKind::Torrent)) {
            self.torrent_instances = list;
        }
        if let Ok(list) = service.list_followed_works() {
            self.followed_works = list;
        }
        let followed_keys: BTreeSet<&str> = self
            .followed_works
            .iter()
            .map(|f| f.merge_key.as_str())
            .collect();
        for w in &mut self.wall_works {
            w.is_following = followed_keys.contains(w.merge_key.as_str());
        }
        if let Some(w) = &mut self.active_work {
            w.is_following = followed_keys.contains(w.merge_key.as_str());
        }
        if let Some(d) = &mut self.detail_data {
            d.work.is_following = followed_keys.contains(d.work.merge_key.as_str());
        }
        cx.notify();
    }

    /// 是否有追更新集提醒（供左栏顶冠 `影视` 标签显示微点）。
    pub fn has_follow_updates(&self) -> bool {
        self.followed_works.iter().any(|w| w.new_episodes_count > 0)
    }

    pub fn is_instances_modal_open(&self) -> bool {
        self.modal.open
    }

    pub fn any_input_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        if !self.modal.open {
            return false;
        }
        use gpui_kit::Focusable as _;
        self.modal
            .batch_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
            || self
                .modal
                .single_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .modal
                .single_url_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .modal
                .single_key_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    /// 进入影视功能区时按需拉取分类与海报墙数据。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        self.reload_local_state(cx);
        if self.has_configured_video_sources(cx) && self.wall_works.is_empty() && !self.wall_loading
        {
            self.refresh_wall(cx);
        }
    }

    /// 列出已启用且声明了指定契约（`video` 或 `torrent`）的插件列表。
    pub(super) fn contract_plugins(
        &self,
        contract: InstanceContractKind,
        cx: &gpui_kit::App,
    ) -> Vec<PluginInfo> {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .filter(|info| {
                info.enabled
                    && !matches!(info.state, PluginState::Broken(_))
                    && info.provides.as_ref().is_some_and(|p| match contract {
                        InstanceContractKind::Video => p.video.is_some(),
                        InstanceContractKind::Torrent => p.torrent.is_some(),
                    })
            })
            .collect()
    }

    /// 判断本机是否已配置至少一个可用的影视源（含已启用非成人实例或免实例直连影视插件）。
    pub(super) fn has_configured_video_sources(&self, cx: &gpui_kit::App) -> bool {
        let plugins = self.contract_plugins(InstanceContractKind::Video, cx);
        if plugins.is_empty() {
            return false;
        }
        let has_stateless_direct = plugins.iter().any(|p| {
            p.provides
                .as_ref()
                .and_then(|pr| pr.video.as_ref())
                .is_some_and(|v| v.instances.is_none())
        });
        if has_stateless_direct {
            return true;
        }
        self.video_instances
            .iter()
            .any(|inst| inst.enabled && !inst.is_adult)
    }

    /// 判断本机是否已配置至少一个可用的磁力源。
    pub(super) fn has_configured_torrent_sources(&self, cx: &gpui_kit::App) -> bool {
        let plugins = self.contract_plugins(InstanceContractKind::Torrent, cx);
        if plugins.is_empty() {
            return false;
        }
        let has_direct = plugins.iter().any(|p| {
            p.provides
                .as_ref()
                .and_then(|pr| pr.torrent.as_ref())
                .is_some_and(|t| t.instances.is_none())
        });
        if has_direct {
            return true;
        }
        self.torrent_instances
            .iter()
            .any(|inst| inst.enabled && !inst.is_adult)
    }

    pub fn open_instances_modal(
        &mut self,
        tab: InstanceContractKind,
        open_batch: bool,
        cx: &mut Context<Self>,
    ) {
        self.reload_local_state(cx);
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.modal.open = true;
        self.modal.tab = tab;
        self.modal.batch_open = open_batch;
        self.modal.batch_probing = false;
        self.modal.batch_preview = None;
        self.modal.batch_error = None;
        self.modal.single_error = None;
        self.modal.probe_feedback = None;
        let plugins = self.contract_plugins(tab, cx);
        self.modal.selected_plugin_id = plugins.first().map(|p| p.id.clone());
        cx.notify();
    }

    pub(super) fn select_modal_plugin(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.modal.selected_plugin_id.as_deref() == Some(plugin_id.as_str()) {
            return;
        }
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.modal.selected_plugin_id = Some(plugin_id);
        self.modal.batch_probing = false;
        self.modal.batch_preview = None;
        self.modal.batch_error = None;
        self.modal.single_error = None;
        cx.notify();
    }

    pub fn close_instances_modal(&mut self, cx: &mut Context<Self>) {
        if self.modal.open {
            self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
            self.modal.open = false;
            self.modal.batch_probing = false;
            cx.notify();
        }
    }

    pub fn select_category(&mut self, filter: VideoCategoryFilter, cx: &mut Context<Self>) {
        self.category_filter = filter;
        self.detail_req_seq = self.detail_req_seq.wrapping_add(1);
        self.magnet_req_seq = self.magnet_req_seq.wrapping_add(1);
        self.active_work = None;
        self.detail_loading = false;
        self.detail_data = None;
        self.detail_error = None;
        self.magnet_state = WorkMagnetState::default();
        if self.has_configured_video_sources(cx)
            && !matches!(self.category_filter, VideoCategoryFilter::Follow)
        {
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    pub fn set_source_filter(&mut self, instance_id: Option<String>, cx: &mut Context<Self>) {
        self.source_filter = instance_id;
        self.refresh_wall(cx);
    }

    pub fn set_sort(&mut self, sort: VideoWallSort, cx: &mut Context<Self>) {
        self.sort = sort;
        self.refresh_wall(cx);
    }

    pub fn refresh_wall(&mut self, cx: &mut Context<Self>) {
        self.wall_req_seq = self.wall_req_seq.wrapping_add(1);
        let seq = self.wall_req_seq;
        self.wall_loading = true;
        self.wall_error = None;
        self.circuit_dismissed = false;

        let cat_param = match &self.category_filter {
            VideoCategoryFilter::All | VideoCategoryFilter::Follow => None,
            VideoCategoryFilter::Kind(k) => Some(
                match k {
                    VideoCategoryKind::Movie => "movie",
                    VideoCategoryKind::Series => "series",
                    VideoCategoryKind::Anime => "anime",
                    VideoCategoryKind::Doc => "doc",
                    VideoCategoryKind::Variety => "variety",
                    VideoCategoryKind::Other => "other",
                }
                .to_owned(),
            ),
        };
        let query = VideoBrowseQuery {
            category: cat_param,
            year: None,
            region: None,
            sort: Some(self.sort.api_code().to_owned()),
            cursor: None,
        };
        let service = self.tasks.read(cx).service().clone();
        let only_inst = self.source_filter.clone();
        let handle = service.video_browse(query, only_inst);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.wall_req_seq != seq {
                    return;
                }
                this.wall_loading = false;
                match res {
                    Ok(Ok(result)) => {
                        this.wall_works = result.works;
                        this.wall_statuses = result.statuses;
                        this.reload_local_state(cx);
                    }
                    Ok(Err(err)) => {
                        this.wall_error = Some(i18n::error(&err));
                    }
                    Err(err) => {
                        this.wall_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 打开指定影视作品的详情页，同时并发拉取跨源线路与自动关联高清磁力源。
    pub fn open_work(&mut self, work: MergedVideoWork, tab: WorkDetailTab, cx: &mut Context<Self>) {
        self.active_work = Some(work.clone());
        self.work_tab = tab;
        self.detail_loading = true;
        self.detail_data = None;
        self.detail_error = None;
        self.selected_episodes.clear();
        self.active_source_instance_id = work.sources.first().map(|s| s.instance_id.clone());
        self.active_line_id = None;
        self.magnet_state = WorkMagnetState::default();

        self.detail_req_seq = self.detail_req_seq.wrapping_add(1);
        let seq = self.detail_req_seq;
        let service = self.tasks.read(cx).service().clone();
        let handle = service.video_work_detail(work.clone());
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.detail_req_seq != seq {
                    return;
                }
                this.detail_loading = false;
                match res {
                    Ok(Ok(detail)) => {
                        // 默认选中首个有线路的健康来源
                        if let Some(first_ok) = detail
                            .source_groups
                            .iter()
                            .find(|g| !g.lines.is_empty() && !g.source.circuit_open)
                            .or_else(|| detail.source_groups.first())
                        {
                            this.active_source_instance_id =
                                Some(first_ok.source.instance_id.clone());
                            this.active_line_id = first_ok.lines.first().map(|l| l.id.clone());
                        }
                        this.active_work = Some(detail.work.clone());
                        this.detail_data = Some(detail);
                    }
                    Ok(Err(err)) => {
                        this.detail_error = Some(i18n::error(&err));
                    }
                    Err(err) => {
                        this.detail_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();

        // 若本机已配置磁力索引源，后台同步自动关联检索高清磁力源（按 infohash 去重）
        if self.has_configured_torrent_sources(cx) {
            self.load_work_magnets(work, cx);
        }
        cx.notify();
    }

    pub fn back_to_wall(&mut self, cx: &mut Context<Self>) {
        self.detail_req_seq = self.detail_req_seq.wrapping_add(1);
        self.magnet_req_seq = self.magnet_req_seq.wrapping_add(1);
        self.active_work = None;
        self.detail_loading = false;
        self.detail_data = None;
        self.detail_error = None;
        self.selected_episodes.clear();
        self.magnet_state = WorkMagnetState::default();
        cx.notify();
    }

    pub fn set_work_tab(&mut self, tab: WorkDetailTab, cx: &mut Context<Self>) {
        self.work_tab = tab;
        if tab == WorkDetailTab::Magnet
            && self.magnet_state.items.is_empty()
            && !self.magnet_state.loading
            && let Some(work) = self.active_work.clone()
            && self.has_configured_torrent_sources(cx)
        {
            self.load_work_magnets(work, cx);
        }
        cx.notify();
    }

    pub fn load_work_magnets(&mut self, work: MergedVideoWork, cx: &mut Context<Self>) {
        self.magnet_req_seq = self.magnet_req_seq.wrapping_add(1);
        let seq = self.magnet_req_seq;
        self.magnet_state.loading = true;
        self.magnet_state.error = None;
        let service = self.tasks.read(cx).service().clone();
        let handle = service.torrent_search_for_work(work);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.magnet_req_seq != seq {
                    return;
                }
                this.magnet_state.loading = false;
                match res {
                    Ok(Ok(agg)) => {
                        this.magnet_state.items = agg.torrents;
                        this.magnet_state.statuses = agg.statuses;
                    }
                    Ok(Err(err)) => {
                        this.magnet_state.error = Some(i18n::error(&err));
                    }
                    Err(err) => {
                        this.magnet_state.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn load_magnet_files(&mut self, item: MergedTorrentItem, cx: &mut Context<Self>) {
        let hash = item.infohash.clone();
        if self.magnet_state.expanded_files.contains_key(&hash) {
            self.magnet_state.expanded_files.remove(&hash);
            cx.notify();
            return;
        }
        let req_seq = self.magnet_req_seq;
        self.magnet_state.loading_files_hash = Some(hash.clone());
        let service = self.tasks.read(cx).service().clone();
        let handle = service.torrent_source_files(item);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.magnet_req_seq != req_seq || this.active_work.is_none() {
                    return;
                }
                if this.magnet_state.loading_files_hash.as_deref() == Some(hash.as_str()) {
                    this.magnet_state.loading_files_hash = None;
                }
                if let Ok(Ok(files_res)) = res {
                    this.magnet_state
                        .expanded_files
                        .insert(files_res.infohash, files_res.files);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn toggle_follow_active_work(&mut self, cx: &mut Context<Self>) {
        let Some(work) = self.active_work.clone() else {
            return;
        };
        let known_eps: Vec<String> = self
            .detail_data
            .as_ref()
            .map(|d| {
                d.source_groups
                    .iter()
                    .flat_map(|g| g.lines.first().into_iter())
                    .flat_map(|l| l.episodes.iter().map(|e| e.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let service = self.tasks.read(cx).service();
        match service.toggle_follow_work(&work, known_eps, false) {
            Ok(on) => {
                self.reload_local_state(cx);
                let msg = if on {
                    tr!(
                        "已开启追更：后续巡检到新集将自动提示",
                        "已開啟追更：後續巡檢到新集將自動提示",
                        "Following enabled: new episodes will be highlighted"
                    )
                    .to_owned()
                } else {
                    tr!("已取消追更", "已取消追更", "Unfollowed").to_owned()
                };
                cx.emit(VideoEvent::Tell(msg));
            }
            Err(err) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
        }
    }

    pub(super) fn toggle_favorite_active_work(&mut self, cx: &mut Context<Self>) {
        let Some(work) = self.active_work.clone() else {
            return;
        };
        let Some(first_src) = work.sources.first() else {
            return;
        };
        let service = self.tasks.read(cx).service();
        let res = service.toggle_isolated_favorite(NewIsolatedFavorite {
            contract: "video".to_owned(),
            plugin_id: first_src.plugin_id.clone(),
            instance_id: (!first_src.instance_id.is_empty()).then(|| first_src.instance_id.clone()),
            account_id: None,
            item_key: work.merge_key.clone(),
            title: work.title.clone(),
            subtitle: Some(first_src.instance_name.clone()),
            payload_json: serde_json::to_string(&work).unwrap_or_else(|_| "{}".to_owned()),
        });
        match res {
            Ok(Some(_)) => cx.emit(VideoEvent::Tell(
                tr!(
                    "已加入来源隔离收藏（不会自动下载）",
                    "已加入來源隔離收藏（不會自動下載）",
                    "Saved to source-isolated favorites"
                )
                .to_owned(),
            )),
            Ok(None) => cx.emit(VideoEvent::Tell(
                tr!("已从收藏移除", "已從收藏移除", "Removed from favorites").to_owned(),
            )),
            Err(err) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
        }
    }

    pub(super) fn split_active_work_merge(&mut self, cx: &mut Context<Self>) {
        let Some(work) = self.active_work.clone() else {
            return;
        };
        if work.sources.len() <= 1 {
            return;
        }
        let service = self.tasks.read(cx).service();
        match service.split_merged_video_work(&work.sources) {
            Ok(()) => {
                cx.emit(VideoEvent::Tell(
                    tr!(
                        "已记住拆开合并决定，后续将按单实例分别展示",
                        "已記住拆開合併決定，後續將按單實例分別顯示",
                        "Split remembered; sources will now appear separately"
                    )
                    .to_owned(),
                ));
                self.back_to_wall(cx);
                self.refresh_wall(cx);
            }
            Err(err) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
        }
    }

    pub(super) fn check_follow_updates_now(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        let handle = service.check_followed_works_updates(None);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                this.reload_local_state(cx);
                match res {
                    Ok(Ok(updates)) => {
                        let total_new: usize = updates.iter().map(|u| u.new_episodes.len()).sum();
                        let msg = if total_new > 0 {
                            tr_format!(
                                "追更巡检完成：发现 {total_new} 集新更新",
                                "追更巡檢完成：發現 {total_new} 集新更新",
                                "Follow check complete: {total_new} new episodes found"
                            )
                        } else {
                            tr!(
                                "追更巡检完成：暂无新集更新",
                                "追更巡檢完成：暫無新集更新",
                                "Follow check complete: no new episodes"
                            )
                            .to_owned()
                        };
                        cx.emit(VideoEvent::Tell(msg));
                    }
                    Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                    Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
                }
            });
        })
        .detach();
    }

    pub(super) fn enqueue_selected_episodes(&mut self, stream_first: bool, cx: &mut Context<Self>) {
        let Some(detail) = self.detail_data.clone() else {
            return;
        };
        let Some(inst_id) = self.active_source_instance_id.clone() else {
            return;
        };
        let Some(line_id) = self.active_line_id.clone() else {
            return;
        };
        let Some(line) = detail
            .source_groups
            .iter()
            .find(|g| g.source.instance_id == inst_id)
            .and_then(|g| g.lines.iter().find(|l| l.id == line_id))
        else {
            return;
        };

        let chosen: Vec<(String, String)> = if self.selected_episodes.is_empty() {
            line.episodes
                .first()
                .map(|e| vec![(e.id.clone(), e.name.clone())])
                .unwrap_or_default()
        } else {
            line.episodes
                .iter()
                .filter(|e| self.selected_episodes.contains(&e.id))
                .map(|e| (e.id.clone(), e.name.clone()))
                .collect()
        };
        if chosen.is_empty() {
            return;
        }
        let service = self.tasks.read(cx).service().clone();
        let work_title = detail.work.title.clone();
        for (idx, (ep_id, ep_name)) in chosen.into_iter().enumerate() {
            let service_i = service.clone();
            let detail_i = detail.clone();
            let inst_i = inst_id.clone();
            let line_i = line_id.clone();
            let title_i = format!("{work_title} - {ep_name}");
            let should_stream = stream_first && idx == 0;
            let handle =
                service_i.enqueue_video_episode(detail_i, inst_i, line_i, ep_id, ep_name, None);
            cx.spawn(async move |this, cx| {
                let res = handle.await;
                let _ = this.update(cx, move |_, cx| match res {
                    Ok(Ok((task_id, resolved))) => {
                        if let Some(prev) = resolved.switched_from {
                            cx.emit(VideoEvent::Tell(tr_format!(
                                "原线路 {prev} 不可用，已自动切换至 {} / {}",
                                "原線路 {prev} 不可用，已自動切換至 {} / {}",
                                "Auto-switched from {prev} to {} / {}",
                                resolved.instance_name,
                                resolved.line_name
                            )));
                        }
                        if should_stream {
                            cx.emit(VideoEvent::StartStreamTask {
                                task_id,
                                title: title_i,
                            });
                        } else {
                            cx.emit(VideoEvent::RevealTask(task_id));
                        }
                    }
                    Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                    Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
                });
            })
            .detach();
        }
    }

    pub(super) fn offload_magnet_item(&mut self, item: MergedTorrentItem, cx: &mut Context<Self>) {
        let title = item.name.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle = service.enqueue_merged_torrent(item, None, false);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| match res {
                Ok(Ok(task_id)) => {
                    this.tasks
                        .update(cx, |tasks, cx| tasks.offload(task_id, cx));
                    cx.emit(VideoEvent::RevealTask(task_id));
                }
                Ok(Err(err)) => cx.emit(VideoEvent::Tell(tr_format!(
                    "「{title}」无法转存云离线：{}",
                    "「{title}」無法轉存雲離線：{}",
                    "Could not offload “{title}”: {}",
                    i18n::error(&err)
                ))),
                Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
            });
        })
        .detach();
    }

    pub(super) fn enqueue_magnet_item(
        &mut self,
        item: MergedTorrentItem,
        sequential_for_stream: bool,
        cx: &mut Context<Self>,
    ) {
        let title = item.name.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle = service.enqueue_merged_torrent(item, None, sequential_for_stream);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |_, cx| match res {
                Ok(Ok(task_id)) => {
                    if sequential_for_stream {
                        cx.emit(VideoEvent::StartStreamTask { task_id, title });
                    } else {
                        cx.emit(VideoEvent::Tell(tr_format!(
                            "已将磁力任务加入下载队列：{title}",
                            "已將磁力任務加入下載佇列：{title}",
                            "Added magnet task to queue: {title}"
                        )));
                        cx.emit(VideoEvent::RevealTask(task_id));
                    }
                }
                Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
            });
        })
        .detach();
    }

    pub(super) fn run_batch_import_preview(&mut self, cx: &mut Context<Self>) {
        let raw = self.modal.batch_input.read(cx).value().to_string();
        let Some(pid) = self.modal.selected_plugin_id.clone() else {
            self.modal.batch_error = Some(
                tr!(
                    "请先安装并启用支持该契约的适配器插件",
                    "請先安裝並啟用支援該契約的適配器外掛",
                    "Install and enable a compatible adapter plugin first"
                )
                .to_owned(),
            );
            cx.notify();
            return;
        };
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        let seq = self.batch_req_seq;
        self.modal.batch_probing = true;
        self.modal.batch_error = None;
        self.modal.batch_preview = None;
        let contract = self.modal.tab;
        let service = self.tasks.read(cx).service().clone();
        let handle =
            service.preview_batch_import_instances(&pid, contract, &raw, BatchImportFormat::Auto);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.batch_req_seq != seq {
                    return;
                }
                this.modal.batch_probing = false;
                match res {
                    Ok(Ok(preview)) => {
                        this.modal.batch_preview = Some(preview);
                    }
                    Ok(Err(err)) => {
                        this.modal.batch_error = Some(i18n::error(&err));
                    }
                    Err(err) => {
                        this.modal.batch_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn confirm_batch_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = self.modal.batch_preview.take() else {
            return;
        };
        let service = self.tasks.read(cx).service();
        match service.commit_batch_import_instances(preview) {
            Ok(inserted) => {
                let count = inserted.len();
                self.modal
                    .batch_input
                    .update(cx, |st, cx| st.set_value(String::new(), window, cx));
                self.modal.batch_open = false;
                self.reload_local_state(cx);
                if self.modal.tab == InstanceContractKind::Video {
                    self.refresh_wall(cx);
                }
                cx.emit(VideoEvent::Tell(tr_format!(
                    "已写入 {count} 个通过探活的可用实例",
                    "已寫入 {count} 個通過探活的可用實例",
                    "Saved {count} verified instances"
                )));
            }
            Err(err) => {
                self.modal.batch_error = Some(i18n::error(&err));
            }
        }
        cx.notify();
    }

    pub(super) fn submit_single_instance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pid) = self.modal.selected_plugin_id.clone() else {
            self.modal.single_error = Some(
                tr!(
                    "请先安装并启用支持该契约的适配器插件",
                    "請先安裝並啟用支援該契約的適配器外掛",
                    "Install and enable a compatible adapter plugin first"
                )
                .to_owned(),
            );
            cx.notify();
            return;
        };
        let url_text = self
            .modal
            .single_url_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if url_text.is_empty() {
            self.modal.single_error = Some(
                tr!(
                    "请填写接口地址",
                    "請填寫介面位址",
                    "Endpoint URL is required"
                )
                .to_owned(),
            );
            cx.notify();
            return;
        }
        let name_text = self
            .modal
            .single_name_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let key_text = self
            .modal
            .single_key_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let display_name = if name_text.is_empty() {
            solen_app::default_display_name_from_url(&url_text)
        } else {
            name_text
        };

        // 按插件声明的第一个文本字段键填入 URL，按声明的密码/key 字段填入可选 API Key
        let plugins = self.contract_plugins(self.modal.tab, cx);
        let spec = plugins
            .iter()
            .find(|p| p.id == pid)
            .and_then(|p| p.provides.as_ref())
            .and_then(|pr| match self.modal.tab {
                InstanceContractKind::Video => pr.video.as_ref().and_then(|v| v.instances.as_ref()),
                InstanceContractKind::Torrent => {
                    pr.torrent.as_ref().and_then(|t| t.instances.as_ref())
                }
            });
        let primary_key = solen_app::primary_text_field_key(spec);
        let mut fields = BTreeMap::new();
        fields.insert(primary_key, serde_json::Value::String(url_text));
        if !key_text.is_empty() {
            let secret_key = spec
                .and_then(|s| {
                    s.fields.iter().find_map(|f| match f {
                        UiField::Password { key, .. } => Some(key.clone()),
                        UiField::Text { key, .. } if solen_app::is_sensitive_field_key(key) => {
                            Some(key.clone())
                        }
                        _ => None,
                    })
                })
                .unwrap_or_else(|| "api_key".to_owned());
            fields.insert(secret_key, serde_json::Value::String(key_text));
        }

        let service = self.tasks.read(cx).service();
        match service.add_plugin_instance(NewPluginInstance {
            plugin_id: pid,
            contract: self.modal.tab,
            name: display_name,
            fields,
            enabled: true,
            is_adult: self.modal.single_is_adult,
        }) {
            Ok(_) => {
                self.modal
                    .single_name_input
                    .update(cx, |st, cx| st.set_value(String::new(), window, cx));
                self.modal
                    .single_url_input
                    .update(cx, |st, cx| st.set_value(String::new(), window, cx));
                self.modal
                    .single_key_input
                    .update(cx, |st, cx| st.set_value(String::new(), window, cx));
                self.modal.single_is_adult = false;
                self.modal.single_open = false;
                self.modal.single_error = None;
                self.reload_local_state(cx);
                if self.modal.tab == InstanceContractKind::Video {
                    self.refresh_wall(cx);
                }
            }
            Err(err) => {
                self.modal.single_error = Some(i18n::error(&err));
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_instance_enabled(
        &mut self,
        id: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.update_plugin_instance(UpdatePluginInstance {
            id,
            name: None,
            fields: None,
            enabled: Some(enabled),
            is_adult: None,
        }) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            self.reload_local_state(cx);
        }
    }

    pub(super) fn reset_instance_circuit(&mut self, id: String, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.reset_plugin_instance_circuit(&id) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            self.reload_local_state(cx);
            cx.emit(VideoEvent::Tell(
                tr!(
                    "已重置该实例的熔断冷却",
                    "已重設該實例的熔斷冷卻",
                    "Circuit breaker reset"
                )
                .to_owned(),
            ));
        }
    }

    pub(super) fn delete_instance(&mut self, id: String, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.delete_plugin_instance(&id) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            self.reload_local_state(cx);
        }
    }

    pub(super) fn probe_all_instances(&mut self, cx: &mut Context<Self>) {
        self.modal.probing_all = true;
        self.modal.probe_feedback = None;
        let service = self.tasks.read(cx).service().clone();
        let handle = service.probe_plugin_instances(None);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                this.modal.probing_all = false;
                this.reload_local_state(cx);
                match res {
                    Ok(Ok(statuses)) => {
                        let ok_cnt = statuses
                            .iter()
                            .filter(|s| matches!(s.state, solen_app::SourceQueryState::Ok { .. }))
                            .count();
                        let fail_cnt = statuses.len().saturating_sub(ok_cnt);
                        this.modal.probe_feedback = Some(tr_format!(
                            "探活完成：{ok_cnt} 个正常 · {fail_cnt} 个超时或异常",
                            "探活完成：{ok_cnt} 個正常 · {fail_cnt} 個逾時或異常",
                            "Probe complete: {ok_cnt} healthy · {fail_cnt} failed"
                        ));
                    }
                    Ok(Err(err)) => {
                        this.modal.probe_feedback = Some(i18n::error(&err));
                    }
                    Err(err) => {
                        this.modal.probe_feedback = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 供控制协议自动化切换实例弹窗或详情状态。
    pub fn apply_control_video_state(
        &mut self,
        instances_modal: Option<bool>,
        instances_tab: Option<&str>,
        work_tab: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = instances_tab {
            self.modal.tab = if tab == "torrent" {
                InstanceContractKind::Torrent
            } else {
                InstanceContractKind::Video
            };
        }
        if let Some(open) = instances_modal {
            if open {
                self.open_instances_modal(self.modal.tab, true, cx);
            } else {
                self.close_instances_modal(cx);
            }
        }
        if let Some(wt) = work_tab {
            if wt == "wall" {
                self.back_to_wall(cx);
            } else {
                let target_tab = if wt == "magnet" {
                    WorkDetailTab::Magnet
                } else {
                    WorkDetailTab::Online
                };
                if self.active_work.is_none() {
                    if let Some(first) = self.wall_works.first().cloned() {
                        self.open_work(first, target_tab, cx);
                    } else {
                        self.work_tab = target_tab;
                    }
                } else {
                    self.work_tab = target_tab;
                }
            }
        }
        cx.notify();
    }
}
