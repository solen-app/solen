//! 与内置 `mpv` 子进程通信的私有本机 IPC 层（UNIX Domain Socket / Windows Named Pipe）。
//!
//! 关键安全不变量：
//! - Unix 上所有运行时文件（Socket 与 Lua 脚本）均放入 `0700` 私有目录，防止同机其他用户窃听或注入指令；
//! - Windows 上使用每会话 128-bit 随机名称的 Named Pipe；
//! - 含 128-bit 随机令牌的流地址绝不出现在子进程命令行 `argv` 中，启动后一律经此私有 IPC 通道下发 `loadfile`。

use std::collections::VecDeque;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

/// 建立 IPC 连接的最大等待时长（等待 mpv 完成初始化并监听 IPC 端点；首次冷启含系统动态库校验）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 每次尝试连接失败后的退避间隔。
const CONNECT_RETRY: Duration = Duration::from_millis(35);
/// 环形保留的子进程 stderr 尾部最大字节数（2 KiB），同时持续排空管道避免阻塞子进程。
const MAX_STDERR_TAIL: usize = 2048;
/// 子进程早退后等待 stderr 排空线程收敛的最长时间。
const STDERR_DRAIN_WAIT: Duration = Duration::from_millis(150);
/// IPC 建连后意外断连时等待子进程回收退出状态的最长时间。
const POST_IPC_EXIT_WAIT: Duration = Duration::from_millis(250);
/// IPC 建连后短时轮询子进程退出状态的间隔。
const POST_IPC_EXIT_POLL: Duration = Duration::from_millis(15);
/// 界面展示的 stderr 尾部最大字符数。
const MAX_DIAG_CHARS: usize = 360;
/// 界面展示的 stderr 尾部最多行数。
const MAX_DIAG_LINES: usize = 4;
/// macOS / BSD `sockaddr_un.sun_path` 有效字节上限（104 含末尾 NUL，保守取 100 字节）。
#[cfg(unix)]
const MAX_UNIX_SOCKET_BYTES: usize = 100;

/// 为单个播放器会话准备的隔离运行目录与端点。
#[derive(Debug, Clone)]
pub struct SessionFiles {
    /// 私有临时目录（退出时整体清理）
    pub runtime_dir: PathBuf,
    /// 传给 `--input-ipc-server=` 的端点路径（Unix 为 socket 文件路径，Windows 为 `\\.\pipe\...`）
    pub ipc_endpoint: String,
    /// 写出的定制 Lua 皮肤脚本路径
    pub script_path: PathBuf,
}

