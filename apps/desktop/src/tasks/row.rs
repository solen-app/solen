//! 任务列表里的一行：存储里的任务，加上这次运行收到的进度、结果、信号与速度。界面上的样子见 [`crate::stage`]。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hs_m3u8_core::{FileCount, FileProgress, Progress, Saved, Stage};
use solen_app::{
    Ask, CloudFile, CloudProgress, Finished, Kind, Offer, OutputSpec, SavedTorrent,
    Stage as Preparation, Status, Step, Task, TaskSpec, TorrentProgress, WebProgress,
};

use crate::format;
use crate::rate::Rate;
use crate::signals::{self, Level, Signal};

/// 写出的一种输出。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Mp4,
    Matroska,
    Hls,
}

/// 任务目录里已完成的内容（BT 任务为存着的续传数据）读到了哪一步。
pub enum Disk {
    Unread,
    /// 读不出：原因
    Unreadable(String),
    /// HLS 与文件任务读到了；目录或其中的记录不在时为 None
    Read(Option<Saved>),
    /// BT 任务读到了
    Torrent(SavedTorrent),
    /// 云离线任务读到了：存储里记着的文件（列出文件之前为空）
    Cloud(Vec<CloudFile>),
    /// 网页视频任务读到了：任务目录里已下的字节（各路合计；总量要重新解析才知道）
    Web(u64),
}

/// 完成任务的输出此刻在不在：完成时与打开应用时在后台查一次，渲染时不碰文件系统。
pub struct Present {
    /// 能播放的音视频还在
    pub playable: bool,
    /// 可直接交给播放器的本地媒体文件路径（单文件输出、唯一媒体文件或本地 HLS 目录下的 `index.m3u8`），供渲染与点击零 I/O 读取
    pub playable_path: Option<PathBuf>,
    /// 非音视频常规单文件仍在，可用系统默认关联程序打开
    pub openable: bool,
    /// 该单文件属于高风险可执行程序/安装器/脚本（界面主按钮保持在文件管理器中显示，「打开」退为次按钮）
    pub open_risky: bool,
    /// 在文件管理器里显示哪个：主要输出，它不在时为本地 HLS 目录；都不在时为 None
    pub shown: Option<PathBuf>,
    /// 至少存在一个仍留在磁盘上的关联外挂字幕文件（用于即使主视频被移走时仍可清理受管外挂字幕）
    pub has_sidecars: bool,
    /// 原位置不可用的原因或本次定位的说明。
    pub issue: Option<String>,
}

/// 准备时走过的一步：舞台的步骤条按它写这条任务实际走的分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Walked {
    /// 认地址
    Identify,
    /// 插件解析网页
    Resolve,
    /// 安装插件
    Install,
    /// 磁力链接取种子信息
    Metadata,
    /// 排队等内置网页的名额
    PageQueue,
    /// 在内置网页里找流
    Page,
    /// 探测找到的流
    Probe,
    /// 停下等用户
    Ask(Ask),
}

impl Walked {
    /// 准备到的一步是哪一种；开始下载前的收尾（取名、建任务目录）不算一步。
    fn of(stage: &Preparation) -> Option<Walked> {
        Some(match stage {
            Preparation::Working(step) => match step {
                Step::Identifying => Walked::Identify,
                Step::Resolving { .. } => Walked::Resolve,
                Step::Installing { .. } => Walked::Install,
                Step::Metadata(_) => Walked::Metadata,
                Step::PageQueued { .. } => Walked::PageQueue,
                Step::Page { .. } => Walked::Page,
                Step::Probing => Walked::Probe,
                Step::Starting => return None,
            },
            // 在用户自己打开的网页里找流：还在选流这一步
            Preparation::Asking(Offer::Browsing(_)) => Walked::Ask(Ask::Stream),
            Preparation::Asking(offer) => Walked::Ask(offer.ask()),
        })
    }
}

