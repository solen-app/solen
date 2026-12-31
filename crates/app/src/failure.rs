//! 任务失败的种类：把核心的错误与插件协议的错误翻译成界面要分开处理的几类，随失败的状态存进存储。

use hs_m3u8_core::remux::Error as RemuxError;
use hs_m3u8_core::{
    Error as CoreError, FetchFailure, HttpErrorKind, MergeUnsupported, RefreshReason, StallReason,
    Unsupported, WorkDirProblem,
};
use solen_plugin::{ConnectionFault, CookieReason, PluginError};

pub use crate::failure_detail::{ConnectionKind, FailureDetail, HttpFailureDetail};

/// 任务以失败结束：种类、默认说明与可选结构化三语详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    /// 给用户看与诊断日志用的默认说明
    pub message: String,
    /// 强类型结构化失败详情（支持简/繁/英三语无损动态渲染；旧版本历史记录为 `None`）
    pub detail: Option<Box<FailureDetail>>,
}

impl Failure {
    /// 仅凭失败种类与文本构造（`detail` 为 `None`）。
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Failure {
        Failure {
            kind,
            message: message.into(),
            detail: None,
        }
    }

    /// 附带结构化详情构造，按简体中文生成兼容 `message` 文本。
    pub fn with_detail(kind: FailureKind, detail: FailureDetail) -> Failure {
        let message = crate::redact::redact_text(&detail.text(crate::Language::Hans));
        Failure {
            kind,
            message,
            detail: Some(Box::new(detail)),
        }
    }

    /// 按生效界面语言渲染任务失败摘要，消除底层硬编码简体中文透传。
    pub fn text(&self, lang: crate::Language) -> String {
        if let Some(detail) = &self.detail {
            let rendered = crate::redact::redact_text(&detail.text(lang));
            if !rendered.trim().is_empty()
                && !(lang == crate::Language::English
                    && rendered.chars().any(|c| {
                        ('\u{4E00}'..='\u{9FFF}').contains(&c)
                            || ('\u{3400}'..='\u{4DBF}').contains(&c)
                    }))
            {
                return rendered;
            }
            return self.kind.fallback_text(lang).to_owned();
        }
        if lang == crate::Language::Hans {
            return self.message.clone();
        }
        // 历史库（v38 及之前）或第三方插件未附结构化详情时，对英文界面避免输出空串或底层纯中文串
        if self.message.trim().is_empty()
            || (lang == crate::Language::English
                && self.message.chars().any(|c| {
                    ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
                }))
        {
            return self.kind.fallback_text(lang).to_owned();
        }
        self.message.clone()
    }

    /// 核心报的错误；若内嵌了插件回调错误，按插件错误归类。
    pub fn of(error: &CoreError) -> Failure {
        Self::classify(error, |_| FailureKind::Mp4Unsupported)
    }

    /// 网页视频只能改用 MKV，缺少关键帧等与容器无关的问题须直接显示原因。
    pub(crate) fn of_web(error: &CoreError) -> Failure {
        Self::classify(error, web_merge)
    }

    fn classify(error: &CoreError, merge: fn(&MergeUnsupported) -> FailureKind) -> Failure {
        if let Some(plugin) = crate::service::hooks::plugin_hook_error(error) {
            return Failure::of_plugin(plugin);
        }
        let detail = FailureDetail::from_core(error);
        Failure {
            kind: FailureKind::classify(error, merge),
            message: crate::redact::redact_text(&error.to_string()),
            detail: Some(Box::new(detail)),
        }
    }

    /// Cookie 错误的细类随任务保存，浏览器名称等插件原文单独保留。
    pub(crate) fn of_plugin(error: &PluginError) -> Failure {
        let redact = crate::redact::redact_text;
        match error {
            PluginError::Connection {
                fault,
                direct,
                detail,
            } => {
                let conn = Connection::from(*fault);
                let redacted_detail = redact(detail);
                let message = conn.explain(*direct, &redacted_detail);
                Failure {
                    kind: FailureKind::of_plugin(error),
                    message: redact(&message),
                    detail: Some(Box::new(FailureDetail::Connection {
                        kind: conn.into_detail_kind(),
                        direct: *direct,
                        detail: redacted_detail,
                    })),
                }
            }
            PluginError::Replacing => Failure::with_detail(
                FailureKind::of_plugin(error),
                FailureDetail::PluginReplacing,
            ),
            PluginError::TimedOut(secs) => Failure::with_detail(
                FailureKind::of_plugin(error),
                FailureDetail::PluginTimedOut { secs: *secs },
            ),
            PluginError::Crashed(detail) | PluginError::CollateralReset(detail) => {
                Failure::with_detail(
                    FailureKind::of_plugin(error),
                    FailureDetail::PluginCrashed {
                        detail: redact(detail),
                    },
                )
            }
            PluginError::Broken(detail) => Failure::with_detail(
                FailureKind::of_plugin(error),
                FailureDetail::PluginBroken {
                    detail: redact(detail),
                },
            ),
            PluginError::System(detail) => Failure::with_detail(
                FailureKind::of_plugin(error),
                FailureDetail::PluginSystem {
                    detail: redact(detail),
                },
            ),
            PluginError::Cancelled => {
                Failure::with_detail(FailureKind::of_plugin(error), FailureDetail::Cancelled)
            }
            PluginError::Drm(msg) if msg.trim().is_empty() => {
                Failure::with_detail(FailureKind::of_plugin(error), FailureDetail::DrmProtected)
            }
            _ => Failure {
                kind: FailureKind::of_plugin(error),
                message: redact(&error.to_string()),
                detail: None,
            },
        }
    }

    /// 准备时自己取任务的地址（认它是什么）报的错误：连接失败的照 [`Connection::explain`] 写说明，`direct` 为这次
    /// 没走代理；其余同 [`Failure::of`]。
    pub(crate) fn of_identify(error: &CoreError, direct: bool) -> Failure {
        let failure = Failure::of(error);
        let (fault, raw_detail) = match error {
            CoreError::Http {
                kind: HttpErrorKind::Connect(d),
                ..
            } => (Connection::Unreachable, d.clone()),
            CoreError::Http {
                kind: HttpErrorKind::Timeout,
                ..
            } => (Connection::Unreachable, "timeout".to_owned()),
            CoreError::Http {
                kind: HttpErrorKind::Proxy(d),
                ..
            } => (Connection::Proxy, d.clone()),
            _ => return failure,
        };
        let redacted_detail = crate::redact::redact_text(&raw_detail);
        Failure {
            kind: failure.kind,
            message: fault.explain(direct, &failure.message),
            detail: Some(Box::new(FailureDetail::Connection {
                kind: fault.into_detail_kind(),
                direct,
                detail: redacted_detail,
            })),
        }
    }
}

/// 连接失败的细类：自己取地址的错误与插件报的都归到这几种，怎么办的说明只在 [`Connection::explain`] 写。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connection {
    /// 连上后被中断
    Reset,
    /// 连接没建成：连不上、超时
    Unreachable,
    /// 代理拒绝或要认证
    Proxy,
}

