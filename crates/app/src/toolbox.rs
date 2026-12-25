//! 本地已完成文件离线无损工具箱服务管理（不入 SQLite 任务表、不占网络下载并发名额）：
//! - 封装 `solen-toolbox` 的离线探测、关键帧对齐、兼容性预检与后台无损执行；
//! - 全程只接受绝对本地路径，经 `solen-toolbox` 强校验常规文件与永不覆盖原文件红线；
//! - 支持进度实时回调、随时取消并清理临时文件，以及应用退出时统一中止清理。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::Error;
use serde::{Deserialize, Serialize};
pub use solen_toolbox::{
    AudioExportFormat, CancelToken, ChapterInfo, ClipRange, CompatIssue, CompatLevel,
    CompatibilityReport, ConcatRequest, ConflictPolicy, CoverInfo, DynamicRange,
    ExternalAudioInput, ExternalSubtitleInput, ExtractAudioRequest, KeyframeAlign, MediaProbe,
    ProgressUpdate, RemuxRequest, StreamKind, SubtitleCompatPolicy, TargetContainer, ToolboxError,
    ToolboxOutput, ToolboxRequest, TrackInfo, TrackSelection, default_output_path,
    format_timestamp_us, parse_user_timestamp_us,
};

/// 离线工具箱作业编号（仅当前进程会话内单调递增，不入 SQLite）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ToolboxJobId(pub u64);

/// 离线工具箱作业类型标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolboxJobKind {
    Remux,
    ExtractAudio,
    MuxExternal,
    Clip,
    Concat,
}

/// 离线工具箱作业运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolboxJobStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// 单条离线工具箱作业快照（面向桌面界面与本机控制协议）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolboxJob {
    pub id: ToolboxJobId,
    pub kind: ToolboxJobKind,
    pub input: PathBuf,
    pub outputs: Vec<PathBuf>,
    pub status: ToolboxJobStatus,
    pub progress_done: u64,
    pub progress_total: u64,
    pub stage: String,
    pub total_bytes: u64,
    pub aligned_start_us: Option<i64>,
    pub chapters_written: usize,
    pub covers_written: usize,
    pub verified_streams: usize,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl ToolboxJob {
    pub fn is_terminal(&self) -> bool {
        !matches!(self.status, ToolboxJobStatus::Running)
    }
}

/// 内存中最多保留的已完成/已取消作业历史条数。
const MAX_HISTORY: usize = 50;

struct RunningEntry {
    job: ToolboxJob,
    cancel: Option<CancelToken>,
}

#[derive(Default)]
struct ToolboxState {
    closed: bool,
    jobs: HashMap<ToolboxJobId, RunningEntry>,
    scans: HashMap<u64, CancelToken>,
}

/// 服务内持有的离线工具箱作业管理器。
#[derive(Default)]
pub(crate) struct ToolboxManager {
    next_id: AtomicU64,
    next_scan_id: AtomicU64,
    state: Mutex<ToolboxState>,
}