pub struct Row {
    pub task: Task,
    /// HLS 任务这次运行最近的进度；继续时清掉
    pub progress: Option<Progress>,
    /// HTTP-FLV 直播任务这次运行最近的进度；继续时清掉
    pub flv_live_progress: Option<solen_app::FlvLiveProgress>,
    /// 文件任务这次运行最近的进度；继续时清掉
    pub file_progress: Option<FileProgress>,
    /// BT 任务这次运行最近的进度；继续时清掉
    pub torrent_progress: Option<TorrentProgress>,
    /// 云离线任务这次运行最近的进度；继续时清掉
    pub cloud_progress: Option<CloudProgress>,
    /// 网页视频任务这次运行最近的进度；继续时清掉
    pub web_progress: Option<WebProgress>,
    /// 完成后校验的实时进度（已读字节、总字节）；校验完成后随 `task.checksums` 清掉
    pub checksum_progress: Option<(u64, u64)>,
    /// 任务不在运行时任务目录里已完成的内容；停下时作废重读，运行中留着继续前读到的（云离线的随取回重读）
    pub disk: Disk,
    /// 读任务目录的代次：每次作废 `disk` 时加一，只收发起时代次相同的结果
    pub reading: u64,
    /// 完成任务的输出在不在；还没查时为 None
    pub present: Option<Present>,
    pub rate: Rate,
    /// 按时间先后，最多 [`signals::KEEP`] 条
    pub signals: Vec<Signal>,
    /// 输出的文件名（同时要 MP4 与本地 HLS 时为 MP4 的）
    pub file_name: String,
    /// 点了继续、还在读任务目录：操作都不可用
    pub resuming: bool,
    /// 正在后台核对替换的新下载来源：操作都不可用
    pub replacing_source: bool,
    /// 正在后台准备重新下载（放弃旧任务或建新单）：操作都不可用
    pub redownloading: bool,
    /// 换源身份核对未通过时的差异快照；换源通过、放弃未确认或重新开始运行时清掉
    pub unconfirmed_source: Option<solen_app::UnconfirmedSource>,
    /// 正在放弃（不论由谁放弃）：操作都不可用
    pub discarding: bool,
    /// 正在从列表移除（做种的先停下）：操作都不可用
    pub forgetting: bool,
    /// 录制中的标记，续录时以已保存的记录为起点。
    pub breaks: solen_app::RecordingRun,
    /// 完成页展开的录制记录页码，从零开始。None 表示收起。
    pub recording_page: Option<usize>,
    /// 开始只写出已录的那一刻的已录时长：那次运行在核心报出进度之前按它显示
    pub recorded_before_writing: Duration,
    /// 还没定下的任务准备到哪一步、停下等用户时的可选项（服务的 `Stage` 事件）；不在准备中与等用户、或等用户而可选项
    /// 已不在（重开应用后、网页被关掉）时为 None。定下的任务到网页里登录的期间也有（见 [`Row::logging_in`]）
    pub preparation: Option<Preparation>,
    /// 这次打开应用以来准备时走过的各步，按第一次走到的先后，不重复（暂停后从头准备、选了画质回到准备中时不再记一遍）；
    /// 用户在网页里弄好后接着走的一步排到最后
    pub trail: Vec<Walked>,
    /// 进入现在这个状态（等用户的含要做什么）的先后（[`crate::tasks::Tasks`] 里递增的序号，大的晚）：等用户处理的一组按
    /// 它排
    pub since: u64,
    /// 任务是否曾停在等待用户确认/选择阶段（用于区分无歧义自动开始与手动确认后开始）
    pub ever_waited: bool,
}

