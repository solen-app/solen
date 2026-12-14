//! 过期下载任务的三种换源方式、复用本地已下进度前的多重身份核对，以及无法确认时的另存重下与内置网页重新取址。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use hs_m3u8_core::hls::Preference;
use hs_m3u8_core::{
    CancellationToken, Error as CoreError, FileInfo, HttpErrorKind, Proxy, Resource, Saved, Source,
    Url, WorkDirProblem, check_option_header,
};
use solen_plugin::{ClaimDecision, Live, PluginError, Protocol, ResolveOutput, ResolveRequest};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::in_page::within_cookie_timeout;
use super::prepare::{
    AddMeta, Asked, Flow, LoginAnswer, Step, Stop, merge_redirect_headers, offered,
};
use super::resolve::proxy_url_for;
use super::web_task::{self, lanes};
use super::{Control, Ending, Event, Handle, Run, RunningGuard, Shared, lock};
use crate::file;
use crate::intake::Intake;
use crate::page::{PageEvent, document_headers, headers_for};
use crate::web::{Route, route};
use crate::{
    Error, Expected, Failure, FailureKind, FileSpec, HlsSpec, Kind, Language, OutputKind,
    OutputSpec, Status, Task, TaskId, WebSpec, curl, naming, special_link, store,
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
    /// 首段字节（或流媒体已下分片）与本地已下数据逐字节比对不一致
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
                Language::Hans => "首段内容不一致".to_owned(),
                Language::Hant => "首段內容不一致".to_owned(),
                Language::English => "Initial byte range does not match local data".to_owned(),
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
    /// 身份核对一致：已切换为新来源并遵守队列并发名额继续传输（或进入排队）
    Resumed(Box<Task>),
    /// 无法确认与已下载部分是同一份内容：原任务保持不动，返回具体差异供用户决定另存重下或换一个地址
    Unconfirmed(UnconfirmedSource),
    /// 已打开内置网页等待从来源页捕获新地址或登录
    OpeningPage,
}

#[derive(Debug, Clone)]
pub(super) struct UnconfirmedRecord {
    pub info: UnconfirmedSource,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub is_ephemeral: bool,
}

#[derive(Debug, Clone)]
pub(super) struct ReplacedBackup {
    pub old_url: Url,
    pub old_stored_headers: Vec<(String, String)>,
    pub old_ephemeral: Option<Vec<(String, String)>>,
    pub old_failure: Option<Failure>,
    pub new_url: Url,
    pub new_effective_headers: Vec<(String, String)>,
    pub is_ephemeral: bool,
}

/// 待核对的候选来源。
struct Candidate {
    url: Url,
    headers: Vec<(String, String)>,
    /// 请求头是否已完整指定（例如来自 cURL 命令或内置网页捕获），不再叠加旧请求头
    headers_complete: bool,
}

struct DirectVerify {
    url: Url,
    headers: Vec<(String, String)>,
    is_ephemeral: bool,
}

struct WebVerifyInput<'a> {
    flow: Flow,
    task: &'a Task,
    web: &'a WebSpec,
    media: &'a solen_plugin::Media,
    candidate_page_url: Url,
    cookie_headers: Vec<(String, String)>,
    is_ephemeral: bool,
    proxy: &'a Proxy,
}

