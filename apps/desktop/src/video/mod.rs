//! 方向 A · 自适应剧场导轨影视功能区（`provides.video`）与同构片源管理（`video` / `torrent`）。
//!
//! 严格遵循零内置预设站点边界与 100% 片源动态驱动原则：
//! - 一二级分类树与地区/年份/排序筛选框完全由已启用片源实例动态决定，绝不硬编码假分类或无效下拉框；
//! - 点击主播放按钮或分集直接经故障转移解析并唤起内置无边框 `mpv` 在线秒播；
//! - 单集缓存与多集批量下载经底部磨砂结算坞静默入队，绝不粗暴将用户踢离影视页。

mod detail;
mod instances_modal;
mod wall;

pub use wall::VideoStageProps;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, Focusable as _, PathPromptOptions,
    Subscription, Task as GpuiTask, Window,
};
use solen_app::plugin::{TorrentFileEntry, UiField, VideoBrowseQuery, VideoCategoryKind};
use solen_app::{
    BatchImportFormat, BatchImportPreview, FollowedWork, InstanceCatalogMeta, InstanceContractKind,
    MergedTorrentItem, MergedVideoWork, MergedWorkDetail, NewPluginInstance, PluginInfo,
    PluginInstance, PluginState, SourceQueryStatus, TaskId, UpdatePluginInstance, VideoCatalogTree,
    build_catalog_tree, video_category_kind_code,
};

use crate::i18n;
use crate::tasks::{Tasks, TasksEvent};

/// `VideoState` 向主窗口 `Shell` 发出的协同事件。
#[derive(Debug, Clone)]
pub enum VideoEvent {
    /// 打开插件管理页（供用户安装或管理连接器插件）。
    OpenPlugins,
    /// 在主窗口底部发送非阻断提示消息。
    Tell(String),
    /// 直接唤起内置无边框 `mpv` 播放窗在线秒播远端流（绝不踢离当前影视页）。
    PlayRemoteEpisode {
        stream_key: String,
        title: String,
        url: String,
        headers: Vec<(String, String)>,
    },
    /// 静默入队完成后的底部轻提示（任务队列徽章实时更新，绝不跳转离开影视页）。
    QueuedSilently(String),
    /// 磁力资源开启边下边播（顺序下载）。
    StartStreamTask { task_id: TaskId, title: String },
}

/// 作品详情页同框双 Tab。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkDetailTab {
    #[default]
    Online,
    Magnet,
}

/// 影视海报墙右侧动态筛选器浮动下拉菜单标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFilterMenu {
    Region,
    Year,
    Sort,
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

/// 同构片源管理与真多行批量导入弹窗状态（`video` 与 `torrent` 100% 复用）。
pub struct InstancesModalState {
    pub open: bool,
    pub tab: InstanceContractKind,
    pub selected_plugin_id: Option<String>,
    pub batch_open: bool,
    pub batch_input: Entity<TextareaState>,
    pub batch_probing: bool,
    pub batch_preview: Option<BatchImportPreview>,
    pub batch_error: Option<String>,
    pub single_open: bool,
    /// 按所选插件 `instances.fields` 动态构建的单条文本/密码输入实体（key -> InputState）。
    pub single_text_inputs: BTreeMap<String, Entity<InputState>>,
    /// 按所选插件 `instances.fields` 动态构建的开关字段值（key -> bool）。
    pub single_toggle_values: BTreeMap<String, bool>,
    /// 当前单条表单已同步对应的 `(contract, plugin_id)`。
    pub single_fields_owner: Option<(InstanceContractKind, String)>,
    pub single_error: Option<String>,
    pub probing_all: bool,
    pub probe_feedback: Option<String>,
}

/// 影视功能区与同构片源管理器的实体状态。
pub struct VideoState {
    tasks: Entity<Tasks>,
    pub(super) video_instances: Vec<PluginInstance>,
    pub(super) torrent_instances: Vec<PluginInstance>,
    pub(super) followed_works: Vec<FollowedWork>,
    /// 按 `(plugin_id, instance_id)` 缓存的各健康影视源目录元数据。
    pub(super) catalog_metas: Vec<InstanceCatalogMeta>,
    /// 100% 由 `catalog_metas` 与当前片源选择动态生成的目录树与筛选器能力。
    pub(super) catalog_tree: VideoCatalogTree,
    /// 当前片源筛选：`None` = 全部片源聚合，`Some(inst_id)` = 指定单片源原生目录。
    pub(super) source_filter: Option<String>,
    pub(super) source_dropdown_open: bool,
    /// 当前选中的一级分类 ID（`"all"` / `"follow"` / 单源原生 id / `"kind:movie"` 等）。
    pub(super) active_primary_id: String,
    /// 当前选中的二级子分类 ID（`None` 表示该一级分类下的全部）。
    pub(super) active_sub_id: Option<String>,
    pub(super) active_region: Option<String>,
    pub(super) active_year: Option<String>,
    pub(super) active_sort: Option<String>,
    pub(super) open_filter_menu: Option<VideoFilterMenu>,

    /// 顶部可直接打字不丢焦点的页内即时搜索框与流式结果状态。
    pub(super) search_input: Entity<InputState>,
    pub(super) search_query: String,
    pub(super) search_loading: bool,
    pub(super) search_loading_more: bool,
    pub(super) search_works: Vec<MergedVideoWork>,
    pub(super) search_statuses: Vec<SourceQueryStatus>,
    pub(super) search_next_cursors: BTreeMap<String, String>,
    pub(super) search_has_more: bool,
    pub(super) search_magnets: Vec<MergedTorrentItem>,
    pub(super) search_error: Option<String>,
    search_debounce: Option<GpuiTask<()>>,

    /// 海报墙列表、多源状态与完整分页续页游标。
    pub(super) wall_loading: bool,
    pub(super) wall_loading_more: bool,
    pub(super) wall_works: Vec<MergedVideoWork>,
    pub(super) wall_statuses: Vec<SourceQueryStatus>,
    pub(super) wall_next_cursors: BTreeMap<String, String>,
    pub(super) wall_has_more: bool,
    pub(super) wall_error: Option<String>,
    pub(super) circuit_dismissed: bool,

    /// 作品详情页、在线秒播与批量静默下载状态。
    pub(super) active_work: Option<MergedVideoWork>,
    pub(super) detail_loading: bool,
    pub(super) detail_data: Option<MergedWorkDetail>,
    pub(super) detail_error: Option<String>,
    pub(super) work_tab: WorkDetailTab,
    pub(super) active_source_instance_id: Option<String>,
    pub(super) active_line_id: Option<String>,
    pub(super) batch_mode: bool,
    pub(super) selected_episodes: BTreeSet<String>,
    pub(super) queued_episodes: BTreeSet<String>,
    pub(super) resolving_episode_key: Option<String>,
    pub(super) batch_folder: Option<PathBuf>,
    pub(super) magnet_state: WorkMagnetState,

