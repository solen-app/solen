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
use hs_dlx_app::ytdlp::Browser;
use hs_dlx_app::{Event, Events, Finished, SeedEnd, Service, Settings, Status, TaskId};
use hs_dlx_instance::{Handoff, Handoffs, Received};
use hs_m3u8_core::{Leftover, Stage};

pub use self::breaks::hour_share;
pub use self::operations::{Pasted, Refusal, resume_label};
pub use self::pikpak::PikPak;
pub use self::quit::{Asked, Departure, Quit};
pub use self::row::{
    Amount, Disk, FileAmount, Output, Row, Walked, finished_text, folder, main_output,
};
#[cfg(test)]
pub use self::row::{Present, sample};
use crate::signals::Level;
use crate::wait::within;

/// 多久读一次保存目录所在盘的可用空间。
const FREE_SPACE_INTERVAL: Duration = Duration::from_secs(10);

/// 读一次可用空间最多等多久：网络盘掉线时读会卡住。
const FREE_SPACE_TIMEOUT: Duration = Duration::from_secs(3);

/// 保存目录 `folder` 所在盘对本用户可用的字节数；目录不在（被删、所在的盘没接上）或读不出时为原因（顶栏照原样显示）。
fn free_space(folder: &std::path::Path) -> Result<u64, String> {
    match folder.try_exists() {
        Ok(true) => {
            fs4::available_space(folder).map_err(|error| format!("无法读取可用空间：{error}"))
        }
        Ok(false) => Err("保存目录不存在".to_owned()),
        Err(error) => Err(format!("无法读取可用空间：{error}")),
    }
}

/// 要窗口处理的事。
pub enum TasksEvent {
    /// 后打开的实例转交来的（已接手）：窗口到前台，有链接就探测
    HandedOver(Handoff),
    /// 设置改了（不论由谁改的）：改后的
    Configured(Box<Settings>),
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
}

/// 一条要用户看到、关掉才消失的提示（操作没成、没删干净的东西）。
pub struct Notice {
    pub id: u64,
    pub text: String,
}