impl From<ConnectionFault> for Connection {
    fn from(fault: ConnectionFault) -> Connection {
        match fault {
            ConnectionFault::Reset => Connection::Reset,
            ConnectionFault::Unreachable => Connection::Unreachable,
            ConnectionFault::Proxy => Connection::Proxy,
        }
    }
}

impl Connection {
    pub(crate) fn into_detail_kind(self) -> ConnectionKind {
        match self {
            Connection::Reset => ConnectionKind::Reset,
            Connection::Unreachable => ConnectionKind::Unreachable,
            Connection::Proxy => ConnectionKind::Proxy,
        }
    }

    /// 按指定语言生成连接失败说明。
    pub(crate) fn explain_for(self, direct: bool, detail: &str, lang: crate::Language) -> String {
        crate::failure_detail::explain_connection(self.into_detail_kind(), direct, detail, lang)
    }

    /// 给用户看的说明：`detail` 为底层的原文，`direct` 为这次没走代理。直连时被中断或连不上多为网站在本地网络被
    /// 拦截，写改用代理；经代理时多为这个出口连不上网站或被它拦截，写换节点。经 SOCKS 代理时，代理本身连不上与节点
    /// 连不上网站分不出；直连时的代理出错只能是网站或中间设备回的 407，照原文。
    pub(crate) fn explain(self, direct: bool, detail: &str) -> String {
        self.explain_for(direct, detail, crate::Language::Hans)
    }
}

/// 直播尚未开始或主播当前未开播/已下播的细分状态（用于区分点播被删与直播间暂未开播）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOfflineState {
    /// 直播预约中，尚未到达开播时间
    Upcoming,
    /// 主播当前未开播或直播已结束
    Offline,
}

/// 判断失败原因是否表示直播间当前未开播、已下播或尚未开始（无站点硬编码，按通用语义识别）。
pub fn live_offline_state(failure: &Failure) -> Option<LiveOfflineState> {
    if failure.kind != FailureKind::WebGone {
        return None;
    }
    let message = failure.message.trim();
    if message.is_empty() {
        return None;
    }
    let lower = message.to_ascii_lowercase();
    if message.contains("直播尚未开始")
        || lower.contains("live event will begin")
        || lower.contains("will begin in")
        || lower.contains("premieres in")
        || lower.contains("upcoming live")
        || lower.contains("scheduled live")
    {
        return Some(LiveOfflineState::Upcoming);
    }
    if message.contains("当前未开播")
        || message.contains("直播已结束")
        || lower.contains("not currently live")
        || lower.contains("is not live")
        || lower.contains("channel is offline")
        || lower.contains("stream is offline")
        || lower.contains("user is offline")
        || lower.contains("currently offline")
        || lower.contains("broadcast has ended")
        || lower.contains("live stream has ended")
        || lower.contains("live event has ended")
        || lower.contains("live stream recording is not available")
        || lower.contains("this live stream is offline")
    {
        return Some(LiveOfflineState::Offline);
    }
    None
}

/// 已定下的下载任务是否因下载地址过期、签名失效或上游返回网页而非目标文件/媒体而停在待换源恢复态（稿 R2）。
/// 未定下的任务（[`crate::Kind::Pending`]）与直播录制不在此列；AES-128 解密填充/密钥长度错误或清单标签语法损坏等非网页
/// `Malformed` 保留原始错误说明，不归入地址过期。
pub fn is_expired_download(task: &crate::Task) -> bool {
    let replaceable_kind = match &task.spec.kind {
        crate::Kind::File(_) => true,
        crate::Kind::Web(web) => !web.page_tracks(),
        crate::Kind::Hls(hls) => !hls.live,
        crate::Kind::Pending(_)
        | crate::Kind::FlvLive(_)
        | crate::Kind::Torrent(_)
        | crate::Kind::Cloud(_) => false,
    };
    if !replaceable_kind || task.work_dir.is_none() {
        return false;
    }
    match &task.status {
        crate::Status::Failed(failure) => match failure.kind {
            FailureKind::Status(401 | 403 | 410)
            | FailureKind::NotExpected
            | FailureKind::WebDenied => true,
            FailureKind::Malformed => {
                matches!(
                    failure.detail.as_deref(),
                    Some(FailureDetail::ExpectedMediaGotPage)
                ) || malformed_looks_like_expired_page(&failure.message)
            }
            _ => false,
        },
        _ => false,
    }
}

fn malformed_looks_like_expired_page(message: &str) -> bool {
    if message.contains("不是 HLS 播放列表：第一行应为 #EXTM3U")
        || message.contains("重定向失败：")
        || message.contains("地址返回的是网页")
    {
        return true;
    }
    if message.contains("不是 TS 或可识别的打包音频") || message.contains("不是 fMP4")
    {
        let lower = message.to_ascii_lowercase();
        return lower.contains("<!doctype")
            || lower.contains("<html")
            || lower.contains("<?xml")
            || lower.contains("<error");
    }
    false
}

/// 探测的错误 `error` 说明地址可能是网页、值得在网页引擎里打开看看：取到的不是播放列表（没有 `#EXTM3U`：网页、视频
/// 文件之类），或被拒（403、503：网站对不是浏览器发的请求常这样回，如人机验证、按请求特征拦截；也可能就是拒绝，如
/// 防盗链的地址）。是哪一层（来源本身，还是主播放列表里的变体）的看错误里的地址。
pub fn maybe_a_page(error: &CoreError) -> bool {
    match error {
        CoreError::Playlist { cause, .. } => **cause == hs_m3u8_core::hls::Malformed::NotAPlaylist,
        CoreError::Http {
            kind: hs_m3u8_core::HttpErrorKind::Status(403 | 503),
            ..
        } => true,
        _ => false,
    }
}

