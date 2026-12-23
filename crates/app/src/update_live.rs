//! 桌面端零轮询只读休眠 WebSocket 更新广播订阅客户端。
//!
//! - 仅在主窗口前台可见且更新策略非 `Manual` 时由上层创建；释放 [`UpdateSubscription`] 即立刻断连。
//! - 匿名只读：不发送任何设备 ID、账号、Cookie 或遥测标识；空闲期间每 4 分钟发送轻量文本 `"ping"`
//!   （由 Cloudflare WebSocket Hibernation 边缘层直接回 `"pong"`，零 DO 计算时长唤醒）。
//! - 断网或服务端关闭后严格采用指数退避 + 随机抖动重连（5s → 300s 上限），绝不紧循环高频重试。

use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use hs_m3u8_core::{Proxy, Url};
use rustls_platform_verifier::ConfigVerifierExt as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::task::AbortOnDropHandle;

use crate::update::{Release, UpdateFeed, Version, release_of_live_frame};

/// 初始重连退避时长。
const INITIAL_BACKOFF: Duration = Duration::from_secs(5);
/// 最大重连退避时长（5 分钟）。
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// 连接稳定维持超过该时长后重置退避计数。
const STABLE_SESSION: Duration = Duration::from_secs(60);
/// 握手与代理建连超时。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 休眠保活心跳间隔（4 分钟，低于常见 NAT 5 分钟回收阈值；边缘层零唤醒回复 pong）。
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(240);
/// 等待心跳回复的超时窗口。
const PONG_TIMEOUT: Duration = Duration::from_secs(20);
/// 单条广播帧字节上限（与 `RELEASE_LIMIT` 对齐，防止恶意巨帧消耗内存）。
const MAX_FRAME_BYTES: usize = 256 * 1024;
/// 代理 CONNECT 响应头上限。
const MAX_PROXY_REPLY: usize = 16 * 1024;

/// 实时更新广播订阅收到的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveUpdateEvent {
    /// 收到经过严格解析与防降级检查的最新正式版快照；`None` 表示当前版本已是最新或更高。
    Snapshot(Option<Release>),
}

/// 前台只读 WebSocket 订阅句柄：释放即自动取消后台任务并关闭连接。
pub struct UpdateSubscription {
    pub events: mpsc::UnboundedReceiver<LiveUpdateEvent>,
    _task: AbortOnDropHandle<()>,
}

/// 启动只读 WebSocket 实时更新订阅后台循环。
pub(crate) fn spawn(
    runtime: &tokio::runtime::Handle,
    feed: UpdateFeed,
    proxy: Proxy,
    current: Version,
) -> Option<UpdateSubscription> {
    let ws_url = feed.live_ws.clone()?;
    let (tx, rx) = mpsc::unbounded_channel();
    let mirror_base = feed.mirror_dl_base.clone();
    let handle = runtime.spawn(async move {
        run_loop(ws_url, mirror_base, proxy, current, tx).await;
    });
    Some(UpdateSubscription {
        events: rx,
        _task: AbortOnDropHandle::new(handle),
    })
}

/// 计算带 `±20%` 随机抖动的下一次退避时长（毫秒级精度）。
pub(crate) fn jittered_backoff(base: Duration) -> Duration {
    let mut rand_bytes = [0u8; 4];
    let fraction = if getrandom::fill(&mut rand_bytes).is_ok() {
        let val = u32::from_le_bytes(rand_bytes);
        // 映射到 [0.80, 1.20]
        0.80 + (f64::from(val) / f64::from(u32::MAX)) * 0.40
    } else {
        1.0
    };
    let ms = (base.as_secs_f64() * 1000.0 * fraction).max(1000.0);
    Duration::from_millis(ms as u64)
}

async fn run_loop(
    ws_url: Url,
    mirror_base: Option<Url>,
    proxy: Proxy,
    current: Version,
    tx: mpsc::UnboundedSender<LiveUpdateEvent>,
) {
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if tx.is_closed() {
            return;
        }
        let started = Instant::now();
        let outcome = run_once(&ws_url, mirror_base.as_ref(), &proxy, current, &tx).await;
        if tx.is_closed() {
            return;
        }
        if outcome.connected && started.elapsed() >= STABLE_SESSION {
            backoff = INITIAL_BACKOFF;
        }
        let sleep_for = jittered_backoff(backoff);
        backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = tx.closed() => return,
        }
    }
}

struct SessionOutcome {
    connected: bool,
}

