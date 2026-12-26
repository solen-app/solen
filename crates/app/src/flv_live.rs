//! HTTP-FLV 实时直播流探测、断流自动重连与分段安全录制引擎。
//!
//! 设计不变量：
//! - 严格手写重定向循环（最多 10 跳），跨源或 HTTPS→HTTP 降级时强制剥离 `Cookie` / `Authorization` / `Proxy-Authorization`；
//! - 复用 `solen_toolbox::flv_mux` 纯 Safe Rust 流式解析与无损封装，内存恒定有界防 OOM；
//! - 遇到网络闪断、EOF、编码参数变更或时间戳跳变时，立即安全封尾固化前序分段（绝不覆盖已有文件），再指数退避自动重连或无缝开启下一分段；
//! - 计入全局实时总速率统计但绝不受总限速与单任务限速约束，随时零延迟响应 `cancel`（暂停并保全当前分段）与 `stop`（停止并安全写出全部已录分段）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hs_m3u8_core::{FileInfo, Proxy, Url};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use solen_plugin::{Format, Protocol};
use solen_toolbox::flv_mux::MAX_LIVE_FLV_HEADER_OFFSET;
use solen_toolbox::{
    FinishedFlvSegment, FlvLiveSegmentWriter, FlvStreamParser, LiveSplitReason, LiveTagAction,
    StreamKind, probe_media,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    Failure, FailureKind, FlvLiveContainer, FlvLiveSegment, MediaSummary, RecordingLog,
    RecordingRun, SubtitleOutcome, TrackOutcome,
};

/// 最大允许的 HTTP 重定向跳转次数。
const MAX_REDIRECTS: usize = 10;
/// 连续读流空闲超时上限（超过则判定断流并触发封尾重连）。
const DEFAULT_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 连接建立与响应头超时。
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 重连最长停滞等待上限（超过且已有分段则安全收尾，否则报断流失败）。
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// 指数退避初始延迟与上限。
const DEFAULT_BACKOFF_BASE: Duration = Duration::from_millis(500);
const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(15);
/// 最小刷新进度间隔。
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);

/// HTTP-FLV 实时录制阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FlvLiveStage {
    Connecting,
    Recording,
    Reconnecting,
    Finalizing,
}

/// HTTP-FLV 直播实时进度快照（经 `Event::FlvLiveProgress` 广播给桌面舞台与控制协议）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlvLiveProgress {
    pub stage: FlvLiveStage,
    /// 全部已录分段与当前正在录分段的累计时长。
    pub duration: Duration,
    /// 累计已接收的有效流字节数（用于全局速度与码率计算）。
    pub bytes: u64,
    /// 当前正在录制的分段序号（从 1 开始）。
    pub current_segment: u32,
    /// 已安全封尾固化的分段数量（含跨重启继承的历史分段）。
    pub completed_segments: usize,
    /// 连续重连尝试次数（连上收到数据后清零）。
    pub reconnect_attempts: u32,
    /// 累计断流重连/切段次数。
    pub interruptions: u32,
    /// 最近一次断流或重连原因摘要（重连成功后清零）。
    pub last_error: Option<String>,
    /// 若设置了定时收尾，记录目标最大录制时长。
    pub max_duration: Option<Duration>,
}

/// HTTP-FLV 探测成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlvProbeInfo {
    pub final_url: Url,
    pub content_type: Option<String>,
    pub has_video: bool,
    pub has_audio: bool,
    pub title: Option<String>,
}

/// 录制超时与退避策略（生产用默认值，测试可缩小以加速验证）。
#[derive(Debug, Clone, Copy)]
pub struct FlvLivePolicy {
    pub connect_timeout: Duration,
    pub read_idle_timeout: Duration,
    pub stall_timeout: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}

impl Default for FlvLivePolicy {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_idle_timeout: DEFAULT_READ_IDLE_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            backoff_base: DEFAULT_BACKOFF_BASE,
            backoff_max: DEFAULT_BACKOFF_MAX,
        }
    }
}

/// 插件重解析刷新最新 HTTP-FLV 流地址的返回结果。
pub enum FlvUrlRefresh {
    /// 成功刷新出最新地址与请求头
    Updated {
        url: Url,
        headers: Vec<(String, String)>,
    },
    /// 主播已下播或直播已结束
    Offline,
    /// 暂时刷新失败（继续按退避重试）
    TemporaryError(String),
}

pub type RefreshUrlFn = Arc<
    dyn Fn(CancellationToken) -> Pin<Box<dyn Future<Output = FlvUrlRefresh> + Send>> + Send + Sync,
>;

pub type SegmentSealedFn = Arc<dyn Fn(&[FlvLiveSegment]) + Send + Sync>;
pub type BytesCallbackFn = Arc<dyn Fn(u64) + Send + Sync>;

/// 单次 HTTP-FLV 直播录制运行的输入上下文。
pub struct FlvLiveRunInput {
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub proxy: Proxy,
    pub output_path: PathBuf,
    pub work_dir: PathBuf,
    pub container: FlvLiveContainer,
    pub overwrite: bool,
    pub max_duration: Option<Duration>,
    pub existing_segments: Vec<FlvLiveSegment>,
    pub recording_log: RecordingLog,
    pub policy: FlvLivePolicy,
    pub cancel: CancellationToken,
    pub stop: CancellationToken,
    pub progress_tx: watch::Sender<FlvLiveProgress>,
    pub refresh_url: Option<RefreshUrlFn>,
    pub on_segment_sealed: Option<SegmentSealedFn>,
    pub on_bytes: Option<BytesCallbackFn>,
}

/// HTTP-FLV 录制结束结果。
pub enum FlvLiveOutcome {
    /// 正常结束（手动停止、达到定时收尾、主播下播且有已录分段）：已汇总全部成品分段。
    Done {
        segments: Vec<FlvLiveSegment>,
        duration: Duration,
        bytes: u64,
        resolution: Option<(u32, u32)>,
        media: Box<MediaSummary>,
        recording: Option<RecordingLog>,
    },
    /// 用户取消/暂停：前序及当前分段已安全封尾落盘，可随时继续录下一段或直接写出。
    Paused {
        segments: Vec<FlvLiveSegment>,
        recording: Option<RecordingLog>,
    },
    /// 失败（如无任何可写出分段、无法建连或协议错误）。
    Failed {
        failure: Failure,
        segments: Vec<FlvLiveSegment>,
        recording: Option<RecordingLog>,
    },
}

/// 判断经核心识别为 `FileInfo` 的响应是否为无限实时 HTTP-FLV 直播流：
/// - 必须无固定 `Content-Length`（排除普通有限长点播 `.flv` 文件）；
/// - 响应类型明确为 FLV，或 URL / 文件名以 `.flv` 结尾且响应非 HTML/JSON/纯文本。
pub(crate) fn is_http_flv_live_file(info: &FileInfo) -> bool {
    if info.length.is_some() {
        return false;
    }
    let mime = info.content_type.as_deref().map(|ct| {
        ct.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    });
    if let Some(ref m) = mime {
        if matches!(
            m.as_str(),
            "video/x-flv" | "video/flv" | "flv-application/octet-stream"
        ) {
            return true;
        }
        if m.starts_with("text/") || m == "application/json" || m == "application/xhtml+xml" {
            return false;
        }
    }
    let has_flv_ext = |s: &str| {
        s.rsplit('/')
            .next()
            .and_then(|seg| seg.rsplit_once('.'))
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("flv"))
    };
    has_flv_ext(info.url.path()) || info.file_name.as_deref().is_some_and(has_flv_ext)
}

/// 判断插件返回的直播格式是否为可由宿主原生录制的 HTTP-FLV 流。
pub(crate) fn is_plugin_flv_live_format(format: &Format) -> bool {
    let Ok(url) = Url::parse(&format.url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !format.hooks.is_empty()
        || format.segment_query.is_some()
        || format.key_query.is_some()
        || !format.video.maybe()
    {
        return false;
    }
    if format.protocol != Protocol::Http {
        return false;
    }
    format
        .ext
        .as_deref()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("flv"))
        || url
            .path()
            .rsplit('/')
            .next()
            .and_then(|seg| seg.rsplit_once('.'))
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("flv"))
}

/// 构造禁用自动重定向并遵循任务代理的 `reqwest::Client`。
fn build_http_client(proxy: &Proxy, connect_timeout: Duration) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .no_gzip()
        .no_brotli()
        .no_deflate();
    match proxy {
        Proxy::Direct => {
            builder = builder.no_proxy();
        }
        Proxy::System => {}
        Proxy::Url(proxy_url) => {
            let p = reqwest::Proxy::all(proxy_url.as_str())
                .map_err(|e| format!("无效代理配置：{e}"))?;
            builder = builder.proxy(p);
        }
    }
    builder
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))
}

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn build_header_map(headers: &[(String, String)], strip_sensitive: bool) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        if strip_sensitive && is_sensitive_header(k) {
            continue;
        }
        let Ok(name) = HeaderName::from_bytes(k.as_bytes()) else {
            continue;
        };
        let Ok(val) = HeaderValue::from_str(v) else {
            continue;
        };
        map.append(name, val);
    }
    map
}