impl Handle {
    /// 为停止态（过期失败或暂停）的可换源任务替换下载来源，在复用本地进度前执行多重身份核对。
    pub fn replace_source(
        &self,
        id: TaskId,
        input: ReplaceInput,
    ) -> JoinHandle<Result<ReplaceOutcome, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.replace_source(id, input).await })
    }

    /// 对换源核对未通过（[`UnconfirmedSource`]）的任务选择「重新下载 · 另存」：
    /// 保持原任务及其全部已下载字节不动，在同一保存目录下自动编号另存为新任务并开始下载。
    pub fn redownload_unconfirmed(&self, id: TaskId, at: i64) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.redownload_unconfirmed(id, at).await })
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
            Kind::Pending(_) | Kind::Torrent(_) | Kind::Cloud(_) => return None,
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
        let (task, record) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let current = self.task_in(&mut store, id)?;
            let record = lock(&self.unconfirmed_sources)
                .remove(&id)
                .ok_or_else(|| Error::InvalidInput(format!("{id}没有待另存重下的未确认地址")))?;
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
            (current, record)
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
        let suggested_filename = matches!(task.spec.kind, Kind::File(_))
            .then(|| {
                primary
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .flatten();

        let intake = Intake {
            url: record.url,
            headers: record.headers,
            folder,
        };
        self.add_internal(
            intake,
            at,
            AddMeta {
                auto_categorize: false,
                source_page: task.spec.openable_source_page().cloned(),
                source_browser: task.spec.source_browser,
                suggested_filename,
                incognito: record.is_ephemeral,
                force_auto_number: true,
            },
        )
        .await
    }

    pub(super) async fn replace_source(
        self: &Arc<Self>,
        id: TaskId,
        input: ReplaceInput,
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
            let proxy = store::settings(&tx)?.proxy;
            let effective = self.effective_headers(id, &task.spec.headers);
            let ephemeral = self.is_ephemeral(id);
            self.commit(tx, applied)?;
            // 持 store 锁立即登记运行占位：并发 replace_source / resume / set_headers 报 Error::Running(id)，
            // pause / discard / close 可经 cancel 实时中断核对，防止未持锁改写正在运行的任务目录。
            let cancel = CancellationToken::new();
            let guard = self.register_with(id, Control::Prepare(cancel.clone()), None);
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
                let candidate = parse_pasted_candidate(&raw)?;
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
                        url: target_url,
                        headers: effective_headers,
                        is_ephemeral,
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
                                url: source_page,
                                headers: effective_headers,
                                is_ephemeral,
                            },
                            &proxy,
                        )
                        .await;
                }
                self.open_source_page_refresh(flow, task, source_page, proxy)?;
                Ok(ReplaceOutcome::OpeningPage)
            }
        }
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
        } = direct;
        let runner = self
            .plugins
            .runner(plugin_id)
            .ok_or_else(|| Error::InvalidInput(self.plugins.unavailable_reason(plugin_id)))?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let cookie_headers = filter_cookie_headers(&effective_headers)?;
        let proxy_url =
            proxy_url_for(proxy, &page_url).map_err(|e| Error::InvalidInput(e.to_string()))?;
        let req = ResolveRequest {
            url: page_url.clone(),
            cookies: web_task::cookies(&page_url, &cookie_headers),
            expected_id: None,
        };
        let resolved = runner
            .resolve(&req, proxy_url.as_ref(), &flow.cancel)
            .await
            .map_err(|error| {
                if matches!(error, PluginError::Cancelled) || flow.cancel.is_cancelled() {
                    return Error::Core(CoreError::Cancelled);
                }
                if let PluginError::Broken(reason) = &error {
                    self.plugin_broken(plugin_id, &runner, reason.clone());
                }
                Error::InvalidInput(Failure::of_plugin(&error).message)
            })?;

        match (&task.spec.kind, resolved) {
            (Kind::Web(web), ResolveOutput::Media(media)) => {
                self.verify_and_apply_web_media(WebVerifyInput {
                    flow,
                    task,
                    web,
                    media: &media,
                    candidate_page_url: page_url,
                    cookie_headers,
                    is_ephemeral,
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
                        url: target,
                        headers: merged,
                        is_ephemeral,
                    },
                    proxy,
                )
                .await
            }
            (Kind::File(_) | Kind::Hls(_), ResolveOutput::Media(media)) => {
                // 若原任务是由单轨媒体/直播直链定下的，尝试在解析格式中找到可由自有引擎下载的匹配协议格式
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
                        url: target,
                        headers,
                        is_ephemeral,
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
            let runner = self
                .plugins
                .runner(&web.plugin)
                .ok_or_else(|| Error::InvalidInput(self.plugins.unavailable_reason(&web.plugin)))?;
            self.plugins
                .ensure_runtimes()
                .await
                .map_err(|e| Error::InvalidInput(e.to_string()))?;
            let cookie_headers = filter_cookie_headers(&merged_headers)?;
            let proxy_url = proxy_url_for(proxy, &candidate.url)
                .map_err(|e| Error::InvalidInput(e.to_string()))?;
            let req = ResolveRequest {
                url: candidate.url.clone(),
                cookies: web_task::cookies(&candidate.url, &cookie_headers),
                expected_id: None,
            };
            let resolved = runner
                .resolve(&req, proxy_url.as_ref(), &flow.cancel)
                .await
                .map_err(|error| {
                    if matches!(error, PluginError::Cancelled) || flow.cancel.is_cancelled() {
                        return Error::Core(CoreError::Cancelled);
                    }
                    if let PluginError::Broken(reason) = &error {
                        self.plugin_broken(&web.plugin, &runner, reason.clone());
                    }
                    Error::InvalidInput(Failure::of_plugin(&error).message)
                })?;
            return match resolved {
                ResolveOutput::Media(media) => {
                    self.verify_and_apply_web_media(WebVerifyInput {
                        flow,
                        task,
                        web,
                        media: &media,
                        candidate_page_url: candidate.url,
                        cookie_headers,
                        is_ephemeral,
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
            && let Some(runner) = self.plugins.runner(&plugin_id)
            && self.plugins.ensure_runtimes().await.is_ok()
            && let Ok(cookie_headers) = filter_cookie_headers(&merged_headers)
            && let Ok(proxy_url) = proxy_url_for(proxy, &candidate.url)
        {
            let req = ResolveRequest {
                url: candidate.url.clone(),
                cookies: web_task::cookies(&candidate.url, &cookie_headers),
                expected_id: None,
            };
            if let Ok(ResolveOutput::Redirect(redirect)) =
                runner.resolve(&req, proxy_url.as_ref(), &flow.cancel).await
                && let Ok(target) = Url::parse(&redirect.url)
            {
                let redirected_headers = merge_redirect_headers(
                    &candidate.url,
                    &target,
                    &merged_headers,
                    &redirect.headers,
                );
                return self
                    .verify_and_apply_direct(
                        flow,
                        task,
                        DirectVerify {
                            url: target,
                            headers: redirected_headers,
                            is_ephemeral,
                        },
                        proxy,
                    )
                    .await;
            }
        }

        self.verify_and_apply_direct(
            flow,
            task,
            DirectVerify {
                url: candidate.url,
                headers: merged_headers,
                is_ephemeral,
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
        } = direct;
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

        let mut source = Source::new(candidate_url.clone());
        source.http.headers = candidate_headers;
        source.http.proxy = proxy.clone();
        let identified =
            file::identify_detecting_406(&self.engine, &mut source, &flow.cancel).await?;
        let resolved_headers = source.http.headers.clone();

        let mut reasons = Vec::new();
        let mut matched_info: Option<FileInfo> = None;

        match identified {
            Resource::Page { .. } if expect_non_html => {
                reasons.push(MismatchItem::HtmlPage {
                    for_playlist: false,
                });
            }
            Resource::Page { content_type } => {
                // 目标本身是 HTML 文件：按普通无 Range 响应构造元数据继续核对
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
                            && file::sniff_ambiguous_html(
                                &self.engine,
                                &source,
                                &info,
                                &flow.cancel,
                            )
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

            // 本地已有已下载字节时，必须向新地址发起首段 Range 请求（前 min(首段已下长度, 64 KiB)）逐字节比对
            if reasons.is_empty()
                && downloaded > 0
                && let Some((start, local_slice)) = &local.first_slice
                && let Some(total_len) = info.length
            {
                let required_end = start.saturating_add(local_slice.len() as u64);
                if downloaded > total_len || required_end > total_len {
                    reasons.push(MismatchItem::SizeChanged {
                        expected: downloaded.max(required_end),
                        actual: Some(total_len),
                    });
                } else {
                    let remote_slice = file::fetch_remote_range_slice(
                        &self.engine,
                        &source,
                        info,
                        total_len,
                        (*start, local_slice.len()),
                        &self.verify_scratch_dir,
                        &flow.cancel,
                    )
                    .await?;
                    if remote_slice != *local_slice {
                        reasons.push(MismatchItem::PrefixMismatch);
                    }
                }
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
            if let Some(prev) = prev_job_bytes {
                let _ = file::restore_file_workdir_job(&work_dir, &prev);
            }
            return Err(Error::Core(CoreError::Cancelled));
        }
        // 在同一把 store 锁内摘除准备态占位、写库并紧接恢复运行，消除并发缝隙
        drop(flow);
        let updated = match self.write_in(&mut store, |tx| {
            self.stopped(tx, id)?;
            let stored_headers = if is_ephemeral {
                let (safe, secret) = crate::browser::split_sensitive_headers(&resolved_headers);
                lock(&self.ephemeral_headers).insert(id, secret);
                safe
            } else {
                resolved_headers.clone()
            };
            store::replace_file_source(tx, id, &candidate_url, &stored_headers, &new_expected)?;
            store::get(tx, id)?.ok_or(Error::NotFound(id))
        }) {
            Ok(updated) => updated,
            Err(err) => {
                if let Some(prev) = prev_job_bytes {
                    let _ = file::restore_file_workdir_job(&work_dir, &prev);
                }
                return Err(err);
            }
        };
        let cleared_unconfirmed = lock(&self.unconfirmed_sources).remove(&id).is_some();
        if cleared_unconfirmed {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        self.events.send(Event::SourceReplaced { id });
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        let resumed = self.resume_in(&mut store, id, Run::Resume, false)?;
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
        source.http.headers = candidate_headers.clone();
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
                } else {
                    let expected_segments = expected_hls_segments(&probe, hls_spec.audio_only);
                    if let Some(prev_total) = task.total
                        && expected_segments != prev_total
                    {
                        reasons.push(MismatchItem::PlanMismatch);
                    }
                }
            }
            Err(CoreError::Select(_)) => {
                reasons.push(MismatchItem::TrackMissing);
            }
            Err(CoreError::Playlist { cause, .. })
                if *cause == hs_m3u8_core::hls::Malformed::NotAPlaylist =>
            {
                // 进一步区分返回的是 HTML 登录页/错误页还是其他损坏格式
                let mut check_src = source.clone();
                let is_html = matches!(
                    file::identify_detecting_406(&self.engine, &mut check_src, &flow.cancel).await,
                    Ok(Resource::Page { .. })
                );
                if is_html {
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
        let (updated, backup) = self.write_in(&mut store, |tx| {
            let current = self.stopped(tx, id)?;
            let old_ephemeral = lock(&self.ephemeral_headers).get(&id).cloned();
            let old_failure = match &current.status {
                Status::Failed(f) => Some(f.clone()),
                _ => None,
            };
            let backup = ReplacedBackup {
                old_url: current.spec.url.clone(),
                old_stored_headers: current.spec.headers.clone(),
                old_ephemeral,
                old_failure,
                new_url: candidate_url.clone(),
                new_effective_headers: candidate_headers.clone(),
                is_ephemeral,
            };
            let stored_headers = if is_ephemeral {
                let (safe, secret) = crate::browser::split_sensitive_headers(&candidate_headers);
                lock(&self.ephemeral_headers).insert(id, secret);
                safe
            } else {
                candidate_headers.clone()
            };
            store::replace_media_source(tx, id, &candidate_url, &stored_headers)?;
            let updated = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
            Ok((updated, backup))
        })?;
        if downloaded_bytes > 0 {
            lock(&self.replaced_backups).insert(id, backup);
        }
        if lock(&self.unconfirmed_sources).remove(&id).is_some() {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        self.events.send(Event::SourceReplaced { id });
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        let resumed = self.resume_in(&mut store, id, Run::Resume, false)?;
        Ok(ReplaceOutcome::Resumed(Box::new(resumed)))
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
            candidate_page_url,
            cookie_headers,
            is_ephemeral,
            proxy,
        } = input;
        let id = task.id;
        let work_dir = task.work_dir.clone().ok_or(Error::NoWorkDir(id))?;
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
        if reasons.is_empty() {
            for lane in lanes(web) {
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
                                            &self.engine,
                                            &src,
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
                                if let Some((start, local_slice)) = &local.first_slice
                                    && let Some(total_len) = info.length
                                {
                                    let required_end =
                                        start.saturating_add(local_slice.len() as u64);
                                    if local.downloaded_bytes > total_len
                                        || required_end > total_len
                                    {
                                        reasons.push(MismatchItem::SizeChanged {
                                            expected: local.downloaded_bytes.max(required_end),
                                            actual: Some(total_len),
                                        });
                                        break;
                                    }
                                    let remote_slice = file::fetch_remote_range_slice(
                                        &self.engine,
                                        &src,
                                        &info,
                                        total_len,
                                        (*start, local_slice.len()),
                                        &self.verify_scratch_dir,
                                        &flow.cancel,
                                    )
                                    .await?;
                                    if remote_slice != *local_slice {
                                        reasons.push(MismatchItem::PrefixMismatch);
                                        break;
                                    }
                                }
                                lane_rewrites.push((
                                    part_dir,
                                    fmt_url,
                                    info.etag.clone(),
                                    info.last_modified.clone(),
                                ));
                            }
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
            tokio::task::spawn_blocking(move || -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
                let mut backups = Vec::new();
                for (part_dir, fmt_url, etag, lm) in lane_rewrites {
                    match file::rewrite_file_workdir_source(
                        &part_dir,
                        &fmt_url,
                        etag.as_deref(),
                        lm.as_deref(),
                    ) {
                        Ok(Some(prev)) => backups.push((part_dir, prev)),
                        Ok(None) => {}
                        Err(err) => {
                            for (dir, prev) in backups {
                                let _ = file::restore_file_workdir_job(&dir, &prev);
                            }
                            return Err(err);
                        }
                    }
                }
                Ok(backups)
            })
            .await
            .expect("更新网页视频分轨记录不会 panic")
            .map_err(Error::InvalidInput)?
        } else {
            Vec::new()
        };

        let mut store = lock(&self.store);
        if self.live(&flow).is_err() || lock(&self.discarding).contains(&id) {
            for (dir, prev) in lane_backups {
                let _ = file::restore_file_workdir_job(&dir, &prev);
            }
            return Err(Error::Core(CoreError::Cancelled));
        }
        drop(flow);
        let updated = match self.write_in(&mut store, |tx| {
            self.stopped(tx, id)?;
            let stored_headers = if is_ephemeral {
                let (safe, secret) = crate::browser::split_sensitive_headers(&cookie_headers);
                lock(&self.ephemeral_headers).insert(id, secret);
                safe
            } else {
                cookie_headers.clone()
            };
            store::replace_media_source(tx, id, &canonical_page, &stored_headers)?;
            store::get(tx, id)?.ok_or(Error::NotFound(id))
        }) {
            Ok(updated) => updated,
            Err(err) => {
                for (dir, prev) in lane_backups {
                    let _ = file::restore_file_workdir_job(&dir, &prev);
                }
                return Err(err);
            }
        };
        if lock(&self.unconfirmed_sources).remove(&id).is_some() {
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: None,
            });
        }
        self.events.send(Event::SourceReplaced { id });
        self.events.send(Event::Changed {
            task: Box::new(updated),
        });
        let resumed = self.resume_in(&mut store, id, Run::Resume, false)?;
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
            return web_task::saved_web(&self.engine, web, work_dir)
                .await
                .unwrap_or(0);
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
        let hls_mode = task.spec.hls().map(|hls| {
            let kind = match hls.output {
                OutputSpec::Mp4(_) => OutputKind::Mp4,
                OutputSpec::Hls(_) => OutputKind::Hls,
                OutputSpec::Both { .. } => OutputKind::Both,
            };
            (kind, hls.audio_only)
        });
        tokio::task::spawn_blocking(move || -> Result<String, Error> {
            if let Some((output_kind, audio_only)) = hls_mode {
                let (stem, _) =
                    naming::output_for(&folder, &title, output_kind, audio_only, &taken)?;
                let ext = if audio_only { "m4a" } else { "mp4" };
                Ok(match output_kind {
                    OutputKind::Mp4 | OutputKind::Both => format!("{stem}.{ext}"),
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

    /// 当换源后的 HLS 任务在核心启动续传时命中 `SourceUnverified` / `PlanChanged` / `TracksMismatch` / `SelectionGone`
    /// （已下分片字节或计划核对不通过，核心未改动任务目录），自动回滚回旧地址并转为 `UnconfirmedSource`。
    pub(super) async fn rollback_hls_replacement(
        self: &Arc<Self>,
        id: TaskId,
        backup: ReplacedBackup,
        problem: &WorkDirProblem,
        guard: RunningGuard,
    ) {
        let reason = match problem {
            WorkDirProblem::SourceUnverified => MismatchItem::PrefixMismatch,
            WorkDirProblem::SelectionGone => MismatchItem::TrackMissing,
            _ => MismatchItem::PlanMismatch,
        };
        let task_snapshot = self.task(id).ok();
        let (downloaded_bytes, suggested_save_as) = match &task_snapshot {
            Some(t) => (
                self.inspected_downloaded_bytes(t).await,
                self.compute_suggested_save_as(t)
                    .await
                    .unwrap_or_else(|_| format!("{} 2.mp4", t.spec.title)),
            ),
            None => (0, "video 2.mp4".to_owned()),
        };
        let unconfirmed = UnconfirmedSource {
            reasons: vec![reason],
            downloaded_bytes,
            suggested_save_as,
        };

        {
            let mut store = lock(&self.store);
            let restored_status = match backup.old_failure {
                Some(f) => Status::Failed(f),
                None => Status::Paused,
            };
            let mut ending = Ending::of(restored_status);
            guard.stamp(&mut ending);
            let saved = self.write_in(&mut store, |tx| {
                store::replace_media_source(tx, id, &backup.old_url, &backup.old_stored_headers)?;
                match &backup.old_ephemeral {
                    Some(secret) => {
                        lock(&self.ephemeral_headers).insert(id, secret.clone());
                    }
                    None => {
                        lock(&self.ephemeral_headers).remove(&id);
                    }
                }
                super::save_ending(tx, id, &ending)?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            });
            lock(&self.unconfirmed_sources).insert(
                id,
                UnconfirmedRecord {
                    info: unconfirmed.clone(),
                    url: backup.new_url,
                    headers: backup.new_effective_headers,
                    is_ephemeral: backup.is_ephemeral,
                },
            );
            self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
            self.events.send(Event::SourceUnconfirmed {
                id,
                unconfirmed: Some(unconfirmed),
            });
            drop(guard);
        }
        self.speed.notify();
        self.drain_queue();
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
        let existing_effective = self.effective_headers(id, &task.spec.headers);

        // 先让出内置网页名额并清掉网页阶段，但保持 `flow` 在 `self.running` 中的占位贯穿后续身份核对直到落库恢复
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
                    self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
                    drop(flow);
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
                    },
                };
                let ending = Ending::of(Status::Failed(failure));
                let saved = self.save_in(&mut store, id, &ending);
                self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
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
                        return Err(Stop::failed(
                            FailureKind::Network,
                            format!("无法创建网页：{reason}"),
                        ));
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
                        let path_lower = stream.url.path().to_ascii_lowercase();
                        let looks_manifest = path_lower.ends_with(".m3u8") || path_lower.ends_with(".mpd");
                        if (want_hls && looks_manifest) || (want_file && !looks_manifest) {
                            let cookies = within_cookie_timeout(session.page.cookies(&stream.url))
                                .await
                                .unwrap_or_default();
                            drop(session);
                            let stream_headers = headers_for(&stream, &cookies)
                                .map(|h| h.headers)
                                .unwrap_or_default();
                            let base = self.effective_headers(task.id, &task.spec.headers);
                            let headers = merge_redirect_headers(
                                &task.spec.url,
                                &stream.url,
                                &base,
                                &stream_headers,
                            );
                            return Ok(Candidate {
                                url: stream.url,
                                headers,
                                headers_complete: true,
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
                    // 用户在网页中完成登录后点击继续：携带新 Cookie 重试任务地址（网页视频用来源页）
                    Some(LoginAnswer::Done) => {
                        let target = if matches!(task.spec.kind, Kind::Web(_)) {
                            source_page.clone()
                        } else {
                            task.spec.url.clone()
                        };
                        break target;
                    }
                    Some(LoginAnswer::GaveUp) => return Err(Stop::Cancelled),
                    None => return Err(Stop::Cancelled),
                }
            }
        };

        let cookies = within_cookie_timeout(session.page.cookies(&picked_url))
            .await
            .unwrap_or_default();
        drop(session);
        let base = self.effective_headers(task.id, &task.spec.headers);
        let mut headers = document_headers(&base, &cookies);
        if !matches!(task.spec.kind, Kind::Web(_)) && &picked_url != source_page {
            upsert_header(&mut headers, "Referer", source_page.as_str());
        }
        Ok(Candidate {
            url: picked_url,
            headers,
            headers_complete: true,
        })
    }
}

/// 当文件续传在核心报 `WorkDirProblem::FileChanged` 时，复检旧地址是否实际上已过期变成了拒绝状态码或 HTML 登录页/无 Range 页，
/// 避免将地址过期误判为不可换源的 `SourceChanged`。
pub(super) async fn reclassify_expired_file_change(
    engine: &hs_m3u8_core::Engine,
    mut source: Source,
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
                && file::sniff_ambiguous_html(engine, &source, &info, cancel)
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
        Kind::File(_) | Kind::Web(_) => true,
        Kind::Hls(hls) => !hls.live,
        Kind::Pending(_) | Kind::Torrent(_) | Kind::Cloud(_) => false,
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
    })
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

/// 按 `JobRequest::audio_only` 规则计算 `Probe` 中实际参与下载的分片总数。
fn expected_hls_segments(probe: &hs_m3u8_core::Probe, audio_only: bool) -> usize {
    if audio_only
        && let Some(master) = &probe.master
        && !master.selected.audio.is_empty()
    {
        let audio_count = master.selected.audio.len();
        return probe
            .tracks
            .iter()
            .skip(1)
            .take(audio_count)
            .map(|t| t.segments)
            .sum();
    }
    probe.tracks.iter().map(|t| t.segments).sum()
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
            "首段内容不一致"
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
}
