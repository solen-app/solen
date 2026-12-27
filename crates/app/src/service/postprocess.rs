//! 独立多步媒体后处理流水线队列调度器、多引擎串联执行器与下载完成自动触发联动。
//!
//! 并发与安全不变量：
//! - 锁顺序严格遵循 `store -> postprocess.running`（与主服务 `store -> running` 一致），绝不反向嵌套或跨 `.await` 持锁；
//! - 拥有完全独立的本地处理并发槽位（遵循 `transcode_config.max_concurrent`，默认 1、上限 2），绝不抢占网络下载并发名额；
//! - 源输入文件全程只读对待，最后一步通过原子发布另存为新文件（重名自动编号），永不覆盖或篡改原下载成品；
//! - 中间临时产物写入专属 `.solen-pp-work-*` 目录，插件步骤写入专属 `.solen-pp-tmp-*` 沙盒目录，结束/失败/取消必彻底清理；
//! - 失败或取消后重跑仅从本地原文件执行（先核验 `source_sha256` 一致性），产生 0 字节网络下载流量。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use solen_plugin::{PluginError, PostprocessRunRequest};
use solen_toolbox::safety::{resolve_output_path, validate_output_parent, validate_regular_input};
use solen_toolbox::{
    AudioExportFormat, CancelToken, ClipRange, ConcatRequest, ConflictPolicy, ExternalAudioInput,
    ExternalSubtitleInput, ExtractAudioRequest, RemuxRequest, StreamKind, SubtitleCompatPolicy,
    TargetContainer, TrackSelection, probe_media, run_concat, run_extract_audio, run_remux,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{Event, Handle, Shared, lock};
use crate::postprocess::{
    MAX_PIPELINE_PRESETS, NewPipelineJobRequest, PROCESSOR_LOSSLESS, PROCESSOR_PLUGIN_PREFIX,
    PROCESSOR_TRANSCODE, PipelineJob, PipelineJobId, PipelineJobStatus, PipelinePreset,
    PipelineStep, PipelineStepCatalogItem, PipelineStepGroup, PostprocessCatalogReport,
    SavePipelinePreset, TaskPostprocessBinding, builtin_step_catalog, is_pipeline_all_lossless,
    normalize_step_uids, validate_pipeline_steps, validate_preset_id,
};
use crate::postprocess_store::{self, NewPipelineJobRow};
use crate::transcode::component::sha256_file;
use crate::transcode::probe::resolve_active_ffmpeg;
use crate::transcode::runner::{RunTranscodeParams, run_transcode};
use crate::transcode::{
    TargetVideoCodec, TranscodeConfig, TranscodeError, TranscodePreset, unix_now,
};
use crate::{Error, Status, Task, TaskId, store, transcode_store};

static WORK_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

/// 后台多步流水线作业取消句柄（同时桥接 `solen_toolbox::CancelToken` 与 `tokio_util::sync::CancellationToken`）。
#[derive(Clone)]
struct PipelineCancel {
    async_token: CancellationToken,
    toolbox_token: CancelToken,
}

impl PipelineCancel {
    fn new() -> Self {
        Self {
            async_token: CancellationToken::new(),
            toolbox_token: CancelToken::new(),
        }
    }

    fn cancel(&self) {
        self.async_token.cancel();
        self.toolbox_token.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.async_token.is_cancelled() || self.toolbox_token.is_cancelled()
    }
}

/// 独立多步流水线队列运行时（锁序始终排在 `Shared::store` 之后）。
pub(super) struct PostprocessRuntime {
    running: Mutex<HashMap<PipelineJobId, PipelineCancel>>,
    /// 任务级下载后处理绑定的内存镜像（渲染路径零 SQLite 锁与零磁盘查询）
    task_bindings: Mutex<HashMap<TaskId, TaskPostprocessBinding>>,
    /// 正在异步探测/入队的自动后处理计数（用于关闭 AfterQueueGate 竞态窗口）
    pending_enqueues: AtomicUsize,
    wake: Arc<Notify>,
}

impl PostprocessRuntime {
    pub(super) fn new() -> Self {
        Self {
            running: Mutex::new(HashMap::new()),
            task_bindings: Mutex::new(HashMap::new()),
            pending_enqueues: AtomicUsize::new(0),
            wake: Arc::new(Notify::new()),
        }
    }

    pub(super) fn replace_task_bindings(&self, bindings: HashMap<TaskId, TaskPostprocessBinding>) {
        *lock(&self.task_bindings) = bindings;
    }

    pub(super) fn set_task_binding(&self, id: TaskId, binding: TaskPostprocessBinding) {
        let mut map = lock(&self.task_bindings);
        if matches!(binding, TaskPostprocessBinding::Auto) {
            map.remove(&id);
        } else {
            map.insert(id, binding);
        }
    }

    pub(super) fn remove_task_binding(&self, id: TaskId) {
        lock(&self.task_bindings).remove(&id);
    }

    pub(super) fn task_binding(&self, id: TaskId) -> TaskPostprocessBinding {
        lock(&self.task_bindings)
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn notify(&self) {
        self.wake.notify_one();
    }

    pub(super) fn running_count(&self) -> usize {
        lock(&self.running).len()
    }

    pub(super) fn pending_enqueue_count(&self) -> usize {
        self.pending_enqueues.load(Ordering::Acquire)
    }

    fn begin_pending_enqueue(&self) {
        self.pending_enqueues.fetch_add(1, Ordering::AcqRel);
    }

    fn end_pending_enqueue(&self) {
        self.pending_enqueues.fetch_sub(1, Ordering::AcqRel);
    }

    fn register_running_locked(&self, id: PipelineJobId, cancel: PipelineCancel) {
        lock(&self.running).insert(id, cancel);
    }

    fn finish_running_locked(&self, id: PipelineJobId) {
        lock(&self.running).remove(&id);
    }

    fn cancel_running_locked(&self, id: PipelineJobId) -> bool {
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

struct WorkDirGuard(PathBuf);

impl Drop for WorkDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PendingEnqueueGuard(Arc<Shared>);

impl Drop for PendingEnqueueGuard {
    fn drop(&mut self) {
        self.0.postprocess.end_pending_enqueue();
        self.0.schedule_wake.notify_one();
    }
}

/// 清理指定目录下以给定前缀开头的孤儿临时目录（仅删除匹配前缀的子目录，不动其他文件）。
fn sweep_orphan_prefixed_dirs(root: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(prefix) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

impl Shared {
    /// 启动恢复：把上次异常退出时停留在 `running` 的流水线作业标为 `failed`，预热任务后处理绑定内存镜像，并扫清强杀残留的孤儿临时目录。
    pub(super) fn recover_postprocess_on_start(&self) {
        let mut store = lock(&self.store);
        if let Ok(bindings) = self.write_in(&mut store, |tx| {
            let _ = postprocess_store::recover_interrupted_jobs(tx)?;
            postprocess_store::list_task_bindings(tx)
        }) {
            self.postprocess.replace_task_bindings(bindings);
        }
        drop(store);

        sweep_orphan_prefixed_dirs(
            &self.data_dir.join("tmp").join("pipeline"),
            ".solen-pp-work-",
        );
        let plugins_installed_root = self.plugins.home().root().join("installed");
        if let Ok(plugin_dirs) = fs::read_dir(&plugins_installed_root) {
            for entry in plugin_dirs.flatten() {
                sweep_orphan_prefixed_dirs(
                    &entry.path().join("cache").join("postprocess"),
                    ".solen-pp-tmp-",
                );
            }
        }
    }

    /// 聚合全部可用步骤目录（内置无损 + 内置硬件编码 + 已启用 `provides.postprocess` 插件动作）。
    pub(super) fn build_step_catalog(&self) -> Vec<PipelineStepCatalogItem> {
        let mut items = builtin_step_catalog();
        for info in self.plugins_list() {
            if !info.enabled {
                continue;
            }
            let Some(pp) = info.provides.as_ref().and_then(|p| p.postprocess.as_ref()) else {
                continue;
            };
            let processor = format!("{PROCESSOR_PLUGIN_PREFIX}{}", info.id);
            for act in &pp.actions {
                items.push(PipelineStepCatalogItem {
                    processor: processor.clone(),
                    action: act.id.clone(),
                    group: PipelineStepGroup::Plugin,
                    title: act.title.clone(),
                    title_i18n: act.title_i18n.clone(),
                    description: act
                        .description
                        .clone()
                        .unwrap_or_else(|| format!("{} · {}", info.name, act.title)),
                    description_i18n: act.description_i18n.clone(),
                    badge: act
                        .badge
                        .clone()
                        .unwrap_or_else(|| format!("插件 · {}", info.name)),
                    badge_i18n: act.badge_i18n.clone(),
                    plugin_id: Some(info.id.clone()),
                    plugin_name: Some(info.name.clone()),
                    lossless: act.lossless,
                    output_ext: act.output_ext.clone(),
                    params: act.params.clone(),
                });
            }
        }
        items
    }

    /// 在下载任务已落盘 `Status::Done` 且下载并发名额已释放后调用：
    /// 按任务绑定（显式预设 / 显式步骤链 / 自动触发规则）将命中的流水线推入独立后台处理队列。
    pub(super) fn maybe_enqueue_task_postprocess(self: &Arc<Self>, task: &Task) {
        if self.closed.load(Ordering::Relaxed) || task.status != Status::Done {
            return;
        }
        let Some(source_path) = super::single_checksum_path(task) else {
            return;
        };
        if !source_path.is_file() {
            return;
        }

        let (binding, presets) = {
            let mut store = lock(&self.store);
            let res = store.transaction().and_then(|tx| {
                let binding = postprocess_store::get_task_binding(&tx, task.id)?;
                let presets = postprocess_store::list_presets(&tx)?;
                Ok((binding, presets))
            });
            match res {
                Ok(pair) => pair,
                Err(_) => return,
            }
        };

        let task_id = task.id;
        let source_sha256 = task.checksums.sha256.clone();
        let shared = Arc::clone(self);
        // 在 spawn 前即计入 pending_enqueues，关闭 AfterQueueGate 提前进入关机倒计时的竞态窗口
        shared.postprocess.begin_pending_enqueue();
        let pending_guard = PendingEnqueueGuard(Arc::clone(&shared));
        self.tracker.spawn_on(
            async move {
                let _pending = pending_guard;
                let resolved: Option<(Option<String>, String, Vec<PipelineStep>)> = match binding {
                    TaskPostprocessBinding::None => None,
                    TaskPostprocessBinding::Preset { preset_id } => presets
                        .into_iter()
                        .find(|p| p.id == preset_id)
                        .map(|p| (Some(p.id), p.name, p.steps)),
                    TaskPostprocessBinding::Steps { steps } => {
                        Some((None, "自定义下载后处理".to_owned(), steps))
                    }
                    TaskPostprocessBinding::Auto => {
                        let auto_presets: Vec<PipelinePreset> = presets
                            .into_iter()
                            .filter(|p| p.auto_trigger.is_auto())
                            .collect();
                        if auto_presets.is_empty() {
                            None
                        } else {
                            let path_for_probe = source_path.clone();
                            let probe = tokio::task::spawn_blocking(move || {
                                probe_media(&path_for_probe).ok()
                            })
                            .await
                            .ok()
                            .flatten();
                            let category = infer_category_name(&source_path);
                            auto_presets
                                .into_iter()
                                .find(|p| {
                                    p.auto_trigger.matches_completed_media(
                                        &source_path,
                                        probe.as_ref(),
                                        category,
                                    )
                                })
                                .map(|p| (Some(p.id), p.name, p.steps))
                        }
                    }
                };

                let Some((preset_id, preset_name, mut steps)) = resolved else {
                    return;
                };
                if validate_pipeline_steps(&steps).is_err() {
                    return;
                }
                normalize_step_uids(&mut steps);
                let catalog = shared.build_step_catalog();
                let all_lossless = is_pipeline_all_lossless(&steps, &catalog);

                let inserted = {
                    let mut store = lock(&shared.store);
                    if shared.closed.load(Ordering::Relaxed) {
                        return;
                    }
                    shared.write_in(&mut store, |tx| {
                        postprocess_store::insert_job(
                            tx,
                            &NewPipelineJobRow {
                                source_task_id: Some(task_id),
                                source_path: &source_path,
                                source_sha256: source_sha256.as_deref(),
                                preset_id: preset_id.as_deref(),
                                preset_name: &preset_name,
                                steps: &steps,
                                all_lossless,
                                output_dir: None,
                                conflict: ConflictPolicy::AutoNumber,
                            },
                        )
                    })
                };
                if let Ok(job) = inserted {
                    shared.postprocess.notify();
                    shared.schedule_wake.notify_one();
                    shared.events.send(Event::PostprocessChanged(Box::new(job)));
                }
            },
            &self.runtime,
        );
    }
}

fn infer_category_name(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    match ext.as_str() {
        "mp4" | "mkv" | "webm" | "mov" | "m4v" | "flv" | "ts" | "m2ts" | "avi" => Some("video"),
        "mp3" | "m4a" | "flac" | "opus" | "ogg" | "aac" | "wav" | "mka" => Some("audio"),
        "zip" | "tar" | "gz" | "7z" | "rar" | "xz" | "zst" => Some("archive"),
        _ => None,
    }
}

/// 独立的后台多步流水线调度循环（与下载并发名额彻底隔离）。
pub(super) async fn run_pipeline_queue(shared: Weak<Shared>) {
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        if strong.closed.load(Ordering::Relaxed) {
            return;
        }

        let dispatched: Vec<(PipelineJob, TranscodeConfig, PipelineCancel)> = {
            let mut store = lock(&strong.store);
            if strong.closed.load(Ordering::Relaxed) {
                return;
            }
            let config = store
                .transaction()
                .and_then(|tx| transcode_store::load_config(&tx))
                .unwrap_or_default();
            let max_slots = usize::from(config.max_concurrent.clamp(1, 2));
            let active = strong.postprocess.running_count();
            let mut batch = Vec::new();
            if active < max_slots {
                let free = max_slots - active;
                let queued = store
                    .transaction()
                    .and_then(|tx| postprocess_store::next_queued_jobs(&tx, free))
                    .unwrap_or_default();
                for job in queued {
                    if strong.postprocess.running_count() >= max_slots {
                        break;
                    }
                    let marked = strong
                        .write_in(&mut store, |tx| postprocess_store::mark_running(tx, job.id));
                    if let Ok(Some(running_job)) = marked {
                        let cancel = PipelineCancel::new();
                        strong
                            .postprocess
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
                .send(Event::PostprocessChanged(Box::new(running_job.clone())));
            spawn_pipeline_worker(strong.clone(), running_job, config, cancel);
        }

        let wake = strong.postprocess.wake.clone();
        drop(strong);
        tokio::select! {
            () = wake.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

struct PipelineOutcome {
    output_path: PathBuf,
    output_bytes: u64,
    warnings: Vec<String>,
    source_sha256: String,
}

enum PipelineFailure {
    Cancelled,
    Failed { kind: &'static str, message: String },
}

fn spawn_pipeline_worker(
    shared: Arc<Shared>,
    job: PipelineJob,
    config: TranscodeConfig,
    cancel: PipelineCancel,
) {
    let job_id = job.id;
    let runtime = shared.runtime.clone();
    let tracker = shared.tracker.clone();
    tracker.spawn_on(
        async move {
            let outcome = execute_pipeline_job(Arc::clone(&shared), job, config, cancel).await;
            let updated = {
                let mut store = lock(&shared.store);
                let res = match outcome {
                    Ok(done) => shared.write_in(&mut store, |tx| {
                        postprocess_store::mark_done(
                            tx,
                            job_id,
                            &done.output_path,
                            done.output_bytes,
                            &done.warnings,
                            &done.source_sha256,
                        )
                    }),
                    Err(PipelineFailure::Cancelled) => shared.write_in(&mut store, |tx| {
                        postprocess_store::mark_cancelled_if_status(
                            tx,
                            job_id,
                            PipelineJobStatus::Running,
                        )
                    }),
                    Err(PipelineFailure::Failed { kind, message }) => shared
                        .write_in(&mut store, |tx| {
                            postprocess_store::mark_failed(tx, job_id, kind, &message)
                        }),
                };
                shared.postprocess.finish_running_locked(job_id);
                res
            };
            shared.postprocess.notify();
            shared.schedule_wake.notify_one();
            if let Ok(Some(snap)) = updated {
                shared
                    .events
                    .send(Event::PostprocessChanged(Box::new(snap)));
            }
        },
        &runtime,
    );
}

fn emit_step_progress(
    shared: &Arc<Shared>,
    job_id: PipelineJobId,
    step_index: usize,
    step_label: &str,
    permille: u16,
) {
    let updated = {
        let mut store = lock(&shared.store);
        shared.write_in(&mut store, |tx| {
            postprocess_store::update_progress(tx, job_id, step_index, step_label, permille)
        })
    };
    if let Ok(Some(snap)) = updated {
        shared
            .events
            .send(Event::PostprocessChanged(Box::new(snap)));
    }
}

async fn execute_pipeline_job(
    shared: Arc<Shared>,
    job: PipelineJob,
    config: TranscodeConfig,
    cancel: PipelineCancel,
) -> Result<PipelineOutcome, PipelineFailure> {
    if cancel.is_cancelled() {
        return Err(PipelineFailure::Cancelled);
    }

    let source_path = job.source_path.clone();
    let expected_sha = job.source_sha256.clone();
    let job_id = job.id;

    // 1. 验证原文件为常规本地文件并核对/锁定 SHA-256（确保重试零网络流量且原文件未被篡改）
    let locked_sha = tokio::task::spawn_blocking(move || -> Result<String, PipelineFailure> {
        validate_regular_input(&source_path).map_err(|e| PipelineFailure::Failed {
            kind: "source-missing",
            message: format!("源媒体文件不可用：{e}"),
        })?;
        let actual = sha256_file(&source_path).map_err(|e| PipelineFailure::Failed {
            kind: "io",
            message: e.to_string(),
        })?;
        if let Some(expected) = expected_sha
            && !actual.eq_ignore_ascii_case(&expected)
        {
            return Err(PipelineFailure::Failed {
                kind: "source-modified",
                message: format!(
                    "原文件在重试前已发生变化，已中止处理以保护一致性：{}",
                    source_path.display()
                ),
            });
        }
        Ok(actual)
    })
    .await
    .map_err(|e| PipelineFailure::Failed {
        kind: "aborted",
        message: format!("校验源媒体文件任务异常中止：{e}"),
    })??;

    {
        let mut store = lock(&shared.store);
        let _ = shared.write_in(&mut store, |tx| {
            postprocess_store::lock_source_sha256(tx, job_id, &locked_sha)
        });
    }

    let active_steps: Vec<PipelineStep> = job.steps.iter().filter(|s| s.enabled).cloned().collect();
    if active_steps.is_empty() {
        return Err(PipelineFailure::Failed {
            kind: "invalid-input",
            message: "流水线中没有已启用的处理步骤".to_owned(),
        });
    }

    let work_root = shared.data_dir.join("tmp").join("pipeline");
    fs::create_dir_all(&work_root).map_err(|e| PipelineFailure::Failed {
        kind: "io",
        message: format!("创建流水线临时工作根目录失败：{e}"),
    })?;
    let seq = WORK_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let work_dir = work_root.join(format!(
        ".solen-pp-work-{}-{}-{seq}",
        job_id.0,
        std::process::id()
    ));
    fs::create_dir_all(&work_dir).map_err(|e| PipelineFailure::Failed {
        kind: "io",
        message: format!("创建流水线工作目录失败：{e}"),
    })?;
    let _work_guard = WorkDirGuard(work_dir.clone());

    let catalog = shared.build_step_catalog();
    let total_steps = active_steps.len();
    let mut current_input = job.source_path.clone();
    let mut warnings: Vec<String> = Vec::new();
    let final_dir = job
        .output_dir
        .clone()
        .or_else(|| job.source_path.parent().map(Path::to_path_buf))
        .ok_or_else(|| PipelineFailure::Failed {
            kind: "invalid-input",
            message: "无法推导输出成品目录".to_owned(),
        })?;

    for (idx, step) in active_steps.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(PipelineFailure::Cancelled);
        }
        let is_last = idx + 1 == total_steps;
        let step_label = catalog
            .iter()
            .find(|c| c.processor == step.processor && c.action == step.action)
            .map(|c| c.title.clone())
            .unwrap_or_else(|| step.action.clone());
        let base_permille = ((idx * 1000) / total_steps) as u16;
        let span_permille = (1000 / total_steps).max(1) as u16;
        emit_step_progress(&shared, job_id, idx, &step_label, base_permille);

        let step_target_dir = if is_last {
            final_dir.clone()
        } else {
            work_dir.join(format!("step-{idx}"))
        };
        if !is_last {
            fs::create_dir_all(&step_target_dir).map_err(|e| PipelineFailure::Failed {
                kind: "io",
                message: format!("创建步骤临时目录失败：{e}"),
            })?;
        }

        let step_ctx = StepExecContext {
            shared: Arc::clone(&shared),
            job_id,
            step_index: idx,
            step_label: &step_label,
            base_permille,
            span_permille,
            input: &current_input,
            original_source: &job.source_path,
            target_dir: &step_target_dir,
            conflict: if is_last {
                job.conflict
            } else {
                ConflictPolicy::AutoNumber
            },
            config: &config,
            cancel: &cancel,
        };

        let (step_out, step_warnings) = match step.processor.as_str() {
            PROCESSOR_LOSSLESS => run_lossless_step(&step_ctx, step).await?,
            PROCESSOR_TRANSCODE => run_transcode_step(&step_ctx, step).await?,
            other => {
                let Some(plugin_id) = other.strip_prefix(PROCESSOR_PLUGIN_PREFIX) else {
                    return Err(PipelineFailure::Failed {
                        kind: "invalid-input",
                        message: format!("不支持的步骤处理器：{other}"),
                    });
                };
                run_plugin_step(&step_ctx, plugin_id, step).await?
            }
        };

        warnings.extend(step_warnings);
        current_input = step_out;
    }

    // 终验：确认原文件未被破坏且最终成品存在非空
    let final_output = current_input;
    let source_check = job.source_path.clone();
    let locked_sha_check = locked_sha.clone();
    let final_for_verify = final_output.clone();
    let output_bytes = tokio::task::spawn_blocking(move || -> Result<u64, PipelineFailure> {
        let after_sha = sha256_file(&source_check).map_err(|e| PipelineFailure::Failed {
            kind: "source-modified",
            message: format!("流水线完成后无法核验源文件完整性：{e}"),
        })?;
        if !after_sha.eq_ignore_ascii_case(&locked_sha_check) {
            return Err(PipelineFailure::Failed {
                kind: "source-modified",
                message: "检测到源文件在流水线执行期间发生变化".to_owned(),
            });
        }
        let meta = fs::metadata(&final_for_verify).map_err(|e| PipelineFailure::Failed {
            kind: "io",
            message: format!("无法读取最终成品文件信息：{e}"),
        })?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(PipelineFailure::Failed {
                kind: "invalid-output",
                message: "流水线最终成品文件无效或为空".to_owned(),
            });
        }
        Ok(meta.len())
    })
    .await
    .map_err(|e| PipelineFailure::Failed {
        kind: "aborted",
        message: format!("终验任务异常中止：{e}"),
    })??;

    Ok(PipelineOutcome {
        output_path: final_output,
        output_bytes,
        warnings,
        source_sha256: locked_sha,
    })
}

fn parse_container(raw: Option<&str>, fallback: TargetContainer) -> TargetContainer {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("mkv" | "matroska") => TargetContainer::Mkv,
        Some("mp4") => TargetContainer::Mp4,
        Some("mov") => TargetContainer::Mov,
        _ => fallback,
    }
}

fn default_container_for_input(input: &Path) -> TargetContainer {
    match input
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mkv") => TargetContainer::Mkv,
        Some("mov") => TargetContainer::Mov,
        _ => TargetContainer::Mp4,
    }
}

fn build_desired_output_in_dir(
    original_source: &Path,
    target_dir: &Path,
    suffix: &str,
    ext: &str,
) -> Result<PathBuf, PipelineFailure> {
    fs::create_dir_all(target_dir).map_err(|e| PipelineFailure::Failed {
        kind: "io",
        message: format!("创建输出目录 {} 失败：{e}", target_dir.display()),
    })?;
    let stem = original_source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let file_name = format!("{stem}.{suffix}.{ext}");
    let out = target_dir.join(file_name);
    validate_output_parent(&out).map_err(|e| PipelineFailure::Failed {
        kind: "io",
        message: e.to_string(),
    })?;
    Ok(out)
}

struct StepExecContext<'a> {
    shared: Arc<Shared>,
    job_id: PipelineJobId,
    step_index: usize,
    step_label: &'a str,
    base_permille: u16,
    span_permille: u16,
    input: &'a Path,
    original_source: &'a Path,
    target_dir: &'a Path,
    conflict: ConflictPolicy,
    config: &'a TranscodeConfig,
    cancel: &'a PipelineCancel,
}

async fn run_lossless_step(
    ctx: &StepExecContext<'_>,
    step: &PipelineStep,
) -> Result<(PathBuf, Vec<String>), PipelineFailure> {
    let action = step.action.clone();
    let params = step.params.clone();
    let input = ctx.input.to_path_buf();
    let original_source = ctx.original_source.to_path_buf();
    let target_dir = ctx.target_dir.to_path_buf();
    let step_label_owned = ctx.step_label.to_owned();
    let tb_cancel = ctx.cancel.toolbox_token.clone();
    let shared = Arc::clone(&ctx.shared);
    let job_id = ctx.job_id;
    let step_index = ctx.step_index;
    let base_permille = ctx.base_permille;
    let span_permille = ctx.span_permille;
    let conflict = ctx.conflict;

    // 若 extract-audio 指定转出 mp3 且源音轨编码不是 mp3，走内置硬件/软编导出 MP3
    if action == "extract-audio"
        && params.get("format").and_then(serde_json::Value::as_str) == Some("mp3")
    {
        let probe_in = input.clone();
        let needs_encode = tokio::task::spawn_blocking(move || {
            probe_media(&probe_in)
                .ok()
                .and_then(|p| {
                    p.tracks
                        .into_iter()
                        .find(|t| t.kind == StreamKind::Audio)
                        .map(|t| !t.codec.eq_ignore_ascii_case("mp3"))
                })
                .unwrap_or(true)
        })
        .await
        .unwrap_or(true);
        if needs_encode {
            let mut mp3_step = step.clone();
            mp3_step.processor = PROCESSOR_TRANSCODE.to_owned();
            mp3_step.action = "export-mp3".to_owned();
            return run_transcode_step(ctx, &mp3_step).await;
        }
    }

    tokio::task::spawn_blocking(move || {
        let mut on_progress = |u: solen_toolbox::ProgressUpdate| {
            let frac = if u.total > 0 {
                (u.done as f64 / u.total as f64).clamp(0.0, 1.0)
            } else {
                0.5
            };
            let p = base_permille.saturating_add((frac * f64::from(span_permille)).round() as u16);
            emit_step_progress(&shared, job_id, step_index, &step_label_owned, p);
        };

        let result = match action.as_str() {
            "trim-tracks" => {
                let probe = probe_media(&input).map_err(|e| PipelineFailure::Failed {
                    kind: "toolbox",
                    message: e.to_string(),
                })?;
                let container = parse_container(
                    params.get("container").and_then(serde_json::Value::as_str),
                    default_container_for_input(&input),
                );
                let tracks = build_track_selections(&probe, &params);
                let clip = parse_clip_range(&probe, &params);
                let preserve_chapters = params
                    .get("preserve_chapters")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let out_path = build_desired_output_in_dir(
                    &original_source,
                    &target_dir,
                    "clip",
                    container.extension(),
                )?;
                let req = RemuxRequest {
                    input: input.clone(),
                    output: Some(out_path),
                    container,
                    tracks,
                    external_audios: Vec::new(),
                    external_subtitles: Vec::new(),
                    clip,
                    preserve_chapters,
                    preserve_cover: preserve_chapters,
                    preserve_metadata: true,
                    subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
                    conflict,
                };
                run_remux(&req, &tb_cancel, &mut on_progress)
            }
            "remux" => {
                let container = parse_container(
                    params.get("container").and_then(serde_json::Value::as_str),
                    TargetContainer::Mkv,
                );
                let preserve_meta = params
                    .get("preserve_metadata")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let out_path = build_desired_output_in_dir(
                    &original_source,
                    &target_dir,
                    "remux",
                    container.extension(),
                )?;
                let req = RemuxRequest {
                    input: input.clone(),
                    output: Some(out_path),
                    container,
                    tracks: Vec::new(),
                    external_audios: Vec::new(),
                    external_subtitles: Vec::new(),
                    clip: None,
                    preserve_chapters: preserve_meta,
                    preserve_cover: preserve_meta,
                    preserve_metadata: preserve_meta,
                    subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
                    conflict,
                };
                run_remux(&req, &tb_cancel, &mut on_progress)
            }
            "mux-external" => {
                let container = parse_container(
                    params.get("container").and_then(serde_json::Value::as_str),
                    TargetContainer::Mkv,
                );
                let as_default = params
                    .get("as_default")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let language = params
                    .get("language")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let mut external_subtitles = Vec::new();
                if let Some(sub_str) = params
                    .get("subtitle_path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    external_subtitles.push(ExternalSubtitleInput {
                        path: PathBuf::from(sub_str),
                        language: language.clone(),
                        title: None,
                        default: as_default,
                        forced: false,
                    });
                }
                let mut external_audios = Vec::new();
                if let Some(aud_str) = params
                    .get("audio_path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    external_audios.push(ExternalAudioInput {
                        path: PathBuf::from(aud_str),
                        stream_index: None,
                        language: language.clone(),
                        title: None,
                        default: as_default,
                    });
                }
                let out_path = build_desired_output_in_dir(
                    &original_source,
                    &target_dir,
                    "mux",
                    container.extension(),
                )?;
                let req = RemuxRequest {
                    input: input.clone(),
                    output: Some(out_path),
                    container,
                    tracks: Vec::new(),
                    external_audios,
                    external_subtitles,
                    clip: None,
                    preserve_chapters: true,
                    preserve_cover: true,
                    preserve_metadata: true,
                    subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
                    conflict,
                };
                run_remux(&req, &tb_cancel, &mut on_progress)
            }
            "extract-audio" => {
                let probe = probe_media(&input).map_err(|e| PipelineFailure::Failed {
                    kind: "toolbox",
                    message: e.to_string(),
                })?;
                let mut audio_streams: Vec<usize> = params
                    .get("streams")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_u64)
                            .filter_map(|v| usize::try_from(v).ok())
                            .collect()
                    })
                    .unwrap_or_default();
                if audio_streams.is_empty()
                    && let Some(first_audio) =
                        probe.tracks.iter().find(|t| t.kind == StreamKind::Audio)
                {
                    audio_streams.push(first_audio.index);
                }
                if audio_streams.is_empty() {
                    return Err(PipelineFailure::Failed {
                        kind: "invalid-input",
                        message: "输入媒体文件不包含可提取的音轨".to_owned(),
                    });
                }
                let format = match params.get("format").and_then(serde_json::Value::as_str) {
                    Some("m4a") => AudioExportFormat::M4a,
                    Some("opus") => AudioExportFormat::Opus,
                    Some("flac") => AudioExportFormat::Flac,
                    Some("mp3") => AudioExportFormat::Mp3,
                    Some("ac3") => AudioExportFormat::Ac3,
                    Some("eac3") => AudioExportFormat::Eac3,
                    Some("mka") => AudioExportFormat::Mka,
                    _ => AudioExportFormat::Auto,
                };
                let req = ExtractAudioRequest {
                    input: input.clone(),
                    output_dir: Some(target_dir.clone()),
                    output_file: None,
                    audio_streams,
                    format,
                    conflict,
                };
                run_extract_audio(&req, &tb_cancel, &mut on_progress)
            }
            "concat" => {
                let container = parse_container(
                    params.get("container").and_then(serde_json::Value::as_str),
                    TargetContainer::Mp4,
                );
                let generate_chapters = params
                    .get("generate_chapters")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let mut inputs = vec![input.clone()];
                if let Some(arr) = params.get("inputs").and_then(serde_json::Value::as_array) {
                    for item in arr {
                        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            let p = PathBuf::from(s);
                            if p != input {
                                inputs.push(p);
                            }
                        }
                    }
                }
                if inputs.len() < 2 {
                    return Err(PipelineFailure::Failed {
                        kind: "invalid-input",
                        message: "同规格无损拼接至少需要 2 个分段文件".to_owned(),
                    });
                }
                let out_path = build_desired_output_in_dir(
                    &original_source,
                    &target_dir,
                    "concat",
                    container.extension(),
                )?;
                let req = ConcatRequest {
                    inputs,
                    output: Some(out_path),
                    container,
                    generate_chapters,
                    preserve_cover: true,
                    preserve_metadata: true,
                    conflict,
                };
                run_concat(&req, &tb_cancel, &mut on_progress)
            }
            other => {
                return Err(PipelineFailure::Failed {
                    kind: "invalid-input",
                    message: format!("未知内置无损动作：{other}"),
                });
            }
        };

        match result {
            Ok(out) => {
                let first =
                    out.outputs
                        .into_iter()
                        .next()
                        .ok_or_else(|| PipelineFailure::Failed {
                            kind: "invalid-output",
                            message: "无损处理未生成任何输出文件".to_owned(),
                        })?;
                Ok((first, out.warnings))
            }
            Err(solen_toolbox::ToolboxError::Cancelled) => Err(PipelineFailure::Cancelled),
            Err(err) => Err(PipelineFailure::Failed {
                kind: "toolbox",
                message: err.to_string(),
            }),
        }
    })
    .await
    .map_err(|e| PipelineFailure::Failed {
        kind: "aborted",
        message: format!("内置无损处理线程异常中止：{e}"),
    })?
}

