//! 网页视频任务：每次开始（含继续）都重新解析网页、按任务记着的格式（[`FormatKey`]）认出这次的地址（地址会过期、与
//! 出口绑定），各路（视频、另配的音频）分别下到任务目录里，再合并（两路时）或改名（一路时）成输出。
//!
//! 任务目录（输出旁的 `<输出>.hsdl`）里：每一路下完的文件 `<路>.<扩展名>`（在即这一路下完了）与它的核心任务目录
//! `<路>.hsdl`（续传用；交回插件下载的那一路是插件的 `.part`），合并出的 `merged.<扩展名>`（core 先写临时文件、写完
//! 才换上）。

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hs_m3u8_core::remux::{Container as Mux, FileInput, Streams, WriteProgress};
use hs_m3u8_core::{
    CancellationToken, CookieHeader, CookieStore, FileOutputOptions, FileRequest, JobRequest,
    Leftover, MergedFile, OutputOptions, Proxy, Source, Target, Url,
};
use solen_plugin::{
    AccountReason, Cookie, Format, FormatKey, Media, Op, PluginError, Protocol, ResolveOutput,
    ResolveRequest, Runner, SubtitleTrack, Track,
};

use super::{Event, PROGRESS_INTERVAL, Shared, Work, lock, throttled};
use crate::store;
use crate::web::{Container, Route, route};
use crate::{
    AccountWait, AccountWaitTarget, Ask, DuplicatePolicy, Failure, FailureKind, Finished,
    SubtitleDelivery, Task, TaskId, WebSpec, WebSubtitleSpec, naming,
};

/// 单条网页文本字幕文件大小上限（32 MiB，与 `solen_toolbox::subtitles` 对齐）。
const MAX_WEB_SUBTITLE_BYTES: u64 = 32 * 1024 * 1024;
/// 缓存字幕探测候选后缀列表。
const CACHED_SUBTITLE_EXTS: &[&str] = &["srt", "vtt", "ass", "ssa"];

/// 仅对字幕直链原主机发出的同源只读 Cookie（防止 302 跨站跳转或降级明文 HTTP 时泄露凭据）。
struct ScopedSubtitleCookies {
    host: String,
    secure: bool,
    header: String,
}

impl CookieStore for ScopedSubtitleCookies {
    fn cookies(&self, url: &Url) -> Option<CookieHeader> {
        let host = url.host_str()?;
        if !host.eq_ignore_ascii_case(&self.host) {
            return None;
        }
        if self.secure && url.scheme() != "https" {
            return None;
        }
        CookieHeader::new(&self.header).ok()
    }

    fn set_cookies(&self, _url: &Url, _headers: &[&str]) {}
}

/// 已经下载并通过纯 Rust 解析核验的单条网页文本字幕。
struct ReadyWebSubtitle {
    spec: WebSubtitleSpec,
    path: PathBuf,
    cues: usize,
    format: solen_toolbox::subtitles::SubtitleFormat,
}

/// 换上输出前在任务目录里写下的标记（见 [`placed`]）。
const PLACING: &str = "placing";
/// 任务目录里 `<路>.<它>`：这一路因合并时读不出删掉重下过（见 [`Shared::merge`]）。
const REDONE: &str = "redone";
/// 自己下时直链被拒或没了，重新解析换新的直链再下的次数。
const RELINKS: usize = 3;

/// 运行中的网页视频任务的进度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebProgress {
    /// 在解析网页
    Resolving,
    /// 网站要求到这个时刻（Unix 秒）才能开始下（YouTube 的片头广告时长）
    Waiting { until: i64 },
    /// 在下第 `part` 路（从 0 起），共 `parts` 路；`bytes` 为各路已下的合计、`total` 为各路大小之和（有一路不知道时为
    /// None），`received` 为这次运行从网络读到的字节数（按它的变化算速度）
    Fetching {
        part: usize,
        parts: usize,
        bytes: u64,
        total: Option<u64>,
        received: u64,
    },
    /// 在合并：已写 `written`、共 `total` 字节（各路文件之和）
    Merging { written: u64, total: u64 },
}

/// 备好了的网页视频任务。
pub(super) struct WebRun {
    pub cancel: CancellationToken,
    pub speed_limit: tokio::sync::watch::Sender<Option<NonZeroU64>>,
    /// 运行期最新观测到的已下字节数（仅在暂停/失败/等待登录停下时低频落盘）
    pub saved_bytes: Arc<AtomicU64>,
    /// 停下的结果，连同收尾时核心没删掉的东西
    pub work: Work<(Outcome, Vec<Leftover>)>,
}

/// 网页视频任务停下的结果。
pub(super) enum Outcome {
    Finished(Finished),
    Paused,
    Failed(Failure),
    AccountRequired(AccountWait),
}

/// 一次运行停下的原因。
#[derive(Debug)]
enum Stop {
    Paused,
    Failed(Failure),
    AccountRequired(AccountWait),
    CollateralReset(String),
}

impl Stop {
    fn failed(kind: FailureKind, message: impl Into<String>) -> Stop {
        Stop::Failed(Failure {
            kind,
            message: message.into(),
            detail: None,
        })
    }

    fn core(error: &hs_m3u8_core::Error) -> Stop {
        match super::hooks::plugin_hook_error(error) {
            Some(PluginError::Cancelled) => return Stop::Paused,
            Some(PluginError::CollateralReset(reason)) => {
                return Stop::CollateralReset(reason.clone());
            }
            _ => {}
        }
        match error {
            hs_m3u8_core::Error::Cancelled => Stop::Paused,
            error => Stop::Failed(Failure::of_web(error)),
        }
    }

    fn plugin(error: &PluginError) -> Stop {
        match error {
            PluginError::Cancelled => Stop::Paused,
            PluginError::CollateralReset(reason) => Stop::CollateralReset(reason.clone()),
            error => Stop::Failed(Failure::of_plugin(error)),
        }
    }

    fn disk(path: &Path, error: &std::io::Error) -> Stop {
        Stop::failed(FailureKind::Disk, format!("{}：{error}", path.display()))
    }
}

/// 一路：任务记着的格式、它在任务目录里的名字与合并时取的流。
pub(super) struct Lane<'a> {
    pub(super) key: &'a FormatKey,
    /// `video`、`audio`；只有一路时为 `media`
    pub(super) role: &'static str,
    pub(super) streams: Streams,
}

impl Lane<'_> {
    /// 给用户看的名字。
    fn label(&self) -> &'static str {
        match self.streams {
            Streams::Video => "视频",
            Streams::Audio => "音频",
            Streams::Subtitles => "字幕",
            Streams::All
            | Streams::AllAudio { .. }
            | Streams::AudioIndex { .. }
            | Streams::DeclaredAudio { .. } => "唯一",
        }
    }

    /// 这一路下完的文件：`<路>.<扩展名>`（扩展名新建时校验过，只有字母与数字；没有时为 `bin`）。在即这一路下完了：
    /// 核心与插件都是写完才装上。
    pub(super) fn file(&self, work_dir: &Path) -> PathBuf {
        let ext = self.key.ext.as_deref().unwrap_or("bin");
        work_dir.join(format!("{}.{ext}", self.role))
    }
}

/// 任务的各路：视频与另配的音频，或只有一路。
pub(super) fn lanes(spec: &WebSpec) -> Vec<Lane<'_>> {
    match (&spec.video, &spec.audio) {
        (Some(video), Some(audio)) => vec![
            Lane {
                key: video,
                role: "video",
                streams: Streams::Video,
            },
            Lane {
                key: audio,
                role: "audio",
                streams: Streams::Audio,
            },
        ],
        (Some(only), None) => vec![Lane {
            key: only,
            role: "media",
            streams: if matches!(only.audio, Track::Absent) {
                Streams::Video
            } else {
                Streams::All
            },
        }],
        (None, Some(only)) => vec![Lane {
            key: only,
            role: "media",
            streams: Streams::Audio,
        }],
        (None, None) => unreachable!("存储的约束保证视频与音频至少有一个"),
    }
}

impl Container {
    /// 分轨与合并使用相同容器，改用 MKV 后可直接重试未写出的 HLS 分轨。
    pub(super) fn mux(self) -> Mux {
        match self {
            Container::Matroska => Mux::Matroska,
            Container::Mp4 | Container::Original => Mux::Mp4,
        }
    }
}

#[derive(Clone, Copy)]
struct WebExec<'a> {
    id: TaskId,
    proxy: &'a Proxy,
    speed_limit: &'a tokio::sync::watch::Receiver<Option<NonZeroU64>>,
    saved_bytes: &'a Arc<AtomicU64>,
    cancel: &'a CancellationToken,
    leftovers: &'a Mutex<Vec<Leftover>>,
}
#[derive(Clone, Copy)]
struct Ctx<'a> {
    pinned: bool,
    id: TaskId,
    spec: &'a WebSpec,
    account_id: Option<&'a str>,
    /// 重新解析用的（网页地址、Cookie、期望的视频编号与账号）
    request: &'a ResolveRequest,
    work_dir: &'a Path,
    verified_dir: &'a Path,
    runner: &'a Arc<Runner>,
    proxy: &'a Proxy,
    speed_limit: &'a tokio::sync::watch::Receiver<Option<NonZeroU64>>,
    saved_bytes: &'a Arc<AtomicU64>,
    cancel: &'a CancellationToken,
    leftovers: &'a Mutex<Vec<Leftover>>,
}

/// 一路在任务里的位置，报进度用。
#[derive(Clone, Copy)]
struct Position {
    part: usize,
    parts: usize,
    /// 之前各路已下的字节
    done: u64,
    total: Option<u64>,
    /// 之前各路这次运行从网络读到的字节
    received: u64,
}

impl Shared {
    /// 备好网页视频任务 `task`（经代理 `proxy`）；`install_first` 为真时先安装或重装它所需的插件再跑，否则插件未装、
    /// 已停用或损坏时任务在运行中以 [`FailureKind::Plugin`] 结束。调用方须在运行时里。
    pub(super) fn launch_web(
        self: &Arc<Self>,
        task: &Task,
        proxy: Proxy,
        install_first: bool,
    ) -> WebRun {
        let cancel = CancellationToken::new();
        let (speed_tx, speed_rx) = tokio::sync::watch::channel(task.speed_limit);
        let saved_bytes = Arc::new(AtomicU64::new(task.web_saved_bytes));
        let saved_for_run = saved_bytes.clone();
        let shared = self.clone();
        let (task, token) = (task.clone(), cancel.clone());
        let work = Box::pin(async move {
            let spec = task.spec.web().expect("只为网页视频任务开始");
            let leftovers = Mutex::new(Vec::new());
            let exec = WebExec {
                id: task.id,
                proxy: &proxy,
                speed_limit: &speed_rx,
                saved_bytes: &saved_for_run,
                cancel: &token,
                leftovers: &leftovers,
            };
            let result = if spec.page_tracks() {
                shared.run_web_once(&task, None, exec).await
            } else {
                match shared
                    .prepare_web_runner(&spec.plugin, install_first, &token)
                    .await
                {
                    Ok(runner) => shared.run_web(&task, runner, exec).await,
                    Err(stop) => Err(stop),
                }
            };
            let outcome = match result {
                Ok(finished) => Outcome::Finished(finished),
                Err(Stop::Paused) => Outcome::Paused,
                Err(Stop::Failed(failure)) => Outcome::Failed(failure),
                Err(Stop::AccountRequired(wait)) => Outcome::AccountRequired(wait),
                Err(Stop::CollateralReset(reason)) => Outcome::Failed(Failure {
                    kind: FailureKind::Plugin,
                    message: reason,
                    detail: None,
                }),
            };
            (
                outcome,
                leftovers.into_inner().expect("持锁期间仅追加文件路径"),
            )
        });
        WebRun {
            cancel,
            speed_limit: speed_tx,
            saved_bytes,
            work,
        }
    }

    async fn prepare_web_runner(
        self: &Arc<Self>,
        plugin: &str,
        install_first: bool,
        cancel: &CancellationToken,
    ) -> Result<Arc<Runner>, Stop> {
        if install_first {
            if let Err(reason) = self.install_for_web_task(plugin, cancel).await {
                return if cancel.is_cancelled() {
                    Err(Stop::Paused)
                } else {
                    Err(Stop::failed(FailureKind::Plugin, reason))
                };
            }
        } else {
            let mut changes = self.plugins.changes();
            loop {
                if !self.plugins.state(plugin).is_some_and(|state| state.busy()) {
                    break;
                }
                tokio::select! {
                    changed = changes.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    () = cancel.cancelled() => return Err(Stop::Paused),
                }
            }
        }
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(|error| Stop::plugin(&error))?;
        self.plugins.runner(plugin).ok_or_else(|| {
            Stop::failed(FailureKind::Plugin, self.plugins.unavailable_reason(plugin))
        })
    }

    /// 跑一次（若常驻进程被其他卡死请求连带终止则自动续传恢复至多 1 次）。
    async fn run_web(
        self: &Arc<Self>,
        task: &Task,
        runner: Arc<Runner>,
        exec: WebExec<'_>,
    ) -> Result<Finished, Stop> {
        let mut collateral_resets = 0usize;
        loop {
            match self.run_web_once(task, Some(runner.clone()), exec).await {
                Err(Stop::CollateralReset(_))
                    if !exec.cancel.is_cancelled() && collateral_resets < 1 =>
                {
                    collateral_resets += 1;
                    let refreshed = self
                        .plugins
                        .runner(&task.spec.web().expect("网页任务").plugin)
                        .unwrap_or_else(|| runner.clone());
                    if !Arc::ptr_eq(&refreshed, &runner) {
                        return self.run_web_once(task, Some(refreshed), exec).await;
                    }
                }
                Err(Stop::CollateralReset(reason)) => {
                    return Err(Stop::failed(FailureKind::Plugin, reason));
                }
                other => return other,
            }
        }
    }

