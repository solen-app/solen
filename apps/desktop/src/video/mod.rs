//! 方向 A · 自适应全宽剧场影视功能区（`provides.video`）与同构片源管理（`video` / `torrent`）。
//!
//! 产品与架构契约：
//! - **浏览与搜索彻底分治**：海报墙默认锚定单一最优片源（记住上次选择或自动挑延迟最低健康源），
//!   直连单源 `< 1s` 秒出画面并原汁原味展示该片源原生一二级分类或 40+ 平铺分类矩阵；
//!   页内搜索默认跨全部已启用片源启动真流式并发检索（`CrossSourceSearchChunk`），最快片源 `< 1s`
//!   即刻出首屏并按四级确定性相关性排序平滑增量归并；
//! - **零阻塞缓存与健康容错**：各片源分类元数据经 SQLite 持久化缓存毫秒级读取，仅对当前选中片源
//!   按需单源后台刷新；取消旧词或单源半开探测绝不误熔断健康源；
//! - **18+ 显式控制**：永不静默吞掉用户自行导入的含成人标记片源，通过顶栏克制的 `18+` 开关显式掌控；
//! - **内置秒播与静默入队**：点击任意分集经故障切流直起内置无边框 `mpv`，批量选集经沉底磨砂坞静默入队。

mod detail;
mod instances_modal;
mod wall;

pub use wall::VideoStageProps;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, Focusable as _, PathPromptOptions,
    ScrollHandle, Subscription, Task as GpuiTask, Window, point, px,
};
use solen_app::plugin::{
    TorrentFileEntry, TorrentSearchItem, UiField, VideoBrowseQuery, VideoCategoryKind, VideoWork,
};
use solen_app::{
    BatchImportFormat, BatchImportPreview, CancellationToken, CrossSourceSearchChunk, FollowedWork,
    InstanceCatalogMeta, InstanceContractKind, MergedTorrentItem, MergedVideoWork,
    MergedWorkDetail, NewPluginInstance, PluginInfo, PluginInstance, PluginState, SourceQueryState,
    SourceQueryStatus, TaskId, TorrentSourceHit, UpdatePluginInstance, VideoCatalogTree,
    WorkSourceRef, build_catalog_tree, merge_torrent_hits, merge_video_works,
    sort_video_works_by_relevance, video_category_kind_code,
};

use crate::i18n;
use crate::tasks::{Tasks, TasksEvent};

/// 页内流式搜索防抖时长（毫秒）。
const INPAGE_SEARCH_DEBOUNCE_MS: u64 = 300;
/// 详情页分段选集每段包含的集数。
pub(super) const DETAIL_EPISODE_PAGE_SIZE: usize = 50;
/// 磁力搜索结果列表首屏默认渲染条数（超出提供分页与一键展开全部，兼顾完整度与渲染流畅度）。
pub(super) const DEFAULT_MAGNET_RENDER_LIMIT: usize = 30;
/// 磁力结果点击「显示更多」单次递增条数。
pub(super) const MAGNET_RENDER_PAGE_STEP: usize = 50;

/// 磁力搜索结果的排序维度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MagnetSortOrder {
    #[default]
    Seeders,
    Size,
    Published,
}

/// `VideoState` 向主窗口 `Shell` 发出的协同事件。
#[derive(Debug, Clone)]
pub enum VideoEvent {
    /// 打开插件管理页（供用户安装或管理连接器插件）。
    OpenPlugins,
    /// 在主窗口底部发送非阻断错误/告警提示（需手动关闭）。
    Tell(String),
    /// 在主窗口底部发送轻量成功反馈（3.5 秒后自动消失）。
    Toast(String),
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
    pub expanded_all_files: BTreeSet<String>,
    pub loading_files_hash: Option<String>,
    pub spec_filter: Option<String>,
    pub sort: MagnetSortOrder,
    pub visible_limit: usize,
}

/// 片源管理弹窗的工作视图（与 100+ 片源列表完全解耦，零滚动直达导入与新增）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstancesModalView {
    #[default]
    List,
    AddBatch,
    AddSingle,
}

/// 片源管理列表的健康状态筛选胶囊。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstancesStatusFilter {
    #[default]
    All,
    Online,
    Unhealthy,
    Disabled,
}

/// 同构片源管理与真多行批量导入弹窗状态（`video` 与 `torrent` 100% 复用）。
pub struct InstancesModalState {
    pub open: bool,
    pub tab: InstanceContractKind,
    pub view: InstancesModalView,
    pub selected_plugin_id: Option<String>,
    pub filter_input: Entity<InputState>,
    pub filter_query: String,
    pub status_filter: InstancesStatusFilter,
    pub batch_input: Entity<TextareaState>,
    pub batch_mark_adult: bool,
    pub batch_probing: bool,
    pub batch_preview: Option<BatchImportPreview>,
    pub batch_error: Option<String>,
    /// 按所选插件 `instances.fields` 动态构建的单条文本/密码输入实体（key -> InputState）。
    pub single_text_inputs: BTreeMap<String, Entity<InputState>>,
    /// 当所选插件未声明 `name` 字段时提供的可选自定义名称输入框。
    pub single_custom_name_input: Entity<InputState>,
    /// 按所选插件 `instances.fields` 动态构建的开关字段值（key -> bool）。
    pub single_toggle_values: BTreeMap<String, bool>,
    /// 按所选插件 `instances.fields` 动态构建的枚举字段当前值（key -> value）。
    pub single_enum_values: BTreeMap<String, String>,
    /// 按所选插件 `instances.fields` 动态构建的枚举字段默认值（key -> default_value）。
    pub single_enum_defaults: BTreeMap<String, String>,
    /// 当前单条表单已同步对应的 `(contract, plugin_id)`。
    pub single_fields_owner: Option<(InstanceContractKind, String)>,
    /// 单条手动添加探活在途取消令牌。
    pub single_cancel: Option<CancellationToken>,
    pub single_submitting: bool,
    pub single_error: Option<String>,
    pub probing_all: bool,
    pub probe_feedback: Option<String>,
    pub confirm_delete_id: Option<String>,
}

/// 影视功能区与同构片源管理器的实体状态。
pub struct VideoState {
    tasks: Entity<Tasks>,
    pub(super) video_instances: Vec<PluginInstance>,
    pub(super) torrent_instances: Vec<PluginInstance>,
    pub(super) followed_works: Vec<FollowedWork>,
    merge_splits: BTreeSet<String>,
    /// 是否显示已标记 `is_adult` 的片源（持久化至 SQLite `video_ui_prefs`）。
    pub(super) show_adult: bool,
    prefs_loaded: bool,
    /// 按 `(plugin_id, instance_id)` 缓存的影视源目录元数据（启动即从 SQLite 毫秒级同步载入）。
    pub(super) catalog_metas: Vec<InstanceCatalogMeta>,
    /// 100% 由当前选中片源的元数据动态生成的目录树与筛选器能力。
    pub(super) catalog_tree: VideoCatalogTree,
    /// 当前海报墙锚定的单片源实例 ID（仅当存在无实例直连插件且无实例时为 `None`）。
    pub(super) source_filter: Option<String>,
    pub(super) source_dropdown_open: bool,
    pub(super) source_dd_scroll: ScrollHandle,
    pub(super) source_filter_input: Entity<InputState>,
    pub(super) source_filter_query: String,
    /// 平铺分类大站（`> 12` 项）的全部分类矩阵浮层展开态。
    pub(super) flat_categories_open: bool,
    /// 当前选中的一级分类 ID（`"all"` / `"follow"` / 当前源原生分类 id）。
    pub(super) active_primary_id: String,
    /// 当前选中的二级子分类 ID（`None` 表示该一级分类下的全部）。
    pub(super) active_sub_id: Option<String>,
    pub(super) active_region: Option<String>,
    pub(super) active_year: Option<String>,
    pub(super) active_sort: Option<String>,
    pub(super) open_filter_menu: Option<VideoFilterMenu>,

    /// 顶部页内即时流式搜索状态（默认跨全部已启用片源，支持切换为仅当前源）。
    pub(super) search_input: Entity<InputState>,
    pub(super) search_query: String,
    pub(super) search_scope_all: bool,
    pub(super) search_loading: bool,
    pub(super) search_works: Vec<MergedVideoWork>,
    pub(super) search_works_arc: Arc<[MergedVideoWork]>,
    search_merge_pending: bool,
    search_merge_running: bool,
    pub(super) search_statuses: Vec<SourceQueryStatus>,
    pub(super) search_magnets: Vec<MergedTorrentItem>,
    pub(super) search_magnet_spec_filter: Option<String>,
    pub(super) search_magnet_sort: MagnetSortOrder,
    pub(super) search_magnet_limit: usize,
    pub(super) search_magnet_expanded_files: BTreeMap<String, Vec<TorrentFileEntry>>,
    pub(super) search_magnet_expanded_all_files: BTreeSet<String>,
    pub(super) search_magnet_loading_files_hash: Option<String>,
    pub(super) search_error: Option<String>,
    search_debounce: Option<GpuiTask<()>>,
    search_cancel: Option<CancellationToken>,
    pub(super) search_total_sources: usize,
    pub(super) search_completed_sources: usize,
    pub(super) search_total_video_sources: usize,
    pub(super) search_completed_video_sources: usize,
    pub(super) search_fastest_ms: Option<u64>,
    search_started_at: Option<Instant>,
    pub(super) search_elapsed_ms: Option<u64>,
    search_raw_video_hits: Vec<(WorkSourceRef, VideoWork)>,
    search_raw_torrent_hits: Vec<(TorrentSourceHit, TorrentSearchItem)>,

    /// 视口虚拟化海报墙、分页游标与首屏满行自动补齐状态。
    pub(super) wall_scroll: ScrollHandle,
    pub(super) wall_loading: bool,
    pub(super) wall_loading_more: bool,
    wall_auto_filled_once: bool,
    wall_prefetch_scheduled: bool,
    pub(super) wall_prefetch_paused: bool,
    pub(super) last_grid_cols: usize,
    pub(super) wall_works: Vec<MergedVideoWork>,
    pub(super) wall_works_arc: Arc<[MergedVideoWork]>,
    pub(super) wall_statuses: Vec<SourceQueryStatus>,
    pub(super) wall_next_cursors: BTreeMap<String, String>,
    pub(super) wall_has_more: bool,
    pub(super) wall_error: Option<String>,