fn build_track_selections(
    probe: &solen_toolbox::MediaProbe,
    params: &BTreeMap<String, serde_json::Value>,
) -> Vec<TrackSelection> {
    if let Some(arr) = params.get("tracks").and_then(serde_json::Value::as_array) {
        let explicit: Vec<TrackSelection> = arr
            .iter()
            .filter_map(serde_json::Value::as_u64)
            .filter_map(|idx| usize::try_from(idx).ok())
            .filter(|idx| probe.tracks.iter().any(|t| t.index == *idx))
            .map(|stream_index| TrackSelection {
                stream_index,
                language: None,
                title: None,
                default: None,
                forced: None,
            })
            .collect();
        if !explicit.is_empty() {
            return explicit;
        }
    }
    if params
        .get("audio_policy")
        .and_then(serde_json::Value::as_str)
        == Some("primary")
    {
        let mut out = Vec::new();
        let mut kept_audio = false;
        for t in &probe.tracks {
            if t.is_attached_pic || t.kind == StreamKind::Attachment {
                continue;
            }
            if t.kind == StreamKind::Audio {
                if kept_audio {
                    continue;
                }
                kept_audio = true;
            }
            out.push(TrackSelection {
                stream_index: t.index,
                language: None,
                title: None,
                default: None,
                forced: None,
            });
        }
        return out;
    }
    Vec::new()
}

