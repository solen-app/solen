//! 本地 HTTP Range 边下边播服务（仅绑定 `127.0.0.1` + 单任务随机访问令牌）。
//!
//! 为顺序下载中的 BT 视频与直链大视频（`Kind::File`）提供标准 HTTP/1.1 `Range` 媒体流端点：
//! - 严格仅绑定 `127.0.0.1:0`，每个 `(TaskId, file_index)` 签发 128-bit 随机令牌并做恒定时间比对；
//! - 每个令牌持有独立 `CancellationToken`，任务被移除、放弃、删除或取消勾选对应文件时立即中断在途连接并吊销令牌；
//! - BT 任务根据播放器 `Range` 偏移实时调用 libtorrent `set_piece_deadline` 提升目标分片与预读窗口优先级，缓冲就绪即刻只读返回；等待期间实时检测客户端断开；绝不把稀疏未完成占位文件误判为已完整落盘；
//! - 直链大视频优先零开销只读 `<work_dir>/data` 已落盘区间（或已完成成品），遇到未落盘的随机跳转区间时只读直通拉取转发（禁用自动重定向并按源站剥离敏感头、禁用自动解压、强校验 `If-Range` 与 `Content-Range`、代理异常绝不降级直连），绝不写盘、绝不破坏落盘完整性与最终哈希核验。

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hs_m3u8_core::{Proxy, Url};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_RANGE, HeaderName, HeaderValue, IF_RANGE, LOCATION, RANGE,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::browser::is_sensitive_header_name;
use crate::file::{open_no_follow, read_local_file_state, strong_etag};
use crate::stream_hls::{HlsStreamSource, handle_hls_request};
use crate::torrent::Bt;
use crate::{Error, TaskId};

/// 单次 HTTP 请求头读取上限（16 KiB）。
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// 读请求头超时。
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// 最大并发流连接数（满足系统播放器 / VLC / mpv / IINA 同时发起探针与解码连接）。
const MAX_CONCURRENT_STREAMS: usize = 32;
/// 磁盘/流式写出的单块大小（64 KiB）。
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// BT 边下边播按当前读取偏移向后预读提权的窗口大小（4 MiB）。
const BT_READAHEAD_BYTES: i64 = 4 * 1024 * 1024;
/// 等待 BT 分片就绪或直链顺序落盘的轮询间隔。
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(80);
/// 等待 BT 分片或直链顺序落盘的最大时长（超时后断开本次连接）。
const WAIT_PIECE_TIMEOUT: Duration = Duration::from_secs(60);
/// 直链大视频未落盘区间的单次只读直通 Range 窗口上限（512 KiB）。
const DIRECT_PASSTHROUGH_CHUNK: u64 = 512 * 1024;
/// 直通 Range 请求最大手动重定向跳数。
const MAX_PASSTHROUGH_REDIRECTS: usize = 10;

/// 保留 RFC 3986 unreserved 字符（含 `.`、`-`、`_`、`~`），确保 `movie.mp4` 等后缀不被编码为 `%2E`。
const URL_FILENAME_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// 边下边播返回的本机 HTTP Range 媒体流地址与元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTarget {
    /// 仅本机可访问的流地址：`http://127.0.0.1:<port>/stream/<token>/<filename>`
    pub url: String,
    /// 媒体 MIME 类型（如 `video/mp4`、`video/x-matroska`）
    pub mime: String,
    /// 目标媒体总字节数
    pub total_bytes: u64,
    /// 安全处理后的媒体文件名（保留扩展名供播放器识别容器）
    pub filename: String,
    /// BT 任务中对应的文件序号；直链单文件任务为 `None`
    pub file_index: Option<i32>,
}

/// 边下边播底层数据源描述。
#[derive(Clone)]
pub(crate) enum StreamSource {
    Torrent {
        bt: Arc<Bt>,
        info_hash: String,
        file_index: i32,
        file_path: PathBuf,
        total_bytes: u64,
        piece_length: u64,
        file_offset: u64,
        /// 检查任务是否已确认完成（`Status::Done`），绝不凭稀疏占位文件大小误判已完成
        is_task_done: Arc<dyn Fn() -> bool + Send + Sync>,
    },
    DirectFile {
        final_path: PathBuf,
        work_dir: PathBuf,
        url: Url,
        headers: Vec<(String, String)>,
        proxy: Proxy,
        total_bytes: u64,
        accepts_ranges: bool,
        if_range: Option<String>,
    },
    Hls(HlsStreamSource),
}

