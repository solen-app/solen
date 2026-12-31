//! 与窗口无关的任务状态：任务服务、列表里的各行与它们这次运行收到的进度、要用户看的提示、退出进行到哪一步、保存目录
//! 所在盘的可用空间、后打开的实例转交来的链接。各行只由服务的事件增删改（不论任务由谁新建、暂停、放弃）；对任务的
//! 操作在这里发起并收尾（读任务目录、继续的起点、没做成的提示），窗口只发起与显示，窗口不在时照常进行。

mod breaks;
mod operations;
mod pikpak;
mod quit;
mod row;

use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{Context, EventEmitter, Subscription, Task};
use hs_m3u8_core::{Leftover, Stage};
use solen_app::{Event, Events, Finished, SeedEnd, Service, Settings, Status, TaskId};
use solen_instance::{Handoff, Handoffs, Received};

pub use self::breaks::{hour_share, this_hour};
pub use self::operations::{Pasted, Refusal, Submitted, resume_label};
pub use self::pikpak::PikPak;
pub use self::quit::{Asked, Departure, Quit};
pub(crate) use self::row::hls_summary;
pub use self::row::{
    Amount, Disk, FileAmount, Output, Row, Walked, finished_text, folder, main_output,
};
#[cfg(test)]
pub use self::row::{Present, sample};
use crate::signals::{Level, Message};
use crate::wait::within;

/// 多久读一次保存目录所在盘的可用空间。
const FREE_SPACE_INTERVAL: Duration = Duration::from_secs(10);

/// 读一次可用空间最多等多久：网络盘掉线时读会卡住。
const FREE_SPACE_TIMEOUT: Duration = Duration::from_secs(3);

/// 保存目录所在盘可用空间检查失败的结构化原因（渲染期实时按当前语言本地化，杜绝切语缓存串味）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreeSpaceError {
    MissingFolder,
    TimedOut(u64),
    Io(String),
}

impl FreeSpaceError {
    pub fn display_text(&self) -> String {
        match self {
            Self::MissingFolder => {
                tr!("保存目录不存在", "儲存目錄不存在", "Save folder missing").to_owned()
            }
            Self::TimedOut(secs) => tr_format!(
                "读取可用空间超过 {secs} 秒",
                "讀取可用空間超過 {secs} 秒",
                "Free space check timed out after {secs} s"
            ),
            Self::Io(error) => tr_format!(
                "无法读取可用空间：{error}",
                "無法讀取可用空間：{error}",
                "Could not check free space. {error}"
            ),
        }
    }
}

pub(crate) fn free_space_checked(folder: &std::path::Path) -> Result<u64, FreeSpaceError> {
    match folder.try_exists() {
        Ok(true) => {
            fs4::available_space(folder).map_err(|error| FreeSpaceError::Io(error.to_string()))
        }
        Ok(false) => Err(FreeSpaceError::MissingFolder),
        Err(error) => Err(FreeSpaceError::Io(error.to_string())),
    }
}

/// 保存目录 `folder` 所在盘对本用户可用的字节数；目录不在（被删、所在的盘没接上）或读不出时返回本地化原因。
pub(crate) fn free_space(folder: &std::path::Path) -> Result<u64, String> {
    free_space_checked(folder).map_err(|err| err.display_text())
}

/// 要窗口处理的事。
pub enum TasksEvent {
    /// 后打开的实例转交来的（已接手）：窗口到前台，有链接就探测
    HandedOver(Handoff),
    /// 设置改了（不论由谁改的）：改后的
    Configured(Box<Settings>),
    /// 插件的状态、设置或记录变了
    PluginsChanged,
    /// 插件通过浏览器扩展同步到纯内存登录态
    PluginBrowserCookiesApplied { plugin_id: String },
    /// 插件仓库列表发生了增删
    PluginReposChanged,
    /// 浏览器扩展的注册状态或最近一次连接状态变了
    BrowserChanged,
    /// 离线无损工具箱作业进度或终态发生了变化
    ToolboxChanged,
    /// 后台有损转码队列作业发生了变化
    TranscodeChanged,
    /// 后台有损转码配置或组件状态发生了变化
    TranscodeConfigChanged,
    /// 后台多步媒体后处理流水线作业发生了变化
    PostprocessChanged,
    /// 媒体后处理流水线预设列表发生了增删改
    PostprocessPresetsChanged,
    /// 直播预约状态发生了变化
    LiveReservationChanged,
    /// 同构多源实例、影视追更、搜索历史或隔离收藏发生了变化
    VideoStateChanged,
    /// 浏览器扩展请求激活窗口或打开设置的「浏览器扩展」组
    BrowserUi(crate::native_messaging::BrowserUiAction),
    /// 新建了预览态批次；若由单任务解析返回 `Entries` 转化而来，附带被替换的原占位 `TaskId`
    BatchCreated {
        id: solen_app::BatchId,
        replaced_task: Option<TaskId>,
    },
}

/// 任务此刻合起来的样子。
pub struct Activity {
    /// 进行中的任务数：准备中与在运行的
    pub running: usize,
    /// 合计下载速度（字节每秒）
    pub speed: f64,
    /// 在运行的点播的平均进度（0 到 1，见 [`Row::progress_share`]）；没有时为 None
    pub progress: Option<f32>,
    /// 有在录的直播
    pub recording: bool,
    /// 在录的直播数量
    pub live_count: usize,
    /// 在录的直播合计码率（字节每秒）
    pub live_rate: f64,
}

/// 提示卡片附带的快捷操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeAction {
    /// 打开「设置 · 下载」以修改默认保存目录
    OpenDownloadSettings,
    /// 打开「设置 · 下载」以切换默认播放器
    OpenPlayerSettings,
    /// 使用系统浏览器打开微软官方 WebView2 Runtime 下载页
    OpenWebView2Download,
}

/// 提示正文：面向固定文本的通用提示，以及随界面语言即时刷新正文的结构化提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeContent {
    Plain(String),
    /// 轻量操作成功反馈（如静默入队、停用/恢复片源），数秒后自动消失。
    Toast(String),
    /// 检测到软件渲染自动切换为静态背景；关闭后按渲染器标识持久化抑制同环境重弹
    SoftwareRendering {
        renderer: String,
    },
    /// 动态背景不可用
    BackdropUnavailable {
        reason: String,
    },
    /// 全库首单无歧义自动开始后的默认目录提示
    FirstAutoStartFolder(PathBuf),
    /// Windows 缺少 Microsoft Edge WebView2 运行时
    WebView2Missing,
    /// 内置播放器在建立 IPC 前启动失败
    PlayerStartupFailed(crate::player::ipc::StartupFailure),
}

/// 一条要用户看到、关掉才消失的提示（操作没成、没删干净的东西，或首单默认目录非阻塞提示）。
pub struct Notice {
    pub id: u64,
    pub content: NoticeContent,
    pub action: Option<NoticeAction>,
}

impl Notice {
    /// 按当前界面语言即时生成提示正文（切换语言时无需重建通知）。
    pub fn display_text(&self, home: Option<&std::path::Path>) -> String {
        self.display_text_for(crate::i18n::current(), home)
    }

    /// 按指定语言生成提示正文（无全局状态依赖，供界面切换与并行测试复用）。
    pub fn display_text_for(
        &self,
        language: solen_app::Language,
        home: Option<&std::path::Path>,
    ) -> String {
        use solen_app::Language;
        match &self.content {
            NoticeContent::Plain(text) | NoticeContent::Toast(text) => text.clone(),
            NoticeContent::SoftwareRendering { .. } => match language {
                Language::Hans => "当前环境未启用硬件加速，已自动切换为静态背景。",
                Language::Hant => "目前環境未啟用硬體加速，已自動切換為靜態背景。",
                Language::English => {
                    "Hardware acceleration is unavailable. Using a static background."
                }
            }
            .to_owned(),
            NoticeContent::BackdropUnavailable { reason } => match language {
                Language::Hans => format!("动态背景暂不可用，已切换为静态背景：{reason}"),
                Language::Hant => format!("動態背景暫不可用，已切換為靜態背景：{reason}"),
                Language::English => {
                    format!("Dynamic background unavailable. Using a static background. {reason}")
                }
            },
            NoticeContent::FirstAutoStartFolder(folder) => {
                let shown = crate::format::path(folder, home);
                let home_fallback = home.is_some_and(|h| h == folder.as_path());
                if home_fallback {
                    match language {
                        Language::Hans => format!(
                            "未检测到系统的「下载」目录，首个任务已默认保存至主目录 {shown}，可随时更改"
                        ),
                        Language::Hant => format!(
                            "未偵測到系統的「下載」目錄，首個任務已預設儲存至主目錄 {shown}，可隨時更改"
                        ),
                        Language::English => format!(
                            "No Downloads folder detected. First download is saving to your home folder {shown}. You can change it anytime."
                        ),
                    }
                } else {
                    match language {
                        Language::Hans => format!("首个任务已开始下载，默认保存至 {shown}"),
                        Language::Hant => format!("首個任務已開始下載，預設儲存至 {shown}"),
                        Language::English => format!("First download started · Saving to {shown}"),
                    }
                }
            }
            NoticeContent::WebView2Missing => match language {
                Language::Hans => {
                    "当前系统未安装 Microsoft Edge WebView2 运行时，无法打开内置网页。请安装常青版运行库后重试。"
                }
                Language::Hant => {
                    "目前系統未安裝 Microsoft Edge WebView2 執行階段，無法開啟內建網頁。請安裝常青版執行階段後重試。"
                }
                Language::English => {
                    "Microsoft Edge WebView2 Runtime is not installed, so the built-in browser cannot open. Install the Evergreen Runtime and try again."
                }
            }
            .to_owned(),
            NoticeContent::PlayerStartupFailed(failure) => {
                let detail = crate::player::format_startup_failure(failure, language);
                match language {
                    Language::Hans => {
                        format!("{detail}。可在「设置 → 下载」切换为外部或系统播放器。")
                    }
                    Language::Hant => {
                        format!("{detail}。可在「設定 → 下載」切換為外部或系統播放器。")
                    }
                    Language::English => {
                        format!(
                            "{detail}. You can switch to an external or system player in Settings → Download."
                        )
                    }
                }
            }
        }
    }
}

