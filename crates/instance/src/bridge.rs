//! 浏览器 Native Messaging 桥接通道：在主实例与浏览器拉起的轻量桥接进程之间传递 JSON 消息。
//!
//! 安全模型（严禁暴露无鉴权 TCP 端口）：
//! - Unix：使用位于本用户私有目录（`0700`）内的 Unix domain socket，双向核对 `peer_creds().euid()` 为数据目录属主，
//!   并在每条消息中校验 256-bit CSPRNG 令牌（常量时间比较）；
//! - Windows：使用仅属主与 SYSTEM 可访问的命名管道（SDDL `D:P(A;;GA;;;OW)(A;;GA;;;SY)` + 128 位随机名），
//!   同样在每条消息中校验 256-bit CSPRNG 令牌；
//! - 握手信息写入数据目录内的 `<data_dir>/browser-bridge.json`（Unix 权限 `0600`，严格遵循 Windows 便携 `data/` 规则）。
//!
//! 帧格式：4 字节小端无符号长度前缀 + UTF-8 JSON（单帧上限 1 MiB）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::{Listener, Stream};
use interprocess::local_socket::{GenericFilePath, ListenerOptions, Name};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};

/// 桥接单帧最大字节数（1 MiB，与浏览器 Native Messaging 规范上限一致）。
pub const MAX_BRIDGE_MESSAGE: usize = 1024 * 1024;
/// 本机 IPC 线缆帧上限：在业务负载 1 MiB 之上预留鉴权信封（256-bit token 与外层 JSON 键）开销。
const MAX_BRIDGE_WIRE: usize = MAX_BRIDGE_MESSAGE + 512;
/// 单个桥接监听器允许的最大并发活跃连接数（防止未鉴权本地连接耗尽 FD 或内存）。
const MAX_CONCURRENT_BRIDGE_CONNECTIONS: usize = 32;
/// 未鉴权读帧的初始小容量预分配上限，避免对端仅发 4 字节大长度即触发大块内存分配。
const INITIAL_FRAME_CAPACITY: usize = 8 * 1024;
/// 连接与单次读写超时。
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// 主实例处理单条扩展请求的上限（留足创建任务与规则读取时间，避免卡死浏览器端口）。
const HANDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// 接受连接出错后的退避时间。
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

/// 写入数据目录 `<data_dir>/browser-bridge.json` 的握手记录（仅当前用户可读）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeRecord {
    endpoint: String,
    token: String,
    pid: u32,
    /// macOS 沙盒内 Safari App Extension（`.appex`）使用的本机回环端口（仅绑 `127.0.0.1` + 256-bit token 鉴权）。
    #[serde(
        default,
        rename = "loopbackPort",
        skip_serializing_if = "Option::is_none"
    )]
    loopback_port: Option<u16>,
}

/// 桥接客户端发给主实例的带鉴权信封。
#[derive(Debug, Serialize, Deserialize)]
struct AuthenticatedRequest {
    token: String,
    payload: serde_json::Value,
}

/// 主实例收到的单条已鉴权浏览器扩展请求及答复通道。
#[derive(Debug)]
pub struct BridgeRequest {
    pub payload: serde_json::Value,
    /// 是否经由 macOS 本机 `127.0.0.1` 回环鉴权通道（供沙盒内 Safari `.appex` 使用）送达。
    pub via_loopback: bool,
    reply: oneshot::Sender<serde_json::Value>,
}

impl BridgeRequest {
    /// 将处理结果回写给桥接进程。
    pub fn respond(self, response: serde_json::Value) {
        let _gone = self.reply.send(response);
    }
}

/// 主实例接收浏览器扩展请求的通道。
pub type BridgeRequests = mpsc::UnboundedReceiver<BridgeRequest>;

/// 桥接客户端调用主实例的错误类别。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    /// 主实例未运行或握手文件不存在/已失效
    #[error("Solen 主程序未运行：{0}")]
    NotRunning(String),
    /// 通信、鉴权或协议错误
    #[error("{0}")]
    Failed(String),
}

/// 主实例桥接监听器句柄：释放时自动清理握手文件并停止监听线程。
pub struct BridgeListener {
    record_path: PathBuf,
    #[cfg(unix)]
    socket_path: PathBuf,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for BridgeListener {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_file(&self.record_path);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// 在主实例启动本机浏览器桥接监听，写入 `record_path`（通常为 `<data_dir>/browser-bridge.json`）。
/// 返回请求接收端与监听器句柄（须保存到应用退出）。
pub fn listen_bridge(record_path: &Path) -> Result<(BridgeRequests, BridgeListener), String> {
    if let Some(parent) = record_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("建不了桥接目录 {}：{error}", parent.display()))?;
    }
    let token = generate_token()?;
    let endpoint = BridgeEndpoint::new(record_path)?;
    #[cfg(unix)]
    let socket_path = endpoint.path.clone();