    /// 作品详情页、分段选集、内置 mpv 秒播与批量静默下载状态。
    pub(super) active_work: Option<MergedVideoWork>,
    pub(super) detail_loading: bool,
    pub(super) detail_data: Option<Arc<MergedWorkDetail>>,
    pub(super) detail_error: Option<String>,
    pub(super) work_tab: WorkDetailTab,
    pub(super) active_source_instance_id: Option<String>,
    pub(super) active_line_id: Option<String>,
    pub(super) detail_ep_range_idx: usize,
    pub(super) detail_ep_ascending: bool,
    pub(super) batch_mode: bool,
    pub(super) confirm_batch_enqueue: bool,
    pub(super) selected_episodes: BTreeSet<String>,
    pub(super) queueing_episodes: BTreeSet<String>,
    pub(super) queued_episodes: BTreeSet<String>,
    pub(super) resolving_episode_key: Option<String>,
    pub(super) play_failover: Option<OnlinePlayFailoverState>,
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
    single_req_seq: u64,
    _subscriptions: Vec<Subscription>,
}

/// 单次点击在线秒播遇到远端流加载失败时最多连续自动切源的次数。
const MAX_STREAM_LOAD_FAILOVERS: usize = 3;

/// 在线秒播会话的跨线路/跨片源自动故障切换上下文。
#[derive(Debug, Clone)]
pub(super) struct OnlinePlayFailoverState {
    pub detail: Arc<MergedWorkDetail>,
    pub target: solen_app::EpisodeResolveTarget,
    pub current_stream_key: String,
    pub current_triple: (String, String, String),
    pub current_label: String,
    pub initial_failed_label: Option<String>,
    pub excluded_lines: BTreeSet<(String, String, String)>,
}

impl EventEmitter<VideoEvent> for VideoState {}

pub(super) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// 过滤采集站常见的无效默认低分（`<= 5.0`）与虚假满分占位（`10.0`），仅展示可信有效评分。
pub(super) fn display_rating(raw: Option<&str>) -> Option<&str> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: f32 = trimmed.parse().ok()?;
    (val.is_finite() && val > 5.0 && val < 9.95).then_some(trimmed)
}

/// 将插件返回的作品类型（英文语义代码或片源原生分类名）规范化：
/// - 保留源站原生可读中文分类（如「科幻片」「国产剧」「日韩动漫」），绝不退化为笼统「影视」；
/// - 仅将英文语义代码本地化；`"other"` 本地化为「其他」。
pub(crate) fn localize_kind_code(kind: &str) -> String {
    let trimmed = kind.trim();
    if trimmed.is_empty() {
        return tr!("其他", "其他", "Other").to_owned();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "movie" | "film" => tr!("电影", "電影", "Movie").to_owned(),
        "series" | "drama" | "tv" => tr!("剧集", "劇集", "Series").to_owned(),
        "anime" | "animation" => tr!("动漫", "動漫", "Anime").to_owned(),
        "variety" => tr!("综艺", "綜藝", "Variety").to_owned(),
        "doc" | "documentary" => tr!("纪录片", "紀錄片", "Documentary").to_owned(),
        "other" | "video" | "vod" => tr!("其他", "其他", "Other").to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// 将 `VideoCategoryKind` 本地化为面向用户的一级分类标签（`Other` 严格返回「其他」，绝不出现「影视 → 影视」）。
pub(super) fn localize_category_kind(kind: VideoCategoryKind) -> &'static str {
    match video_category_kind_code(kind) {
        "movie" => tr!("电影", "電影", "Movies"),
        "series" => tr!("剧集", "劇集", "Series"),
        "anime" => tr!("动漫", "動漫", "Anime"),
        "variety" => tr!("综艺", "綜藝", "Variety"),
        "doc" => tr!("纪录片", "紀錄片", "Documentary"),
        _ => tr!("其他", "其他", "Other"),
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

/// 判断磁力标题是否携带中文字幕标记。
pub(super) fn magnet_has_chinese_sub_tag(name: &str) -> bool {
    if [
        "中字",
        "中英",
        "简繁",
        "简中",
        "繁中",
        "国粤",
        "内封中",
        "内嵌中",
        "官方中",
        "雙語",
        "双语",
        "字幕",
    ]
    .iter()
    .any(|kw| name.contains(kw))
    {
        return true;
    }
    let up = name.to_ascii_uppercase();
    let has_token = up
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|t| matches!(t, "CHS" | "CHT" | "CHI" | "CHINESE" | "GB" | "BIG5"));
    has_token
        || up.contains("ZH-CN")
        || up.contains("ZH-TW")
        || up.contains("ZH-HANS")
        || up.contains("ZH-HANT")
}

/// 判断单条磁力资源是否匹配指定规格筛选码（`None` / `"4K"` / `"1080P"` / `"REMUX"` / `"SUB"`）。
pub(super) fn magnet_matches_spec_filter(item: &MergedTorrentItem, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some("4K") => {
            let u = item.name.to_ascii_uppercase();
            u.contains("2160P") || u.contains("4K") || u.contains("UHD")
        }
        Some("1080P") => {
            let u = item.name.to_ascii_uppercase();
            u.contains("1080P") || u.contains("1080I")
        }
        Some("REMUX") => {
            let u = item.name.to_ascii_uppercase();
            u.contains("REMUX")
                || u.contains("BLURAY")
                || u.contains("BLU-RAY")
                || u.contains("BDMV")
        }
        Some("SUB") => magnet_has_chinese_sub_tag(&item.name),
        _ => true,
    }
}

/// 对去重后的磁力结果按指定规格筛选并按选定维度排序。
pub(super) fn filter_and_sort_magnets<'a>(
    items: &'a [MergedTorrentItem],
    spec_filter: Option<&str>,
    sort: MagnetSortOrder,
) -> Vec<&'a MergedTorrentItem> {
    let mut out: Vec<&'a MergedTorrentItem> = items
        .iter()
        .filter(|it| magnet_matches_spec_filter(it, spec_filter))
        .collect();
    match sort {
        MagnetSortOrder::Seeders => {
            out.sort_by(|a, b| {
                b.seeders
                    .cmp(&a.seeders)
                    .then_with(|| b.hit_sources.len().cmp(&a.hit_sources.len()))
                    .then_with(|| b.size.cmp(&a.size))
                    .then_with(|| a.name.cmp(&b.name))
            });
        }
        MagnetSortOrder::Size => {
            out.sort_by(|a, b| {
                b.size
                    .cmp(&a.size)
                    .then_with(|| b.seeders.cmp(&a.seeders))
                    .then_with(|| a.name.cmp(&b.name))
            });
        }
        MagnetSortOrder::Published => {
            out.sort_by(|a, b| {
                let pa = a
                    .published_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let pb = b
                    .published_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match (pb, pa) {
                    (Some(tb), Some(ta)) => tb.cmp(ta).then_with(|| b.seeders.cmp(&a.seeders)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => b.seeders.cmp(&a.seeders),
                }
                .then_with(|| a.name.cmp(&b.name))
            });
        }
    }
    out
}

