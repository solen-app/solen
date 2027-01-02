//! 过期下载任务的三种换源方式、复用本地已下进度前的多重身份核对，以及无法确认时的另存重下与内置网页重新取址。

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use hs_m3u8_core::hls::Preference;
use hs_m3u8_core::remux::Streams;
use hs_m3u8_core::{
    CancellationToken, Error as CoreError, FileInfo, HttpErrorKind, Proxy, Resource, Saved, Source,
    Url, WorkDirProblem, check_option_header,
};
use solen_plugin::{
    AccountReason, ClaimDecision, Live, PluginError, Protocol, ResolveOutput, ResolveRequest,
    Runner, SessionScope,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::in_page::within_cookie_timeout;
use super::prepare::{
    AddMeta, Asked, Flow, LoginAnswer, Offer, Step, Stop, merge_redirect_headers, offered,
};
use super::resolve::proxy_url_for;
use super::web_task::{self, lanes};
use super::{Control, Ending, Event, Handle, Run, Shared, lock};
use crate::file::{self, RangeCheck};
use crate::intake::Intake;
use crate::page::{MIN_AUTO_ADOPT_FILE_BYTES, PageEvent, document_headers, headers_for};
use crate::web::{Container, Route, route};
use crate::{
    AccountWait, AccountWaitTarget, Ask, Error, Expected, Failure, FailureKind, FileSpec, HlsSpec,
    Kind, Language, OutputKind, OutputSpec, Status, Task, TaskId, WebSpec, curl, naming,
    special_link, store,
};

/// 换源输入方式（对应稿 R2 的三种换源入口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceInput {
    /// 从任务记录的来源网页重新取址（受已启用插件认领时调插件解析，否则在内置网页中打开 `source_page`）
    FromSourcePage,
    /// 交给认领该任务来源的插件重新解析
    ReResolvePlugin,
    /// 粘贴的新链接、专用链接（`thunder://` 等）或单行/多行 cURL 命令
    Pasted(String),
}

/// 换源身份核对发现的具体差异项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MismatchItem {
    /// 新地址返回了 HTML 登录页/错误页而非原文件或媒体清单
    HtmlPage { for_playlist: bool },
    /// 原任务为单文件，但新地址返回了流媒体播放列表
    NotAFile,
    /// 本地已有已下载字节，但新地址不支持 HTTP Range 断点续传
    NoRanges,
    /// 总字节大小与原任务不一致
    SizeChanged { expected: u64, actual: Option<u64> },
    /// 强 ETag 不一致
    EtagChanged { expected: String, actual: String },
    /// Last-Modified 不一致
    LastModifiedChanged { expected: String, actual: String },
    /// 已下载的文件区间或流媒体分片与新来源不一致
    PrefixMismatch,
    /// 流媒体点播/直播形态不一致
    LiveMismatch {
        expected_live: bool,
        actual_live: bool,
    },
    /// 找不到原先锁定的音视频轨道或画质格式
    TrackMissing,
    /// 流媒体轨道结构或分片计划与已下进度不一致
    PlanMismatch,
    /// 插件解析出的站点或视频编号发生变化
    VideoIdentityChanged { expected: String, actual: String },
}

impl MismatchItem {
    fn from_ranges(check: RangeCheck) -> Option<Self> {
        match check {
            RangeCheck::Verified(_) => None,
            RangeCheck::Changed => Some(Self::PrefixMismatch),
            RangeCheck::NoRanges => Some(Self::NoRanges),
            RangeCheck::Html => Some(Self::HtmlPage {
                for_playlist: false,
            }),
            RangeCheck::SizeChanged { expected, actual } => {
                Some(Self::SizeChanged { expected, actual })
            }
        }
    }

    /// 稳定的机器可读差异代码（供控制协议与测试断言）。
    pub fn code(&self) -> &'static str {
        match self {
            MismatchItem::HtmlPage { .. } => "html-page",
            MismatchItem::NotAFile => "not-a-file",
            MismatchItem::NoRanges => "no-ranges",
            MismatchItem::SizeChanged { .. } => "size-changed",
            MismatchItem::EtagChanged { .. } => "etag-changed",
            MismatchItem::LastModifiedChanged { .. } => "last-modified-changed",
            MismatchItem::PrefixMismatch => "prefix-mismatch",
            MismatchItem::LiveMismatch { .. } => "live-mismatch",
            MismatchItem::TrackMissing => "track-missing",
            MismatchItem::PlanMismatch => "plan-mismatch",
            MismatchItem::VideoIdentityChanged { .. } => "video-identity-changed",
        }
    }

    /// 面向界面与控制协议的简繁英三语差异说明。
    pub fn text(&self, lang: Language) -> String {
        match self {
            MismatchItem::HtmlPage {
                for_playlist: false,
            } => match lang {
                Language::Hans => "新地址返回了网页而非文件".to_owned(),
                Language::Hant => "新位址傳回了網頁而非檔案".to_owned(),
                Language::English => {
                    "The new link returned a web page instead of a file".to_owned()
                }
            },
            MismatchItem::HtmlPage { for_playlist: true } => match lang {
                Language::Hans => "新地址返回了网页而非媒体清单".to_owned(),
                Language::Hant => "新位址傳回了網頁而非媒體清單".to_owned(),
                Language::English => {
                    "The new link returned a web page instead of a media playlist".to_owned()
                }
            },
            MismatchItem::NotAFile => match lang {
                Language::Hans => "新地址返回了流媒体清单而非文件".to_owned(),
                Language::Hant => "新位址傳回了串流清單而非檔案".to_owned(),
                Language::English => {
                    "The new link returned a media playlist instead of a file".to_owned()
                }
            },
            MismatchItem::NoRanges => match lang {
                Language::Hans => "新地址不支持断点续传（Range）".to_owned(),
                Language::Hant => "新位址不支援斷點續傳（Range）".to_owned(),
                Language::English => "The new link does not support byte-range resume".to_owned(),
            },
            MismatchItem::SizeChanged { expected, actual } => {
                let exp = format_bytes(*expected);
                let act = actual.map_or_else(
                    || match lang {
                        Language::Hans => "未知大小".to_owned(),
                        Language::Hant => "未知大小".to_owned(),
                        Language::English => "unknown size".to_owned(),
                    },
                    format_bytes,
                );
                match lang {
                    Language::Hans => format!("大小不同：{exp} → {act}"),
                    Language::Hant => format!("大小不同：{exp} → {act}"),
                    Language::English => format!("Size differs: {exp} → {act}"),
                }
            }
            MismatchItem::EtagChanged { expected, actual } => match lang {
                Language::Hans => format!("ETag 不同：{expected} → {actual}"),
                Language::Hant => format!("ETag 不同：{expected} → {actual}"),
                Language::English => format!("ETag differs: {expected} → {actual}"),
            },
            MismatchItem::LastModifiedChanged { expected, actual } => match lang {
                Language::Hans => format!("修改时间不同：{expected} → {actual}"),
                Language::Hant => format!("修改時間不同：{expected} → {actual}"),
                Language::English => format!("Last-Modified differs: {expected} → {actual}"),
            },
            MismatchItem::PrefixMismatch => match lang {
                Language::Hans => "已下载部分与新来源不一致".to_owned(),
                Language::Hant => "已下載部分與新來源不一致".to_owned(),
                Language::English => "The downloaded data does not match the new source".to_owned(),
            },
            MismatchItem::LiveMismatch {
                expected_live,
                actual_live,
            } => {
                let kind_name = |live: bool| match (lang, live) {
                    (Language::Hans, true) => "直播",
                    (Language::Hans, false) => "点播",
                    (Language::Hant, true) => "直播",
                    (Language::Hant, false) => "點播",
                    (Language::English, true) => "live stream",
                    (Language::English, false) => "on-demand stream",
                };
                let (exp, act) = (kind_name(*expected_live), kind_name(*actual_live));
                match lang {
                    Language::Hans => format!("媒体形态不同：{exp} → {act}"),
                    Language::Hant => format!("媒體形態不同：{exp} → {act}"),
                    Language::English => format!("Stream type differs: {exp} → {act}"),
                }
            }
            MismatchItem::TrackMissing => match lang {
                Language::Hans => "找不到原先所选的轨道".to_owned(),
                Language::Hant => "找不到原先所選的軌道".to_owned(),
                Language::English => "Previously selected track is not available".to_owned(),
            },
            MismatchItem::PlanMismatch => match lang {
                Language::Hans => "分片计划与已下载进度不一致".to_owned(),
                Language::Hant => "分片計畫與已下載進度不一致".to_owned(),
                Language::English => "Segment plan does not match downloaded progress".to_owned(),
            },
            MismatchItem::VideoIdentityChanged { expected, actual } => match lang {
                Language::Hans => format!("视频编号不同：{expected} → {actual}"),
                Language::Hant => format!("影片編號不同：{expected} → {actual}"),
                Language::English => format!("Video identity differs: {expected} → {actual}"),
            },
        }
    }
}

/// 换源身份核对未通过时的快照（原任务已下数据完整保留，不作任何改动）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconfirmedSource {
    pub reasons: Vec<MismatchItem>,
    pub downloaded_bytes: u64,
    pub suggested_save_as: String,
}

/// [`Handle::replace_source`] 的执行结论。
#[derive(Debug, Clone, PartialEq)]
pub enum ReplaceOutcome {
    /// 身份核对一致（或因绑定插件账号失效转入账号授权等待态）：返回最新任务快照
    Resumed(Box<Task>),
    /// 无法确认与已下载部分是同一份内容：原任务保持不动，返回具体差异供用户决定另存重下或换一个地址
    Unconfirmed(UnconfirmedSource),
    /// 已打开内置网页等待从来源页捕获新地址或登录
    OpeningPage,
}

#[derive(Debug, Clone)]
pub(super) struct UnconfirmedRecord {
    pub info: UnconfirmedSource,
    pub chunk_size: Option<NonZeroU64>,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub is_ephemeral: bool,
}

struct RedownloadGuard {
    id: TaskId,
    shared: Arc<Shared>,
}

impl Drop for RedownloadGuard {
    fn drop(&mut self) {
        lock(&self.shared.redownloading).remove(&self.id);
    }
}

/// 「重新下载 · 另存」与通用重下共享的新建任务重名处理模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RedownloadDuplicate {
    /// 遵循全局 `on_duplicate` 设置
    FollowSetting,
    /// 强制自动编号另存（换源核对不符时的「重新下载 · 另存」）
    ForceAutoNumber,
    /// 重名时强制停在重名询问舞台（已完成且成品仍在磁盘时的「重新下载」）
    ForceAsk,
}

/// 重新下载新建任务时继承原任务的文件名/标题、输出形态、裁切区间与纯音频偏好。
#[derive(Debug, Clone)]
pub(super) struct RedownloadPreset {
    pub custom_name: String,
    pub chunk_size: Option<NonZeroU64>,
    pub hls_mode: Option<(OutputKind, bool, Option<crate::ClipRange>)>,
    pub web_mode: Option<(bool, Container)>,
    pub duplicate: RedownloadDuplicate,
    /// 强制在首次探测完成后停在选轨/确认舞台（用于裁切越界或计划变更后的「调整裁切并重试」）。
    pub force_confirm: bool,
}

impl RedownloadPreset {
    pub(super) fn from_task(
        task: &Task,
        primary: Option<&Path>,
        chunk_size_override: Option<NonZeroU64>,
        duplicate: RedownloadDuplicate,
    ) -> (Self, Option<String>) {
        let file_name_str = primary
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let suggested_filename = matches!(task.spec.kind, Kind::File(_))
            .then(|| file_name_str.clone())
            .flatten();
        let preset = match &task.spec.kind {
            Kind::File(file) => RedownloadPreset {
                chunk_size: chunk_size_override.or(file.chunk_size),
                custom_name: file_name_str.unwrap_or_else(|| task.spec.title.clone()),
                hls_mode: None,
                web_mode: None,
                duplicate,
                force_confirm: false,
            },
            Kind::Hls(hls) => RedownloadPreset {
                chunk_size: None,
                custom_name: task.spec.title.clone(),
                hls_mode: Some((output_kind_of(&hls.output), hls.audio_only, hls.clip)),
                web_mode: None,
                duplicate,
                force_confirm: false,
            },
            Kind::Web(web) => RedownloadPreset {
                chunk_size: None,
                custom_name: task.spec.title.clone(),
                hls_mode: None,
                web_mode: Some((web.video.is_none(), web.container)),
                duplicate,
                force_confirm: false,
            },
            Kind::Pending(_) | Kind::FlvLive(_) | Kind::Torrent(_) | Kind::Cloud(_) => {
                RedownloadPreset {
                    chunk_size: None,
                    custom_name: task.spec.title.clone(),
                    hls_mode: None,
                    web_mode: None,
                    duplicate,
                    force_confirm: false,
                }
            }
        };
        (preset, suggested_filename)
    }
}

/// 任一路恢复失败仍继续恢复其余分轨，同时保留导致回滚的原始错误。
fn rollback_jobs(error: Error, jobs: impl IntoIterator<Item = (PathBuf, Vec<u8>)>) -> Error {
    let errors: Vec<_> = jobs
        .into_iter()
        .filter_map(|(dir, bytes)| file::restore_file_workdir_job(&dir, &bytes).err())
        .collect();
    if errors.is_empty() {
        error
    } else {
        Error::Corrupt(format!("{error}。恢复换源记录失败：{}", errors.join("、")))
    }
}