impl SessionFiles {
    /// 在 `base_dir` 下创建权限收紧的独占会话目录，并写出内置 Lua 皮肤脚本。
    pub fn create(base_dir: &Path, lua_source: &str) -> Result<Self, String> {
        let token = random_hex_16()?;
        let pid = std::process::id();
        let runtime_dir = base_dir.join(format!("player-{pid}-{token}"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
            if let Some(parent) = runtime_dir.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("无法创建运行目录：{e}"))?;
            }
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&runtime_dir)
                .map_err(|e| format!("无法创建私有播放器目录：{e}"))?;
            let script_path = runtime_dir.join("solen_osc.lua");
            if let Err(e) = std::fs::write(&script_path, lua_source.as_bytes()) {
                let _ = std::fs::remove_dir_all(&runtime_dir);
                return Err(format!("无法写入播放器界面脚本：{e}"));
            }
            let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o600));
            let socket_path = match choose_unix_socket_path(&runtime_dir, pid, &token) {
                Ok(path) => path,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&runtime_dir);
                    return Err(e);
                }
            };
            Ok(Self {
                runtime_dir,
                ipc_endpoint: socket_path.to_string_lossy().into_owned(),
                script_path,
            })
        }

        #[cfg(windows)]
        {
            std::fs::create_dir_all(&runtime_dir)
                .map_err(|e| format!("无法创建播放器运行目录：{e}"))?;
            let script_path = runtime_dir.join("solen_osc.lua");
            if let Err(e) = std::fs::write(&script_path, lua_source.as_bytes()) {
                let _ = std::fs::remove_dir_all(&runtime_dir);
                return Err(format!("无法写入播放器界面脚本：{e}"));
            }
            let ipc_endpoint = format!(r"\\.\pipe\solen-mpv-{pid}-{token}");
            Ok(Self {
                runtime_dir,
                ipc_endpoint,
                script_path,
            })
        }
    }

    /// 清理会话临时目录与可能位于短路径的 socket。
    pub fn cleanup(&self) {
        #[cfg(unix)]
        {
            let sock = Path::new(&self.ipc_endpoint);
            let _ = std::fs::remove_file(sock);
            if let Some(parent) = sock.parent()
                && parent != self.runtime_dir
                && parent
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("solen-p-"))
            {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

#[cfg(unix)]
fn choose_unix_socket_path(runtime_dir: &Path, pid: u32, token: &str) -> Result<PathBuf, String> {
    let direct = runtime_dir.join("ipc.sock");
    if direct.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_BYTES {
        return Ok(direct);
    }
    use std::os::unix::fs::DirBuilderExt as _;
    let short_name = format!("solen-p-{pid}-{}", &token[..12]);
    let candidates = [std::env::temp_dir(), PathBuf::from("/tmp")];
    for base in candidates {
        let short_dir = base.join(&short_name);
        let sock = short_dir.join("i.sock");
        if sock.as_os_str().as_encoded_bytes().len() > MAX_UNIX_SOCKET_BYTES {
            continue;
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&short_dir)
            .map_err(|e| format!("无法创建私有 IPC 目录：{e}"))?;
        return Ok(sock);
    }
    Err("无法为播放器 IPC 分配符合长度限制的本机 Socket 路径".to_owned())
}

fn random_hex_16() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("无法生成随机 IPC 标识：{e}"))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// 内置播放器启动失败或播放期间异常退出的诊断信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupFailure {
    /// 非正常退出时的退出码（被信号终止或超时时为 `None`）
    pub exit_code: Option<i32>,
    /// Unix 下被系统信号终止时的信号编号（如 `SIGKILL = 9`、`SIGABRT = 6`、`SIGSEGV = 11`）
    pub signal: Option<i32>,
    /// 等待建立 IPC 超时仍未就绪
    pub timed_out: bool,
    /// `true` 表示 IPC 已建连后（如加载媒体或初始化视频输出时）子进程异常崩溃/非零退出
    pub after_connect: bool,
    /// `true` 表示 `mpv` 在 `--idle=yes --keep-open=yes` 下上报 `end-file` (`reason: "error"`) 媒体流加载失败
    pub stream_load_failed: bool,
    /// `mpv` `end-file` 事件携带的 `file_error` 摘要（如 `"loading failed"`、`"unrecognized file format"`）
    pub file_error: Option<String>,
    /// 清洗并截断后的尾部 `stderr` 或 IPC 错误日志摘要（无输出时为空字符串）
    pub stderr_tail: String,
}

/// 后台持续排空子进程 `stderr` 并仅保留末尾 [`MAX_STDERR_TAIL`] 字节，防止管道写满死锁。
pub struct StderrTail {
    buf: Arc<Mutex<VecDeque<u8>>>,
    eof_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl StderrTail {
    /// 接管子进程 `stderr` 并启动排空线程；无管道时返回空捕获器。
    pub fn spawn(stderr: Option<ChildStderr>) -> Self {
        let buf = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_TAIL)));
        let Some(mut pipe) = stderr else {
            return Self {
                buf,
                eof_rx: Mutex::new(None),
            };
        };
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        let shared = Arc::clone(&buf);
        let spawned = std::thread::Builder::new()
            .name("solen-mpv-stderr".to_owned())
            .spawn(move || {
                let mut chunk = [0u8; 512];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = shared.lock() {
                                push_ring_bytes(&mut guard, &chunk[..n], MAX_STDERR_TAIL);
                            }
                        }
                    }
                }
                let _ = eof_tx.send(());
            });
        Self {
            buf,
            eof_rx: Mutex::new(spawned.ok().map(|_| eof_rx)),
        }
    }

    /// 等待至多 `wait` 让排空线程收尾，返回清洗截断后的尾部诊断文本。
    pub fn snapshot_clean(&self, wait: Duration) -> String {
        if let Ok(mut slot) = self.eof_rx.lock()
            && let Some(rx) = slot.take()
        {
            let _ = rx.recv_timeout(wait);
        }
        self.peek_clean()
    }

    /// 非阻塞读取当前已捕获的尾部 `stderr` 诊断文本（不消费 `eof_rx`，供进程仍存活在 `--idle` 态时即时采样）。
    pub fn peek_clean(&self) -> String {
        let bytes: Vec<u8> = self
            .buf
            .lock()
            .map(|guard| guard.iter().copied().collect())
            .unwrap_or_default();
        clean_stderr_tail(&bytes)
    }

    /// 清空已捕获的 `stderr` 环形缓冲（供窗口复用切换新流时丢弃上一条流的旧输出）。
    pub fn clear(&self) {
        if let Ok(mut guard) = self.buf.lock() {
            guard.clear();
        }
    }
}