    async fn run_web_once(
        self: &Arc<Self>,
        task: &Task,
        runner: Option<Arc<Runner>>,
        exec: WebExec<'_>,
    ) -> Result<Finished, Stop> {
        let WebExec {
            id: _,
            proxy,
            speed_limit,
            saved_bytes,
            cancel,
            leftovers,
        } = exec;
        let current_task = self
            .task(task.id)
            .map_err(|e| Stop::failed(FailureKind::Disk, e.to_string()))?;
        // 若此前该任务因取消逾 10s 将常驻槽置入排干态，须等待旧进程上该任务的残余阻塞 I/O 落定后再访问暂存与核验目录
        if let Some(runner) = &runner {
            tokio::select! {
                () = cancel.cancelled() => return Err(Stop::Paused),
                () = runner.wait_task_settled(current_task.id.0) => {}
            }
        }
        let spec = current_task.spec.web().expect("只为网页视频任务开始");
        let work_dir = current_task
            .work_dir
            .clone()
            .expect("网页视频任务新建时定下任务目录");
        let verified_dir = self
            .plugins
            .home()
            .verified_task_dir(&spec.plugin, task.id.0);
        let mut target_output = spec.path.clone();
        let lanes = lanes(spec);
        let has_subtitles = !spec.subtitles.is_empty();
        let wants_embed_subs = has_subtitles
            && matches!(
                spec.subtitle_delivery,
                SubtitleDelivery::Embed | SubtitleDelivery::Both
            );
        let wants_sidecar_subs = has_subtitles
            && matches!(
                spec.subtitle_delivery,
                SubtitleDelivery::SidecarSrt | SubtitleDelivery::Both
            );
        let single_original = lanes.len() == 1 && spec.container == Container::Original;
        let output_ext = target_output
            .extension()
            .filter(|ext| !ext.is_empty())
            .map(|ext| ext.to_string_lossy().into_owned());
        let merged_target = if single_original {
            None
        } else {
            let ext = output_ext.as_deref().ok_or_else(|| {
                Stop::failed(
                    FailureKind::Malformed,
                    format!("输出文件缺少扩展名 · {}", target_output.display()),
                )
            })?;
            Some(work_dir.join(format!("merged.{ext}")))
        };
        let sub_muxed_target = if wants_embed_subs {
            let ext = output_ext.as_deref().ok_or_else(|| {
                Stop::failed(
                    FailureKind::Malformed,
                    format!("输出文件缺少扩展名 · {}", target_output.display()),
                )
            })?;
            Some(work_dir.join(format!("sub-muxed.{ext}")))
        } else {
            None
        };

        let candidate_sources: Vec<PathBuf> = if let Some(sub_muxed) = &sub_muxed_target {
            // 需内封字幕时，仅 `sub-muxed.<ext>` 才是最终交予 `place()` 落盘的源；
            // 不能将仍留在 work_dir 的中间产物 `merged.<ext>` / `lanes[0]` 混入候选，避免崩溃恢复误判。
            vec![sub_muxed.clone()]
        } else {
            match &merged_target {
                Some(merged) => vec![merged.clone()],
                None => vec![lanes[0].file(&verified_dir), lanes[0].file(&work_dir)],
            }
        };

        // 构造插件解析上下文（音视频与字幕共用同一次解析与出口代理，避免重复解析）
        let account_id = current_task.plugin_account.clone();
        let effective_headers = self.effective_headers(
            current_task.id,
            &current_task.spec.url,
            &current_task.spec.headers,
        );
        let resolve_request = ResolveRequest {
            url: current_task.spec.url.clone(),
            cookies: self.effective_plugin_cookies(
                Some(current_task.id),
                &current_task.spec.url,
                &effective_headers,
            ),
            expected_id: Some(spec.video_id.clone()),
            account_id: account_id.clone(),
        };
        let resolved_proxy = match proxy {
            Proxy::System => hs_m3u8_core::system_proxy()
                .map_err(|error| Stop::core(&error))?
                .and_then(|system| system.proxy_for(&current_task.spec.url).cloned())
                .map_or(Proxy::Direct, Proxy::Url),
            Proxy::Direct | Proxy::Url(_) => proxy.clone(),
        };

        let mut active_runner = runner;
        let mut resolved_media: Option<(Media, Proxy)> = None;

        if placed(&work_dir, &candidate_sources, &target_output).await? {
            if !has_subtitles {
                return Ok(Finished::files(size_of(&target_output).await?));
            }
            let runner = active_runner.as_ref().ok_or_else(|| {
                Stop::failed(FailureKind::Malformed, "仅插件网页任务支持下载字幕轨")
            })?;
            let sub_ctx = Ctx {
                pinned: current_task.proxy.0.is_some(),
                id: current_task.id,
                spec,
                account_id: account_id.as_deref(),
                request: &resolve_request,
                work_dir: &work_dir,
                verified_dir: &verified_dir,
                runner,
                proxy: &resolved_proxy,
                speed_limit,
                saved_bytes,
                cancel,
                leftovers,
            };
            let ready_subs = self.fetch_web_subtitles(sub_ctx, None).await?;
            let sidecar_files = if wants_sidecar_subs {
                write_web_sidecar_srts(
                    current_task.id,
                    &ready_subs,
                    &target_output,
                    current_task.overwrite,
                    true,
                )
                .await?
            } else {
                Vec::new()
            };
            let media =
                Self::web_media_summary(spec, &target_output, None, &ready_subs, sidecar_files);
            return Ok(Finished {
                duration: None,
                bytes: size_of(&target_output).await?,
                segment_bytes: false,
                resolution: None,
                media: Some(Box::new(media)),
            });
        }

        if let Some(parent) = target_output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| Stop::disk(parent, &error))?;
        }
        tokio::fs::create_dir_all(&work_dir)
            .await
            .map_err(|error| Stop::disk(&work_dir, &error))?;
        let mut resolution = None;
        let mut duration = None;
        let mut merge_report: Option<hs_m3u8_core::remux::MediaReport> = None;

        let mut source = if let Some(sub_muxed) = &sub_muxed_target
            && exists(sub_muxed).await?
        {
            sub_muxed.clone()
        } else if let Some(merged) = &merged_target
            && exists(merged).await?
        {
            merged.clone()
        } else {
            let mut files = if let Some(runner) = active_runner.as_ref() {
                if let Some(ref bound) = account_id {
                    let exists = {
                        let mut store = lock(&self.store);
                        let tx = store
                            .transaction()
                            .map_err(|error| Stop::failed(FailureKind::Disk, error.to_string()))?;
                        store::plugin_accounts(&tx, &spec.plugin)
                            .map_err(|error| Stop::failed(FailureKind::Disk, error.to_string()))?
                            .iter()
                            .any(|a| &a.account_id == bound)
                    };
                    if !exists {
                        return Err(Stop::AccountRequired(AccountWait {
                            plugin: spec.plugin.clone(),
                            reason: AccountReason::Expired,
                            target: AccountWaitTarget::Specific(bound.clone()),
                            message: String::new(),
                            prompt: Some(crate::AccountWaitPrompt::BoundAccountLoggedOut),
                        }));
                    }
                }

                let initial = Ctx {
                    pinned: current_task.proxy.0.is_some(),
                    id: current_task.id,
                    spec,
                    account_id: account_id.as_deref(),
                    request: &resolve_request,
                    work_dir: &work_dir,
                    verified_dir: &verified_dir,
                    runner,
                    proxy: &resolved_proxy,
                    speed_limit,
                    saved_bytes,
                    cancel,
                    leftovers,
                };
                let (updated_runner, lane_files, maybe_media) =
                    self.fetch_lanes(initial, &lanes).await?;
                active_runner = Some(updated_runner);
                resolved_media = maybe_media;
                lane_files
            } else {
                self.fetch_page_tracks(&current_task, &lanes, &work_dir, exec)
                    .await?
            };
            if let Some(merged) = merged_target {
                let (res, dur, report) = self
                    .merge(&current_task, cancel, &lanes, &files, &merged)
                    .await?;
                resolution = res;
                duration = dur;
                merge_report = Some(report);
                merged
            } else {
                files.remove(0)
            }
        };

        let ready_subs = if has_subtitles {
            let runner = active_runner.as_ref().ok_or_else(|| {
                Stop::failed(FailureKind::Malformed, "仅插件网页任务支持下载字幕轨")
            })?;
            let sub_ctx = Ctx {
                pinned: current_task.proxy.0.is_some(),
                id: current_task.id,
                spec,
                account_id: account_id.as_deref(),
                request: &resolve_request,
                work_dir: &work_dir,
                verified_dir: &verified_dir,
                runner,
                proxy: &resolved_proxy,
                speed_limit,
                saved_bytes,
                cancel,
                leftovers,
            };
            self.fetch_web_subtitles(sub_ctx, resolved_media).await?
        } else {
            Vec::new()
        };

        if let Some(sub_muxed) = &sub_muxed_target
            && source != *sub_muxed
        {
            mux_web_subtitles(&source, sub_muxed, spec.container, &ready_subs, cancel).await?;
            source = sub_muxed.clone();
        }

        // 落盘前对齐第 6 批重名策略：若非覆盖模式下目标路径在下载期间被外部新文件占用，
        // 自动编号策略生成空闲路径并记录 renamed_from；询问策略报 OutputTaken 并完整保留 verified/ 与 work_dir。
        if !current_task.overwrite && exists(&target_output).await? {
            let on_duplicate = self
                .settings()
                .map(|s| s.on_duplicate)
                .unwrap_or(DuplicatePolicy::Ask);
            match on_duplicate {
                DuplicatePolicy::Ask => return Err(output_taken(&target_output)),
                DuplicatePolicy::AutoNumber => {
                    target_output = self
                        .auto_number_web_output(current_task.id, spec.container, &target_output)
                        .await?;
                }
            }
        }

        place(&work_dir, &source, &target_output, current_task.overwrite).await?;
        let sidecar_files = if wants_sidecar_subs {
            write_web_sidecar_srts(
                current_task.id,
                &ready_subs,
                &target_output,
                current_task.overwrite,
                false,
            )
            .await?
        } else {
            Vec::new()
        };
        let media = Self::web_media_summary(
            spec,
            &target_output,
            merge_report.as_ref(),
            &ready_subs,
            sidecar_files,
        );
        Ok(Finished {
            duration,
            bytes: size_of(&target_output).await?,
            segment_bytes: false,
            resolution,
            media: Some(Box::new(media)),
        })
    }

    /// 当非覆盖模式的网页任务在落盘前发现目标路径已被外部文件占用且设置为「自动编号」时，选出新文件名并更新存储。
    async fn auto_number_web_output(
        &self,
        id: TaskId,
        container: Container,
        occupied_output: &Path,
    ) -> Result<PathBuf, Stop> {
        let folder = occupied_output
            .parent()
            .ok_or_else(|| Stop::failed(FailureKind::Malformed, "输出路径缺少父目录"))?
            .to_path_buf();
        let orig_name = occupied_output
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Stop::failed(FailureKind::Malformed, "输出文件名不是 UTF-8"))?
            .to_owned();
        let taken = self
            .write(|tx| store::taken_except(tx, Some(id)))
            .map_err(|err| Stop::failed(FailureKind::Disk, err.to_string()))?;
        let folder_c = folder.clone();
        let orig_c = orig_name.clone();
        let (_new_name, new_path) = tokio::task::spawn_blocking(move || {
            naming::file_output_for(&folder_c, &orig_c, &taken)
        })
        .await
        .expect("自动编号不会 panic")
        .map_err(|err| Stop::failed(FailureKind::Disk, err.to_string()))?;
        let mut store_guard = lock(&self.store);
        let updated = self
            .write_in(&mut store_guard, |tx| {
                let current = store::get(tx, id)?.ok_or(crate::Error::NotFound(id))?;
                store::set_web_output(tx, id, container, &new_path)?;
                if current.renamed_from.is_none() {
                    store::set_renamed_from(tx, id, Some(&orig_name))?;
                }
                store::get(tx, id)?.ok_or(crate::Error::NotFound(id))
            })
            .map_err(|err| Stop::failed(FailureKind::Disk, err.to_string()))?;
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        Ok(new_path)
    }

    /// 解析网页，执行两步核对（解析器 `source` + 资源 `video_id`）；以多为插件过时的种类失败时，开着自动更新的先升到新版再试一次。
    async fn resolve_web(
        self: &Arc<Self>,
        base: Ctx<'_>,
        runner: &mut Arc<Runner>,
    ) -> Result<(Media, Proxy), Stop> {
        let (id, spec, account_id, request, proxy, cancel) = (
            base.id,
            base.spec,
            base.account_id,
            base.request,
            base.proxy,
            base.cancel,
        );
        self.web_progress(id, WebProgress::Resolving);
        let proxy_url = super::resolve::proxy_url_for(proxy, &request.url)
            .map_err(|error| Stop::plugin(&error))?;
        let once = |using: Arc<Runner>| {
            let (shared, plugin, request, proxy_url, cancel) = (
                self.clone(),
                spec.plugin.clone(),
                request.clone(),
                proxy_url.clone(),
                cancel.clone(),
            );
            async move {
                super::resolve::check_route(&using, base.pinned)?;
                shared.plugins.ensure_runtimes().await?;
                let first = using
                    .resolve_with_proxy(&request, proxy_url.as_ref(), &cancel)
                    .await;
                let retried = match first {
                    Err(PluginError::CollateralReset(_)) if !cancel.is_cancelled() => {
                        using
                            .resolve_with_proxy(&request, proxy_url.as_ref(), &cancel)
                            .await
                    }
                    other => other,
                };
                retried.inspect_err(|error| {
                    if let PluginError::Broken(reason) = error {
                        shared.plugin_broken(&plugin, &using, reason.clone());
                    }
                })
            }
        };
        let (output, selected) = match once(runner.clone()).await {
            Err(error) if super::resolve::outdated(&error) => {
                let (newer, _) = self.bring_current(&spec.plugin, runner).await;
                match newer {
                    Some(newer) => {
                        *runner = newer.clone();
                        once(newer)
                            .await
                            .map_err(|err| self.map_web_plugin_error(spec, account_id, err))?
                    }
                    None => return Err(self.map_web_plugin_error(spec, account_id, error)),
                }
            }
            other => other.map_err(|error| self.map_web_plugin_error(spec, account_id, error))?,
        };
        let ResolveOutput::Media(media) = output else {
            return Err(Stop::failed(
                FailureKind::WebGone,
                "网页返回的内容已不再是单个视频",
            ));
        };
        if media.source != spec.extractor {
            return Err(Stop::failed(
                FailureKind::WebGone,
                format!(
                    "网页资源的解析器来源已更换（{}，原为 {}）",
                    media.source, spec.extractor
                ),
            ));
        }
        if media.id != spec.video_id {
            return Err(Stop::failed(
                FailureKind::WebGone,
                format!("网页中的视频已更换（{}，原为 {}）", media.id, spec.video_id),
            ));
        }
        Ok((*media, selected.map_or(Proxy::Direct, Proxy::Url)))
    }

    fn map_web_plugin_error(
        &self,
        spec: &WebSpec,
        task_account: Option<&str>,
        error: PluginError,
    ) -> Stop {
        match error {
            PluginError::AccountRequired {
                reason: AccountReason::Forbidden,
                message,
                ..
            } => Stop::failed(FailureKind::WebDenied, message),
            PluginError::AccountRequired {
                reason,
                account_id: _,
                message,
            } => {
                // 严格以宿主任务实际绑定的 task_account 为准，禁止匿名槽不可信插件返回的 account_id 污染其他活跃账号或伪造 Specific 绑定
                let used = task_account.map(str::to_owned);
                let target = if let Some(acc) = used {
                    if reason == AccountReason::Expired {
                        let _ = self
                            .write(|tx| store::mark_plugin_account_expired(tx, &spec.plugin, &acc));
                        self.plugin_changed(&spec.plugin);
                    }
                    AccountWaitTarget::Specific(acc)
                } else {
                    AccountWaitTarget::AnyAccount
                };
                let prompt = message
                    .trim()
                    .is_empty()
                    .then_some(crate::AccountWaitPrompt::SignInRequired);
                Stop::AccountRequired(AccountWait {
                    plugin: spec.plugin.clone(),
                    reason,
                    target,
                    message,
                    prompt,
                })
            }
            other => Stop::plugin(&other),
        }
    }

    /// 站点播放器分轨无需解析器，每个请求只继承该轨道探测时的请求头。
    async fn fetch_page_tracks(
        &self,
        task: &Task,
        lanes: &[Lane<'_>],
        dir: &Path,
        exec: WebExec<'_>,
    ) -> Result<Vec<PathBuf>, Stop> {
        let private = lock(&self.private_pairs).get(&task.id).cloned();
        let tracks = if let Some(pair) = private {
            pair
        } else {
            let mut store = lock(&self.store);
            let tx = store
                .transaction()
                .map_err(|e| Stop::failed(FailureKind::Disk, e.to_string()))?;
            store::page_tracks(&tx, task.id)
                .map_err(|e| Stop::failed(FailureKind::Disk, e.to_string()))?
                .ok_or_else(|| Stop::failed(FailureKind::WebGone, "请从私密窗口重新选片"))?
        };
        if lanes.len() != tracks.len() {
            return Err(Stop::failed(FailureKind::Malformed, "音视频分轨记录不完整"));
        }
        let total = tracks[0]
            .length
            .zip(tracks[1].length)
            .and_then(|(v, a)| v.checked_add(a));
        let mut files = Vec::new();
        let mut at = Position {
            part: 0,
            parts: tracks.len(),
            done: 0,
            total,
            received: 0,
        };
        for (lane, item) in lanes.iter().zip(tracks) {
            if crate::file::sha256_hex(&item.url) != lane.key.id || item.length != lane.key.size {
                return Err(Stop::failed(
                    FailureKind::Malformed,
                    "音视频分轨与所选来源不符",
                ));
            }
            let file = lane.file(dir);
            let bytes = if let Some(size) = page_track_size(&file, item.length).await? {
                size
            } else {
                let url = Url::parse(&item.url)
                    .map_err(|_| Stop::failed(FailureKind::Malformed, "分轨地址无效"))?;
                let mut source = Source::new(url);
                source.http.proxy = exec.proxy.clone();
                source.http.headers = item.headers;
                let mut out = FileOutputOptions::new(file.clone());
                out.work_dir = Some(dir.join(format!("{}.hsdl", lane.role)));
                let mut request = FileRequest::new(source, out);
                request.expected = Some(hs_m3u8_core::Expected {
                    length: item.length,
                    accepts_ranges: item.accepts_ranges,
                    etag: item.etag,
                    last_modified: item.last_modified,
                    content_type: None,
                });
                let reporter = Reporter {
                    events: self.events.clone(),
                    id: task.id,
                    at,
                    saved_bytes: exec.saved_bytes.clone(),
                };
                at.received += self.fetch_file(request, exec, reporter).await?;
                page_track_size(&file, item.length).await?.ok_or_else(|| {
                    Stop::failed(FailureKind::Integrity, "下载的音视频轨道长度不符")
                })?
            };
            at.done += bytes;
            at.part += 1;
            exec.saved_bytes.store(at.done, Ordering::Relaxed);
            files.push(file);
        }
        Ok(files)
    }

    /// 下没下完的各路（优先复用 `verified/` 或 `work_dir` 中已核验完成的分轨）；都下完了时不解析网页。
    async fn fetch_lanes(
        self: &Arc<Self>,
        base: Ctx<'_>,
        lanes: &[Lane<'_>],
    ) -> Result<(Arc<Runner>, Vec<PathBuf>, Option<(Media, Proxy)>), Stop> {
        let mut runner = base.runner.clone();
        let staging_dir = runner.slot_staging_task_dir(base.account_id, base.id.0);
        let mut have: Vec<Option<(PathBuf, u64)>> = Vec::with_capacity(lanes.len());
        for lane in lanes {
            let verified_file = lane.file(base.verified_dir);
            let work_file = lane.file(base.work_dir);
            let staging_file = lane.file(&staging_dir);
            if exists(&verified_file).await? {
                match verify_track_file(&verified_file, lane.key.size).await {
                    Ok(bytes) => {
                        have.push(Some((verified_file, bytes)));
                        continue;
                    }
                    Err(_) => {
                        let _ = tokio::fs::remove_file(&verified_file).await;
                    }
                }
            }
            if exists(&work_file).await? {
                let bytes = size_of(&work_file).await?;
                have.push(Some((work_file, bytes)));
                continue;
            }
            if exists(&staging_file).await? {
                tokio::fs::create_dir_all(base.verified_dir)
                    .await
                    .map_err(|err| Stop::disk(base.verified_dir, &err))?;
                if let Some(verified_root) = base.verified_dir.parent() {
                    solen_plugin::restrict_path_to_current_user(verified_root)
                        .map_err(|err| Stop::disk(verified_root, &err))?;
                }
                solen_plugin::restrict_path_to_current_user(base.verified_dir)
                    .map_err(|err| Stop::disk(base.verified_dir, &err))?;
                match promote_and_verify_staged_track(
                    &runner,
                    &staging_file,
                    &verified_file,
                    lane.key.size,
                    runner.is_multiplex(),
                )
                .await
                {
                    Ok(bytes) => {
                        have.push(Some((verified_file, bytes)));
                        continue;
                    }
                    Err(_) => {
                        if runner.verify_staging_file_parent(&staging_file).is_ok() {
                            let _ = tokio::fs::remove_file(&staging_file).await;
                        }
                        let _ = tokio::fs::remove_file(&verified_file).await;
                    }
                }
            }
            have.push(None);
        }
        if have.iter().all(Option::is_some) {
            let paths = have
                .into_iter()
                .map(|opt| opt.expect("上面已核对全部存在").0)
                .collect();
            return Ok((runner, paths, None));
        }

        let done_sum: u64 = have.iter().flatten().map(|(_, sz)| *sz).sum();
        base.saved_bytes.fetch_max(done_sum, Ordering::Relaxed);

        let (mut info, mut proxy) = self.resolve_web(base, &mut runner).await?;
        // 启动下载前先对所有未完成轨统一核对 FormatKey 仍然匹配，避免下载一半才发现另一轨规格已变
        for (idx, lane) in lanes.iter().enumerate() {
            if have[idx].is_none() {
                find(&info, lane.key)?;
            }
        }

        let mut received = 0;
        for (index, lane) in lanes.iter().enumerate() {
            if have[index].is_some() {
                continue;
            }
            let mut relinks = 0;
            let (ready_path, ready_size) = loop {
                let format = find(&info, lane.key)?;
                // 交回插件的那一路由它重新解析后自己等
                if let Some(until) = format
                    .available_at
                    .filter(|_| route(format) != Route::Plugin)
                {
                    self.web_progress(base.id, WebProgress::Waiting { until });
                    wait_until(until, base.cancel).await?;
                }
                // 已下完的按文件、没下完的按这次的格式给的大小
                let total = lanes
                    .iter()
                    .zip(&have)
                    .map(|(lane, ready)| {
                        ready.as_ref().map(|(_, size)| *size).or_else(|| {
                            info.find(lane.key)
                                .and_then(|format| format.size)
                                .map(|size| size.bytes)
                        })
                    })
                    .sum::<Option<u64>>();
                let at = Position {
                    part: index,
                    parts: lanes.len(),
                    done: have.iter().flatten().map(|(_, sz)| *sz).sum(),
                    total,
                    received,
                };
                let ctx = Ctx {
                    runner: &runner,
                    proxy: &proxy,
                    ..base
                };
                match self.fetch_part(ctx, at, lane, &info, format).await {
                    Ok((path, bytes, read)) => {
                        received += read;
                        break (path, bytes);
                    }
                    Err(Stop::Failed(failure)) if relinkable(failure.kind) => {
                        if relinks == RELINKS {
                            return Err(Stop::failed(
                                FailureKind::WebDenied,
                                format!("更换 {RELINKS} 次下载地址后仍被拒绝：{}", failure.message),
                            ));
                        }
                        relinks += 1;
                        (info, proxy) = self.resolve_web(base, &mut runner).await?;
                    }
                    Err(stop) => return Err(stop),
                }
            };
            have[index] = Some((ready_path, ready_size));
            let now_done: u64 = have.iter().flatten().map(|(_, sz)| *sz).sum();
            base.saved_bytes.store(now_done, Ordering::Relaxed);
        }
        let paths = have
            .into_iter()
            .map(|opt| opt.expect("所有分轨均已就绪").0)
            .collect();
        Ok((runner, paths, Some((info, proxy))))
    }

    /// 拉取并纯 Rust 校验所有选中的网页文本字幕（优先复用 `work_dir` 中已核验的缓存文件，零冗余重下）。
    async fn fetch_web_subtitles(
        self: &Arc<Self>,
        base: Ctx<'_>,
        mut resolved: Option<(Media, Proxy)>,
    ) -> Result<Vec<ReadyWebSubtitle>, Stop> {
        let mut runner = base.runner.clone();
        let mut ready = Vec::with_capacity(base.spec.subtitles.len());
        for (idx, wanted) in base.spec.subtitles.iter().enumerate() {
            if base.cancel.is_cancelled() {
                return Err(Stop::Paused);
            }
            if let Some(cached) = find_cached_web_subtitle(base.work_dir, idx, wanted).await? {
                ready.push(cached);
                continue;
            }
            if resolved.is_none() {
                resolved = Some(self.resolve_web(base, &mut runner).await?);
            }
            let mut relinks = 0usize;
            let fetched = loop {
                let (media, effective_proxy) = resolved.as_ref().expect("上方已确保解析就绪");
                let track = match_web_subtitle(&media.subtitles, wanted).ok_or_else(|| {
                    Stop::failed(
                        FailureKind::WebChanged,
                        format!(
                            "网站未提供所选的字幕（{}），请重试；仍然失败时请放弃后重新粘贴",
                            wanted.name.as_deref().unwrap_or(&wanted.language)
                        ),
                    )
                })?;
                match self
                    .fetch_one_web_subtitle(base, idx, wanted, track, effective_proxy)
                    .await
                {
                    Ok(item) => break item,
                    Err(Stop::Failed(failure)) if relinkable(failure.kind) && relinks < RELINKS => {
                        relinks += 1;
                        resolved = Some(self.resolve_web(base, &mut runner).await?);
                    }
                    Err(stop) => return Err(stop),
                }
            };
            ready.push(fetched);
        }
        Ok(ready)
    }

    async fn fetch_one_web_subtitle(
        &self,
        base: Ctx<'_>,
        idx: usize,
        wanted: &WebSubtitleSpec,
        track: &SubtitleTrack,
        effective_proxy: &Proxy,
    ) -> Result<ReadyWebSubtitle, Stop> {
        let url = Url::parse(&track.url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .ok_or_else(|| {
                Stop::failed(FailureKind::Malformed, "字幕地址不是有效的 HTTP(S) 链接")
            })?;
        let mut source = Source::new(url.clone());
        source.http.proxy = effective_proxy.clone();
        source.http.headers = track
            .headers
            .iter()
            .filter(|(name, value)| {
                !is_forbidden_core_header(name)
                    && !name.eq_ignore_ascii_case("cookie")
                    && !name.eq_ignore_ascii_case("cookie2")
                    && hs_m3u8_core::check_option_header(name, value).is_ok()
            })
            .cloned()
            .collect();
        if let Some(cookie) = track.cookie.as_ref().filter(|c| !c.is_empty())
            && let Some(host) = url.host_str()
        {
            source.http.cookies = Some(Arc::new(ScopedSubtitleCookies {
                host: host.to_owned(),
                secure: url.scheme() == "https",
                header: cookie.clone(),
            }));
        }
        let fetched = tokio::select! {
            () = base.cancel.cancelled() => return Err(Stop::Paused),
            res = self.engine.fetch(&source, MAX_WEB_SUBTITLE_BYTES) => {
                res.map_err(|error| Stop::core(&error))?
            }
        };
        let ext = track.ext.as_str();
        let part_path = base.work_dir.join(format!("sub-{idx}.{ext}.part"));
        let final_path = base.work_dir.join(format!("sub-{idx}.{ext}"));
        tokio::fs::write(&part_path, &fetched.body)
            .await
            .map_err(|error| Stop::disk(&part_path, &error))?;
        let part_for_parse = part_path.clone();
        let parsed = tokio::task::spawn_blocking(move || {
            solen_toolbox::parse_subtitle_file(&part_for_parse)
        })
        .await
        .map_err(|error| Stop::failed(FailureKind::Unrecoverable, error.to_string()))?;
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(Stop::failed(
                    FailureKind::Integrity,
                    format!(
                        "字幕（{}）内容无效：{error}",
                        wanted.name.as_deref().unwrap_or(&wanted.language)
                    ),
                ));
            }
        };
        tokio::fs::rename(&part_path, &final_path)
            .await
            .map_err(|error| Stop::disk(&final_path, &error))?;
        Ok(ReadyWebSubtitle {
            spec: wanted.clone(),
            path: final_path,
            cues: parsed.cues.len(),
            format: parsed.format,
        })
    }

    /// 下一路 `lane`（这次解析的结果 `media` 里认出的格式为 `format`），返回 `(已核验成品路径, 文件大小, 本次网络读取字节)`。
    async fn fetch_part(
        &self,
        ctx: Ctx<'_>,
        at: Position,
        lane: &Lane<'_>,
        media: &Media,
        format: &Format,
    ) -> Result<(PathBuf, u64, u64), Stop> {
        let reporter = Reporter {
            events: self.events.clone(),
            id: ctx.id,
            at,
            saved_bytes: ctx.saved_bytes.clone(),
        };
        match route(format) {
            Route::Unsupported(reason) => Err(Stop::failed(
                FailureKind::Unsupported,
                format!("格式 {} {reason}", format.id),
            )),
            Route::Plugin => self.fetch_part_by_plugin(ctx, reporter, lane, media).await,
            Route::Own => {
                if let Some(manifest_raw) = crate::web::own_dash_manifest(format) {
                    match self
                        .try_fetch_dash_own(ctx, reporter.clone(), lane, format, manifest_raw)
                        .await
                    {
                        Ok(done) => return Ok(done),
                        Err(DashFallback::ToPlugin)
                            if format.download == solen_plugin::DownloadBy::Plugin =>
                        {
                            return self.fetch_part_by_plugin(ctx, reporter, lane, media).await;
                        }
                        Err(DashFallback::ToPlugin) => {
                            return Err(Stop::failed(
                                FailureKind::Unsupported,
                                format!("格式 {} 的 DASH 清单暂无法由引擎直接下载", format.id),
                            ));
                        }
                        Err(DashFallback::Stop(stop)) => return Err(stop),
                    }
                }
                let work_file = lane.file(ctx.work_dir);
                let url = Url::parse(&format.url).map_err(|error| {
                    Stop::failed(
                        FailureKind::WebExtract,
                        format!("格式 {} 的地址认不出：{error}", format.id),
                    )
                })?;
                let mut source = Source::new(url);
                source.http.headers.clone_from(&format.headers);
                if let Some(cookie) = &format.cookie {
                    source
                        .http
                        .headers
                        .push(("Cookie".to_owned(), cookie.clone()));
                }
                source.http.proxy = ctx.proxy.clone();
                let part_dir = ctx.work_dir.join(format!("{}.hsdl", lane.role));
                let net_read = if format.protocol == Protocol::Hls {
                    if !format.hooks.is_empty() {
                        self.plugins
                            .ensure_runtimes()
                            .await
                            .map_err(|error| Stop::plugin(&error))?;
                    }
                    let hook_guard =
                        super::hooks::HlsHookGuard::build(super::hooks::HookBuildContext {
                            page_url: &ctx.request.url,
                            proxy: ctx.proxy,
                            format,
                            runner: ctx.runner,
                            task_id: ctx.id,
                            account_id: ctx.account_id,
                            role: lane.role,
                            runtime: self.runtime.clone(),
                            parent_cancel: ctx.cancel,
                        })
                        .await
                        .map_err(|error| Stop::plugin(&error))?;
                    if let Some(guard) = &hook_guard {
                        source.hooks = guard.hooks.clone();
                    }
                    let mut output = OutputOptions::new(Target::File(MergedFile {
                        path: work_file.clone(),
                        container: ctx.spec.container.mux(),
                    }));
                    output.work_dir = Some(part_dir);
                    let mut request = JobRequest::new(source, output);
                    // 仅在从混流格式无损提取原音轨时置 audio_only；原本就是纯音频的 HLS 格式保持 false，
                    // 确保升级前已写盘（audio_only = false）的纯音频 HLS 路可直接续传而不触发 TracksMismatch。
                    request.audio_only = lane.streams == Streams::Audio && format.video.maybe();
                    request.live = None;
                    request.speed_limit = *ctx.speed_limit.borrow();
                    let fetched = self.fetch_hls(request, ctx, reporter).await;
                    if let Some(guard) = hook_guard {
                        guard.close().await;
                    }
                    fetched?
                } else {
                    let mut output = FileOutputOptions::new(work_file.clone());
                    output.work_dir = Some(part_dir);
                    let mut request = FileRequest::new(source, output);
                    request.chunk_size = format.chunk_size.and_then(NonZeroU64::new);
                    self.fetch_file(
                        request,
                        WebExec {
                            id: ctx.id,
                            proxy: ctx.proxy,
                            speed_limit: ctx.speed_limit,
                            saved_bytes: ctx.saved_bytes,
                            cancel: ctx.cancel,
                            leftovers: ctx.leftovers,
                        },
                        reporter,
                    )
                    .await?
                };
                let bytes = size_of(&work_file).await?;
                Ok((work_file, bytes, net_read))
            }
        }
    }

    /// 交由插件 `download` 操作下载单路，完成沙盒 staging -> verified 提权与校验。
    async fn fetch_part_by_plugin(
        &self,
        ctx: Ctx<'_>,
        reporter: Reporter,
        lane: &Lane<'_>,
        media: &Media,
    ) -> Result<(PathBuf, u64, u64), Stop> {
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(|error| Stop::plugin(&error))?;
        let staging_dir = ctx.runner.slot_staging_task_dir(ctx.account_id, ctx.id.0);
        let staging_file = lane.file(&staging_dir);
        let verified_file = lane.file(ctx.verified_dir);
        let read = Mutex::new(None::<(u64, u64)>);
        let current_limit = *ctx.speed_limit.borrow();
        let mut request = ctx.request.for_download(media);
        request.speed_limit = current_limit.map(NonZeroU64::get);
        request.task_id = Some(ctx.id.0);

        let downloaded = if ctx.runner.is_multiplex() {
            let proxy_url = super::resolve::proxy_url_for(ctx.proxy, &request.url)
                .map_err(|err| Stop::plugin(&err))?;
            let _guard = self.speed.enter_multiplex_plugin(
                ctx.id,
                ctx.spec.plugin.clone(),
                ctx.runner.business_slot_key_for(ctx.account_id),
                current_limit,
            );
            if let Some((_, ref snapshot)) = self
                .speed
                .update_multiplex_task_limit(ctx.id, current_limit)
            {
                ctx.runner.update_control(None, None, Some(snapshot)).await;
            }
            let speed_mgr = self.speed.clone();
            ctx.runner
                .download(
                    &request,
                    lane.key,
                    &staging_file,
                    proxy_url.as_ref(),
                    &|bytes, _total| {
                        let mut read = lock(&read);
                        let (start, prev) = *read.get_or_insert((bytes, bytes));
                        let delta = bytes.saturating_sub(prev);
                        *read = Some((start, bytes));
                        speed_mgr.record_multiplex_plugin_bytes(delta);
                        reporter.send(bytes, bytes.saturating_sub(start));
                    },
                    ctx.cancel,
                )
                .await
        } else {
            let task_limit = solen_relay::SpeedLimit::new(current_limit);
            let relay = self
                .speed
                .start_plugin_relay(ctx.proxy, task_limit.clone())
                .map_err(|reason| Stop::failed(FailureKind::Other, reason))?;
            let mut speed_rx = ctx.speed_limit.clone();
            let sync_cancel = CancellationToken::new();
            let sync_done = sync_cancel.clone();
            let sync_limit = task_limit.clone();
            let sync_task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = sync_done.cancelled() => break,
                        changed = speed_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            sync_limit.set(*speed_rx.borrow_and_update());
                        }
                    }
                }
            });
            let res = ctx
                .runner
                .download(
                    &request,
                    lane.key,
                    &staging_file,
                    Some(relay.proxy_url()),
                    &|bytes, _total| {
                        let mut read = lock(&read);
                        let (start, _) = *read.get_or_insert((bytes, bytes));
                        *read = Some((start, bytes));
                        reporter.send(bytes, bytes.saturating_sub(start));
                    },
                    ctx.cancel,
                )
                .await;
            sync_cancel.cancel();
            let _ = sync_task.await;
            drop(relay);
            res
        };

        downloaded.map_err(|error| {
            if let PluginError::Broken(reason) = &error {
                self.plugin_broken(&ctx.spec.plugin, ctx.runner, reason.clone());
            }
            self.map_web_plugin_error(ctx.spec, ctx.account_id, error)
        })?;

        // 先同卷移出子进程沙盒白名单至宿主私有 verified/，并在同一已打开句柄上校验普通文件、nlink == 1 与大小；
        // 常驻 multiplex 子进程跨请求存活，通过已打开干净句柄流式写出全新宿主私有 inode，彻底切断子进程未关闭可写 fd/mmap。
        tokio::fs::create_dir_all(ctx.verified_dir)
            .await
            .map_err(|err| Stop::disk(ctx.verified_dir, &err))?;
        if let Some(verified_root) = ctx.verified_dir.parent() {
            solen_plugin::restrict_path_to_current_user(verified_root)
                .map_err(|err| Stop::disk(verified_root, &err))?;
        }
        solen_plugin::restrict_path_to_current_user(ctx.verified_dir)
            .map_err(|err| Stop::disk(ctx.verified_dir, &err))?;
        let verified_size = promote_and_verify_staged_track(
            ctx.runner,
            &staging_file,
            &verified_file,
            lane.key.size,
            ctx.runner.is_multiplex(),
        )
        .await
        .map_err(|reason| Stop::failed(FailureKind::Integrity, reason))?;
        let _ = tokio::fs::remove_dir(&staging_dir).await;
        let read = *lock(&read);
        let net_read = read.map_or(0, |(start, now)| now.saturating_sub(start));
        Ok((verified_file, verified_size, net_read))
    }

    /// 尝试经由宿主 Rust `hs-m3u8` 引擎高速并发接管非 DRM DASH 清单中的对应单轨。
    ///
    /// 跨源头/Cookie 严格隔离：仅向同源清单发送 `Authorization`，`Cookie` 优先使用插件按清单地址独立提取的
    /// `manifest_cookie`；当 MPD 存在 DRM、缺分片索引、不兼容封装或找不到匹配 Representation 时，返回
    /// [`DashFallback::ToPlugin`] 供上层无缝回退至原插件链路，绝不静默丢轨或损坏输出。
    async fn try_fetch_dash_own(
        &self,
        ctx: Ctx<'_>,
        reporter: Reporter,
        lane: &Lane<'_>,
        format: &Format,
        manifest_raw: &str,
    ) -> Result<(PathBuf, u64, u64), DashFallback> {
        let manifest_url = Url::parse(manifest_raw).map_err(|_| DashFallback::ToPlugin)?;
        if !matches!(manifest_url.scheme(), "http" | "https") {
            return Err(DashFallback::ToPlugin);
        }
        let same_origin = Url::parse(&format.url).ok().is_some_and(|media_url| {
            crate::batch::http_origin_key(&media_url)
                == crate::batch::http_origin_key(&manifest_url)
        });
        let can_fallback_plugin = format.download == solen_plugin::DownloadBy::Plugin;
        let part_dir = ctx.work_dir.join(format!("{}.hsdl", lane.role));
        let work_file = lane.file(ctx.work_dir);

        let mut source = Source::new(manifest_url);
        source.http.headers = format
            .headers
            .iter()
            .filter(|(name, _)| {
                // 剥离 hs-m3u8-core 禁止的逐跳/编码协商头（防止插件默认 Accept-Encoding 等触发 InvalidInput）
                if is_forbidden_core_header(name) {
                    return false;
                }
                if name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("cookie2") {
                    return false;
                }
                if !same_origin && crate::browser::is_sensitive_header_name(name) {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        if let Some(cookie) = &format.manifest_cookie {
            source
                .http
                .headers
                .push(("Cookie".to_owned(), cookie.clone()));
        } else if same_origin && let Some(cookie) = &format.cookie {
            source
                .http
                .headers
                .push(("Cookie".to_owned(), cookie.clone()));
        }
        source.http.proxy = ctx.proxy.clone();

        // 先只读 MPD 清单定位对应 Representation（不拉分片），遇到 DRM / 不支持 / 找不到目标轨时零浪费回退插件链路
        let listed = tokio::select! {
            () = ctx.cancel.cancelled() => return Err(DashFallback::Stop(Stop::Paused)),
            res = self.engine.list_tracks(&source) => res,
        };
        let master = match listed {
            Ok(Some(master)) => master,
            Ok(None) => {
                if can_fallback_plugin {
                    cleanup_dash_fallback(&part_dir, &work_file).await;
                }
                return Err(DashFallback::ToPlugin);
            }
            Err(error)
                if dash_should_fallback_to_plugin(&error)
                    || (can_fallback_plugin
                        && (matches!(error, hs_m3u8_core::Error::InvalidInput(_))
                            || is_dash_auth_denied(&error))) =>
            {
                if can_fallback_plugin {
                    cleanup_dash_fallback(&part_dir, &work_file).await;
                }
                return Err(DashFallback::ToPlugin);
            }
            Err(error) => return Err(DashFallback::Stop(Stop::core(&error))),
        };

        let Some((preference, audio_only)) = dash_track_preference(&master, lane, format) else {
            if can_fallback_plugin {
                cleanup_dash_fallback(&part_dir, &work_file).await;
            }
            return Err(DashFallback::ToPlugin);
        };
        source.preference = preference;

        let mut output = OutputOptions::new(Target::File(MergedFile {
            path: work_file.clone(),
            container: ctx.spec.container.mux(),
        }));
        output.work_dir = Some(part_dir.clone());
        let mut request = JobRequest::new(source, output);
        request.audio_only = audio_only;
        request.live = None;
        request.speed_limit = *ctx.speed_limit.borrow();

        match self.fetch_hls_raw(request, ctx, reporter).await {
            Ok(net_read) => {
                let bytes = size_of(&work_file).await.map_err(DashFallback::Stop)?;
                Ok((work_file, bytes, net_read))
            }
            Err(error)
                if !can_fallback_plugin
                    && matches!(
                        error,
                        hs_m3u8_core::Error::Unsupported(hs_m3u8_core::Unsupported::Merge(_))
                    ) =>
            {
                // Auto 路线遇容器不支持（如 MP4 不收该编码）须保留已下分片并按 web 归类为 Mp4Unsupported，支持零重下改存 MKV
                Err(DashFallback::Stop(Stop::core(&error)))
            }
            Err(error)
                if dash_should_fallback_to_plugin(&error)
                    || (can_fallback_plugin
                        && (matches!(error, hs_m3u8_core::Error::InvalidInput(_))
                            || (!same_origin && is_dash_auth_denied(&error)))) =>
            {
                if can_fallback_plugin {
                    cleanup_dash_fallback(&part_dir, &work_file).await;
                }
                Err(DashFallback::ToPlugin)
            }
            Err(error) => {
                if let Some(PluginError::Broken(reason)) = super::hooks::plugin_hook_error(&error) {
                    self.plugin_broken(&ctx.spec.plugin, ctx.runner, reason.clone());
                }
                Err(DashFallback::Stop(Stop::core(&error)))
            }
        }
    }

    /// 文件引擎下一路（每个请求至多取格式给的字节，YouTube 的 10 MiB）。
    async fn fetch_file(
        &self,
        request: FileRequest,
        ctx: WebExec<'_>,
        reporter: Reporter,
    ) -> Result<u64, Stop> {
        let part_dir = request
            .output
            .work_dir
            .clone()
            .expect("网页视频分轨总有独立任务目录");
        let ticket = lock(&self.verified_file_resumes).remove(&(ctx.id, part_dir.clone()));
        let (job, verified_tier) = crate::file::preflight_and_start_file(
            &self.engine,
            request,
            &part_dir,
            crate::file::PreflightOptions {
                expect_non_html: true,
                verify_ctx: crate::file::VerifyContext::default(),
                ticket: ticket.as_ref(),
                scoped_cookies: None,
            },
            || self.speed.enter_relay(),
            ctx.speed_limit,
            ctx.cancel,
        )
        .await
        .map_err(|error| Stop::core(&error))?;
        if verified_tier == Some(crate::file::VerifyTier::SampledWeak) {
            self.events.send(Event::WeakResumeVerified { id: ctx.id });
        }
        let _core_web = self.speed.enter_core_web();
        let control = job.control();
        let finished = CancellationToken::new();
        let speed = self.speed.clone();
        let mut last_received = 0u64;
        let forwarding = tokio::spawn(throttled(
            control.progress(),
            finished.clone(),
            move |progress: hs_m3u8_core::FileProgress| {
                let delta = progress.received.saturating_sub(last_received);
                last_received = progress.received;
                speed.record_core_bytes(delta);
                reporter.send(progress.bytes, progress.received);
            },
        ));
        let mut speed_rx = ctx.speed_limit.clone();
        let waiting = job.wait();
        tokio::pin!(waiting);
        let result = loop {
            tokio::select! {
                result = &mut waiting => break result,
                Ok(()) = speed_rx.changed() => {
                    control.set_speed_limit(*speed_rx.borrow_and_update());
                }
                () = ctx.cancel.cancelled() => {
                    control.cancel();
                    break waiting.await;
                }
            }
        };
        finished.cancel();
        forwarding
            .await
            .expect("转发进度的任务不会 panic，运行时关闭时本任务也一起丢弃");
        let received = control.progress().borrow().received;
        match result {
            Ok(output) => {
                lock(ctx.leftovers).extend(output.leftovers);
                Ok(received)
            }
            Err(error) => Err(Stop::core(&error)),
        }
    }

    /// HLS / DASH 点播的一路，返回原始核心错误以便 DASH 接管路径按需回退插件。
    async fn fetch_hls_raw(
        &self,
        request: JobRequest,
        ctx: Ctx<'_>,
        reporter: Reporter,
    ) -> Result<u64, hs_m3u8_core::Error> {
        let job = self.engine.start(request)?;
        let _core_web = self.speed.enter_core_web();
        let control = job.control();
        let finished = CancellationToken::new();
        let speed = self.speed.clone();
        let mut last_received = 0u64;
        let forwarding = tokio::spawn(throttled(
            control.progress(),
            finished.clone(),
            move |progress: hs_m3u8_core::Progress| {
                let delta = progress.received.saturating_sub(last_received);
                last_received = progress.received;
                speed.record_core_bytes(delta);
                reporter.send(progress.bytes, progress.received);
            },
        ));
        let mut speed_rx = ctx.speed_limit.clone();
        let waiting = job.wait();
        tokio::pin!(waiting);
        let result = loop {
            tokio::select! {
                result = &mut waiting => break result,
                Ok(()) = speed_rx.changed() => {
                    control.set_speed_limit(*speed_rx.borrow_and_update());
                }
                () = ctx.cancel.cancelled() => {
                    control.cancel();
                    break waiting.await;
                }
            }
        };
        finished.cancel();
        forwarding
            .await
            .expect("转发进度的任务不会 panic，运行时关闭时本任务也一起丢弃");
        let received = control.progress().borrow().received;
        match result {
            Ok(output) => {
                self.events.report_output(ctx.id, &output);
                lock(ctx.leftovers).extend(output.leftovers);
                Ok(received)
            }
            Err(error) => Err(error),
        }
    }

    /// HLS 点播的一路，回调在任务结束后关闭。
    async fn fetch_hls(
        &self,
        request: JobRequest,
        ctx: Ctx<'_>,
        reporter: Reporter,
    ) -> Result<u64, Stop> {
        match self.fetch_hls_raw(request, ctx, reporter).await {
            Ok(received) => Ok(received),
            Err(error) => {
                if let Some(PluginError::Broken(reason)) = super::hooks::plugin_hook_error(&error) {
                    self.plugin_broken(&ctx.spec.plugin, ctx.runner, reason.clone());
                }
                Err(Stop::core(&error))
            }
        }
    }

    /// 把各路下完的 `files` 合并（一路时转封装或无损提取音频）成任务目录里的 `merged`，返回画面的宽高（没有视频时为 None）
    /// 与时长。合并进度至多每 [`PROGRESS_INTERVAL`] 报一次。
    async fn merge(
        &self,
        task: &Task,
        cancel: &CancellationToken,
        lanes: &[Lane<'_>],
        files: &[PathBuf],
        merged: &Path,
    ) -> Result<
        (
            Option<(u32, u32)>,
            Option<Duration>,
            hs_m3u8_core::remux::MediaReport,
        ),
        Stop,
    > {
        let mut total = 0;
        for file in files {
            total += size_of(file).await?;
        }
        let container = task.spec.web().expect("合并网页视频").container.mux();
        let run_merge = |streams: &[Streams]| {
            let (events, id) = (self.events.clone(), task.id);
            let written = Mutex::new((0u64, None::<Instant>));
            let progress = WriteProgress::new(move |amount| {
                let mut written = lock(&written);
                written.0 += amount;
                let now = Instant::now();
                if written.1.is_some_and(|last| now - last < PROGRESS_INTERVAL) {
                    return;
                }
                written.1 = Some(now);
                events.send(Event::WebProgress {
                    id,
                    progress: Box::new(WebProgress::Merging {
                        written: written.0,
                        total,
                    }),
                });
            });
            let inputs = streams
                .iter()
                .zip(files)
                .map(|(streams, file)| FileInput {
                    path: file.clone(),
                    streams: streams.clone(),
                })
                .collect();
            // 核心合并完会取消传给它的令牌：给它子令牌，任务自己的不受影响。失败或取消时核心删掉它写的临时文件，`merged`
            // 要么是完整的、要么不在
            hs_m3u8_core::merge_files(
                inputs,
                merged.to_path_buf(),
                container,
                None,
                cancel.child_token(),
                progress,
            )
        };
        let initial_streams: Vec<Streams> = lanes.iter().map(|lane| lane.streams.clone()).collect();
        let merge_result = match run_merge(&initial_streams).await {
            // 单路视频（非「只要音频」）在探测后确认无音频流（如 Track::Unknown 或上游元数据不准的无声视频）时，
            // 仅封装视频流；`open_file` 先检查视频流再检查音频流，报此错时已确认输入 0 含有视频流。
            Err(error)
                if initial_streams.as_slice() == [Streams::All]
                    && is_missing_first_audio(&error) =>
            {
                run_merge(&[Streams::Video]).await
            }
            other => other,
        };
        let report = match merge_result {
            Ok(report) => report,
            Err(error) => {
                if initial_streams.as_slice() == [Streams::Audio] && is_missing_first_audio(&error)
                {
                    return Err(Stop::failed(
                        FailureKind::Unrecoverable,
                        "所选来源中没有音频流，无法提取音频",
                    ));
                }
                let Some(index) = broken_input(&error) else {
                    return Err(Stop::core(&error));
                };
                // 这一路下坏了（截断、内容损坏）：删掉，继续时只重下它；重下过一次仍读不出的是网站上的就坏了，再下也一样
                let redone = task
                    .work_dir
                    .as_ref()
                    .expect("合并时已有任务目录")
                    .join(format!("{}.{REDONE}", lanes[index].role));
                if exists(&redone).await? {
                    return Err(Stop::failed(
                        FailureKind::Unrecoverable,
                        format!(
                            "{}那一路重下过一次仍读不出，网站上的内容就是坏的：{error}",
                            lanes[index].label()
                        ),
                    ));
                }
                // 先删后记：删不掉时下次还是同一份文件，不算重下过
                remove(&files[index]).await?;
                tokio::fs::write(&redone, b"")
                    .await
                    .map_err(|error| Stop::disk(&redone, &error))?;
                return Err(Stop::failed(
                    FailureKind::Integrity,
                    format!(
                        "{}那一路下坏了，已删掉，继续时重下：{error}",
                        lanes[index].label()
                    ),
                ));
            }
        };
        self.events.report_unused(task.id, &report);
        let video = report.streams.iter().find_map(|stream| match stream.shape {
            hs_m3u8_core::remux::Shape::Video { width, height, .. } => {
                Some(((width, height), stream.duration))
            }
            hs_m3u8_core::remux::Shape::Audio { .. }
            | hs_m3u8_core::remux::Shape::Subtitle { .. } => None,
        });
        let audio_duration = report.streams.iter().find_map(|stream| match stream.shape {
            hs_m3u8_core::remux::Shape::Audio { .. } => Some(stream.duration),
            hs_m3u8_core::remux::Shape::Video { .. }
            | hs_m3u8_core::remux::Shape::Subtitle { .. } => None,
        });
        let resolution = video.map(|(size, _)| size).filter(|&(w, h)| w > 0 && h > 0);
        let duration = video
            .map(|(_, d)| d)
            .or(audio_duration)
            .filter(|d| !d.is_zero());
        Ok((resolution, duration, report))
    }

    fn web_progress(&self, id: TaskId, progress: WebProgress) {
        self.events.send(Event::WebProgress {
            id,
            progress: Box::new(progress),
        });
    }

    fn web_media_summary(
        spec: &WebSpec,
        output_path: &Path,
        report: Option<&hs_m3u8_core::remux::MediaReport>,
        ready_subs: &[ReadyWebSubtitle],
        sidecar_files: Vec<PathBuf>,
    ) -> crate::MediaSummary {
        let audio_only = spec.video.is_none();
        let container = match spec.container {
            Container::Mp4 => Some(if audio_only { "M4A" } else { "MP4" }.to_owned()),
            Container::Matroska => Some(if audio_only { "MKA" } else { "MKV" }.to_owned()),
            Container::Original => output_path
                .extension()
                .and_then(|ext| ext.to_str())
                .filter(|ext| !ext.is_empty())
                .map(|ext| ext.to_ascii_uppercase()),
        };
        let (video, audio, unpreserved) = match report {
            Some(report) => {
                let video = report
                    .streams
                    .iter()
                    .find_map(|stream| match stream.shape {
                        hs_m3u8_core::remux::Shape::Video {
                            codec,
                            width,
                            height,
                            ..
                        } => Some(crate::TrackOutcome::Present {
                            codec: codec.to_owned(),
                            width: (width > 0).then_some(width),
                            height: (height > 0).then_some(height),
                            sample_rate: None,
                            channels: None,
                            language: None,
                        }),
                        _ => None,
                    })
                    .unwrap_or(crate::TrackOutcome::Absent);
                let audio = report
                    .streams
                    .iter()
                    .find_map(|stream| match stream.shape {
                        hs_m3u8_core::remux::Shape::Audio {
                            codec,
                            sample_rate,
                            channels,
                        } => Some(crate::TrackOutcome::Present {
                            codec: codec.to_owned(),
                            width: None,
                            height: None,
                            sample_rate: (sample_rate > 0).then_some(sample_rate),
                            channels: (channels > 0).then_some(channels),
                            language: None,
                        }),
                        _ => None,
                    })
                    .unwrap_or(crate::TrackOutcome::Absent);
                let unpreserved = super::unused_items_from(report);
                (video, audio, unpreserved)
            }
            None => {
                let video = if spec.video.is_some() {
                    crate::TrackOutcome::Unknown
                } else {
                    crate::TrackOutcome::Absent
                };
                // 单路原格式直存（Container::Original）时音频可能内嵌在视频文件中，未经解复用无法断定，标为 Unknown
                let audio = if spec.audio.is_some()
                    || (spec.video.is_some() && spec.container == Container::Original)
                {
                    crate::TrackOutcome::Unknown
                } else {
                    crate::TrackOutcome::Absent
                };
                (video, audio, Vec::new())
            }
        };
        let embedded = !ready_subs.is_empty()
            && matches!(
                spec.subtitle_delivery,
                SubtitleDelivery::Embed | SubtitleDelivery::Both
            );
        let sidecar = !sidecar_files.is_empty();
        let is_mkv_output = spec.container == Container::Matroska
            || (spec.container == Container::Original
                && output_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("mkv")));
        let subtitle_tracks: Vec<crate::SubtitleOutcome> = ready_subs
            .iter()
            .enumerate()
            .map(|(idx, sub)| {
                let embedded_codec = embedded.then(|| {
                    if is_mkv_output {
                        if sub.format == solen_toolbox::subtitles::SubtitleFormat::Ass {
                            "ass".to_owned()
                        } else {
                            "subrip".to_owned()
                        }
                    } else {
                        "mov_text".to_owned()
                    }
                });
                let sidecar_format =
                    (sidecar && idx < sidecar_files.len()).then(|| "srt".to_owned());
                crate::SubtitleOutcome::Produced {
                    embedded_codec,
                    sidecar_format,
                    language: Some(sub.spec.language.clone()),
                    cues: Some(sub.cues),
                }
            })
            .collect();
        let subtitle = subtitle_tracks
            .first()
            .cloned()
            .unwrap_or(crate::SubtitleOutcome::None);
        crate::MediaSummary {
            container,
            video,
            audio: audio.clone(),
            audio_tracks: if matches!(audio, crate::TrackOutcome::Present { .. }) {
                vec![audio]
            } else {
                Vec::new()
            },
            subtitle,
            subtitle_tracks,
            clip: None,
            unpreserved,
            live_tails: Vec::new(),
            live_segments: Vec::new(),
            sidecar_files,
        }
    }

    /// 清理网页任务在插件宿主私有 `verified/` 与沙盒 `staging/` 中关联的每任务目录。
    pub(super) async fn clean_web_plugin_artifacts(
        &self,
        plugin: &str,
        account_id: Option<&str>,
        id: TaskId,
    ) {
        if plugin == WebSpec::PAGE_TRACKS {
            return;
        }
        let verified_dir = self.plugins.home().verified_task_dir(plugin, id.0);
        let _ = remove_work_dir(&verified_dir).await;
        if let Some(runner) = self.plugins.runner(plugin) {
            let staging = runner.slot_staging_task_dir(account_id, id.0);
            let _ = remove_work_dir(&staging).await;
        }
        let cache_root = self.plugins.home().cache_dir(plugin);
        let task_folder = format!("task-{}", id.0);
        let mut candidates = vec![
            cache_root.join("staging").join(&task_folder),
            cache_root
                .join("anonymous")
                .join("staging")
                .join(&task_folder),
        ];
        if let Some(acc) = account_id {
            candidates.push(
                cache_root
                    .join("accounts")
                    .join(solen_plugin::account_dir_key(acc))
                    .join("staging")
                    .join(&task_folder),
            );
        }
        for dir in candidates {
            let _ = remove_work_dir(&dir).await;
        }
    }

    /// 放弃网页视频任务的文件：先确认在途插件 I/O 已收尾，再删任务目录、`verified/task-<id>/`、`staging/task-<id>/`，
    /// 并对声明了 `cleanup` 的插件尽最大努力发起 5 秒缓存清理。删不掉时报 [`crate::Error::ContentLeft`]。
    pub(super) async fn discard_web(&self, task: &Task) -> Result<(), crate::Error> {
        let id = task.id;
        if let Some(spec) = task.spec.web().filter(|spec| !spec.page_tracks()) {
            self.plugins
                .home()
                .slot_gates()
                .wait_task_settled(&spec.plugin, id.0)
                .await;
            self.clean_web_plugin_artifacts(&spec.plugin, task.plugin_account.as_deref(), id)
                .await;
            if let Some(runner) = self.plugins.runner(&spec.plugin)
                && runner.plugin().manifest.ops.contains(&Op::Cleanup)
                && self.plugins.ensure_runtimes().await.is_ok()
            {
                for lane in lanes(spec) {
                    let _ = runner
                        .cleanup(
                            &task.spec.url,
                            task.plugin_account.as_deref(),
                            &spec.video_id,
                            &lane.key.id,
                            &CancellationToken::new(),
                        )
                        .await;
                }
            }
        }
        let Some(work_dir) = task.work_dir.as_deref() else {
            return Ok(());
        };
        remove_work_dir(work_dir)
            .await
            .map_err(|cause| crate::Error::ContentLeft {
                id,
                cause: Box::new(cause),
            })
    }
}

/// 将插件写出的 `staging_file` 原子移入宿主私有 `verified/` 目录并执行同句柄防逃逸与大小核验。
/// 当 `detach_open_fds` 为真（常驻 `multiplex` 模式）时，直接从该已核验句柄流式写出到全新宿主私有 inode `verified_file`
/// 并删除原 inode，防止存活的常驻子进程利用未关闭的可写文件描述符或 `mmap` 在核验后篡改合并输入或用户最终输出文件。
async fn promote_and_verify_staged_track(
    runner: &solen_plugin::Runner,
    staging_file: &Path,
    verified_file: &Path,
    expected_size: Option<u64>,
    detach_open_fds: bool,
) -> Result<u64, String> {
    static VERIFY_STAGE_NONCE: AtomicU64 = AtomicU64::new(1);

    // 在以宿主权限执行 rename 移走暂存文件前，先核验从插件 cache_dir 到暂存父目录的每一级分量均无符号链接或 NTFS Junction。
    runner.verify_staging_file_parent(staging_file)?;

    let parent = verified_file
        .parent()
        .ok_or_else(|| format!("核验路径缺少父目录：{}", verified_file.display()))?;
    let name = verified_file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("核验文件名无效：{}", verified_file.display()))?;
    let nonce = VERIFY_STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
    let incoming = parent.join(format!(".incoming-{nonce}-{name}"));
    let isolating = parent.join(format!(".isolating-{nonce}-{name}"));
    let _ = tokio::fs::remove_file(&incoming).await;
    tokio::fs::rename(staging_file, &incoming)
        .await
        .map_err(|err| format!("插件未写出成品文件 {}：{err}", staging_file.display()))?;

    let incoming_c = incoming.clone();
    let isolating_c = isolating.clone();
    let verified_c = verified_file.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<u64, String> {
        use std::io::{Read as _, Write as _};

        let result = (|| -> Result<u64, String> {
            let (mut src_file, actual_size) = solen_plugin::open_verified_regular_file(&incoming_c)
                .map_err(|err| format!("下载核验未通过（{}）：{err}", verified_c.display()))?;
            if let Some(expected) = expected_size
                && actual_size != expected
            {
                return Err(format!(
                    "下载文件字节长度不符（{}：实际 {actual_size} 字节，预期 {expected} 字节）",
                    verified_c.display()
                ));
            }
            if !detach_open_fds {
                drop(src_file);
                std::fs::rename(&incoming_c, &verified_c).map_err(|err| {
                    format!("移入核验成品 {} 失败：{err}", verified_c.display())
                })?;
                return Ok(actual_size);
            }

            let _ = std::fs::remove_file(&isolating_c);
            let mut dst = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&isolating_c)
                .map_err(|err| format!("创建宿主隔离临时文件 {} 失败：{err}", isolating_c.display()))?;
            let mut copied = 0u64;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = src_file
                    .read(&mut buf)
                    .map_err(|err| format!("读取暂存成品失败：{err}"))?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])
                    .map_err(|err| format!("写入宿主隔离临时文件失败：{err}"))?;
                copied = copied.saturating_add(n as u64);
                if copied > actual_size {
                    return Err(format!(
                        "下载文件在核验期间被并发改写（超出 {actual_size} 字节）"
                    ));
                }
            }
            if copied != actual_size {
                return Err(format!(
                    "下载文件在核验期间被并发截断（实际复制 {copied} 字节，预期 {actual_size} 字节）"
                ));
            }
            dst.sync_all()
                .map_err(|err| format!("刷新宿主隔离临时文件失败：{err}"))?;
            drop(dst);
            drop(src_file);
            std::fs::rename(&isolating_c, &verified_c).map_err(|err| {
                format!("原子落定宿主隔离成品 {} 失败：{err}", verified_c.display())
            })?;
            let _ = std::fs::remove_file(&incoming_c);
            Ok(actual_size)
        })();

        if result.is_err() {
            let _ = std::fs::remove_file(&incoming_c);
            let _ = std::fs::remove_file(&isolating_c);
        }
        result
    })
    .await
    .expect("核验与隔离复制阻塞任务不会 panic")
}

