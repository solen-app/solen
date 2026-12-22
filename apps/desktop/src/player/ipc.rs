//! 与内置 `mpv` 子进程通信的私有本机 IPC 层（UNIX Domain Socket / Windows Named Pipe）。
//!
//! 关键安全不变量：
//! - Unix 上所有运行时文件（Socket 与 Lua 脚本）均放入 `0700` 私有目录，防止同机其他用户窃听或注入指令；
//! - Windows 上使用每会话 128-bit 随机名称的 Named Pipe；
//! - 含 128-bit 随机令牌的流地址绝不出现在子进程命令行 `argv` 中，启动后一律经此私有 IPC 通道下发 `loadfile`。

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

/// 建立 IPC 连接的最大等待时长（等待 mpv 进程完成初始化并监听 IPC 端点）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// 每次尝试连接失败后的退避间隔。
const CONNECT_RETRY: Duration = Duration::from_millis(35);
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

/// 从 `mpv` IPC 推回的状态变更事件。
#[derive(Debug, Clone)]
pub enum MpvEvent {
    Paused(bool),
    TimePos(Option<f64>),
    Duration(Option<f64>),
    Ontop(bool),
    Buffering(bool),
    Speed(f64),
    Eof(bool),
    Disconnected,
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

/// 异步连接 `mpv` IPC 端点，建立全双工读写循环；连接阶段实时感知子进程早退与上层停止信号。
pub async fn run_ipc_session(
    endpoint: String,
    initial_commands: Vec<RawCommand>,
    child: Arc<Mutex<Child>>,
    mut cmd_rx: mpsc::UnboundedReceiver<RawCommand>,
    event_tx: mpsc::UnboundedSender<MpvEvent>,
) {
    let mut queued = Vec::new();
    let stream = match connect_with_retry(&endpoint, &child, &mut cmd_rx, &mut queued).await {
        Ok(stream) => stream,
        Err(_) => {
            let _ = event_tx.send(MpvEvent::Disconnected);
            return;
        }
    };
    let mut commands = initial_commands;
    commands.extend(queued);
    pump_stream(stream, commands, &mut cmd_rx, &event_tx).await;
    let _ = event_tx.send(MpvEvent::Disconnected);
}

fn child_exited(child: &Arc<Mutex<Child>>) -> bool {
    child
        .lock()
        .ok()
        .and_then(|mut c| c.try_wait().ok().flatten())
        .is_some()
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
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    queued: &mut Vec<RawCommand>,
) -> std::io::Result<tokio::net::UnixStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        if child_exited(child) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "player process exited before IPC ready",
            ));
        }
        match tokio::net::UnixStream::connect(endpoint).await {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err);
                }
                if !wait_retry_or_cancel(cmd_rx, queued).await {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "player session cancelled",
                    ));
                }
            }
        }
    }
}

#[cfg(windows)]
async fn connect_with_retry(
    endpoint: &str,
    child: &Arc<Mutex<Child>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    queued: &mut Vec<RawCommand>,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        if child_exited(child) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "player process exited before IPC ready",
            ));
        }
        match ClientOptions::new().open(endpoint) {
            Ok(client) => return Ok(client),
            Err(err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err);
                }
                if !wait_retry_or_cancel(cmd_rx, queued).await {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "player session cancelled",
                    ));
                }
            }
        }
    }
}

async fn pump_stream<S>(
    stream: S,
    initial_commands: Vec<RawCommand>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RawCommand>,
    event_tx: &mpsc::UnboundedSender<MpvEvent>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    for cmd in initial_commands {
        if write_half.write_all(cmd.as_bytes()).await.is_err() {
            return;
        }
    }
    if write_half.flush().await.is_err() {
        return;
    }

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    loop {
        line.clear();
        tokio::select! {
            read_res = reader.read_line(&mut line) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(ev) = parse_ipc_line(&line)
                            && event_tx.send(ev).is_err()
                        {
                            break;
                        }
                    }
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(cmd) => {
                        if write_half.write_all(cmd.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }
}

/// 解析 `mpv` IPC 返回的单行 JSON 事件。
pub fn parse_ipc_line(line: &str) -> Option<MpvEvent> {
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    let event = val.get("event")?.as_str()?;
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
    }
}
