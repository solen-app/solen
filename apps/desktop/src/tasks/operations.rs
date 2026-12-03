//! 对任务的操作：粘贴、新建、暂停与停止、读任务目录、继续、改请求头、放弃、从列表移除，与任务停下后的查看。要等的
//! 操作在这里收尾，窗口关掉也照常进行；各行的增删改见服务的事件（[`Tasks::apply`]）。

use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::Context;
use hs_dlx_app::{Error, Kind, Status, TaskId};
use hs_m3u8_core::Saved;
use tokio::sync::oneshot;

use super::Tasks;
use super::row::{Disk, Present, Row};
use crate::format;
use crate::rate::Rate;
use crate::signals::Level;

/// 一次粘贴的结果。
pub struct Pasted {
    /// 建出的任务，按粘贴的先后
    pub created: Vec<TaskId>,
    /// 没建成的各行，按粘贴的先后
    pub refused: Vec<Refusal>,
}

/// 粘贴里没建成任务的一行。
pub struct Refusal {
    /// 那一行（整段不收时为整段）
    pub text: String,
    pub reason: String,
    /// 同一个种子已在这个任务里
    pub existing: Option<TaskId>,
}

/// 粘贴的一行没建成任务的原因，写给用户：参数不合要求的去掉「参数不合要求」的前缀（那是给调用方的）。
fn refusal(error: Error) -> String {
    match error {
        Error::InvalidInput(reason) => reason,
        Error::TorrentTaken(_) => "这个种子已在任务里".to_owned(),
        error => error.to_string(),
    }
}

/// 此刻的 Unix 秒：任务的新建时间；系统时钟早于 1970 年时为原因。
fn now_seconds() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or_else(|| "系统时钟早于 1970 年，无法新建任务".to_owned())
}

/// 继续一个停着的任务的叫法：选了只写出的改回续录叫继续录制，失败的叫重试，暂停的叫继续。
pub fn resume_label(failed: bool, write_only: bool) -> &'static str {
    match (write_only, failed) {
        (true, _) => "继续录制",
        (false, true) => "重试",
        (false, false) => "继续",
    }
}