/// 在同一已打开文件句柄上校验 `verified/task-<id>/<name>` 为非符号链接普通文件、`nlink == 1` 且与 `expected_size`（若有）精确相等。
async fn verified_size(path: &Path) -> std::io::Result<u64> {
    let checked = path.to_path_buf();
    tokio::task::spawn_blocking(move || solen_plugin::open_verified_regular_file(&checked))
        .await
        .expect("句柄级核验阻塞任务不会 panic")
        .map(|(_, len)| len)
}

/// 只有独占普通文件且长度明确不符时才删除重下，不能把读写失败当成缓存未命中。
async fn page_track_size(path: &Path, expected: Option<u64>) -> Result<Option<u64>, Stop> {
    match verified_size(path).await {
        Ok(size) if size == 0 || expected.is_some_and(|n| n != size) => {
            remove(path).await?;
            Ok(None)
        }
        Ok(size) => Ok(Some(size)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Stop::disk(path, &error)),
    }
}

async fn verify_track_file(path: &Path, expected_size: Option<u64>) -> Result<u64, String> {
    let actual_size = verified_size(path)
        .await
        .map_err(|err| format!("下载核验未通过（{}）：{err}", path.display()))?;
    if let Some(expected) = expected_size
        && actual_size != expected
    {
        return Err(format!(
            "下载文件字节长度不符（{}：实际 {actual_size} 字节，预期 {expected} 字节）",
            path.display()
        ));
    }
    Ok(actual_size)
}

