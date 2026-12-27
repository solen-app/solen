//! 独立后台有损转码队列调度器、官方组件安装管理与直播预约后台巡检协程。
//!
//! 隔离与并发不变量：
//! - 锁顺序严格遵循 `store -> transcode.running`（与主服务 `store -> running` 一致），绝不反向嵌套或同线程重入；
//! - 后台有损转码队列拥有完全独立的并发槽位（默认 1，上限 2）与数据库表，绝不抢占下载或直播录制并发名额；
//! - 作业失败、取消或进程异常退出重启后，原文件完好无损，重试仅重跑转码步骤（0 字节源下载流量）；
//! - 直播预约每条持有独立取消令牌，写库带前态 SQL 守卫，取消/删除后绝不复活或产生孤儿录制任务。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use hs_m3u8_core::{CancellationToken, Source, Url};
use solen_toolbox::CancelToken;
use solen_toolbox::safety::validate_regular_input;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::{Event, Handle, Shared, lock};
use crate::live_reservation::{
    LiveReservation, LiveReservationId, LiveReservationStatus, MAX_ACTIVE_LIVE_RESERVATIONS,
    NewLiveReservation,
};
use crate::transcode::component::{self, ComponentInstallSpec};
use crate::transcode::probe::{probe_environment, resolve_active_ffmpeg};
use crate::transcode::runner::{RunTranscodeParams, run_transcode};
use crate::transcode::{
    ComponentState, NewTranscodeRequest, TranscodeConfig, TranscodeEnvReport, TranscodeError,
    TranscodeJob, TranscodeJobId, TranscodeJobStatus, unix_now,
};
use crate::transcode_store::{self, LiveReservationPatch, NewLiveReservationRow, NewTranscodeRow};
use crate::{Error, Intake, Status, TaskId, store};

/// 后台转码与直播预约运行时状态（锁序始终排在 `Shared::store` 之后，且互不嵌套）。
pub(super) struct TranscodeRuntime {
    running: Mutex<HashMap<TranscodeJobId, CancelToken>>,
    polling_reservations: Mutex<HashSet<LiveReservationId>>,
    reservation_cancels: Mutex<HashMap<LiveReservationId, CancellationToken>>,
    live_probe_cancel: CancellationToken,
    component_lock: Mutex<()>,
    wake: Arc<Notify>,
}

impl TranscodeRuntime {
    pub(super) fn new() -> Self {
        Self {
            running: Mutex::new(HashMap::new()),
            polling_reservations: Mutex::new(HashSet::new()),
            reservation_cancels: Mutex::new(HashMap::new()),
            live_probe_cancel: CancellationToken::new(),
            component_lock: Mutex::new(()),
            wake: Arc::new(Notify::new()),
        }
    }

    pub(super) fn notify(&self) {
        self.wake.notify_one();
    }

    pub(super) fn running_count(&self) -> usize {
        lock(&self.running).len()
    }

    /// 必须在已持有 `Shared::store` 锁期间调用，消除派发与取消之间的窗口。
    pub(super) fn register_running_locked(&self, id: TranscodeJobId, cancel: CancelToken) {
        lock(&self.running).insert(id, cancel);
    }

    /// 必须在已持有 `Shared::store` 锁期间调用，确保状态落盘与移除活跃令牌原子生效。
    pub(super) fn finish_running_locked(&self, id: TranscodeJobId) {
        lock(&self.running).remove(&id);
    }