impl Tasks {
    /// 粘贴：把 `text` 拆成一条或多条（见 [`hs_dlx_app::intake::split`]），每条建一个任务、存到默认保存目录并开始
    /// 准备；建出的任务经服务的事件加进列表。退出中不新建，系统时钟早于 1970 年时记不了创建时间，这两种立即为原因。
    /// 结果送进返回的接收端，由发起的窗口显示。
    pub fn paste(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Pasted>, String> {
        if self.quitting() {
            return Err("正在退出，无法新建任务".to_owned());
        }
        let at = now_seconds()?;
        let (reply, pasted) = oneshot::channel();
        let handle = self.service.paste(text, &self.folder, at);
        let whole = text.trim().to_owned();
        // 不随窗口：窗口关掉时照常建完，结果没人看
        cx.background_executor()
            .spawn(async move {
                let result = match handle.await {
                    Ok(lines) => {
                        let mut created = Vec::new();
                        let mut refused = Vec::new();
                        for line in lines {
                            match line {
                                Ok(task) => created.push(task.id),
                                Err(rejected) => refused.push(Refusal {
                                    existing: match *rejected.reason {
                                        Error::TorrentTaken(existing) => Some(existing),
                                        _ => None,
                                    },
                                    reason: refusal(*rejected.reason),
                                    text: rejected.text,
                                }),
                            }
                        }
                        Pasted { created, refused }
                    }
                    Err(join) => Pasted {
                        created: Vec::new(),
                        refused: vec![Refusal {
                            text: whole,
                            reason: format!("新建时出错：{join}"),
                            existing: None,
                        }],
                    },
                };
                let _unread = reply.send(result);
            })
            .detach();
        Ok(pasted)
    }

    pub fn pause(&self, id: TaskId) {
        self.service.pause(id);
    }

    /// 暂停所有在准备、运行的任务；直播录制留着已录的，继续时接着录。
    pub fn pause_all(&self) {
        for row in &self.rows {
            if matches!(row.task.status, Status::Running | Status::Preparing) {
                self.service.pause(row.task.id);
            }
        }
    }

    /// 停止直播录制并写出已录的。
    pub fn stop(&self, id: TaskId) {
        self.service.stop(id);
    }

    /// 任务不在运行时：暂停与失败的读一次任务目录（BT 为存着的续传数据），完成的查一次输出在不在；放弃中的什么也不做
    /// （目录正在删）。
    pub(super) fn after_stop(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let Some(row) = self.row(id) else {
            return;
        };
        if row.discarding {
            return;
        }
        match &row.task.status {
            // 还没定下的任务磁盘上没有东西可读
            Status::Paused | Status::Failed(_) if row.task.spec.pending().is_some() => {}
            Status::Paused | Status::Failed(_) => self.inspect(id, false, cx),
            Status::Done => {
                let spec = &row.task.spec;
                // HLS 为 MP4 与本地 HLS 目录，文件任务为文件，BT 与云离线为内容的根
                let outputs: Vec<PathBuf> = spec.outputs().into_iter().map(PathBuf::from).collect();
                let video = match &spec.kind {
                    Kind::Hls(hls) => hls.output.options().target.mp4().is_some(),
                    Kind::Web(_) => true,
                    Kind::Pending(_) | Kind::File(_) | Kind::Torrent(_) | Kind::Cloud(_) => false,
                };
                let cloud = spec.cloud().is_some();
                let checking = cx.background_executor().spawn(async move {
                    Present {
                        // 主要输出在先
                        playable: video && outputs.first().is_some_and(|path| path.is_file()),
                        shown: outputs.into_iter().find(|path| path.exists()),
                    }
                });
                if cloud {
                    self.read_cloud_files(id);
                }
                cx.spawn(async move |this, cx| {
                    let present = checking.await;
                    // 查的期间应用退出时不再需要结果
                    let _gone = this.update(cx, |this, cx| {
                        if let Some(row) = this.row_mut(id) {
                            row.present = Some(present);
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            // 放弃没做完的任务目录可能已删了一部分，读出来的不说明什么
            Status::Preparing
            | Status::Waiting(_)
            | Status::Running
            | Status::DiscardUnfinished => {}
        }
    }

    /// 读云离线任务的文件各自取回到哪了；读不出时为原因。
    pub(super) fn read_cloud_files(&mut self, id: TaskId) {
        let disk = match self.service.cloud_files(id) {
            Ok(files) => Disk::Cloud(files),
            Err(error) => Disk::Unreadable(error.to_string()),
        };
        if let Some(row) = self.row_mut(id) {
            row.disk = disk;
        }
    }

    /// 读任务目录里已完成的内容（BT 任务读存着的续传数据）；`then_resume` 时读完即继续，读到的片数作本次运行的起点
    /// （读不出时不估剩余时间）。读完（及继续）后，选了退出、都已停下的即退出。
    fn inspect(&mut self, id: TaskId, then_resume: bool, cx: &mut Context<Self>) {
        let Some((reading, torrent, cloud, web)) = self.row(id).map(|row| {
            (
                row.reading,
                row.task.spec.torrent().is_some(),
                row.task.spec.cloud().is_some(),
                row.task.spec.web().is_some(),
            )
        }) else {
            return;
        };
        let read = if web {
            let handle = self.service.inspect_web(id);
            cx.background_executor()
                .spawn(async move { handle.await.map(|result| result.map(Disk::Web)) })
        } else if cloud {
            // 只读存储，不碰磁盘
            let files = self.service.cloud_files(id).map(Disk::Cloud);
            cx.background_executor().spawn(async move { Ok(files) })
        } else if torrent {
            let handle = self.service.inspect_torrent(id);
            cx.background_executor()
                .spawn(async move { handle.await.map(|result| result.map(Disk::Torrent)) })
        } else {
            let handle = self.service.inspect(id);
            cx.background_executor()
                .spawn(async move { handle.await.map(|result| result.map(Disk::Read)) })
        };
        cx.spawn(async move |this, cx| {
            let result = read.await;
            // 等待期间应用退出时不再需要结果
            let _gone = this.update(cx, |this, cx| {
                let disk = match result {
                    Ok(Ok(disk)) => disk,
                    Ok(Err(error)) => Disk::Unreadable(error.to_string()),
                    Err(join) => Disk::Unreadable(format!("读取时出错：{join}")),
                };
                // 读的期间任务又运行过、停下了的，这次读到的已过时，停下时另读了
                if let Some(row) = this.row_mut(id)
                    && row.reading == reading
                {
                    row.disk = disk;
                }
                if then_resume {
                    this.resume_now(id);
                }
                this.quit_if_idle(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 继续：先读出任务目录里已有的，作本次运行的起点，再开始；读的期间这一行不能再操作。退出中不继续。发起了（开始
    /// 读目录）时为 true；读完后开始不了的原因写进提示。
    pub fn resume(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        if self.quitting() {
            self.tell("正在退出，无法继续任务".to_owned(), cx);
            return false;
        }
        let Some(row) = self.row_mut(id) else {
            return false;
        };
        if !row.idle() {
            return false;
        }
        // 还没定下的任务磁盘上没有东西，从头准备
        if row.task.spec.pending().is_some() {
            self.resume_now(id);
            cx.notify();
            return true;
        }
        row.resuming = true;
        self.inspect(id, true, cx);
        cx.notify();
        true
    }

    /// 不再续录，只把直播录制已录的写成输出；退出中不开始。开始写出了时为 true，没开始的原因写进提示。
    pub fn write_recorded(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(format!("正在退出，「{title}」未写出"), cx);
            return false;
        }
        if !self.row(id).is_some_and(Row::idle) {
            return false;
        }
        let started = match self.service.write_recorded(id) {
            Ok(_) => {
                let row = self.row_mut(id).expect("上面刚找到这一行");
                // 核心报出进度之前，已录时长先按停下时知道的显示
                row.recorded_before_writing = row.recorded();
                row.progress = None;
                row.forget_disk();
                // 写出不联网，没有下载速度与剩余时间可估
                row.rate = Rate::new(Instant::now(), None);
                row.signal(Level::Info, "停止续录，写出已录的内容".to_owned());
                true
            }
            Err(error) => {
                self.add_notice(format!("「{title}」写出已录的内容失败：{error}"));
                false
            }
        };
        cx.notify();
        started
    }

    /// 网页视频合并时内容放不进 MP4，改用 MKV 再跑；退出中不改。改了并发起了再跑时为 true，没成的原因写进提示。
    pub fn switch_to_matroska(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(format!("正在退出，「{title}」未改用 MKV"), cx);
            return false;
        }
        if !self.row(id).is_some_and(Row::idle) {
            return false;
        }
        match self.service.switch_web_to_matroska(id) {
            Ok(_) => {}
            Err(error) => {
                self.tell(format!("「{title}」无法改用 MKV：{error}"), cx);
                return false;
            }
        }
        self.resume(id, cx)
    }

    /// 内容放不进 MP4 时改存本地 HLS 再跑：直播只写出已录的，点播接着下；退出中不改。改了并发起了再跑时为 true，没成的
    /// 原因写进提示。
    pub fn switch_to_hls(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(format!("正在退出，「{title}」未改存本地 HLS"), cx);
            return false;
        }
        let Some(live) = self.row(id).filter(|row| row.idle()).map(Row::recording) else {
            return false;
        };
        match self.service.switch_to_hls(id) {
            Ok(_) => {}
            Err(error) => {
                self.tell(format!("「{title}」无法改存本地 HLS：{error}"), cx);
                return false;
            }
        }
        if live {
            self.write_recorded(id, cx)
        } else {
            self.resume(id, cx)
        }
    }

    fn resume_now(&mut self, id: TaskId) {
        let title = self.title(id);
        let quitting = self.quitting();
        let Some(row) = self.row_mut(id) else {
            return;
        };
        row.resuming = false;
        if row.discarding {
            return;
        }
        if quitting {
            self.add_notice(format!("正在退出，「{title}」未继续"));
            return;
        }
        // 续传的起点：HLS 为已完成的片数；别的剩余时间按字节算，不用片数
        let (baseline, already) = match &row.disk {
            Disk::Read(Some(Saved::Hls(saved))) => (
                Some(saved.segments),
                (saved.segments > 0).then(|| format!("{} 片", saved.segments)),
            ),
            Disk::Read(Some(Saved::File(saved))) => (
                Some(0),
                (saved.bytes > 0).then(|| format::bytes(saved.bytes)),
            ),
            Disk::Read(None) => (Some(0), None),
            // BT 的说法另写，见下面
            Disk::Torrent(_) => (Some(0), None),
            Disk::Cloud(files) => {
                let done: u64 = files.iter().filter(|f| f.done).map(|f| f.size).sum();
                (Some(0), (done > 0).then(|| format::bytes(done)))
            }
            Disk::Web(bytes) => (Some(0), (*bytes > 0).then(|| format::bytes(*bytes))),
            Disk::Unread | Disk::Unreadable(_) => (None, None),
        };
        let label = if row.task.spec.pending().is_some() {
            "重新准备"
        } else {
            resume_label(
                matches!(row.task.status, Status::Failed(_)),
                row.task.write_only,
            )
        };
        match self.service.resume(id) {
            Ok(_) => {
                let row = self.row_mut(id).expect("上面刚找到这一行");
                row.progress = None;
                row.file_progress = None;
                row.torrent_progress = None;
                row.cloud_progress = None;
                row.web_progress = None;
                row.rate = Rate::new(Instant::now(), baseline);
                let text = match (&row.disk, already) {
                    (Disk::Torrent(saved), _) if !saved.trusted => {
                        format!("{label}：重新校验已下载的文件")
                    }
                    (Disk::Torrent(saved), _) if saved.info.done > 0 => {
                        format!("{label}：已有 {}", format::bytes(saved.info.done))
                    }
                    (Disk::Cloud(_), Some(already)) => format!("{label}：已取回 {already}"),
                    (_, Some(already)) => format!("{label}：已有 {already}"),
                    (_, None) => label.to_owned(),
                };
                row.signal(Level::Info, text);
            }
            Err(error) => self.add_notice(format!("继续「{title}」失败：{error}")),
        }
    }

    /// 放弃任务（删掉已下载的内容）；做完时移除这一行，没删干净的提示出来。
    pub fn discard(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let title = self.title(id);
        if let Some(row) = self.row_mut(id) {
            row.discarding = true;
        }
        let handle = self.service.discard(id);
        cx.spawn(async move |this, cx| {
            let result = handle.await;
            // 等待期间应用退出时不再需要结果；放弃本身在服务里照常做完
            // 删了记录的行随服务的事件移除；没删干净、超时的，服务已把放弃没做完的状态随事件报来
            let _gone = this.update(cx, |this, cx| {
                let problems = match result {
                    Ok(Ok(leftovers)) => leftovers
                        .iter()
                        .map(|leftover| format!("放弃「{title}」时未能删除：{leftover}"))
                        .collect(),
                    Ok(Err(error)) => vec![format!("放弃「{title}」失败：{error}")],
                    Err(join) => vec![format!("放弃「{title}」时出错：{join}")],
                };
                if let Some(row) = this.row_mut(id) {
                    row.discarding = false;
                }
                if !problems.is_empty() && this.quitting() {
                    this.cancel_quit("放弃未完成，已取消退出".to_owned());
                }
                for text in problems {
                    this.add_notice(text);
                }
                this.after_stop(id, cx);
                this.quit_if_idle(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 让下完的 BT 任务做种；开始不了时提示原因。
    pub fn seed(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.seed(id) {
            let title = self.title(id);
            self.add_notice(format!("「{title}」无法开始做种：{error}"));
        }
        cx.notify();
    }

    /// 把还没定下的磁力任务交给 PikPak 云离线（整包离线，存到建任务时给的保存目录）；没成时提示原因（任务照旧准备）。
    pub fn offload(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.offload(id, hs_dlx_app::CloudProvider::PikPak) {
            let title = self.title(id);
            self.add_notice(format!("「{title}」无法交给 PikPak 云离线：{error}"));
        }
        cx.notify();
    }

    /// 交上用户对停下等用户的任务 `id` 的选择（见 [`hs_dlx_app::Handle::choose`]）：任务回到准备中接着走。没成时提示
    /// 原因（任务照旧等用户），返回 false。
    pub fn choose(
        &mut self,
        id: TaskId,
        answer: hs_dlx_app::Answer,
        cx: &mut Context<Self>,
    ) -> bool {
        let chosen = match self.service.choose(id, answer) {
            Ok(_) => true,
            Err(error) => {
                let title = self.title(id);
                self.add_notice(format!("「{title}」无法开始：{error}"));
                false
            }
        };
        cx.notify();
        chosen
    }

    /// 停止做种；记不进存储时提示原因（做种照旧）。
    pub fn stop_seeding(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.stop_seeding(id) {
            let title = self.title(id);
            self.add_notice(format!("「{title}」无法停止做种：{error}"));
        }
        cx.notify();
    }

    /// 从列表移除已完成的任务（输出归用户；在做种的先停止做种）与没有自己的任务目录的任务：只删记录；做完时移除这一行，
    /// 移除不了的提示原因（正在退出时不再退出，让用户看到）。正在继续、放弃或移除的不做。
    pub fn forget(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let title = self.title(id);
        let Some(row) = self.row_mut(id) else {
            return;
        };
        if !row.idle() {
            return;
        }
        row.forgetting = true;
        let handle = self.service.forget(id);
        cx.spawn(async move |this, cx| {
            let result = handle.await;
            // 等待期间应用退出时不再需要结果；移除本身在服务里照常做完，行随服务的事件移除
            let _gone = this.update(cx, |this, cx| {
                let problem = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(format!("移除「{title}」失败：{error}")),
                    Err(join) => Some(format!("移除「{title}」时出错：{join}")),
                };
                if let Some(row) = this.row_mut(id) {
                    row.forgetting = false;
                }
                if let Some(text) = problem {
                    if this.quitting() {
                        this.cancel_quit("移除失败，已取消退出".to_owned());
                    }
                    this.add_notice(text);
                }
                this.quit_if_idle(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 存下停着的任务 `id` 的请求头，`resume` 时接着续传续录。存不进时提示原因，返回 false。
    pub fn set_headers(
        &mut self,
        id: TaskId,
        headers: Vec<(String, String)>,
        resume: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let saved = match self.service.set_headers(id, headers) {
            Ok(()) => {
                if resume {
                    // 开始不了时原因已提示
                    let _started = self.resume(id, cx);
                }
                true
            }
            Err(error) => {
                let title = self.title(id);
                self.add_notice(format!("修改「{title}」的请求头失败：{error}"));
                false
            }
        };
        cx.notify();
        saved
    }
}