    let (ready, started) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let (sender, receiver) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = oneshot::channel();
    let record_file = record_path.to_path_buf();
    let expected_token = token.clone();

    std::thread::Builder::new()
        .name("solen-browser-bridge".to_owned())
        .spawn(move || {
            let runtime = match crate::runtime() {
                Ok(rt) => rt,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            runtime.block_on(async move {
                #[cfg(target_os = "macos")]
                let loopback = match tokio::net::TcpListener::bind((
                    std::net::Ipv4Addr::LOCALHOST,
                    0u16,
                ))
                .await
                {
                    Ok(tcp) => match tcp.local_addr() {
                        Ok(addr) => Some((tcp, addr.port())),
                        Err(error) => {
                            let _ = ready.send(Err(format!("读不出本机回环桥接端口：{error}")));
                            return;
                        }
                    },
                    Err(error) => {
                        let _ = ready.send(Err(format!("建不起本机回环桥接监听：{error}")));
                        return;
                    }
                };
                #[cfg(target_os = "macos")]
                let loopback_port = loopback.as_ref().map(|(_, port)| *port);
                #[cfg(not(target_os = "macos"))]
                let loopback_port: Option<u16> = None;

                let listener = match endpoint.listen().and_then(|listener| {
                    write_record(&record_file, &endpoint.path, &expected_token, loopback_port)?;
                    Ok(listener)
                }) {
                    Ok(listener) => {
                        let _ = ready.send(Ok(()));
                        listener
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                #[cfg(target_os = "macos")]
                {
                    let (loopback_stop_tx, loopback_stop_rx) = oneshot::channel();
                    if let Some((tcp_listener, _)) = loopback {
                        let tok = expected_token.clone();
                        let tx = sender.clone();
                        tokio::spawn(async move {
                            accept_loopback_loop(tcp_listener, tok, tx, loopback_stop_rx).await;
                        });
                    }
                    accept_bridge_loop(endpoint, listener, expected_token, sender, stop_rx).await;
                    let _ = loopback_stop_tx.send(());
                }
                #[cfg(not(target_os = "macos"))]
                accept_bridge_loop(endpoint, listener, expected_token, sender, stop_rx).await;
            });
        })
        .map_err(|error| format!("起不了浏览器桥接线程：{error}"))?;

    started
        .recv()
        .map_err(|_| "浏览器桥接线程未回报即退出".to_owned())??;

    Ok((
        receiver,
        BridgeListener {
            record_path: record_path.to_path_buf(),
            #[cfg(unix)]
            socket_path,
            shutdown: Some(stop_tx),
        },
    ))
}

/// 桥接进程将单条 JSON 请求发送到运行中的 Solen 主实例并等待 JSON 响应。
/// 主实例未运行或连接失败时返回 [`BridgeError::NotRunning`]。
pub fn call_bridge(
    record_path: &Path,
    payload: serde_json::Value,
) -> Result<serde_json::Value, BridgeError> {
    let raw = std::fs::read_to_string(record_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            BridgeError::NotRunning("没有找到主程序桥接信息".to_owned())
        } else {
            BridgeError::NotRunning(format!("读不出桥接信息：{error}"))
        }
    })?;
    let record: BridgeRecord = serde_json::from_str(&raw)
        .map_err(|error| BridgeError::NotRunning(format!("桥接信息损坏：{error}")))?;
    let endpoint = BridgeEndpoint::from_record(record_path, &record.endpoint)
        .map_err(BridgeError::NotRunning)?;
    let rt = crate::runtime().map_err(BridgeError::Failed)?;
    rt.block_on(async move {
        let name = endpoint.name().map_err(BridgeError::Failed)?;
        let stream = match tokio::time::timeout(IO_TIMEOUT, Stream::connect(name)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return Err(BridgeError::NotRunning(format!(
                    "连不上运行中的 Solen：{error}"
                )));
            }
            Err(_) => {
                return Err(BridgeError::NotRunning(
                    "连接运行中的 Solen 超时".to_owned(),
                ));
            }
        };
        endpoint.check_peer(&stream).map_err(BridgeError::Failed)?;
        let envelope = AuthenticatedRequest {
            token: record.token,
            payload,
        };
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|error| BridgeError::Failed(format!("序列化请求失败：{error}")))?;
        if bytes.len() > MAX_BRIDGE_WIRE {
            return Err(BridgeError::Failed("请求消息超过 1 MiB 上限".to_owned()));
        }
        let exchange = async {
            let mut stream = &stream;
            let len = u32::try_from(bytes.len()).expect("长度不超过线缆上限");
            stream.write_u32_le(len).await?;
            stream.write_all(&bytes).await?;
            stream.flush().await?;
            let resp_len = stream.read_u32_le().await? as usize;
            if resp_len == 0 || resp_len > MAX_BRIDGE_WIRE {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("主程序响应长度非法：{resp_len}"),
                ));
            }
            let mut buf = vec![0u8; resp_len];
            stream.read_exact(&mut buf).await?;
            Ok(buf)
        };
        let raw_reply = tokio::time::timeout(IO_TIMEOUT + HANDLE_TIMEOUT, exchange)
            .await
            .map_err(|_| BridgeError::Failed("等待 Solen 响应超时".to_owned()))?
            .map_err(|error| BridgeError::Failed(format!("与 Solen 通信失败：{error}")))?;
        serde_json::from_slice(&raw_reply)
            .map_err(|error| BridgeError::Failed(format!("解析 Solen 响应失败：{error}")))
    })
}

