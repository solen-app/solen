//! 网页视频任务：每次开始（含继续）都重新解析网页、按任务记着的格式（[`FormatKey`]）认出这次的地址（地址会过期、与
//! 出口绑定），各路（视频、另配的音频）分别下到任务目录里，再合并（两路时）或改名（一路时）成输出。
//!
//! 任务目录（输出旁的 `<输出>.hsdl`）里：每一路下完的文件 `<路>.<扩展名>`（在即这一路下完了）与它的核心任务目录
//! `<路>.hsdl`（续传用；交回插件下载的那一路是插件的 `.part`），合并出的 `merged.<扩展名>`（core 先写临时文件、写完
//! 才换上）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hs_m3u8_core::remux::{Container as Mux, FileInput, Streams, WriteProgress};
use hs_m3u8_core::{
    CancellationToken, FileOutputOptions, FileRequest, JobRequest, Leftover, MergedFile,
    OutputOptions, Proxy, Source, Target, Url,
};
use solen_plugin::{
    Cookie, Format, FormatKey, Media, PluginError, Protocol, ResolveOutput, ResolveRequest, Runner,
    Track,
};

use super::{Event, PROGRESS_INTERVAL, Shared, Work, lock, throttled};
use crate::web::{Container, Route, route};
use crate::{Failure, FailureKind, Finished, Task, TaskId, WebSpec};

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
    pub speed_limit: tokio::sync::watch::Sender<Option<std::num::NonZeroU64>>,
    /// 停下的结果，连同收尾时核心没删掉的东西
    pub work: Work<(Outcome, Vec<Leftover>)>,
}

/// 网页视频任务停下的结果。
pub(super) enum Outcome {
    Finished(Finished),
    Paused,
    Failed(Failure),
}

/// 一次运行停下的原因。
enum Stop {
    Paused,
    Failed(Failure),
}

impl Stop {
    fn failed(kind: FailureKind, message: impl Into<String>) -> Stop {
        Stop::Failed(Failure {
            kind,
            message: message.into(),
        })
    }

    fn core(error: &hs_m3u8_core::Error) -> Stop {
        if matches!(
            super::hooks::plugin_hook_error(error),
            Some(PluginError::Cancelled)
        ) {
            return Stop::Paused;
        }
        match error {
            hs_m3u8_core::Error::Cancelled => Stop::Paused,
            error => Stop::Failed(Failure::of_web(error)),
        }
    }

    fn plugin(error: &PluginError) -> Stop {
        match error {
            PluginError::Cancelled => Stop::Paused,
            error => Stop::Failed(Failure::of_plugin(error)),
        }
    }

    fn disk(path: &Path, error: &std::io::Error) -> Stop {
        Stop::failed(FailureKind::Disk, format!("{}：{error}", path.display()))
    }
}

/// 一路：任务记着的格式、它在任务目录里的名字与合并时取的流。
struct Lane<'a> {
    key: &'a FormatKey,
    /// `video`、`audio`；只有一路时为 `media`
    role: &'static str,
    streams: Streams,
}

impl Lane<'_> {
    /// 给用户看的名字。
    fn label(&self) -> &'static str {
        match self.streams {
            Streams::Video => "视频",
            Streams::Audio => "音频",
            Streams::Subtitles => "字幕",
            Streams::All => "唯一",
        }
    }

    /// 这一路下完的文件：`<路>.<扩展名>`（扩展名新建时校验过，只有字母与数字；没有时为 `bin`）。在即这一路下完了：
    /// 核心与插件都是写完才装上。
    fn file(&self, work_dir: &Path) -> PathBuf {
        let ext = self.key.ext.as_deref().unwrap_or("bin");
        work_dir.join(format!("{}.{ext}", self.role))
    }
}

/// 任务的各路：视频与另配的音频，或只有一路。
fn lanes(spec: &WebSpec) -> Vec<Lane<'_>> {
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
            streams: Streams::All,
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
    fn mux(self) -> Mux {
        match self {
            Container::Matroska => Mux::Matroska,
            Container::Mp4 | Container::Original => Mux::Mp4,
        }
    }
}