/// 持久化记录已关闭过的软件渲染器标识的文件名（位于数据目录下）。
const DISMISSED_SOFTWARE_RENDERER_FILE: &str = "dismissed-software-renderer.txt";

pub struct Tasks {
    service: Rc<Service>,
    /// 按新建先后
    rows: Vec<Row>,
    /// 缓存的列表与每帧绘制的详情共用同一测速窗口。无进度时每秒推进，停传后速度仍能降到零。
    rate_at: Instant,
    /// 全部批次（含预览中与已开始）
    batches: Vec<solen_app::Batch>,
    /// 单任务解析返回 `Entries` 原子展开为预览批次后的映射（用于极快解析时把延迟到达的单任务选中平滑重定向至新批次）
    expanded_batches: std::collections::HashMap<TaskId, solen_app::BatchId>,
    /// 下一个进入新状态的行的 [`Row::since`]
    next_since: u64,
    /// 缓存的设置（随 `Event::SettingsChanged` 更新）
    settings: Settings,
    /// 新建任务默认保存到的目录（未设时取系统默认目录）
    folder: PathBuf,
    /// 应用数据根目录（任务库、插件、更新与内置网页数据均在其下）
    data_dir: PathBuf,
    /// 是否为 Windows 程序旁 `data/` 便携模式
    portable: bool,
    notices: Vec<Notice>,
    next_notice: u64,
    /// 全新空库首次有任务无歧义自动开始下载时，展示一次非阻塞默认保存目录提示
    first_auto_start_hint_armed: bool,
    quit: Quit,
    /// 撤回过几次退出（见 [`Tasks::stays`]）
    stays: u64,
    /// 保存目录所在盘的可用空间（字节）：还没读到时为 None，读不出、目录不在或读超时时为结构化原因
    free_space: Option<Result<u64, FreeSpaceError>>,
    /// 已装插件中有新版本的数量（供顶栏插件按钮显示角标）
    plugin_updates: usize,
    /// 本机已安装浏览器的 Native Messaging 注册与扩展连接状态缓存
    browser_statuses: Vec<solen_app::BrowserStatus>,
    /// 会话级「全部必选任务完成后睡眠/关机」实时状态与倒计时缓存
    after_queue: solen_app::AfterQueueState,
    /// 后台多步媒体后处理流水线作业实时快照（按编号降序）
    pipeline_jobs: Vec<solen_app::PipelineJob>,
    /// 后台独立有损转码作业实时快照（按编号降序）
    transcode_jobs: Vec<solen_app::TranscodeJob>,
    /// 持久化的媒体后处理流水线预设缓存（供新建下载、已完成舞台与工作台实时同步）
    pipeline_presets: Vec<solen_app::PipelinePreset>,
    /// 直播预约内存实时快照（由 `Event::LiveReservationChanged` 同步，渲染零 SQLite 查询）
    live_reservations: Vec<solen_app::LiveReservation>,
    /// 当前正由用户手动触发「立即检测」在途探活的直播预约编号集合
    probing_live_reservations: std::collections::HashSet<solen_app::LiveReservationId>,
    /// 已在本次会话触发过离线媒体摘要回填探测的已完成直链任务集合
    probed_file_summaries: std::collections::HashSet<TaskId>,
    pikpak: PikPak,
    /// 收得了后打开的实例转交来的（再次打开应用会回到窗口）；macOS 上总能点程序坞回到窗口，用不到
    #[cfg(not(target_os = "macos"))]
    receives_handoffs: bool,
    _events: Task<()>,
    _handoffs: Task<()>,
    _ticker: Task<()>,
    _free_space: Task<()>,
    _quitting: Subscription,
}

impl EventEmitter<TasksEvent> for Tasks {}

impl Tasks {
    /// `settings` 为初始设置；`handoffs` 为后打开的实例转交来的（见 solen-instance），收不了转交时为原因（提示一次，
    /// 之后打开的实例各自报错）。
    pub fn new(
        service: Service,
        mut events: Events,
        folder: PathBuf,
        data_dir: solen_app::DataDir,
        settings: Settings,
        handoffs: Result<Handoffs, String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let service = Rc::new(service);
        let now = Instant::now();
        let mut problems = Vec::new();
        let rows: Vec<Row> = match service.tasks() {
            Ok(tasks) => (0..)
                .zip(tasks)
                .map(|(since, task)| {
                    let unconfirmed = service.unconfirmed_source(task.id);
                    let mut row = Row::new(task, now, since);
                    if let Ok(Some(stage)) = service.stage(row.task.id) {
                        row.set_preparation(Some(stage));
                    }
                    row.unconfirmed_source = unconfirmed;
                    row
                })
                .collect(),
            Err(error) => {
                problems.push(tr_format!(
                    "无法读取任务列表：{error}",
                    "無法讀取任務清單：{error}",
                    "Could not load tasks. {error}"
                ));
                Vec::new()
            }
        };
        let batches: Vec<solen_app::Batch> = match service.batches() {
            Ok(batches) => batches,
            Err(error) => {
                problems.push(tr_format!(
                    "无法读取批次列表：{error}",
                    "無法讀取批次清單：{error}",
                    "Could not load batches. {error}"
                ));
                Vec::new()
            }
        };
        // 应用真要退出了（问过之后，或不经询问的退出，如别的平台注销）：停下所有任务、补写状态（最多等 2 秒）
        let quitting = cx.on_app_quit(|this: &mut Self, _| {
            // 没有窗口能显示了；补写不进的下次打开时按暂停处理（见 Service::close）
            let _unsaved = this.service.close();
            async {}
        });
        #[cfg(not(target_os = "macos"))]
        let receives_handoffs = handoffs.is_ok();
        let handing = match handoffs {
            Ok(mut handoffs) => cx.spawn(async move |this, cx| {
                while let Some(received) = handoffs.recv().await {
                    if this
                        .update(cx, |this, cx| this.receive(received, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }),
            Err(reason) => {
                problems.push(tr_format!(
                    "再次打开应用时，链接无法交给当前窗口：{reason}",
                    "再次開啟應用程式時，連結無法交給目前視窗：{reason}",
                    "Cannot receive links when Solen reopens. {reason}"
                ));
                Task::ready(())
            }
        };
        let receiving = cx.spawn(async move |this, cx| {
            while let Some(event) = events.recv().await {
                if this.update(cx, |this, cx| this.apply(event, cx)).is_err() {
                    break;
                }
            }
        });
        // 速度按时间窗算，没有新进度时也要随时间降下来；准备中的写着准备了多久：有任务在运行或准备中时每秒通知一次
        let ticker =
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let alive =
                        this.update(cx, |this, cx| {
                            if this.rows.iter().any(|r| {
                                matches!(r.task.status, Status::Running | Status::Preparing)
                            }) || this.batches.iter().any(|b| {
                                b.phase == solen_app::BatchPhase::Previewing
                                    && b.items.iter().any(|i| {
                                        matches!(i.probe_state, solen_app::BatchProbeState::Probing)
                                    })
                            }) || this.live_reservations.iter().any(|r| {
                                matches!(
                                    r.status,
                                    solen_app::LiveReservationStatus::Waiting
                                        | solen_app::LiveReservationStatus::Polling
                                )
                            }) {
                                this.rate_at = Instant::now();
                                cx.notify();
                            }
                        });
                    if alive.is_err() {
                        break;
                    }
                }
            });
        let plugin_updates = count_plugin_updates(&service);
        let browser_statuses = service.browser_statuses();
        let pipeline_jobs = service.postprocess_list().unwrap_or_default();
        let transcode_jobs = service.transcode_list().unwrap_or_default();
        let pipeline_presets = service.postprocess_presets().unwrap_or_default();
        let live_reservations = service.live_reservation_list().unwrap_or_default();
        let probing_live_reservations: std::collections::HashSet<solen_app::LiveReservationId> =
            live_reservations
                .iter()
                .filter(|r| service.is_live_reservation_probing(r.id))
                .map(|r| r.id)
                .collect();
        let first_auto_start_hint_armed =
            rows.is_empty() && batches.is_empty() && settings.folder.is_none();
        let mut tasks = Tasks {
            service,
            next_since: rows.len() as u64,
            rate_at: now,
            rows,
            batches,
            expanded_batches: std::collections::HashMap::new(),
            settings,
            folder,
            data_dir: data_dir.root,
            portable: data_dir.portable,
            notices: Vec::new(),
            next_notice: 0,
            first_auto_start_hint_armed,
            quit: Quit::Staying,
            stays: 0,
            free_space: None,
            plugin_updates,
            browser_statuses,
            after_queue: solen_app::AfterQueueState::default(),
            pipeline_jobs,
            transcode_jobs,
            pipeline_presets,
            live_reservations,
            probing_live_reservations,
            probed_file_summaries: std::collections::HashSet::new(),
            pikpak: PikPak::default(),
            #[cfg(not(target_os = "macos"))]
            receives_handoffs,
            _events: receiving,
            _handoffs: handing,
            _ticker: ticker,
            _free_space: Task::ready(()),
            _quitting: quitting,
        };
        for problem in problems {
            tasks.add_notice(problem);
        }
        tasks.reload_pikpak();
        let ids: Vec<TaskId> = tasks.rows.iter().map(|r| r.task.id).collect();
        for id in ids {
            tasks.after_stop(id, cx);
        }
        tasks.watch_free_space(cx);
        tasks
    }

