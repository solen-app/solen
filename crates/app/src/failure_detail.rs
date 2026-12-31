//! 结构化任务失败详情与三语（简/繁/英）渲染器。
//!
//! 从 `hs-m3u8-core`、网络识别与插件协议的强类型错误直接提取结构化字段并随任务持久化，
//! 避免界面层透传底层硬编码简体中文错误串；运行时切换语言或重启应用后均可实时按生效语言渲染。

use hs_m3u8_core::{
    DashFeature, Error as CoreError, FetchFailure, HlsUnsupported, HttpErrorKind, IntegrityFailure,
    JobType, MergeUnsupported, RefreshReason, StallReason, Unsupported, WorkDirProblem, bare_url,
};
use serde::{Deserialize, Serialize};

use crate::Language;

/// 细粒度的 HTTP 失败种类（脱敏、可持久化、三语渲染）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HttpFailureDetail {
    Status { code: u16 },
    RangeIgnored { code: u16 },
    RangeMismatch { content_range: Option<String> },
    Timeout,
    Certificate { detail: String },
    Redirect { detail: String },
    Connect { detail: String },
    Proxy { detail: String },
    InvalidRequest { detail: String },
    Transport { detail: String },
}

/// 连接故障方向分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionKind {
    Reset,
    Unreachable,
    Proxy,
}

/// 任务失败的结构化详情（与 `FailureKind` 正交，负责精确三语文本渲染）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum FailureDetail {
    Http {
        url: String,
        http: HttpFailureDetail,
    },
    Segment {
        track: usize,
        sequence: u64,
        url: String,
        cause: Box<FailureDetail>,
    },
    Key {
        url: String,
        cause: Box<FailureDetail>,
    },
    KeyLength {
        url: String,
        length: usize,
    },
    Playlist {
        url: String,
        detail: String,
    },
    Mpd {
        url: String,
        line: u32,
        detail: String,
    },
    NotMediaPlaylist {
        url: String,
    },
    Select {
        detail: String,
    },
    LiveNotEnabled,
    ClipBeyondEnd {
        duration_ms: u64,
    },
    ClipLive,
    UnsupportedEmptyPlaylist {
        url: String,
    },
    UnsupportedNoTargetDuration {
        url: String,
    },
    UnsupportedEncryption {
        url: String,
        line: usize,
    },
    UnsupportedDash {
        url: String,
        line: u32,
        feature: String,
    },
    UnsupportedNoSegmentIndex {
        url: String,
    },
    UnsupportedKeyWithoutUri {
        url: String,
    },
    UnsupportedIFramesOnly {
        url: String,
    },
    UnsupportedDeltaUpdate {
        url: String,
    },
    UnsupportedMerge {
        detail: String,
    },
    UnsupportedSubtitleFormat {
        url: String,
    },
    UnsupportedHls {
        detail: String,
    },
    UnsupportedInitChangesWithinGroup {
        track: usize,
        discontinuity: u64,
    },
    UnsupportedDiscontinuityMismatch {
        track: usize,
    },
    UnsupportedNoMergeableGroup {
        url: String,
    },
    UnsupportedFmp4BaseDataOffset {
        url: String,
        at: u64,
    },
    UnsupportedTsInit {
        url: String,
    },
    UnsupportedOther {
        detail: String,
    },
    ResponseTooLarge {
        url: String,
        limit: u64,
    },
    Integrity {
        url: String,
        detail: String,
    },
    Incomplete {
        url: String,
    },
    OutputExists {
        path: String,
    },
    OutputOccupied {
        path: String,
    },
    WorkDirNotEmpty {
        path: String,
    },
    WorkDirLocked {
        path: String,
    },
    WorkDirCorrupt {
        path: String,
        detail: String,
    },
    WorkDirUnsupportedVersion {
        file: String,
        found: u32,
        supported: u32,
    },
    WorkDirKindMismatch {
        recorded_live: bool,
        current_live: bool,
    },
    WorkDirNotLiveRecording,
    WorkDirPreferenceChanged,
    WorkDirTracksMismatch,
    WorkDirPlanChanged,
    WorkDirSelectionGone,
    WorkDirSourceUnverified,
    WorkDirFileChanged,
    WorkDirUnaligned {
        track: usize,
    },
    NothingRecorded,
    NotExpected {
        url: String,
    },
    NoSpace {
        path: String,
        needed: u64,
        available: u64,
    },
    LiveStalled {
        track: usize,
        status: Option<u16>,
    },
    Io {
        path: String,
        detail: String,
    },
    VolumeUnavailable {
        root: String,
        detail: String,
    },
    SystemProxy {
        detail: String,
    },
    HttpClientInit {
        detail: String,
    },
    Remux {
        detail: String,
    },
    InvalidInput {
        detail: String,
    },
    Cancelled,
    Connection {
        kind: ConnectionKind,
        direct: bool,
        detail: String,
    },
    ExpectedMediaGotPage,
    DrmProtected,
    PostBodyTooLarge {
        max_mib: usize,
    },
    PostRedirect {
        status: u16,
    },
    PostGotHtml,
    PostCancelled,
    PluginReplacing,
    PluginTimedOut {
        secs: u64,
    },
    PluginCrashed {
        detail: String,
    },
    PluginBroken {
        detail: String,
    },
    PluginSystem {
        detail: String,
    },
    Raw {
        text: String,
    },
}

impl HttpFailureDetail {
    pub(crate) fn from_core(kind: &HttpErrorKind) -> Self {
        let redact = crate::redact::redact_text;
        match kind {
            HttpErrorKind::Status(code) => Self::Status { code: *code },
            HttpErrorKind::RangeIgnored(code) => Self::RangeIgnored { code: *code },
            HttpErrorKind::RangeMismatch(range) => Self::RangeMismatch {
                content_range: range.as_deref().map(redact),
            },
            HttpErrorKind::Timeout => Self::Timeout,
            HttpErrorKind::Certificate(detail) => Self::Certificate {
                detail: redact(detail),
            },
            HttpErrorKind::Redirect(detail) => Self::Redirect {
                detail: redact(detail),
            },
            HttpErrorKind::Connect(detail) => Self::Connect {
                detail: redact(detail),
            },
            HttpErrorKind::Proxy(detail) => Self::Proxy {
                detail: redact(detail),
            },
            HttpErrorKind::InvalidRequest(detail) => Self::InvalidRequest {
                detail: redact(detail),
            },
            HttpErrorKind::Transport(detail) => Self::Transport {
                detail: redact(detail),
            },
        }
    }

    pub(crate) fn text(&self, lang: Language) -> String {
        match (self, lang) {
            (Self::Status { code }, Language::Hans) => format!("HTTP 状态 {code}"),
            (Self::Status { code }, Language::Hant) => format!("HTTP 狀態 {code}"),
            (Self::Status { code }, Language::English) => format!("HTTP {code}"),
            (Self::RangeIgnored { code }, Language::Hans) => {
                format!("字节范围请求应返回 206，实际 {code}")
            }
            (Self::RangeIgnored { code }, Language::Hant) => {
                format!("位元組範圍請求應回傳 206，實際 {code}")
            }
            (Self::RangeIgnored { code }, Language::English) => {
                format!("Range request expected HTTP 206, received {code}")
            }
            (Self::RangeMismatch { content_range }, Language::Hans) => format!(
                "字节范围响应不匹配（Content-Range：{}）",
                content_range.as_deref().unwrap_or("无")
            ),
            (Self::RangeMismatch { content_range }, Language::Hant) => format!(
                "位元組範圍回應不符（Content-Range：{}）",
                content_range.as_deref().unwrap_or("無")
            ),
            (Self::RangeMismatch { content_range }, Language::English) => format!(
                "Range response mismatch (Content-Range: {})",
                content_range.as_deref().unwrap_or("none")
            ),
            (Self::Timeout, Language::Hans) => "请求超时".to_owned(),
            (Self::Timeout, Language::Hant) => "請求逾時".to_owned(),
            (Self::Timeout, Language::English) => "Request timed out".to_owned(),
            (Self::Certificate { detail }, Language::Hans) => format!("证书校验失败：{detail}"),
            (Self::Certificate { detail }, Language::Hant) => format!("憑證驗證失敗：{detail}"),
            (Self::Certificate { detail }, Language::English) => {
                format!("TLS certificate check failed: {detail}")
            }
            (Self::Redirect { detail }, Language::Hans) => format!("重定向失败：{detail}"),
            (Self::Redirect { detail }, Language::Hant) => format!("重新導向失敗：{detail}"),
            (Self::Redirect { detail }, Language::English) => format!("Redirect failed: {detail}"),
            (Self::Connect { detail }, Language::Hans) => format!("连接失败：{detail}"),
            (Self::Connect { detail }, Language::Hant) => format!("連線失敗：{detail}"),
            (Self::Connect { detail }, Language::English) => {
                format!("Connection failed: {detail}")
            }
            (Self::Proxy { detail }, Language::Hans) => format!("代理拒绝：{detail}"),
            (Self::Proxy { detail }, Language::Hant) => format!("代理拒絕：{detail}"),
            (Self::Proxy { detail }, Language::English) => format!("Proxy rejected: {detail}"),
            (Self::InvalidRequest { detail }, Language::Hans) => format!("请求不合法：{detail}"),
            (Self::InvalidRequest { detail }, Language::Hant) => format!("請求不合法：{detail}"),
            (Self::InvalidRequest { detail }, Language::English) => {
                format!("Invalid request: {detail}")
            }
            (Self::Transport { detail }, _) => detail.clone(),
        }
    }
}