async fn accept_bridge_loop(
    endpoint: BridgeEndpoint,
    listener: Listener,
    expected_token: String,
    sender: mpsc::UnboundedSender<BridgeRequest>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let endpoint = std::sync::Arc::new(endpoint);
    let expected_token = std::sync::Arc::new(expected_token);
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_BRIDGE_CONNECTIONS,
    ));
    loop {
        tokio::select! {
            _ = &mut stop_rx => break,
            accepted = listener.accept() => {
                if sender.is_closed() {
                    break;
                }
                match accepted {
                    Ok(stream) => {
                        let Ok(permit) = permits.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let ep = endpoint.clone();
                        let tok = expected_token.clone();
                        let tx = sender.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = serve_bridge_connection(&ep, stream, &tok, &tx).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                }
            }
        }
    }
}

async fn serve_bridge_connection(
    endpoint: &BridgeEndpoint,
    stream: Stream,
    expected_token: &str,
    sender: &mpsc::UnboundedSender<BridgeRequest>,
) -> Result<(), String> {
    endpoint.check_peer(&stream)?;
    let (mut reader, mut writer) = tokio::io::split(stream);
    serve_framed_connection(&mut reader, &mut writer, expected_token, false, sender).await
}

#[cfg(target_os = "macos")]
async fn accept_loopback_loop(
    listener: tokio::net::TcpListener,
    expected_token: String,
    sender: mpsc::UnboundedSender<BridgeRequest>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let expected_token = std::sync::Arc::new(expected_token);
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_BRIDGE_CONNECTIONS,
    ));
    loop {
        tokio::select! {
            _ = &mut stop_rx => break,
            accepted = listener.accept() => {
                if sender.is_closed() {
                    break;
                }
                match accepted {
                    Ok((stream, addr)) => {
                        if !addr.ip().is_loopback() {
                            continue;
                        }
                        let Ok(permit) = permits.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let tok = expected_token.clone();
                        let tx = sender.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let (mut reader, mut writer) = stream.into_split();
                            let _ = serve_framed_connection(
                                &mut reader,
                                &mut writer,
                                &tok,
                                true,
                                &tx,
                            )
                            .await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                }
            }
        }
    }
}