fn parse_clip_range(
    probe: &solen_toolbox::MediaProbe,
    params: &BTreeMap<String, serde_json::Value>,
) -> Option<ClipRange> {
    let explicit_start = params.get("start_us").and_then(serde_json::Value::as_i64);
    let explicit_end = params.get("end_us").and_then(serde_json::Value::as_i64);
    if explicit_start.is_some() || explicit_end.is_some() {
        let start_us = explicit_start.unwrap_or(0).max(0);
        let end_us = explicit_end.filter(|e| *e > start_us);
        if start_us > 0 || end_us.is_some() {
            return Some(ClipRange { start_us, end_us });
        }
        return None;
    }
    let duration_us = probe.duration_us?;
    if duration_us <= 0 {
        return None;
    }
    let in_pct = params
        .get("in_pct")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0)
        .clamp(0.0, 99.0);
    let out_pct = params
        .get("out_pct")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(100.0)
        .clamp(in_pct + 0.5, 100.0);
    if in_pct <= 0.01 && out_pct >= 99.99 {
        return None;
    }
    let start_us = ((duration_us as f64) * (in_pct / 100.0)).round() as i64;
    let end_us = if out_pct >= 99.99 {
        None
    } else {
        Some(((duration_us as f64) * (out_pct / 100.0)).round() as i64)
    };
    Some(ClipRange { start_us, end_us })
}