/// 统计宿主私有 `verified/task-<id>/` 内已通过句柄核验的完整分轨字节数（供账号退登时保留已核验轨进度使用）。
pub(super) async fn verified_task_bytes(spec: &WebSpec, verified_dir: &Path) -> u64 {
    let mut total = 0u64;
    for lane in lanes(spec) {
        let file = lane.file(verified_dir);
        if let Ok(bytes) = verify_track_file(&file, lane.key.size).await {
            total = total.saturating_add(bytes);
        }
    }
    total
}

/// 停着的网页视频任务 `spec` 在 `verified_dir`、`work_dir` 与 `staging_dir` 里已下的字节（若小于已持久化的 `fallback_saved_bytes` 则取后者）。
pub(super) async fn saved_web(
    engine: &hs_m3u8_core::Engine,
    spec: &WebSpec,
    work_dir: &Path,
    verified_dir: &Path,
    staging_dir: Option<&Path>,
    fallback_saved_bytes: u64,
) -> Result<u64, crate::Error> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |cause| crate::Error::Io {
            action: crate::IoAction::Read,
            path,
            cause,
        }
    };
    let size = |path: PathBuf| async move {
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(cause) => Err(io(&path)(cause)),
        }
    };
    let mut total = 0u64;
    for lane in lanes(spec) {
        let verified_file = lane.file(verified_dir);
        if let Some(bytes) = size(verified_file).await? {
            total += bytes;
            continue;
        }
        let file = lane.file(work_dir);
        if let Some(bytes) = size(file.clone()).await? {
            total += bytes;
            continue;
        }
        let part_dir = work_dir.join(format!("{}.hsdl", lane.role));
        let saved = match engine.inspect(&part_dir).await? {
            Some(hs_m3u8_core::Saved::File(saved)) => Some(saved.bytes),
            Some(hs_m3u8_core::Saved::Hls(saved)) => Some(saved.bytes),
            None => None,
        };
        if let Some(bytes) = saved {
            total += bytes;
            continue;
        }
        let mut work_part = file.into_os_string();
        work_part.push(".part");
        if let Some(bytes) = size(PathBuf::from(work_part)).await? {
            total += bytes;
            continue;
        }
        if let Some(staging) = staging_dir {
            let staging_file = lane.file(staging);
            if let Some(bytes) = size(staging_file.clone()).await? {
                total += bytes;
                continue;
            }
            let mut staging_part = staging_file.into_os_string();
            staging_part.push(".part");
            if let Some(bytes) = size(PathBuf::from(staging_part)).await? {
                total += bytes;
            }
        }
    }
    Ok(total.max(fallback_saved_bytes))
}