impl StreamSource {
    fn total_bytes(&self) -> u64 {
        match self {
            StreamSource::Torrent { total_bytes, .. }
            | StreamSource::DirectFile { total_bytes, .. } => *total_bytes,
            StreamSource::Hls(_) => 0,
        }
    }

    fn supports_range_seek(&self) -> bool {
        match self {
            StreamSource::Torrent { .. } | StreamSource::Hls(_) => true,
            StreamSource::DirectFile {
                final_path,
                total_bytes,
                accepts_ranges,
                ..
            } => *accepts_ranges || is_complete_regular_file(final_path, *total_bytes),
        }
    }

    fn is_hls(&self) -> bool {
        matches!(self, StreamSource::Hls(_))
    }
}

#[derive(Clone)]
struct RegisteredStream {
    task_id: TaskId,
    file_index: Option<i32>,
    token: String,
    mime: String,
    source: StreamSource,
    /// 该令牌专属取消令牌：任务被移除、放弃、删除或文件取消勾选时立即触发，中断全部在途连接
    cancel: CancellationToken,
}

struct RunningServer {
    port: u16,
    shutdown: CancellationToken,
}

/// 按需懒启动的本机 HTTP Range 流媒体服务器。
pub(crate) struct StreamServer {
    running: Mutex<Option<RunningServer>>,
    streams: Arc<Mutex<Vec<RegisteredStream>>>,
}