impl FailureDetail {
    pub(crate) fn from_core(error: &CoreError) -> Self {
        let redact = crate::redact::redact_text;
        match error {
            CoreError::Http { url, kind, .. } => Self::Http {
                url: bare_url(url),
                http: HttpFailureDetail::from_core(kind),
            },
            CoreError::Segment {
                track,
                sequence,
                url,
                cause,
            } => Self::Segment {
                track: *track,
                sequence: *sequence,
                url: bare_url(url),
                cause: Box::new(Self::from_core(cause)),
            },
            CoreError::Key { url, cause } => Self::Key {
                url: bare_url(url),
                cause: Box::new(Self::from_core(cause)),
            },
            CoreError::KeyLength { url, length } => Self::KeyLength {
                url: bare_url(url),
                length: *length,
            },
            CoreError::Playlist { url, cause } => Self::Playlist {
                url: bare_url(url),
                detail: redact(&cause.to_string()),
            },
            CoreError::Mpd { url, line, what } => Self::Mpd {
                url: bare_url(url),
                line: *line,
                detail: redact(what),
            },
            CoreError::NotMediaPlaylist { url } => Self::NotMediaPlaylist { url: bare_url(url) },
            CoreError::Select(err) => Self::Select {
                detail: redact(&err.to_string()),
            },
            CoreError::LiveNotEnabled => Self::LiveNotEnabled,
            CoreError::ClipBeyondEnd { duration } => Self::ClipBeyondEnd {
                duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            },
            CoreError::ClipLive => Self::ClipLive,
            CoreError::Unsupported(u) => Self::from_unsupported(u),
            CoreError::ResponseTooLarge { url, limit, .. } => Self::ResponseTooLarge {
                url: bare_url(url),
                limit: *limit,
            },
            CoreError::Integrity { url, kind } => Self::Integrity {
                url: bare_url(url),
                detail: integrity_code(kind),
            },
            CoreError::Incomplete { url } => Self::Incomplete { url: bare_url(url) },
            CoreError::OutputExists(path) => Self::OutputExists {
                path: path.display().to_string(),
            },
            CoreError::OutputOccupied { path, .. } => Self::OutputOccupied {
                path: path.display().to_string(),
            },
            CoreError::WorkDir { path, problem } => Self::from_work_dir(path, problem),
            CoreError::NothingRecorded => Self::NothingRecorded,
            CoreError::NotExpected { url } => Self::NotExpected { url: bare_url(url) },
            CoreError::NoSpace {
                path,
                needed,
                available,
            } => Self::NoSpace {
                path: path.display().to_string(),
                needed: *needed,
                available: *available,
            },
            CoreError::Call { cause, .. } | CoreError::Cleanup { failure: cause, .. } => {
                Self::from_core(cause)
            }
            CoreError::LiveStalled { track, cause } => {
                let status = match cause {
                    StallReason::RefreshFailed(RefreshReason::Http(failure))
                    | StallReason::Unrecordable(FetchFailure::Http(failure)) => {
                        match failure.kind {
                            HttpErrorKind::Status(code) => Some(code),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                Self::LiveStalled {
                    track: *track,
                    status,
                }
            }
            CoreError::Io { path, cause, .. } => Self::Io {
                path: path.display().to_string(),
                detail: redact(&cause.to_string()),
            },
            CoreError::VolumeUnavailable { root, cause } => Self::VolumeUnavailable {
                root: root.display().to_string(),
                detail: redact(&cause.to_string()),
            },
            CoreError::SystemProxy(detail) => Self::SystemProxy {
                detail: redact(detail),
            },
            CoreError::HttpClientInit(detail) => Self::HttpClientInit {
                detail: redact(detail),
            },
            CoreError::Remux(err) => Self::Remux {
                detail: redact(&err.to_string()),
            },
            CoreError::InvalidInput(detail) => Self::InvalidInput {
                detail: redact(detail),
            },
            CoreError::BaseFileMismatch { .. } => Self::Raw {
                text: redact(&error.to_string()),
            },
            CoreError::Hook { cause, .. } => Self::Raw {
                text: redact(&cause.to_string()),
            },
            CoreError::Cancelled => Self::Cancelled,
        }
    }

    fn from_unsupported(u: &Unsupported) -> Self {
        match u {
            Unsupported::EmptyPlaylist(url) => {
                Self::UnsupportedEmptyPlaylist { url: bare_url(url) }
            }
            Unsupported::NoTargetDuration(url) => {
                Self::UnsupportedNoTargetDuration { url: bare_url(url) }
            }
            Unsupported::Encryption { url, line, .. } => Self::UnsupportedEncryption {
                url: bare_url(url),
                line: *line,
            },
            Unsupported::Dash { url, line, what } => Self::UnsupportedDash {
                url: bare_url(url),
                line: *line,
                feature: match what {
                    DashFeature::Drm { scheme } => format!("DRM ({scheme})"),
                    DashFeature::RemoteElement => "xlink:href".to_owned(),
                    DashFeature::MediaTypes(types) => types.join(", "),
                },
            },
            Unsupported::NoSegmentIndex(url) => {
                Self::UnsupportedNoSegmentIndex { url: bare_url(url) }
            }
            Unsupported::KeyWithoutUri(url) => {
                Self::UnsupportedKeyWithoutUri { url: bare_url(url) }
            }
            Unsupported::IFramesOnly { url, .. } => {
                Self::UnsupportedIFramesOnly { url: bare_url(url) }
            }
            Unsupported::DeltaUpdate { url, .. } => {
                Self::UnsupportedDeltaUpdate { url: bare_url(url) }
            }
            Unsupported::Merge(reason) => Self::UnsupportedMerge {
                detail: merge_unsupported_code(reason),
            },
            Unsupported::SubtitleFormat { url, .. } => {
                Self::UnsupportedSubtitleFormat { url: bare_url(url) }
            }
            Unsupported::Hls(hls) => Self::UnsupportedHls {
                detail: match hls {
                    HlsUnsupported::MixedInit { track } => format!("mixed-init:{track}"),
                    HlsUnsupported::FormatChangedInGroup { group, track } => {
                        format!("format-changed:{group}:{track}")
                    }
                    HlsUnsupported::BandwidthUnknown => "bandwidth-unknown".to_owned(),
                },
            },
            Unsupported::InitChangesWithinGroup {
                track,
                discontinuity,
            } => Self::UnsupportedInitChangesWithinGroup {
                track: *track,
                discontinuity: *discontinuity,
            },
            Unsupported::DiscontinuityMismatch { track, .. } => {
                Self::UnsupportedDiscontinuityMismatch { track: *track }
            }
            Unsupported::NoMergeableGroup(url) => {
                Self::UnsupportedNoMergeableGroup { url: bare_url(url) }
            }
            Unsupported::Fmp4BaseDataOffset { url, at } => Self::UnsupportedFmp4BaseDataOffset {
                url: bare_url(url),
                at: *at,
            },
            Unsupported::TsInit(url) => Self::UnsupportedTsInit { url: bare_url(url) },
        }
    }

    fn from_work_dir(path: &std::path::Path, problem: &WorkDirProblem) -> Self {
        let path = path.display().to_string();
        match problem {
            WorkDirProblem::NotEmpty => Self::WorkDirNotEmpty { path },
            WorkDirProblem::Locked => Self::WorkDirLocked { path },
            WorkDirProblem::Corrupt(detail) => Self::WorkDirCorrupt {
                path,
                detail: detail.clone(),
            },
            WorkDirProblem::UnsupportedVersion {
                file,
                found,
                supported,
            } => Self::WorkDirUnsupportedVersion {
                file: (*file).to_owned(),
                found: *found,
                supported: *supported,
            },
            WorkDirProblem::KindMismatch { recorded, current } => Self::WorkDirKindMismatch {
                recorded_live: *recorded == JobType::Live,
                current_live: *current == JobType::Live,
            },
            WorkDirProblem::NotLiveRecording => Self::WorkDirNotLiveRecording,
            WorkDirProblem::PreferenceChanged => Self::WorkDirPreferenceChanged,
            WorkDirProblem::TracksMismatch => Self::WorkDirTracksMismatch,
            WorkDirProblem::PlanChanged => Self::WorkDirPlanChanged,
            WorkDirProblem::SelectionGone => Self::WorkDirSelectionGone,
            WorkDirProblem::SourceUnverified => Self::WorkDirSourceUnverified,
            WorkDirProblem::FileChanged => Self::WorkDirFileChanged,
            WorkDirProblem::Unaligned { track } => Self::WorkDirUnaligned { track: *track },
        }
    }

    /// 按目标语言渲染完整、无硬编码单语种泄漏的错误说明。
    pub fn text(&self, lang: Language) -> String {
        match self {
            Self::Http { url, http } => {
                let reason = http.text(lang);
                match lang {
                    Language::Hans => format!("请求 {url} 失败：{reason}"),
                    Language::Hant => format!("請求 {url} 失敗：{reason}"),
                    Language::English => format!("Request to {url} failed: {reason}"),
                }
            }
            Self::Segment {
                track,
                sequence,
                url,
                cause,
            } => {
                let inner = match cause.as_ref() {
                    Self::Http { http, .. } => http.text(lang),
                    other => other.text(lang),
                };
                match lang {
                    Language::Hans => {
                        format!("第 {track} 条轨分片 {sequence}（{url}）失败：{inner}")
                    }
                    Language::Hant => {
                        format!("第 {track} 條軌分片 {sequence}（{url}）失敗：{inner}")
                    }
                    Language::English => {
                        format!("Track {track} segment {sequence} ({url}) failed: {inner}")
                    }
                }
            }
            Self::Key { url, cause } => {
                let inner = match cause.as_ref() {
                    Self::Http { http, .. } => http.text(lang),
                    other => other.text(lang),
                };
                match lang {
                    Language::Hans => format!("获取密钥 {url} 失败：{inner}"),
                    Language::Hant => format!("取得金鑰 {url} 失敗：{inner}"),
                    Language::English => format!("Failed to fetch key {url}: {inner}"),
                }
            }
            Self::KeyLength { url, length } => match lang {
                Language::Hans => format!("密钥 {url} 应为 16 字节，实际 {length} 字节"),
                Language::Hant => format!("金鑰 {url} 應為 16 位元組，實際 {length} 位元組"),
                Language::English => {
                    format!("Key {url} must be 16 bytes, got {length} bytes")
                }
            },
            Self::Playlist { url, .. } => match lang {
                Language::Hans => format!("解析播放列表 {url} 失败"),
                Language::Hant => format!("解析播放清單 {url} 失敗"),
                Language::English => format!("Failed to parse playlist {url}"),
            },
            Self::Mpd { url, line, .. } => match lang {
                Language::Hans => format!("解析 DASH 清单 {url} 第 {line} 行失败"),
                Language::Hant => format!("解析 DASH 清單 {url} 第 {line} 行失敗"),
                Language::English => format!("Failed to parse DASH manifest {url} at line {line}"),
            },
            Self::NotMediaPlaylist { url } => match lang {
                Language::Hans => format!("{url} 不是有效的媒体播放列表"),
                Language::Hant => format!("{url} 不是有效的媒體播放清單"),
                Language::English => format!("{url} is not a valid media playlist"),
            },
            Self::Select { .. } => match lang {
                Language::Hans => "所选轨道与来源清单不匹配".to_owned(),
                Language::Hant => "所選軌道與來源清單不符".to_owned(),
                Language::English => "Selected tracks do not match the source manifest".to_owned(),
            },
            Self::LiveNotEnabled => match lang {
                Language::Hans => "来源是直播，任务未开启直播录制".to_owned(),
                Language::Hant => "來源是直播，任務未開啟直播錄製".to_owned(),
                Language::English => {
                    "The source is a live stream, but live recording is disabled".to_owned()
                }
            },
            Self::ClipBeyondEnd { duration_ms } => {
                let secs = (*duration_ms as f64) / 1000.0;
                match lang {
                    Language::Hans => format!("裁切起点超出视频总时长（{secs:.1} 秒）"),
                    Language::Hant => format!("裁切起點超出影片總時長（{secs:.1} 秒）"),
                    Language::English => {
                        format!("Clip start exceeds total media duration ({secs:.1} s)")
                    }
                }
            }
            Self::ClipLive => match lang {
                Language::Hans => "直播流不支持按时间段裁切".to_owned(),
                Language::Hant => "直播串流不支援按時間段裁切".to_owned(),
                Language::English => {
                    "Time-range clipping is not supported for live streams".to_owned()
                }
            },
            Self::UnsupportedEmptyPlaylist { url } => match lang {
                Language::Hans => format!("播放列表 {url} 没有分片"),
                Language::Hant => format!("播放清單 {url} 沒有分片"),
                Language::English => format!("Playlist {url} contains no segments"),
            },
            Self::UnsupportedNoTargetDuration { url } => match lang {
                Language::Hans => format!("直播播放列表 {url} 缺少分片时长声明"),
                Language::Hant => format!("直播播放清單 {url} 缺少分片時長聲明"),
                Language::English => format!("Live playlist {url} is missing target duration"),
            },
            Self::UnsupportedEncryption { url, line } => match lang {
                Language::Hans => format!("来源 {url}（第 {line} 行）使用了受保护的加密或 DRM"),
                Language::Hant => format!("來源 {url}（第 {line} 行）使用了受保護的加密或 DRM"),
                Language::English => {
                    format!("Source {url} (line {line}) uses unsupported encryption or DRM")
                }
            },
            Self::UnsupportedDash { url, line, feature } => match lang {
                Language::Hans => {
                    format!("DASH 清单 {url} 第 {line} 行使用了暂不支持的特性：{feature}")
                }
                Language::Hant => {
                    format!("DASH 清單 {url} 第 {line} 行使用了暫不支援的特性：{feature}")
                }
                Language::English => {
                    format!("Unsupported DASH feature in {url} at line {line}: {feature}")
                }
            },
            Self::UnsupportedNoSegmentIndex { url } => match lang {
                Language::Hans => format!("DASH 媒体 {url} 缺少分片索引（sidx）"),
                Language::Hant => format!("DASH 媒體 {url} 缺少分片索引（sidx）"),
                Language::English => format!("DASH media {url} has no segment index (sidx)"),
            },
            Self::UnsupportedKeyWithoutUri { url } => match lang {
                Language::Hans => format!("播放列表 {url} 的加密密钥缺少地址"),
                Language::Hant => format!("播放清單 {url} 的加密金鑰缺少位址"),
                Language::English => format!("Encryption key in {url} has no URI"),
            },
            Self::UnsupportedIFramesOnly { url } => match lang {
                Language::Hans => format!("播放列表 {url} 仅含关键帧预览，不是正常媒体流"),
                Language::Hant => format!("播放清單 {url} 僅含關鍵影格預覽，不是正常媒體串流"),
                Language::English => {
                    format!("Playlist {url} is I-frames-only and not a playable stream")
                }
            },
            Self::UnsupportedDeltaUpdate { url } => match lang {
                Language::Hans => format!("播放列表 {url} 使用了增量更新（EXT-X-SKIP）"),
                Language::Hant => format!("播放清單 {url} 使用了增量更新（EXT-X-SKIP）"),
                Language::English => {
                    format!("Playlist {url} uses unsupported delta updates (EXT-X-SKIP)")
                }
            },
            Self::UnsupportedMerge { detail } => match lang {
                Language::Hans => format!("当前编码或轨道无法写入所选封装容器（{detail}）"),
                Language::Hant => format!("目前編碼或軌道無法寫入所選封裝容器（{detail}）"),
                Language::English => {
                    format!("Streams cannot be muxed into the selected container ({detail})")
                }
            },
            Self::UnsupportedSubtitleFormat { url } => match lang {
                Language::Hans => format!("字幕 {url} 的格式暂不支持"),
                Language::Hant => format!("字幕 {url} 的格式暫不支援"),
                Language::English => format!("Subtitle format at {url} is not supported"),
            },
            Self::UnsupportedHls { detail } => match lang {
                Language::Hans => format!("本地 HLS 目录不支持该流布局（{detail}）"),
                Language::Hant => format!("本地 HLS 目錄不支援該串流佈局（{detail}）"),
                Language::English => {
                    format!("Local HLS output does not support this stream layout ({detail})")
                }
            },
            Self::UnsupportedInitChangesWithinGroup {
                track,
                discontinuity,
            } => match lang {
                Language::Hans => format!(
                    "同一不连续段内初始化段发生变化（第 {} 条轨，不连续段 {discontinuity}）",
                    track + 1
                ),
                Language::Hant => format!(
                    "同一不連續段內初始化段發生變化（第 {} 條軌，不連續段 {discontinuity}）",
                    track + 1
                ),
                Language::English => format!(
                    "Initialization segment changed within discontinuity {discontinuity} on track {}",
                    track + 1
                ),
            },
            Self::UnsupportedDiscontinuityMismatch { track } => match lang {
                Language::Hans => format!("第 {} 条轨的不连续段序列与主轨不一致", track + 1),
                Language::Hant => format!("第 {} 條軌的不連續段序列與主軌不一致", track + 1),
                Language::English => format!(
                    "Discontinuity sequence on track {} does not match the primary track",
                    track + 1
                ),
            },
            Self::UnsupportedNoMergeableGroup { url } => match lang {
                Language::Hans => format!("播放列表 {url} 缺少可合并的有效分片组"),
                Language::Hant => format!("播放清單 {url} 缺少可合併的有效分片組"),
                Language::English => {
                    format!("Playlist {url} has no discontinuity group with mergeable segments")
                }
            },
            Self::UnsupportedFmp4BaseDataOffset { url, at } => match lang {
                Language::Hans => format!("{url} 第 {at} 字节处的 fMP4 分片使用了绝对偏移"),
                Language::Hant => format!("{url} 第 {at} 位元組處的 fMP4 分片使用了絕對偏移"),
                Language::English => format!(
                    "fMP4 fragment at byte {at} in {url} uses unsupported absolute base_data_offset"
                ),
            },
            Self::UnsupportedTsInit { url } => match lang {
                Language::Hans => format!("初始化段 {url} 为 MPEG-TS，仅支持 fMP4 初始化段"),
                Language::Hant => format!("初始化段 {url} 為 MPEG-TS，僅支援 fMP4 初始化段"),
                Language::English => {
                    format!("Initialization segment {url} is MPEG-TS; only fMP4 init is supported")
                }
            },
            Self::UnsupportedOther { detail } => match lang {
                Language::Hans => format!("来源使用了暂不支持的特性：{detail}"),
                Language::Hant => format!("來源使用了暫不支援的特性：{detail}"),
                Language::English => {
                    english_with_ascii_detail("Unsupported source feature", detail)
                }
            },
            Self::ResponseTooLarge { url, limit } => match lang {
                Language::Hans => format!("{url} 的响应体积超过上限（{limit} 字节）"),
                Language::Hant => format!("{url} 的回應體積超過上限（{limit} 位元組）"),
                Language::English => format!("Response from {url} exceeded limit ({limit} bytes)"),
            },
            Self::Integrity { url, detail } => match lang {
                Language::Hans => format!("数据校验失败（{url} · {detail}）"),
                Language::Hant => format!("資料驗證失敗（{url} · {detail}）"),
                Language::English => format!("Data integrity check failed ({url} · {detail})"),
            },
            Self::Incomplete { url } => match lang {
                Language::Hans => format!("{url} 的内容不完整或被截断"),
                Language::Hant => format!("{url} 的內容不完整或遭截斷"),
                Language::English => format!("Incomplete or truncated content from {url}"),
            },
            Self::OutputExists { path } => match lang {
                Language::Hans => format!("输出路径已存在：{path}"),
                Language::Hant => format!("輸出路徑已存在：{path}"),
                Language::English => format!("Output already exists: {path}"),
            },
            Self::OutputOccupied { path } => match lang {
                Language::Hans => format!("输出路径已被占用：{path}"),
                Language::Hant => format!("輸出路徑已被佔用：{path}"),
                Language::English => format!("Output path is occupied: {path}"),
            },
            Self::WorkDirNotEmpty { path } => match lang {
                Language::Hans => format!("任务目录 {path} 中存在非本应用创建的文件"),
                Language::Hant => format!("任務目錄 {path} 中存在非本應用程式建立的檔案"),
                Language::English => format!("Working directory {path} contains unrelated files"),
            },
            Self::WorkDirLocked { path } => match lang {
                Language::Hans => format!("任务目录 {path} 正被另一个任务占用"),
                Language::Hant => format!("任務目錄 {path} 正被另一個任務佔用"),
                Language::English => format!("Working directory {path} is locked by another task"),
            },
            Self::WorkDirCorrupt { path, .. } => match lang {
                Language::Hans => format!("任务目录 {path} 中的状态记录已损坏"),
                Language::Hant => format!("任務目錄 {path} 中的狀態記錄已損壞"),
                Language::English => format!("State files in working directory {path} are corrupt"),
            },
            Self::WorkDirUnsupportedVersion {
                file,
                found,
                supported,
            } => match lang {
                Language::Hans => {
                    format!("{file} 格式版本（v{found}）高于当前支持版本（v{supported}）")
                }
                Language::Hant => {
                    format!("{file} 格式版本（v{found}）高於目前支援版本（v{supported}）")
                }
                Language::English => {
                    format!("{file} schema version v{found} is newer than supported v{supported}")
                }
            },
            Self::WorkDirKindMismatch {
                recorded_live,
                current_live,
            } => match (recorded_live, current_live, lang) {
                (true, false, Language::Hans) => "已录制的直播任务与当前点播配置不匹配".to_owned(),
                (true, false, Language::Hant) => "已錄製的直播任務與目前點播設定不符".to_owned(),
                (true, false, Language::English) => {
                    "Recorded live task does not match current on-demand request".to_owned()
                }
                (_, _, Language::Hans) => "任务目录记录的任务类型与当前来源不匹配".to_owned(),
                (_, _, Language::Hant) => "任務目錄記錄的任務類型與目前來源不符".to_owned(),
                (_, _, Language::English) => {
                    "Task type in working directory does not match current source".to_owned()
                }
            },
            Self::WorkDirNotLiveRecording => match lang {
                Language::Hans => "该任务不是直播录制，无法执行仅写出已录内容".to_owned(),
                Language::Hant => "該任務不是直播錄製，無法執行僅輸出已錄內容".to_owned(),
                Language::English => {
                    "This task is not a live recording and cannot merge partial recordings"
                        .to_owned()
                }
            },
            Self::WorkDirPreferenceChanged => match lang {
                Language::Hans => "选轨偏好与已下载记录不一致，无法直接续传".to_owned(),
                Language::Hant => "選軌偏好與已下載記錄不一致，無法直接續傳".to_owned(),
                Language::English => {
                    "Track selection differs from existing downloaded data and cannot resume"
                        .to_owned()
                }
            },
            Self::WorkDirTracksMismatch => match lang {
                Language::Hans => "来源轨道结构与已下载记录不一致".to_owned(),
                Language::Hant => "來源軌道結構與已下載記錄不一致".to_owned(),
                Language::English => "Source track layout differs from downloaded data".to_owned(),
            },
            Self::WorkDirPlanChanged => match lang {
                Language::Hans => "播放列表分片或裁切区间与已下载记录不一致，无法续传".to_owned(),
                Language::Hant => "播放清單分片或裁切區間與已下載記錄不一致，無法續傳".to_owned(),
                Language::English => {
                    "Playlist segments or clip range changed; cannot resume existing data"
                        .to_owned()
                }
            },
            Self::WorkDirSelectionGone => match lang {
                Language::Hans => "已记录的画质或音轨已不在来源清单中".to_owned(),
                Language::Hant => "已記錄的畫質或音軌已不在來源清單中".to_owned(),
                Language::English => {
                    "Previously selected quality or audio track is no longer in the manifest"
                        .to_owned()
                }
            },
            Self::WorkDirSourceUnverified => match lang {
                Language::Hans => "无法确认新来源与已下载数据为同一份内容".to_owned(),
                Language::Hant => "無法確認新來源與已下載資料為同一份內容".to_owned(),
                Language::English => {
                    "Could not verify that the source matches already downloaded data".to_owned()
                }
            },
            Self::WorkDirFileChanged => match lang {
                Language::Hans => "远端文件已变化，无法续传已下载部分".to_owned(),
                Language::Hant => "遠端檔案已變更，無法續傳已下載部分".to_owned(),
                Language::English => {
                    "The remote file changed and cannot resume existing data".to_owned()
                }
            },
            Self::WorkDirUnaligned { track } => match lang {
                Language::Hans => format!("续录另起会话时第 {track} 条轨无法对齐合并"),
                Language::Hant => format!("續錄另起工作階段時第 {track} 條軌無法對齊合併"),
                Language::English => {
                    format!("Track {track} cannot align with a new recording session")
                }
            },
            Self::NothingRecorded => match lang {
                Language::Hans => "尚未录到可合并的分片".to_owned(),
                Language::Hant => "尚未錄到可合併的分片".to_owned(),
                Language::English => "No mergeable segments have been recorded yet".to_owned(),
            },
            Self::NotExpected { url } => match lang {
                Language::Hans => format!("{url} 已不再返回之前识别的文件"),
                Language::Hant => format!("{url} 已不再回傳先前識別的檔案"),
                Language::English => format!("{url} no longer serves the expected file"),
            },
            Self::NoSpace {
                path,
                needed,
                available,
            } => match lang {
                Language::Hans => {
                    format!("{path} 所在磁盘空间不足：需要 {needed} 字节，可用 {available} 字节")
                }
                Language::Hant => {
                    format!(
                        "{path} 所在磁碟空間不足：需要 {needed} 位元組，可用 {available} 位元組"
                    )
                }
                Language::English => {
                    format!(
                        "Not enough disk space at {path}: need {needed} bytes, {available} available"
                    )
                }
            },
            Self::LiveStalled { track, status } => match (status, lang) {
                (Some(code), Language::Hans) => {
                    format!("直播第 {track} 条轨刷新失败停滞（HTTP {code}）")
                }
                (Some(code), Language::Hant) => {
                    format!("直播第 {track} 條軌重新整理失敗停滯（HTTP {code}）")
                }
                (Some(code), Language::English) => {
                    format!("Live track {track} stalled due to HTTP {code}")
                }
                (None, Language::Hans) => format!("直播第 {track} 条轨长时间未收到新分片"),
                (None, Language::Hant) => format!("直播第 {track} 條軌長時間未收到新分片"),
                (None, Language::English) => {
                    format!("Live track {track} stalled with no new segments")
                }
            },
            Self::Io { path, detail } => match lang {
                Language::Hans => format!("读写 {path} 失败：{detail}"),
                Language::Hant => format!("讀寫 {path} 失敗：{detail}"),
                Language::English => format!("I/O error on {path}: {detail}"),
            },
            Self::VolumeUnavailable { root, detail } => match lang {
                Language::Hans => format!("无法访问卷 {root}：{detail}"),
                Language::Hant => format!("無法存取磁碟區 {root}：{detail}"),
                Language::English => format!("Volume {root} is unavailable: {detail}"),
            },
            Self::SystemProxy { detail } => match lang {
                Language::Hans => format!("系统代理不可用：{detail}"),
                Language::Hant => format!("系統代理無法使用：{detail}"),
                Language::English => english_with_ascii_detail("System proxy unavailable", detail),
            },
            Self::HttpClientInit { detail } => match lang {
                Language::Hans => format!("无法初始化 HTTP 客户端：{detail}"),
                Language::Hant => format!("無法初始化 HTTP 用戶端：{detail}"),
                Language::English => {
                    english_with_ascii_detail("Failed to initialize HTTP client", detail)
                }
            },
            Self::Remux { detail } => match lang {
                Language::Hans => format!("封装合并失败：{detail}"),
                Language::Hant => format!("封裝合併失敗：{detail}"),
                Language::English => english_with_ascii_detail("Remux failed", detail),
            },
            Self::InvalidInput { detail } => match lang {
                Language::Hans => format!("参数不合要求：{detail}"),
                Language::Hant => format!("參數不符要求：{detail}"),
                Language::English => english_with_ascii_detail("Invalid parameters", detail),
            },
            Self::Cancelled => match lang {
                Language::Hans => "任务已取消".to_owned(),
                Language::Hant => "任務已取消".to_owned(),
                Language::English => "Task cancelled".to_owned(),
            },
            Self::Connection {
                kind,
                direct,
                detail,
            } => explain_connection(*kind, *direct, detail, lang),
            Self::ExpectedMediaGotPage => match lang {
                Language::Hans => "地址返回的是网页，不是视频流或文件".to_owned(),
                Language::Hant => "位址回傳的是網頁，不是影音串流或檔案".to_owned(),
                Language::English => {
                    "The URL returned a web page instead of a media stream or file".to_owned()
                }
            },
            Self::DrmProtected => match lang {
                Language::Hans => "该网站的内容受 DRM 保护，无法下载".to_owned(),
                Language::Hant => "該網站的內容受 DRM 保護，無法下載".to_owned(),
                Language::English => {
                    "This content is DRM-protected and cannot be downloaded".to_owned()
                }
            },
            Self::PostBodyTooLarge { max_mib } => match lang {
                Language::Hans => format!("POST 请求体超过上限（{max_mib} MiB）"),
                Language::Hant => format!("POST 請求體超過上限（{max_mib} MiB）"),
                Language::English => format!("POST request body exceeds limit ({max_mib} MiB)"),
            },
            Self::PostRedirect { status } => match lang {
                Language::Hans => {
                    format!("服务器返回重定向 HTTP {status}（显式 POST 下载不自动跟随重定向）")
                }
                Language::Hant => {
                    format!("伺服器回傳重新導向 HTTP {status}（明確 POST 下載不自動跟隨重新導向）")
                }
                Language::English => format!(
                    "Server returned redirect HTTP {status} (explicit POST downloads do not follow redirects)"
                ),
            },
            Self::PostGotHtml => match lang {
                Language::Hans => "服务器返回了网页（HTML）而非可下载文件，已拒绝写入".to_owned(),
                Language::Hant => "伺服器回傳了網頁（HTML）而非可下載檔案，已拒絕寫入".to_owned(),
                Language::English => {
                    "Server returned an HTML page instead of a downloadable file".to_owned()
                }
            },
            Self::PostCancelled => match lang {
                Language::Hans => {
                    "显式 POST 下载已取消（不自动重放，如需重试请重新提交）".to_owned()
                }
                Language::Hant => {
                    "明確 POST 下載已取消（不自動重播，如需重試請重新提交）".to_owned()
                }
                Language::English => {
                    "Explicit POST download cancelled (not replayed automatically; resubmit to retry)"
                        .to_owned()
                }
            },
            Self::PluginReplacing => match lang {
                Language::Hans => "插件正在更换版本，请稍后再试".to_owned(),
                Language::Hant => "外掛正在更換版本，請稍後再試".to_owned(),
                Language::English => {
                    "Plugin is updating to a new version; try again shortly".to_owned()
                }
            },
            Self::PluginTimedOut { secs } => match lang {
                Language::Hans => format!("插件操作超过 {secs} 秒未完成"),
                Language::Hant => format!("外掛操作超過 {secs} 秒未完成"),
                Language::English => format!("Plugin operation timed out after {secs} s"),
            },
            Self::PluginCrashed { detail } => match lang {
                Language::Hans => format!("插件进程异常：{detail}"),
                Language::Hant => format!("外掛行程異常：{detail}"),
                Language::English => english_with_ascii_detail("Plugin process crashed", detail),
            },
            Self::PluginBroken { detail } => match lang {
                Language::Hans => format!("插件无法运行：{detail}"),
                Language::Hant => format!("外掛無法執行：{detail}"),
                Language::English => english_with_ascii_detail("Plugin cannot run", detail),
            },
            Self::PluginSystem { detail } => match lang {
                Language::Hans => format!("无法启动插件进程：{detail}"),
                Language::Hant => format!("無法啟動外掛行程：{detail}"),
                Language::English => {
                    english_with_ascii_detail("Failed to launch plugin process", detail)
                }
            },
            Self::Raw { text } => text.clone(),
        }
    }
}

fn english_with_ascii_detail(prefix: &str, detail: &str) -> String {
    let trimmed = detail.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| {
            ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
        })
    {
        prefix.to_owned()
    } else {
        format!("{prefix}: {trimmed}")
    }
}

/// 按语言与直连/代理出口生成连接失败说明。
pub(crate) fn explain_connection(
    kind: ConnectionKind,
    direct: bool,
    detail: &str,
    lang: Language,
) -> String {
    match (kind, direct, lang) {
        (ConnectionKind::Reset, true, Language::Hans) => {
            format!("直连时连接被中断，多为该网站在本地网络被拦截：请改用代理后重试（{detail}）")
        }
        (ConnectionKind::Reset, true, Language::Hant) => {
            format!("直連時連線遭中斷，多為該網站在本地網路被攔截：請改用代理後重試（{detail}）")
        }
        (ConnectionKind::Reset, true, Language::English) => format!(
            "Direct connection was reset. The site may be blocked on your local network; try using a proxy ({detail})."
        ),
        (ConnectionKind::Reset, false, Language::Hans) => format!(
            "经代理时连接被中断：代理的出口可能被该网站拦截，请更换节点或改为直连后重试（{detail}）"
        ),
        (ConnectionKind::Reset, false, Language::Hant) => format!(
            "經代理時連線遭中斷：代理出口可能被該網站攔截，請更換節點或改為直連後重試（{detail}）"
        ),
        (ConnectionKind::Reset, false, Language::English) => format!(
            "Connection was reset through the proxy. Switch proxy nodes or try a direct connection ({detail})."
        ),
        (ConnectionKind::Unreachable, true, Language::Hans) => {
            format!("直连无法连接，多为该网站在本地网络被拦截：请改用代理后重试（{detail}）")
        }
        (ConnectionKind::Unreachable, true, Language::Hant) => {
            format!("直連無法連線，多為該網站在本地網路被攔截：請改用代理後重試（{detail}）")
        }
        (ConnectionKind::Unreachable, true, Language::English) => format!(
            "Could not connect directly. The site may be unreachable on your local network; try using a proxy ({detail})."
        ),
        (ConnectionKind::Unreachable, false, Language::Hans) => format!(
            "经代理无法连接：代理的节点可能无法访问该网站，请更换节点或改为直连后重试；代理不在本机时也可能是代理本身无法连接（{detail}）"
        ),
        (ConnectionKind::Unreachable, false, Language::Hant) => format!(
            "經代理無法連線：代理節點可能無法存取該網站，請更換節點或改為直連後重試；若代理不在本機也可能是代理本身無法連線（{detail}）"
        ),
        (ConnectionKind::Unreachable, false, Language::English) => format!(
            "Could not connect through the proxy. Try another node, check the proxy server, or connect directly ({detail})."
        ),
        (ConnectionKind::Proxy, true, _) => detail.to_owned(),
        (ConnectionKind::Proxy, false, Language::Hans) => format!(
            "代理出错：请确认代理已启动、端口正确，需要认证的代理请在设置中填写用户名与密码；代理正常时多为它的节点无法访问该网站，请更换节点或改为直连后重试（{detail}）"
        ),
        (ConnectionKind::Proxy, false, Language::Hant) => format!(
            "代理出錯：請確認代理已啟動、連接埠正確，需要驗證的代理請在設定中填寫使用者名稱與密碼；若代理正常，請更換節點或改為直連後重試（{detail}）"
        ),
        (ConnectionKind::Proxy, false, Language::English) => format!(
            "Proxy error. Verify the proxy is running, check its port and credentials, or try another node / direct connection ({detail})."
        ),
    }
}

fn integrity_code(kind: &IntegrityFailure) -> String {
    match kind {
        IntegrityFailure::Padding => "padding".to_owned(),
        IntegrityFailure::CipherLength(len) => format!("cipher-length:{len}"),
        IntegrityFailure::RangeLength { expected, found } => {
            format!("range-length:{found}/{expected}")
        }
        IntegrityFailure::UnrecognizedSegment(_) => "unrecognized-segment".to_owned(),
        IntegrityFailure::NotFmp4(_) => "not-fmp4".to_owned(),
        IntegrityFailure::NotWebVtt(_) => "invalid-subtitle".to_owned(),
        IntegrityFailure::Fmp4BoxTooSmall { .. }
        | IntegrityFailure::Fmp4TrailingBytes { .. }
        | IntegrityFailure::Fmp4Malformed { .. }
        | IntegrityFailure::Fmp4OpenBoxTooLarge { .. } => "fmp4-malformed".to_owned(),
    }
}

fn merge_unsupported_code(reason: &MergeUnsupported) -> String {
    match reason {
        MergeUnsupported::Codec {
            codec, container, ..
        } => format!("{codec} -> {container:?}"),
        MergeUnsupported::Mp3SampleRate { sample_rate, .. } => {
            format!("mp3-{sample_rate}Hz")
        }
        MergeUnsupported::SubtitleTooLong { bytes, .. } => format!("subtitle-{bytes}B"),
        MergeUnsupported::Eac3ShortFrames { .. } => "eac3-short-frames".to_owned(),
        MergeUnsupported::Eac3Substreams { .. } => "eac3-substreams".to_owned(),
        MergeUnsupported::ParamsUnknown { .. } => "params-unknown".to_owned(),
        MergeUnsupported::LayoutChanged { .. } => "layout-changed".to_owned(),
        MergeUnsupported::ParamsChanged { .. } => "params-changed".to_owned(),
        MergeUnsupported::ConfigChanged { .. } => "config-changed".to_owned(),
        MergeUnsupported::StreamChangedInGroup { .. } => "stream-changed".to_owned(),
        MergeUnsupported::ParamsChangedInGroup { .. } => "params-changed-in-group".to_owned(),
        MergeUnsupported::FormatChangedInGroup { .. } => "format-changed-in-group".to_owned(),
        MergeUnsupported::DtsNotIncreasing { .. } => "dts-not-increasing".to_owned(),
        MergeUnsupported::TimestampJump { .. } => "timestamp-jump".to_owned(),
        MergeUnsupported::NoKeyframe { .. } => "no-keyframe".to_owned(),
        MergeUnsupported::UntimedPackedAudio { .. } => "untimed-packed-audio".to_owned(),
        MergeUnsupported::NoStreams => "no-streams".to_owned(),
    }
}

/// 按生效语言渲染 `hs_m3u8_core::MergeUnsupported`（用于实时活动日志与完成/失败提示，零简体中文穿透）。
pub fn format_merge_unsupported(reason: &MergeUnsupported, lang: Language) -> String {
    match (reason, lang) {
        (
            MergeUnsupported::Codec {
                codec, container, ..
            },
            Language::Hans,
        ) => {
            format!("编码 {codec} 无法写入 {container:?}")
        }
        (
            MergeUnsupported::Codec {
                codec, container, ..
            },
            Language::Hant,
        ) => {
            format!("編碼 {codec} 無法寫入 {container:?}")
        }
        (
            MergeUnsupported::Codec {
                codec, container, ..
            },
            Language::English,
        ) => {
            format!("Codec {codec} is not supported in {container:?}")
        }
        (MergeUnsupported::Mp3SampleRate { sample_rate, .. }, Language::Hans) => {
            format!("MP3 采样率 {sample_rate} Hz 无法写入当前容器")
        }
        (MergeUnsupported::Mp3SampleRate { sample_rate, .. }, Language::Hant) => {
            format!("MP3 取樣率 {sample_rate} Hz 無法寫入目前容器")
        }
        (MergeUnsupported::Mp3SampleRate { sample_rate, .. }, Language::English) => {
            format!("MP3 sample rate {sample_rate} Hz is incompatible with container")
        }
        (MergeUnsupported::SubtitleTooLong { bytes, .. }, Language::Hans) => {
            format!("单条字幕过长（{bytes} 字节）")
        }
        (MergeUnsupported::SubtitleTooLong { bytes, .. }, Language::Hant) => {
            format!("單條字幕過長（{bytes} 位元組）")
        }
        (MergeUnsupported::SubtitleTooLong { bytes, .. }, Language::English) => {
            format!("Subtitle packet too large ({bytes} bytes)")
        }
        (
            MergeUnsupported::Eac3ShortFrames { .. } | MergeUnsupported::Eac3Substreams { .. },
            Language::Hans,
        ) => "E-AC-3 帧结构与 MP4 容器不兼容".to_owned(),
        (
            MergeUnsupported::Eac3ShortFrames { .. } | MergeUnsupported::Eac3Substreams { .. },
            Language::Hant,
        ) => "E-AC-3 音訊框結構與 MP4 容器不相容".to_owned(),
        (
            MergeUnsupported::Eac3ShortFrames { .. } | MergeUnsupported::Eac3Substreams { .. },
            Language::English,
        ) => "E-AC-3 frame layout is incompatible with MP4".to_owned(),
        (MergeUnsupported::ParamsUnknown { .. }, Language::Hans) => {
            "无法识别轨道编码参数".to_owned()
        }
        (MergeUnsupported::ParamsUnknown { .. }, Language::Hant) => {
            "無法識別軌道編碼參數".to_owned()
        }
        (MergeUnsupported::ParamsUnknown { .. }, Language::English) => {
            "Unknown stream codec parameters".to_owned()
        }
        (
            MergeUnsupported::LayoutChanged { .. }
            | MergeUnsupported::ParamsChanged { .. }
            | MergeUnsupported::ConfigChanged { .. }
            | MergeUnsupported::StreamChangedInGroup { .. }
            | MergeUnsupported::ParamsChangedInGroup { .. }
            | MergeUnsupported::FormatChangedInGroup { .. },
            Language::Hans,
        ) => "流编码参数或轨道布局中途发生变化".to_owned(),
        (
            MergeUnsupported::LayoutChanged { .. }
            | MergeUnsupported::ParamsChanged { .. }
            | MergeUnsupported::ConfigChanged { .. }
            | MergeUnsupported::StreamChangedInGroup { .. }
            | MergeUnsupported::ParamsChangedInGroup { .. }
            | MergeUnsupported::FormatChangedInGroup { .. },
            Language::Hant,
        ) => "串流編碼參數或軌道佈局中途發生變化".to_owned(),
        (
            MergeUnsupported::LayoutChanged { .. }
            | MergeUnsupported::ParamsChanged { .. }
            | MergeUnsupported::ConfigChanged { .. }
            | MergeUnsupported::StreamChangedInGroup { .. }
            | MergeUnsupported::ParamsChangedInGroup { .. }
            | MergeUnsupported::FormatChangedInGroup { .. },
            Language::English,
        ) => "Stream codec parameters or track layout changed mid-stream".to_owned(),
        (
            MergeUnsupported::DtsNotIncreasing { .. } | MergeUnsupported::TimestampJump { .. },
            Language::Hans,
        ) => "媒体时间戳跳变或非单调递增".to_owned(),
        (
            MergeUnsupported::DtsNotIncreasing { .. } | MergeUnsupported::TimestampJump { .. },
            Language::Hant,
        ) => "媒體時間戳記跳變或非單調遞增".to_owned(),
        (
            MergeUnsupported::DtsNotIncreasing { .. } | MergeUnsupported::TimestampJump { .. },
            Language::English,
        ) => "Non-monotonic or discontinuous media timestamps".to_owned(),
        (MergeUnsupported::NoKeyframe { .. }, Language::Hans) => "视频流缺少关键帧".to_owned(),
        (MergeUnsupported::NoKeyframe { .. }, Language::Hant) => "視訊串流缺少關鍵影格".to_owned(),
        (MergeUnsupported::NoKeyframe { .. }, Language::English) => {
            "Video stream contains no keyframes".to_owned()
        }
        (MergeUnsupported::UntimedPackedAudio { .. }, Language::Hans) => {
            "打包音频分片缺少同步时间戳".to_owned()
        }
        (MergeUnsupported::UntimedPackedAudio { .. }, Language::Hant) => {
            "打包音訊分片缺少同步時間戳記".to_owned()
        }
        (MergeUnsupported::UntimedPackedAudio { .. }, Language::English) => {
            "Packed audio segment lacks sync timestamp".to_owned()
        }
        (MergeUnsupported::NoStreams, Language::Hans) => "没有可合并的音视频流".to_owned(),
        (MergeUnsupported::NoStreams, Language::Hant) => "沒有可合併的影音串流".to_owned(),
        (MergeUnsupported::NoStreams, Language::English) => {
            "No mergeable media streams found".to_owned()
        }
    }
}

/// 按生效语言渲染 `hs_m3u8_core::IntegrityFailure`（用于分片重试信号与校验提示）。
pub fn format_integrity_failure(kind: &IntegrityFailure, lang: Language) -> String {
    match (kind, lang) {
        (IntegrityFailure::Padding | IntegrityFailure::CipherLength(_), Language::Hans) => {
            "解密数据校验失败".to_owned()
        }
        (IntegrityFailure::Padding | IntegrityFailure::CipherLength(_), Language::Hant) => {
            "解密資料驗證失敗".to_owned()
        }
        (IntegrityFailure::Padding | IntegrityFailure::CipherLength(_), Language::English) => {
            "Decryption padding or length mismatch".to_owned()
        }
        (IntegrityFailure::RangeLength { expected, found }, Language::Hans) => {
            format!("字节长度不符（期望 {expected}，收到 {found}）")
        }
        (IntegrityFailure::RangeLength { expected, found }, Language::Hant) => {
            format!("位元組長度不符（期望 {expected}，收到 {found}）")
        }
        (IntegrityFailure::RangeLength { expected, found }, Language::English) => {
            format!("Byte length mismatch (expected {expected}, got {found})")
        }
        (IntegrityFailure::UnrecognizedSegment(_), Language::Hans) => {
            "不是有效的媒体分片".to_owned()
        }
        (IntegrityFailure::UnrecognizedSegment(_), Language::Hant) => {
            "不是有效的媒體分片".to_owned()
        }
        (IntegrityFailure::UnrecognizedSegment(_), Language::English) => {
            "Unrecognized media segment".to_owned()
        }
        (IntegrityFailure::NotWebVtt(_), Language::Hans) => "字幕分片格式无效".to_owned(),
        (IntegrityFailure::NotWebVtt(_), Language::Hant) => "字幕分片格式無效".to_owned(),
        (IntegrityFailure::NotWebVtt(_), Language::English) => {
            "Invalid subtitle segment".to_owned()
        }
        (
            IntegrityFailure::NotFmp4(_)
            | IntegrityFailure::Fmp4BoxTooSmall { .. }
            | IntegrityFailure::Fmp4TrailingBytes { .. }
            | IntegrityFailure::Fmp4Malformed { .. }
            | IntegrityFailure::Fmp4OpenBoxTooLarge { .. },
            Language::Hans,
        ) => "fMP4 分片结构损坏".to_owned(),
        (
            IntegrityFailure::NotFmp4(_)
            | IntegrityFailure::Fmp4BoxTooSmall { .. }
            | IntegrityFailure::Fmp4TrailingBytes { .. }
            | IntegrityFailure::Fmp4Malformed { .. }
            | IntegrityFailure::Fmp4OpenBoxTooLarge { .. },
            Language::Hant,
        ) => "fMP4 分片結構損壞".to_owned(),
        (
            IntegrityFailure::NotFmp4(_)
            | IntegrityFailure::Fmp4BoxTooSmall { .. }
            | IntegrityFailure::Fmp4TrailingBytes { .. }
            | IntegrityFailure::Fmp4Malformed { .. }
            | IntegrityFailure::Fmp4OpenBoxTooLarge { .. },
            Language::English,
        ) => "Malformed fMP4 segment".to_owned(),
    }
}

/// 按生效语言渲染 `hs_m3u8_core::Leftover`（消除 `Leftover::Display` 的硬编码简体中文）。
pub fn format_leftover(item: &hs_m3u8_core::Leftover, lang: Language) -> String {
    let path = item.path.display();
    let cause = &item.cause;
    match (&item.kind, lang) {
        (hs_m3u8_core::LeftoverKind::Removable, Language::Hans) => {
            format!("删除 {path} 失败：{cause}")
        }
        (hs_m3u8_core::LeftoverKind::Removable, Language::Hant) => {
            format!("刪除 {path} 失敗：{cause}")
        }
        (hs_m3u8_core::LeftoverKind::Removable, Language::English) => {
            english_with_ascii_detail(&format!("Failed to delete {path}"), cause)
        }
        (hs_m3u8_core::LeftoverKind::Displaced { target }, Language::Hans) => {
            format!(
                "旧输出未能放回 {}，现位于 {path}：{cause}",
                target.display()
            )
        }
        (hs_m3u8_core::LeftoverKind::Displaced { target }, Language::Hant) => {
            format!(
                "舊輸出未能放回 {}，現位於 {path}：{cause}",
                target.display()
            )
        }
        (hs_m3u8_core::LeftoverKind::Displaced { target }, Language::English) => {
            english_with_ascii_detail(
                &format!(
                    "Previous output could not be restored to {}, left at {path}",
                    target.display()
                ),
                cause,
            )
        }
        (hs_m3u8_core::LeftoverKind::Installed, Language::Hans) => {
            format!("撤下新输出 {path} 失败：{cause}")
        }
        (hs_m3u8_core::LeftoverKind::Installed, Language::Hant) => {
            format!("撤下新輸出 {path} 失敗：{cause}")
        }
        (hs_m3u8_core::LeftoverKind::Installed, Language::English) => {
            english_with_ascii_detail(&format!("Failed to roll back output {path}"), cause)
        }
        (hs_m3u8_core::LeftoverKind::WorkDir, Language::Hans) => {
            format!("任务目录 {path} 未完全清理：{cause}")
        }
        (hs_m3u8_core::LeftoverKind::WorkDir, Language::Hant) => {
            format!("任務目錄 {path} 未完全清理：{cause}")
        }
        (hs_m3u8_core::LeftoverKind::WorkDir, Language::English) => english_with_ascii_detail(
            &format!("Working directory {path} was not fully cleaned"),
            cause,
        ),
    }
}

/// 将选流候选探测失败原因（`StreamOption::probed` 的 `Err`）按生效界面语言渲染。
pub fn translate_stream_probe_reason(raw: &str, lang: Language) -> String {
    let trimmed = raw.trim();
    if lang == Language::Hans {
        return trimmed.to_owned();
    }
    match trimmed {
        "还没轮到探测它" => {
            return match lang {
                Language::Hant => "尚未輪到探測".to_owned(),
                Language::English => "Not probed yet".to_owned(),
                Language::Hans => unreachable!(),
            };
        }
        "不支持受保护的媒体" => {
            return match lang {
                Language::Hant => "不支援受保護的媒體".to_owned(),
                Language::English => "Protected media is not supported".to_owned(),
                Language::Hans => unreachable!(),
            };
        }
        "视频文件为空" => {
            return match lang {
                Language::Hant => "影片檔案為空".to_owned(),
                Language::English => "Video file is empty".to_owned(),
                Language::Hans => unreachable!(),
            };
        }
        "这是媒体分片，不是完整的视频文件" => {
            return match lang {
                Language::Hant => "這是媒體分片，不是完整的影片檔案".to_owned(),
                Language::English => "Media segment, not a standalone video file".to_owned(),
                Language::Hans => unreachable!(),
            };
        }
        "返回的内容不是已知的视频格式" => {
            return match lang {
                Language::Hant => "回傳的內容不是已知的影片格式".to_owned(),
                Language::English => "Unrecognized media format".to_owned(),
                Language::Hans => unreachable!(),
            };
        }
        _ => {}
    }
    if let Some(rest) = trimmed.strip_prefix("返回的是网页（")
        && let Some(ct) = rest.strip_suffix("），不是视频流")
    {
        return match lang {
            Language::Hant => format!("回傳的是網頁（{ct}），不是影音串流"),
            Language::English => format!("Returned a web page ({ct}), not a media stream"),
            Language::Hans => unreachable!(),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("检测超过 ")
        && let Some(secs) = rest.strip_suffix(" 秒没有结果，已停止")
    {
        return match lang {
            Language::Hant => format!("檢測超過 {secs} 秒沒有結果，已停止"),
            Language::English => format!("Probe timed out after {secs} s"),
            Language::Hans => unreachable!(),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("不是视频文件（")
        && let Some(ct) = rest.strip_suffix('）')
    {
        return match lang {
            Language::Hant => format!("不是影片檔案（{ct}）"),
            Language::English => format!("Not a video file ({ct})"),
            Language::Hans => unreachable!(),
        };
    }
    if lang == Language::English
        && trimmed.chars().any(|c| {
            ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
        })
    {
        if let Some(code_pos) = trimmed.find("HTTP 状态 ") {
            let digits: String = trimmed[code_pos + "HTTP 状态 ".len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if !digits.is_empty() {
                return format!("HTTP {digits}");
            }
        }
        return "Stream probe failed".to_owned();
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_cjk(text: &str) -> bool {
        text.chars().any(|c| {
            ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
        })
    }

    #[test]
    fn all_failure_details_render_trilingually_and_roundtrip_json() {
        let http_variants = [
            HttpFailureDetail::Status { code: 403 },
            HttpFailureDetail::RangeIgnored { code: 200 },
            HttpFailureDetail::RangeMismatch {
                content_range: Some("bytes 0-9/100".to_owned()),
            },
            HttpFailureDetail::RangeMismatch {
                content_range: None,
            },
            HttpFailureDetail::Timeout,
            HttpFailureDetail::Certificate {
                detail: "expired cert".to_owned(),
            },
            HttpFailureDetail::Redirect {
                detail: "too many redirects".to_owned(),
            },
            HttpFailureDetail::Connect {
                detail: "connection refused".to_owned(),
            },
            HttpFailureDetail::Proxy {
                detail: "407 proxy auth".to_owned(),
            },
            HttpFailureDetail::InvalidRequest {
                detail: "bad header".to_owned(),
            },
            HttpFailureDetail::Transport {
                detail: "eof".to_owned(),
            },
        ];

        for http in &http_variants {
            let detail = FailureDetail::Http {
                url: "https://cdn.example/video.m3u8".to_owned(),
                http: http.clone(),
            };
            for lang in [Language::Hans, Language::Hant, Language::English] {
                let rendered = detail.text(lang);
                assert!(!rendered.is_empty());
                if lang == Language::English {
                    assert!(!has_cjk(&rendered), "English leaked CJK: {rendered}");
                }
            }
            let encoded = serde_json::to_string(&detail).unwrap();
            let decoded: FailureDetail = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, detail);
        }

        let inner = Box::new(FailureDetail::Http {
            url: "https://cdn.example/seg0.ts".to_owned(),
            http: HttpFailureDetail::Status { code: 404 },
        });
        let details = [
            FailureDetail::Segment {
                track: 0,
                sequence: 5,
                url: "https://cdn.example/seg5.ts".to_owned(),
                cause: inner.clone(),
            },
            FailureDetail::Key {
                url: "https://cdn.example/enc.key".to_owned(),
                cause: inner,
            },
            FailureDetail::KeyLength {
                url: "https://cdn.example/enc.key".to_owned(),
                length: 8,
            },
            FailureDetail::Playlist {
                url: "https://cdn.example/list.m3u8".to_owned(),
                detail: "missing version".to_owned(),
            },
            FailureDetail::Mpd {
                url: "https://cdn.example/manifest.mpd".to_owned(),
                line: 14,
                detail: "unexpected tag".to_owned(),
            },
            FailureDetail::NotMediaPlaylist {
                url: "https://cdn.example/index.html".to_owned(),
            },
            FailureDetail::Select {
                detail: "no matching variant".to_owned(),
            },
            FailureDetail::LiveNotEnabled,
            FailureDetail::ClipBeyondEnd {
                duration_ms: 12_000,
            },
            FailureDetail::ClipLive,
            FailureDetail::UnsupportedEmptyPlaylist {
                url: "https://cdn.example/empty.m3u8".to_owned(),
            },
            FailureDetail::UnsupportedNoTargetDuration {
                url: "https://cdn.example/no-td.m3u8".to_owned(),
            },
            FailureDetail::UnsupportedEncryption {
                url: "https://cdn.example/enc.m3u8".to_owned(),
                line: 4,
            },
            FailureDetail::UnsupportedDash {
                url: "https://cdn.example/drm.mpd".to_owned(),
                line: 7,
                feature: "DRM (widevine)".to_owned(),
            },
            FailureDetail::UnsupportedNoSegmentIndex {
                url: "https://cdn.example/video.mp4".to_owned(),
            },
            FailureDetail::UnsupportedKeyWithoutUri {
                url: "https://cdn.example/list.m3u8".to_owned(),
            },
            FailureDetail::UnsupportedIFramesOnly {
                url: "https://cdn.example/iframes.m3u8".to_owned(),
            },
            FailureDetail::UnsupportedDeltaUpdate {
                url: "https://cdn.example/delta.m3u8".to_owned(),
            },
            FailureDetail::UnsupportedMerge {
                detail: "Vorbis -> Mp4".to_owned(),
            },
            FailureDetail::UnsupportedSubtitleFormat {
                url: "https://cdn.example/sub.m3u8".to_owned(),
            },
            FailureDetail::UnsupportedHls {
                detail: "mixed-init:0".to_owned(),
            },
            FailureDetail::UnsupportedOther {
                detail: "unsupported feature".to_owned(),
            },
            FailureDetail::ResponseTooLarge {
                url: "https://cdn.example/huge.m3u8".to_owned(),
                limit: 8 * 1024 * 1024,
            },
            FailureDetail::Integrity {
                url: "https://cdn.example/seg0.m4s".to_owned(),
                detail: "not-fmp4".to_owned(),
            },
            FailureDetail::Incomplete {
                url: "https://cdn.example/seg1.ts".to_owned(),
            },
            FailureDetail::OutputExists {
                path: "/tmp/video.mp4".to_owned(),
            },
            FailureDetail::OutputOccupied {
                path: "/tmp/video.mp4".to_owned(),
            },
            FailureDetail::WorkDirNotEmpty {
                path: "/tmp/video.hsdl".to_owned(),
            },
            FailureDetail::WorkDirLocked {
                path: "/tmp/video.hsdl".to_owned(),
            },
            FailureDetail::WorkDirCorrupt {
                path: "/tmp/video.hsdl".to_owned(),
                detail: "truncated state".to_owned(),
            },
            FailureDetail::WorkDirUnsupportedVersion {
                file: "state.json".to_owned(),
                found: 99,
                supported: 4,
            },
            FailureDetail::WorkDirKindMismatch {
                recorded_live: true,
                current_live: false,
            },
            FailureDetail::WorkDirKindMismatch {
                recorded_live: false,
                current_live: true,
            },
            FailureDetail::WorkDirNotLiveRecording,
            FailureDetail::WorkDirPreferenceChanged,
            FailureDetail::WorkDirTracksMismatch,
            FailureDetail::WorkDirPlanChanged,
            FailureDetail::WorkDirSelectionGone,
            FailureDetail::WorkDirSourceUnverified,
            FailureDetail::WorkDirFileChanged,
            FailureDetail::WorkDirUnaligned { track: 1 },
            FailureDetail::NothingRecorded,
            FailureDetail::NotExpected {
                url: "https://cdn.example/file.bin".to_owned(),
            },
            FailureDetail::NoSpace {
                path: "/tmp".to_owned(),
                needed: 1024,
                available: 128,
            },
            FailureDetail::LiveStalled {
                track: 0,
                status: Some(503),
            },
            FailureDetail::LiveStalled {
                track: 0,
                status: None,
            },
            FailureDetail::Io {
                path: "/tmp/out.mp4".to_owned(),
                detail: "permission denied".to_owned(),
            },
            FailureDetail::VolumeUnavailable {
                root: "/Volumes/USB".to_owned(),
                detail: "not mounted".to_owned(),
            },
            FailureDetail::SystemProxy {
                detail: "invalid pac".to_owned(),
            },
            FailureDetail::HttpClientInit {
                detail: "tls init failed".to_owned(),
            },
            FailureDetail::Remux {
                detail: "audio index out of range".to_owned(),
            },
            FailureDetail::InvalidInput {
                detail: "bad parameter".to_owned(),
            },
            FailureDetail::Cancelled,
            FailureDetail::Connection {
                kind: ConnectionKind::Reset,
                direct: true,
                detail: "rst".to_owned(),
            },
            FailureDetail::Connection {
                kind: ConnectionKind::Reset,
                direct: false,
                detail: "rst".to_owned(),
            },
            FailureDetail::Connection {
                kind: ConnectionKind::Unreachable,
                direct: true,
                detail: "timeout".to_owned(),
            },
            FailureDetail::Connection {
                kind: ConnectionKind::Unreachable,
                direct: false,
                detail: "timeout".to_owned(),
            },
            FailureDetail::Connection {
                kind: ConnectionKind::Proxy,
                direct: true,
                detail: "proxy".to_owned(),
            },
            FailureDetail::Connection {
                kind: ConnectionKind::Proxy,
                direct: false,
                detail: "proxy".to_owned(),
            },
            FailureDetail::ExpectedMediaGotPage,
            FailureDetail::DrmProtected,
            FailureDetail::PostBodyTooLarge { max_mib: 16 },
            FailureDetail::PostRedirect { status: 302 },
            FailureDetail::PostGotHtml,
            FailureDetail::PostCancelled,
            FailureDetail::PluginReplacing,
            FailureDetail::PluginTimedOut { secs: 30 },
            FailureDetail::PluginCrashed {
                detail: "exit code 1".to_owned(),
            },
            FailureDetail::PluginBroken {
                detail: "missing script".to_owned(),
            },
            FailureDetail::PluginSystem {
                detail: "spawn error".to_owned(),
            },
            FailureDetail::Raw {
                text: "upstream raw error".to_owned(),
            },
        ];

        for detail in &details {
            let hans = detail.text(Language::Hans);
            let hant = detail.text(Language::Hant);
            let en = detail.text(Language::English);
            assert!(!hans.is_empty());
            assert!(!hant.is_empty());
            assert!(!en.is_empty());
            assert!(!has_cjk(&en), "English leaked CJK: {en} (for {detail:?})");
            let encoded = serde_json::to_string(detail).unwrap();
            let decoded: FailureDetail = serde_json::from_str(&encoded).unwrap();
            assert_eq!(&decoded, detail);
        }

        let leftover = hs_m3u8_core::Leftover {
            path: std::path::PathBuf::from("/tmp/out.hsdl"),
            kind: hs_m3u8_core::LeftoverKind::WorkDir,
            cause: "directory not empty".to_owned(),
        };
        assert!(!has_cjk(&format_leftover(&leftover, Language::English)));
        assert!(format_leftover(&leftover, Language::Hant).contains("任務目錄"));

        assert!(!has_cjk(&format_merge_unsupported(
            &MergeUnsupported::NoStreams,
            Language::English
        )));
        assert!(!has_cjk(&format_integrity_failure(
            &IntegrityFailure::Padding,
            Language::English
        )));
        for probe_err in [
            "还没轮到探测它",
            "不支持受保护的媒体",
            "视频文件为空",
            "这是媒体分片，不是完整的视频文件",
            "返回的内容不是已知的视频格式",
            "返回的是网页（text/html），不是视频流",
            "检测超过 30 秒没有结果，已停止",
            "不是视频文件（image/png）",
            "请求 https://cdn.example/a.m3u8 失败：HTTP 状态 403",
            "其他未知中文探测原因",
        ] {
            let hans = translate_stream_probe_reason(probe_err, Language::Hans);
            let hant = translate_stream_probe_reason(probe_err, Language::Hant);
            let en = translate_stream_probe_reason(probe_err, Language::English);
            assert!(!hans.is_empty() && !hant.is_empty() && !en.is_empty());
            assert!(!has_cjk(&en), "English probe error leaked CJK: {en}");
        }
    }

    #[test]
    fn core_conversions_merge_integrity_and_leftovers_never_leak_cjk_in_english() {
        use hs_m3u8_core::remux::{Container, Origin, StreamKind};
        use hs_m3u8_core::{Leftover, LeftoverKind, Url};
        use std::path::PathBuf;
        use std::time::Duration;

        let u = || Box::new(Url::parse("https://cdn.example/item.m3u8?token=secret123").unwrap());
        let at = Origin::Track { group: 0, track: 0 };

        let merge_reasons = [
            MergeUnsupported::Codec {
                at,
                kind: StreamKind::Audio,
                codec: "vorbis",
                container: Container::Mp4,
            },
            MergeUnsupported::Mp3SampleRate {
                at,
                sample_rate: 11_025,
            },
            MergeUnsupported::SubtitleTooLong { at, bytes: 70_000 },
            MergeUnsupported::Eac3ShortFrames { at },
            MergeUnsupported::Eac3Substreams { at },
            MergeUnsupported::ParamsUnknown {
                at,
                kind: StreamKind::Video,
            },
            MergeUnsupported::LayoutChanged { at },
            MergeUnsupported::ConfigChanged {
                at,
                kind: StreamKind::Video,
            },
            MergeUnsupported::StreamChangedInGroup {
                at,
                kind: StreamKind::Audio,
            },
            MergeUnsupported::ParamsChangedInGroup {
                at,
                kind: StreamKind::Audio,
            },
            MergeUnsupported::FormatChangedInGroup { at },
            MergeUnsupported::DtsNotIncreasing {
                at,
                kind: StreamKind::Video,
            },
            MergeUnsupported::TimestampJump {
                at,
                kind: StreamKind::Video,
                segment: 2,
                jump_us: 9_000_000,
            },
            MergeUnsupported::NoKeyframe { at },
            MergeUnsupported::UntimedPackedAudio { at },
            MergeUnsupported::NoStreams,
        ];
        for reason in &merge_reasons {
            for lang in [Language::Hans, Language::Hant, Language::English] {
                let s = format_merge_unsupported(reason, lang);
                assert!(!s.is_empty());
                if lang == Language::English {
                    assert!(!has_cjk(&s), "MergeUnsupported leaked CJK: {s}");
                }
            }
            let fd = FailureDetail::from_core(&CoreError::Unsupported(Unsupported::Merge(
                reason.clone(),
            )));
            assert!(!has_cjk(&fd.text(Language::English)));
        }

        let integrity_items = [
            IntegrityFailure::Padding,
            IntegrityFailure::CipherLength(15),
            IntegrityFailure::RangeLength {
                expected: 100,
                found: 42,
            },
            IntegrityFailure::UnrecognizedSegment("<html>".to_owned()),
            IntegrityFailure::NotFmp4("bad".to_owned()),
            IntegrityFailure::Fmp4BoxTooSmall { at: 0, size: 4 },
            IntegrityFailure::Fmp4TrailingBytes { at: 8, len: 3 },
            IntegrityFailure::Fmp4Malformed { at: 16 },
            IntegrityFailure::Fmp4OpenBoxTooLarge {
                at: 0,
                size: 5_000_000_000,
            },
        ];
        for item in &integrity_items {
            for lang in [Language::Hans, Language::Hant, Language::English] {
                let s = format_integrity_failure(item, lang);
                assert!(!s.is_empty());
                if lang == Language::English {
                    assert!(!has_cjk(&s), "IntegrityFailure leaked CJK: {s}");
                }
            }
            let fd = FailureDetail::from_core(&CoreError::Integrity {
                url: u(),
                kind: item.clone(),
            });
            assert!(!fd.text(Language::Hans).contains("secret123"));
            assert!(!has_cjk(&fd.text(Language::English)));
        }

        let leftovers = [
            Leftover {
                path: PathBuf::from("/tmp/a.tmp"),
                kind: LeftoverKind::Removable,
                cause: "permission denied".to_owned(),
            },
            Leftover {
                path: PathBuf::from("/tmp/old.mp4"),
                kind: LeftoverKind::Displaced {
                    target: PathBuf::from("/tmp/final.mp4"),
                },
                cause: "cross-device link".to_owned(),
            },
            Leftover {
                path: PathBuf::from("/tmp/new.mp4"),
                kind: LeftoverKind::Installed,
                cause: "busy".to_owned(),
            },
            Leftover {
                path: PathBuf::from("/tmp/job.hsdl"),
                kind: LeftoverKind::WorkDir,
                cause: "底层中文原因".to_owned(),
            },
        ];
        for lo in &leftovers {
            assert!(!format_leftover(lo, Language::Hans).is_empty());
            assert!(!format_leftover(lo, Language::Hant).is_empty());
            let en = format_leftover(lo, Language::English);
            assert!(!has_cjk(&en), "Leftover leaked CJK: {en}");
        }

        let core_errors = [
            CoreError::KeyLength {
                url: u(),
                length: 12,
            },
            CoreError::Mpd {
                url: u(),
                line: 9,
                what: "缺少属性".to_owned(),
            },
            CoreError::NotMediaPlaylist { url: u() },
            CoreError::LiveNotEnabled,
            CoreError::ClipBeyondEnd {
                duration: Duration::from_millis(8_500),
            },
            CoreError::ClipLive,
            CoreError::Unsupported(Unsupported::EmptyPlaylist(u())),
            CoreError::Unsupported(Unsupported::NoTargetDuration(u())),
            CoreError::Unsupported(Unsupported::NoSegmentIndex(u())),
            CoreError::Unsupported(Unsupported::KeyWithoutUri(u())),
            CoreError::Unsupported(Unsupported::Hls(HlsUnsupported::MixedInit { track: 0 })),
            CoreError::Unsupported(Unsupported::Hls(HlsUnsupported::FormatChangedInGroup {
                group: 1,
                track: 0,
            })),
            CoreError::Unsupported(Unsupported::Hls(HlsUnsupported::BandwidthUnknown)),
            CoreError::Unsupported(Unsupported::InitChangesWithinGroup {
                track: 0,
                discontinuity: 2,
            }),
            CoreError::Unsupported(Unsupported::DiscontinuityMismatch {
                track: 1,
                first: vec![0, 1],
                found: vec![0],
            }),
            CoreError::Unsupported(Unsupported::NoMergeableGroup(u())),
            CoreError::Unsupported(Unsupported::Fmp4BaseDataOffset { url: u(), at: 64 }),
            CoreError::Unsupported(Unsupported::TsInit(u())),
            CoreError::Incomplete { url: u() },
            CoreError::OutputExists(PathBuf::from("/tmp/v.mp4")),
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::NotEmpty,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::Locked,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::Corrupt("bad json".to_owned()),
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::UnsupportedVersion {
                    file: "plan.json",
                    found: 9,
                    supported: 2,
                },
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::KindMismatch {
                    recorded: JobType::Live,
                    current: JobType::Vod,
                },
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::NotLiveRecording,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::PreferenceChanged,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::TracksMismatch,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::PlanChanged,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::SelectionGone,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::SourceUnverified,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::FileChanged,
            },
            CoreError::WorkDir {
                path: PathBuf::from("/tmp/v.hsdl"),
                problem: WorkDirProblem::Unaligned { track: 0 },
            },
            CoreError::NothingRecorded,
            CoreError::NotExpected { url: u() },
            CoreError::NoSpace {
                path: PathBuf::from("/tmp"),
                needed: 4096,
                available: 512,
            },
            CoreError::SystemProxy("代理语法无效".to_owned()),
            CoreError::HttpClientInit("TLS 初始化失败".to_owned()),
            CoreError::InvalidInput("起点晚于终点".to_owned()),
            CoreError::Cancelled,
        ];

        for err in &core_errors {
            let fd = FailureDetail::from_core(err);
            for lang in [Language::Hans, Language::Hant, Language::English] {
                let s = fd.text(lang);
                assert!(!s.is_empty());
                assert!(!s.contains("secret123"), "Query token leaked: {s}");
                if lang == Language::English {
                    assert!(!has_cjk(&s), "CoreError English leaked CJK: {s}");
                }
            }
        }
    }
}
