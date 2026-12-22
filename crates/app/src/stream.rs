//! 本地 HTTP Range 边下边播服务（仅绑定 `127.0.0.1` + 单任务随机访问令牌）。
//!
//! 为顺序下载中的 BT 视频与直链大视频（`Kind::File`）提供标准 HTTP/1.1 `Range` 媒体流端点：
//! - 严格仅绑定 `127.0.0.1:0`，每个 `(TaskId, file_index)` 签发 128-bit 随机令牌并做恒定时间比对；
//! - BT 任务根据播放器 `Range` 偏移实时调用 libtorrent `set_piece_deadline` 提升目标分片与预读窗口优先级，缓冲就绪即刻只读返回；
//! - 直链大视频优先零开销只读 `<work_dir>/data` 已落盘区间（或已完成成品），遇到未落盘的随机跳转区间时只读直通拉取转发，绝不写盘、绝不破坏落盘完整性与最终哈希核验。

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hs_m3u8_core::{Proxy, Url};
use reqwest::header::{HeaderName, HeaderValue, RANGE};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::file::{open_no_follow, read_local_file_state};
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
/// 等待 BT 分片就绪的最大时长（超时后断开本次连接，播放器可按需重试）。
const WAIT_PIECE_TIMEOUT: Duration = Duration::from_secs(60);
/// 直链大视频未落盘区间的单次只读直通 Range 窗口上限（512 KiB）。
const DIRECT_PASSTHROUGH_CHUNK: u64 = 512 * 1024;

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
    },
    DirectFile {
        final_path: PathBuf,
        work_dir: PathBuf,
        url: Url,
        headers: Vec<(String, String)>,
        proxy: Proxy,
        total_bytes: u64,
        accepts_ranges: bool,
    },
}

impl StreamSource {
    fn total_bytes(&self) -> u64 {
        match self {
            StreamSource::Torrent { total_bytes, .. }
            | StreamSource::DirectFile { total_bytes, .. } => *total_bytes,
        }
    }
}

#[derive(Clone)]
struct RegisteredStream {
    task_id: TaskId,
    file_index: Option<i32>,
    token: String,
    filename: String,
    mime: String,
    source: StreamSource,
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
        let mime = mime_for_filename(&safe_name).to_owned();
        let total_bytes = source.total_bytes();
        let mut streams = lock(&self.streams);
        let token = if let Some(existing) = streams
            .iter_mut()
            .find(|s| s.task_id == task_id && s.file_index == file_index)
        {
            existing.filename = safe_name.clone();
            existing.mime = mime.clone();
            existing.source = source;
            existing.token.clone()
        } else {
            let token = random_token()?;
            streams.push(RegisteredStream {
                task_id,
                file_index,
                token: token.clone(),
                filename: safe_name.clone(),
                mime: mime.clone(),
                source,
            });
            token
        };
        let encoded_name =
            percent_encoding::utf8_percent_encode(&safe_name, percent_encoding::NON_ALPHANUMERIC)
                .to_string();
        let url = format!("http://127.0.0.1:{port}/stream/{token}/{encoded_name}");
        Ok(StreamTarget {
            url,
            mime,
            total_bytes,
            filename: safe_name,
        })
    }

    /// 吊销指定任务关联的全部流媒体访问令牌（任务被放弃、删除或移除时调用）。
    pub(crate) fn revoke_task(&self, task_id: TaskId) {
        lock(&self.streams).retain(|s| s.task_id != task_id);
    }

    /// 停止本地流媒体监听并清空全部令牌。
    pub(crate) fn close(&self) {
        if let Some(running) = lock(&self.running).take() {
            running.shutdown.cancel();
        }
        lock(&self.streams).clear();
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
                        let Ok((socket, _peer)) = accepted else {
                            break;
                        };
                        let Ok(permit) = permits.clone().try_acquire_owned() else {
                            let _ = write_simple_response(socket, 503, "Service Unavailable", &[]).await;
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
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("ts" | "m2ts" | "mts") => "video/mp2t",
        Some("avi") => "video/x-msvideo",
        Some("flv") => "video/x-flv",
        Some("wmv") => "video/x-ms-wmv",
        Some("mpg" | "mpeg") => "video/mpeg",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("ogg" | "oga") => "audio/ogg",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    }
}

/// 判断扩展名是否属于常见可边下边播的音视频文件。
pub(crate) fn is_streamable_media(name: &str) -> bool {
    mime_for_filename(name) != "application/octet-stream"
}

/// 解析 HTTP `Range: bytes=...` 请求头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedRange {
    /// 未携带 `Range` 头，返回完整内容 `0..total`
    Full,
    /// 合法字节范围 `[start, end]`（闭区间）
    Partial { start: u64, end: u64 },
    /// 范围越界或格式非法，返回 `416 Range Not Satisfiable`
    Unsatisfiable,
}