impl StreamServer {
    pub(crate) fn new() -> Self {
        Self {
            running: Mutex::new(None),
            streams: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 为指定任务（及可选文件序号）注册或复用一个随机令牌，按需启动 `127.0.0.1` HTTP 服务并返回 [`StreamTarget`]。
    /// 调用方须位于 tokio 运行时上下文中。
    pub(crate) fn register(
        &self,
        task_id: TaskId,
        file_index: Option<i32>,
        filename: &str,
        source: StreamSource,
    ) -> Result<StreamTarget, Error> {
        let port = self.ensure_started()?;
        let safe_name = sanitize_filename(filename);
        let mime = if source.is_hls() {
            "application/vnd.apple.mpegurl".to_owned()
        } else {
            mime_for_filename(&safe_name).to_owned()
        };
        let total_bytes = source.total_bytes();
        let mut streams = lock(&self.streams);
        let token = if let Some(existing) = streams
            .iter_mut()
            .find(|s| s.task_id == task_id && s.file_index == file_index)
        {
            if existing.source.is_hls() == source.is_hls() {
                // 同类 HLS 流复用原令牌与单调起始序号状态，防止刷新期间序号回退
                let next_source = match (&existing.source, source) {
                    (StreamSource::Hls(prev), StreamSource::Hls(mut next))
                        if prev.work_dir == next.work_dir =>
                    {
                        next.state = prev.state.clone();
                        StreamSource::Hls(next)
                    }
                    (_, next) => next,
                };
                existing.mime = mime.clone();
                existing.source = next_source;
                existing.token.clone()
            } else {
                // 源形态变化（如动态 HLS 完成后切换为成品 MP4 Range 流）：签发新令牌并取消旧动态连接
                existing.cancel.cancel();
                let token = random_token()?;
                existing.token = token.clone();
                existing.mime = mime.clone();
                existing.source = source;
                existing.cancel = CancellationToken::new();
                token
            }
        } else {
            let token = random_token()?;
            streams.push(RegisteredStream {
                task_id,
                file_index,
                token: token.clone(),
                mime: mime.clone(),
                source,
                cancel: CancellationToken::new(),
            });
            token
        };
        let encoded_name =
            percent_encoding::utf8_percent_encode(&safe_name, URL_FILENAME_ENCODE_SET).to_string();
        let url = format!("http://127.0.0.1:{port}/stream/{token}/{encoded_name}");
        Ok(StreamTarget {
            url,
            mime,
            total_bytes,
            filename: safe_name,
            file_index,
        })
    }

    /// 吊销指定任务关联的全部流媒体访问令牌，并立即中断所有在途流连接。
    pub(crate) fn revoke_task(&self, task_id: TaskId) {
        let mut streams = lock(&self.streams);
        for s in streams.iter().filter(|s| s.task_id == task_id) {
            s.cancel.cancel();
        }
        streams.retain(|s| s.task_id != task_id);
    }

    /// 吊销 BT 任务中被取消勾选文件的流媒体访问令牌，并立即中断其对应的在途流连接。
    pub(crate) fn revoke_torrent_unwanted(&self, task_id: TaskId, wanted: &[i32]) {
        let mut streams = lock(&self.streams);
        for s in streams.iter() {
            if s.task_id == task_id
                && let Some(idx) = s.file_index
                && !wanted.contains(&idx)
            {
                s.cancel.cancel();
            }
        }
        streams.retain(|s| {
            s.task_id != task_id || s.file_index.is_none_or(|idx| wanted.contains(&idx))
        });
    }

    /// 判断指定 `(task_id, file_index)` 是否仍有有效且未取消的流媒体令牌。
    pub(crate) fn is_active(&self, task_id: TaskId, file_index: Option<i32>) -> bool {
        let streams = lock(&self.streams);
        streams
            .iter()
            .any(|s| s.task_id == task_id && s.file_index == file_index && !s.cancel.is_cancelled())
    }

    /// 停止本地流媒体监听并清空全部令牌。
    pub(crate) fn close(&self) {
        if let Some(running) = lock(&self.running).take() {
            running.shutdown.cancel();
        }
        let mut streams = lock(&self.streams);
        for s in streams.iter() {
            s.cancel.cancel();
        }
        streams.clear();
    }

    fn ensure_started(&self) -> Result<u16, Error> {
        let mut guard = lock(&self.running);
        if let Some(running) = &*guard {
            return Ok(running.port);
        }
        let std_listener = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|cause| Error::Io {
                action: crate::IoAction::Open,
                path: PathBuf::from("127.0.0.1:0"),
                cause,
            })?;
        std_listener
            .set_nonblocking(true)
            .map_err(|cause| Error::Io {
                action: crate::IoAction::Open,
                path: PathBuf::from("127.0.0.1:0"),
                cause,
            })?;
        let port = std_listener
            .local_addr()
            .map_err(|cause| Error::Io {
                action: crate::IoAction::Open,
                path: PathBuf::from("127.0.0.1:0"),
                cause,
            })?
            .port();
        let listener = TcpListener::from_std(std_listener).map_err(|cause| Error::Io {
            action: crate::IoAction::Open,
            path: PathBuf::from("127.0.0.1:0"),
            cause,
        })?;
        let shutdown = CancellationToken::new();
        let streams = self.streams.clone();
        let loop_shutdown = shutdown.clone();
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = loop_shutdown.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut socket, _peer)) = accepted else {
                            break;
                        };
                        let Ok(permit) = permits.clone().try_acquire_owned() else {
                            let _ = write_simple_response(&mut socket, 503, "Service Unavailable", &[]).await;
                            continue;
                        };
                        let streams = streams.clone();
                        let conn_shutdown = loop_shutdown.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = handle_connection(socket, streams, conn_shutdown).await;
                        });
                    }
                }
            }
        });
        *guard = Some(RunningServer { port, shutdown });
        Ok(port)
    }
}

impl Drop for StreamServer {
    fn drop(&mut self) {
        self.close();
    }
}

/// 生成 128-bit（32 位十六进制）随机访问令牌。
fn random_token() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| Error::InvalidInput(format!("无法生成随机访问令牌：{e}")))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// 恒定时间字符串比较，防止访问令牌时序侧信道。
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 清理文件名使其安全用于 URL 末段并保留扩展名。
fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("media.bin");
    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '/' | '\\' | '?' | '#' | '%'))
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "media.bin".to_owned()
    } else {
        cleaned
    }
}

/// 根据扩展名推断常见音视频 MIME 类型。
pub(crate) fn mime_for_filename(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some(ext) => media_mime_for_ext(ext).unwrap_or("application/octet-stream"),
        None => "application/octet-stream",
    }
}

/// 主流音视频媒体文件扩展名（小写、不含点）对应的 MIME 类型。
/// 供完成态「播放」入口与本机流式播放共用同一份后缀集合。
fn media_mime_for_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "3gp" => "video/3gpp",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "m4a" | "alac" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "wma" => "audio/x-ms-wma",
        "aiff" => "audio/aiff",
        _ => return None,
    })
}