impl ToolboxManager {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            next_scan_id: AtomicU64::new(1),
            state: Mutex::new(ToolboxState::default()),
        }
    }

    /// 校验请求中全部本地路径均为绝对路径（防止控制协议传入相对路径绕过预期目录）。
    pub(crate) fn validate_request_paths(req: &ToolboxRequest) -> Result<(), ToolboxError> {
        let check_abs = |p: &Path| -> Result<(), ToolboxError> {
            if !p.is_absolute() {
                return Err(ToolboxError::InvalidPath {
                    path: p.to_path_buf(),
                    reason: "路径必须为绝对路径".to_owned(),
                });
            }
            Ok(())
        };
        match req {
            ToolboxRequest::Remux(r) => {
                check_abs(&r.input)?;
                if let Some(out) = &r.output {
                    check_abs(out)?;
                }
                for a in &r.external_audios {
                    check_abs(&a.path)?;
                }
                for s in &r.external_subtitles {
                    check_abs(&s.path)?;
                }
            }
            ToolboxRequest::ExtractAudio(r) => {
                check_abs(&r.input)?;
                if let Some(dir) = &r.output_dir {
                    check_abs(dir)?;
                }
                if let Some(file) = &r.output_file {
                    check_abs(file)?;
                }
            }
            ToolboxRequest::Concat(r) => {
                for p in &r.inputs {
                    check_abs(p)?;
                }
                if let Some(out) = &r.output {
                    check_abs(out)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn register(
        &self,
        req: &ToolboxRequest,
    ) -> Result<(ToolboxJob, CancelToken), Error> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err(Error::Closed);
        }
        let id = ToolboxJobId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let kind = classify_request(req);
        let input = primary_input(req);
        let cancel = CancelToken::new();
        let job = ToolboxJob {
            id,
            kind,
            input,
            outputs: Vec::new(),
            status: ToolboxJobStatus::Running,
            progress_done: 0,
            progress_total: 100,
            stage: "probing".to_owned(),
            total_bytes: 0,
            aligned_start_us: None,
            chapters_written: 0,
            covers_written: 0,
            verified_streams: 0,
            warnings: Vec::new(),
            error: None,
            created_at: unix_now(),
            finished_at: None,
        };
        guard.jobs.insert(
            id,
            RunningEntry {
                job: job.clone(),
                cancel: Some(cancel.clone()),
            },
        );
        prune_finished(&mut guard.jobs);
        Ok((job, cancel))
    }

    /// 登记一次离线扫描的取消令牌，便于服务关闭时一并中止。
    pub(crate) fn register_scan(&self, cancel: CancelToken) -> Result<u64, ToolboxError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            cancel.cancel();
            return Err(ToolboxError::Cancelled);
        }
        let id = self.next_scan_id.fetch_add(1, Ordering::Relaxed);
        guard.scans.insert(id, cancel);
        Ok(id)
    }

    pub(crate) fn finish_scan(&self, id: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.scans.remove(&id);
    }

    pub(crate) fn update_progress(
        &self,
        id: ToolboxJobId,
        update: ProgressUpdate,
    ) -> Option<ToolboxJob> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.jobs.get_mut(&id)?;
        if entry.job.is_terminal() {
            return None;
        }
        entry.job.progress_done = update.done;
        entry.job.progress_total = update.total;
        entry.job.stage = update.stage.to_owned();
        Some(entry.job.clone())
    }

    pub(crate) fn finish(
        &self,
        id: ToolboxJobId,
        outcome: Result<ToolboxOutput, ToolboxError>,
    ) -> Option<ToolboxJob> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.jobs.get_mut(&id)?;
        entry.cancel = None;
        entry.job.finished_at = Some(unix_now());
        match outcome {
            Ok(out) => {
                entry.job.status = ToolboxJobStatus::Done;
                entry.job.progress_done = 100;
                entry.job.progress_total = 100;
                entry.job.stage = "done".to_owned();
                entry.job.outputs = out.outputs;
                entry.job.total_bytes = out.total_bytes;
                entry.job.aligned_start_us = out.aligned_start_us;
                entry.job.chapters_written = out.chapters_written;
                entry.job.covers_written = out.covers_written;
                entry.job.verified_streams = out.verified_streams;
                entry.job.warnings = out.warnings;
                entry.job.error = None;
            }
            Err(ToolboxError::Cancelled) => {
                entry.job.status = ToolboxJobStatus::Cancelled;
                entry.job.stage = "cancelled".to_owned();
                entry.job.error = None;
            }
            Err(err) => {
                entry.job.status = ToolboxJobStatus::Failed;
                entry.job.stage = "failed".to_owned();
                entry.job.error = Some(err.to_string());
            }
        }
        let snapshot = entry.job.clone();
        prune_finished(&mut guard.jobs);
        Some(snapshot)
    }

    /// 阻塞任务本身异常中止（如 panic 或调度取消）时强制落为失败终态，避免作业永久滞留 Running。
    pub(crate) fn fail_aborted(&self, id: ToolboxJobId, message: String) -> Option<ToolboxJob> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.jobs.get_mut(&id)?;
        if entry.job.is_terminal() {
            return None;
        }
        entry.cancel = None;
        entry.job.finished_at = Some(unix_now());
        entry.job.status = ToolboxJobStatus::Failed;
        entry.job.stage = "failed".to_owned();
        entry.job.error = Some(message);
        let snapshot = entry.job.clone();
        prune_finished(&mut guard.jobs);
        Some(snapshot)
    }

    pub(crate) fn cancel(&self, id: ToolboxJobId) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.jobs.get(&id) else {
            return false;
        };
        if let Some(token) = &entry.cancel {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// 标记管理器关闭并取消全部进行中的作业与关键帧扫描，与 `register` 共用同一把锁消除关闭竞态。
    pub(crate) fn cancel_all_and_close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        for entry in guard.jobs.values() {
            if let Some(token) = &entry.cancel {
                token.cancel();
            }
        }
        for token in guard.scans.values() {
            token.cancel();
        }
    }

    pub(crate) fn list(&self) -> Vec<ToolboxJob> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut jobs: Vec<ToolboxJob> = guard.jobs.values().map(|e| e.job.clone()).collect();
        jobs.sort_by_key(|a| std::cmp::Reverse(a.id));
        jobs
    }

    pub(crate) fn get(&self, id: ToolboxJobId) -> Option<ToolboxJob> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.jobs.get(&id).map(|e| e.job.clone())
    }

    pub(crate) fn clear_finished(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.jobs.retain(|_, entry| !entry.job.is_terminal());
    }
}