impl Row {
    /// `since` 见 [`Row::since`]。
    pub fn new(task: Task, now: Instant, since: u64) -> Row {
        // 存储里的时间是本应用写的 Unix 秒；换不成本地时刻（超出能表示的范围）时不写时刻
        let created_at =
            crate::clock::local(task.created_at, "%m-%d %H:%M").unwrap_or_else(|| "—".to_owned());
        let finished_at = task
            .finished_at
            .and_then(|ts| crate::clock::local(ts, "%m-%d %H:%M"));
        let file_name = file_name(&task.spec);
        let mut signals = Vec::new();
        signals::push(
            &mut signals,
            Some(created_at.clone()),
            Level::Info,
            signals::Message::Added(file_name.clone()),
        );
        if task.renamed_from.is_some() {
            signals::push(
                &mut signals,
                finished_at.clone().or_else(|| Some(created_at.clone())),
                Level::Info,
                signals::Message::DuplicateRenamed(file_name.clone()),
            );
        }
        match &task.status {
            Status::Failed(failure) => {
                signals::push(
                    &mut signals,
                    finished_at,
                    Level::Error,
                    signals::Message::Failed(failure.clone()),
                );
            }
            Status::Done => {
                let done_msg = match (task.result.as_ref(), task.spec.hls()) {
                    (Some(r), Some(hls)) => {
                        signals::Message::Written(hls.output.clone(), r.clone())
                    }
                    (Some(r), None) => signals::Message::Downloaded(r.bytes),
                    (None, _) => signals::Message::Done,
                };
                signals::push(&mut signals, finished_at.clone(), Level::Info, done_msg);
                if !task.checksums.is_empty() {
                    let checksum_sig = if let Some(expected) = task.expected_checksum.as_deref() {
                        match solen_app::compare_checksum(&task.checksums, expected) {
                            solen_app::ChecksumMatch::Matched(algo) => {
                                Some((Level::Info, signals::Message::ChecksumMatched(algo)))
                            }
                            solen_app::ChecksumMatch::Mismatched(algo) => {
                                Some((Level::Warn, signals::Message::ChecksumMismatch(algo)))
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                    .or_else(|| {
                        task.checksums
                            .sha256
                            .as_deref()
                            .map(|sha| {
                                (
                                    Level::Info,
                                    signals::Message::ChecksumReady {
                                        algo: solen_app::ChecksumAlgorithm::Sha256,
                                        short: format::checksum_short(sha),
                                    },
                                )
                            })
                            .or_else(|| {
                                task.checksums.md5.as_deref().map(|md5| {
                                    (
                                        Level::Info,
                                        signals::Message::ChecksumReady {
                                            algo: solen_app::ChecksumAlgorithm::Md5,
                                            short: format::checksum_short(md5),
                                        },
                                    )
                                })
                            })
                    });
                    if let Some((lvl, msg)) = checksum_sig {
                        signals::push(&mut signals, finished_at, lvl, msg);
                    }
                }
            }
            _ => {}
        }
        let ever_waited = matches!(task.status, Status::Waiting(_));
        Row {
            task,
            progress: None,
            flv_live_progress: None,
            file_progress: None,
            torrent_progress: None,
            cloud_progress: None,
            web_progress: None,
            checksum_progress: None,
            disk: Disk::Unread,
            reading: 0,
            present: None,
            rate: Rate::new(now, Some(0)),
            signals,
            file_name,
            resuming: false,
            replacing_source: false,
            redownloading: false,
            unconfirmed_source: None,
            discarding: false,
            forgetting: false,
            breaks: solen_app::RecordingRun::default(),
            recording_page: None,
            recorded_before_writing: Duration::ZERO,
            preparation: None,
            trail: Vec::new(),
            ever_waited,
            since,
        }
    }

    /// 换上服务报来的准备进展（[`solen_app::Event::Stage`]），走到的一步记进 [`Row::trail`]。
    pub fn set_preparation(&mut self, stage: Option<Preparation>) {
        if matches!(stage, Some(Preparation::Asking(_))) {
            self.ever_waited = true;
        }
        if let Some(walked) = stage.as_ref().and_then(Walked::of) {
            // 用户在网页里弄好了、接着找流：找流排到它后面
            if let Some(Preparation::Asking(Offer::Page(_))) = self.preparation {
                self.trail.retain(|one| *one != walked);
            }
            if !self.trail.contains(&walked) {
                self.trail.push(walked);
            }
        }
        self.preparation = stage;
    }

    /// 换上服务报来的任务（[`solen_app::Event::Changed`]），显示的文件名随之更新。
    pub fn set_task(&mut self, task: Task) {
        self.file_name = file_name(&task.spec);
        self.task = task;
    }

    pub fn signal(&mut self, level: Level, message: signals::Message) {
        let at = crate::clock::now("%H:%M:%S");
        signals::push(&mut self.signals, Some(at), level, message);
    }

    /// 失败或暂停的任务正到网页里登录（[`solen_app::Handle::open_page`]）：排着网页的名额、登录用的网页开着，
    /// 或登录好了正要继续。任务的状态仍是失败或暂停。
    pub fn logging_in(&self) -> bool {
        matches!(self.task.status, Status::Paused | Status::Failed(_)) && self.preparation.is_some()
    }

    /// 等用户处理：停下等用户、失败、放弃没做完。
    pub fn needs_user(&self) -> bool {
        !self.discarding
            && matches!(
                self.task.status,
                Status::Waiting(_) | Status::Failed(_) | Status::DiscardUnfinished
            )
    }

    /// 能不能操作：正在继续、换源核对、重新下载、放弃或从列表移除时不能。
    pub fn idle(&self) -> bool {
        !self.resuming
            && !self.replacing_source
            && !self.redownloading
            && !self.discarding
            && !self.forgetting
    }

    /// 圆盘大字已给出大小时，说明行只需标明输出类型、分辨率和大小的统计范围。
    pub fn finished_caption(&self, result: &Finished) -> String {
        summary(
            &output_label_with_result(&self.task.spec, Some(result)),
            result,
            result.duration.is_some(),
        )
    }

    /// 已录（直播）或已下（点播）的第 0 条轨时长：运行中按进度，停下的按任务目录里读到的；都没有时为 0。
    pub fn recorded(&self) -> Duration {
        Amount::of(self).map_or(Duration::ZERO, |a| a.duration)
    }

    /// 能停止并写出：在运行的直播录制（还在准备的也算：会话定下之前停止即结束，写出已录的）。点播停止不起作用，要暂停。
    pub fn stoppable(&self) -> bool {
        self.task.status == Status::Running && self.recording()
    }

    /// 文件任务中断后能接着下：探测时服务器说了支持按范围取。别的任务为 false。
    pub fn resumable(&self) -> bool {
        self.task
            .spec
            .file()
            .is_some_and(|file| file.expected.accepts_ranges)
    }

    /// 任务在 `now` 开始了一次运行（`write_only` 为只写出已录的），还没换上新状态时调：上次运行的进度不再适用，速度
    /// 重新算起。
    pub fn start_run(&mut self, write_only: bool, now: Instant) {
        // 已完成的片数：别的剩余时间按字节算，不用片数；写出不联网，没有速度与剩余时间可估
        let baseline = match &self.disk {
            _ if write_only => None,
            Disk::Read(Some(Saved::Hls(saved))) => Some(saved.segments),
            Disk::Unread | Disk::Unreadable(_) if self.task.spec.pending().is_none() => None,
            _ => Some(0),
        };
        if write_only {
            // 核心报出进度之前，已录时长先按停下时知道的显示
            self.recorded_before_writing = self.recorded();
            self.forget_disk();
        }
        self.breaks = solen_app::RecordingRun::resume(self.task.recording.clone());
        self.progress = None;
        self.flv_live_progress = None;
        self.file_progress = None;
        self.torrent_progress = None;
        self.cloud_progress = None;
        self.web_progress = None;
        self.replacing_source = false;
        self.unconfirmed_source = None;
        self.rate = Rate::new(now, baseline);
    }

    /// 作废读到的任务目录内容（任务停下时：内容变了），之后发起的读才算数。
    pub fn forget_disk(&mut self) {
        self.disk = Disk::Unread;
        self.reading += 1;
    }

    /// 进度里报的写出计数：写的是哪种输出与写了几个文件；同时写 MP4 与本地 HLS 时为 MP4 的。还没报时为 None。
    pub fn writing(&self) -> Option<(Output, FileCount)> {
        let writing = self.progress.as_ref()?.writing?;
        let merged_output = if self
            .task
            .spec
            .hls()
            .is_some_and(|hls| matches!(hls.output, OutputSpec::Matroska(_)))
        {
            Output::Matroska
        } else {
            Output::Mp4
        };
        writing
            .merged
            .map(|count| (merged_output, count))
            .or(writing.hls.map(|count| (Output::Hls, count)))
    }

    /// 正在写出时写出的比例（0 到 1，按 [`Row::writing`] 的文件数，还没报时为 0）；不在写出阶段时为 None。
    pub fn written_share(&self) -> Option<f32> {
        if self.progress.as_ref()?.stage != Stage::Writing {
            return None;
        }
        Some(self.writing().map_or(0.0, |(_, c)| {
            (c.done as f32 / c.total.max(1) as f32).clamp(0.0, 1.0)
        }))
    }

    /// 在运行的点播或文件此刻的进度（0 到 1）：点播写出时为写出的比例，下载时为已下的片数比例；文件为已下的字节比例；
    /// 还不知道合计时为 0。不是在运行的点播或文件（停着的、录直播的、只写出已录的）时为 None。
    pub fn progress_share(&self) -> Option<f32> {
        if self.task.status != Status::Running || self.task.write_only || self.recording() {
            return None;
        }
        if let Some(amount) = FileAmount::of(self) {
            return Some(amount.fraction().unwrap_or(0.0));
        }
        Some(
            self.written_share()
                .unwrap_or_else(|| Amount::of(self).map_or(0.0, |amount| amount.fraction())),
        )
    }

    /// 是直播的录制：运行中过了准备阶段的按阶段；其余（停下的、还在准备的）按任务目录里的记录（继续前读到的），
    /// 没读到时按新建时的选择。按直播新建、实际是点播的，进度到了下载阶段或读到任务目录后就不算。
    pub fn recording(&self) -> bool {
        if self.task.status == Status::Running && self.task.write_only {
            return false;
        }
        if self.task.spec.flv_live().is_some() {
            return true;
        }
        if let Some(p) = &self.progress
            && self.task.status == Status::Running
        {
            match p.stage {
                Stage::Recording => return true,
                Stage::Downloading | Stage::Writing | Stage::Done => return false,
                Stage::Preparing => {}
            }
        }
        match &self.disk {
            Disk::Read(Some(Saved::Hls(saved))) => saved.live,
            Disk::Read(Some(Saved::File(_))) | Disk::Torrent(_) | Disk::Cloud(_) => false,
            _ => self.task.spec.hls().is_some_and(|hls| hls.live),
        }
    }
}

/// 已完成、合计（不知道时为 0）、字节数与第 0 条轨的时长。
#[derive(Default)]
pub struct Amount {
    pub done: usize,
    /// 不知道时为 0
    pub total: usize,
    pub bytes: u64,
    pub duration: Duration,
}

impl Amount {
    /// HLS 任务的：运行中取这次运行的进度；停下的取任务目录里读到的（与存储里的总片数），还没读到时取这次运行留下的
    /// 进度。文件任务为 None（见 [`FileAmount`]）。
    pub fn of(row: &Row) -> Option<Amount> {
        if row.task.spec.flv_live().is_some() {
            if row.task.status == Status::Running
                && let Some(p) = row.flv_live_progress.as_ref()
            {
                return Some(Amount {
                    done: p.completed_segments,
                    total: 0,
                    bytes: p.bytes,
                    duration: p.duration,
                });
            }
            let ms: u64 = row
                .task
                .flv_segments
                .iter()
                .map(|s| s.duration_ms)
                .fold(0, u64::saturating_add);
            let bytes: u64 = row
                .task
                .flv_segments
                .iter()
                .map(|s| s.bytes)
                .fold(0, u64::saturating_add);
            return Some(Amount {
                done: row.task.flv_segments.len(),
                total: 0,
                bytes,
                duration: Duration::from_millis(ms),
            });
        }
        row.task.spec.hls()?;
        let from_progress = |p: &Progress| Amount {
            done: p.segments.done,
            total: p.segments.total,
            bytes: p.bytes,
            duration: p.duration,
        };
        if row.task.status == Status::Running {
            if let Some(progress) = row.progress.as_ref() {
                return Some(from_progress(progress));
            }
            if !row.task.write_only
                && let Disk::Read(Some(Saved::Hls(saved))) = &row.disk
            {
                return Some(Amount {
                    done: saved.segments,
                    total: row.task.total.unwrap_or(0),
                    bytes: saved.bytes,
                    duration: saved.duration,
                });
            }
            return None;
        }
        match &row.disk {
            Disk::Read(Some(Saved::Hls(saved))) => Some(Amount {
                done: saved.segments,
                total: row.task.total.unwrap_or(0),
                bytes: saved.bytes,
                duration: saved.duration,
            }),
            // 存储里是 HLS 任务、目录里却是文件任务的：服务按种类开始任务，读到时核心已报目录种类不符
            Disk::Read(Some(Saved::File(_)) | None)
            | Disk::Torrent(_)
            | Disk::Cloud(_)
            | Disk::Web(_) => None,
            Disk::Unread | Disk::Unreadable(_) => row.progress.as_ref().map(from_progress),
        }
    }

    /// 已完成的比例（0 到 1）；不知道合计时为 0。
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.done as f32 / self.total as f32).min(1.0)
        }
    }
}