/// 判断文件路径或文件名是否命中受支持的主流音视频扩展名（不区分大小写）。
pub fn is_playable_media(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| media_mime_for_ext(&ext).is_some())
}

/// 判断文件名或路径扩展名是否属于可边下边播的常见音视频容器。
pub fn is_streamable_media(name: &str) -> bool {
    mime_for_filename(name) != "application/octet-stream"
}

/// 解析 HTTP `Range: bytes=...` 请求头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParsedRange {
    /// 未携带 `Range` 头，返回完整内容 `0..total`
    Full,
    /// 合法字节范围 `[start, end]`（闭区间）
    Partial { start: u64, end: u64 },
    /// 范围越界或格式非法，返回 `416 Range Not Satisfiable`
    Unsatisfiable,
}

pub(crate) fn parse_range_header(header: Option<&str>, total: u64) -> ParsedRange {
    let Some(raw) = header else {
        return ParsedRange::Full;
    };
    if total == 0 {
        return ParsedRange::Unsatisfiable;
    }
    let trimmed = raw.trim();
    let Some(spec) = trimmed.strip_prefix("bytes=") else {
        return ParsedRange::Unsatisfiable;
    };
    if spec.contains(',') {
        return ParsedRange::Unsatisfiable;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return ParsedRange::Unsatisfiable;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());
    if start_s.is_empty() {
        let Ok(suffix) = end_s.parse::<u64>() else {
            return ParsedRange::Unsatisfiable;
        };
        if suffix == 0 {
            return ParsedRange::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        return ParsedRange::Partial {
            start,
            end: total - 1,
        };
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return ParsedRange::Unsatisfiable;
    };
    if start >= total {
        return ParsedRange::Unsatisfiable;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let Ok(parsed_end) = end_s.parse::<u64>() else {
            return ParsedRange::Unsatisfiable;
        };
        if parsed_end < start {
            return ParsedRange::Unsatisfiable;
        }
        parsed_end.min(total - 1)
    };
    ParsedRange::Partial { start, end }
}

struct ParsedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

async fn read_http_request(socket: &mut TcpStream) -> Option<ParsedRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HEADER_READ_TIMEOUT;
    let header_end = loop {
        if buf.len() >= MAX_HEADER_BYTES {
            return None;
        }
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return None;
        }
        let read = tokio::time::timeout(remain, socket.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..read]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let text = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?;
    let _version = parts.next()?;
    let path = target.split('?').next().unwrap_or(target).to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Some(ParsedRequest {
        method,
        path,
        headers,
    })
}

pub(crate) async fn write_simple_response(
    socket: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, String)],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n"
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    socket.flush().await
}

/// 等待一小段时间，同时监听全局关闭、令牌吊销或客户端 TCP 对端断开（EOF），任一发生返回 `false`。
pub(crate) async fn wait_poll_or_disconnect(
    socket: &TcpStream,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => false,
        () = token_cancel.cancelled() => false,
        ready = socket.readable() => {
            if ready.is_err() {
                return false;
            }
            let mut peek = [0u8; 1];
            match socket.try_read(&mut peek) {
                Ok(0) => false,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(WAIT_POLL_INTERVAL).await;
                    true
                }
                Err(_) => false,
                Ok(_) => true,
            }
        }
        () = tokio::time::sleep(WAIT_POLL_INTERVAL) => true,
    }
}