enum OpenStreamError {
    Status { code: u16, reason: String },
    Network(String),
    NotFlv(String),
    Cancelled,
}

/// 手动跟随重定向打开 HTTP-FLV 响应流（跨源自动剥离敏感请求头）。
async fn open_flv_response(
    client: &reqwest::Client,
    initial_url: &Url,
    headers: &[(String, String)],
    cancel: &CancellationToken,
) -> Result<(Url, reqwest::Response), OpenStreamError> {
    let mut current = initial_url.clone();
    let mut stripped_sensitive = false;

    for _ in 0..=MAX_REDIRECTS {
        if cancel.is_cancelled() {
            return Err(OpenStreamError::Cancelled);
        }
        let req_headers = build_header_map(headers, stripped_sensitive);
        let send_fut = client.get(current.as_str()).headers(req_headers).send();
        let resp = match cancel.run_until_cancelled(send_fut).await {
            Some(Ok(resp)) => resp,
            Some(Err(err)) => return Err(OpenStreamError::Network(err.to_string())),
            None => return Err(OpenStreamError::Cancelled),
        };
        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(OpenStreamError::Status {
                    code: status.as_u16(),
                    reason: format!("重定向缺少 Location 头（HTTP {}）", status.as_u16()),
                });
            };
            let next = current
                .join(loc)
                .map_err(|e| OpenStreamError::Network(format!("重定向地址无效（{loc}）：{e}")))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(OpenStreamError::Network(format!(
                    "拒绝非 HTTP(S) 重定向协议：{}",
                    next.scheme()
                )));
            }
            if !same_origin(&current, &next) {
                stripped_sensitive = true;
            }
            current = next;
            continue;
        }
        if !status.is_success() {
            return Err(OpenStreamError::Status {
                code: status.as_u16(),
                reason: format!("服务器返回 HTTP {}", status.as_u16()),
            });
        }
        if let Some(ct) = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            let main_ct = ct
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if main_ct.starts_with("text/html") || main_ct == "application/xhtml+xml" {
                return Err(OpenStreamError::NotFlv(format!(
                    "服务器返回网页内容而非 FLV 直播流（Content-Type: {main_ct}）"
                )));
            }
        }
        return Ok((current, resp));
    }

    Err(OpenStreamError::Network("重定向次数超过上限".to_owned()))
}

/// 轻探测 HTTP-FLV 地址：连接并校验前 9 字节 `FLV\x01` 魔数后立即关闭，避免把 HTML 或普通文件误判为 FLV 直播流。
pub(crate) async fn probe_http_flv(
    url: &Url,
    headers: &[(String, String)],
    proxy: &Proxy,
    title: Option<String>,
    cancel: &CancellationToken,
) -> Result<FlvProbeInfo, Failure> {
    let client = build_http_client(proxy, DEFAULT_CONNECT_TIMEOUT).map_err(|msg| Failure {
        kind: FailureKind::Network,
        message: msg,
        detail: None,
    })?;
    let (final_url, resp) = match open_flv_response(&client, url, headers, cancel).await {
        Ok(pair) => pair,
        Err(OpenStreamError::Status { code, reason }) => {
            return Err(Failure {
                kind: FailureKind::Status(code),
                message: reason,
                detail: None,
            });
        }
        Err(OpenStreamError::Network(msg)) => {
            return Err(Failure {
                kind: FailureKind::Network,
                message: msg,
                detail: None,
            });
        }
        Err(OpenStreamError::NotFlv(msg)) => {
            return Err(Failure {
                kind: FailureKind::Malformed,
                message: msg,
                detail: None,
            });
        }
        Err(OpenStreamError::Cancelled) => {
            return Err(Failure {
                kind: FailureKind::Other,
                message: "已取消探测".to_owned(),
                detail: None,
            });
        }
    };
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let mut resp = resp;
    let mut header = Vec::with_capacity(16);
    while header.len() < 9 {
        let next = tokio::time::timeout(
            Duration::from_secs(10),
            cancel.run_until_cancelled(resp.chunk()),
        )
        .await;
        match next {
            Ok(Some(Ok(Some(chunk)))) => {
                let need = 9 - header.len();
                header.extend_from_slice(&chunk[..chunk.len().min(need)]);
            }
            Ok(Some(Err(err))) => {
                return Err(Failure {
                    kind: FailureKind::Network,
                    message: format!("读取 FLV 流头部失败：{err}"),
                    detail: None,
                });
            }
            Ok(Some(Ok(None))) => {
                return Err(Failure {
                    kind: FailureKind::Malformed,
                    message: "FLV 流提前结束，未读到有效头部".to_owned(),
                    detail: None,
                });
            }
            Ok(None) => {
                return Err(Failure {
                    kind: FailureKind::Other,
                    message: "已取消探测".to_owned(),
                    detail: None,
                });
            }
            Err(_) => {
                return Err(Failure {
                    kind: FailureKind::Network,
                    message: "等待 FLV 直播流首包超时".to_owned(),
                    detail: None,
                });
            }
        }
    }

    if &header[..3] != b"FLV" || header[3] != 1 {
        return Err(Failure {
            kind: FailureKind::Malformed,
            message: "响应内容不是有效的 FLV 流".to_owned(),
            detail: None,
        });
    }
    let data_offset = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if !(9..=MAX_LIVE_FLV_HEADER_OFFSET).contains(&data_offset) {
        return Err(Failure {
            kind: FailureKind::Malformed,
            message: format!("FLV 头偏移量异常：{data_offset}"),
            detail: None,
        });
    }
    let flags = header[4];
    Ok(FlvProbeInfo {
        final_url,
        content_type,
        has_video: (flags & 0x01) != 0,
        has_audio: (flags & 0x04) != 0,
        title,
    })
}

/// 独占发布结果：成功独占创建目标路径，或目标路径已存在。
enum PublishExclusive {
    Published,
    AlreadyExists,
}

/// 以覆盖模式将临时封尾文件发布到目标路径（同盘 rename，跨盘 copy+remove）。
fn publish_file_overwrite(temp_path: &Path, dest_path: &Path) -> Result<(), String> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败：{e}"))?;
    }
    match std::fs::rename(temp_path, dest_path) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(temp_path, dest_path).map_err(|e| format!("复制分段文件失败：{e}"))?;
            let _ = std::fs::remove_file(temp_path);
            Ok(())
        }
    }
}

/// 原子独占发布（绝不覆盖已存在文件，闭合 `exists()` + `rename()` 的 TOCTOU 竞态窗口）：
/// - 同盘优先使用 `hard_link`（若目标已存在原子返回 `AlreadyExists`）再删除临时文件；
/// - 跨文件系统或不支持硬链接时，回退至 `OpenOptions::create_new(true)` 流式复制并同步，失败时清理残留目标。
fn try_publish_exclusive(temp_path: &Path, dest_path: &Path) -> Result<PublishExclusive, String> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败：{e}"))?;
    }
    match std::fs::hard_link(temp_path, dest_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(temp_path);
            return Ok(PublishExclusive::Published);
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(PublishExclusive::AlreadyExists);
        }
        Err(_) => {}
    }
    let mut src =
        std::fs::File::open(temp_path).map_err(|e| format!("打开临时分段文件失败：{e}"))?;
    let mut dst = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest_path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(PublishExclusive::AlreadyExists);
        }
        Err(err) => return Err(format!("创建分段文件失败：{err}")),
    };
    if let Err(err) = std::io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
        drop(dst);
        let _ = std::fs::remove_file(dest_path);
        return Err(format!("写入分段文件失败：{err}"));
    }
    drop(dst);
    drop(src);
    let _ = std::fs::remove_file(temp_path);
    Ok(PublishExclusive::Published)
}