/// 文件、BT 与云离线任务已下的与总字节数（BT 只算选了的文件）。
pub struct FileAmount {
    pub bytes: u64,
    /// 服务器没给出时为 None
    pub total: Option<u64>,
}

impl FileAmount {
    /// 文件、BT 与云离线任务的：运行中取这次运行的进度；停下的取任务目录里（BT 为续传数据里，云离线为存储里记着的
    /// 文件）读到的，还没读到时取这次运行留下的进度。BT 任务上次没正常停下、已有的块待校验时为 None；云离线任务还没
    /// 列出文件时（网盘还在下）为 None。HLS 任务为 None（见 [`Amount`]）。
    pub fn of(row: &Row) -> Option<FileAmount> {
        match &row.task.spec.kind {
            Kind::Pending(_) | Kind::Hls(_) | Kind::FlvLive(_) => None,
            Kind::File(_) => Self::of_file(row),
            Kind::Torrent(_) => Self::of_torrent(row),
            Kind::Cloud(_) => Self::of_cloud(row),
            Kind::Web(_) => Self::of_web(row),
        }
    }

    /// 网页视频任务的：运行中按这次运行的进度（下载时为各路合计，合并时为写了的）；停着的按读到的任务目录（总量要重新
    /// 解析才知道）。
    fn of_web(row: &Row) -> Option<FileAmount> {
        if row.task.status != Status::Running {
            return match row.disk {
                Disk::Web(bytes) => Some(FileAmount { bytes, total: None }),
                Disk::Unread
                | Disk::Unreadable(_)
                | Disk::Read(_)
                | Disk::Torrent(_)
                | Disk::Cloud(_) => None,
            };
        }
        match row.web_progress.as_ref()? {
            WebProgress::Fetching { bytes, total, .. } => Some(FileAmount {
                bytes: *bytes,
                total: *total,
            }),
            WebProgress::Merging { written, total } => Some(FileAmount {
                bytes: *written,
                total: Some(*total),
            }),
            WebProgress::Resolving | WebProgress::Waiting { .. } => None,
        }
    }

