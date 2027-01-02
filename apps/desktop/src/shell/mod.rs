//! 主窗口：顶栏下面，左边一栏是粘贴栏与分组的任务列表，右边是选中任务的舞台；没有任务时是待机（圆盘在正中，粘贴栏
//! 在它下面）。窗口窄时一次只显示一栏：先是列表，点一项进它的舞台。设置占满顶栏以下，退出的询问盖在整个窗口上。提示在
//! 列表一栏的底部。任务的状态在 [`crate::tasks`] 里，这里管这个窗口自己的状态与事件；粘贴、对任务的操作、按键、退出时的
//! 询问与各块的画法在子模块里。

mod acts;
mod batch;
mod choosing;
mod column;
mod keys;
#[cfg(target_os = "macos")]
pub use keys::OpenSettings;
mod list;
mod live_stage;
mod multi;
mod notices;
mod operations;
mod output;
mod paste;
mod plugin_login;
mod popovers;
mod preview;
mod quit;
mod skeleton;
mod standby;
mod task_proxy;
mod title_bar;
mod web_page;

pub use self::keys::key_bindings;
pub(crate) use self::output::destination_space;
pub use self::quit::Leave;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Context, Entity, ExternalPaths, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, UniformListScrollHandle, Window, div, px,
};
use hs_m3u8_core::Url;
use solen_app::{BatchId, ChecksumMatch, ChecksumMode, Offer, Settings, Status, TaskId};
use solen_instance::Handoff;

use self::keys::PasteLink;
pub use self::list::{By, waiting};
use self::list::{ListEvent, SelectedItem, TaskList};
use self::paste::{HomeMode, InlinePostprocessView, PasteBar, PasteEvent};
use self::popovers::SpeedPopoverState;
use self::quit::Question;
use self::skeleton::Layout;
use crate::backdrop::{self, Backdrop};
use crate::headers::HeadersEditor;
use crate::main_window::clipboard_monitor;
use crate::pages::{Host, Pages};
use crate::places::{PlacesEvent, PlacesState, WorkspaceSection};
use crate::player::Player;
use crate::plugins::{PluginTarget, PluginsEvent, PluginsView};
use crate::settings::{Section, SettingsEvent, SettingsView};
use crate::stage;
use crate::tasks::{Pasted, Row, Submitted, Tasks, TasksEvent};
use crate::theme;
use crate::toolbox::{ToolboxEvent, ToolboxView};
use crate::updates::Updates;
use crate::video::{VideoEvent, VideoState};
use crate::widgets;

/// 列表一栏离窗口左边多远、与右边的间距、离顶栏多远。
const COLUMN_LEFT: f32 = 16.;
const COLUMN_TOP: f32 = 8.;
/// 列表一栏的宽（方向 A 拍板收敛）：窗口宽的 31%，限在 396–448 之间。
const COLUMN_MIN: f32 = 396.;
const COLUMN_MAX: f32 = 448.;

/// 窗口的最小宽与最小高。
pub const MIN_WIDTH: f32 = 560.;
pub const MIN_HEIGHT: f32 = 640.;
/// 双栏要的最小窗口宽：收到最窄的列表一栏与右边的舞台。
const TWO_COLUMNS: f32 = COLUMN_LEFT + COLUMN_MIN + skeleton::STAGE_ROOM;

/// 窗口窄，放不下列表与舞台两栏：一次只显示一栏，设置的分组在上面。
pub fn single_column(window: &Window) -> bool {
    f32::from(window.viewport_size().width) < TWO_COLUMNS
}

/// 双栏、窗口宽 `width` 时列表一栏的宽：31%，限在 [`COLUMN_MIN`] 到 [`COLUMN_MAX`]；右边放不下舞台时先收这一栏。
fn column_width(width: f32) -> f32 {
    (width * 0.31)
        .clamp(COLUMN_MIN, COLUMN_MAX)
        .min(width - COLUMN_LEFT - skeleton::STAGE_ROOM)
        .max(COLUMN_MIN)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Submission {
    Manual,
    Clipboard,
    Background,
}

/// 收到新建预览批次事件时的左侧列表与舞台焦点决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchCreatedFocus {
    /// 保持现有选中，不抢占用户焦点
    Keep,
    /// 在用户正编辑输入时静默切到新批次，避免抢走输入框焦点
    SelectQuietly,
    /// 清除可能隐藏目标的筛选，切换舞台并聚焦新批次预览
    Reveal,
}

fn batch_created_focus_action(
    replacing_selected: bool,
    has_selection: bool,
    is_multi: bool,
    busy_editing: bool,
    matches_filters: bool,
) -> BatchCreatedFocus {
    if is_multi {
        return BatchCreatedFocus::Keep;
    }
    if replacing_selected {
        if busy_editing {
            if matches_filters {
                BatchCreatedFocus::SelectQuietly
            } else {
                BatchCreatedFocus::Keep
            }
        } else {
            BatchCreatedFocus::Reveal
        }
    } else if !has_selection && !busy_editing {
        BatchCreatedFocus::Reveal
    } else {
        BatchCreatedFocus::Keep
    }
}

fn pasted_target(pasted: &Pasted) -> Option<TaskId> {
    pasted
        .created
        .first()
        .copied()
        .or_else(|| pasted.refused.iter().find_map(|refusal| refusal.existing))
}

/// 剪贴板里一条待用户确认的链接。
struct Clip {
    /// 剪贴板里的原文：用它时照原样粘贴
    text: String,
    /// 认出的地址
    url: Url,
}

/// 占满顶栏以下的覆层：设置页、插件页与无损工具箱互斥，之间直接切换时保留最初的焦点。
enum Overlay {
    Settings(Entity<SettingsView>),
    Plugins(Entity<PluginsView>),
    Toolbox(Entity<ToolboxView>),
}

/// 开着的覆层（设置页或插件页）。
struct OpenOverlay {
    kind: Overlay,
    /// 打开之前的焦点：完全关上时回到那里
    before: Option<FocusHandle>,
    _subscription: Subscription,
}

/// 舞台上当前任务关联的时间段关键帧裁切起止输入框。
pub(super) struct StageClipInputs {
    pub id: TaskId,
    pub since: u64,
    pub start: Entity<InputState>,
    pub end: Entity<InputState>,
    pub _subs: Vec<Subscription>,
}

/// 主窗口打开着的轻量弹出层（互斥，Esc 或点外面关闭）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Popover {
    GlobalSpeed,
    TaskSpeed(TaskId),
    MultiSpeed,
    Concurrency,
    KindFilter,
    MultiMore,
    UpdateReady,
    /// 新建下载页「下载后处理 ▾」真实浮动下拉菜单
    StandbyPostprocess,
    /// 进行中/暂停中任务舞台的「下载后处理 ▾」真实浮动下拉菜单
    TaskPostprocess(TaskId),
    /// 新建首页「直播预约」模式下展开的参数真实浮动下拉菜单
    LiveResDropdown(popovers::LiveResDropdown),
}