async fn handle_connection(
    mut socket: TcpStream,
    streams: Arc<Mutex<Vec<RegisteredStream>>>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let Some(req) = read_http_request(&mut socket).await else {
        return Ok(());
    };
    let head_only = match req.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            return write_simple_response(
                &mut socket,
                405,
                "Method Not Allowed",
                &[("Allow", "GET, HEAD".to_owned())],
            )
            .await;
        }
    };
    let Some(after_prefix) = req.path.strip_prefix("/stream/") else {
        return write_simple_response(&mut socket, 404, "Not Found", &[]).await;
    };
    let (token, rel_path) = match after_prefix.split_once('/') {
        Some((t, rest)) => (t, rest),
        None => (after_prefix, ""),
    };
    if token.is_empty() {
        return write_simple_response(&mut socket, 404, "Not Found", &[]).await;
    }
    let entry = {
        let guard = lock(&streams);
        guard
            .iter()
            .find(|s| constant_time_eq(&s.token, token))
            .cloned()
    };
    let Some(entry) = entry else {
        return write_simple_response(&mut socket, 404, "Not Found", &[]).await;
    };
    let range_header = req.headers.get("range").map(String::as_str);
    if let StreamSource::Hls(hls) = &entry.source {
        return handle_hls_request(
            &mut socket,
            hls,
            rel_path,
            range_header,
            head_only,
            &shutdown,
            &entry.cancel,
        )
        .await;
    }
    let total = entry.source.total_bytes();
    let supports_range = entry.source.supports_range_seek();
    let accept_ranges_val = if supports_range { "bytes" } else { "none" };
    let parsed_range = if supports_range {
        parse_range_header(range_header, total)
    } else {
        ParsedRange::Full
    };
    let (status_line, start, end, content_range) = match parsed_range {
        ParsedRange::Full => {
            if total == 0 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: 0\r\nAccept-Ranges: {accept_ranges_val}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    entry.mime
                );
                socket.write_all(head.as_bytes()).await?;
                return socket.flush().await;
            }
            ("HTTP/1.1 200 OK", 0, total - 1, None)
        }
        ParsedRange::Partial { start, end } => (
            "HTTP/1.1 206 Partial Content",
            start,
            end,
            Some(format!("bytes {start}-{end}/{total}")),
        ),
        ParsedRange::Unsatisfiable => {
            return write_simple_response(
                &mut socket,
                416,
                "Range Not Satisfiable",
                &[("Content-Range", format!("bytes */{total}"))],
            )
            .await;
        }
    };
    let content_length = end - start + 1;
    let mut head = format!(
        "{status_line}\r\nContent-Type: {}\r\nContent-Length: {content_length}\r\nAccept-Ranges: {accept_ranges_val}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        entry.mime
    );
    if let Some(cr) = content_range {
        head.push_str("Content-Range: ");
        head.push_str(&cr);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    if head_only {
        return socket.flush().await;
    }
    let token_cancel = entry.cancel;
    match entry.source {
        StreamSource::Torrent {
            bt,
            info_hash,
            file_index,
            file_path,
            total_bytes,
            piece_length,
            file_offset,
            is_task_done,
        } => {
            stream_torrent_range(
                &mut socket,
                TorrentRangeParams {
                    bt,
                    info_hash,
                    file_index,
                    file_path,
                    total_bytes,
                    piece_length,
                    file_offset,
                    is_task_done,
                },
                start,
                end,
                &shutdown,
                &token_cancel,
            )
            .await
        }
        StreamSource::DirectFile {
            final_path,
            work_dir,
            url,
            headers,
            proxy,
            total_bytes,
            accepts_ranges,
            if_range,
        } => {
            stream_direct_file_range(
                &mut socket,
                DirectRangeParams {
                    final_path,
                    work_dir,
                    url,
                    headers,
                    proxy,
                    total_bytes,
                    accepts_ranges,
                    if_range,
                },
                start,
                end,
                &shutdown,
                &token_cancel,
            )
            .await
        }
        StreamSource::Hls(_) => Ok(()),
    }
}

struct TorrentRangeParams {
    bt: Arc<Bt>,
    info_hash: String,
    file_index: i32,
    file_path: PathBuf,
    total_bytes: u64,
    piece_length: u64,
    file_offset: u64,
    is_task_done: Arc<dyn Fn() -> bool + Send + Sync>,
}