    fn of_cloud(row: &Row) -> Option<FileAmount> {
        let from_progress = |p: &CloudProgress| match p {
            CloudProgress::Fetching {
                done, total, file, ..
            } => Some(FileAmount {
                bytes: done + file.bytes,
                total: Some(*total),
            }),
            CloudProgress::Verifying {
                done,
                total,
                checked,
                ..
            } => Some(FileAmount {
                bytes: done + checked,
                total: Some(*total),
            }),
            CloudProgress::Remote { .. }
            | CloudProgress::Listing
            | CloudProgress::Skipped { .. } => None,
        };
        if row.task.status == Status::Running {
            return row.cloud_progress.as_ref().and_then(from_progress);
        }
        match &row.disk {
            Disk::Cloud(files) if !files.is_empty() => Some(FileAmount {
                bytes: files.iter().filter(|f| f.done).map(|f| f.size).sum(),
                total: Some(files.iter().filter(|f| !f.skipped).map(|f| f.size).sum()),
            }),
            Disk::Cloud(_) | Disk::Read(_) | Disk::Torrent(_) | Disk::Web(_) => None,
            Disk::Unread | Disk::Unreadable(_) => {
                row.cloud_progress.as_ref().and_then(from_progress)
            }
        }
    }

    fn of_file(row: &Row) -> Option<FileAmount> {
        let from_progress = |p: &FileProgress| FileAmount {
            bytes: p.bytes,
            total: p.total,
        };
        if row.task.status == Status::Running {
            return row.file_progress.as_ref().map(from_progress);
        }
        match &row.disk {
            Disk::Read(Some(Saved::File(saved))) => Some(FileAmount {
                bytes: saved.bytes,
                total: saved.total,
            }),
            Disk::Read(Some(Saved::Hls(_)) | None)
            | Disk::Torrent(_)
            | Disk::Cloud(_)
            | Disk::Web(_) => None,
            Disk::Unread | Disk::Unreadable(_) => row.file_progress.as_ref().map(from_progress),
        }
    }