fn push_ring_bytes(ring: &mut VecDeque<u8>, slice: &[u8], limit: usize) {
    if slice.len() >= limit {
        ring.clear();
        ring.extend(&slice[slice.len() - limit..]);
        return;
    }
    let overflow = ring.len().saturating_add(slice.len()).saturating_sub(limit);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(slice);
}

/// 剥离 ANSI 转义序列、控制字符与任何内嵌 URL，仅保留干净脱敏的尾部诊断行供界面展示。
pub fn clean_stderr_tail(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let stripped = strip_ansi_and_controls(&text);
    let redacted = redact_urls_in_text(&stripped);
    let mut lines: Vec<&str> = redacted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() > MAX_DIAG_LINES {
        lines.drain(..lines.len() - MAX_DIAG_LINES);
    }
    let joined = lines.join(" | ");
    let count = joined.chars().count();
    if count <= MAX_DIAG_CHARS {
        joined
    } else {
        let tail: String = joined.chars().skip(count - MAX_DIAG_CHARS).collect();
        format!("…{tail}")
    }
}

fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\r' {
            out.push('\n');
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// 从 `mpv` IPC 推回的状态变更事件。
#[derive(Debug, Clone, PartialEq)]
pub enum MpvEvent {
    Paused(bool),
    TimePos(Option<f64>),
    Duration(Option<f64>),
    Ontop(bool),
    Buffering(bool),
    Speed(f64),
    Eof(bool),
    /// `mpv` 在加载或读取媒体流时发生致命错误（`{"event":"end-file","reason":"error"}`）
    StreamLoadFailed {
        file_error: Option<String>,
        stderr_tail: String,
    },
    /// IPC 建立后正常关闭，或上层主动取消本次会话
    Closed,
    /// 子进程启动失败（IPC 建立前早退/超时）或建连后异常崩溃/非零退出
    StartupFailed(StartupFailure),
}

enum ConnectError {
    Cancelled,
    Exited(ExitStatus),
    TimedOut,
}

/// 发送给 `mpv` 的 JSON-line 指令（封装在字符串中，已带尾部 `\n`）。
pub type RawCommand = String;

/// 构造一条发往 `mpv` 的 JSON-line 指令。
pub fn encode_command(args: Value) -> RawCommand {
    let mut line = json!({ "command": args }).to_string();
    line.push('\n');
    line
}

/// 构造一条 `observe_property` 注册指令。
pub fn encode_observe(id: u64, property: &str) -> RawCommand {
    encode_command(json!(["observe_property", id, property]))
}

/// 单个内置播放器 IPC 会话所需的全部句柄与状态。
pub struct IpcSession {
    pub endpoint: String,
    pub initial_commands: Vec<RawCommand>,
    pub child: Arc<Mutex<Child>>,
    pub cached_exit: Arc<Mutex<Option<ExitStatus>>>,
    pub stderr: Arc<StderrTail>,
    pub connected: Arc<AtomicBool>,
    pub host_stopping: Arc<AtomicBool>,
    pub cmd_rx: mpsc::UnboundedReceiver<RawCommand>,
    pub event_tx: mpsc::UnboundedSender<MpvEvent>,
}

/// 异步连接 `mpv` IPC 端点，建立全双工读写循环；连接前后均实时感知子进程异常退出与上层主动停止信号，
/// 区分「宿主主动关闭 / 正常退出」与「启动失败或建连后崩溃 / 非零退出」。`connected` 在握手成功后置 `true`。
pub async fn run_ipc_session(session: IpcSession) {
    let IpcSession {
        endpoint,
        initial_commands,
        child,
        cached_exit,
        stderr,
        connected,
        host_stopping,
        mut cmd_rx,
        event_tx,
    } = session;
    let mut queued = Vec::new();
    let stream = match connect_with_retry(
        &endpoint,
        &child,
        &cached_exit,
        &host_stopping,
        &mut cmd_rx,
        &mut queued,
    )
    .await
    {
        Ok(stream) => stream,
        Err(ConnectError::Cancelled) => {
            let _ = event_tx.send(MpvEvent::Closed);
            return;
        }
        Err(ConnectError::Exited(status)) => {
            let _ = event_tx.send(MpvEvent::StartupFailed(startup_failure_from_status(
                status,
                stderr.snapshot_clean(STDERR_DRAIN_WAIT),
                false,
            )));
            return;
        }
        Err(ConnectError::TimedOut) => {
            let failure = if let Some(status) = poll_child_exit(&child, &cached_exit) {
                startup_failure_from_status(status, stderr.snapshot_clean(STDERR_DRAIN_WAIT), false)
            } else {
                StartupFailure {
                    exit_code: None,
                    signal: None,
                    timed_out: true,
                    after_connect: false,
                    stream_load_failed: false,
                    file_error: None,
                    stderr_tail: stderr.snapshot_clean(Duration::from_millis(20)),
                }
            };
            let _ = event_tx.send(MpvEvent::StartupFailed(failure));
            return;
        }
    };
    connected.store(true, Ordering::Release);
    let mut commands = initial_commands;
    commands.extend(queued);
    let host_requested_stop = pump_stream(stream, commands, &stderr, &mut cmd_rx, &event_tx).await;
    if !host_requested_stop
        && !host_stopping.load(Ordering::Acquire)
        && let Some(status) = wait_post_ipc_exit(&child, &cached_exit, &host_stopping).await
        && is_abnormal_exit(status)
    {
        let _ = event_tx.send(MpvEvent::StartupFailed(startup_failure_from_status(
            status,
            stderr.snapshot_clean(STDERR_DRAIN_WAIT),
            true,
        )));
        return;
    }
    let _ = event_tx.send(MpvEvent::Closed);
}