pub struct Tasks {
    service: Rc<Service>,
    /// 按新建先后
    rows: Vec<Row>,
    /// 下一个进入新状态的行的 [`Row::since`]
    next_since: u64,
    /// 内置网页同时最多开几个（设置里的）
    web_pages: u8,
    /// 新建任务默认保存到的目录
    folder: PathBuf,
    notices: Vec<Notice>,
    next_notice: u64,
    quit: Quit,
    /// 撤回过几次退出（见 [`Tasks::stays`]）
    stays: u64,
    /// 保存目录所在盘的可用空间（字节）：还没读到时为 None，读不出、目录不在或读超时时为原因
    free_space: Option<Result<u64, String>>,
    pikpak: PikPak,
    /// 设置里选的、本进程没有权限读它的数据的浏览器（见 [`Browser::access`]）；没选或读得了时为 None。打开应用与改了
    /// 选的浏览器时查（见 [`Tasks::check_cookie_access`]）：macOS 上给了权限的进程要重开才拿得到，开着时不会变
    cookies_denied: Option<Browser>,
    /// 在后台查 `cookies_denied`：释放即取消（再查时换掉）
    _cookie_check: Task<()>,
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
    /// `web_pages` 为设置里内置网页同时最多开几个；`handoffs` 为后打开的实例转交来的（见 hs-dlx-instance），收不了
    /// 转交时为原因（提示一次，之后打开的实例各自报错）。
    pub fn new(
        service: Service,
        mut events: Events,
        folder: PathBuf,
        web_pages: u8,
        handoffs: Result<Handoffs, String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let service = Rc::new(service);
        let now = Instant::now();
        let mut problems = Vec::new();
        let rows: Vec<Row> = match service.tasks() {
            Ok(tasks) => (0..)
                .zip(tasks)
                .map(|(since, task)| Row::new(task, now, since))
                .collect(),
            Err(error) => {
                problems.push(format!("无法读取任务列表：{error}"));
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
                problems.push(format!("再次打开应用时，链接无法交给当前窗口：{reason}"));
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
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    if this
                        .rows
                        .iter()
                        .any(|r| matches!(r.task.status, Status::Running | Status::Preparing))
                    {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let mut tasks = Tasks {
            service,
            next_since: rows.len() as u64,
            rows,
            web_pages,
            folder,
            notices: Vec::new(),
            next_notice: 0,
            quit: Quit::Staying,
            stays: 0,
            free_space: None,
            pikpak: PikPak::default(),
            cookies_denied: None,
            _cookie_check: Task::ready(()),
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
        tasks.check_cookie_access(cx);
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
                    self.cancel_quit("应用被再次打开，已取消退出".to_owned());
                }
                cx.emit(TasksEvent::HandedOver(handoff));
            }
            Err(reason) => self.add_notice(format!("未能收到再次打开应用时的链接：{reason}")),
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
                        && let Some(session) = row.breaks.observe(row.progress.as_ref(), &progress)
                    {
                        row.signal(
                            Level::Warn,
                            format!("与来源衔接中断，开始会话 {}", session + 1),
                        );
                    }
                    row.progress = Some(*progress);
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
                    if let hs_dlx_app::CloudProgress::Fetching { received, .. } = progress.as_ref()
                    {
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
                    if let hs_dlx_app::WebProgress::Fetching { received, .. } = progress.as_ref() {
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
            Event::Added { task } => self.added(*task),
            Event::Changed { task } => self.changed(*task),
            Event::Stage { id, stage } => {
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
                    row.signal(Level::Info, "开始做种".to_owned());
                }
            }
            Event::SeedingNotSaved { id, reason } => {
                if let Some(row) = self.row_mut(id) {
                    row.signal(Level::Warn, format!("做种进度保存失败：{reason}"));
                }
            }
            Event::SeedingEnded { id, end, unsaved } => {
                let title = self.title(id);
                if let Some(row) = self.row_mut(id) {
                    row.task.seeding = false;
                    let uploaded = row.torrent_progress.as_ref().map(|progress| {
                        format!(
                            "已上传 {} · 分享率 {}",
                            crate::format::bytes(progress.uploaded),
                            crate::format::ratio(progress.uploaded, progress.wanted)
                        )
                    });
                    let (level, text) = match end {
                        SeedEnd::Reached => (Level::Info, "已达到做种条件，停止做种".to_owned()),
                        SeedEnd::Stopped => (Level::Info, "停止做种".to_owned()),
                        SeedEnd::Incomplete => {
                            (Level::Warn, "磁盘上的文件不完整，停止做种".to_owned())
                        }
                        SeedEnd::Failed(message) => (Level::Error, format!("做种出错：{message}")),
                    };
                    let text = match uploaded {
                        Some(uploaded) => format!("{text} · {uploaded}"),
                        None => text,
                    };
                    row.signal(level, text);
                }
                if let Some(error) = unsaved {
                    self.add_notice(format!(
                        "「{title}」的做种状态保存失败（{error}），下次打开后可能继续做种"
                    ));
                }
            }
            Event::Ended {
                id,
                status,
                result,
                total,
                leftovers,
                unsaved,
            } => {
                let title = self.title(id);
                let mut problems: Vec<String> = leftovers
                    .iter()
                    .map(|leftover| format!("「{title}」完成后未能删除：{leftover}"))
                    .collect();
                if let Some(error) = unsaved {
                    problems.push(format!(
                        "「{title}」已停止，但状态保存失败（{error}），稍后会自动重试"
                    ));
                }
                self.ended(id, status, result, total, problems, cx);
            }
            Event::TotalUnsaved { id, error } => {
                let title = self.title(id);
                self.add_notice(format!("「{title}」的总片数保存失败：{error}；不影响下载"));
            }
            Event::Orphaned { paths, reason } => {
                let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                self.add_notice(format!(
                    "任务保存失败，已取消新建，但留下了 {}：{reason}",
                    paths.join("、")
                ));
                if self.quitting() {
                    self.cancel_quit("有需要处理的内容，已取消退出".to_owned());
                }
            }
            Event::SettingsChanged => self.configured(cx),
        }
        cx.notify();
    }

    /// 设置改了：换上保存目录与内置网页数，其余交给用到它们的。
    fn configured(&mut self, cx: &mut Context<Self>) {
        match self.service.settings() {
            Ok(settings) => {
                self.web_pages = settings.web_pages;
                if let Some(folder) = &settings.folder
                    && *folder != self.folder
                {
                    self.folder = folder.clone();
                    self.watch_free_space(cx);
                }
                cx.emit(TasksEvent::Configured(Box::new(settings)));
            }
            Err(error) => self.add_notice(format!("无法读取更改后的设置：{error}")),
        }
    }

    /// 建了任务（不论由谁建的）：加进列表；在退出时随即暂停（退出不开始新的运行）。
    fn added(&mut self, task: hs_dlx_app::Task) {
        if self.row(task.id).is_some() {
            return;
        }
        let id = task.id;
        let started = matches!(task.status, Status::Running | Status::Preparing);
        let row = Row::new(task, Instant::now(), self.next_since);
        self.next_since += 1;
        self.rows.push(row);
        if started && self.quitting() {
            self.service.pause(id);
        }
    }

    /// 任务在存储里的内容变了：换上新的。状态变了（等用户的换了要做的事也算）时记下进入的先后，在退出时又走起来的随即
    /// 暂停；不再准备、也不在等用户时准备的步骤作废；开始运行时进度与速度重新算起（见 [`Row::start_run`]）；定下了的任务换了
    /// 输出的文件名时写信号。
    fn changed(&mut self, task: hs_dlx_app::Task) {
        let since = self.next_since;
        let Some(row) = self.row_mut(task.id) else {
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
        let name = row.file_name.clone();
        if task.status == Status::Running && !running {
            row.start_run(task.write_only, Instant::now());
        }
        row.set_task(task);
        if !matches!(row.task.status, Status::Preparing | Status::Waiting(_)) {
            row.preparation = None;
        }
        if preparing && row.task.status == Status::Running {
            row.signal(Level::Info, format!("开始下载 · 保存为 {}", row.file_name));
        } else if settled && row.file_name != name {
            let text = format!("保存为 {}", row.file_name);
            row.signal(Level::Info, text);
        }
        if state(&row.task.status) == was {
            return;
        }
        row.since = since;
        let id = row.task.id;
        let started = matches!(row.task.status, Status::Running | Status::Preparing);
        self.next_since += 1;
        if started && self.quitting() {
            self.service.pause(id);
        }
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
                leftovers
                    .iter()
                    .map(|leftover| format!("放弃「{title}」时未能删除：{leftover}"))
                    .collect()
            }
            Err(reason) => {
                if let Some(row) = self.row_mut(id) {
                    row.discarding = false;
                }
                vec![format!("放弃「{title}」失败：{reason}")]
            }
        };
        if !problems.is_empty() && self.quitting() {
            self.cancel_quit("放弃未完成，已取消退出".to_owned());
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
            self.cancel_quit(format!("「{title}」需要处理，已取消退出"));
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
                        .spawn(async move { free_space(&target) })
                );
                let early = within(
                    read.as_mut(),
                    cx.background_executor().timer(FREE_SPACE_TIMEOUT),
                )
                .await;
                let value = match early {
                    Some(value) => value,
                    None => {
                        let late = Err(format!(
                            "读取可用空间超过 {} 秒",
                            FREE_SPACE_TIMEOUT.as_secs()
                        ));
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
                    this.free_space = Some(value);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(FREE_SPACE_INTERVAL).await;
            }
        });
    }