    /// 再次打开应用时转交来的：已决定退出时不接手（交来的一方告诉用户正在退出）；否则接手，等着退出的、正在问要不要
    /// 退出的不再退出，交给窗口（[`TasksEvent::HandedOver`]）。一次没收成的转交提示原因。
    fn receive(&mut self, received: Received, cx: &mut Context<Self>) {
        match received {
            Ok(delivery) if self.quit == Quit::Leaving => delivery.refuse_leaving(),
            Ok(delivery) => {
                // 交出的一方已不等（2 秒没接手）时它已把链接告诉用户，这里不再处理
                let Some(handoff) = delivery.accept() else {
                    return;
                };
                if let Quit::Asking { reopened, .. } = &mut self.quit {
                    *reopened = true;
                }
                if self.quitting() {
                    self.cancel_quit(
                        tr!(
                            "应用被再次打开，已取消退出",
                            "應用程式被再次開啟，已取消結束",
                            "Quit canceled because Solen was reopened"
                        )
                        .to_owned(),
                    );
                }
                cx.emit(TasksEvent::HandedOver(handoff));
            }
            Err(reason) => self.add_notice(tr_format!(
                "未能收到再次打开应用时的链接：{reason}",
                "未能收到再次開啟應用程式時的連結：{reason}",
                "Could not receive the link. {reason}"
            )),
        }
        cx.notify();
    }