/// 按分段序号与覆盖策略原子发布临时封尾文件并返回最终落盘路径（`overwrite == false` 时绝不覆盖已有文件）。
fn publish_segment_with_policy(
    temp_path: &Path,
    base_output: &Path,
    container: FlvLiveContainer,
    segment_index: u32,
    overwrite: bool,
) -> Result<PathBuf, String> {
    let dir = base_output.parent().unwrap_or_else(|| Path::new("."));
    let stem = base_output
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("live");
    let ext = container.ext();
    let candidate = dir.join(format!("{stem}-part-{segment_index:03}.{ext}"));
    if overwrite {
        publish_file_overwrite(temp_path, &candidate)?;
        return Ok(candidate);
    }
    if matches!(
        try_publish_exclusive(temp_path, &candidate)?,
        PublishExclusive::Published
    ) {
        return Ok(candidate);
    }
    for n in 2..10000u32 {
        let numbered = dir.join(format!("{stem}-part-{segment_index:03} ({n}).{ext}"));
        if matches!(
            try_publish_exclusive(temp_path, &numbered)?,
            PublishExclusive::Published
        ) {
            return Ok(numbered);
        }
    }
    Err(format!(
        "分段 {segment_index} 输出路径重名次数超过上限，拒绝覆盖已有文件"
    ))
}

/// 计算已完成分段列表的总时长与总字节。
fn sum_segments(segments: &[FlvLiveSegment]) -> (Duration, u64) {
    let ms: u64 = segments
        .iter()
        .map(|s| s.duration_ms)
        .fold(0, u64::saturating_add);
    let bytes: u64 = segments
        .iter()
        .map(|s| s.bytes)
        .fold(0, u64::saturating_add);
    (Duration::from_millis(ms), bytes)
}

/// 归并后的 HTTP-FLV 成品分段摘要。
pub(crate) struct FinalizedFlvSegments {
    pub segments: Vec<FlvLiveSegment>,
    pub duration: Duration,
    pub bytes: u64,
    pub resolution: Option<(u32, u32)>,
    pub media: Box<MediaSummary>,
}

/// 汇总全部分段成品元数据（单段时归并至主输出路径，多段保留所有分段路径）。
pub(crate) fn finalize_flv_segments(
    base_output: &Path,
    container: FlvLiveContainer,
    overwrite: bool,
    mut segments: Vec<FlvLiveSegment>,
) -> Result<FinalizedFlvSegments, Failure> {
    if segments.is_empty() {
        return Err(Failure {
            kind: FailureKind::NothingToWrite,
            message: "尚未录到可保存的完整直播分段".to_owned(),
            detail: None,
        });
    }

    // 只有 1 个分段时，尽可能归并到干净的主输出路径；overwrite == false 时严格原子独占，绝不覆盖已有文件
    if segments.len() == 1 && segments[0].path != base_output {
        let moved = if overwrite {
            publish_file_overwrite(&segments[0].path, base_output).is_ok()
        } else {
            matches!(
                try_publish_exclusive(&segments[0].path, base_output),
                Ok(PublishExclusive::Published)
            )
        };
        if moved {
            segments[0].path = base_output.to_path_buf();
        }
    }

    let (total_dur, total_bytes) = sum_segments(&segments);
    let mut resolution = None;
    let mut video_outcome = TrackOutcome::Unknown;
    let mut audio_outcome = TrackOutcome::Unknown;

    if let Some(first) = segments.first()
        && let Ok(probed) = probe_media(&first.path)
    {
        if let Some(v) = probed.tracks.iter().find(|t| t.kind == StreamKind::Video) {
            if let (Some(w), Some(h)) = (v.width, v.height)
                && w > 0
                && h > 0
            {
                resolution = Some((w, h));
            }
            video_outcome = TrackOutcome::Present {
                codec: v.codec.clone(),
                width: v.width,
                height: v.height,
                sample_rate: None,
                channels: None,
                language: v.language.clone(),
            };
        } else {
            video_outcome = TrackOutcome::Absent;
        }
        if let Some(a) = probed.tracks.iter().find(|t| t.kind == StreamKind::Audio) {
            audio_outcome = TrackOutcome::Present {
                codec: a.codec.clone(),
                width: None,
                height: None,
                sample_rate: a.sample_rate,
                channels: a.channels,
                language: a.language.clone(),
            };
        } else {
            audio_outcome = TrackOutcome::Absent;
        }
    }

    let audio_tracks = if matches!(audio_outcome, TrackOutcome::Present { .. }) {
        vec![audio_outcome.clone()]
    } else {
        Vec::new()
    };

    let media = MediaSummary {
        container: Some(match container {
            FlvLiveContainer::Mp4 => "MP4".to_owned(),
            FlvLiveContainer::Matroska => "MKV".to_owned(),
        }),
        video: video_outcome,
        audio: audio_outcome,
        audio_tracks,
        subtitle: SubtitleOutcome::None,
        subtitle_tracks: Vec::new(),
        clip: None,
        unpreserved: Vec::new(),
        live_tails: Vec::new(),
        live_segments: segments.clone(),
        sidecar_files: Vec::new(),
    };

    Ok(FinalizedFlvSegments {
        segments,
        duration: total_dur,
        bytes: total_bytes,
        resolution,
        media: Box::new(media),
    })
}

/// 单个连接在专用阻塞线程中完成 FLV 增量解包与 FFmpeg 容器写入（不阻塞 Tokio 异步线程，且天然保持有界内存背压）。
struct ConnWorkerConfig {
    output_path: PathBuf,
    work_dir: PathBuf,
    container: FlvLiveContainer,
    overwrite: bool,
    base_done_duration: Duration,
    max_duration: Option<Duration>,
    start_index: u32,
    existing_segments: Vec<FlvLiveSegment>,
    on_segment_sealed: Option<SegmentSealedFn>,
    active_us: Arc<AtomicU64>,
    got_media: Arc<AtomicBool>,
    reached_max: Arc<AtomicBool>,
    worker_failed: Arc<AtomicBool>,
    worker_done: CancellationToken,
}

struct ConnWorkerResult {
    sealed_segments: Vec<FlvLiveSegment>,
    split_interruptions: u32,
    split_marks: Vec<Duration>,
    reached_max_duration: bool,
    fatal_error: Option<String>,
}