async fn run_once(
    ws_url: &Url,
    mirror_base: Option<&Url>,
    proxy: &Proxy,
    current: Version,
    tx: &mpsc::UnboundedSender<LiveUpdateEvent>,
) -> SessionOutcome {
    let Ok(Ok(stream)) = tokio::time::timeout(CONNECT_TIMEOUT, open_stream(ws_url, proxy)).await
    else {
        return SessionOutcome { connected: false };
    };

    let Ok(mut req) = ws_url.as_str().into_client_request() else {
        return SessionOutcome { connected: false };
    };
    if let Ok(ua) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str("Solen") {
        req.headers_mut()
            .insert(tokio_tungstenite::tungstenite::http::header::USER_AGENT, ua);
    }

    let Ok(Ok((mut ws, _))) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::client_async(req, stream),
    )
    .await
    else {
        return SessionOutcome { connected: false };
    };

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 跳过第 0 次立即触发，首次心跳在 HEARTBEAT_INTERVAL 后发出
    heartbeat.tick().await;
    let mut awaiting_pong_since: Option<Instant> = None;

    loop {
        let pong_deadline = awaiting_pong_since.map(|since| since + PONG_TIMEOUT);
        tokio::select! {
            _ = tx.closed() => {
                let _ = ws.close(None).await;
                break;
            }
            _ = heartbeat.tick() => {
                if awaiting_pong_since.is_some() {
                    break;
                }
                if ws.send(Message::Text("ping".into())).await.is_err() {
                    break;
                }
                awaiting_pong_since = Some(Instant::now());
            }
            _ = async {
                match pong_deadline {
                    Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                // 心跳超时：判定连接已僵死，退出走退避重连
                let _ = ws.close(None).await;
                break;
            }
            next = ws.next() => {
                match next {
                    Some(Ok(Message::Text(text))) => {
                        awaiting_pong_since = None;
                        let s: &str = text.as_ref();
                        if s == "pong" {
                            continue;
                        }
                        if s.len() > MAX_FRAME_BYTES {
                            break;
                        }
                        if let Ok(release) = release_of_live_frame(s.as_bytes(), current, mirror_base)
                            && tx.send(LiveUpdateEvent::Snapshot(release)).is_err()
                        {
                            let _ = ws.close(None).await;
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        awaiting_pong_since = None;
                        if ws.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong_since = None;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                    Some(Ok(Message::Binary(_) | Message::Frame(_))) => {}
                }
            }
        }
    }

    SessionOutcome { connected: true }
}

/// 统一承载明文 TCP（本地测试 `ws://`）与 TLS 流（生产 `wss://`）。
enum WsTransport {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for WsTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WsTransport::Plain(s) => Pin::new(s).poll_read(cx, buf),
            WsTransport::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WsTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            WsTransport::Plain(s) => Pin::new(s).poll_write(cx, buf),
            WsTransport::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WsTransport::Plain(s) => Pin::new(s).poll_flush(cx),
            WsTransport::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WsTransport::Plain(s) => Pin::new(s).poll_shutdown(cx),
            WsTransport::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            rustls::ClientConfig::with_platform_verifier()
                .map(Arc::new)
                .map_err(|error| format!("TLS 配置初始化失败：{error}"))
        })
        .clone()
}

fn resolve_http_proxy(ws_url: &Url, proxy: &Proxy) -> Option<Url> {
    match proxy {
        Proxy::Direct => None,
        Proxy::Url(url) if matches!(url.scheme(), "http" | "https") => Some(url.clone()),
        Proxy::Url(_) => None,
        Proxy::System => {
            // 仅将 ws/wss 映射为 http/https 供系统代理规则匹配
            let mut probe = ws_url.clone();
            let mapped = if ws_url.scheme() == "wss" {
                "https"
            } else {
                "http"
            };
            let _ = probe.set_scheme(mapped);
            let env_keys = if mapped == "https" {
                ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
            } else {
                ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
            };
            for key in env_keys {
                if let Ok(raw) = std::env::var(key)
                    && let Ok(parsed) = Url::parse(raw.trim())
                    && matches!(parsed.scheme(), "http" | "https")
                {
                    return Some(parsed);
                }
            }
            None
        }
    }
}

async fn open_stream(ws_url: &Url, proxy: &Proxy) -> Result<WsTransport, String> {
    let host = ws_url
        .host_str()
        .ok_or_else(|| "WebSocket 地址缺少主机名".to_owned())?;
    let is_tls = match ws_url.scheme() {
        "wss" => true,
        "ws" => false,
        other => return Err(format!("不支持的 WebSocket 协议：{other}")),
    };
    let port = ws_url
        .port_or_known_default()
        .unwrap_or(if is_tls { 443 } else { 80 });

    let tcp = if let Some(proxy_url) = resolve_http_proxy(ws_url, proxy)
        && proxy_url.scheme() == "http"
    {
        connect_via_http_proxy(&proxy_url, host, port).await?
    } else {
        TcpStream::connect((host, port))
            .await
            .map_err(|error| format!("连接 {host}:{port} 失败：{error}"))?
    };

    if !is_tls {
        return Ok(WsTransport::Plain(tcp));
    }

    let config = tls_config()?;
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| format!("无效的 TLS 主机名：{host}"))?;
    let tls = tokio_rustls::TlsConnector::from(config)
        .connect(server_name, tcp)
        .await
        .map_err(|error| format!("TLS 握手失败：{error}"))?;
    Ok(WsTransport::Tls(Box::new(tls)))
}

async fn connect_via_http_proxy(
    proxy_url: &Url,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| "代理地址缺少主机名".to_owned())?;
    let proxy_port = proxy_url.port_or_known_default().unwrap_or(8080);
    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(|error| format!("连接代理失败：{error}"))?;

    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy_url.username().is_empty() || proxy_url.password().is_some() {
        let user = percent_encoding::percent_decode_str(proxy_url.username()).decode_utf8_lossy();
        let pass = proxy_url
            .password()
            .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy())
            .unwrap_or_default();
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| format!("发送 CONNECT 请求失败：{error}"))?;

    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while !reply.ends_with(b"\r\n\r\n") {
        if reply.len() >= MAX_PROXY_REPLY {
            return Err("代理 CONNECT 响应头过长".to_owned());
        }
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|error| format!("读取代理 CONNECT 响应失败：{error}"))?;
        reply.push(byte[0]);
    }
    let first_line = String::from_utf8_lossy(&reply);
    let status = first_line
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    match status {
        Some(code) if (200..300).contains(&code) => Ok(stream),
        Some(code) => Err(format!("代理 CONNECT 拒绝请求（HTTP {code}）")),
        None => Err("代理 CONNECT 响应格式无法识别".to_owned()),
    }
}