async fn serve_framed_connection<R, W>(
    reader: &mut R,
    writer: &mut W,
    expected_token: &str,
    via_loopback: bool,
    sender: &mpsc::UnboundedSender<BridgeRequest>,
) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let read_req = async {
        let len = reader.read_u32_le().await? as usize;
        if len == 0 || len > MAX_BRIDGE_WIRE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "请求长度超出范围",
            ));
        }
        // 严禁按未鉴权对端声明的 len 一次预分配 1 MiB，改为增量读取并校验实际收满 len 字节
        let mut buf = Vec::with_capacity(len.min(INITIAL_FRAME_CAPACITY));
        reader.take(len as u64).read_to_end(&mut buf).await?;
        if buf.len() != len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "请求帧不完整",
            ));
        }
        Ok(buf)
    };
    let raw = tokio::time::timeout(IO_TIMEOUT, read_req)
        .await
        .map_err(|_| "读取请求超时".to_owned())?
        .map_err(|e| format!("读取请求失败：{e}"))?;
    let auth: AuthenticatedRequest =
        serde_json::from_slice(&raw).map_err(|e| format!("请求不是合法 JSON：{e}"))?;
    if !constant_time_eq(auth.token.as_bytes(), expected_token.as_bytes()) {
        return Err("桥接令牌校验失败".to_owned());
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    if sender
        .send(BridgeRequest {
            payload: auth.payload,
            via_loopback,
            reply: reply_tx,
        })
        .is_err()
    {
        return Ok(());
    }
    let response = match tokio::time::timeout(HANDLE_TIMEOUT, reply_rx).await {
        Ok(Ok(value)) => value,
        Ok(Err(_)) | Err(_) => serde_json::json!({
            "ok": false,
            "accepted": false,
            "code": "timeout",
            "message": "Solen did not respond in time"
        }),
    };
    let encoded = serde_json::to_vec(&response).map_err(|e| format!("编码响应失败：{e}"))?;
    if encoded.len() > MAX_BRIDGE_WIRE {
        return Err("响应超过上限".to_owned());
    }
    let write_resp = async {
        let len = u32::try_from(encoded.len()).expect("响应长度不超过线缆上限");
        writer.write_u32_le(len).await?;
        writer.write_all(&encoded).await?;
        writer.flush().await
    };
    tokio::time::timeout(IO_TIMEOUT, write_resp)
        .await
        .map_err(|_| "回写响应超时".to_owned())?
        .map_err(|e| format!("回写响应失败：{e}"))
}

fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("生成桥接随机令牌失败：{error}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_record(
    record_path: &Path,
    endpoint: &Path,
    token: &str,
    loopback_port: Option<u16>,
) -> Result<(), String> {
    let endpoint_str = endpoint
        .to_str()
        .ok_or_else(|| format!("桥接地址 {} 不是 UTF-8", endpoint.display()))?;
    let record = BridgeRecord {
        endpoint: endpoint_str.to_owned(),
        token: token.to_owned(),
        pid: std::process::id(),
        loopback_port,
    };
    let bytes =
        serde_json::to_vec(&record).map_err(|error| format!("序列化桥接记录失败：{error}"))?;
    let mut temp = record_path.as_os_str().to_owned();
    temp.push(format!(".{}.new", std::process::id()));
    let temp = PathBuf::from(temp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temp).and_then(|mut file| {
        std::io::Write::write_all(&mut file, &bytes)?;
        file.sync_all()
    });
    written
        .and_then(|()| solen_sandbox::restrict_path_to_current_user(&temp))
        .and_then(|()| std::fs::rename(&temp, record_path))
        .map_err(|error| format!("写不下桥接记录 {}：{error}", record_path.display()))
}

struct BridgeEndpoint {
    path: PathBuf,
    #[cfg(unix)]
    owner: u32,
}

impl BridgeEndpoint {
    fn new(record_path: &Path) -> Result<BridgeEndpoint, String> {
        let key = crate::fnv1a(record_path.as_os_str().as_encoded_bytes());
        #[cfg(unix)]
        {
            let owner = dir_owner(record_path)?;
            Ok(BridgeEndpoint {
                path: crate::private_dir(owner)?.join(format!("br-{key:016x}.sock")),
                owner,
            })
        }
        #[cfg(windows)]
        {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random).map_err(|error| format!("取不到随机数：{error}"))?;
            let name: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            Ok(BridgeEndpoint {
                path: PathBuf::from(format!(r"\\.\pipe\solen-br-{key:016x}-{name}")),
            })
        }
    }

    fn from_record(record_path: &Path, endpoint: &str) -> Result<BridgeEndpoint, String> {
        #[cfg(unix)]
        let owner = dir_owner(record_path)?;
        #[cfg(windows)]
        let _ = record_path;
        Ok(BridgeEndpoint {
            path: PathBuf::from(endpoint),
            #[cfg(unix)]
            owner,
        })
    }

    fn name(&self) -> Result<Name<'_>, String> {
        self.path
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .map_err(|error| format!("桥接地址 {} 不能用：{error}", self.path.display()))
    }

    fn listen(&self) -> Result<Listener, String> {
        let options = ListenerOptions::new()
            .name(self.name()?)
            .try_overwrite(true);
        #[cfg(windows)]
        let options = {
            use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
            use interprocess::os::windows::security_descriptor::SecurityDescriptor;
            let descriptor = SecurityDescriptor::deserialize(widestring::u16cstr!(
                "D:P(A;;GA;;;OW)(A;;GA;;;SY)"
            ))
            .map_err(|error| format!("写不出桥接管道权限：{error}"))?;
            options.security_descriptor(descriptor)
        };
        options
            .create_tokio()
            .map_err(|error| format!("建不起浏览器桥接监听 {}：{error}", self.path.display()))
    }

    fn check_peer(&self, stream: &Stream) -> Result<(), String> {
        #[cfg(unix)]
        {
            let peer = stream
                .peer_creds()
                .map_err(|error| format!("读不出对端用户：{error}"))?
                .euid();
            if peer != Some(self.owner) {
                return Err(format!(
                    "对端用户 ({peer:?}) 与数据目录属主 ({}) 不一致",
                    self.owner
                ));
            }
        }
        #[cfg(windows)]
        let _ = stream;
        Ok(())
    }
}