enum WorkerCmd {
    Chunk(Vec<u8>),
    Finish(&'static str),
}

fn run_blocking_flv_worker(
    mut rx: mpsc::Receiver<WorkerCmd>,
    cfg: ConnWorkerConfig,
) -> ConnWorkerResult {
    let mut parser = FlvStreamParser::new();
    let mut writer: Option<FlvLiveSegmentWriter> = None;
    let mut next_index = cfg.start_index;
    let mut all_segments = cfg.existing_segments;
    let mut newly_sealed = Vec::new();
    let mut split_interruptions = 0u32;
    let mut split_marks = Vec::new();
    let mut done_dur = cfg.base_done_duration;
    let mut reached_max_duration = false;
    let mut fatal_error: Option<String> = None;
    let mut end_reason: &'static str = "eof";

    let temp_path_for = |idx: u32| {
        cfg.work_dir
            .join(format!("part-{idx:03}.tmp.{}", cfg.container.ext()))
    };

    while let Some(cmd) = rx.blocking_recv() {
        let bytes = match cmd {
            WorkerCmd::Chunk(b) => b,
            WorkerCmd::Finish(reason) => {
                end_reason = reason;
                break;
            }
        };
        if reached_max_duration || fatal_error.is_some() {
            break;
        }
        parser.push(&bytes);
        loop {
            match parser.next_tag() {
                Ok(Some(tag)) => {
                    if writer.is_none()
                        && let Some(hdr) = parser.header()
                    {
                        writer = Some(FlvLiveSegmentWriter::new(
                            temp_path_for(next_index),
                            cfg.container.toolbox_container(),
                            hdr.has_video,
                            hdr.has_audio,
                        ));
                    }
                    if let Some(mut w) = writer.take() {
                        match w.push_tag(&tag) {
                            Ok(LiveTagAction::Consumed) => {
                                if w.has_written_packets() {
                                    cfg.got_media.store(true, Ordering::Release);
                                    let active_us = w.recorded_duration_us();
                                    cfg.active_us.store(active_us, Ordering::Relaxed);
                                    if let Some(limit) = cfg.max_duration {
                                        let total_cur = done_dur
                                            .saturating_add(Duration::from_micros(active_us));
                                        if total_cur >= limit {
                                            reached_max_duration = true;
                                            cfg.reached_max.store(true, Ordering::Release);
                                            end_reason = "duration-reached";
                                            writer = Some(w);
                                            break;
                                        }
                                    }
                                }
                                writer = Some(w);
                            }
                            Ok(LiveTagAction::SplitRequired(split_reason)) => {
                                let reason_code = match split_reason {
                                    LiveSplitReason::CodecChanged => "codec-changed",
                                    LiveSplitReason::TimestampJump => "timestamp-jump",
                                };
                                let prev_v = w.video_track().cloned();
                                let prev_a = w.audio_track().cloned();
                                match seal_writer(
                                    w,
                                    &cfg.output_path,
                                    cfg.container,
                                    next_index,
                                    cfg.overwrite,
                                    reason_code,
                                ) {
                                    Ok(Some(seg)) => {
                                        done_dur = done_dur
                                            .saturating_add(Duration::from_millis(seg.duration_ms));
                                        all_segments.push(seg.clone());
                                        newly_sealed.push(seg);
                                        next_index = next_index.saturating_add(1);
                                        split_interruptions = split_interruptions.saturating_add(1);
                                        split_marks.push(done_dur);
                                        cfg.active_us.store(0, Ordering::Relaxed);
                                        if let Some(ref cb) = cfg.on_segment_sealed {
                                            cb(&all_segments);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        fatal_error = Some(e);
                                        cfg.worker_failed.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                                let mut next_writer = match split_reason {
                                    LiveSplitReason::TimestampJump => {
                                        FlvLiveSegmentWriter::with_tracks(
                                            temp_path_for(next_index),
                                            cfg.container.toolbox_container(),
                                            prev_v,
                                            prev_a,
                                        )
                                    }
                                    LiveSplitReason::CodecChanged => {
                                        let (keep_v, keep_a) = if tag.tag_type == 9 {
                                            (None, prev_a)
                                        } else {
                                            (prev_v, None)
                                        };
                                        FlvLiveSegmentWriter::with_tracks(
                                            temp_path_for(next_index),
                                            cfg.container.toolbox_container(),
                                            keep_v,
                                            keep_a,
                                        )
                                    }
                                };
                                if let Err(e) = next_writer.push_tag(&tag) {
                                    fatal_error = Some(e.to_string());
                                    cfg.worker_failed.store(true, Ordering::Release);
                                    let _ = next_writer.finish();
                                    break;
                                }
                                writer = Some(next_writer);
                            }
                            Err(e) => {
                                fatal_error = Some(e.to_string());
                                cfg.worker_failed.store(true, Ordering::Release);
                                let _ = w.finish();
                                break;
                            }
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    fatal_error = Some(e.to_string());
                    cfg.worker_failed.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if reached_max_duration || fatal_error.is_some() {
            cfg.worker_done.cancel();
            break;
        }
    }
    cfg.worker_done.cancel();

    if let Some(w) = writer.take() {
        let reason = if reached_max_duration {
            "duration-reached"
        } else if fatal_error.is_some() {
            "network"
        } else {
            end_reason
        };
        match seal_writer(
            w,
            &cfg.output_path,
            cfg.container,
            next_index,
            cfg.overwrite,
            reason,
        ) {
            Ok(Some(seg)) => {
                all_segments.push(seg.clone());
                newly_sealed.push(seg);
                if let Some(ref cb) = cfg.on_segment_sealed {
                    cb(&all_segments);
                }
            }
            Ok(None) => {}
            Err(e) => {
                if fatal_error.is_none() {
                    fatal_error = Some(e);
                }
            }
        }
    }

    ConnWorkerResult {
        sealed_segments: newly_sealed,
        split_interruptions,
        split_marks,
        reached_max_duration,
        fatal_error,
    }
}

/// 封尾并固化单个正在录制的分段写入器。
fn seal_writer(
    writer: FlvLiveSegmentWriter,
    base_output: &Path,
    container: FlvLiveContainer,
    segment_index: u32,
    overwrite: bool,
    split_reason: &'static str,
) -> Result<Option<FlvLiveSegment>, String> {
    let finished: Option<FinishedFlvSegment> = writer
        .finish()
        .map_err(|e| format!("封尾分段 {segment_index} 失败：{e}"))?;
    let Some(seg) = finished else {
        return Ok(None);
    };
    let dest =
        publish_segment_with_policy(&seg.path, base_output, container, segment_index, overwrite)?;
    Ok(Some(FlvLiveSegment {
        index: segment_index,
        path: dest,
        duration_ms: seg.duration_us / 1000,
        bytes: seg.bytes,
        split_reason: Some(split_reason.to_owned()),
    }))
}

/// 运行 HTTP-FLV 实时直播录制主循环（含自动重连、编码参数/时间戳跳变自动切段、定时收尾与零竞态停止）。
pub(crate) async fn record_http_flv(input: FlvLiveRunInput) -> FlvLiveOutcome {
    let FlvLiveRunInput {
        mut url,
        mut headers,
        proxy,
        output_path,
        work_dir,
        container,
        overwrite,
        max_duration,
        mut existing_segments,
        recording_log,
        policy,
        cancel,
        stop,
        progress_tx,
        refresh_url,
        on_segment_sealed,
        on_bytes,
    } = input;

    if let Err(err) = std::fs::create_dir_all(&work_dir) {
        return FlvLiveOutcome::Failed {
            failure: Failure {
                kind: FailureKind::Disk,
                message: format!("创建直播工作目录失败：{err}"),
                detail: None,
            },
            segments: existing_segments,
            recording: None,
        };
    }

    let client = match build_http_client(&proxy, policy.connect_timeout) {
        Ok(c) => c,
        Err(msg) => {
            return FlvLiveOutcome::Failed {
                failure: Failure {
                    kind: FailureKind::Network,
                    message: msg,
                    detail: None,
                },
                segments: existing_segments,
                recording: None,
            };
        }
    };

    let mut recording = RecordingRun::resume(recording_log);
    let mut next_index: u32 = existing_segments
        .iter()
        .map(|s| s.index)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut total_received_bytes: u64 = existing_segments
        .iter()
        .map(|s| s.bytes)
        .fold(0, u64::saturating_add);
    let mut reconnect_attempts: u32 = 0;
    let mut interruptions: u32 = 0;
    let mut stall_since: Option<Instant> = None;
    let mut last_error: Option<String> = None;
    let mut last_emit = Instant::now() - PROGRESS_EMIT_INTERVAL;

    let emit = |tx: &watch::Sender<FlvLiveProgress>,
                stage: FlvLiveStage,
                segs: &[FlvLiveSegment],
                active_us: u64,
                bytes: u64,
                cur_idx: u32,
                attempts: u32,
                interr: u32,
                err: Option<String>| {
        let (done_dur, _) = sum_segments(segs);
        let duration = done_dur.saturating_add(Duration::from_micros(active_us));
        tx.send_replace(FlvLiveProgress {
            stage,
            duration,
            bytes,
            current_segment: cur_idx,
            completed_segments: segs.len(),
            reconnect_attempts: attempts,
            interruptions: interr,
            last_error: err,
            max_duration,
        });
    };

    // 检查续录前是否已达定时收尾上限
    let finish_ctx = FinishCtx {
        base_output: &output_path,
        container,
        overwrite,
        progress_tx: &progress_tx,
        work_dir: &work_dir,
    };
    if let Some(limit) = max_duration
        && sum_segments(&existing_segments).0 >= limit
    {
        return finish_done(finish_ctx, existing_segments, recording.finish());
    }

    loop {
        if cancel.is_cancelled() {
            return FlvLiveOutcome::Paused {
                segments: existing_segments,
                recording: recording.finish(),
            };
        }
        if stop.is_cancelled() {
            return finish_done(finish_ctx, existing_segments, recording.finish());
        }

        let stage = if reconnect_attempts == 0 {
            FlvLiveStage::Connecting
        } else {
            FlvLiveStage::Reconnecting
        };
        emit(
            &progress_tx,
            stage,
            &existing_segments,
            0,
            total_received_bytes,
            next_index,
            reconnect_attempts,
            interruptions,
            last_error.clone(),
        );

        let open_cancel = cancel.child_token();
        let opened = tokio::select! {
            res = open_flv_response(&client, &url, &headers, &open_cancel) => Some(res),
            () = stop.cancelled() => {
                open_cancel.cancel();
                None
            }
        };

        let Some(opened) = opened else {
            return finish_done(finish_ctx, existing_segments, recording.finish());
        };

        let resp = match opened {
            Ok((_final_url, resp)) => resp,
            Err(OpenStreamError::Cancelled) => {
                return FlvLiveOutcome::Paused {
                    segments: existing_segments,
                    recording: recording.finish(),
                };
            }
            Err(OpenStreamError::Status { code, reason }) => {
                // 401/403/404/410 时若绑定插件源则自动重新 resolve 刷新新鲜地址（同步响应 cancel/stop）
                if matches!(code, 401 | 403 | 404 | 410)
                    && let Some(ref refresh) = refresh_url
                {
                    let refresh_cancel = cancel.child_token();
                    let refreshed = tokio::select! {
                        res = refresh(refresh_cancel.clone()) => Some(res),
                        () = stop.cancelled() => {
                            refresh_cancel.cancel();
                            None
                        }
                        () = cancel.cancelled() => {
                            refresh_cancel.cancel();
                            None
                        }
                    };
                    if cancel.is_cancelled() {
                        return FlvLiveOutcome::Paused {
                            segments: existing_segments,
                            recording: recording.finish(),
                        };
                    }
                    if stop.is_cancelled() {
                        return finish_done(finish_ctx, existing_segments, recording.finish());
                    }
                    match refreshed {
                        Some(FlvUrlRefresh::Updated {
                            url: new_url,
                            headers: new_headers,
                        }) => {
                            url = new_url;
                            headers = new_headers;
                            last_error = Some(reason);
                            // 首次失效立即用新地址重连一次，但从首次失效就开始计算 stall_timeout；
                            // 若连续多次刷新仍反复失效，必须退避并受 stall_timeout 约束，防止死循环打爆接口。
                            if reconnect_attempts == 0 {
                                stall_since.get_or_insert_with(Instant::now);
                                reconnect_attempts = reconnect_attempts.saturating_add(1);
                                continue;
                            }
                            if check_stall_exceeded(&mut stall_since, policy.stall_timeout) {
                                return finish_or_fail_stalled(
                                    finish_ctx,
                                    existing_segments,
                                    recording.finish(),
                                    last_error,
                                );
                            }
                            reconnect_attempts = reconnect_attempts.saturating_add(1);
                            wait_backoff(reconnect_attempts, policy, &cancel, &stop).await;
                            continue;
                        }
                        Some(FlvUrlRefresh::Offline) => {
                            if !existing_segments.is_empty() {
                                return finish_done(
                                    finish_ctx,
                                    existing_segments,
                                    recording.finish(),
                                );
                            }
                            return FlvLiveOutcome::Failed {
                                failure: Failure {
                                    kind: FailureKind::WebGone,
                                    message: "主播当前未开播或直播已结束".to_owned(),
                                    detail: None,
                                },
                                segments: existing_segments,
                                recording: recording.finish(),
                            };
                        }
                        Some(FlvUrlRefresh::TemporaryError(err)) => {
                            last_error = Some(err);
                        }
                        None => {
                            return FlvLiveOutcome::Paused {
                                segments: existing_segments,
                                recording: recording.finish(),
                            };
                        }
                    }
                } else {
                    last_error = Some(reason.clone());
                }

                // 若不可刷新且为 401/403，无需无限等待，立即反馈或收尾已录分段
                if matches!(code, 401 | 403) && refresh_url.is_none() {
                    if !existing_segments.is_empty() {
                        return finish_done(finish_ctx, existing_segments, recording.finish());
                    }
                    return FlvLiveOutcome::Failed {
                        failure: Failure {
                            kind: FailureKind::Status(code),
                            message: reason,
                            detail: None,
                        },
                        segments: existing_segments,
                        recording: recording.finish(),
                    };
                }

                if check_stall_exceeded(&mut stall_since, policy.stall_timeout) {
                    return finish_or_fail_stalled(
                        finish_ctx,
                        existing_segments,
                        recording.finish(),
                        last_error,
                    );
                }
                reconnect_attempts = reconnect_attempts.saturating_add(1);
                if wait_backoff(reconnect_attempts, policy, &cancel, &stop).await {
                    continue;
                }
                continue;
            }
            Err(OpenStreamError::Network(err) | OpenStreamError::NotFlv(err)) => {
                last_error = Some(err);
                if check_stall_exceeded(&mut stall_since, policy.stall_timeout) {
                    return finish_or_fail_stalled(
                        finish_ctx,
                        existing_segments,
                        recording.finish(),
                        last_error,
                    );
                }
                reconnect_attempts = reconnect_attempts.saturating_add(1);
                wait_backoff(reconnect_attempts, policy, &cancel, &stop).await;
                continue;
            }
        };

        // 成功连上响应流：启动专用阻塞写盘线程，逐块读取并流式解析封包（有界队列 32 块防 OOM）
        let mut resp = resp;
        let active_us = Arc::new(AtomicU64::new(0));
        let got_media = Arc::new(AtomicBool::new(false));
        let reached_max = Arc::new(AtomicBool::new(false));
        let worker_failed = Arc::new(AtomicBool::new(false));
        let worker_done = CancellationToken::new();
        let (done_dur_before, _) = sum_segments(&existing_segments);
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>(32);
        let worker_cfg = ConnWorkerConfig {
            output_path: output_path.clone(),
            work_dir: work_dir.clone(),
            container,
            overwrite,
            base_done_duration: done_dur_before,
            max_duration,
            start_index: next_index,
            existing_segments: existing_segments.clone(),
            on_segment_sealed: on_segment_sealed.clone(),
            active_us: active_us.clone(),
            got_media: got_media.clone(),
            reached_max: reached_max.clone(),
            worker_failed: worker_failed.clone(),
            worker_done: worker_done.clone(),
        };
        let worker_handle =
            tokio::task::spawn_blocking(move || run_blocking_flv_worker(cmd_rx, worker_cfg));

        let mut reconnected_marked = false;
        let conn_end_reason: &'static str;

        loop {
            if reached_max.load(Ordering::Acquire) {
                conn_end_reason = "duration-reached";
                break;
            }
            if worker_failed.load(Ordering::Acquire) {
                conn_end_reason = "network";
                break;
            }
            let chunk_res = tokio::select! {
                () = cancel.cancelled() => {
                    conn_end_reason = "paused";
                    break;
                }
                () = stop.cancelled() => {
                    conn_end_reason = "stopped";
                    break;
                }
                () = worker_done.cancelled() => {
                    conn_end_reason = if reached_max.load(Ordering::Acquire) {
                        "duration-reached"
                    } else {
                        "network"
                    };
                    break;
                }
                next = tokio::time::timeout(policy.read_idle_timeout, resp.chunk()) => next,
            };

            let chunk = match chunk_res {
                Ok(Ok(Some(bytes))) => bytes,
                Ok(Err(err)) => {
                    last_error = Some(format!("读取直播流中断：{err}"));
                    conn_end_reason = "network";
                    break;
                }
                Ok(Ok(None)) => {
                    conn_end_reason = "eof";
                    break;
                }
                Err(_) => {
                    last_error = Some("直播流长时间无新数据，准备重连".to_owned());
                    conn_end_reason = "network";
                    break;
                }
            };

            if chunk.is_empty() {
                continue;
            }
            let chunk_len = chunk.len() as u64;
            total_received_bytes = total_received_bytes.saturating_add(chunk_len);
            if let Some(ref cb) = on_bytes {
                cb(chunk_len);
            }
            if cmd_tx.send(WorkerCmd::Chunk(chunk.to_vec())).await.is_err() {
                conn_end_reason = "network";
                break;
            }

            if !reconnected_marked && got_media.load(Ordering::Acquire) {
                reconnected_marked = true;
                if reconnect_attempts > 0 {
                    recording.record_flv_event(done_dur_before, true);
                }
                reconnect_attempts = 0;
                stall_since = None;
                last_error = None;
            }

            if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                let cur_us = active_us.load(Ordering::Relaxed);
                emit(
                    &progress_tx,
                    FlvLiveStage::Recording,
                    &existing_segments,
                    cur_us,
                    total_received_bytes,
                    next_index,
                    reconnect_attempts,
                    interruptions,
                    last_error.clone(),
                );
                last_emit = Instant::now();
            }
        }

        // 通知写盘线程安全封尾当前分段并等待落盘完成
        let _ = cmd_tx.send(WorkerCmd::Finish(conn_end_reason)).await;
        drop(cmd_tx);
        let worker_res = match worker_handle.await {
            Ok(res) => res,
            Err(err) => ConnWorkerResult {
                sealed_segments: Vec::new(),
                split_interruptions: 0,
                split_marks: Vec::new(),
                reached_max_duration: false,
                fatal_error: Some(format!("写盘线程异常终止：{err}")),
            },
        };
        let got_media_this_conn =
            got_media.load(Ordering::Acquire) || !worker_res.sealed_segments.is_empty();
        let reached_max_duration = worker_res.reached_max_duration;
        for mark in worker_res.split_marks {
            recording.record_flv_event(mark, true);
        }
        interruptions = interruptions.saturating_add(worker_res.split_interruptions);
        for seg in worker_res.sealed_segments {
            next_index = next_index.max(seg.index.saturating_add(1));
            existing_segments.push(seg);
        }
        if let Some(err) = worker_res.fatal_error {
            last_error = Some(err);
        }

        if cancel.is_cancelled() {
            return FlvLiveOutcome::Paused {
                segments: existing_segments,
                recording: recording.finish(),
            };
        }
        if stop.is_cancelled() || reached_max_duration {
            return finish_done(finish_ctx, existing_segments, recording.finish());
        }

        // 连接意外断开或主播断流 EOF：记录一次断流并进入指数退避重连
        if got_media_this_conn {
            interruptions = interruptions.saturating_add(1);
            stall_since = Some(Instant::now());
        } else if check_stall_exceeded(&mut stall_since, policy.stall_timeout) {
            return finish_or_fail_stalled(
                finish_ctx,
                existing_segments,
                recording.finish(),
                last_error,
            );
        }
        reconnect_attempts = reconnect_attempts.saturating_add(1);
        emit(
            &progress_tx,
            FlvLiveStage::Reconnecting,
            &existing_segments,
            0,
            total_received_bytes,
            next_index,
            reconnect_attempts,
            interruptions,
            last_error.clone(),
        );
        wait_backoff(reconnect_attempts, policy, &cancel, &stop).await;
    }
}

fn check_stall_exceeded(stall_since: &mut Option<Instant>, limit: Duration) -> bool {
    let start = *stall_since.get_or_insert_with(Instant::now);
    start.elapsed() >= limit
}

async fn wait_backoff(
    attempt: u32,
    policy: FlvLivePolicy,
    cancel: &CancellationToken,
    stop: &CancellationToken,
) -> bool {
    let shift = attempt.saturating_sub(1).min(6);
    let delay = policy
        .backoff_base
        .saturating_mul(1u32 << shift)
        .min(policy.backoff_max);
    tokio::select! {
        () = tokio::time::sleep(delay) => true,
        () = cancel.cancelled() => false,
        () = stop.cancelled() => false,
    }
}

#[derive(Clone, Copy)]
struct FinishCtx<'a> {
    base_output: &'a Path,
    container: FlvLiveContainer,
    overwrite: bool,
    progress_tx: &'a watch::Sender<FlvLiveProgress>,
    work_dir: &'a Path,
}

fn finish_done(
    ctx: FinishCtx<'_>,
    segments: Vec<FlvLiveSegment>,
    recording: Option<RecordingLog>,
) -> FlvLiveOutcome {
    ctx.progress_tx
        .send_modify(|p| p.stage = FlvLiveStage::Finalizing);
    let _ = std::fs::remove_dir_all(ctx.work_dir);
    match finalize_flv_segments(
        ctx.base_output,
        ctx.container,
        ctx.overwrite,
        segments.clone(),
    ) {
        Ok(fin) => FlvLiveOutcome::Done {
            segments: fin.segments,
            duration: fin.duration,
            bytes: fin.bytes,
            resolution: fin.resolution,
            media: fin.media,
            recording,
        },
        Err(failure) => FlvLiveOutcome::Failed {
            failure,
            segments,
            recording,
        },
    }
}

fn finish_or_fail_stalled(
    ctx: FinishCtx<'_>,
    segments: Vec<FlvLiveSegment>,
    recording: Option<RecordingLog>,
    last_error: Option<String>,
) -> FlvLiveOutcome {
    if !segments.is_empty() {
        return finish_done(ctx, segments, recording);
    }
    FlvLiveOutcome::Failed {
        failure: Failure {
            kind: FailureKind::Stalled,
            message: last_error.unwrap_or_else(|| "直播流长时间断流且无法重连".to_owned()),
            detail: None,
        },
        segments,
        recording,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_http_flv_live_only_when_unbounded() {
        let live_ct = FileInfo {
            url: Url::parse("https://live.example.com/stream").unwrap(),
            file_name: None,
            length: None,
            accepts_ranges: false,
            etag: None,
            last_modified: None,
            content_type: Some("video/x-flv".to_owned()),
        };
        assert!(is_http_flv_live_file(&live_ct));

        let live_ext = FileInfo {
            url: Url::parse("https://live.example.com/room/123.flv?token=abc").unwrap(),
            file_name: None,
            length: None,
            accepts_ranges: false,
            etag: None,
            last_modified: None,
            content_type: Some("application/octet-stream".to_owned()),
        };
        assert!(is_http_flv_live_file(&live_ext));

        // 有限长度 .flv 文件是点播普通文件，绝不误判为直播
        let vod_flv = FileInfo {
            length: Some(10_485_760),
            ..live_ext.clone()
        };
        assert!(!is_http_flv_live_file(&vod_flv));

        // HTML 错误页即使 URL 带 .flv 也不误判
        let html_flv = FileInfo {
            content_type: Some("text/html; charset=utf-8".to_owned()),
            ..live_ext
        };
        assert!(!is_http_flv_live_file(&html_flv));
    }

    #[test]
    fn sensitive_headers_stripped_on_cross_origin_redirect() {
        let a = Url::parse("https://origin.example.com/live.flv").unwrap();
        let b = Url::parse("https://cdn.other.com/live.flv").unwrap();
        let c = Url::parse("http://origin.example.com/live.flv").unwrap();
        assert!(!same_origin(&a, &b));
        assert!(!same_origin(&a, &c));
        assert!(same_origin(
            &a,
            &Url::parse("https://origin.example.com/other.flv").unwrap()
        ));

        let headers = vec![
            ("Cookie".to_owned(), "sid=secret".to_owned()),
            ("Authorization".to_owned(), "Bearer tok".to_owned()),
            (
                "Referer".to_owned(),
                "https://origin.example.com/".to_owned(),
            ),
        ];
        let stripped = build_header_map(&headers, true);
        assert!(stripped.get("cookie").is_none());
        assert!(stripped.get("authorization").is_none());
        assert!(stripped.get("referer").is_some());
    }

    #[test]
    fn plugin_flv_format_and_segment_path_avoid_overwrite() {
        let flv_fmt = Format {
            id: "flv".into(),
            url: "https://live.example.com/room/1.flv".into(),
            ext: Some("flv".into()),
            protocol: Protocol::Http,
            video: solen_plugin::Track::Codec("h264".into()),
            audio: solen_plugin::Track::Codec("aac".into()),
            width: Some(1280),
            height: Some(720),
            fps: None,
            bitrate: Some(2000.0),
            size: None,
            note: None,
            language: None,
            language_preference: None,
            dynamic_range: None,
            headers: Vec::new(),
            cookie: None,
            manifest_url: None,
            manifest_cookie: None,
            chunk_size: None,
            available_at: None,
            download: solen_plugin::DownloadBy::Auto,
            hooks: Vec::new(),
            segment_query: None,
            key_query: None,
        };
        assert!(is_plugin_flv_live_format(&flv_fmt));

        let mut hls_fmt = flv_fmt.clone();
        hls_fmt.protocol = Protocol::Hls;
        assert!(!is_plugin_flv_live_format(&hls_fmt));

        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("live.mp4");
        let tmp1 = dir.path().join("tmp1.mp4");
        std::fs::write(&tmp1, b"seg1").unwrap();
        let p1 = publish_segment_with_policy(&tmp1, &base, FlvLiveContainer::Mp4, 1, false)
            .expect("首次独占发布应成功");
        assert_eq!(p1, dir.path().join("live-part-001.mp4"));
        assert_eq!(std::fs::read(&p1).unwrap(), b"seg1");

        // overwrite == false 时绝不覆盖已有文件，自动递增编号
        let tmp2 = dir.path().join("tmp2.mp4");
        std::fs::write(&tmp2, b"seg2").unwrap();
        let p2 = publish_segment_with_policy(&tmp2, &base, FlvLiveContainer::Mp4, 1, false)
            .expect("非覆盖冲突时应顺延编号");
        assert_eq!(p2, dir.path().join("live-part-001 (2).mp4"));
        assert_eq!(std::fs::read(&p1).unwrap(), b"seg1");
        assert_eq!(std::fs::read(&p2).unwrap(), b"seg2");

        // overwrite == true 时允许覆盖原目标路径
        let tmp3 = dir.path().join("tmp3.mp4");
        std::fs::write(&tmp3, b"seg3").unwrap();
        let p3 = publish_segment_with_policy(&tmp3, &base, FlvLiveContainer::Mp4, 1, true)
            .expect("允许覆盖时应写入原分段路径");
        assert_eq!(p3, p1);
        assert_eq!(std::fs::read(&p1).unwrap(), b"seg3");

        // 0 分段定稿必须报 NothingToWrite
        let err = finalize_flv_segments(&base, FlvLiveContainer::Mp4, false, Vec::new())
            .err()
            .expect("0 分段定稿应失败");
        assert_eq!(err.kind, FailureKind::NothingToWrite);
    }

    #[tokio::test]
    async fn probe_and_record_http_flv_cover_redirect_refresh_max_duration_and_errors() {
        use axum::Router;
        use axum::extract::State;
        use axum::http::{HeaderMap as AxumHeaders, StatusCode, header};
        use axum::response::Response;
        use axum::routing::get;

        #[derive(Clone)]
        struct MockState {
            seen_auth_on_cdn: Arc<AtomicBool>,
            seen_cookie_on_cdn: Arc<AtomicBool>,
            flv_bytes: Arc<Vec<u8>>,
        }

        // 构造极简合法 FLV（H.264 64x64 + AAC 48kHz）
        let sps: &[u8] = &[
            0x67, 0x42, 0xC0, 0x0D, 0xD9, 0x01, 0x10, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00,
            0x00, 0x0C, 0x83, 0xC5, 0x0A, 0x92,
        ];
        let pps: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];
        let mut avcc = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(pps);

        fn tag(t: u8, ts: u32, p: &[u8]) -> Vec<u8> {
            let mut b = Vec::with_capacity(15 + p.len());
            b.extend_from_slice(&0u32.to_be_bytes());
            b.push(t);
            let len = p.len() as u32;
            b.push(((len >> 16) & 0xFF) as u8);
            b.push(((len >> 8) & 0xFF) as u8);
            b.push((len & 0xFF) as u8);
            b.push(((ts >> 16) & 0xFF) as u8);
            b.push(((ts >> 8) & 0xFF) as u8);
            b.push((ts & 0xFF) as u8);
            b.push(((ts >> 24) & 0xFF) as u8);
            b.extend_from_slice(&[0, 0, 0]);
            b.extend_from_slice(p);
            b
        }
        let mut raw = vec![b'F', b'L', b'V', 1, 0x05, 0, 0, 0, 9];
        let mut vseq = vec![0x17, 0x00, 0, 0, 0];
        vseq.extend_from_slice(&avcc);
        raw.extend_from_slice(&tag(9, 0, &vseq));
        raw.extend_from_slice(&tag(8, 0, &[0xAF, 0x00, 0x11, 0x90]));
        let idr = [0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x21, 0xA0];
        let aac = [0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
        for i in 0..35u32 {
            let ts = i * 50; // ~1.7s
            let mut v = vec![0x17, 0x01, 0, 0, 0];
            v.extend_from_slice(&idr);
            raw.extend_from_slice(&tag(9, ts, &v));
            let mut a = vec![0xAF, 0x01];
            a.extend_from_slice(&aac);
            raw.extend_from_slice(&tag(8, ts, &a));
        }

        let state = MockState {
            seen_auth_on_cdn: Arc::new(AtomicBool::new(false)),
            seen_cookie_on_cdn: Arc::new(AtomicBool::new(false)),
            flv_bytes: Arc::new(raw),
        };

        // 第二个独立监听端口模拟跨源 CDN
        let cdn_router = Router::new()
            .route(
                "/cdn.flv",
                get(
                    |headers: AxumHeaders, State(st): State<MockState>| async move {
                        if headers.contains_key(header::AUTHORIZATION) {
                            st.seen_auth_on_cdn.store(true, Ordering::SeqCst);
                        }
                        if headers.contains_key(header::COOKIE) {
                            st.seen_cookie_on_cdn.store(true, Ordering::SeqCst);
                        }
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/x-flv")
                            .body(axum::body::Body::from(st.flv_bytes.as_ref().clone()))
                            .unwrap()
                    },
                ),
            )
            .with_state(state.clone());
        let cdn_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(cdn_listener, cdn_router).await.unwrap() });

        let cdn_target = format!("http://{cdn_addr}/cdn.flv");
        let cdn_target_c = cdn_target.clone();
        let origin_router = Router::new()
            .route(
                "/redirect.flv",
                get(move || {
                    let loc = cdn_target_c.clone();
                    async move {
                        Response::builder()
                            .status(StatusCode::FOUND)
                            .header(header::LOCATION, loc)
                            .body(axum::body::Body::empty())
                            .unwrap()
                    }
                }),
            )
            .route(
                "/html.flv",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], "<html>login</html>") }),
            )
            .route("/badmagic.flv", get(|| async { b"NOTFLV000000".to_vec() }))
            .route("/forbidden.flv", get(|| async { StatusCode::FORBIDDEN }))
            .route(
                "/error500.flv",
                get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            );
        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(origin_listener, origin_router).await.unwrap() });

        let headers = vec![
            ("Cookie".to_owned(), "secret=1".to_owned()),
            ("Authorization".to_owned(), "Bearer tok".to_owned()),
        ];
        let cancel = CancellationToken::new();

        // 1. 探测跨源 302：成功返回 FLV 头且绝对剥离敏感头
        let redir_url = Url::parse(&format!("http://{origin_addr}/redirect.flv")).unwrap();
        let probed = probe_http_flv(&redir_url, &headers, &Proxy::Direct, None, &cancel)
            .await
            .expect("跨源重定向 FLV 探测应成功");
        assert!(probed.has_video && probed.has_audio);
        assert!(!state.seen_auth_on_cdn.load(Ordering::SeqCst));
        assert!(!state.seen_cookie_on_cdn.load(Ordering::SeqCst));

        // 2. 探测拒绝 HTML 页、非法魔数与 403
        let html_url = Url::parse(&format!("http://{origin_addr}/html.flv")).unwrap();
        assert_eq!(
            probe_http_flv(&html_url, &[], &Proxy::Direct, None, &cancel)
                .await
                .unwrap_err()
                .kind,
            FailureKind::Malformed
        );
        let bad_url = Url::parse(&format!("http://{origin_addr}/badmagic.flv")).unwrap();
        assert_eq!(
            probe_http_flv(&bad_url, &[], &Proxy::Direct, None, &cancel)
                .await
                .unwrap_err()
                .kind,
            FailureKind::Malformed
        );
        let f403_url = Url::parse(&format!("http://{origin_addr}/forbidden.flv")).unwrap();
        assert_eq!(
            probe_http_flv(&f403_url, &[], &Proxy::Direct, None, &cancel)
                .await
                .unwrap_err()
                .kind,
            FailureKind::Status(403)
        );

        // 3. 403 触发 refresh_url 切换到新地址 + max_duration 1s 自动定时收尾（单段归并至主路径 MKV）
        let dir = tempfile::TempDir::new().unwrap();
        let out_mkv = dir.path().join("single.mkv");
        let work_dir = dir.path().join("single.hsdl");
        let (ptx, _prx) = watch::channel(FlvLiveProgress {
            stage: FlvLiveStage::Connecting,
            duration: Duration::ZERO,
            bytes: 0,
            current_segment: 1,
            completed_segments: 0,
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration: Some(Duration::from_secs(1)),
        });
        let refreshed_url = Url::parse(&cdn_target).unwrap();
        let refresh_cb: RefreshUrlFn = Arc::new(move |_cancel| {
            let u = refreshed_url.clone();
            Box::pin(async move {
                FlvUrlRefresh::Updated {
                    url: u,
                    headers: Vec::new(),
                }
            })
        });
        let outcome = record_http_flv(FlvLiveRunInput {
            url: f403_url.clone(),
            headers: Vec::new(),
            proxy: Proxy::Direct,
            output_path: out_mkv.clone(),
            work_dir,
            container: FlvLiveContainer::Matroska,
            overwrite: false,
            max_duration: Some(Duration::from_secs(1)),
            existing_segments: Vec::new(),
            recording_log: RecordingLog::default(),
            policy: FlvLivePolicy {
                connect_timeout: Duration::from_secs(5),
                read_idle_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_millis(300),
                backoff_base: Duration::from_millis(20),
                backoff_max: Duration::from_millis(50),
            },
            cancel: CancellationToken::new(),
            stop: CancellationToken::new(),
            progress_tx: ptx,
            refresh_url: Some(refresh_cb),
            on_segment_sealed: None,
            on_bytes: None,
        })
        .await;
        match outcome {
            FlvLiveOutcome::Done { segments, .. } => {
                assert_eq!(segments.len(), 1);
                assert_eq!(segments[0].path, out_mkv, "单段应归并到干净的主路径");
                assert!(out_mkv.is_file());
            }
            _ => panic!("刷新 URL 后定时收尾应返回 Done"),
        }

        // 4. 403 且 refresh_url 返回 Offline、无已录分段时应报 WebGone
        let (ptx2, _) = watch::channel(FlvLiveProgress {
            stage: FlvLiveStage::Connecting,
            duration: Duration::ZERO,
            bytes: 0,
            current_segment: 1,
            completed_segments: 0,
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration: None,
        });
        let offline_cb: RefreshUrlFn =
            Arc::new(|_cancel| Box::pin(async { FlvUrlRefresh::Offline }));
        let out_offline = record_http_flv(FlvLiveRunInput {
            url: f403_url,
            headers: Vec::new(),
            proxy: Proxy::Direct,
            output_path: dir.path().join("off.mp4"),
            work_dir: dir.path().join("off.hsdl"),
            container: FlvLiveContainer::Mp4,
            overwrite: false,
            max_duration: None,
            existing_segments: Vec::new(),
            recording_log: RecordingLog::default(),
            policy: FlvLivePolicy::default(),
            cancel: CancellationToken::new(),
            stop: CancellationToken::new(),
            progress_tx: ptx2,
            refresh_url: Some(offline_cb),
            on_segment_sealed: None,
            on_bytes: None,
        })
        .await;
        assert!(matches!(
            out_offline,
            FlvLiveOutcome::Failed { failure, .. } if failure.kind == FailureKind::WebGone
        ));

        // 5. 持续 500 超过 stall_timeout 且无已录分段时应报 Stalled
        let err500_url = Url::parse(&format!("http://{origin_addr}/error500.flv")).unwrap();
        let (ptx3, _) = watch::channel(FlvLiveProgress {
            stage: FlvLiveStage::Connecting,
            duration: Duration::ZERO,
            bytes: 0,
            current_segment: 1,
            completed_segments: 0,
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration: None,
        });
        let out_stalled = record_http_flv(FlvLiveRunInput {
            url: err500_url,
            headers: Vec::new(),
            proxy: Proxy::Direct,
            output_path: dir.path().join("stall.mp4"),
            work_dir: dir.path().join("stall.hsdl"),
            container: FlvLiveContainer::Mp4,
            overwrite: false,
            max_duration: None,
            existing_segments: Vec::new(),
            recording_log: RecordingLog::default(),
            policy: FlvLivePolicy {
                connect_timeout: Duration::from_secs(2),
                read_idle_timeout: Duration::from_secs(2),
                stall_timeout: Duration::from_millis(80),
                backoff_base: Duration::from_millis(20),
                backoff_max: Duration::from_millis(40),
            },
            cancel: CancellationToken::new(),
            stop: CancellationToken::new(),
            progress_tx: ptx3,
            refresh_url: None,
            on_segment_sealed: None,
            on_bytes: None,
        })
        .await;
        assert!(matches!(
            out_stalled,
            FlvLiveOutcome::Failed { failure, .. } if failure.kind == FailureKind::Stalled
        ));

        // 6. H4 回归：持久 200 OK 发送非法非 FLV 垃圾流时，工作线程报错后读流循环必须立即终止并触发 stall_timeout，绝不挂死
        let garbage_router = Router::new().route(
            "/garbage.flv",
            get(|| async {
                let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
                tokio::spawn(async move {
                    for _ in 0..200 {
                        if tx
                            .send(Ok(b"NOT_A_VALID_FLV_STREAM_HEADER_XXXX".to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                });
                let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                    let item = rx.recv().await?;
                    Some((item, rx))
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/x-flv")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }),
        );
        let g_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let g_addr = g_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(g_listener, garbage_router).await.unwrap() });
        let garbage_url = Url::parse(&format!("http://{g_addr}/garbage.flv")).unwrap();
        let (ptx4, _) = watch::channel(FlvLiveProgress {
            stage: FlvLiveStage::Connecting,
            duration: Duration::ZERO,
            bytes: 0,
            current_segment: 1,
            completed_segments: 0,
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration: None,
        });
        let out_garbage = tokio::time::timeout(
            Duration::from_secs(3),
            record_http_flv(FlvLiveRunInput {
                url: garbage_url,
                headers: Vec::new(),
                proxy: Proxy::Direct,
                output_path: dir.path().join("garbage.mp4"),
                work_dir: dir.path().join("garbage.hsdl"),
                container: FlvLiveContainer::Mp4,
                overwrite: false,
                max_duration: None,
                existing_segments: Vec::new(),
                recording_log: RecordingLog::default(),
                policy: FlvLivePolicy {
                    connect_timeout: Duration::from_secs(2),
                    read_idle_timeout: Duration::from_secs(5),
                    stall_timeout: Duration::from_millis(80),
                    backoff_base: Duration::from_millis(20),
                    backoff_max: Duration::from_millis(40),
                },
                cancel: CancellationToken::new(),
                stop: CancellationToken::new(),
                progress_tx: ptx4,
                refresh_url: None,
                on_segment_sealed: None,
                on_bytes: None,
            }),
        )
        .await
        .expect("持久非 FLV 垃圾流必须在有限时间内中止，绝不挂死");
        assert!(matches!(
            out_garbage,
            FlvLiveOutcome::Failed { failure, .. } if failure.kind == FailureKind::Stalled
        ));

        // 7. H5a 回归：慢速 refresh_url 必须立即响应 stop 取消，且传入的子取消令牌同步置位
        let captured_token: Arc<std::sync::Mutex<Option<CancellationToken>>> =
            Arc::new(std::sync::Mutex::new(None));
        let captured_token_c = captured_token.clone();
        let slow_refresh: RefreshUrlFn = Arc::new(move |child_cancel| {
            *captured_token_c.lock().unwrap() = Some(child_cancel.clone());
            Box::pin(async move {
                child_cancel.cancelled().await;
                FlvUrlRefresh::TemporaryError("cancelled".to_owned())
            })
        });
        let stop_tok = CancellationToken::new();
        let stop_trigger = stop_tok.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            stop_trigger.cancel();
        });
        let (ptx5, _) = watch::channel(FlvLiveProgress {
            stage: FlvLiveStage::Connecting,
            duration: Duration::ZERO,
            bytes: 0,
            current_segment: 1,
            completed_segments: 0,
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration: None,
        });
        let f403_slow = Url::parse(&format!("http://{origin_addr}/forbidden.flv")).unwrap();
        let out_stop_refresh = tokio::time::timeout(
            Duration::from_secs(2),
            record_http_flv(FlvLiveRunInput {
                url: f403_slow.clone(),
                headers: Vec::new(),
                proxy: Proxy::Direct,
                output_path: dir.path().join("stop-refresh.mp4"),
                work_dir: dir.path().join("stop-refresh.hsdl"),
                container: FlvLiveContainer::Mp4,
                overwrite: false,
                max_duration: None,
                existing_segments: Vec::new(),
                recording_log: RecordingLog::default(),
                policy: FlvLivePolicy::default(),
                cancel: CancellationToken::new(),
                stop: stop_tok,
                progress_tx: ptx5,
                refresh_url: Some(slow_refresh),
                on_segment_sealed: None,
                on_bytes: None,
            }),
        )
        .await
        .expect("stop 必须立即打断慢速 refresh_url");
        assert!(matches!(
            out_stop_refresh,
            FlvLiveOutcome::Failed { failure, .. } if failure.kind == FailureKind::NothingToWrite
        ));
        let child_tok = captured_token
            .lock()
            .unwrap()
            .clone()
            .expect("refresh_url 应已收到子取消令牌");
        assert!(
            child_tok.is_cancelled(),
            "stop 必须级联取消传给 refresh_url 的子取消令牌"
        );

        // 8. H5b 回归：403 刷新反复返回仍报 403 的地址必须受 stall_timeout 约束并退避，绝不死循环
        let bad_refresh_url = f403_slow.clone();
        let looping_refresh: RefreshUrlFn = Arc::new(move |_cancel| {
            let u = bad_refresh_url.clone();
            Box::pin(async move {
                FlvUrlRefresh::Updated {
                    url: u,
                    headers: Vec::new(),
                }
            })
        });
        let (ptx6, _) = watch::channel(FlvLiveProgress {
            stage: FlvLiveStage::Connecting,
            duration: Duration::ZERO,
            bytes: 0,
            current_segment: 1,
            completed_segments: 0,
            reconnect_attempts: 0,
            interruptions: 0,
            last_error: None,
            max_duration: None,
        });
        let out_loop_refresh = tokio::time::timeout(
            Duration::from_secs(2),
            record_http_flv(FlvLiveRunInput {
                url: f403_slow,
                headers: Vec::new(),
                proxy: Proxy::Direct,
                output_path: dir.path().join("loop-refresh.mp4"),
                work_dir: dir.path().join("loop-refresh.hsdl"),
                container: FlvLiveContainer::Mp4,
                overwrite: false,
                max_duration: None,
                existing_segments: Vec::new(),
                recording_log: RecordingLog::default(),
                policy: FlvLivePolicy {
                    connect_timeout: Duration::from_secs(2),
                    read_idle_timeout: Duration::from_secs(2),
                    stall_timeout: Duration::from_millis(80),
                    backoff_base: Duration::from_millis(20),
                    backoff_max: Duration::from_millis(40),
                },
                cancel: CancellationToken::new(),
                stop: CancellationToken::new(),
                progress_tx: ptx6,
                refresh_url: Some(looping_refresh),
                on_segment_sealed: None,
                on_bytes: None,
            }),
        )
        .await
        .expect("反复返回失效地址的 refresh_url 必须受 stall_timeout 约束");
        assert!(matches!(
            out_loop_refresh,
            FlvLiveOutcome::Failed { failure, .. } if failure.kind == FailureKind::Stalled
        ));
    }
}
