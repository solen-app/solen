//! 对任务的操作：粘贴、新建、暂停与停止、读任务目录、继续、改请求头、放弃、从列表移除，与任务停下后的查看。要等的
//! 操作在这里收尾，窗口关掉也照常进行；各行的增删改见服务的事件（[`Tasks::apply`]）。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::Context;
use hs_m3u8_core::Saved;
use solen_app::{
    BatchId, BatchItemId, BatchItemOverride, BatchPreferences, Error, FailureKind, Kind, Rejected,
    Status, SubmitOutcome, Task, TaskId,
};
use tokio::sync::oneshot;

use super::Tasks;
use super::row::{Disk, Present, Row};
use crate::signals::{Kept, Level, Message};

/// 一次粘贴的结果。
pub struct Pasted {
    /// 建出的任务，按粘贴的先后
    pub created: Vec<TaskId>,
    /// 没建成的各行，按粘贴的先后
    pub refused: Vec<Refusal>,
}

/// 提交多条输入时，无法识别的条目也保留在预览中。
pub enum Submitted {
    Single(Pasted),
    Batch(BatchId),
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
        Error::TorrentTaken(_) => tr!(
            "这个种子已在任务里",
            "這個種子已在任務裡",
            "This torrent is already in the task list"
        )
        .to_owned(),
        error => crate::i18n::error(&error),
    }
}

/// 此刻的 Unix 秒：任务的新建时间；系统时钟早于 1970 年时为原因。
fn now_seconds() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or_else(|| {
            tr!(
                "系统时钟早于 1970 年，无法新建任务",
                "系統時鐘早於 1970 年，無法新建任務",
                "Cannot add tasks. The system clock is set before 1970."
            )
            .to_owned()
        })
}

/// 继续一个停着的任务的叫法：选了只写出的改回续录叫继续录制，失败的叫重试，暂停的叫继续。
pub fn resume_label(failed: bool, write_only: bool) -> &'static str {
    match (write_only, failed) {
        (true, _) => tr!("继续录制", "繼續錄製", "Resume recording"),
        (false, true) => tr!("重试", "重試", "Retry"),
        (false, false) => tr!("继续", "繼續", "Resume"),
    }
}