#[cfg(unix)]
fn dir_owner(record_path: &Path) -> Result<u32, String> {
    use std::os::unix::fs::MetadataExt as _;
    let target = if record_path.exists() {
        record_path
    } else {
        record_path.parent().unwrap_or(record_path)
    };
    std::fs::metadata(target)
        .map(|meta| meta.uid())
        .map_err(|error| format!("读不出桥接目录属主 {}：{error}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_record(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "solen-bridge-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("browser-bridge.json")
    }

    #[test]
    fn bridge_roundtrip_and_token_rejection() {
        let record = temp_record("roundtrip");
        let (mut rx, listener) = listen_bridge(&record).unwrap();

        let server = std::thread::spawn(move || {
            let rt = crate::runtime().unwrap();
            rt.block_on(async move {
                if let Some(req) = rx.recv().await {
                    let typ = req.payload["type"].as_str().unwrap_or("").to_owned();
                    req.respond(serde_json::json!({ "ok": true, "echo": typ }));
                }
            });
        });

        let reply = call_bridge(&record, serde_json::json!({ "type": "hello" })).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["echo"], "hello");

        // 篡改令牌后应被拒绝
        let mut bad: BridgeRecord =
            serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
        bad.token = "0".repeat(64);
        std::fs::write(&record, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(call_bridge(&record, serde_json::json!({ "type": "hello" })).is_err());

        drop(listener);
        server.join().unwrap();
        assert!(!record.exists());
        assert!(matches!(
            call_bridge(&record, serde_json::json!({ "type": "hello" })),
            Err(BridgeError::NotRunning(_))
        ));
        let _ = std::fs::remove_dir_all(record.parent().unwrap());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_loopback_bridge_roundtrip_and_token_rejection() {
        use std::io::{Read as _, Write as _};

        let record = temp_record("macos-loopback");
        let (mut rx, listener) = listen_bridge(&record).unwrap();
        let parsed: BridgeRecord =
            serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
        let port = parsed
            .loopback_port
            .expect("macOS 桥接记录应写入 loopbackPort");
        assert!(port > 0);

        let server = std::thread::spawn(move || {
            let rt = crate::runtime().unwrap();
            rt.block_on(async move {
                if let Some(req) = rx.recv().await {
                    assert!(req.via_loopback);
                    let typ = req.payload["type"].as_str().unwrap_or("").to_owned();
                    req.respond(serde_json::json!({ "ok": true, "echo": typ }));
                }
            });
        });

        let send_frame = |token: &str,
                          payload: serde_json::Value|
         -> std::io::Result<serde_json::Value> {
            let mut stream = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            stream.set_write_timeout(Some(Duration::from_secs(3)))?;
            let body = serde_json::to_vec(&AuthenticatedRequest {
                token: token.to_owned(),
                payload,
            })
            .unwrap();
            let len = u32::try_from(body.len()).unwrap();
            stream.write_all(&len.to_le_bytes())?;
            stream.write_all(&body)?;
            stream.flush()?;
            let mut header = [0u8; 4];
            stream.read_exact(&mut header)?;
            let resp_len = u32::from_le_bytes(header) as usize;
            let mut buf = vec![0u8; resp_len];
            stream.read_exact(&mut buf)?;
            Ok(serde_json::from_slice(&buf).unwrap())
        };

        // 错误 token 必须被立即断开拒绝
        assert!(send_frame(&"0".repeat(64), serde_json::json!({ "type": "hello" })).is_err());

        // 正确 token 往返成功
        let reply = send_frame(&parsed.token, serde_json::json!({ "type": "hello" })).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["echo"], "hello");

        drop(listener);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(record.parent().unwrap());
    }
}