    /// 仅在已持有 `Shared::store` 锁期间尝试取消运行中作业的令牌。
    pub(super) fn cancel_running_locked(&self, id: TranscodeJobId) -> bool {
        if let Some(token) = lock(&self.running).get(&id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn reservation_token(&self, id: LiveReservationId) -> CancellationToken {
        let mut map = lock(&self.reservation_cancels);
        if let Some(existing) = map.get(&id)
            && !existing.is_cancelled()
        {
            return existing.clone();
        }
        let fresh = self.live_probe_cancel.child_token();
        map.insert(id, fresh.clone());
        fresh
    }

    pub(super) fn cancel_reservation_token(&self, id: LiveReservationId) {
        if let Some(token) = lock(&self.reservation_cancels).remove(&id) {
            token.cancel();
        }
    }

    pub(super) fn cancel_all(&self) {
        self.live_probe_cancel.cancel();
        for token in lock(&self.reservation_cancels).values() {
            token.cancel();
        }
        lock(&self.reservation_cancels).clear();
        for token in lock(&self.running).values() {
            token.cancel();
        }
        self.notify();
    }
}

impl Shared {
    /// 启动时恢复因上次异常退出或断电中断的转码作业（标为 `failed` 供零源流量重试）
    /// 与停留在 `recording` 的直播预约（按是否已到 `end_at` 恢复为 `done` 或 `polling`）。
    pub(super) fn recover_transcode_on_start(&self) {
        let mut store = lock(&self.store);
        let _ = self.write_in(&mut store, |tx| {
            let _ = transcode_store::recover_interrupted_transcode_jobs(tx)?;
            let _ = transcode_store::recover_interrupted_live_reservations(tx)?;
            Ok(())
        });
    }

    /// 优雅停录正在录制的直播任务；若任务仍处于准备中或排队中，则直接取消/暂停，防止漏停导致无限录制。
    pub(super) fn stop_or_pause_task(&self, id: TaskId) {
        let mut store = lock(&self.store);
        if let Some(running) = lock(&self.running).get(&id) {
            match &running.control {
                super::Control::Hls(_)
                | super::Control::HlsLive { .. }
                | super::Control::FlvLive { .. } => {
                    running.control.stop();
                }
                _ => {
                    running.control.cancel();
                }
            }
            return;
        }
        if lock(&self.discarding).contains(&id) {
            return;
        }
        if let Ok(task) = self.task_in(&mut store, id)
            && matches!(task.status, Status::Queued | Status::Waiting(_))
        {
            if matches!(task.status, Status::Waiting(_)) {
                lock(&self.offers).remove(&id);
                self.events.send(Event::Stage { id, stage: None });
            }
            let ending = super::Ending::of(Status::Paused);
            let saved = self.save_in(&mut store, id, &ending);
            self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
        }
    }
}

/// 独立的后台有损转码队列调度循环（不占用下载并发槽位）。
pub(super) async fn run_transcode_queue(shared: Weak<Shared>) {
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        if strong.closed.load(Ordering::Relaxed) {
            return;
        }

        // 在同一把 store 锁内原子校验 closed、读取配置、出队标 running 并注册 CancelToken，
        // 彻底消除 Service::close() 孤儿 FFmpeg 与 transcode_cancel() 取消丢失竞态。
        let dispatched: Vec<(TranscodeJob, TranscodeConfig, CancelToken)> = {
            let mut store = lock(&strong.store);
            if strong.closed.load(Ordering::Relaxed) {
                return;
            }
            let config = store
                .transaction()
                .and_then(|tx| transcode_store::load_config(&tx))
                .unwrap_or_default();
            let max_slots = usize::from(config.max_concurrent.clamp(1, 2));
            let active = strong.transcode.running_count();
            let mut batch = Vec::new();
            if active < max_slots {
                let free = max_slots - active;
                let queued = store
                    .transaction()
                    .and_then(|tx| transcode_store::next_queued_transcode_jobs(&tx, free))
                    .unwrap_or_default();
                for job in queued {
                    if strong.transcode.running_count() >= max_slots {
                        break;
                    }
                    let marked = strong.write_in(&mut store, |tx| {
                        transcode_store::mark_transcode_running(tx, job.id)
                    });
                    if let Ok(Some(running_job)) = marked {
                        let cancel = CancelToken::new();
                        strong
                            .transcode
                            .register_running_locked(running_job.id, cancel.clone());
                        batch.push((running_job, config.clone(), cancel));
                    }
                }
            }
            batch
        };

        for (running_job, config, cancel) in dispatched {
            strong
                .events
                .send(Event::TranscodeChanged(Box::new(running_job.clone())));
            spawn_transcode_worker(strong.clone(), running_job, config, cancel);
        }

        let wake = strong.transcode.wake.clone();
        drop(strong);
        tokio::select! {
            () = wake.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

fn spawn_transcode_worker(
    shared: Arc<Shared>,
    job: TranscodeJob,
    config: TranscodeConfig,
    cancel: CancelToken,
) {
    let job_id = job.id;
    let runtime = shared.runtime.clone();
    let tracker = shared.tracker.clone();
    tracker.spawn_on(
        async move {
            let shared_for_blocking = Arc::clone(&shared);
            let cancel_for_blocking = cancel.clone();
            let job_for_blocking = job.clone();
            let config_for_blocking = config.clone();
            let join = tokio::task::spawn_blocking(move || {
                if cancel_for_blocking.is_cancelled() {
                    return Err(TranscodeError::Cancelled);
                }
                // 首次运行立即在后台线程计算并落库锁定原件 SHA-256，确保后续任何失败/取消/断电重试均严格校验原件未被篡改
                let mut freshly_locked_sha: Option<String> = None;
                if job_for_blocking.source_sha256.is_none() {
                    let _ = validate_regular_input(&job_for_blocking.source_path)?;
                    let sha = component::sha256_file(&job_for_blocking.source_path)?;
                    {
                        let mut store = lock(&shared_for_blocking.store);
                        let _ = shared_for_blocking.write_in(&mut store, |tx| {
                            transcode_store::lock_transcode_source_sha256(tx, job_id, &sha)
                        });
                    }
                    freshly_locked_sha = Some(sha);
                }
                let ffmpeg =
                    resolve_active_ffmpeg(&shared_for_blocking.data_dir, &config_for_blocking)?;
                let prefer_hw = job_for_blocking
                    .prefer_hw_accel
                    .unwrap_or(config_for_blocking.prefer_hw_accel);
                let expected_sha = job_for_blocking
                    .source_sha256
                    .as_deref()
                    .or(freshly_locked_sha.as_deref());
                let params = RunTranscodeParams {
                    ffmpeg: &ffmpeg,
                    config: &config_for_blocking,
                    source_path: &job_for_blocking.source_path,
                    expected_source_sha256: expected_sha,
                    precomputed_source_sha256: freshly_locked_sha.as_deref(),
                    preset: &job_for_blocking.preset,
                    output_dir: job_for_blocking.output_dir.as_deref(),
                    output_name: job_for_blocking.output_name.as_deref(),
                    conflict: job_for_blocking.conflict,
                    prefer_hw_accel: prefer_hw,
                    cancel: &cancel_for_blocking,
                };
                run_transcode(&params, |progress| {
                    let updated = {
                        let mut store = lock(&shared_for_blocking.store);
                        shared_for_blocking.write_in(&mut store, |tx| {
                            transcode_store::update_transcode_progress(
                                tx,
                                job_id,
                                progress.permille,
                                progress.stage,
                                progress.encoder_used.as_deref(),
                                progress.hw_accel,
                            )
                        })
                    };
                    if let Ok(Some(snap)) = updated {
                        shared_for_blocking
                            .events
                            .send(Event::TranscodeChanged(Box::new(snap)));
                    }
                })
            })
            .await;

            // 在同一 store 锁内落盘终态（带 status = 'running' 守卫）并移除 running 令牌，避免取消竞态
            let updated = {
                let mut store = lock(&shared.store);
                let res = match join {
                    Ok(Ok(outcome)) => shared.write_in(&mut store, |tx| {
                        transcode_store::mark_transcode_done(
                            tx,
                            job_id,
                            &outcome.final_path,
                            outcome.output_bytes,
                            &outcome.encoder_used,
                            outcome.hw_accel,
                            &outcome.source_sha256,
                        )
                    }),
                    Ok(Err(TranscodeError::Cancelled)) => shared.write_in(&mut store, |tx| {
                        transcode_store::mark_transcode_cancelled_if_status(
                            tx,
                            job_id,
                            TranscodeJobStatus::Running,
                        )
                    }),
                    Ok(Err(err)) => {
                        let kind = err.kind_code().to_owned();
                        let msg = err.to_string();
                        shared.write_in(&mut store, |tx| {
                            transcode_store::mark_transcode_failed(tx, job_id, &kind, &msg, None)
                        })
                    }
                    Err(err) => {
                        let msg = format!("后台转码工作线程异常中止：{err}");
                        shared.write_in(&mut store, |tx| {
                            transcode_store::mark_transcode_failed(
                                tx, job_id, "aborted", &msg, None,
                            )
                        })
                    }
                };
                shared.transcode.finish_running_locked(job_id);
                res
            };
            shared.transcode.notify();
            if let Ok(Some(snap)) = updated {
                shared.events.send(Event::TranscodeChanged(Box::new(snap)));
            }
        },
        &runtime,
    );
}

struct LiveProbeGuard {
    shared: Arc<Shared>,
    id: LiveReservationId,
}

impl Drop for LiveProbeGuard {
    fn drop(&mut self) {
        if lock(&self.shared.transcode.polling_reservations).remove(&self.id) {
            self.shared.events.send(Event::LiveReservationProbing {
                id: self.id,
                probing: false,
            });
        }
    }
}

// --- 直播预约后台调度巡检 ---

/// 每秒由 `run_scheduler` 驱动：检查全部活跃直播预约（等待开播 → 轻量探活 → 自动开录 → 定时分段 / 到点收尾）。
/// 所有网络 I/O 与建单均派发至异步任务执行，绝不阻塞 `run_scheduler` 主循环。
pub(super) async fn poll_live_reservations(shared: &Arc<Shared>) {
    let now = unix_now();
    let active = {
        let mut store = lock(&shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::list_active_live_reservations(&tx))
            .unwrap_or_default()
    };
    if active.is_empty() {
        return;
    }

    for res in active {
        if shared.closed.load(Ordering::Relaxed) {
            return;
        }
        match res.status {
            LiveReservationStatus::Waiting => {
                if let Some(end_at) = res.end_at
                    && now >= end_at
                {
                    shared.transcode.cancel_reservation_token(res.id);
                    finish_reservation(
                        shared,
                        &res,
                        &[LiveReservationStatus::Waiting],
                        LiveReservationStatus::Done,
                        None,
                        now,
                    );
                } else if now >= res.start_at {
                    let patch = LiveReservationPatch {
                        status: LiveReservationStatus::Polling,
                        start_at: None,
                        active_task_id: None,
                        segment_started_at: None,
                        recorded_task_ids: &res.recorded_task_ids,
                        last_probe_at: res.last_probe_at,
                        last_error: None,
                        finished_at: None,
                    };
                    apply_reservation_patch_guarded(
                        shared,
                        res.id,
                        &[LiveReservationStatus::Waiting],
                        &patch,
                    );
                }
            }
            LiveReservationStatus::Polling => {
                if let Some(end_at) = res.end_at
                    && now >= end_at
                {
                    shared.transcode.cancel_reservation_token(res.id);
                    finish_reservation(
                        shared,
                        &res,
                        &[LiveReservationStatus::Polling],
                        LiveReservationStatus::Done,
                        None,
                        now,
                    );
                    continue;
                }
                let wait_deadline = res
                    .start_at
                    .saturating_add(i64::from(res.max_wait_minutes) * 60);
                if now > wait_deadline && (res.end_at.is_none() || res.recorded_task_ids.is_empty())
                {
                    if lock(&shared.transcode.polling_reservations).contains(&res.id) {
                        continue;
                    }
                    shared.transcode.cancel_reservation_token(res.id);
                    let reason = if res.recorded_task_ids.is_empty() {
                        "超过最长等待时间，直播间仍未开播"
                    } else {
                        "超过最长等待时间，直播间未恢复开播"
                    };
                    finish_reservation(
                        shared,
                        &res,
                        &[LiveReservationStatus::Polling],
                        LiveReservationStatus::Failed,
                        Some(reason),
                        now,
                    );
                    continue;
                }
                let due = res.last_probe_at.is_none_or(|last| {
                    now.saturating_sub(last) >= i64::from(res.poll_interval_secs)
                });
                if !due {
                    continue;
                }
                if !lock(&shared.transcode.polling_reservations).insert(res.id) {
                    continue;
                }
                shared.events.send(Event::LiveReservationProbing {
                    id: res.id,
                    probing: true,
                });
                let cancel = shared.transcode.reservation_token(res.id);
                let strong = Arc::clone(shared);
                let guard = LiveProbeGuard {
                    shared: Arc::clone(shared),
                    id: res.id,
                };
                let res_clone = res.clone();
                let tracker = shared.tracker.clone();
                let runtime = shared.runtime.clone();
                tracker.spawn_on(
                    async move {
                        let _guard = guard;
                        probe_and_start_live_reservation(strong, res_clone, cancel).await;
                    },
                    &runtime,
                );
            }
            LiveReservationStatus::Recording => {
                handle_recording_reservation(shared, &res, now);
            }
            LiveReservationStatus::Done
            | LiveReservationStatus::Failed
            | LiveReservationStatus::Cancelled => {}
        }
    }
}

async fn probe_and_start_live_reservation(
    shared: Arc<Shared>,
    res: LiveReservation,
    cancel: CancellationToken,
) {
    if cancel.is_cancelled() || shared.closed.load(Ordering::Relaxed) {
        return;
    }
    let now = unix_now();
    let headers = {
        let mut store = lock(&shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::get_live_reservation_headers(&tx, res.id))
            .unwrap_or_default()
    };
    let proxy = shared
        .settings()
        .map(|s| s.proxy)
        .unwrap_or(hs_m3u8_core::Proxy::Direct);
    let Ok(url) = Url::parse(&res.url) else {
        finish_reservation(
            &shared,
            &res,
            &[LiveReservationStatus::Polling],
            LiveReservationStatus::Failed,
            Some("直播地址无效"),
            now,
        );
        return;
    };

    let mut source = Source::new(url.clone());
    source.http.headers = headers.clone();
    source.http.proxy = proxy;

    // 轻量探测是否开播，受单条预约取消令牌、全局退出与 15 秒超时共同约束
    let probe_fut = tokio::time::timeout(Duration::from_secs(15), shared.engine.probe(&source));
    let Some(probe_res) = cancel.run_until_cancelled(probe_fut).await else {
        return;
    };
    if cancel.is_cancelled() || shared.closed.load(Ordering::Relaxed) {
        return;
    }

    match probe_res {
        Ok(Ok(info)) => {
            if !info.live {
                finish_reservation(
                    &shared,
                    &res,
                    &[LiveReservationStatus::Polling],
                    LiveReservationStatus::Failed,
                    Some("目标地址为点播内容而非直播流，已停止预约监测"),
                    now,
                );
                return;
            }
            // 检测到真实直播上线：自动建单开录；若建单期间预约被取消/删除，立即回收该孤儿任务
            if let Err(err) = start_reservation_segment(
                &shared,
                &res,
                &[LiveReservationStatus::Polling],
                url,
                headers,
                now,
                &cancel,
            )
            .await
            {
                if cancel.is_cancelled() || shared.closed.load(Ordering::Relaxed) {
                    return;
                }
                let err_msg = format!("开播后自动建单失败：{err}");
                let patch = LiveReservationPatch {
                    status: LiveReservationStatus::Polling,
                    start_at: None,
                    active_task_id: None,
                    segment_started_at: None,
                    recorded_task_ids: &res.recorded_task_ids,
                    last_probe_at: Some(now),
                    last_error: Some(&err_msg),
                    finished_at: None,
                };
                apply_reservation_patch_guarded(
                    &shared,
                    res.id,
                    &[LiveReservationStatus::Polling],
                    &patch,
                );
            }
        }
        Ok(Err(err)) => {
            let err_msg = format!("尚未开播或流不可达：{err}");
            let patch = LiveReservationPatch {
                status: LiveReservationStatus::Polling,
                start_at: None,
                active_task_id: None,
                segment_started_at: None,
                recorded_task_ids: &res.recorded_task_ids,
                last_probe_at: Some(now),
                last_error: Some(&err_msg),
                finished_at: None,
            };
            apply_reservation_patch_guarded(
                &shared,
                res.id,
                &[LiveReservationStatus::Polling],
                &patch,
            );
        }
        Err(_) => {
            let patch = LiveReservationPatch {
                status: LiveReservationStatus::Polling,
                start_at: None,
                active_task_id: None,
                segment_started_at: None,
                recorded_task_ids: &res.recorded_task_ids,
                last_probe_at: Some(now),
                last_error: Some("探活超时，将在下个周期重试"),
                finished_at: None,
            };
            apply_reservation_patch_guarded(
                &shared,
                res.id,
                &[LiveReservationStatus::Polling],
                &patch,
            );
        }
    }
}

async fn start_reservation_segment(
    shared: &Arc<Shared>,
    res: &LiveReservation,
    expected_from: &[LiveReservationStatus],
    url: Url,
    headers: Vec<(String, String)>,
    now: i64,
    cancel: &CancellationToken,
) -> Result<TaskId, Error> {
    if cancel.is_cancelled() || shared.closed.load(Ordering::Relaxed) {
        return Err(Error::Closed);
    }
    let intake = Intake {
        url,
        headers,
        post_body: None,
        folder: res.folder.clone(),
    };
    let postprocess = match res.postprocess_preset_id.as_deref() {
        None => None,
        Some("none") => Some(crate::TaskPostprocessBinding::None),
        Some(preset_id) => {
            // 预设可能在预约创建后被用户删除；此时自动降级为 Auto，绝不阻断直播开播录制
            let exists = {
                let mut store = lock(&shared.store);
                store
                    .transaction()
                    .and_then(|tx| crate::postprocess_store::get_preset(&tx, preset_id))
                    .ok()
                    .flatten()
                    .is_some()
            };
            if exists {
                Some(crate::TaskPostprocessBinding::Preset {
                    preset_id: preset_id.to_owned(),
                })
            } else {
                None
            }
        }
    };
    let task = shared
        .add_with_options(
            intake,
            super::AddOptions {
                postprocess,
                ..Default::default()
            },
            now,
        )
        .await?;
    let mut recorded = res.recorded_task_ids.clone();
    recorded.push(task.id);
    let patch = LiveReservationPatch {
        status: LiveReservationStatus::Recording,
        start_at: None,
        active_task_id: Some(task.id),
        segment_started_at: Some(now),
        recorded_task_ids: &recorded,
        last_probe_at: Some(now),
        last_error: None,
        finished_at: None,
    };
    // 强状态守卫更新：若建单期间预约已被取消或删除（更新 0 行），立即停止刚建出的孤儿录制任务
    let committed = if cancel.is_cancelled() || shared.closed.load(Ordering::Relaxed) {
        false
    } else {
        apply_reservation_patch_guarded(shared, res.id, expected_from, &patch)
    };
    if !committed {
        shared.stop_or_pause_task(task.id);
        return Err(Error::Closed);
    }
    Ok(task.id)
}

fn handle_recording_reservation(shared: &Arc<Shared>, res: &LiveReservation, now: i64) {
    // 1. 到达计划结束时间：优雅停录当前分段（准备中/排队中则取消暂停）并标记预约完成
    if let Some(end_at) = res.end_at
        && now >= end_at
    {
        if let Some(tid) = res.active_task_id {
            shared.stop_or_pause_task(tid);
        }
        shared.transcode.cancel_reservation_token(res.id);
        finish_reservation(
            shared,
            res,
            &[LiveReservationStatus::Recording],
            LiveReservationStatus::Done,
            None,
            now,
        );
        return;
    }

    // 2. 定时分段收尾：派发至后台异步任务切段，绝不阻塞 run_scheduler 主循环
    if let (Some(seg_mins), Some(seg_started), Some(tid)) = (
        res.segment_minutes,
        res.segment_started_at,
        res.active_task_id,
    ) && now.saturating_sub(seg_started) >= i64::from(seg_mins) * 60
    {
        if !lock(&shared.transcode.polling_reservations).insert(res.id) {
            return;
        }
        shared.stop_or_pause_task(tid);
        let cancel = shared.transcode.reservation_token(res.id);
        let strong = Arc::clone(shared);
        let res_clone = res.clone();
        let tracker = shared.tracker.clone();
        let runtime = shared.runtime.clone();
        tracker.spawn_on(
            async move {
                let headers = {
                    let mut store = lock(&strong.store);
                    store
                        .transaction()
                        .and_then(|tx| {
                            transcode_store::get_live_reservation_headers(&tx, res_clone.id)
                        })
                        .unwrap_or_default()
                };
                let ok = if let Ok(url) = Url::parse(&res_clone.url) {
                    start_reservation_segment(
                        &strong,
                        &res_clone,
                        &[LiveReservationStatus::Recording],
                        url,
                        headers,
                        now,
                        &cancel,
                    )
                    .await
                    .is_ok()
                } else {
                    false
                };
                if !ok && !cancel.is_cancelled() && !strong.closed.load(Ordering::Relaxed) {
                    let patch = LiveReservationPatch {
                        status: LiveReservationStatus::Polling,
                        start_at: Some(now),
                        active_task_id: None,
                        segment_started_at: None,
                        recorded_task_ids: &res_clone.recorded_task_ids,
                        last_probe_at: Some(now),
                        last_error: Some("分段切换时拉起新录制失败，等待重连"),
                        finished_at: None,
                    };
                    apply_reservation_patch_guarded(
                        &strong,
                        res_clone.id,
                        &[LiveReservationStatus::Recording],
                        &patch,
                    );
                }
                lock(&strong.transcode.polling_reservations).remove(&res_clone.id);
            },
            &runtime,
        );
        return;
    }

    // 3. 核查关联任务终态，严格区分用户手动暂停、无结束时间自然下播与断流重连
    let task_status = if let Some(tid) = res.active_task_id {
        let mut store = lock(&shared.store);
        store
            .transaction()
            .and_then(|tx| store::get(&tx, tid))
            .ok()
            .flatten()
            .map(|t| t.status)
    } else {
        None
    };
    match task_status {
        Some(Status::Paused) => {
            // 用户手动暂停当前录制：尊重用户操作，将预约置为已取消而绝不重复建单
            shared.transcode.cancel_reservation_token(res.id);
            finish_reservation(
                shared,
                res,
                &[LiveReservationStatus::Recording],
                LiveReservationStatus::Cancelled,
                Some("关联录制任务已由用户手动暂停"),
                now,
            );
        }
        Some(Status::Done) | None => {
            if res.end_at.is_some_and(|end| now < end) {
                // 设定了明确结束时间且尚未到点：回到 Polling 守候复播
                let patch = LiveReservationPatch {
                    status: LiveReservationStatus::Polling,
                    start_at: None,
                    active_task_id: None,
                    segment_started_at: None,
                    recorded_task_ids: &res.recorded_task_ids,
                    last_probe_at: Some(now),
                    last_error: None,
                    finished_at: None,
                };
                apply_reservation_patch_guarded(
                    shared,
                    res.id,
                    &[LiveReservationStatus::Recording],
                    &patch,
                );
            } else {
                // 无结束时间限制且本场录制已自然完成：直接收尾为 Done，杜绝永久轮询
                shared.transcode.cancel_reservation_token(res.id);
                finish_reservation(
                    shared,
                    res,
                    &[LiveReservationStatus::Recording],
                    LiveReservationStatus::Done,
                    None,
                    now,
                );
            }
        }
        Some(Status::Failed(_)) => {
            if res.end_at.is_some_and(|end| now < end) {
                let patch = LiveReservationPatch {
                    status: LiveReservationStatus::Polling,
                    start_at: None,
                    active_task_id: None,
                    segment_started_at: None,
                    recorded_task_ids: &res.recorded_task_ids,
                    last_probe_at: Some(now),
                    last_error: Some("录制中断，等待自动重连"),
                    finished_at: None,
                };
                apply_reservation_patch_guarded(
                    shared,
                    res.id,
                    &[LiveReservationStatus::Recording],
                    &patch,
                );
            } else {
                shared.transcode.cancel_reservation_token(res.id);
                finish_reservation(
                    shared,
                    res,
                    &[LiveReservationStatus::Recording],
                    LiveReservationStatus::Failed,
                    Some("直播录制异常中断"),
                    now,
                );
            }
        }
        Some(
            Status::Running
            | Status::Preparing
            | Status::Queued
            | Status::Waiting(_)
            | Status::DiscardUnfinished,
        ) => {}
    }
}

fn finish_reservation(
    shared: &Arc<Shared>,
    res: &LiveReservation,
    expected_from: &[LiveReservationStatus],
    status: LiveReservationStatus,
    error: Option<&str>,
    now: i64,
) {
    let patch = LiveReservationPatch {
        status,
        start_at: None,
        active_task_id: None,
        segment_started_at: None,
        recorded_task_ids: &res.recorded_task_ids,
        last_probe_at: Some(now),
        last_error: error,
        finished_at: Some(now),
    };
    apply_reservation_patch_guarded(shared, res.id, expected_from, &patch);
}

fn apply_reservation_patch_guarded(
    shared: &Arc<Shared>,
    id: LiveReservationId,
    expected_from: &[LiveReservationStatus],
    patch: &LiveReservationPatch<'_>,
) -> bool {
    let updated = {
        let mut store = lock(&shared.store);
        shared.write_in(&mut store, |tx| {
            transcode_store::update_live_reservation_state_guarded(tx, id, expected_from, patch)
        })
    };
    if let Ok(Some(snap)) = updated {
        shared
            .events
            .send(Event::LiveReservationChanged(Box::new(snap)));
        true
    } else {
        false
    }
}

// --- Handle 公开接口 ---

impl Handle {
    /// 读取后台有损转码配置。
    pub fn transcode_config(&self) -> Result<TranscodeConfig, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::load_config(&tx))
    }

    /// 更新并持久化后台有损转码配置（并发上限、引擎来源、自定义 FFmpeg 路径、硬件加速偏好、最低磁盘预留）。
    pub fn set_transcode_config(&self, config: TranscodeConfig) -> Result<TranscodeConfig, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        config
            .check()
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let mut store = lock(&self.shared.store);
        self.shared
            .write_in(&mut store, |tx| transcode_store::save_config(tx, &config))?;
        self.shared.transcode.notify();
        self.shared
            .events
            .send(Event::TranscodeConfigChanged(Box::new(config.clone())));
        Ok(config)
    }

    /// 离线探测当前转码环境（官方组件状态、本机 PATH / 自定义 FFmpeg 版本与全部硬件编码器）。
    pub fn transcode_probe_env(&self) -> JoinHandle<Result<TranscodeEnvReport, Error>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            let config = {
                let mut store = lock(&shared.store);
                store
                    .transaction()
                    .and_then(|tx| transcode_store::load_config(&tx))?
            };
            Ok(probe_environment(&shared.data_dir, &config))
        })
    }

    /// 从本地已签名压缩包安装官方转码组件（互斥串行化、单句柄防 TOCTOU 验签、解压并冒烟验活）。
    pub fn transcode_install_component_archive(
        &self,
        spec: ComponentInstallSpec,
    ) -> JoinHandle<Result<ComponentState, TranscodeError>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            if shared.closed.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            let guard = lock(&shared.transcode.component_lock);
            let state = component::install_verified_archive(&shared.data_dir, &spec)?;
            drop(guard);
            shared.transcode.notify();
            emit_config_changed(&shared);
            Ok(state)
        })
    }

    /// 回退官方转码组件至上一已安装版本。
    pub fn transcode_rollback_component(
        &self,
    ) -> JoinHandle<Result<ComponentState, TranscodeError>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            if shared.closed.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            let guard = lock(&shared.transcode.component_lock);
            let state = component::rollback_component(&shared.data_dir)?;
            drop(guard);
            shared.transcode.notify();
            emit_config_changed(&shared);
            Ok(state)
        })
    }

    /// 卸载官方转码组件（不影响用户自定义本机 FFmpeg）。
    pub fn transcode_uninstall_component(&self) -> JoinHandle<Result<(), TranscodeError>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            if shared.closed.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            let guard = lock(&shared.transcode.component_lock);
            component::uninstall_component(&shared.data_dir)?;
            drop(guard);
            emit_config_changed(&shared);
            Ok(())
        })
    }

    /// 提交一条后台有损转码作业（轻量入队校验，不阻塞 UI/控制面；SHA-256 由后台 worker 首次启动时计算并锁定）。
    pub fn transcode_enqueue(&self, request: NewTranscodeRequest) -> Result<TranscodeJob, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if !request.source_path.is_absolute() {
            return Err(Error::InvalidInput("源文件必须为绝对路径".to_owned()));
        }
        // 轻量 stat 校验：拒绝目录、FIFO 管道与设备文件，避免挂起
        validate_regular_input(&request.source_path)
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        if let Some(dir) = &request.output_dir
            && !dir.is_absolute()
        {
            return Err(Error::InvalidInput("输出目录必须为绝对路径".to_owned()));
        }
        if let Some(name) = request.output_name.as_deref() {
            let trimmed = name.trim();
            if trimmed.is_empty()
                || trimmed.contains(['/', '\\'])
                || trimmed == "."
                || trimmed == ".."
            {
                return Err(Error::InvalidInput(
                    "输出文件名不合法（不得为空、含路径分隔符或相对目录名）".to_owned(),
                ));
            }
        }
        request
            .preset
            .validate()
            .map_err(|e| Error::InvalidInput(e.to_string()))?;

        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let job = self.shared.write_in(&mut store, |tx| {
            transcode_store::insert_transcode_job(
                tx,
                &NewTranscodeRow {
                    source_task_id: request.source_task_id,
                    source_path: &request.source_path,
                    source_sha256: None,
                    preset: &request.preset,
                    output_dir: request.output_dir.as_deref(),
                    output_name: request.output_name.as_deref(),
                    conflict: request.conflict,
                    prefer_hw_accel: request.prefer_hw_accel,
                },
            )
        })?;
        self.shared.transcode.notify();
        self.shared
            .events
            .send(Event::TranscodeChanged(Box::new(job.clone())));
        Ok(job)
    }

    /// 重试一条失败或已取消的后台转码作业（仅重跑转码步骤，零源下载流量）。
    pub fn transcode_retry(&self, id: TranscodeJobId) -> Result<TranscodeJob, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let mut store = lock(&self.shared.store);
        let updated = self.shared.write_in(&mut store, |tx| {
            transcode_store::requeue_transcode_job(tx, id)
        })?;
        let Some(job) = updated else {
            return Err(Error::InvalidInput(format!(
                "转码作业 #{} 不存在或当前状态不允许重试",
                id.0
            )));
        };
        self.shared.transcode.notify();
        self.shared
            .events
            .send(Event::TranscodeChanged(Box::new(job.clone())));
        Ok(job)
    }

    /// 取消排队中或运行中的转码作业（先锁 `store` 再查 `running`，杜绝竞态与对历史失败项误发事件）。
    pub fn transcode_cancel(&self, id: TranscodeJobId) -> Result<bool, Error> {
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if self.shared.transcode.cancel_running_locked(id) {
            return Ok(true);
        }
        let updated = self.shared.write_in(&mut store, |tx| {
            transcode_store::mark_transcode_cancelled_if_status(tx, id, TranscodeJobStatus::Queued)
        })?;
        if let Some(job) = updated {
            self.shared
                .events
                .send(Event::TranscodeChanged(Box::new(job)));
            return Ok(true);
        }
        Ok(false)
    }

    /// 删除一条已结束的转码作业记录（不删除任何成品或原文件）。
    pub fn transcode_remove(&self, id: TranscodeJobId) -> Result<bool, Error> {
        let mut store = lock(&self.shared.store);
        self.shared.write_in(&mut store, |tx| {
            transcode_store::delete_transcode_job(tx, id)
        })
    }

    /// 清除所有已完成/失败/已取消的转码历史记录。
    pub fn transcode_clear_finished(&self) -> Result<usize, Error> {
        let mut store = lock(&self.shared.store);
        self.shared
            .write_in(&mut store, transcode_store::clear_finished_transcode_jobs)
    }

    /// 列出转码队列与历史快照（按编号降序）。
    pub fn transcode_list(&self) -> Result<Vec<TranscodeJob>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::list_transcode_jobs(&tx))
    }

    /// 查询单条转码作业快照。
    pub fn transcode_get(&self, id: TranscodeJobId) -> Result<Option<TranscodeJob>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::get_transcode_job(&tx, id))
    }

    // --- 直播预约公开接口 ---

    /// 新建一条直播预约（支持定时开播监测、自动开录、定时分段与无人值守到点收尾）。
    pub fn live_reservation_create(
        &self,
        request: NewLiveReservation,
    ) -> Result<LiveReservation, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let parsed_url = request.validate()?;
        let folder = match request.folder {
            Some(dir) => dir,
            None => self.settings()?.folder.ok_or_else(|| {
                Error::InvalidInput("请指定直播预约保存目录或先配置默认下载目录".to_owned())
            })?,
        };
        if !folder.is_absolute() {
            return Err(Error::RelativeFolder(folder));
        }
        let title = if request.title.trim().is_empty() {
            crate::naming::title_of(&parsed_url)
        } else {
            request.title.trim().to_owned()
        };
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let reservation = self.shared.write_in(&mut store, |tx| {
            let active_count = transcode_store::list_active_live_reservations(tx)?.len();
            if active_count >= MAX_ACTIVE_LIVE_RESERVATIONS {
                return Err(Error::InvalidInput(format!(
                    "活跃直播预约最多同时保留 {MAX_ACTIVE_LIVE_RESERVATIONS} 条"
                )));
            }
            let normalized_preset = request
                .postprocess_preset_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(pid) = normalized_preset
                && pid != "none"
            {
                crate::postprocess::validate_preset_id(pid)?;
                if crate::postprocess_store::get_preset(tx, pid)?.is_none() {
                    return Err(Error::InvalidInput(format!("未找到流水线预设：{pid}")));
                }
            }
            transcode_store::insert_live_reservation(
                tx,
                &NewLiveReservationRow {
                    title: &title,
                    url: parsed_url.as_str(),
                    headers: &request.headers,
                    folder: &folder,
                    start_at: request.start_at,
                    end_at: request.end_at,
                    segment_minutes: request.segment_minutes,
                    poll_interval_secs: request.poll_interval_secs,
                    max_wait_minutes: request.max_wait_minutes,
                    postprocess_preset_id: normalized_preset,
                },
            )
        })?;
        self.shared.schedule_wake.notify_one();
        self.shared
            .events
            .send(Event::LiveReservationChanged(Box::new(reservation.clone())));
        Ok(reservation)
    }

    /// 取消一条直播预约；立即中止在途探活并优雅停录/暂停正在准备或录制的关联任务。
    pub fn live_reservation_cancel(
        &self,
        id: LiveReservationId,
    ) -> Result<Option<LiveReservation>, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        self.shared.transcode.cancel_reservation_token(id);
        let now = unix_now();
        let (updated, active_tid, changed) = {
            let mut store = lock(&self.shared.store);
            let existing = store
                .transaction()
                .and_then(|tx| transcode_store::get_live_reservation(&tx, id))?;
            let Some(res) = existing else {
                return Ok(None);
            };
            let tid = res.active_task_id;
            if res.status.is_active() {
                let saved = self.shared.write_in(&mut store, |tx| {
                    transcode_store::update_live_reservation_state_guarded(
                        tx,
                        id,
                        &[
                            LiveReservationStatus::Waiting,
                            LiveReservationStatus::Polling,
                            LiveReservationStatus::Recording,
                        ],
                        &LiveReservationPatch {
                            status: LiveReservationStatus::Cancelled,
                            start_at: None,
                            active_task_id: None,
                            segment_started_at: None,
                            recorded_task_ids: &res.recorded_task_ids,
                            last_probe_at: res.last_probe_at,
                            last_error: None,
                            finished_at: Some(now),
                        },
                    )
                })?;
                let changed = saved.is_some();
                (saved, tid, changed)
            } else {
                // 已处于终态的记录不再重发事件，避免误触发 AfterQueueAction 的失败门禁
                (Some(res), tid, false)
            }
        };
        if let Some(tid) = active_tid {
            self.shared.stop_or_pause_task(tid);
        }
        if changed && let Some(snap) = &updated {
            self.shared
                .events
                .send(Event::LiveReservationChanged(Box::new(snap.clone())));
        }
        Ok(updated)
    }

    /// 查询指定直播预约当前是否正处于后台开播探活请求中。
    pub fn is_live_reservation_probing(&self, id: LiveReservationId) -> bool {
        lock(&self.shared.transcode.polling_reservations).contains(&id)
    }

    /// 立即对指定直播预约发起一次开播探测（`waiting` 提前进入 `polling`，`failed` 重置等待窗口并恢复 `polling`；若检测到开播立即自动建单录制）。
    pub fn live_reservation_probe_now(
        &self,
        id: LiveReservationId,
    ) -> Result<LiveReservation, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let (reservation, changed) = {
            let mut store = lock(&self.shared.store);
            if self.shared.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            self.shared.write_in(&mut store, |tx| {
                transcode_store::prepare_live_reservation_probe_now(
                    tx,
                    id,
                    MAX_ACTIVE_LIVE_RESERVATIONS,
                )
            })?
        };
        if changed {
            self.shared
                .events
                .send(Event::LiveReservationChanged(Box::new(reservation.clone())));
        }
        if lock(&self.shared.transcode.polling_reservations).insert(reservation.id) {
            self.shared.events.send(Event::LiveReservationProbing {
                id: reservation.id,
                probing: true,
            });
            let cancel = self.shared.transcode.reservation_token(reservation.id);
            let strong = Arc::clone(&self.shared);
            let guard = LiveProbeGuard {
                shared: Arc::clone(&self.shared),
                id: reservation.id,
            };
            let res_clone = reservation.clone();
            let tracker = self.shared.tracker.clone();
            let runtime = self.shared.runtime.clone();
            tracker.spawn_on(
                async move {
                    let _guard = guard;
                    probe_and_start_live_reservation(strong, res_clone, cancel).await;
                },
                &runtime,
            );
        }
        Ok(reservation)
    }

    /// 删除一条直播预约记录（若活跃会先取消探活并停录/暂停关联任务）。
    pub fn live_reservation_remove(&self, id: LiveReservationId) -> Result<bool, Error> {
        let _ = self.live_reservation_cancel(id)?;
        let removed = {
            let mut store = lock(&self.shared.store);
            self.shared.write_in(&mut store, |tx| {
                transcode_store::delete_live_reservation(tx, id)
            })?
        };
        if removed {
            self.shared
                .events
                .send(Event::LiveReservationRemoved { id });
        }
        Ok(removed)
    }

    /// 列出所有直播预约。
    pub fn live_reservation_list(&self) -> Result<Vec<LiveReservation>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::list_live_reservations(&tx))
    }

    /// 查询单条直播预约。
    pub fn live_reservation_get(
        &self,
        id: LiveReservationId,
    ) -> Result<Option<LiveReservation>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::get_live_reservation(&tx, id))
    }
}

fn emit_config_changed(shared: &Arc<Shared>) {
    if let Ok(cfg) = {
        let mut store = lock(&shared.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::load_config(&tx))
    } {
        shared
            .events
            .send(Event::TranscodeConfigChanged(Box::new(cfg)));
    }
}