/// 原子检查并缓存子进程退出状态，避免 `reap_exited` 与 IPC 线程并发 `try_wait` 丢失 `ExitStatus`。
pub fn poll_child_exit(
    child: &Arc<Mutex<Child>>,
    cached: &Arc<Mutex<Option<ExitStatus>>>,
) -> Option<ExitStatus> {
    if let Ok(guard) = cached.lock()
        && let Some(status) = *guard
    {
        return Some(status);
    }
    let status = child
        .lock()
        .ok()
        .and_then(|mut c| c.try_wait().ok().flatten())?;
    if let Ok(mut guard) = cached.lock() {
        *guard = Some(status);
    }
    Some(status)
}

/// 判断子进程退出状态是否为异常退出（被信号终止或非零退出码）。
pub fn is_abnormal_exit(status: ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if status.signal().is_some() {
            return true;
        }
    }
    status.code() != Some(0)
}

async fn wait_post_ipc_exit(
    child: &Arc<Mutex<Child>>,
    cached: &Arc<Mutex<Option<ExitStatus>>>,
    host_stopping: &Arc<AtomicBool>,
) -> Option<ExitStatus> {
    let deadline = tokio::time::Instant::now() + POST_IPC_EXIT_WAIT;
    loop {
        if host_stopping.load(Ordering::Acquire) {
            return None;
        }
        if let Some(status) = poll_child_exit(child, cached) {
            return Some(status);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        tokio::time::sleep(POST_IPC_EXIT_POLL.min(deadline - now)).await;
    }
}

pub fn startup_failure_from_status(
    status: ExitStatus,
    stderr_tail: String,
    after_connect: bool,
) -> StartupFailure {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    StartupFailure {
        exit_code: status.code(),
        signal,
        timed_out: false,
        after_connect,
        stream_load_failed: false,
        file_error: None,
        stderr_tail,
    }
}

/// 在等待重连退避期间同时监听上层命令通道关闭（主动停止），避免停止后线程空转。
async fn wait_retry_or_cancel(
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    queued: &mut Vec<RawCommand>,
) -> bool {
    let sleep = tokio::time::sleep(CONNECT_RETRY);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return true,
            maybe = cmd_rx.recv() => match maybe {
                Some(cmd) => {
                    if cmd.contains(r#"["quit"]"#) {
                        return false;
                    }
                    queued.push(cmd);
                }
                None => return false,
            }
        }
    }
}

#[cfg(unix)]
async fn connect_with_retry(
    endpoint: &str,
    child: &Arc<Mutex<Child>>,
    cached_exit: &Arc<Mutex<Option<ExitStatus>>>,
    host_stopping: &Arc<AtomicBool>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    queued: &mut Vec<RawCommand>,
) -> Result<tokio::net::UnixStream, ConnectError> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        if host_stopping.load(Ordering::Acquire) {
            return Err(ConnectError::Cancelled);
        }
        if let Some(status) = poll_child_exit(child, cached_exit) {
            return Err(ConnectError::Exited(status));
        }
        match tokio::net::UnixStream::connect(endpoint).await {
            Ok(stream) => return Ok(stream),
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(ConnectError::TimedOut);
                }
                if !wait_retry_or_cancel(cmd_rx, queued).await {
                    return Err(ConnectError::Cancelled);
                }
            }
        }
    }
}

