//! 独立后台有损转码队列调度器、官方组件安装管理与直播预约后台巡检协程。
//!
//! 隔离不变量：
//! - 后台有损转码队列拥有完全独立的并发槽位（默认 1，上限 2）与数据库表，绝不抢占下载或直播录制并发名额；
//! - 作业失败、取消或进程异常退出重启后，原文件完好无损，重试仅重跑转码步骤（0 字节源下载流量）；
//! - 直播预约在等待开播阶段仅做轻量探测，不占活跃下载名额；开播后自动创建真实直播录制任务，
//!   支持定时分段优雅保存并无缝续录下一段，到达结束时间自动优雅停录收尾。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use hs_m3u8_core::{Source, Url};
use solen_toolbox::CancelToken;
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

/// 后台转码运行时状态（仅存活跃取消令牌、调度唤醒器与在途预约探活集合）。
#[derive(Default)]
pub(super) struct TranscodeRuntime {
    running: Mutex<HashMap<TranscodeJobId, CancelToken>>,
    polling_reservations: Mutex<HashSet<LiveReservationId>>,
    wake: Arc<Notify>,
}

impl TranscodeRuntime {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn notify(&self) {
        self.wake.notify_one();
    }

    pub(super) fn running_count(&self) -> usize {
        lock(&self.running).len()
    }

    pub(super) fn register_running(&self, id: TranscodeJobId, cancel: CancelToken) {
        lock(&self.running).insert(id, cancel);
    }

    pub(super) fn finish_running(&self, id: TranscodeJobId) {
        lock(&self.running).remove(&id);
        self.notify();
    }

    pub(super) fn cancel(&self, id: TranscodeJobId) -> bool {
        if let Some(token) = lock(&self.running).get(&id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_all(&self) {
        for token in lock(&self.running).values() {
            token.cancel();
        }
        self.notify();
    }
}

impl Shared {
    /// 启动时恢复因上次异常退出或断电中断的转码作业（标为 `failed` 供零源流量重试）。
    pub(super) fn recover_transcode_on_start(&self) {
        let mut store = lock(&self.store);
        let _ = self.write_in(
            &mut store,
            transcode_store::recover_interrupted_transcode_jobs,
        );
    }

    /// 返回当前排队中或转码中的后台后处理作业数量（用于安全关机门禁判定）。
    pub(super) fn transcode_active_count(&self) -> usize {
        let mut store = lock(&self.store);
        store
            .transaction()
            .and_then(|tx| transcode_store::count_active_transcode_jobs(&tx))
            .unwrap_or(0)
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

        let config = {
            let mut store = lock(&strong.store);
            store
                .transaction()
                .and_then(|tx| transcode_store::load_config(&tx))
                .unwrap_or_default()
        };
        let max_slots = usize::from(config.max_concurrent.clamp(1, 2));
        let active = strong.transcode.running_count();
        if active < max_slots {
            let free = max_slots - active;
            let queued = {
                let mut store = lock(&strong.store);
                store
                    .transaction()
                    .and_then(|tx| transcode_store::next_queued_transcode_jobs(&tx, free))
                    .unwrap_or_default()
            };
            for job in queued {
                if strong.closed.load(Ordering::Relaxed) {
                    return;
                }
                if strong.transcode.running_count() >= max_slots {
                    break;
                }
                let marked = {
                    let mut store = lock(&strong.store);
                    strong.write_in(&mut store, |tx| {
                        transcode_store::mark_transcode_running(tx, job.id)
                    })
                };
                let Ok(Some(running_job)) = marked else {
                    continue;
                };
                let cancel = CancelToken::new();
                strong
                    .transcode
                    .register_running(running_job.id, cancel.clone());
                strong
                    .events
                    .send(Event::TranscodeChanged(Box::new(running_job.clone())));
                spawn_transcode_worker(strong.clone(), running_job, config.clone(), cancel);
            }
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
                let ffmpeg =
                    resolve_active_ffmpeg(&shared_for_blocking.data_dir, &config_for_blocking)?;
                let prefer_hw = job_for_blocking
                    .prefer_hw_accel
                    .unwrap_or(config_for_blocking.prefer_hw_accel);
                let params = RunTranscodeParams {
                    ffmpeg: &ffmpeg,
                    config: &config_for_blocking,
                    source_path: &job_for_blocking.source_path,
                    expected_source_sha256: job_for_blocking.source_sha256.as_deref(),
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

            let updated = {
                let mut store = lock(&shared.store);
                match join {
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
                        transcode_store::mark_transcode_cancelled(tx, job_id)
                    }),
                    Ok(Err(err)) => {
                        let kind = err.kind_code().to_owned();
                        let msg = err.to_string();
                        shared.write_in(&mut store, |tx| {
                            transcode_store::mark_transcode_failed(tx, job_id, &kind, &msg)
                        })
                    }
                    Err(err) => {
                        let msg = format!("后台转码工作线程异常中止：{err}");
                        shared.write_in(&mut store, |tx| {
                            transcode_store::mark_transcode_failed(tx, job_id, "aborted", &msg)
                        })
                    }
                }
            };
            shared.transcode.finish_running(job_id);
            if let Ok(Some(snap)) = updated {
                shared.events.send(Event::TranscodeChanged(Box::new(snap)));
            }
        },
        &runtime,
    );
}

// --- 直播预约后台调度巡检 ---

/// 每秒由 `run_scheduler` 驱动：检查全部活跃直播预约（等待开播 → 轻量探活 → 自动开录 → 定时分段 / 到点收尾）。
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
                    finish_reservation(shared, &res, LiveReservationStatus::Done, None, now);
                } else if now >= res.start_at {
                    let patch = LiveReservationPatch {
                        status: LiveReservationStatus::Polling,
                        active_task_id: None,
                        segment_started_at: None,
                        recorded_task_ids: &res.recorded_task_ids,
                        last_probe_at: res.last_probe_at,
                        last_error: None,
                        finished_at: None,
                    };
                    apply_reservation_patch(shared, res.id, &patch);
                }
            }
            LiveReservationStatus::Polling => {
                if let Some(end_at) = res.end_at
                    && now >= end_at
                {
                    finish_reservation(shared, &res, LiveReservationStatus::Done, None, now);
                    continue;
                }
                let wait_deadline = res
                    .start_at
                    .saturating_add(i64::from(res.max_wait_minutes) * 60);
                if now > wait_deadline && res.recorded_task_ids.is_empty() {
                    finish_reservation(
                        shared,
                        &res,
                        LiveReservationStatus::Failed,
                        Some("超过最长等待时间，直播间仍未开播"),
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
                let strong = Arc::clone(shared);
                let res_clone = res.clone();
                shared.tracker.spawn_on(
                    async move {
                        probe_and_start_live_reservation(strong.clone(), res_clone).await;
                        lock(&strong.transcode.polling_reservations).remove(&res.id);
                    },
                    &shared.runtime,
                );
            }
            LiveReservationStatus::Recording => {
                handle_recording_reservation(shared, &res, now).await;
            }
            LiveReservationStatus::Done
            | LiveReservationStatus::Failed
            | LiveReservationStatus::Cancelled => {}
        }
    }
}