    fn of_torrent(row: &Row) -> Option<FileAmount> {
        let from_progress = |p: &TorrentProgress| FileAmount {
            bytes: p.done,
            total: Some(p.wanted),
        };
        if row.task.status == Status::Running {
            return row.torrent_progress.as_ref().map(from_progress);
        }
        match &row.disk {
            Disk::Torrent(saved) => saved.trusted.then(|| FileAmount {
                bytes: saved.info.done,
                total: Some(saved.info.wanted()),
            }),
            Disk::Read(_) | Disk::Cloud(_) | Disk::Web(_) => None,
            Disk::Unread | Disk::Unreadable(_) => row.torrent_progress.as_ref().map(from_progress),
        }
    }

    /// 已下的比例（0 到 1）；不知道总字节数时为 None。
    pub fn fraction(&self) -> Option<f32> {
        self.total
            .filter(|&total| total > 0)
            .map(|total| (self.bytes as f64 / total as f64).min(1.0) as f32)
    }
}

/// 主要输出（[`TaskSpec::outputs`] 的首项）的文件名；还没定下输出的云离线任务为任务的标题。
pub(super) fn file_name(spec: &TaskSpec) -> String {
    main_output(spec).map_or_else(
        || spec.title.clone(),
        |output| {
            output
                .file_name()
                .expect("存储读回任务时已校验输出路径以文件名结尾")
                .to_string_lossy()
                .into_owned()
        },
    )
}

