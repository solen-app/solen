//! 批量预览、后台限并发探测、去重重算与整批操作。

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hs_m3u8_core::{CancellationToken, Leftover, Resource, Source, Url};
use solen_plugin::Live;
use tokio::task::JoinHandle;

use super::plugins::Claim;
use super::prepare::{Entry, Flow};
use super::resolve::PluginResolved;
use super::{Control, Ending, Event, Events, Handle, Run, Shared, lock};
use crate::batch::{
    Batch, BatchAttention, BatchDraft, BatchDuplicate, BatchEntryInput, BatchId, BatchItem,
    BatchItemId, BatchItemOverride, BatchMediaKind, BatchParsedInput, BatchPhase, BatchPreferences,
    BatchProbeMeta, BatchProbeState, BatchSource, BatchTaskRule, BatchUnusable, RawContentId,
    fallback_url_title, magnet_info_hash, reconcile_preview_batch_with_ephemeral,
};
use crate::intake::CountBy;
use crate::store::{self, NewPending};
use crate::web::pick_preferred;
use crate::{
    Action, Error, Failure, FailureKind, Rejected, Status, Task, TaskId, TorrentInfo, batch_store,
    curl, intake, maybe_a_page, naming, torrent,
};

/// 预览阶段后台探测的并发上限。
pub(super) const BATCH_PROBE_CONCURRENCY: usize = 6;

/// 预览批次后台探测的运行句柄（取消令牌与退出完成通知）。
pub(super) struct BatchProberHandle {
    pub(super) cancel: CancellationToken,
    pub(super) done: tokio::sync::watch::Receiver<bool>,
    /// 存储写入失败不能持久化。仅在该轮探测的预览快照中标明错误，重启后按库中尚未完成的条目重新探测。
    failures: HashMap<Option<BatchItemId>, String>,
}

pub(super) struct PluginBatchOrigin<'a> {
    pub(super) source_browser: Option<crate::BrowserKind>,
    pub(super) source_page: Option<String>,
    pub(super) folder: &'a Path,
    pub(super) auto_categorize: bool,
    pub(super) incognito: bool,
    pub(super) proxy: crate::TaskProxy,
    pub(super) created_at: i64,
}

pub(super) struct PreparedBatchDraft {
    title: String,
    source: BatchSource,
    folder: PathBuf,
    auto_categorize: bool,
    pub(super) incognito: bool,
    proxy: crate::TaskProxy,
    original_count: usize,
    created_at: i64,
    items: Vec<BatchItem>,
    sentinel_secrets: HashMap<BatchItemId, Vec<(String, String)>>,
}

pub(super) struct InsertedBatch {
    pub(super) batch: Batch,
    pub(super) kept_secrets: Vec<Option<Vec<(String, String)>>>,
}

struct ProbeItemContext<'a> {
    prefs: &'a BatchPreferences,
    overrides: &'a BatchItemOverride,
    proxy: &'a crate::TaskProxy,
    plugin_binding: Option<(&'a str, Option<&'a str>)>,
}

struct HttpProbeOptions<'a> {
    effective_cap: Option<NonZeroU32>,
    effective_audio: bool,
    web_preference: crate::web::Preference,
    proxy: &'a crate::TaskProxy,
}

/// 粘贴、导入文本或拖入文件的分流结果。
#[derive(Debug)]
pub enum SubmitOutcome {
    /// 按单任务流程逐行返回建出的任务或拒收原因
    Single(Vec<Result<Task, Rejected>>),
    /// 已创建预览批次并启动后台探测
    Batch(Box<Batch>),
}

enum BatchInput {
    Text(String, BatchSource),
    Paths(Vec<PathBuf>),
}

/// 内部提交输入参数包，避免跨层传递超过 7 个位置参数。
struct IntakeSubmit {
    input: BatchInput,
    title: Option<String>,
    folder: PathBuf,
    auto_categorize: bool,
    created_at: i64,
    count_by: CountBy,
    postprocess: Option<crate::TaskPostprocessBinding>,
}

impl Handle {
    /// 按新建先后列出全部批次（含预览中与已开始的）。
    pub fn batches(&self) -> Result<Vec<Batch>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        let mut batches = batch_store::list_batches(&tx)?;
        for batch in &mut batches {
            self.shared.show_probe_failures(batch);
        }
        Ok(batches)
    }

    /// 持锁读取全部批次快照及排在此刻之前的未读事件数，保证响应与事件流先后一致。
    pub fn batches_snapshot(&self, events: &Events) -> Result<(Vec<Batch>, usize), Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        let mut list = batch_store::list_batches(&tx)?;
        for batch in &mut list {
            self.shared.show_probe_failures(batch);
        }
        Ok((list, events.len()))
    }

    /// 读取指定批次快照；不存在时报 [`Error::BatchNotFound`]。
    pub fn batch(&self, id: BatchId) -> Result<Batch, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        let mut batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
        self.shared.show_probe_failures(&mut batch);
        Ok(batch)
    }

    /// 创建预览态批次并立即启动后台限并发探测（同时支持粘贴、导入文本/种子以及带预填元信息的通用构造）。
    pub fn create_batch(&self, draft: BatchDraft) -> Result<Batch, Error> {
        self.shared.create_batch(draft)
    }

    /// 智能提交粘贴文本：`text` 拆解出 2 条及以上有效链接时进入批量预览（夹杂的无效行作为「无法下载」保留在预览表中），
    /// 否则走单任务粘贴流程。`auto_categorize` 表示该目录是否为未显式覆盖的默认保存目录（开启全局按类型分目录时自动归入子目录）。
    pub fn submit_text(
        &self,
        text: &str,
        batch_title: Option<String>,
        source: BatchSource,
        folder: &Path,
        auto_categorize: bool,
        created_at: i64,
    ) -> JoinHandle<Result<SubmitOutcome, Error>> {
        self.submit_input(IntakeSubmit {
            input: BatchInput::Text(text.to_owned(), source),
            title: batch_title,
            folder: folder.to_owned(),
            auto_categorize,
            created_at,
            count_by: CountBy::ValidEntries,
            postprocess: None,
        })
    }

    /// 智能提交选定或拖入的文件路径（支持 `.torrent` 与 `.txt`）：合计 2 条及以上有效项时进入批量预览，否则走单任务流程。
    pub fn submit_paths(
        &self,
        paths: Vec<PathBuf>,
        batch_title: Option<String>,
        folder: PathBuf,
        auto_categorize: bool,
        created_at: i64,
    ) -> JoinHandle<Result<SubmitOutcome, Error>> {
        self.submit_input(IntakeSubmit {
            input: BatchInput::Paths(paths),
            title: batch_title,
            folder,
            auto_categorize,
            created_at,
            count_by: CountBy::ValidEntries,
            postprocess: None,
        })
    }

    /// 提交文本。有多项输入时先预览，即使只有一项可用也保留其余项的错误。
    pub fn preview_text(
        &self,
        text: &str,
        title: Option<String>,
        folder: &Path,
        auto_categorize: bool,
        created_at: i64,
    ) -> JoinHandle<Result<SubmitOutcome, Error>> {
        self.preview_text_with_postprocess(text, title, folder, auto_categorize, created_at, None)
    }

    /// 提交文本并附带单任务下载后处理绑定策略（多行拆分为预览批次时保留预览流）。
    pub fn preview_text_with_postprocess(
        &self,
        text: &str,
        title: Option<String>,
        folder: &Path,
        auto_categorize: bool,
        created_at: i64,
        postprocess: Option<crate::TaskPostprocessBinding>,
    ) -> JoinHandle<Result<SubmitOutcome, Error>> {
        self.submit_input(IntakeSubmit {
            input: BatchInput::Text(text.to_owned(), BatchSource::Paste),
            title,
            folder: folder.to_owned(),
            auto_categorize,
            created_at,
            count_by: CountBy::Entries,
            postprocess,
        })
    }

    /// 导入文件。文本文件的每个非空行、种子及不支持的文件各算一项。
    pub fn preview_paths(
        &self,
        paths: Vec<PathBuf>,
        title: Option<String>,
        folder: PathBuf,
        auto_categorize: bool,
        created_at: i64,
    ) -> JoinHandle<Result<SubmitOutcome, Error>> {
        self.submit_input(IntakeSubmit {
            input: BatchInput::Paths(paths),
            title,
            folder,
            auto_categorize,
            created_at,
            count_by: CountBy::Entries,
            postprocess: None,
        })
    }

    fn submit_input(&self, req: IntakeSubmit) -> JoinHandle<Result<SubmitOutcome, Error>> {
        let shared = self.shared.clone();
        self.shared
            .runtime
            .spawn(async move { shared.dispatch_intake(req).await })
    }

    /// 修改批次标题。
    pub fn rename_batch(&self, id: BatchId, title: &str) -> Result<Batch, Error> {
        self.shared.rename_batch(id, title)
    }

    /// 更新预览态批次的统一下载偏好，并重算依赖轨道的重复状态。
    pub fn set_batch_preferences(
        &self,
        id: BatchId,
        preferences: BatchPreferences,
    ) -> Result<Batch, Error> {
        self.shared
            .update_batch_preferences(id, move |dst| *dst = preferences)
    }

    /// 在单次存储锁内原子读取并增量修改预览态批次的统一下载偏好。
    pub fn update_batch_preferences(
        &self,
        id: BatchId,
        modify: impl FnOnce(&mut BatchPreferences),
    ) -> Result<Batch, Error> {
        self.shared.update_batch_preferences(id, modify)
    }

    /// 批量或单条修改预览条目的勾选状态（不可勾选的「无法下载」与底层锁定的 BT 种子自动跳过）。
    pub fn set_batch_checked(
        &self,
        id: BatchId,
        item_ids: &[BatchItemId],
        checked: bool,
    ) -> Result<Batch, Error> {
        self.shared.set_batch_checked(id, item_ids, checked)
    }

    /// 设置或清除单条预览项目的覆盖项（画质上限、只要音频、自定义文件名），不影响批次整体规则。
    pub fn set_batch_item_override(
        &self,
        id: BatchId,
        item_id: BatchItemId,
        overrides: BatchItemOverride,
    ) -> Result<Batch, Error> {
        self.shared
            .update_batch_item_override(id, item_id, move |dst| *dst = overrides)
    }

    /// 在单次存储锁内原子读取并增量修改单条预览项目的覆盖项。
    pub fn update_batch_item_override(
        &self,
        id: BatchId,
        item_id: BatchItemId,
        modify: impl FnOnce(&mut BatchItemOverride),
    ) -> Result<Batch, Error> {
        self.shared.update_batch_item_override(id, item_id, modify)
    }

    /// 为未解析的预览行补填一个链接，重新去重并探测。拒绝覆盖已解析的条目。
    pub fn correct_batch_link(
        &self,
        id: BatchId,
        item_id: BatchItemId,
        text: &str,
    ) -> Result<Batch, Error> {
        let text = text.trim();
        if text.contains(['\r', '\n']) {
            return Err(intake::InputError::Unsupported.into());
        }
        let url = intake::link(text).map_err(|_| intake::InputError::Unsupported)?;
        self.shared
            .update_preview_item(id, item_id, |source, item| {
                if !item.can_correct_link(source) {
                    return Err(Error::InvalidInput("仅可补填未解析的链接".to_owned()));
                }
                let mut corrected = parsed_preview_item(
                    item.id,
                    item.ordinal,
                    url.to_string(),
                    BatchParsedInput::plain(url, Vec::new()),
                );
                if !corrected.probe_state.checkable() {
                    return Err(intake::InputError::Unsupported.into());
                }
                corrected.batch_id = id;
                *item = corrected;
                Ok(matches!(item.probe_state, BatchProbeState::Probing))
            })
    }

    /// 开始下载批次中所有已勾选的可下载条目：不必等后台探测全部结束，按预览顺序连续排入队列并自动套用批次规则。
    pub fn start_batch(&self, id: BatchId, started_at: i64) -> JoinHandle<Result<Batch, Error>> {
        let shared = self.shared.clone();
        self.shared
            .runtime
            .spawn(async move { shared.start_batch(id, started_at).await })
    }

    /// 暂停批次中全部排队、准备或运行中的子任务（先停排队再停运行，避免释放槽位时拉起同批后续排队项）。
    pub fn pause_batch(&self, id: BatchId) -> Result<usize, Error> {
        self.shared.pause_batch(id)
    }

    /// 按批内排队顺序继续批次中所有已暂停的子任务。
    pub fn resume_batch(&self, id: BatchId) -> Result<usize, Error> {
        self.shared.resume_batch(id)
    }

    /// 将批次中所有排队中的子任务保持批内先后顺序整体移到全局下载队列最前。
    pub fn move_batch_to_front(&self, id: BatchId) -> Result<usize, Error> {
        self.shared.move_batch_to_front(id)
    }

    /// 只重试批次中的失败子任务：绝不重下已完成任务；`only_kind` 为 None 时自动跳过「再试也一样」的不可重试失败。
    pub fn retry_batch_failed(
        &self,
        id: BatchId,
        only_kind: Option<FailureKind>,
    ) -> Result<usize, Error> {
        self.shared.retry_batch_failed(id, only_kind, None)
    }

    /// 仅重试指定编号中仍符合批次与失败类型的任务。空集合不执行任何操作。
    pub fn retry_selected_failures(
        &self,
        id: BatchId,
        only_kind: Option<FailureKind>,
        ids: &[TaskId],
    ) -> Result<usize, Error> {
        self.shared.retry_batch_failed(id, only_kind, Some(ids))
    }

    /// 对批次中因插件未安装或已损坏（`FailureKind::Plugin`）而失败的网页视频子任务，安装/重装对应插件并自动继续重试。
    pub fn reinstall_batch_failed_plugins(&self, id: BatchId) -> Result<usize, Error> {
        self.shared.reinstall_batch_failed_plugins(id, None)
    }

    /// 仅为指定编号中仍因插件失败的任务重装插件。
    pub fn reinstall_selected_plugins(&self, id: BatchId, ids: &[TaskId]) -> Result<usize, Error> {
        self.shared.reinstall_batch_failed_plugins(id, Some(ids))
    }

    /// 用一条 cURL 命令中的同源请求头批量更新批次内缺请求头类失败项（如 401/403）并立即重试。
    pub fn apply_curl_to_batch_failed(&self, id: BatchId, curl_text: &str) -> Result<usize, Error> {
        self.shared
            .apply_curl_to_batch_failed(id, curl_text, None, None)
    }

    /// 只向指定失败组内已选中且同源的任务应用请求头。
    pub fn apply_curl_to_selected_failures(
        &self,
        id: BatchId,
        kind: FailureKind,
        ids: &[TaskId],
        curl_text: &str,
    ) -> Result<usize, Error> {
        self.shared
            .apply_curl_to_batch_failed(id, curl_text, Some(kind), Some(ids))
    }

    /// 批量放弃批次中某一失败种类（如「不支持 · 再试也一样」）的全部失败子任务。
    pub fn discard_batch_failed_group(
        &self,
        id: BatchId,
        kind: FailureKind,
    ) -> JoinHandle<Result<usize, Error>> {
        let shared = self.shared.clone();
        self.shared
            .runtime
            .spawn(async move { shared.discard_batch_failed_group(id, kind, None).await })
    }

    /// 只放弃指定编号中仍属于该失败组的任务。
    pub fn discard_selected_failures(
        &self,
        id: BatchId,
        kind: FailureKind,
        ids: Vec<TaskId>,
    ) -> JoinHandle<Result<usize, Error>> {
        let shared = self.shared.clone();
        self.shared
            .runtime
            .spawn(async move { shared.discard_batch_failed_group(id, kind, Some(ids)).await })
    }

    /// 移除预览。若任务已由其他入口启动，保留整个批次并返回错误。
    pub fn discard_preview(&self, id: BatchId) -> Result<(), Error> {
        if self.shared.delete_preview(id)? {
            Ok(())
        } else {
            Err(crate::BatchError::AlreadyStarted(id).into())
        }
    }

    /// 放弃整个批次：预览态直接取消探测并删除批次；已开始态停止并放弃未完成子任务、从列表移除已完成子任务（保留已完成文件）并删除批次。
    pub fn discard_batch(&self, id: BatchId) -> JoinHandle<Result<Vec<Leftover>, Error>> {
        let shared = self.shared.clone();
        self.shared
            .runtime
            .spawn(async move { shared.discard_batch(id).await })
    }

    /// 列出全部已保存的批量规则（按规则编号升序）。
    pub fn batch_rules(&self) -> Result<Vec<crate::BatchRule>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        batch_store::list_batch_rules(&tx)
    }

    /// 新建或更新一条按站点/文件类型/扩展名保存的批量规则。
    pub fn save_batch_rule(&self, rule: crate::BatchRule) -> Result<crate::BatchRule, Error> {
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.shared.apply_unsaved(&tx)?;
        let saved = batch_store::save_batch_rule(&tx, rule)?;
        self.shared.commit(tx, applied)?;
        Ok(saved)
    }

    /// 删除指定的批量规则。
    pub fn delete_batch_rule(&self, id: crate::BatchRuleId) -> Result<(), Error> {
        let mut store = lock(&self.shared.store);
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.shared.apply_unsaved(&tx)?;
        batch_store::delete_batch_rule(&tx, id)?;
        self.shared.commit(tx, applied)?;
        Ok(())
    }

    /// 计算预览批次提交前的命中条目、排除原因、最终落盘路径与同名冲突预览。
    pub fn preview_batch_submission(
        &self,
        id: BatchId,
    ) -> Result<crate::BatchSubmissionPreview, Error> {
        let (batch, rules, settings) = {
            let mut store = lock(&self.shared.store);
            let tx = store.transaction()?;
            let batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
            let rules = batch_store::list_batch_rules(&tx)?;
            let settings = store::settings(&tx)?;
            (batch, rules, settings)
        };
        let initial = crate::preview_batch_submission(&batch, &rules, &settings, &HashSet::new());
        let dirs: Vec<PathBuf> = initial
            .items
            .iter()
            .filter_map(|entry| entry.final_path.as_ref()?.parent().map(Path::to_path_buf))
            .collect();
        let disk_keys = crate::scan_existing_disk_keys(dirs);
        Ok(crate::preview_batch_submission(
            &batch, &rules, &settings, &disk_keys,
        ))
    }
}