/// 待核对的候选来源。
struct Candidate {
    url: Url,
    headers: Vec<(String, String)>,
    /// 请求头是否已完整指定（例如来自 cURL 命令或内置网页捕获），不再叠加旧请求头
    headers_complete: bool,
    /// 用户是否显式要求全量逐字节复核已落盘区间
    strict_full: bool,
}

struct DirectVerify {
    chunk_size: Option<NonZeroU64>,
    url: Url,
    headers: Vec<(String, String)>,
    is_ephemeral: bool,
    strict_full: bool,
}

struct WebVerifyInput<'a> {
    flow: Flow,
    task: &'a Task,
    web: &'a WebSpec,
    media: &'a solen_plugin::Media,
    runner: &'a Arc<Runner>,
    account_id: Option<&'a str>,
    candidate_page_url: Url,
    cookie_headers: Vec<(String, String)>,
    is_ephemeral: bool,
    strict_full: bool,
    proxy: &'a Proxy,
}

enum PluginResolveOutcome {
    Resolved {
        output: ResolveOutput,
        runner: Arc<Runner>,
        account_id: Option<String>,
    },
    AccountWait(AccountWait),
}

impl Handle {
    /// 为停止态（过期失败或暂停）的可换源任务替换下载来源，在复用本地进度前执行多重身份核对。
    pub fn replace_source(
        &self,
        id: TaskId,
        input: ReplaceInput,
    ) -> JoinHandle<Result<ReplaceOutcome, Error>> {
        self.replace_source_with_options(id, input, false)
    }

    /// 同 [`Handle::replace_source`]，当 `strict_full` 为 `true` 时对已下载区间执行全量逐字节核对而非抽样。
    pub fn replace_source_with_options(
        &self,
        id: TaskId,
        input: ReplaceInput,
        strict_full: bool,
    ) -> JoinHandle<Result<ReplaceOutcome, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.replace_source(id, input, strict_full).await })
    }

    /// 对换源核对未通过（[`UnconfirmedSource`]）的任务选择「重新下载 · 另存」：
    /// 保持原任务及其全部已下载字节不动，在同一保存目录下自动编号另存为新任务并开始下载。
    pub fn redownload_unconfirmed(&self, id: TaskId, at: i64) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.redownload_unconfirmed(id, at).await })
    }

    /// 重新下载已定稿的已完成、失败或已暂停任务：
    /// - 已完成且成品仍在磁盘：绝不删除旧成品文件（非 BT 保留原任务，BT 仅移除旧记录以释放唯一 `info_hash` 约束），
    ///   新建任务并触发重名询问舞台供用户选择另存、覆盖或改名；
    /// - 已完成但成品已丢失：移除空壳完成记录后在原路径重新下载；
    /// - 失败或已暂停：先安全放弃清理原未完成任务与坏分片，再以完整继承的上下文从头新建任务。
    pub fn redownload(&self, id: TaskId, at: i64) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.redownload_with_mode(id, at, false).await })
    }

    /// 重新配置并重新下载（用于时间段裁切越界、直播误设裁切或播放列表计划变更）：
    /// 安全清理失败旧任务并重新探测，强制停在统一选轨舞台供用户修改时间段或轨道参数。
    pub fn reconfigure_redownload(&self, id: TaskId, at: i64) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.redownload_with_mode(id, at, true).await })
    }

    /// 清除任务的未确认换源记录（对应「换一个地址」），原任务与已下数据不变。
    pub fn dismiss_unconfirmed(&self, id: TaskId) -> Result<(), Error> {
        self.shared.dismiss_unconfirmed(id)
    }

    /// 查询任务当前是否有未确认的换源结果。
    pub fn unconfirmed_source(&self, id: TaskId) -> Option<UnconfirmedSource> {
        self.shared.unconfirmed_of(id)
    }

    /// 查询任务是否可由某个已安装并启用的插件重新解析：返回 `(插件编号, 显示名, 多语言显示名)`。
    pub fn replaceable_plugin(
        &self,
        id: TaskId,
    ) -> Result<Option<(String, String, solen_plugin::Translations)>, Error> {
        let task = self.shared.task(id)?;
        Ok(self.shared.replaceable_plugin_of(&task))
    }
}

fn output_kind_of(spec: &OutputSpec) -> OutputKind {
    match spec {
        OutputSpec::Mp4(_) => OutputKind::Mp4,
        OutputSpec::Matroska(_) => OutputKind::Matroska,
        OutputSpec::Hls(_) => OutputKind::Hls,
        OutputSpec::Both { .. } => OutputKind::Both,
    }
}

struct PluginReplaceQuery<'a> {
    plugin_id: &'a str,
    page_url: &'a Url,
    cookie_headers: &'a [(String, String)],
    expected_id: Option<String>,
    proxy: &'a Proxy,
}

impl Shared {
    pub(super) fn unconfirmed_of(&self, id: TaskId) -> Option<UnconfirmedSource> {
        lock(&self.unconfirmed_sources)
            .get(&id)
            .map(|r| r.info.clone())
    }

    pub(super) fn replaceable_plugin_of(
        &self,
        task: &Task,
    ) -> Option<(String, String, solen_plugin::Translations)> {
        if !is_replaceable_spec(&task.spec, task.work_dir.as_deref()) {
            return None;
        }
        let plugin_id = match &task.spec.kind {
            Kind::Web(web) => {
                self.plugins.runner(&web.plugin)?;
                web.plugin.clone()
            }
            Kind::File(_) | Kind::Hls(_) => {
                let claims = self.plugins.claims();
                let target = task.spec.openable_source_page().unwrap_or(&task.spec.url);
                match claims.lookup_sync(target) {
                    Ok(ClaimDecision::Plugin(id)) if self.plugins.runner(&id).is_some() => id,
                    _ => return None,
                }
            }
            Kind::Pending(_) | Kind::FlvLive(_) | Kind::Torrent(_) | Kind::Cloud(_) => return None,
        };
        let (name, name_i18n) = self.plugins.name(&plugin_id);
        Some((plugin_id, name, name_i18n))
    }

    pub(super) fn dismiss_unconfirmed(&self, id: TaskId) -> Result<(), Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        drop(tx);
        let removed = lock(&self.unconfirmed_sources).remove(&id).is_some();
        if removed {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        Ok(())
    }

    pub(super) async fn redownload_unconfirmed(
        self: &Arc<Self>,
        id: TaskId,
        at: i64,
    ) -> Result<Task, Error> {
        let (task, record, inherited_account) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let current = self.task_in(&mut store, id)?;
            let record = lock(&self.unconfirmed_sources)
                .remove(&id)
                .ok_or_else(|| Error::InvalidInput(format!("{id}没有待另存重下的未确认地址")))?;
            let inherited = if let (Kind::Web(web), Some(bound)) =
                (&current.spec.kind, current.plugin_account.as_ref())
            {
                let tx = store.transaction()?;
                let alive = store::plugin_accounts(&tx, &web.plugin)?
                    .iter()
                    .any(|a| &a.account_id == bound);
                alive.then(|| (web.plugin.clone(), bound.clone()))
            } else {
                None
            };
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
            (current, record, inherited)
        };

        let primary = task
            .spec
            .outputs()
            .into_iter()
            .next()
            .ok_or_else(|| Error::InvalidInput(format!("{id}没有输出路径")))?;
        let folder = primary
            .parent()
            .ok_or_else(|| Error::InvalidInput(format!("{id}输出路径缺少父目录")))?
            .to_path_buf();
        let (preset, suggested_filename) = RedownloadPreset::from_task(
            &task,
            Some(primary),
            record.chunk_size,
            RedownloadDuplicate::ForceAutoNumber,
        );