async fn probe_and_start_live_reservation(shared: Arc<Shared>, res: LiveReservation) {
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
            LiveReservationStatus::Failed,
            Some("直播地址无效"),
            now,
        );
        return;
    };

    let mut source = Source::new(url.clone());
    source.http.headers = headers.clone();
    source.http.proxy = proxy;

    // 轻量探测是否开播（只探清单/首包，不占下载并发槽位）
    let probe_res =
        tokio::time::timeout(Duration::from_secs(15), shared.engine.probe(&source)).await;
    match probe_res {
        Ok(Ok(_info)) => {
            // 检测到已开播：自动创建一条直播录制任务并开始录制
            if let Err(err) = start_reservation_segment(&shared, &res, url, headers, now).await {
                let err_msg = format!("开播后自动建单失败：{err}");
                let patch = LiveReservationPatch {
                    status: LiveReservationStatus::Polling,
                    active_task_id: None,
                    segment_started_at: None,
                    recorded_task_ids: &res.recorded_task_ids,
                    last_probe_at: Some(now),
                    last_error: Some(&err_msg),
                    finished_at: None,
                };
                apply_reservation_patch(&shared, res.id, &patch);
            }
        }
        Ok(Err(err)) => {
            let err_msg = format!("尚未开播或流不可达：{err}");
            let patch = LiveReservationPatch {
                status: LiveReservationStatus::Polling,
                active_task_id: None,
                segment_started_at: None,
                recorded_task_ids: &res.recorded_task_ids,
                last_probe_at: Some(now),
                last_error: Some(&err_msg),
                finished_at: None,
            };
            apply_reservation_patch(&shared, res.id, &patch);
        }
        Err(_) => {
            let patch = LiveReservationPatch {
                status: LiveReservationStatus::Polling,
                active_task_id: None,
                segment_started_at: None,
                recorded_task_ids: &res.recorded_task_ids,
                last_probe_at: Some(now),
                last_error: Some("探活超时，将在下个周期重试"),
                finished_at: None,
            };
            apply_reservation_patch(&shared, res.id, &patch);
        }
    }
}