/// 主要输出（[`TaskSpec::outputs`] 的首项）；还没定下内容的根的云离线任务没有。
pub fn main_output(spec: &TaskSpec) -> Option<&Path> {
    spec.outputs().first().copied()
}

/// 输出所在的目录：占着输出路径的东西就在里面；还没定下内容的根的云离线任务为它的保存目录，还没定下的任务为建任务
/// 时给的保存目录。
pub fn folder(spec: &TaskSpec) -> PathBuf {
    match (main_output(spec), &spec.kind) {
        (Some(output), _) => output
            .parent()
            .expect("存储读回任务时已校验输出路径是以文件名结尾的绝对路径")
            .to_path_buf(),
        (None, Kind::Cloud(cloud)) => cloud.folder.clone(),
        (None, Kind::Pending(pending)) => pending.folder.clone(),
        (
            None,
            Kind::Hls(_) | Kind::FlvLive(_) | Kind::File(_) | Kind::Torrent(_) | Kind::Web(_),
        ) => {
            unreachable!("定下了的任务除云离线外都有输出")
        }
    }
}

pub(crate) fn hls_summary(output: &OutputSpec, result: &Finished) -> String {
    summary(hls_label(output), result, true)
}

fn hls_label(output: &OutputSpec) -> &'static str {
    match output {
        OutputSpec::Mp4(path)
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("m4a")) =>
        {
            "M4A"
        }
        OutputSpec::Mp4(_) => "MP4",
        OutputSpec::Matroska(path)
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mka")) =>
        {
            "MKA"
        }
        OutputSpec::Matroska(_) => "MKV",
        OutputSpec::Hls(_) => tr!("本地 HLS", "本地 HLS", "Local HLS"),
        OutputSpec::Both { .. } => tr!("MP4 与本地 HLS", "MP4 與本地 HLS", "MP4 and local HLS"),
    }
}

/// 完成时的说明：存成了什么、视频的宽高与大小（`MP4 · 1920×1080 · 1.4 GB`）。
pub fn finished_text(spec: &TaskSpec, result: &Finished) -> String {
    summary(&output_label_with_result(spec, Some(result)), result, true)
}

fn output_label_with_result(spec: &TaskSpec, result: Option<&Finished>) -> String {
    if matches!(spec.kind, Kind::File(_))
        && let Some(container) = result
            .and_then(|r| r.media.as_deref())
            .and_then(|m| m.container.as_deref())
            .filter(|c| !c.trim().is_empty())
    {
        return container.to_owned();
    }
    output_label(spec).to_owned()
}

fn output_label(spec: &TaskSpec) -> &'static str {
    match &spec.kind {
        Kind::Hls(hls) => hls_label(&hls.output),
        Kind::FlvLive(flv) => match flv.container {
            solen_app::FlvLiveContainer::Mp4 => "MP4",
            solen_app::FlvLiveContainer::Matroska => "MKV",
        },
        Kind::Pending(_) => tr!("待确定", "待確定", "Pending"),
        Kind::File(_) => tr!("文件", "檔案", "File"),
        Kind::Torrent(_) => "BT",
        Kind::Cloud(_) => tr!("PikPak 云离线", "PikPak 雲離線", "PikPak cloud download"),
        Kind::Web(_) => tr!("网页视频", "網頁影片", "Web video"),
    }
}