        let intake = Intake {
            url: record.url,
            headers: record.headers,
            post_body: None,
            folder,
        };
        self.add_internal(
            intake,
            at,
            AddMeta {
                expires_at: None,
                auto_categorize: false,
                source_page: task.spec.openable_source_page().cloned(),
                source_browser: task.spec.source_browser,
                suggested_filename,
                incognito: record.is_ephemeral,
                proxy: task.proxy,
                speed_limit: None,
                start_paused: false,
                plugin_account: inherited_account,
                expected_checksum: None,
                redownload_preset: Some(preset),
                postprocess: None,
                scoped_cookies: Vec::new(),
            },
        )
        .await
    }

    pub(super) async fn redownload_with_mode(
        self: &Arc<Self>,
        id: TaskId,
        at: i64,
        force_confirm: bool,
    ) -> Result<Task, Error> {
        let (
            _redownload_guard,
            task,
            headers,
            is_ephemeral,
            inherited_account,
            folder,
            outputs,
            proxy,
        ) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            if lock(&self.running).contains_key(&id) {
                return Err(Error::Running(id));
            }
            if lock(&self.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            if !task.can_redownload() {
                return Err(Error::InvalidInput(format!(
                    "{id}当前状态或类型不支持重新下载"
                )));
            }
            if task.spec.url.scheme() == "ed2k" {
                self.resolve_ready_cloud_plugin_in(
                    &tx,
                    None,
                    None,
                    solen_plugin::CloudScheme::Ed2k,
                )?;
            }
            let is_ephemeral = self.is_ephemeral(id);
            let is_bt_like = matches!(task.spec.kind, Kind::Torrent(_) | Kind::Cloud(_));
            let headers = if is_bt_like {
                Vec::new()
            } else {
                self.persistent_base_headers(id, &task.spec.headers)
            };
            for (name, value) in &headers {
                check_option_header(name, value).map_err(Error::InvalidInput)?;
            }
            let inherited_account = if let (Kind::Web(web), Some(bound)) =
                (&task.spec.kind, task.plugin_account.as_ref())
            {
                let alive = store::plugin_accounts(&tx, &web.plugin)?
                    .iter()
                    .any(|a| &a.account_id == bound);
                alive.then(|| (web.plugin.clone(), bound.clone()))
            } else {
                None
            };
            let outputs: Vec<PathBuf> = task
                .spec
                .outputs()
                .into_iter()
                .map(Path::to_path_buf)
                .collect();
            let folder = match outputs
                .first()
                .and_then(|p| p.parent())
                .map(Path::to_path_buf)
                .or_else(|| task.spec.cloud().map(|c| c.folder.clone()))
                .or_else(|| store::settings(&tx).ok().and_then(|s| s.folder))
            {
                Some(dir) => dir,
                None => {
                    return Err(Error::InvalidInput(format!("{id}没有可用的保存目录")));
                }
            };
            if !folder.is_absolute() {
                return Err(Error::RelativeFolder(folder));
            }
            let proxy = if is_bt_like {
                crate::TaskProxy::default()
            } else {
                if let Some(value) = &task.proxy.0 {
                    super::Setting::Proxy(value.clone()).check()?;
                }
                task.proxy.clone()
            };
            if !lock(&self.redownloading).insert(id) {
                return Err(Error::InvalidInput(format!("{id}正在重新下载")));
            }
            let guard = RedownloadGuard {
                id,
                shared: Arc::clone(self),
            };
            self.commit(tx, applied)?;
            (
                guard,
                task,
                headers,
                is_ephemeral,
                inherited_account,
                folder,
                outputs,
                proxy,
            )
        };

        let check_url = task.spec.url.clone();
        let check_torrent = task.spec.torrent().map(|t| t.info_hash.clone());
        let check_cloud = task.spec.cloud().is_some();
        let cloud_cache_path =
            check_cloud.then(|| super::cloud::cloud_torrent_cache_path(&self.data_dir, id));
        let check_title = task.spec.title.clone();
        let check_done = task.status == Status::Done;
        let check_outputs = outputs.clone();
        let (resolved_url, staged_cloud_torrent, outputs_exist) =
            tokio::task::spawn_blocking(move || {
                let (url, staged) = if check_url.scheme() == "file"
                    && let Some(info_hash) = check_torrent
                {
                    let valid_torrent_file = check_url
                        .to_file_path()
                        .ok()
                        .and_then(|p| std::fs::read(p).ok())
                        .and_then(|bytes| crate::torrent::torrent_from_file(&bytes).ok())
                        .and_then(|resume| crate::TorrentInfo::of(&resume).ok())
                        .is_some();
                    if valid_torrent_file {
                        (check_url, None)
                    } else if info_hash.len() == 40
                        && info_hash.bytes().all(|b| b.is_ascii_hexdigit())
                        && let Some(magnet) =
                            crate::task::magnet_fallback_url(&info_hash, &check_title)
                        && let Ok(parsed) = Url::parse(&magnet)
                    {
                        (parsed, None)
                    } else {
                        return Err(Error::InvalidInput(format!(
                            "{id}的原种子文件已失效且缺少有效的磁力信息哈希，无法重新下载"
                        )));
                    }
                } else if check_url.scheme() == "file" && check_cloud {
                    let orig_path = check_url.to_file_path().map_err(|()| {
                        Error::InvalidInput(format!("种子文件的地址不是本机的路径：{check_url}"))
                    })?;
                    match read_valid_cloud_redownload_torrent(&orig_path) {
                        Ok(_) => (check_url, None),
                        Err(orig_err) => {
                            let Some(cache_path) = cloud_cache_path.as_ref() else {
                                return Err(orig_err);
                            };
                            let Ok(bytes) = read_valid_cloud_redownload_torrent(cache_path) else {
                                return Err(orig_err);
                            };
                            static REDOWNLOAD_TORRENT_SEQ: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(1);
                            let seq = REDOWNLOAD_TORRENT_SEQ.fetch_add(1, Ordering::Relaxed);
                            let staged_dir = cache_path
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or_else(std::env::temp_dir);
                            std::fs::create_dir_all(&staged_dir).map_err(|cause| Error::Io {
                                action: crate::IoAction::Create,
                                path: staged_dir.clone(),
                                cause,
                            })?;
                            let staged_path = staged_dir.join(format!(
                                "redownload-task-{}-{}-{seq}.torrent",
                                id.0,
                                std::process::id()
                            ));
                            std::fs::write(&staged_path, &bytes).map_err(|cause| Error::Io {
                                action: crate::IoAction::Create,
                                path: staged_path.clone(),
                                cause,
                            })?;
                            let staged_url = Url::from_file_path(&staged_path).map_err(|()| {
                                let _ = std::fs::remove_file(&staged_path);
                                Error::InvalidInput("无法构造缓存种子文件的本地地址".to_owned())
                            })?;
                            (staged_url, Some(staged_path))
                        }
                    }
                } else {
                    (check_url, None)
                };
                let exist = check_done
                    && check_outputs
                        .iter()
                        .any(|p| std::fs::symlink_metadata(p).is_ok());
                Ok((url, staged, exist))
            })
            .await
            .expect("检查本地文件与种子有效性不会 panic")?;

        let cleanup_staged_on_err = |err: Error, staged: &Option<PathBuf>| {
            if let Some(path) = staged {
                let _ = std::fs::remove_file(path);
            }
            err
        };

        let duplicate = match &task.status {
            Status::Done => {
                if (!outputs_exist || task.spec.torrent().is_some())
                    && let Err(err) = self.forget_done_for_redownload(id).await
                {
                    return Err(cleanup_staged_on_err(err, &staged_cloud_torrent));
                }
                if outputs_exist {
                    RedownloadDuplicate::ForceAsk
                } else {
                    RedownloadDuplicate::FollowSetting
                }
            }
            Status::Failed(_) | Status::Paused => {
                if let Err(err) = self.discard_stopped_for_redownload(id).await {
                    return Err(cleanup_staged_on_err(err, &staged_cloud_torrent));
                }
                RedownloadDuplicate::FollowSetting
            }
            _ => unreachable!("can_redownload 已拦截非重下状态"),
        };

        let (mut preset, suggested_filename) = RedownloadPreset::from_task(
            &task,
            outputs.first().map(PathBuf::as_path),
            None,
            duplicate,
        );
        if force_confirm {
            preset.force_confirm = true;
            if let Some((_, _, clip_slot)) = &mut preset.hls_mode {
                *clip_slot = None;
            }
        }
        let intake = Intake {
            url: resolved_url,
            headers,
            post_body: None,
            folder,
        };
        self.add_internal(
            intake,
            at,
            AddMeta {
                expires_at: None,
                auto_categorize: false,
                source_page: task.spec.openable_source_page().cloned(),
                source_browser: task.spec.source_browser,
                suggested_filename,
                incognito: is_ephemeral,
                proxy,
                speed_limit: None,
                start_paused: false,
                plugin_account: inherited_account,
                expected_checksum: None,
                redownload_preset: Some(preset),
                postprocess: None,
                scoped_cookies: Vec::new(),
            },
        )
        .await
        .map_err(|err| cleanup_staged_on_err(err, &staged_cloud_torrent))
    }

    /// 调用方持有任务库锁。新地址提交成功后，才允许后续请求使用与它配套的私密请求头。
    fn write_replacement(
        &self,
        store: &mut store::Store,
        id: TaskId,
        headers: crate::browser::HeaderList,
        apply: impl FnOnce(&rusqlite::Transaction<'_>, &[(String, String)]) -> Result<(), Error>,
    ) -> Result<Task, Error> {
        let (persistent, ephemeral) = if self.is_ephemeral(id) {
            let (safe, secret) = crate::browser::split_sensitive_headers(&headers);
            (safe, Some(secret))
        } else {
            (headers, None)
        };
        let wrote_cookie = persistent
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        let updated = self.write_in(store, |tx| {
            self.stopped(tx, id)?;
            apply(tx, &persistent)?;
            store::get(tx, id)?.ok_or(Error::NotFound(id))
        })?;
        if let Some(secret) = ephemeral {
            lock(&self.scoped_cookies).remove(&id);
            lock(&self.ephemeral_headers).insert(id, secret);
        } else if wrote_cookie {
            self.remove_extension_cookies(id);
        } else {
            lock(&self.scoped_cookies).remove(&id);
            self.retain_extension_cookies_for_url(id, &updated.spec.url);
        }
        Ok(updated)
    }

    fn replacement_limit(&self, flow: &Flow) -> Result<Arc<solen_relay::SpeedLimit>, Error> {
        let running = lock(&self.running);
        let current = running
            .get(&flow.id)
            .filter(|r| r.serial == flow.guard.serial)
            .ok_or(Error::Core(CoreError::Cancelled))?;
        let Control::Replace { limit, .. } = &current.control else {
            unreachable!("换源流程只能持有本次换源的运行登记");
        };
        Ok(limit.clone())
    }

    pub(super) async fn replace_source(
        self: &Arc<Self>,
        id: TaskId,
        input: ReplaceInput,
        strict_full: bool,
    ) -> Result<ReplaceOutcome, Error> {
        let (flow, task, proxy, effective_headers, is_ephemeral) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let task = self.stopped(&tx, id)?;
            if !is_replaceable_spec(&task.spec, task.work_dir.as_deref()) {
                return Err(Error::InvalidInput(format!(
                    "{id}不支持换源续传（仅支持已定下且带任务目录的文件、点播流媒体与网页视频任务）"
                )));
            }
            let proxy = task.proxy.effective(store::settings(&tx)?.proxy);
            let effective = self.persistent_base_headers(id, &task.spec.headers);
            let ephemeral = self.is_ephemeral(id);
            self.commit(tx, applied)?;
            let cancel = CancellationToken::new();
            let guard = self.register_with(
                id,
                Control::Replace {
                    cancel: cancel.clone(),
                    limit: solen_relay::SpeedLimit::new(task.speed_limit),
                },
                None,
            );
            (
                Flow { id, cancel, guard },
                task,
                proxy,
                effective,
                ephemeral,
            )
        };

        match input {
            ReplaceInput::Pasted(raw) => {
                let mut candidate = parse_pasted_candidate(&raw)?;
                candidate.strict_full = strict_full;
                self.verify_and_apply_candidate(
                    flow,
                    &task,
                    candidate,
                    &effective_headers,
                    is_ephemeral,
                    &proxy,
                )
                .await
            }
            ReplaceInput::ReResolvePlugin => {
                let (plugin_id, _, _) = self
                    .replaceable_plugin_of(&task)
                    .ok_or_else(|| Error::InvalidInput(format!("{id}没有可用的认领插件")))?;
                let target_url = task
                    .spec
                    .openable_source_page()
                    .cloned()
                    .unwrap_or_else(|| task.spec.url.clone());
                self.replace_via_plugin(
                    flow,
                    &task,
                    &plugin_id,
                    DirectVerify {
                        chunk_size: None,
                        url: target_url,
                        headers: effective_headers,
                        is_ephemeral,
                        strict_full,
                    },
                    &proxy,
                )
                .await
            }
            ReplaceInput::FromSourcePage => {
                let source_page = task
                    .spec
                    .openable_source_page()
                    .cloned()
                    .ok_or_else(|| Error::InvalidInput(format!("{id}没有记录来源网页")))?;
                if let Some((plugin_id, _, _)) = self.replaceable_plugin_of(&task) {
                    return self
                        .replace_via_plugin(
                            flow,
                            &task,
                            &plugin_id,
                            DirectVerify {
                                chunk_size: None,
                                url: source_page,
                                headers: effective_headers,
                                is_ephemeral,
                                strict_full,
                            },
                            &proxy,
                        )
                        .await;
                }
                if is_ephemeral {
                    return Err(Error::InvalidInput(
                        "私密窗口任务不在内置网页中打开来源页，请直接粘贴新的下载链接或 curl 命令"
                            .to_owned(),
                    ));
                }
                self.open_source_page_refresh(flow, task, source_page, proxy)?;
                Ok(ReplaceOutcome::OpeningPage)
            }
        }
    }

    /// 换源场景下调用插件 `resolve`（对齐协议第 2 版账号绑定、退登账号宿主内存短路、`CollateralReset` 单次重试与 `AccountRequired` 等待态转换）。
    async fn resolve_plugin_for_replace(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        query: PluginReplaceQuery<'_>,
    ) -> Result<PluginResolveOutcome, Error> {
        let PluginReplaceQuery {
            plugin_id,
            page_url,
            cookie_headers,
            expected_id,
            proxy,
        } = query;
        let mut runner = self
            .plugins
            .runner(plugin_id)
            .ok_or_else(|| Error::InvalidInput(self.plugins.unavailable_reason(plugin_id)))?;
        if matches!(task.spec.kind, Kind::Web(_)) {
            tokio::select! {
                () = flow.cancel.cancelled() => return Err(Error::Core(CoreError::Cancelled)),
                () = runner.wait_task_settled(task.id.0) => {}
            }
        }
        let is_web_task = matches!(task.spec.kind, Kind::Web(_));
        let is_account_scoped = runner
            .plugin()
            .manifest
            .session
            .as_ref()
            .is_some_and(|s| s.scope == Some(SessionScope::Account));

        let attempt_account = {
            let mut store = lock(&self.store);
            let tx = store.transaction()?;
            if is_web_task && let Some(ref bound) = task.plugin_account {
                let exists = store::plugin_accounts(&tx, plugin_id)?
                    .iter()
                    .any(|a| &a.account_id == bound);
                if !exists {
                    // 宿主内存直接短路转入 AccountRequired，严禁调用 runner.resolve 在磁盘复活孤儿账号目录与进程
                    return Ok(PluginResolveOutcome::AccountWait(AccountWait {
                        plugin: plugin_id.to_owned(),
                        reason: AccountReason::Expired,
                        target: AccountWaitTarget::Specific(bound.clone()),
                        message: String::new(),
                        prompt: Some(crate::AccountWaitPrompt::BoundAccountLoggedOut),
                    }));
                }
                Some(bound.clone())
            } else if is_account_scoped {
                store::default_active_plugin_account(&tx, plugin_id)?
            } else {
                None
            }
        };

        self.plugins
            .ensure_runtimes()
            .await
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let proxy_url =
            proxy_url_for(proxy, page_url).map_err(|e| Error::InvalidInput(e.to_string()))?;
        let req = ResolveRequest {
            url: page_url.clone(),
            cookies: self.effective_plugin_cookies(Some(task.id), page_url, cookie_headers),
            expected_id,
            account_id: attempt_account.clone(),
        };

        let check = |runner: &solen_plugin::Runner| {
            super::resolve::check_route(runner, task.proxy.0.is_some())
                .map_err(|e| Error::InvalidInput(e.to_string()))
        };
        check(&runner)?;
        let first = runner.resolve(&req, proxy_url.as_ref(), &flow.cancel).await;
        let resolved = match first {
            Err(PluginError::CollateralReset(_)) if !flow.cancel.is_cancelled() => {
                if let Some(refreshed) = self.plugins.runner(plugin_id) {
                    check(&refreshed)?;
                    runner = refreshed;
                }
                runner.resolve(&req, proxy_url.as_ref(), &flow.cancel).await
            }
            other => other,
        };

        match resolved {
            Ok(output) => Ok(PluginResolveOutcome::Resolved {
                output,
                runner,
                account_id: attempt_account,
            }),
            Err(PluginError::Cancelled) => Err(Error::Core(CoreError::Cancelled)),
            Err(_) if flow.cancel.is_cancelled() => Err(Error::Core(CoreError::Cancelled)),
            Err(PluginError::AccountRequired {
                reason: AccountReason::Forbidden,
                message,
                ..
            }) => Err(Error::InvalidInput(if message.trim().is_empty() {
                "当前登录账号无权访问此内容".to_owned()
            } else {
                message
            })),
            Err(PluginError::AccountRequired {
                reason,
                account_id: _,
                message,
            }) if is_web_task => {
                if reason == AccountReason::Expired
                    && let Some(ref used) = attempt_account
                {
                    let _ =
                        self.write(|tx| store::mark_plugin_account_expired(tx, plugin_id, used));
                    self.plugin_changed(plugin_id);
                }
                let target = match task.plugin_account.as_ref() {
                    Some(bound) => AccountWaitTarget::Specific(bound.clone()),
                    None => AccountWaitTarget::AnyAccount,
                };
                let prompt = message
                    .trim()
                    .is_empty()
                    .then_some(crate::AccountWaitPrompt::SignInRequired);
                Ok(PluginResolveOutcome::AccountWait(AccountWait {
                    plugin: plugin_id.to_owned(),
                    reason,
                    target,
                    message,
                    prompt,
                }))
            }
            Err(error) => {
                if let PluginError::Broken(reason) = &error {
                    self.plugin_broken(plugin_id, &runner, reason.clone());
                }
                Err(Error::InvalidInput(Failure::of_plugin(&error).message))
            }
        }
    }

    fn transition_replace_to_account_wait(
        self: &Arc<Self>,
        flow: Flow,
        wait: AccountWait,
    ) -> Result<ReplaceOutcome, Error> {
        let mut store = lock(&self.store);
        if self.live(&flow).is_err() || lock(&self.discarding).contains(&flow.id) {
            return Err(Error::Core(CoreError::Cancelled));
        }
        let Flow { id, guard, .. } = flow;
        let mut ending = Ending::of(Status::Waiting(Ask::AccountRequired));
        ending.account_wait = Some(wait.clone());
        guard.stamp(&mut ending);
        let saved = self.save_in(&mut store, id, &ending);
        let waiting_task = match &saved {
            Ok(t) => t.clone(),
            Err(_) => self.task_in(&mut store, id)?,
        };
        if lock(&self.unconfirmed_sources).remove(&id).is_some() {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        let offer = Offer::AccountRequired(self.build_account_offer(&wait, None));
        lock(&self.offers).insert(id, Asked::account_required(offer.clone(), wait));
        drop(guard);
        self.announce_in(&mut store, id, ending, Some(offer), Vec::new(), saved);
        self.emit_batch_changed_in(&mut store, waiting_task.batch_id);
        Ok(ReplaceOutcome::Resumed(Box::new(waiting_task)))
    }

    async fn replace_via_plugin(
        self: &Arc<Self>,
        flow: Flow,
        task: &Task,
        plugin_id: &str,
        direct: DirectVerify,
        proxy: &Proxy,
    ) -> Result<ReplaceOutcome, Error> {
        let DirectVerify {
            url: page_url,
            headers: effective_headers,
            is_ephemeral,
            strict_full,
            ..
        } = direct;
        let cookie_headers = filter_cookie_headers(&effective_headers)?;
        let expected_id = task.spec.web().map(|w| w.video_id.clone());
        let (resolved, runner, account_id) = match self
            .resolve_plugin_for_replace(
                &flow,
                task,
                PluginReplaceQuery {
                    plugin_id,
                    page_url: &page_url,
                    cookie_headers: &cookie_headers,
                    expected_id,
                    proxy,
                },
            )
            .await?
        {
            PluginResolveOutcome::Resolved {
                output,
                runner,
                account_id,
            } => (output, runner, account_id),
            PluginResolveOutcome::AccountWait(wait) => {
                return self.transition_replace_to_account_wait(flow, wait);
            }
        };

        match (&task.spec.kind, resolved) {
            (Kind::Web(web), ResolveOutput::Media(media)) => {
                self.verify_and_apply_web_media(WebVerifyInput {
                    flow,
                    task,
                    web,
                    media: &media,
                    runner: &runner,
                    account_id: account_id.as_deref(),
                    candidate_page_url: page_url,
                    cookie_headers,
                    is_ephemeral,
                    strict_full,
                    proxy,
                })
                .await
            }
            (Kind::File(_) | Kind::Hls(_), ResolveOutput::Redirect(redirect)) => {
                let target = Url::parse(&redirect.url)
                    .map_err(|e| Error::InvalidInput(format!("插件返回的重定向地址无效：{e}")))?;
                let merged = merge_redirect_headers(
                    &page_url,
                    &target,
                    &effective_headers,
                    &redirect.headers,
                );
                self.verify_and_apply_direct(
                    flow,
                    task,
                    DirectVerify {
                        chunk_size: None,
                        url: target,
                        headers: merged,
                        is_ephemeral,
                        strict_full,
                    },
                    proxy,
                )
                .await
            }
            (Kind::File(_) | Kind::Hls(_), ResolveOutput::Media(media)) => {
                let want_hls = matches!(task.spec.kind, Kind::Hls(_));
                let picked = media.formats.iter().find(|fmt| {
                    route(fmt) == Route::Own
                        && fmt.hooks.is_empty()
                        && ((want_hls && fmt.protocol == Protocol::Hls)
                            || (!want_hls && fmt.protocol != Protocol::Hls))
                });
                let Some(fmt) = picked else {
                    let unconfirmed = self
                        .build_unconfirmed(
                            task,
                            vec![MismatchItem::TrackMissing],
                            page_url,
                            effective_headers,
                            is_ephemeral,
                        )
                        .await?;
                    return Ok(ReplaceOutcome::Unconfirmed(unconfirmed));
                };
                let target = Url::parse(&fmt.url)
                    .map_err(|e| Error::InvalidInput(format!("插件返回的格式地址无效：{e}")))?;
                let mut headers = fmt.headers.clone();
                if let Some(cookie) = &fmt.cookie {
                    headers.push(("Cookie".to_owned(), cookie.clone()));
                }
                self.verify_and_apply_direct(
                    flow,
                    task,
                    DirectVerify {
                        chunk_size: fmt.chunk_size.and_then(NonZeroU64::new),
                        url: target,
                        headers,
                        is_ephemeral,
                        strict_full,
                    },
                    proxy,
                )
                .await
            }
            (_, ResolveOutput::Entries(_)) => Err(Error::InvalidInput(
                "新地址解析出多集播放列表，请提供单个视频或文件的地址".to_owned(),
            )),
            (Kind::Web(_), ResolveOutput::Redirect(_)) => Err(Error::InvalidInput(
                "插件返回了直链重定向而非原来的网页视频信息".to_owned(),
            )),
            _ => unreachable!("上面已校验可换源任务种类"),
        }
    }

    async fn verify_and_apply_candidate(
        self: &Arc<Self>,
        flow: Flow,
        task: &Task,
        candidate: Candidate,
        existing_effective: &[(String, String)],
        is_ephemeral: bool,
        proxy: &Proxy,
    ) -> Result<ReplaceOutcome, Error> {
        for (name, value) in &candidate.headers {
            check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        let merged_headers = if candidate.headers_complete {
            candidate.headers
        } else {
            merge_redirect_headers(
                &task.spec.url,
                &candidate.url,
                existing_effective,
                &candidate.headers,
            )
        };

        if let Kind::Web(web) = &task.spec.kind {
            let cookie_headers = filter_cookie_headers(&merged_headers)?;
            let (resolved, runner, account_id) = match self
                .resolve_plugin_for_replace(
                    &flow,
                    task,
                    PluginReplaceQuery {
                        plugin_id: &web.plugin,
                        page_url: &candidate.url,
                        cookie_headers: &cookie_headers,
                        expected_id: Some(web.video_id.clone()),
                        proxy,
                    },
                )
                .await?
            {
                PluginResolveOutcome::Resolved {
                    output,
                    runner,
                    account_id,
                } => (output, runner, account_id),
                PluginResolveOutcome::AccountWait(wait) => {
                    return self.transition_replace_to_account_wait(flow, wait);
                }
            };
            return match resolved {
                ResolveOutput::Media(media) => {
                    self.verify_and_apply_web_media(WebVerifyInput {
                        flow,
                        task,
                        web,
                        media: &media,
                        runner: &runner,
                        account_id: account_id.as_deref(),
                        candidate_page_url: candidate.url,
                        cookie_headers,
                        is_ephemeral,
                        strict_full: candidate.strict_full,
                        proxy,
                    })
                    .await
                }
                ResolveOutput::Entries(_) => Err(Error::InvalidInput(
                    "新地址是播放列表，请粘贴单个视频的网页地址".to_owned(),
                )),
                ResolveOutput::Redirect(_) => Err(Error::InvalidInput(
                    "新地址返回了重定向而非原网页视频".to_owned(),
                )),
            };
        }

        // 对直链文件与流媒体任务：若用户粘贴的是被某个已启用重定向插件认领的分享页地址，先尝试经插件解出直链；
        // 若插件报 Unsupported（例如同域 CDN 直链命中了通配主机），无缝回退按直接地址核对。
        if let Ok(ClaimDecision::Plugin(plugin_id)) =
            self.plugins.claims().lookup_sync(&candidate.url)
            && let Ok(cookie_headers) = filter_cookie_headers(&merged_headers)
            && let Ok(PluginResolveOutcome::Resolved {
                output: ResolveOutput::Redirect(redirect),
                ..
            }) = self
                .resolve_plugin_for_replace(
                    &flow,
                    task,
                    PluginReplaceQuery {
                        plugin_id: &plugin_id,
                        page_url: &candidate.url,
                        cookie_headers: &cookie_headers,
                        expected_id: None,
                        proxy,
                    },
                )
                .await
            && let Ok(target) = Url::parse(&redirect.url)
        {
            let redirected_headers =
                merge_redirect_headers(&candidate.url, &target, &merged_headers, &redirect.headers);
            return self
                .verify_and_apply_direct(
                    flow,
                    task,
                    DirectVerify {
                        chunk_size: None,
                        url: target,
                        headers: redirected_headers,
                        is_ephemeral,
                        strict_full: candidate.strict_full,
                    },
                    proxy,
                )
                .await;
        }

        self.verify_and_apply_direct(
            flow,
            task,
            DirectVerify {
                chunk_size: None,
                url: candidate.url,
                headers: merged_headers,
                is_ephemeral,
                strict_full: candidate.strict_full,
            },
            proxy,
        )
        .await
    }

    async fn verify_and_apply_direct(
        self: &Arc<Self>,
        flow: Flow,
        task: &Task,
        direct: DirectVerify,
        proxy: &Proxy,
    ) -> Result<ReplaceOutcome, Error> {
        for (name, value) in &direct.headers {
            check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        match &task.spec.kind {
            Kind::File(file_spec) => {
                self.verify_and_apply_file(flow, task, file_spec, direct, proxy)
                    .await
            }
            Kind::Hls(hls_spec) => {
                self.verify_and_apply_hls(flow, task, hls_spec, direct, proxy)
                    .await
            }
            _ => Err(Error::InvalidInput(format!("{}不支持直链换源", task.id))),
        }
    }

    async fn verify_and_apply_file(
        self: &Arc<Self>,
        flow: Flow,
        task: &Task,
        file_spec: &FileSpec,
        direct: DirectVerify,
        proxy: &Proxy,
    ) -> Result<ReplaceOutcome, Error> {
        let DirectVerify {
            url: candidate_url,
            headers: candidate_headers,
            is_ephemeral,
            chunk_size,
            strict_full,
        } = direct;
        let chunk_size = chunk_size.or(file_spec.chunk_size);
        let id = task.id;
        let work_dir = task.work_dir.clone().ok_or(Error::NoWorkDir(id))?;
        let work_dir_read = work_dir.clone();
        let local =
            tokio::task::spawn_blocking(move || file::read_local_file_state(&work_dir_read))
                .await
                .expect("读取文件任务目录状态不会 panic")
                .map_err(Error::Corrupt)?;

        let downloaded = local.downloaded_bytes;
        let known_len = local.recorded_length.or(file_spec.expected.length);
        let expect_non_html =
            !file::is_html_expected(&file_spec.path, file_spec.expected.content_type.as_deref());

        let candidate_had_cookie = candidate_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        let mut source = Source::new(candidate_url.clone());
        source.http.headers = if candidate_had_cookie {
            candidate_headers.clone()
        } else {
            self.effective_headers(id, &candidate_url, &candidate_headers)
        };
        source.http.proxy = proxy.clone();
        let identified =
            file::identify_detecting_406(&self.engine, &mut source, &flow.cancel).await?;
        let mut resolved_headers = source.http.headers.clone();
        if !candidate_had_cookie && self.has_extension_cookies(id) {
            resolved_headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("cookie") && !name.eq_ignore_ascii_case("cookie2")
            });
        }

        let mut reasons = Vec::new();
        let mut matched_info: Option<FileInfo> = None;
        let mut verified_tier_out: Option<file::VerifyTier> = None;

        match identified {
            Resource::Page { .. } if expect_non_html => {
                reasons.push(MismatchItem::HtmlPage {
                    for_playlist: false,
                });
            }
            Resource::Page { content_type } => {
                matched_info = Some(FileInfo {
                    url: candidate_url.clone(),
                    length: None,
                    accepts_ranges: false,
                    etag: None,
                    last_modified: None,
                    content_type: Some(content_type),
                    file_name: None,
                });
            }
            Resource::Playlist(_) => {
                reasons.push(MismatchItem::NotAFile);
            }
            Resource::File(info) => {
                let disguised_html = expect_non_html
                    && (info.content_type.as_deref().is_some_and(file::is_html_mime)
                        || (file::is_ambiguous_mime(info.content_type.as_deref())
                            && file::sniff_ambiguous_html(&source, None, &info, &flow.cancel)
                                .await?));
                if disguised_html {
                    reasons.push(MismatchItem::HtmlPage {
                        for_playlist: false,
                    });
                } else {
                    matched_info = Some(info);
                }
            }
        }

        if let Some(info) = &matched_info {
            if downloaded > 0 && !info.accepts_ranges {
                reasons.push(MismatchItem::NoRanges);
            }
            if let Some(exp_len) = known_len
                && info.length != Some(exp_len)
            {
                reasons.push(MismatchItem::SizeChanged {
                    expected: exp_len,
                    actual: info.length,
                });
            }

            let old_etag = file::strong_etag(
                local
                    .recorded_etag
                    .as_deref()
                    .or(file_spec.expected.etag.as_deref()),
            );
            let new_etag = file::strong_etag(info.etag.as_deref());
            let strong_etag_matched = match (old_etag, new_etag) {
                (Some(exp), Some(act)) if exp != act => {
                    reasons.push(MismatchItem::EtagChanged {
                        expected: exp.to_owned(),
                        actual: act.to_owned(),
                    });
                    false
                }
                (Some(_), Some(_)) => true,
                _ => false,
            };

            if !strong_etag_matched {
                let old_lm = local
                    .recorded_last_modified
                    .as_deref()
                    .or(file_spec.expected.last_modified.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let new_lm = info
                    .last_modified
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(exp), Some(act)) = (old_lm, new_lm)
                    && exp != act
                {
                    reasons.push(MismatchItem::LastModifiedChanged {
                        expected: exp.to_owned(),
                        actual: act.to_owned(),
                    });
                }
            }

            let mut verified_tier: Option<file::VerifyTier> = None;
            if reasons.is_empty() {
                let verify_ctx = file::VerifyContext {
                    expected_etag: file_spec.expected.etag.as_deref(),
                    has_expected_checksum: task
                        .expected_checksum
                        .as_deref()
                        .and_then(crate::checksum::parse_expected)
                        .is_some(),
                    strict_full,
                };
                let range_check = file::verify_saved_ranges(file::VerifyRequest {
                    work_dir: &work_dir,
                    local: &local,
                    source: &source,
                    scoped_cookies: None,
                    info,
                    ctx: verify_ctx,
                    chunk_size,
                    limits: (
                        self.speed.enter_relay().as_ref(),
                        self.replacement_limit(&flow)?.as_ref(),
                    ),
                    cancel: &flow.cancel,
                })
                .await?;
                if let RangeCheck::Verified(tier) = range_check {
                    verified_tier = Some(tier);
                } else if let Some(reason) = MismatchItem::from_ranges(range_check) {
                    reasons.push(reason);
                }
            }
            if reasons.is_empty() {
                verified_tier_out = verified_tier;
            }
        }

        if !reasons.is_empty() {
            let suggested = self.compute_suggested_save_as(task).await?;
            let unconfirmed = UnconfirmedSource {
                reasons,
                downloaded_bytes: downloaded,
                suggested_save_as: suggested,
            };
            lock(&self.unconfirmed_sources).insert(
                id,
                UnconfirmedRecord {
                    info: unconfirmed.clone(),
                    chunk_size,
                    url: candidate_url,
                    headers: resolved_headers,
                    is_ephemeral,
                },
            );
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: Some(unconfirmed.clone()),
            });
            return Ok(ReplaceOutcome::Unconfirmed(unconfirmed));
        }

        if flow.cancel.is_cancelled() || !self.current(id, &flow.guard) {
            return Err(Error::Core(CoreError::Cancelled));
        }

        let info = matched_info.expect("无差异时必有探测到的文件信息");
        let new_etag = info.etag.clone();
        let new_lm = info.last_modified.clone();
        let url_for_workdir = candidate_url.clone();
        let work_dir_write = work_dir.clone();
        let prev_job_bytes = if local.has_record {
            tokio::task::spawn_blocking(move || {
                file::rewrite_file_workdir_source(
                    &work_dir_write,
                    &url_for_workdir,
                    new_etag.as_deref(),
                    new_lm.as_deref(),
                )
            })
            .await
            .expect("原子改写任务目录来源不会 panic")
            .map_err(Error::InvalidInput)?
        } else {
            None
        };

        let new_expected = Expected::from(&info);
        let mut store = lock(&self.store);
        if self.live(&flow).is_err() || lock(&self.discarding).contains(&id) {
            return Err(rollback_jobs(
                Error::Core(CoreError::Cancelled),
                prev_job_bytes.map(|prev| (work_dir, prev)),
            ));
        }
        drop(flow);
        let updated =
            match self.write_replacement(&mut store, id, resolved_headers, |tx, stored_headers| {
                store::replace_file_source(
                    tx,
                    id,
                    &candidate_url,
                    stored_headers,
                    &new_expected,
                    chunk_size,
                )
            }) {
                Ok(updated) => updated,
                Err(err) => {
                    return Err(rollback_jobs(
                        err,
                        prev_job_bytes.map(|prev| (work_dir, prev)),
                    ));
                }
            };
        if lock(&self.unconfirmed_sources).remove(&id).is_some() {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        self.events.send(Event::SourceReplaced { id });
        if local.downloaded_bytes > 0
            && let Some(tier) = verified_tier_out
        {
            if tier == file::VerifyTier::SampledWeak {
                self.events.send(Event::WeakResumeVerified { id });
            }
            lock(&self.verified_file_resumes).insert(
                (id, work_dir),
                file::VerifiedResumeTicket {
                    url_digest: file::sha256_hex(candidate_url.as_str()),
                    etag: info.etag.clone(),
                    length: info.length,
                    downloaded_bytes: local.downloaded_bytes,
                    tier,
                    verified_at: std::time::Instant::now(),
                },
            );
        }
        let batch_id = updated.batch_id;
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        self.emit_batch_changed_in(&mut store, batch_id);
        let resumed = self.resume_in(&mut store, id, Run::Resume, false)?;
        self.emit_batch_changed_in(&mut store, resumed.batch_id);
        Ok(ReplaceOutcome::Resumed(Box::new(resumed)))
    }

    async fn verify_and_apply_hls(
        self: &Arc<Self>,
        flow: Flow,
        task: &Task,
        hls_spec: &HlsSpec,
        direct: DirectVerify,
        proxy: &Proxy,
    ) -> Result<ReplaceOutcome, Error> {
        let DirectVerify {
            url: candidate_url,
            headers: candidate_headers,
            is_ephemeral,
            ..
        } = direct;
        let id = task.id;
        let work_dir = task.work_dir.clone().ok_or(Error::NoWorkDir(id))?;
        let saved_hls = match self.engine.inspect(&work_dir).await? {
            Some(Saved::Hls(saved)) => Some(saved),
            _ => None,
        };
        let downloaded_bytes = saved_hls.as_ref().map_or(0, |s| s.bytes);

        let pref = Preference::from(&hls_spec.preference);
        let mut source = Source::new(candidate_url.clone());
        source.http.headers = if candidate_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        {
            candidate_headers.clone()
        } else {
            self.effective_headers(id, &candidate_url, &candidate_headers)
        };
        source.http.proxy = proxy.clone();
        source.preference = pref.clone();

        let probed = flow
            .cancel
            .run_until_cancelled(self.engine.probe(&source))
            .await
            .ok_or(CoreError::Cancelled)?;

        let mut reasons = Vec::new();
        match probed {
            Ok(probe) => {
                if probe.live != hls_spec.live {
                    reasons.push(MismatchItem::LiveMismatch {
                        expected_live: hls_spec.live,
                        actual_live: probe.live,
                    });
                } else if !offered(&probe, &pref) {
                    reasons.push(MismatchItem::TrackMissing);
                } else if hls_spec.clip.is_none() {
                    let expected_segments = expected_hls_segments(&probe, hls_spec.audio_only);
                    if let Some(prev_total) = task.total
                        && expected_segments != prev_total
                    {
                        reasons.push(MismatchItem::PlanMismatch);
                    }
                }
            }
            Err(CoreError::Select(_)) => {
                // 新核心在单层媒体清单遇 `VariantChoice::Matching` 时直接报 `Select`；
                // 用默认偏好复查一次，优先准确识别「直播/点播类型不符」而非笼统报缺轨。
                let mut fallback = source.clone();
                fallback.preference = Preference::default();
                let fallback_probe = flow
                    .cancel
                    .run_until_cancelled(self.engine.probe(&fallback))
                    .await
                    .ok_or(CoreError::Cancelled)?;
                if let Ok(probe) = fallback_probe
                    && probe.live != hls_spec.live
                {
                    reasons.push(MismatchItem::LiveMismatch {
                        expected_live: hls_spec.live,
                        actual_live: probe.live,
                    });
                } else {
                    reasons.push(MismatchItem::TrackMissing);
                }
            }
            Err(CoreError::Playlist { .. } | CoreError::Mpd { .. }) => {
                if self.is_playlist_url_html_page(&source, &flow.cancel).await {
                    reasons.push(MismatchItem::HtmlPage { for_playlist: true });
                } else {
                    reasons.push(MismatchItem::PlanMismatch);
                }
            }
            Err(CoreError::NotMediaPlaylist { .. }) => {
                reasons.push(MismatchItem::PlanMismatch);
            }
            Err(other) => return Err(Error::Core(other)),
        }

        // 本地已存在已落盘分片时，必须在写库前先按新清单复核已落盘分片的字节与计划一致性，严禁先改库后回滚
        if reasons.is_empty() && downloaded_bytes > 0 {
            let verify_target = match &hls_spec.output {
                OutputSpec::Hls(_) if !hls_spec.audio_only => file::HlsVerifyTarget::LocalHls,
                OutputSpec::Matroska(_) => {
                    file::HlsVerifyTarget::Merged(hs_m3u8_core::remux::Container::Matroska)
                }
                _ => file::HlsVerifyTarget::Merged(hs_m3u8_core::remux::Container::Mp4),
            };
            match file::verify_hls_workdir_segments(
                &self.engine,
                &work_dir,
                &source,
                hls_spec.audio_only,
                hls_spec.clip,
                verify_target,
                &flow.cancel,
            )
            .await
            {
                Ok(()) => {}
                Err(CoreError::WorkDir { problem, .. }) => match problem {
                    WorkDirProblem::SourceUnverified => {
                        reasons.push(MismatchItem::PrefixMismatch);
                    }
                    WorkDirProblem::SelectionGone => {
                        reasons.push(MismatchItem::TrackMissing);
                    }
                    WorkDirProblem::PlanChanged
                    | WorkDirProblem::TracksMismatch
                    | WorkDirProblem::PreferenceChanged
                    | WorkDirProblem::KindMismatch { .. }
                    | WorkDirProblem::Unaligned { .. } => {
                        reasons.push(MismatchItem::PlanMismatch);
                    }
                    other => {
                        return Err(Error::Core(CoreError::WorkDir {
                            path: work_dir,
                            problem: other,
                        }));
                    }
                },
                Err(CoreError::Select(_)) => {
                    reasons.push(MismatchItem::TrackMissing);
                }
                Err(
                    CoreError::Playlist { .. }
                    | CoreError::Mpd { .. }
                    | CoreError::NotMediaPlaylist { .. },
                ) => {
                    reasons.push(MismatchItem::PlanMismatch);
                }
                Err(other) => return Err(Error::Core(other)),
            }
        }

        if !reasons.is_empty() {
            let unconfirmed = self
                .build_unconfirmed(
                    task,
                    reasons,
                    candidate_url,
                    candidate_headers,
                    is_ephemeral,
                )
                .await?;
            return Ok(ReplaceOutcome::Unconfirmed(unconfirmed));
        }

        let mut store = lock(&self.store);
        if self.live(&flow).is_err() || lock(&self.discarding).contains(&id) {
            return Err(Error::Core(CoreError::Cancelled));
        }
        drop(flow);
        let updated =
            self.write_replacement(&mut store, id, candidate_headers, |tx, stored_headers| {
                store::replace_media_source(tx, id, &candidate_url, stored_headers)
            })?;
        if lock(&self.unconfirmed_sources).remove(&id).is_some() {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        self.events.send(Event::SourceReplaced { id });
        let batch_id = updated.batch_id;
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        self.emit_batch_changed_in(&mut store, batch_id);
        let resumed = self.resume_in(&mut store, id, Run::Resume, false)?;
        self.emit_batch_changed_in(&mut store, resumed.batch_id);
        Ok(ReplaceOutcome::Resumed(Box::new(resumed)))
    }

    async fn is_playlist_url_html_page(&self, source: &Source, cancel: &CancellationToken) -> bool {
        let mut check_src = source.clone();
        match file::identify_detecting_406(&self.engine, &mut check_src, cancel).await {
            Ok(Resource::Page { .. }) => true,
            Ok(Resource::File(info)) => {
                info.content_type.as_deref().is_some_and(file::is_html_mime)
                    || (file::is_ambiguous_mime(info.content_type.as_deref())
                        && file::sniff_ambiguous_html(&check_src, None, &info, cancel)
                            .await
                            .unwrap_or(false))
            }
            _ => false,
        }
    }

    async fn verify_web_hls_lane(
        &self,
        part_dir: &Path,
        src: &Source,
        audio_only: bool,
        verify_target: file::HlsVerifyTarget,
        cancel: &CancellationToken,
    ) -> Result<Option<MismatchItem>, Error> {
        let probed = cancel
            .run_until_cancelled(self.engine.probe(src))
            .await
            .ok_or(CoreError::Cancelled)?;
        match probed {
            Ok(probe) if probe.live => {
                return Ok(Some(MismatchItem::LiveMismatch {
                    expected_live: false,
                    actual_live: true,
                }));
            }
            Ok(_) => {}
            Err(CoreError::Select(_)) => {
                return Ok(Some(MismatchItem::TrackMissing));
            }
            Err(CoreError::Playlist { .. } | CoreError::Mpd { .. }) => {
                let item = if self.is_playlist_url_html_page(src, cancel).await {
                    MismatchItem::HtmlPage { for_playlist: true }
                } else {
                    MismatchItem::PlanMismatch
                };
                return Ok(Some(item));
            }
            Err(CoreError::NotMediaPlaylist { .. }) => {
                return Ok(Some(MismatchItem::PlanMismatch));
            }
            Err(other) => {
                if let Some(PluginError::Cancelled) = super::hooks::plugin_hook_error(&other) {
                    return Err(Error::Core(CoreError::Cancelled));
                }
                return Err(Error::Core(other));
            }
        }
        match file::verify_hls_workdir_segments(
            &self.engine,
            part_dir,
            src,
            audio_only,
            None,
            verify_target,
            cancel,
        )
        .await
        {
            Ok(()) => Ok(None),
            Err(CoreError::WorkDir {
                problem: WorkDirProblem::SourceUnverified,
                ..
            }) => Ok(Some(MismatchItem::PrefixMismatch)),
            Err(CoreError::WorkDir {
                problem: WorkDirProblem::SelectionGone,
                ..
            })
            | Err(CoreError::Select(_)) => Ok(Some(MismatchItem::TrackMissing)),
            Err(
                CoreError::WorkDir {
                    problem:
                        WorkDirProblem::PlanChanged
                        | WorkDirProblem::TracksMismatch
                        | WorkDirProblem::PreferenceChanged
                        | WorkDirProblem::KindMismatch { .. }
                        | WorkDirProblem::Unaligned { .. },
                    ..
                }
                | CoreError::Playlist { .. }
                | CoreError::Mpd { .. }
                | CoreError::NotMediaPlaylist { .. },
            ) => Ok(Some(MismatchItem::PlanMismatch)),
            Err(other) => {
                if let Some(PluginError::Cancelled) = super::hooks::plugin_hook_error(&other) {
                    return Err(Error::Core(CoreError::Cancelled));
                }
                Err(Error::Core(other))
            }
        }
    }

    async fn verify_and_apply_web_media(
        self: &Arc<Self>,
        input: WebVerifyInput<'_>,
    ) -> Result<ReplaceOutcome, Error> {
        let WebVerifyInput {
            flow,
            task,
            web,
            media,
            runner,
            account_id,
            candidate_page_url,
            cookie_headers,
            is_ephemeral,
            strict_full,
            proxy,
        } = input;
        let id = task.id;
        let work_dir = task.work_dir.clone().ok_or(Error::NoWorkDir(id))?;
        let verified_dir = self.plugins.home().verified_task_dir(&web.plugin, id.0);
        let mut reasons = Vec::new();

        if media.source != web.extractor || media.id != web.video_id {
            reasons.push(MismatchItem::VideoIdentityChanged {
                expected: format!("{}:{}", web.extractor, web.video_id),
                actual: format!("{}:{}", media.source, media.id),
            });
        } else if matches!(media.live, Live::Now | Live::Processing) {
            reasons.push(MismatchItem::LiveMismatch {
                expected_live: false,
                actual_live: true,
            });
        }

        let mut lane_rewrites: Vec<(PathBuf, Url, Option<String>, Option<String>)> = Vec::new();
        let mut lane_tickets: Vec<(PathBuf, file::VerifiedResumeTicket)> = Vec::new();
        if reasons.is_empty() {
            for lane in lanes(web) {
                let verified_file = lane.file(&verified_dir);
                if let Ok(meta) = tokio::fs::metadata(&verified_file).await
                    && meta.is_file()
                    && lane.key.size.is_none_or(|exp| meta.len() == exp)
                {
                    continue;
                }
                let finished_file = lane.file(&work_dir);
                if tokio::fs::try_exists(&finished_file).await.unwrap_or(false) {
                    continue;
                }
                let Some(fmt) = media.find(lane.key) else {
                    reasons.push(MismatchItem::TrackMissing);
                    break;
                };
                if route(fmt) == Route::Own && fmt.protocol != Protocol::Hls {
                    let part_dir = work_dir.join(format!("{}.hsdl", lane.role));
                    let part_dir_read = part_dir.clone();
                    let local = tokio::task::spawn_blocking(move || {
                        file::read_local_file_state(&part_dir_read)
                    })
                    .await
                    .expect("读取网页视频分轨目录状态不会 panic")
                    .map_err(Error::Corrupt)?;
                    if local.downloaded_bytes > 0 {
                        let fmt_url = Url::parse(&fmt.url).map_err(|e| {
                            Error::InvalidInput(format!("格式 {} 地址无效：{e}", fmt.id))
                        })?;
                        let mut src = Source::new(fmt_url.clone());
                        src.http.headers.clone_from(&fmt.headers);
                        if let Some(cookie) = &fmt.cookie {
                            src.http.headers.push(("Cookie".to_owned(), cookie.clone()));
                        }
                        src.http.proxy = proxy.clone();
                        let identified =
                            file::identify_detecting_406(&self.engine, &mut src, &flow.cancel)
                                .await?;
                        match identified {
                            Resource::Page { .. } => {
                                reasons.push(MismatchItem::HtmlPage {
                                    for_playlist: false,
                                });
                                break;
                            }
                            Resource::Playlist(_) => {
                                reasons.push(MismatchItem::NotAFile);
                                break;
                            }
                            Resource::File(info) => {
                                if info.content_type.as_deref().is_some_and(file::is_html_mime)
                                    || (file::is_ambiguous_mime(info.content_type.as_deref())
                                        && file::sniff_ambiguous_html(
                                            &src,
                                            None,
                                            &info,
                                            &flow.cancel,
                                        )
                                        .await?)
                                {
                                    reasons.push(MismatchItem::HtmlPage {
                                        for_playlist: false,
                                    });
                                    break;
                                }
                                if !info.accepts_ranges {
                                    reasons.push(MismatchItem::NoRanges);
                                    break;
                                }
                                if let Some(exp_len) = local.recorded_length.or(lane.key.size)
                                    && info.length != Some(exp_len)
                                {
                                    reasons.push(MismatchItem::SizeChanged {
                                        expected: exp_len,
                                        actual: info.length,
                                    });
                                    break;
                                }
                                let range_check = file::verify_saved_ranges(file::VerifyRequest {
                                    work_dir: &part_dir,
                                    local: &local,
                                    source: &src,
                                    scoped_cookies: None,
                                    info: &info,
                                    ctx: file::VerifyContext {
                                        expected_etag: None,
                                        has_expected_checksum: false,
                                        strict_full,
                                    },
                                    chunk_size: fmt.chunk_size.and_then(NonZeroU64::new),
                                    limits: (
                                        self.speed.enter_relay().as_ref(),
                                        self.replacement_limit(&flow)?.as_ref(),
                                    ),
                                    cancel: &flow.cancel,
                                })
                                .await?;
                                let lane_tier = match range_check {
                                    RangeCheck::Verified(tier) => tier,
                                    other => {
                                        if let Some(reason) = MismatchItem::from_ranges(other) {
                                            reasons.push(reason);
                                        }
                                        break;
                                    }
                                };
                                lane_tickets.push((
                                    part_dir.clone(),
                                    file::VerifiedResumeTicket {
                                        url_digest: file::sha256_hex(fmt_url.as_str()),
                                        etag: info.etag.clone(),
                                        length: info.length,
                                        downloaded_bytes: local.downloaded_bytes,
                                        tier: lane_tier,
                                        verified_at: std::time::Instant::now(),
                                    },
                                ));
                                lane_rewrites.push((
                                    part_dir,
                                    fmt_url,
                                    info.etag.clone(),
                                    info.last_modified.clone(),
                                ));
                            }
                        }
                    }
                } else if route(fmt) == Route::Own && fmt.protocol == Protocol::Hls {
                    let part_dir = work_dir.join(format!("{}.hsdl", lane.role));
                    let has_hls_progress = matches!(
                        self.engine.inspect(&part_dir).await?,
                        Some(Saved::Hls(saved)) if saved.bytes > 0
                    );
                    if has_hls_progress {
                        let fmt_url = Url::parse(&fmt.url).map_err(|e| {
                            Error::InvalidInput(format!("格式 {} 地址无效：{e}", fmt.id))
                        })?;
                        let mut src = Source::new(fmt_url);
                        src.http.headers.clone_from(&fmt.headers);
                        if let Some(cookie) = &fmt.cookie {
                            src.http.headers.push(("Cookie".to_owned(), cookie.clone()));
                        }
                        src.http.proxy = proxy.clone();
                        if !fmt.hooks.is_empty() {
                            self.plugins
                                .ensure_runtimes()
                                .await
                                .map_err(|e| Error::InvalidInput(e.to_string()))?;
                        }
                        let hook_guard =
                            super::hooks::HlsHookGuard::build(super::hooks::HookBuildContext {
                                page_url: &candidate_page_url,
                                proxy,
                                format: fmt,
                                runner,
                                task_id: id,
                                account_id,
                                role: lane.role,
                                runtime: self.runtime.clone(),
                                parent_cancel: &flow.cancel,
                            })
                            .await
                            .map_err(|e| Error::InvalidInput(Failure::of_plugin(&e).message))?;
                        if let Some(guard) = &hook_guard {
                            src.hooks = guard.hooks.clone();
                        }
                        // 对齐 `web_task.rs`：仅在从混流格式无损提取原音轨时置 `audio_only = true`，纯音频 HLS 分轨保持 `false`
                        let audio_only = lane.streams == Streams::Audio && fmt.video.maybe();
                        let lane_check = self
                            .verify_web_hls_lane(
                                &part_dir,
                                &src,
                                audio_only,
                                file::HlsVerifyTarget::Merged(web.container.mux()),
                                &flow.cancel,
                            )
                            .await;
                        if let Some(guard) = hook_guard {
                            guard.close().await;
                        }
                        if let Some(mismatch) = lane_check? {
                            reasons.push(mismatch);
                            break;
                        }
                    }
                }
            }
        }

        let canonical_page = media
            .page_url
            .as_deref()
            .and_then(|u| Url::parse(u).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .unwrap_or(candidate_page_url);

        if !reasons.is_empty() {
            let unconfirmed = self
                .build_unconfirmed(task, reasons, canonical_page, cookie_headers, is_ephemeral)
                .await?;
            return Ok(ReplaceOutcome::Unconfirmed(unconfirmed));
        }

        if flow.cancel.is_cancelled() || !self.current(id, &flow.guard) {
            return Err(Error::Core(CoreError::Cancelled));
        }

        let lane_backups = if !lane_rewrites.is_empty() {
            tokio::task::spawn_blocking(move || -> Result<Vec<(PathBuf, Vec<u8>)>, Error> {
                let mut backups = Vec::new();
                for (part_dir, fmt_url, etag, lm) in lane_rewrites {
                    match file::rewrite_file_workdir_source(
                        &part_dir,
                        &fmt_url,
                        etag.as_deref(),
                        lm.as_deref(),
                    ) {
                        Ok(Some(prev)) => backups.push((part_dir, prev)),
                        Ok(None) => {
                            return Err(rollback_jobs(
                                Error::Corrupt("分轨下载记录已丢失".to_owned()),
                                backups,
                            ));
                        }
                        Err(err) => return Err(rollback_jobs(Error::InvalidInput(err), backups)),
                    }
                }
                Ok(backups)
            })
            .await
            .expect("更新网页视频分轨记录不会 panic")?
        } else {
            Vec::new()
        };

        let mut store = lock(&self.store);
        if self.live(&flow).is_err() || lock(&self.discarding).contains(&id) {
            return Err(rollback_jobs(
                Error::Core(CoreError::Cancelled),
                lane_backups,
            ));
        }
        drop(flow);
        let updated =
            match self.write_replacement(&mut store, id, cookie_headers, |tx, stored_headers| {
                store::replace_media_source(tx, id, &canonical_page, stored_headers)
            }) {
                Ok(updated) => updated,
                Err(err) => {
                    return Err(rollback_jobs(err, lane_backups));
                }
            };
        if lock(&self.unconfirmed_sources).remove(&id).is_some() {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        self.events.send(Event::SourceReplaced { id });
        if !lane_tickets.is_empty() {
            let any_weak = lane_tickets
                .iter()
                .any(|(_, t)| t.tier == file::VerifyTier::SampledWeak && t.downloaded_bytes > 0);
            if any_weak {
                self.events.send(Event::WeakResumeVerified { id });
            }
            let mut tickets = lock(&self.verified_file_resumes);
            for (part_dir, ticket) in lane_tickets {
                tickets.insert((id, part_dir), ticket);
            }
        }
        let batch_id = updated.batch_id;
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        self.emit_batch_changed_in(&mut store, batch_id);
        let resumed = self.resume_in(&mut store, id, Run::Resume, false)?;
        self.emit_batch_changed_in(&mut store, resumed.batch_id);
        Ok(ReplaceOutcome::Resumed(Box::new(resumed)))
    }

    async fn build_unconfirmed(
        &self,
        task: &Task,
        reasons: Vec<MismatchItem>,
        url: Url,
        headers: Vec<(String, String)>,
        is_ephemeral: bool,
    ) -> Result<UnconfirmedSource, Error> {
        let downloaded_bytes = self.inspected_downloaded_bytes(task).await;
        let suggested_save_as = self.compute_suggested_save_as(task).await?;
        let unconfirmed = UnconfirmedSource {
            reasons,
            downloaded_bytes,
            suggested_save_as,
        };
        lock(&self.unconfirmed_sources).insert(
            task.id,
            UnconfirmedRecord {
                info: unconfirmed.clone(),
                chunk_size: None,
                url,
                headers,
                is_ephemeral,
            },
        );
        self.events.send(Event::SourceUnconfirmed {
            id: task.id,
            unconfirmed: Some(unconfirmed.clone()),
        });
        Ok(unconfirmed)
    }

    async fn inspected_downloaded_bytes(&self, task: &Task) -> u64 {
        let Some(work_dir) = task.work_dir.as_deref() else {
            return 0;
        };
        if let Some(web) = task.spec.web() {
            let verified_dir = self
                .plugins
                .home()
                .verified_task_dir(&web.plugin, task.id.0);
            let staging_dir = self
                .plugins
                .runner(&web.plugin)
                .map(|r| r.slot_staging_task_dir(task.plugin_account.as_deref(), task.id.0));
            return web_task::saved_web(
                &self.engine,
                web,
                work_dir,
                &verified_dir,
                staging_dir.as_deref(),
                task.web_saved_bytes,
            )
            .await
            .unwrap_or(task.web_saved_bytes);
        }
        match self.engine.inspect(work_dir).await {
            Ok(Some(Saved::File(saved))) => saved.bytes,
            Ok(Some(Saved::Hls(saved))) => saved.bytes,
            _ => 0,
        }
    }

    async fn compute_suggested_save_as(&self, task: &Task) -> Result<String, Error> {
        let taken = {
            let mut store = lock(&self.store);
            let tx = store.transaction()?;
            store::taken_paths(&tx)?
        };
        let primary = task
            .spec
            .outputs()
            .into_iter()
            .next()
            .ok_or_else(|| Error::InvalidInput(format!("{}没有输出路径", task.id)))?
            .to_path_buf();
        let folder = primary
            .parent()
            .ok_or_else(|| Error::InvalidInput(format!("{}输出路径缺少父目录", task.id)))?
            .to_path_buf();
        let title = task.spec.title.clone();
        let hls_mode = task
            .spec
            .hls()
            .map(|hls| (output_kind_of(&hls.output), hls.audio_only));
        tokio::task::spawn_blocking(move || -> Result<String, Error> {
            if let Some((output_kind, audio_only)) = hls_mode {
                let (stem, _) =
                    naming::output_for(&folder, &title, output_kind, audio_only, &taken)?;
                let ext = match (output_kind, audio_only) {
                    (OutputKind::Matroska, true) => "mka",
                    (OutputKind::Matroska, false) => "mkv",
                    (_, true) => "m4a",
                    (_, false) => "mp4",
                };
                Ok(match output_kind {
                    OutputKind::Mp4 | OutputKind::Matroska | OutputKind::Both => {
                        format!("{stem}.{ext}")
                    }
                    OutputKind::Hls => stem,
                })
            } else {
                let file_name = primary
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(title);
                let (suggested, _) = naming::file_output_for(&folder, &file_name, &taken)?;
                Ok(suggested)
            }
        })
        .await
        .expect("计算另存建议文件名不会 panic")
    }

    /// 经内置网页打开 `source_page` 重新捕获下载直链、媒体流或完成登录后重取址（复用入口已登记的 `flow` 占位）。
    fn open_source_page_refresh(
        self: &Arc<Self>,
        flow: Flow,
        task: Task,
        source_page: Url,
        proxy: Proxy,
    ) -> Result<(), Error> {
        {
            let _store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if self.live(&flow).is_err() {
                return Err(Error::Core(CoreError::Cancelled));
            }
            if self.pages.host().is_none() {
                return Err(Error::InvalidInput(
                    "当前环境没有内置网页，请直接粘贴新链接或 curl 命令".to_owned(),
                ));
            }
            let step = Step::PageQueued {
                ahead: 0,
                away: false,
            };
            self.step_in(&flow, step);
        }
        let shared = self.clone();
        self.tracker.spawn(async move {
            shared
                .run_source_page_refresh(flow, task, source_page, proxy)
                .await;
        });
        Ok(())
    }

    async fn run_source_page_refresh(
        self: Arc<Self>,
        flow: Flow,
        task: Task,
        source_page: Url,
        proxy: Proxy,
    ) {
        let captured = flow
            .cancel
            .run_until_cancelled(self.capture_from_source_page(&flow, &task, &source_page, &proxy))
            .await
            .unwrap_or(Err(Stop::Cancelled));

        let id = flow.id;
        let is_ephemeral = self.is_ephemeral(id);
        let existing_effective = self.persistent_base_headers(id, &task.spec.headers);

        let candidate = {
            let mut store = lock(&self.store);
            if self.live(&flow).is_err() {
                drop(flow);
                return;
            }
            lock(&self.offers).remove(&id);
            let seat = lock(&self.running).get_mut(&id).and_then(|running| {
                running.step = None;
                running.seat.take()
            });
            drop(seat);
            self.events.send(Event::Stage { id, stage: None });
            match captured {
                Ok(cand) => cand,
                Err(Stop::Failed(failure)) => {
                    let ending = Ending::of(Status::Failed(failure));
                    let saved = self.save_in(&mut store, id, &ending);
                    drop(flow);
                    self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
                    self.emit_batch_changed_in(&mut store, task.batch_id);
                    return;
                }
                Err(Stop::Cancelled | Stop::Lapsed) => {
                    drop(flow);
                    return;
                }
            }
        };

        if let Err(error) = self
            .verify_and_apply_candidate(
                flow,
                &task,
                candidate,
                &existing_effective,
                is_ephemeral,
                &proxy,
            )
            .await
        {
            if matches!(error, Error::Core(CoreError::Cancelled)) {
                return;
            }
            let mut store = lock(&self.store);
            if !lock(&self.running).contains_key(&id) {
                let failure = match &error {
                    Error::Core(core) => Failure::of(core),
                    other => Failure {
                        kind: FailureKind::Other,
                        message: other.to_string(),
                        detail: None,
                    },
                };
                let ending = Ending::of(Status::Failed(failure));
                let saved = self.save_in(&mut store, id, &ending);
                self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
                self.emit_batch_changed_in(&mut store, task.batch_id);
            }
        }
    }

    async fn capture_from_source_page(
        &self,
        flow: &Flow,
        task: &Task,
        source_page: &Url,
        proxy: &Proxy,
    ) -> Result<Candidate, Stop> {
        let Some((host, _pace)) = self.pages.host() else {
            return Err(Stop::failed(FailureKind::Other, "当前环境没有内置网页"));
        };
        let local_file_meta = match (&task.spec.kind, task.work_dir.clone()) {
            (Kind::File(file_spec), Some(wd)) => {
                let state = tokio::task::spawn_blocking(move || file::read_local_file_state(&wd))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                let known_len = state.recorded_length.or(file_spec.expected.length);
                let expect_non_html = !file::is_html_expected(
                    &file_spec.path,
                    file_spec.expected.content_type.as_deref(),
                );
                Some((state.downloaded_bytes, known_len, expect_non_html))
            }
            _ => None,
        };

        let order = self.queue_for_page(flow)?;
        let (mut session, since) = loop {
            let since = self.seated(flow, order, false).await?;
            match host.open(flow.id, source_page, proxy) {
                Some(session) => break (session, since),
                None => self.host_away(flow, order, since, false)?,
            }
        };
        let (answers, mut answered) = mpsc::unbounded_channel();
        {
            let _store = lock(&self.store);
            self.live(flow)?;
            if let Some(running) = lock(&self.running).get_mut(&flow.id) {
                running.step = None;
            }
            self.offer_in(flow, Asked::login(answers));
        }

        let want_hls = matches!(task.spec.kind, Kind::Hls(_));
        let want_file = matches!(task.spec.kind, Kind::File(_));

        let picked_url = loop {
            tokio::select! {
                event = session.events.recv() => match event {
                    Some(PageEvent::Unbuilt(reason)) => {
                        let message = if reason.trim().is_empty() {
                            "无法创建网页".to_owned()
                        } else {
                            reason
                        };
                        return Err(Stop::failed(FailureKind::Network, message));
                    }
                    Some(PageEvent::Closed) => {
                        self.host_away(flow, order, since, true)?;
                        return Err(Stop::Lapsed);
                    }
                    Some(PageEvent::Download(url)) if want_file => {
                        break url;
                    }
                    Some(PageEvent::Verdict(crate::Verdict::Download | crate::Verdict::NotPage(_)))
                        if want_file =>
                    {
                        break source_page.clone();
                    }
                    Some(PageEvent::Verdict(crate::Verdict::Playlist)) if want_hls => {
                        break source_page.clone();
                    }
                    Some(PageEvent::Stream(stream)) if want_hls || want_file => {
                        let cookies = within_cookie_timeout(session.page.cookies(&stream.url))
                            .await
                            .unwrap_or_default();
                        let stream_headers = headers_for(&stream, &cookies)
                            .map(|h| h.headers)
                            .unwrap_or_default();
                        let base = self.persistent_base_headers(task.id, &task.spec.headers);
                        let headers = merge_redirect_headers(
                            &task.spec.url,
                            &stream.url,
                            &base,
                            &stream_headers,
                        );
                        // 后台实测探测该流是否匹配原任务的形态与规格，过滤背景小杂流、贴片广告与无关清晰度子流，避免误关网页
                        if let Some(matched_headers) = self
                            .probe_matching_page_stream(
                                task,
                                local_file_meta,
                                &stream.url,
                                headers,
                                proxy,
                                &flow.cancel,
                            )
                            .await
                        {
                            drop(session);
                            return Ok(Candidate {
                                url: stream.url,
                                headers: matched_headers,
                                headers_complete: true,
                                strict_full: false,
                            });
                        }
                    }
                    Some(_) => {}
                    None => {
                        return Err(Stop::failed(
                            FailureKind::Other,
                            "网页宿主未正常关闭网页",
                        ));
                    }
                },
                answer = answered.recv() => match answer {
                    Some(LoginAnswer::Done) => {
                        if matches!(task.spec.kind, Kind::Web(_)) || &task.spec.url == source_page {
                            break source_page.clone();
                        }
                        // 原任务 URL 是独立于来源页的一次性过期签名直链/清单：绝不重打旧过期 URL；
                        // 仅试探携带新 Cookie 访问 source_page 本身是否直接返回目标文件或流媒体清单，若仍是普通网页则保持开页等待用户触发下载或播放
                        let cookies = within_cookie_timeout(session.page.cookies(source_page))
                            .await
                            .unwrap_or_default();
                        let base = self.persistent_base_headers(task.id, &task.spec.headers);
                        let headers = document_headers(&base, &cookies);
                        if let Some(matched_headers) = self
                            .probe_matching_page_stream(
                                task,
                                local_file_meta,
                                source_page,
                                headers,
                                proxy,
                                &flow.cancel,
                            )
                            .await
                        {
                            drop(session);
                            return Ok(Candidate {
                                url: source_page.clone(),
                                headers: matched_headers,
                                headers_complete: true,
                                strict_full: false,
                            });
                        }
                    }
                    Some(LoginAnswer::GaveUp) | None => return Err(Stop::Cancelled),
                }
            }
        };

        let cookies = within_cookie_timeout(session.page.cookies(&picked_url))
            .await
            .unwrap_or_default();
        drop(session);
        let base = self.persistent_base_headers(task.id, &task.spec.headers);
        let mut headers = document_headers(&base, &cookies);
        if !matches!(task.spec.kind, Kind::Web(_)) && &picked_url != source_page {
            upsert_header(&mut headers, "Referer", source_page.as_str());
        }
        Ok(Candidate {
            url: picked_url,
            headers,
            headers_complete: true,
            strict_full: false,
        })
    }

    /// 在不关闭内置网页的前提下探测捕获到的流是否真正符合原任务形态（支持无 `.m3u8`/`.mpd` 后缀的清单识别，过滤 `< 5 MiB` 背景杂流与不匹配轨道）。
    async fn probe_matching_page_stream(
        &self,
        task: &Task,
        local_file_meta: Option<(u64, Option<u64>, bool)>,
        url: &Url,
        headers: Vec<(String, String)>,
        proxy: &Proxy,
        cancel: &CancellationToken,
    ) -> Option<Vec<(String, String)>> {
        let had_cookie = headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        let mut src = Source::new(url.clone());
        src.http.headers = if had_cookie {
            headers.clone()
        } else {
            self.effective_headers(task.id, url, &headers)
        };
        let persistent_headers = |mut out: Vec<(String, String)>| {
            if !had_cookie && self.has_extension_cookies(task.id) {
                out.retain(|(name, _)| {
                    !name.eq_ignore_ascii_case("cookie") && !name.eq_ignore_ascii_case("cookie2")
                });
            }
            out
        };
        src.http.proxy = proxy.clone();
        if let Kind::Hls(hls_spec) = &task.spec.kind {
            src.preference = Preference::from(&hls_spec.preference);
        }
        let identified = file::identify_detecting_406(&self.engine, &mut src, cancel)
            .await
            .ok()?;
        match (&task.spec.kind, identified) {
            (Kind::Hls(hls_spec), Resource::Playlist(probe)) => {
                let pref = Preference::from(&hls_spec.preference);
                if probe.live != hls_spec.live || !offered(&probe, &pref) {
                    return None;
                }
                if hls_spec.clip.is_none()
                    && let Some(prev_total) = task.total
                    && expected_hls_segments(&probe, hls_spec.audio_only) != prev_total
                {
                    return None;
                }
                Some(persistent_headers(src.http.headers))
            }
            (Kind::File(_), Resource::File(info)) => {
                let (downloaded, known_len, expect_non_html) = local_file_meta?;
                if expect_non_html
                    && (info.content_type.as_deref().is_some_and(file::is_html_mime)
                        || (file::is_ambiguous_mime(info.content_type.as_deref())
                            && file::sniff_ambiguous_html(&src, None, &info, cancel)
                                .await
                                .unwrap_or(true)))
                {
                    return None;
                }
                if downloaded > 0 && !info.accepts_ranges {
                    return None;
                }
                match known_len {
                    Some(exp_len) if info.length != Some(exp_len) => return None,
                    None if info
                        .length
                        .is_none_or(|len| len < MIN_AUTO_ADOPT_FILE_BYTES) =>
                    {
                        return None;
                    }
                    _ => {}
                }
                Some(persistent_headers(src.http.headers))
            }
            _ => None,
        }
    }
}

/// 当文件续传在核心报 `WorkDirProblem::FileChanged` 时，复检旧地址是否实际上已过期变成了拒绝状态码或 HTML 登录页/无 Range 页，
/// 区分地址过期和文件内容变化。
pub(super) async fn reclassify_expired_file_change(
    engine: &hs_m3u8_core::Engine,
    mut source: Source,
    scoped_cookies: Option<&crate::browser::ScopedCookieStore>,
    expect_non_html: bool,
    cancel: &CancellationToken,
    original_error: CoreError,
) -> CoreError {
    if !matches!(
        &original_error,
        CoreError::WorkDir {
            problem: WorkDirProblem::FileChanged,
            ..
        }
    ) || cancel.is_cancelled()
    {
        return original_error;
    }
    let source_url = source.url.clone();
    let not_expected = || CoreError::NotExpected {
        url: Box::new(source_url.clone()),
    };
    match file::identify_detecting_406(engine, &mut source, cancel).await {
        Err(
            err @ CoreError::Http {
                kind: HttpErrorKind::Status(401 | 403 | 410),
                ..
            },
        ) => err,
        Ok(Resource::Page { .. }) if expect_non_html => not_expected(),
        Ok(Resource::File(info)) => {
            if !info.accepts_ranges {
                return not_expected();
            }
            if expect_non_html && info.content_type.as_deref().is_some_and(file::is_html_mime) {
                return not_expected();
            }
            if expect_non_html
                && file::is_ambiguous_mime(info.content_type.as_deref())
                && file::sniff_ambiguous_html(&source, scoped_cookies, &info, cancel)
                    .await
                    .unwrap_or(false)
            {
                return not_expected();
            }
            original_error
        }
        _ => original_error,
    }
}

fn is_replaceable_spec(spec: &crate::TaskSpec, work_dir: Option<&Path>) -> bool {
    if work_dir.is_none() {
        return false;
    }
    match &spec.kind {
        Kind::File(_) => true,
        Kind::Web(web) => !web.page_tracks(),
        Kind::Hls(hls) => !hls.live,
        Kind::Pending(_) | Kind::FlvLive(_) | Kind::Torrent(_) | Kind::Cloud(_) => false,
    }
}

fn parse_pasted_candidate(text: &str) -> Result<Candidate, Error> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(
            "请粘贴新的下载链接或 curl 命令".to_owned(),
        ));
    }
    if curl::is_command(trimmed) {
        let req = curl::parse(trimmed).map_err(|e| Error::InvalidInput(e.to_string()))?;
        return Ok(Candidate {
            url: req.url,
            headers: req.headers,
            headers_complete: true,
            strict_full: false,
        });
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 1 {
        return Err(Error::InvalidInput(
            "换源一次只接受一条 http(s) 链接或一条 curl 命令".to_owned(),
        ));
    }
    let line = lines[0];
    let raw_url = match special_link::unwrap(line) {
        Some(Ok(unwrapped)) => unwrapped,
        Some(Err(err)) => return Err(Error::InvalidInput(err.to_string())),
        None => line.to_owned(),
    };
    let url = Url::parse(raw_url.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| {
            Error::InvalidInput("请粘贴有效的 http、https 链接或 curl 命令".to_owned())
        })?;
    Ok(Candidate {
        url,
        headers: Vec::new(),
        headers_complete: false,
        strict_full: false,
    })
}