    fn apply(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Progress { id, progress } => {
                if let Some(row) = self.row_mut(id) {
                    row.rate
                        .update(Instant::now(), progress.received, progress.segments.done);
                    for (level, text) in crate::signals::between(row.progress.as_ref(), &progress) {
                        row.signal(level, text);
                    }
                    if progress.stage == Stage::Recording
                        && let Some(session) = row.breaks.observe(&progress)
                    {
                        row.signal(Level::Warn, Message::NewSession(session + 1));
                    }
                    row.progress = Some(*progress);
                }
            }
            Event::FlvLiveProgress { id, progress } => {
                if let Some(row) = self.row_mut(id) {
                    row.rate.update(Instant::now(), progress.bytes, 0);
                    for (level, text) in
                        crate::signals::between_flv_live(row.flv_live_progress.as_ref(), &progress)
                    {
                        row.signal(level, text);
                    }
                    row.flv_live_progress = Some(*progress);
                }
            }
            Event::FileProgress { id, progress } => {
                if let Some(row) = self.row_mut(id) {
                    // 文件没有片数：剩余时间另按字节算
                    row.rate.update(Instant::now(), progress.received, 0);
                    for (level, text) in
                        crate::signals::between_file(row.file_progress.as_ref(), &progress)
                    {
                        row.signal(level, text);
                    }
                    row.file_progress = Some(*progress);
                }
            }
            Event::TorrentProgress { id, progress } => {
                if let Some(row) = self.row_mut(id) {
                    // 没有片数：剩余时间另按字节算
                    row.rate.update(Instant::now(), progress.received, 0);
                    for (level, text) in
                        crate::signals::between_torrent(row.torrent_progress.as_ref(), &progress)
                    {
                        row.signal(level, text);
                    }
                    row.torrent_progress = Some(*progress);
                }
            }
            Event::CloudProgress { id, progress } => {
                // 换了一步或换了文件：哪些取回了、校验过了随之变了
                let moved = self.row(id).is_some_and(|row| {
                    row.cloud_progress
                        .as_ref()
                        .is_none_or(|was| cloud_step(was) != cloud_step(&progress))
                });
                if let Some(row) = self.row_mut(id) {
                    if let solen_app::CloudProgress::Fetching { received, .. } = progress.as_ref() {
                        // 没有片数：剩余时间另按字节算
                        row.rate.update(Instant::now(), *received, 0);
                    }
                    for (level, text) in
                        crate::signals::between_cloud(row.cloud_progress.as_ref(), &progress)
                    {
                        row.signal(level, text);
                    }
                    row.cloud_progress = Some(*progress);
                }
                if moved {
                    self.read_cloud_files(id);
                }
            }
            Event::WebProgress { id, progress } => {
                if let Some(row) = self.row_mut(id) {
                    if let solen_app::WebProgress::Fetching { received, .. } = progress.as_ref() {
                        row.rate.update(Instant::now(), *received, 0);
                    }
                    for (level, text) in
                        crate::signals::between_web(row.web_progress.as_ref(), &progress)
                    {
                        row.signal(level, text);
                    }
                    row.web_progress = Some(*progress);
                }
            }
            Event::ChecksumProgress { id, done, total } => {
                if let Some(row) = self.row_mut(id) {
                    row.checksum_progress = (total > 0).then_some((done, total));
                }
            }
            Event::Added { task } => self.added(*task),
            Event::Changed { task } => self.changed(*task, cx),
            Event::Stage { id, stage } => {
                if matches!(stage.as_deref(), Some(solen_app::Stage::Asking(_))) {
                    self.first_auto_start_hint_armed = false;
                }
                if let Some(row) = self.row_mut(id) {
                    row.set_preparation(stage.map(|stage| *stage));
                }
            }
            // 放弃的等结果到了再移除：没删干净的要写明是哪个任务，退出也等到那时
            Event::Removed { id } => self.rows.retain(|row| row.task.id != id || row.discarding),
            Event::Discarding { id } => {
                if let Some(row) = self.row_mut(id) {
                    row.discarding = true;
                }
            }
            Event::Discarded { id, result } => self.discarded(id, result, cx),
            Event::SeedingStarted { id } => {
                if let Some(row) = self.row_mut(id) {
                    row.task.seeding = true;
                    // 下载时的进度不再适用
                    row.torrent_progress = None;
                    row.signal(Level::Info, Message::Seeding);
                }
            }
            Event::SeedingNotSaved { id, reason } => {
                if let Some(row) = self.row_mut(id) {
                    row.signal(Level::Warn, Message::SeedSave(reason));
                }
            }
            Event::SeedingEnded { id, end, unsaved } => {
                let title = self.title(id);
                if let Some(row) = self.row_mut(id) {
                    row.task.seeding = false;
                    let totals = row
                        .torrent_progress
                        .as_ref()
                        .map(|p| (p.uploaded, p.wanted));
                    let level = match end {
                        SeedEnd::Reached | SeedEnd::Stopped => Level::Info,
                        SeedEnd::Incomplete => Level::Warn,
                        SeedEnd::Failed(_) => Level::Error,
                    };
                    row.signal(level, Message::SeedEnded(end, totals));
                }
                if let Some(error) = unsaved {
                    self.add_notice(tr_format!("「{title}」的做种状态保存失败（{error}），下次打开后可能继续做种", "「{title}」的做種狀態儲存失敗（{error}），下次開啟後可能繼續做種", "Could not save seeding status for “{title}” ({error}). Seeding may resume on next launch."
                    ));
                }
            }
            Event::Ended {
                id,
                status,
                result,
                total,
                recording,
                leftovers,
                unsaved,
            } => {
                if let Some(recording) = recording
                    && let Some(row) = self.row_mut(id)
                {
                    row.task.recording = recording;
                }
                let title = self.title(id);
                let lang = crate::i18n::current();
                let mut problems: Vec<String> = leftovers
                    .iter()
                    .map(|leftover| {
                        let detail = solen_app::format_leftover(leftover, lang);
                        tr_format!(
                            "「{title}」完成后未能删除：{detail}",
                            "「{title}」完成後未能刪除：{detail}",
                            "Could not remove {detail} after completing “{title}”"
                        )
                    })
                    .collect();
                if let Some(error) = unsaved {
                    problems.push(tr_format!(
                        "「{title}」已停止，但状态保存失败（{error}），稍后会自动重试",
                        "「{title}」已停止，但狀態儲存失敗（{error}），稍後會自動重試",
                        "“{title}” stopped. Could not save its state ({error}). Retrying later."
                    ));
                }
                self.ended(id, status, result, total, problems, cx);
            }
            Event::MediaWarning { id, warning } => {
                if let Some(row) = self.row_mut(id) {
                    row.signal(Level::Warn, Message::MediaWarning(warning));
                }
            }
            Event::TotalUnsaved { id, error } => {
                let title = self.title(id);
                self.add_notice(tr_format!(
                    "「{title}」的总片数保存失败：{error}；不影响下载",
                    "「{title}」的總片數儲存失敗：{error}；不影響下載",
                    "Could not save segment count for “{title}”. Download continues. {error}"
                ));
            }
            Event::ChecksumFailed { id, reason } => {
                let title = self.title(id);
                if let Some(row) = self.row_mut(id) {
                    row.checksum_progress = None;
                    row.signal(
                        Level::Warn,
                        Message::Raw(tr_format!(
                            "完成后校验失败：{reason}",
                            "完成後驗證失敗：{reason}",
                            "Checksum failed: {reason}"
                        )),
                    );
                }
                self.add_notice(tr_format!(
                    "「{title}」完成后校验失败：{reason}",
                    "「{title}」完成後驗證失敗：{reason}",
                    "Checksum failed for “{title}”: {reason}"
                ));
            }
            Event::SpeedLimitUnavailable { reason } => {
                self.add_notice(tr_format!(
                    "读取下载限速设置失败，保留当前限速：{reason}",
                    "讀取下載限速設定失敗，保留目前限速：{reason}",
                    "Could not read speed limit settings; keeping current limit: {reason}"
                ));
            }
            Event::Orphaned { paths, reason } => {
                let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                self.add_notice(tr_format!(
                    "任务保存失败，已取消新建，但留下了 {}：{reason}",
                    "任務儲存失敗，已取消新建，但留下了 {}：{reason}",
                    "Could not save task. Creation canceled. Remaining files · {} ({reason})",
                    paths.join(tr!("、", "、", ", "))
                ));
                if self.quitting() {
                    self.cancel_quit(
                        tr!(
                            "有需要处理的内容，已取消退出",
                            "有需要處理的內容，已取消結束",
                            "Quit canceled. Some items need attention."
                        )
                        .to_owned(),
                    );
                }
            }
            Event::SettingsChanged => self.configured(cx),
            Event::Plugin { .. } => {
                self.plugin_updates = count_plugin_updates(&self.service);
                cx.emit(TasksEvent::PluginsChanged);
            }
            Event::PluginReposChanged => {
                self.plugin_updates = count_plugin_updates(&self.service);
                cx.emit(TasksEvent::PluginReposChanged);
            }
            Event::BrowserChanged => {
                self.browser_statuses = self.service.browser_statuses();
                cx.emit(TasksEvent::BrowserChanged);
            }
            Event::ToolboxChanged(_) => {
                cx.emit(TasksEvent::ToolboxChanged);
            }
            Event::TranscodeChanged(job) => {
                if let Some(slot) = self.transcode_jobs.iter_mut().find(|j| j.id == job.id) {
                    *slot = *job;
                } else {
                    self.transcode_jobs.insert(0, *job);
                }
                cx.emit(TasksEvent::TranscodeChanged);
            }
            Event::TranscodeConfigChanged(_) => {
                cx.emit(TasksEvent::TranscodeConfigChanged);
            }
            Event::PostprocessChanged(job) => {
                if let Some(slot) = self.pipeline_jobs.iter_mut().find(|j| j.id == job.id) {
                    *slot = *job;
                } else {
                    self.pipeline_jobs.insert(0, *job);
                }
                cx.emit(TasksEvent::PostprocessChanged);
            }
            Event::PostprocessPresetsChanged => {
                if let Ok(presets) = self.service.postprocess_presets() {
                    self.pipeline_presets = presets;
                }
                cx.emit(TasksEvent::PostprocessPresetsChanged);
            }
            Event::VideoStateChanged => {
                cx.emit(TasksEvent::VideoStateChanged);
            }
            Event::LiveReservationChanged(reservation) => {
                if !Self::is_sentinel_live_reservation(&reservation) {
                    self.probing_live_reservations.remove(&reservation.id);
                }
                if let Some(slot) = self
                    .live_reservations
                    .iter_mut()
                    .find(|r| r.id == reservation.id)
                {
                    *slot = *reservation;
                } else {
                    self.live_reservations.insert(0, *reservation);
                }
                cx.emit(TasksEvent::LiveReservationChanged);
            }
            Event::LiveReservationProbing { id, probing } => {
                let changed = if probing {
                    self.probing_live_reservations.insert(id)
                } else {
                    self.probing_live_reservations.remove(&id)
                };
                if changed {
                    cx.emit(TasksEvent::LiveReservationChanged);
                }
            }
            Event::LiveReservationRemoved { id } => {
                self.probing_live_reservations.remove(&id);
                let before = self.live_reservations.len();
                self.live_reservations.retain(|r| r.id != id);
                if self.live_reservations.len() != before {
                    cx.emit(TasksEvent::LiveReservationChanged);
                }
            }
            Event::BrowserHandoffFailed { browser, reason } => {
                let name = browser.display_name();
                self.add_notice(tr_format!(
                    "{name} 交来的下载没能建任务：{reason}",
                    "{name} 交來的下載沒能建立任務：{reason}",
                    "Could not create a task from {name}. {reason}"
                ));
            }
            Event::ExtensionCookieState { state, .. } => {
                self.add_extension_cookie_notice(state);
            }
            Event::PluginExtensionCookieState { plugin_id, state } => {
                let applied = matches!(state, solen_app::ExtensionCookieState::Applied { .. });
                self.add_extension_cookie_notice(state);
                if applied {
                    cx.emit(TasksEvent::PluginBrowserCookiesApplied { plugin_id });
                }
            }
            Event::BatchAdded {
                batch,
                replaced_task,
            } => {
                self.first_auto_start_hint_armed = false;
                let id = batch.id;
                let previewing = batch.phase == solen_app::BatchPhase::Previewing;
                if let Some(tid) = replaced_task {
                    if self.expanded_batches.len() >= 64 {
                        self.expanded_batches
                            .retain(|_, bid| self.batches.iter().any(|b| b.id == *bid));
                    }
                    self.expanded_batches.insert(tid, id);
                }
                if !self.batches.iter().any(|b| b.id == id) {
                    self.batches.push(*batch);
                    if previewing {
                        cx.emit(TasksEvent::BatchCreated { id, replaced_task });
                    }
                }
            }
            Event::BatchChanged { batch } => {
                if let Some(existing) = self.batches.iter_mut().find(|b| b.id == batch.id) {
                    *existing = *batch;
                } else {
                    self.batches.push(*batch);
                }
            }
            Event::BatchRemoved { id } => {
                self.batches.retain(|b| b.id != id);
                self.expanded_batches.retain(|_, bid| *bid != id);
            }
            Event::SourceReplaced { id } => {
                if let Some(row) = self.row_mut(id) {
                    row.replacing_source = false;
                    row.unconfirmed_source = None;
                    row.signal(Level::Info, Message::SourceReplaced);
                }
            }
            Event::SourceUnconfirmed { id, unconfirmed } => {
                if let Some(row) = self.row_mut(id) {
                    row.replacing_source = false;
                    if let Some(ref info) = unconfirmed {
                        let lang = crate::i18n::current();
                        let summary = info
                            .reasons
                            .iter()
                            .map(|item| item.text(lang))
                            .collect::<Vec<_>>()
                            .join(tr!("；", "；", "; "));
                        row.signal(Level::Warn, Message::SourceUnconfirmed(summary));
                    }
                    row.unconfirmed_source = unconfirmed;
                }
            }
            Event::WeakResumeVerified { id } => {
                if let Some(row) = self.row_mut(id) {
                    row.signal(Level::Warn, Message::WeakResumeVerified);
                }
            }
            Event::ScheduleChanged => {}
            Event::AfterQueueChanged { state } => {
                if !state.blocked_reasons.is_empty() {
                    let details = state
                        .blocked_reasons
                        .iter()
                        .map(|reason| match reason {
                            solen_app::AfterQueueBlockReason::FailedTasks { count } => tr_format!(
                                "{count} 个失败任务",
                                "{count} 個失敗任務",
                                "{count} failed task(s)"
                            ),
                            solen_app::AfterQueueBlockReason::WaitingTasks { count } => tr_format!(
                                "{count} 个待处理任务",
                                "{count} 個待處理任務",
                                "{count} task(s) awaiting action"
                            ),
                            solen_app::AfterQueueBlockReason::ActiveLiveRecordings { count } => {
                                tr_format!(
                                    "{count} 个进行中的直播录制",
                                    "{count} 個進行中的直播錄製",
                                    "{count} active live recording(s)"
                                )
                            }
                            solen_app::AfterQueueBlockReason::ActivePostProcessing { count } => {
                                tr_format!(
                                    "{count} 个进行中的校验/后处理",
                                    "{count} 個進行中的校驗/後處理",
                                    "{count} active verification/post-processing job(s)"
                                )
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(tr!("、", "、", ", "));
                    self.add_notice(tr_format!(
                        "已取消自动睡眠/关机：存在 {details}",
                        "已取消自動睡眠/關機：存在 {details}",
                        "Auto sleep/shutdown cancelled due to: {details}"
                    ));
                }
                self.after_queue = state;
            }
            Event::AfterQueueTriggered { action } => {
                let bg = cx.background_executor().clone();
                cx.spawn(async move |this, cx| {
                    let result = bg.spawn(async move { crate::power::execute(action) }).await;
                    if let Err(reason) = result {
                        let _ = this.update(cx, |this, cx| {
                            this.add_notice(reason);
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
        }
        self.rate_at = Instant::now();
        cx.notify();
    }

    /// 设置改了：换上保存目录与设置快照，其余交给用到它们的。
    fn configured(&mut self, cx: &mut Context<Self>) {
        match self.service.settings() {
            Ok(settings) => {
                if let Some(folder) = &settings.folder {
                    self.first_auto_start_hint_armed = false;
                    if *folder != self.folder {
                        self.folder = folder.clone();
                        self.watch_free_space(cx);
                    }
                }
                self.settings = settings.clone();
                cx.emit(TasksEvent::Configured(Box::new(settings)));
            }
            Err(error) => self.add_notice(tr_format!(
                "无法读取更改后的设置：{error}",
                "無法讀取更改後的設定：{error}",
                "Could not load new settings. {error}"
            )),
        }
    }

    /// 建了任务（不论由谁建的）：加进列表；在退出时随即暂停（退出不开始新的运行）。
    fn added(&mut self, task: solen_app::Task) {
        if self.row(task.id).is_some() {
            return;
        }
        let id = task.id;
        let is_first_task = self.rows.is_empty();
        let in_batch = task.batch_id.is_some();
        if !is_first_task || in_batch {
            self.first_auto_start_hint_armed = false;
        }
        let started = matches!(
            task.status,
            Status::Running | Status::Preparing | Status::Queued
        );
        let auto_started = matches!(task.status, Status::Running | Status::Queued);
        let row = Row::new(task, Instant::now(), self.next_since);
        let ever_waited = row.ever_waited;
        if ever_waited {
            self.first_auto_start_hint_armed = false;
        }
        self.next_since += 1;
        self.rows.push(row);
        if auto_started && !ever_waited && is_first_task && !in_batch {
            self.maybe_show_first_auto_start_hint();
        }
        if started && self.quitting() {
            self.service.pause(id);
        }
    }

    /// 任务在存储里的内容变了：换上新的。状态变了（等用户的换了要做的事也算）时记下进入的先后，在退出时又走起来的随即
    /// 暂停；不再准备、也不在等用户时准备的步骤作废；开始运行时进度与速度重新算起（见 [`Row::start_run`]）；定下了的任务换了
    /// 输出的文件名时写信号。
    fn changed(&mut self, task: solen_app::Task, cx: &mut Context<Self>) {
        let since = self.next_since;
        let id = task.id;
        let Some(row) = self.row_mut(id) else {
            return;
        };
        let state = |status: &Status| {
            let ask = match status {
                Status::Waiting(ask) => Some(*ask),
                _ => None,
            };
            (std::mem::discriminant(status), ask)
        };
        let was = state(&row.task.status);
        let settled = row.task.spec.pending().is_none();
        let preparing = row.task.status == Status::Preparing;
        let running = row.task.status == Status::Running;
        let was_queued = row.task.status == Status::Queued;
        let had_renamed_from = row.task.renamed_from.is_some();
        let had_checksums = !row.task.checksums.is_empty();
        let prev_sidecars = row
            .task
            .result
            .as_ref()
            .and_then(|r| r.media.as_deref())
            .map(|m| m.sidecar_files.clone());
        let name = row.file_name.clone();
        if task.status == Status::Running && !running {
            row.start_run(task.write_only, Instant::now());
        }
        if !task.checksums.is_empty() {
            row.checksum_progress = None;
        }
        let in_batch = task.batch_id.is_some();
        let entered_waiting = matches!(task.status, Status::Waiting(_));
        if entered_waiting {
            row.ever_waited = true;
        }
        let ever_waited = row.ever_waited;
        row.set_task(task);
        if !matches!(row.task.status, Status::Preparing | Status::Waiting(_)) {
            row.preparation = None;
        }
        if !had_renamed_from && row.task.renamed_from.is_some() {
            row.signal(
                Level::Info,
                Message::DuplicateRenamed(row.file_name.clone()),
            );
        }
        if !had_checksums
            && !row.task.checksums.is_empty()
            && let Some(expected) = row.task.expected_checksum.as_deref()
        {
            match solen_app::compare_checksum(&row.task.checksums, expected) {
                solen_app::ChecksumMatch::Matched(algo) => {
                    row.signal(Level::Info, Message::ChecksumMatched(algo));
                }
                solen_app::ChecksumMatch::Mismatched(algo) => {
                    row.signal(Level::Warn, Message::ChecksumMismatch(algo));
                }
                _ => {}
            }
        }
        if (preparing || was_queued) && row.task.status == Status::Running {
            row.signal(Level::Info, Message::Download(row.file_name.clone()));
        } else if settled && row.file_name != name && row.task.renamed_from.is_none() {
            row.signal(Level::Info, Message::Renamed(row.file_name.clone()));
        }
        let now_state = state(&row.task.status);
        let now_queued = row.task.status == Status::Queued;
        let sidecars_changed = row.task.status == Status::Done
            && row
                .task
                .result
                .as_ref()
                .and_then(|r| r.media.as_deref())
                .map(|m| &m.sidecar_files)
                != prev_sidecars.as_ref();
        let auto_started = !ever_waited
            && !in_batch
            && matches!(row.task.status, Status::Running | Status::Queued);
        let started = matches!(
            row.task.status,
            Status::Running | Status::Preparing | Status::Queued
        );
        if entered_waiting || in_batch {
            self.first_auto_start_hint_armed = false;
        } else if auto_started {
            self.maybe_show_first_auto_start_hint();
        }
        if !was_queued && now_queued {
            let rank = self.queue_rank(id).unwrap_or(1);
            if let Some(row) = self.row_mut(id) {
                row.signal(Level::Info, Message::Queued(rank));
            }
        }
        if now_state == was {
            if sidecars_changed {
                self.check_output(id, None, cx);
            }
            return;
        }
        if let Some(row) = self.row_mut(id) {
            row.since = since;
        }
        self.next_since += 1;
        if started && self.quitting() {
            self.service.pause(id);
        }
        self.quit_if_idle(cx);
    }

    /// 放弃做完了：移除这一行；没做成的留着。没删干净与没做成的提示出来，在退出时就不退出了。
    fn discarded(
        &mut self,
        id: TaskId,
        result: Result<Vec<Leftover>, String>,
        cx: &mut Context<Self>,
    ) {
        let title = self.title(id);
        let problems = match result {
            Ok(leftovers) => {
                self.rows.retain(|row| row.task.id != id);
                let lang = crate::i18n::current();
                leftovers
                    .iter()
                    .map(|leftover| {
                        let detail = solen_app::format_leftover(leftover, lang);
                        tr_format!(
                            "放弃「{title}」时未能删除：{detail}",
                            "放棄「{title}」時未能刪除：{detail}",
                            "Could not remove {detail} when discarding “{title}”"
                        )
                    })
                    .collect()
            }
            Err(reason) => {
                if let Some(row) = self.row_mut(id) {
                    row.discarding = false;
                }
                vec![tr_format!(
                    "放弃「{title}」失败：{reason}",
                    "放棄「{title}」失敗：{reason}",
                    "Could not discard “{title}”. {reason}"
                )]
            }
        };
        if !problems.is_empty() && self.quitting() {
            self.cancel_quit(
                tr!(
                    "放弃未完成，已取消退出",
                    "放棄未完成，已取消結束",
                    "Quit canceled. Discard incomplete."
                )
                .to_owned(),
            );
        }
        for text in problems {
            self.add_notice(text);
        }
        self.after_stop(id, cx);
        self.quit_if_idle(cx);
    }

    /// 任务停下：改状态、总片数与结果，写信号，作废之前读到的任务目录内容后重读（或查输出）；`problems` 为要用户
    /// 看的提示（没删掉的东西、状态没写进存储）。退出中遇到失败或要提示的就不退出，留给用户看。
    fn ended(
        &mut self,
        id: TaskId,
        status: Status,
        result: Option<Finished>,
        total: Option<usize>,
        problems: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let title = self.title(id);
        let failed = matches!(status, Status::Failed(_));
        if let Some(row) = self.row_mut(id) {
            // 放弃时任务先停下，这时的「暂停」不是用户要的，不写
            if !row.discarding {
                let (level, text) = ended_signal(&status, &row.task.spec, result.as_ref());
                row.signal(level, text);
                if status == Status::Done && row.task.renamed_from.is_some() {
                    row.signal(
                        Level::Info,
                        Message::DuplicateRenamed(row.file_name.clone()),
                    );
                }
            }
            row.task.status = status;
            if result.is_some() {
                row.task.result = result;
            }
            if total.is_some() {
                row.task.total = total;
            }
            row.forget_disk();
        }
        if self.quitting() && (failed || !problems.is_empty()) {
            self.cancel_quit(tr_format!(
                "「{title}」需要处理，已取消退出",
                "「{title}」需要處理，已取消結束",
                "Quit canceled. “{title}” needs attention."
            ));
        }
        for text in problems {
            self.add_notice(text);
        }
        self.after_stop(id, cx);
        self.quit_if_idle(cx);
    }

    /// （重新）开始读保存目录所在盘的可用空间：在后台读，每 10 秒一次。一次读超过 3 秒就先报超时，等它读完再接着
    /// 按间隔读，不叠着发起新的；换了保存目录时调一次，立即按新目录读。
    fn watch_free_space(&mut self, cx: &mut Context<Self>) {
        let folder = self.folder.clone();
        self._free_space = cx.spawn(async move |this, cx| {
            loop {
                let target = folder.clone();
                let mut read = std::pin::pin!(
                    cx.background_executor()
                        .spawn(async move { free_space_checked(&target) })
                );
                let early = within(
                    read.as_mut(),
                    cx.background_executor().timer(FREE_SPACE_TIMEOUT),
                )
                .await;
                let value = match early {
                    Some(value) => value,
                    None => {
                        let late = Err(FreeSpaceError::TimedOut(FREE_SPACE_TIMEOUT.as_secs()));
                        let alive = this.update(cx, |this, cx| {
                            this.free_space = Some(late);
                            cx.notify();
                        });
                        if alive.is_err() {
                            break;
                        }
                        read.await
                    }
                };
                let alive = this.update(cx, |this, cx| {
                    if this.free_space.as_ref() != Some(&value) {
                        this.free_space = Some(value);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(FREE_SPACE_INTERVAL).await;
            }
        });
    }

    pub fn rate_at(&self) -> Instant {
        self.rate_at
    }

    pub fn activity(&self) -> Activity {
        let running: Vec<&Row> = self
            .rows
            .iter()
            .filter(|row| row.task.status == Status::Running)
            .collect();
        let preparing = self
            .rows
            .iter()
            .filter(|row| row.task.status == Status::Preparing)
            .count();
        let shares: Vec<f32> = running
            .iter()
            .filter_map(|row| row.progress_share())
            .collect();
        let mut live_count = 0usize;
        let mut live_rate = 0.0f64;
        for row in &running {
            if row.recording() {
                live_count += 1;
                let rate = row.rate.bytes_per_second(self.rate_at);
                if rate > 0.0 {
                    live_rate += rate;
                } else if let Some(amount) = Amount::of(row) {
                    let secs = amount.duration.as_secs_f64();
                    if secs > 0.0 {
                        live_rate += amount.bytes as f64 / secs;
                    }
                }
            }
        }
        Activity {
            running: running.len() + preparing,
            speed: running
                .iter()
                .map(|row| row.rate.bytes_per_second(self.rate_at))
                .sum(),
            progress: (!shares.is_empty())
                .then(|| shares.iter().sum::<f32>() / shares.len() as f32),
            recording: live_count > 0,
            live_count,
            live_rate,
        }
    }

    /// 排队任务 `id` 在队列中的位次（从 1 起）；不在排队时为 None。
    pub fn queue_rank(&self, id: TaskId) -> Option<u32> {
        let mut queued: Vec<(i64, TaskId)> = self
            .rows
            .iter()
            .filter(|row| row.task.status == Status::Queued)
            .map(|row| (row.task.queue_pos, row.task.id))
            .collect();
        queued.sort_by_key(|(pos, tid)| (*pos, tid.0));
        queued
            .iter()
            .position(|(_, tid)| *tid == id)
            .map(|index| (index + 1) as u32)
    }

    /// 缓存的设置快照。
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// 收得了后打开的实例转交来的：再次打开应用会回到窗口。
    #[cfg(not(target_os = "macos"))]
    pub fn receives_handoffs(&self) -> bool {
        self.receives_handoffs
    }

    pub fn service(&self) -> &Rc<Service> {
        &self.service
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn batches(&self) -> &[solen_app::Batch] {
        &self.batches
    }

    pub fn pipeline_presets(&self) -> &[solen_app::PipelinePreset] {
        &self.pipeline_presets
    }

    /// 内存缓存的全部直播预约列表（渲染路径零 SQLite 查询）。
    pub fn live_reservations(&self) -> &[solen_app::LiveReservation] {
        &self.live_reservations
    }

    /// 按编号读取内存缓存中的单条直播预约。
    pub fn live_reservation(
        &self,
        id: solen_app::LiveReservationId,
    ) -> Option<&solen_app::LiveReservation> {
        self.live_reservations.iter().find(|r| r.id == id)
    }

    /// 指定直播预约是否正处于手动触发的在途开播探测中。
    pub fn is_live_reservation_probing(&self, id: solen_app::LiveReservationId) -> bool {
        self.probing_live_reservations.contains(&id)
    }

    /// 判断一条直播预约是否应当作为守候条目显示在左栏「等待开播」分组中。
    pub fn is_sentinel_live_reservation(res: &solen_app::LiveReservation) -> bool {
        matches!(
            res.status,
            solen_app::LiveReservationStatus::Waiting
                | solen_app::LiveReservationStatus::Polling
                | solen_app::LiveReservationStatus::Failed
        )
    }

    /// 当前是否存在需要在左栏「等待开播」分组中呈现的直播预约。
    pub fn has_visible_live_reservations(&self) -> bool {
        self.live_reservations
            .iter()
            .any(Self::is_sentinel_live_reservation)
    }

    /// 下载工作区是否存在任何左栏条目（单任务、批次或等待开播的直播预约）。
    pub fn has_workspace_items(&self) -> bool {
        !self.rows.is_empty() || !self.batches.is_empty() || self.has_visible_live_reservations()
    }

    /// 正在排队或运行中的后台多步流水线作业数量。
    pub fn active_postprocess_count(&self) -> usize {
        self.pipeline_jobs
            .iter()
            .filter(|j| j.status.is_active())
            .count()
    }

    /// 正在排队或运行中的独立后台转码作业数量。
    pub fn active_transcode_count(&self) -> usize {
        self.transcode_jobs
            .iter()
            .filter(|j| j.status.is_active())
            .count()
    }

    /// 汇总当前所有活跃的媒体处理作业数（多步流水线 + 独立无损处理 + 独立硬件转码）。
    pub fn active_media_processing_count(&self) -> usize {
        let lossless = self
            .service
            .toolbox_jobs()
            .into_iter()
            .filter(|j| j.status == solen_app::ToolboxJobStatus::Running)
            .count();
        self.active_postprocess_count() + self.active_transcode_count() + lossless
    }

    /// 当前活跃后台后处理/转码作业的平均进度（0.0..=1.0），供顶栏环形进度感知。
    pub fn active_postprocess_progress(&self) -> Option<f32> {
        let mut count = 0usize;
        let mut sum = 0f32;
        for job in self.pipeline_jobs.iter().filter(|j| j.status.is_active()) {
            count += 1;
            sum += f32::from(job.progress_permille.min(1000)) / 1000.0;
        }
        for job in self.transcode_jobs.iter().filter(|j| j.status.is_active()) {
            count += 1;
            sum += f32::from(job.progress_permille.min(1000)) / 1000.0;
        }
        (count > 0).then_some(sum / count as f32)
    }

    /// 查询与指定下载任务关联的最新一条后处理流水线作业（按编号降序取首条）。
    pub fn latest_postprocess_job_for_task(&self, id: TaskId) -> Option<&solen_app::PipelineJob> {
        self.pipeline_jobs
            .iter()
            .find(|j| j.source_task_id == Some(id))
    }

    /// 读取指定下载任务绑定的后处理策略（读取失败时回退为 `Auto`）。
    pub fn task_postprocess_binding(&self, id: TaskId) -> solen_app::TaskPostprocessBinding {
        self.service
            .task_postprocess_binding(id)
            .unwrap_or_default()
    }

    /// 刷新后台流水线作业缓存（例如清空已结束记录后立即同步视图）。
    pub fn refresh_postprocess_jobs(&mut self, cx: &mut Context<Self>) {
        if let Ok(jobs) = self.service.postprocess_list() {
            self.pipeline_jobs = jobs;
            cx.emit(TasksEvent::PostprocessChanged);
            cx.notify();
        }
    }

    pub fn batch(&self, id: solen_app::BatchId) -> Option<&solen_app::Batch> {
        self.batches.iter().find(|b| b.id == id)
    }

    pub fn expanded_batch(&self, id: TaskId) -> Option<solen_app::BatchId> {
        let bid = *self.expanded_batches.get(&id)?;
        self.batch(bid).map(|_| bid)
    }

    pub fn row(&self, id: TaskId) -> Option<&Row> {
        self.rows.iter().find(|row| row.task.id == id)
    }

    pub fn show_recording_page(&mut self, id: TaskId, page: Option<usize>, cx: &mut Context<Self>) {
        if let Some(row) = self.row_mut(id) {
            row.recording_page = page;
            cx.notify();
        }
    }

    fn row_mut(&mut self, id: TaskId) -> Option<&mut Row> {
        self.rows.iter_mut().find(|row| row.task.id == id)
    }

    /// 列表里的名字；行已不在（放弃做完）时写编号。
    pub fn title(&self, id: TaskId) -> String {
        self.row(id)
            .map_or_else(|| id.to_string(), |r| r.task.spec.title.clone())
    }

    pub fn folder(&self) -> &PathBuf {
        &self.folder
    }

    /// 应用数据根目录（任务库、插件与内置网页数据均在其下）。
    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// 是否为 Windows 程序旁 `data/` 便携模式。
    pub fn portable(&self) -> bool {
        self.portable
    }

    /// 内置网页同时最多开几个（设置里的）。
    pub fn web_pages(&self) -> u8 {
        self.settings.web_pages
    }

    /// 换内置网页同时最多开几个（[`solen_app::Settings::WEB_PAGES`]）：存进了才换。存不进时为原因。
    pub fn set_web_pages(&mut self, pages: u8, cx: &mut Context<Self>) -> Result<(), String> {
        self.service
            .set_web_pages(pages)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.web_pages = pages;
        cx.notify();
        Ok(())
    }

    /// 换同时下载上限（[`solen_app::Settings::MAX_CONCURRENT`]）：存进了才换。
    pub fn set_max_concurrent(&mut self, limit: u8, cx: &mut Context<Self>) -> Result<(), String> {
        self.service
            .set_max_concurrent(limit)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.max_concurrent = limit;
        cx.notify();
        Ok(())
    }

    /// 换全局下载限速（字节/秒，None 为不限）：存进了才换。
    pub fn set_download_limit(
        &mut self,
        limit: Option<std::num::NonZeroU64>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_download_limit(limit)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.download_limit = limit;
        cx.notify();
        Ok(())
    }

    /// 返回当前时刻生效的并发上限、全局限速与命中时段规则。
    pub fn effective_limits(&self) -> solen_app::EffectiveLimits {
        self.service.effective_limits().unwrap_or_else(|_| {
            self.settings
                .schedule
                .effective_now(self.settings.max_concurrent, self.settings.download_limit)
        })
    }

    /// 当前是否因直播录制码率占满有效总限速而导致普通非直播任务被压低速率。
    pub fn live_throttling_normal(&self) -> bool {
        self.service.live_throttling_normal()
    }

    /// 保存分时段并发与限速计划。
    pub fn set_schedule(
        &mut self,
        schedule: solen_app::DownloadSchedule,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_schedule(schedule.clone())
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.schedule = schedule;
        cx.notify();
        Ok(())
    }

    /// 设置或清除单个任务的定时开始时刻（Unix 秒）。
    pub fn set_task_schedule(
        &mut self,
        id: TaskId,
        start_at: Option<i64>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let task = self
            .service
            .set_task_schedule(id, start_at)
            .map_err(|error| crate::i18n::error(&error))?;
        if let Some(row) = self.row_mut(id) {
            row.task = task;
        }
        cx.notify();
        Ok(())
    }

    /// 当前会话级「全部完成后睡眠/关机」状态快照。
    pub fn after_queue_state(&self) -> &solen_app::AfterQueueState {
        &self.after_queue
    }

    /// 设置会话级「全部完成后睡眠/关机」动作。
    pub fn set_after_queue_action(
        &mut self,
        action: solen_app::AfterQueueAction,
        cx: &mut Context<Self>,
    ) {
        self.after_queue = self.service.set_after_queue_action(action);
        cx.notify();
    }

    /// 取消正在进行的睡眠/关机倒计时并复位动作。
    pub fn cancel_after_queue_countdown(&mut self, cx: &mut Context<Self>) {
        self.after_queue = self.service.cancel_after_queue_countdown();
        cx.notify();
    }

    /// 开关按类型分目录。
    pub fn set_categorize(&mut self, enabled: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.service
            .set_categorize(enabled)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.categorize = enabled;
        cx.notify();
        Ok(())
    }

    /// 保存按类型分目录规则。
    pub fn set_categories(
        &mut self,
        rules: solen_app::CategoryRules,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_categories(rules.clone())
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.categories = rules;
        cx.notify();
        Ok(())
    }

    /// 换重名处理方式。
    pub fn set_on_duplicate(
        &mut self,
        policy: solen_app::DuplicatePolicy,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_on_duplicate(policy)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.on_duplicate = policy;
        cx.notify();
        Ok(())
    }

    /// 当前已知的本机已安装浏览器状态。
    pub fn browser_statuses(&self) -> &[solen_app::BrowserStatus] {
        &self.browser_statuses
    }

    /// 是否至少有一个已安装浏览器处于有效已连接状态（待机底部指示用）。
    pub fn any_browser_connected(&self) -> bool {
        self.browser_statuses
            .iter()
            .any(solen_app::BrowserStatus::is_connected)
    }

    /// 是否已连接支持按站点授权读取普通窗口 Cookie 的浏览器扩展（`>= v0.8.0`）。
    pub fn has_site_cookie_extension(&self) -> bool {
        self.service.has_site_cookie_extension()
    }

    /// 为非无痕 HTTP(S) 任务发起浏览器扩展站点 Cookie 授权读取请求（仅驻留内存）。
    pub fn request_extension_cookies(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.request_extension_cookies(id) {
            self.tell(crate::i18n::error(&error), cx);
        } else {
            cx.notify();
        }
    }

    /// 返回本会话在内存中持有扩展授权 Cookie 或待授权请求的站点列表。
    pub fn active_extension_cookie_sites(&self) -> Vec<String> {
        self.service.active_extension_cookie_sites()
    }

    /// 清除本会话内存中缓存的扩展授权 Cookie（`site` 为 `None` 时清除全部站点）。
    pub fn clear_extension_cookies(&mut self, site: Option<&str>, cx: &mut Context<Self>) {
        self.service.clear_extension_cookies(site);
        cx.notify();
    }

    /// 刷新本机浏览器安装与 Native Messaging 注册状态。
    pub fn refresh_browser_statuses(&mut self, cx: &mut Context<Self>) {
        if let Ok(exe) = std::env::current_exe() {
            self.browser_statuses = self.service.refresh_browser_statuses(&exe, &self.data_dir);
            cx.notify();
        }
    }

    /// 为指定浏览器重新注册 Native Messaging 清单。
    pub fn register_browser_host(
        &mut self,
        browser: solen_app::BrowserKind,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|error| {
            tr_format!(
                "找不到程序路径：{error}",
                "找不到程式路徑：{error}",
                "Could not locate executable path. {error}"
            )
        })?;
        self.browser_statuses = self
            .service
            .register_browser_host(browser, &exe, &self.data_dir)
            .map_err(|error| crate::i18n::error(&error))?;
        cx.notify();
        Ok(())
    }

    /// 保存浏览器扩展接管规则。
    pub fn set_browser_settings(
        &mut self,
        browser: solen_app::BrowserSettings,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_browser_settings(browser.clone())
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.browser = browser;
        cx.notify();
        Ok(())
    }

    /// 转发扩展发来的窗口动作（激活主窗口或打开设置的「浏览器扩展」组）。
    pub fn request_browser_ui(
        &mut self,
        action: crate::native_messaging::BrowserUiAction,
        cx: &mut Context<Self>,
    ) {
        cx.emit(TasksEvent::BrowserUi(action));
    }

    /// 换完成后校验模式。
    pub fn set_checksum(
        &mut self,
        mode: solen_app::ChecksumMode,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_checksum(mode)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.checksum = mode;
        cx.notify();
        Ok(())
    }

    /// 开关剪贴板监听（默认关闭）。
    pub fn set_clipboard_monitor(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_clipboard_monitor(enabled)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.clipboard_monitor = enabled;
        cx.notify();
        Ok(())
    }

    /// 开关后台系统原生通知（默认开启）。
    pub fn set_system_notifications(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service
            .set_system_notifications(enabled)
            .map_err(|error| crate::i18n::error(&error))?;
        self.settings.system_notifications = enabled;
        cx.notify();
        Ok(())
    }

    /// 为指定任务记一条信号。
    pub fn push_signal(
        &mut self,
        id: TaskId,
        level: Level,
        message: Message,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_mut(id) {
            row.signal(level, message);
            cx.notify();
        }
    }

    /// 换新建任务默认保存到的目录：存进设置，存进了才换、按新目录读可用空间。存不进时为原因。
    pub fn set_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) -> Result<(), String> {
        self.service
            .set_folder(&folder)
            .map_err(|error| crate::i18n::error(&error))?;
        self.folder = folder;
        self.watch_free_space(cx);
        cx.notify();
        Ok(())
    }

    pub fn free_space(&self) -> Option<&Result<u64, FreeSpaceError>> {
        self.free_space.as_ref()
    }

    /// 已装插件中有新版本的数量。
    pub fn plugin_updates(&self) -> usize {
        self.plugin_updates
    }

    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }

    /// 加一条提示并通知窗口重画（错误与告警类，需用户关闭才消失）。
    pub fn tell(&mut self, text: String, cx: &mut Context<Self>) {
        self.add_notice(text);
        cx.notify();
    }

    /// 发出一条轻量成功提示，3.5 秒后自动消失（用户也可提前点击关闭）。
    pub fn toast(&mut self, text: String, cx: &mut Context<Self>) {
        let id = self.add_notice_content(NoticeContent::Toast(text), None);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(3_500))
                .await;
            let _ = this.update(cx, |tasks, cx| {
                if tasks.notices.iter().any(|n| n.id == id) {
                    tasks.dismiss_notice(id, cx);
                }
            });
        })
        .detach();
    }

    /// 报告软件渲染静态背景回退：若用户此前在同一软件渲染环境下已关闭过该提示，或当前列表已有同类型通知，则不重复弹出。
    pub fn tell_software_rendering(&mut self, renderer: String, cx: &mut Context<Self>) {
        let marker = self.data_dir.join(DISMISSED_SOFTWARE_RENDERER_FILE);
        if std::fs::read_to_string(&marker)
            .ok()
            .is_some_and(|saved| saved.trim() == renderer.trim())
        {
            return;
        }
        if self
            .notices
            .iter()
            .any(|n| matches!(n.content, NoticeContent::SoftwareRendering { .. }))
        {
            return;
        }
        self.add_notice_content(NoticeContent::SoftwareRendering { renderer }, None);
        cx.notify();
    }

    /// 报告动态背景不可用（结构化正文，支持切语言即时刷新；同类型通知已存在时不重复追加）。
    pub fn tell_backdrop_unavailable(&mut self, reason: String, cx: &mut Context<Self>) {
        if self
            .notices
            .iter()
            .any(|n| matches!(n.content, NoticeContent::BackdropUnavailable { .. }))
        {
            return;
        }
        self.add_notice_content(NoticeContent::BackdropUnavailable { reason }, None);
        cx.notify();
    }

    /// 报告 Windows 缺少 Microsoft Edge WebView2 运行时，提供一键前往微软官方下载页的引导（同类型已存在时不重复追加）。
    pub fn tell_webview2_missing(&mut self, cx: &mut Context<Self>) {
        if self
            .notices
            .iter()
            .any(|n| matches!(n.content, NoticeContent::WebView2Missing))
        {
            return;
        }
        self.add_notice_content(
            NoticeContent::WebView2Missing,
            Some(NoticeAction::OpenWebView2Download),
        );
        cx.notify();
    }

    /// 报告内置播放器在建立 IPC 前崩溃或超时（用户切离任务舞台时仍可见，支持一键前往下载设置切换播放器）。
    pub fn tell_player_startup_failed(
        &mut self,
        failure: crate::player::ipc::StartupFailure,
        cx: &mut Context<Self>,
    ) {
        self.notices
            .retain(|n| !matches!(n.content, NoticeContent::PlayerStartupFailed(_)));
        self.add_notice_content(
            NoticeContent::PlayerStartupFailed(failure),
            Some(NoticeAction::OpenPlayerSettings),
        );
        cx.notify();
    }

    /// 加一条提示；调用方随后通知窗口重画。
    fn add_extension_cookie_notice(&mut self, state: solen_app::ExtensionCookieState) {
        let text = match state {
            solen_app::ExtensionCookieState::Requested { site, .. } => tr_format!(
                "已请求读取 {site} 的普通窗口登录信息，请点击浏览器工具栏上的 Solen 扩展图标确认",
                "已請求讀取 {site} 的一般視窗登入資訊，請點擊瀏覽器工具列上的 Solen 擴充功能圖示確認",
                "Requested normal-window sign-in for {site}. Click the Solen extension icon in your browser to authorize."
            ),
            solen_app::ExtensionCookieState::AwaitingApproval { site, .. } => tr_format!(
                "请在浏览器工具栏点击 Solen 扩展图标，授权读取 {site} 的普通窗口登录信息",
                "請在瀏覽器工具列點擊 Solen 擴充功能圖示，授權讀取 {site} 的一般視窗登入資訊",
                "Click the Solen extension icon in your browser toolbar to approve sign-in access for {site}."
            ),
            solen_app::ExtensionCookieState::Applied { site, .. } => tr_format!(
                "已从浏览器扩展获取 {site} 的登录信息（仅驻留内存），正在继续",
                "已從瀏覽器擴充功能取得 {site} 的登入資訊（僅駐留記憶體），正在繼續",
                "Loaded sign-in cookies for {site} into memory. Resuming."
            ),
            solen_app::ExtensionCookieState::Empty { site } => tr_format!(
                "浏览器普通窗口中未找到 {site} 的登录信息，请先在普通窗口登录该网站",
                "瀏覽器一般視窗中找不到 {site} 的登入資訊，請先在一般視窗登入該網站",
                "No sign-in cookies found for {site} in normal browser windows. Sign in there first."
            ),
            solen_app::ExtensionCookieState::Denied { site, reason } => tr_format!(
                "未能获取 {site} 的扩展登录信息：{reason}",
                "未能取得 {site} 的擴充功能登入資訊：{reason}",
                "Could not load extension sign-in for {site}. {reason}"
            ),
        };
        self.add_notice(text);
    }

    fn add_notice(&mut self, text: String) {
        self.add_notice_content(NoticeContent::Plain(text), None);
    }

    fn add_notice_content(&mut self, content: NoticeContent, action: Option<NoticeAction>) -> u64 {
        const MAX_NOTICES: usize = 100;
        let id = self.next_notice;
        self.notices.push(Notice {
            id,
            content,
            action,
        });
        if self.notices.len() > MAX_NOTICES {
            let excess = self.notices.len() - MAX_NOTICES;
            self.notices.drain(..excess);
        }
        self.next_notice += 1;
        id
    }

    /// 全库首单无歧义自动开始时发出一条非阻塞保存目录提示（仅触发一次）。
    fn maybe_show_first_auto_start_hint(&mut self) {
        if !self.first_auto_start_hint_armed {
            return;
        }
        self.first_auto_start_hint_armed = false;
        let folder = self.folder.clone();
        self.add_notice_content(
            NoticeContent::FirstAutoStartFolder(folder),
            Some(NoticeAction::OpenDownloadSettings),
        );
    }

    pub fn dismiss_notice(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(NoticeContent::SoftwareRendering { renderer }) =
            self.notices.iter().find(|n| n.id == id).map(|n| &n.content)
        {
            let marker = self.data_dir.join(DISMISSED_SOFTWARE_RENDERER_FILE);
            let _ = std::fs::write(&marker, renderer.trim());
        }
        self.notices.retain(|n| n.id != id);
        cx.notify();
    }
}

/// 云离线任务走到哪一步、哪个文件。
fn cloud_step(
    progress: &solen_app::CloudProgress,
) -> (
    std::mem::Discriminant<solen_app::CloudProgress>,
    Option<usize>,
) {
    use solen_app::CloudProgress::{Fetching, Listing, Remote, Skipped, Verifying};
    let index = match progress {
        Remote { .. } | Listing => None,
        Fetching { index, .. } | Skipped { index, .. } | Verifying { index, .. } => Some(*index),
    };
    (std::mem::discriminant(progress), index)
}

/// 统计已装插件中有可用新版本的数量。
fn count_plugin_updates(service: &Service) -> usize {
    service
        .plugins()
        .into_iter()
        .filter(|info| info.update.is_some())
        .count()
}

/// 任务停下时的信号。
fn ended_signal(
    status: &Status,
    spec: &solen_app::TaskSpec,
    result: Option<&Finished>,
) -> (Level, Message) {
    match status {
        Status::Done => (
            Level::Info,
            match (result, spec.hls()) {
                (None, _) => Message::Done,
                (Some(r), Some(hls)) => Message::Written(hls.output.clone(), r.clone()),
                (Some(r), None) => Message::Downloaded(r.bytes),
            },
        ),
        Status::Paused => (Level::Info, Message::Paused),
        Status::Failed(failure) => (Level::Error, Message::Failed(failure.clone())),
        Status::Waiting(_) => (Level::Info, Message::Waiting),
        Status::Preparing | Status::Queued | Status::Running | Status::DiscardUnfinished => {
            unreachable!(
                "任务服务只在任务停下后发结束事件，停下的状态不会是准备中、排队中、运行中或放弃没做完"
            )
        }
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;

    #[test]
    fn software_rendering_notice_switches_language_dynamically() {
        let notice = Notice {
            id: 1,
            content: NoticeContent::SoftwareRendering {
                renderer: "llvmpipe (LLVM 20.1.2, 256 bits)".to_owned(),
            },
            action: None,
        };
        for (lang, expected_fragment) in [
            (solen_app::Language::Hans, "静态背景"),
            (solen_app::Language::Hant, "靜態背景"),
            (solen_app::Language::English, "static background"),
        ] {
            let text = notice.display_text_for(lang, None);
            assert!(
                !text.contains("llvmpipe"),
                "非阻断提示条不应暴露底层渲染器原始字符串：{text}"
            );
            assert!(
                text.contains(expected_fragment),
                "{lang:?} 下软件渲染提示文案不符：{text}"
            );
        }
    }

    #[test]
    fn first_auto_start_folder_notice_explains_home_fallback() {
        let home = PathBuf::from("/home/ubuntu");
        let downloads = home.join("Downloads");
        let normal = Notice {
            id: 2,
            content: NoticeContent::FirstAutoStartFolder(downloads),
            action: Some(NoticeAction::OpenDownloadSettings),
        };
        assert!(
            normal
                .display_text_for(solen_app::Language::Hans, Some(&home))
                .contains("默认保存至")
        );
        assert!(
            !normal
                .display_text_for(solen_app::Language::English, Some(&home))
                .contains("No Downloads folder")
        );

        let fallback = Notice {
            id: 3,
            content: NoticeContent::FirstAutoStartFolder(home.clone()),
            action: Some(NoticeAction::OpenDownloadSettings),
        };
        for (lang, expected) in [
            (solen_app::Language::Hans, "未检测到系统的「下载」目录"),
            (solen_app::Language::Hant, "未偵測到系統的「下載」目錄"),
            (solen_app::Language::English, "No Downloads folder detected"),
        ] {
            let text = fallback.display_text_for(lang, Some(&home));
            assert!(
                text.contains(expected) && text.contains("/home/ubuntu"),
                "{lang:?} 下主目录回退提示不符：{text}"
            );
        }
    }
}