/// 失败的种类：调用方据此决定怎么提示、能不能重试、该不该先改请求头或换输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 服务器回了这个 HTTP 状态码（如 403：多要带上 Referer、Cookie 之类的请求头）
    Status(u16),
    /// 连不上、超时、传输中断、内容没写完，或代理出错
    Network,
    /// 服务器的证书不受信任
    Certificate,
    /// 读写本机的文件出错（含写 MP4 时），或读不到所在的盘
    Disk,
    /// 输出路径、或要用的任务目录上已有别的东西
    OutputTaken,
    /// 来源与任务目录里已下载的不是同一份内容（换了内容、换了一档、轨道变了、直播接不上之前录的；文件任务续传时文件
    /// 变了）：已下的不能沿用，只能放弃后重新下载
    SourceChanged,
    /// 文件任务第一次下载时，地址回的已不是新建前认出的那个文件：多为签名地址过期或登录状态失效后换成了错误页、登录页。
    /// 更新请求头（Cookie 等）或换一个新链接重新新建
    NotExpected,
    /// 取到的不是播放列表、分片或 key 该有的样子：多为源站返回了错误页或登录页
    Malformed,
    /// 直播长时间录不到新分片
    Stalled,
    /// 没有可写出的：直播没录到可合并的分片，或只写出已录的时任务目录里是点播的下载；接着下载或录制可以，再写出也一样
    NothingToWrite,
    /// 内容无法写入 MP4。可保留分片改存本地 HLS，网页视频可改用 MKV。
    Mp4Unsupported,
    /// 来源用了不支持的特性或形式：DRM 等加密、只有关键帧的轨、增量更新的播放列表、不是 HLS；网页视频的播放列表、
    /// 直播、没有能下的格式
    Unsupported,
    /// 再试也一样的其余失败：任务目录认不出、参数不对、重定向过多、服务器不照范围请求回应、合并时内容不对等
    Unrecoverable,
    /// 云离线：网盘的登录失效了（令牌被拒、账号退出了或没登录），要重新登录后再继续
    CloudLogin,
    /// 云离线：网盘的离线次数、空间或传输额度用尽，等额度恢复或升级会员后再继续
    CloudQuota,
    /// 云离线：网盘上的离线下载失败了（没有资源、违规内容等，原因照网盘给的）
    CloudFailed,
    /// 云离线：网盘回的内容认不出（接口变了），要升级应用
    CloudApi,
    /// 下完的文件坏了，已删掉，再继续时重下它：云离线的与网盘给的 GCID 不符，网页视频的一路合并时读不出
    Integrity,
    /// 网页视频：网站要登录（或登录过期了），登录这个网站后再继续
    WebLogin,
    /// 网页视频：网站按地区限制，换个代理（出口）后再继续
    WebGeo,
    /// 网页视频：网页解析不了，多为网站改版了、解析它的插件要更新，更新后再继续
    WebExtract,
    /// 网页视频：网站说视频不可用了（删了、转为私密等），或网页现在是另一个视频：只能放弃或另建
    WebGone,
    /// 网页视频：网站这次给的格式里认不出选中的画质（没了、编号移位、内容重新编码过）。网站有时少给一些格式，再试可能
    /// 就有；一直认不出只能放弃后重新新建
    WebChanged,
    /// 网页视频：自己下时网站拒绝了这次给的下载地址（401、403、404、410 或大小不符），换过几次直链仍然这样。继续时
    /// 重新解析；要登录的补上登录后的 Cookie
    WebDenied,
    /// 网页视频：解析时网站拦下了这个出口（网页或接口回 403、412：多为出口 IP 被风控，如 B 站对境外代理）。换直连或
    /// 别的出口、登录后再继续
    WebBlocked,
    /// 网页视频：插件设置里选的浏览器的 Cookie 没读出或没读全（没装、钥匙串没给钥匙、Windows 上加密了等），还没向网站
    /// 发请求。照说明处理或改选浏览器后再继续
    WebCookies(Option<CookieReason>),
    /// 网页视频：同上，系统不让读浏览器的数据目录（macOS 上缺完全磁盘访问权限）：给了权限后再继续
    WebCookiesDenied,
    /// 插件没装、停用了、进程起不来，或它的回应不合协议：装上或重装这个插件后再继续
    Plugin,
    /// 其余（任务目录正被别的任务或没做完的放弃占着、本机建不出 HTTP 客户端、不经暂停的取消）
    Other,
}

fn web_merge(reason: &MergeUnsupported) -> FailureKind {
    use hs_m3u8_core::remux::Container;
    match reason {
        MergeUnsupported::Codec {
            container: Container::Mp4,
            ..
        }
        | MergeUnsupported::Mp3SampleRate { .. }
        | MergeUnsupported::SubtitleTooLong { .. }
        | MergeUnsupported::Eac3ShortFrames { .. }
        | MergeUnsupported::Eac3Substreams { .. } => FailureKind::Mp4Unsupported,
        _ => FailureKind::Unsupported,
    }
}

impl FailureKind {
    pub fn of(error: &CoreError) -> FailureKind {
        Self::classify(error, |_| FailureKind::Mp4Unsupported)
    }

    fn classify(error: &CoreError, merge: fn(&MergeUnsupported) -> FailureKind) -> FailureKind {
        if let Some(plugin) = crate::service::hooks::plugin_hook_error(error) {
            return FailureKind::of_plugin(plugin);
        }
        match error {
            CoreError::Http { kind, .. } => FailureKind::of_http(kind),
            CoreError::Segment { cause, .. } | CoreError::Key { cause, .. } => {
                Self::classify(cause, merge)
            }
            CoreError::Cleanup { failure, .. } => Self::classify(failure, merge),
            // 调接口（网盘）没拿到完整的响应：按原因
            CoreError::Call { cause, .. } => Self::classify(cause, merge),
            CoreError::LiveStalled { cause, .. } => match cause {
                // 刷新或下载一直被服务器拒绝时按状态码
                StallReason::RefreshFailed(RefreshReason::Http(failure))
                | StallReason::Unrecordable(FetchFailure::Http(failure)) => match failure.kind {
                    HttpErrorKind::Status(code) => FailureKind::Status(code),
                    _ => FailureKind::Stalled,
                },
                StallReason::RefreshFailed(
                    RefreshReason::Empty
                    | RefreshReason::Truncated
                    | RefreshReason::Syntax { .. }
                    | RefreshReason::Mpd { .. }
                    | RefreshReason::NotAPlaylist,
                )
                | StallReason::RefreshPending
                | StallReason::Unrecordable(FetchFailure::Incomplete | FetchFailure::Rejected(_))
                | StallReason::TrackStopped(_) => FailureKind::Stalled,
            },
            CoreError::Incomplete { .. } | CoreError::SystemProxy(_) => FailureKind::Network,
            CoreError::Io { .. }
            | CoreError::VolumeUnavailable { .. }
            | CoreError::NoSpace { .. } => FailureKind::Disk,
            CoreError::NotExpected { .. } => FailureKind::NotExpected,
            CoreError::Remux(error) => FailureKind::of_remux(error),
            CoreError::OutputExists(_) | CoreError::OutputOccupied { .. } => {
                FailureKind::OutputTaken
            }
            CoreError::WorkDir { problem, .. } => match problem {
                WorkDirProblem::NotEmpty => FailureKind::OutputTaken,
                WorkDirProblem::KindMismatch { .. }
                | WorkDirProblem::PreferenceChanged
                | WorkDirProblem::TracksMismatch
                | WorkDirProblem::PlanChanged
                | WorkDirProblem::SelectionGone
                | WorkDirProblem::SourceUnverified
                | WorkDirProblem::FileChanged
                | WorkDirProblem::Unaligned { .. } => FailureKind::SourceChanged,
                WorkDirProblem::Locked => FailureKind::Other,
                WorkDirProblem::NotLiveRecording => FailureKind::NothingToWrite,
                WorkDirProblem::Corrupt(_) | WorkDirProblem::UnsupportedVersion { .. } => {
                    FailureKind::Unrecoverable
                }
            },
            CoreError::Select(_) => FailureKind::SourceChanged,
            CoreError::Playlist { .. }
            | CoreError::Mpd { .. }
            | CoreError::KeyLength { .. }
            | CoreError::Integrity { .. } => FailureKind::Malformed,
            CoreError::Unsupported(unsupported) => match unsupported {
                Unsupported::Merge(reason) => merge(reason),
                Unsupported::EmptyPlaylist(_)
                | Unsupported::NoTargetDuration(_)
                | Unsupported::Encryption { .. }
                | Unsupported::KeyWithoutUri(_)
                | Unsupported::IFramesOnly { .. }
                | Unsupported::DeltaUpdate { .. }
                | Unsupported::Hls(_)
                | Unsupported::Dash { .. }
                | Unsupported::NoSegmentIndex(_)
                | Unsupported::SubtitleFormat { .. }
                | Unsupported::InitChangesWithinGroup { .. }
                | Unsupported::DiscontinuityMismatch { .. }
                | Unsupported::NoMergeableGroup(_)
                | Unsupported::Fmp4BaseDataOffset { .. }
                | Unsupported::TsInit(_) => FailureKind::Unsupported,
            },
            // 地址多半指向视频文件或直播流，不是 HLS
            CoreError::NotMediaPlaylist { .. } | CoreError::ResponseTooLarge { .. } => {
                FailureKind::Unsupported
            }
            CoreError::NothingRecorded => FailureKind::NothingToWrite,
            CoreError::ClipBeyondEnd { .. }
            | CoreError::ClipLive
            | CoreError::InvalidInput(_)
            | CoreError::LiveNotEnabled
            | CoreError::BaseFileMismatch { .. }
            | CoreError::Hook { .. } => FailureKind::Unrecoverable,
            CoreError::HttpClientInit(_) | CoreError::Cancelled => FailureKind::Other,
        }
    }