fn read_valid_cloud_redownload_torrent(path: &Path) -> Result<Vec<u8>, Error> {
    let meta = std::fs::metadata(path).map_err(|cause| Error::Io {
        action: crate::IoAction::Read,
        path: path.to_path_buf(),
        cause,
    })?;
    if meta.len() > super::cloud::MAX_CLOUD_TORRENT_BYTES {
        return Err(Error::InvalidInput(format!(
            "种子文件超过 {} MiB 上限，无法重新下载",
            super::cloud::MAX_CLOUD_TORRENT_BYTES / (1024 * 1024)
        )));
    }
    let bytes = std::fs::read(path).map_err(|cause| Error::Io {
        action: crate::IoAction::Read,
        path: path.to_path_buf(),
        cause,
    })?;
    let resume = crate::torrent::torrent_from_file(&bytes)?;
    let _info = crate::TorrentInfo::of(&resume)?;
    Ok(bytes)
}

fn filter_cookie_headers(headers: &[(String, String)]) -> Result<Vec<(String, String)>, Error> {
    let cookies: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        .cloned()
        .collect();
    web_task::check_headers(&cookies)?;
    Ok(cookies)
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
    {
        existing.clear();
        existing.push_str(value);
    } else {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

/// 按核心 `resolve.rs:156` 与 `vod/mod.rs:79` 的规则计算 `Probe` 中实际参与下载的音视频分片总数
/// （扣除 `#EXT-X-GAP` 分片、排除字幕轨，并在 `audio_only` 时正确处理 `muxed_audio`）。
fn expected_hls_segments(probe: &hs_m3u8_core::Probe, audio_only: bool) -> usize {
    if let Some(master) = &probe.master {
        let has_variant = !audio_only || master.selected.muxed_audio;
        let av_count = usize::from(has_variant) + master.selected.audio.len();
        probe
            .tracks
            .iter()
            .take(av_count)
            .map(|t| t.segments.saturating_sub(t.gaps))
            .sum()
    } else {
        probe
            .tracks
            .first()
            .map_or(0, |t| t.segments.saturating_sub(t.gaps))
    }
}

/// 以十进制 SI 单位（KB / MB / GB / TB，与桌面端 `format::bytes` 一致）格式化字节数。
fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    const MB: f64 = KB * 1000.0;
    const GB: f64 = MB * 1000.0;
    const TB: f64 = GB * 1000.0;
    let b = bytes as f64;
    if bytes < 1000 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else if b < TB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.2} TB", b / TB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_candidate_supports_url_special_links_and_multiline_curl() {
        let direct =
            parse_pasted_candidate("  https://cdn2.example.test/release.iso?sig=fresh \n").unwrap();
        assert_eq!(
            direct.url.as_str(),
            "https://cdn2.example.test/release.iso?sig=fresh"
        );
        assert!(!direct.headers_complete);

        let thunder = parse_pasted_candidate("thunder://QUFodHRwczovL2EuZXhhbXBsZS9mLnppcFpa")
            .expect("迅雷专用链接可解包用于换源");
        assert_eq!(thunder.url.as_str(), "https://a.example/f.zip");

        let curl_cmd = "curl 'https://cdn2.example.test/release.iso?sig=2' \\\n  -H 'Cookie: sid=abc' \\\n  -H 'Referer: https://example.test/dl'";
        let parsed_curl = parse_pasted_candidate(curl_cmd).unwrap();
        assert_eq!(
            parsed_curl.url.as_str(),
            "https://cdn2.example.test/release.iso?sig=2"
        );
        assert!(parsed_curl.headers_complete);
        assert_eq!(parsed_curl.headers.len(), 2);

        assert!(parse_pasted_candidate("").is_err());
        assert!(parse_pasted_candidate("not a url").is_err());
        assert!(parse_pasted_candidate("https://a.example/1\nhttps://a.example/2").is_err());
    }

    #[test]
    fn mismatch_messages_render_in_all_three_languages() {
        let item = MismatchItem::SizeChanged {
            expected: 4_210_000_000,
            actual: Some(4_380_000_000),
        };
        assert_eq!(item.code(), "size-changed");
        assert_eq!(item.text(Language::Hans), "大小不同：4.21 GB → 4.38 GB");
        assert_eq!(item.text(Language::Hant), "大小不同：4.21 GB → 4.38 GB");
        assert_eq!(
            item.text(Language::English),
            "Size differs: 4.21 GB → 4.38 GB"
        );

        assert_eq!(
            MismatchItem::PrefixMismatch.text(Language::Hans),
            "已下载部分与新来源不一致"
        );
        assert_eq!(
            MismatchItem::TrackMissing.text(Language::Hant),
            "找不到原先所選的軌道"
        );
        assert_eq!(
            MismatchItem::HtmlPage {
                for_playlist: false
            }
            .text(Language::English),
            "The new link returned a web page instead of a file"
        );
    }

    fn minimal_torrent_bytes(name: &str) -> Vec<u8> {
        let piece = [0u8; 20];
        let mut info = Vec::new();
        info.extend_from_slice(b"d6:lengthi16e4:name");
        info.extend_from_slice(format!("{}:{name}", name.len()).as_bytes());
        info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
        info.extend_from_slice(&piece);
        info.push(b'e');

        let mut out = Vec::new();
        out.extend_from_slice(b"d4:info");
        out.extend_from_slice(&info);
        out.push(b'e');
        out
    }

    #[test]
    fn cloud_redownload_preflight_preserves_task_when_torrent_or_ed2k_plugin_missing_and_falls_back_to_cache()
     {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&out_dir).unwrap();

        let missing_torrent = dir.path().join("removed.torrent");
        let file_url = Url::from_file_path(&missing_torrent).unwrap();
        let ed2k_url =
            Url::parse("ed2k:|file|legacy_archive.mp4|1048576|0123456789ABCDEF0123456789ABCDEF|/")
                .unwrap();

        let db_path = dir.path().join("tasks.sqlite");
        let (file_cloud_id, cached_cloud_id, ed2k_cloud_id) = {
            let mut db = crate::Store::open(&db_path).unwrap();
            let tx = db.transaction().unwrap();
            let mk_spec = |url: Url, out_name: &str| crate::TaskSpec {
                title: out_name.to_owned(),
                url,
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::Cloud(crate::CloudSpec {
                    provider: crate::CloudProvider::PikPak,
                    plugin: None,
                    user: "legacy-u".to_owned(),
                    job: Some("job-1".to_owned()),
                    before: None,
                    folder: out_dir.clone(),
                    root: Some(out_dir.join(out_name)),
                }),
            };
            let insert_done_cloud = |url: Url, out_name: &str, created_at: i64| -> TaskId {
                let spec = mk_spec(url, out_name);
                let id = store::insert_pending(
                    &tx,
                    &store::NewPending {
                        title: &spec.title,
                        url: &spec.url,
                        headers: &spec.headers,
                        folder: &out_dir,
                        auto_categorize: false,
                        source_page: None,
                        source_browser: None,
                        torrent: None,
                        plugin_account: None,
                    },
                    created_at,
                )
                .unwrap();
                let work_dir = out_dir.join(format!("{out_name}.hsdl"));
                store::settle(&tx, id, &spec, Some(&work_dir), None).unwrap();
                store::set_status(&tx, id, &Status::Done).unwrap();
                id
            };
            let id1 = insert_done_cloud(file_url.clone(), "missing_src.bin", 1);
            let id2 = insert_done_cloud(file_url, "cached_src.bin", 2);
            let id3 = insert_done_cloud(ed2k_url, "legacy_archive.mp4", 3);
            tx.commit().unwrap();
            (id1, id2, id3)
        };

        let store = crate::Store::open(&db_path).unwrap();
        let (service, _events) = crate::Service::new(
            store,
            std::num::NonZeroUsize::new(2).unwrap(),
            crate::TorrentNetwork::Loopback {
                public_trackers: Vec::new(),
            },
            crate::pikpak::Endpoints::official(),
            crate::PluginConfig::without_plugins(dir.path().join("plugins")),
        )
        .unwrap();
        service.set_proxy(&Proxy::Direct).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();

        // 1. 原 .torrent 与缓存种子均不存在时：前置校验直接报错，原已完成任务记录在库中完好保留
        let err_missing = rt
            .block_on(service.redownload(file_cloud_id, 10))
            .unwrap()
            .expect_err("缺失原 .torrent 且无缓存时必须拒绝重下");
        assert!(
            matches!(err_missing, Error::Io { .. }),
            "unexpected error: {err_missing:?}"
        );
        let kept_file_task = service
            .task(file_cloud_id)
            .expect("前置失败时绝不能删除原云离线任务记录");
        assert_eq!(kept_file_task.status, Status::Done);
        assert!(kept_file_task.spec.cloud().is_some());

        // 2. 无已登录就绪的 ed2k 云离线插件时：前置校验直接拦截，原 Kind::Cloud 记录不丢失、不退化为 Pending
        let err_ed2k = rt
            .block_on(service.redownload(ed2k_cloud_id, 11))
            .unwrap()
            .expect_err("无就绪 ed2k 云离线插件时必须拒绝重下");
        assert!(
            matches!(err_ed2k, Error::InvalidInput(_) | Error::NotLoggedIn),
            "unexpected error: {err_ed2k:?}"
        );
        let kept_ed2k_task = service
            .task(ed2k_cloud_id)
            .expect("前置失败时绝不能删除原 ed2k 云离线任务记录");
        assert_eq!(kept_ed2k_task.status, Status::Done);
        assert!(kept_ed2k_task.spec.cloud().is_some());

        // 3. 原 .torrent 已被移走，但 cloud_torrent_cache_path 缓存种子完好：自动保护回退到缓存种子并成功新建重下任务
        let cache_file = super::super::cloud::cloud_torrent_cache_path(dir.path(), cached_cloud_id);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, minimal_torrent_bytes("cached_src.bin")).unwrap();

        let redownloaded = rt
            .block_on(service.redownload(cached_cloud_id, 12))
            .unwrap()
            .expect("存在私有缓存种子时应成功回退并创建重下任务");
        assert_ne!(redownloaded.id, cached_cloud_id);
        assert_eq!(redownloaded.spec.url.scheme(), "file");
        assert!(redownloaded.spec.url.to_file_path().unwrap().is_file());
    }
}