/// 删掉网页视频任务的任务目录 `work_dir`（没有时什么也不做）。
pub(super) async fn remove_work_dir(work_dir: &Path) -> Result<(), crate::Error> {
    match tokio::fs::remove_dir_all(work_dir).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(cause) => Err(crate::Error::Io {
            action: crate::IoAction::Delete,
            path: work_dir.to_path_buf(),
            cause,
        }),
    }
}

/// 发进度：一路的字节加上之前各路的。
#[derive(Clone)]
struct Reporter {
    events: super::Outbox,
    id: TaskId,
    at: Position,
    saved_bytes: Arc<AtomicU64>,
}

impl Reporter {
    fn send(&self, bytes: u64, received: u64) {
        let total_done = self.at.done + bytes;
        self.saved_bytes.store(total_done, Ordering::Relaxed);
        self.events.send(Event::WebProgress {
            id: self.id,
            progress: Box::new(WebProgress::Fetching {
                part: self.at.part,
                parts: self.at.parts,
                bytes: total_done,
                total: self.at.total,
                received: self.at.received + received,
            }),
        });
    }
}

/// 非 DRM DASH 引擎接管的失败分流：可安全回退插件链路，或按正常任务停止处理。
enum DashFallback {
    ToPlugin,
    Stop(Stop),
}