/// 将服务返回的逐行建任务结果转为界面层 [`Pasted`]。
fn collect_pasted(lines: Vec<Result<Task, Rejected>>) -> Pasted {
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

impl Tasks {
    /// 将插件 `browse` 返回的非空候选条目一律进入批量预览舞台（不绕过确认直接建任务）。
    pub fn create_batch_from_browse(
        &mut self,
        outcome: solen_app::BrowseOutcome,
        _cx: &mut Context<Self>,
    ) -> Result<BatchId, String> {
        if self.quitting() {
            return Err(tr!(
                "正在退出，无法新建任务",
                "正在結束，無法新建任務",
                "Cannot add tasks while quitting"
            )
            .to_owned());
        }
        let at = now_seconds()?;
        self.service
            .create_batch_from_browse(outcome, &self.folder, true, at)
            .map(|batch| batch.id)
            .map_err(refusal)
    }

    /// 提交粘贴的文本并附带单任务下载后处理绑定策略。
    pub fn submit_text_with_postprocess(
        &mut self,
        text: &str,
        postprocess: Option<solen_app::TaskPostprocessBinding>,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Submitted>, String> {
        if self.quitting() {
            return Err(tr!(
                "正在退出，无法新建任务",
                "正在結束，無法新建任務",
                "Cannot add tasks while quitting"
            )
            .to_owned());
        }
        let at = now_seconds()?;
        let stamp = crate::clock::now("%m-%d %H:%M");
        let default_title = tr_format!("粘贴 · {stamp}", "貼上 · {stamp}", "Pasted · {stamp}");
        let (reply, submitted) = oneshot::channel();
        let handle = self.service.preview_text_with_postprocess(
            text,
            Some(default_title),
            &self.folder,
            true,
            at,
            postprocess,
        );
        let whole = text.trim().to_owned();
        cx.background_executor()
            .spawn(async move {
                let outcome = match handle.await {
                    Ok(Ok(SubmitOutcome::Batch(batch))) => Submitted::Batch(batch.id),
                    Ok(Ok(SubmitOutcome::Single(lines))) => {
                        Submitted::Single(collect_pasted(lines))
                    }
                    Ok(Err(error)) => Submitted::Single(Pasted {
                        created: Vec::new(),
                        refused: vec![Refusal {
                            text: whole,
                            reason: refusal(error),
                            existing: None,
                        }],
                    }),
                    Err(join) => Submitted::Single(Pasted {
                        created: Vec::new(),
                        refused: vec![Refusal {
                            text: whole,
                            reason: tr_format!(
                                "新建时出错：{join}",
                                "新建時出錯：{join}",
                                "Could not add task. {join}"
                            ),
                            existing: None,
                        }],
                    }),
                };
                let _unread = reply.send(outcome);
            })
            .detach();
        Ok(submitted)
    }

    /// 为指定任务绑定或更换下载后处理策略。
    pub fn set_task_postprocess_binding(
        &mut self,
        id: TaskId,
        binding: solen_app::TaskPostprocessBinding,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.service.set_task_postprocess_binding(id, binding) {
            self.add_notice(tr_format!(
                "设置下载后处理失败：{}",
                "設定下載後處理失敗：{}",
                "Could not update post-processing rule. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 对已完成任务或本地媒体文件一键提交后台多步流水线后处理作业。
    pub fn enqueue_postprocess(
        &mut self,
        request: solen_app::NewPipelineJobRequest,
        cx: &mut Context<Self>,
    ) -> Result<solen_app::PipelineJob, String> {
        match self.service.postprocess_enqueue(request) {
            Ok(job) => {
                if let Some(slot) = self.pipeline_jobs.iter_mut().find(|j| j.id == job.id) {
                    *slot = job.clone();
                } else {
                    self.pipeline_jobs.insert(0, job.clone());
                }
                cx.emit(super::TasksEvent::PostprocessChanged);
                cx.notify();
                Ok(job)
            }
            Err(error) => {
                let msg = crate::i18n::error(&error);
                self.add_notice(tr_format!(
                    "加入媒体处理队列失败：{msg}",
                    "加入媒體處理佇列失敗：{msg}",
                    "Could not enqueue media processing job. {msg}"
                ));
                cx.notify();
                Err(msg)
            }
        }
    }

    /// 停止指定排队或运行中的后处理流水线作业（不影响原下载成品）。
    pub fn cancel_postprocess(&mut self, id: solen_app::PipelineJobId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.postprocess_cancel(id) {
            self.add_notice(tr_format!(
                "停止媒体处理作业失败：{}",
                "停止媒體處理作業失敗：{}",
                "Could not stop media processing job. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 重试已失败或已取消的后处理流水线作业（仅从本地原文件重跑，0 网络流量）。
    pub fn retry_postprocess(&mut self, id: solen_app::PipelineJobId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.postprocess_retry(id) {
            self.add_notice(tr_format!(
                "重试媒体处理作业失败：{}",
                "重試媒體處理作業失敗：{}",
                "Could not retry media processing job. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 新建一条直播预约并同步写入内存快照，供左栏「等待开播」分组与右侧舞台同一帧立即选中展示。
    pub fn create_live_reservation(
        &mut self,
        request: solen_app::NewLiveReservation,
        cx: &mut Context<Self>,
    ) -> Result<solen_app::LiveReservation, String> {
        match self.service.live_reservation_create(request) {
            Ok(reservation) => {
                if let Some(slot) = self
                    .live_reservations
                    .iter_mut()
                    .find(|r| r.id == reservation.id)
                {
                    *slot = reservation.clone();
                } else {
                    self.live_reservations.insert(0, reservation.clone());
                }
                cx.emit(super::TasksEvent::LiveReservationChanged);
                cx.notify();
                Ok(reservation)
            }
            Err(error) => Err(crate::i18n::error(&error)),
        }
    }

    /// 立即对指定直播预约发起一次开播探测（检测到开播立即自动建单录制）。
    pub fn probe_live_reservation_now(
        &mut self,
        id: solen_app::LiveReservationId,
        cx: &mut Context<Self>,
    ) {
        match self.service.live_reservation_probe_now(id) {
            Ok(updated) => {
                if let Some(slot) = self.live_reservations.iter_mut().find(|r| r.id == id) {
                    *slot = updated;
                } else {
                    self.live_reservations.insert(0, updated);
                }
                if self.service.is_live_reservation_probing(id) {
                    self.probing_live_reservations.insert(id);
                }
                cx.emit(super::TasksEvent::LiveReservationChanged);
            }
            Err(error) => {
                self.probing_live_reservations.remove(&id);
                self.add_notice(tr_format!(
                    "立即检测开播失败：{}",
                    "立即檢測開播失敗：{}",
                    "Could not check live status. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    /// 取消一条活跃直播预约并同步刷新内存快照。
    pub fn cancel_live_reservation(
        &mut self,
        id: solen_app::LiveReservationId,
        cx: &mut Context<Self>,
    ) {
        self.probing_live_reservations.remove(&id);
        match self.service.live_reservation_cancel(id) {
            Ok(Some(updated)) => {
                if let Some(slot) = self.live_reservations.iter_mut().find(|r| r.id == id) {
                    *slot = updated;
                }
                cx.emit(super::TasksEvent::LiveReservationChanged);
            }
            Ok(None) => {}
            Err(error) => {
                self.add_notice(tr_format!(
                    "取消直播预约失败：{}",
                    "取消直播預約失敗：{}",
                    "Could not cancel live reservation. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    /// 移除一条直播预约记录并立即从内存快照中清理。
    pub fn remove_live_reservation(
        &mut self,
        id: solen_app::LiveReservationId,
        cx: &mut Context<Self>,
    ) {
        self.probing_live_reservations.remove(&id);
        match self.service.live_reservation_remove(id) {
            Ok(_) => {
                self.live_reservations.retain(|r| r.id != id);
                cx.emit(super::TasksEvent::LiveReservationChanged);
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "移除直播预约失败：{}",
                    "移除直播預約失敗：{}",
                    "Could not remove live reservation. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    /// 提交选定或拖入的文件路径，文本文件按非空行计数。
    pub fn submit_paths(
        &mut self,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Submitted>, String> {
        if self.quitting() {
            return Err(tr!(
                "正在退出，无法新建任务",
                "正在結束，無法新建任務",
                "Cannot add tasks while quitting"
            )
            .to_owned());
        }
        let at = now_seconds()?;
        let default_title = (paths.len() > 1).then(|| {
            let stamp = crate::clock::now("%m-%d %H:%M");
            tr_format!(
                "种子批次 · {stamp}",
                "種子批次 · {stamp}",
                "Torrents · {stamp}"
            )
        });
        let label = paths
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let (reply, submitted) = oneshot::channel();
        let handle =
            self.service
                .preview_paths(paths, default_title, self.folder.clone(), true, at);
        cx.background_executor()
            .spawn(async move {
                let outcome = match handle.await {
                    Ok(Ok(SubmitOutcome::Batch(batch))) => Submitted::Batch(batch.id),
                    Ok(Ok(SubmitOutcome::Single(lines))) => {
                        Submitted::Single(collect_pasted(lines))
                    }
                    Ok(Err(error)) => Submitted::Single(Pasted {
                        created: Vec::new(),
                        refused: vec![Refusal {
                            text: label,
                            reason: refusal(error),
                            existing: None,
                        }],
                    }),
                    Err(join) => Submitted::Single(Pasted {
                        created: Vec::new(),
                        refused: vec![Refusal {
                            text: label,
                            reason: tr_format!(
                                "导入文件时出错：{join}",
                                "匯入檔案時出錯：{join}",
                                "Could not import files. {join}"
                            ),
                            existing: None,
                        }],
                    }),
                };
                let _unread = reply.send(outcome);
            })
            .detach();
        Ok(submitted)
    }

    pub fn rename_batch(&mut self, id: BatchId, title: &str, cx: &mut Context<Self>) {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        match self.service.rename_batch(id, trimmed) {
            Ok(updated) => {
                if let Some(slot) = self.batches.iter_mut().find(|b| b.id == updated.id) {
                    *slot = updated;
                }
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "重命名批次失败：{}",
                    "重新命名批次失敗：{}",
                    "Could not rename batch. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    pub fn batch_rules(&self) -> Vec<solen_app::BatchRule> {
        self.service.batch_rules().unwrap_or_default()
    }

    pub fn save_batch_rule(&mut self, rule: solen_app::BatchRule, cx: &mut Context<Self>) {
        match self.service.save_batch_rule(rule) {
            Ok(saved) => {
                self.add_notice(tr_format!(
                    "已保存批量规则「{}」",
                    "已儲存批次規則「{}」",
                    "Saved batch rule \"{}\"",
                    saved.name
                ));
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "保存批量规则失败：{}",
                    "儲存批次規則失敗：{}",
                    "Could not save batch rule. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    pub fn preview_batch_submission(
        &self,
        id: BatchId,
    ) -> Option<solen_app::BatchSubmissionPreview> {
        self.service.preview_batch_submission(id).ok()
    }

    pub fn set_batch_preferences(
        &mut self,
        id: BatchId,
        prefs: BatchPreferences,
        cx: &mut Context<Self>,
    ) {
        match self.service.set_batch_preferences(id, prefs) {
            Ok(updated) => {
                if let Some(slot) = self.batches.iter_mut().find(|b| b.id == updated.id) {
                    *slot = updated;
                }
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "更新批量偏好失败：{}",
                    "更新批次偏好失敗：{}",
                    "Could not update batch preferences. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    pub fn set_batch_checked(
        &mut self,
        id: BatchId,
        item_ids: &[BatchItemId],
        checked: bool,
        cx: &mut Context<Self>,
    ) {
        match self.service.set_batch_checked(id, item_ids, checked) {
            Ok(updated) => {
                if let Some(slot) = self.batches.iter_mut().find(|b| b.id == updated.id) {
                    *slot = updated;
                }
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "更新勾选状态失败：{}",
                    "更新勾選狀態失敗：{}",
                    "Could not update selection. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    pub fn set_batch_item_override(
        &mut self,
        id: BatchId,
        item_id: BatchItemId,
        overrides: BatchItemOverride,
        cx: &mut Context<Self>,
    ) {
        match self.service.set_batch_item_override(id, item_id, overrides) {
            Ok(updated) => {
                if let Some(slot) = self.batches.iter_mut().find(|b| b.id == updated.id) {
                    *slot = updated;
                }
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "更新单条设置失败：{}",
                    "更新單條設定失敗：{}",
                    "Could not update item override. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }

    pub fn start_batch(&mut self, id: BatchId, cx: &mut Context<Self>) {
        if self.quitting() {
            return;
        }
        let at = match now_seconds() {
            Ok(at) => at,
            Err(reason) => {
                self.add_notice(reason);
                cx.notify();
                return;
            }
        };
        let handle = self.service.start_batch(id, at);
        cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _gone = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => this.add_notice(tr_format!(
                        "开始批量下载失败：{}",
                        "開始批次下載失敗：{}",
                        "Could not start batch. {}",
                        crate::i18n::error(&error)
                    )),
                    Err(join) => this.add_notice(tr_format!(
                        "开始批量下载时出错：{join}",
                        "開始批次下載時出錯：{join}",
                        "Error starting batch. {join}"
                    )),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn pause_batch(&mut self, id: BatchId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.pause_batch(id) {
            self.add_notice(tr_format!(
                "暂停批次失败：{}",
                "暫停批次失敗：{}",
                "Could not pause batch. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    pub fn resume_batch(&mut self, id: BatchId, cx: &mut Context<Self>) {
        if self.quitting() {
            return;
        }
        if let Err(error) = self.service.resume_batch(id) {
            self.add_notice(tr_format!(
                "继续批次失败：{}",
                "繼續批次失敗：{}",
                "Could not resume batch. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    pub fn move_batch_to_front(&mut self, id: BatchId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.move_batch_to_front(id) {
            self.add_notice(tr_format!(
                "调整批次排队顺序失败：{}",
                "調整批次排隊順序失敗：{}",
                "Could not reorder batch. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    pub fn retry_batch_failed(
        &mut self,
        id: BatchId,
        only_kind: Option<FailureKind>,
        ids: &[TaskId],
        cx: &mut Context<Self>,
    ) {
        if self.quitting() {
            return;
        }
        if let Err(error) = self.service.retry_selected_failures(id, only_kind, ids) {
            self.add_notice(tr_format!(
                "重试失败项时出错：{}",
                "重試失敗項時出錯：{}",
                "Could not retry failed items. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    pub fn reinstall_batch_failed_plugins(
        &mut self,
        id: BatchId,
        ids: &[TaskId],
        cx: &mut Context<Self>,
    ) {
        if self.quitting() {
            return;
        }
        if let Err(error) = self.service.reinstall_selected_plugins(id, ids) {
            self.add_notice(tr_format!(
                "安装插件并重试失败：{}",
                "安裝外掛並重試失敗：{}",
                "Could not install plugin and retry. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    pub fn apply_curl_to_batch_failed(
        &mut self,
        id: BatchId,
        kind: FailureKind,
        ids: &[TaskId],
        curl_text: &str,
        cx: &mut Context<Self>,
    ) {
        if self.quitting() {
            return;
        }
        if let Err(error) = self
            .service
            .apply_curl_to_selected_failures(id, kind, ids, curl_text)
        {
            self.add_notice(tr_format!(
                "粘贴 cURL 并重试失败：{}",
                "貼上 cURL 並重試失敗：{}",
                "Could not apply cURL and retry. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    pub fn discard_batch_failed_group(
        &mut self,
        id: BatchId,
        kind: FailureKind,
        ids: Vec<TaskId>,
        cx: &mut Context<Self>,
    ) {
        if self.quitting() {
            return;
        }
        let handle = self.service.discard_selected_failures(id, kind, ids);
        cx.spawn(async move |this, cx| {
            let error = match handle.await {
                Ok(Ok(_)) => return,
                Ok(Err(error)) => crate::i18n::error(&error),
                Err(join) => join.to_string(),
            };
            let _gone = this.update(cx, |this, cx| {
                this.add_notice(tr_format!(
                    "放弃失败项时出错：{error}",
                    "放棄失敗項時出錯：{error}",
                    "Could not discard failed items. {error}"
                ));
                cx.notify();
            });
        })
        .detach();
    }

    pub fn discard_batch(&mut self, id: BatchId, cx: &mut Context<Self>) {
        let handle = self.service.discard_batch(id);
        cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _gone = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(leftovers)) if !leftovers.is_empty() => {
                        let list = leftovers
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(tr!("、", "、", ", "));
                        this.add_notice(tr_format!(
                            "批次已放弃，以下临时内容未能删除：{list}",
                            "批次已放棄，以下暫存內容未能刪除：{list}",
                            "Batch discarded, but temporary files remained: {list}"
                        ));
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => this.add_notice(tr_format!(
                        "放弃批次失败：{}",
                        "放棄批次失敗：{}",
                        "Could not discard batch. {}",
                        crate::i18n::error(&error)
                    )),
                    Err(join) => this.add_notice(tr_format!(
                        "放弃批次时出错：{join}",
                        "放棄批次時出錯：{join}",
                        "Error discarding batch. {join}"
                    )),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn pause(&self, id: TaskId) {
        self.service.pause(id);
    }

    /// 暂停所有在排队、准备、运行的任务；直播录制留着已录的，继续时接着录。先暂停排队任务，避免运行任务停下后拉起它们。
    pub fn pause_all(&self) {
        for row in &self.rows {
            if row.task.status == Status::Queued {
                self.service.pause(row.task.id);
            }
        }
        for row in &self.rows {
            if matches!(row.task.status, Status::Running | Status::Preparing) {
                self.service.pause(row.task.id);
            }
        }
    }

    /// 立即开始排队中的任务（不计入并发上限）；没成时提示原因。
    pub fn start_now(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self.quitting() {
            return;
        }
        if let Err(error) = self.service.start_now(id) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "立即开始「{title}」失败：{}",
                "立即開始「{title}」失敗：{}",
                "Could not start “{title}” now. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 将排队中的任务移到队列最前；没成时提示原因。
    pub fn move_to_front(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.move_to_front(&[id]) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "调整「{title}」排队顺序失败：{}",
                "調整「{title}」排隊順序失敗：{}",
                "Could not reorder “{title}”. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 将排队中的任务移到 `before` 之前（None 表示队尾）；没成时提示原因。
    pub fn move_in_queue(&mut self, id: TaskId, before: Option<TaskId>, cx: &mut Context<Self>) {
        if let Err(error) = self.service.move_in_queue(id, before) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "调整「{title}」排队顺序失败：{}",
                "調整「{title}」排隊順序失敗：{}",
                "Could not reorder “{title}”. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 设置单任务下载限速（字节/秒，None 为不限）；没成时提示原因。
    pub fn set_task_speed_limit(
        &mut self,
        id: TaskId,
        limit: Option<std::num::NonZeroU64>,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.service.set_task_speed_limit(id, limit) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "设置「{title}」限速失败：{}",
                "設定「{title}」限速失敗：{}",
                "Could not set speed limit for “{title}”. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 停止直播录制并写出已录的。
    pub fn stop(&self, id: TaskId) {
        self.service.stop(id);
    }

    /// 在任务 `id` 的信号时间线上追加一条事件记录并刷新视图。
    pub fn record_signal(
        &mut self,
        id: TaskId,
        level: Level,
        message: Message,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_mut(id) {
            row.signal(level, message);
            cx.notify();
        }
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
            Status::Paused | Status::Failed(_) | Status::Queued
                if row.task.spec.pending().is_some() => {}
            Status::Paused | Status::Failed(_) | Status::Queued => self.inspect(id, false, cx),
            Status::Done => {
                let cloud = row.task.spec.cloud().is_some();
                self.check_output(id, None, cx);
                if cloud {
                    self.read_cloud_files(id);
                }
            }
            // 放弃没做完的任务目录可能已删了一部分，读出来的不说明什么
            Status::Preparing
            | Status::Waiting(_)
            | Status::Running
            | Status::DiscardUnfinished => {}
        }
    }

    /// 记录已完成点播视频零视频流量补字幕完成信号，并重新核对磁盘外挂字幕文件存在状态。
    pub fn record_subtitles_appended(
        &mut self,
        id: TaskId,
        files: usize,
        cues: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_mut(id) {
            row.signal(Level::Info, Message::SubtitlesAppended { files, cues });
        }
        self.check_output(id, None, cx);
    }

    /// 不改任务记录和做种路径。手工定位只用于本次会话中的打开和显示。
    pub fn check_output(&mut self, id: TaskId, located: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(row) = self
            .row(id)
            .filter(|r| r.task.status == Status::Done && !r.discarding)
        else {
            return;
        };
        let spec = &row.task.spec;
        let paths: Vec<_> = spec.outputs().into_iter().map(PathBuf::from).collect();
        let sidecars: Vec<PathBuf> = row
            .task
            .result
            .as_ref()
            .and_then(|res| res.media.as_deref())
            .map(|media| media.sidecar_files.clone())
            .unwrap_or_default();
        let mut torrent_probe = None;
        let playable = match &spec.kind {
            Kind::Hls(hls) => match &hls.output {
                solen_app::OutputSpec::Mp4(_) | solen_app::OutputSpec::Matroska(_) => {
                    PlayableOutput::File
                }
                solen_app::OutputSpec::Hls(_) => PlayableOutput::HlsDir,
                solen_app::OutputSpec::Both { .. } => PlayableOutput::FileOrHlsDir,
            },
            Kind::FlvLive(_) => PlayableOutput::File,
            Kind::Web(web) => {
                let has_media = web
                    .video
                    .as_ref()
                    .is_some_and(|key| key.video.maybe() || key.audio.maybe())
                    || web.audio.as_ref().is_some_and(|key| key.audio.maybe());
                if has_media {
                    PlayableOutput::File
                } else {
                    PlayableOutput::None
                }
            }
            Kind::File(file) => {
                if solen_app::is_playable_media(&file.path) {
                    PlayableOutput::File
                } else {
                    PlayableOutput::None
                }
            }
            Kind::Torrent(torrent) => {
                torrent_probe = Some((torrent.root.clone(), self.service.torrent_files(id)));
                PlayableOutput::None
            }
            Kind::Cloud(cloud) => {
                let files = self.service.cloud_files(id).unwrap_or_default();
                match cloud
                    .root
                    .as_deref()
                    .and_then(|root| solen_app::done_target_for_cloud(root, &files).1)
                {
                    Some(media_path) => PlayableOutput::ResolvedFile(media_path),
                    None => PlayableOutput::None,
                }
            }
            Kind::Pending(_) => PlayableOutput::None,
        };
        let expected = row.task.checksums.sha256.clone();
        // BT、云离线与本地 HLS 的字节数是文件总和，不能与根目录的大小比较。
        let size = row
            .task
            .result
            .as_ref()
            .filter(|res| {
                !res.segment_bytes
                    && (playable.expects_primary_file()
                        || spec.file().is_some()
                        || spec.web().is_some())
            })
            .map(|res| res.bytes);
        let needs_file_media_backfill = matches!(&spec.kind, Kind::File(file) if solen_app::is_playable_media(&file.path))
            && row
                .task
                .result
                .as_ref()
                .is_some_and(|res| res.media.is_none())
            && !self.probed_file_summaries.contains(&id);
        let row = self.row_mut(id).expect("上方已确认任务存在");
        row.reading += 1;
        let reading = row.reading;
        row.present = None;
        let checking = cx.background_executor().spawn(async move {
            let playable = if let Some((root, handle)) = torrent_probe {
                let files = handle.await.ok().and_then(Result::ok).unwrap_or_default();
                match solen_app::done_target_for_torrent(&root, &files).1 {
                    Some(media_path) => PlayableOutput::ResolvedFile(media_path),
                    None => PlayableOutput::None,
                }
            } else {
                playable
            };
            let has_sidecars = sidecars
                .iter()
                .any(|p| std::fs::symlink_metadata(p).is_ok_and(|meta| !meta.file_type().is_dir()));
            (
                check_paths(&paths, playable, located, expected.as_deref(), size),
                has_sidecars,
            )
        });
        cx.spawn(async move |this, cx| {
            let (result, has_sidecars) = checking.await;
            let _closed = this.update(cx, |this, cx| {
                let should_backfill = needs_file_media_backfill
                    && result
                        .as_ref()
                        .is_ok_and(|p| p.shown.is_some() && p.playable);
                if should_backfill && this.probed_file_summaries.insert(id) {
                    drop(this.service.backfill_file_media_summary(id));
                }
                let Some(row) = this
                    .row_mut(id)
                    .filter(|r| r.task.status == Status::Done && r.reading == reading)
                else {
                    return;
                };
                row.present = Some(match result {
                    Ok(mut present) => {
                        present.has_sidecars = has_sidecars;
                        present
                    }
                    Err(reason) => Present {
                        playable: false,
                        playable_path: None,
                        openable: false,
                        open_risky: false,
                        shown: None,
                        has_sidecars,
                        issue: Some(reason),
                    },
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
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
                    Err(join) => Disk::Unreadable(tr_format!(
                        "读取时出错：{join}",
                        "讀取時出錯：{join}",
                        "Could not read data. {join}"
                    )),
                };
                // 读的期间任务又运行过、停下了的，这次读到的已过时，停下时另读了
                if let Some(row) = this.row_mut(id)
                    && row.reading == reading
                {
                    row.disk = disk;
                }
                if then_resume {
                    let _started = this.resume_now(id);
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
            self.tell(
                tr!(
                    "正在退出，无法继续任务",
                    "正在結束，無法繼續任務",
                    "Cannot resume tasks while quitting"
                )
                .to_owned(),
                cx,
            );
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
            let started = self.resume_now(id);
            cx.notify();
            return started;
        }
        row.resuming = true;
        self.inspect(id, true, cx);
        cx.notify();
        true
    }

    /// 定下的网页视频任务因所需插件未装或损坏失败后，先安装插件再继续运行；退出中不开始。发起了时为 true，没成的
    /// 原因写进提示。
    pub fn install_task_plugin(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(
                tr!(
                    "正在退出，无法继续任务",
                    "正在結束，無法繼續任務",
                    "Cannot resume tasks while quitting"
                )
                .to_owned(),
                cx,
            );
            return false;
        }
        if !self.row(id).is_some_and(Row::idle) {
            return false;
        }
        let started = match self.service.install_task_plugin(id) {
            Ok(_) => {
                let row = self.row_mut(id).expect("上面刚找到这一行");
                row.signal(Level::Info, Message::Install);
                true
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "继续「{title}」失败：{}",
                    "繼續「{title}」失敗：{}",
                    "Could not resume “{title}”. {}",
                    crate::i18n::error(&error)
                ));
                false
            }
        };
        cx.notify();
        started
    }

    /// 不再续录，只把直播录制已录的写成输出；退出中不开始。开始写出了时为 true，没开始的原因写进提示。
    pub fn write_recorded(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(
                tr_format!(
                    "正在退出，「{title}」未写出",
                    "正在結束，「{title}」未輸出",
                    "Quitting without saving “{title}”"
                ),
                cx,
            );
            return false;
        }
        if !self.row(id).is_some_and(Row::idle) {
            return false;
        }
        let started = match self.service.write_recorded(id) {
            Ok(_) => {
                let row = self.row_mut(id).expect("上面刚找到这一行");
                row.signal(Level::Info, Message::StopRecording);
                true
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "「{title}」写出已录的内容失败：{}",
                    "「{title}」輸出已錄的內容失敗：{}",
                    "Could not save the recording for “{title}”. {}",
                    crate::i18n::error(&error)
                ));
                false
            }
        };
        cx.notify();
        started
    }

    /// 合并时内容放不进 MP4，无损改存 MKV（零网络重下）再跑：直播写出已录的，其余续传；退出中不改。
    pub fn switch_to_matroska(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(
                tr_format!(
                    "正在退出，「{title}」未改用 MKV",
                    "正在結束，「{title}」未改用 MKV",
                    "Quitting without switching “{title}” to MKV"
                ),
                cx,
            );
            return false;
        }
        let Some(live) = self.row(id).filter(|row| row.idle()).map(Row::recording) else {
            return false;
        };
        match self.service.switch_to_matroska(id) {
            Ok(_) => {}
            Err(error) => {
                self.tell(
                    tr_format!(
                        "「{title}」无法改用 MKV：{}",
                        "「{title}」無法改用 MKV：{}",
                        "Could not switch “{title}” to MKV. {}",
                        crate::i18n::error(&error)
                    ),
                    cx,
                );
                return false;
            }
        }
        if live {
            self.write_recorded(id, cx)
        } else {
            self.resume(id, cx)
        }
    }

    /// 内容放不进 MP4 时改存本地 HLS 再跑：直播只写出已录的，点播接着下；退出中不改。改了并发起了再跑时为 true，没成的
    /// 原因写进提示。
    pub fn switch_to_hls(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let title = self.title(id);
        if self.quitting() {
            self.tell(
                tr_format!(
                    "正在退出，「{title}」未改存本地 HLS",
                    "正在結束，「{title}」未改存本地 HLS",
                    "Quitting without switching “{title}” to local HLS"
                ),
                cx,
            );
            return false;
        }
        let Some(live) = self.row(id).filter(|row| row.idle()).map(Row::recording) else {
            return false;
        };
        match self.service.switch_to_hls(id) {
            Ok(_) => {}
            Err(error) => {
                self.tell(
                    tr_format!(
                        "「{title}」无法改存本地 HLS：{}",
                        "「{title}」無法改存本地 HLS：{}",
                        "Could not switch “{title}” to local HLS. {}",
                        crate::i18n::error(&error)
                    ),
                    cx,
                );
                return false;
            }
        }
        if live {
            self.write_recorded(id, cx)
        } else {
            self.resume(id, cx)
        }
    }

    fn resume_now(&mut self, id: TaskId) -> bool {
        let title = self.title(id);
        let quitting = self.quitting();
        let Some(row) = self.row_mut(id) else {
            return false;
        };
        row.resuming = false;
        if row.discarding {
            return false;
        }
        if quitting {
            self.add_notice(tr_format!(
                "正在退出，「{title}」未继续",
                "正在結束，「{title}」未繼續",
                "Quitting without resuming “{title}”"
            ));
            return false;
        }
        match self.service.resume(id) {
            Ok(_) => {
                let row = self.row_mut(id).expect("上面刚找到这一行");
                let bytes = |n| (n > 0).then_some(Kept::Bytes(n));
                let kept = match &row.disk {
                    Disk::Read(Some(Saved::Hls(saved))) => {
                        (saved.segments > 0).then_some(Kept::Segments(saved.segments))
                    }
                    Disk::Read(Some(Saved::File(saved))) => bytes(saved.bytes),
                    Disk::Cloud(files) => {
                        let done: u64 = files.iter().filter(|f| f.done).map(|f| f.size).sum();
                        (done > 0).then_some(Kept::Cloud(done))
                    }
                    Disk::Web(done) => bytes(*done),
                    Disk::Torrent(saved) if !saved.trusted => Some(Kept::Verify),
                    Disk::Torrent(saved) => bytes(saved.info.done),
                    Disk::Read(None) | Disk::Unread | Disk::Unreadable(_) => None,
                };
                row.signal(
                    Level::Info,
                    Message::Resume {
                        kept,
                        pending: row.task.spec.pending().is_some(),
                        failed: matches!(row.task.status, Status::Failed(_)),
                        write_only: row.task.write_only,
                    },
                );
                true
            }
            Err(error) => {
                self.add_notice(tr_format!(
                    "继续「{title}」失败：{}",
                    "繼續「{title}」失敗：{}",
                    "Could not resume “{title}”. {}",
                    crate::i18n::error(&error)
                ));
                false
            }
        }
    }

    /// 放弃任务（删掉已下载的内容）；进行与结果随服务的事件报来（见 [`Tasks::discarded`]）。
    pub fn discard(&self, id: TaskId) {
        drop(self.service.discard(id));
    }

    /// 让下完的 BT 任务做种；开始不了时提示原因。
    pub fn seed(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.seed(id) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "「{title}」无法开始做种：{}",
                "「{title}」無法開始做種：{}",
                "Could not seed “{title}”. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 把还没定下的磁力 / eD2k / 种子任务交给已就绪的云离线插件（整包离线，存到建任务时给的保存目录）；没成时提示原因（任务照旧准备）。
    pub fn offload(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.offload(id, solen_app::CloudProvider::Plugin) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "「{title}」无法交给云离线：{}",
                "「{title}」無法交給雲離線：{}",
                "Could not send “{title}” to cloud offload. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 将云离线任务（含历史内置 PikPak 迁出后遗留的未完成任务）显式绑定至指定云离线插件与可选账号，并立即恢复下载。
    pub fn bind_cloud_plugin_and_resume(
        &mut self,
        id: TaskId,
        plugin_id: &str,
        account_id: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Err(error) = self.service.bind_cloud_plugin(id, plugin_id, account_id) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "「{title}」绑定云离线插件失败：{}",
                "「{title}」綁定雲離線外掛失敗：{}",
                "Could not bind cloud plugin for “{title}”. {}",
                crate::i18n::error(&error)
            ));
            cx.notify();
            return false;
        }
        self.resume(id, cx)
    }

    /// 交上用户对停下等用户的任务 `id` 的选择（见 [`solen_app::Handle::choose`]）：任务回到准备中接着走。没成时提示
    /// 原因（任务照旧等用户），返回 false。
    pub fn choose(
        &mut self,
        id: TaskId,
        answer: solen_app::Answer,
        cx: &mut Context<Self>,
    ) -> bool {
        self.choose_output(id, answer, None, cx)
    }

    pub fn choose_output(
        &mut self,
        id: TaskId,
        answer: solen_app::Answer,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let result = match name {
            Some(name) => self.service.choose_named(id, answer, name),
            None => self.service.choose(id, answer),
        };
        let chosen = match result {
            Ok(_) => true,
            Err(error) => {
                let title = self.title(id);
                self.add_notice(tr_format!(
                    "「{title}」无法开始：{}",
                    "「{title}」無法開始：{}",
                    "Could not start “{title}”. {}",
                    crate::i18n::error(&error)
                ));
                false
            }
        };
        cx.notify();
        chosen
    }

    /// 因网站要登录而失败的任务 `id` 到网页里登录（见 [`solen_app::Handle::open_page`]）；开不了时提示原因。
    pub fn open_page(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if self.quitting() {
            self.tell(
                tr!(
                    "正在退出，无法打开网页",
                    "正在結束，無法開啟網頁",
                    "Cannot open a page while quitting"
                )
                .to_owned(),
                cx,
            );
            return;
        }
        if let Err(error) = self.service.open_page(id) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "「{title}」无法打开登录网页：{}",
                "「{title}」無法開啟登入網頁：{}",
                "Could not open the sign-in page for “{title}”. {}",
                crate::i18n::error(&error)
            ));
        }
        cx.notify();
    }

    /// 停止做种；记不进存储时提示原因（做种照旧）。
    pub fn stop_seeding(&mut self, id: TaskId, cx: &mut Context<Self>) {
        if let Err(error) = self.service.stop_seeding(id) {
            let title = self.title(id);
            self.add_notice(tr_format!(
                "「{title}」无法停止做种：{}",
                "「{title}」無法停止做種：{}",
                "Could not stop seeding “{title}”. {}",
                crate::i18n::error(&error)
            ));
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
                    Ok(Err(error)) => Some(tr_format!(
                        "移除「{title}」失败：{}",
                        "移除「{title}」失敗：{}",
                        "Could not remove “{title}”. {}",
                        crate::i18n::error(&error)
                    )),
                    Err(join) => Some(tr_format!(
                        "移除「{title}」时出错：{join}",
                        "移除「{title}」時出錯：{join}",
                        "Error removing “{title}”. {join}"
                    )),
                };
                if let Some(row) = this.row_mut(id) {
                    row.forgetting = false;
                }
                if let Some(text) = problem {
                    if this.quitting() {
                        this.cancel_quit(
                            tr!(
                                "移除失败，已取消退出",
                                "移除失敗，已取消結束",
                                "Quit canceled. Removal failed."
                            )
                            .to_owned(),
                        );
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

    /// 连同本地受管成品文件（主输出、关联外挂字幕等）一起删除已完成任务记录。
    pub fn delete_files(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let title = self.title(id);
        let Some(row) = self.row_mut(id) else {
            return;
        };
        if !row.idle() {
            return;
        }
        row.forgetting = true;
        let handle = self.service.delete_with_files(id);
        cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _gone = this.update(cx, |this, cx| {
                let problem = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(tr_format!(
                        "删除「{title}」及文件失败：{}",
                        "刪除「{title}」及檔案失敗：{}",
                        "Could not delete “{title}” and its files. {}",
                        crate::i18n::error(&error)
                    )),
                    Err(join) => Some(tr_format!(
                        "删除「{title}」及文件时出错：{join}",
                        "刪除「{title}」及檔案時出錯：{join}",
                        "Error deleting “{title}” and its files. {join}"
                    )),
                };
                if let Some(row) = this.row_mut(id) {
                    row.forgetting = false;
                }
                if let Some(text) = problem {
                    if this.quitting() {
                        this.cancel_quit(
                            tr!(
                                "删除失败，已取消退出",
                                "刪除失敗，已取消結束",
                                "Quit canceled. Deletion failed."
                            )
                            .to_owned(),
                        );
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
                self.add_notice(tr_format!(
                    "修改「{title}」的请求头失败：{}",
                    "修改「{title}」的請求標頭失敗：{}",
                    "Could not change headers for “{title}”. {}",
                    crate::i18n::error(&error)
                ));
                false
            }
        };
        cx.notify();
        saved
    }

    /// 为过期或停着的任务核对并替换下载来源（[`solen_app::Handle::replace_source_with_options`]）。
    pub fn replace_source(
        &mut self,
        id: TaskId,
        input: solen_app::ReplaceInput,
        strict_full: bool,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<solen_app::ReplaceOutcome, String>>, String> {
        if self.quitting() {
            return Err(tr!(
                "正在退出，无法换源",
                "正在結束，無法換源",
                "Cannot replace source while quitting"
            )
            .to_owned());
        }
        let Some(row) = self.row_mut(id) else {
            return Err(tr!("找不到该任务", "找不到該任務", "Task not found").to_owned());
        };
        if !row.idle() {
            return Err(tr!(
                "任务正在处理中，请稍候",
                "任務正在處理中，請稍候",
                "Task is busy"
            )
            .to_owned());
        }
        row.replacing_source = true;
        let handle = self
            .service
            .replace_source_with_options(id, input, strict_full);
        let (reply, rx) = oneshot::channel();
        cx.spawn(async move |this, cx| {
            let outcome = match handle.await {
                Ok(Ok(outcome)) => Ok(outcome),
                Ok(Err(error)) => Err(refusal(error)),
                Err(join) => Err(tr_format!(
                    "核对新地址时出错：{join}",
                    "核對新位址時出錯：{join}",
                    "Could not verify the new link. {join}"
                )),
            };
            let _gone = this.update(cx, |this, cx| {
                if let Some(row) = this.row_mut(id) {
                    row.replacing_source = false;
                }
                cx.notify();
            });
            let _unread = reply.send(outcome);
        })
        .detach();
        cx.notify();
        Ok(rx)
    }

    /// 换源核对未通过时选择「重新下载 · 另存」：保留原任务全部已下载数据，自动编号另存为新任务。
    pub fn download_copy(
        &mut self,
        id: TaskId,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<TaskId, String>>, String> {
        if self.quitting() {
            return Err(tr!(
                "正在退出，无法新建任务",
                "正在結束，無法新建任務",
                "Cannot add tasks while quitting"
            )
            .to_owned());
        }
        let at = now_seconds()?;
        let Some(row) = self.row_mut(id) else {
            return Err(tr!("找不到该任务", "找不到該任務", "Task not found").to_owned());
        };
        if !row.idle() {
            return Err(tr!(
                "任务正在处理中，请稍候",
                "任務正在處理中，請稍候",
                "Task is busy"
            )
            .to_owned());
        }
        row.replacing_source = true;
        let title = self.title(id);
        let handle = self.service.redownload_unconfirmed(id, at);
        let (reply, rx) = oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(created)) => Ok(created.id),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "新建另存任务时出错：{join}",
                    "新建另存任務時出錯：{join}",
                    "Could not start redownload. {join}"
                )),
            };
            let _gone = this.update(cx, |this, cx| {
                if let Some(row) = this.row_mut(id) {
                    row.replacing_source = false;
                }
                if let Err(ref reason) = result {
                    this.add_notice(tr_format!(
                        "「{title}」另存重新下载失败：{reason}",
                        "「{title}」另存重新下載失敗：{reason}",
                        "Could not redownload “{title}”. {reason}"
                    ));
                }
                cx.notify();
            });
            let _unread = reply.send(result);
        })
        .detach();
        cx.notify();
        Ok(rx)
    }

    /// 重新下载已定稿的已完成、失败或已暂停任务，返回新建任务的编号。
    pub fn redownload(
        &mut self,
        id: TaskId,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<TaskId, String>>, String> {
        self.redownload_inner(id, false, false, cx)
    }

    /// 重新配置并重新下载（强制停在选轨舞台供用户调整裁切或轨道），返回新建任务的编号。
    pub fn reconfigure_redownload(
        &mut self,
        id: TaskId,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<TaskId, String>>, String> {
        self.redownload_inner(id, false, true, cx)
    }

    /// 批量重下前预先锁定全部合格目标，防止处理前项期间重复点击或其他批量操作介入。
    pub fn reserve_redownload(&mut self, ids: &[TaskId], cx: &mut Context<Self>) -> Vec<TaskId> {
        if self.quitting() {
            return Vec::new();
        }
        let mut reserved = Vec::new();
        for &id in ids {
            if let Some(row) = self.row_mut(id)
                && row.idle()
                && !row.logging_in()
                && row.task.can_redownload()
            {
                row.redownloading = true;
                reserved.push(id);
            }
        }
        if !reserved.is_empty() {
            cx.notify();
        }
        reserved
    }

    /// 释放尚未消费的批量重下预占标记（如退出或提前中止时）。
    pub fn release_redownload(&mut self, ids: &[TaskId], cx: &mut Context<Self>) {
        let mut changed = false;
        for &id in ids {
            if let Some(row) = self.row_mut(id)
                && row.redownloading
            {
                row.redownloading = false;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// 消费已由 [`Tasks::reserve_redownload`] 锁定的单个任务并执行重新下载。
    pub fn redownload_reserved(
        &mut self,
        id: TaskId,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<TaskId, String>>, String> {
        self.redownload_inner(id, true, false, cx)
    }

    fn redownload_inner(
        &mut self,
        id: TaskId,
        already_reserved: bool,
        force_confirm: bool,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<TaskId, String>>, String> {
        if self.quitting() {
            if already_reserved && let Some(row) = self.row_mut(id) {
                row.redownloading = false;
            }
            return Err(tr!(
                "正在退出应用，无法重新下载",
                "正在退出應用程式，無法重新下載",
                "Cannot redownload while quitting"
            )
            .to_owned());
        }
        let at = match now_seconds() {
            Ok(at) => at,
            Err(err) => {
                if already_reserved && let Some(row) = self.row_mut(id) {
                    row.redownloading = false;
                }
                return Err(err);
            }
        };
        let Some(row) = self.row_mut(id) else {
            return Err(tr!("找不到该任务", "找不到該任務", "Task not found").to_owned());
        };
        let busy = if already_reserved {
            row.resuming
                || row.replacing_source
                || row.discarding
                || row.forgetting
                || row.logging_in()
        } else {
            !row.idle() || row.logging_in()
        };
        if busy {
            if already_reserved {
                row.redownloading = false;
            }
            return Err(tr!(
                "任务正在处理中，请稍候",
                "任務正在處理中，請稍候",
                "Task is busy"
            )
            .to_owned());
        }
        if !row.task.can_redownload() {
            if already_reserved {
                row.redownloading = false;
            }
            return Err(tr!(
                "当前状态不支持重新下载",
                "目前狀態不支援重新下載",
                "This task cannot be redownloaded right now"
            )
            .to_owned());
        }
        row.redownloading = true;
        let title = self.title(id);
        let handle = if force_confirm {
            self.service.reconfigure_redownload(id, at)
        } else {
            self.service.redownload(id, at)
        };
        let (reply, rx) = oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(created)) => Ok(created.id),
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "重新下载任务时出错：{join}",
                    "重新下載任務時出錯：{join}",
                    "Could not start redownload. {join}"
                )),
            };
            let _gone = this.update(cx, |this, cx| {
                if let Some(row) = this.row_mut(id) {
                    row.redownloading = false;
                }
                if let Err(ref reason) = result {
                    this.add_notice(tr_format!(
                        "「{title}」重新下载失败：{reason}",
                        "「{title}」重新下載失敗：{reason}",
                        "Could not redownload “{title}”. {reason}"
                    ));
                }
                cx.notify();
            });
            let _unread = reply.send(result);
        })
        .detach();
        cx.notify();
        Ok(rx)
    }

    /// 清除未确认换源状态（对应「换一个地址」），原任务与已下数据不变。
    pub fn dismiss_unconfirmed(&mut self, id: TaskId, cx: &mut Context<Self>) {
        match self.service.dismiss_unconfirmed(id) {
            Ok(()) => {
                if let Some(row) = self.row_mut(id) {
                    row.unconfirmed_source = None;
                }
            }
            Err(error) => {
                let title = self.title(id);
                self.add_notice(tr_format!(
                    "重置「{title}」的换源状态失败：{}",
                    "重設「{title}」的換源狀態失敗：{}",
                    "Could not clear source state for “{title}”. {}",
                    crate::i18n::error(&error)
                ));
            }
        }
        cx.notify();
    }
}

/// 已完成任务的输出在播放时的预期磁盘形态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlayableOutput {
    /// 非可直接播放的音视频成品（单文件时可系统默认打开，目录时仅在文件管理器中显示）
    None,
    /// 单文件音视频成品（MP4 / MKV / 网页音视频 / 直链音视频）
    File,
    /// 容器输出（BT / 云离线）中解析出的唯一音视频成品文件路径
    ResolvedFile(PathBuf),
    /// 本地 HLS 成品目录（存在非空 `index.m3u8` 即可直接播放）
    HlsDir,
    /// 主输出为单文件，备选输出为本地 HLS 目录（`OutputSpec::Both`）
    FileOrHlsDir,
}

impl PlayableOutput {
    fn expects_primary_file(&self) -> bool {
        matches!(self, Self::File | Self::FileOrHlsDir)
    }

    fn allows_hls_dir(&self) -> bool {
        matches!(self, Self::HlsDir | Self::FileOrHlsDir)
    }
}

/// 若本地 HLS 目录 `dir` 下存在非符号链接且非空的主播放列表 `index.m3u8`，返回该文件路径。
/// 与 `solen_app::stream_hls` 保持一致，不跟随符号链接。
fn local_hls_playlist(dir: &std::path::Path) -> Option<PathBuf> {
    let playlist = dir.join("index.m3u8");
    let meta = std::fs::symlink_metadata(&playlist).ok()?;
    (meta.file_type().is_file() && meta.len() > 0).then_some(playlist)
}

fn check_paths(
    outputs: &[PathBuf],
    expected_playable: PlayableOutput,
    located: Option<PathBuf>,
    digest: Option<&str>,
    size: Option<u64>,
) -> Result<Present, String> {
    let unavailable = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => tr_format!(
            "没有访问权限 · {error}",
            "沒有存取權限 · {error}",
            "Permission denied · {error}"
        ),
        _ => tr_format!(
            "无法读取文件 · {error}",
            "無法讀取檔案 · {error}",
            "Cannot read file · {error}"
        ),
    };
    let main = outputs
        .first()
        .ok_or_else(|| tr!("找不到输出位置", "找不到輸出位置", "No output location").to_owned())?;
    if let Some(path) = located {
        let meta = path.metadata().map_err(unavailable)?;
        if !meta.is_file() || path.extension() != main.extension() {
            return Err(tr!(
                "请选择与原文件类型相同的文件",
                "請選擇與原檔案類型相同的檔案",
                "Choose a file with the original extension"
            )
            .to_owned());
        }
        let matches = if let Some(expected) = digest {
            let sum = solen_app::compute_checksum(
                &path,
                solen_app::ChecksumMode::Sha256,
                &hs_m3u8_core::CancellationToken::new(),
                |_, _| {},
            )
            .map_err(unavailable)?;
            sum.sha256.as_deref() == Some(expected)
        } else if let Some(size) = size {
            path.file_name() == main.file_name() && size == meta.len()
        } else {
            return Err(tr!(
                "记录中没有成片大小或 SHA-256，无法核对新位置。请把文件放回原目录。",
                "紀錄中沒有成片大小或 SHA-256，無法核對新位置。請把檔案放回原目錄。",
                "No saved file size or SHA-256 to verify this file. Return it to its original folder."
            ).to_owned());
        };
        if !matches {
            return Err(tr!(
                "文件与下载记录不符，请重新选择",
                "檔案與下載紀錄不符，請重新選擇",
                "The file does not match this download. Choose another file."
            )
            .to_owned());
        }
        let issue = if digest.is_some() {
            tr!(
                "SHA-256 一致 · 本次打开期间使用新位置",
                "SHA-256 一致 · 本次開啟期間使用新位置",
                "SHA-256 matched · Using this location for this session"
            )
        } else {
            tr!(
                "仅核对了名称和大小 · 本次打开期间使用新位置",
                "僅核對名稱和大小 · 本次開啟期間使用新位置",
                "Only the name and size match · Using this location for this session"
            )
        };
        let can_play = expected_playable.expects_primary_file();
        let openable = !can_play;
        let open_risky = openable && solen_app::is_executable_file(&path);
        return Ok(Present {
            playable: can_play,
            playable_path: can_play.then(|| path.clone()),
            openable,
            open_risky,
            shown: Some(path),
            has_sidecars: false,
            issue: Some(issue.to_owned()),
        });
    }
    let mut mismatch = false;
    for (index, path) in outputs.iter().enumerate() {
        match path.metadata() {
            Ok(meta)
                if index == 0
                    && ((expected_playable == PlayableOutput::HlsDir && !meta.is_dir())
                        || ((expected_playable.expects_primary_file() || size.is_some())
                            && !meta.is_file())
                        || size.is_some_and(|n| n != meta.len())) =>
            {
                mismatch = true;
            }
            Ok(meta) if index > 0 && !meta.is_dir() => continue,
            Ok(meta) => {
                let playable_path = match &expected_playable {
                    PlayableOutput::ResolvedFile(media_path) if index == 0 => media_path
                        .metadata()
                        .ok()
                        .is_some_and(|m| m.is_file())
                        .then(|| media_path.clone()),
                    _ if meta.is_file() => (expected_playable.expects_primary_file() && index == 0)
                        .then(|| path.clone()),
                    _ if meta.is_dir() => expected_playable
                        .allows_hls_dir()
                        .then(|| local_hls_playlist(path))
                        .flatten(),
                    _ => None,
                };
                let playable = playable_path.is_some();
                let openable = !playable && index == 0 && meta.is_file();
                let open_risky = openable && solen_app::is_executable_file(path);
                return Ok(Present {
                    playable,
                    playable_path,
                    openable,
                    open_risky,
                    shown: Some(path.clone()),
                    has_sidecars: false,
                    issue: (index > 0).then(|| {
                        tr!(
                            "找不到主文件，已定位到本地 HLS",
                            "找不到主檔案，已定位到本地 HLS",
                            "Main file unavailable. Showing local HLS."
                        )
                        .to_owned()
                    }),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unavailable(e)),
        }
    }
    if mismatch {
        return Err(tr!(
            "原位置的文件类型或大小与下载记录不符",
            "原位置的檔案類型或大小與下載紀錄不符",
            "File type or size at the original location does not match this download."
        )
        .to_owned());
    }
    if let Some(parent) = main.parent()
        && !parent.try_exists().map_err(unavailable)?
    {
        return Err(tr!(
            "原目录不可用，请检查磁盘连接或目录位置",
            "原目錄無法使用，請檢查磁碟連線或目錄位置",
            "Folder unavailable. Check the drive or folder location."
        )
        .to_owned());
    }
    Err(tr!(
        "原目录中没有此文件，可能已移动或删除",
        "原目錄中沒有此檔案，可能已移動或刪除",
        "File missing from its original folder. It may have been moved or deleted."
    )
    .to_owned())
}

#[cfg(test)]
mod output_tests {
    use super::{PlayableOutput, check_paths, local_hls_playlist};
    #[test]
    fn a_relocated_file_must_match_the_saved_checksum() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source.mp4");
        let dst = root.path().join("moved.mp4");
        std::fs::write(&src, b"original").unwrap();
        let expected = solen_app::sha256_hex(b"original");
        let paths = std::slice::from_ref(&src);
        let check = |path| check_paths(paths, PlayableOutput::File, path, Some(&expected), Some(8));
        assert!(check(None).unwrap().playable);
        std::fs::rename(&src, &dst).unwrap();
        assert!(check(None).is_err());
        assert_eq!(check(Some(dst.clone())).unwrap().shown.as_ref(), Some(&dst));
        assert!(
            check_paths(
                paths,
                PlayableOutput::File,
                Some(dst.clone()),
                Some(&expected),
                None
            )
            .unwrap()
            .playable
        );
        assert!(check_paths(paths, PlayableOutput::File, Some(dst.clone()), None, None).is_err());
        std::fs::write(&dst, b"mismatch").unwrap();
        assert!(check(Some(dst)).is_err());
        std::fs::write(&src, b"short").unwrap();
        assert!(check(None).is_err());
        std::fs::remove_file(&src).unwrap();
        std::fs::create_dir(&src).unwrap();
        assert!(check(None).is_err());
        assert!(check_paths(paths, PlayableOutput::File, None, None, None).is_err());
        let secondary = root.path().join("hls");
        std::fs::create_dir(&secondary).unwrap();
        let fallback = check_paths(
            &[src.clone(), secondary.clone()],
            PlayableOutput::FileOrHlsDir,
            None,
            None,
            Some(8),
        )
        .unwrap();
        assert_eq!(fallback.shown, Some(secondary.clone()));
        // 空 HLS 目录缺少 index.m3u8 时不可直接播放
        assert!(!fallback.playable);
        // 写入有效主播放列表后，本地 HLS 目录与 Both 回退目录均可直接播放
        std::fs::write(secondary.join("index.m3u8"), b"#EXTM3U\n#EXT-X-ENDLIST\n").unwrap();
        assert_eq!(
            local_hls_playlist(&secondary),
            Some(secondary.join("index.m3u8"))
        );
        let hls_only = check_paths(
            std::slice::from_ref(&secondary),
            PlayableOutput::HlsDir,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(hls_only.playable);
        assert_eq!(hls_only.playable_path, Some(secondary.join("index.m3u8")));
        assert_eq!(hls_only.shown, Some(secondary.clone()));
        let fallback_ready = check_paths(
            &[src, secondary.clone()],
            PlayableOutput::FileOrHlsDir,
            None,
            None,
            Some(8),
        )
        .unwrap();
        assert!(fallback_ready.playable);
        assert_eq!(
            fallback_ready.playable_path,
            Some(secondary.join("index.m3u8"))
        );

        #[cfg(unix)]
        {
            let link_dir = root.path().join("hls-symlink");
            std::fs::create_dir(&link_dir).unwrap();
            std::os::unix::fs::symlink(secondary.join("index.m3u8"), link_dir.join("index.m3u8"))
                .unwrap();
            assert_eq!(local_hls_playlist(&link_dir), None);
        }
    }

    #[test]
    fn check_paths_classifies_resolved_media_safe_single_file_executable_and_directory() {
        let root = tempfile::tempdir().unwrap();

        // 1. 普通非可执行单文件（.pdf / .zip）
        let pdf = root.path().join("guide.pdf");
        std::fs::write(&pdf, b"pdf-bytes").unwrap();
        let present_pdf = check_paths(
            std::slice::from_ref(&pdf),
            PlayableOutput::None,
            None,
            None,
            Some(9),
        )
        .unwrap();
        assert!(!present_pdf.playable);
        assert!(present_pdf.openable);
        assert!(!present_pdf.open_risky);
        assert_eq!(present_pdf.shown, Some(pdf));

        // 2. 可执行单文件（.exe）：openable=true 且 open_risky=true
        let exe = root.path().join("setup.EXE");
        std::fs::write(&exe, b"mz").unwrap();
        let present_exe = check_paths(
            std::slice::from_ref(&exe),
            PlayableOutput::None,
            None,
            None,
            Some(2),
        )
        .unwrap();
        assert!(!present_exe.playable);
        assert!(present_exe.openable);
        assert!(present_exe.open_risky);

        // 3. 多文件种子目录包含唯一音视频文件（1 个 .mkv + .nfo）：playable=true 且 playable_path 指向 .mkv
        let movie_dir = root.path().join("MovieDir");
        std::fs::create_dir(&movie_dir).unwrap();
        let mkv = movie_dir.join("movie.mkv");
        std::fs::write(&mkv, b"mkv").unwrap();
        std::fs::write(movie_dir.join("info.nfo"), b"nfo").unwrap();
        let present_movie = check_paths(
            std::slice::from_ref(&movie_dir),
            PlayableOutput::ResolvedFile(mkv.clone()),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(present_movie.playable);
        assert_eq!(present_movie.playable_path, Some(mkv.clone()));
        assert!(!present_movie.openable);
        assert_eq!(present_movie.shown, Some(movie_dir.clone()));

        // 若该唯一媒体文件被移走但目录仍在：playable 回退为 false，不提供无效播放按钮
        std::fs::remove_file(&mkv).unwrap();
        let present_missing_media = check_paths(
            std::slice::from_ref(&movie_dir),
            PlayableOutput::ResolvedFile(mkv),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(!present_missing_media.playable);
        assert_eq!(present_missing_media.playable_path, None);
        assert!(!present_missing_media.openable);
        assert_eq!(present_missing_media.shown, Some(movie_dir.clone()));

        // 4. 多文件目录（无唯一媒体）：既不可播放也不直接打开，仅 Reveal
        let present_dir = check_paths(
            std::slice::from_ref(&movie_dir),
            PlayableOutput::None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(!present_dir.playable);
        assert!(!present_dir.openable);
        assert_eq!(present_dir.shown, Some(movie_dir));
    }
}