#[cfg(windows)]
async fn connect_with_retry(
    endpoint: &str,
    child: &Arc<Mutex<Child>>,
    cached_exit: &Arc<Mutex<Option<ExitStatus>>>,
    host_stopping: &Arc<AtomicBool>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    queued: &mut Vec<RawCommand>,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, ConnectError> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        if host_stopping.load(Ordering::Acquire) {
            return Err(ConnectError::Cancelled);
        }
        if let Some(status) = poll_child_exit(child, cached_exit) {
            return Err(ConnectError::Exited(status));
        }
        match ClientOptions::new().open(endpoint) {
            Ok(client) => return Ok(client),
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(ConnectError::TimedOut);
                }
                if !wait_retry_or_cancel(cmd_rx, queued).await {
                    return Err(ConnectError::Cancelled);
                }
            }
        }
    }
}

/// 返回 `true` 表示本次循环因宿主主动请求退出（收到 `quit`、命令通道关闭或事件端断开）而结束。
async fn pump_stream<S>(
    stream: S,
    initial_commands: Vec<RawCommand>,
    stderr: &Arc<StderrTail>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    event_tx: &mpsc::UnboundedSender<MpvEvent>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut host_requested_stop = false;
    for cmd in initial_commands {
        if cmd.contains(r#"["quit"]"#) {
            host_requested_stop = true;
        }
        if write_half.write_all(cmd.as_bytes()).await.is_err() {
            return host_requested_stop;
        }
    }
    if write_half.flush().await.is_err() {
        return host_requested_stop;
    }

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut recent_log_errors: VecDeque<String> = VecDeque::with_capacity(MAX_DIAG_LINES);
    loop {
        line.clear();
        tokio::select! {
            read_res = reader.read_line(&mut line) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(log_err) = extract_ipc_log_error(&line)
                            && recent_log_errors.back() != Some(&log_err)
                        {
                            if recent_log_errors.len() >= MAX_DIAG_LINES {
                                recent_log_errors.pop_front();
                            }
                            recent_log_errors.push_back(log_err);
                        }
                        if let Some(mut ev) = parse_ipc_line(&line) {
                            if let MpvEvent::StreamLoadFailed { stderr_tail, .. } = &mut ev {
                                let mut combined = String::new();
                                for msg in recent_log_errors.drain(..) {
                                    if !combined.is_empty() {
                                        combined.push('\n');
                                    }
                                    combined.push_str(&msg);
                                }
                                let raw_stderr = stderr.peek_clean();
                                if !raw_stderr.is_empty() {
                                    if !combined.is_empty() {
                                        combined.push('\n');
                                    }
                                    combined.push_str(&raw_stderr);
                                }
                                *stderr_tail = clean_stderr_tail(combined.as_bytes());
                            }
                            if event_tx.send(ev).is_err() {
                                host_requested_stop = true;
                                break;
                            }
                        }
                    }
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(cmd) => {
                        if cmd.contains(r#""loadfile""#) {
                            recent_log_errors.clear();
                            stderr.clear();
                        }
                        if cmd.contains(r#"["quit"]"#) {
                            host_requested_stop = true;
                        }
                        if write_half.write_all(cmd.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    None => {
                        host_requested_stop = true;
                        break;
                    }
                }
            }
        }
    }
    host_requested_stop
}

/// 从 `mpv` IPC `log-message` 事件提取脱敏后的单行错误诊断（抹除任何 URL，防止本机流令牌或签名参数出现在提示中）。
pub fn extract_ipc_log_error(line: &str) -> Option<String> {
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    if val.get("event")?.as_str()? != "log-message" {
        return None;
    }
    let level = val.get("level")?.as_str()?;
    if !matches!(level, "error" | "fatal") {
        return None;
    }
    let raw_text = val.get("text")?.as_str()?.trim();
    if raw_text.is_empty() {
        return None;
    }
    let redacted = redact_urls_in_text(raw_text);
    let trimmed = redacted.trim();
    if trimmed.is_empty()
        || trimmed == "Failed to open [url]."
        || trimmed == "Failed to open [url]"
        || trimmed == "avformat_open_input() failed"
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn redact_urls_in_text(input: &str) -> String {
    const SCHEMES: [&str; 6] = [
        "https://",
        "http://",
        "socks5h://",
        "socks5://",
        "socks4a://",
        "socks4://",
    ];
    let mut rest = input;
    let mut out = String::with_capacity(input.len());
    while !rest.is_empty() {
        let next_match = find_next_url_scheme(rest, &SCHEMES);
        let Some((idx, scheme_len)) = next_match else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..idx]);
        let after_scheme = &rest[idx + scheme_len..];
        let hard_end = after_scheme
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .unwrap_or(after_scheme.len());
        let mut token = &rest[idx..idx + scheme_len + hard_end];
        while token.len() > scheme_len {
            if token.ends_with(['.', ',', ';', ':']) {
                token = &token[..token.len() - 1];
                continue;
            }
            if token.ends_with(')') {
                let body = &token[scheme_len..];
                let opens = body.bytes().filter(|&b| b == b'(').count();
                let closes = body.bytes().filter(|&b| b == b')').count();
                if closes > opens {
                    token = &token[..token.len() - 1];
                    continue;
                }
            }
            if token.ends_with(']') {
                let body = &token[scheme_len..];
                let opens = body.bytes().filter(|&b| b == b'[').count();
                let closes = body.bytes().filter(|&b| b == b']').count();
                if closes > opens {
                    token = &token[..token.len() - 1];
                    continue;
                }
            }
            break;
        }
        out.push_str("[url]");
        rest = &rest[idx + token.len()..];
    }
    out
}