async fn run_transcode_step(
    ctx: &StepExecContext<'_>,
    step: &PipelineStep,
) -> Result<(PathBuf, Vec<String>), PipelineFailure> {
    let preset = map_transcode_preset(step)?;
    preset.validate().map_err(|e| PipelineFailure::Failed {
        kind: e.kind_code(),
        message: e.to_string(),
    })?;

    let prefer_hw = step
        .params
        .get("prefer_hw_accel")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(ctx.config.prefer_hw_accel);
    let shared = Arc::clone(&ctx.shared);
    let data_dir = shared.data_dir.clone();
    let cfg = ctx.config.clone();
    let input = ctx.input.to_path_buf();
    let target_dir = ctx.target_dir.to_path_buf();
    let stem = ctx
        .original_source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let output_name = format!(
        "{stem}.{}.{}",
        preset.default_suffix(),
        preset.default_extension()
    );
    let step_label_owned = ctx.step_label.to_owned();
    let tb_cancel = ctx.cancel.toolbox_token.clone();
    let job_id = ctx.job_id;
    let step_index = ctx.step_index;
    let base_permille = ctx.base_permille;
    let span_permille = ctx.span_permille;
    let conflict = ctx.conflict;

    tokio::task::spawn_blocking(move || {
        let ffmpeg =
            resolve_active_ffmpeg(&data_dir, &cfg).map_err(|e| PipelineFailure::Failed {
                kind: e.kind_code(),
                message: e.to_string(),
            })?;
        let params = RunTranscodeParams {
            ffmpeg: &ffmpeg,
            config: &cfg,
            source_path: &input,
            expected_source_sha256: None,
            precomputed_source_sha256: None,
            preset: &preset,
            output_dir: Some(&target_dir),
            output_name: Some(&output_name),
            conflict,
            prefer_hw_accel: prefer_hw,
            cancel: &tb_cancel,
        };
        match run_transcode(&params, |prog| {
            let frac = f64::from(prog.permille.min(1000)) / 1000.0;
            let p = base_permille.saturating_add((frac * f64::from(span_permille)).round() as u16);
            emit_step_progress(&shared, job_id, step_index, &step_label_owned, p);
        }) {
            Ok(outcome) => Ok((outcome.final_path, Vec::new())),
            Err(TranscodeError::Cancelled) => Err(PipelineFailure::Cancelled),
            Err(err) => Err(PipelineFailure::Failed {
                kind: err.kind_code(),
                message: err.to_string(),
            }),
        }
    })
    .await
    .map_err(|e| PipelineFailure::Failed {
        kind: "aborted",
        message: format!("硬件转码工作线程异常中止：{e}"),
    })?
}