    /// 任务此刻合起来的样子；速度按 `now` 时的时间窗算。
    pub fn activity(&self, now: Instant) -> Activity {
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
        Activity {
            running: running.len() + preparing,
            speed: running
                .iter()
                .map(|row| row.rate.bytes_per_second(now))
                .sum(),
            progress: (!shares.is_empty())
                .then(|| shares.iter().sum::<f32>() / shares.len() as f32),
            recording: running.iter().any(|row| row.recording()),
        }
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

    pub fn row(&self, id: TaskId) -> Option<&Row> {
        self.rows.iter().find(|row| row.task.id == id)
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

    /// 内置网页同时最多开几个（设置里的）。
    pub fn web_pages(&self) -> u8 {
        self.web_pages
    }

    /// 换内置网页同时最多开几个（[`hs_dlx_app::Settings::WEB_PAGES`]）：存进了才换。存不进时为原因。
    pub fn set_web_pages(&mut self, pages: u8, cx: &mut Context<Self>) -> Result<(), String> {
        self.service
            .set_web_pages(pages)
            .map_err(|error| error.to_string())?;
        self.web_pages = pages;
        cx.notify();
        Ok(())
    }

    /// 换新建任务默认保存到的目录：存进设置，存进了才换、按新目录读可用空间。存不进时为原因。
    pub fn set_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) -> Result<(), String> {
        self.service
            .set_folder(&folder)
            .map_err(|error| error.to_string())?;
        self.folder = folder;
        self.watch_free_space(cx);
        cx.notify();
        Ok(())
    }

    pub fn free_space(&self) -> Option<&Result<u64, String>> {
        self.free_space.as_ref()
    }

    /// 见 [`Tasks::cookies_denied`] 字段。
    pub fn cookies_denied(&self) -> Option<Browser> {
        self.cookies_denied
    }

    /// 在后台重查设置里选的浏览器的数据读不读得了，变了时通知窗口重画；读不出设置时提示原因。
    pub fn check_cookie_access(&mut self, cx: &mut Context<Self>) {
        let browser = match self.service.settings() {
            Ok(settings) => settings.web_browser.map(|source| source.browser),
            Err(error) => {
                self.tell(
                    format!("无法读取设置，未能检查浏览器登录信息的权限：{error}"),
                    cx,
                );
                return;
            }
        };
        let checking = cx
            .background_executor()
            .spawn(async move { browser.filter(|browser| browser.access().is_err()) });
        self._cookie_check = cx.spawn(async move |this, cx| {
            let denied = checking.await;
            // 应用在退出时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                if denied != this.cookies_denied {
                    this.cookies_denied = denied;
                    cx.notify();
                }
            });
        });
    }

    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }

    /// 加一条提示并通知窗口重画。
    pub fn tell(&mut self, text: String, cx: &mut Context<Self>) {
        self.add_notice(text);
        cx.notify();
    }

    /// 加一条提示；调用方随后通知窗口重画。
    fn add_notice(&mut self, text: String) {
        self.notices.push(Notice {
            id: self.next_notice,
            text,
        });
        self.next_notice += 1;
    }

    pub fn dismiss_notice(&mut self, id: u64, cx: &mut Context<Self>) {
        self.notices.retain(|n| n.id != id);
        cx.notify();
    }
}