fn parsed_preview_item(
    id: BatchItemId,
    ordinal: usize,
    raw_text: String,
    parsed: BatchParsedInput,
) -> BatchItem {
    let magnet_hash = magnet_info_hash(&parsed.url);
    let content_id = if let Some(hash) = magnet_hash {
        Some(RawContentId::Torrent { info_hash: hash })
    } else {
        parsed
            .prefilled_media
            .map(|(extractor, video_id)| RawContentId::Media {
                extractor,
                video_id,
            })
    };
    let media_kind = parsed.prefilled_kind.unwrap_or_else(|| {
        if parsed.url.scheme() == "magnet" || parsed.url.scheme() == "file" {
            BatchMediaKind::Torrent
        } else {
            BatchMediaKind::Unknown
        }
    });
    // 磁力链接无需联网探测即可在预览中就绪；其余进入后台限并发探测
    let probe_state = if parsed.url.scheme() == "magnet" {
        if content_id.is_some() {
            BatchProbeState::Ready
        } else {
            BatchProbeState::Unusable {
                reason: BatchUnusable::InvalidLink {
                    detail: "磁力链接缺少有效的信息哈希".to_owned(),
                },
            }
        }
    } else {
        BatchProbeState::Probing
    };
    let checked = probe_state.checkable();
    let title = parsed
        .prefilled_title
        .map(|t| naming::clean_file_name(&t))
        .filter(|t| !t.trim().is_empty())
        .or_else(|| crate::batch::magnet_explicit_dn(&parsed.url));
    BatchItem {
        id,
        batch_id: BatchId(0),
        ordinal,
        raw_text: raw_text.clone(),
        merged_lines: vec![raw_text],
        merged_basis: None,
        url: Some(parsed.url),
        headers: parsed.headers,
        checked,
        user_toggled: false,
        media_kind,
        probe_state,
        meta: BatchProbeMeta {
            title,
            extension: None,
            size: parsed.prefilled_size,
            exact_size: parsed.prefilled_exact_size,
            duration_secs: parsed.prefilled_duration.map(|d| d.as_secs()),
            resolution: parsed.prefilled_resolution,
            live: false,
            content_id,
            selected_video_key: None,
            has_video: media_kind.uses_video_preferences(),
            expected_checksum: parsed.prefilled_expected_checksum,
        },
        duplicate: BatchDuplicate::None,
        overrides: BatchItemOverride::default(),
        task_id: None,
    }
}

fn infer_paths_source(paths: &[PathBuf]) -> BatchSource {
    if paths.len() == 1
        && paths[0]
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("txt"))
    {
        let name = paths[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "links.txt".to_owned());
        BatchSource::TextFile { name }
    } else {
        BatchSource::Torrents
    }
}