    fn of_http(kind: &HttpErrorKind) -> FailureKind {
        match kind {
            HttpErrorKind::Status(code) => FailureKind::Status(*code),
            HttpErrorKind::Timeout
            | HttpErrorKind::Connect(_)
            | HttpErrorKind::Transport(_)
            | HttpErrorKind::Proxy(_) => FailureKind::Network,
            HttpErrorKind::Certificate(_) => FailureKind::Certificate,
            // 重定向打转、次数过多多为登录状态不对（缺 Cookie），与取到登录页同类
            HttpErrorKind::Redirect(_) => FailureKind::Malformed,
            // 断点续传中途服务器忽略 Range 直接回了整个响应（常见于签名或登录失效后跳转到 200 登录页）
            HttpErrorKind::RangeIgnored(_) => FailureKind::NotExpected,
            HttpErrorKind::RangeMismatch(_) | HttpErrorKind::InvalidRequest(_) => {
                FailureKind::Unrecoverable
            }
        }
    }

    /// 插件解析或代下报的错误对应的 [`FailureKind`]。取消算其余：任务里的取消即暂停，由调用方先分出去。
    pub fn of_plugin(error: &PluginError) -> FailureKind {
        match error {
            PluginError::Login(_) => FailureKind::WebLogin,
            PluginError::AccountRequired {
                reason: solen_plugin::AccountReason::Forbidden,
                ..
            } => FailureKind::WebDenied,
            PluginError::AccountRequired { .. } => FailureKind::WebLogin,
            PluginError::Geo(_) => FailureKind::WebGeo,
            PluginError::Unavailable(_) => FailureKind::WebGone,
            PluginError::Drm(_) => FailureKind::Unsupported,
            PluginError::Changed(_) => FailureKind::WebChanged,
            PluginError::RateLimited(_) => FailureKind::Status(429),
            PluginError::Blocked(_) => FailureKind::WebBlocked,
            PluginError::Cookies {
                reason: CookieReason::Denied,
                ..
            } => FailureKind::WebCookiesDenied,
            PluginError::Cookies { reason, .. } => FailureKind::WebCookies(Some(*reason)),
            PluginError::Proxy(_)
            | PluginError::Network(_)
            | PluginError::Connection { .. }
            | PluginError::TimedOut(_) => FailureKind::Network,
            PluginError::Broken(_) | PluginError::Crashed(_) | PluginError::CollateralReset(_) => {
                FailureKind::Plugin
            }
            PluginError::Disk(_) => FailureKind::Disk,
            PluginError::Unsupported(_) | PluginError::Other(_) => FailureKind::WebExtract,
            PluginError::System(_) | PluginError::Replacing | PluginError::Cancelled => {
                FailureKind::Other
            }
        }
    }

    /// 合并完整文件时，核心将容器限制也放在 Remux 错误中。
    fn of_remux(error: &RemuxError) -> FailureKind {
        match error {
            RemuxError::Io { .. } | RemuxError::OpenOutput { .. } => FailureKind::Disk,
            RemuxError::Unsupported(reason) => web_merge(reason),
            RemuxError::Cancelled => FailureKind::Other,
            RemuxError::Subtitle { .. } | RemuxError::EmptyClip | RemuxError::ClipBeyondEnd { .. }
            | RemuxError::NoGroups
            | RemuxError::StreamsCount { .. }
            | RemuxError::TrackCount { .. }
            | RemuxError::EmptyTrack { .. }
            | RemuxError::InvalidGaps { .. }
            | RemuxError::EmptyGroup { .. }
            | RemuxError::NonUtf8Path(_)
            | RemuxError::Unrecognized(_)
            | RemuxError::Fmp4 { .. }
            | RemuxError::Fmp4OpenEnded { .. }
            | RemuxError::OpenInput { .. }
            | RemuxError::DuplicateVideo { .. }
            | RemuxError::UnplacedPacket { .. }
            | RemuxError::RejectedOptions(_)
            | RemuxError::Read { .. }
            | RemuxError::Mux(_)
            | RemuxError::Reread { .. }
            | RemuxError::VerifyStreams { .. }
            | RemuxError::VerifyPackets { .. }
            // 只有合并完整文件时才有（网页视频的音视频）
            | RemuxError::NoInputs
            | RemuxError::OutputIsInput { .. }
            | RemuxError::MissingStream { .. }
            | RemuxError::AudioIndexOutOfRange { .. }
            | RemuxError::FileFormat { .. }
            | RemuxError::EmptyInput { .. } => FailureKind::Unrecoverable,
        }
    }