/// 云离线任务走到哪一步、哪个文件。
fn cloud_step(
    progress: &hs_dlx_app::CloudProgress,
) -> (
    std::mem::Discriminant<hs_dlx_app::CloudProgress>,
    Option<usize>,
) {
    use hs_dlx_app::CloudProgress::{Fetching, Listing, Remote, Skipped, Verifying};
    let index = match progress {
        Remote { .. } | Listing => None,
        Fetching { index, .. } | Skipped { index, .. } | Verifying { index, .. } => Some(*index),
    };
    (std::mem::discriminant(progress), index)
}

/// 任务停下时的信号。
fn ended_signal(
    status: &Status,
    spec: &hs_dlx_app::TaskSpec,
    result: Option<&Finished>,
) -> (Level, String) {
    match status {
        Status::Done => (
            Level::Info,
            match (result, spec.hls()) {
                (None, _) => "完成".to_owned(),
                (Some(r), Some(_)) => format!("写出 {}", finished_text(spec, r)),
                (Some(r), None) => format!("下载完成 · {}", crate::format::bytes(r.bytes)),
            },
        ),
        Status::Paused if spec.torrent().is_some() || spec.cloud().is_some() => {
            (Level::Info, "已暂停，已下载的内容保留".to_owned())
        }
        Status::Paused => (Level::Info, "已暂停，已下载的内容保留".to_owned()),
        Status::Failed(failure) => (Level::Error, failure.message.clone()),
        Status::Waiting(_) => (Level::Info, "等待处理".to_owned()),
        Status::Preparing | Status::Running | Status::DiscardUnfinished => {
            unreachable!(
                "任务服务只在任务停下后发结束事件，停下的状态不会是准备中、运行中或放弃没做完"
            )
        }
    }
}