fn summary(label: &str, result: &Finished, include_size: bool) -> String {
    let mut parts = vec![label.to_owned()];
    if let Some((width, height)) = result.resolution {
        parts.push(format!("{width}×{height}"));
    }
    if include_size {
        let bytes = format::bytes(result.bytes);
        parts.push(if result.segment_bytes {
            tr_format!("分片合计 {bytes}", "片段合計 {bytes}", "Segments · {bytes}")
        } else {
            bytes
        });
    } else if result.segment_bytes {
        parts.push(tr!("分片合计", "片段合計", "Segments").to_owned());
    }
    parts.join(" · ")
}

/// 测试用的行与任务目录里的内容。
#[cfg(test)]
pub mod sample {
    use hs_m3u8_core::hls::Preference;
    use hs_m3u8_core::{HlsSaved, Saved};
    use solen_app::{HlsSpec, Kind, OutputSpec, Status, StoredPreference, Task, TaskId, TaskSpec};
    use std::time::{Duration, Instant};

    use super::Row;

    pub fn row(status: Status, live: bool, total: Option<usize>) -> Row {
        let task = Task {
            id: TaskId(1),
            spec: TaskSpec {
                title: "talk".into(),
                url: "https://a.example/talk.m3u8".parse().unwrap(),
                source_page: None,
                source_browser: None,
                headers: Vec::new(),
                kind: Kind::Hls(HlsSpec {
                    preference: StoredPreference::try_from(&Preference::default()).unwrap(),
                    output: OutputSpec::Mp4("/m/talk.mp4".into()),
                    subtitles: solen_app::SubtitleDelivery::default(),
                    live,
                    audio_only: false,
                    clip: None,
                    live_options: solen_app::LiveRecordOptions::default(),
                }),
            },
            status,
            work_dir: Some("/m/talk.hsdl".into()),
            created_at: 0,
            total,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: std::time::Duration::ZERO,
            queue_pos: 0,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: solen_app::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        };
        Row::new(task, Instant::now(), 0)
    }

    pub fn saved(segments: usize, live: bool) -> Saved {
        Saved::Hls(HlsSaved {
            live,
            segments,
            bytes: 4_000_000,
            tracks: vec![hs_m3u8_core::TrackSaved {
                kind: hs_m3u8_core::TrackKind::Video,
                segments,
                bytes: 4_000_000,
            }],
            duration: Duration::from_secs(40),
        })
    }
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::{Progress, Stage};
    use solen_app::Status;

    use super::sample::row;

    /// 按直播新建、实际走了点播的：进度到了下载阶段就按点播显示（可暂停），不再当作录制。
    #[test]
    fn a_live_task_that_turned_out_to_be_vod_is_not_recording() {
        let mut task = row(Status::Running, true, None);
        assert!(task.recording());
        task.progress = Some(Progress {
            stage: Stage::Downloading,
            ..Progress::default()
        });
        assert!(!task.recording());
    }

    #[test]
    fn completed_historical_task_restores_completion_and_checksum_signals_on_restart() {
        let base = row(Status::Done, false, Some(20));
        let mut task = base.task.clone();
        task.created_at = 1_700_000_000;
        task.finished_at = Some(1_700_000_180);
        task.result = Some(solen_app::Finished {
            duration: Some(std::time::Duration::from_secs(120)),
            bytes: 52_428_800,
            segment_bytes: false,
            resolution: Some((1920, 1080)),
            media: None,
        });
        task.checksums.sha256 =
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned());
        let restored = super::Row::new(task, std::time::Instant::now(), 1);
        assert_eq!(restored.signals.len(), 3);
        let expected_done_at = crate::clock::local(1_700_000_180, "%m-%d %H:%M");
        assert!(matches!(
            &restored.signals[1].message,
            crate::signals::Message::Written(..)
        ));
        assert_eq!(restored.signals[1].at, expected_done_at);
        assert!(matches!(
            &restored.signals[2].message,
            crate::signals::Message::ChecksumReady {
                algo: solen_app::ChecksumAlgorithm::Sha256,
                ..
            }
        ));
        assert_eq!(restored.signals[2].at, expected_done_at);
    }
}