async fn start_reservation_segment(
    shared: &Arc<Shared>,
    res: &LiveReservation,
    url: Url,
    headers: Vec<(String, String)>,
    now: i64,
) -> Result<TaskId, Error> {
    let intake = Intake {
        url,
        headers,
        post_body: None,
        folder: res.folder.clone(),
    };
    let task = shared.add(intake, now).await?;
    let mut recorded = res.recorded_task_ids.clone();
    recorded.push(task.id);
    let patch = LiveReservationPatch {
        status: LiveReservationStatus::Recording,
        active_task_id: Some(task.id),
        segment_started_at: Some(now),
        recorded_task_ids: &recorded,
        last_probe_at: Some(now),
        last_error: None,
        finished_at: None,
    };
    apply_reservation_patch(shared, res.id, &patch);
    Ok(task.id)
}

async fn handle_recording_reservation(shared: &Arc<Shared>, res: &LiveReservation, now: i64) {
    // 1. 到达计划结束时间：优雅停录当前分段并标记预约完成
    if let Some(end_at) = res.end_at
        && now >= end_at
    {
        if let Some(tid) = res.active_task_id
            && let Some(running) = lock(&shared.running).get(&tid)
        {
            running.control.stop();
        }
        finish_reservation(shared, res, LiveReservationStatus::Done, None, now);
        return;
    }

    // 2. 定时分段收尾：当前分段达到设定时长后优雅停录本段，并自动切入下一分段
    if let (Some(seg_mins), Some(seg_started), Some(tid)) = (
        res.segment_minutes,
        res.segment_started_at,
        res.active_task_id,
    ) && now.saturating_sub(seg_started) >= i64::from(seg_mins) * 60
    {
        if let Some(running) = lock(&shared.running).get(&tid) {
            running.control.stop();
        }
        let headers = {
            let mut store = lock(&shared.store);
            store
                .transaction()
                .and_then(|tx| transcode_store::get_live_reservation_headers(&tx, res.id))
                .unwrap_or_default()
        };
        if let Ok(url) = Url::parse(&res.url)
            && start_reservation_segment(shared, res, url, headers, now)
                .await
                .is_ok()
        {
            return;
        }
        // 新分段启动失败时退回 Polling 下个周期继续探测重连
        let patch = LiveReservationPatch {
            status: LiveReservationStatus::Polling,
            active_task_id: None,
            segment_started_at: None,
            recorded_task_ids: &res.recorded_task_ids,
            last_probe_at: Some(now),
            last_error: Some("分段切换时拉起新录制失败，等待重连"),
            finished_at: None,
        };
        apply_reservation_patch(shared, res.id, &patch);
        return;
    }

    // 3. 检查关联任务是否已自然结束/断开：未到结束时间则回到 Polling 守候复播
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
    if matches!(
        task_status,
        None | Some(Status::Done | Status::Failed(_) | Status::Paused)
    ) {
        let patch = LiveReservationPatch {
            status: LiveReservationStatus::Polling,
            active_task_id: None,
            segment_started_at: None,
            recorded_task_ids: &res.recorded_task_ids,
            last_probe_at: Some(now),
            last_error: None,
            finished_at: None,
        };
        apply_reservation_patch(shared, res.id, &patch);
    }
}

fn finish_reservation(
    shared: &Arc<Shared>,
    res: &LiveReservation,
    status: LiveReservationStatus,
    error: Option<&str>,
    now: i64,
) {
    let patch = LiveReservationPatch {
        status,
        active_task_id: None,
        segment_started_at: None,
        recorded_task_ids: &res.recorded_task_ids,
        last_probe_at: Some(now),
        last_error: error,
        finished_at: Some(now),
    };
    apply_reservation_patch(shared, res.id, &patch);
}