impl VideoState {
    pub fn new(tasks: Entity<Tasks>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "跨片源流式搜索片名、演员或编号…",
                    "跨片源串流搜尋片名、演員或編號…",
                    "Search across sources by title, cast, or ID…"
                )
            })
        });

        let source_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "筛选片源名称或域名…",
                    "篩選片源名稱或網域…",
                    "Filter sources by name or host…"
                )
            })
        });

        let modal_filter_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "搜索已添加片源名称或地址…",
                    "搜尋已新增片源名稱或位址…",
                    "Search configured sources by name or URL…"
                )
            })
        });

        let single_custom_name_input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!(
                    "留空则自动采用探活返回的站点名",
                    "留空則自動採用探活回傳的站點名",
                    "Leave blank to use verified site name"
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
                    let trimmed = next.trim();
                    if !trimmed.is_empty() {
                        let _ = this
                            .tasks
                            .read(cx)
                            .service()
                            .record_search_history(trimmed, "video");
                        this.run_inpage_search_stream(cx);
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {
                    cx.notify();
                }
            },
        );

        let source_filter_sub = cx.subscribe_in(
            &source_filter_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.source_filter_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );

        let modal_filter_sub = cx.subscribe_in(
            &modal_filter_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.modal.filter_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );

        let tasks_sub = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, _window, cx| match event {
                TasksEvent::PluginsChanged | TasksEvent::VideoStateChanged => {
                    let source_changed = this.reload_local_state(cx);
                    if this.has_visible_video_sources(cx) {
                        if source_changed {
                            this.refresh_active_source_catalog(false, cx);
                            this.refresh_wall(cx);
                        } else if this.catalog_tree.primaries.is_empty()
                            && this.source_filter.is_some()
                        {
                            this.refresh_active_source_catalog(false, cx);
                        }
                    } else {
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
            merge_splits: BTreeSet::new(),
            show_adult: false,
            prefs_loaded: false,
            catalog_metas: Vec::new(),
            catalog_tree: VideoCatalogTree::default(),
            source_filter: None,
            source_dropdown_open: false,
            source_dd_scroll: ScrollHandle::new(),
            source_filter_input,
            source_filter_query: String::new(),
            flat_categories_open: false,
            active_primary_id: "all".to_owned(),
            active_sub_id: None,
            active_region: None,
            active_year: None,
            active_sort: None,
            open_filter_menu: None,
            search_input,
            search_query: String::new(),
            search_scope_all: true,
            search_loading: false,
            search_works: Vec::new(),
            search_works_arc: Arc::from([]),
            search_merge_pending: false,
            search_merge_running: false,
            search_statuses: Vec::new(),
            search_magnets: Vec::new(),
            search_magnet_spec_filter: None,
            search_magnet_sort: MagnetSortOrder::Seeders,
            search_magnet_limit: DEFAULT_MAGNET_RENDER_LIMIT,
            search_magnet_expanded_files: BTreeMap::new(),
            search_magnet_expanded_all_files: BTreeSet::new(),
            search_magnet_loading_files_hash: None,
            search_error: None,
            search_debounce: None,
            search_cancel: None,
            search_total_sources: 0,
            search_completed_sources: 0,
            search_total_video_sources: 0,
            search_completed_video_sources: 0,
            search_fastest_ms: None,
            search_started_at: None,
            search_elapsed_ms: None,
            search_raw_video_hits: Vec::new(),
            search_raw_torrent_hits: Vec::new(),
            wall_scroll: ScrollHandle::new(),
            wall_loading: false,
            wall_loading_more: false,
            wall_auto_filled_once: false,
            wall_prefetch_scheduled: false,
            wall_prefetch_paused: false,
            last_grid_cols: 6,
            wall_works: Vec::new(),
            wall_works_arc: Arc::from([]),
            wall_statuses: Vec::new(),
            wall_next_cursors: BTreeMap::new(),
            wall_has_more: false,
            wall_error: None,
            active_work: None,
            detail_loading: false,
            detail_data: None,
            detail_error: None,
            work_tab: WorkDetailTab::Online,
            active_source_instance_id: None,
            active_line_id: None,
            detail_ep_range_idx: 0,
            detail_ep_ascending: true,
            batch_mode: false,
            confirm_batch_enqueue: false,
            selected_episodes: BTreeSet::new(),
            queueing_episodes: BTreeSet::new(),
            queued_episodes: BTreeSet::new(),
            resolving_episode_key: None,
            play_failover: None,
            batch_folder: None,
            magnet_state: WorkMagnetState::default(),
            modal: InstancesModalState {
                open: false,
                tab: InstanceContractKind::Video,
                view: InstancesModalView::List,
                selected_plugin_id: None,
                filter_input: modal_filter_input,
                filter_query: String::new(),
                status_filter: InstancesStatusFilter::All,
                batch_input,
                batch_mark_adult: false,
                batch_probing: false,
                batch_preview: None,
                batch_error: None,
                single_text_inputs: BTreeMap::new(),
                single_custom_name_input,
                single_toggle_values: BTreeMap::new(),
                single_enum_values: BTreeMap::new(),
                single_enum_defaults: BTreeMap::new(),
                single_fields_owner: None,
                single_cancel: None,
                single_submitting: false,
                single_error: None,
                probing_all: false,
                probe_feedback: None,
                confirm_delete_id: None,
            },
            catalog_req_seq: 0,
            wall_req_seq: 0,
            search_req_seq: 0,
            detail_req_seq: 0,
            magnet_req_seq: 0,
            play_req_seq: 0,
            batch_req_seq: 0,
            single_req_seq: 0,
            _subscriptions: vec![search_sub, source_filter_sub, modal_filter_sub, tasks_sub],
        };
        let _ = state.reload_local_state(cx);
        state
    }

    /// 返回当前 `show_adult` 开关下所有已启用且可见的影视片源实例。
    pub(super) fn visible_video_instances(&self) -> Vec<&PluginInstance> {
        self.video_instances
            .iter()
            .filter(|i| i.enabled && (self.show_adult || !i.is_adult))
            .collect()
    }

    /// 本机是否配置过任何标记为 `is_adult` 的影视片源（决定顶栏是否展示克制的 `18+` 显隐开关）。
    pub(super) fn has_any_adult_video_sources(&self) -> bool {
        self.video_instances.iter().any(|i| i.is_adult)
    }

    /// 刷新本地存储中的片源列表、偏好设置、持久化分类缓存与追更列表。
    /// 返回 `true` 表示当前浏览锚定片源发生了切换。
    pub fn reload_local_state(&mut self, cx: &mut Context<Self>) -> bool {
        let service = self.tasks.read(cx).service().clone();
        if !self.prefs_loaded {
            if let Ok(prefs) = service.get_video_ui_prefs() {
                self.show_adult = prefs.show_adult;
                if self.source_filter.is_none() {
                    self.source_filter = prefs.selected_instance_id;
                }
            }
            self.prefs_loaded = true;
        }
        if let Ok(list) = service.list_plugin_instances(Some(InstanceContractKind::Video)) {
            self.video_instances = list;
        }
        if let Ok(list) = service.list_plugin_instances(Some(InstanceContractKind::Torrent)) {
            self.torrent_instances = list;
        }
        if let Ok(list) = service.list_followed_works() {
            self.followed_works = list;
        }
        if let Ok(splits) = service.list_video_merge_splits() {
            self.merge_splits = splits;
        }
        if let Ok(cached) = service.cached_video_catalog_metas(self.show_adult) {
            let mut next_metas: Vec<InstanceCatalogMeta> = self
                .catalog_metas
                .iter()
                .filter(|m| m.instance_id.is_none())
                .cloned()
                .collect();
            next_metas.extend(cached);
            self.catalog_metas = next_metas;
        }
        let source_changed = self.ensure_active_browsing_source(cx);
        self.rebuild_catalog_tree();
        self.sync_followed_flags();
        cx.notify();
        source_changed
    }

    fn sync_wall_works_arc(&mut self) {
        self.wall_works_arc = Arc::from(self.wall_works.as_slice());
    }

    fn sync_search_works_arc(&mut self) {
        self.search_works_arc = Arc::from(self.search_works.as_slice());
    }

    fn sync_instance_latencies_from_statuses(&mut self, statuses: &[SourceQueryStatus]) {
        for st in statuses {
            let Some(inst_id) = st.instance_id.as_deref() else {
                continue;
            };
            let Some(slot) = self.video_instances.iter_mut().find(|i| i.id == inst_id) else {
                continue;
            };
            match &st.state {
                SourceQueryState::Ok { latency_ms, .. } => {
                    if let Some(ms) = i64::try_from(*latency_ms).ok().filter(|&m| m > 0) {
                        slot.last_latency_ms = Some(ms);
                    }
                    slot.consecutive_failures = 0;
                    slot.circuit_until_ms = None;
                }
                SourceQueryState::CircuitOpen { until_ms } => {
                    slot.circuit_until_ms = Some(*until_ms);
                }
                SourceQueryState::TimedOut { .. } | SourceQueryState::Failed { .. } => {
                    slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
                }
                SourceQueryState::Pending => {}
            }
        }
    }

    fn sync_followed_flags(&mut self) {
        let (wall_changed, search_changed) = {
            let followed_keys: BTreeSet<&str> = self
                .followed_works
                .iter()
                .map(|f| f.merge_key.as_str())
                .collect();
            let mut wc = false;
            for w in &mut self.wall_works {
                let want = followed_keys.contains(w.merge_key.as_str());
                if w.is_following != want {
                    w.is_following = want;
                    wc = true;
                }
            }
            let mut sc = false;
            for w in &mut self.search_works {
                let want = followed_keys.contains(w.merge_key.as_str());
                if w.is_following != want {
                    w.is_following = want;
                    sc = true;
                }
            }
            if let Some(w) = &mut self.active_work {
                w.is_following = followed_keys.contains(w.merge_key.as_str());
            }
            if let Some(d) = &mut self.detail_data {
                let want = followed_keys.contains(d.work.merge_key.as_str());
                if d.work.is_following != want {
                    Arc::make_mut(d).work.is_following = want;
                }
            }
            (wc, sc)
        };
        if wall_changed {
            self.sync_wall_works_arc();
        }
        if search_changed {
            self.sync_search_works_arc();
        }
    }

    /// 确保海报墙始终锚定在单一健康片源（记忆上次选择，否则自动挑延迟最低的健康片源；绝不默认聚合全量 30 源）。
    fn ensure_active_browsing_source(&mut self, cx: &Context<Self>) -> bool {
        let prev = self.source_filter.clone();
        let visible = self.visible_video_instances();
        if let Some(cur_id) = self.source_filter.as_deref()
            && visible.iter().any(|i| i.id == cur_id)
        {
            return false;
        }
        let now_ms = unix_now_ms();
        let best_id = visible
            .iter()
            .min_by_key(|inst| {
                let circuit = inst.is_circuit_open(now_ms);
                let unhealthy = circuit || inst.consecutive_failures > 0;
                let unprobed = !unhealthy && inst.last_latency_ms.is_none();
                let lat = inst
                    .last_latency_ms
                    .filter(|&m| m > 0)
                    .unwrap_or(i64::MAX / 2);
                (unhealthy, unprobed, inst.is_adult, lat, inst.name.as_str())
            })
            .map(|inst| inst.id.clone());

        self.source_filter = best_id;
        let changed = self.source_filter != prev;
        if changed {
            self.active_primary_id = "all".to_owned();
            self.active_sub_id = None;
            self.persist_ui_prefs(cx);
        }
        changed
    }

    fn persist_ui_prefs(&self, cx: &Context<Self>) {
        let _ = self
            .tasks
            .read(cx)
            .service()
            .set_video_ui_prefs(self.source_filter.clone(), self.show_adult);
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
        if self.source_dropdown_open
            && self
                .source_filter_input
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
            .filter_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            return true;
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
        if self
            .modal
            .single_custom_name_input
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
        if self.source_dropdown_open || self.flat_categories_open || self.open_filter_menu.is_some()
        {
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
        if self.source_dropdown_open || self.flat_categories_open || self.open_filter_menu.is_some()
        {
            self.source_dropdown_open = false;
            self.flat_categories_open = false;
            self.open_filter_menu = None;
            cx.notify();
        }
    }

    /// 进入影视功能区时：毫秒级同步载入 SQLite 分类缓存并仅对首次尚未请求过的单片源触发首屏拉取。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        let _ = self.reload_local_state(cx);
        if self.has_visible_video_sources(cx) {
            self.refresh_active_source_catalog(false, cx);
            if self.wall_works.is_empty()
                && self.wall_statuses.is_empty()
                && self.wall_error.is_none()
                && !self.wall_loading
            {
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

    /// 判断本机是否已配置至少一个已启用的影视片源（含当前隐藏中的 `is_adult` 源）。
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
        self.video_instances.iter().any(|inst| inst.enabled)
    }

    /// 判断在当前 `show_adult` 状态下是否有可浏览的影视片源。
    pub(super) fn has_visible_video_sources(&self, cx: &gpui_kit::App) -> bool {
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
        !self.visible_video_instances().is_empty()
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
            .any(|inst| inst.enabled && (self.show_adult || !inst.is_adult))
    }

    /// 返回当前契约下声明了非空 `instances.presets` 的已启用插件列表。
    pub(super) fn contract_plugins_with_presets(
        &self,
        contract: InstanceContractKind,
        cx: &gpui_kit::App,
    ) -> Vec<PluginInfo> {
        self.contract_plugins(contract, cx)
            .into_iter()
            .filter(|p| {
                p.provides
                    .as_ref()
                    .and_then(|pr| match contract {
                        InstanceContractKind::Video => {
                            pr.video.as_ref().and_then(|v| v.instances.as_ref())
                        }
                        InstanceContractKind::Torrent => {
                            pr.torrent.as_ref().and_then(|t| t.instances.as_ref())
                        }
                    })
                    .is_some_and(|inst| !inst.presets.is_empty())
            })
            .collect()
    }

    /// 当前管理契约下是否存在任意声明了非空 `presets` 的已启用插件。
    pub(super) fn has_contract_presets(
        &self,
        contract: InstanceContractKind,
        cx: &gpui_kit::App,
    ) -> bool {
        !self.contract_plugins_with_presets(contract, cx).is_empty()
    }

    /// 判断当前片源管理新增/批量导入页是否支持 `18+` 标记（影视契约默认支持，其他契约仅在声明了 `adult`/`is_adult`/`nsfw` 字段时显示）。
    pub(super) fn modal_supports_adult_flag(&self, cx: &gpui_kit::App) -> bool {
        if self.modal.tab == InstanceContractKind::Video {
            return true;
        }
        self.selected_modal_spec(cx).is_some_and(|spec| {
            spec.fields
                .iter()
                .any(|f| matches!(f.key(), "adult" | "is_adult" | "nsfw"))
        })
    }

    /// 判断已保存实例列表中某单行是否展示 `18+` 切换胶囊。
    pub(super) fn instance_supports_adult_flag(
        &self,
        inst: &PluginInstance,
        cx: &gpui_kit::App,
    ) -> bool {
        if inst.contract == InstanceContractKind::Video || inst.is_adult {
            return true;
        }
        self.contract_plugins(inst.contract, cx)
            .into_iter()
            .find(|p| p.id == inst.plugin_id)
            .and_then(|p| p.provides)
            .and_then(|pr| match inst.contract {
                InstanceContractKind::Video => pr.video.and_then(|v| v.instances),
                InstanceContractKind::Torrent => pr.torrent.and_then(|t| t.instances),
            })
            .is_some_and(|spec| {
                spec.fields
                    .iter()
                    .any(|f| matches!(f.key(), "adult" | "is_adult" | "nsfw"))
            })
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
        self.modal.single_enum_values.clear();
        self.modal.single_enum_defaults.clear();

        let fields = self
            .selected_modal_spec(cx)
            .map(|s| s.fields)
            .unwrap_or_default();

        if fields.is_empty() {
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
                    label_i18n,
                    placeholder,
                    placeholder_i18n,
                    value,
                    ..
                } => {
                    let ph = match placeholder {
                        Some(p) => i18n::plugin(&p, &placeholder_i18n).to_owned(),
                        None => i18n::plugin(&label, &label_i18n).to_owned(),
                    };
                    let input = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
                    if !value.is_empty() {
                        input.update(cx, |st, cx| st.set_value(value, window, cx));
                    }
                    self.modal.single_text_inputs.insert(key, input);
                }
                UiField::Password {
                    key,
                    label,
                    label_i18n,
                    placeholder,
                    placeholder_i18n,
                    ..
                } => {
                    let ph = match placeholder {
                        Some(p) => i18n::plugin(&p, &placeholder_i18n).to_owned(),
                        None => i18n::plugin(&label, &label_i18n).to_owned(),
                    };
                    let input =
                        cx.new(|cx| InputState::new(window, cx).placeholder(ph).masked(true));
                    self.modal.single_text_inputs.insert(key, input);
                }
                UiField::Bool { key, value, .. } => {
                    self.modal.single_toggle_values.insert(key, value);
                }
                UiField::Enum {
                    key,
                    options,
                    value,
                    ..
                } => {
                    let default_val = if options.iter().any(|o| o.value == value) {
                        value
                    } else {
                        options.first().map(|o| o.value.clone()).unwrap_or(value)
                    };
                    self.modal
                        .single_enum_defaults
                        .insert(key.clone(), default_val.clone());
                    self.modal.single_enum_values.insert(key, default_val);
                }
                UiField::Otp { .. } => {}
            }
        }
    }

    fn cancel_single_add_inflight(&mut self) {
        self.single_req_seq = self.single_req_seq.wrapping_add(1);
        if let Some(tok) = self.modal.single_cancel.take() {
            tok.cancel();
        }
        self.modal.single_submitting = false;
    }

    pub fn open_instances_modal(
        &mut self,
        tab: InstanceContractKind,
        prefer_add: bool,
        cx: &mut Context<Self>,
    ) {
        let _ = self.reload_local_state(cx);
        self.close_popups(cx);
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.cancel_single_add_inflight();
        self.modal.open = true;
        self.modal.tab = tab;
        let has_existing = match tab {
            InstanceContractKind::Video => !self.video_instances.is_empty(),
            InstanceContractKind::Torrent => !self.torrent_instances.is_empty(),
        };
        let plugins = self.contract_plugins(tab, cx);
        self.modal.view = if (!has_existing || prefer_add) && !plugins.is_empty() {
            InstancesModalView::AddBatch
        } else {
            InstancesModalView::List
        };
        self.modal.status_filter = InstancesStatusFilter::All;
        self.modal.batch_mark_adult = false;
        self.modal.batch_probing = false;
        self.modal.batch_preview = None;
        self.modal.batch_error = None;
        self.modal.single_submitting = false;
        self.modal.single_error = None;
        self.modal.probe_feedback = None;
        self.modal.confirm_delete_id = None;
        self.modal.selected_plugin_id = plugins.first().map(|p| p.id.clone());
        self.modal.single_fields_owner = None;
        cx.notify();
    }

    pub(super) fn switch_modal_tab(&mut self, tab: InstanceContractKind, cx: &mut Context<Self>) {
        if self.modal.tab == tab {
            return;
        }
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.cancel_single_add_inflight();
        self.modal.tab = tab;
        let plugins = self.contract_plugins(tab, cx);
        let has_existing = match tab {
            InstanceContractKind::Video => !self.video_instances.is_empty(),
            InstanceContractKind::Torrent => !self.torrent_instances.is_empty(),
        };
        self.modal.view = if !has_existing && !plugins.is_empty() {
            InstancesModalView::AddBatch
        } else {
            InstancesModalView::List
        };
        self.modal.status_filter = InstancesStatusFilter::All;
        self.modal.selected_plugin_id = plugins.first().map(|p| p.id.clone());
        self.modal.single_fields_owner = None;
        self.modal.batch_mark_adult = false;
        self.modal.batch_probing = false;
        self.modal.batch_preview = None;
        self.modal.batch_error = None;
        self.modal.single_submitting = false;
        self.modal.single_error = None;
        self.modal.confirm_delete_id = None;
        cx.notify();
    }

    pub(super) fn set_modal_view(&mut self, view: InstancesModalView, cx: &mut Context<Self>) {
        if self.modal.view == view {
            return;
        }
        if self.modal.view == InstancesModalView::AddSingle {
            self.cancel_single_add_inflight();
        }
        self.modal.view = view;
        self.modal.batch_error = None;
        self.modal.single_error = None;
        self.modal.confirm_delete_id = None;
        cx.notify();
    }

    pub(super) fn set_modal_status_filter(
        &mut self,
        filter: InstancesStatusFilter,
        cx: &mut Context<Self>,
    ) {
        if self.modal.status_filter == filter {
            return;
        }
        self.modal.status_filter = filter;
        self.modal.confirm_delete_id = None;
        cx.notify();
    }

    pub(super) fn clear_modal_filter_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal.filter_query.clear();
        self.modal
            .filter_input
            .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
        cx.notify();
    }

    pub(super) fn select_modal_plugin(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.modal.selected_plugin_id.as_deref() == Some(plugin_id.as_str()) {
            return;
        }
        self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
        self.cancel_single_add_inflight();
        self.modal.selected_plugin_id = Some(plugin_id);
        self.modal.single_fields_owner = None;
        self.modal.batch_mark_adult = false;
        self.modal.batch_probing = false;
        self.modal.batch_preview = None;
        self.modal.batch_error = None;
        self.modal.single_submitting = false;
        self.modal.single_error = None;
        cx.notify();
    }

    pub fn close_instances_modal(&mut self, cx: &mut Context<Self>) {
        if self.modal.open {
            self.batch_req_seq = self.batch_req_seq.wrapping_add(1);
            self.cancel_single_add_inflight();
            self.modal.open = false;
            self.modal.batch_probing = false;
            self.modal.confirm_delete_id = None;
            cx.notify();
        }
    }

    // -----------------------------------------------------------------------
    // 18+ 内容显隐切换、单片源目录按需刷新与目录树构建
    // -----------------------------------------------------------------------

    /// 切换顶栏 `18+` 片源显隐开关并立即持久化、更新片源列表与当前检索/浏览内容。
    pub(super) fn toggle_show_adult(&mut self, cx: &mut Context<Self>) {
        self.set_show_adult(!self.show_adult, cx);
    }

    pub(super) fn set_show_adult(&mut self, next: bool, cx: &mut Context<Self>) {
        if self.show_adult == next {
            return;
        }
        self.show_adult = next;
        self.close_popups(cx);
        self.persist_ui_prefs(cx);

        let service = self.tasks.read(cx).service().clone();
        if let Ok(cached) = service.cached_video_catalog_metas(self.show_adult) {
            self.catalog_metas = cached;
        }
        let source_changed = self.ensure_active_browsing_source(cx);
        self.rebuild_catalog_tree();

        // 若关闭 18+ 且当前停留在纯成人作品详情页，立即安全退回海报墙
        if !self.show_adult
            && let Some(work) = &self.active_work
        {
            let adult_ids: BTreeSet<&str> = self
                .video_instances
                .iter()
                .filter(|i| i.is_adult)
                .map(|i| i.id.as_str())
                .collect();
            if !work.sources.is_empty()
                && work
                    .sources
                    .iter()
                    .all(|s| adult_ids.contains(s.instance_id.as_str()))
            {
                self.clear_active_work_state();
            }
        }

        if !self.search_query.trim().is_empty() {
            self.run_inpage_search_stream(cx);
        } else if !self.has_visible_video_sources(cx) {
            self.wall_works.clear();
            self.sync_wall_works_arc();
            self.wall_has_more = false;
        } else if source_changed || self.wall_works.is_empty() {
            self.refresh_active_source_catalog(false, cx);
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    /// 仅对当前选中的单个片源按需拉取并持久化原生分类（SQLite 缓存未过期时不发网络请求；绝不广播 30 源）。
    pub(super) fn refresh_active_source_catalog(
        &mut self,
        force_refresh: bool,
        cx: &mut Context<Self>,
    ) {
        self.catalog_req_seq = self.catalog_req_seq.wrapping_add(1);
        let seq = self.catalog_req_seq;
        let service = self.tasks.read(cx).service().clone();
        if let Some(inst_id) = self.source_filter.clone() {
            let handle = service.refresh_video_catalog_meta_for_instance(inst_id, force_refresh);
            cx.spawn(async move |this, cx| {
                let res = handle.await;
                let _ = this.update(cx, move |this, cx| {
                    if this.catalog_req_seq != seq {
                        return;
                    }
                    if let Ok(Ok(Some(meta))) = res {
                        this.upsert_catalog_meta(meta);
                        this.rebuild_catalog_tree();
                        cx.notify();
                    }
                });
            })
            .detach();
            return;
        }

        // 无实例直连插件兜底路径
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

    fn upsert_catalog_meta(&mut self, meta: InstanceCatalogMeta) {
        if let Some(slot) = self
            .catalog_metas
            .iter_mut()
            .find(|m| m.plugin_id == meta.plugin_id && m.instance_id == meta.instance_id)
        {
            *slot = meta;
        } else {
            self.catalog_metas.push(meta);
        }
    }

    fn rebuild_catalog_tree(&mut self) {
        self.catalog_tree = build_catalog_tree(&self.catalog_metas, self.source_filter.as_deref());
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
        self.detail_ep_range_idx = 0;
        self.detail_ep_ascending = true;
        self.batch_mode = false;
        self.confirm_batch_enqueue = false;
        self.selected_episodes.clear();
        self.queueing_episodes.clear();
        self.queued_episodes.clear();
        self.magnet_state = WorkMagnetState::default();
    }

    /// 切换浏览主片源（单片源直连，自动记住选择，并按需单源拉取原生目录 + 立即清空旧海报展示骨架）。
    pub fn select_source(&mut self, instance_id: Option<String>, cx: &mut Context<Self>) {
        self.close_popups(cx);
        if let Some(ref target_id) = instance_id
            && self
                .video_instances
                .iter()
                .any(|i| i.id == *target_id && i.is_adult)
            && !self.show_adult
        {
            self.show_adult = true;
            if let Ok(cached) = self
                .tasks
                .read(cx)
                .service()
                .cached_video_catalog_metas(true)
            {
                self.catalog_metas = cached;
            }
        }
        self.source_filter = instance_id;
        self.active_primary_id = "all".to_owned();
        self.active_sub_id = None;
        self.active_region = None;
        self.active_year = None;
        self.active_sort = None;
        self.clear_active_work_state();
        self.persist_ui_prefs(cx);
        self.rebuild_catalog_tree();
        self.refresh_active_source_catalog(false, cx);
        if !self.search_query.trim().is_empty() && !self.search_scope_all {
            self.run_inpage_search_stream(cx);
        } else {
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_source_dropdown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_filter_menu = None;
        self.flat_categories_open = false;
        self.source_dropdown_open = !self.source_dropdown_open;
        if self.source_dropdown_open {
            self.source_filter_query.clear();
            self.source_filter_input.update(cx, |inp, cx| {
                inp.set_value(String::new(), window, cx);
                inp.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn select_primary_category(&mut self, primary_id: String, cx: &mut Context<Self>) {
        self.close_popups(cx);
        self.active_primary_id = primary_id;
        self.active_sub_id = None;
        self.clear_active_work_state();
        if self.active_primary_id != "follow" && self.has_visible_video_sources(cx) {
            self.refresh_wall(cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_follow_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_popups(cx);
        self.clear_active_work_state();
        let was_searching = !self.search_query.trim().is_empty();
        if was_searching {
            self.clear_inpage_search(window, cx);
        }
        if !was_searching && self.active_primary_id == "follow" {
            self.active_primary_id = "all".to_owned();
            if self.has_visible_video_sources(cx) {
                self.refresh_wall(cx);
            }
        } else {
            self.active_primary_id = "follow".to_owned();
            self.active_sub_id = None;
            self.wall_scroll.set_offset(point(px(0.), px(0.)));
        }
        cx.notify();
    }

    pub(super) fn select_sub_category(&mut self, sub_id: Option<String>, cx: &mut Context<Self>) {
        self.close_popups(cx);
        self.active_sub_id = sub_id;
        if self.active_primary_id != "follow" && self.has_visible_video_sources(cx) {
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
        self.close_popups(cx);
        if !self.search_query.trim().is_empty() {
            self.clear_inpage_search(window, cx);
        } else {
            self.refresh_wall(cx);
        }
    }

    /// 返回当前选中的分类或筛选可读名称；若停留在「全部」且无任何筛选条件则返回 `None`。
    pub(super) fn active_category_display_label(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if self.active_primary_id != "all"
            && self.active_primary_id != "follow"
            && let Some(primary) = self
                .catalog_tree
                .primaries
                .iter()
                .find(|p| p.id == self.active_primary_id)
        {
            parts.push(primary.label.clone());
            if let Some(sub_id) = self.active_sub_id.as_deref()
                && let Some(sub) = primary.children.iter().find(|c| c.id == sub_id)
            {
                parts.push(sub.label.clone());
            }
        }
        if let Some(r) = &self.active_region {
            parts.push(r.clone());
        }
        if let Some(y) = &self.active_year {
            parts.push(y.clone());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// 重置当前选中片源的冷却状态并立即重新探测其目录与首屏海报墙。
    pub(super) fn retry_current_source(&mut self, cx: &mut Context<Self>) {
        if let Some(inst_id) = self.source_filter.clone() {
            let _ = self
                .tasks
                .read(cx)
                .service()
                .reset_plugin_instance_circuit(&inst_id);
            let _ = self.reload_local_state(cx);
        }
        self.refresh_active_source_catalog(true, cx);
        self.refresh_wall(cx);
    }

    /// 一键停用当前异常片源并自动切换至下一个健康片源（可在片源管理中随时重新开启）。
    pub(super) fn disable_current_source(&mut self, cx: &mut Context<Self>) {
        let Some(inst_id) = self.source_filter.clone() else {
            return;
        };
        let inst_name = self
            .video_instances
            .iter()
            .find(|i| i.id == inst_id)
            .map(|i| i.name.clone())
            .unwrap_or_else(|| inst_id.clone());
        self.toggle_instance_enabled(inst_id, false, cx);
        cx.emit(VideoEvent::Toast(tr_format!(
            "已停用「{inst_name}」，可在片源管理中随时重新开启",
            "已停用「{inst_name}」，可在片源管理中隨時重新開啟",
            "Disabled \"{inst_name}\". You can re-enable it anytime in Sources."
        )));
    }

    /// 批量停用指定契约下所有已启用但近期连接失败或冷却中的异常片源。
    pub(super) fn disable_unhealthy_instances(
        &mut self,
        tab: InstanceContractKind,
        cx: &mut Context<Self>,
    ) {
        let now_ms = unix_now_ms();
        let target_ids: Vec<String> = match tab {
            InstanceContractKind::Video => &self.video_instances,
            InstanceContractKind::Torrent => &self.torrent_instances,
        }
        .iter()
        .filter(|i| i.enabled && (i.is_circuit_open(now_ms) || i.consecutive_failures > 0))
        .map(|i| i.id.clone())
        .collect();
        if target_ids.is_empty() {
            return;
        }
        let service = self.tasks.read(cx).service().clone();
        let mut disabled_cnt = 0usize;
        for id in target_ids {
            if service
                .update_plugin_instance(UpdatePluginInstance {
                    id,
                    name: None,
                    fields: None,
                    enabled: Some(false),
                    is_adult: None,
                })
                .is_ok()
            {
                disabled_cnt += 1;
            }
        }
        let source_changed = self.reload_local_state(cx);
        if tab == InstanceContractKind::Video {
            if self.has_visible_video_sources(cx) && source_changed {
                self.refresh_active_source_catalog(false, cx);
                self.refresh_wall(cx);
            } else if !self.has_visible_video_sources(cx) {
                self.wall_works.clear();
                self.sync_wall_works_arc();
            }
        }
        self.modal.probe_feedback = Some(tr_format!(
            "已停用 {disabled_cnt} 个异常片源，可随时在列表中重新开启",
            "已停用 {disabled_cnt} 個異常片源，可隨時在列表中重新開啟",
            "Disabled {disabled_cnt} unhealthy source(s). Re-enable them anytime below."
        ));
        cx.notify();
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

    /// 拉取当前单片源海报墙第一页（清空旧海报以立即展示暗场骨架网格，并重置滚动位置与满行补齐标记）。
    pub fn refresh_wall(&mut self, cx: &mut Context<Self>) {
        self.wall_scroll.set_offset(point(px(0.), px(0.)));
        self.wall_auto_filled_once = false;
        self.wall_prefetch_scheduled = false;
        self.wall_prefetch_paused = false;
        self.fetch_wall_page(false, cx);
    }

    /// 拉取海报墙下一页并增量合并去重（用户主动点击加载更多时解除自动预取熔断暂停）。
    pub(super) fn load_more_wall(&mut self, cx: &mut Context<Self>) {
        if self.wall_loading || self.wall_loading_more || !self.wall_has_more {
            return;
        }
        self.wall_prefetch_paused = false;
        self.fetch_wall_page(true, cx);
    }

    /// 供虚拟滚动画布在接近底部 2 行时调度无缝预取（每帧防抖；失败或空增量页后暂停自动预取防死循环）。
    pub(super) fn schedule_wall_prefetch(&mut self, cx: &mut Context<Self>) {
        if self.wall_prefetch_scheduled
            || self.wall_prefetch_paused
            || !self.wall_has_more
            || self.wall_loading
            || self.wall_loading_more
        {
            return;
        }
        self.wall_prefetch_scheduled = true;
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |this, cx| {
                this.wall_prefetch_scheduled = false;
                if !this.wall_prefetch_paused {
                    this.load_more_wall(cx);
                }
            });
        });
    }

    fn fetch_wall_page(&mut self, append: bool, cx: &mut Context<Self>) {
        self.wall_req_seq = self.wall_req_seq.wrapping_add(1);
        let seq = self.wall_req_seq;
        if append {
            self.wall_loading_more = true;
        } else {
            self.wall_scroll.set_offset(point(px(0.), px(0.)));
            self.wall_loading = true;
            self.wall_loading_more = false;
            self.wall_works.clear();
            self.sync_wall_works_arc();
            self.wall_error = None;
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
        let include_adult = self.show_adult;
        let handle = service.video_browse_fanout_with_options(
            query,
            per_source_cats,
            cursors,
            only_inst,
            include_adult,
        );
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
                            .any(|s| matches!(s.state, SourceQueryState::Ok { .. }));
                        if append {
                            if !any_ok && result.works.is_empty() {
                                this.wall_prefetch_paused = true;
                                cx.emit(VideoEvent::Tell(
                                    tr!(
                                        "加载下一页超时或片源暂不可用，请稍后重试",
                                        "載入下一頁逾時或片源暫不可用，請稍後重試",
                                        "Loading next page timed out; please retry"
                                    )
                                    .to_owned(),
                                ));
                            } else {
                                let before_len = this.wall_works.len();
                                merge_append_works(&mut this.wall_works, result.works);
                                if this.wall_works.len() == before_len {
                                    // 后续页无新增不重复作品时暂停自动预取，避免在底部无滚动连拉数百页
                                    this.wall_prefetch_paused = true;
                                }
                            }
                        } else {
                            this.wall_works = result.works;
                        }
                        this.sync_instance_latencies_from_statuses(&result.statuses);
                        this.wall_statuses = result.statuses;
                        this.wall_next_cursors = result.next_cursors;
                        this.wall_has_more = result.has_more;
                        this.sync_followed_flags();
                        this.sync_wall_works_arc();
                        if !append {
                            let _ = this.reload_local_state(cx);
                        }

                        // 首屏满行自动补齐：若第 1 页条数在当前列数下出现右下角残行黑洞（如 20 条 @ 6 列）
                        // 且存在下一页游标，静默连拉第 2 页一次补齐满行。
                        let cols = this.last_grid_cols.max(1);
                        let needs_autofill = !append
                            && !this.wall_auto_filled_once
                            && this.wall_has_more
                            && !this.wall_works.is_empty()
                            && (!this.wall_works.len().is_multiple_of(cols)
                                || this.wall_works.len() < cols * 3);
                        if needs_autofill {
                            this.wall_auto_filled_once = true;
                            this.fetch_wall_page(true, cx);
                        }
                    }
                    Ok(Err(err)) => {
                        if !append {
                            this.wall_error = Some(i18n::error(&err));
                        } else {
                            this.wall_prefetch_paused = true;
                            cx.emit(VideoEvent::Tell(i18n::error(&err)));
                        }
                    }
                    Err(err) => {
                        if !append {
                            this.wall_error = Some(err.to_string());
                        } else {
                            this.wall_prefetch_paused = true;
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
    // 影视页内真流式跨源搜索（300ms 防抖、取消旧词立停、随到随显、四级相关性排序）
    // -----------------------------------------------------------------------

    pub(super) fn toggle_search_scope(&mut self, cx: &mut Context<Self>) {
        self.search_scope_all = !self.search_scope_all;
        if !self.search_query.trim().is_empty() {
            self.run_inpage_search_stream(cx);
        }
        cx.notify();
    }

    fn cancel_active_search_stream(&mut self) {
        self.search_debounce = None;
        if let Some(tok) = self.search_cancel.take() {
            tok.cancel();
        }
        self.search_req_seq = self.search_req_seq.wrapping_add(1);
    }

    fn on_inpage_search_changed(&mut self, next_text: String, cx: &mut Context<Self>) {
        self.cancel_active_search_stream();
        self.search_query = next_text;
        let trimmed = self.search_query.trim().to_owned();
        if trimmed.is_empty() {
            self.clear_search_results_state();
            cx.notify();
            return;
        }
        if self.active_work.is_some() {
            self.clear_active_work_state();
        }
        self.search_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(INPAGE_SEARCH_DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.search_query.trim().is_empty() {
                    this.run_inpage_search_stream(cx);
                }
            });
        }));
        cx.notify();
    }

    fn clear_search_results_state(&mut self) {
        self.search_loading = false;
        self.search_works.clear();
        self.search_works_arc = Arc::from([]);
        self.search_merge_pending = false;
        self.search_merge_running = false;
        self.search_statuses.clear();
        self.search_magnets.clear();
        self.search_magnet_limit = DEFAULT_MAGNET_RENDER_LIMIT;
        self.search_magnet_expanded_files.clear();
        self.search_magnet_expanded_all_files.clear();
        self.search_magnet_loading_files_hash = None;
        self.search_error = None;
        self.search_total_sources = 0;
        self.search_completed_sources = 0;
        self.search_total_video_sources = 0;
        self.search_completed_video_sources = 0;
        self.search_fastest_ms = None;
        self.search_started_at = None;
        self.search_elapsed_ms = None;
        self.search_raw_video_hits.clear();
        self.search_raw_torrent_hits.clear();
    }

    pub(super) fn clear_inpage_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_active_search_stream();
        self.search_query.clear();
        self.clear_search_results_state();
        self.search_input
            .update(cx, |st, cx| st.set_value(String::new(), window, cx));
        self.wall_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    /// 启动真流式跨源并发检索：最快片源 `< 1s` 首屏直出，其余源随到随按相关性归并更新。
    pub(super) fn run_inpage_search_stream(&mut self, cx: &mut Context<Self>) {
        let q = self.search_query.trim().to_owned();
        if q.is_empty() {
            return;
        }
        self.cancel_active_search_stream();
        self.clear_search_results_state();
        self.wall_scroll.set_offset(point(px(0.), px(0.)));

        let seq = self.search_req_seq;
        let has_video = self.has_visible_video_sources(cx);
        let scope_all = self.search_scope_all || !has_video;
        let has_torrent = scope_all && self.has_configured_torrent_sources(cx);
        if !has_video && !has_torrent {
            cx.notify();
            return;
        }

        self.search_loading = true;
        self.search_started_at = Some(Instant::now());

        let only_inst = if scope_all {
            None
        } else {
            self.source_filter.clone()
        };
        let include_adult = self.show_adult;
        let service = self.tasks.read(cx).service().clone();
        let (mut rx, cancel) = service.start_cross_source_search_scoped(
            q.clone(),
            has_video,
            has_torrent,
            include_adult,
            only_inst,
        );
        self.search_cancel = Some(cancel);

        cx.spawn(async move |this, cx| {
            while let Some(chunk) = rx.recv().await {
                let q_chunk = q.clone();
                let keep_going = this.update(cx, move |this, cx| {
                    if this.search_req_seq != seq {
                        return false;
                    }
                    match chunk {
                        CrossSourceSearchChunk::Started {
                            video_sources,
                            torrent_sources,
                        } => {
                            this.search_total_video_sources = video_sources;
                            this.search_total_sources =
                                video_sources.saturating_add(torrent_sources);
                        }
                        CrossSourceSearchChunk::VideoHits { status, works } => {
                            this.search_completed_video_sources =
                                this.search_completed_video_sources.saturating_add(1);
                            this.search_completed_sources =
                                this.search_completed_sources.saturating_add(1);
                            if this.search_total_video_sources < this.search_completed_video_sources
                            {
                                this.search_total_video_sources =
                                    this.search_completed_video_sources;
                            }
                            if this.search_total_sources < this.search_completed_sources {
                                this.search_total_sources = this.search_completed_sources;
                            }
                            if !works.is_empty() && this.search_fastest_ms.is_none() {
                                this.search_fastest_ms = this.search_started_at.map(|t| {
                                    u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX)
                                });
                            }
                            this.search_statuses.push(status);
                            if !works.is_empty() {
                                this.search_raw_video_hits.extend(works);
                                this.schedule_background_search_merge(seq, q_chunk, cx);
                            }
                        }
                        CrossSourceSearchChunk::TorrentHits { status, items } => {
                            this.search_completed_sources =
                                this.search_completed_sources.saturating_add(1);
                            if this.search_total_sources < this.search_completed_sources {
                                this.search_total_sources = this.search_completed_sources;
                            }
                            this.search_statuses.push(status);
                            if !items.is_empty() {
                                this.search_raw_torrent_hits.extend(items);
                                this.search_magnets =
                                    merge_torrent_hits(this.search_raw_torrent_hits.clone());
                            }
                        }
                        CrossSourceSearchChunk::Done => {
                            this.search_loading = false;
                            this.search_elapsed_ms = this.search_started_at.map(|t| {
                                u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX)
                            });
                            this.search_cancel = None;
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
                if this.search_req_seq == seq {
                    this.search_loading = false;
                    if this.search_elapsed_ms.is_none() {
                        this.search_elapsed_ms = this
                            .search_started_at
                            .map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
                    }
                    this.search_cancel = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 将跨源流式搜索的 Union-Find 合并与相关性排序卸载至后台线程池，合并高频微批，保持 UI 线程零卡顿。
    fn schedule_background_search_merge(
        &mut self,
        seq: u64,
        query: String,
        cx: &mut Context<Self>,
    ) {
        if self.search_merge_running {
            self.search_merge_pending = true;
            return;
        }
        self.search_merge_running = true;
        self.search_merge_pending = false;
        let raw_hits = self.search_raw_video_hits.clone();
        let splits = self.merge_splits.clone();
        let followed: BTreeSet<String> = self
            .followed_works
            .iter()
            .map(|f| f.merge_key.clone())
            .collect();
        let query_bg = query.clone();
        let compute = cx.background_executor().spawn(async move {
            let mut merged = merge_video_works(raw_hits, &splits, &followed);
            sort_video_works_by_relevance(&mut merged, &query_bg);
            let arc: Arc<[MergedVideoWork]> = Arc::from(merged.as_slice());
            (merged, arc)
        });
        cx.spawn(async move |this, cx| {
            let (merged, arc) = compute.await;
            let _ = this.update(cx, move |this, cx| {
                if this.search_req_seq != seq {
                    this.search_merge_running = false;
                    this.search_merge_pending = false;
                    return;
                }
                this.search_works = merged;
                this.search_works_arc = arc;
                this.search_merge_running = false;
                if this.search_merge_pending {
                    this.schedule_background_search_merge(seq, query, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // 作品详情、内置 mpv 秒播、静默单集/批量入队与磁力联动
    // -----------------------------------------------------------------------

    /// 打开指定影视作品的详情页，同时并发拉取跨源线路与自动关联高清磁力源。
    pub fn open_work(
        &mut self,
        mut work: MergedVideoWork,
        tab: WorkDetailTab,
        cx: &mut Context<Self>,
    ) {
        self.close_popups(cx);
        self.clear_active_work_state();

        let seq = self.detail_req_seq;
        let service = self.tasks.read(cx).service().clone();
        let followed_idx = self
            .followed_works
            .iter()
            .position(|f| f.merge_key == work.merge_key);
        if work.is_following || followed_idx.is_some() {
            work.is_following = true;
            if let Some(idx) = followed_idx {
                let had_new = self.followed_works[idx].new_episodes_count > 0;
                self.followed_works[idx].new_episodes_count = 0;
                if had_new {
                    let unique_cnt = self.followed_works[idx].unique_episode_count();
                    work.update_badge = (unique_cnt > 0).then(|| {
                        tr_format!(
                            "已更新至 {unique_cnt} 集",
                            "已更新至 {unique_cnt} 集",
                            "{unique_cnt} episodes"
                        )
                    });
                }
            }
            match service.mark_followed_work_seen(&work.merge_key) {
                Ok(_) => {
                    if let Ok(list) = service.list_followed_works() {
                        self.followed_works = list;
                    }
                }
                Err(err) => {
                    cx.emit(VideoEvent::Tell(i18n::error(&err)));
                }
            }
        }

        self.active_work = Some(work.clone());
        self.work_tab = tab;
        self.detail_loading = true;
        self.active_source_instance_id = work.sources.first().map(|s| s.instance_id.clone());
        self.active_line_id = None;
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
                        for grp in &detail.source_groups {
                            if let Some(slot) = this
                                .video_instances
                                .iter_mut()
                                .find(|i| i.id == grp.source.instance_id)
                            {
                                if let Some(ms) = grp.source.latency_ms.filter(|&m| m > 0) {
                                    slot.last_latency_ms = Some(ms);
                                }
                                if !grp.source.circuit_open && !grp.lines.is_empty() {
                                    slot.consecutive_failures = 0;
                                    slot.circuit_until_ms = None;
                                }
                            }
                        }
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
                        this.detail_ep_range_idx = 0;
                        this.active_work = Some(detail.work.clone());
                        this.detail_data = Some(Arc::new(detail));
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

    pub(super) fn load_search_magnet_files(
        &mut self,
        item: MergedTorrentItem,
        cx: &mut Context<Self>,
    ) {
        let hash = item.infohash.clone();
        if self.search_magnet_expanded_files.contains_key(&hash) {
            self.search_magnet_expanded_files.remove(&hash);
            self.search_magnet_expanded_all_files.remove(&hash);
            cx.notify();
            return;
        }
        let req_seq = self.search_req_seq;
        self.search_magnet_loading_files_hash = Some(hash.clone());
        let service = self.tasks.read(cx).service().clone();
        let handle = service.torrent_source_files(item);
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.search_req_seq != req_seq {
                    return;
                }
                if this.search_magnet_loading_files_hash.as_deref() == Some(hash.as_str()) {
                    this.search_magnet_loading_files_hash = None;
                }
                if let Ok(Ok(files_res)) = res {
                    this.search_magnet_expanded_files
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
            .map(|d| solen_app::video::collect_unique_episodes_across_sources(&d.source_groups))
            .unwrap_or_default();
        let service = self.tasks.read(cx).service();
        match service.toggle_follow_work(&work, known_eps, false) {
            Ok(on) => {
                let _ = self.reload_local_state(cx);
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
                cx.emit(VideoEvent::Toast(msg));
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
                if let Ok(splits) = service.list_video_merge_splits() {
                    self.merge_splits = splits;
                }
                cx.emit(VideoEvent::Toast(
                    tr!(
                        "已拆分为各片源独立条目",
                        "已拆分為各片源獨立項目",
                        "Split into separate source entries"
                    )
                    .to_owned(),
                ));
                self.back_to_wall(cx);
                if !self.search_query.trim().is_empty() {
                    self.run_inpage_search_stream(cx);
                } else {
                    self.refresh_wall(cx);
                }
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
                let _ = this.reload_local_state(cx);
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
                        cx.emit(VideoEvent::Toast(msg));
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
        self.play_failover = None;
        self.launch_episode_resolve_attempt(
            detail,
            solen_app::EpisodeResolveTarget {
                preferred_instance_id: inst_id,
                preferred_line_id: line_id,
                episode_id: ep_id,
                episode_name: ep_name,
            },
            BTreeSet::new(),
            None,
            None,
            cx,
        );
    }

    /// 当内置 `mpv` 打开远端流报 `StreamLoadFailed` 时，若当前作品同一集仍有未尝试的备用线路或合并片源，自动无缝切往下一候选。
    pub fn try_failover_on_stream_load_failed(
        &mut self,
        failed_stream_key: &str,
        fallback_failure_msg: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut st) = self.play_failover.take() else {
            return false;
        };
        let still_on_work = self
            .active_work
            .as_ref()
            .is_some_and(|w| w.merge_key == st.detail.work.merge_key);
        if !still_on_work
            || st.current_stream_key != failed_stream_key
            || st.excluded_lines.len() >= MAX_STREAM_LOAD_FAILOVERS
        {
            return false;
        }
        st.excluded_lines.insert(st.current_triple);
        if !solen_app::has_untried_video_episode_candidate(
            &st.detail,
            &st.target,
            &st.excluded_lines,
        ) {
            return false;
        }
        let initial_label = st.initial_failed_label.or(Some(st.current_label));
        self.launch_episode_resolve_attempt(
            st.detail,
            st.target,
            st.excluded_lines,
            initial_label,
            Some(fallback_failure_msg),
            cx,
        );
        true
    }

    fn launch_episode_resolve_attempt(
        &mut self,
        detail: Arc<MergedWorkDetail>,
        target: solen_app::EpisodeResolveTarget,
        excluded_lines: BTreeSet<(String, String, String)>,
        initial_failed_label: Option<String>,
        fallback_failure_msg: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.play_req_seq = self.play_req_seq.wrapping_add(1);
        let seq = self.play_req_seq;
        let work_merge_key = detail.work.merge_key.clone();
        let stream_key = episode_stream_key(
            &work_merge_key,
            &target.preferred_instance_id,
            &target.preferred_line_id,
            &target.episode_id,
        );
        self.resolving_episode_key = Some(stream_key.clone());
        let work_title = detail.work.title.clone();
        let detail_for_state = detail.clone();
        let target_for_state = target.clone();
        let excluded_for_state = excluded_lines.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle = service.video_resolve_with_failover_excluding(
            (*detail).clone(),
            target,
            excluded_lines,
            initial_failed_label,
        );
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                if this.resolving_episode_key.as_deref() == Some(stream_key.as_str()) {
                    this.resolving_episode_key = None;
                }
                if this.play_req_seq != seq {
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok(resolved)) => {
                        let switched_from = resolved.switched_from.clone();
                        if let Some(prev) = &switched_from {
                            cx.emit(VideoEvent::Toast(tr_format!(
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
                        this.play_failover = Some(OnlinePlayFailoverState {
                            detail: detail_for_state,
                            target: target_for_state,
                            current_stream_key: final_key.clone(),
                            current_triple: (
                                resolved.plugin_id.clone(),
                                resolved.instance_id.clone(),
                                resolved.line_id.clone(),
                            ),
                            current_label: format!(
                                "{} / {}",
                                resolved.instance_name, resolved.line_name
                            ),
                            initial_failed_label: switched_from,
                            excluded_lines: excluded_for_state,
                        });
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
                    Ok(Err(err)) => {
                        let msg = if let Some(primary) = fallback_failure_msg {
                            format!("{primary}（{}）", i18n::error(&err))
                        } else {
                            i18n::error(&err)
                        };
                        cx.emit(VideoEvent::Tell(msg));
                    }
                    Err(err) => {
                        let msg = fallback_failure_msg.unwrap_or_else(|| err.to_string());
                        cx.emit(VideoEvent::Tell(msg));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 单集静默加入下载队列（绝不踢离当前影视详情页，防连点重复入队）。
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
        if self.queued_episodes.contains(&queued_key)
            || !self.queueing_episodes.insert(queued_key.clone())
        {
            return;
        }
        let ep_name_msg = ep_name.clone();
        let folder = self.batch_folder.clone();
        let service = self.tasks.read(cx).service().clone();
        let handle = service.enqueue_video_episode(
            (*detail).clone(),
            inst_id,
            line_id,
            ep_id,
            ep_name,
            folder,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = handle.await;
            let _ = this.update(cx, move |this, cx| {
                this.queueing_episodes.remove(&queued_key);
                match res {
                    Ok(Ok((_task_id, _resolved))) => {
                        this.queued_episodes.insert(queued_key);
                        cx.emit(VideoEvent::QueuedSilently(tr_format!(
                            "已将「{work_title} · {ep_name_msg}」加入下载队列",
                            "已將「{work_title} · {ep_name_msg}」加入下載佇列",
                            "Queued \"{work_title} · {ep_name_msg}\""
                        )));
                    }
                    Ok(Err(err)) => cx.emit(VideoEvent::Tell(i18n::error(&err))),
                    Err(err) => cx.emit(VideoEvent::Tell(err.to_string())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 批量多选静默加入下载队列（`>= 10` 集二次确认防误触，支持自选保存目录与云离线，绝不踢离影视详情页）。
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
        if chosen.len() >= 10 && !self.confirm_batch_enqueue {
            self.confirm_batch_enqueue = true;
            cx.notify();
            return;
        }
        let total = chosen.len();
        let work_merge_key = detail.work.merge_key.clone();
        let folder = self.batch_folder.clone();
        let service = self.tasks.read(cx).service().clone();
        self.confirm_batch_enqueue = false;
        self.batch_mode = false;
        self.selected_episodes.clear();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let mut ok_keys = Vec::new();
            let mut ok_tasks = Vec::new();
            let mut last_err: Option<String> = None;
            for (ep_id, ep_name) in chosen {
                let handle = service.enqueue_video_episode(
                    (*detail).clone(),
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
    // 片源管理、默认预置恢复、18+ 标记切换与真多行批量导入
    // -----------------------------------------------------------------------

    pub(super) fn restore_default_instances(&mut self, cx: &mut Context<Self>) {
        let tab = self.modal.tab;
        let plugins = self.contract_plugins_with_presets(tab, cx);
        if plugins.is_empty() {
            return;
        }
        let service = self.tasks.read(cx).service().clone();
        let mut restored_total = 0usize;
        let mut last_err: Option<String> = None;
        for plugin in &plugins {
            match service.restore_preset_instances(&plugin.id, tab) {
                Ok(list) => restored_total += list.len(),
                Err(err) => last_err = Some(i18n::error(&err)),
            }
        }
        if let Some(err) = last_err
            && restored_total == 0
        {
            self.modal.probe_feedback = Some(err);
            cx.notify();
            return;
        }
        self.modal.view = InstancesModalView::List;
        self.modal.status_filter = InstancesStatusFilter::All;
        let source_changed = self.reload_local_state(cx);
        if tab == InstanceContractKind::Video
            && self.has_visible_video_sources(cx)
            && (source_changed || self.wall_works.is_empty())
        {
            self.refresh_active_source_catalog(false, cx);
            self.refresh_wall(cx);
        }
        let msg = tr_format!(
            "已恢复 {restored_total} 个默认预置源",
            "已恢復 {restored_total} 個預設預置源",
            "Restored {restored_total} default preset source(s)"
        );
        self.modal.probe_feedback = Some(msg.clone());
        cx.emit(VideoEvent::Toast(msg));
        cx.notify();
    }

    pub(super) fn toggle_batch_mark_adult(&mut self, cx: &mut Context<Self>) {
        let next = !self.modal.batch_mark_adult;
        self.modal.batch_mark_adult = next;
        if let Some(ref mut preview) = self.modal.batch_preview {
            solen_app::video::set_batch_preview_adult_all(preview, next);
        }
        cx.notify();
    }

    pub(super) fn toggle_batch_preview_item_adult(
        &mut self,
        slot_index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref mut preview) = self.modal.batch_preview
            && let Some(cur) = preview.items.get(slot_index).map(|i| i.is_adult)
        {
            solen_app::video::set_batch_preview_item_adult(preview, slot_index, !cur);
            cx.notify();
        }
    }

    pub(super) fn toggle_instance_adult(
        &mut self,
        id: String,
        is_adult: bool,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.update_plugin_instance(UpdatePluginInstance {
            id,
            name: None,
            fields: None,
            enabled: None,
            is_adult: Some(is_adult),
        }) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            let source_changed = self.reload_local_state(cx);
            if self.has_visible_video_sources(cx) {
                if source_changed {
                    self.refresh_active_source_catalog(false, cx);
                    self.refresh_wall(cx);
                }
            } else {
                self.wall_works.clear();
                self.sync_wall_works_arc();
            }
            if is_adult && !self.show_adult {
                cx.emit(VideoEvent::Toast(
                    tr!(
                        "已标记为 18+ 片源（当前已隐藏，可在顶栏开启 18+ 显示）",
                        "已標記為 18+ 片源（目前已隱藏，可在頂欄開啟 18+ 顯示）",
                        "Marked as 18+ (currently hidden; toggle 18+ in the top bar to show)"
                    )
                    .to_owned(),
                ));
            }
        }
    }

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
                    Ok(Ok(mut preview)) => {
                        if this.modal.batch_mark_adult {
                            solen_app::video::set_batch_preview_adult_all(&mut preview, true);
                        }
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
                self.modal.batch_mark_adult = false;
                self.modal.view = InstancesModalView::List;
                self.modal.status_filter = InstancesStatusFilter::All;
                let _ = self.reload_local_state(cx);
                if self.modal.tab == InstanceContractKind::Video
                    && self.has_visible_video_sources(cx)
                {
                    self.refresh_active_source_catalog(false, cx);
                    self.refresh_wall(cx);
                }
                cx.emit(VideoEvent::Toast(tr_format!(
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
        if self.modal.single_submitting {
            return;
        }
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
        for (key, val) in &self.modal.single_enum_values {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                fields.insert(key.clone(), serde_json::Value::String(trimmed.to_owned()));
            }
        }
        for (key, input) in &self.modal.single_text_inputs {
            let val = input.read(cx).value().trim().to_owned();
            if !val.is_empty() {
                fields.insert(key.clone(), serde_json::Value::String(val));
            }
        }
        let mut is_adult = false;
        for (key, &val) in &self.modal.single_toggle_values {
            if key == "adult" || key == "is_adult" || key == "nsfw" {
                is_adult = val;
            }
            fields.insert(key.clone(), serde_json::Value::Bool(val));
        }

        let explicit_name = fields
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let custom = self
                    .modal
                    .single_custom_name_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_owned();
                (!custom.is_empty()).then_some(custom)
            });
        let primary_url = solen_app::extract_primary_url_from_fields(&fields).unwrap_or_default();
        let fallback_name = explicit_name.clone().unwrap_or_else(|| {
            if primary_url.is_empty() {
                tr!("未命名片源", "未命名片源", "Untitled source").to_owned()
            } else {
                solen_app::default_display_name_from_url(&primary_url)
            }
        });

        self.cancel_single_add_inflight();
        let seq = self.single_req_seq;
        let cancel = CancellationToken::new();
        self.modal.single_cancel = Some(cancel.clone());
        self.modal.single_submitting = true;
        self.modal.single_error = None;
        let tab = self.modal.tab;
        let service = self.tasks.read(cx).service().clone();
        let handle = service.validate_and_add_plugin_instance(
            NewPluginInstance {
                plugin_id: pid,
                contract: tab,
                name: fallback_name,
                fields,
                enabled: true,
                is_adult,
            },
            explicit_name,
            cancel,
        );
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                if this.single_req_seq != seq {
                    return;
                }
                this.modal.single_cancel = None;
                this.modal.single_submitting = false;
                match res {
                    Ok(Ok(inst)) => {
                        for input in this.modal.single_text_inputs.values() {
                            input.update(cx, |st, cx| st.set_value(String::new(), window, cx));
                        }
                        this.modal
                            .single_custom_name_input
                            .update(cx, |st, cx| st.set_value(String::new(), window, cx));
                        for val in this.modal.single_toggle_values.values_mut() {
                            *val = false;
                        }
                        this.modal.single_enum_values = this.modal.single_enum_defaults.clone();
                        this.modal.view = InstancesModalView::List;
                        this.modal.status_filter = InstancesStatusFilter::All;
                        this.modal.single_error = None;
                        let _ = this.reload_local_state(cx);
                        if this.modal.tab == InstanceContractKind::Video
                            && this.has_visible_video_sources(cx)
                        {
                            this.refresh_active_source_catalog(false, cx);
                            this.refresh_wall(cx);
                        }
                        let sname = inst.name;
                        cx.emit(VideoEvent::Toast(tr_format!(
                            "校验通过，已添加「{sname}」",
                            "校驗通過，已新增「{sname}」",
                            "Verified and added \"{sname}\""
                        )));
                    }
                    Ok(Err(err)) => {
                        this.modal.single_error = Some(i18n::error(&err));
                    }
                    Err(err) => {
                        this.modal.single_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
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
            let source_changed = self.reload_local_state(cx);
            if self.has_visible_video_sources(cx) && source_changed {
                self.refresh_active_source_catalog(false, cx);
                self.refresh_wall(cx);
            } else if !self.has_visible_video_sources(cx) {
                self.wall_works.clear();
                self.sync_wall_works_arc();
            }
        }
    }

    pub(super) fn reset_instance_circuit(&mut self, id: String, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.reset_plugin_instance_circuit(&id) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            let _ = self.reload_local_state(cx);
            if self.source_filter.as_deref() == Some(id.as_str()) {
                self.refresh_active_source_catalog(true, cx);
            }
            cx.emit(VideoEvent::Toast(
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
        self.modal.confirm_delete_id = None;
        let service = self.tasks.read(cx).service();
        if let Err(err) = service.delete_plugin_instance(&id) {
            cx.emit(VideoEvent::Tell(i18n::error(&err)));
        } else {
            let source_changed = self.reload_local_state(cx);
            if self.has_visible_video_sources(cx) {
                if source_changed {
                    self.refresh_active_source_catalog(false, cx);
                    self.refresh_wall(cx);
                }
            } else {
                self.wall_works.clear();
                self.sync_wall_works_arc();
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
                let _ = this.reload_local_state(cx);
                match res {
                    Ok(Ok(statuses)) => {
                        let ok_cnt = statuses
                            .iter()
                            .filter(|s| matches!(s.state, SourceQueryState::Ok { .. }))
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
    pub show_adult: Option<bool>,
    pub source_dropdown: Option<bool>,
    pub flat_categories: Option<bool>,
    pub scroll_y: Option<f32>,
}

impl VideoState {
    /// 供控制协议自动化切换片源、分类、页内搜索、18+ 开关、滚屏、批量模式、弹窗或详情页状态。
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
            show_adult,
            source_dropdown,
            flat_categories,
            scroll_y,
        } = req;
        if let Some(sa) = show_adult {
            self.set_show_adult(sa, cx);
        }
        if let Some(tab) = instances_tab {
            self.modal.tab = if tab == "torrent" {
                InstanceContractKind::Torrent
            } else {
                InstanceContractKind::Video
            };
        }
        if let Some(open) = instances_modal {
            if open {
                self.open_instances_modal(self.modal.tab, false, cx);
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
                if search.is_none() && !self.search_query.trim().is_empty() {
                    self.clear_inpage_search(window, cx);
                }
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
                self.run_inpage_search_stream(cx);
            }
        }
        if let Some(open_dd) = source_dropdown {
            self.open_filter_menu = None;
            self.flat_categories_open = false;
            self.source_dropdown_open = open_dd;
            if open_dd {
                self.source_filter_query.clear();
                self.source_filter_input
                    .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
            }
        }
        if let Some(open_fc) = flat_categories {
            self.open_filter_menu = None;
            self.source_dropdown_open = false;
            self.flat_categories_open = open_fc;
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
                        .search_works
                        .first()
                        .or_else(|| self.wall_works.first())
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
        if let Some(y) = scroll_y {
            let clamped = y.max(0.);
            self.wall_scroll.set_offset(point(px(0.), px(-clamped)));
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
            let incoming_better_poster = match (existing.poster.as_deref(), work.poster.as_deref())
            {
                (None, Some(_)) => true,
                (Some(cur), Some(inc)) => cur.starts_with("http://") && inc.starts_with("https://"),
                _ => false,
            };
            if incoming_better_poster {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_magnet(
        hash_byte: u8,
        name: &str,
        size: u64,
        seeders: u64,
        published_at: Option<&str>,
    ) -> MergedTorrentItem {
        let infohash = format!("{hash_byte:02x}").repeat(20);
        MergedTorrentItem {
            magnet_uri: format!("magnet:?xt=urn:btih:{infohash}"),
            infohash,
            name: name.to_owned(),
            size,
            seeders,
            leechers: 2,
            files_count: Some(3),
            published_at: published_at.map(str::to_owned),
            category: None,
            hit_sources: Vec::new(),
        }
    }

    #[test]
    fn magnet_spec_filters_and_sorting_work_accurately() {
        let items = vec![
            mk_magnet(
                1,
                "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.Atmos.CHS-Group",
                64_000_000_000,
                85,
                Some("2026-04-10"),
            ),
            mk_magnet(
                2,
                "Dune.Part.Two.2024.1080p.WEB-DL.H264-ENG",
                6_500_000_000,
                420,
                Some("2026-05-01"),
            ),
            mk_magnet(
                3,
                "沙丘2.2024.4K.HDR.中英双语字幕",
                18_000_000_000,
                210,
                Some("2026-04-22"),
            ),
        ];

        assert_eq!(
            filter_and_sort_magnets(&items, Some("4K"), MagnetSortOrder::Seeders).len(),
            2
        );
        assert_eq!(
            filter_and_sort_magnets(&items, Some("1080P"), MagnetSortOrder::Seeders).len(),
            1
        );
        assert_eq!(
            filter_and_sort_magnets(&items, Some("REMUX"), MagnetSortOrder::Seeders).len(),
            1
        );
        // 中字筛选精准识别 CHS 与中文「字幕」，不误中 ENG
        let sub_hits = filter_and_sort_magnets(&items, Some("SUB"), MagnetSortOrder::Seeders);
        assert_eq!(sub_hits.len(), 2);
        assert_eq!(sub_hits[0].seeders, 210);
        assert_eq!(sub_hits[1].seeders, 85);

        // 按文件体积降序
        let by_size = filter_and_sort_magnets(&items, None, MagnetSortOrder::Size);
        assert_eq!(by_size[0].size, 64_000_000_000);
        assert_eq!(by_size[1].size, 18_000_000_000);
        assert_eq!(by_size[2].size, 6_500_000_000);

        // 按发布时间降序
        let by_pub = filter_and_sort_magnets(&items, None, MagnetSortOrder::Published);
        assert_eq!(by_pub[0].published_at.as_deref(), Some("2026-05-01"));
        assert_eq!(by_pub[1].published_at.as_deref(), Some("2026-04-22"));
        assert_eq!(by_pub[2].published_at.as_deref(), Some("2026-04-10"));
    }
}