    pub(super) modal: InstancesModalState,
    catalog_req_seq: u64,
    wall_req_seq: u64,
    search_req_seq: u64,
    detail_req_seq: u64,
    magnet_req_seq: u64,
    play_req_seq: u64,
    batch_req_seq: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<VideoEvent> for VideoState {}

pub(super) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// 将插件返回的作品类型（英文语义代码或片源原生分类名）规范本地化为面向用户的自然名称。
pub(crate) fn localize_kind_code(kind: &str) -> String {
    let trimmed = kind.trim();
    if trimmed.is_empty() {
        return tr!("影视", "影視", "Video").to_owned();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "movie" | "film" | "电影" | "電影" => tr!("电影", "電影", "Movie").to_owned(),
        "series" | "drama" | "tv" | "剧集" | "劇集" | "连续剧" | "連續劇" | "电视剧" | "電視劇" => {
            tr!("剧集", "劇集", "Series").to_owned()
        }
        "anime" | "animation" | "动漫" | "動漫" | "动画" | "動畫" => {
            tr!("动漫", "動漫", "Anime").to_owned()
        }
        "variety" | "综艺" | "綜藝" => tr!("综艺", "綜藝", "Variety").to_owned(),
        "doc" | "documentary" | "纪录片" | "紀錄片" | "纪录" | "紀錄" => {
            tr!("纪录片", "紀錄片", "Documentary").to_owned()
        }
        "other" | "video" | "vod" => tr!("影视", "影視", "Video").to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// 将 `VideoCategoryKind` 本地化为面向用户的一级分类标签。
pub(super) fn localize_category_kind(kind: VideoCategoryKind) -> &'static str {
    match video_category_kind_code(kind) {
        "movie" => tr!("电影", "電影", "Movies"),
        "series" => tr!("剧集", "劇集", "Series"),
        "anime" => tr!("动漫", "動漫", "Anime"),
        "variety" => tr!("综艺", "綜藝", "Variety"),
        "doc" => tr!("纪录片", "紀錄片", "Documentary"),
        _ => tr!("影视", "影視", "Video"),
    }
}

/// 构造用于识别正在内置秒播分集的稳定键。
pub(super) fn episode_stream_key(
    merge_key: &str,
    inst_id: &str,
    line_id: &str,
    ep_id: &str,
) -> String {
    format!("{merge_key}::{inst_id}::{line_id}::{ep_id}")
}

impl VideoState {
    pub fn new(tasks: Entity<Tasks>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "搜索片名、演员或 IMDb 编号…",
                    "搜尋片名、演員或 IMDb 編號…",
                    "Search titles, cast, or IMDb ID…"
                )
            })
        });

        let batch_input = cx.new(|cx| {
            let state = TextareaState::new(window, cx)
                .rows(6)
                .soft_wrap(true)
                .placeholder(tr!(
                    "每行粘贴一条片源地址（支持「名称 https://...」），或粘贴 JSON 清单",
                    "每行貼上一條片源位址（支援「名稱 https://...」），或貼上 JSON 清單",
                    "Paste one source URL per line (\"Name https://...\") or a JSON list"
                ));
            cx.observe_global_in::<i18n::LocaleChanged>(window, move |state, window, cx| {
                state.set_placeholder(
                    tr!(
                        "每行粘贴一条片源地址（支持「名称 https://...」），或粘贴 JSON 清单",
                        "每行貼上一條片源位址（支援「名稱 https://...」），或貼上 JSON 清單",
                        "Paste one source URL per line (\"Name https://...\") or a JSON list"
                    ),
                    window,
                    cx,
                );
            })
            .detach();
            state
        });

        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let next = input.read(cx).value().to_string();
                    this.on_inpage_search_changed(next, cx);
                }
                InputEvent::PressEnter { .. } => {
                    let next = input.read(cx).value().to_string();
                    this.search_query = next.clone();
                    this.search_debounce = None;
                    if !next.trim().is_empty() {
                        this.run_inpage_search(false, cx);
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {
                    cx.notify();
                }
            },
        );

        let tasks_sub = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, _window, cx| match event {
                TasksEvent::PluginsChanged | TasksEvent::VideoStateChanged => {
                    this.reload_local_state(cx);
                    if this.has_configured_video_sources(cx) {
                        if !this.catalog_metas.is_empty() || !this.wall_works.is_empty() {
                            this.refresh_catalog_metas(false, cx);
                        }
                    } else if !this.catalog_metas.is_empty() {
                        this.catalog_metas.clear();
                        this.rebuild_catalog_tree();
                    }
                }
                _ => {}
            },
        );

        let mut state = Self {
            tasks,
            video_instances: Vec::new(),
            torrent_instances: Vec::new(),
            followed_works: Vec::new(),
            catalog_metas: Vec::new(),
            catalog_tree: VideoCatalogTree::default(),
            source_filter: None,
            source_dropdown_open: false,
            active_primary_id: "all".to_owned(),
            active_sub_id: None,
            active_region: None,
            active_year: None,
            active_sort: None,
            open_filter_menu: None,
            search_input,
            search_query: String::new(),
            search_loading: false,
            search_loading_more: false,
            search_works: Vec::new(),
            search_statuses: Vec::new(),
            search_next_cursors: BTreeMap::new(),
            search_has_more: false,
            search_magnets: Vec::new(),
            search_error: None,
            search_debounce: None,
            wall_loading: false,
            wall_loading_more: false,
            wall_works: Vec::new(),
            wall_statuses: Vec::new(),
            wall_next_cursors: BTreeMap::new(),
            wall_has_more: false,
            wall_error: None,
            circuit_dismissed: false,
            active_work: None,
            detail_loading: false,
            detail_data: None,
            detail_error: None,
            work_tab: WorkDetailTab::Online,
            active_source_instance_id: None,
            active_line_id: None,
            batch_mode: false,
            selected_episodes: BTreeSet::new(),
            queued_episodes: BTreeSet::new(),
            resolving_episode_key: None,
            batch_folder: None,
            magnet_state: WorkMagnetState::default(),
            modal: InstancesModalState {
                open: false,
                tab: InstanceContractKind::Video,
                selected_plugin_id: None,
                batch_open: true,
                batch_input,
                batch_probing: false,
                batch_preview: None,
                batch_error: None,
                single_open: false,
                single_text_inputs: BTreeMap::new(),
                single_toggle_values: BTreeMap::new(),
                single_fields_owner: None,
                single_error: None,
                probing_all: false,
                probe_feedback: None,
            },
            catalog_req_seq: 0,
            wall_req_seq: 0,
            search_req_seq: 0,
            detail_req_seq: 0,
            magnet_req_seq: 0,
            play_req_seq: 0,
            batch_req_seq: 0,
            _subscriptions: vec![search_sub, tasks_sub],
        };
        state.reload_local_state(cx);
        state
    }

    /// 刷新本地存储中的片源列表与追更列表。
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
        // 若当前选中的单片源已被删除或停用，自动回退全部片源
        if let Some(active_src) = self.source_filter.as_deref()
            && !self
                .video_instances
                .iter()
                .any(|i| i.id == active_src && i.enabled && !i.is_adult)
        {
            self.source_filter = None;
            self.rebuild_catalog_tree();
        }
        let followed_keys: BTreeSet<&str> = self
            .followed_works
            .iter()
            .map(|f| f.merge_key.as_str())
            .collect();
        for w in &mut self.wall_works {
            w.is_following = followed_keys.contains(w.merge_key.as_str());
        }
        for w in &mut self.search_works {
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

    /// 是否有追更新集提醒（供顶冠导航 `影视` 标签显示微点）。
    pub fn has_follow_updates(&self) -> bool {
        self.followed_works.iter().any(|w| w.new_episodes_count > 0)
    }

    pub fn is_instances_modal_open(&self) -> bool {
        self.modal.open
    }

    /// 影视区内是否有任意输入框处于焦点态（防全局快捷键劫持打字）。
    pub fn any_input_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        if self
            .search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            return true;
        }
        if !self.modal.open {
            return false;
        }
        if self
            .modal
            .batch_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            return true;
        }
        self.modal
            .single_text_inputs
            .values()
            .any(|inp| inp.read(cx).focus_handle(cx).is_focused(window))
    }

    /// 聚焦影视页内即时搜索框（供 `Cmd+F` 调用）。
    pub fn focus_inpage_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_popups(cx);
        self.search_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// 处理影视区内的 `Esc` 逐级关闭逻辑，返回 `true` 表示已消费事件。
    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.modal.open {
            self.close_instances_modal(cx);
            return true;
        }
        if self.source_dropdown_open || self.open_filter_menu.is_some() {
            self.close_popups(cx);
            return true;
        }
        if self.batch_mode {
            self.batch_mode = false;
            self.selected_episodes.clear();
            cx.notify();
            return true;
        }
        if self.active_work.is_some() {
            self.back_to_wall(cx);
            return true;
        }
        if !self.search_query.trim().is_empty() {
            self.clear_inpage_search(window, cx);
            return true;
        }
        false
    }

    pub(super) fn close_popups(&mut self, cx: &mut Context<Self>) {
        if self.source_dropdown_open || self.open_filter_menu.is_some() {
            self.source_dropdown_open = false;
            self.open_filter_menu = None;
            cx.notify();
        }
    }

    /// 进入影视功能区时按需拉取实例级分类树与海报墙首页。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        self.reload_local_state(cx);
        if self.has_configured_video_sources(cx) {
            if self.catalog_metas.is_empty() {
                self.refresh_catalog_metas(false, cx);
            }
            if self.wall_works.is_empty() && !self.wall_loading {
                self.refresh_wall(cx);
            }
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

    /// 检查本机是否已启用任意支持 `provides.cloud` 的云离线插件。
    pub(super) fn has_cloud_offload_plugin(&self, cx: &gpui_kit::App) -> bool {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .any(|p| {
                p.enabled
                    && !matches!(p.state, PluginState::Broken(_))
                    && p.provides.as_ref().is_some_and(|pr| pr.cloud.is_some())
            })
    }

    /// 判断本机是否已配置至少一个可用的影视片源。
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

    /// 返回当前所选插件的 `InstancesSpec`（用于单条添加动态字段渲染）。
    pub(super) fn selected_modal_spec(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<solen_app::plugin::InstancesSpec> {
        let pid = self.modal.selected_plugin_id.as_deref()?;
        let plugins = self.contract_plugins(self.modal.tab, cx);
        plugins
            .into_iter()
            .find(|p| p.id == pid)
            .and_then(|p| p.provides)
            .and_then(|pr| match self.modal.tab {
                InstanceContractKind::Video => pr.video.and_then(|v| v.instances),
                InstanceContractKind::Torrent => pr.torrent.and_then(|t| t.instances),
            })
    }

    /// 按当前选中的插件契约同步单条手动添加表单的动态字段输入控件。
    pub(super) fn sync_single_form_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pid) = self.modal.selected_plugin_id.clone() else {
            return;
        };
        let owner = (self.modal.tab, pid);
        if self.modal.single_fields_owner.as_ref() == Some(&owner) {
            return;
        }
        self.modal.single_fields_owner = Some(owner);
        self.modal.single_text_inputs.clear();
        self.modal.single_toggle_values.clear();

        let fields = self
            .selected_modal_spec(cx)
            .map(|s| s.fields)
            .unwrap_or_default();

        if fields.is_empty() {
            // 兜底字段（当插件未提供字段清单时）
            let url_in = cx.new(|cx| {
                i18n::input(window, cx, || {
                    tr!(
                        "https:// 接口地址",
                        "https:// 介面位址",
                        "https:// endpoint URL"
                    )
                })
            });
            let name_in = cx.new(|cx| {
                i18n::input(window, cx, || {
                    tr!(
                        "片源名称（可选）",
                        "片源名稱（可選）",
                        "Source name (optional)"
                    )
                })
            });
            self.modal
                .single_text_inputs
                .insert("api".to_owned(), url_in);
            self.modal
                .single_text_inputs
                .insert("name".to_owned(), name_in);
            return;
        }

        for field in fields {
            match field {
                UiField::Text {
                    key,
                    label,
                    placeholder,
                    ..
                } => {
                    let ph = placeholder.unwrap_or(label);
                    let input = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
                    self.modal.single_text_inputs.insert(key, input);
                }
                UiField::Password {
                    key,
                    label,
                    placeholder,
                    ..
                } => {
                    let ph = placeholder.unwrap_or(label);
                    let input =
                        cx.new(|cx| InputState::new(window, cx).placeholder(ph).masked(true));
                    self.modal.single_text_inputs.insert(key, input);
                }
                UiField::Bool { key, value, .. } => {
                    self.modal.single_toggle_values.insert(key, value);
                }
                _ => {}
            }
        }
    }

    pub fn open_instances_modal(
        &mut self,
        tab: InstanceContractKind,
        open_batch: bool,
        cx: &mut Context<Self>,
    ) {
        self.reload_local_state(cx);
        self.close_popups(cx);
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
        self.modal.single_fields_owner = None;
        cx.notify();
    }

    pub(super) fn switch_modal_tab(&mut self, tab: InstanceContractKind, cx: &mut Context<Self>) {
        if self.modal.tab == tab {
            return;
        }
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.modal.tab = tab;
        let plugins = self.contract_plugins(tab, cx);
        self.modal.selected_plugin_id = plugins.first().map(|p| p.id.clone());
        self.modal.single_fields_owner = None;
        self.modal.batch_probing = false;
        self.modal.batch_preview = None;
        self.modal.batch_error = None;
        self.modal.single_error = None;
        cx.notify();
    }

    pub(super) fn select_modal_plugin(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.modal.selected_plugin_id.as_deref() == Some(plugin_id.as_str()) {
            return;
        }
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.modal.selected_plugin_id = Some(plugin_id);
        self.modal.single_fields_owner = None;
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

    // -----------------------------------------------------------------------
    // 100% 片源动态目录树与精准扇出
    // -----------------------------------------------------------------------

    pub(super) fn refresh_catalog_metas(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        self.catalog_req_seq = self.catalog_req_seq.wrapping_add(1);
        let seq = self.catalog_req_seq;
        let service = self.tasks.read(cx).service().clone();
        let handle = service.video_catalog_metas(force_refresh);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.catalog_req_seq != seq {
                    return;
                }
                if let Ok(Ok(metas)) = res {
                    this.catalog_metas = metas;
                    this.rebuild_catalog_tree();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn rebuild_catalog_tree(&mut self) {
        self.catalog_tree = build_catalog_tree(&self.catalog_metas, self.source_filter.as_deref());
        // 校验当前选中的一级与二级分类在新目录树中仍有效
        if self.active_primary_id != "all"
            && self.active_primary_id != "follow"
            && !self
                .catalog_tree
                .primaries
                .iter()
                .any(|p| p.id == self.active_primary_id)
        {
            self.active_primary_id = "all".to_owned();
            self.active_sub_id = None;
        }
        if let Some(sub_id) = self.active_sub_id.as_deref() {
            let valid = self
                .catalog_tree
                .primaries
                .iter()
                .find(|p| p.id == self.active_primary_id)
                .is_some_and(|p| p.children.iter().any(|c| c.id == sub_id));
            if !valid {
                self.active_sub_id = None;
            }
        }
        // 校验已选地区/年份/排序在新目录树的 filters 中是否受支持；不支持则自动清零
        match &self.catalog_tree.filters {
            None => {
                self.active_region = None;
                self.active_year = None;
                self.active_sort = None;
            }
            Some(f) => {
                if let Some(r) = &self.active_region
                    && !f.regions.contains(r)
                {
                    self.active_region = None;
                }
                if let Some(y) = &self.active_year
                    && !f.years.contains(y)
                {
                    self.active_year = None;
                }
                if let Some(s) = &self.active_sort
                    && !f.sorts.iter().any(|o| &o.id == s)
                {
                    self.active_sort = None;
                }
            }
        }
    }

    /// 统一清理详情页状态并递增详情/磁力/秒播序号，彻底阻止在途回调将用户拉回旧详情页或抢播。
    fn clear_active_work_state(&mut self) {
        self.detail_req_seq = self.detail_req_seq.wrapping_add(1);
        self.magnet_req_seq = self.magnet_req_seq.wrapping_add(1);
        self.play_req_seq = self.play_req_seq.wrapping_add(1);
        self.active_work = None;
        self.detail_loading = false;
        self.detail_data = None;
        self.detail_error = None;
        self.resolving_episode_key = None;
        self.batch_mode = false;
        self.selected_episodes.clear();
        self.queued_episodes.clear();
        self.magnet_state = WorkMagnetState::default();
    }

    /// 切换片源（`None` = 全部片源聚合，`Some(inst_id)` = 指定单片源原生目录）。
    pub fn select_source(&mut self, instance_id: Option<String>, cx: &mut Context<Self>) {
        self.source_dropdown_open = false;
        self.open_filter_menu = None;
        self.source_filter = instance_id;
        self.active_primary_id = "all".to_owned();
        self.active_sub_id = None;
        self.clear_active_work_state();
        self.rebuild_catalog_tree();
        if !self.search_query.trim().is_empty() {
            self.run_inpage_search(false, cx);
        } else {
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    pub(super) fn select_primary_category(&mut self, primary_id: String, cx: &mut Context<Self>) {
        self.open_filter_menu = None;
        self.source_dropdown_open = false;
        self.active_primary_id = primary_id;
        self.active_sub_id = None;
        self.clear_active_work_state();
        if self.active_primary_id != "follow" && self.has_configured_video_sources(cx) {
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    pub(super) fn select_sub_category(&mut self, sub_id: Option<String>, cx: &mut Context<Self>) {
        self.open_filter_menu = None;
        self.active_sub_id = sub_id;
        if self.active_primary_id != "follow" && self.has_configured_video_sources(cx) {
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    pub(super) fn set_region_filter(&mut self, region: Option<String>, cx: &mut Context<Self>) {
        self.open_filter_menu = None;
        self.active_region = region;
        self.refresh_wall(cx);
    }

    pub(super) fn set_year_filter(&mut self, year: Option<String>, cx: &mut Context<Self>) {
        self.open_filter_menu = None;
        self.active_year = year;
        self.refresh_wall(cx);
    }

    pub(super) fn set_sort_filter(&mut self, sort: Option<String>, cx: &mut Context<Self>) {
        self.open_filter_menu = None;
        self.active_sort = sort;
        self.refresh_wall(cx);
    }

    pub(super) fn reset_all_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_primary_id = "all".to_owned();
        self.active_sub_id = None;
        self.active_region = None;
        self.active_year = None;
        self.active_sort = None;
        self.open_filter_menu = None;
        if !self.search_query.trim().is_empty() {
            self.clear_inpage_search(window, cx);
        } else {
            self.refresh_wall(cx);
        }
    }

    fn current_per_source_categories(&self) -> (Option<String>, BTreeMap<String, String>) {
        if self.active_primary_id == "all" || self.active_primary_id == "follow" {
            return (None, BTreeMap::new());
        }
        let Some(primary) = self
            .catalog_tree
            .primaries
            .iter()
            .find(|p| p.id == self.active_primary_id)
        else {
            return (None, BTreeMap::new());
        };
        if let Some(sub_id) = self.active_sub_id.as_deref()
            && let Some(sub) = primary.children.iter().find(|c| c.id == sub_id)
        {
            return (None, sub.source_categories.clone());
        }
        if !primary.source_categories.is_empty() {
            return (None, primary.source_categories.clone());
        }
        let fallback_cat = primary
            .kind
            .map(|k| video_category_kind_code(k).to_owned())
            .or_else(|| Some(primary.id.clone()));
        (fallback_cat, BTreeMap::new())
    }

    /// 拉取海报墙第一页（重置分页游标）。
    pub fn refresh_wall(&mut self, cx: &mut Context<Self>) {
        self.fetch_wall_page(false, cx);
    }

    /// 拉取海报墙下一页并增量合并去重。
    pub(super) fn load_more_wall(&mut self, cx: &mut Context<Self>) {
        if self.wall_loading || self.wall_loading_more || !self.wall_has_more {
            return;
        }
        self.fetch_wall_page(true, cx);
    }

    fn fetch_wall_page(&mut self, append: bool, cx: &mut Context<Self>) {
        self.wall_req_seq = self.wall_req_seq.wrapping_add(1);
        let seq = self.wall_req_seq;
        if append {
            self.wall_loading_more = true;
        } else {
            self.wall_loading = true;
            self.wall_loading_more = false;
            self.wall_error = None;
            self.circuit_dismissed = false;
            self.wall_next_cursors.clear();
            self.wall_has_more = false;
        }

        let (fallback_cat, per_source_cats) = self.current_per_source_categories();
        let query = VideoBrowseQuery {
            category: fallback_cat,
            year: self.active_year.clone(),
            region: self.active_region.clone(),
            sort: self.active_sort.clone(),
            cursor: None,
        };
        let cursors = if append {
            self.wall_next_cursors.clone()
        } else {
            BTreeMap::new()
        };
        let service = self.tasks.read(cx).service().clone();
        let only_inst = self.source_filter.clone();
        let handle = service.video_browse_fanout(query, per_source_cats, cursors, only_inst);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.wall_req_seq != seq {
                    return;
                }
                this.wall_loading = false;
                this.wall_loading_more = false;
                match res {
                    Ok(Ok(result)) => {
                        let any_ok = result
                            .statuses
                            .iter()
                            .any(|s| matches!(s.state, solen_app::SourceQueryState::Ok { .. }));
                        if append {
                            if !any_ok && result.works.is_empty() {
                                cx.emit(VideoEvent::Tell(
                                    tr!(
                                        "加载下一页超时或片源暂不可用，请稍后重试",
                                        "載入下一頁逾時或片源暫不可用，請稍後重試",
                                        "Loading next page timed out; please retry"
                                    )
                                    .to_owned(),
                                ));
                            } else {
                                merge_append_works(&mut this.wall_works, result.works);
                            }
                        } else {
                            this.wall_works = result.works;
                        }
                        this.wall_statuses = result.statuses;
                        this.wall_next_cursors = result.next_cursors;
                        this.wall_has_more = result.has_more;
                        this.reload_local_state(cx);
                    }
                    Ok(Err(err)) => {
                        if !append {
                            this.wall_error = Some(i18n::error(&err));
                        } else {
                            cx.emit(VideoEvent::Tell(i18n::error(&err)));
                        }
                    }
                    Err(err) => {
                        if !append {
                            this.wall_error = Some(err.to_string());
                        } else {
                            cx.emit(VideoEvent::Tell(err.to_string()));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // 影视页内即时流式搜索（350ms 防抖、不丢输入焦点、支持分页与磁力关联）
    // -----------------------------------------------------------------------

    fn on_inpage_search_changed(&mut self, next_text: String, cx: &mut Context<Self>) {
        self.search_query = next_text;
        let trimmed = self.search_query.trim().to_owned();
        if trimmed.is_empty() {
            self.search_debounce = None;
            self.search_req_seq = self.search_req_seq.wrapping_add(1);
            self.search_loading = false;
            self.search_loading_more = false;
            self.search_works.clear();
            self.search_statuses.clear();
            self.search_next_cursors.clear();
            self.search_has_more = false;
            self.search_magnets.clear();
            self.search_error = None;
            cx.notify();
            return;
        }
        // 在详情页直接输入搜索时平滑退回搜索结果态并作废在途详情请求
        if self.active_work.is_some() {
            self.clear_active_work_state();
        }
        self.search_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.search_query.trim().is_empty() {
                    this.run_inpage_search(false, cx);
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn clear_inpage_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_debounce = None;
        self.search_req_seq = self.search_req_seq.wrapping_add(1);
        self.search_query.clear();
        self.search_loading = false;
        self.search_loading_more = false;
        self.search_works.clear();
        self.search_statuses.clear();
        self.search_next_cursors.clear();
        self.search_has_more = false;
        self.search_magnets.clear();
        self.search_error = None;
        self.search_input
            .update(cx, |st, cx| st.set_value(String::new(), window, cx));
        cx.notify();
    }

    pub(super) fn run_inpage_search(&mut self, append: bool, cx: &mut Context<Self>) {
        let q = self.search_query.trim().to_owned();
        if q.is_empty() {
            return;
        }
        if append && (self.search_loading || self.search_loading_more || !self.search_has_more) {
            return;
        }
        self.search_req_seq = self.search_req_seq.wrapping_add(1);
        let seq = self.search_req_seq;
        if append {
            self.search_loading_more = true;
        } else {
            self.search_loading = true;
            self.search_loading_more = false;
            self.search_error = None;
            self.search_next_cursors.clear();
            self.search_has_more = false;
            self.search_magnets.clear();
        }
        let cursors = if append {
            self.search_next_cursors.clone()
        } else {
            BTreeMap::new()
        };
        let only_inst = self.source_filter.clone();
        let service = self.tasks.read(cx).service().clone();
        let has_video = self.has_configured_video_sources(cx);
        let has_torrent = !append && self.has_configured_torrent_sources(cx);

        if has_video {
            let handle = service.video_search_page(q.clone(), cursors, only_inst);
            cx.spawn(async move |this, cx| {
                let res = handle.await;
                let _ = this.update(cx, move |this, cx| {
                    if this.search_req_seq != seq {
                        return;
                    }
                    this.search_loading = false;
                    this.search_loading_more = false;
                    match res {
                        Ok(Ok(page)) => {
                            let any_ok = page
                                .statuses
                                .iter()
                                .any(|s| matches!(s.state, solen_app::SourceQueryState::Ok { .. }));
                            if append {
                                if !any_ok && page.works.is_empty() {
                                    cx.emit(VideoEvent::Tell(
                                        tr!(
                                            "加载更多搜索结果超时，请稍后重试",
                                            "載入更多搜尋結果逾時，請稍後重試",
                                            "Loading more search results timed out; please retry"
                                        )
                                        .to_owned(),
                                    ));
                                } else {
                                    merge_append_works(&mut this.search_works, page.works);
                                }
                            } else {
                                this.search_works = page.works;
                            }
                            this.search_statuses = page.statuses;
                            this.search_next_cursors = page.next_cursors;
                            this.search_has_more = page.has_more;
                            this.reload_local_state(cx);
                        }
                        Ok(Err(err)) => {
                            this.search_error = Some(i18n::error(&err));
                        }
                        Err(err) => {
                            this.search_error = Some(err.to_string());
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        } else if !has_torrent {
            self.search_loading = false;
            self.search_loading_more = false;
        }

        // 若本机已配置磁力源（包括 0 影视源但有磁力源的场景），同步检索磁力结果
        if has_torrent {
            let bt_handle =
                service.torrent_search_aggregate(solen_app::plugin::TorrentSearchQuery {
                    q,
                    category: None,
                    sort: Some("seeders".to_owned()),
                    cursor: None,
                });
            cx.spawn(async move |this, cx| {
                let res = bt_handle.await;
                let _ = this.update(cx, move |this, cx| {
                    if this.search_req_seq != seq {
                        return;
                    }
                    if !has_video {
                        this.search_loading = false;
                    }
                    if let Ok(Ok(agg)) = res {
                        this.search_magnets = agg.torrents;
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // 作品详情、内置 mpv 秒播、静默单集/批量入队与磁力联动
    // -----------------------------------------------------------------------

    /// 打开指定影视作品的详情页，同时并发拉取跨源线路与自动关联高清磁力源。
    pub fn open_work(&mut self, work: MergedVideoWork, tab: WorkDetailTab, cx: &mut Context<Self>) {
        self.close_popups(cx);
        self.clear_active_work_state();
        self.active_work = Some(work.clone());
        self.work_tab = tab;
        self.detail_loading = true;
        self.active_source_instance_id = work.sources.first().map(|s| s.instance_id.clone());
        self.active_line_id = None;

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

        if self.has_configured_torrent_sources(cx) {
            self.load_work_magnets(work, cx);
        }
        cx.notify();
    }

    pub fn back_to_wall(&mut self, cx: &mut Context<Self>) {
        self.clear_active_work_state();
        cx.notify();
    }

    pub fn set_work_tab(&mut self, tab: WorkDetailTab, cx: &mut Context<Self>) {
        self.work_tab = tab;
        if tab == WorkDetailTab::Magnet {
            self.batch_mode = false;
            if self.magnet_state.items.is_empty()
                && !self.magnet_state.loading
                && let Some(work) = self.active_work.clone()
                && self.has_configured_torrent_sources(cx)
            {
                self.load_work_magnets(work, cx);
            }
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
                        "已加入追更：后续发现新集将自动提醒",
                        "已加入追更：後續發現新集將自動提醒",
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
                        "已拆分为各片源独立条目",
                        "已拆分為各片源獨立項目",
                        "Split into separate source entries"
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
                                "追更检查完成：发现 {total_new} 集新更新",
                                "追更檢查完成：發現 {total_new} 集新更新",
                                "Follow check complete: {total_new} new episodes found"
                            )
                        } else {
                            tr!(
                                "追更检查完成：暂无新集更新",
                                "追更檢查完成：暫無新集更新",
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

    /// 一键调用内置无边框 `mpv` 在线秒播指定分集（支持同源备用线路与跨片源自动故障切流，绝不踢离当前页）。
    pub(super) fn play_episode_online(
        &mut self,
        inst_id: String,
        line_id: String,
        ep_id: String,
        ep_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.detail_data.clone() else {
            return;
        };
        self.play_req_seq = self.play_req_seq.wrapping_add(1);
        let seq = self.play_req_seq;
        let work_merge_key = detail.work.merge_key.clone();
        let stream_key = episode_stream_key(&work_merge_key, &inst_id, &line_id, &ep_id);
        self.resolving_episode_key = Some(stream_key.clone());
        let work_title = detail.work.title.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle = service.video_resolve_with_failover(detail, inst_id, line_id, ep_id, ep_name);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.resolving_episode_key.as_deref() == Some(stream_key.as_str()) {
                    this.resolving_episode_key = None;
                }
                // 若用户已连点其他分集、切换作品或退回海报墙，丢弃过期解析回调，严禁抢播
                if this.play_req_seq != seq {
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok(resolved)) => {
                        if let Some(prev) = resolved.switched_from {
                            cx.emit(VideoEvent::Tell(tr_format!(
                                "原线路 {prev} 不可用，已自动切换至 {} · {}",
                                "原線路 {prev} 不可用，已自動切換至 {} · {}",
                                "Auto-switched from {prev} to {} · {}",
                                resolved.instance_name,
                                resolved.line_name
                            )));
                        }
                        let final_key = episode_stream_key(
                            &work_merge_key,
                            &resolved.instance_id,
                            &resolved.line_id,
                            &resolved.episode_id,
                        );
                        let title = format!("{work_title} · {}", resolved.episode_name);
                        let safe_headers =
                            solen_app::sanitize_video_resolve_headers(&resolved.headers);
                        cx.emit(VideoEvent::PlayRemoteEpisode {
                            stream_key: final_key,
                            title,
                            url: resolved.url,
                            headers: safe_headers,
                        });
                    }
                    Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                    Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 单集静默加入下载队列（绝不踢离当前影视详情页）。
    pub(super) fn enqueue_single_episode_silently(
        &mut self,
        inst_id: String,
        line_id: String,
        ep_id: String,
        ep_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.detail_data.clone() else {
            return;
        };
        let work_title = detail.work.title.clone();
        let queued_key = episode_stream_key(&detail.work.merge_key, &inst_id, &line_id, &ep_id);
        let ep_name_msg = ep_name.clone();
        let folder = self.batch_folder.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle =
            service.enqueue_video_episode(detail, inst_id, line_id, ep_id, ep_name, folder);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| match res {
                Ok(Ok((_task_id, _resolved))) => {
                    this.queued_episodes.insert(queued_key);
                    cx.emit(VideoEvent::QueuedSilently(tr_format!(
                        "已将「{work_title} · {ep_name_msg}」加入下载队列",
                        "已將「{work_title} · {ep_name_msg}」加入下載佇列",
                        "Queued \"{work_title} · {ep_name_msg}\""
                    )));
                    cx.notify();
                }
                Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
            });
        })
        .detach();
    }

    /// 批量多选静默加入下载队列（支持自选保存目录与云离线，绝不踢离影视详情页）。
    pub(super) fn enqueue_batch_episodes_silently(
        &mut self,
        cloud_offload: bool,
        cx: &mut Context<Self>,
    ) {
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
        let chosen: Vec<(String, String)> = line
            .episodes
            .iter()
            .filter(|e| self.selected_episodes.contains(&e.id))
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();
        if chosen.is_empty() {
            return;
        }
        let total = chosen.len();
        let work_merge_key = detail.work.merge_key.clone();
        let folder = self.batch_folder.clone();
        let service = self.tasks.read(cx).service().clone();
        self.batch_mode = false;
        self.selected_episodes.clear();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let mut ok_keys = Vec::new();
            let mut ok_tasks = Vec::new();
            let mut last_err: Option<String> = None;
            for (ep_id, ep_name) in chosen {
                let handle = service.enqueue_video_episode(
                    detail.clone(),
                    inst_id.clone(),
                    line_id.clone(),
                    ep_id.clone(),
                    ep_name,
                    folder.clone(),
                );
                match handle.await {
                    Ok(Ok((task_id, _))) => {
                        ok_keys.push(episode_stream_key(
                            &work_merge_key,
                            &inst_id,
                            &line_id,
                            &ep_id,
                        ));
                        ok_tasks.push(task_id);
                    }
                    Ok(Err(err)) => last_err = Some(i18n::error(&err)),
                    Err(err) => last_err = Some(err.to_string()),
                }
            }
            let _ = this.update(cx, move |this, cx| {
                for key in &ok_keys {
                    this.queued_episodes.insert(key.clone());
                }
                if cloud_offload {
                    for tid in &ok_tasks {
                        this.tasks.update(cx, |tasks, cx| tasks.offload(*tid, cx));
                    }
                }
                let ok_n = ok_tasks.len();
                let fail_n = total.saturating_sub(ok_n);
                if ok_n > 0 && fail_n == 0 {
                    let msg = if cloud_offload {
                        tr_format!(
                            "已将 {ok_n} 集提交云离线转存",
                            "已將 {ok_n} 集提交雲離線轉存",
                            "Submitted {ok_n} episode(s) to cloud offload"
                        )
                    } else {
                        tr_format!(
                            "已将 {ok_n} 集加入下载队列",
                            "已將 {ok_n} 集加入下載佇列",
                            "Added {ok_n} episode(s) to download queue"
                        )
                    };
                    cx.emit(VideoEvent::QueuedSilently(msg));
                } else if ok_n > 0 {
                    let reason = last_err.unwrap_or_default();
                    cx.emit(VideoEvent::QueuedSilently(tr_format!(
                        "已入队 {ok_n}/{total} 集，另有 {fail_n} 集失败：{reason}",
                        "已入佇列 {ok_n}/{total} 集，另有 {fail_n} 集失敗：{reason}",
                        "Queued {ok_n}/{total} episode(s); {fail_n} failed: {reason}"
                    )));
                } else if let Some(err) = last_err {
                    cx.emit(VideoEvent::Tell(tr_format!(
                        "批量入队失败（0/{total}）：{err}",
                        "批次入佇列失敗（0/{total}）：{err}",
                        "Batch queue failed (0/{total}): {err}"
                    )));
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn pick_batch_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择保存目录", "選擇儲存目錄", "Choose save folder").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| {
                    this.batch_folder = Some(dir);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn effective_batch_folder_label(&self, cx: &gpui_kit::App) -> String {
        let path = self
            .batch_folder
            .clone()
            .or_else(|| self.tasks.read(cx).settings().folder.clone());
        match path {
            Some(p) => {
                let raw = p.to_string_lossy().to_string();
                if let Some(home) = dirs::home_dir() {
                    let home_str = home.to_string_lossy();
                    if let Some(rest) = raw.strip_prefix(home_str.as_ref()) {
                        return format!("~{rest}");
                    }
                }
                raw
            }
            None => tr!("默认下载目录", "預設下載目錄", "Default folder").to_owned(),
        }
    }

    pub(super) fn offload_magnet_item(&mut self, item: MergedTorrentItem, cx: &mut Context<Self>) {
        let title = item.name.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle = service.enqueue_merged_torrent(item, self.batch_folder.clone(), false);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| match res {
                Ok(Ok(task_id)) => {
                    this.tasks
                        .update(cx, |tasks, cx| tasks.offload(task_id, cx));
                    cx.emit(VideoEvent::QueuedSilently(tr_format!(
                        "已提交云离线转存：{title}",
                        "已提交雲離線轉存：{title}",
                        "Submitted to cloud offload: {title}"
                    )));
                }
                Ok(Err(err)) => cx.emit(VideoEvent::Tell(tr_format!(
                    "「{title}」无法转存云离线：{}",
                    "「{title}」無法轉存雲離線：{}",
                    "Could not offload \"{title}\": {}",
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
        let handle =
            service.enqueue_merged_torrent(item, self.batch_folder.clone(), sequential_for_stream);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |_, cx| match res {
                Ok(Ok(task_id)) => {
                    if sequential_for_stream {
                        cx.emit(VideoEvent::StartStreamTask { task_id, title });
                    } else {
                        cx.emit(VideoEvent::QueuedSilently(tr_format!(
                            "已将磁力任务加入下载队列：{title}",
                            "已將磁力任務加入下載佇列：{title}",
                            "Added magnet task to download queue: {title}"
                        )));
                    }
                }
                Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // 片源管理与真多行批量导入
    // -----------------------------------------------------------------------

    pub(super) fn run_batch_import_preview(&mut self, cx: &mut Context<Self>) {
        let raw = self.modal.batch_input.read(cx).value().to_string();
        let Some(pid) = self.modal.selected_plugin_id.clone() else {
            self.modal.batch_error = Some(
                tr!(
                    "请先安装并启用对应的连接插件",
                    "請先安裝並啟用對應的連接外掛",
                    "Install and enable a compatible connector plugin first"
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
                self.reload_local_state(cx);
                if self.modal.tab == InstanceContractKind::Video {
                    self.refresh_catalog_metas(true, cx);
                    self.refresh_wall(cx);
                }
                cx.emit(VideoEvent::Tell(tr_format!(
                    "已导入 {count} 个可用片源",
                    "已匯入 {count} 個可用片源",
                    "Imported {count} verified source(s)"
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
                    "请先安装并启用对应的连接插件",
                    "請先安裝並啟用對應的連接外掛",
                    "Install and enable a compatible connector plugin first"
                )
                .to_owned(),
            );
            cx.notify();
            return;
        };

        let mut fields = BTreeMap::new();
        for (key, input) in &self.modal.single_text_inputs {
            let val = input.read(cx).value().trim().to_owned();
            if !val.is_empty() {
                fields.insert(key.clone(), serde_json::Value::String(val));
            }
        }
        let mut is_adult = false;
        for (key, &val) in &self.modal.single_toggle_values {
            if key == "adult" || key == "is_adult" {
                is_adult = val;
            }
            fields.insert(key.clone(), serde_json::Value::Bool(val));
        }

        let explicit_name = fields
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let primary_url = solen_app::extract_primary_url_from_fields(&fields).unwrap_or_default();
        let display_name = explicit_name.unwrap_or_else(|| {
            if primary_url.is_empty() {
                tr!("未命名片源", "未命名片源", "Untitled source").to_owned()
            } else {
                solen_app::default_display_name_from_url(&primary_url)
            }
        });

        let service = self.tasks.read(cx).service();
        match service.add_plugin_instance(NewPluginInstance {
            plugin_id: pid,
            contract: self.modal.tab,
            name: display_name,
            fields,
            enabled: true,
            is_adult,
        }) {
            Ok(_) => {
                for input in self.modal.single_text_inputs.values() {
                    input.update(cx, |st, cx| st.set_value(String::new(), window, cx));
                }
                for val in self.modal.single_toggle_values.values_mut() {
                    *val = false;
                }
                self.modal.single_open = false;
                self.modal.single_error = None;
                self.reload_local_state(cx);
                if self.modal.tab == InstanceContractKind::Video {
                    self.refresh_catalog_metas(true, cx);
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
            self.refresh_catalog_metas(true, cx);
            if self.has_configured_video_sources(cx) {
                self.refresh_wall(cx);
            }
        }
    }

    pub(super) fn reset_instance_circuit(&mut self, id: String, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.reset_plugin_instance_circuit(&id) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            self.reload_local_state(cx);
            self.refresh_catalog_metas(true, cx);
            cx.emit(VideoEvent::Tell(
                tr!(
                    "已恢复该片源连接状态",
                    "已恢復該片源連線狀態",
                    "Source connection state restored"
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
            self.refresh_catalog_metas(true, cx);
            if self.has_configured_video_sources(cx) {
                self.refresh_wall(cx);
            } else {
                self.wall_works.clear();
            }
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
                            "测速完成：{ok_cnt} 个正常 · {fail_cnt} 个超时或不可用",
                            "測速完成：{ok_cnt} 個正常 · {fail_cnt} 個逾時或不可用",
                            "Speed check complete: {ok_cnt} online · {fail_cnt} unavailable"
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
}

/// 供控制协议批量同步影视区视图状态的入参结构。
#[derive(Debug, Default)]
pub struct ControlVideoState<'a> {
    pub instances_modal: Option<bool>,
    pub instances_tab: Option<&'a str>,
    pub work_tab: Option<&'a str>,
    pub source: Option<&'a str>,
    pub category: Option<&'a str>,
    pub search: Option<&'a str>,
    pub batch_mode: Option<bool>,
}

impl VideoState {
    /// 供控制协议自动化切换片源、分类、页内搜索、批量模式、弹窗或详情页状态。
    pub fn apply_control_video_state(
        &mut self,
        req: ControlVideoState<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ControlVideoState {
            instances_modal,
            instances_tab,
            work_tab,
            source,
            category,
            search,
            batch_mode,
        } = req;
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
        if let Some(src_raw) = source {
            if src_raw.eq_ignore_ascii_case("all") {
                self.select_source(None, cx);
            } else if let Some(inst) = self
                .video_instances
                .iter()
                .find(|i| i.id == src_raw || i.name == src_raw)
            {
                let id = inst.id.clone();
                self.select_source(Some(id), cx);
            }
        }
        if let Some(cat_raw) = category {
            let target_id = if cat_raw == "all" || cat_raw == "follow" {
                Some(cat_raw.to_owned())
            } else {
                self.catalog_tree
                    .primaries
                    .iter()
                    .find(|p| p.id == cat_raw || p.label == cat_raw)
                    .map(|p| p.id.clone())
            };
            if let Some(pid) = target_id {
                self.select_primary_category(pid, cx);
            }
        }
        if let Some(q) = search {
            let text = q.to_owned();
            self.search_input
                .update(cx, |st, cx| st.set_value(text.clone(), window, cx));
            self.search_query = text.clone();
            self.search_debounce = None;
            if text.trim().is_empty() {
                self.clear_inpage_search(window, cx);
            } else {
                self.run_inpage_search(false, cx);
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
                    let candidate = self
                        .wall_works
                        .first()
                        .or_else(|| self.search_works.first())
                        .cloned();
                    if let Some(first) = candidate {
                        self.open_work(first, target_tab, cx);
                    } else {
                        self.work_tab = target_tab;
                    }
                } else {
                    self.set_work_tab(target_tab, cx);
                }
            }
        }
        if let Some(bm) = batch_mode {
            self.batch_mode = bm;
            if bm
                && self.selected_episodes.is_empty()
                && let Some(detail) = &self.detail_data
                && let Some(inst_id) = &self.active_source_instance_id
                && let Some(line_id) = &self.active_line_id
                && let Some(line) = detail
                    .source_groups
                    .iter()
                    .find(|g| &g.source.instance_id == inst_id)
                    .and_then(|g| g.lines.iter().find(|l| &l.id == line_id))
            {
                for ep in line.episodes.iter().take(4) {
                    self.selected_episodes.insert(ep.id.clone());
                }
            }
        }
        cx.notify();
    }
}

/// 将新页作品按 `merge_key` 去重追加到已有列表（同 `merge_key` 补充新片源、重排延迟并补全缺失字段）。
fn merge_append_works(target: &mut Vec<MergedVideoWork>, incoming: Vec<MergedVideoWork>) {
    let mut index_by_key: BTreeMap<String, usize> = target
        .iter()
        .enumerate()
        .map(|(idx, w)| (w.merge_key.clone(), idx))
        .collect();
    for work in incoming {
        if let Some(&idx) = index_by_key.get(&work.merge_key) {
            let existing = &mut target[idx];
            if existing.poster.is_none() && work.poster.is_some() {
                existing.poster = work.poster;
            }
            if existing.rating.is_none() && work.rating.is_some() {
                existing.rating = work.rating;
            }
            if existing.summary.is_none() && work.summary.is_some() {
                existing.summary = work.summary;
            }
            if existing.region.is_none() && work.region.is_some() {
                existing.region = work.region;
            }
            if existing.language.is_none() && work.language.is_some() {
                existing.language = work.language;
            }
            if existing.update_badge.is_none() && work.update_badge.is_some() {
                existing.update_badge = work.update_badge;
            }
            if let Some(ep) = work.episodes_total {
                existing.episodes_total =
                    Some(existing.episodes_total.map_or(ep, |cur| cur.max(ep)));
            }
            if existing.identities.tmdb.is_none() {
                existing.identities.tmdb = work.identities.tmdb;
            }
            if existing.identities.douban.is_none() {
                existing.identities.douban = work.identities.douban;
            }
            if existing.identities.imdb.is_none() {
                existing.identities.imdb = work.identities.imdb;
            }
            for src in work.sources {
                let dup = existing.sources.iter().any(|s| {
                    s.plugin_id == src.plugin_id
                        && s.instance_id == src.instance_id
                        && s.work_id == src.work_id
                });
                if !dup {
                    existing.sources.push(src);
                }
            }
            existing.sources.sort_by_key(|s| {
                (
                    s.circuit_open,
                    s.latency_ms.unwrap_or(i64::MAX),
                    s.instance_name.clone(),
                )
            });
            if existing.merge_key.starts_with("fuzzy:") && existing.sources.len() >= 2 {
                existing.is_fuzzy_match = true;
            }
        } else {
            let pos = target.len();
            index_by_key.insert(work.merge_key.clone(), pos);
            target.push(work);
        }
    }
}