fn apply_reservation_patch(
    shared: &Arc<Shared>,
    id: LiveReservationId,
    patch: &LiveReservationPatch<'_>,
) {
    let updated = {
        let mut store = lock(&shared.store);
        shared.write_in(&mut store, |tx| {
            transcode_store::update_live_reservation_state(tx, id, patch)
        })
    };
    if let Ok(Some(snap)) = updated {
        shared
            .events
            .send(Event::LiveReservationChanged(Box::new(snap)));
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

    /// 从本地已签名压缩包安装官方转码组件（强校验 minisign 签名与 SHA-256，解压并冒烟验活）。
    pub fn transcode_install_component_archive(
        &self,
        spec: ComponentInstallSpec,
    ) -> JoinHandle<Result<ComponentState, TranscodeError>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            let state = component::install_verified_archive(&shared.data_dir, &spec)?;
            shared.transcode.notify();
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
            Ok(state)
        })
    }

    /// 回退官方转码组件至上一已安装版本。
    pub fn transcode_rollback_component(
        &self,
    ) -> JoinHandle<Result<ComponentState, TranscodeError>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            let state = component::rollback_component(&shared.data_dir)?;
            shared.transcode.notify();
            Ok(state)
        })
    }

    /// 卸载官方转码组件（不影响用户自定义本机 FFmpeg）。
    pub fn transcode_uninstall_component(&self) -> JoinHandle<Result<(), TranscodeError>> {
        let shared = Arc::clone(&self.shared);
        self.shared.runtime.spawn_blocking(move || {
            component::uninstall_component(&shared.data_dir)?;
            Ok(())
        })
    }

    /// 提交一条后台有损转码作业（持久化入库并立即唤醒独立转码队列，绝不占用下载名额）。
    pub fn transcode_enqueue(&self, request: NewTranscodeRequest) -> Result<TranscodeJob, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if !request.source_path.is_absolute() {
            return Err(Error::InvalidInput("源文件必须为绝对路径".to_owned()));
        }
        if let Some(dir) = &request.output_dir
            && !dir.is_absolute()
        {
            return Err(Error::InvalidInput("输出目录必须为绝对路径".to_owned()));
        }
        request
            .preset
            .validate()
            .map_err(|e| Error::InvalidInput(e.to_string()))?;

        // 入队前立即校验原文件可读并锁定其 SHA-256，防止重试时源文件已被偷偷替换
        let source_sha = component::sha256_file(&request.source_path)
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let mut store = lock(&self.shared.store);
        let job = self.shared.write_in(&mut store, |tx| {
            transcode_store::insert_transcode_job(
                tx,
                &NewTranscodeRow {
                    source_task_id: request.source_task_id,
                    source_path: &request.source_path,
                    source_sha256: Some(&source_sha),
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

    /// 取消排队中或运行中的转码作业（运行中立即终止 FFmpeg 并删除临时文件，原文件不受任何影响）。
    pub fn transcode_cancel(&self, id: TranscodeJobId) -> Result<bool, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if self.shared.transcode.cancel(id) {
            return Ok(true);
        }
        let mut store = lock(&self.shared.store);
        let updated = self.shared.write_in(&mut store, |tx| {
            transcode_store::mark_transcode_cancelled(tx, id)
        })?;
        if let Some(job) = updated {
            let cancelled = job.status == TranscodeJobStatus::Cancelled;
            self.shared
                .events
                .send(Event::TranscodeChanged(Box::new(job)));
            return Ok(cancelled);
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
        let reservation = self.shared.write_in(&mut store, |tx| {
            let active_count = transcode_store::list_active_live_reservations(tx)?.len();
            if active_count >= MAX_ACTIVE_LIVE_RESERVATIONS {
                return Err(Error::InvalidInput(format!(
                    "活跃直播预约最多同时保留 {MAX_ACTIVE_LIVE_RESERVATIONS} 条"
                )));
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
                },
            )
        })?;
        self.shared.schedule_wake.notify_one();
        self.shared
            .events
            .send(Event::LiveReservationChanged(Box::new(reservation.clone())));
        Ok(reservation)
    }

    /// 取消一条直播预约；若当前正在录制则同时优雅停止录制并保存已录内容。
    pub fn live_reservation_cancel(
        &self,
        id: LiveReservationId,
    ) -> Result<Option<LiveReservation>, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let now = unix_now();
        let existing = {
            let mut store = lock(&self.shared.store);
            store
                .transaction()
                .and_then(|tx| transcode_store::get_live_reservation(&tx, id))?
        };
        let Some(res) = existing else {
            return Ok(None);
        };
        if let Some(tid) = res.active_task_id {
            self.stop(tid);
        }
        let mut store = lock(&self.shared.store);
        let updated = self.shared.write_in(&mut store, |tx| {
            transcode_store::update_live_reservation_state(
                tx,
                id,
                &LiveReservationPatch {
                    status: LiveReservationStatus::Cancelled,
                    active_task_id: None,
                    segment_started_at: None,
                    recorded_task_ids: &res.recorded_task_ids,
                    last_probe_at: res.last_probe_at,
                    last_error: None,
                    finished_at: Some(now),
                },
            )
        })?;
        if let Some(snap) = &updated {
            self.shared
                .events
                .send(Event::LiveReservationChanged(Box::new(snap.clone())));
        }
        Ok(updated)
    }

    /// 删除一条直播预约记录（若活跃会先取消并停录）。
    pub fn live_reservation_remove(&self, id: LiveReservationId) -> Result<bool, Error> {
        let _ = self.live_reservation_cancel(id)?;
        let mut store = lock(&self.shared.store);
        self.shared.write_in(&mut store, |tx| {
            transcode_store::delete_live_reservation(tx, id)
        })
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