/// 主窗口的视图：任务状态在 [`Tasks`] 里，这里是这个窗口自己的（粘贴栏、列表、舞台上的选择、设置页）。
pub struct Shell {
    tasks: Entity<Tasks>,
    /// 为任务开着的内置网页
    pages: Entity<Pages>,
    /// 应用级内置边下边播播放器（全局持有，切任务不中断）
    player: Entity<Player>,
    in_tray: bool,
    /// 更新：顶栏有新版本时提示，设置页里装
    updates: Entity<Updates>,
    /// 分组的任务列表，持有选中的任务
    list: Entity<TaskList>,
    paste: Entity<PasteBar>,
    /// 列表工具行的搜索框
    search_input: Entity<InputState>,
    /// 「位置」原生功能区与 `⌘K` 统一浮层状态
    places: Entity<PlacesState>,
    /// 「影视」原生功能区与影视/磁力同构多源实例管理器状态
    video: Entity<VideoState>,
    /// 当前顶层功能区分段（`下载 · 影视 · 浏览` 左栏顶冠常驻）
    section: WorkspaceSection,
    /// 各浮动下拉菜单触发器的窗口坐标测量存储
    anchors: widgets::AnchorStore,
    /// 打开着的轻量弹出层
    popover: Option<Popover>,
    /// 限速弹出层的编辑状态（与 `popover` 联动）
    speed_popover: Option<SpeedPopoverState>,
    /// 新建首页当前激活的工作模式（`立即下载` / `直播预约`）
    home_mode: HomeMode,
    /// 新建首页「直播预约」模式下的守候参数草稿
    home_live_draft: popovers::HomeLiveDraft,
    /// 新建首页「立即下载」输入栏内嵌后处理触发器的渲染快照
    inline_pp: Rc<RefCell<InlinePostprocessView>>,
    /// 新建下载页当前选择的下载后处理绑定（默认按自动规则匹配）
    new_download_postprocess: solen_app::TaskPostprocessBinding,
    /// 已完成任务底栏 `[媒体处理 | ▾]` 展开的快速套用预设浮层
    media_process_menu: Option<TaskId>,
    /// 批量暂停或移除前确认
    confirm_bulk: Option<multi::PendingBulk>,
    outputs: HashMap<TaskId, output::Draft>,
    focus_output: Option<TaskId>,
    recent_folders: Vec<PathBuf>,
    /// 完成页核对校验值的输入框与已记录信号的比对记录
    checksum_input: Option<(TaskId, Entity<InputState>)>,
    checksum_input_sub: Option<Subscription>,
    checksum_logged: HashMap<TaskId, String>,
    /// 点播任务关键帧时间段裁切的起止时刻输入框
    clip_inputs: Option<StageClipInputs>,
    /// 重名询问的改名输入框（任务编号、进入时刻、输入框）
    duplicate_input: Option<(TaskId, u64, Entity<InputState>)>,
    duplicate_input_sub: Option<Subscription>,
    /// 换源输入框、脱敏 cURL 命令记录与错误提示
    replace_input: Option<(TaskId, Entity<InputState>)>,
    replace_input_sub: Option<Subscription>,
    replace_command: Option<(TaskId, SharedString, String)>,
    replace_error: Option<(TaskId, String)>,
    replace_strict_full: bool,
    /// 焦点没落在别处时在主窗口上：按键经它处理（见 keys）
    focus: FocusHandle,
    /// 舞台的：在它上面时上下键换一档
    stage_focus: FocusHandle,
    /// 开着的设置页或插件页
    overlay: Option<OpenOverlay>,
    /// 单栏时正看着选中的任务；否则看着列表
    viewing: bool,
    /// 正在问的要不要退出与面板的焦点
    question: Option<Question>,
    question_focus: FocusHandle,
    /// 文件列表（选文件、云离线的文件）滚到哪
    files_scroll: UniformListScrollHandle,
    cloud_scroll: UniformListScrollHandle,
    home: Option<PathBuf>,
    /// 剪贴板里一条还不是任务的链接
    clipboard: Option<Clip>,
    /// 设置：待机时写新任务经哪里走，做种时写停止条件；打开窗口、关上设置时重读，读不出时为原因
    configured: Result<Settings, String>,
    /// 窗口的动态背景
    backdrop: Backdrop,
    /// 背景刷新代次：切入/切出托盘时递增，防止快速切换叠加多条自续链
    backdrop_epoch: u64,
    /// 静止期 33ms 节流唤醒任务（受持有而非 detach，切入托盘时立即取消）
    backdrop_timer: Option<gpui_kit::Task<()>>,
    /// 点过一次「放弃任务」、等着再点一次确认的任务
    confirm_discard: Option<TaskId>,
    /// 点开了「更多」的任务与当前菜单项列表（挂载于根浮层自动向上翻转展开）
    more: Option<(TaskId, Vec<stage::MoreItem>)>,
    /// 点开了底栏「边下边播 / 播放」分体下拉菜单的任务、是否已完成与探测到的本机外部播放器列表
    play_menu: Option<(TaskId, bool, Vec<crate::player::locate::ExternalPlayer>)>,
    /// 正在改请求头的停着的任务与编辑框
    editing_headers: Option<(TaskId, Entity<HeadersEditor>)>,
    task_proxy: Option<task_proxy::Editor>,
    /// BT 任务的诊断（见 skeleton 的诊断一节）
    diagnosis: Option<skeleton::Diagnosis>,
    /// BT 任务动态管理文件面板状态
    torrent_files: Option<skeleton::TorrentFilesPanel>,
    /// 已完成点播视频零视频流量补字幕面板状态
    subtitle_append: Option<skeleton::SubtitleAppendPanel>,
    /// 「调整裁切并重试」新建任务进入选轨舞台时待预填的起止时间
    pending_clip_prefill: HashMap<TaskId, (String, String)>,
    /// BT 选项（顺序下载 / 首尾块优先）切换报错
    torrent_options_error: Option<(TaskId, String)>,
    /// 本地 HTTP Range 边下边播最近生成的流地址或报错
    stream_feedback: Option<(TaskId, Result<String, String>)>,
    /// 磁力边下边播等待缓冲就绪的单调代次：任何新播放操作递增，彻底防止旧轮询抢播
    pending_stream_watch_seq: u64,
    /// 已向全局提示区汇报过的最近一条内置播放器启动失败序号，防止重复推送
    reported_player_failure: u64,
    /// BT 任务手动「刷新节点」的冷却记录（上次触发时刻）与最近一次报错
    reannounce_at: HashMap<TaskId, Instant>,
    reannounce_error: Option<(TaskId, String)>,
    _reannounce_tick: Option<gpui_kit::Task<()>>,
    /// 等用户的任务在舞台上的选择（见 [`crate::stage::Picks`]）；任务不再等用户或可选项换了时去掉
    picks: HashMap<TaskId, stage::Picks>,
    video_picks: HashMap<TaskId, choosing::VideoPicks>,
    preview: Option<preview::Preview>,
    /// 选中的任务停在网页上、用户收起了网页：任务、那个网页实例的编号（[`crate::pages::Tab::id`]）与收起时的 [`Row::since`]
    folded: Option<(TaskId, u64, u64)>,
    /// 当前选中批次的舞台局部交互状态（筛选、排序、行内编辑与虚拟列表滚动句柄）
    batch_stage: Option<batch::BatchStageState>,
    /// 从批次舞台或「等你处理」浮出行进入子任务舞台时记住的父批次编号（供左上 `‹ 批次名` 返回）
    return_to_batch: Option<BatchId>,
    /// 舞台当前挂载的单飞插件 `login` 交互状态（稿 `L4`）
    stage_login: Option<plugin_login::StageLoginState>,
    /// 缓存的可用云离线插件列表与上次选中任务状态戳（避免 `render` 热路径每帧查询 SQLite）
    cloud_plugins: Vec<solen_app::CloudPluginOption>,
    cloud_plugins_task_stamp: Option<(TaskId, u64)>,
    _flow_listener: gpui_kit::Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Shell {
    /// `link` 为启动参数里给的链接：有就建任务。
    pub fn new(
        tasks: Entity<Tasks>,
        pages: &Arc<Host>,
        player: Entity<Player>,
        updates: Entity<Updates>,
        link: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updated = cx.observe(&updates, |_, _, cx| cx.notify());
        let played = cx.observe(&player, |this, player, cx| {
            if let Some(report) = player.read(cx).startup_failure().cloned()
                && report.seq > this.reported_player_failure
            {
                this.reported_player_failure = report.seq;
                let failed_over = report.failure.stream_load_failed
                    && report.remote_stream_key.as_deref().is_some_and(|key| {
                        let fallback_detail = crate::player::format_startup_failure(
                            &report.failure,
                            crate::i18n::current(),
                        );
                        this.video.update(cx, |video, cx| {
                            video.try_failover_on_stream_load_failed(key, fallback_detail, cx)
                        })
                    });
                if !failed_over {
                    let viewing_task = this.section == WorkspaceSection::Download
                        && report
                            .task_id
                            .is_some_and(|tid| this.list.read(cx).selected() == Some(tid))
                        && this.overlay.is_none();
                    if !viewing_task {
                        this.tasks.update(cx, |tasks, cx| {
                            tasks.tell_player_startup_failed(report.failure, cx);
                        });
                    }
                }
            }
            cx.notify();
        });
        let pages = cx.new(|cx| Pages::new(pages, &tasks, window, cx));
        let paged = cx.observe(&pages, |_, _, cx| cx.notify());
        let anchors = widgets::AnchorStore::new();
        let inline_pp = Rc::new(RefCell::new(InlinePostprocessView::default()));
        let paste = cx.new(|cx| {
            PasteBar::new(
                tasks.clone(),
                anchors.clone(),
                Rc::clone(&inline_pp),
                window,
                cx,
            )
        });
        paste.update(cx, |paste, cx| paste.focus(window, cx));
        let typed = cx.subscribe_in(
            &paste,
            window,
            |this: &mut Self, _, event: &PasteEvent, window, cx| match event {
                PasteEvent::Submit(text) => {
                    if this.home_mode == HomeMode::LiveReservation {
                        this.submit_home_live_reservation(text.clone(), window, cx);
                    } else {
                        this.submit(text.clone(), window, cx);
                    }
                }
                PasteEvent::SubmitPaths(paths) => this.submit_paths(paths.clone(), window, cx),
                PasteEvent::TogglePostprocess => {
                    this.toggle_popover(Popover::StandbyPostprocess, cx);
                }
                PasteEvent::Cleared => this.sync_clipboard_baseline_if_enabled(cx),
            },
        );
        let list = cx.new(|cx| TaskList::new(tasks.clone(), anchors.clone(), cx));
        let search_input =
            cx.new(|cx| crate::i18n::input(window, cx, || tr!("搜索…", "搜尋…", "Search…")));
        let searched = cx.subscribe_in(
            &search_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    this.list.update(cx, |list, cx| list.set_search(query, cx));
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let query = input.read(cx).value().to_string();
                    if let Some(url) = crate::places::cmdk::parse_single_http_url(&query) {
                        let url_owned = url.to_owned();
                        this.clear_search(window, cx);
                        this.submit(url_owned, window, cx);
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        let home_dir = dirs::home_dir();
        let places = cx.new(|cx| PlacesState::new(tasks.clone(), home_dir.clone(), window, cx));
        let places_observed = cx.observe(&places, |_, _, cx| cx.notify());
        let video = cx.new(|cx| VideoState::new(tasks.clone(), window, cx));
        let video_observed = cx.observe(&video, |_, _, cx| cx.notify());
        let video_sub = cx.subscribe_in(
            &video,
            window,
            |this: &mut Self, _, event: &VideoEvent, window, cx| match event {
                VideoEvent::OpenPlugins => {
                    this.open_plugins(None, window, cx);
                }
                VideoEvent::Tell(msg) => {
                    this.tell(msg.clone(), cx);
                }
                VideoEvent::Toast(msg) => {
                    this.toast(msg.clone(), cx);
                }
                VideoEvent::PlayRemoteEpisode {
                    stream_key,
                    title,
                    url,
                    headers,
                } => {
                    this.pending_stream_watch_seq = this.pending_stream_watch_seq.wrapping_add(1);
                    let (mode, proxy_url) = {
                        let settings = this.tasks.read(cx).settings();
                        (
                            settings.stream_player,
                            crate::player::resolve_remote_stream_proxy(&settings.proxy, url),
                        )
                    };
                    let req = crate::player::RemotePlayRequest {
                        stream_key: stream_key.clone(),
                        title: title.clone(),
                        stream_url: url.clone(),
                        headers: headers.clone(),
                        proxy_url,
                        mode,
                        theme: crate::theme::current(),
                        language: crate::i18n::current(),
                    };
                    match this
                        .player
                        .update(cx, |p, cx| p.play_remote_stream(req, cx))
                    {
                        Ok(Some(ext_name)) => {
                            this.toast(
                                tr_format!(
                                    "已在 {ext_name} 中打开播放：{title}",
                                    "已在 {ext_name} 中開啟播放：{title}",
                                    "Playing in {ext_name}: {title}"
                                ),
                                cx,
                            );
                        }
                        Ok(None) => {}
                        Err(err) => {
                            this.tell(err, cx);
                        }
                    }
                    cx.notify();
                }
                VideoEvent::QueuedSilently(msg) => {
                    // 静默加入下载队列：绝不踢离当前影视页，导航徽章实时更新，轻提示 3.5 秒后自动消失
                    this.toast(msg.clone(), cx);
                    cx.notify();
                }
                VideoEvent::StartStreamTask { task_id, title } => {
                    let tid = *task_id;
                    let title_owned = title.clone();
                    this.pending_stream_watch_seq = this.pending_stream_watch_seq.wrapping_add(1);
                    let watch_seq = this.pending_stream_watch_seq;
                    this.toast(
                        tr_format!(
                            "已为「{title_owned}」开启顺序下载，数据就绪后将自动唤起内置播放器边下边播",
                            "已為「{title_owned}」開啟順序下載，資料就緒後將自動喚起內建播放器邊下邊播",
                            "Sequential download started for \"{title_owned}\"; built-in player will launch once buffered"
                        ),
                        cx,
                    );
                    cx.spawn(async move |this, cx| {
                        enum WatchStep {
                            Ready(solen_app::StreamTarget),
                            Cancelled,
                            Aborted(String),
                            Pending,
                        }
                        let mut finished = false;
                        for attempt in 0..120u32 {
                            let step = this
                                .update(cx, |this, cx| {
                                    if this.pending_stream_watch_seq != watch_seq {
                                        return WatchStep::Cancelled;
                                    }
                                    let tasks_ref = this.tasks.read(cx);
                                    let Some(row) = tasks_ref.row(tid) else {
                                        // 刚提交的新任务可能落后事件泵几个 tick，前 5 轮允许等待同步
                                        if attempt < 5 {
                                            return WatchStep::Pending;
                                        }
                                        return WatchStep::Aborted(
                                            tr_format!(
                                                "「{title_owned}」已从队列移除，已取消自动播放",
                                                "「{title_owned}」已從佇列移除，已取消自動播放",
                                                "\"{title_owned}\" was removed; auto-play cancelled"
                                            ),
                                        );
                                    };
                                    if row.discarding
                                        || matches!(row.task.status, Status::DiscardUnfinished)
                                    {
                                        return WatchStep::Aborted(
                                            tr_format!(
                                                "「{title_owned}」已放弃，已取消自动播放",
                                                "「{title_owned}」已放棄，已取消自動播放",
                                                "\"{title_owned}\" discarded; auto-play cancelled"
                                            ),
                                        );
                                    }
                                    if matches!(row.task.status, Status::Failed(_) | Status::Paused) {
                                        return WatchStep::Aborted(
                                            tr_format!(
                                                "「{title_owned}」已暂停或失败，已停止等待边下边播",
                                                "「{title_owned}」已暫停或失敗，已停止等待邊下邊播",
                                                "\"{title_owned}\" paused or failed; auto-play stopped"
                                            ),
                                        );
                                    }
                                    if let Ok(target) = tasks_ref.service().stream_url(tid, None) {
                                        return WatchStep::Ready(target);
                                    }
                                    WatchStep::Pending
                                })
                                .unwrap_or(WatchStep::Cancelled);
                            match step {
                                WatchStep::Ready(target) => {
                                    let _ = this.update(cx, |this, cx| {
                                        if this.pending_stream_watch_seq != watch_seq {
                                            return;
                                        }
                                        let mode = this.tasks.read(cx).settings().stream_player;
                                        let req = crate::player::PlayRequest {
                                            task_id: tid,
                                            file_index: target.file_index,
                                            title: title_owned.clone(),
                                            stream_url: target.url,
                                            mode,
                                            override_external: None,
                                            is_dynamic_hls: false,
                                            uses_stream_token: true,
                                            theme: crate::theme::current(),
                                            language: crate::i18n::current(),
                                        };
                                        match this
                                            .player
                                            .update(cx, |p, cx| p.play_stream(req, cx))
                                        {
                                            Ok(Some(ext_name)) => {
                                                this.toast(
                                                    tr_format!(
                                                        "已在 {ext_name} 中打开播放：{title_owned}",
                                                        "已在 {ext_name} 中開啟播放：{title_owned}",
                                                        "Playing in {ext_name}: {title_owned}"
                                                    ),
                                                    cx,
                                                );
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                this.tell(err, cx);
                                            }
                                        }
                                        cx.notify();
                                    });
                                    finished = true;
                                    break;
                                }
                                WatchStep::Cancelled => {
                                    finished = true;
                                    break;
                                }
                                WatchStep::Aborted(msg) => {
                                    let _ = this.update(cx, |this, cx| {
                                        this.tell(msg, cx);
                                        cx.notify();
                                    });
                                    finished = true;
                                    break;
                                }
                                WatchStep::Pending => {
                                    cx.background_executor()
                                        .timer(std::time::Duration::from_secs(1))
                                        .await;
                                }
                            }
                        }
                        if !finished {
                            let _ = this.update(cx, |this, cx| {
                                if this.pending_stream_watch_seq == watch_seq {
                                    this.tell(
                                        tr_format!(
                                            "「{title_owned}」仍在后台缓冲中，可稍后在下载队列点击边下边播",
                                            "「{title_owned}」仍在背景緩衝中，可稍後在下載佇列點擊邊下邊播",
                                            "\"{title_owned}\" is still buffering; launch playback from Downloads when ready"
                                        ),
                                        cx,
                                    );
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .detach();
                    cx.notify();
                }
            },
        );
        let places_sub = cx.subscribe_in(
            &places,
            window,
            |this: &mut Self, _, event: &PlacesEvent, window, cx| match event {
                PlacesEvent::SwitchSection(sec) => {
                    this.switch_workspace_section(*sec, window, cx);
                }
                PlacesEvent::OpenPluginsForPlaces { add_account } => {
                    let add = *add_account;
                    this.open_plugins(None, window, cx);
                    if let Some(OpenOverlay {
                        kind: Overlay::Plugins(view),
                        ..
                    }) = &this.overlay
                    {
                        view.update(cx, |v, cx| v.focus_places_plugins(add, window, cx));
                    }
                }
                PlacesEvent::OpenPluginDetail { plugin_id } => {
                    this.open_plugins_at(plugin_id.clone(), false, window, cx);
                }
                PlacesEvent::SubmitPlainLink {
                    url,
                    preferred_plugin,
                } => {
                    this.submit_url_with_paste_choice(
                        url.clone(),
                        preferred_plugin.clone(),
                        window,
                        cx,
                    );
                }
                PlacesEvent::RevealTask(task_id) => {
                    if this.section == WorkspaceSection::Download
                        && !this.busy_editing(window, cx)
                        && !this.list.read(cx).is_multi()
                    {
                        this.reveal_task(*task_id, By::Paste, window, cx);
                    }
                }
                PlacesEvent::OpenVideoWork(work) => {
                    let w = (**work).clone();
                    this.switch_workspace_section(WorkspaceSection::Video, window, cx);
                    this.video.update(cx, |v, cx| {
                        v.open_work(w, crate::video::WorkDetailTab::Online, cx);
                    });
                }
                PlacesEvent::StartStreamTask { task_id, title } => {
                    this.switch_workspace_section(WorkspaceSection::Download, window, cx);
                    this.reveal_task(*task_id, By::Paste, window, cx);
                    this.tell(
                        tr_format!(
                            "已为「{title}」开启顺序下载，可在任务舞台启动内置播放器边下边播",
                            "已為「{title}」開啟順序下載，可在任務舞台啟動內建播放器邊下邊播",
                            "Sequential download started for \"{title}\"; launch built-in player from stage"
                        ),
                        cx,
                    );
                }
                PlacesEvent::Tell(msg) => {
                    this.tell(msg.clone(), cx);
                }
            },
        );
        let picked = cx.subscribe_in(
            &list,
            window,
            |this: &mut Self, _, event: &ListEvent, window, cx| match *event {
                ListEvent::Selected {
                    item,
                    from_batch,
                    by,
                } => this.selected_changed(item, from_batch, by, window, cx),
                ListEvent::SelectionChanged => {
                    this.confirm_bulk = None;
                    if !this.list.read(cx).is_multi()
                        && matches!(this.popover, Some(Popover::MultiSpeed | Popover::MultiMore))
                    {
                        this.close_popover(cx);
                    }
                    cx.notify();
                }
                ListEvent::OpenConcurrency => {
                    this.toggle_popover(Popover::Concurrency, cx);
                }
                ListEvent::ClearFilters => {
                    this.clear_filters(window, cx);
                }
            },
        );
        let changed = cx.observe(&tasks, |this: &mut Self, _, cx| {
            this.drop_used_clipboard(cx);
            this.drop_stale_picks(cx);
            this.refresh_cloud_plugins_if_task_state_changed(cx);
            cx.notify();
        });
        let reconfigured = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, window, cx| match event {
                TasksEvent::Configured(settings) => {
                    this.configured = Ok((**settings).clone());
                    this.refresh_cloud_plugins(cx);
                    this.paste.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
                TasksEvent::BatchCreated { id, replaced_task } => {
                    let (replacing_selected, has_selection, is_multi, matches_filters) = {
                        let list = this.list.read(cx);
                        (
                            replaced_task.is_some_and(|tid| list.is_selected_or_wanted_task(tid)),
                            list.has_selection_or_wanted(),
                            list.is_multi(),
                            list.batch_matches_filters(*id, cx),
                        )
                    };
                    match batch_created_focus_action(
                        replacing_selected,
                        has_selection,
                        is_multi,
                        this.busy_editing(window, cx),
                        matches_filters,
                    ) {
                        BatchCreatedFocus::Reveal => {
                            this.reveal_batch(*id, By::Paste, window, cx);
                        }
                        BatchCreatedFocus::SelectQuietly => {
                            // 使用 By::Key 保持单栏 viewing 状态不变、不关闭覆层且不抢占输入框焦点
                            this.select_batch(*id, By::Key, cx);
                        }
                        BatchCreatedFocus::Keep => {}
                    }
                }
                TasksEvent::PostprocessPresetsChanged => {
                    let presets = this.tasks.read(cx).pipeline_presets();
                    if let solen_app::TaskPostprocessBinding::Preset { preset_id } =
                        &this.new_download_postprocess
                        && !presets.iter().any(|p| p.id == *preset_id)
                    {
                        this.new_download_postprocess = solen_app::TaskPostprocessBinding::Auto;
                    }
                    if let Some(pid) = this.home_live_draft.postprocess_preset_id.as_deref()
                        && pid != "none"
                        && !presets.iter().any(|p| p.id == pid)
                    {
                        this.home_live_draft.postprocess_preset_id = None;
                    }
                    cx.notify();
                }
                TasksEvent::ToolboxChanged
                | TasksEvent::TranscodeChanged
                | TasksEvent::TranscodeConfigChanged
                | TasksEvent::PostprocessChanged
                | TasksEvent::LiveReservationChanged
                | TasksEvent::VideoStateChanged => {
                    cx.notify();
                }
                TasksEvent::PluginsChanged
                | TasksEvent::PluginBrowserCookiesApplied { .. }
                | TasksEvent::PluginReposChanged => {
                    this.refresh_cloud_plugins(cx);
                    cx.notify();
                }
                TasksEvent::HandedOver(_)
                | TasksEvent::BrowserChanged
                | TasksEvent::BrowserUi(_) => {}
            },
        );
        let focus = cx.focus_handle();
        // 焦点所在的元素没了（关掉了设置、编辑框）：回到主窗口，粘贴键照样建任务
        let focus_lost = cx.on_focus_lost(window, |this: &mut Self, window, cx| {
            this.focus.focus(window, cx);
        });
        let released = cx.on_release(Self::released);
        cx.on_next_frame(window, |this, window, cx| {
            this.advance_backdrop(0, window, cx);
        });
        let mut flow_gen = tasks.read(cx).service().subscribe_plugin_flows();
        let flow_listener = cx.spawn_in(window, async move |this, cx| {
            while flow_gen.changed().await.is_ok() {
                let alive = this.update_in(cx, |this, window, cx| {
                    this.refresh_cloud_plugins(cx);
                    this.sync_stage_plugin_login(window, cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let configured = read_settings(&tasks, cx);
        let initial_cloud_plugins = tasks.read(cx).service().cloud_plugins();
        let mut shell = Shell {
            tasks,
            pages,
            player,
            in_tray: false,
            updates,
            list,
            paste,
            search_input,
            places,
            video,
            section: WorkspaceSection::Download,
            anchors,
            popover: None,
            speed_popover: None,
            home_mode: HomeMode::Download,
            home_live_draft: popovers::HomeLiveDraft::default(),
            inline_pp,
            new_download_postprocess: solen_app::TaskPostprocessBinding::Auto,
            media_process_menu: None,
            confirm_bulk: None,
            outputs: HashMap::new(),
            focus_output: None,
            recent_folders: Vec::new(),
            checksum_input: None,
            checksum_input_sub: None,
            checksum_logged: HashMap::new(),
            clip_inputs: None,
            duplicate_input: None,
            duplicate_input_sub: None,
            replace_input: None,
            replace_input_sub: None,
            replace_command: None,
            replace_error: None,
            replace_strict_full: false,
            focus,
            stage_focus: cx.focus_handle().tab_stop(true),
            overlay: None,
            viewing: false,
            question: None,
            question_focus: cx.focus_handle(),
            files_scroll: UniformListScrollHandle::new(),
            cloud_scroll: UniformListScrollHandle::new(),
            home: home_dir,
            clipboard: None,
            configured,
            backdrop: Backdrop::new(cx),
            backdrop_epoch: 0,
            backdrop_timer: None,
            confirm_discard: None,
            more: None,
            play_menu: None,
            editing_headers: None,
            task_proxy: None,
            diagnosis: None,
            torrent_files: None,
            subtitle_append: None,
            pending_clip_prefill: HashMap::new(),
            torrent_options_error: None,
            stream_feedback: None,
            pending_stream_watch_seq: 0,
            reported_player_failure: 0,
            reannounce_at: HashMap::new(),
            reannounce_error: None,
            _reannounce_tick: None,
            picks: HashMap::new(),
            video_picks: HashMap::new(),
            preview: None,
            folded: None,
            batch_stage: None,
            return_to_batch: None,
            stage_login: None,
            cloud_plugins: initial_cloud_plugins,
            cloud_plugins_task_stamp: None,
            _flow_listener: flow_listener,
            _subscriptions: {
                let mut subs = vec![
                    typed,
                    searched,
                    places_observed,
                    places_sub,
                    video_observed,
                    video_sub,
                    picked,
                    changed,
                    reconfigured,
                    focus_lost,
                    released,
                    updated,
                    played,
                    paged,
                ];
                // macOS 通过应用切换器取消隐藏时，不一定经过程序坞的重新打开回调。
                #[cfg(target_os = "macos")]
                subs.push(cx.observe_window_visibility(
                    window,
                    |this: &mut Self, visibility, window, cx| {
                        if this.in_tray && visibility.is_visible() {
                            this.in_tray = false;
                            this.backdrop.set_suspended(false, cx);
                            this.list
                                .update(cx, |list, cx| list.set_suspended(false, cx));
                            this.updates
                                .update(cx, |updates, cx| updates.set_window_visible(true, cx));
                            this.schedule_backdrop(window, cx);
                            cx.notify();
                        }
                    },
                ));
                if let Some(guide) = crate::disk_access::DiskAccessGuide::try_get(cx) {
                    subs.push(cx.observe(&guide, |_, _, cx| cx.notify()));
                }
                subs
            },
        };
        if clipboard_monitor(cx).is_enabled() {
            let current = cx.read_from_clipboard().and_then(|item| item.text());
            shell.clipboard_baseline(current, cx);
        }
        if let Some(link) = link {
            shell.submit(link, window, cx);
        }
        shell
    }

    /// 递增背景代次、取消旧节流定时器，并在窗口可见且渲染器未停用时重新启动单条刷新链。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn schedule_backdrop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.backdrop_epoch = self.backdrop_epoch.wrapping_add(1);
        self.backdrop_timer = None;
        if !self.in_tray && !self.backdrop.stopped() {
            let epoch = self.backdrop_epoch;
            cx.on_next_frame(window, move |this, window, cx| {
                this.advance_backdrop(epoch, window, cx);
            });
        }
    }

    /// 每次只安排一次唤醒，渲染线程停用、代次失效、窗口隐藏进托盘或窗口关闭后结束。
    fn advance_backdrop(&mut self, epoch: u64, window: &mut Window, cx: &mut Context<Self>) {
        if epoch != self.backdrop_epoch || self.in_tray || self.backdrop.stopped() {
            return;
        }
        self.backdrop_timer = None;
        match self.backdrop.tick(cx) {
            Ok(true) => cx.notify(),
            Ok(false) => {}
            Err(backdrop::Stopped { reason, software }) => {
                if software {
                    self.tasks
                        .update(cx, |tasks, cx| tasks.tell_software_rendering(reason, cx));
                } else {
                    self.tasks
                        .update(cx, |tasks, cx| tasks.tell_backdrop_unavailable(reason, cx));
                }
                cx.notify();
                return;
            }
        }
        if self.backdrop.stopped() {
            return;
        }
        if self.backdrop.moving(cx) {
            cx.on_next_frame(window, move |this, window, cx| {
                this.advance_backdrop(epoch, window, cx);
            });
        } else {
            self.backdrop_timer = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(backdrop::FRAME).await;
                // 窗口关闭后无需再唤醒。
                let _closed = this.update_in(cx, move |this, window, cx| {
                    this.advance_backdrop(epoch, window, cx);
                });
            }));
        }
    }

    /// 再次打开应用时转交来的（已接手，窗口已在前台）：有链接就建任务。
    pub fn handed_over(&mut self, handoff: Handoff, window: &mut Window, cx: &mut Context<Self>) {
        if let Handoff::Link(link) = handoff {
            // 外部程序可能同时复制并转交同一链接。只登记确实在剪贴板中的地址。
            if clipboard_monitor(cx).is_enabled()
                && cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some_and(|current| current.trim() == link.trim())
            {
                clipboard_monitor(cx).note_consumed(&link);
            }
            if self.busy_editing(window, cx) {
                self.submit_internal(link, Submission::Background, window, cx);
            } else {
                self.submit(link, window, cx);
            }
        }
        cx.notify();
    }

    /// 粘贴 `text`（粘贴栏、粘贴键、剪贴板提示、启动参数、转交来的、改用本机 BT）：多行链接进入批量预览，
    /// 否则走单任务新建流程。
    pub(super) fn submit(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_internal(text, Submission::Manual, window, cx);
    }

    /// 自动提交也遵循任务确认设置，多条进入批量预览。
    pub(crate) fn submit_from_clipboard_monitor(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_internal(text, Submission::Clipboard, window, cx);
    }

    fn submit_internal(
        &mut self,
        text: String,
        source: Submission,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = source != Submission::Manual;
        if source != Submission::Clipboard
            && clipboard_monitor(cx).consume_auto_submitted_duplicate(&text, Instant::now())
        {
            if !background {
                self.paste
                    .update(cx, |paste, cx| paste.finish(&text, &[], window, cx));
            }
            return;
        }
        // 单条 HTTP(S) 手动提交/外部交接时统一经过契约粘贴预检：
        // - 容器引用（GitHub / Hugging Face / WebDAV 目录 / Telegram 频道）、多文件批次与多插件重叠认领直接在 ⌘K 浮层内预览或供选择；
        // - 协议 3 单文件无歧义下载项直接入队并弹出底部可撤销提示条；
        // - 普通直链与协议 1/2 插件维持原有提交流程，不增加多余点击。
        if source != Submission::Clipboard
            && let Some(single_url) = crate::places::cmdk::parse_single_http_url(&text)
            && self
                .tasks
                .read(cx)
                .service()
                .plugins()
                .iter()
                .any(|p| p.enabled)
        {
            let url_owned = single_url.to_owned();
            let inspect_handle = self
                .tasks
                .read(cx)
                .service()
                .inspect_paste(&url_owned, None);
            cx.spawn_in(window, async move |this, cx| {
                let inspected = inspect_handle.await;
                let _closed = this.update_in(cx, move |this, window, cx| match inspected {
                    Ok(Ok(
                        resolution @ (solen_app::PasteResolution::OpenContainer { .. }
                        | solen_app::PasteResolution::DownloadBatch { .. }
                        | solen_app::PasteResolution::Ambiguous { .. }),
                    )) => {
                        if this.question.is_some() {
                            return;
                        }
                        this.clear_matching_clipboard_and_paste_bar(&text, background, window, cx);
                        this.close_overlay(window, cx);
                        this.places.update(cx, |places, cx| {
                            places
                                .open_cmdk_with_paste_resolution(url_owned, resolution, window, cx);
                        });
                    }
                    Ok(Ok(solen_app::PasteResolution::DirectDownload {
                        plugin_id,
                        account_id,
                        item,
                        ..
                    })) => {
                        this.clear_matching_clipboard_and_paste_bar(&text, background, window, cx);
                        this.places.update(cx, |places, cx| {
                            places
                                .enqueue_direct_resolution(plugin_id, account_id, item, window, cx);
                        });
                    }
                    Ok(Ok(
                        solen_app::PasteResolution::PlainUrl { .. }
                        | solen_app::PasteResolution::LegacyPlugin { .. }
                        | solen_app::PasteResolution::Drm { .. },
                    ))
                    | Ok(Err(_))
                    | Err(_) => {
                        this.submit_direct_text(text, source, window, cx);
                    }
                });
            })
            .detach();
            return;
        }
        self.submit_direct_text(text, source, window, cx);
    }

    fn clear_matching_clipboard_and_paste_bar(
        &mut self,
        text: &str,
        background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !background {
            self.paste
                .update(cx, |paste, cx| paste.finish(text, &[], window, cx));
        }
        if self
            .clipboard
            .as_ref()
            .is_some_and(|clip| clip.text.trim() == text.trim())
        {
            self.clipboard = None;
        }
    }

    /// 按用户在 `⌘K` 中显式选定的「按普通链接下载」或指定旧版插件直接创建任务。
    fn submit_url_with_paste_choice(
        &mut self,
        url: String,
        preferred_plugin: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_workspace_section(WorkspaceSection::Download, window, cx);
        let (folder, categorize) = {
            let tasks = self.tasks.read(cx);
            (tasks.folder().clone(), tasks.settings().categorize)
        };
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let handle = self.tasks.read(cx).service().add_url_with_paste_choice(
            &url,
            &folder,
            categorize,
            preferred_plugin,
            at,
        );
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await;
            let _closed = this.update_in(cx, move |this, window, cx| match res {
                Ok(Ok(task)) => {
                    this.ensure_list_unfiltered(window, cx);
                    this.select(task.id, By::Paste, cx);
                    this.focus_output = Some(task.id);
                    cx.notify();
                }
                Ok(Err(error)) => {
                    this.tell(crate::i18n::error(&error), cx);
                }
                Err(join_err) => {
                    this.tell(join_err.to_string(), cx);
                }
            });
        })
        .detach();
    }

    fn submit_direct_text(
        &mut self,
        text: String,
        source: Submission,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let background = source != Submission::Manual;
        let binding = (!background).then(|| self.new_download_postprocess.clone());
        let submitted = match self.tasks.update(cx, |tasks, cx| {
            tasks.submit_text_with_postprocess(&text, binding, cx)
        }) {
            Ok(submitted) => submitted,
            Err(reason) => {
                if background {
                    self.tell(reason, cx);
                } else {
                    self.paste.update(cx, |paste, cx| paste.refuse(reason, cx));
                }
                return;
            }
        };
        if self
            .clipboard
            .as_ref()
            .is_some_and(|clip| clip.text.trim() == text.trim())
        {
            self.clipboard = None;
        }
        if source == Submission::Clipboard {
            clipboard_monitor(cx).submission_started(&text, Instant::now());
        }
        let app = cx.to_async();
        let tasks = self.tasks.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = submitted.await;
            // 自动提交与去重跟随应用。等待过程中窗口可能已关到托盘。
            if source == Submission::Clipboard
                && (result.is_err() || matches!(&result, Ok(Submitted::Single(pasted)) if pasted_target(pasted).is_none()))
            {
                app.update(|cx| clipboard_monitor(cx).submission_failed(&text));
            }
            let Ok(outcome) = result else {
                let reason = tr!(
                    "提交意外中断，请重试",
                    "送出意外中斷，請重試",
                    "Submission interrupted. Try again."
                ).to_owned();
                if background {
                    app.update(|cx| tasks.update(cx, |tasks, cx| tasks.tell(reason, cx)));
                } else {
                    let _closed = this.update(cx, |this, cx| {
                        this.paste.update(cx, |bar, cx| bar.refuse(reason, cx));
                    });
                }
                return;
            };
            if background && let Submitted::Single(pasted) = &outcome {
                for refusal in &pasted.refused {
                    app.update(|cx| tasks.update(cx, |tasks, cx| tasks.tell(refusal.reason.clone(), cx)));
                }
            }
            let _closed = this.update_in(cx, |this, window, cx| {
                // 建单期间可能已开始编辑。自动选中任务不聚焦文件名，避免下一条链接被当作编辑内容。
                let reveal = source == Submission::Clipboard
                    && this.clipboard_suppression(window, cx)
                        == crate::clipboard::ClipboardSuppression::None;
                match outcome {
                    Submitted::Single(pasted) if background => {
                        let target = pasted_target(&pasted);
                        if let (true, Some(id)) = (reveal, target) {
                            this.reveal_task(id, By::Clipboard, window, cx);
                        } else if !pasted.created.is_empty() {
                            this.tell(
                                tr_format!(
                                    "已添加 {} 项任务",
                                    "已加入 {} 項任務",
                                    "Tasks added · {}",
                                    pasted.created.len()
                                ),
                                cx,
                            );
                        }
                    }
                    Submitted::Batch(id) if reveal => {
                        this.reveal_batch(id, By::Clipboard, window, cx);
                    }
                    Submitted::Batch(_) if background => this.tell(
                        tr!(
                            "批次已加入列表",
                            "批次已加入清單",
                            "Batch added to the list"
                        )
                        .to_owned(),
                        cx,
                    ),
                    Submitted::Single(pasted) => this.pasted(&text, pasted, window, cx),
                    Submitted::Batch(batch_id) => {
                        this.paste
                            .update(cx, |paste, cx| paste.finish(&text, &[], window, cx));
                        this.ensure_list_unfiltered(window, cx);
                        this.viewing = true;
                        this.select_batch(batch_id, By::Paste, cx);
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 提交选定或拖入的一个或多个文件路径（`.torrent` 或 `.txt`）。
    pub(super) fn submit_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let label = paths
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let submitted = match self
            .tasks
            .update(cx, |tasks, cx| tasks.submit_paths(paths, cx))
        {
            Ok(submitted) => submitted,
            Err(reason) => {
                self.paste.update(cx, |paste, cx| paste.refuse(reason, cx));
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(outcome) = submitted.await else {
                let _closed = this.update(cx, |this, cx| {
                    this.paste.update(cx, |bar, cx| {
                        bar.refuse(
                            tr!(
                                "提交意外中断，请重试",
                                "送出意外中斷，請重試",
                                "Submission interrupted. Try again."
                            )
                            .to_owned(),
                            cx,
                        )
                    })
                });
                return;
            };
            let _closed = this.update_in(cx, |this, window, cx| match outcome {
                Submitted::Single(pasted) => this.pasted(&label, pasted, window, cx),
                Submitted::Batch(batch_id) => {
                    this.paste
                        .update(cx, |paste, cx| paste.finish(&label, &[], window, cx));
                    this.ensure_list_unfiltered(window, cx);
                    this.viewing = true;
                    this.select_batch(batch_id, By::Paste, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 接收从系统文件管理器拖入窗口的外部文件。
    fn drop_external_paths(
        &mut self,
        external: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() || self.places.read(cx).has_bulk_modal() {
            return;
        }
        let paths = external.paths().to_vec();
        if !paths.is_empty() {
            if self.places.read(cx).is_cmdk_open() {
                self.places
                    .update(cx, |places, cx| places.close_cmdk(window, cx));
            }
            if self.overlay.is_some() {
                self.close_overlay(window, cx);
            }
            if self.section != WorkspaceSection::Download {
                self.switch_workspace_section(WorkspaceSection::Download, window, cx);
            }
            self.submit_paths(paths, window, cx);
        }
    }

    fn pasted(&mut self, text: &str, pasted: Pasted, window: &mut Window, cx: &mut Context<Self>) {
        self.paste.update(cx, |paste, cx| {
            paste.finish(text, &pasted.refused, window, cx)
        });
        if let Some(id) = pasted_target(&pasted) {
            self.ensure_list_unfiltered(window, cx);
            if let Some(batch_id) = self.tasks.read(cx).expanded_batch(id) {
                self.viewing = true;
                self.select_batch(batch_id, By::Paste, cx);
            } else {
                self.select(id, By::Paste, cx);
                self.focus_output = Some(id);
            }
        }
    }

    /// 回到新建 / 就绪首页：切回「下载」功能区并取消当前任务选中，双栏在右侧舞台展示，单栏切到新建视图。
    pub(super) fn show_home_stage(
        &mut self,
        focus_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() || self.places.read(cx).has_bulk_modal() {
            return;
        }
        if self.places.read(cx).is_cmdk_open() {
            self.places
                .update(cx, |places, cx| places.close_cmdk(window, cx));
        }
        self.close_overlay(window, cx);
        if self.section != WorkspaceSection::Download {
            self.section = WorkspaceSection::Download;
            let keep_plugin = self.stage_waiting_account_plugin(cx);
            self.places.update(cx, |places, cx| {
                places.set_browse_visible(false, keep_plugin.as_deref(), window, cx);
            });
        }
        self.popover = None;
        self.speed_popover = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        self.set_home_mode(HomeMode::Download, false, window, cx);
        self.list.update(cx, |list, cx| list.clear_selection(cx));
        self.viewing = single_column(window);
        if focus_input {
            self.paste.update(cx, |bar, cx| bar.focus(window, cx));
        }
        cx.notify();
    }

    /// 若当前处于搜索或类型筛选状态，新建任务后清除筛选使新任务直接在左栏可见。
    fn ensure_list_unfiltered(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.list.update(cx, |list, cx| list.reset_filters(cx)) {
            self.search_input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        }
    }

    /// 清除可能隐藏目标的搜索/筛选并选中任务 `id`。
    pub fn reveal_task(&mut self, id: TaskId, by: By, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_list_unfiltered(window, cx);
        self.select(id, by, cx);
    }

    /// 清除可能隐藏目标的搜索/筛选并选中批次 `id`。
    pub fn reveal_batch(
        &mut self,
        id: BatchId,
        by: By,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_list_unfiltered(window, cx);
        self.select_batch(id, by, cx);
    }

    /// 选中任务 `id`；若该占位单任务已原子转化为预览批次，自动无缝聚焦至对应批次。
    pub fn select(&mut self, id: TaskId, by: By, cx: &mut Context<Self>) {
        if let Some(batch_id) = self.tasks.read(cx).expanded_batch(id) {
            self.select_batch(batch_id, by, cx);
            return;
        }
        self.list.update(cx, |list, cx| list.select(id, by, cx));
    }

    /// 选中批次 `id`。
    pub fn select_batch(&mut self, id: BatchId, by: By, cx: &mut Context<Self>) {
        self.list
            .update(cx, |list, cx| list.select_batch(id, by, cx));
    }

    /// 选中等待开播的直播预约 `id`。
    pub fn select_live_reservation(
        &mut self,
        id: solen_app::LiveReservationId,
        by: By,
        cx: &mut Context<Self>,
    ) {
        self.list
            .update(cx, |list, cx| list.select_live_reservation(id, by, cx));
    }

    /// 清除可能隐藏目标的搜索/筛选并选中等待开播的直播预约 `id`。
    pub fn reveal_live_reservation(
        &mut self,
        id: solen_app::LiveReservationId,
        by: By,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_list_unfiltered(window, cx);
        self.viewing = true;
        self.select_live_reservation(id, by, cx);
    }

    fn busy_editing(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        (window.is_window_active() && self.paste.read(cx).typing(window, cx))
            || self.video.read(cx).any_input_focused(window, cx)
            || !matches!(
                self.clipboard_suppression(window, cx),
                crate::clipboard::ClipboardSuppression::None
            )
    }

    /// 扩展在来源页反馈交接结果。已有编辑或登录时保留原任务和键盘焦点。
    pub fn show_browser_task(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            self.input_suppression(window, cx),
            crate::clipboard::ClipboardSuppression::None
        ) {
            self.reveal_task(id, By::Paste, window, cx);
            self.stage_focus.focus(window, cx);
        }
    }

    pub fn show_browser_batch(&mut self, id: BatchId, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy_editing(window, cx) {
            self.reveal_batch(id, By::Paste, window, cx);
        }
    }

    /// 用户点的是提示中显示的链接，剪贴板变化后不能代为提交。
    fn use_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(clip) = self.clipboard.take() {
            let current = cx.read_from_clipboard().and_then(|item| item.text());
            if current.as_ref() == Some(&clip.text) {
                clipboard_monitor(cx).note_consumed(&clip.text);
                self.submit(clip.text, window, cx);
            } else {
                self.tell(
                    tr!(
                        "剪贴板内容已更改，请重新粘贴",
                        "剪貼簿內容已變更，請重新貼上",
                        "Clipboard changed. Paste the link again."
                    )
                    .to_owned(),
                    cx,
                );
            }
        }
    }

    /// 焦点不在输入框里时按了粘贴键。
    fn paste_link(&mut self, _: &PasteLink, window: &mut Window, cx: &mut Context<Self>) {
        self.paste_clipboard(window, cx);
    }

    /// 将系统粘贴操作交给输入栏，保留编辑机会。若处于「位置」功能区则直接唤起 `⌘K` 粘贴解析。
    pub fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() || self.places.read(cx).has_bulk_modal() {
            return;
        }
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        if self.overlay.is_none() && self.section == WorkspaceSection::Places {
            if let Some(raw) = text.filter(|t| !t.trim().is_empty()) {
                crate::clipboard::mark_consumed(&raw);
                self.open_cmdk_palette(Some(raw), window, cx);
            }
            return;
        }
        let keep_live_mode =
            self.is_home_stage_visible(window, cx) && self.home_mode == HomeMode::LiveReservation;
        self.show_home_stage(false, window, cx);
        if keep_live_mode {
            self.set_home_mode(HomeMode::LiveReservation, false, window, cx);
        }
        match text.filter(|text| !text.trim().is_empty()) {
            Some(text) => {
                self.paste.update(cx, |bar, cx| bar.fill(&text, window, cx));
                cx.notify();
            }
            None => self.paste.update(cx, |paste, cx| {
                paste.refuse(
                    tr!(
                        "剪贴板中没有文字",
                        "剪貼簿中沒有文字",
                        "No text on clipboard"
                    )
                    .to_owned(),
                    cx,
                )
            }),
        }
    }

    /// 选中的任务：没有任务时为 None。
    fn selected(&self, cx: &gpui_kit::App) -> Option<TaskId> {
        self.list.read(cx).selected()
    }

    /// 选中任务的舞台要填的；没有选中的任务时为 None。
    fn scene(&self, now: Instant, cx: &gpui_kit::App) -> Option<stage::Scene> {
        let tasks = self.tasks.read(cx);
        let row = self.selected_row(tasks, cx)?;
        let (plugin_installable, plugin_cookie_settings) = row
            .task
            .spec
            .web()
            .map(|web| {
                let service = tasks.service();
                let installable = service.can_install_for_task(&web.plugin);
                let cookie_settings = service.plugins().into_iter().any(|info| {
                    info.id == web.plugin
                        && info
                            .permissions
                            .contains(&solen_app::plugin::Permission::BrowserCookies)
                        && !info.settings.is_empty()
                });
                (installable, cookie_settings)
            })
            .unwrap_or((false, false));
        let other_waiting_for_account = match stage::offer(row) {
            Some(Offer::AccountRequired(offer)) => {
                tasks.service().count_other_tasks_waiting_for_account(
                    &offer.plugin,
                    &offer.target,
                    Some(row.task.id),
                )
            }
            _ => 0,
        };
        let settings_ref = self.configured.as_ref().ok();
        let replaceable_plugin = tasks
            .service()
            .replaceable_plugin(row.task.id)
            .ok()
            .flatten()
            .map(|(_, name, name_i18n)| crate::i18n::plugin(&name, &name_i18n).to_string());
        let disk_access = crate::disk_access::DiskAccessGuide::task_state(row.task.id, cx);
        let cookies_denied_plugin =
            crate::disk_access::DiskAccessGuide::denied_plugin_id(tasks, row.task.id);
        let plugin_multiplex = tasks.service().task_uses_multiplex_plugin(&row.task);
        let effective_proxy_direct = matches!(
            row.task.proxy.effective(tasks.settings().proxy.clone()),
            hs_m3u8_core::Proxy::Direct
        );
        let has_replace_input = !self.replace_submission(row.task.id, cx).trim().is_empty();
        let site_cookie_extension = tasks.has_site_cookie_extension()
            && !tasks.service().is_ephemeral_task(row.task.id)
            && matches!(row.task.spec.url.scheme(), "http" | "https");
        let cloud_plugins = self.cloud_plugins.clone();
        let has_ready_cloud_plugin = cloud_plugins.iter().any(|p| p.ready);
        let around = stage::Around {
            now,
            unix: crate::clock::unix_now(),
            home: self.home.as_deref(),
            pikpak: has_ready_cloud_plugin,
            cloud_plugins,
            plugin_installable,
            plugin_cookie_settings,
            seeding: settings_ref.map(|settings| settings.seeding),
            max_concurrent: tasks.settings().max_concurrent,
            queue_rank: (row.task.status == Status::Queued)
                .then(|| tasks.queue_rank(row.task.id).unwrap_or(1)),
            checksum_enabled: tasks.settings().checksum != ChecksumMode::Off,
            replaceable_plugin,
            settings: Some(tasks.settings()),
            other_waiting_for_account,
            disk_access,
            cookies_denied_plugin,
            plugin_multiplex,
            effective_proxy_direct,
            has_replace_input,
            site_cookie_extension,
        };
        let mut scene = stage::scene(row, &around, self.picks.get(&row.task.id));
        if tasks.service().has_video_choices(row.task.id) {
            if let Some(skip) = scene
                .acts
                .iter_mut()
                .find(|act| matches!(act, stage::Act::SkipInstall | stage::Act::SkipLogin))
            {
                *skip = stage::Act::BackToStreams;
            } else if matches!(
                stage::offer(row),
                Some(
                    Offer::WebQuality(_)
                        | Offer::Quality(_)
                        | Offer::Confirm(_)
                        | Offer::AccountRequired(_)
                        | Offer::Browsing(_)
                )
            ) {
                scene.acts.insert(0, stage::Act::BackToStreams);
            }
        } else if let Some(Offer::WebQuality(web)) = stage::offer(row)
            && row.task.batch_id.is_none()
            && web
                .choices
                .iter()
                .any(|option| option.video.is_some() && !option.is_generic_asset())
        {
            scene.acts.insert(0, stage::Act::OpenPage);
        }
        Some(scene)
    }

    /// 清空搜索框并恢复完整列表。
    pub(super) fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.list
            .update(cx, |list, cx| list.set_search(String::new(), cx));
        cx.notify();
    }

    /// 清空搜索词与类型筛选。
    fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.list.update(cx, |list, cx| {
            list.reset_filters(cx);
        });
        cx.notify();
    }

    /// 同步完成页核对输入框与重名询问改名输入框。
    fn sync_stage_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected(cx);
        let Some(id) = selected else {
            self.checksum_input = None;
            self.checksum_input_sub = None;
            self.clip_inputs = None;
            self.duplicate_input = None;
            self.duplicate_input_sub = None;
            self.replace_input = None;
            self.replace_input_sub = None;
            self.replace_command = None;
            self.replace_error = None;
            self.replace_strict_full = false;
            return;
        };
        if let Some((prefill_start, prefill_end)) = self.pending_clip_prefill.get(&id).cloned() {
            let applied = {
                let tasks_ref = self.tasks.read(cx);
                if let Some(row) = tasks_ref.row(id)
                    && let Some(
                        offer @ (Offer::Quality(probe)
                        | Offer::Confirm(solen_app::Recognized::Hls(probe))),
                    ) = stage::offer(row)
                    && !probe.live
                {
                    let mut picks = stage::default_picks(row, offer, Some(tasks_ref.settings()));
                    picks.clip_enabled = true;
                    picks.apply(
                        stage::Pick::ClipTimes {
                            start: prefill_start,
                            end: prefill_end,
                        },
                        offer,
                    );
                    self.picks.insert(id, picks);
                    true
                } else {
                    false
                }
            };
            if applied {
                self.pending_clip_prefill.remove(&id);
            }
        }
        let (done_with_checksum, expected_prefill, dup_offer, replace_idle, clip_state) = {
            let tasks = self.tasks.read(cx);
            match tasks.row(id) {
                Some(row) => {
                    let dup = match stage::offer(row) {
                        Some(Offer::Duplicate(offer)) => Some((row.since, offer.suggested.clone())),
                        _ => None,
                    };
                    let clip = match stage::offer(row) {
                        Some(
                            offer @ (Offer::Quality(probe)
                            | Offer::Confirm(solen_app::Recognized::Hls(probe))),
                        ) if !probe.live => {
                            let picks = self
                                .picks
                                .get(&id)
                                .filter(|p| p.since == row.since)
                                .cloned()
                                .unwrap_or_else(|| {
                                    stage::default_picks(row, offer, Some(tasks.settings()))
                                });
                            Some((
                                row.since,
                                picks.clip_start_text.clone(),
                                picks.clip_end_text.clone(),
                            ))
                        }
                        _ => None,
                    };
                    let replace = stage::can_replace_source(row) && !row.logging_in();
                    (
                        row.task.status == Status::Done && !row.task.checksums.is_empty(),
                        row.task.expected_checksum.clone(),
                        dup,
                        replace,
                        clip,
                    )
                }
                None => (false, None, None, false, None),
            }
        };
        if let Some((since, start_text, end_text)) = clip_state {
            let needs_create = self
                .clip_inputs
                .as_ref()
                .is_none_or(|st| st.id != id || st.since != since);
            if needs_create {
                let start_init = start_text.clone();
                let end_init = end_text.clone();
                let start_input = cx.new(|cx| {
                    let mut st = crate::i18n::input(window, cx, || "00:00:00");
                    if !start_init.is_empty() {
                        st.set_value(start_init, window, cx);
                    }
                    st
                });
                let end_input = cx.new(|cx| {
                    let mut st = crate::i18n::input(window, cx, || {
                        tr!("留空至结尾", "留空至結尾", "To end")
                    });
                    if !end_init.is_empty() {
                        st.set_value(end_init, window, cx);
                    }
                    st
                });
                let end_for_start = end_input.clone();
                let sub_start = cx.subscribe_in(
                    &start_input,
                    window,
                    move |this: &mut Self, s_in, event: &InputEvent, window, cx| match event {
                        InputEvent::Change => {
                            let start = s_in.read(cx).value().to_string();
                            let end = end_for_start.read(cx).value().to_string();
                            this.pick(id, stage::Pick::ClipTimes { start, end }, cx);
                            this.sync_output(window, cx);
                        }
                        InputEvent::PressEnter { .. } => {
                            this.request_start(id, window, cx);
                        }
                        InputEvent::Focus | InputEvent::Blur => {}
                    },
                );
                let start_for_end = start_input.clone();
                let sub_end = cx.subscribe_in(
                    &end_input,
                    window,
                    move |this: &mut Self, e_in, event: &InputEvent, window, cx| match event {
                        InputEvent::Change => {
                            let start = start_for_end.read(cx).value().to_string();
                            let end = e_in.read(cx).value().to_string();
                            this.pick(id, stage::Pick::ClipTimes { start, end }, cx);
                            this.sync_output(window, cx);
                        }
                        InputEvent::PressEnter { .. } => {
                            this.request_start(id, window, cx);
                        }
                        InputEvent::Focus | InputEvent::Blur => {}
                    },
                );
                self.clip_inputs = Some(StageClipInputs {
                    id,
                    since,
                    start: start_input,
                    end: end_input,
                    _subs: vec![sub_start, sub_end],
                });
            } else if let Some(st) = &self.clip_inputs {
                if st.start.read(cx).value().as_ref() != start_text
                    && !st.start.read(cx).focus_handle(cx).is_focused(window)
                {
                    st.start
                        .update(cx, |s, cx| s.set_value(start_text, window, cx));
                }
                if st.end.read(cx).value().as_ref() != end_text
                    && !st.end.read(cx).focus_handle(cx).is_focused(window)
                {
                    st.end.update(cx, |e, cx| e.set_value(end_text, window, cx));
                }
            }
        } else {
            self.clip_inputs = None;
        }
        if done_with_checksum {
            if self
                .checksum_input
                .as_ref()
                .is_none_or(|(tid, _)| *tid != id)
            {
                let input = cx.new(|cx| {
                    let mut state = crate::i18n::input(window, cx, || {
                        tr!("粘贴期望值核对", "貼上期望值核對", "Paste hash to verify")
                    });
                    if let Some(prefill) = expected_prefill {
                        state.set_value(prefill, window, cx);
                    }
                    state
                });
                let sub = cx.subscribe_in(
                    &input,
                    window,
                    move |this: &mut Self, input, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Change) {
                            this.record_checksum_verdict(id, input.read(cx).value().as_ref(), cx);
                            cx.notify();
                        }
                    },
                );
                self.checksum_input = Some((id, input));
                self.checksum_input_sub = Some(sub);
            }
        } else {
            self.checksum_input = None;
            self.checksum_input_sub = None;
        }
        if let Some((since, suggested)) = dup_offer {
            if self
                .duplicate_input
                .as_ref()
                .is_none_or(|(tid, s, _)| *tid != id || *s != since)
            {
                let input = cx.new(|cx| {
                    let mut state = crate::i18n::input(window, cx, || {
                        tr!("输入新文件名", "輸入新檔案名稱", "Enter new file name")
                    });
                    state.set_value(suggested, window, cx);
                    state
                });
                let sub = cx.subscribe_in(
                    &input,
                    window,
                    move |this: &mut Self, _, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            this.submit_duplicate_rename(id, cx);
                        }
                    },
                );
                self.duplicate_input = Some((id, since, input));
                self.duplicate_input_sub = Some(sub);
            }
        } else {
            self.duplicate_input = None;
            self.duplicate_input_sub = None;
        }
        if replace_idle {
            if self
                .replace_input
                .as_ref()
                .is_none_or(|(tid, _)| *tid != id)
            {
                let input = cx.new(|cx| {
                    crate::i18n::input(window, cx, || {
                        tr!(
                            "粘贴新链接或 curl 命令，粘贴即核对",
                            "貼上新連結或 curl 指令，貼上即核對",
                            "Paste a new link or cURL command to verify"
                        )
                    })
                });
                let sub = cx.subscribe_in(
                    &input,
                    window,
                    move |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                        InputEvent::PressEnter { .. } => {
                            this.submit_replace_input(id, window, cx);
                        }
                        InputEvent::Change => {
                            let current = input.read(cx).value();
                            if this
                                .replace_command
                                .as_ref()
                                .is_some_and(|(tid, shown, _)| *tid != id || *shown != current)
                            {
                                this.replace_command = None;
                            }
                            this.replace_error = None;
                            cx.notify();
                        }
                        InputEvent::Focus | InputEvent::Blur => cx.notify(),
                    },
                );
                self.replace_input = Some((id, input));
                self.replace_input_sub = Some(sub);
                self.replace_command = None;
                self.replace_error = None;
                self.replace_strict_full = false;
            }
        } else {
            self.replace_input = None;
            self.replace_input_sub = None;
            self.replace_command = None;
            self.replace_error = None;
            self.replace_strict_full = false;
        }
    }

    fn record_checksum_verdict(&mut self, id: TaskId, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .checksum_logged
            .get(&id)
            .is_some_and(|val| val == trimmed)
        {
            return;
        }
        let outcome = {
            let tasks = self.tasks.read(cx);
            let Some(row) = tasks.row(id) else {
                return;
            };
            if row.task.checksums.is_empty() {
                return;
            }
            solen_app::compare_checksum(&row.task.checksums, trimmed)
        };
        let signal = match outcome {
            ChecksumMatch::Matched(algo) => Some((
                crate::signals::Level::Info,
                crate::signals::Message::ChecksumMatched(algo),
            )),
            ChecksumMatch::Mismatched(algo) => Some((
                crate::signals::Level::Warn,
                crate::signals::Message::ChecksumMismatch(algo),
            )),
            ChecksumMatch::Empty | ChecksumMatch::Pending(_) | ChecksumMatch::Invalid => None,
        };
        if let Some((level, message)) = signal {
            self.checksum_logged.insert(id, trimmed.to_owned());
            self.tasks
                .update(cx, |tasks, cx| tasks.push_signal(id, level, message, cx));
        }
    }

    /// 选中的一行。
    fn selected_row<'a>(&self, tasks: &'a Tasks, cx: &gpui_kit::App) -> Option<&'a Row> {
        self.selected(cx).and_then(|id| tasks.row(id))
    }

    /// 选中换了：这个任务的放弃确认、请求头编辑框、诊断与收起的网页不再适用。用户点的、粘贴的关上设置；它在等用户而
    /// 可选项已不在（重开应用后、网页被关掉）时重新准备，准备好了再停在同一处。单栏时点的进它的舞台，选中的任务没了回
    /// 列表。
    fn selected_changed(
        &mut self,
        item: Option<SelectedItem>,
        from_batch: Option<BatchId>,
        by: By,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_aux = self.editing_headers.is_some()
            || self.replace_input.is_some()
            || self.task_proxy.is_some();
        self.task_proxy = None;
        self.focus_output = None;
        self.confirm_discard = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        if matches!(
            self.popover,
            Some(
                Popover::TaskSpeed(_)
                    | Popover::TaskPostprocess(_)
                    | Popover::StandbyPostprocess
                    | Popover::LiveResDropdown(_)
                    | Popover::MultiSpeed
                    | Popover::MultiMore
            )
        ) {
            self.popover = None;
            self.speed_popover = None;
        }
        if item.is_some() && self.home_mode != HomeMode::Download {
            self.set_home_mode(HomeMode::Download, false, window, cx);
        }
        self.editing_headers = None;
        self.diagnosis = None;
        self.folded = None;
        self.return_to_batch = match item {
            Some(SelectedItem::Task(_)) => from_batch,
            _ => None,
        };
        self.replace_error = None;
        self.refresh_cloud_plugins_if_task_state_changed(cx);
        if had_aux {
            self.sync_clipboard_baseline_if_enabled(cx);
        }
        match by {
            By::Click | By::Paste | By::Clipboard => self.viewing = true,
            By::List => self.viewing = false,
            By::Key => {}
        }
        if let Some(SelectedItem::Task(id)) = item
            && let Some(row) = self.tasks.read(cx).row(id)
            && row.task.status == Status::Done
            && let Some(present) = &row.present
        {
            // 双输出任务可能临时显示本地 HLS 目录，只有手工选过的文件才按新位置复核。
            let located = present
                .shown
                .as_ref()
                .filter(|path| !row.task.spec.outputs().contains(&path.as_path()))
                .cloned();
            self.tasks
                .update(cx, |tasks, cx| tasks.check_output(id, located, cx));
        }
        if matches!(by, By::Click | By::Paste | By::Clipboard) {
            self.close_overlay(window, cx);
            if matches!(by, By::Paste)
                && let Some(SelectedItem::Task(tid)) = item
            {
                self.focus_output = Some(tid);
            }
            if let Some(SelectedItem::Batch(bid)) = item
                && self
                    .tasks
                    .read(cx)
                    .batch(bid)
                    .is_some_and(|b| b.phase == solen_app::BatchPhase::Previewing)
            {
                self.stage_focus.focus(window, cx);
            }
            let id = match item {
                Some(SelectedItem::Task(tid)) => Some(tid),
                _ => None,
            };
            let stale = id
                .and_then(|id| self.tasks.read(cx).row(id))
                .is_some_and(|row| {
                    matches!(row.task.status, Status::Waiting(_))
                        && row.preparation.is_none()
                        && row.idle()
                });
            if let (true, Some(id)) = (stale, id) {
                self.tasks.update(cx, |tasks, cx| {
                    // 开始不了时原因已提示
                    let _started = tasks.resume(id, cx);
                });
            }
        }
        cx.notify();
    }

    /// 加一条要用户关掉的提示（错误与重要告警）。
    fn tell(&mut self, text: String, cx: &mut Context<Self>) {
        self.tasks.update(cx, |tasks, cx| tasks.tell(text, cx));
    }

    /// 发出一条 3.5 秒自动消失的轻量成功反馈。
    fn toast(&mut self, text: String, cx: &mut Context<Self>) {
        self.tasks.update(cx, |tasks, cx| tasks.toast(text, cx));
    }

    /// 开启时已有的下载地址只提供入口，绝不自动提交。
    pub(crate) fn clipboard_baseline(&mut self, baseline: Option<String>, cx: &mut Context<Self>) {
        self.clipboard = baseline.and_then(|text| {
            let suggested = clipboard_monitor(cx).is_suggested_page(&text);
            let url = crate::clipboard::hint_url_for_clipboard(&text, |url| {
                suggested || self.tasks.read(cx).service().is_claimed(url)
            })?;
            Some(Clip { text, url })
        });
        self.drop_used_clipboard(cx);
        cx.notify();
    }

    pub(crate) fn offer_clipboard(&mut self, text: String, url: Url, cx: &mut Context<Self>) {
        self.clipboard = Some(Clip { text, url });
        self.drop_used_clipboard(cx);
        cx.notify();
    }

    /// 收到托盘恢复请求前，窗口仍保留草稿，但不参与输入、背景渲染与网页显示。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(crate) fn set_in_tray(
        &mut self,
        hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Result<()> {
        if self.in_tray != hidden {
            #[cfg(target_os = "windows")]
            solen_webview::set_window_visible(window, !hidden)?;
            if hidden {
                // 两次轮询之间复制的编辑内容也属于当前输入，不能在关窗后自动建单。
                if self.clipboard_suppression(window, cx)
                    == crate::clipboard::ClipboardSuppression::ConsumedByInput
                {
                    self.sync_clipboard_baseline_if_enabled(cx);
                }
                // 隐藏后可能没有下一帧，必须立即终止预览、收起网页并静音。
                if let Some(preview) = self.preview.take()
                    && let Some(view) = preview.view
                    && let Err(error) = view.read(cx).silence_media(true)
                {
                    self.tell(
                        tr_format!(
                            "预览静音失败：{error}",
                            "預覽靜音失敗：{error}",
                            "Could not mute the preview. {error}"
                        ),
                        cx,
                    );
                }
                self.pages
                    .update(cx, |pages, cx| pages.put_on_screen(None, cx));
            }
            self.in_tray = hidden;
            self.backdrop.set_suspended(hidden, cx);
            self.list
                .update(cx, |list, cx| list.set_suspended(hidden, cx));
            self.updates
                .update(cx, |updates, cx| updates.set_window_visible(!hidden, cx));
            self.schedule_backdrop(window, cx);
            cx.notify();
        }
        #[cfg(target_os = "macos")]
        if hidden {
            cx.hide();
        }
        Ok(())
    }

    pub(crate) fn clipboard_state(
        &mut self,
        current: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> crate::clipboard::ClipboardSuppression {
        if self
            .clipboard
            .as_ref()
            .is_some_and(|clip| current != Some(clip.text.as_str()))
        {
            self.clipboard = None;
            cx.notify();
        }
        if self.in_tray {
            return crate::clipboard::ClipboardSuppression::None;
        }
        self.clipboard_suppression(window, cx)
    }

    /// 仅当剪贴板监听处于开启状态时，将当前系统剪贴板同步为已见基线（关闭时绝不读取系统剪贴板）。
    /// 用于关闭请求头面板、离开换源舞台或框内剪切清空时，防止辅助输入态期间的新剪贴板内容在退出瞬间误建单。
    pub(super) fn sync_clipboard_baseline_if_enabled(&mut self, cx: &mut Context<Self>) {
        if !clipboard_monitor(cx).is_enabled() {
            return;
        }
        if let Some(current) = cx.read_from_clipboard().and_then(|item| item.text()) {
            clipboard_monitor(cx).note_consumed(&current);
        }
    }

    /// 判断当前窗口对后台剪贴板监听的抑制形态：
    /// - 粘贴栏有草稿、其他输入框聚焦、换源舞台可见、请求头编辑、舞台插件登录会话或插件页模态框活跃时返回 `ConsumedByInput`（推进基线不自动建单）；
    /// - 设置页/插件页覆层、退出询问、轻量弹出层或内置网页显示中（未聚焦任何文本输入框）时返回 `DeferredByCover`（暂缓处理而不吞掉外部新复制的未消费链接）。
    fn clipboard_suppression(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> crate::clipboard::ClipboardSuppression {
        use crate::clipboard::ClipboardSuppression;

        let replace_stage_visible = self.overlay.is_none()
            && self.question.is_none()
            && self.popover.is_none()
            && self.replace_input.is_some()
            && !self.list.read(cx).is_multi()
            && (!single_column(window) || self.viewing);
        if replace_stage_visible {
            return ClipboardSuppression::ConsumedByInput;
        }
        self.input_suppression(window, cx)
    }

    /// 主动交接只保护实际编辑中的换源框。仅显示空框时仍可切到新任务。
    fn input_suppression(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> crate::clipboard::ClipboardSuppression {
        use crate::clipboard::ClipboardSuppression;

        let batch_input_active = self.has_open_batch_popup()
            || self.batch_stage.as_ref().is_some_and(|st| {
                st.search_input.read(cx).focus_handle(cx).is_focused(window)
                    || st.naming_input.read(cx).focus_handle(cx).is_focused(window)
            });
        let overlay_input_active = match self.overlay.as_ref().map(|open| &open.kind) {
            Some(Overlay::Plugins(view)) => {
                view.read(cx).has_active_flow_or_modal()
                    || window
                        .focused(cx)
                        .is_some_and(|fh| fh != self.focus && fh != self.stage_focus)
            }
            Some(Overlay::Settings(_)) | Some(Overlay::Toolbox(_)) => window
                .focused(cx)
                .is_some_and(|fh| fh != self.focus && fh != self.stage_focus),
            None => false,
        };
        let speed_input_focused = self
            .speed_popover
            .as_ref()
            .is_some_and(|s| s.input.read(cx).focus_handle(cx).is_focused(window));
        let home_live_active =
            self.is_home_stage_visible(window, cx) && self.home_mode == HomeMode::LiveReservation;

        if self
            .outputs
            .values()
            .any(|d| d.input.read(cx).focus_handle(cx).is_focused(window))
            || self.replace_input.as_ref().is_some_and(|(_, input)| {
                let input = input.read(cx);
                input.focus_handle(cx).is_focused(window) || !input.value().is_empty()
            })
            || self.editing_headers.is_some()
            || self.task_proxy.is_some()
            || self.stage_login.is_some()
            || self.paste.read(cx).has_uncommitted_text(cx)
            || self.places.read(cx).any_input_focused(window, cx)
            || batch_input_active
            || overlay_input_active
            || speed_input_focused
            || self
                .search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .checksum_input
                .as_ref()
                .is_some_and(|(_, input)| input.read(cx).focus_handle(cx).is_focused(window))
            || self.clip_inputs.as_ref().is_some_and(|st| {
                st.start.read(cx).focus_handle(cx).is_focused(window)
                    || st.end.read(cx).focus_handle(cx).is_focused(window)
            })
            || self
                .duplicate_input
                .as_ref()
                .is_some_and(|(_, _, input)| input.read(cx).focus_handle(cx).is_focused(window))
        {
            return ClipboardSuppression::ConsumedByInput;
        }

        if self.question.is_some()
            || self.overlay.is_some()
            || self.popover.is_some()
            || home_live_active
            || self.confirm_bulk.is_some()
            || self.list.read(cx).is_multi()
            || self.web_page(cx).is_some()
        {
            return ClipboardSuppression::DeferredByCover;
        }

        ClipboardSuppression::None
    }

    /// 剪贴板提示的链接已是任务了：不再提示。
    fn drop_used_clipboard(&mut self, cx: &mut Context<Self>) {
        let tasks = self.tasks.read(cx);
        if self
            .clipboard
            .as_ref()
            .is_some_and(|clip| tasks.rows().iter().any(|row| row.task.spec.url == clip.url))
        {
            self.clipboard = None;
        }
    }

    /// 待机（既没有单任务、批次也没有等待开播的直播预约，且覆层没开着）。
    pub(super) fn standby(&self, cx: &gpui_kit::App) -> bool {
        let tasks = self.tasks.read(cx);
        !tasks.has_workspace_items() && self.overlay.is_none()
    }

    /// 新建 / 就绪首页当前是否在主窗口中实际可见（双栏无选中态、空库待机态、或窄窗单栏正在查看新建页）。
    pub(super) fn is_home_stage_visible(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.overlay.is_none()
            && self.section == WorkspaceSection::Download
            && !self.list.read(cx).is_multi()
            && self.list.read(cx).selected_item().is_none()
            && (!single_column(window) || self.viewing || self.standby(cx))
    }

    /// 设置页正开着。
    pub(super) fn settings_open(&self) -> bool {
        matches!(
            self.overlay.as_ref().map(|open| &open.kind),
            Some(Overlay::Settings(_))
        )
    }

    /// 插件页正开着。
    pub(super) fn plugins_open(&self) -> bool {
        matches!(
            self.overlay.as_ref().map(|open| &open.kind),
            Some(Overlay::Plugins(_))
        )
    }

    /// 离线无损工具箱正开着。
    pub(super) fn toolbox_open(&self) -> bool {
        matches!(
            self.overlay.as_ref().map(|open| &open.kind),
            Some(Overlay::Toolbox(_))
        )
    }

    /// 打开或关闭离线无损工具箱覆层。
    pub(super) fn toggle_toolbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() {
            return;
        }
        if self.toolbox_open() {
            self.close_overlay(window, cx);
        } else {
            self.open_toolbox(None, window, cx);
        }
    }

    /// 打开统一媒体处理工作台（已开着且传入 `initial_path` 时立即切换载入该文件）。
    pub(super) fn open_toolbox(
        &mut self,
        initial_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_toolbox_for_task(None, initial_path, window, cx);
    }

    /// 打开统一媒体处理工作台并关联源下载任务编号（用于从已完成任务舞台带入时间线微调）。
    pub(super) fn open_toolbox_for_task(
        &mut self,
        source_task_id: Option<TaskId>,
        initial_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() {
            return;
        }
        self.popover = None;
        self.speed_popover = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        if let Some(OpenOverlay {
            kind: Overlay::Toolbox(view),
            ..
        }) = &self.overlay
        {
            if let Some(path) = initial_path {
                view.update(cx, |v, cx| {
                    v.open_with_file(path, source_task_id, None, window, cx);
                });
            }
            cx.notify();
            return;
        }
        let before = match self.overlay.take() {
            Some(prev) => {
                self.cleanup_closing_overlay(&prev, window, cx);
                prev.before
            }
            None => window.focused(cx),
        };
        let home = self.home.clone();
        let tasks = self.tasks.clone();
        let view = cx.new(|cx| {
            let mut v = ToolboxView::new(tasks, home, None, window, cx);
            if let Some(path) = initial_path {
                v.open_with_file(path, source_task_id, None, window, cx);
            }
            v
        });
        let subscription = cx.subscribe_in(
            &view,
            window,
            |this: &mut Self, _, event: &ToolboxEvent, window, cx| match event {
                ToolboxEvent::Dismissed => this.close_overlay(window, cx),
                ToolboxEvent::OpenPlugins => this.open_plugins(None, window, cx),
            },
        );
        self.overlay = Some(OpenOverlay {
            kind: Overlay::Toolbox(view),
            before,
            _subscription: subscription,
        });
        let keep_plugin = self.stage_waiting_account_plugin(cx);
        self.places.update(cx, |places, cx| {
            places.set_browse_visible(false, keep_plugin.as_deref(), window, cx);
        });
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// 打开设置；已开着时关上（在问要不要退出时不关）；插件页开着时直接切到设置。
    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() {
            return;
        }
        if self.settings_open() {
            self.close_overlay(window, cx);
        } else {
            self.open_settings(window, cx);
        }
    }

    /// 打开插件页；已开着时关上（在问要不要退出时不关）；设置页开着时直接切到插件页。
    fn toggle_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() {
            return;
        }
        if self.plugins_open() {
            self.close_overlay(window, cx);
        } else {
            self.open_plugins(None, window, cx);
        }
    }

    /// 卸载插件覆层前同步擦除其中的敏感输入框，并回收无当前舞台等待任务接管的后台 `login` / `browse` 会话。
    fn cleanup_closing_overlay(
        &self,
        open: &OpenOverlay,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Overlay::Plugins(view) = &open.kind else {
            return;
        };
        let keep_plugin = {
            let tasks = self.tasks.read(cx);
            self.selected_row(tasks, cx).and_then(|row| {
                if !row.idle() {
                    return None;
                }
                match stage::offer(row) {
                    Some(Offer::AccountRequired(offer)) => Some(offer.plugin.clone()),
                    _ => None,
                }
            })
        };
        view.update(cx, |v, cx| {
            v.cleanup_before_close(keep_plugin.as_deref(), window, cx);
        });
    }

    /// 刷新内存缓存的可用云离线插件列表（仅在初始化、插件/账号变更、打开或关闭插件页及任务离散状态变化时调用）。
    fn refresh_cloud_plugins(&mut self, cx: &gpui_kit::App) {
        self.cloud_plugins = self.tasks.read(cx).service().cloud_plugins();
    }

    fn refresh_cloud_plugins_if_task_state_changed(&mut self, cx: &gpui_kit::App) {
        let stamp = {
            let tasks = self.tasks.read(cx);
            self.selected_row(tasks, cx)
                .map(|row| (row.task.id, row.since))
        };
        if stamp != self.cloud_plugins_task_stamp {
            self.cloud_plugins_task_stamp = stamp;
            self.refresh_cloud_plugins(cx);
        }
    }

    /// 关上设置页或插件页，焦点回到打开之前的地方；没开着时什么也不做。
    pub(super) fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.overlay.take() else {
            return;
        };
        self.cleanup_closing_overlay(&open, window, cx);
        self.refresh_cloud_plugins(cx);
        let browse_now = self.question.is_none() && self.section == WorkspaceSection::Places;
        self.places.update(cx, |places, cx| {
            places.set_browse_visible(browse_now, None, window, cx);
        });
        match &open.before {
            Some(before) => before.focus(window, cx),
            None => self.focus.focus(window, cx),
        }
        cx.notify();
    }

    /// 关上覆层前的弹窗（若插件页有模态确认或外部安装面板，先关弹窗）；否则关上覆层。
    pub(super) fn dismiss_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(OpenOverlay {
            kind: Overlay::Plugins(view),
            ..
        }) = &self.overlay
            && view.update(cx, |view, cx| view.dismiss_modal(window, cx))
        {
            cx.notify();
            return;
        }
        if let Some(OpenOverlay {
            kind: Overlay::Toolbox(view),
            ..
        }) = &self.overlay
            && view.update(cx, |view, cx| view.dismiss_open_menu(cx))
        {
            cx.notify();
            return;
        }
        self.close_overlay(window, cx);
    }

    /// 打开设置；已开着、在问要不要退出时什么也不做。读不出设置时提示原因。
    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open() || self.question.is_some() {
            return;
        }
        self.popover = None;
        self.speed_popover = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        let settings = match self.tasks.read(cx).service().settings() {
            Ok(settings) => settings,
            Err(error) => {
                self.tell(
                    tr_format!(
                        "无法读取设置：{error}",
                        "無法讀取設定：{error}",
                        "Could not read settings. {error}"
                    ),
                    cx,
                );
                return;
            }
        };
        let before = match self.overlay.take() {
            Some(prev) => {
                self.cleanup_closing_overlay(&prev, window, cx);
                prev.before
            }
            None => window.focused(cx),
        };
        let home = self.home.clone();
        let (tasks, updates) = (self.tasks.clone(), self.updates.clone());
        let view = cx.new(|cx| SettingsView::new(tasks, updates, home, settings, window, cx));
        let subscription = cx.subscribe_in(
            &view,
            window,
            |this: &mut Self, _, event: &SettingsEvent, window, cx| match event {
                SettingsEvent::Dismissed => this.close_overlay(window, cx),
            },
        );
        self.overlay = Some(OpenOverlay {
            kind: Overlay::Settings(view),
            before,
            _subscription: subscription,
        });
        let keep_plugin = self.stage_waiting_account_plugin(cx);
        self.places.update(cx, |places, cx| {
            places.set_browse_visible(false, keep_plugin.as_deref(), window, cx);
        });
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// 打开插件页（已开着时定位到 `target`）；在问要不要退出时什么也不做。
    pub(super) fn open_plugins(
        &mut self,
        target: Option<PluginTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() {
            return;
        }
        self.refresh_cloud_plugins(cx);
        self.popover = None;
        self.speed_popover = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        if let Some(OpenOverlay {
            kind: Overlay::Plugins(view),
            ..
        }) = &self.overlay
        {
            if let Some(target) = target {
                view.update(cx, |view, cx| view.select_plugin(target, window, cx));
            }
            cx.notify();
            return;
        }
        let before = self
            .overlay
            .as_ref()
            .map_or_else(|| window.focused(cx), |open| open.before.clone());
        let tasks = self.tasks.clone();
        let view = cx.new(|cx| PluginsView::new(tasks, target, window, cx));
        let subscription = cx.subscribe_in(
            &view,
            window,
            |this: &mut Self, _, event: &PluginsEvent, window, cx| match event {
                PluginsEvent::Dismissed => this.close_overlay(window, cx),
                PluginsEvent::BrowseFinished(outcome) => {
                    this.finish_plugin_browse(outcome.clone(), window, cx);
                }
                PluginsEvent::OpenInPlaces {
                    plugin_id,
                    account_id,
                } => {
                    let pid = plugin_id.clone();
                    let aid = account_id.clone();
                    this.close_overlay(window, cx);
                    this.section = WorkspaceSection::Places;
                    this.places.update(cx, |places, cx| {
                        places.set_browse_visible(true, None, window, cx);
                        places.open_plugin_in_places(pid, aid, window, cx);
                    });
                    cx.notify();
                }
            },
        );
        self.overlay = Some(OpenOverlay {
            kind: Overlay::Plugins(view),
            before,
            _subscription: subscription,
        });
        let keep_plugin = self.stage_waiting_account_plugin(cx);
        self.places.update(cx, |places, cx| {
            places.set_browse_visible(false, keep_plugin.as_deref(), window, cx);
        });
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn stage_waiting_account_plugin(&self, cx: &gpui_kit::App) -> Option<String> {
        let tasks = self.tasks.read(cx);
        self.selected_row(tasks, cx).and_then(|row| {
            if !row.idle() {
                return None;
            }
            match stage::offer(row) {
                Some(Offer::AccountRequired(offer)) => Some(offer.plugin.clone()),
                _ => None,
            }
        })
    }

    /// 打开插件页并选中插件 `id`（`settings` 为 true 时聚焦到它的设置区）。
    pub(super) fn open_plugins_at(
        &mut self,
        id: String,
        settings: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_plugins(Some(PluginTarget { id, settings }), window, cx);
    }

    /// 从首页插件快捷入口直达指定插件的浏览流。
    pub(super) fn open_plugin_browse(
        &mut self,
        plugin_id: String,
        entry_key: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_plugins(
            Some(PluginTarget {
                id: plugin_id.clone(),
                settings: false,
            }),
            window,
            cx,
        );
        if let Some(OpenOverlay {
            kind: Overlay::Plugins(view),
            ..
        }) = &self.overlay
        {
            view.update(cx, |view, cx| {
                view.start_plugin_browse(plugin_id, entry_key, label, window, cx);
            });
        }
    }

    /// 打开设置的「更新与关于」一组。
    fn open_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_at(Section::About, window, cx);
    }

    /// 打开设置的「浏览器扩展」一组（待机页底部入口与扩展 `open_app` 动作共用）。
    pub fn open_browser_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tasks
            .update(cx, |tasks, cx| tasks.refresh_browser_statuses(cx));
        self.open_settings_at(Section::Browser, window, cx);
    }

    /// 插件 `browse` 返回非空候选条目：关闭插件页覆层，新建批量预览并在主窗口选中进入批量预览舞台。
    fn finish_plugin_browse(
        &mut self,
        outcome: solen_app::BrowseOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_overlay(window, cx);
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.create_batch_from_browse(outcome, cx))
        {
            Ok(batch_id) => {
                self.viewing = true;
                self.reveal_batch(batch_id, By::Paste, window, cx);
            }
            Err(reason) => {
                self.tell(reason, cx);
            }
        }
    }

    /// 打开设置（已开着时照旧）并换到 `section` 这一组。
    fn open_settings_at(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
        if let Some(OpenOverlay {
            kind: Overlay::Settings(view),
            ..
        }) = &self.overlay
        {
            view.update(cx, |view, cx| view.show(section, cx));
        }
    }

    /// 响应顶栏主导航标签点击：已在「下载」功能区且无覆层时，再次点击「下载」标签退回新建下载首页。
    pub(super) fn activate_workspace_tab(
        &mut self,
        target: WorkspaceSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() {
            return;
        }
        if target == WorkspaceSection::Download
            && self.overlay.is_none()
            && self.section == WorkspaceSection::Download
        {
            self.show_home_stage(false, window, cx);
            return;
        }
        self.switch_workspace_section(target, window, cx);
    }

    /// 幂等切换顶层功能区分段（`下载` / `影视` / `浏览`），自动收起设置或插件管理覆层且不清除当前选中项。
    pub(super) fn switch_workspace_section(
        &mut self,
        target: WorkspaceSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() {
            return;
        }
        if self.places.read(cx).is_cmdk_open() {
            self.places
                .update(cx, |places, cx| places.close_cmdk(window, cx));
        }
        self.close_overlay(window, cx);
        self.popover = None;
        self.speed_popover = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        self.section = target;
        let browse_now = target == WorkspaceSection::Places;
        let video_now = target == WorkspaceSection::Video;
        let keep_plugin = (!browse_now)
            .then(|| self.stage_waiting_account_plugin(cx))
            .flatten();
        self.places.update(cx, |places, cx| {
            places.set_browse_visible(browse_now, keep_plugin.as_deref(), window, cx);
            if browse_now {
                places.ensure_initial_place_loaded(window, cx);
            }
        });
        if video_now {
            self.video.update(cx, |video, cx| video.ensure_loaded(cx));
        }
        cx.notify();
    }

    /// 打开 `⌘K` 粘贴与搜索统一浮层（可带预填查询/链接；`0` 插件环境下同样支持粘贴单条媒体链接进入统一选轨预览）。
    pub(super) fn open_cmdk_palette(
        &mut self,
        initial_text: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some()
            || self.editing_headers.is_some()
            || self.task_proxy.is_some()
            || self.places.read(cx).has_bulk_modal()
        {
            return;
        }
        if let Some(OpenOverlay {
            kind: Overlay::Plugins(view),
            ..
        }) = &self.overlay
            && view.read(cx).has_active_flow_or_modal()
        {
            return;
        }
        self.close_overlay(window, cx);
        self.popover = None;
        self.speed_popover = None;
        self.more = None;
        self.play_menu = None;
        self.media_process_menu = None;
        let sec = self.section;
        self.places.update(cx, |places, cx| {
            places.open_cmdk(sec, initial_text, window, cx);
        });
    }

    /// 切换 `⌘K` 统一浮层开关。
    pub(super) fn toggle_cmdk_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() || self.places.read(cx).has_bulk_modal() {
            return;
        }
        if self.places.read(cx).is_cmdk_open() {
            self.places
                .update(cx, |places, cx| places.close_cmdk(window, cx));
        } else {
            self.open_cmdk_palette(None, window, cx);
        }
    }

    /// 响应控制协议 `app.navigate`，用于自动化驱动或外部跳转顶层功能区、`⌘K` 浮层与插件管理视图。
    pub(crate) fn apply_control_navigation(
        &mut self,
        action: solen_control::WindowNavigateAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<solen_control::WindowNavigateStatus, String> {
        if let Some((w, h)) = action.resize {
            window.resize(gpui_kit::size(px(w), px(h)));
        }
        if let Some(locale_raw) = action.locale.as_deref() {
            let lang = match locale_raw {
                "zh-Hans" | "zh-CN" => solen_app::Language::Hans,
                "zh-Hant" | "zh-TW" => solen_app::Language::Hant,
                "en" => solen_app::Language::English,
                other => return Err(format!("未知的 locale: {other}")),
            };
            crate::i18n::set(lang, cx);
        }
        if let Some(sec_raw) = action.section.as_deref() {
            let target = match sec_raw {
                "download" => WorkspaceSection::Download,
                "video" => WorkspaceSection::Video,
                "browse" | "places" => WorkspaceSection::Places,
                other => return Err(format!("未知的 section: {other}")),
            };
            if self.section != target || self.overlay.is_some() {
                self.switch_workspace_section(target, window, cx);
            }
            if target == WorkspaceSection::Places {
                if let Some(pid) = action.plugin_id.clone() {
                    let aid = action.account_id.clone();
                    self.places.update(cx, |places, cx| {
                        places.open_plugin_in_places(pid, aid, window, cx);
                    });
                } else {
                    self.places.update(cx, |places, cx| {
                        places.return_to_browse_overview(window, cx);
                    });
                }
            }
        }
        if action.video_instances_modal.is_some()
            || action.video_instances_tab.is_some()
            || action.video_work_tab.is_some()
            || action.video_source.is_some()
            || action.video_category.is_some()
            || action.video_search.is_some()
            || action.video_batch_mode.is_some()
            || action.video_show_adult.is_some()
            || action.video_source_dropdown.is_some()
            || action.video_flat_categories.is_some()
            || action.video_scroll_y.is_some()
        {
            let m = action.video_instances_modal;
            let it = action.video_instances_tab.clone();
            let wt = action.video_work_tab.clone();
            let vs = action.video_source.clone();
            let vc = action.video_category.clone();
            let vq = action.video_search.clone();
            let vb = action.video_batch_mode;
            let va = action.video_show_adult;
            let vd = action.video_source_dropdown;
            let vfc = action.video_flat_categories;
            let vsy = action.video_scroll_y;
            self.video.update(cx, |video, cx| {
                video.apply_control_video_state(
                    crate::video::ControlVideoState {
                        instances_modal: m,
                        instances_tab: it.as_deref(),
                        work_tab: wt.as_deref(),
                        source: vs.as_deref(),
                        category: vc.as_deref(),
                        search: vq.as_deref(),
                        batch_mode: vb,
                        show_adult: va,
                        source_dropdown: vd,
                        flat_categories: vfc,
                        scroll_y: vsy,
                    },
                    window,
                    cx,
                );
            });
        }
        if let Some(plugins_open) = action.plugins_open {
            if plugins_open {
                self.places
                    .update(cx, |places, cx| places.close_cmdk(window, cx));
                let explicit_target = action.plugin_id.map(|id| PluginTarget {
                    id,
                    settings: false,
                });
                self.open_plugins(explicit_target.clone(), window, cx);
                if action.places_category
                    && let Some(OpenOverlay {
                        kind: Overlay::Plugins(view),
                        ..
                    }) = &this_overlay_ref(&self.overlay)
                {
                    let view = (*view).clone();
                    view.update(cx, |v, cx| {
                        v.focus_places_plugins(false, window, cx);
                        if let Some(target) = explicit_target {
                            v.select_plugin(target, window, cx);
                        }
                    });
                }
            } else if self.plugins_open() {
                self.close_overlay(window, cx);
            }
        }
        if let Some(toolbox_open) = action.toolbox_open {
            if toolbox_open {
                self.places
                    .update(cx, |places, cx| places.close_cmdk(window, cx));
                self.open_toolbox(action.toolbox_path.clone(), window, cx);
            } else if self.toolbox_open() {
                self.close_overlay(window, cx);
            }
        } else if let Some(path) = action.toolbox_path {
            self.places
                .update(cx, |places, cx| places.close_cmdk(window, cx));
            self.open_toolbox(Some(path), window, cx);
        }
        if let Some(cmdk_open) = action.cmdk_open {
            if cmdk_open {
                self.open_cmdk_palette(action.cmdk_query, window, cx);
            } else {
                self.places
                    .update(cx, |places, cx| places.close_cmdk(window, cx));
            }
        } else if let Some(q) = action.cmdk_query {
            self.open_cmdk_palette(Some(q), window, cx);
        }
        if let Some(tid) = action.task_id {
            if action.section.is_none() {
                if self.overlay.is_some() {
                    self.close_overlay(window, cx);
                }
                if self.section != WorkspaceSection::Download {
                    self.switch_workspace_section(WorkspaceSection::Download, window, cx);
                }
            }
            self.reveal_task(tid, By::Click, window, cx);
            if single_column(window) {
                self.viewing = true;
            }
            self.sync_stage_inputs(window, cx);
            self.sync_output(window, cx);
        }
        if let Some(rid) = action.live_reservation_id {
            if action.section.is_none() {
                if self.overlay.is_some() {
                    self.close_overlay(window, cx);
                }
                if self.section != WorkspaceSection::Download {
                    self.switch_workspace_section(WorkspaceSection::Download, window, cx);
                }
            }
            self.reveal_live_reservation(rid, By::Click, window, cx);
        }
        if action.home == Some(true) {
            if self.overlay.is_some() {
                self.close_overlay(window, cx);
            }
            if self.section != WorkspaceSection::Download {
                self.switch_workspace_section(WorkspaceSection::Download, window, cx);
            }
            self.show_home_stage(false, window, cx);
        }
        if let Some(pop_raw) = action.popover.as_deref() {
            if matches!(
                pop_raw,
                "home-download"
                    | "standby-postprocess"
                    | "live-reservation"
                    | "live-poll-interval"
                    | "live-segment"
                    | "live-postprocess"
                    | "live-window"
            ) && !self.is_home_stage_visible(window, cx)
            {
                self.show_home_stage(false, window, cx);
            }
            match pop_raw {
                "none" => {
                    self.close_popover(cx);
                    self.more = None;
                    self.play_menu = None;
                    self.media_process_menu = None;
                }
                "home-download" => {
                    self.set_home_mode(HomeMode::Download, false, window, cx);
                    self.close_popover(cx);
                }
                "standby-postprocess" => {
                    self.set_home_mode(HomeMode::Download, false, window, cx);
                    self.more = None;
                    self.play_menu = None;
                    self.media_process_menu = None;
                    self.popover = Some(Popover::StandbyPostprocess);
                }
                "live-reservation" => {
                    self.set_home_mode(HomeMode::LiveReservation, false, window, cx);
                    self.close_popover(cx);
                }
                "live-poll-interval" => {
                    self.set_home_mode(HomeMode::LiveReservation, false, window, cx);
                    self.popover = Some(Popover::LiveResDropdown(
                        popovers::LiveResDropdown::PollInterval,
                    ));
                }
                "live-segment" => {
                    self.set_home_mode(HomeMode::LiveReservation, false, window, cx);
                    self.popover =
                        Some(Popover::LiveResDropdown(popovers::LiveResDropdown::Segment));
                }
                "live-postprocess" => {
                    self.set_home_mode(HomeMode::LiveReservation, false, window, cx);
                    self.popover = Some(Popover::LiveResDropdown(
                        popovers::LiveResDropdown::Postprocess,
                    ));
                }
                "live-window" => {
                    self.set_home_mode(HomeMode::LiveReservation, false, window, cx);
                    self.popover = Some(Popover::LiveResDropdown(
                        popovers::LiveResDropdown::WatchWindow,
                    ));
                }
                "done-media-process" => {
                    if let Some(id) = self.selected(cx) {
                        self.close_popover(cx);
                        self.more = None;
                        self.play_menu = None;
                        self.media_process_menu = Some(id);
                    }
                }
                "kind-filter" => {
                    self.toggle_popover(Popover::KindFilter, cx);
                }
                "global-speed" => {
                    if self.popover != Some(Popover::GlobalSpeed) {
                        self.toggle_global_speed_popover(window, cx);
                    }
                }
                other => return Err(format!("未知的 popover: {other}")),
            }
        }
        if action.clip_open.is_some() || action.clip_start.is_some() || action.clip_end.is_some() {
            if self.places.read(cx).is_cmdk_open() {
                let c_open = action.clip_open;
                let c_start = action.clip_start.clone();
                let c_end = action.clip_end.clone();
                self.places.update(cx, |places, cx| {
                    places.set_cmdk_vod_clip(c_open, c_start, c_end, window, cx);
                });
            } else if let Some(id) = self.selected(cx) {
                let row_since = self.tasks.read(cx).row(id).map(|r| r.since);
                let cur_enabled = self
                    .picks
                    .get(&id)
                    .filter(|p| Some(p.since) == row_since)
                    .is_some_and(|p| p.clip_enabled);
                if let Some(flag) = action.clip_open
                    && cur_enabled != flag
                {
                    self.pick(id, stage::Pick::ToggleClip, cx);
                }
                if action.clip_start.is_some() || action.clip_end.is_some() {
                    let valid_pick = self.picks.get(&id).filter(|p| Some(p.since) == row_since);
                    let prev_start = valid_pick
                        .map(|p| p.clip_start_text.clone())
                        .unwrap_or_default();
                    let prev_end = valid_pick
                        .map(|p| p.clip_end_text.clone())
                        .unwrap_or_default();
                    let next_start = action.clip_start.unwrap_or(prev_start);
                    let next_end = action.clip_end.unwrap_or(prev_end);
                    let has_non_empty =
                        !next_start.trim().is_empty() || !next_end.trim().is_empty();
                    if action.clip_open != Some(false)
                        && has_non_empty
                        && !self
                            .picks
                            .get(&id)
                            .filter(|p| Some(p.since) == row_since)
                            .is_some_and(|p| p.clip_enabled)
                    {
                        self.pick(id, stage::Pick::ToggleClip, cx);
                    }
                    self.pick(
                        id,
                        stage::Pick::ClipTimes {
                            start: next_start,
                            end: next_end,
                        },
                        cx,
                    );
                }
                self.sync_stage_inputs(window, cx);
                self.sync_output(window, cx);
            }
        }
        if let Some(sub_open) = action.append_subtitles_open
            && let Some(id) = self.selected(cx)
        {
            self.set_subtitle_append_panel_open(id, sub_open, cx);
        }
        #[cfg(target_os = "macos")]
        if crate::main_window::is_background_no_activate() {
            solen_macos::park_background_test_window();
        }
        cx.notify();

        let section_name = match self.section {
            WorkspaceSection::Download => "download",
            WorkspaceSection::Video => "video",
            WorkspaceSection::Places => "places",
        }
        .to_owned();
        let overlay_name = match self.overlay.as_ref().map(|o| &o.kind) {
            Some(Overlay::Plugins(_)) => "plugins",
            Some(Overlay::Settings(_)) => "settings",
            Some(Overlay::Toolbox(_)) => "toolbox",
            None => "none",
        }
        .to_owned();
        Ok(solen_control::WindowNavigateStatus {
            supported: true,
            section: section_name,
            cmdk_open: self.places.read(cx).is_cmdk_open(),
            overlay: overlay_name,
        })
    }
}

/// 设置；读不出时为原因。
fn this_overlay_ref(overlay: &Option<OpenOverlay>) -> Option<&OpenOverlay> {
    overlay.as_ref()
}

fn read_settings(tasks: &Entity<Tasks>, cx: &gpui_kit::App) -> Result<Settings, String> {
    tasks
        .read(cx)
        .service()
        .settings()
        .map_err(|error| error.to_string())
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        {
            let selected_tid = self.selected(cx);
            let is_multi = self.list.read(cx).is_multi();
            let home_visible = self.is_home_stage_visible(window, cx);
            let tasks_ref = self.tasks.read(cx);
            let stale_popover = match self.popover {
                Some(Popover::TaskSpeed(tid) | Popover::TaskPostprocess(tid)) => {
                    is_multi
                        || selected_tid != Some(tid)
                        || !tasks_ref.row(tid).is_some_and(|r| {
                            !matches!(r.task.status, Status::Done | Status::DiscardUnfinished)
                        })
                }
                Some(Popover::StandbyPostprocess) => {
                    !home_visible || self.home_mode != HomeMode::Download
                }
                Some(Popover::LiveResDropdown(_)) => {
                    !home_visible || self.home_mode != HomeMode::LiveReservation
                }
                Some(Popover::MultiSpeed | Popover::MultiMore) => !is_multi,
                Some(
                    Popover::GlobalSpeed
                    | Popover::Concurrency
                    | Popover::KindFilter
                    | Popover::UpdateReady,
                )
                | None => false,
            };
            if stale_popover {
                self.popover = None;
                self.speed_popover = None;
            }
            if let Some(tid) = self.media_process_menu
                && (is_multi
                    || selected_tid != Some(tid)
                    || !tasks_ref
                        .row(tid)
                        .is_some_and(|r| r.task.status == Status::Done))
            {
                self.media_process_menu = None;
            }
            if let Some((tid, done, _)) = &self.play_menu
                && (is_multi
                    || selected_tid != Some(*tid)
                    || !tasks_ref
                        .row(*tid)
                        .is_some_and(|r| (r.task.status == Status::Done) == *done))
            {
                self.play_menu = None;
            }
            if let Some((tid, _)) = &self.more
                && (is_multi || selected_tid != Some(*tid) || tasks_ref.row(*tid).is_none())
            {
                self.more = None;
            }
        }
        if self.task_proxy.as_ref().is_some_and(|editor| {
            self.selected(cx) != Some(editor.id)
                || !self
                    .tasks
                    .read(cx)
                    .row(editor.id)
                    .is_some_and(|row| row.idle() && row.task.can_set_proxy())
        }) {
            self.task_proxy = None;
            self.sync_clipboard_baseline_if_enabled(cx);
        }
        self.sync_stage_inputs(window, cx);
        self.sync_output(window, cx);
        self.sync_batch_stage(window, cx);
        self.sync_stage_plugin_login(window, cx);
        let in_download_section = self.section == WorkspaceSection::Download;
        let done_names: BTreeSet<String> = self
            .tasks
            .read(cx)
            .rows()
            .iter()
            .filter(|r| matches!(r.task.status, Status::Done))
            .map(|r| r.task.spec.title.clone())
            .collect();

        let rate_at = self.tasks.read(cx).rate_at();
        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let single = single_column(window);
        let column = if single {
            width - 2. * COLUMN_LEFT
        } else {
            column_width(width)
        };
        let standby = in_download_section && single && self.standby(cx);
        let multi = in_download_section
            && !standby
            && self.overlay.is_none()
            && self.list.read(cx).is_multi();
        // 单栏多选时不进舞台（底部悬浮操作栏）；双栏下右侧舞台始终与左栏顶冠并列直通顶栏
        let staged = in_download_section
            && !standby
            && self.overlay.is_none()
            && (!single || (self.viewing && !multi));
        let selected_batch_id = if staged && !multi {
            self.list.read(cx).selected_batch()
        } else {
            None
        };
        let selected_live_res_id = if staged && !multi && selected_batch_id.is_none() {
            self.list.read(cx).selected_live_reservation()
        } else {
            None
        };
        let web =
            if staged && !multi && selected_batch_id.is_none() && selected_live_res_id.is_none() {
                self.web_page(cx)
            } else {
                None
            };
        let placed = self.place_page(
            web.as_ref().map(|(id, _)| *id),
            single || !in_download_section,
            cx,
        );
        let scene = if staged
            && !multi
            && selected_batch_id.is_none()
            && selected_live_res_id.is_none()
            && web.is_none()
        {
            self.scene(rate_at, cx)
        } else {
            None
        };
        let layout = if single {
            Layout::single(width, height)
        } else {
            Layout::beside(COLUMN_LEFT + column, width, height)
        };
        self.sync_preview(in_download_section && scene.is_some(), window, cx);
        let stage_thumb_url =
            if staged && !multi && selected_batch_id.is_none() && selected_live_res_id.is_none() {
                let tasks_ref = self.tasks.read(cx);
                self.selected_row(tasks_ref, cx)
                    .and_then(stage::offer)
                    .and_then(|offer| match offer {
                        Offer::WebQuality(resolved) => resolved.media.thumbnail.clone(),
                        _ => None,
                    })
                    .filter(|u| {
                        u.trim()
                            .get(..8)
                            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
                    })
            } else {
                None
            };
        self.places
            .update(cx, |places, _| places.begin_image_frame());
        let stage_thumb = stage_thumb_url.and_then(|url| {
            self.places
                .update(cx, |places, _| places.get_or_queue_image(&url))
        });
        let stage = if multi && !single {
            Some(self.render_multi_stage(layout, rate_at, cx))
        } else if staged {
            if let Some(bid) = selected_batch_id {
                let batch_clone = self.tasks.read(cx).batch(bid).cloned();
                batch_clone.map(|batch| self.render_batch_stage(&batch, layout, rate_at, cx))
            } else if let Some(rid) = selected_live_res_id {
                let res_clone = self.tasks.read(cx).live_reservation(rid).cloned();
                res_clone.map(|res| self.render_live_reservation_stage(&res, layout, cx))
            } else if let Some(row) = self.selected_row(self.tasks.read(cx), cx) {
                if let Some(offer) = self.active_stage_account_offer(row) {
                    Some(self.render_stage_plugin_login(row, offer, layout, Instant::now(), cx))
                } else {
                    match (web, scene) {
                        (Some((_, heading)), _) => {
                            Some(self.render_web_page(row, heading, placed, layout, cx))
                        }
                        (None, Some(scene)) => {
                            Some(self.render_stage(row, scene, stage_thumb, layout, cx))
                        }
                        (None, None) => None,
                    }
                }
            } else {
                Some(self.render_home_stage((!single).then_some(layout), window, cx))
            }
        } else {
            None
        };
        let body = if let Some(open) = &self.overlay {
            let content = match &open.kind {
                Overlay::Settings(view) => view.clone().into_any_element(),
                Overlay::Plugins(view) => view.clone().into_any_element(),
                Overlay::Toolbox(view) => view.clone().into_any_element(),
            };
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(content)
                .into_any_element()
        } else if self.section == WorkspaceSection::Video {
            // 方向 A（已拍板）：彻底移除 432px 大左栏，主导航锚定在顶部剧场导轨最左端，下方享 100% 窗口全宽舞台
            let mode_switcher = self.render_compact_mode_switcher(cx);
            let playing_remote_key = self.player.read(cx).playing_remote_key().map(str::to_owned);
            let video_entity = self.video.clone();
            let stage_view = self.places.update(cx, |places, cx| {
                video_entity.update(cx, |video, cx| {
                    video.render_stage(
                        crate::video::VideoStageProps {
                            mode_switcher,
                            viewport_width: width,
                            viewport_height: height,
                            playing_remote_key: playing_remote_key.as_deref(),
                        },
                        places,
                        window,
                        cx,
                    )
                })
            });
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .child(stage_view)
                .into_any_element()
        } else if self.section == WorkspaceSection::Places {
            // 方向 A（已拍板）：彻底移除 432px 大左栏，浏览器/频道网格享 100% 全宽通透视野
            let mode_switcher = self.render_compact_mode_switcher(cx);
            let shell_weak = cx.entity().downgrade();
            let open_cmdk = move |window: &mut Window, cx: &mut gpui_kit::App| {
                let _ = shell_weak.update(cx, |this, cx| {
                    this.open_cmdk_palette(None, window, cx);
                });
            };
            let browse_stage = self.places.update(cx, |places, cx| {
                places.render_browse_stage_adaptive(
                    mode_switcher,
                    width,
                    single,
                    &done_names,
                    open_cmdk,
                    cx,
                )
            });
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .child(browse_stage)
                .into_any_element()
        } else if standby {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .px(px(COLUMN_LEFT))
                        .pt(px(COLUMN_TOP))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(self.render_sidebar_crown(cx))
                        .child(self.render_sidebar_cmdk_trigger(cx)),
                )
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(self.render_home_stage(None, window, cx)),
                )
                .into_any_element()
        } else if single && staged {
            div().into_any_element()
        } else {
            self.render_column(column, single, window, cx)
                .into_any_element()
        };
        let cmdk_overlay = self.places.update(cx, |places, cx| {
            places.render_cmdk_overlay(width, height, single, &done_names, cx)
        });
        let video_instances_modal = self.video.update(cx, |video, cx| {
            video.render_instances_modal(width, height, window, cx)
        });
        self.places.update(cx, |places, cx| {
            places.pump_images_if_needed(window, cx);
        });
        let corner = if self.overlay.is_some() {
            Some(stage::corner_disc(width, height, cx))
        } else {
            // 影视与浏览剧场暗场不绘制右下角高亮圆盘，让日冕平滑熄灭为纯净暗场底色
            None
        };
        let divider =
            (in_download_section && !standby && !single && self.overlay.is_none()).then(|| {
                let x = COLUMN_LEFT + column + 20.;
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(crate::ui::TITLE_HEIGHT + 10.))
                    .bottom(px(22.))
                    .w(px(1.))
                    .flex()
                    .flex_col()
                    .child(div().flex_1().bg(gpui_kit::linear_gradient(
                        180.,
                        gpui_kit::linear_color_stop(theme::alpha(theme::ink(), 0.02), 0.),
                        gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.18), 1.),
                    )))
                    .child(div().flex_1().bg(gpui_kit::linear_gradient(
                        180.,
                        gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.18), 0.),
                        gpui_kit::linear_color_stop(theme::alpha(theme::ink(), 0.02), 1.),
                    )))
            });
        let single_multi_bar = (multi && single).then(|| self.render_single_multi_bar(cx));
        let stage_menu = self.render_stage_action_menu(layout, cx);
        let popover = self.render_popover(column, layout, cx);
        let undo_toast = self
            .places
            .update(cx, |places, cx| places.render_undo_toast(cx));
        let places_bulk_modal = self
            .places
            .update(cx, |places, cx| places.render_bulk_download_modal(cx));
        let cx = &*cx;
        let tasks = self.tasks.read(cx);
        let standby_empty = !tasks.has_workspace_items();
        widgets::typeset(div())
            .key_context(self.key_context(cx))
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::paste_link))
            .on_action(cx.listener(Self::copy_link_key))
            .on_action(cx.listener(Self::new_task_key))
            .on_action(cx.listener(Self::open_settings_key))
            .on_action(cx.listener(Self::open_command_palette_key))
            .on_action(cx.listener(Self::cmdk_confirm_key))
            .on_action(cx.listener(Self::cmdk_next_scope_key))
            .on_action(cx.listener(Self::cmdk_prev_scope_key))
            .on_action(cx.listener(Self::focus_search_key))
            .on_action(cx.listener(Self::select_all_key))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::previous))
            .on_action(cx.listener(Self::next))
            .on_action(cx.listener(Self::primary))
            .on_action(cx.listener(Self::toggle_pause))
            .on_drop(cx.listener(Self::drop_external_paths))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .text_color(theme::ink())
            .text_size(px(14.))
            .child(backdrop::layer())
            .children(corner)
            .child(self.render_header(tasks, single, cx))
            .child(body)
            .children(divider)
            .children(stage)
            .children(single_multi_bar)
            .children(stage_menu)
            .children(popover)
            .child(self.render_notices(
                tasks,
                column,
                standby_empty || self.section == WorkspaceSection::Video,
                cx,
            ))
            .children(undo_toast)
            .children(video_instances_modal)
            .children(cmdk_overlay)
            .children(places_bulk_modal)
            .children(self.bulk_panel(width, height, cx))
            .children(self.render_question(width, height, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_baseline_only_offers_streams_magnets_known_pages_and_curl_commands() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let none: fn(&Url) -> bool = |_| false;
        let only_video: fn(&Url) -> bool = |url| url.host_str() == Some("video.example");
        let hint = crate::clipboard::hint_url_for_clipboard;
        assert!(hint(" https://a.example/v/index.m3u8?t=1 \n", none).is_some());
        assert!(hint("https://a.example/v/manifest.mpd?t=1", none).is_some());
        assert!(
            hint(
                "https://a.example/video.ism/manifest(format=mpd-time-csf)",
                none
            )
            .is_some()
        );
        assert!(hint("https://a.example/v/STREAM.MPD", none).is_some());
        assert!(hint("https://a.example/releases/app.dmg", none).is_some());
        assert!(hint(&format!("magnet:?xt=urn:btih:{hash}"), none).is_some());
        assert!(
            hint(
                "curl 'https://a.example/v.mp4' -H 'Referer: https://a.example/'",
                none
            )
            .is_some()
        );
        assert!(hint("https://a.example/watch?v=1", only_video).is_none());
        assert!(hint("https://video.example/watch?v=1", only_video).is_some());
        assert!(hint("magnet:?dn=a", none).is_none());
        assert!(hint("https://a.example/a.m3u8\nhttps://a.example/b.m3u8", none).is_none());
    }

    #[test]
    fn the_column_follows_the_window_width() {
        assert_eq!(TWO_COLUMNS, COLUMN_LEFT + COLUMN_MIN + skeleton::STAGE_ROOM);
        assert_eq!(column_width(2000.), COLUMN_MAX);
        assert_eq!(column_width(TWO_COLUMNS), COLUMN_MIN);
        assert!((column_width(1280.) - 396.8).abs() < 0.05);
        assert!((column_width(1440.) - 446.4).abs() < 0.05);
    }

    #[test]
    fn batch_created_focus_follows_replaced_selected_task_without_stealing_other_focus() {
        // 正选中被替换的占位单任务且未编辑：立即切至新批次预览舞台
        assert_eq!(
            batch_created_focus_action(true, true, false, false, true),
            BatchCreatedFocus::Reveal
        );
        // 正选中被替换的占位单任务、正在编辑输入框且新批次可见：静默换选不抢输入焦点
        assert_eq!(
            batch_created_focus_action(true, true, false, true, true),
            BatchCreatedFocus::SelectQuietly
        );
        // 正在搜索且新批次不匹配当前筛选条件：不触发会被 sync 覆盖的无效中间选中
        assert_eq!(
            batch_created_focus_action(true, true, false, true, false),
            BatchCreatedFocus::Keep
        );
        // 处于多选模式时：绝不清空用户的多选集合
        assert_eq!(
            batch_created_focus_action(true, true, true, true, true),
            BatchCreatedFocus::Keep
        );
        assert_eq!(
            batch_created_focus_action(false, false, true, false, true),
            BatchCreatedFocus::Keep
        );
        // 用户中途已切去查看别的任务（或刚提交了另一条待选中任务）：绝不抢走焦点
        assert_eq!(
            batch_created_focus_action(false, true, false, false, true),
            BatchCreatedFocus::Keep
        );
        // 当前无选中且未编辑（首页/空白舞台）：直接展示新批次预览
        assert_eq!(
            batch_created_focus_action(false, false, false, false, true),
            BatchCreatedFocus::Reveal
        );
        // 当前无选中但正在编辑输入框：不打断输入
        assert_eq!(
            batch_created_focus_action(false, false, false, true, true),
            BatchCreatedFocus::Keep
        );
    }
}