fn map_transcode_preset(step: &PipelineStep) -> Result<TranscodePreset, PipelineFailure> {
    let p = &step.params;
    match step.action.as_str() {
        "compatible-mp4" => Ok(TranscodePreset::CompatibleMp4),
        "compact-hevc" => Ok(TranscodePreset::CompactHevc),
        "export-mp3" => {
            let bitrate = p
                .get("bitrate_kbps")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(192);
            let stream = p
                .get("audio_stream_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| usize::try_from(v).ok());
            Ok(TranscodePreset::ExportMp3 {
                bitrate_kbps: bitrate,
                audio_stream_index: stream,
            })
        }
        "target-size" => {
            let mb = p
                .get("target_size_mb")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(25);
            let max_bytes = p
                .get("max_bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| mb.saturating_mul(1024 * 1024));
            let codec = match p.get("codec").and_then(serde_json::Value::as_str) {
                Some("hevc" | "h265") => TargetVideoCodec::Hevc,
                _ => TargetVideoCodec::H264,
            };
            Ok(TranscodePreset::TargetSize { max_bytes, codec })
        }
        "hw-encode" => {
            let codec_str = p
                .get("codec")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("h264");
            let rate = p
                .get("rate_control")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("balanced");
            if rate == "target_size" {
                let mb = p
                    .get("target_size_mb")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(25);
                let codec = if codec_str.eq_ignore_ascii_case("hevc")
                    || codec_str.eq_ignore_ascii_case("h265")
                {
                    TargetVideoCodec::Hevc
                } else {
                    TargetVideoCodec::H264
                };
                return Ok(TranscodePreset::TargetSize {
                    max_bytes: mb.saturating_mul(1024 * 1024),
                    codec,
                });
            }
            if codec_str.eq_ignore_ascii_case("hevc") || codec_str.eq_ignore_ascii_case("h265") {
                Ok(TranscodePreset::CompactHevc)
            } else {
                Ok(TranscodePreset::CompatibleMp4)
            }
        }
        other => Err(PipelineFailure::Failed {
            kind: "invalid-input",
            message: format!("未知内置硬件编码动作：{other}"),
        }),
    }
}

async fn run_plugin_step(
    ctx: &StepExecContext<'_>,
    plugin_id: &str,
    step: &PipelineStep,
) -> Result<(PathBuf, Vec<String>), PipelineFailure> {
    let Some(runner) = ctx.shared.plugins.runner(plugin_id) else {
        return Err(PipelineFailure::Failed {
            kind: "plugin-missing",
            message: format!("后处理插件 {plugin_id} 未安装或未启用"),
        });
    };

    let req = PostprocessRunRequest {
        action: step.action.clone(),
        input: ctx.input.to_path_buf(),
        params: step.params.clone(),
    };
    let shared_for_cb = Arc::clone(&ctx.shared);
    let label_owned = ctx.step_label.to_owned();
    let job_id = ctx.job_id;
    let step_index = ctx.step_index;
    let base_permille = ctx.base_permille;
    let span_permille = ctx.span_permille;
    let lease = runner
        .postprocess_run(
            &req,
            &move |prog| {
                if let Some(pm) = prog.permille {
                    let frac = f64::from(pm.min(1000)) / 1000.0;
                    let total_pm = base_permille
                        .saturating_add((frac * f64::from(span_permille)).round() as u16);
                    emit_step_progress(&shared_for_cb, job_id, step_index, &label_owned, total_pm);
                }
            },
            &ctx.cancel.async_token,
        )
        .await
        .map_err(|err| match err {
            PluginError::Cancelled => PipelineFailure::Cancelled,
            other => PipelineFailure::Failed {
                kind: "plugin",
                message: other.to_string(),
            },
        })?;

    // 将位于 `.solen-pp-tmp-*` 内的校验成品安全移入目标目录（绝不覆盖原文件），二次核验扩展名安全性
    let plugin_ext = lease
        .output
        .output
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if let Some(ref ext) = plugin_ext
        && (ext.is_empty()
            || ext.len() > 16
            || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
            || solen_plugin::is_unsafe_extension(ext))
    {
        return Err(PipelineFailure::Failed {
            kind: "plugin",
            message: format!("拒绝发布含不安全扩展名的插件后处理输出：{ext:?}"),
        });
    }
    let ext = plugin_ext
        .or_else(|| {
            ctx.original_source
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .filter(|e| {
                    !e.is_empty()
                        && e.len() <= 16
                        && e.bytes().all(|b| b.is_ascii_alphanumeric())
                        && !solen_plugin::is_unsafe_extension(e)
                })
        })
        .unwrap_or_else(|| "mp4".to_owned());
    let desired =
        build_desired_output_in_dir(ctx.original_source, ctx.target_dir, &step.action, &ext)?;
    let protected_inputs = vec![ctx.original_source.to_path_buf(), ctx.input.to_path_buf()];
    let final_path =
        resolve_output_path(&desired, &protected_inputs, ctx.conflict).map_err(|e| {
            PipelineFailure::Failed {
                kind: "io",
                message: e.to_string(),
            }
        })?;

    let src_in_tmp = lease.output.output.clone();
    let dst_final = final_path.clone();
    let warnings = lease.output.warnings.clone();

    tokio::task::spawn_blocking(move || -> Result<(), PipelineFailure> {
        let _keep_lease = lease;
        if fs::rename(&src_in_tmp, &dst_final).is_err() {
            let stage_tmp = dst_final.with_file_name(format!(
                ".solen-pp-publish-{}-{}.tmp",
                std::process::id(),
                WORK_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            if let Err(err) = fs::copy(&src_in_tmp, &stage_tmp) {
                let _ = fs::remove_file(&stage_tmp);
                return Err(PipelineFailure::Failed {
                    kind: "io",
                    message: format!("复制插件输出成品失败：{err}"),
                });
            }
            if let Err(err) = fs::rename(&stage_tmp, &dst_final) {
                let _ = fs::remove_file(&stage_tmp);
                return Err(PipelineFailure::Failed {
                    kind: "io",
                    message: format!("原子发布插件输出成品失败：{err}"),
                });
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| PipelineFailure::Failed {
        kind: "aborted",
        message: format!("发布插件输出成品线程异常中止：{e}"),
    })??;

    Ok((final_path, warnings))
}

impl Handle {
    /// 列出全部持久化的流水线预设。
    pub fn postprocess_presets(&self) -> Result<Vec<PipelinePreset>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| postprocess_store::list_presets(&tx))
    }

    /// 获取全部流水线预设与动态聚合的可用步骤目录（内置无损 + 硬件编码 + 已启用插件步骤）。
    pub fn postprocess_catalog(&self) -> Result<PostprocessCatalogReport, Error> {
        let presets = self.postprocess_presets()?;
        let catalog = self.shared.build_step_catalog();
        Ok(PostprocessCatalogReport { presets, catalog })
    }

    /// 新建或更新一条流水线预设，并广播 [`Event::PostprocessPresetsChanged`]。
    pub fn postprocess_save_preset(
        &self,
        mut req: SavePipelinePreset,
    ) -> Result<PipelinePreset, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        req.validate()?;
        normalize_step_uids(&mut req.steps);
        let now = unix_now();

        let saved = {
            let mut store = lock(&self.shared.store);
            self.shared.write_in(&mut store, |tx| {
                let existing = match &req.id {
                    Some(id) => postprocess_store::get_preset(tx, id)?,
                    None => None,
                };
                if existing.is_none()
                    && postprocess_store::count_presets(tx)? >= MAX_PIPELINE_PRESETS
                {
                    return Err(Error::InvalidInput(format!(
                        "流水线预设最多保存 {MAX_PIPELINE_PRESETS} 条"
                    )));
                }
                let id = match req.id {
                    Some(id) => id,
                    None => {
                        let seq = WORK_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                        format!("preset-{now}-{seq}")
                    }
                };
                let (builtin, sort_order) = existing
                    .as_ref()
                    .map_or((false, 100), |p| (p.builtin, p.sort_order));
                let preset = PipelinePreset {
                    id,
                    name: req.name.trim().to_owned(),
                    builtin,
                    auto_trigger: req.auto_trigger,
                    steps: req.steps,
                    sort_order,
                    updated_at: now,
                };
                postprocess_store::upsert_preset(tx, &preset)?;
                Ok(preset)
            })?
        };
        self.shared.events.send(Event::PostprocessPresetsChanged);
        Ok(saved)
    }

    /// 删除指定流水线预设。
    pub fn postprocess_delete_preset(&self, id: &str) -> Result<bool, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        validate_preset_id(id)?;
        let deleted = {
            let mut store = lock(&self.shared.store);
            self.shared
                .write_in(&mut store, |tx| postprocess_store::delete_preset(tx, id))?
        };
        if deleted {
            self.shared.events.send(Event::PostprocessPresetsChanged);
        }
        Ok(deleted)
    }

    /// 查询任务当前绑定的下载后处理策略（默认 [`TaskPostprocessBinding::Auto`]，纯内存读取，零 SQLite 锁竞争）。
    pub fn task_postprocess_binding(&self, id: TaskId) -> Result<TaskPostprocessBinding, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        Ok(self.shared.postprocess.task_binding(id))
    }

    /// 为指定任务绑定或更换下载后处理策略（仅任务尚未进入完成终态时产生自动触发作用）。
    pub fn set_task_postprocess_binding(
        &self,
        id: TaskId,
        mut binding: TaskPostprocessBinding,
    ) -> Result<(), Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if let TaskPostprocessBinding::Steps { steps } = &mut binding {
            normalize_step_uids(steps);
        }
        binding.validate()?;
        {
            let mut store = lock(&self.shared.store);
            self.shared.write_in(&mut store, |tx| {
                if store::get(tx, id)?.is_none() {
                    return Err(Error::NotFound(id));
                }
                if let TaskPostprocessBinding::Preset { preset_id } = &binding
                    && postprocess_store::get_preset(tx, preset_id)?.is_none()
                {
                    return Err(Error::InvalidInput(format!(
                        "未找到流水线预设：{preset_id}"
                    )));
                }
                postprocess_store::set_task_binding(tx, id, &binding)
            })?;
        }
        self.shared.postprocess.set_task_binding(id, binding);
        Ok(())
    }

    /// 提交一条多步媒体后处理流水线作业至独立后台队列（支持已完成 `source_task_id` 或受控本地文件路径）。
    pub fn postprocess_enqueue(
        &self,
        request: NewPipelineJobRequest,
    ) -> Result<PipelineJob, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if let Some(dir) = &request.output_dir
            && !dir.is_absolute()
        {
            return Err(Error::RelativeFolder(dir.clone()));
        }

        let catalog = self.shared.build_step_catalog();
        let job = {
            let mut store = lock(&self.shared.store);
            if self.shared.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            self.shared.write_in(&mut store, |tx| {
                // 1. 解析源媒体文件路径（支持已完成任务 ID 或本地绝对路径；同传时校验路径归属且仅主文件匹配才继承任务 SHA-256）
                let (source_task_id, source_path, source_sha) =
                    match (request.source_task_id, request.source_path) {
                        (Some(tid), explicit_path) => {
                            let task = store::get(tx, tid)?.ok_or(Error::NotFound(tid))?;
                            if task.status != Status::Done {
                                return Err(Error::NotFinished(tid));
                            }
                            let single_path = super::single_checksum_path(&task);
                            match explicit_path {
                                None => {
                                    let path = single_path.ok_or_else(|| {
                                        Error::InvalidInput(
                                            "该任务没有单个可处理的本地媒体输出文件".to_owned(),
                                        )
                                    })?;
                                    (Some(tid), path, task.checksums.sha256)
                                }
                                Some(p) => {
                                    if !p.is_absolute() {
                                        return Err(Error::InvalidInput(
                                            "源媒体文件路径必须为绝对路径".to_owned(),
                                        ));
                                    }
                                    let canon_p = fs::canonicalize(&p).map_err(|e| {
                                        Error::InvalidInput(format!("源媒体文件不可用：{e}"))
                                    })?;
                                    let matches_single = single_path.as_ref().is_some_and(|sp| {
                                        fs::canonicalize(sp).ok().as_ref() == Some(&canon_p)
                                    });
                                    let belongs_to_task = matches_single
                                        || task.spec.outputs().iter().any(|out| {
                                            fs::canonicalize(out).ok().is_some_and(|co| {
                                                canon_p == co || canon_p.starts_with(&co)
                                            })
                                        });
                                    if !belongs_to_task {
                                        return Err(Error::InvalidInput(
                                            "指定的 sourcePath 不属于该已完成任务的输出文件"
                                                .to_owned(),
                                        ));
                                    }
                                    let sha =
                                        matches_single.then_some(task.checksums.sha256).flatten();
                                    (Some(tid), p, sha)
                                }
                            }
                        }
                        (None, Some(path)) => (None, path, None),
                        (None, None) => {
                            return Err(Error::InvalidInput(
                                "请指定已完成任务编号（taskId）或本地媒体文件路径（sourcePath）"
                                    .to_owned(),
                            ));
                        }
                    };
                if !source_path.is_absolute() {
                    return Err(Error::InvalidInput(
                        "源媒体文件路径必须为绝对路径".to_owned(),
                    ));
                }
                validate_regular_input(&source_path)
                    .map_err(|e| Error::InvalidInput(format!("源媒体文件不可用：{e}")))?;

                // 2. 解析执行步骤（显式 steps 优先，其次按 preset_id 加载）
                let preset_from_db = match &request.preset_id {
                    Some(pid) => {
                        validate_preset_id(pid)?;
                        Some(postprocess_store::get_preset(tx, pid)?.ok_or_else(|| {
                            Error::InvalidInput(format!("未找到流水线预设：{pid}"))
                        })?)
                    }
                    None => None,
                };
                let mut steps = match (request.steps, preset_from_db.as_ref()) {
                    (Some(steps), _) => steps,
                    (None, Some(preset)) => preset.steps.clone(),
                    (None, None) => {
                        return Err(Error::InvalidInput(
                            "请指定流水线预设（presetId）或显式处理步骤（steps）".to_owned(),
                        ));
                    }
                };
                validate_pipeline_steps(&steps)?;
                normalize_step_uids(&mut steps);

                let preset_name = request
                    .preset_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| preset_from_db.as_ref().map(|p| p.name.clone()))
                    .unwrap_or_else(|| "自定义处理流水线".to_owned());
                let all_lossless = is_pipeline_all_lossless(&steps, &catalog);

                postprocess_store::insert_job(
                    tx,
                    &NewPipelineJobRow {
                        source_task_id,
                        source_path: &source_path,
                        source_sha256: source_sha.as_deref(),
                        preset_id: request.preset_id.as_deref(),
                        preset_name: &preset_name,
                        steps: &steps,
                        all_lossless,
                        output_dir: request.output_dir.as_deref(),
                        conflict: request.conflict,
                    },
                )
            })?
        };

        self.shared.postprocess.notify();
        self.shared.schedule_wake.notify_one();
        self.shared
            .events
            .send(Event::PostprocessChanged(Box::new(job.clone())));
        Ok(job)
    }

    /// 取消排队或运行中的流水线作业（不影响已完成的原下载文件）。
    pub fn postprocess_cancel(&self, id: PipelineJobId) -> Result<bool, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let mut store = lock(&self.shared.store);
        let existing = store
            .transaction()
            .and_then(|tx| postprocess_store::get_job(&tx, id))?;
        let Some(job) = existing else {
            return Ok(false);
        };
        match job.status {
            PipelineJobStatus::Queued => {
                let updated = self.shared.write_in(&mut store, |tx| {
                    postprocess_store::mark_cancelled_if_status(tx, id, PipelineJobStatus::Queued)
                })?;
                if let Some(snap) = updated {
                    self.shared.schedule_wake.notify_one();
                    self.shared
                        .events
                        .send(Event::PostprocessChanged(Box::new(snap)));
                    return Ok(true);
                }
                Ok(false)
            }
            PipelineJobStatus::Running => Ok(self.shared.postprocess.cancel_running_locked(id)),
            PipelineJobStatus::Done | PipelineJobStatus::Failed | PipelineJobStatus::Cancelled => {
                Ok(false)
            }
        }
    }

    /// 重试已失败或已取消的流水线作业（仅从本地原文件重跑，0 字节网络流量）。
    pub fn postprocess_retry(&self, id: PipelineJobId) -> Result<Option<PipelineJob>, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let updated = {
            let mut store = lock(&self.shared.store);
            self.shared
                .write_in(&mut store, |tx| postprocess_store::requeue_job(tx, id))?
        };
        if let Some(snap) = &updated {
            self.shared.postprocess.notify();
            self.shared.schedule_wake.notify_one();
            self.shared
                .events
                .send(Event::PostprocessChanged(Box::new(snap.clone())));
        }
        Ok(updated)
    }

    /// 删除已结束的流水线作业记录（不删除原文件或成品文件）。
    pub fn postprocess_remove(&self, id: PipelineJobId) -> Result<bool, Error> {
        let mut store = lock(&self.shared.store);
        self.shared
            .write_in(&mut store, |tx| postprocess_store::delete_job(tx, id))
    }

    /// 清除所有已完成/失败/已取消的流水线作业记录。
    pub fn postprocess_clear_finished(&self) -> Result<usize, Error> {
        let mut store = lock(&self.shared.store);
        self.shared
            .write_in(&mut store, postprocess_store::clear_finished_jobs)
    }

    /// 列出所有后台流水线作业（按编号降序）。
    pub fn postprocess_list(&self) -> Result<Vec<PipelineJob>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| postprocess_store::list_jobs(&tx))
    }

    /// 查询单条流水线作业。
    pub fn postprocess_get(&self, id: PipelineJobId) -> Result<Option<PipelineJob>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| postprocess_store::get_job(&tx, id))
    }

    /// 查询与某个下载任务关联的全部后处理流水线作业（按编号降序）。
    pub fn postprocess_jobs_for_task(&self, id: TaskId) -> Result<Vec<PipelineJob>, Error> {
        let mut store = lock(&self.shared.store);
        store
            .transaction()
            .and_then(|tx| postprocess_store::list_jobs_for_task(&tx, id))
    }

    /// 推导默认预览输出文件名（供桌面端画布实时展示预计输出路径）。
    pub fn postprocess_preview_output_path(
        &self,
        source: &Path,
        steps: &[PipelineStep],
        output_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        let catalog = self.shared.build_step_catalog();
        let enabled: Vec<&PipelineStep> = steps.iter().filter(|s| s.enabled).collect();
        let last = enabled.last()?;
        let (suffix, ext) = match last.processor.as_str() {
            PROCESSOR_LOSSLESS => match last.action.as_str() {
                "extract-audio" => {
                    let ext = match last
                        .params
                        .get("format")
                        .and_then(serde_json::Value::as_str)
                    {
                        Some("mp3") => "mp3",
                        Some("flac") => "flac",
                        Some("opus") => "opus",
                        Some("mka") => "mka",
                        _ => "m4a",
                    };
                    ("audio", ext)
                }
                "remux" => {
                    let c = parse_container(
                        last.params
                            .get("container")
                            .and_then(serde_json::Value::as_str),
                        TargetContainer::Mkv,
                    );
                    ("remux", c.extension())
                }
                "mux-external" => {
                    let c = parse_container(
                        last.params
                            .get("container")
                            .and_then(serde_json::Value::as_str),
                        TargetContainer::Mkv,
                    );
                    ("mux", c.extension())
                }
                "concat" => {
                    let c = parse_container(
                        last.params
                            .get("container")
                            .and_then(serde_json::Value::as_str),
                        TargetContainer::Mp4,
                    );
                    ("concat", c.extension())
                }
                _ => {
                    let c = parse_container(
                        last.params
                            .get("container")
                            .and_then(serde_json::Value::as_str),
                        default_container_for_input(source),
                    );
                    ("clip", c.extension())
                }
            },
            PROCESSOR_TRANSCODE => match map_transcode_preset(last) {
                Ok(p) => (p.default_suffix(), p.default_extension()),
                Err(_) => ("encoded", "mp4"),
            },
            _ => {
                let ext = catalog
                    .iter()
                    .find(|c| c.processor == last.processor && c.action == last.action)
                    .and_then(|c| c.output_ext.as_deref())
                    .or_else(|| source.extension().and_then(|e| e.to_str()))
                    .unwrap_or("mp4");
                (last.action.as_str(), ext)
            }
        };
        let dir = output_dir
            .map(Path::to_path_buf)
            .or_else(|| source.parent().map(Path::to_path_buf))?;
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("output");
        Some(dir.join(format!("{stem}.{suffix}.{ext}")))
    }
}