async fn cleanup_dash_fallback(part_dir: &Path, work_file: &Path) {
    let _ = remove_work_dir(part_dir).await;
    let _ = tokio::fs::remove_file(work_file).await;
}

/// `hs-m3u8-core` 禁止调用方传入的逐跳/编码协商头（由核心自行管理）。
fn is_forbidden_core_header(name: &str) -> bool {
    [
        "accept-encoding",
        "host",
        "content-length",
        "connection",
        "transfer-encoding",
        "range",
    ]
    .iter()
    .any(|bad| name.eq_ignore_ascii_case(bad))
}

fn is_dash_auth_denied(error: &hs_m3u8_core::Error) -> bool {
    match error {
        hs_m3u8_core::Error::Http {
            kind: hs_m3u8_core::HttpErrorKind::Status(401 | 403),
            ..
        } => true,
        hs_m3u8_core::Error::Segment { cause, .. } | hs_m3u8_core::Error::Key { cause, .. } => {
            is_dash_auth_denied(cause)
        }
        _ => false,
    }
}

/// 当 MPD 存在 DRM、缺分段索引、使用不受支持的 DASH 特性、选轨未命中或目标封装不兼容时，安全回退原插件下载链路。
fn dash_should_fallback_to_plugin(error: &hs_m3u8_core::Error) -> bool {
    match error {
        hs_m3u8_core::Error::Mpd { .. }
        | hs_m3u8_core::Error::Playlist { .. }
        | hs_m3u8_core::Error::NotMediaPlaylist { .. }
        | hs_m3u8_core::Error::Select(_)
        | hs_m3u8_core::Error::LiveNotEnabled => true,
        hs_m3u8_core::Error::Unsupported(
            hs_m3u8_core::Unsupported::Dash { .. }
            | hs_m3u8_core::Unsupported::NoSegmentIndex(_)
            | hs_m3u8_core::Unsupported::Encryption { .. }
            | hs_m3u8_core::Unsupported::Merge(_)
            | hs_m3u8_core::Unsupported::EmptyPlaylist(_),
        ) => true,
        hs_m3u8_core::Error::Segment { cause, .. } | hs_m3u8_core::Error::Key { cause, .. } => {
            dash_should_fallback_to_plugin(cause)
        }
        _ => false,
    }
}

/// 在 MPD 的 `MasterInfo` 中按 `format.id` 精确匹配目标单轨并返回 `(Preference, audio_only)`。
fn dash_track_preference(
    master: &hs_m3u8_core::MasterInfo,
    lane: &Lane<'_>,
    format: &Format,
) -> Option<(hs_m3u8_core::hls::Preference, bool)> {
    use hs_m3u8_core::hls::{Preference, RenditionKey, Renditions, VariantKey};

    let want_id = format.id.as_str();
    match lane.streams {
        Streams::Audio => {
            if let Some(audio) = master
                .audio
                .iter()
                .find(|a| matches!(&a.key, RenditionKey::Stable { id, .. } if id == want_id))
            {
                let variant = master
                    .variants
                    .iter()
                    .find(|v| v.audio_group.as_deref() == Some(audio.group.as_str()))
                    .unwrap_or(&master.selected.variant);
                return Some((
                    Preference {
                        variant: variant.choice(),
                        audio: Renditions::These(vec![audio.choice()]),
                        subtitles: Renditions::None,
                    },
                    true,
                ));
            }
            // 纯音频 MPD 时音轨直接作为变体列出
            let variant = master
                .variants
                .iter()
                .find(|v| matches!(&v.key, VariantKey::Stable { id, .. } if id == want_id))?;
            Some((
                Preference {
                    variant: variant.choice(),
                    audio: Renditions::Default,
                    subtitles: Renditions::None,
                },
                false,
            ))
        }
        Streams::Video => {
            let variant = master
                .variants
                .iter()
                .find(|v| matches!(&v.key, VariantKey::Stable { id, .. } if id == want_id))?;
            Some((
                Preference {
                    variant: variant.choice(),
                    audio: Renditions::None,
                    subtitles: Renditions::None,
                },
                false,
            ))
        }
        Streams::All
        | Streams::AllAudio { .. }
        | Streams::AudioIndex { .. }
        | Streams::DeclaredAudio { .. } => {
            let variant = master
                .variants
                .iter()
                .find(|v| matches!(&v.key, VariantKey::Stable { id, .. } if id == want_id))?;
            Some((
                Preference {
                    variant: variant.choice(),
                    audio: if matches!(format.audio, Track::Absent) {
                        Renditions::None
                    } else {
                        Renditions::Default
                    },
                    subtitles: Renditions::None,
                },
                false,
            ))
        }
        Streams::Subtitles => None,
    }
}