/// 一次运行里各步共用的。
#[derive(Clone, Copy)]
struct Ctx<'a> {
    id: TaskId,
    spec: &'a WebSpec,
    /// 重新解析用的（网页地址、Cookie、期望的视频编号）
    request: &'a ResolveRequest,
    work_dir: &'a Path,
    runner: &'a Arc<Runner>,
    proxy: &'a Proxy,
    speed_limit: &'a tokio::sync::watch::Receiver<Option<std::num::NonZeroU64>>,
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
        let shared = self.clone();
        let (task, token) = (task.clone(), cancel.clone());
        let work = Box::pin(async move {
            let spec = task.spec.web().expect("只为网页视频任务开始");
            let outcome = match shared
                .prepare_web_runner(&spec.plugin, install_first, &token)
                .await
            {
                Ok(runner) => {
                    let leftovers = Mutex::new(Vec::new());
                    let outcome = match shared
                        .run_web(&task, runner, &proxy, &speed_rx, &token, &leftovers)
                        .await
                    {
                        Ok(finished) => Outcome::Finished(finished),
                        Err(Stop::Paused) => Outcome::Paused,
                        Err(Stop::Failed(failure)) => Outcome::Failed(failure),
                    };
                    return (outcome, lock(&leftovers).split_off(0));
                }
                Err(Stop::Paused) => Outcome::Paused,
                Err(Stop::Failed(failure)) => Outcome::Failed(failure),
            };
            (outcome, Vec::new())
        });
        WebRun {
            cancel,
            speed_limit: speed_tx,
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

    /// 跑一次：上次已换上输出（换上后、写进存储前中断）的直接算完成；输出位置被占的先报出；有没下完的路时才解析网页、
    /// 下它们；两路时合并；再换上输出。任务目录留到完成写进存储之后再删（见 `Shared::track_web`）。
    async fn run_web(
        self: &Arc<Self>,
        task: &Task,
        runner: Arc<Runner>,
        proxy: &Proxy,
        speed_limit: &tokio::sync::watch::Receiver<Option<std::num::NonZeroU64>>,
        cancel: &CancellationToken,
        leftovers: &Mutex<Vec<Leftover>>,
    ) -> Result<Finished, Stop> {
        let spec = task.spec.web().expect("只为网页视频任务开始");
        let work_dir = task
            .work_dir
            .clone()
            .expect("网页视频任务新建时定下任务目录");
        let output = &spec.path;
        let lanes = lanes(spec);
        let files: Vec<PathBuf> = lanes.iter().map(|lane| lane.file(&work_dir)).collect();
        // 一路且保持原样时直接换上它，别的合并（或转封装）进任务目录里的 `merged.<输出的扩展名>` 再换上
        let source = match files.as_slice() {
            [only] if spec.container == Container::Original => only.clone(),
            _ => {
                let ext = output
                    .extension()
                    .filter(|ext| !ext.is_empty())
                    .ok_or_else(|| {
                        Stop::failed(
                            FailureKind::Malformed,
                            format!("输出文件缺少扩展名 · {}", output.display()),
                        )
                    })?
                    .to_string_lossy();
                work_dir.join(format!("merged.{ext}"))
            }
        };
        if placed(&work_dir, &source, output).await? {
            return Ok(Finished {
                duration: None,
                bytes: size_of(output).await?,
                resolution: None,
            });
        }
        if !task.overwrite && exists(output).await? {
            return Err(output_taken(output));
        }
        if let Some(parent) = output.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| Stop::disk(parent, &error))?;
        }
        tokio::fs::create_dir_all(&work_dir)
            .await
            .map_err(|error| Stop::disk(&work_dir, &error))?;
        let effective = self.effective_headers(task.id, &task.spec.headers);
        let request = ResolveRequest {
            url: task.spec.url.clone(),
            cookies: cookies(&task.spec.url, &effective),
            expected_id: Some(spec.video_id.clone()),
        };
        // 系统代理按网页地址定下一个，解析与下载都走它：直链与出口绑定，而格式地址的主机可能在系统代理的例外里
        let proxy = match proxy {
            Proxy::System => hs_m3u8_core::system_proxy()
                .map_err(|error| Stop::core(&error))?
                .and_then(|system| system.proxy_for(&task.spec.url).cloned())
                .map_or(Proxy::Direct, Proxy::Url),
            Proxy::Direct | Proxy::Url(_) => proxy.clone(),
        };
        let mut resolution = None;
        let mut duration = None;
        // 合并出的还在（上次合并完、换上前中断）时不再合并
        if !exists(&source).await? {
            let initial = Ctx {
                id: task.id,
                spec,
                request: &request,
                work_dir: &work_dir,
                runner: &runner,
                proxy: &proxy,
                speed_limit,
                cancel,
                leftovers,
            };
            let runner = self.fetch_lanes(initial, &lanes, &files).await?;
            if source != files[0] {
                let ctx = Ctx {
                    runner: &runner,
                    ..initial
                };
                (resolution, duration) = self.merge(ctx, &lanes, &files, &source).await?;
            }
        }
        place(&work_dir, &source, output, task.overwrite).await?;
        Ok(Finished {
            duration,
            bytes: size_of(output).await?,
            resolution,
        })
    }

    /// 解析网页，核对还是同一个视频（视频编号）；以多为插件过时的种类失败时，开着自动更新的先升到新版再试一次。
    async fn resolve_web(
        self: &Arc<Self>,
        id: TaskId,
        spec: &WebSpec,
        request: &ResolveRequest,
        proxy: &Proxy,
        cancel: &CancellationToken,
        runner: &mut Arc<Runner>,
    ) -> Result<Media, Stop> {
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
                shared.plugins.ensure_runtimes().await?;
                using
                    .resolve(&request, proxy_url.as_ref(), &cancel)
                    .await
                    .inspect_err(|error| {
                        if let PluginError::Broken(reason) = error {
                            shared.plugin_broken(&plugin, &using, reason.clone());
                        }
                    })
            }
        };
        let output = match once(runner.clone()).await {
            Err(error) if super::resolve::outdated(&error) => {
                let (newer, _) = self.bring_current(&spec.plugin, runner).await;
                match newer {
                    Some(newer) => {
                        *runner = newer.clone();
                        once(newer).await.map_err(|err| Stop::plugin(&err))?
                    }
                    None => return Err(Stop::plugin(&error)),
                }
            }
            other => other.map_err(|error| Stop::plugin(&error))?,
        };
        let ResolveOutput::Media(media) = output else {
            return Err(Stop::failed(
                FailureKind::WebGone,
                "网页返回的内容已不再是单个视频",
            ));
        };
        if media.id != spec.video_id {
            return Err(Stop::failed(
                FailureKind::WebGone,
                format!("网页中的视频已更换（{}，原为 {}）", media.id, spec.video_id),
            ));
        }
        Ok(*media)
    }

    /// 下没下完的各路（`files` 与 `lanes` 一一对应）；都下完了时不解析网页。直链被拒或没了（过期、与出口绑定）时
    /// 重新解析、换新的直链再下，至多 [`RELINKS`] 次。
    async fn fetch_lanes(
        self: &Arc<Self>,
        base: Ctx<'_>,
        lanes: &[Lane<'_>],
        files: &[PathBuf],
    ) -> Result<Arc<Runner>, Stop> {
        let mut runner = base.runner.clone();
        let mut have = Vec::with_capacity(files.len());
        for file in files {
            have.push(if exists(file).await? {
                Some(size_of(file).await?)
            } else {
                None
            });
        }
        if have.iter().all(Option::is_some) {
            return Ok(runner);
        }
        let mut info = self
            .resolve_web(
                base.id,
                base.spec,
                base.request,
                base.proxy,
                base.cancel,
                &mut runner,
            )
            .await?;
        let mut received = 0;
        for (index, (lane, file)) in lanes.iter().zip(files).enumerate() {
            if have[index].is_some() {
                continue;
            }
            let mut relinks = 0;
            loop {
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
                    .map(|(lane, size)| {
                        size.or_else(|| {
                            info.find(lane.key)
                                .and_then(|format| format.size)
                                .map(|size| size.bytes)
                        })
                    })
                    .sum::<Option<u64>>();
                let at = Position {
                    part: index,
                    parts: lanes.len(),
                    done: have.iter().flatten().sum(),
                    total,
                    received,
                };
                let ctx = Ctx {
                    runner: &runner,
                    ..base
                };
                match self.fetch_part(ctx, at, lane, &info, format, file).await {
                    Ok(read) => {
                        received += read;
                        break;
                    }
                    Err(Stop::Failed(failure)) if relinkable(failure.kind) => {
                        if relinks == RELINKS {
                            return Err(Stop::failed(
                                FailureKind::WebDenied,
                                format!("更换 {RELINKS} 次下载地址后仍被拒绝：{}", failure.message),
                            ));
                        }
                        relinks += 1;
                        info = self
                            .resolve_web(
                                base.id,
                                base.spec,
                                base.request,
                                base.proxy,
                                base.cancel,
                                &mut runner,
                            )
                            .await?;
                    }
                    Err(stop) => return Err(stop),
                }
            }
            have[index] = Some(size_of(file).await?);
        }
        Ok(runner)
    }

    /// 下一路 `lane`（这次解析的结果 `info` 里认出的格式为 `format`）到 `file`（这一路下完时由核心或插件装上），
    /// 返回这次从网络读到的字节数（交回插件下时按它报的已下字节、减去开始时已有的算）。
    async fn fetch_part(
        &self,
        ctx: Ctx<'_>,
        at: Position,
        lane: &Lane<'_>,
        media: &Media,
        format: &Format,
        file: &Path,
    ) -> Result<u64, Stop> {
        let reporter = Reporter {
            events: self.events.clone(),
            id: ctx.id,
            at,
        };
        match route(format) {
            Route::Unsupported(reason) => Err(Stop::failed(
                FailureKind::Unsupported,
                format!("格式 {} {reason}", format.id),
            )),
            Route::Plugin => {
                self.plugins
                    .ensure_runtimes()
                    .await
                    .map_err(|error| Stop::plugin(&error))?;
                // 插件报的已下字节含 `.part` 里原有的：以第一次报的为起点
                let read = Mutex::new(None::<(u64, u64)>);
                let request = ctx.request.for_download(media);
                let task_limit = solen_relay::SpeedLimit::new(*ctx.speed_limit.borrow());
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
                let downloaded = ctx
                    .runner
                    .download(
                        &request,
                        lane.key,
                        file,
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
                downloaded.map_err(|error| {
                    if let PluginError::Broken(reason) = &error {
                        self.plugin_broken(&ctx.spec.plugin, ctx.runner, reason.clone());
                    }
                    Stop::plugin(&error)
                })?;
                let read = *lock(&read);
                Ok(read.map_or(0, |(start, now)| now.saturating_sub(start)))
            }
            Route::Own => {
                let _core_web = self.speed.enter_core_web();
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
                if format.protocol == Protocol::Hls {
                    if !format.hooks.is_empty() {
                        self.plugins
                            .ensure_runtimes()
                            .await
                            .map_err(|error| Stop::plugin(&error))?;
                    }
                    let hook_guard = super::hooks::HlsHookGuard::build(
                        &ctx.request.url,
                        format,
                        ctx.runner,
                        ctx.work_dir,
                        lane.role,
                        self.runtime.clone(),
                        ctx.cancel,
                    )
                    .await
                    .map_err(|error| Stop::plugin(&error))?;
                    if let Some(guard) = &hook_guard {
                        source.hooks = guard.hooks.clone();
                    }
                    let mut output = OutputOptions::new(Target::File(MergedFile {
                        path: file.to_path_buf(),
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
                    fetched
                } else {
                    let mut output = FileOutputOptions::new(file.to_path_buf());
                    output.work_dir = Some(part_dir);
                    let mut request = FileRequest::new(source, output);
                    request.chunk_size = format.chunk_size.and_then(std::num::NonZeroU64::new);
                    request.speed_limit = *ctx.speed_limit.borrow();
                    // 地址每次解析都不同；网站给的大小不一定准，不拿它核对下到的长度
                    request.identity = Some(identity(ctx.spec, lane.key));
                    self.fetch_file(request, ctx, reporter).await
                }
            }
        }
    }

    /// 文件引擎下一路（每个请求至多取格式给的字节，YouTube 的 10 MiB）。
    async fn fetch_file(
        &self,
        request: FileRequest,
        ctx: Ctx<'_>,
        reporter: Reporter,
    ) -> Result<u64, Stop> {
        let job = self
            .engine
            .start_file(request)
            .map_err(|error| Stop::core(&error))?;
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
            Err(error) => {
                if let Some(PluginError::Broken(reason)) = super::hooks::plugin_hook_error(&error) {
                    self.plugin_broken(&ctx.spec.plugin, ctx.runner, reason.clone());
                }
                Err(Stop::core(&error))
            }
        }
    }

    /// HLS 点播的一路，回调在任务结束后关闭。
    async fn fetch_hls(
        &self,
        request: JobRequest,
        ctx: Ctx<'_>,
        reporter: Reporter,
    ) -> Result<u64, Stop> {
        let job = self
            .engine
            .start(request)
            .map_err(|error| Stop::core(&error))?;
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
        ctx: Ctx<'_>,
        lanes: &[Lane<'_>],
        files: &[PathBuf],
        merged: &Path,
    ) -> Result<(Option<(u32, u32)>, Option<Duration>), Stop> {
        let mut total = 0;
        for file in files {
            total += size_of(file).await?;
        }
        let (events, id) = (self.events.clone(), ctx.id);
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
        let inputs = lanes
            .iter()
            .zip(files)
            .map(|(lane, file)| FileInput {
                path: file.clone(),
                streams: lane.streams,
            })
            .collect();
        // 核心合并完会取消传给它的令牌：给它子令牌，任务自己的不受影响。失败或取消时核心删掉它写的临时文件，`merged`
        // 要么是完整的、要么不在
        let report = match hs_m3u8_core::merge_files(
            inputs,
            merged.to_path_buf(),
            ctx.spec.container.mux(),
            None,
            ctx.cancel.child_token(),
            progress,
        )
        .await
        {
            Ok(report) => report,
            Err(error) => {
                let Some(index) = broken_input(&error) else {
                    return Err(Stop::core(&error));
                };
                // 这一路下坏了（截断、内容损坏）：删掉，继续时只重下它；重下过一次仍读不出的是网站上的就坏了，再下也一样
                let redone = ctx.work_dir.join(format!("{}.{REDONE}", lanes[index].role));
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
        self.events.report_unused(id, &report);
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
        Ok((resolution, duration))
    }

    fn web_progress(&self, id: TaskId, progress: WebProgress) {
        self.events.send(Event::WebProgress {
            id,
            progress: Box::new(progress),
        });
    }

    /// 放弃网页视频任务的文件：任务目录（各路的核心任务目录、下完的各路、合并的半成品）。输出要么不在（没做完），要么
    /// 已是完整的（做完了的任务不放弃）。删不掉时报 [`crate::Error::ContentLeft`]。
    pub(super) async fn discard_web(
        &self,
        id: TaskId,
        work_dir: Option<&Path>,
    ) -> Result<(), crate::Error> {
        let Some(work_dir) = work_dir else {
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

/// 停着的网页视频任务 `spec` 在任务目录 `work_dir` 里已下的字节：下完的各路按文件，没下完的自己下的按核心记着的
/// （[`hs_m3u8_core::Engine::inspect`]），交回插件下的按它的 `.part`。任务目录不在时为 0。
pub(super) async fn saved_web(
    engine: &hs_m3u8_core::Engine,
    spec: &WebSpec,
    work_dir: &Path,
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
    let mut total = 0;
    for lane in lanes(spec) {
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
        let mut part = file.into_os_string();
        part.push(".part");
        total += match saved {
            Some(bytes) => bytes,
            None => size(PathBuf::from(part)).await?.unwrap_or(0),
        };
    }
    Ok(total)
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
}

impl Reporter {
    fn send(&self, bytes: u64, received: u64) {
        self.events.send(Event::WebProgress {
            id: self.id,
            progress: Box::new(WebProgress::Fetching {
                part: self.at.part,
                parts: self.at.parts,
                bytes: self.at.done + bytes,
                total: self.at.total,
                received: self.at.received + received,
            }),
        });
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

/// 文件引擎续传时核对的内容身份：解析器、视频编号与格式的各项（[`FormatKey`]）。存进核心的任务目录，写法改了等于
/// 换了内容，已下的不再接着用。
fn identity(spec: &WebSpec, key: &FormatKey) -> String {
    let track = |track: &Track| match track {
        Track::Absent => "none".to_owned(),
        Track::Unknown => "?".to_owned(),
        Track::Codec(codec) => codec.clone(),
    };
    let or = |value: Option<String>| value.unwrap_or_else(|| "?".to_owned());
    format!(
        "web:{}:{}:{}:{}:{}:{}:{}:{}:{}",
        spec.extractor,
        spec.video_id,
        key.id,
        or(key.ext.clone()),
        track(&key.video),
        track(&key.audio),
        or(key.height.map(|height| height.to_string())),
        or(key.language.clone()),
        or(key.size.map(|size| size.to_string())),
    )
}

fn output_taken(output: &Path) -> Stop {
    Stop::failed(
        FailureKind::OutputTaken,
        format!("保存位置已有 {}，请移走后继续", output.display()),
    )
}

/// 上次运行是不是已把 `source` 换上成了 `output`（换上后、完成写进存储前中断）。只有任务目录里有换上的标记
/// （[`PLACING`]）时才可能是：`source` 不在而输出在（改名或硬链接后删掉了源），或两者是同一个文件（硬链接后没来得及
/// 删源，这里删掉）。其余情况标记作废、删掉：输出在则是别人的。
async fn placed(work_dir: &Path, source: &Path, output: &Path) -> Result<bool, Stop> {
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
    // 空标记没有记录输出路径。切换容器后只有源和输出仍是同一个文件才能证明已经换上。
    let ours = match (exists(source).await?, exists(output).await?) {
        (false, true) if target.is_empty() => {
            output.file_name().is_some() && crate::naming::file_work_dir(output) == work_dir
        }
        (false, true) => output_path.as_bytes() == target,
        (true, true) => {
            let (a, b) = (source.to_path_buf(), output.to_path_buf());
            let same = tokio::task::spawn_blocking(move || same_file::is_same_file(&a, &b))
                .await
                .expect("比较文件的阻塞任务不会 panic")
                .map_err(|error| Stop::disk(source, &error))?;
            if same {
                remove(source).await?;
            }
            same
        }
        (_, false) => false,
    };
    if !ours {
        remove(&marker).await?;
    }
    Ok(ours)
}

/// 把 `source` 换上成 `output`；`overwrite` 为真时允许替换目标处已有的文件。
async fn place(work_dir: &Path, source: &Path, output: &Path, overwrite: bool) -> Result<(), Stop> {
    let marker = work_dir.join(PLACING);
    let target = output
        .to_str()
        .ok_or_else(|| Stop::failed(FailureKind::Malformed, "输出路径无法表示为 UTF-8"))?;
    let target = target.to_owned();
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
    if overwrite {
        if let Err(error) = tokio::fs::rename(source, output).await {
            if exists(output).await? {
                if let Err(err) = remove(output).await {
                    let _ = remove(&marker).await;
                    return Err(err);
                }
                if let Err(err) = tokio::fs::rename(source, output).await {
                    let _ = remove(&marker).await;
                    return Err(Stop::disk(output, &err));
                }
            } else {
                remove(&marker).await?;
                return Err(Stop::disk(output, &error));
            }
        }
        return Ok(());
    }
    match tokio::fs::hard_link(source, output).await {
        Ok(()) => remove(source).await,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove(&marker).await?;
            Err(output_taken(output))
        }
        // 简化：不支持硬链接的文件系统（FAT、exFAT 等）上先看再改名，两步之间别处写进输出会被覆盖；要杜绝时换成各平台
        // 不覆盖的改名（renameat2、renamex_np、MoveFileEx）。
        Err(_) => {
            if exists(output).await? {
                remove(&marker).await?;
                return Err(output_taken(output));
            }
            tokio::fs::rename(source, output)
                .await
                .map_err(|error| Stop::disk(output, &error))
        }
    }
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

/// 网页视频任务停下的结果对应的状态与完成时的结果。
pub(super) fn ending(outcome: Outcome) -> (crate::Status, Option<Finished>) {
    match outcome {
        Outcome::Finished(finished) => (crate::Status::Done, Some(finished)),
        Outcome::Paused => (crate::Status::Paused, None),
        Outcome::Failed(failure) => (crate::Status::Failed(failure), None),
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
        assert!(placed(&work, &source, &output).await.is_err());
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
        assert!(!placed(&work, &source, &output).await.ok().unwrap());
        let other = output.with_extension("mkv");
        std::fs::write(&other, b"unrelated").unwrap();
        for old in ["", output.to_str().unwrap()] {
            std::fs::write(&marker, old).unwrap();
            assert!(
                !placed(&work, &work.join("merged.mkv"), &other)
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
        assert!(placed(&work, &merged, &other).await.ok().unwrap());
        assert!(!merged.exists());
        assert_eq!(std::fs::read(&other).unwrap(), b"ours");
        std::fs::write(&marker, b"").unwrap();
        assert!(placed(&work, &source, &output).await.ok().unwrap());
        std::fs::hard_link(&output, &source).unwrap();
        assert!(placed(&work, &source, &output).await.ok().unwrap());
        assert!(!source.exists(), "同一个文件时删掉源");
        std::fs::write(&source, b"x").unwrap();
        assert!(!placed(&work, &source, &output).await.ok().unwrap());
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
}