fn find_next_url_scheme(text: &str, schemes: &[&str]) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    for (idx, _) in text.char_indices() {
        let tail = &bytes[idx..];
        for scheme in schemes {
            let slen = scheme.len();
            if tail
                .get(..slen)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme.as_bytes()))
            {
                return Some((idx, slen));
            }
        }
    }
    None
}

/// 解析 `mpv` IPC 返回的单行 JSON 事件。
pub fn parse_ipc_line(line: &str) -> Option<MpvEvent> {
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    let event = val.get("event")?.as_str()?;
    if event == "end-file" {
        if val.get("reason").and_then(Value::as_str) != Some("error") {
            return None;
        }
        let file_error = val
            .get("file_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return Some(MpvEvent::StreamLoadFailed {
            file_error,
            stderr_tail: String::new(),
        });
    }
    if event != "property-change" {
        return None;
    }
    let name = val.get("name")?.as_str()?;
    let data = val.get("data");
    match name {
        "pause" => Some(MpvEvent::Paused(
            data.and_then(Value::as_bool).unwrap_or(false),
        )),
        "time-pos" => Some(MpvEvent::TimePos(data.and_then(Value::as_f64))),
        "duration" => Some(MpvEvent::Duration(data.and_then(Value::as_f64))),
        "ontop" => Some(MpvEvent::Ontop(
            data.and_then(Value::as_bool).unwrap_or(false),
        )),
        "paused-for-cache" => Some(MpvEvent::Buffering(
            data.and_then(Value::as_bool).unwrap_or(false),
        )),
        "speed" => data.and_then(Value::as_f64).map(MpvEvent::Speed),
        "eof-reached" => Some(MpvEvent::Eof(
            data.and_then(Value::as_bool).unwrap_or(false),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_parse_ipc_messages() {
        let cmd = encode_command(json!([
            "loadfile",
            "http://127.0.0.1:9999/stream/tok/a.mkv",
            "replace"
        ]));
        assert!(cmd.ends_with('\n'));
        let parsed: Value = serde_json::from_str(cmd.trim()).unwrap();
        assert_eq!(parsed["command"][0], "loadfile");

        assert!(matches!(
            parse_ipc_line(r#"{"event":"property-change","id":1,"name":"pause","data":true}"#),
            Some(MpvEvent::Paused(true))
        ));
        assert!(matches!(
            parse_ipc_line(r#"{"event":"property-change","id":2,"name":"time-pos","data":42.5}"#),
            Some(MpvEvent::TimePos(Some(t))) if (t - 42.5).abs() < 1e-6
        ));
        assert!(matches!(
            parse_ipc_line(r#"{"event":"property-change","id":3,"name":"ontop","data":true}"#),
            Some(MpvEvent::Ontop(true))
        ));
        assert!(parse_ipc_line(r#"{"event":"start-file"}"#).is_none());
        assert!(
            parse_ipc_line(r#"{"event":"end-file","reason":"redirect","playlist_entry_id":1}"#)
                .is_none()
        );
        assert!(parse_ipc_line(r#"{"event":"end-file","reason":"stop"}"#).is_none());
        assert!(parse_ipc_line(r#"{"event":"end-file","reason":"eof"}"#).is_none());
        assert_eq!(
            parse_ipc_line(
                r#"{"event":"end-file","reason":"error","playlist_entry_id":1,"file_error":"loading failed"}"#
            ),
            Some(MpvEvent::StreamLoadFailed {
                file_error: Some("loading failed".to_owned()),
                stderr_tail: String::new(),
            })
        );
        assert_eq!(
            parse_ipc_line(r#"{"event":"end-file","reason":"error"}"#),
            Some(MpvEvent::StreamLoadFailed {
                file_error: None,
                stderr_tail: String::new(),
            })
        );
        assert_eq!(
            extract_ipc_log_error(
                r#"{"event":"log-message","prefix":"curl","level":"error","text":"HTTP error 404\n"}"#
            ),
            Some("HTTP error 404".to_owned())
        );
        assert_eq!(
            extract_ipc_log_error(
                r#"{"event":"log-message","prefix":"stream","level":"error","text":"Failed to open http://127.0.0.1:9/stream/secret_token/a.mp4.\n"}"#
            ),
            None
        );
        assert_eq!(
            extract_ipc_log_error(
                r#"{"event":"log-message","prefix":"ffmpeg","level":"error","text":"hls: Error loading segment 'https://vod.example/seg.ts?sig=topsecret'\n"}"#
            ),
            Some("hls: Error loading segment '[url]'".to_owned())
        );
        // 路径含平衡圆括号或大写协议头时同样彻底抹除后续查询参数，保留外层未配对括号
        assert_eq!(
            extract_ipc_log_error(
                r#"{"event":"log-message","prefix":"ffmpeg","level":"error","text":"hls: failed (HTTPS://vod.example/Movie_(2026)/index.m3u8?sig=topsecret).\n"}"#
            ),
            Some("hls: failed ([url]).".to_owned())
        );
        assert_eq!(
            clean_stderr_tail(
                b"error opening HTTP://127.0.0.1:9/stream/secret_tok/Movie_(2026).mp4?k=v\n"
            ),
            "error opening [url]"
        );
    }

    #[test]
    fn clean_stderr_tail_strips_ansi_controls_and_keeps_recent_lines() {
        let raw = b"\x1b[31mline1\x1b[0m\r\nline2\nline3\nline4\nline5\x07\nline6\n";
        let cleaned = clean_stderr_tail(raw);
        assert_eq!(cleaned, "line3 | line4 | line5 | line6");

        let mut ring = VecDeque::new();
        push_ring_bytes(&mut ring, b"abcdef", 4);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), b"cdef");
        push_ring_bytes(&mut ring, b"gh", 4);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), b"efgh");
    }

    #[test]
    fn early_exit_before_ipc_reports_startup_failed_with_stderr() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir
            .path()
            .join("missing.sock")
            .to_string_lossy()
            .into_owned();

        #[cfg(unix)]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "echo 'dyld: library missing' >&2; exit 42"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "echo dyld: library missing 1>&2 & exit /B 42"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();

        let stderr = Arc::new(StderrTail::spawn(child.stderr.take()));
        let child_arc = Arc::new(Mutex::new(child));
        let cached_exit = Arc::new(Mutex::new(None));
        let host_stopping = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        let connected = Arc::new(AtomicBool::new(false));
        rt.block_on(run_ipc_session(IpcSession {
            endpoint,
            initial_commands: Vec::new(),
            child: child_arc,
            cached_exit,
            stderr,
            connected: connected.clone(),
            host_stopping,
            cmd_rx,
            event_tx,
        }));
        assert!(!connected.load(Ordering::Acquire));
        let ev = event_rx.try_recv().unwrap();
        match ev {
            MpvEvent::StartupFailed(failure) => {
                assert_eq!(failure.exit_code, Some(42));
                assert!(!failure.timed_out);
                assert!(!failure.after_connect);
                assert!(
                    failure.stderr_tail.contains("dyld: library missing"),
                    "{}",
                    failure.stderr_tail
                );
            }
            other => panic!("expected StartupFailed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn post_connect_nonzero_exit_reports_failure_while_clean_or_host_stop_closes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. IPC 建连后子进程异常非零退出：必须发出带 after_connect=true 与 stderr 摘要的 StartupFailed
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("crash.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let accept_task = tokio::spawn(async move {
                let (_conn, _) = listener.accept().await.unwrap();
                // 立即关闭模拟 mpv 崩溃后断开 IPC
            });

            let mut child = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    "echo 'vkCreateDevice failed: GPU crashed' >&2; exit 139",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let stderr = Arc::new(StderrTail::spawn(child.stderr.take()));
            let child_arc = Arc::new(Mutex::new(child));
            let cached_exit = Arc::new(Mutex::new(None));
            let connected = Arc::new(AtomicBool::new(false));
            let host_stopping = Arc::new(AtomicBool::new(false));
            let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();

            run_ipc_session(IpcSession {
                endpoint: sock.to_string_lossy().into_owned(),
                initial_commands: Vec::new(),
                child: child_arc,
                cached_exit,
                stderr,
                connected: connected.clone(),
                host_stopping,
                cmd_rx,
                event_tx,
            })
            .await;
            accept_task.await.unwrap();

            assert!(connected.load(Ordering::Acquire));
            match event_rx.try_recv().unwrap() {
                MpvEvent::StartupFailed(failure) => {
                    assert!(failure.after_connect);
                    assert_eq!(failure.exit_code, Some(139));
                    assert!(
                        failure.stderr_tail.contains("GPU crashed"),
                        "{}",
                        failure.stderr_tail
                    );
                }
                other => panic!("expected post-connect StartupFailed, got {other:?}"),
            }
        });

        // 2. IPC 建连后子进程以退出码 0 正常关闭：发出 Closed 而非错误
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("clean.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let accept_task = tokio::spawn(async move {
                let (_conn, _) = listener.accept().await.unwrap();
            });

            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let stderr = Arc::new(StderrTail::spawn(child.stderr.take()));
            let child_arc = Arc::new(Mutex::new(child));
            let cached_exit = Arc::new(Mutex::new(None));
            let connected = Arc::new(AtomicBool::new(false));
            let host_stopping = Arc::new(AtomicBool::new(false));
            let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();

            run_ipc_session(IpcSession {
                endpoint: sock.to_string_lossy().into_owned(),
                initial_commands: Vec::new(),
                child: child_arc,
                cached_exit,
                stderr,
                connected: connected.clone(),
                host_stopping,
                cmd_rx,
                event_tx,
            })
            .await;
            accept_task.await.unwrap();

            assert!(connected.load(Ordering::Acquire));
            assert_eq!(event_rx.try_recv().unwrap(), MpvEvent::Closed);
        });

        // 3. 宿主主动标记停止（如切换任务/关闭播放窗）：即便子进程非零退出也不误报崩溃
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("stop.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let accept_task = tokio::spawn(async move {
                let (_conn, _) = listener.accept().await.unwrap();
            });

            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "exit 137"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let stderr = Arc::new(StderrTail::spawn(child.stderr.take()));
            let child_arc = Arc::new(Mutex::new(child));
            let cached_exit = Arc::new(Mutex::new(None));
            let connected = Arc::new(AtomicBool::new(false));
            let host_stopping = Arc::new(AtomicBool::new(false));
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();

            // 宿主主动下发 quit 指令
            cmd_tx.send(encode_command(json!(["quit"]))).unwrap();
            run_ipc_session(IpcSession {
                endpoint: sock.to_string_lossy().into_owned(),
                initial_commands: Vec::new(),
                child: child_arc,
                cached_exit,
                stderr,
                connected: connected.clone(),
                host_stopping,
                cmd_rx,
                event_tx,
            })
            .await;
            accept_task.await.unwrap();

            assert!(connected.load(Ordering::Acquire));
            assert_eq!(event_rx.try_recv().unwrap(), MpvEvent::Closed);
        });

        // 4. mpv 在 --idle=yes --keep-open=yes 下遇到死链发出 end-file(reason=error)：立即推送带脱敏日志摘要的 StreamLoadFailed
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("endfile_err.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let server_task = tokio::spawn(async move {
                let (mut conn, _) = listener.accept().await.unwrap();
                conn.write_all(
                    br#"{"event":"log-message","prefix":"curl","level":"error","text":"HTTP error 502\n"}
{"event":"log-message","prefix":"stream","level":"error","text":"Failed to open https://vod.example/live.m3u8?token=secret123.\n"}
{"event":"end-file","reason":"error","playlist_entry_id":1,"file_error":"loading failed"}
"#,
                )
                .await
                .unwrap();
                conn.flush().await.unwrap();
            });

            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 2"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let stderr = Arc::new(StderrTail::spawn(child.stderr.take()));
            let child_arc = Arc::new(Mutex::new(child));
            let cached_exit = Arc::new(Mutex::new(None));
            let connected = Arc::new(AtomicBool::new(false));
            let host_stopping = Arc::new(AtomicBool::new(false));
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();

            let ipc_fut = tokio::spawn(run_ipc_session(IpcSession {
                endpoint: sock.to_string_lossy().into_owned(),
                initial_commands: Vec::new(),
                child: child_arc.clone(),
                cached_exit,
                stderr,
                connected: connected.clone(),
                host_stopping: host_stopping.clone(),
                cmd_rx,
                event_tx,
            }));

            let first = event_rx.recv().await.unwrap();
            match first {
                MpvEvent::StreamLoadFailed {
                    file_error,
                    stderr_tail,
                } => {
                    assert_eq!(file_error.as_deref(), Some("loading failed"));
                    assert_eq!(stderr_tail, "HTTP error 502");
                    assert!(!stderr_tail.contains("secret123"));
                }
                other => panic!("expected StreamLoadFailed, got {other:?}"),
            }

            host_stopping.store(true, Ordering::Release);
            drop(cmd_tx);
            if let Ok(mut c) = child_arc.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
            server_task.await.unwrap();
            ipc_fut.await.unwrap();
        });
    }
}