    /// 当历史失败记录缺少结构化详情时的三语兜底说明。
    pub(crate) fn fallback_text(self, lang: crate::Language) -> &'static str {
        use crate::Language::{English, Hans, Hant};
        match (self, lang) {
            (FailureKind::Status(401 | 403), Hans) => "服务器拒绝了访问请求",
            (FailureKind::Status(401 | 403), Hant) => "伺服器拒絕了存取請求",
            (FailureKind::Status(401 | 403), English) => "The server rejected the request",
            (FailureKind::Status(404 | 410), Hans) => "远端资源不存在或链接已失效",
            (FailureKind::Status(404 | 410), Hant) => "遠端資源不存在或連結已失效",
            (FailureKind::Status(404 | 410), English) => {
                "The remote resource is no longer available"
            }
            (FailureKind::Status(_), Hans) => "服务器返回异常状态码",
            (FailureKind::Status(_), Hant) => "伺服器回傳異常狀態碼",
            (FailureKind::Status(_), English) => "Unexpected HTTP response status",
            (FailureKind::Network, Hans) => "网络连接失败或传输中断",
            (FailureKind::Network, Hant) => "網路連線失敗或傳輸中斷",
            (FailureKind::Network, English) => "Network connection failed or interrupted",
            (FailureKind::Certificate, Hans) => "服务器 TLS 证书校验失败",
            (FailureKind::Certificate, Hant) => "伺服器 TLS 憑證驗證失敗",
            (FailureKind::Certificate, English) => "Server TLS certificate verification failed",
            (FailureKind::Disk, Hans) => "本地磁盘读写出错",
            (FailureKind::Disk, Hant) => "本機磁碟讀寫出錯",
            (FailureKind::Disk, English) => "Local disk I/O error",
            (FailureKind::OutputTaken, Hans) => "保存位置已有同名文件或文件夹",
            (FailureKind::OutputTaken, Hant) => "儲存位置已有同名檔案或資料夾",
            (FailureKind::OutputTaken, English) => "Output path is already occupied",
            (FailureKind::SourceChanged, Hans) => "远端内容与已下载数据不一致",
            (FailureKind::SourceChanged, Hant) => "遠端內容與已下載資料不一致",
            (FailureKind::SourceChanged, English) => "Source no longer matches downloaded data",
            (FailureKind::NotExpected, Hans) => "远端地址返回的文件已变更",
            (FailureKind::NotExpected, Hant) => "遠端位址回傳的檔案已變更",
            (FailureKind::NotExpected, English) => "Remote file changed from expected content",
            (FailureKind::Malformed, Hans) => "返回的内容不是有效的媒体数据",
            (FailureKind::Malformed, Hant) => "回傳的內容不是有效的媒體資料",
            (FailureKind::Malformed, English) => "Response did not contain valid media data",
            (FailureKind::Stalled, Hans) => "直播长时间没有新分片",
            (FailureKind::Stalled, Hant) => "直播長時間沒有新分片",
            (FailureKind::Stalled, English) => "Live stream stalled without new segments",
            (FailureKind::NothingToWrite, Hans) => "尚未录到可写出的分片",
            (FailureKind::NothingToWrite, Hant) => "尚未錄到可輸出的分片",
            (FailureKind::NothingToWrite, English) => "No recorded segments available to save",
            (FailureKind::Mp4Unsupported, Hans) => "当前编码无法写入 MP4 容器",
            (FailureKind::Mp4Unsupported, Hant) => "目前編碼無法寫入 MP4 容器",
            (FailureKind::Mp4Unsupported, English) => "Stream codecs are incompatible with MP4",
            (FailureKind::Unsupported, Hans) => "不支持该来源或媒体特性",
            (FailureKind::Unsupported, Hant) => "不支援該來源或媒體特性",
            (FailureKind::Unsupported, English) => "Unsupported source or media feature",
            (FailureKind::Unrecoverable, Hans) => "任务参数或状态不满足继续条件",
            (FailureKind::Unrecoverable, Hant) => "任務參數或狀態不滿足繼續條件",
            (FailureKind::Unrecoverable, English) => "Task cannot continue with current state",
            (FailureKind::CloudLogin, Hans) => "云端网盘登录已过期",
            (FailureKind::CloudLogin, Hant) => "雲端硬碟登入已過期",
            (FailureKind::CloudLogin, English) => "Cloud storage session expired",
            (FailureKind::CloudQuota, Hans) => "云端网盘额度已用尽",
            (FailureKind::CloudQuota, Hant) => "雲端硬碟額度已用盡",
            (FailureKind::CloudQuota, English) => "Cloud storage quota exhausted",
            (FailureKind::CloudFailed, Hans) => "云端离线下载未完成",
            (FailureKind::CloudFailed, Hant) => "雲端離線下載未完成",
            (FailureKind::CloudFailed, English) => "Cloud offline download failed",
            (FailureKind::CloudApi, Hans) => "无法识别云端服务响应",
            (FailureKind::CloudApi, Hant) => "無法識別雲端服務回應",
            (FailureKind::CloudApi, English) => "Unrecognized cloud service response",
            (FailureKind::Integrity, Hans) => "文件完整性校验未通过",
            (FailureKind::Integrity, Hant) => "檔案完整性驗證未通過",
            (FailureKind::Integrity, English) => "File integrity verification failed",
            (FailureKind::WebLogin, Hans) => "网站要求登录后访问",
            (FailureKind::WebLogin, Hant) => "網站要求登入後存取",
            (FailureKind::WebLogin, English) => "Sign-in is required to access this content",
            (FailureKind::WebGeo, Hans) => "网站限制了当前访问地区",
            (FailureKind::WebGeo, Hant) => "網站限制了目前存取地區",
            (FailureKind::WebGeo, English) => "Content is restricted in your current region",
            (FailureKind::WebExtract, Hans) => "无法从网页提取媒体信息",
            (FailureKind::WebExtract, Hant) => "無法從網頁擷取媒體資訊",
            (FailureKind::WebExtract, English) => "Could not extract media from the web page",
            (FailureKind::WebGone, Hans) => "目标视频已不可用",
            (FailureKind::WebGone, Hant) => "目標影片已不可用",
            (FailureKind::WebGone, English) => "The video is no longer available",
            (FailureKind::WebChanged, Hans) => "来源不再提供所选画质",
            (FailureKind::WebChanged, Hant) => "來源不再提供所選畫質",
            (FailureKind::WebChanged, English) => "Selected quality is no longer offered",
            (FailureKind::WebDenied, Hans) => "网站拒绝了媒体下载地址",
            (FailureKind::WebDenied, Hant) => "網站拒絕了媒體下載位址",
            (FailureKind::WebDenied, English) => "The site rejected the media download URL",
            (FailureKind::WebBlocked, Hans) => "网站风控拦截了当前请求",
            (FailureKind::WebBlocked, Hant) => "網站風控攔截了目前請求",
            (FailureKind::WebBlocked, English) => "The site blocked the request",
            (FailureKind::WebCookies(_) | FailureKind::WebCookiesDenied, Hans) => {
                "无法读取浏览器登录信息"
            }
            (FailureKind::WebCookies(_) | FailureKind::WebCookiesDenied, Hant) => {
                "無法讀取瀏覽器登入資訊"
            }
            (FailureKind::WebCookies(_) | FailureKind::WebCookiesDenied, English) => {
                "Could not read browser sign-in cookies"
            }
            (FailureKind::Plugin, Hans) => "所需插件未就绪或运行异常",
            (FailureKind::Plugin, Hant) => "所需外掛未就緒或執行異常",
            (FailureKind::Plugin, English) => "Required plugin is unavailable or failed",
            (FailureKind::Other, Hans) => "下载失败",
            (FailureKind::Other, Hant) => "下載失敗",
            (FailureKind::Other, English) => "Download failed",
        }
    }

    /// 用户处理了外面的情况（网络恢复、腾出空间、挪走挡路的文件、重新登录网盘、等网盘额度恢复）后再试，有没有可能
    /// 成功；不需要处理什么的暂时性故障（408、429、5xx、超时、停滞、云端下载失败、校验不符）同样算，网页视频的要登录、
    /// 地区限制、被拦截、浏览器的 Cookie 没读出、解析失败、被拒、插件没装或坏了（登录、换代理出口、照说明处理或换浏览器、
    /// 给了权限、装上、更新或重装插件之后）与认不出选中的画质（网站有时少给）也算。证书、内容不对、来源变了、放不进 MP4、没有可写出的、不支持、网盘接口变了、网页视频没了与其余再试也
    /// 一样的不算：它们要改请求头、换输出、改为续录、升级应用，或只能放弃。核心的 `Error::retryable` 只说「什么都不改」时，这里多算了要用户先处理的。
    pub fn retry_helps(self) -> bool {
        match self {
            FailureKind::Status(code) => matches!(code, 408 | 429 | 500..=599),
            FailureKind::Network
            | FailureKind::Disk
            | FailureKind::OutputTaken
            | FailureKind::Stalled
            | FailureKind::CloudLogin
            | FailureKind::CloudQuota
            | FailureKind::CloudFailed
            | FailureKind::Integrity
            | FailureKind::WebLogin
            | FailureKind::WebGeo
            | FailureKind::WebExtract
            | FailureKind::WebChanged
            | FailureKind::WebDenied
            | FailureKind::WebBlocked
            | FailureKind::WebCookies(_)
            | FailureKind::WebCookiesDenied
            | FailureKind::Plugin
            | FailureKind::Other => true,
            FailureKind::WebGone
            | FailureKind::CloudApi
            | FailureKind::Certificate
            | FailureKind::SourceChanged
            | FailureKind::NotExpected
            | FailureKind::Malformed
            | FailureKind::Mp4Unsupported
            | FailureKind::NothingToWrite
            | FailureKind::Unsupported
            | FailureKind::Unrecoverable => false,
        }
    }

    /// 改了请求头再跑可能有不同结果：失败出在请求上（被拒、错误页、网络、停滞），或还没跑出结果（没有可写出的，接着
    /// 录制），或网页视频要登录、被拦截、下载地址被拒（换上登录后的 Cookie）。证书、不支持、放不进 MP4、来源变了、本机磁盘、保存位置被占、
    /// 云离线的各种、网页视频的其余与再试也一样的，与请求头无关（云离线任务没有请求头）。
    pub fn headers_can_change_outcome(self) -> bool {
        match self {
            FailureKind::Status(_)
            | FailureKind::Malformed
            | FailureKind::NotExpected
            | FailureKind::Network
            | FailureKind::Stalled
            | FailureKind::NothingToWrite
            | FailureKind::WebLogin
            | FailureKind::WebDenied
            | FailureKind::WebBlocked
            | FailureKind::Other => true,
            FailureKind::Certificate
            | FailureKind::WebCookies(_)
            | FailureKind::WebCookiesDenied
            | FailureKind::WebGeo
            | FailureKind::WebExtract
            | FailureKind::WebGone
            | FailureKind::WebChanged
            | FailureKind::Plugin
            | FailureKind::CloudLogin
            | FailureKind::CloudQuota
            | FailureKind::CloudFailed
            | FailureKind::CloudApi
            | FailureKind::Integrity
            | FailureKind::Disk
            | FailureKind::OutputTaken
            | FailureKind::SourceChanged
            | FailureKind::Mp4Unsupported
            | FailureKind::Unsupported
            | FailureKind::Unrecoverable => false,
        }
    }

    /// 多半要先改请求头（补上 Referer、Cookie、Authorization）：被服务器拒绝，或取到的是错误页、登录页、重定向打转，
    /// 或文件任务的地址回的已不是之前的文件（登录状态失效）。
    /// 是 [`FailureKind::headers_can_change_outcome`] 的一部分：这里为真的，那里一定为真。
    pub fn headers_likely_missing(self) -> bool {
        matches!(
            self,
            FailureKind::Status(401 | 403) | FailureKind::Malformed | FailureKind::NotExpected
        )
    }

    /// 在存储与控制协议里的写法：`status:<状态码>` 或种类名。存储格式的一部分：存储的 failure 列有 CHECK 列出全部写法，改写法或
    /// 加种类要随表结构一起改（已发布的表结构版本只能追加迁移），旧版本应用因此打不开新写法的存储，而不是读出认不出的行。
    pub fn code(self) -> String {
        match self {
            FailureKind::Status(code) => format!("status:{code}"),
            FailureKind::Network => "network".into(),
            FailureKind::Certificate => "certificate".into(),
            FailureKind::Disk => "disk".into(),
            FailureKind::OutputTaken => "output-taken".into(),
            FailureKind::SourceChanged => "source-changed".into(),
            FailureKind::NotExpected => "not-expected".into(),
            FailureKind::Mp4Unsupported => "mp4-unsupported".into(),
            FailureKind::Unrecoverable => "unrecoverable".into(),
            FailureKind::Malformed => "malformed".into(),
            FailureKind::Stalled => "stalled".into(),
            FailureKind::NothingToWrite => "nothing-to-write".into(),
            FailureKind::Unsupported => "unsupported".into(),
            FailureKind::CloudLogin => "cloud-login".into(),
            FailureKind::CloudQuota => "cloud-quota".into(),
            FailureKind::CloudFailed => "cloud-failed".into(),
            FailureKind::CloudApi => "cloud-api".into(),
            FailureKind::Integrity => "integrity".into(),
            FailureKind::WebLogin => "web-login".into(),
            FailureKind::WebGeo => "web-geo".into(),
            FailureKind::WebExtract => "web-extract".into(),
            FailureKind::WebGone => "web-gone".into(),
            FailureKind::WebChanged => "web-changed".into(),
            FailureKind::WebDenied => "web-denied".into(),
            FailureKind::WebBlocked => "web-blocked".into(),
            FailureKind::WebCookies(_) => "web-cookies".into(),
            FailureKind::WebCookiesDenied => "web-cookies-denied".into(),
            FailureKind::Plugin => "plugin".into(),
            FailureKind::Other => "other".into(),
        }
    }

    /// [`FailureKind::code`] 的反过来；认不出时为 None。
    pub fn parse(code: &str) -> Option<FailureKind> {
        Some(match code {
            "network" => FailureKind::Network,
            "certificate" => FailureKind::Certificate,
            "disk" => FailureKind::Disk,
            "output-taken" => FailureKind::OutputTaken,
            "source-changed" => FailureKind::SourceChanged,
            "not-expected" => FailureKind::NotExpected,
            "mp4-unsupported" => FailureKind::Mp4Unsupported,
            "unrecoverable" => FailureKind::Unrecoverable,
            "malformed" => FailureKind::Malformed,
            "stalled" => FailureKind::Stalled,
            "nothing-to-write" => FailureKind::NothingToWrite,
            "unsupported" => FailureKind::Unsupported,
            "cloud-login" => FailureKind::CloudLogin,
            "cloud-quota" => FailureKind::CloudQuota,
            "cloud-failed" => FailureKind::CloudFailed,
            "cloud-api" => FailureKind::CloudApi,
            "integrity" => FailureKind::Integrity,
            "web-login" => FailureKind::WebLogin,
            "web-geo" => FailureKind::WebGeo,
            "web-extract" => FailureKind::WebExtract,
            "web-gone" => FailureKind::WebGone,
            "web-changed" => FailureKind::WebChanged,
            "web-denied" => FailureKind::WebDenied,
            "web-blocked" => FailureKind::WebBlocked,
            "web-cookies" => FailureKind::WebCookies(None),
            "web-cookies-denied" => FailureKind::WebCookiesDenied,
            "plugin" => FailureKind::Plugin,
            "other" => FailureKind::Other,
            _ => FailureKind::Status(code.strip_prefix("status:")?.parse().ok()?),
        })
    }
}