async fn stream_torrent_range(
    socket: &mut TcpStream,
    params: TorrentRangeParams,
    start: u64,
    end: u64,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let mut pos = start;
    if let Some(engine) = params.bt.existing() {
        let _ = engine.prioritize_range(
            &params.info_hash,
            params.file_index,
            i64::try_from(pos).unwrap_or(i64::MAX),
            BT_READAHEAD_BYTES,
        );
    }
    while pos <= end {
        if shutdown.is_cancelled() || token_cancel.is_cancelled() {
            return Ok(());
        }
        let remaining = end - pos + 1;
        let to_read = remaining.min(STREAM_CHUNK_BYTES as u64) as usize;
        if !wait_torrent_bytes_ready(socket, &params, pos, to_read as u64, shutdown, token_cancel)
            .await
        {
            return Ok(());
        }
        let path = params.file_path.clone();
        let read_pos = pos;
        let chunk = tokio::task::spawn_blocking(move || read_file_slice(&path, read_pos, to_read))
            .await
            .ok()
            .and_then(Result::ok);
        let Some(bytes) = chunk else {
            return Ok(());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        socket.write_all(&bytes).await?;
        pos += bytes.len() as u64;
    }
    socket.flush().await
}

async fn wait_torrent_bytes_ready(
    socket: &TcpStream,
    params: &TorrentRangeParams,
    offset: u64,
    len: u64,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> bool {
    if params.piece_length == 0 {
        return false;
    }
    let first_piece = ((params.file_offset + offset) / params.piece_length) as i32;
    let last_piece =
        ((params.file_offset + offset + len.saturating_sub(1)) / params.piece_length) as i32;
    let deadline = Instant::now() + WAIT_PIECE_TIMEOUT;
    let mut last_boost = Instant::now() - Duration::from_secs(10);
    loop {
        if shutdown.is_cancelled() || token_cancel.is_cancelled() {
            return false;
        }
        if let Some(engine) = params.bt.existing() {
            let mut all_ready = true;
            let mut in_session = true;
            for piece in first_piece..=last_piece {
                match engine.have_piece(&params.info_hash, piece) {
                    Ok(true) => {}
                    Ok(false) => {
                        all_ready = false;
                        break;
                    }
                    Err(_) => {
                        in_session = false;
                        break;
                    }
                }
            }
            if in_session {
                if all_ready {
                    return true;
                }
                if last_boost.elapsed() >= Duration::from_secs(1) {
                    let _ = engine.prioritize_range(
                        &params.info_hash,
                        params.file_index,
                        i64::try_from(offset).unwrap_or(i64::MAX),
                        BT_READAHEAD_BYTES,
                    );
                    last_boost = Instant::now();
                }
            } else {
                // 种子已离开会话：仅在任务确认为 Done 且成品文件完整存在时放行，绝不把稀疏占位文件误判为已完成
                return (params.is_task_done)()
                    && is_complete_regular_file(&params.file_path, params.total_bytes);
            }
        } else {
            return (params.is_task_done)()
                && is_complete_regular_file(&params.file_path, params.total_bytes);
        }
        if Instant::now() >= deadline {
            return false;
        }
        if !wait_poll_or_disconnect(socket, shutdown, token_cancel).await {
            return false;
        }
    }
}

struct DirectRangeParams {
    final_path: PathBuf,
    work_dir: PathBuf,
    url: Url,
    headers: Vec<(String, String)>,
    proxy: Proxy,
    total_bytes: u64,
    accepts_ranges: bool,
    if_range: Option<String>,
}

async fn stream_direct_file_range(
    socket: &mut TcpStream,
    params: DirectRangeParams,
    start: u64,
    end: u64,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> std::io::Result<()> {
    let mut pos = start;
    let mut client: Option<reqwest::Client> = None;
    let data_path = params.work_dir.join("data");
    let mut wait_started: Option<Instant> = None;
    while pos <= end {
        if shutdown.is_cancelled() || token_cancel.is_cancelled() {
            return Ok(());
        }
        let remaining = end - pos + 1;
        // 1. 若成品文件已完整落盘，直接只读提供
        if is_complete_regular_file(&params.final_path, params.total_bytes) {
            wait_started = None;
            let to_read = remaining.min(STREAM_CHUNK_BYTES as u64) as usize;
            let path = params.final_path.clone();
            let read_pos = pos;
            let chunk =
                tokio::task::spawn_blocking(move || read_file_slice(&path, read_pos, to_read))
                    .await
                    .ok()
                    .and_then(Result::ok);
            let Some(bytes) = chunk else {
                return Ok(());
            };
            if bytes.is_empty() {
                return Ok(());
            }
            socket.write_all(&bytes).await?;
            pos += bytes.len() as u64;
            continue;
        }
        // 2. 检查暂存目录已落盘的连续区间
        let wd = params.work_dir.clone();
        let state = tokio::task::spawn_blocking(move || read_local_file_state(&wd))
            .await
            .ok()
            .and_then(Result::ok);
        if let Some(state) = &state
            && let Some(hit) = state.ranges.iter().find(|r| r.start <= pos && pos < r.end)
        {
            wait_started = None;
            let avail = (hit.end - pos)
                .min(remaining)
                .min(STREAM_CHUNK_BYTES as u64) as usize;
            let path = data_path.clone();
            let read_pos = pos;
            let chunk =
                tokio::task::spawn_blocking(move || read_file_slice(&path, read_pos, avail))
                    .await
                    .ok()
                    .and_then(Result::ok);
            if let Some(bytes) = chunk
                && !bytes.is_empty()
            {
                socket.write_all(&bytes).await?;
                pos += bytes.len() as u64;
                continue;
            }
        }
        // 3. 当前偏移尚未落盘：若源支持 Range，则只读直通拉取该窗口（绝不写盘、不破坏原任务完整性）
        if params.accepts_ranges {
            wait_started = None;
            let next_local = state
                .as_ref()
                .and_then(|s| s.ranges.iter().find(|r| r.start > pos).map(|r| r.start));
            let window_end = next_local
                .map(|nl| nl.saturating_sub(1).min(end))
                .unwrap_or(end)
                .min(pos + DIRECT_PASSTHROUGH_CHUNK - 1);
            let http = match &client {
                Some(c) => c,
                None => {
                    let Ok(built) = build_passthrough_client(&params.proxy) else {
                        return Ok(());
                    };
                    client = Some(built);
                    client.as_ref().expect("刚初始化")
                }
            };
            let Some(bytes) = fetch_remote_range(
                RemoteRangeRequest {
                    client: http,
                    url: &params.url,
                    headers: &params.headers,
                    if_range: params.if_range.as_deref(),
                    total_bytes: params.total_bytes,
                    start: pos,
                    end: window_end,
                },
                shutdown,
                token_cancel,
            )
            .await
            else {
                return Ok(());
            };
            if bytes.is_empty() {
                return Ok(());
            }
            socket.write_all(&bytes).await?;
            pos += bytes.len() as u64;
        } else {
            // 不支持 Range 时带超时且检测对端断开地等待顺序落盘推进
            let since = *wait_started.get_or_insert_with(Instant::now);
            if since.elapsed() >= WAIT_PIECE_TIMEOUT {
                return Ok(());
            }
            if !wait_poll_or_disconnect(socket, shutdown, token_cancel).await {
                return Ok(());
            }
        }
    }
    socket.flush().await
}

fn build_passthrough_client(proxy: &Proxy) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    match proxy {
        Proxy::Direct => {
            builder = builder.no_proxy();
        }
        Proxy::System => {}
        Proxy::Url(url) => {
            // 代理配置解析失败时硬返回错误，绝不静默降级直连
            let p = reqwest::Proxy::all(url.as_str())?;
            builder = builder.proxy(p);
        }
    }
    builder.build()
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// 校验上游 `206` 响应的 `Content-Range` 与请求的起始偏移及预期总长一致。
fn verify_content_range(
    header_val: Option<&str>,
    expected_start: u64,
    expected_total: u64,
) -> bool {
    let Some(raw) = header_val else {
        return false;
    };
    let Some(rest) = raw.trim().strip_prefix("bytes ") else {
        return false;
    };
    let Some((range_part, total_part)) = rest.split_once('/') else {
        return false;
    };
    let Some((start_s, end_s)) = range_part.split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end)) = (start_s.trim().parse::<u64>(), end_s.trim().parse::<u64>()) else {
        return false;
    };
    if start != expected_start || end < start {
        return false;
    }
    let total_str = total_part.trim();
    if total_str != "*" && total_str.parse::<u64>().ok() != Some(expected_total) {
        return false;
    }
    true
}

struct RemoteRangeRequest<'a> {
    client: &'a reqwest::Client,
    url: &'a Url,
    headers: &'a [(String, String)],
    if_range: Option<&'a str>,
    total_bytes: u64,
    start: u64,
    end: u64,
}