fn infer_paths_title(paths: &[PathBuf]) -> Option<String> {
    if paths.len() == 1 {
        paths[0]
            .file_stem()
            .map(|s| naming::clean_title(&s.to_string_lossy()))
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

fn default_batch_title(source: &BatchSource, lang: crate::Language) -> String {
    use crate::Language as L;
    let pick = |hans: &str, hant: &str, en: &str| match lang {
        L::Hans => hans.to_owned(),
        L::Hant => hant.to_owned(),
        L::English => en.to_owned(),
    };
    match source {
        BatchSource::Paste => pick("批量粘贴", "批次貼上", "Pasted batch"),
        BatchSource::TextFile { name } => Path::new(name)
            .file_stem()
            .map(|s| naming::clean_title(&s.to_string_lossy()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name.clone()),
        BatchSource::Torrents => pick("种子批次", "種子批次", "Torrent batch"),
        BatchSource::Plugin { source_name, .. } => {
            let cleaned = naming::clean_title(source_name);
            if cleaned.is_empty() {
                pick("插件浏览", "外掛瀏覽", "Plugin items")
            } else {
                cleaned
            }
        }
        BatchSource::Extension {
            page_title,
            page_url,
            ..
        } => page_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                page_url
                    .as_deref()
                    .and_then(|s| Url::parse(s).ok())
                    .and_then(|u| u.host_str().map(str::to_owned))
            })
            .unwrap_or_else(|| pick("网页媒体", "網頁媒體", "Page media")),
    }
}

impl Shared {
    /// 启动时恢复所有仍处于预览态且有未完成探测条目的批次后台探测。
    pub(super) fn restore_batch_probers(self: &Arc<Self>) {
        let preview_ids: Vec<BatchId> = {
            let mut store = lock(&self.store);
            let Ok(tx) = store.transaction() else {
                return;
            };
            let Ok(batches) = batch_store::list_batches(&tx) else {
                return;
            };
            batches
                .into_iter()
                .filter(|b| {
                    b.phase == BatchPhase::Previewing
                        && b.items
                            .iter()
                            .any(|i| matches!(i.probe_state, BatchProbeState::Probing))
                })
                .map(|b| b.id)
                .collect()
        };
        for id in preview_ids {
            self.spawn_batch_prober(id);
        }
    }

    pub(super) fn cancel_all_batch_probers(&self) {
        for (_, handle) in lock(&self.batch_probers).drain() {
            handle.cancel.cancel();
        }
    }

    /// 取消所有在途的预览批次后台探测并异步等待它们全部退出（在账号退登删目录或插件停用/卸载前调用，杜绝竞态复活孤儿目录）。
    pub(super) async fn cancel_and_wait_all_preview_probers(&self) {
        let receivers: Vec<tokio::sync::watch::Receiver<bool>> = {
            let mut map = lock(&self.batch_probers);
            map.drain()
                .map(|(_, handle)| {
                    handle.cancel.cancel();
                    handle.done
                })
                .collect()
        };
        for mut rx in receivers {
            let _ = rx.wait_for(|done| *done).await;
        }
    }

    fn cancel_batch_prober(&self, id: BatchId) {
        if let Some(handle) = lock(&self.batch_probers).remove(&id) {
            handle.cancel.cancel();
        }
    }

    /// 计算预览批次中归属来源插件认领条目的条目级认证作用域表（外链与非插件批次不入表，防止误跳过其他插件已有任务）。
    pub(super) fn batch_item_account_scopes(
        &self,
        batch: &Batch,
    ) -> HashMap<BatchItemId, Option<String>> {
        let BatchSource::Plugin {
            plugin_id,
            account_id,
            ..
        } = &batch.source
        else {
            return HashMap::new();
        };
        let mut scopes = HashMap::new();
        for item in &batch.items {
            if let Some(url) = &item.url
                && self.plugins.static_plugin_claims_url(plugin_id, url)
            {
                scopes.insert(item.id, account_id.clone());
            }
        }
        scopes
    }

    async fn dispatch_intake(self: &Arc<Self>, req: IntakeSubmit) -> Result<SubmitOutcome, Error> {
        let IntakeSubmit {
            input,
            title: batch_title,
            folder,
            auto_categorize,
            created_at,
            count_by,
            postprocess,
        } = req;
        if !folder.is_absolute() {
            return Err(Error::RelativeFolder(folder));
        }
        let (parsed, source, batch_title) = match input {
            BatchInput::Text(text, source) => (
                intake::split_text(&text, &folder, Some(count_by))?,
                source,
                batch_title,
            ),
            BatchInput::Paths(paths) => {
                let source = infer_paths_source(&paths);
                let title = batch_title.or_else(|| infer_paths_title(&paths));
                let parsed = tokio::task::spawn_blocking({
                    let folder = folder.clone();
                    move || intake::split_paths(&paths, &folder)
                })
                .await
                .expect("拆分导入文件路径不会 panic")?;
                (parsed, source, title)
            }
        };
        let count = match count_by {
            CountBy::Entries => parsed.len(),
            CountBy::ValidEntries => parsed.iter().filter(|entry| entry.is_ok()).count(),
        };
        if count <= 1 {
            let mut out = Vec::with_capacity(parsed.len());
            for item in parsed {
                match item {
                    Ok(one) => {
                        let raw = one.url.to_string();
                        out.push(
                            self.add_with_categorize_and_postprocess(
                                one,
                                created_at,
                                auto_categorize,
                                Default::default(),
                                postprocess.clone(),
                            )
                            .await
                            .map_err(|reason| Rejected {
                                text: raw,
                                reason: Box::new(reason),
                            }),
                        );
                    }
                    Err(rejected) => out.push(Err(rejected)),
                }
            }
            return Ok(SubmitOutcome::Single(out));
        }

        let entries: Vec<BatchEntryInput> = parsed
            .into_iter()
            .map(|res| match res {
                Ok(one) => BatchEntryInput {
                    raw_text: one.url.to_string(),
                    parsed: Ok(BatchParsedInput::plain(one.url, one.headers)),
                },
                Err(rejected) => BatchEntryInput {
                    raw_text: rejected.text,
                    parsed: Err(BatchUnusable::InvalidLink {
                        detail: rejected.reason.to_string(),
                    }),
                },
            })
            .collect();
        let batch = self.create_batch(BatchDraft {
            title: batch_title,
            source,
            entries,
            folder,
            auto_categorize,
            incognito: false,
            proxy: Default::default(),
            created_at,
        })?;
        Ok(SubmitOutcome::Batch(Box::new(batch)))
    }

    pub(super) fn resolve_plugin_source_name(&self, plugin_id: &str, explicit: &str) -> String {
        if explicit.trim().is_empty() {
            let (name, name_i18n) = self.plugins.name(plugin_id);
            let lang = (*self.language.borrow()).unwrap_or_else(crate::Language::system);
            name_i18n.get(lang.tag()).unwrap_or(&name).to_owned()
        } else {
            explicit.to_owned()
        }
    }

    pub(super) fn plugin_batch_draft(
        &self,
        outcome: crate::BrowseOutcome,
        origin: PluginBatchOrigin<'_>,
    ) -> Result<BatchDraft, Error> {
        if outcome.entries.is_empty() {
            return Err(intake::InputError::Empty.into());
        }
        if outcome.entries.len() > intake::MAX_LINES {
            return Err(intake::InputError::TooMany(outcome.entries.len()).into());
        }
        let entries: Vec<BatchEntryInput> = outcome
            .entries
            .into_iter()
            .map(|item| {
                let raw_text = item.url.to_string();
                if !matches!(item.url.scheme(), "http" | "https") {
                    return BatchEntryInput {
                        raw_text,
                        parsed: Err(BatchUnusable::InvalidLink {
                            detail: format!("插件条目仅支持 http 或 https 地址：{}", item.url),
                        }),
                    };
                }
                let prefilled_duration = item
                    .duration
                    .filter(|d| d.is_finite() && *d >= 0.0)
                    .map(|d| std::time::Duration::from_secs(d.round() as u64));
                let prefilled_size = item.size;
                BatchEntryInput {
                    raw_text,
                    parsed: Ok(BatchParsedInput {
                        url: item.url,
                        headers: Vec::new(),
                        prefilled_title: item.title,
                        prefilled_size,
                        prefilled_exact_size: prefilled_size.is_some(),
                        prefilled_duration,
                        prefilled_resolution: None,
                        prefilled_media: None,
                        prefilled_kind: None,
                        prefilled_expected_checksum: item.expected_checksum,
                    }),
                }
            })
            .collect();
        let source_name = self.resolve_plugin_source_name(&outcome.plugin_id, &outcome.source_name);
        Ok(BatchDraft {
            title: outcome.title,
            source: BatchSource::Plugin {
                plugin_id: outcome.plugin_id,
                source_name,
                account_id: outcome.account_id,
                source_browser: origin.source_browser,
                source_page: origin.source_page,
            },
            entries,
            folder: origin.folder.to_path_buf(),
            auto_categorize: origin.auto_categorize,
            incognito: origin.incognito,
            proxy: origin.proxy,
            created_at: origin.created_at,
        })
    }

    pub(super) fn create_batch_from_browse(
        self: &Arc<Self>,
        outcome: crate::BrowseOutcome,
        folder: &Path,
        auto_categorize: bool,
        created_at: i64,
    ) -> Result<Batch, Error> {
        let draft = self.plugin_batch_draft(
            outcome,
            PluginBatchOrigin {
                source_browser: None,
                source_page: None,
                folder,
                auto_categorize,
                incognito: false,
                proxy: Default::default(),
                created_at,
            },
        )?;
        self.create_batch(draft)
    }

    /// 当插件账号退登、重新登录或插件停用/卸载时，刷新仍在 `Previewing` 阶段的对应插件批次。
    /// - `only_attention == true`（重新登录/重新启用）：仅重探此前处于 `NeedsAttention` 的条目，避免重复探测已就绪的外链；
    /// - `only_attention == false`（退登/停用/卸载）：取消在途 prober 并将非 `Unusable` 条目重置为 `Probing` 重新校验（已退登账号直接在宿主内存短路为 `LoginRequired`，绝不复活孤儿目录）。
    pub(super) fn refresh_plugin_preview_batches(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: Option<&str>,
        only_attention: bool,
    ) {
        let to_reprobe =
            self.mark_plugin_preview_batches_for_reprobe(plugin_id, account_id, only_attention);
        for id in to_reprobe {
            self.spawn_batch_prober(id);
        }
    }

    /// 仅将受影响的 `Previewing` 批次条目置为 `Probing` 并取消旧 prober（不立即启动新探测），
    /// 供停用/卸载插件在同步阶段立即标脏，待后台 `stop_plugin_activity` / `stop_workers` / `home.remove` 完成后由 `restore_batch_probers` 统一拉起。
    pub(super) fn mark_plugin_preview_batches_for_reprobe(
        &self,
        plugin_id: &str,
        account_id: Option<&str>,
        only_attention: bool,
    ) -> Vec<BatchId> {
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(tx) = store.transaction() else {
            return Vec::new();
        };
        let Ok(applied) = self.apply_unsaved(&tx) else {
            return Vec::new();
        };
        let Ok(all_batches) = batch_store::list_batches(&tx) else {
            return Vec::new();
        };
        let mut changed_batches: Vec<Batch> = Vec::new();
        for mut batch in all_batches {
            if batch.phase != BatchPhase::Previewing {
                continue;
            }
            let matches_source = match &batch.source {
                BatchSource::Plugin {
                    plugin_id: src_pid,
                    account_id: src_acc,
                    ..
                } if src_pid == plugin_id => match account_id {
                    Some(acc) => src_acc.as_deref() == Some(acc),
                    None => true,
                },
                _ => false,
            };
            let has_matching_attention = only_attention
                && batch.items.iter().any(|item| match &item.probe_state {
                    BatchProbeState::NeedsAttention {
                        attention:
                            BatchAttention::LoginRequired {
                                plugin_id: Some(p), ..
                            },
                    } if p == plugin_id => match (&batch.source, account_id) {
                        (
                            BatchSource::Plugin {
                                plugin_id: src_pid,
                                account_id: Some(bound),
                                ..
                            },
                            Some(acc),
                        ) if src_pid == plugin_id => bound == acc,
                        _ => true,
                    },
                    BatchProbeState::NeedsAttention {
                        attention: BatchAttention::PluginMissing { plugin_id: p, .. },
                    } if p == plugin_id && account_id.is_none() => true,
                    BatchProbeState::NeedsAttention { .. }
                        if matches_source && account_id.is_none() =>
                    {
                        true
                    }
                    _ => false,
                });
            if !matches_source && !has_matching_attention {
                continue;
            }
            let mut touched = false;
            for item in &mut batch.items {
                if item.url.is_none() {
                    continue;
                }
                let unusable_recoverable = matches!(
                    &item.probe_state,
                    BatchProbeState::Unusable {
                        reason: BatchUnusable::DeadLink { .. }
                    }
                ) && matches_source
                    && account_id.is_none()
                    && only_attention;
                if matches!(item.probe_state, BatchProbeState::Unusable { .. })
                    && !unusable_recoverable
                {
                    continue;
                }
                let should_reset = if only_attention {
                    match &item.probe_state {
                        BatchProbeState::NeedsAttention {
                            attention:
                                BatchAttention::LoginRequired {
                                    plugin_id: Some(p), ..
                                },
                        } => p == plugin_id,
                        BatchProbeState::NeedsAttention {
                            attention: BatchAttention::PluginMissing { plugin_id: p, .. },
                        } => p == plugin_id && account_id.is_none(),
                        BatchProbeState::NeedsAttention { .. }
                            if matches_source && account_id.is_none() =>
                        {
                            true
                        }
                        BatchProbeState::Ready
                            if matches_source
                                && account_id.is_none()
                                && item.media_kind == BatchMediaKind::WebPage =>
                        {
                            true
                        }
                        _ if unusable_recoverable => true,
                        _ => false,
                    }
                } else {
                    true
                };
                if should_reset {
                    if unusable_recoverable && !item.user_toggled {
                        item.checked = true;
                    }
                    item.probe_state = BatchProbeState::Probing;
                    touched = true;
                }
            }
            if touched && batch_store::save_reconciled_preview(&tx, &batch, &[]).is_ok() {
                changed_batches.push(batch);
            }
        }
        if changed_batches.is_empty() {
            return Vec::new();
        }
        if self.commit(tx, applied).is_err() {
            return Vec::new();
        }
        let mut ids = Vec::with_capacity(changed_batches.len());
        for batch in changed_batches {
            self.cancel_batch_prober(batch.id);
            ids.push(batch.id);
            self.announce_batch(batch);
        }
        ids
    }

    pub(super) fn prepare_batch_draft(
        &self,
        draft: BatchDraft,
    ) -> Result<PreparedBatchDraft, Error> {
        if draft.entries.is_empty() {
            return Err(intake::InputError::Empty.into());
        }
        if draft.entries.len() > intake::MAX_LINES {
            return Err(intake::InputError::TooMany(draft.entries.len()).into());
        }
        if !draft.folder.is_absolute() {
            return Err(Error::RelativeFolder(draft.folder));
        }
        let folder = std::path::absolute(&draft.folder).map_err(|cause| Error::Io {
            action: crate::IoAction::Normalize,
            path: draft.folder.clone(),
            cause,
        })?;
        let original_count = draft.entries.len();
        let lang = self
            .settings()
            .ok()
            .and_then(|s| s.language)
            .unwrap_or_else(crate::Language::system);
        let title = draft
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_batch_title(&draft.source, lang));

        let mut items: Vec<BatchItem> = Vec::with_capacity(original_count);
        let mut sentinel_secrets: HashMap<BatchItemId, Vec<(String, String)>> = HashMap::new();
        let incognito = draft.incognito;
        for (ordinal, entry) in draft.entries.into_iter().enumerate() {
            // 负数哨兵仅用于 create_batch 内部追踪 reconcile_preview_batch 合并前后的代表项敏感头（不触发 removed_ids，且 insert_batch 会覆写为数据库分配的正数 ID）
            let sentinel = BatchItemId(-(i64::try_from(ordinal).unwrap_or(0) + 1));
            match entry.parsed {
                Ok(mut parsed) => {
                    // 校验 HTTP(S) 请求头并剥离非 HTTP(S) 链接的请求头
                    let sanitized_headers = if matches!(parsed.url.scheme(), "http" | "https") {
                        let mut bad_header = None;
                        for (name, value) in &parsed.headers {
                            if let Err(detail) = super::check_option_header(name, value) {
                                bad_header = Some(detail);
                                break;
                            }
                        }
                        if let Some(detail) = bad_header {
                            items.push(BatchItem {
                                id: BatchItemId(0),
                                batch_id: BatchId(0),
                                ordinal,
                                raw_text: entry.raw_text.clone(),
                                merged_lines: vec![entry.raw_text],
                                merged_basis: None,
                                url: None,
                                headers: Vec::new(),
                                checked: false,
                                user_toggled: false,
                                media_kind: BatchMediaKind::Unknown,
                                probe_state: BatchProbeState::Unusable {
                                    reason: BatchUnusable::InvalidLink { detail },
                                },
                                meta: BatchProbeMeta::default(),
                                duplicate: BatchDuplicate::None,
                                overrides: BatchItemOverride::default(),
                                task_id: None,
                            });
                            continue;
                        }
                        parsed.headers
                    } else {
                        Vec::new()
                    };
                    // 私密/无痕窗口铁律：敏感请求头在入库前彻底剥离，仅存内存表，严禁写入 batch_item / 事件 / 日志
                    let stored_headers = if incognito {
                        let (safe, secret) =
                            crate::browser::split_sensitive_headers(&sanitized_headers);
                        if !secret.is_empty() {
                            sentinel_secrets.insert(sentinel, secret);
                        }
                        safe
                    } else {
                        sanitized_headers
                    };
                    parsed.headers = stored_headers;
                    items.push(parsed_preview_item(
                        sentinel,
                        ordinal,
                        entry.raw_text,
                        parsed,
                    ));
                }
                Err(reason) => {
                    items.push(BatchItem {
                        id: BatchItemId(0),
                        batch_id: BatchId(0),
                        ordinal,
                        raw_text: entry.raw_text.clone(),
                        merged_lines: vec![entry.raw_text],
                        merged_basis: None,
                        url: None,
                        headers: Vec::new(),
                        checked: false,
                        user_toggled: false,
                        media_kind: BatchMediaKind::Unknown,
                        probe_state: BatchProbeState::Unusable { reason },
                        meta: BatchProbeMeta::default(),
                        duplicate: BatchDuplicate::None,
                        overrides: BatchItemOverride::default(),
                        task_id: None,
                    });
                }
            }
        }
        Ok(PreparedBatchDraft {
            title,
            source: draft.source,
            folder,
            auto_categorize: draft.auto_categorize,
            incognito,
            proxy: draft.proxy,
            original_count,
            created_at: draft.created_at,
            items,
            sentinel_secrets,
        })
    }

    pub(super) fn insert_prepared_batch_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        tasks: &[Task],
        discarding: &HashSet<TaskId>,
        mut prepared: PreparedBatchDraft,
    ) -> Result<InsertedBatch, Error> {
        let settings = store::settings(tx)?;
        let mut batch = Batch {
            id: BatchId(0),
            title: prepared.title,
            source: prepared.source,
            phase: BatchPhase::Previewing,
            preferences: BatchPreferences {
                max_height: settings.max_height,
                web_preference: settings.web_preference,
                audio_only: false,
                folder: prepared.folder,
                auto_categorize: prepared.auto_categorize,
                naming_template: String::new(),
            },
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: prepared.proxy,
            original_count: prepared.original_count,
            created_at: prepared.created_at,
            started_at: None,
            items: prepared.items,
        };
        let task_ephemeral = lock(&self.ephemeral_headers).clone();
        let item_scopes = self.batch_item_account_scopes(&batch);
        let outcome = reconcile_preview_batch_with_ephemeral(
            &mut batch,
            tasks,
            discarding,
            &prepared.sentinel_secrets,
            &task_ephemeral,
            &item_scopes,
        );
        // 若批内初始合并中代表项缺少敏感头而被合并项有，迁移给代表项
        if prepared.incognito {
            for (removed_sentinel, rep_sentinel) in outcome.merged_into {
                if let Some(secret) = prepared.sentinel_secrets.remove(&removed_sentinel)
                    && !secret.is_empty()
                {
                    prepared
                        .sentinel_secrets
                        .entry(rep_sentinel)
                        .or_insert(secret);
                }
            }
        }
        let kept_secrets: Vec<Option<Vec<(String, String)>>> = if prepared.incognito {
            batch
                .items
                .iter()
                .map(|item| prepared.sentinel_secrets.remove(&item.id))
                .collect()
        } else {
            Vec::new()
        };
        batch_store::insert_batch(tx, &mut batch)?;
        Ok(InsertedBatch {
            batch,
            kept_secrets,
        })
    }

    pub(super) fn record_incognito_batch_in_lock(&self, inserted: &InsertedBatch) {
        lock(&self.incognito_batches).insert(inserted.batch.id);
        let mut eph = lock(&self.ephemeral_batch_headers);
        for (item, secret) in inserted.batch.items.iter().zip(&inserted.kept_secrets) {
            if let Some(headers) = secret {
                eph.insert(item.id, headers.clone());
            }
        }
    }

    pub(super) fn maybe_spawn_batch_prober(self: &Arc<Self>, batch: &Batch) {
        if batch
            .items
            .iter()
            .any(|i| matches!(i.probe_state, BatchProbeState::Probing))
        {
            self.spawn_batch_prober(batch.id);
        }
    }

    pub(super) fn create_batch(self: &Arc<Self>, draft: BatchDraft) -> Result<Batch, Error> {
        let prepared = self.prepare_batch_draft(draft)?;
        let incognito = prepared.incognito;
        let batch = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let tasks = self.tasks_in(&mut store)?;
            let discarding = lock(&self.discarding).clone();
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let inserted = self.insert_prepared_batch_in_tx(&tx, &tasks, &discarding, prepared)?;
            self.commit(tx, applied)?;
            if incognito {
                self.record_incognito_batch_in_lock(&inserted);
            }
            let batch = inserted.batch;
            self.events.send(Event::BatchAdded {
                batch: Box::new(batch.clone()),
                replaced_task: None,
            });
            batch
        };
        self.maybe_spawn_batch_prober(&batch);
        Ok(batch)
    }

    fn spawn_batch_prober(self: &Arc<Self>, batch_id: BatchId) {
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        if let Some(prev) = lock(&self.batch_probers).insert(
            batch_id,
            BatchProberHandle {
                cancel: cancel.clone(),
                done: done_rx,
                failures: HashMap::new(),
            },
        ) {
            prev.cancel.cancel();
        }
        let shared = self.clone();
        self.runtime.spawn(async move {
            struct DoneGuard(tokio::sync::watch::Sender<bool>);
            impl Drop for DoneGuard {
                fn drop(&mut self) {
                    let _ = self.0.send(true);
                }
            }
            let _done_guard = DoneGuard(done_tx);
            let Some(Some(batch)) = shared
                .probe_storage(batch_id, None, &cancel, || {
                    let mut store = lock(&shared.store);
                    let tx = store.transaction()?;
                    batch_store::get_batch(&tx, batch_id)
                })
                .await
            else {
                return;
            };
            if batch.phase != BatchPhase::Previewing {
                return;
            }
            let plugin_binding = match batch.source {
                BatchSource::Plugin {
                    plugin_id,
                    account_id,
                    ..
                } => Some((plugin_id, account_id)),
                _ => None,
            };
            let mut set = tokio::task::JoinSet::new();
            for item in batch.items {
                if !matches!(item.probe_state, BatchProbeState::Probing) {
                    continue;
                }
                let Some(url) = item.url else {
                    continue;
                };
                let headers = shared.effective_batch_item_headers(item.id, &item.headers);
                let prefs = batch.preferences.clone();
                let proxy = batch.proxy.clone();
                let plugin_binding = plugin_binding.clone();
                let shared_c = shared.clone();
                let cancel_c = cancel.clone();
                let permits = shared.batch_probe_permits.clone();
                set.spawn(async move {
                    let _permit = cancel_c
                        .run_until_cancelled(permits.acquire_owned())
                        .await?
                        .expect("预览探测信号量在服务运行期间保持开放");
                    if cancel_c.is_cancelled() {
                        return None;
                    }
                    let ctx = ProbeItemContext {
                        prefs: &prefs,
                        overrides: &item.overrides,
                        proxy: &proxy,
                        plugin_binding: plugin_binding
                            .as_ref()
                            .map(|(p, a)| (p.as_str(), a.as_deref())),
                    };
                    let result = shared_c
                        .probe_batch_item(&url, &headers, &ctx, &cancel_c)
                        .await?;
                    Some((item.id, result))
                });
            }
            // 同一批次顺序写库。锁冲突只重做事务，不占用探测名额，也不重新请求网络。
            while let Some(joined) = set.join_next().await {
                let Some((item_id, (kind, state, meta))) =
                    joined.expect("批次探测任务不应中途退出")
                else {
                    continue;
                };
                shared
                    .probe_storage(batch_id, Some(item_id), &cancel, || {
                        shared
                            .apply_batch_item_probe(batch_id, item_id, kind, &state, &meta, &cancel)
                    })
                    .await;
            }
        });
    }

    /// 外部连接占用 SQLite 时，释放存储锁并等待，再用最新批次快照重试。
    async fn probe_storage<T>(
        &self,
        id: BatchId,
        item: Option<BatchItemId>,
        cancel: &CancellationToken,
        mut operation: impl FnMut() -> Result<T, Error>,
    ) -> Option<T> {
        while !cancel.is_cancelled() && !self.closed.load(Ordering::Relaxed) {
            let error = match operation() {
                Ok(result) => return Some(result),
                Err(error) => error,
            };
            if cancel.is_cancelled() {
                return None;
            }
            let retrying = matches!(
                &error, Error::Store(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::DatabaseBusy
            );
            if !retrying {
                self.report_probe_failure(id, item, cancel, &error);
                return None;
            }
            cancel
                .run_until_cancelled(tokio::time::sleep(Duration::from_secs(1)))
                .await?;
        }
        None
    }

    fn report_probe_failure(
        &self,
        id: BatchId,
        item: Option<BatchItemId>,
        cancel: &CancellationToken,
        error: &Error,
    ) {
        let mut store = lock(&self.store);
        let snapshot = store
            .transaction()
            .and_then(|tx| batch_store::get_batch(&tx, id));
        let mut failures = lock(&self.batch_probers);
        if cancel.is_cancelled() || self.closed.load(Ordering::Relaxed) {
            return;
        }
        let Some(handle) = failures.get_mut(&id) else {
            return;
        };
        let detail = match &snapshot {
            Ok(_) => error.to_string(),
            Err(read) => format!("{error}。读取批次失败（{read}）"),
        };
        self.events.record_log(
            "batch.probe",
            &format!(
                "batch={} {}",
                id.0,
                super::english_log_reason(&detail, "probe-persist-failed")
            ),
        );
        handle.failures.insert(item, detail);
        drop(failures);
        if let Ok(Some(batch)) = snapshot {
            self.announce_batch(batch);
        }
    }

    fn show_probe_failures(&self, batch: &mut Batch) {
        let handles = lock(&self.batch_probers);
        let Some(handle) = handles.get(&batch.id) else {
            return;
        };
        if batch.phase != BatchPhase::Previewing || handle.failures.is_empty() {
            return;
        }
        for item in &mut batch.items {
            if matches!(item.probe_state, BatchProbeState::Probing)
                && let Some(detail) = handle
                    .failures
                    .get(&Some(item.id))
                    .or_else(|| handle.failures.get(&None))
            {
                item.probe_state = BatchProbeState::NeedsAttention {
                    attention: BatchAttention::Transient {
                        detail: detail.clone(),
                    },
                };
            }
        }
    }

    fn publish_batch_snapshot(&self, batch: &mut Batch) {
        self.show_probe_failures(batch);
        self.events.send(Event::BatchChanged {
            batch: Box::new(batch.clone()),
        });
    }

    pub(super) fn announce_batch(&self, mut batch: Batch) {
        self.show_probe_failures(&mut batch);
        self.events.send(Event::BatchChanged {
            batch: Box::new(batch),
        });
    }

    async fn probe_batch_item(
        self: &Arc<Self>,
        url: &Url,
        headers: &[(String, String)],
        ctx: &ProbeItemContext<'_>,
        cancel: &CancellationToken,
    ) -> Option<(BatchMediaKind, BatchProbeState, BatchProbeMeta)> {
        let ProbeItemContext {
            prefs,
            overrides,
            proxy,
            plugin_binding,
        } = *ctx;
        let effective_cap = overrides.effective_max_height(prefs);
        let effective_audio = overrides.effective_audio_only(prefs);

        if url.scheme() == "file" {
            let Ok(path) = url.to_file_path() else {
                return Some((
                    BatchMediaKind::Torrent,
                    BatchProbeState::Unusable {
                        reason: BatchUnusable::InvalidLink {
                            detail: "种子文件路径无效".to_owned(),
                        },
                    },
                    BatchProbeMeta::default(),
                ));
            };
            let parsed = tokio::task::spawn_blocking(move || {
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                let resume = torrent::torrent_from_file(&bytes).map_err(|e| e.to_string())?;
                TorrentInfo::of(&resume).map_err(|e| e.to_string())
            })
            .await
            .ok()?;
            return Some(match parsed {
                Ok(info) => (
                    BatchMediaKind::Torrent,
                    BatchProbeState::Ready,
                    BatchProbeMeta {
                        title: Some(info.name.clone()),
                        extension: None,
                        size: Some(info.wanted()),
                        exact_size: true,
                        duration_secs: None,
                        resolution: None,
                        live: false,
                        content_id: Some(RawContentId::Torrent {
                            info_hash: info.info_hash,
                        }),
                        selected_video_key: None,
                        has_video: false,
                        expected_checksum: None,
                    },
                ),
                Err(detail) => (
                    BatchMediaKind::Torrent,
                    BatchProbeState::Unusable {
                        reason: BatchUnusable::InvalidLink { detail },
                    },
                    BatchProbeMeta::default(),
                ),
            });
        }

        if url.scheme() == "magnet" {
            return Some(match magnet_info_hash(url) {
                Some(info_hash) => (
                    BatchMediaKind::Torrent,
                    BatchProbeState::Ready,
                    BatchProbeMeta {
                        title: crate::batch::magnet_explicit_dn(url),
                        content_id: Some(RawContentId::Torrent { info_hash }),
                        ..BatchProbeMeta::default()
                    },
                ),
                None => (
                    BatchMediaKind::Torrent,
                    BatchProbeState::Unusable {
                        reason: BatchUnusable::InvalidLink {
                            detail: "磁力链接无效".to_owned(),
                        },
                    },
                    BatchProbeMeta::default(),
                ),
            });
        }

        let guess_stream_kind = |u: &Url| {
            let lower = u.path().to_ascii_lowercase();
            if lower.ends_with(".mpd") {
                BatchMediaKind::Dash
            } else if lower.ends_with(".m3u8") {
                BatchMediaKind::Hls
            } else {
                BatchMediaKind::WebVideo
            }
        };

        // 1. 插件认领判定
        match self.claim(url, cancel).await {
            Claim::Drm => {
                return Some((
                    guess_stream_kind(url),
                    BatchProbeState::Unusable {
                        reason: BatchUnusable::Drm,
                    },
                    BatchProbeMeta::default(),
                ));
            }
            Claim::Unusable { plugin, .. } => {
                let (name, _) = self.plugins.name(&plugin);
                return Some((
                    BatchMediaKind::WebVideo,
                    BatchProbeState::NeedsAttention {
                        attention: BatchAttention::PluginMissing {
                            plugin_id: plugin,
                            plugin_name: name,
                        },
                    },
                    BatchProbeMeta {
                        has_video: true,
                        ..BatchProbeMeta::default()
                    },
                ));
            }
            Claim::Plugin(plugin_id) => {
                let (plugin_name, _) = self.plugins.name(&plugin_id);
                let Some(runner) = self.plugins.runner(&plugin_id) else {
                    return Some((
                        BatchMediaKind::WebVideo,
                        BatchProbeState::NeedsAttention {
                            attention: BatchAttention::PluginMissing {
                                plugin_id,
                                plugin_name,
                            },
                        },
                        BatchProbeMeta {
                            has_video: true,
                            ..BatchProbeMeta::default()
                        },
                    ));
                };
                // 当本批次源自同一插件的带账号 `browse` 时，仅对该插件认领的 URL 继承其绑定账号；
                // 若该账号正在退登中、已退登或已失效，直接在宿主内存短路返回 `LoginRequired`，绝不调用 Runner 复活孤儿账号目录，也绝不静默切换其他账号。
                let bound_account = match plugin_binding {
                    Some((src_plugin, Some(acc))) if src_plugin == plugin_id => Some(acc),
                    _ => None,
                };
                let probe_account = if let Some(bound) = bound_account {
                    let is_logging_out = lock(&self.logging_out_accounts)
                        .contains(&(plugin_id.clone(), bound.to_owned()));
                    let accounts = if is_logging_out {
                        Vec::new()
                    } else {
                        match self.write(|tx| store::plugin_accounts(tx, &plugin_id)) {
                            Ok(accounts) => accounts,
                            Err(error) => return Some(probe_storage_error(error)),
                        }
                    };
                    let still_active = accounts.iter().any(|a| {
                        a.account_id == bound && a.state == crate::PluginAccountState::Active
                    });
                    if !still_active {
                        return Some((
                            BatchMediaKind::Unknown,
                            BatchProbeState::NeedsAttention {
                                attention: BatchAttention::LoginRequired {
                                    plugin_id: Some(plugin_id),
                                    plugin_name: Some(plugin_name),
                                },
                            },
                            BatchProbeMeta::default(),
                        ));
                    }
                    Some(bound.to_owned())
                } else {
                    let default_acc = match self
                        .write(|tx| store::default_active_plugin_account(tx, &plugin_id))
                    {
                        Ok(account) => account,
                        Err(error) => return Some(probe_storage_error(error)),
                    };
                    match default_acc {
                        Some(acc)
                            if lock(&self.logging_out_accounts)
                                .contains(&(plugin_id.clone(), acc.clone())) =>
                        {
                            return Some((
                                BatchMediaKind::Unknown,
                                BatchProbeState::NeedsAttention {
                                    attention: BatchAttention::LoginRequired {
                                        plugin_id: Some(plugin_id),
                                        plugin_name: Some(plugin_name),
                                    },
                                },
                                BatchProbeMeta::default(),
                            ));
                        }
                        other => other,
                    }
                };
                let Ok(resolving) = self.resolving_with(
                    runner,
                    url.clone(),
                    headers,
                    cancel.clone(),
                    super::resolve::ResolveOptions {
                        task_id: None,
                        account_id: probe_account,
                        preference: prefs.web_preference,
                        max_height: effective_cap,
                        route: proxy.clone(),
                    },
                ) else {
                    return Some((
                        BatchMediaKind::WebVideo,
                        BatchProbeState::Unusable {
                            reason: BatchUnusable::InvalidLink {
                                detail: "请求头无效".to_owned(),
                            },
                        },
                        BatchProbeMeta::default(),
                    ));
                };
                match resolving.await {
                    Ok(PluginResolved::Media(resolved)) => {
                        if resolved.media.has_drm {
                            return Some((
                                BatchMediaKind::WebVideo,
                                BatchProbeState::Unusable {
                                    reason: BatchUnusable::Drm,
                                },
                                BatchProbeMeta {
                                    title: Some(naming::clean_title(&resolved.media.title))
                                        .filter(|s| !s.is_empty()),
                                    ..BatchProbeMeta::default()
                                },
                            ));
                        }
                        if resolved.choices.is_empty() {
                            return Some((
                                BatchMediaKind::WebVideo,
                                BatchProbeState::Unusable {
                                    reason: BatchUnusable::Unsupported {
                                        detail: "没有可下载的格式".to_owned(),
                                    },
                                },
                                BatchProbeMeta {
                                    title: Some(naming::clean_title(&resolved.media.title))
                                        .filter(|s| !s.is_empty()),
                                    ..BatchProbeMeta::default()
                                },
                            ));
                        }
                        let idx = if effective_audio {
                            resolved
                                .choices
                                .iter()
                                .position(|c| c.video.is_none() && c.audio.is_some())
                                .unwrap_or(resolved.preferred)
                        } else {
                            pick_preferred(&resolved.choices, effective_cap)
                        };
                        let choice = &resolved.choices[idx];
                        let content_id =
                            (!resolved.media.id.is_empty()).then(|| RawContentId::Media {
                                extractor: resolved.media.source.clone(),
                                video_id: resolved.media.id.clone(),
                            });
                        let has_video = resolved.choices.iter().any(|c| c.video.is_some());
                        let has_audio = resolved.choices.iter().any(|c| c.audio.is_some());
                        let media_kind = if has_video || has_audio {
                            BatchMediaKind::WebVideo
                        } else {
                            BatchMediaKind::File
                        };
                        return Some((
                            media_kind,
                            BatchProbeState::Ready,
                            BatchProbeMeta {
                                title: Some(naming::clean_title(&resolved.media.title))
                                    .filter(|s| !s.is_empty()),
                                extension: Some(choice.ext.clone()),
                                size: choice.size.map(|s| s.bytes),
                                exact_size: choice.size.is_some_and(|s| s.exact),
                                duration_secs: resolved
                                    .media
                                    .duration
                                    .filter(|&d| d > 0.0)
                                    .map(|d| d.round() as u64),
                                resolution: choice
                                    .height
                                    .map(|h| (choice.width.unwrap_or(h * 16 / 9), h)),
                                live: !matches!(resolved.media.live, Live::No),
                                content_id,
                                selected_video_key: choice.video.as_ref().map(|k| k.id.clone()),
                                has_video,
                                expected_checksum: resolved.media.expected_checksum.clone(),
                            },
                        ));
                    }
                    Ok(PluginResolved::Redirect(redirect)) => {
                        for (name, value) in &redirect.headers {
                            if let Err(detail) = super::check_option_header(name, value) {
                                return Some((
                                    BatchMediaKind::WebVideo,
                                    BatchProbeState::Unusable {
                                        reason: BatchUnusable::InvalidLink { detail },
                                    },
                                    BatchProbeMeta::default(),
                                ));
                            }
                        }
                        let Ok(target) = Url::parse(&redirect.url) else {
                            return Some((
                                BatchMediaKind::WebVideo,
                                BatchProbeState::Unusable {
                                    reason: BatchUnusable::InvalidLink {
                                        detail: redirect.url,
                                    },
                                },
                                BatchProbeMeta::default(),
                            ));
                        };
                        return match target.scheme() {
                            "magnet" => Some(match magnet_info_hash(&target) {
                                Some(info_hash) => (
                                    BatchMediaKind::Torrent,
                                    BatchProbeState::Ready,
                                    BatchProbeMeta {
                                        title: crate::batch::magnet_explicit_dn(&target),
                                        content_id: Some(RawContentId::Torrent { info_hash }),
                                        ..BatchProbeMeta::default()
                                    },
                                ),
                                None => (
                                    BatchMediaKind::Torrent,
                                    BatchProbeState::Unusable {
                                        reason: BatchUnusable::InvalidLink {
                                            detail: redirect.url,
                                        },
                                    },
                                    BatchProbeMeta::default(),
                                ),
                            }),
                            "http" | "https" => {
                                let merged = super::prepare::merge_redirect_headers(
                                    url,
                                    &target,
                                    headers,
                                    &redirect.headers,
                                );
                                let http_opts = HttpProbeOptions {
                                    effective_cap,
                                    effective_audio,
                                    web_preference: prefs.web_preference,
                                    proxy,
                                };
                                let mut probed = self
                                    .probe_http_resource(&target, &merged, &http_opts, cancel)
                                    .await;
                                if let Some((_, _, ref mut meta)) = probed
                                    && meta.expected_checksum.is_none()
                                {
                                    meta.expected_checksum = redirect.expected_checksum.clone();
                                }
                                probed
                            }
                            other => Some((
                                BatchMediaKind::WebVideo,
                                BatchProbeState::Unusable {
                                    reason: BatchUnusable::Unsupported {
                                        detail: other.to_owned(),
                                    },
                                },
                                BatchProbeMeta::default(),
                            )),
                        };
                    }
                    Ok(PluginResolved::Entries(_)) => {
                        return Some((
                            BatchMediaKind::WebVideo,
                            BatchProbeState::Unusable {
                                reason: BatchUnusable::Unsupported {
                                    detail: "多条目合集请使用单条媒体地址".to_owned(),
                                },
                            },
                            BatchProbeMeta::default(),
                        ));
                    }
                    Err(solen_plugin::PluginError::Cancelled) => return None,
                    Err(solen_plugin::PluginError::AccountRequired { .. }) => {
                        return Some((
                            BatchMediaKind::WebVideo,
                            BatchProbeState::NeedsAttention {
                                attention: BatchAttention::LoginRequired {
                                    plugin_id: Some(plugin_id),
                                    plugin_name: Some(plugin_name),
                                },
                            },
                            BatchProbeMeta {
                                has_video: true,
                                ..BatchProbeMeta::default()
                            },
                        ));
                    }
                    Err(err) => {
                        let failure = Failure::of_plugin(&err);
                        return Some(match failure.kind {
                            FailureKind::WebLogin => (
                                BatchMediaKind::WebVideo,
                                BatchProbeState::NeedsAttention {
                                    attention: BatchAttention::LoginRequired {
                                        plugin_id: Some(plugin_id),
                                        plugin_name: Some(plugin_name),
                                    },
                                },
                                BatchProbeMeta {
                                    has_video: true,
                                    ..BatchProbeMeta::default()
                                },
                            ),
                            FailureKind::Unsupported => (
                                BatchMediaKind::WebVideo,
                                BatchProbeState::Unusable {
                                    reason: BatchUnusable::Drm,
                                },
                                BatchProbeMeta::default(),
                            ),
                            FailureKind::WebGone => (
                                BatchMediaKind::WebVideo,
                                BatchProbeState::Unusable {
                                    reason: BatchUnusable::DeadLink {
                                        status: None,
                                        detail: failure.message,
                                    },
                                },
                                BatchProbeMeta::default(),
                            ),
                            _ => (
                                BatchMediaKind::WebVideo,
                                BatchProbeState::NeedsAttention {
                                    attention: BatchAttention::Transient {
                                        detail: failure.message,
                                    },
                                },
                                BatchProbeMeta {
                                    has_video: true,
                                    ..BatchProbeMeta::default()
                                },
                            ),
                        });
                    }
                }
            }
            Claim::Invariant(_) | Claim::Unknown(_) | Claim::Nobody => {
                // 若来源插件已安装但被用户停用且仍匹配本 URL，直接标记 PluginMissing，避免对私有插件地址发起未认证直连探测落入 DeadLink / WebPage
                if let Some((src_plugin, _)) = plugin_binding
                    && let Some(plugin_name) =
                        self.plugins.disabled_plugin_claims_url(src_plugin, url)
                {
                    return Some((
                        BatchMediaKind::Unknown,
                        BatchProbeState::NeedsAttention {
                            attention: BatchAttention::PluginMissing {
                                plugin_id: src_plugin.to_owned(),
                                plugin_name,
                            },
                        },
                        BatchProbeMeta::default(),
                    ));
                }
            }
        }

        // 2. 直接 HTTP(S) `identify` 探测（不弹交互内置网页，亦供插件 Redirect 在剥离跨源凭据后单次直探，不重入插件认领）
        let http_opts = HttpProbeOptions {
            effective_cap,
            effective_audio,
            web_preference: prefs.web_preference,
            proxy,
        };
        self.probe_http_resource(url, headers, &http_opts, cancel)
            .await
    }

    async fn probe_http_resource(
        self: &Arc<Self>,
        url: &Url,
        headers: &[(String, String)],
        opts: &HttpProbeOptions<'_>,
        cancel: &CancellationToken,
    ) -> Option<(BatchMediaKind, BatchProbeState, BatchProbeMeta)> {
        let HttpProbeOptions {
            effective_cap,
            effective_audio,
            web_preference,
            proxy,
        } = *opts;
        let guess_stream_kind = |u: &Url| {
            let lower = u.path().to_ascii_lowercase();
            if lower.ends_with(".mpd") {
                BatchMediaKind::Dash
            } else if lower.ends_with(".m3u8") {
                BatchMediaKind::Hls
            } else {
                BatchMediaKind::WebVideo
            }
        };
        let settings = match self.settings() {
            Ok(settings) => settings,
            Err(error) => return Some(probe_storage_error(error)),
        };
        let mut probe_settings = settings.clone();
        probe_settings.max_height = effective_cap;
        probe_settings.web_preference = web_preference;

        let mut source = Source::new(url.clone());
        source.preference = crate::preference::probe_preference(&probe_settings);
        source.http.headers = headers.to_vec();
        source.http.proxy = proxy.effective(settings.proxy.clone());
        // 预览后台探测使用轻量快速重试策略，避免单条 5xx / 超时链接长时间占用 6 个预览探测槽位
        source.http.retry = hs_m3u8_core::RetryPolicy {
            attempts: std::num::NonZeroU32::new(2).expect("非零尝试次数"),
            base_delay: std::time::Duration::from_millis(150),
            max_delay: std::time::Duration::from_millis(500),
        };

        let identified = cancel
            .run_until_cancelled(self.engine.identify(&source))
            .await?;

        Some(match identified {
            Ok(Resource::Playlist(probe)) => {
                let kind = if url.path().to_ascii_lowercase().ends_with(".mpd") {
                    BatchMediaKind::Dash
                } else {
                    BatchMediaKind::Hls
                };
                let duration = probe.tracks.first().map(|t| t.duration);
                let variant = probe.master.as_ref().map(|m| &m.selected.variant);
                let resolution = variant
                    .and_then(|v| v.resolution)
                    .map(|r| (r.width, r.height));
                let est_size = if !probe.live {
                    variant.and_then(|v| v.bandwidth).and_then(|bw| {
                        duration
                            .filter(|d| !d.is_zero())
                            .map(|d| (bw as f64 * d.as_secs_f64() / 8.0) as u64)
                    })
                } else {
                    None
                };
                let ext = if effective_audio { "m4a" } else { "mp4" };
                (
                    kind,
                    BatchProbeState::Ready,
                    BatchProbeMeta {
                        title: Some(naming::task_title(url, None)),
                        extension: Some(ext.to_owned()),
                        size: est_size,
                        exact_size: false,
                        duration_secs: (!probe.live)
                            .then(|| duration.map(|d| d.as_secs()))
                            .flatten(),
                        resolution,
                        live: probe.live,
                        content_id: None,
                        selected_video_key: Some(
                            crate::preference::StoredPreference::variant_track_key_of(
                                variant.map(|v| &v.key),
                            ),
                        ),
                        has_video: true,
                        expected_checksum: None,
                    },
                )
            }
            Ok(Resource::File(info)) => {
                let fname = naming::file_name(&info.url, info.file_name.as_deref());
                let ext = Path::new(&fname)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                (
                    BatchMediaKind::File,
                    BatchProbeState::Ready,
                    BatchProbeMeta {
                        title: Some(fname),
                        extension: ext,
                        size: info.length,
                        exact_size: info.length.is_some(),
                        ..BatchProbeMeta::default()
                    },
                )
            }
            Ok(Resource::Page { .. }) => (
                BatchMediaKind::WebPage,
                BatchProbeState::Ready,
                BatchProbeMeta {
                    title: Some(fallback_url_title(url)),
                    has_video: true,
                    ..BatchProbeMeta::default()
                },
            ),
            Err(core_err) => {
                let is_encrypted = matches!(
                    &core_err,
                    hs_m3u8_core::Error::Unsupported(hs_m3u8_core::Unsupported::Encryption { .. })
                );
                let failure = Failure::of(&core_err);
                if is_encrypted {
                    (
                        guess_stream_kind(url),
                        BatchProbeState::Unusable {
                            reason: BatchUnusable::Drm,
                        },
                        BatchProbeMeta::default(),
                    )
                } else {
                    match failure.kind {
                        FailureKind::Status(code @ (404 | 410)) => (
                            BatchMediaKind::Unknown,
                            BatchProbeState::Unusable {
                                reason: BatchUnusable::DeadLink {
                                    status: Some(code),
                                    detail: failure.message,
                                },
                            },
                            BatchProbeMeta::default(),
                        ),
                        FailureKind::Unsupported => (
                            guess_stream_kind(url),
                            BatchProbeState::Unusable {
                                reason: BatchUnusable::Unsupported {
                                    detail: failure.message,
                                },
                            },
                            BatchProbeMeta::default(),
                        ),
                        FailureKind::Status(code @ (401 | 403)) => (
                            BatchMediaKind::Unknown,
                            BatchProbeState::NeedsAttention {
                                attention: BatchAttention::AuthOrChallenge {
                                    status: Some(code),
                                    detail: failure.message,
                                },
                            },
                            BatchProbeMeta::default(),
                        ),
                        _ if maybe_a_page(&core_err) && self.pages.host().is_some() => (
                            BatchMediaKind::WebPage,
                            BatchProbeState::Ready,
                            BatchProbeMeta {
                                title: Some(fallback_url_title(url)),
                                has_video: true,
                                ..BatchProbeMeta::default()
                            },
                        ),
                        _ => (
                            BatchMediaKind::Unknown,
                            BatchProbeState::NeedsAttention {
                                attention: BatchAttention::Transient {
                                    detail: failure.message,
                                },
                            },
                            BatchProbeMeta::default(),
                        ),
                    }
                }
            }
        })
    }

    fn apply_batch_item_probe(
        &self,
        batch_id: BatchId,
        item_id: BatchItemId,
        kind: BatchMediaKind,
        state: &BatchProbeState,
        meta: &BatchProbeMeta,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) || cancel.is_cancelled() {
            return Ok(());
        }
        let tasks = self.tasks_in(&mut store)?;
        let discarding = lock(&self.discarding).clone();
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let Some(mut batch) = batch_store::get_batch(&tx, batch_id)? else {
            return Ok(());
        };
        if batch.phase != BatchPhase::Previewing {
            return Ok(());
        }
        let Some(item) = batch.items.iter_mut().find(|i| i.id == item_id) else {
            return Ok(());
        };
        if !matches!(item.probe_state, BatchProbeState::Probing) {
            return Ok(());
        }
        if kind != BatchMediaKind::Unknown
            || !matches!(state, BatchProbeState::NeedsAttention { .. })
        {
            item.media_kind = kind;
        }
        item.probe_state.clone_from(state);
        // 保留上游可能已预填的标题/大小/时长/分辨率（若本次探测未返回新值；绝不用旧精确体积覆盖新选轨返回的估算体积）
        let prev_title = item.meta.title.take();
        let prev_size = item.meta.size;
        let prev_exact_size = item.meta.exact_size;
        let prev_duration = item.meta.duration_secs;
        let prev_resolution = item.meta.resolution;
        let prev_has_video = item.meta.has_video;
        let prev_expected_checksum = item.meta.expected_checksum.take();
        let effective_audio = item.overrides.effective_audio_only(&batch.preferences);
        let effective_cap = item.overrides.effective_max_height(&batch.preferences);
        item.meta.clone_from(meta);
        if item.meta.expected_checksum.is_none() {
            item.meta.expected_checksum = prev_expected_checksum;
        }
        if matches!(item.probe_state, BatchProbeState::NeedsAttention { .. }) {
            item.meta.has_video |= prev_has_video;
        }
        if item.meta.title.is_none() {
            item.meta.title = prev_title;
        }
        let track_constrained_ready = matches!(item.probe_state, BatchProbeState::Ready)
            && item.media_kind.uses_video_preferences()
            && (effective_audio || effective_cap.is_some());
        if item.meta.size.is_none() && prev_size.is_some() && !track_constrained_ready {
            item.meta.size = prev_size;
            item.meta.exact_size = prev_exact_size;
        }
        if item.meta.duration_secs.is_none() {
            item.meta.duration_secs = prev_duration;
        }
        if item.meta.resolution.is_none() {
            item.meta.resolution = prev_resolution;
        }
        if !item.probe_state.checkable() {
            item.checked = false;
        }
        let item_ephemeral = lock(&self.ephemeral_batch_headers).clone();
        let task_ephemeral = lock(&self.ephemeral_headers).clone();
        let item_scopes = self.batch_item_account_scopes(&batch);
        let outcome = reconcile_preview_batch_with_ephemeral(
            &mut batch,
            &tasks,
            &discarding,
            &item_ephemeral,
            &task_ephemeral,
            &item_scopes,
        );
        batch_store::save_reconciled_preview(&tx, &batch, &outcome.removed_ids)?;
        self.commit(tx, applied)?;
        self.apply_batch_ephemeral_merges(&outcome.merged_into, &outcome.removed_ids);
        self.announce_batch(batch);
        Ok(())
    }

    fn rename_batch(&self, id: BatchId, title: &str) -> Result<Batch, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        batch_store::rename_batch(&tx, id, title)?;
        let mut batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
        self.commit(tx, applied)?;
        self.publish_batch_snapshot(&mut batch);
        Ok(batch)
    }

    fn update_batch_preferences(
        self: &Arc<Self>,
        id: BatchId,
        modify: impl FnOnce(&mut BatchPreferences),
    ) -> Result<Batch, Error> {
        let (batch, needs_reprobe) = {
            let mut store = lock(&self.store);
            let tasks = self.tasks_in(&mut store)?;
            let discarding = lock(&self.discarding).clone();
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let mut batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
            let old_prefs = batch.preferences.clone();
            let mut preferences = old_prefs.clone();
            modify(&mut preferences);
            if !preferences.folder.is_absolute() {
                return Err(Error::RelativeFolder(preferences.folder));
            }
            preferences.folder =
                std::path::absolute(&preferences.folder).map_err(|cause| Error::Io {
                    action: crate::IoAction::Normalize,
                    path: preferences.folder.clone(),
                    cause,
                })?;

            let cap_changed = old_prefs.max_height != preferences.max_height;
            let pref_changed = old_prefs.web_preference != preferences.web_preference;
            let audio_changed = old_prefs.audio_only != preferences.audio_only;
            let video_prefs_changed = batch.phase == BatchPhase::Previewing
                && (cap_changed || pref_changed || audio_changed);
            if video_prefs_changed {
                for item in &mut batch.items {
                    let is_video_item =
                        item.meta.has_video || item.media_kind.uses_video_preferences();
                    if !is_video_item || !matches!(item.probe_state, BatchProbeState::Ready) {
                        continue;
                    }
                    let affected = pref_changed
                        || (cap_changed && item.overrides.max_height.is_none())
                        || (audio_changed && item.overrides.audio_only.is_none());
                    if affected && item.url.is_some() {
                        invalidate_item_video_probe(item);
                    }
                }
            }
            batch
                .explicit_prefs
                .record_diff(&batch.preferences, &preferences);
            batch.preferences = preferences.clone();
            batch_store::set_batch_preferences(&tx, id, &preferences)?;
            let item_ephemeral = lock(&self.ephemeral_batch_headers).clone();
            let task_ephemeral = lock(&self.ephemeral_headers).clone();
            let item_scopes = self.batch_item_account_scopes(&batch);
            let outcome = reconcile_preview_batch_with_ephemeral(
                &mut batch,
                &tasks,
                &discarding,
                &item_ephemeral,
                &task_ephemeral,
                &item_scopes,
            );
            batch_store::save_reconciled_preview(&tx, &batch, &outcome.removed_ids)?;
            let reprobe = video_prefs_changed
                && batch
                    .items
                    .iter()
                    .any(|i| matches!(i.probe_state, BatchProbeState::Probing) && i.url.is_some());
            self.commit(tx, applied)?;
            if video_prefs_changed {
                self.cancel_batch_prober(id);
            }
            self.apply_batch_ephemeral_merges(&outcome.merged_into, &outcome.removed_ids);
            self.publish_batch_snapshot(&mut batch);
            (batch, reprobe)
        };
        if needs_reprobe {
            self.spawn_batch_prober(id);
        }
        Ok(batch)
    }

    fn set_batch_checked(
        &self,
        id: BatchId,
        item_ids: &[BatchItemId],
        checked: bool,
    ) -> Result<Batch, Error> {
        let target_set: HashSet<BatchItemId> = item_ids.iter().copied().collect();
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let mut batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
        if batch.phase != BatchPhase::Previewing {
            return Err(crate::BatchError::AlreadyStarted(id).into());
        }
        for item in &mut batch.items {
            if target_set.contains(&item.id) && item.can_check() {
                item.checked = checked;
                item.user_toggled = true;
            }
        }
        batch_store::save_reconciled_preview(&tx, &batch, &[])?;
        self.commit(tx, applied)?;
        self.publish_batch_snapshot(&mut batch);
        Ok(batch)
    }

    fn update_batch_item_override(
        self: &Arc<Self>,
        id: BatchId,
        item_id: BatchItemId,
        modify: impl FnOnce(&mut BatchItemOverride),
    ) -> Result<Batch, Error> {
        self.update_preview_item(id, item_id, |_, item| {
            let old_ov = item.overrides.clone();
            let mut overrides = old_ov.clone();
            modify(&mut overrides);
            if overrides
                .custom_name
                .as_deref()
                .is_some_and(|s| s.trim().is_empty())
            {
                overrides.custom_name = None;
            }
            overrides.subfolder = match overrides.subfolder.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(raw) => Some(crate::validate_relative_subfolder(raw)?),
            };
            let track_changed = old_ov.max_height != overrides.max_height
                || old_ov.audio_only != overrides.audio_only;
            item.overrides = overrides;
            let mut cancel_and_restart = false;
            if track_changed && item.url.is_some() {
                if (item.meta.has_video || item.media_kind.uses_video_preferences())
                    && matches!(item.probe_state, BatchProbeState::Ready)
                {
                    invalidate_item_video_probe(item);
                    cancel_and_restart = true;
                } else if matches!(item.probe_state, BatchProbeState::Probing)
                    && !matches!(
                        item.media_kind,
                        BatchMediaKind::File | BatchMediaKind::Torrent | BatchMediaKind::Cloud
                    )
                {
                    cancel_and_restart = true;
                }
            }
            Ok(cancel_and_restart)
        })
    }

    /// 修改单条预览并重新计算重复项。回调返回是否需要重新启动探测。
    fn update_preview_item(
        self: &Arc<Self>,
        id: BatchId,
        item_id: BatchItemId,
        modify: impl FnOnce(&BatchSource, &mut BatchItem) -> Result<bool, Error>,
    ) -> Result<Batch, Error> {
        let (batch, needs_reprobe) = {
            let mut store = lock(&self.store);
            let tasks = self.tasks_in(&mut store)?;
            let discarding = lock(&self.discarding).clone();
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let mut batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
            if batch.phase != BatchPhase::Previewing {
                return Err(crate::BatchError::AlreadyStarted(id).into());
            }
            let Some(item) = batch.items.iter_mut().find(|i| i.id == item_id) else {
                return Err(crate::BatchError::ItemNotFound {
                    batch: id,
                    item: item_id,
                }
                .into());
            };
            let cancel_and_restart = modify(&batch.source, item)?;
            let item_ephemeral = lock(&self.ephemeral_batch_headers).clone();
            let task_ephemeral = lock(&self.ephemeral_headers).clone();
            let item_scopes = self.batch_item_account_scopes(&batch);
            let outcome = reconcile_preview_batch_with_ephemeral(
                &mut batch,
                &tasks,
                &discarding,
                &item_ephemeral,
                &task_ephemeral,
                &item_scopes,
            );
            batch_store::save_reconciled_preview(&tx, &batch, &outcome.removed_ids)?;
            let reprobe = cancel_and_restart
                && batch
                    .items
                    .iter()
                    .any(|i| matches!(i.probe_state, BatchProbeState::Probing) && i.url.is_some());
            self.commit(tx, applied)?;
            if cancel_and_restart {
                self.cancel_batch_prober(id);
            }
            self.apply_batch_ephemeral_merges(&outcome.merged_into, &outcome.removed_ids);
            self.publish_batch_snapshot(&mut batch);
            (batch, reprobe)
        };
        if needs_reprobe {
            self.spawn_batch_prober(id);
        }
        Ok(batch)
    }

    async fn start_batch(self: &Arc<Self>, id: BatchId, started_at: i64) -> Result<Batch, Error> {
        // 先在锁外预读本机 `.torrent` 文件的种子字节，并对源自带账号插件 `browse` 的全部 http(s) 条目实时核对同插件认领归属
        // （同时记录 `ClaimIndex` 快照并在拿 `store` 锁后校验一致性，彻底闭合并发勾选与 `site_plugin`/插件启停竞态）。
        struct PluginClaimCheck {
            plugin_id: String,
            account_id: String,
            candidates: Vec<(BatchItemId, Url)>,
        }
        struct PreloadedTorrent {
            hash: String,
            name: String,
            size: u64,
            resume: Vec<u8>,
        }
        let mut preloaded_torrents: HashMap<Url, PreloadedTorrent> = HashMap::new();
        let mut claim_attempt = 0u8;
        let (mut store, mut inherited_accounts) = loop {
            let (file_urls, plugin_claim_check): (Vec<Url>, Option<PluginClaimCheck>) = {
                let mut store = lock(&self.store);
                let tx = store.transaction()?;
                let batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
                if batch.phase != BatchPhase::Previewing {
                    return Err(crate::BatchError::AlreadyStarted(id).into());
                }
                let files = batch
                    .items
                    .iter()
                    .filter(|item| item.checked && item.can_check())
                    .filter_map(|item| {
                        let url = item.url.as_ref()?;
                        (url.scheme() == "file").then(|| url.clone())
                    })
                    .collect();
                let plugin_check = match &batch.source {
                    BatchSource::Plugin {
                        plugin_id,
                        account_id: Some(acc),
                        ..
                    } => {
                        // 覆盖批次中全部 http(s) 条目，避免锁外 claim 期间并发 set_batch_checked 漏算继承账号
                        let candidates = batch
                            .items
                            .iter()
                            .filter_map(|item| {
                                let url = item.url.as_ref()?;
                                matches!(url.scheme(), "http" | "https")
                                    .then(|| (item.id, url.clone()))
                            })
                            .collect();
                        Some(PluginClaimCheck {
                            plugin_id: plugin_id.clone(),
                            account_id: acc.clone(),
                            candidates,
                        })
                    }
                    _ => None,
                };
                (files, plugin_check)
            };

            for url in file_urls {
                if preloaded_torrents.contains_key(&url) {
                    continue;
                }
                let path = url.to_file_path().map_err(|()| {
                    crate::BatchError::InvalidTorrentSource(url.as_str().to_owned())
                })?;
                let loaded = tokio::task::spawn_blocking(move || {
                    let bytes = std::fs::read(&path).map_err(|cause| Error::Io {
                        action: crate::IoAction::Read,
                        path,
                        cause,
                    })?;
                    let resume = torrent::torrent_from_file(&bytes)?;
                    let info = TorrentInfo::of(&resume)?;
                    let size = info.wanted();
                    Ok::<_, Error>(PreloadedTorrent {
                        hash: info.info_hash,
                        name: info.name,
                        size,
                        resume,
                    })
                })
                .await
                .expect("读种子文件不会 panic")?;
                preloaded_torrents.insert(url, loaded);
            }

            // 严格防跨插件账号上下文泄密：记录认领表快照并逐条核对仍由同一插件认领
            let mut inherited: HashMap<BatchItemId, String> = HashMap::new();
            let claims_snapshot = plugin_claim_check.as_ref().map(|_| self.plugins.claims());
            if let Some(PluginClaimCheck {
                plugin_id: source_plugin_id,
                account_id: bound_account_id,
                candidates,
            }) = &plugin_claim_check
                && self.plugins.runner(source_plugin_id).is_some()
            {
                let claim_cancel = CancellationToken::new();
                for (item_id, url) in candidates {
                    if matches!(
                        self.claim(url, &claim_cancel).await,
                        Claim::Plugin(claimed) if &claimed == source_plugin_id
                    ) {
                        inherited.insert(*item_id, bound_account_id.clone());
                    }
                }
            }

            let store = lock(&self.store);
            if let Some(snapshot) = claims_snapshot {
                let current_claims = self.plugins.claims();
                if !Arc::ptr_eq(&current_claims, &snapshot) {
                    drop(store);
                    claim_attempt += 1;
                    if claim_attempt < 3 {
                        continue;
                    }
                    // 连续多次并发变更认领表时宁可清空继承账号也绝不跨插件泄密
                    inherited.clear();
                    break (lock(&self.store), inherited);
                }
            }
            break (store, inherited);
        };
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tasks = self.tasks_in(&mut store)?;
        let discarding = lock(&self.discarding).clone();
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let mut batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
        if batch.phase != BatchPhase::Previewing {
            return Err(crate::BatchError::AlreadyStarted(id).into());
        }

        // 将未探测完的 `.torrent` 信息回填并做一次最终去重合并（含先磁力后 `.torrent` 升级为本机 `file:`），避免提前点击开始时重复种子或已占种子抛错阻断整批
        let mut start_reconcile_outcome = crate::batch::ReconcileOutcome::default();
        if !preloaded_torrents.is_empty() {
            for item in &mut batch.items {
                let maybe_preloaded = item.url.as_ref().and_then(|u| preloaded_torrents.get(u));
                if let Some(t) = maybe_preloaded
                    && item.meta.content_id.is_none()
                {
                    item.media_kind = BatchMediaKind::Torrent;
                    item.probe_state = BatchProbeState::Ready;
                    if item.meta.title.is_none() {
                        item.meta.title = Some(t.name.clone());
                    }
                    item.meta.size = Some(t.size);
                    item.meta.exact_size = true;
                    item.meta.content_id = Some(RawContentId::Torrent {
                        info_hash: t.hash.clone(),
                    });
                }
            }
            let item_ephemeral = lock(&self.ephemeral_batch_headers).clone();
            let task_ephemeral = lock(&self.ephemeral_headers).clone();
            let item_scopes = self.batch_item_account_scopes(&batch);
            start_reconcile_outcome = reconcile_preview_batch_with_ephemeral(
                &mut batch,
                &tasks,
                &discarding,
                &item_ephemeral,
                &task_ephemeral,
                &item_scopes,
            );
            batch_store::save_reconciled_preview(
                &tx,
                &batch,
                &start_reconcile_outcome.removed_ids,
            )?;
        }

        // 核对尚未定下的 `file:` 种子任务（`store::task_with_torrent`）是否已在列表中占用 BT 哈希，并过滤批内重复哈希
        let mut seen_hashes: HashSet<String> = HashSet::new();
        let mut first_taken: Option<TaskId> = None;
        let mut locked_dirty = false;
        let mut selected_ids: Vec<BatchItemId> = Vec::new();
        for item in &mut batch.items {
            if !item.checked || !item.can_check() || item.url.is_none() {
                continue;
            }
            // 合并行只有原始文本，没有各自的请求头，无法安全还原每条请求。
            if item.merged_basis == Some(crate::MergedBasis::StrongEtag)
                || (matches!(item.meta.content_id, Some(RawContentId::StrongEtag { .. }))
                    && item
                        .merged_lines
                        .iter()
                        .any(|line| line.split('#').next() != item.raw_text.split('#').next()))
            {
                return Err(Error::InvalidInput(
                    "此批次包含按 ETag 合并的链接。请重新导入原始链接，或取消勾选已合并的条目。"
                        .to_owned(),
                ));
            }
            let url = item.url.as_ref().expect("已检查 is_some");
            let maybe_hash = if url.scheme() == "magnet" {
                Some(
                    solen_torrent::magnet_id(url.as_str())
                        .map_err(|e| crate::BatchError::InvalidTorrentSource(e.to_string()))?
                        .as_str()
                        .to_owned(),
                )
            } else if url.scheme() == "file" {
                Some(
                    preloaded_torrents
                        .get(url)
                        .ok_or_else(|| {
                            crate::BatchError::InvalidTorrentSource(url.as_str().to_owned())
                        })?
                        .hash
                        .clone(),
                )
            } else {
                None
            };
            if let Some(hash) = maybe_hash {
                if let Some(existing_tid) = store::task_with_torrent(&tx, &hash)? {
                    first_taken.get_or_insert(existing_tid);
                    item.duplicate = BatchDuplicate::ExistingTask {
                        task_id: existing_tid,
                        torrent_locked: true,
                    };
                    item.checked = false;
                    locked_dirty = true;
                    continue;
                }
                if !seen_hashes.insert(hash) {
                    item.checked = false;
                    locked_dirty = true;
                    continue;
                }
            }
            selected_ids.push(item.id);
        }
        if locked_dirty {
            batch_store::save_reconciled_preview(&tx, &batch, &[])?;
        }
        if selected_ids.is_empty() {
            if let Some(taken_tid) = first_taken {
                self.commit(tx, applied)?;
                self.apply_batch_ephemeral_merges(
                    &start_reconcile_outcome.merged_into,
                    &start_reconcile_outcome.removed_ids,
                );
                self.announce_batch(batch);
                return Err(Error::TorrentTaken(taken_tid));
            }
            return Err(crate::BatchError::NothingChecked.into());
        }

        let saved_rules = batch_store::list_batch_rules(&tx)?;
        let seq_total = selected_ids.len();
        let mut started_links: Vec<(BatchItemId, TaskId, usize, usize, BatchTaskRule)> =
            Vec::with_capacity(seq_total);
        let mut created_tasks: Vec<Task> = Vec::with_capacity(seq_total);
        let mut all_batch_item_ids: Vec<BatchItemId> = batch.items.iter().map(|i| i.id).collect();
        all_batch_item_ids.extend_from_slice(&start_reconcile_outcome.removed_ids);
        let is_incognito_batch = lock(&self.incognito_batches).contains(&id);
        let mut pending_task_secrets: Vec<(TaskId, Vec<(String, String)>)> = Vec::new();
        // 若在锁外 claim 到拿锁期间原插件刚被停用或卸载，清空继承账号，防止已停用/已卸载插件的账号落到任务或其他插件
        let source_plugin_still_active = match &batch.source {
            BatchSource::Plugin { plugin_id, .. } => self.plugins.runner(plugin_id).is_some(),
            _ => false,
        };
        if !source_plugin_still_active {
            inherited_accounts.clear();
        }
        let (source_browser, source_page) = match &batch.source {
            BatchSource::Extension {
                browser, page_url, ..
            } => (
                *browser,
                page_url
                    .as_deref()
                    .and_then(|s| Url::parse(s).ok())
                    .filter(|u| matches!(u.scheme(), "http" | "https")),
            ),
            BatchSource::Plugin {
                source_browser,
                source_page,
                ..
            } => (
                *source_browser,
                source_page
                    .as_deref()
                    .and_then(|s| Url::parse(s).ok())
                    .filter(|u| matches!(u.scheme(), "http" | "https")),
            ),
            _ => (None, None),
        };

        for (idx, sel_id) in selected_ids.into_iter().enumerate() {
            let item = batch
                .items
                .iter()
                .find(|i| i.id == sel_id)
                .expect("刚选出的条目一定在批次里");
            let seq_idx = idx + 1;
            let url = item.url.as_ref().expect("上方已过滤 url.is_some()");
            let torrent_pair: Option<(String, Option<&[u8]>)> = if url.scheme() == "magnet" {
                let hash = solen_torrent::magnet_id(url.as_str())
                    .map_err(|e| crate::BatchError::InvalidTorrentSource(e.to_string()))?;
                Some((hash.as_str().to_owned(), None))
            } else if url.scheme() == "file" {
                let loaded = preloaded_torrents.get(url).ok_or_else(|| {
                    crate::BatchError::InvalidTorrentSource(url.as_str().to_owned())
                })?;
                Some((loaded.hash.clone(), Some(loaded.resume.as_slice())))
            } else {
                None
            };

            let eff = crate::resolve_item_effective(
                item,
                &batch.preferences,
                &batch.explicit_prefs,
                &saved_rules,
            );
            let rule = BatchTaskRule {
                batch_id: id,
                sequence_index: seq_idx,
                sequence_total: seq_total,
                max_height: eff.max_height,
                web_preference: eff.web_preference,
                audio_only: eff.audio_only,
                folder: eff.folder.clone(),
                auto_categorize: eff.auto_categorize,
                naming_template: eff.naming_template.clone(),
                custom_name: eff.custom_name.clone(),
            };
            let base_display = item.display_title();
            let initial_title = if item.media_kind == BatchMediaKind::File {
                super::format_filename_with_rule(&base_display, url, &rule)
            } else {
                rule.format_title(&base_display, url)
            };

            let item_plugin_account = inherited_accounts.get(&item.id).map(String::as_str);
            let tid = store::insert_pending_with_batch(
                &tx,
                &NewPending {
                    title: &initial_title,
                    url,
                    headers: &item.headers,
                    folder: &rule.folder,
                    auto_categorize: rule.auto_categorize,
                    source_page: source_page.as_ref(),
                    source_browser,
                    torrent: torrent_pair.as_ref().map(|(h, r)| (h.as_str(), *r)),
                    plugin_account: item_plugin_account,
                },
                Some(id),
                started_at,
            )?;
            if let Some(proxy) = batch.proxy.0.as_ref() {
                store::set_task_proxy(&tx, tid, Some(proxy))?;
            }
            let item_secret = lock(&self.ephemeral_batch_headers)
                .get(&item.id)
                .cloned()
                .unwrap_or_default();
            if is_incognito_batch || !item_secret.is_empty() {
                store::mark_private(&tx, tid)?;
                pending_task_secrets.push((tid, item_secret));
            }
            if let Some(expected) = item
                .meta
                .expected_checksum
                .as_deref()
                .and_then(solen_plugin::protocol::normalize_expected_checksum)
            {
                store::set_expected_checksum(&tx, tid, Some(&expected))?;
            }
            let task = store::get(&tx, tid)?.expect("刚插入的批次子任务一定存在");
            started_links.push((item.id, tid, seq_idx, seq_total, rule));
            created_tasks.push(task);
        }

        batch_store::activate_batch(&tx, id, started_at, &started_links)?;
        let updated_batch = batch_store::get_batch(&tx, id)?.expect("刚激活的批次一定存在");
        self.commit(tx, applied)?;
        self.cancel_batch_prober(id);
        // 事务提交成功后，将无痕批次条目的内存敏感头迁移到对应子任务的 ephemeral_headers，再清理预览级敏感头表
        if !pending_task_secrets.is_empty() {
            let mut task_eph = lock(&self.ephemeral_headers);
            for (tid, secret) in pending_task_secrets {
                task_eph.insert(tid, secret);
            }
        }
        self.clear_batch_ephemeral(id, &all_batch_item_ids);

        for task in created_tasks {
            self.launch_prepared_task_in_lock(task);
        }
        self.announce_batch(updated_batch.clone());
        Ok(updated_batch)
    }

    /// 在已提交存储且仍持 `store` 锁的前提下，为新插入的 `Preparing` 任务登记准备流并发出 [`Event::Added`]。
    pub(super) fn launch_prepared_task_in_lock(self: &Arc<Self>, task: Task) {
        self.launch_prepared_task_with_entry_in_lock(task, Entry::Fresh);
    }

    pub(super) fn launch_prepared_task_with_entry_in_lock(
        self: &Arc<Self>,
        task: Task,
        entry: Entry,
    ) {
        let id = task.id;
        self.sync_pending_entry_mode(id, &entry);
        let cancel = CancellationToken::new();
        let step = super::prepare::Step::Identifying;
        let guard = self.register_with(id, Control::Prepare(cancel.clone()), Some(step.clone()));
        self.events.send(Event::Added {
            task: Box::new(task),
        });
        self.events.send(Event::Stage {
            id,
            stage: Some(Box::new(super::prepare::Stage::Working(step))),
        });
        let shared = self.clone();
        self.tracker.spawn(async move {
            shared.run_flow(Flow { id, cancel, guard }, entry).await;
        });
    }

    fn batch_member_tasks(
        &self,
        store: &mut store::Store,
        id: BatchId,
    ) -> Result<Vec<Task>, Error> {
        let tx = store.transaction()?;
        let _ = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
        drop(tx);
        let mut tasks: Vec<Task> = self
            .tasks_in(store)?
            .into_iter()
            .filter(|t| t.batch_id == Some(id))
            .collect();
        tasks.sort_by_key(|t| (t.queue_pos, t.id.0));
        Ok(tasks)
    }

    fn pause_batch(self: &Arc<Self>, id: BatchId) -> Result<usize, Error> {
        let mut store = lock(&self.store);
        let members = self.batch_member_tasks(&mut store, id)?;
        let mut to_cancel = Vec::new();
        let mut to_pause_idle = Vec::new();
        {
            let running = lock(&self.running);
            let discarding = lock(&self.discarding);
            for task in members {
                if discarding.contains(&task.id) {
                    continue;
                }
                if running.contains_key(&task.id) {
                    to_cancel.push(task.id);
                } else if matches!(
                    task.status,
                    Status::Queued | Status::Waiting(crate::Ask::Page(_))
                ) {
                    to_pause_idle.push(task.id);
                }
            }
        }
        // 在单次 store 锁内先把排队项与已空闲让位的网页等待项全部改为 Paused，再取消全部运行/准备/开着内置网页的子任务，阻断 drain_queue 或 Preparing 定稿窗口偷跑
        for &tid in &to_pause_idle {
            if lock(&self.offers).remove(&tid).is_some() {
                self.events.send(Event::Stage {
                    id: tid,
                    stage: None,
                });
            }
            let ending = Ending::of(Status::Paused);
            let saved = self.save_in(&mut store, tid, &ending);
            self.announce_in(&mut store, tid, ending, None, Vec::new(), saved);
        }
        {
            let running = lock(&self.running);
            for &tid in &to_cancel {
                if let Some(r) = running.get(&tid) {
                    r.control.cancel();
                }
            }
        }
        Ok(to_pause_idle.len() + to_cancel.len())
    }

    fn resume_batch(self: &Arc<Self>, id: BatchId) -> Result<usize, Error> {
        let _entered = self.runtime.enter();
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let members = self.batch_member_tasks(&mut store, id)?;
        let mut count = 0;
        for task in members {
            if task.status == Status::Paused && self.plan(&task).actions.contains(&Action::Resume) {
                match self.resume_in(&mut store, task.id, Run::Resume, false) {
                    Ok(_) => count += 1,
                    Err(err @ (Error::Store(_) | Error::Closed)) => return Err(err),
                    Err(_) => {}
                }
            }
        }
        Ok(count)
    }

    fn move_batch_to_front(self: &Arc<Self>, id: BatchId) -> Result<usize, Error> {
        let queued_ids: Vec<TaskId> = {
            let mut store = lock(&self.store);
            self.batch_member_tasks(&mut store, id)?
                .into_iter()
                .filter(|t| t.status == Status::Queued)
                .map(|t| t.id)
                .collect()
        };
        if queued_ids.is_empty() {
            return Ok(0);
        }
        let count = queued_ids.len();
        Handle {
            shared: self.clone(),
        }
        .move_to_front(&queued_ids)?;
        Ok(count)
    }

    fn failed_members(
        &self,
        store: &mut store::Store,
        id: BatchId,
        kind: Option<FailureKind>,
        ids: Option<&[TaskId]>,
    ) -> Result<Vec<Task>, Error> {
        let selected = ids.map(|ids| ids.iter().copied().collect::<HashSet<_>>());
        let mut members = self.batch_member_tasks(store, id)?;
        members.retain(|task| {
            let Status::Failed(failure) = &task.status else {
                return false;
            };
            selected.as_ref().is_none_or(|ids| ids.contains(&task.id))
                && kind.is_none_or(|kind| failure.kind == kind)
        });
        Ok(members)
    }

    fn retry_batch_failed(
        self: &Arc<Self>,
        id: BatchId,
        only_kind: Option<FailureKind>,
        ids: Option<&[TaskId]>,
    ) -> Result<usize, Error> {
        self.resume_failed_members(id, only_kind, ids, Action::Resume, Run::Resume)
    }

    fn reinstall_batch_failed_plugins(
        self: &Arc<Self>,
        id: BatchId,
        ids: Option<&[TaskId]>,
    ) -> Result<usize, Error> {
        self.resume_failed_members(
            id,
            Some(FailureKind::Plugin),
            ids,
            Action::InstallPlugin,
            Run::InstallPlugin,
        )
    }

    fn resume_failed_members(
        self: &Arc<Self>,
        id: BatchId,
        kind: Option<FailureKind>,
        ids: Option<&[TaskId]>,
        action: Action,
        run: Run,
    ) -> Result<usize, Error> {
        let _entered = self.runtime.enter();
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let members = self.failed_members(&mut store, id, kind, ids)?;
        let mut count = 0;
        for task in members {
            if kind.is_none() && !matches!(&task.status, Status::Failed(f) if f.kind.retry_helps())
            {
                continue;
            }
            if !self.plan(&task).actions.contains(&action) {
                continue;
            }
            self.resume_in(&mut store, task.id, run, false)?;
            count += 1;
        }
        Ok(count)
    }

    fn apply_curl_to_batch_failed(
        self: &Arc<Self>,
        id: BatchId,
        curl_text: &str,
        kind: Option<FailureKind>,
        ids: Option<&[TaskId]>,
    ) -> Result<usize, Error> {
        let request = curl::parse(curl_text).map_err(intake::InputError::Curl)?;
        for (name, value) in &request.headers {
            super::check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        let _entered = self.runtime.enter();
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let members = self.failed_members(&mut store, id, kind, ids)?;
        let mut targets: Vec<(TaskId, Vec<(String, String)>)> = Vec::new();
        {
            let running = lock(&self.running);
            let discarding = lock(&self.discarding);
            for task in members {
                if !matches!(&task.status, Status::Failed(f) if f.kind.headers_likely_missing())
                    || task.spec.web().is_some_and(crate::WebSpec::page_tracks)
                    || request.check_target(&task.spec.url).is_err()
                    || running.contains_key(&task.id)
                    || discarding.contains(&task.id)
                    || intake::torrent_source(&task.spec.url)
                    || matches!(
                        task.spec.kind,
                        crate::Kind::Torrent(_) | crate::Kind::Cloud(_)
                    )
                {
                    continue;
                }
                let merged_headers = if matches!(task.spec.kind, crate::Kind::Web(_)) {
                    let cookies_only: Vec<(String, String)> = request
                        .headers
                        .iter()
                        .filter(|(k, _)| k.eq_ignore_ascii_case("cookie"))
                        .cloned()
                        .collect();
                    if cookies_only.is_empty() {
                        continue;
                    }
                    super::web_task::check_headers(&cookies_only)?;
                    cookies_only
                } else {
                    let mut merged = self.persistent_base_headers(task.id, &task.spec.headers);
                    for (name, value) in &request.headers {
                        if let Some((_, existing)) = merged
                            .iter_mut()
                            .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        {
                            existing.clone_from(value);
                        } else {
                            merged.push((name.clone(), value.clone()));
                        }
                    }
                    merged
                };
                targets.push((task.id, merged_headers));
            }
        }
        if targets.is_empty() {
            return Err(crate::BatchError::NoMatchingCurlTarget.into());
        }
        let request_has_cookie = request
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("cookie"));
        let mut updated = Vec::with_capacity(targets.len());
        {
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            for (tid, merged_headers) in &targets {
                self.persist_headers_respecting_ephemeral(&tx, *tid, merged_headers.clone())?;
                if let Some(t) = store::get(&tx, *tid)? {
                    updated.push(t);
                }
            }
            self.commit(tx, applied)?;
        }
        if request_has_cookie {
            for (tid, _) in &targets {
                self.remove_extension_cookies(*tid);
            }
        }
        for t in updated {
            self.events.send(Event::Changed { task: Box::new(t) });
        }
        let mut resumed = 0;
        for (tid, _) in targets {
            self.resume_in(&mut store, tid, Run::Resume, false)?;
            resumed += 1;
        }
        Ok(resumed)
    }

    async fn discard_batch_failed_group(
        self: &Arc<Self>,
        id: BatchId,
        kind: FailureKind,
        ids: Option<Vec<TaskId>>,
    ) -> Result<usize, Error> {
        let target_ids: Vec<TaskId> = {
            let mut store = lock(&self.store);
            self.failed_members(&mut store, id, Some(kind), ids.as_deref())?
                .into_iter()
                .map(|t| t.id)
                .collect()
        };
        let handle = Handle {
            shared: self.clone(),
        };
        let mut removed = 0;
        let mut first_err: Option<Error> = None;
        for tid in target_ids {
            // 清理前一个任务期间，后续任务可能已恢复。复查与登记放弃必须共用一次存储锁。
            let job = {
                let mut store = lock(&self.store);
                let task = match self.task_in(&mut store, tid) {
                    Ok(t) => t,
                    Err(Error::NotFound(_)) => continue,
                    Err(err) => {
                        first_err.get_or_insert(err);
                        continue;
                    }
                };
                if task.batch_id != Some(id)
                    || !matches!(&task.status, Status::Failed(f) if f.kind == kind)
                    || lock(&self.running).contains_key(&tid)
                {
                    continue;
                }
                handle.discard_in(tid, &mut store)
            };
            match job.await.expect("放弃任务协程不会 panic") {
                Ok(_) => removed += 1,
                Err(Error::NotFound(_)) => {}
                Err(err) => {
                    first_err.get_or_insert(err);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(removed)
    }

    fn delete_preview(&self, id: BatchId) -> Result<bool, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let batch = batch_store::get_batch(&tx, id)?.ok_or(Error::BatchNotFound(id))?;
        if batch.phase != BatchPhase::Previewing {
            return Ok(false);
        }
        let item_ids: Vec<BatchItemId> = batch.items.iter().map(|i| i.id).collect();
        batch_store::delete_batch(&tx, id)?;
        self.commit(tx, applied)?;
        self.cancel_batch_prober(id);
        self.clear_batch_ephemeral(id, &item_ids);
        self.events.send(Event::BatchRemoved { id });
        Ok(true)
    }

    async fn discard_batch(self: &Arc<Self>, id: BatchId) -> Result<Vec<Leftover>, Error> {
        if self.delete_preview(id)? {
            return Ok(Vec::new());
        }

        // 先暂停本批排队与运行中的子任务（先停排队再停运行，阻断 drain_queue 在放弃中途拉起同批后续排队项）
        self.pause_batch(id)?;

        let member_ids: Vec<TaskId> = {
            let mut store = lock(&self.store);
            self.batch_member_tasks(&mut store, id)?
                .into_iter()
                .map(|t| t.id)
                .collect()
        };
        let handle = Handle {
            shared: self.clone(),
        };
        let mut leftovers = Vec::new();
        let mut first_err: Option<Error> = None;
        for tid in member_ids {
            // 逐个在清理时刻重新读取叠加 unsaved 后的最新状态，绝不按旧快照对刚转入 Status::Done 的任务执行物理删除
            let task = match self.task(tid) {
                Ok(t) => t,
                Err(Error::NotFound(_)) => continue,
                Err(err) => {
                    first_err.get_or_insert(err);
                    continue;
                }
            };
            let forget_only =
                task.status == Status::Done || self.plan(&task).actions.contains(&Action::Forget);
            if forget_only {
                match handle.forget(tid).await.expect("移除任务协程不会 panic") {
                    Ok(()) | Err(Error::NotFound(_)) => {}
                    Err(err) => {
                        first_err.get_or_insert(err);
                    }
                }
            } else {
                match handle.discard(tid).await.expect("放弃任务协程不会 panic") {
                    Ok(left) => leftovers.extend(left),
                    Err(Error::NotFound(_)) => {}
                    Err(err) => {
                        first_err.get_or_insert(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }

        // 若该 Active 批次原本已无残留子任务（如子任务此前已被清空），兜底清理空批次并发出 BatchRemoved
        let mut store = lock(&self.store);
        let emptied = self.write_in(&mut store, |tx| {
            let Some(_batch) = batch_store::get_batch(tx, id)? else {
                return Ok(false);
            };
            let remaining: i64 = tx.query_row(
                "SELECT COUNT(*) FROM task WHERE batch_id = ?1",
                [id.0],
                |row| row.get(0),
            )?;
            if remaining == 0 {
                batch_store::delete_batch(tx, id)?;
                Ok(true)
            } else {
                Ok(false)
            }
        })?;
        if emptied {
            self.events.send(Event::BatchRemoved { id });
        }
        Ok(leftovers)
    }
}

fn probe_storage_error(error: Error) -> (BatchMediaKind, BatchProbeState, BatchProbeMeta) {
    (
        BatchMediaKind::Unknown,
        BatchProbeState::NeedsAttention {
            attention: BatchAttention::Transient {
                detail: error.to_string(),
            },
        },
        BatchProbeMeta::default(),
    )
}

/// 当视频选轨相关的批次偏好或单条覆盖变更时，清空已过期的选轨元数据与旧轨道大小并重新置为 `Probing`。
fn invalidate_item_video_probe(item: &mut BatchItem) {
    item.probe_state = BatchProbeState::Probing;
    item.meta.selected_video_key = None;
    item.meta.resolution = None;
    item.meta.extension = None;
    item.meta.size = None;
    item.meta.exact_size = false;
}