/// 每一种失败（状态码取一个），存储与写法的测试逐个用。下面的 match 列出全部种类：加种类时它先编译不过，提醒把新种类
/// 也加进列表。
#[cfg(test)]
pub(crate) fn every() -> Vec<FailureKind> {
    let all = vec![
        FailureKind::Status(403),
        FailureKind::Network,
        FailureKind::Certificate,
        FailureKind::Disk,
        FailureKind::OutputTaken,
        FailureKind::SourceChanged,
        FailureKind::NotExpected,
        FailureKind::Malformed,
        FailureKind::Stalled,
        FailureKind::NothingToWrite,
        FailureKind::Mp4Unsupported,
        FailureKind::Unsupported,
        FailureKind::Unrecoverable,
        FailureKind::CloudLogin,
        FailureKind::CloudQuota,
        FailureKind::CloudFailed,
        FailureKind::CloudApi,
        FailureKind::Integrity,
        FailureKind::WebLogin,
        FailureKind::WebGeo,
        FailureKind::WebExtract,
        FailureKind::WebGone,
        FailureKind::WebChanged,
        FailureKind::WebDenied,
        FailureKind::WebBlocked,
        FailureKind::WebCookies(None),
        FailureKind::WebCookiesDenied,
        FailureKind::Plugin,
        FailureKind::Other,
    ];
    for kind in &all {
        match kind {
            FailureKind::Status(_)
            | FailureKind::Network
            | FailureKind::Certificate
            | FailureKind::Disk
            | FailureKind::OutputTaken
            | FailureKind::SourceChanged
            | FailureKind::NotExpected
            | FailureKind::Malformed
            | FailureKind::Stalled
            | FailureKind::NothingToWrite
            | FailureKind::Mp4Unsupported
            | FailureKind::Unsupported
            | FailureKind::Unrecoverable
            | FailureKind::CloudLogin
            | FailureKind::CloudQuota
            | FailureKind::CloudFailed
            | FailureKind::CloudApi
            | FailureKind::Integrity
            | FailureKind::WebLogin
            | FailureKind::WebGeo
            | FailureKind::WebExtract
            | FailureKind::WebGone
            | FailureKind::WebChanged
            | FailureKind::WebDenied
            | FailureKind::WebBlocked
            | FailureKind::WebCookies(_)
            | FailureKind::WebCookiesDenied
            | FailureKind::Plugin
            | FailureKind::Other => {}
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hs_m3u8_core::{HttpFailure, StallReason, Url};

    use super::*;

    fn http(kind: HttpErrorKind) -> CoreError {
        CoreError::Http {
            url: Box::new(Url::parse("https://a.example/x.m3u8").unwrap()),
            kind,
            retry_after: None,
        }
    }

    /// 不是播放列表、被拒（403、503）的可能是网页；空的播放列表、别的状态不是。
    #[test]
    fn pages_and_refusals_may_be_pages() {
        let playlist = |cause| CoreError::Playlist {
            url: Box::new(Url::parse("https://a.example/watch").unwrap()),
            cause: Box::new(cause),
        };
        assert!(maybe_a_page(&playlist(
            hs_m3u8_core::hls::Malformed::NotAPlaylist
        )));
        assert!(!maybe_a_page(&playlist(
            hs_m3u8_core::hls::Malformed::Empty
        )));
        assert!(maybe_a_page(&http(HttpErrorKind::Status(403))));
        assert!(maybe_a_page(&http(HttpErrorKind::Status(503))));
        assert!(!maybe_a_page(&http(HttpErrorKind::Status(404))));
    }

    /// 分片里包着的 403、直播刷新一直 403 都按状态码；其余按种类。
    #[test]
    fn errors_are_classified_through_their_causes() {
        let segment = CoreError::Segment {
            track: 0,
            sequence: 7,
            url: Box::new(Url::parse("https://a.example/7.ts").unwrap()),
            cause: Box::new(http(HttpErrorKind::Status(403))),
        };
        assert_eq!(FailureKind::of(&segment), FailureKind::Status(403));
        let stalled = CoreError::LiveStalled {
            track: 0,
            cause: StallReason::RefreshFailed(RefreshReason::Http(HttpFailure {
                kind: HttpErrorKind::Status(401),
                retry_after: None,
            })),
        };
        assert_eq!(FailureKind::of(&stalled), FailureKind::Status(401));
        assert_eq!(
            FailureKind::of(&http(HttpErrorKind::Timeout)),
            FailureKind::Network
        );
        assert_eq!(
            FailureKind::of(&CoreError::OutputExists(PathBuf::from("/m/a.mp4"))),
            FailureKind::OutputTaken
        );
    }

    /// 再试也一样的不给重试；被拒或取到错误页的要先改请求头。
    #[test]
    fn kinds_tell_whether_retrying_or_headers_help() {
        assert!(FailureKind::Status(503).retry_helps());
        assert!(!FailureKind::Status(404).retry_helps());
        assert!(!FailureKind::Malformed.retry_helps());
        assert!(FailureKind::Malformed.headers_likely_missing());
        assert!(FailureKind::Status(403).headers_likely_missing());
        assert!(!FailureKind::Network.headers_likely_missing());
        assert!(!FailureKind::Unrecoverable.headers_can_change_outcome());
        let unaligned = CoreError::WorkDir {
            path: PathBuf::from("/m/a.hsdl"),
            problem: WorkDirProblem::Unaligned { track: 1 },
        };
        assert_eq!(FailureKind::of(&unaligned), FailureKind::SourceChanged);
    }

    /// 连接失败的说明按走没走代理写怎么办：自己取地址连不上、超时的，与解析时认出细类的同一套。
    #[test]
    fn connection_failures_say_what_to_change_by_the_route() {
        let refused = http(HttpErrorKind::Connect("connection refused".to_owned()));
        let direct = Failure::of_identify(&refused, true);
        assert_eq!(direct.kind, FailureKind::Network);
        assert!(direct.message.contains("改用代理"), "{}", direct.message);
        assert!(direct.message.contains("connection refused"));
        let proxied = Failure::of_identify(&http(HttpErrorKind::Timeout), false);
        assert!(proxied.message.contains("更换节点"), "{}", proxied.message);
        // 别的错误照原样
        let missing = http(HttpErrorKind::Status(404));
        assert_eq!(Failure::of_identify(&missing, true), Failure::of(&missing));
        let reset = Failure::of_plugin(&PluginError::Connection {
            fault: ConnectionFault::Reset,
            direct: true,
            detail: "EOF".to_owned(),
        });
        assert_eq!(reset.kind, FailureKind::Network);
        assert!(reset.message.contains("改用代理") && reset.message.contains("EOF"));
        let rejected = PluginError::Connection {
            fault: ConnectionFault::Proxy,
            direct: false,
            detail: "407".to_owned(),
        };
        assert!(
            Failure::of_plugin(&rejected)
                .message
                .contains("用户名与密码")
        );
    }

    #[test]
    fn dash_errors_and_refresh_reasons_are_classified() {
        let mpd_url = Url::parse("https://a.example/live/manifest.mpd").unwrap();
        assert_eq!(
            FailureKind::of(&CoreError::Mpd {
                url: Box::new(mpd_url.clone()),
                line: 3,
                what: "缺少 Period".to_owned(),
            }),
            FailureKind::Malformed
        );
        assert_eq!(
            FailureKind::of(&CoreError::Unsupported(Unsupported::Dash {
                url: Box::new(mpd_url.clone()),
                line: 5,
                what: hs_m3u8_core::DashFeature::MediaTypes(vec!["video/webm".to_owned()]),
            })),
            FailureKind::Unsupported
        );
        assert_eq!(
            FailureKind::of(&CoreError::Unsupported(Unsupported::NoSegmentIndex(
                Box::new(mpd_url)
            ))),
            FailureKind::Unsupported
        );
        let mpd_refresh = CoreError::LiveStalled {
            track: 0,
            cause: StallReason::RefreshFailed(RefreshReason::Mpd {
                line: 1,
                what: "标签未闭合".to_owned(),
            }),
        };
        assert_eq!(FailureKind::of(&mpd_refresh), FailureKind::Stalled);
    }

    #[test]
    fn codes_round_trip() {
        for kind in every() {
            assert_eq!(FailureKind::parse(&kind.code()), Some(kind));
        }
        assert_eq!(FailureKind::parse("status:x"), None);
        assert_eq!(FailureKind::parse("gone"), None);
    }

    #[test]
    fn live_offline_state_classifies_offline_and_upcoming_without_false_positives() {
        let gone = |msg: &str| Failure::new(FailureKind::WebGone, msg);
        assert_eq!(
            live_offline_state(&gone(
                "[tiktok:live] demo: The channel is not currently live"
            )),
            Some(LiveOfflineState::Offline)
        );
        assert_eq!(
            live_offline_state(&gone("主播当前未开播或直播已结束")),
            Some(LiveOfflineState::Offline)
        );
        assert_eq!(
            live_offline_state(&gone(
                "[youtube] abc: This live event will begin in 30 minutes"
            )),
            Some(LiveOfflineState::Upcoming)
        );
        assert_eq!(
            live_offline_state(&gone("直播尚未开始，请开播后重试")),
            Some(LiveOfflineState::Upcoming)
        );
        assert_eq!(
            live_offline_state(&gone("[youtube] abc: Video unavailable")),
            None
        );
        assert_eq!(
            live_offline_state(&Failure::new(
                FailureKind::Network,
                "The channel is not currently live",
            )),
            None
        );
    }

    #[test]
    fn core_failures_render_consistently_across_all_three_languages() {
        let not_found = Failure::of(&http(HttpErrorKind::Status(404)));
        assert_eq!(
            not_found.text(crate::Language::Hans),
            "请求 https://a.example/x.m3u8 失败：HTTP 状态 404"
        );
        assert_eq!(
            not_found.text(crate::Language::Hant),
            "請求 https://a.example/x.m3u8 失敗：HTTP 狀態 404"
        );
        let en = not_found.text(crate::Language::English);
        assert_eq!(en, "Request to https://a.example/x.m3u8 failed: HTTP 404");
        assert!(en.is_ascii(), "英文错误摘要不得混入中文字符：{en}");

        let clip_beyond = Failure::of(&CoreError::ClipBeyondEnd {
            duration: std::time::Duration::from_secs(12),
        });
        assert!(
            clip_beyond
                .text(crate::Language::English)
                .contains("12.0 s")
        );
        assert!(clip_beyond.text(crate::Language::Hant).contains("時長"));

        let direct_conn =
            Failure::of_identify(&http(HttpErrorKind::Connect("refused".to_owned())), true);
        let en_conn = direct_conn.text(crate::Language::English);
        assert!(en_conn.contains("proxy") && en_conn.contains("refused"));
        assert!(en_conn.is_ascii(), "英文连接说明不得混入中文：{en_conn}");

        for kind in every() {
            let legacy = Failure::new(kind, "历史遗留无结构化详情的中文错误");
            assert!(!legacy.text(crate::Language::Hans).is_empty());
            assert!(!legacy.text(crate::Language::Hant).is_empty());
            let en_fallback = legacy.text(crate::Language::English);
            assert!(!en_fallback.is_empty());
            assert!(
                en_fallback.is_ascii(),
                "历史兜底英文不得含中文 ({kind:?}): {en_fallback}"
            );
        }

        for plugin_err in [
            PluginError::Replacing,
            PluginError::TimedOut(15),
            PluginError::Crashed("进程异常退出".to_owned()),
            PluginError::Broken("缺少入口脚本".to_owned()),
            PluginError::System("无法创建管道".to_owned()),
            PluginError::Cancelled,
            PluginError::Drm(String::new()),
            PluginError::Connection {
                fault: ConnectionFault::Proxy,
                direct: false,
                detail: "407 auth".to_owned(),
            },
        ] {
            let f = Failure::of_plugin(&plugin_err);
            assert!(!f.text(crate::Language::Hans).is_empty());
            assert!(!f.text(crate::Language::Hant).is_empty());
            let en_plugin = f.text(crate::Language::English);
            assert!(
                en_plugin.is_ascii(),
                "插件错误英文不得混入中文: {en_plugin}"
            );
        }

        let raw_cjk = Failure::with_detail(
            FailureKind::Other,
            FailureDetail::Raw {
                text: "底层钩子抛出的中文错误".to_owned(),
            },
        );
        let en_raw = raw_cjk.text(crate::Language::English);
        assert!(
            en_raw.is_ascii() && !en_raw.is_empty(),
            "FailureDetail::Raw 含中文时英文渲染必须回退兜底句: {en_raw}"
        );
    }
}