/// `key` 在这次解析的 `info` 里认出的格式；认不出时以格式变了报出（不拿编号相同、属性不同的顶上）。
fn find<'a>(media: &'a Media, key: &FormatKey) -> Result<&'a Format, Stop> {
    media.find(key).ok_or_else(|| {
        Stop::failed(
            FailureKind::WebChanged,
            format!(
                "网站未提供所选的画质（格式 {}），请重试；仍然失败时请放弃后重新粘贴",
                key.id
            ),
        )
    })
}

/// 合并完整文件时第 0 个输入缺少音频流。
fn is_missing_first_audio(error: &hs_m3u8_core::Error) -> bool {
    use hs_m3u8_core::remux::{Error as Remux, Origin, StreamKind};
    matches!(
        error,
        hs_m3u8_core::Error::Remux(remux)
            if matches!(
                remux.as_ref(),
                Remux::MissingStream {
                    at: Origin::Input(0),
                    kind: StreamKind::Audio,
                }
            )
    )
}

/// 合并失败是不是第几路下坏了：打不开、读到一半出错、没有能写出的包，重下可能就好。这几种都是解复用器对内容的判断：
/// 核心读输入时读盘出错报的是 `Io`（磁盘），不落在这里；解复用器碰到截断也会报 errno 形式的码（Matroska 的 EIO）。格式
/// 不收、缺了要的流的不算：重下也一样。
fn broken_input(error: &hs_m3u8_core::Error) -> Option<usize> {
    use hs_m3u8_core::remux::{Error as Remux, Origin};
    let hs_m3u8_core::Error::Remux(error) = error else {
        return None;
    };
    match **error {
        Remux::OpenInput {
            at: Origin::Input(index),
            ..
        }
        | Remux::Read {
            at: Origin::Input(index),
            ..
        }
        | Remux::EmptyInput {
            at: Origin::Input(index),
            ..
        } => Some(index),
        _ => None,
    }
}

/// 自己下时这种失败多为直链过期、被拒或与出口绑定（换了代理）：重新解析换新的直链再下。
fn relinkable(kind: FailureKind) -> bool {
    matches!(
        kind,
        FailureKind::Status(401 | 403 | 404 | 410) | FailureKind::NotExpected
    )
}

fn output_taken(output: &Path) -> Stop {
    Stop::failed(
        FailureKind::OutputTaken,
        format!("保存位置已有 {}，请移走后继续", output.display()),
    )
}

/// 上次运行是不是已把候选源 `sources` 中的成品换上成了 `output`（换上后、完成写进存储前中断）。
///
/// 只有任务目录里有换上的标记（[`PLACING`]）时才可能是：所有候选 `source` 均已不在而输出在（改名或硬链接后删掉了源），
/// 或存在的 `source` 与 `output` 是同一个文件（硬链接后没来得及删源，这里删掉）。若 `source` 仍在且与 `output` 不是同一文件
/// （如覆盖替换尚未完成），标记作废删掉、绝不误将旧 `output` 判为已换上。
async fn placed(work_dir: &Path, sources: &[PathBuf], output: &Path) -> Result<bool, Stop> {
    let marker = work_dir.join(PLACING);
    let file = marker.clone();
    let output_path = output.to_str().expect("存储中的输出路径是 UTF-8");
    let limit = output_path.len() as u64 + 1;
    let target = tokio::task::spawn_blocking(move || {
        use std::io::Read as _;
        let file = match crate::file::open_no_follow(&file) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("placing must be a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(limit).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    })
    .await
    .expect("读取标记的阻塞任务不会 panic")
    .map_err(|error| Stop::disk(&marker, &error))?;
    let Some(target) = target else {
        return Ok(false);
    };
    if !exists(output).await? {
        remove(&marker).await?;
        return Ok(false);
    }
    let mut existing_source: Option<PathBuf> = None;
    for candidate in sources {
        if exists(candidate).await? {
            existing_source = Some(candidate.clone());
            break;
        }
    }
    // 空标记没有记录输出路径。切换容器后只有源和输出仍是同一个文件才能证明已经换上。
    let ours = match existing_source {
        None if target.is_empty() => {
            output.file_name().is_some() && crate::naming::file_work_dir(output) == work_dir
        }
        None => output_path.as_bytes() == target,
        Some(source) => {
            let (a, b) = (source.clone(), output.to_path_buf());
            let same = tokio::task::spawn_blocking(move || same_file::is_same_file(&a, &b))
                .await
                .expect("比较文件的阻塞任务不会 panic")
                .map_err(|error| Stop::disk(&source, &error))?;
            if same {
                remove(&source).await?;
            }
            same
        }
    };
    if !ours {
        remove(&marker).await?;
    }
    Ok(ours)
}

/// 跨卷或目标文件系统不支持硬链接时，在目标目录排他创建副本。只有复制完成且同步到磁盘后才能对外可见。
fn copy_to_output(source: &Path, output: &Path, overwrite: bool) -> std::io::Result<()> {
    let mut reader = crate::file::open_no_follow(source)?;
    let meta = reader.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("待保存的成品不是普通文件"));
    }
    let parent = output
        .parent()
        .ok_or_else(|| std::io::Error::other("缺少输出目录"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let written = std::io::copy(&mut reader, &mut tmp)?;
    if written != meta.len() {
        return Err(std::io::Error::other(format!(
            "复制字节数不符（实际 {written}，预期 {}）",
            meta.len()
        )));
    }
    tmp.as_file().sync_all()?;
    if overwrite {
        tmp.persist(output)?;
    } else {
        tmp.persist_noclobber(output)?;
    }
    Ok(())
}

/// 同卷覆盖用原子改名，另存用排他硬链接。标记必须在成品可见前写好，供中断后核对。
async fn place(work_dir: &Path, source: &Path, output: &Path, overwrite: bool) -> Result<(), Stop> {
    tokio::fs::create_dir_all(work_dir)
        .await
        .map_err(|error| Stop::disk(work_dir, &error))?;
    if let Some(parent) = output.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| Stop::disk(parent, &error))?;
    }
    let marker = work_dir.join(PLACING);
    let target = output
        .to_str()
        .ok_or_else(|| Stop::failed(FailureKind::Malformed, "输出路径无法表示为 UTF-8"))?
        .to_owned();
    let path = marker.clone();
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?
            .write_all(target.as_bytes())
    })
    .await
    .expect("写入标记的阻塞任务不会 panic")
    .map_err(|error| Stop::disk(&marker, &error))?;

    let result = if overwrite {
        tokio::fs::rename(source, output).await
    } else {
        tokio::fs::hard_link(source, output).await
    };
    match result {
        Ok(()) if overwrite => return Ok(()),
        Ok(()) => return remove(source).await,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove(&marker).await?;
            return Err(output_taken(output));
        }
        Err(error) if overwrite && error.kind() != std::io::ErrorKind::CrossesDevices => {
            remove(&marker).await?;
            return Err(Stop::disk(output, &error));
        }
        Err(_) => {}
    }

    let (from, to) = (source.to_owned(), output.to_owned());
    let copied = tokio::task::spawn_blocking(move || copy_to_output(&from, &to, overwrite))
        .await
        .expect("复制网页视频成品的阻塞任务不会 panic");
    if let Err(error) = copied {
        remove(&marker).await?;
        return Err(
            if !overwrite && error.kind() == std::io::ErrorKind::AlreadyExists {
                output_taken(output)
            } else {
                Stop::disk(output, &error)
            },
        );
    }
    remove(source).await
}

async fn remove(path: &Path) -> Result<(), Stop> {
    tokio::fs::remove_file(path)
        .await
        .map_err(|error| Stop::disk(path, &error))
}

/// 等到 `until`（Unix 秒）；取消时报暂停。
async fn wait_until(until: i64, cancel: &CancellationToken) -> Result<(), Stop> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let wait = u64::try_from(until).unwrap_or(0).saturating_sub(now);
    if wait == 0 {
        return Ok(());
    }
    cancel
        .run_until_cancelled(tokio::time::sleep(Duration::from_secs(wait)))
        .await
        .ok_or(Stop::Paused)
}

async fn exists(path: &Path) -> Result<bool, Stop> {
    tokio::fs::try_exists(path)
        .await
        .map_err(|error| Stop::disk(path, &error))
}

async fn size_of(path: &Path) -> Result<u64, Stop> {
    tokio::fs::metadata(path)
        .await
        .map(|metadata| metadata.len())
        .map_err(|error| Stop::disk(path, &error))
}

/// 网页视频任务的请求头（已过 `check_option_header`）：只带 Cookie（解析与下载时按网页所在的域名带上，别的请求头
/// 由插件自己定），值里没有制表符（Cookie 行以制表符分列）。不合时报 [`crate::Error::InvalidInput`]。
pub(super) fn check_headers(headers: &[(String, String)]) -> Result<(), crate::Error> {
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("cookie") {
            return Err(crate::Error::InvalidInput(format!(
                "网页视频只带 Cookie，不带 {name}"
            )));
        }
        if value.contains('\t') {
            return Err(crate::Error::InvalidInput(
                "Cookie 的值里不能有制表符".to_owned(),
            ));
        }
    }
    Ok(())
}

/// 任务请求头里的 Cookie（网页视频只存它）给解析用：发往网页所在的可注册域名（含子域）。网站的接口常在另一个子域
/// （B 站的 api.bilibili.com），只给网页的主机不够。
pub(super) fn cookies(page: &Url, headers: &[(String, String)]) -> Vec<Cookie> {
    let Some(host) = page.host_str() else {
        return Vec::new();
    };
    let domain = psl::domain_str(host).unwrap_or(host).to_owned();
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, value)| value.split(';'))
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (!name.is_empty()).then(|| Cookie {
                domain: domain.clone(),
                include_subdomains: true,
                path: "/".to_owned(),
                secure: false,
                expires: None,
                name: name.to_owned(),
                value: value.to_owned(),
            })
        })
        .collect()
}

async fn find_cached_web_subtitle(
    work_dir: &Path,
    idx: usize,
    wanted: &WebSubtitleSpec,
) -> Result<Option<ReadyWebSubtitle>, Stop> {
    for ext in CACHED_SUBTITLE_EXTS {
        let candidate = work_dir.join(format!("sub-{idx}.{ext}"));
        if !exists(&candidate).await? {
            continue;
        }
        let path_for_parse = candidate.clone();
        let parsed = tokio::task::spawn_blocking(move || {
            solen_toolbox::parse_subtitle_file(&path_for_parse)
        })
        .await
        .map_err(|error| Stop::failed(FailureKind::Unrecoverable, error.to_string()))?;
        match parsed {
            Ok(parsed) => {
                return Ok(Some(ReadyWebSubtitle {
                    spec: wanted.clone(),
                    path: candidate,
                    cues: parsed.cues.len(),
                    format: parsed.format,
                }));
            }
            Err(_) => {
                let _ = tokio::fs::remove_file(&candidate).await;
            }
        }
    }
    Ok(None)
}

fn match_web_subtitle<'a>(
    tracks: &'a [SubtitleTrack],
    wanted: &WebSubtitleSpec,
) -> Option<&'a SubtitleTrack> {
    tracks
        .iter()
        .find(|t| {
            t.language.eq_ignore_ascii_case(&wanted.language)
                && t.auto == wanted.auto
                && t.name == wanted.name
        })
        .or_else(|| {
            tracks.iter().find(|t| {
                t.language.eq_ignore_ascii_case(&wanted.language) && t.auto == wanted.auto
            })
        })
        .or_else(|| {
            tracks
                .iter()
                .find(|t| t.language.eq_ignore_ascii_case(&wanted.language))
        })
}

async fn mux_web_subtitles(
    input: &Path,
    output: &Path,
    container: Container,
    subs: &[ReadyWebSubtitle],
    cancel: &CancellationToken,
) -> Result<(), Stop> {
    if cancel.is_cancelled() {
        return Err(Stop::Paused);
    }
    if exists(output).await? {
        remove(output).await?;
    }
    let target_container = match container {
        Container::Mp4 => solen_toolbox::TargetContainer::Mp4,
        Container::Matroska => solen_toolbox::TargetContainer::Mkv,
        Container::Original => {
            let ext = output
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match ext.as_str() {
                "mkv" => solen_toolbox::TargetContainer::Mkv,
                "mov" => solen_toolbox::TargetContainer::Mov,
                _ => solen_toolbox::TargetContainer::Mp4,
            }
        }
    };
    let external_subtitles: Vec<solen_toolbox::ExternalSubtitleInput> = subs
        .iter()
        .enumerate()
        .map(|(idx, sub)| solen_toolbox::ExternalSubtitleInput {
            path: sub.path.clone(),
            language: Some(sub.spec.language.clone()),
            title: sub
                .spec
                .name
                .clone()
                .or_else(|| Some(sub.spec.language.clone())),
            default: idx == 0,
            forced: false,
        })
        .collect();
    let req = solen_toolbox::RemuxRequest {
        input: input.to_path_buf(),
        output: Some(output.to_path_buf()),
        container: target_container,
        tracks: Vec::new(),
        external_audios: Vec::new(),
        external_subtitles,
        clip: None,
        preserve_chapters: true,
        preserve_cover: true,
        preserve_metadata: true,
        subtitle_policy: solen_toolbox::SubtitleCompatPolicy::ConvertToMovText,
        conflict: solen_toolbox::ConflictPolicy::Fail,
    };
    let tb_cancel = solen_toolbox::CancelToken::new();
    let tb_cancel_watch = tb_cancel.clone();
    let cancel_token = cancel.clone();
    let watcher = tokio::spawn(async move {
        cancel_token.cancelled().await;
        tb_cancel_watch.cancel();
    });
    let outcome = tokio::task::spawn_blocking(move || {
        solen_toolbox::execute(
            &solen_toolbox::ToolboxRequest::Remux(req),
            &tb_cancel,
            &mut |_| {},
        )
    })
    .await;
    watcher.abort();
    match outcome {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(solen_toolbox::ToolboxError::Cancelled)) => Err(Stop::Paused),
        Ok(Err(error)) => {
            if cancel.is_cancelled() {
                Err(Stop::Paused)
            } else {
                Err(Stop::failed(
                    FailureKind::Unrecoverable,
                    format!("内封字幕失败：{error}"),
                ))
            }
        }
        Err(error) => Err(Stop::failed(FailureKind::Unrecoverable, error.to_string())),
    }
}

