//! 监听、连接数与告诉外部程序怎么连的文件。

use std::fmt::Write as _;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use serde_json::json;
use solen_app::Handle;
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::Host;
use crate::session::{self, Context, DRAIN_TIMEOUT};

/// 一条消息最多多少字节。
const MAX_MESSAGE: usize = 1 << 20;
/// 通过了鉴权的连接最多多少个。
const MAX_CONNECTIONS: u32 = 8;
/// 还没通过鉴权的连接最多多少个，含还没发完请求头的；到了就先不接受新的。另算：没有令牌的程序占不了通过了鉴权的名额。
const MAX_ARRIVING: usize = 32;
/// 连上后多久之内要升级成 WebSocket。
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Options {
    /// 为 0 时由系统分配
    pub port: u16,
    /// 见 [`new_token`]
    pub token: String,
    /// 没给保存目录、设置里也没有时存到哪（绝对路径）
    pub folder: PathBuf,
    /// 运行期间端口、令牌与进程号写在这个文件里，仅本人可读写
    pub file: PathBuf,
}

/// 没能开始监听。
#[derive(Debug)]
pub enum StartError {
    /// 端口用不了（多为被别的程序占用）
    Port {
        port: u16,
        cause: std::io::Error,
    },
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Port { port, cause } => write!(f, "端口 {port} 无法使用：{cause}"),
            StartError::Other(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for StartError {}

/// 在监听的控制协议；释放即停下：各连接发完已有的消息（最多约一秒）后断开，端口随即可再用，文件删掉。
pub struct Server {
    /// 停下时取走
    runtime: Option<Runtime>,
    port: u16,
    file: PathBuf,
    connected: watch::Receiver<usize>,
    stop: watch::Sender<bool>,
    slots: Arc<Semaphore>,
}

/// 一个还没通过鉴权的连接。
#[derive(Clone)]
struct Arriving {
    context: Arc<Context>,
    stopped: watch::Receiver<bool>,
    /// 在 [`MAX_ARRIVING`] 里占的一个，都释放了才让出
    place: Arc<OwnedSemaphorePermit>,
}

impl Server {
    /// 开始监听并写好文件。不能在 tokio 运行时里调。
    pub fn start(
        handle: Handle,
        host: Arc<dyn Host>,
        options: Options,
    ) -> Result<Server, StartError> {
        let Options {
            port,
            token,
            folder,
            file,
        } = options;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .map_err(|cause| StartError::Port { port, cause })?;
        let other =
            |what: &str, cause: std::io::Error| StartError::Other(format!("{what}：{cause}"));
        listener
            .set_nonblocking(true)
            .map_err(|cause| other("无法监听端口", cause))?;
        let port = listener
            .local_addr()
            .map_err(|cause| other("无法读取监听的端口", cause))?
            .port();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("control")
            .enable_all()
            .build()
            .map_err(|cause| other("无法启动控制协议", cause))?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener)
                .map_err(|cause| other("无法监听端口", cause))?
        };
        record(&file, port, &token)
            .map_err(|cause| other(&format!("无法写入 {}", file.display()), cause))?;
        let (stop, stopped) = watch::channel(false);
        let (count, connected) = watch::channel(0);
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS as usize));
        let data_dir = file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let context = Arc::new(Context {
            handle,
            host,
            token,
            folder,
            data_dir,
            slots: slots.clone(),
            connected: count,
        });
        runtime.spawn(accept(listener, context, stopped));
        Ok(Server {
            runtime: Some(runtime),
            port,
            file,
            connected,
            stop,
            slots,
        })
    }

    /// 在监听的端口。
    pub fn port(&self) -> u16 {
        self.port
    }

    /// 通过了鉴权的连接数，随时更新。
    pub fn connected(&self) -> watch::Receiver<usize> {
        self.connected.clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let runtime = self.runtime.take().expect("只在释放时取走");
        self.stop.send_replace(true);
        runtime.block_on(async {
            // 取到全部名额时各连接都已结束；等不到的随运行时停掉
            let _ended =
                tokio::time::timeout(DRAIN_TIMEOUT * 2, self.slots.acquire_many(MAX_CONNECTIONS))
                    .await;
        });
        runtime.shutdown_timeout(DRAIN_TIMEOUT);
        // 留下的在下次启动时删（见 `forget`），里面的端口那时已连不上
        let _removed = forget(&self.file);
    }
}

async fn accept(
    listener: tokio::net::TcpListener,
    context: Arc<Context>,
    stopped: watch::Receiver<bool>,
) {
    let places = Arc::new(Semaphore::new(MAX_ARRIVING));
    loop {
        let place = places.clone().acquire_owned().await;
        let place = Arc::new(place.expect("这个信号量不关闭"));
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(
                    stream,
                    Arriving {
                        context: context.clone(),
                        stopped: stopped.clone(),
                        place,
                    },
                ));
            }
            // 对方已断开，或应用打开的文件到了上限：等一下再接受
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// 在一个连接上答复 HTTP 请求，直到它升级成 WebSocket、断开或到时。
async fn serve(stream: TcpStream, arriving: Arriving) {
    let router = Router::new()
        .route("/v1", get(upgrade))
        .with_state(arriving);
    let connection = http1::Builder::new()
        // 整个过程另有时限
        .header_read_timeout(None)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
        .with_upgrades();
    // 出错的、到时的随连接释放断开
    let _ended = tokio::time::timeout(UPGRADE_TIMEOUT, connection).await;
}

async fn upgrade(
    State(arriving): State<Arriving>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    // 浏览器里的网页发起的都带它；本机的程序不带
    if headers.contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "不接受网页发起的连接").into_response();
    }
    upgrade
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(async move |socket| {
            let Arriving {
                context,
                stopped,
                place,
            } = arriving;
            session::run(socket, context, stopped, place).await;
        })
}

/// 把怎么连写进 `file`：先写到旁边的临时文件再改名，读的一方不会读到写了一半的。
pub(crate) fn record(file: &Path, port: u16, token: &str) -> std::io::Result<()> {
    let text = json!({ "port": port, "token": token, "pid": std::process::id() }).to_string();
    let temporary = file.with_extension("json.new");
    // 上次写到一半留下的，权限可能不对
    forget(&temporary)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&temporary)?, text.as_bytes())?;
    solen_sandbox::restrict_path_to_current_user(&temporary)?;
    std::fs::rename(&temporary, file)
}

/// 删掉 [`Options::file`]；本来就没有时也算成功。应用启动时调一次：上次异常退出会留下它。
pub fn forget(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// 新的令牌：32 个随机字节的十六进制。取不到随机数时为原因。
pub fn new_token() -> Result<String, String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("无法取得随机数：{error}"))?;
    Ok(bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").expect("写进 String 不会失败");
        text
    }))
}