async fn fetch_remote_range(
    req_spec: RemoteRangeRequest<'_>,
    shutdown: &CancellationToken,
    token_cancel: &CancellationToken,
) -> Option<Vec<u8>> {
    let mut current_url = req_spec.url.clone();
    let mut active_headers = req_spec.headers.to_vec();
    for _ in 0..=MAX_PASSTHROUGH_REDIRECTS {
        let mut req = req_spec.client.get(current_url.as_str());
        for (k, v) in &active_headers {
            if k.eq_ignore_ascii_case("range")
                || k.eq_ignore_ascii_case("accept-encoding")
                || k.eq_ignore_ascii_case("if-range")
            {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                req = req.header(name, val);
            }
        }
        req = req
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, format!("bytes={}-{}", req_spec.start, req_spec.end));
        if let Some(val) = req_spec.if_range
            && let Ok(hv) = HeaderValue::from_str(val)
        {
            req = req.header(IF_RANGE, hv);
        }
        let resp = tokio::select! {
            () = shutdown.cancelled() => return None,
            () = token_cancel.cancelled() => return None,
            res = req.send() => res.ok()?,
        };
        if matches!(
            resp.status(),
            reqwest::StatusCode::MOVED_PERMANENTLY
                | reqwest::StatusCode::FOUND
                | reqwest::StatusCode::SEE_OTHER
                | reqwest::StatusCode::TEMPORARY_REDIRECT
                | reqwest::StatusCode::PERMANENT_REDIRECT
        ) {
            let loc = resp.headers().get(LOCATION)?.to_str().ok()?;
            let next_url = current_url.join(loc).ok()?;
            if !matches!(next_url.scheme(), "http" | "https") {
                return None;
            }
            // 跨源重定向严格剥离所有敏感凭据与登录头，防止泄露给第三方域
            if !same_origin(&current_url, &next_url) {
                active_headers.retain(|(k, _)| !is_sensitive_header_name(k));
            }
            current_url = next_url;
            continue;
        }
        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return None;
        }
        let cr = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        if !verify_content_range(cr, req_spec.start, req_spec.total_bytes) {
            return None;
        }
        let expected = (req_spec.end - req_spec.start + 1) as usize;
        let body = tokio::select! {
            () = shutdown.cancelled() => return None,
            () = token_cancel.cancelled() => return None,
            res = resp.bytes() => res.ok()?,
        };
        return if body.len() > expected {
            Some(body[..expected].to_vec())
        } else {
            Some(body.to_vec())
        };
    }
    None
}