fn parse_range_header(header: Option<&str>, total: u64) -> ParsedRange {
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
    // 媒体播放器仅请求单一字节区间；多区间暂不支持，回退首段或 416
    if spec.contains(',') {
        return ParsedRange::Unsatisfiable;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return ParsedRange::Unsatisfiable;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());
    if start_s.is_empty() {
        // 后缀范围 `bytes=-N`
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

async fn write_simple_response(
    mut socket: TcpStream,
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
                socket,
                405,
                "Method Not Allowed",
                &[("Allow", "GET, HEAD".to_owned())],
            )
            .await;
        }
    };
    let token = req
        .path
        .strip_prefix("/stream/")
        .and_then(|rest| rest.split('/').next())
        .filter(|t| !t.is_empty());
    let Some(token) = token else {
        return write_simple_response(socket, 404, "Not Found", &[]).await;
    };
    let entry = {
        let guard = lock(&streams);
        guard
            .iter()
            .find(|s| constant_time_eq(&s.token, token))
            .cloned()
    };
    let Some(entry) = entry else {
        return write_simple_response(socket, 404, "Not Found", &[]).await;
    };
    let total = entry.source.total_bytes();
    let range_header = req.headers.get("range").map(String::as_str);
    let (status_line, start, end, content_range) = match parse_range_header(range_header, total) {
        ParsedRange::Full => {
            if total == 0 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: 0\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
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
                socket,
                416,
                "Range Not Satisfiable",
                &[("Content-Range", format!("bytes */{total}"))],
            )
            .await;
        }
    };
    let content_length = end - start + 1;
    let mut head = format!(
        "{status_line}\r\nContent-Type: {}\r\nContent-Length: {content_length}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n",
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
    match entry.source {
        StreamSource::Torrent {
            bt,
            info_hash,
            file_index,
            file_path,
            total_bytes,
            piece_length,
            file_offset,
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
                },
                start,
                end,
                shutdown,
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
                },
                start,
                end,
                shutdown,
            )
            .await
        }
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
}

async fn stream_torrent_range(
    socket: &mut TcpStream,
    params: TorrentRangeParams,
    start: u64,
    end: u64,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let mut pos = start;
    // 立即按起始偏移提升分片与预读窗口优先级
    if let Some(engine) = params.bt.existing() {
        let _ = engine.prioritize_range(
            &params.info_hash,
            params.file_index,
            i64::try_from(pos).unwrap_or(i64::MAX),
            BT_READAHEAD_BYTES,
        );
    }
    while pos <= end {
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let remaining = end - pos + 1;
        let to_read = remaining.min(STREAM_CHUNK_BYTES as u64) as usize;
        // 确认覆盖 [pos, pos + to_read - 1] 的全部分片已就绪（或任务已不在会话且文件已完整落盘）
        if !wait_torrent_bytes_ready(&params, pos, to_read as u64, &shutdown).await {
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
    params: &TorrentRangeParams,
    offset: u64,
    len: u64,
    shutdown: &CancellationToken,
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
        if shutdown.is_cancelled() {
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
                // 种子已离开会话（已完成不做种或已暂停）：若磁盘文件已完整落盘则直接只读提供
                return is_complete_regular_file(&params.file_path, params.total_bytes);
            }
        } else {
            return is_complete_regular_file(&params.file_path, params.total_bytes);
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::select! {
            () = shutdown.cancelled() => return false,
            () = tokio::time::sleep(WAIT_POLL_INTERVAL) => {}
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
}

async fn stream_direct_file_range(
    socket: &mut TcpStream,
    params: DirectRangeParams,
    start: u64,
    end: u64,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let mut pos = start;
    let mut client: Option<reqwest::Client> = None;
    let data_path = params.work_dir.join("data");
    while pos <= end {
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let remaining = end - pos + 1;
        // 1. 若成品文件已完整落盘，直接只读提供
        if is_complete_regular_file(&params.final_path, params.total_bytes) {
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
                http,
                &params.url,
                &params.headers,
                pos,
                window_end,
                &shutdown,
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
            // 不支持 Range 时等待后台顺序落盘推进
            tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = tokio::time::sleep(WAIT_POLL_INTERVAL) => {}
            }
        }
    }
    socket.flush().await
}

fn build_passthrough_client(proxy: &Proxy) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    match proxy {
        Proxy::Direct => {
            builder = builder.no_proxy();
        }
        Proxy::System => {}
        Proxy::Url(url) => {
            if let Ok(p) = reqwest::Proxy::all(url.as_str()) {
                builder = builder.proxy(p);
            }
        }
    }
    builder.build()
}

async fn fetch_remote_range(
    client: &reqwest::Client,
    url: &Url,
    headers: &[(String, String)],
    start: u64,
    end: u64,
    shutdown: &CancellationToken,
) -> Option<Vec<u8>> {
    let mut req = client.get(url.as_str());
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("range") {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req = req.header(name, val);
        }
    }
    req = req.header(RANGE, format!("bytes={start}-{end}"));
    let resp = tokio::select! {
        () = shutdown.cancelled() => return None,
        res = req.send() => res.ok()?,
    };
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let expected = (end - start + 1) as usize;
    let body = tokio::select! {
        () = shutdown.cancelled() => return None,
        res = resp.bytes() => res.ok()?,
    };
    if body.len() > expected {
        Some(body[..expected].to_vec())
    } else {
        Some(body.to_vec())
    }
}

fn is_complete_regular_file(path: &Path, expected_len: u64) -> bool {
    std::fs::symlink_metadata(path)
        .ok()
        .is_some_and(|m| m.file_type().is_file() && m.len() >= expected_len)
}

fn read_file_slice(path: &Path, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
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
    fn mime_and_filename_sanitization_work() {
        assert_eq!(mime_for_filename("movie.MP4"), "video/mp4");
        assert_eq!(mime_for_filename("clip.mkv"), "video/x-matroska");
        assert!(is_streamable_media("demo.webm"));
        assert!(!is_streamable_media("archive.zip"));
        assert_eq!(sanitize_filename("../evil/video?.mp4"), "video.mp4");
    }
}
