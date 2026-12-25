//! `Handle` 的离线无损媒体工具箱方法（不写 SQLite、不占下载并发槽位）。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::task::JoinHandle;

use super::{Event, Handle};
use crate::Error;
use crate::toolbox::{
    CancelToken, CompatibilityReport, KeyframeAlign, MediaProbe, RemuxRequest, ToolboxError,
    ToolboxJob, ToolboxJobId, ToolboxManager, ToolboxRequest, run_in_blocking,
};

impl Handle {
    /// 离线探测任意本地常规媒体文件的容器、时长、章节、封面与轨道明细（零网络流量）。
    pub fn toolbox_probe(&self, path: PathBuf) -> JoinHandle<Result<MediaProbe, ToolboxError>> {
        self.shared.runtime.spawn_blocking(move || {
            if !path.is_absolute() {
                return Err(ToolboxError::InvalidPath {
                    path,
                    reason: "路径必须为绝对路径".to_owned(),
                });
            }
            solen_toolbox::probe_media(&path)
        })
    }

    /// 离线探测指定起点之前最近的关键帧时刻（用于关键帧截取前界面实时展示对齐时刻）。
    /// 支持调用方传入 `cancel` 在切换文件或退出时提前中止大文件扫描。
    pub fn toolbox_probe_keyframe(
        &self,
        path: PathBuf,
        start_us: i64,
        cancel: CancelToken,
    ) -> JoinHandle<Result<KeyframeAlign, ToolboxError>> {
        let manager = Arc::clone(&self.shared.toolbox);
        self.shared.runtime.spawn_blocking(move || {
            if !path.is_absolute() {
                return Err(ToolboxError::InvalidPath {
                    path,
                    reason: "路径必须为绝对路径".to_owned(),
                });
            }
            let scan_id = manager.register_scan(cancel.clone())?;
            struct ScanGuard {
                manager: Arc<ToolboxManager>,
                id: u64,
            }
            impl Drop for ScanGuard {
                fn drop(&mut self) {
                    self.manager.finish_scan(self.id);
                }
            }
            let _guard = ScanGuard {
                manager,
                id: scan_id,
            };
            solen_toolbox::probe_keyframe_before(&path, start_us, &cancel)
        })
    }

    /// 离线执行容器与轨道编码兼容性预检（含源轨道与外挂音轨/字幕）。
    pub fn toolbox_check_compatibility(
        &self,
        request: RemuxRequest,
    ) -> JoinHandle<Result<CompatibilityReport, ToolboxError>> {
        self.shared.runtime.spawn_blocking(move || {
            ToolboxManager::validate_request_paths(&ToolboxRequest::Remux(request.clone()))?;
            let probe = solen_toolbox::probe_media(&request.input)?;
            solen_toolbox::check_remux_compatibility(&probe, &request)
        })
    }

    /// 在后台阻塞线程池发起一项离线无损工具箱作业（零网络流量，不占下载并发名额）。
    pub fn toolbox_start(&self, request: ToolboxRequest) -> Result<ToolboxJob, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if let Err(err) = ToolboxManager::validate_request_paths(&request) {
            return Err(Error::InvalidInput(err.to_string()));
        }
        let (job, cancel) = self.shared.toolbox.register(&request)?;
        self.shared
            .events
            .send(Event::ToolboxChanged(Box::new(job.clone())));

        let shared = Arc::clone(&self.shared);
        let job_id = job.id;
        let manager = Arc::clone(&shared.toolbox);
        self.shared.tracker.spawn_on(
            async move {
                let manager_for_task = Arc::clone(&manager);
                let shared_for_task = Arc::clone(&shared);
                let join = tokio::task::spawn_blocking(move || {
                    run_in_blocking(manager_for_task, job_id, request, cancel, move |snap| {
                        shared_for_task
                            .events
                            .send(Event::ToolboxChanged(Box::new(snap)));
                    });
                })
                .await;
                if let Err(err) = join
                    && let Some(snap) =
                        manager.fail_aborted(job_id, format!("离线处理任务异常中止：{err}"))
                {
                    shared.events.send(Event::ToolboxChanged(Box::new(snap)));
                }
            },
            &self.shared.runtime,
        );
        Ok(job)
    }

    /// 取消运行中的离线工具箱作业（底层自动删除 `.solen-tmp-*` 临时文件）。
    pub fn toolbox_cancel(&self, id: ToolboxJobId) -> Result<bool, Error> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        Ok(self.shared.toolbox.cancel(id))
    }

    /// 列出当前会话内所有离线工具箱作业（按编号降序）。
    pub fn toolbox_jobs(&self) -> Vec<ToolboxJob> {
        self.shared.toolbox.list()
    }

    /// 查询单条离线工具箱作业状态。
    pub fn toolbox_job(&self, id: ToolboxJobId) -> Option<ToolboxJob> {
        self.shared.toolbox.get(id)
    }

    /// 清除已完成/失败/已取消的离线工具箱历史记录（保留运行中作业）。
    pub fn toolbox_clear_finished(&self) {
        self.shared.toolbox.clear_finished();
    }
}