/// 选取用于 `If-Range` 的强校验器（优先强 ETag，其次 Last-Modified）。
pub(crate) fn select_if_range(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    strong_etag(etag).map(str::to_owned).or_else(|| {
        last_modified
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn is_complete_regular_file(path: &Path, expected_len: u64) -> bool {
    std::fs::symlink_metadata(path)
        .ok()
        .is_some_and(|m| m.file_type().is_file() && m.len() >= expected_len)
}

pub(crate) fn read_file_slice(path: &Path, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut file = open_no_follow(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "目标不是普通文件",
        ));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("持锁期间不会 panic")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_header_parsing_handles_valid_and_invalid_cases() {
        assert_eq!(parse_range_header(None, 1000), ParsedRange::Full);
        assert_eq!(
            parse_range_header(Some("bytes=0-99"), 1000),
            ParsedRange::Partial { start: 0, end: 99 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=500-"), 1000),
            ParsedRange::Partial {
                start: 500,
                end: 999
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=900-5000"), 1000),
            ParsedRange::Partial {
                start: 900,
                end: 999
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-128"), 1000),
            ParsedRange::Partial {
                start: 872,
                end: 999
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=1000-1001"), 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_range_header(Some("bytes=50-10"), 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_range_header(Some("bytes=-0"), 1000),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_range_header(Some("items=0-10"), 1000),
            ParsedRange::Unsatisfiable
        );
    }

    #[test]
    fn mime_filename_and_content_range_validation_work() {
        assert_eq!(mime_for_filename("movie.MP4"), "video/mp4");
        assert_eq!(mime_for_filename("clip.mkv"), "video/x-matroska");
        assert!(is_streamable_media("demo.webm"));
        assert!(!is_streamable_media("archive.zip"));
        assert_eq!(sanitize_filename("../evil/video?.mp4"), "video.mp4");
        assert_eq!(
            percent_encoding::utf8_percent_encode("movie.mp4", URL_FILENAME_ENCODE_SET).to_string(),
            "movie.mp4"
        );
        assert!(verify_content_range(Some("bytes 100-199/1000"), 100, 1000));
        assert!(!verify_content_range(Some("bytes 0-199/1000"), 100, 1000));
        assert!(!verify_content_range(Some("bytes 100-199/2000"), 100, 1000));
    }
}