fn safe_subtitle_lang_suffix(language: &str) -> String {
    let cleaned: String = language
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    if cleaned.is_empty() {
        "sub".to_owned()
    } else {
        cleaned
    }
}

fn format_srt_timestamp_us(us: i64) -> String {
    let clamped = us.max(0) as u64;
    let total_ms = clamped / 1_000;
    let ms = total_ms % 1_000;
    let total_secs = total_ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    format!("{hours:02}:{mins:02}:{secs:02},{ms:03}")
}

fn render_parsed_as_srt(parsed: &solen_toolbox::subtitles::ParsedSubtitle) -> String {
    let mut out = String::new();
    for (idx, cue) in parsed.cues.iter().enumerate() {
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "{}\n{} --> {}\n{}\n\n",
                idx + 1,
                format_srt_timestamp_us(cue.start_us),
                format_srt_timestamp_us(cue.end_us),
                cue.text
            ),
        );
    }
    out
}

async fn write_web_sidecar_srts(
    task_id: TaskId,
    subs: &[ReadyWebSubtitle],
    video_output: &Path,
    overwrite: bool,
    recovering_placed: bool,
) -> Result<Vec<PathBuf>, Stop> {
    let parent = video_output
        .parent()
        .ok_or_else(|| Stop::failed(FailureKind::Malformed, "输出路径缺少父目录"))?
        .to_path_buf();
    let stem = video_output
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Stop::failed(FailureKind::Malformed, "输出文件名无效"))?
        .to_owned();
    let mut written = Vec::with_capacity(subs.len());
    let mut newly_created = Vec::with_capacity(subs.len());
    let mut used = std::collections::HashSet::with_capacity(subs.len());
    for (idx, sub) in subs.iter().enumerate() {
        let src_path = sub.path.clone();
        let parsed =
            tokio::task::spawn_blocking(move || solen_toolbox::parse_subtitle_file(&src_path))
                .await
                .map_err(|error| Stop::failed(FailureKind::Unrecoverable, error.to_string()))?
                .map_err(|error| {
                    Stop::failed(FailureKind::Integrity, format!("生成外挂字幕失败：{error}"))
                })?;
        let srt_text = render_parsed_as_srt(&parsed);
        let lang_suffix = safe_subtitle_lang_suffix(&sub.spec.language);
        let mut seq = 1usize;
        let mut reused_existing = false;
        let target = loop {
            let file_name = if seq == 1 {
                format!("{stem}.{lang_suffix}.srt")
            } else {
                format!("{stem}.{lang_suffix}.{seq}.srt")
            };
            let candidate = parent.join(&file_name);
            let key = naming::path_key(&candidate.to_string_lossy());
            if used.contains(&key) {
                seq += 1;
                continue;
            }
            if exists(&candidate).await? {
                if recovering_placed
                    && let Ok(existing) = tokio::fs::read(&candidate).await
                    && existing == srt_text.as_bytes()
                {
                    // 断点恢复：若上次中断前已写出完全相同的外挂字幕，直接复用而不重复编号
                    used.insert(key);
                    reused_existing = true;
                    break candidate;
                }
                if !overwrite {
                    seq += 1;
                    continue;
                }
            }
            used.insert(key);
            break candidate;
        };
        if reused_existing {
            written.push(target);
            continue;
        }
        let tmp_name = format!(".solen-sub-{}-t{}-{idx}.tmp", std::process::id(), task_id.0);
        let tmp_path = parent.join(tmp_name);
        if let Err(error) = tokio::fs::write(&tmp_path, srt_text.as_bytes()).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            for prev in &newly_created {
                let _ = tokio::fs::remove_file(prev).await;
            }
            return Err(Stop::disk(&tmp_path, &error));
        }
        if let Err(error) = tokio::fs::rename(&tmp_path, &target).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            for prev in &newly_created {
                let _ = tokio::fs::remove_file(prev).await;
            }
            return Err(Stop::disk(&target, &error));
        }
        newly_created.push(target.clone());
        written.push(target);
    }
    Ok(written)
}

/// 网页视频任务停下的结果对应的状态、完成结果与可选的账号等待信息。
pub(super) fn ending(outcome: Outcome) -> (crate::Status, Option<Finished>, Option<AccountWait>) {
    match outcome {
        Outcome::Finished(finished) => (crate::Status::Done, Some(finished), None),
        Outcome::Paused => (crate::Status::Paused, None, None),
        Outcome::Failed(failure) => (crate::Status::Failed(failure), None, None),
        Outcome::AccountRequired(wait) => (
            crate::Status::Waiting(Ask::AccountRequired),
            None,
            Some(wait),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("solen-app-web-place-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(dir.join("work")).unwrap();
        dir
    }

    /// 换上：输出不在时源换成输出、留下标记；输出在（别人的）时报保存位置被占，不动它，源与标记照旧（标记删掉）。
    #[tokio::test]
    async fn placing_never_overwrites_and_leaves_a_marker() {
        let dir = dir("place");
        let (work, source, output) = (
            dir.join("work"),
            dir.join("work/media.ts"),
            dir.join("out.ts"),
        );
        std::fs::write(&source, b"ours").unwrap();
        let unrelated = dir.join(".solen-place-1.tmp");
        std::fs::write(&unrelated, b"keep").unwrap();
        std::fs::write(&output, b"theirs").unwrap();
        let taken = place(&work, &source, &output, false).await;
        assert!(matches!(
            taken,
            Err(Stop::Failed(Failure {
                kind: FailureKind::OutputTaken,
                ..
            }))
        ));
        assert_eq!(std::fs::read(&output).unwrap(), b"theirs");
        assert!(source.exists());
        assert!(!work.join(PLACING).exists());
        std::fs::remove_file(&output).unwrap();
        assert!(place(&work, &source, &output, false).await.is_ok());
        assert_eq!(std::fs::read(&output).unwrap(), b"ours");
        assert!(!source.exists());
        assert!(work.join(PLACING).exists());

        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
        std::fs::remove_file(work.join(PLACING)).unwrap();
        std::fs::write(&source, b"replaced").unwrap();
        assert!(place(&work, &source, &output, true).await.is_ok());
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
        assert_eq!(std::fs::read(&output).unwrap(), b"replaced");
        assert!(!source.exists());
    }

    #[test]
    fn copy_never_clobbers_an_unrelated_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("complete.mp4");
        let output = dir.path().join("video.mp4");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&output, b"existing").unwrap();
        assert_eq!(
            copy_to_output(&source, &output, false).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"existing");
        copy_to_output(&source, &output, true).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_marker_link_is_neither_read_nor_overwritten() {
        let dir = dir("placing-link");
        let output = dir.join("out.mp4");
        let work = crate::naming::file_work_dir(&output);
        std::fs::create_dir(&work).unwrap();
        let source = work.join("merged.mp4");
        let target = dir.join("unrelated");
        std::fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, work.join(PLACING)).unwrap();
        assert!(
            placed(&work, std::slice::from_ref(&source), &output)
                .await
                .is_err()
        );
        std::fs::write(&source, b"ours").unwrap();
        assert!(place(&work, &source, &output, false).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert!(!output.exists());
    }

    /// 上次换上后中断：目标匹配、源不在而输出在，或两者是同一个文件（硬链接后没删源），都算换上了；输出是别的文件或
    /// 没有标记时不算，作废的标记删掉。
    #[tokio::test]
    async fn an_interrupted_placing_is_recognized_only_with_the_marker() {
        let dir = dir("placed");
        let output = dir.join("out.mp4");
        let work = crate::naming::file_work_dir(&output);
        std::fs::create_dir(&work).unwrap();
        let source = work.join("merged.mp4");
        let marker = work.join(PLACING);
        std::fs::write(&output, b"x").unwrap();
        assert!(
            !placed(&work, std::slice::from_ref(&source), &output)
                .await
                .ok()
                .unwrap()
        );
        let other = output.with_extension("mkv");
        std::fs::write(&other, b"unrelated").unwrap();
        for old in ["", output.to_str().unwrap()] {
            std::fs::write(&marker, old).unwrap();
            let mkv_src = work.join("merged.mkv");
            assert!(
                !placed(&work, std::slice::from_ref(&mkv_src), &other)
                    .await
                    .ok()
                    .unwrap()
            );
            assert_eq!(std::fs::read(&other).unwrap(), b"unrelated");
        }
        let merged = work.join("merged.mkv");
        std::fs::remove_file(&other).unwrap();
        std::fs::write(&merged, b"ours").unwrap();
        std::fs::hard_link(&merged, &other).unwrap();
        std::fs::write(&marker, b"").unwrap();
        assert!(
            placed(&work, std::slice::from_ref(&merged), &other)
                .await
                .ok()
                .unwrap()
        );
        assert!(!merged.exists());
        assert_eq!(std::fs::read(&other).unwrap(), b"ours");
        std::fs::write(&marker, b"").unwrap();
        assert!(
            placed(&work, std::slice::from_ref(&source), &output)
                .await
                .ok()
                .unwrap()
        );
        std::fs::hard_link(&output, &source).unwrap();
        assert!(
            placed(&work, std::slice::from_ref(&source), &output)
                .await
                .ok()
                .unwrap()
        );
        assert!(!source.exists(), "同一个文件时删掉源");
        std::fs::write(&source, b"x").unwrap();
        assert!(
            !placed(&work, std::slice::from_ref(&source), &output)
                .await
                .ok()
                .unwrap()
        );
        assert!(!marker.exists(), "输出是别的文件：标记作废");
    }

    #[test]
    fn cookies_go_to_the_registrable_domain_of_the_page() {
        let page = Url::parse("https://www.bilibili.com/video/BV1").unwrap();
        let found = cookies(
            &page,
            &[
                (
                    "Cookie".to_owned(),
                    "SESSDATA=a; bili_jct=b; =x; bad".to_owned(),
                ),
                ("Referer".to_owned(), "https://x".to_owned()),
            ],
        );
        let pairs: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|c| (c.domain.as_str(), c.name.as_str(), c.value.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("bilibili.com", "SESSDATA", "a"),
                ("bilibili.com", "bili_jct", "b")
            ]
        );
        assert!(found.iter().all(|c| c.include_subdomains));
    }

    #[test]
    fn dash_fallback_policy_matches_boundary_errors_only() {
        use hs_m3u8_core::{DashFeature, Error as CoreError, Unsupported};

        let url = Url::parse("https://cdn.example/manifest.mpd").unwrap();
        assert!(dash_should_fallback_to_plugin(&CoreError::Unsupported(
            Unsupported::Dash {
                url: Box::new(url.clone()),
                line: 4,
                what: DashFeature::Drm {
                    scheme: "urn:uuid:edef8ba9".to_owned(),
                },
            }
        )));
        assert!(dash_should_fallback_to_plugin(&CoreError::Unsupported(
            Unsupported::NoSegmentIndex(Box::new(url))
        )));
        assert!(dash_should_fallback_to_plugin(&CoreError::Select(
            hs_m3u8_core::hls::SelectError::NoVariants
        )));
        // 取消不应回退插件
        assert!(!dash_should_fallback_to_plugin(&CoreError::Cancelled));
    }

    #[tokio::test]
    async fn subtitle_helpers_cover_matching_scoped_cookies_caching_and_sidecar_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        // 1. match_web_subtitle 优先精确匹配 (language, auto, name)，再回退
        let tracks = vec![
            SubtitleTrack {
                language: "en".to_owned(),
                name: Some("English".to_owned()),
                auto: false,
                ext: "srt".to_owned(),
                url: "https://subs.example/en.srt".to_owned(),
                headers: Vec::new(),
                cookie: None,
            },
            SubtitleTrack {
                language: "en".to_owned(),
                name: Some("English - CC".to_owned()),
                auto: false,
                ext: "vtt".to_owned(),
                url: "https://subs.example/en-cc.vtt".to_owned(),
                headers: Vec::new(),
                cookie: None,
            },
        ];
        let cc = WebSubtitleSpec {
            language: "EN".to_owned(),
            name: Some("English - CC".to_owned()),
            auto: false,
        };
        assert_eq!(
            match_web_subtitle(&tracks, &cc).unwrap().url,
            "https://subs.example/en-cc.vtt"
        );
        let fallback_auto = WebSubtitleSpec {
            language: "en".to_owned(),
            name: None,
            auto: true,
        };
        assert_eq!(
            match_web_subtitle(&tracks, &fallback_auto).unwrap().url,
            "https://subs.example/en.srt"
        );

        // 2. ScopedSubtitleCookies 严守同源与防降级
        let scoped = ScopedSubtitleCookies {
            host: "subs.example".to_owned(),
            secure: true,
            header: "tok=1".to_owned(),
        };
        assert!(
            scoped
                .cookies(&Url::parse("https://SUBS.EXAMPLE/a.srt").unwrap())
                .is_some()
        );
        assert!(
            scoped
                .cookies(&Url::parse("http://subs.example/a.srt").unwrap())
                .is_none()
        );
        assert!(
            scoped
                .cookies(&Url::parse("https://evil.example/a.srt").unwrap())
                .is_none()
        );

        // 3. safe_subtitle_lang_suffix 防路径穿越
        assert_eq!(safe_subtitle_lang_suffix("../../etc/passwd"), "etcpasswd");
        assert_eq!(safe_subtitle_lang_suffix("!!!"), "sub");
        assert_eq!(safe_subtitle_lang_suffix("zh-Hant"), "zh-Hant");

        // 4. find_cached_web_subtitle 复用有效缓存并清理损坏文件
        let bad_sub = work.join("sub-0.srt");
        std::fs::write(&bad_sub, b"not a valid subtitle").unwrap();
        assert!(
            find_cached_web_subtitle(&work, 0, &cc)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!bad_sub.exists());

        let valid_vtt = work.join("sub-0.vtt");
        std::fs::write(
            &valid_vtt,
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello\n\n",
        )
        .unwrap();
        let cached = find_cached_web_subtitle(&work, 0, &cc)
            .await
            .unwrap()
            .expect("应命中有效缓存");
        assert_eq!(cached.cues, 1);

        // 5. write_web_sidecar_srts：首次写出、非恢复遇重名编号、断点恢复内容一致复用
        let video_out = dir.path().join("demo.mp4");
        std::fs::write(&video_out, b"mp4").unwrap();
        let first = write_web_sidecar_srts(
            TaskId(1),
            std::slice::from_ref(&cached),
            &video_out,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(first, vec![dir.path().join("demo.EN.srt")]);

        let recovered = write_web_sidecar_srts(
            TaskId(1),
            std::slice::from_ref(&cached),
            &video_out,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(recovered, first, "断点恢复应复用已有同内容外挂字幕");

        let numbered = write_web_sidecar_srts(
            TaskId(2),
            std::slice::from_ref(&cached),
            &video_out,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(numbered, vec![dir.path().join("demo.EN.2.srt")]);
    }
}