fn classify_request(req: &ToolboxRequest) -> ToolboxJobKind {
    match req {
        ToolboxRequest::Remux(r) => {
            if r.clip.is_some() {
                ToolboxJobKind::Clip
            } else if !r.external_audios.is_empty() || !r.external_subtitles.is_empty() {
                ToolboxJobKind::MuxExternal
            } else {
                ToolboxJobKind::Remux
            }
        }
        ToolboxRequest::ExtractAudio(_) => ToolboxJobKind::ExtractAudio,
        ToolboxRequest::Concat(_) => ToolboxJobKind::Concat,
    }
}

fn primary_input(req: &ToolboxRequest) -> PathBuf {
    match req {
        ToolboxRequest::Remux(r) => r.input.clone(),
        ToolboxRequest::ExtractAudio(r) => r.input.clone(),
        ToolboxRequest::Concat(r) => r.inputs.first().cloned().unwrap_or_default(),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn prune_finished(map: &mut HashMap<ToolboxJobId, RunningEntry>) {
    let mut finished_ids: Vec<ToolboxJobId> = map
        .values()
        .filter(|e| e.job.is_terminal())
        .map(|e| e.job.id)
        .collect();
    if finished_ids.len() <= MAX_HISTORY {
        return;
    }
    finished_ids.sort();
    let drop_count = finished_ids.len() - MAX_HISTORY;
    for id in finished_ids.into_iter().take(drop_count) {
        map.remove(&id);
    }
}

/// 供 `Handle::toolbox_start` 调用的后台执行器辅助，负责节流进度并推送状态变更。
pub(crate) fn run_in_blocking<F>(
    manager: Arc<ToolboxManager>,
    job_id: ToolboxJobId,
    request: ToolboxRequest,
    cancel: CancelToken,
    mut emit: F,
) where
    F: FnMut(ToolboxJob),
{
    let mut last_pct: Option<(u64, &'static str)> = None;
    let outcome = solen_toolbox::execute(&request, &cancel, &mut |update| {
        let key = (update.done, update.stage);
        if last_pct == Some(key) {
            return;
        }
        last_pct = Some(key);
        if let Some(snap) = manager.update_progress(job_id, update) {
            emit(snap);
        }
    });
    if let Some(final_snap) = manager.finish(job_id, outcome) {
        emit(final_snap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_tracks_progress_cancel_and_rejects_relative_paths() {
        let rel_req = ToolboxRequest::Remux(RemuxRequest {
            input: PathBuf::from("relative/sample.mkv"),
            output: None,
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::AutoNumber,
        });
        assert!(ToolboxManager::validate_request_paths(&rel_req).is_err());

        let abs = std::env::temp_dir().join("toolbox_unit_dummy.mkv");
        let abs_req = ToolboxRequest::Remux(RemuxRequest {
            input: abs.clone(),
            output: Some(std::env::temp_dir().join("toolbox_unit_out.mp4")),
            container: TargetContainer::Mp4,
            tracks: Vec::new(),
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip: None,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            conflict: ConflictPolicy::AutoNumber,
        });
        assert!(ToolboxManager::validate_request_paths(&abs_req).is_ok());

        let mgr = ToolboxManager::new();
        let (job, token) = mgr.register(&abs_req).expect("注册工具箱作业");
        assert_eq!(job.status, ToolboxJobStatus::Running);
        assert_eq!(job.kind, ToolboxJobKind::Remux);
        let updated = mgr
            .update_progress(
                job.id,
                ProgressUpdate {
                    done: 40,
                    total: 100,
                    stage: "processing",
                },
            )
            .expect("更新进度");
        assert_eq!(updated.progress_done, 40);
        assert!(mgr.cancel(job.id));
        assert!(token.is_cancelled());
        let ended = mgr.finish(job.id, Err(ToolboxError::Cancelled)).unwrap();
        assert_eq!(ended.status, ToolboxJobStatus::Cancelled);
        assert_eq!(mgr.list().len(), 1);
        mgr.clear_finished();
        assert!(mgr.list().is_empty());

        let scan_tok = CancelToken::new();
        let _scan_id = mgr.register_scan(scan_tok.clone()).expect("登记扫描");
        mgr.cancel_all_and_close();
        assert!(scan_tok.is_cancelled());
        assert!(matches!(mgr.register(&abs_req), Err(Error::Closed)));
        assert!(matches!(
            mgr.register_scan(CancelToken::new()),
            Err(ToolboxError::Cancelled)
        ));
    }
}
