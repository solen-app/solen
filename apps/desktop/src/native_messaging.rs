//! 浏览器 Native Messaging 宿主模式与主实例桥接处理。
//!
//! 两种运行角色共用同一个 `solen` 二进制，无需第二个可执行文件：
//! 1. **轻量 stdio 桥接模式**（由 Chrome / Edge / Firefox 直接按清单 `"path"` 拉起）：
//!    在 `main()` 最开头通过 `argv` 识别，不初始化 GPUI / wgpu / 托盘，仅以 4 字节本机字节序长度前缀
//!    JSON 帧读写 `stdin`/`stdout`，严禁向 `stdout` 打印任何日志，将请求通过本机鉴权 IPC 通道转发给
//!    运行中的 Solen 主实例（主实例未运行时明确回复 `appRunning: false`，保证浏览器不取消自身下载）。
//! 2. **主实例桥接服务**（在桌面应用启动时安装）：
//!    监听 `<data_dir>/browser-bridge.json` 对应的本机安全通道，按安装来源注册 Native Messaging 清单，
//!    处理扩展发来的握手、规则同步与单条下载交接。

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use gpui_kit::{App, AppContext as _, Entity, Global, Subscription, Task};
use serde_json::{Value, json};
use solen_app::{
    BatchDraft, BatchEntryInput, BatchMediaKind, BatchParsedInput, BatchSource, BatchUnusable,
    BrowserKind, BrowserSettings, BrowserSubmission, ExtensionCookieResult, FIREFOX_EXTENSION_ID,
    Handle, MIN_EXTENSION_VERSION,
};
use solen_instance::{BridgeError, BridgeListener, BridgeRequest, MAX_BRIDGE_MESSAGE};

use crate::tasks::Tasks;

/// 浏览器拉起 Native Messaging 宿主时识别出的调用来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeCaller {
    /// Chrome / Edge 传入 `chrome-extension://<32位id>/`
    Chromium { origin: String },
    /// Firefox 传入 `<manifest.json> browser-extension@solenapp.org`
    Firefox { manifest_path: String },
    /// 测试或排查用显式标志（绝不写入 Native Messaging 清单 `"path"`）
    Explicit,
}

/// 在 `main()` 最开头识别当前进程是否由浏览器 Native Messaging 拉起。
///
/// 匹配规则遵循 Chrome / Edge / Firefox 官方规范：
/// - Chromium：任一参数形如 `chrome-extension://<32位a-p>/`（兼容 Windows 附带的 `--parent-window=...`）；
/// - Firefox：包含以 `.json` 结尾的清单路径参数与 `browser-extension@solenapp.org` 扩展 ID 参数；
/// - 显式调试：`--native-messaging`（不进注册清单）。
pub fn detect_invocation(args: &[OsString]) -> Option<NativeCaller> {
    let strings: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if strings.iter().any(|s| s == "--native-messaging") {
        return Some(NativeCaller::Explicit);
    }
    if let Some(origin) = strings.iter().find(|s| is_chromium_origin(s)) {
        return Some(NativeCaller::Chromium {
            origin: origin.clone(),
        });
    }
    let has_firefox_id = strings.iter().any(|s| s == FIREFOX_EXTENSION_ID);
    if has_firefox_id
        && let Some(manifest_path) = strings
            .iter()
            .find(|s| s.to_ascii_lowercase().ends_with(".json"))
    {
        return Some(NativeCaller::Firefox {
            manifest_path: manifest_path.clone(),
        });
    }
    None
}

fn is_chromium_origin(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix("chrome-extension://") else {
        return false;
    };
    let id = rest.strip_suffix('/').unwrap_or(rest);
    solen_app::browser::is_valid_chromium_extension_id(id)
}

/// 宿主支持的 Native Messaging 协议版本（v2 支持 `site_cookies` 按站点授权查询）。
const NATIVE_PROTOCOL_VERSION: u32 = 2;

/// 宿主对外宣告的稳定能力集合（暂不宣告 `stream_manifest`，由后续版本按需开启）。
const HOST_CAPABILITIES: &[&str] = &[
    "choose_video",
    "site_cookies",
    "scoped_cookies",
    "cookie_push",
];

/// 单次 `hello`/`ping` 内联 `query_site_cookies` 反查等待扩展回传的超时上限（须小于扩展 3s 请求超时）。
const INLINE_COOKIE_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(850);
const INLINE_COOKIE_TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_millis(1800);
/// `poll_host_queries` 单轮长轮询上限（须小于 `solen_instance` 10s 处理超时，且在主实例退出时立即唤醒退出）。
const POLL_HOST_QUERIES_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// 浏览器关闭管道或主实例退出后，空闲的宿主也退出，释放安装目录中的程序文件。
/// 严禁向 `stdout` 输出任何非协议帧字节。
pub fn run_stdio_bridge(caller: NativeCaller) -> i32 {
    let Ok(data_dir) = crate::resolve_data_dir() else {
        return 1;
    };
    let bridge_file = data_dir.browser_bridge();
    // 浏览器可长期不关闭标准输入。只有主线程转发和答复请求，等下一帧时才检查退出，
    // 避免提交了下载却来不及把结果发回浏览器。返回后入口直接退出进程，无需等待阻塞的读线程。
    let (sender, frames) = std::sync::mpsc::sync_channel(0);
    let stdin_closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stdin_closed_bg = std::sync::Arc::clone(&stdin_closed);
    let _input = std::thread::spawn(move || {
        let mut reader = io::BufReader::new(io::stdin().lock());
        loop {
            let frame = read_native_frame(&mut reader);
            let end = !matches!(frame, Ok(Some(_)));
            if end {
                stdin_closed_bg.store(true, std::sync::atomic::Ordering::Release);
            }
            if sender.send(frame).is_err() || end {
                break;
            }
        }
    });
    let stdout = io::stdout();
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut deferred = std::collections::VecDeque::new();
    // 主实例异常退出可能遗留握手文件。长连接空闲一分钟后释放，扩展有新请求时可重新连接。
    let mut idle_since = std::time::Instant::now();
    loop {
        use std::sync::mpsc::RecvTimeoutError;
        let message = if let Some(msg) = deferred.pop_front() {
            msg
        } else {
            match frames.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(Ok(Some(msg))) => msg,
                Ok(Ok(None)) => return 0,
                Err(RecvTimeoutError::Timeout) => match bridge_file.try_exists() {
                    Ok(true) if idle_since.elapsed() < std::time::Duration::from_secs(60) => {
                        continue;
                    }
                    Ok(_) => return 0,
                    Err(_) => return 1,
                },
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return 1,
            }
        };
        if message.get("type").and_then(Value::as_str) == Some("listen_host_queries") {
            return run_push_listener_loop(
                &bridge_file,
                &caller,
                &message,
                &mut writer,
                &frames,
                &stdin_closed,
            );
        }
        let mut forward = |msg: Value| forward_stdio_message(&bridge_file, &caller, msg);
        let mut recv_inline = |timeout: std::time::Duration| -> Option<Value> {
            match frames.recv_timeout(timeout) {
                Ok(Ok(Some(msg))) => Some(msg),
                _ => None,
            }
        };
        if process_bridge_exchange(
            message,
            &mut writer,
            &mut forward,
            &mut recv_inline,
            &mut deferred,
        )
        .is_err()
        {
            return 1;
        }
        idle_since = std::time::Instant::now();
    }
}

/// 扩展通过独立 `connectNative` 端口发起的持久化推送监听循环：
/// 主实例有新 Cookie 查询时毫秒级下发 `query_site_cookies` 并回传结果；主实例退出或管道断开时立即退出，不阻塞更新。
fn run_push_listener_loop<W: io::Write>(
    bridge_file: &Path,
    caller: &NativeCaller,
    handshake: &Value,
    writer: &mut W,
    frames: &std::sync::mpsc::Receiver<io::Result<Option<Value>>>,
    stdin_closed: &std::sync::atomic::AtomicBool,
) -> i32 {
    if !is_trusted_extension_caller(caller) {
        let _ = write_native_frame(
            writer,
            &json!({
                "type": "host_closing",
                "ok": false,
                "code": "invalid-caller",
                "appRunning": false,
            }),
        );
        return 0;
    }
    let poller_id = format!("stdio-{}", std::process::id());
    let browser = handshake.get("browser").cloned().unwrap_or(Value::Null);
    let ext_version = handshake
        .get("extensionVersion")
        .cloned()
        .unwrap_or(Value::Null);
    let proto_version = handshake
        .get("protocolVersion")
        .cloned()
        .unwrap_or(Value::Null);
    let capabilities = handshake
        .get("capabilities")
        .cloned()
        .unwrap_or(Value::Null);
    let mut seq: u64 = 0;

    let mut forward = |msg: Value| forward_stdio_message(bridge_file, caller, msg);
    let mut recv_reply = |timeout: std::time::Duration| -> Option<Value> {
        match frames.recv_timeout(timeout) {
            Ok(Ok(Some(msg))) => Some(msg),
            _ => None,
        }
    };

    loop {
        if stdin_closed.load(std::sync::atomic::Ordering::Acquire) {
            let _ = forward(json!({
                "type": "unregister_cookie_poller",
                "pollerId": poller_id,
            }));
            return 0;
        }
        // 排空滞留帧：遇到迟到或异步到达的 site_cookies_result 原样附加 pollerId 转发，绝不静默丢弃
        loop {
            match frames.try_recv() {
                Ok(Ok(Some(mut msg))) => {
                    if msg.get("type").and_then(Value::as_str) == Some("site_cookies_result") {
                        if let Some(obj) = msg.as_object_mut() {
                            obj.insert("pollerId".to_owned(), Value::String(poller_id.clone()));
                        }
                        let _ = forward(msg);
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let _ = forward(json!({
                        "type": "unregister_cookie_poller",
                        "pollerId": poller_id,
                    }));
                    return 0;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }

        let poll_req = json!({
            "type": "poll_host_queries",
            "pollerId": poller_id,
            "browser": browser,
            "extensionVersion": ext_version,
            "protocolVersion": proto_version,
            "capabilities": capabilities,
        });
        match run_push_poll_cycle(
            poll_req,
            &poller_id,
            &mut seq,
            writer,
            &mut forward,
            &mut recv_reply,
        ) {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(_) => {
                let _ = forward(json!({
                    "type": "unregister_cookie_poller",
                    "pollerId": poller_id,
                }));
                return 0;
            }
        }
    }
}

/// 执行单轮 `poll_host_queries` 推送循环：返回 `Ok(true)` 继续下一轮，`Ok(false)` 表示主实例已关闭须立即退出。
fn run_push_poll_cycle<W: io::Write>(
    poll_req: Value,
    poller_id: &str,
    seq: &mut u64,
    writer: &mut W,
    forward: &mut dyn FnMut(Value) -> Value,
    recv_reply: &mut dyn FnMut(std::time::Duration) -> Option<Value>,
) -> io::Result<bool> {
    let response = forward(poll_req);
    let app_running = response
        .get("appRunning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !app_running || !ok {
        let _ = write_native_frame(
            writer,
            &json!({
                "type": "host_closing",
                "appRunning": false,
            }),
        );
        return Ok(false);
    }
    let queries = response
        .get("queries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for query in queries {
        let Some(request_id) = query.get("requestId").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = query.get("url").and_then(Value::as_str) else {
            continue;
        };
        let source_url = query.get("sourceUrl").and_then(Value::as_str).unwrap_or("");
        *seq += 1;
        let frame = json!({
            "id": format!("host-push-{seq}"),
            "type": "query_site_cookies",
            "requestId": request_id,
            "url": url,
            "sourceUrl": source_url,
            "incognito": false,
        });
        write_native_frame(writer, &frame)?;
        // 在当前查询剩余超时窗口内循环读取回包：迟到的旧 requestId 顺手转发，继续等待匹配当前 request_id 的回包
        let deadline = std::time::Instant::now() + INLINE_COOKIE_QUERY_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(mut reply) = recv_reply(remaining) else {
                break;
            };
            if reply.get("type").and_then(Value::as_str) != Some("site_cookies_result") {
                continue;
            }
            let matches_current = reply
                .get("requestId")
                .and_then(Value::as_str)
                .is_some_and(|id| id == request_id);
            if let Some(obj) = reply.as_object_mut() {
                obj.insert("pollerId".to_owned(), Value::String(poller_id.to_owned()));
            }
            let _ = forward(reply);
            if matches_current {
                break;
            }
        }
    }
    Ok(true)
}

/// 处理单条来自扩展的 Native Messaging 请求帧：若主实例在 `hello`/`ping` 应答中附带 `_inlineCookieQueries`，
/// 先通过同一管道向扩展发出 `query_site_cookies` 并转发回传的 `site_cookies_result`，最后写出主应答帧。
fn process_bridge_exchange<W: io::Write>(
    message: Value,
    writer: &mut W,
    forward: &mut dyn FnMut(Value) -> Value,
    recv_inline: &mut dyn FnMut(std::time::Duration) -> Option<Value>,
    deferred: &mut std::collections::VecDeque<Value>,
) -> io::Result<()> {
    let mut response = forward(message);
    let inline_queries = response
        .as_object_mut()
        .and_then(|obj| obj.remove("_inlineCookieQueries"))
        .and_then(|val| val.as_array().cloned())
        .unwrap_or_default();

    let deadline = std::time::Instant::now() + INLINE_COOKIE_TOTAL_BUDGET;
    for (idx, query) in inline_queries.into_iter().enumerate() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining < std::time::Duration::from_millis(100) {
            break;
        }
        let Some(request_id) = query.get("requestId").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = query.get("url").and_then(Value::as_str) else {
            continue;
        };
        let source_url = query.get("sourceUrl").and_then(Value::as_str).unwrap_or("");
        let query_id = format!("host-cookie-{idx}");
        let frame = json!({
            "id": query_id,
            "type": "query_site_cookies",
            "requestId": request_id,
            "url": url,
            "sourceUrl": source_url,
            "incognito": false,
        });
        write_native_frame(writer, &frame)?;
        if let Some(reply) = recv_inline(remaining.min(INLINE_COOKIE_QUERY_TIMEOUT)) {
            if reply.get("type").and_then(Value::as_str) == Some("site_cookies_result") {
                let _ = forward(reply);
            } else {
                deferred.push_back(reply);
                break;
            }
        } else {
            break;
        }
    }
    write_native_frame(writer, &response)
}

/// 读取一条 Native Messaging 帧（4 字节本机字节序长度 + UTF-8 JSON）；EOF 时返回 `Ok(None)`。
pub fn read_native_frame<R: io::Read>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_ne_bytes(header) as usize;
    if len == 0 || len > MAX_BRIDGE_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Native Messaging 帧长度非法：{len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let value: Value = serde_json::from_slice(&buf)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

/// 写出一条 Native Messaging 帧（4 字节本机字节序长度 + UTF-8 JSON）。
pub fn write_native_frame<W: io::Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if bytes.len() > MAX_BRIDGE_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Native Messaging 响应超过 1 MiB 上限",
        ));
    }
    let len = u32::try_from(bytes.len()).expect("响应长度不超过 1 MiB");
    writer.write_all(&len.to_ne_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

fn is_trusted_extension_caller(caller: &NativeCaller) -> bool {
    match caller {
        NativeCaller::Chromium { origin } => {
            solen_app::browser::allowed_chromium_origins(&[]).contains(origin)
        }
        NativeCaller::Firefox { .. } => true,
        NativeCaller::Explicit => false,
    }
}

fn forward_stdio_message(bridge_file: &Path, caller: &NativeCaller, mut payload: Value) -> Value {
    let req_id = payload.get("id").cloned();
    let req_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let trusted = is_trusted_extension_caller(caller);
    if matches!(
        req_type.as_str(),
        "choose_video"
            | "site_cookies_result"
            | "listen_host_queries"
            | "poll_host_queries"
            | "unregister_cookie_poller"
    ) && !trusted
    {
        return json!({"id":req_id,"ok":false,"accepted":false,"code":"invalid-caller"});
    }
    // 附上宿主识别的调用方类型与来源可信标记供主实例核对
    if let Some(obj) = payload.as_object_mut() {
        let caller_hint = match caller {
            NativeCaller::Firefox { .. } => "firefox",
            NativeCaller::Chromium { .. } => "chromium",
            NativeCaller::Explicit => "explicit",
        };
        obj.insert("_caller".to_owned(), Value::String(caller_hint.to_owned()));
        obj.insert("_trustedExtension".to_owned(), Value::Bool(trusted));
    }
    let mut reply = match solen_instance::call_bridge(bridge_file, payload) {
        Ok(value) => value,
        Err(BridgeError::NotRunning(_)) => offline_reply(&req_type),
        Err(BridgeError::Failed(reason)) => json!({
            "ok": false,
            "accepted": false,
            "code": "bridge-error",
            "message": reason,
        }),
    };
    if let Some(id) = req_id
        && let Some(obj) = reply.as_object_mut()
    {
        obj.entry("id").or_insert(id);
    }
    reply
}

fn offline_reply(req_type: &str) -> Value {
    match req_type {
        "hello" | "ping" => json!({
            "ok": true,
            "connected": false,
            "appRunning": false,
            "hostVersion": env!("CARGO_PKG_VERSION"),
            "minExtensionVersion": MIN_EXTENSION_VERSION,
            "protocolVersion": NATIVE_PROTOCOL_VERSION,
            "capabilities": HOST_CAPABILITIES,
            "chooseVideo": true,
            "siteCookies": true,
            "scopedCookies": true,
            "cookiePush": true,
        }),
        "get_rules" => json!({
            "ok": true,
            "appRunning": false,
            "rules": null,
        }),
        "download" | "download_batch" => json!({
            "ok": false,
            "accepted": false,
            "appRunning": false,
            "code": "app-not-running",
            "message": "Solen is not running",
        }),
        _ => json!({
            "ok": false,
            "accepted": false,
            "appRunning": false,
            "code": "app-not-running",
            "message": "Solen is not running",
        }),
    }
}

/// 主实例中常驻的浏览器桥接服务（持有监听句柄直至应用退出）。
pub struct BrowserBridge {
    _listener: Option<BridgeListener>,
    _serve: Task<()>,
    _register: Task<()>,
    _closing: Subscription,
}

struct InstalledBridge {
    _bridge: Entity<BrowserBridge>,
}

impl Global for InstalledBridge {}

impl BrowserBridge {
    /// 便携版只检查注册状态，用户可以在设置中手动选择浏览器注册。
    pub fn install(tasks: Entity<Tasks>, bridge_file: PathBuf, data_dir: PathBuf, cx: &mut App) {
        let service = Handle::clone(tasks.read(cx).service());
        let installed = cx.new(|cx| {
            let (listener, serve_task) = match solen_instance::listen_bridge(&bridge_file) {
                Ok((mut requests, listener)) => {
                    let tasks_for_loop = tasks.clone();
                    let service_for_loop = Handle::clone(&service);
                    let serve = cx.spawn(async move |_, cx| {
                        while let Some(request) = requests.recv().await {
                            let tasks_handle = tasks_for_loop.clone();
                            let svc = Handle::clone(&service_for_loop);
                            cx.spawn(async move |cx| {
                                let folder = tasks_handle.read_with(cx, |t, _| t.folder().clone());
                                let action =
                                    handle_bridge_request(&svc, &folder, request, cx).await;
                                if let Some(ui_action) = action {
                                    tasks_handle.update(cx, |tasks, cx| {
                                        tasks.request_browser_ui(ui_action, cx);
                                    });
                                }
                            })
                            .detach();
                        }
                    });
                    (Some(listener), serve)
                }
                Err(reason) => {
                    let message = tr_format!(
                        "浏览器扩展桥接未能开启：{reason}",
                        "瀏覽器擴充功能橋接未能開啟：{reason}",
                        "Could not start browser extension bridge. {reason}"
                    );
                    tasks.update(cx, |tasks, cx| tasks.tell(message, cx));
                    (None, Task::ready(()))
                }
            };
            let reg_job = cx.background_executor().spawn(async move {
                let exe = std::env::current_exe()?;
                if cfg!(windows)
                    && matches!(
                        solen_app::detect_managed_by_in(exe.parent()),
                        Some(solen_app::ManagedBy::Portable | solen_app::ManagedBy::Unknown)
                    )
                {
                    service.refresh_browser_statuses(&exe, &data_dir);
                } else {
                    service.register_browser_hosts(&exe, &data_dir);
                }
                Ok::<_, io::Error>(())
            });
            let register = cx.spawn(async move |_, cx| {
                if let Err(error) = reg_job.await {
                    let message = tr_format!(
                        "无法检查浏览器扩展连接：{error}",
                        "無法檢查瀏覽器擴充功能連線：{error}",
                        "Cannot check browser connections. {error}"
                    );
                    tasks.update(cx, |tasks, cx| tasks.tell(message, cx));
                }
            });
            let closing = cx.on_app_quit(|this: &mut BrowserBridge, _| {
                this._listener = None;
                async {}
            });
            BrowserBridge {
                _listener: listener,
                _serve: serve_task,
                _register: register,
                _closing: closing,
            }
        });
        cx.set_global(InstalledBridge { _bridge: installed });
    }
}

/// 扩展请求主窗口执行的轻量 UI 动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserUiAction {
    Activate,
    OpenBrowserSettings,
    SelectBatch(solen_app::BatchId),
    SelectTask(solen_app::TaskId),
    /// 扩展在握手中捎带了已知更高的桌面端正式版本号（仅触发一次条件核验，不弹出主窗口）
    HintUpdateVersion(solen_app::Version),
}

#[derive(Debug, Clone, Copy)]
struct BridgeCaller {
    browser: Option<BrowserKind>,
    via_loopback: bool,
    trusted_extension: bool,
}

async fn handle_bridge_request(
    service: &Handle,
    default_folder: &Path,
    request: BridgeRequest,
    cx: &gpui_kit::AsyncApp,
) -> Option<BrowserUiAction> {
    let payload = request.payload.clone();
    let via_loopback = request.via_loopback;
    let req_id = payload.get("id").cloned();
    let req_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let browser = parse_request_browser(&payload, via_loopback);
    let ext_version = payload
        .get("extensionVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let trusted_extension = if via_loopback {
        // macOS 本机 127.0.0.1 + 0600 256-bit token 通道仅供内置沙盒 Safari App Extension 使用，
        // 严禁信任客户端在 payload 中自填的 `_trustedExtension` 标记。
        browser == Some(BrowserKind::Safari)
    } else {
        payload
            .get("_trustedExtension")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let caller = BridgeCaller {
        browser,
        via_loopback,
        trusted_extension,
    };
    let protocol_version = payload
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1);
    let ext_site_cookies = payload
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().any(|item| {
                item.as_str()
                    .is_some_and(|cap| cap.trim().eq_ignore_ascii_case("site_cookies"))
            })
        });
    let now = current_unix_secs();
    let recorded_site_cookies = if let (Some(kind), Some(version)) = (browser, ext_version.as_ref())
    {
        Some(service.record_browser_connection_with_capabilities(
            kind,
            version.clone(),
            protocol_version,
            ext_site_cookies,
            now,
        ))
    } else {
        None
    };
    let peer_supports_site_cookies = recorded_site_cookies.or(ext_site_cookies).unwrap_or(false);

    let (mut response, ui_action) = match req_type {
        "hello" | "ping" => match service.settings() {
            Ok(settings) => {
                let hinted_version = payload
                    .get("latestDesktopVersion")
                    .or_else(|| payload.get("latestAppVersion"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .map(|s| s.strip_prefix('v').unwrap_or(s))
                    .and_then(solen_app::Version::parse)
                    .filter(|&v| v > solen_app::Version::current())
                    .map(BrowserUiAction::HintUpdateVersion);
                let mut reply = json!({
                    "ok": true,
                    "connected": true,
                    "appRunning": true,
                    "hostVersion": env!("CARGO_PKG_VERSION"),
                    "minExtensionVersion": MIN_EXTENSION_VERSION,
                    "protocolVersion": NATIVE_PROTOCOL_VERSION,
                    "capabilities": HOST_CAPABILITIES,
                    "chooseVideo": true,
                    "siteCookies": true,
                    "scopedCookies": true,
                    "cookiePush": true,
                    "rules": rules_json(&settings.browser),
                });
                if trusted_extension && peer_supports_site_cookies {
                    let queries = service.take_inline_extension_cookie_queries();
                    if !queries.is_empty()
                        && let Some(obj) = reply.as_object_mut()
                    {
                        let list: Vec<Value> = queries
                            .into_iter()
                            .map(|q| {
                                json!({
                                    "requestId": q.request_id,
                                    "url": q.url.as_str(),
                                    "sourceUrl": q.source_url.as_ref().map_or("", |u| u.as_str()),
                                    "incognito": false,
                                })
                            })
                            .collect();
                        let field_name = if via_loopback {
                            "cookieRequests"
                        } else {
                            "_inlineCookieQueries"
                        };
                        obj.insert(field_name.to_owned(), Value::Array(list));
                    }
                }
                (reply, hinted_version)
            }
            Err(error) => (
                json!({
                    "ok": false,
                    "appRunning": true,
                    "code": "settings-error",
                    "message": error.to_string(),
                }),
                None,
            ),
        },
        "poll_host_queries" => {
            if !trusted_extension || via_loopback {
                (
                    json!({
                        "ok": false,
                        "appRunning": true,
                        "code": "invalid-caller",
                    }),
                    None,
                )
            } else {
                let poller_id = payload
                    .get("pollerId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                let handle =
                    service.poll_extension_cookie_queries(poller_id, POLL_HOST_QUERIES_WAIT);
                let polled = cx.background_executor().spawn(handle).await;
                match polled {
                    Ok(Some(queries)) => {
                        let list: Vec<Value> = queries
                            .into_iter()
                            .map(|q| {
                                json!({
                                    "requestId": q.request_id,
                                    "url": q.url.as_str(),
                                    "sourceUrl": q.source_url.as_ref().map_or("", |u| u.as_str()),
                                    "incognito": false,
                                })
                            })
                            .collect();
                        (
                            json!({
                                "ok": true,
                                "appRunning": true,
                                "queries": list,
                            }),
                            None,
                        )
                    }
                    _ => (
                        json!({
                            "ok": false,
                            "appRunning": false,
                        }),
                        None,
                    ),
                }
            }
        }
        "unregister_cookie_poller" => {
            if !trusted_extension || via_loopback {
                (
                    json!({
                        "ok": false,
                        "appRunning": true,
                        "code": "invalid-caller",
                    }),
                    None,
                )
            } else {
                if let Some(poller_id) = payload
                    .get("pollerId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    service.unregister_cookie_poller(poller_id);
                }
                (
                    json!({
                        "ok": true,
                        "appRunning": true,
                    }),
                    None,
                )
            }
        }
        "site_cookies_result" => {
            if !trusted_extension {
                (
                    json!({
                        "ok": false,
                        "accepted": false,
                        "appRunning": true,
                        "code": "invalid-caller",
                    }),
                    None,
                )
            } else {
                let poller_id = payload
                    .get("pollerId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match serde_json::from_value::<ExtensionCookieResult>(payload.clone()) {
                    Ok(result) => match service
                        .complete_extension_cookie_query_from_poller(result, poller_id)
                    {
                        Ok(()) => (
                            json!({
                                "ok": true,
                                "appRunning": true,
                            }),
                            None,
                        ),
                        Err(error) => (
                            json!({
                                "ok": false,
                                "appRunning": true,
                                "code": "cookie-result-error",
                                "message": error.to_string(),
                            }),
                            None,
                        ),
                    },
                    Err(error) => (
                        json!({
                            "ok": false,
                            "appRunning": true,
                            "code": "invalid-cookie-result",
                            "message": error.to_string(),
                        }),
                        None,
                    ),
                }
            }
        }
        "get_rules" => match service.settings() {
            Ok(settings) => (
                json!({
                    "ok": true,
                    "appRunning": true,
                    "rules": rules_json(&settings.browser),
                }),
                None,
            ),
            Err(error) => (
                json!({
                    "ok": false,
                    "appRunning": true,
                    "code": "settings-error",
                    "message": error.to_string(),
                }),
                None,
            ),
        },
        "download" => {
            let mut action = None;
            let reply = handle_download_request(
                service,
                default_folder,
                browser,
                &payload,
                now,
                cx,
                &mut action,
            )
            .await;
            (reply, action)
        }
        "choose_video" => {
            handle_video_request(service, default_folder, caller, &payload, now, cx).await
        }
        "download_batch" => {
            handle_download_batch_request(service, default_folder, browser, &payload, now, cx).await
        }
        "open_app" => {
            let section = payload.get("section").and_then(Value::as_str);
            let action = if section == Some("browser") {
                BrowserUiAction::OpenBrowserSettings
            } else {
                BrowserUiAction::Activate
            };
            (
                json!({
                    "ok": true,
                    "appRunning": true,
                }),
                Some(action),
            )
        }
        other => (
            json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "unknown-type",
                "message": format!("Unsupported message type: {other}"),
            }),
            None,
        ),
    };
    if let Some(id) = req_id
        && let Some(obj) = response.as_object_mut()
    {
        obj.insert("id".to_owned(), id);
    }
    request.respond(response);
    ui_action
}

async fn handle_download_request(
    service: &Handle,
    default_folder: &Path,
    browser: Option<BrowserKind>,
    payload: &Value,
    now: i64,
    cx: &gpui_kit::AsyncApp,
    action: &mut Option<BrowserUiAction>,
) -> Value {
    let browser = browser.unwrap_or(BrowserKind::Chrome);
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("manual");
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    // 旧扩展按 URL 推断请求方法，同址 GET 可能掩盖 POST。手动提交不受版本限制。
    if mode == "auto"
        && solen_app::browser::is_extension_version_outdated(
            payload
                .get("extensionVersion")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            MIN_EXTENSION_VERSION,
        )
    {
        return json!({
            "ok": false,
            "accepted": false,
            "appRunning": true,
            "code": "extension-outdated",
            "message": tr!(
                "请更新 Solen 浏览器扩展后再使用自动接管",
                "請更新 Solen 瀏覽器擴充功能後再使用自動接管",
                "Update the Solen extension to resume automatic downloads."
            ),
        });
    }
    if mode == "auto" && method != "GET" {
        return json!({
            "ok": false,
            "accepted": false,
            "appRunning": true,
            "code": "non-get",
            "message": "Automatic takeover only accepts idempotent GET downloads",
        });
    }
    let Some(raw_url) = payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        let reason = tr!("缺少下载地址", "缺少下載地址", "Missing download URL").to_owned();
        service.notify_browser_handoff_failed(browser, reason.clone());
        return json!({
            "ok": false,
            "accepted": false,
            "appRunning": true,
            "code": "invalid-url",
            "message": reason,
        });
    };
    let parsed_url = match hs_m3u8_core::Url::parse(raw_url) {
        Ok(url) => url,
        Err(error) => {
            let reason = tr_format!(
                "下载地址无效：{error}",
                "下載地址無效：{error}",
                "Invalid download URL: {error}"
            );
            service.notify_browser_handoff_failed(browser, reason.clone());
            return json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "invalid-url",
                "message": reason,
            });
        }
    };
    if mode == "auto" && !matches!(parsed_url.scheme(), "http" | "https") {
        return json!({
            "ok": false,
            "accepted": false,
            "appRunning": true,
            "code": "unsupported-scheme",
            "message": "Automatic takeover only supports HTTP(S) URLs",
        });
    }
    let page_url = payload
        .get("pageUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| hs_m3u8_core::Url::parse(s).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"));

    let settings = match service.settings() {
        Ok(s) => s,
        Err(error) => {
            let reason = error.to_string();
            service.notify_browser_handoff_failed(browser, reason.clone());
            return json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "create-failed",
                "message": reason,
            });
        }
    };
    if mode == "auto" {
        if !settings.browser.auto_takeover {
            return json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "takeover-disabled",
                "message": "Automatic browser takeover is disabled",
            });
        }
        let excluded = page_url
            .as_ref()
            .and_then(|u| u.host_str())
            .is_some_and(|h| settings.browser.is_site_excluded(h))
            || parsed_url
                .host_str()
                .is_some_and(|h| settings.browser.is_site_excluded(h));
        if excluded {
            return json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "site-excluded",
                "message": "Site is excluded from automatic takeover",
            });
        }
    }

    let headers = if matches!(parsed_url.scheme(), "http" | "https") {
        parse_headers_array(payload.get("headers"))
    } else {
        Vec::new()
    };
    let cookies = if matches!(parsed_url.scheme(), "http" | "https")
        && let Some(raw_cookies) = payload.get("cookies")
        && let Ok(items) =
            serde_json::from_value::<Vec<solen_app::ExtensionCookieItem>>(raw_cookies.clone())
    {
        solen_app::validate_browser_scoped_cookies(&parsed_url, page_url.as_ref(), &items)
    } else {
        Vec::new()
    };
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let incognito = payload
        .get("incognito")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let folder = settings
        .folder
        .unwrap_or_else(|| default_folder.to_path_buf());
    let submission = BrowserSubmission {
        browser,
        url: parsed_url,
        headers,
        cookies,
        folder,
        source_page: page_url,
        filename,
        incognito,
        auto_categorize: true,
    };
    let expires_at = match (mode, payload.get("expiresAtMs")) {
        ("auto", Some(value)) => {
            let Some(deadline) = value.as_u64().and_then(|ms| {
                std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(ms))
            }) else {
                return json!({
                    "ok": false,
                    "accepted": false,
                    "appRunning": true,
                    "code": "invalid-deadline",
                    "message": "Invalid handoff deadline",
                });
            };
            Some(deadline)
        }
        _ => None,
    };
    let handle = service.add_from_browser_until(submission, now, expires_at);
    let added = cx.background_executor().spawn(handle).await;
    match added {
        Ok(Ok(task)) => {
            if settings.confirm_before_start {
                *action = Some(BrowserUiAction::SelectTask(task.id));
            }
            json!({
                "ok": true,
                "accepted": true,
                "appRunning": true,
                "taskId": task.id.0,
            })
        }
        Ok(Err(error @ solen_app::Error::HandoffExpired)) => json!({
            "ok": false,
            "accepted": false,
            "appRunning": true,
            "code": "timeout",
            "message": crate::i18n::error(&error),
        }),
        Ok(Err(error)) => {
            let reason = crate::i18n::error(&error);
            service.notify_browser_handoff_failed(browser, reason.clone());
            json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "create-failed",
                "message": reason,
            })
        }
        Err(_) => {
            let reason = tr!(
                "建任务流程意外中断",
                "建立任務流程意外中斷",
                "Task creation was interrupted unexpectedly"
            )
            .to_owned();
            service.notify_browser_handoff_failed(browser, reason.clone());
            json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": "create-failed",
                "message": reason,
            })
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VideoItem {
    url: String,
    headers: Vec<(String, String)>,
    label: Option<String>,
    frame_id: Option<u64>,
    drm: bool,
    downloadable: bool,
    #[serde(default)]
    stream_manifest: Option<Value>,
}

async fn handle_video_request(
    service: &Handle,
    default_folder: &Path,
    caller: BridgeCaller,
    payload: &Value,
    now: i64,
    cx: &gpui_kit::AsyncApp,
) -> (Value, Option<BrowserUiAction>) {
    let reject = |code: &str, message: String| {
        (
            json!({"ok":false,"appRunning":true,"accepted":false,"code":code,"message":message}),
            None,
        )
    };
    let invalid = || {
        reject(
            "invalid-video",
            tr!("视频来源无效", "影片來源無效", "Invalid video source").to_owned(),
        )
    };
    let Some(browser) = caller.browser else {
        return invalid();
    };
    if !is_valid_video_caller(
        browser,
        caller.via_loopback,
        caller.trusted_extension,
        payload,
    ) {
        return invalid();
    }
    let Some(url) = payload["pageUrl"]
        .as_str()
        .and_then(|s| hs_m3u8_core::Url::parse(s).ok())
    else {
        return invalid();
    };
    let Some(incognito) = payload["incognito"].as_bool() else {
        return invalid();
    };
    let Ok(items) = serde_json::from_value::<Vec<VideoItem>>(payload["items"].clone()) else {
        return invalid();
    };
    let mut videos = Vec::new();
    for item in items {
        let Ok(url) = hs_m3u8_core::Url::parse(&item.url) else {
            return invalid();
        };
        if item.drm || !item.downloadable {
            return invalid();
        }
        let _ = item.stream_manifest;
        videos.push(solen_app::BrowserVideo {
            url,
            headers: item.headers,
            label: item.label,
            frame_id: item.frame_id,
        });
    }
    let settings = match service.settings() {
        Ok(settings) => settings,
        Err(err) => return reject("settings-error", crate::i18n::error(&err)),
    };
    let page = BrowserSubmission {
        browser,
        url,
        headers: Vec::new(),
        cookies: Vec::new(),
        folder: settings
            .folder
            .unwrap_or_else(|| default_folder.to_path_buf()),
        source_page: None,
        filename: None,
        incognito,
        auto_categorize: true,
    };
    let handle = service.choose_browser_video(page, videos, now);
    match cx.background_executor().spawn(handle).await {
        Ok(Ok(task)) => (
            json!({"ok":true,"accepted":true,"appRunning":true,"taskId":task.id.0}),
            Some(BrowserUiAction::SelectTask(task.id)),
        ),
        Ok(Err(err)) => reject("create-failed", crate::i18n::error(&err)),
        Err(err) => reject("create-failed", err.to_string()),
    }
}

async fn handle_download_batch_request(
    service: &Handle,
    default_folder: &Path,
    browser: Option<BrowserKind>,
    payload: &Value,
    now: i64,
    cx: &gpui_kit::AsyncApp,
) -> (Value, Option<BrowserUiAction>) {
    let browser = browser.unwrap_or(BrowserKind::Chrome);
    let reject = |code: &str, reason: String, notify: bool| -> (Value, Option<BrowserUiAction>) {
        if notify {
            service.notify_browser_handoff_failed(browser, reason.clone());
        }
        (
            json!({
                "ok": false,
                "accepted": false,
                "appRunning": true,
                "code": code,
                "message": reason,
            }),
            None,
        )
    };

    let Some(raw_items) = payload.get("items").and_then(Value::as_array) else {
        let reason = tr!(
            "批量提交缺少下载条目列表",
            "批次提交缺少下載項目清單",
            "Batch request is missing items"
        )
        .to_owned();
        return reject("empty-batch", reason, true);
    };
    if raw_items.is_empty() {
        let reason = tr!(
            "没有找到可下载的链接或媒体",
            "沒有找到可下載的連結或媒體",
            "No downloadable links or media found"
        )
        .to_owned();
        return reject("empty-batch", reason, true);
    }
    if raw_items.len() > solen_app::intake::MAX_LINES {
        let count = raw_items.len();
        let limit = solen_app::intake::MAX_LINES;
        let reason = tr_format!(
            "一次最多提交 {limit} 条，当前有 {count} 条",
            "一次最多提交 {limit} 筆，目前有 {count} 筆",
            "Up to {limit} items can be submitted at once (got {count})"
        );
        return reject("too-many-items", reason, true);
    }

    let settings = match service.settings() {
        Ok(s) => s,
        Err(error) => return reject("create-failed", error.to_string(), true),
    };
    let folder = settings
        .folder
        .unwrap_or_else(|| default_folder.to_path_buf());
    let page_url = payload
        .get("pageUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| hs_m3u8_core::Url::parse(s).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"));
    let page_title = payload
        .get("pageTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let incognito = payload
        .get("incognito")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    struct SingleCandidate {
        url: hs_m3u8_core::Url,
        headers: Vec<(String, String)>,
        filename: Option<String>,
    }

    let mut entries: Vec<BatchEntryInput> = Vec::with_capacity(raw_items.len());
    let mut valid_count = 0usize;
    let mut first_valid: Option<SingleCandidate> = None;

    let header_table: Vec<Vec<(String, String)>> = payload
        .get("headerTable")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|entry| parse_headers_array(Some(entry)))
                .collect()
        })
        .unwrap_or_default();

    for item in raw_items {
        let raw_url = item
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if item.get("drm").and_then(Value::as_bool).unwrap_or(false) {
            entries.push(BatchEntryInput {
                raw_text: raw_url.to_owned(),
                parsed: Err(BatchUnusable::Drm),
            });
            continue;
        }
        if item.get("downloadable").and_then(Value::as_bool) == Some(false) {
            entries.push(BatchEntryInput {
                raw_text: raw_url.to_owned(),
                parsed: Err(BatchUnusable::Unsupported {
                    detail: tr!(
                        "暂不支持直接下载",
                        "暫不支援直接下載",
                        "Direct download is not supported"
                    )
                    .to_owned(),
                }),
            });
            continue;
        }
        if raw_url.is_empty() {
            entries.push(BatchEntryInput {
                raw_text: String::new(),
                parsed: Err(BatchUnusable::InvalidLink {
                    detail: tr!("缺少下载地址", "缺少下載地址", "Missing download URL").to_owned(),
                }),
            });
            continue;
        }
        let parsed_url = match hs_m3u8_core::Url::parse(raw_url) {
            Ok(url) if matches!(url.scheme(), "http" | "https" | "magnet") => url,
            Ok(url) => {
                let scheme = url.scheme();
                entries.push(BatchEntryInput {
                    raw_text: raw_url.to_owned(),
                    parsed: Err(BatchUnusable::Unsupported {
                        detail: tr_format!(
                            "不支持的协议：{scheme}",
                            "不支援的通訊協定：{scheme}",
                            "Unsupported scheme: {scheme}"
                        ),
                    }),
                });
                continue;
            }
            Err(error) => {
                entries.push(BatchEntryInput {
                    raw_text: raw_url.to_owned(),
                    parsed: Err(BatchUnusable::InvalidLink {
                        detail: error.to_string(),
                    }),
                });
                continue;
            }
        };
        let headers = if matches!(parsed_url.scheme(), "http" | "https") {
            let mut merged = item
                .get("headerGroup")
                .and_then(Value::as_u64)
                .and_then(|idx| usize::try_from(idx).ok())
                .and_then(|idx| header_table.get(idx))
                .cloned()
                .unwrap_or_default();
            let per_item = parse_headers_array(item.get("headers"));
            for (name, value) in per_item {
                if let Some((_, existing)) = merged
                    .iter_mut()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&name))
                {
                    *existing = value;
                } else {
                    merged.push((name, value));
                }
            }
            merged
        } else {
            Vec::new()
        };
        let prefilled_title = item
            .get("filename")
            .or_else(|| item.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prefilled_size = item
            .get("sizeBytes")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0);
        let prefilled_duration = item
            .get("durationSec")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(std::time::Duration::from_secs);
        let prefilled_resolution = match (
            item.get("width")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            item.get("height")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
        ) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        };
        let prefilled_kind = parse_batch_media_kind(
            item.get("mediaKind")
                .or_else(|| item.get("format"))
                .and_then(Value::as_str),
        );

        valid_count += 1;
        if first_valid.is_none() {
            first_valid = Some(SingleCandidate {
                url: parsed_url.clone(),
                headers: headers.clone(),
                filename: prefilled_title.clone(),
            });
        }
        entries.push(BatchEntryInput {
            raw_text: raw_url.to_owned(),
            parsed: Ok(BatchParsedInput {
                url: parsed_url,
                headers,
                prefilled_title,
                prefilled_size,
                prefilled_exact_size: false,
                prefilled_duration,
                prefilled_resolution,
                prefilled_media: None,
                prefilled_kind,
                prefilled_expected_checksum: None,
            }),
        });
    }

    if valid_count == 0 {
        let reason = tr!(
            "没有找到可下载的有效链接",
            "沒有找到可下載的有效連結",
            "No valid downloadable links found"
        )
        .to_owned();
        return reject("no-valid-links", reason, true);
    }

    // 仅 1 条且无额外条目时走单任务交接；2 条及以上一律进第 7 批批量预览
    if entries.len() == 1
        && let Some(SingleCandidate {
            url,
            headers,
            filename,
        }) = first_valid
    {
        let submission = BrowserSubmission {
            browser,
            url,
            headers,
            cookies: Vec::new(),
            folder,
            source_page: page_url,
            filename,
            incognito,
            auto_categorize: true,
        };
        let handle = service.add_from_browser(submission, now);
        let added = cx.background_executor().spawn(handle).await;
        return match added {
            Ok(Ok(task)) => (
                json!({
                    "ok": true,
                    "accepted": true,
                    "appRunning": true,
                    "kind": "single",
                    "taskId": task.id.0,
                }),
                Some(BrowserUiAction::Activate),
            ),
            Ok(Err(error)) => reject("create-failed", crate::i18n::error(&error), true),
            Err(_) => reject(
                "create-failed",
                tr!(
                    "建任务流程意外中断",
                    "建立任務流程意外中斷",
                    "Task creation was interrupted unexpectedly"
                )
                .to_owned(),
                true,
            ),
        };
    }

    let draft = BatchDraft {
        title: page_title.clone(),
        source: BatchSource::Extension {
            browser: Some(browser),
            page_title,
            page_url: page_url.as_ref().map(ToString::to_string),
        },
        entries,
        folder,
        auto_categorize: true,
        incognito,
        proxy: Default::default(),
        created_at: now,
    };
    let svc = Handle::clone(service);
    let created = cx
        .background_executor()
        .spawn(async move { svc.create_batch(draft) })
        .await;
    match created {
        Ok(batch) => (
            json!({
                "ok": true,
                "accepted": true,
                "appRunning": true,
                "kind": "batch",
                "batchId": batch.id.0,
                "itemCount": batch.items.len(),
            }),
            Some(BrowserUiAction::SelectBatch(batch.id)),
        ),
        Err(error) => reject("create-failed", crate::i18n::error(&error), true),
    }
}

fn parse_batch_media_kind(raw: Option<&str>) -> Option<BatchMediaKind> {
    let lower = raw?.trim().to_ascii_lowercase();
    match lower.as_str() {
        "hls" | "m3u8" => Some(BatchMediaKind::Hls),
        "dash" | "mpd" => Some(BatchMediaKind::Dash),
        "file" | "mp4" | "m4a" | "webm" | "mkv" | "mov" | "mp3" | "opus" => {
            Some(BatchMediaKind::File)
        }
        "web-video" | "web_video" => Some(BatchMediaKind::WebVideo),
        "web-page" | "web_page" => Some(BatchMediaKind::WebPage),
        "torrent" | "magnet" => Some(BatchMediaKind::Torrent),
        _ => None,
    }
}

fn is_valid_video_caller(
    browser: BrowserKind,
    via_loopback: bool,
    trusted_extension: bool,
    payload: &Value,
) -> bool {
    if !trusted_extension {
        return false;
    }
    match browser {
        BrowserKind::Safari => via_loopback,
        BrowserKind::Chrome | BrowserKind::Edge => {
            !via_loopback && payload.get("_caller").and_then(Value::as_str) == Some("chromium")
        }
        BrowserKind::Firefox => {
            !via_loopback && payload.get("_caller").and_then(Value::as_str) == Some("firefox")
        }
    }
}

fn parse_request_browser(payload: &Value, via_loopback: bool) -> Option<BrowserKind> {
    if via_loopback {
        // macOS 回环桥接通道仅服务内置 Safari App Extension
        return payload
            .get("browser")
            .and_then(Value::as_str)
            .and_then(BrowserKind::parse)
            .filter(|&kind| kind == BrowserKind::Safari);
    }
    if let Some(code) = payload.get("browser").and_then(Value::as_str)
        && let Some(kind) = BrowserKind::parse(code)
    {
        return (kind != BrowserKind::Safari).then_some(kind);
    }
    match payload.get("_caller").and_then(Value::as_str) {
        Some("firefox") => Some(BrowserKind::Firefox),
        Some("chromium") => Some(BrowserKind::Chrome),
        _ => None,
    }
}

fn parse_headers_array(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(pair) = item.as_array()
            && pair.len() == 2
            && let (Some(k), Some(v)) = (pair[0].as_str(), pair[1].as_str())
        {
            let name = k.trim();
            if !name.is_empty() {
                out.push((name.to_owned(), v.to_owned()));
            }
        }
    }
    out
}

fn rules_json(settings: &BrowserSettings) -> Value {
    json!({
        "autoTakeover": settings.auto_takeover,
        "minSizeBytes": settings.min_size_bytes,
        "extensions": settings.extensions,
        "excludedSites": settings.excluded_sites,
    })
}

fn current_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_chromium_firefox_and_explicit_invocations() {
        let chrome_args = vec![
            OsString::from(format!(
                "chrome-extension://{}/",
                solen_app::CHROMIUM_EXTENSION_ID
            )),
            OsString::from("--parent-window=12345"),
        ];
        assert!(matches!(
            detect_invocation(&chrome_args),
            Some(NativeCaller::Chromium { .. })
        ));

        let firefox_args = vec![
            OsString::from(
                "/Users/test/Library/Application Support/Mozilla/NativeMessagingHosts/org.solenapp.solen.json",
            ),
            OsString::from(FIREFOX_EXTENSION_ID),
        ];
        assert!(matches!(
            detect_invocation(&firefox_args),
            Some(NativeCaller::Firefox { .. })
        ));

        let explicit = vec![OsString::from("--native-messaging")];
        assert_eq!(detect_invocation(&explicit), Some(NativeCaller::Explicit));

        let normal = vec![
            OsString::from("--control-port"),
            OsString::from("0"),
            OsString::from("https://example.test/file.zip"),
        ];
        assert_eq!(detect_invocation(&normal), None);
    }

    #[test]
    fn native_framing_roundtrip_uses_native_endian_length_prefix() {
        let payload = json!({ "id": 7, "type": "hello", "browser": "chrome" });
        let mut buf = Vec::new();
        write_native_frame(&mut buf, &payload).unwrap();
        let expected_len = u32::try_from(buf.len() - 4).unwrap();
        assert_eq!(&buf[..4], &expected_len.to_ne_bytes());

        let mut cursor = io::Cursor::new(buf);
        let decoded = read_native_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert_eq!(read_native_frame(&mut cursor).unwrap(), None);
    }

    #[test]
    fn explicit_caller_is_rejected_for_site_cookies_result() {
        let missing = PathBuf::from("/nonexistent/solen-bridge.json");
        let reply = forward_stdio_message(
            &missing,
            &NativeCaller::Explicit,
            json!({
                "id": 9,
                "type": "site_cookies_result",
                "requestId": "solen-cookie-1",
                "ok": true,
                "status": "granted",
            }),
        );
        assert_eq!(reply["ok"], json!(false));
        assert_eq!(reply["code"], json!("invalid-caller"));
        assert_eq!(reply["id"], json!(9));
    }

    #[test]
    fn process_bridge_exchange_dispatches_inline_cookie_query_before_hello_reply() {
        let mut out = Vec::new();
        let mut forwarded = Vec::new();
        let mut forward = |msg: Value| -> Value {
            let ty = msg
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            forwarded.push(msg);
            if ty == "hello" {
                json!({
                    "id": 1,
                    "ok": true,
                    "connected": true,
                    "appRunning": true,
                    "protocolVersion": NATIVE_PROTOCOL_VERSION,
                    "capabilities": HOST_CAPABILITIES,
                    "siteCookies": true,
                    "_inlineCookieQueries": [{
                        "requestId": "solen-cookie-1",
                        "url": "https://video.example.com/watch",
                        "sourceUrl": "https://video.example.com/",
                        "incognito": false,
                    }],
                })
            } else {
                json!({ "ok": true, "appRunning": true })
            }
        };
        let mut inline_replies = std::collections::VecDeque::from([json!({
            "id": "host-cookie-0",
            "requestId": "solen-cookie-1",
            "type": "site_cookies_result",
            "ok": true,
            "status": "granted",
            "site": "example.com",
            "url": "https://video.example.com/watch",
            "cookies": [],
            "cookieHeader": "sid=ok",
        })]);
        let mut recv_inline = |_| inline_replies.pop_front();
        let mut deferred = std::collections::VecDeque::new();

        process_bridge_exchange(
            json!({ "id": 1, "type": "hello", "protocolVersion": 2, "capabilities": ["site_cookies"] }),
            &mut out,
            &mut forward,
            &mut recv_inline,
            &mut deferred,
        )
        .unwrap();

        let mut cursor = io::Cursor::new(out);
        let first = read_native_frame(&mut cursor).unwrap().unwrap();
        let second = read_native_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(read_native_frame(&mut cursor).unwrap(), None);

        assert_eq!(first["type"], json!("query_site_cookies"));
        assert_eq!(first["requestId"], json!("solen-cookie-1"));
        assert_eq!(first["incognito"], json!(false));

        assert_eq!(second["id"], json!(1));
        assert_eq!(second["protocolVersion"], json!(2));
        assert_eq!(second["siteCookies"], json!(true));
        assert!(second.get("_inlineCookieQueries").is_none());

        assert!(forwarded.len() == 2);
        assert_eq!(forwarded[1]["type"], json!("site_cookies_result"));
        assert_eq!(forwarded[1]["requestId"], json!("solen-cookie-1"));
        assert!(deferred.is_empty());
    }

    #[test]
    fn push_poll_cycle_delivers_queries_and_emits_host_closing_when_stopped() {
        let mut out = Vec::new();
        let mut forwarded = Vec::new();
        let mut seq = 0u64;
        let mut forward = |msg: Value| -> Value {
            let ty = msg
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            forwarded.push(msg);
            if ty == "poll_host_queries" {
                json!({
                    "ok": true,
                    "appRunning": true,
                    "queries": [{
                        "requestId": "solen-auto-cookie-1",
                        "url": "https://video.example.com/vip",
                        "sourceUrl": "",
                        "incognito": false,
                    }],
                })
            } else {
                json!({ "ok": true, "appRunning": true })
            }
        };
        let mut replies = std::collections::VecDeque::from([
            // 模拟上一轮迟到的旧 requestId 回包：应顺手转发并继续等待当前 solen-auto-cookie-1 回包
            json!({
                "id": "host-push-0",
                "requestId": "solen-auto-cookie-stale",
                "type": "site_cookies_result",
                "ok": true,
                "status": "granted",
                "site": "example.com",
                "url": "https://video.example.com/old",
                "cookies": [],
                "cookieHeader": "",
            }),
            json!({
                "id": "host-push-1",
                "requestId": "solen-auto-cookie-1",
                "type": "site_cookies_result",
                "ok": true,
                "status": "granted",
                "site": "example.com",
                "url": "https://video.example.com/vip",
                "cookies": [],
                "cookieHeader": "sid=push-ok",
            }),
        ]);
        let mut recv_reply = |_| replies.pop_front();

        let keep_going = run_push_poll_cycle(
            json!({ "type": "poll_host_queries", "pollerId": "stdio-1" }),
            "stdio-1",
            &mut seq,
            &mut out,
            &mut forward,
            &mut recv_reply,
        )
        .unwrap();
        assert!(keep_going);
        assert_eq!(forwarded.len(), 3);
        assert_eq!(forwarded[1]["requestId"], json!("solen-auto-cookie-stale"));
        assert_eq!(forwarded[1]["pollerId"], json!("stdio-1"));
        assert_eq!(forwarded[2]["requestId"], json!("solen-auto-cookie-1"));
        assert_eq!(forwarded[2]["pollerId"], json!("stdio-1"));

        let mut cursor = io::Cursor::new(out);
        let pushed = read_native_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(pushed["type"], json!("query_site_cookies"));
        assert_eq!(pushed["requestId"], json!("solen-auto-cookie-1"));

        // 主实例退出时立刻写出 host_closing 并返回 Ok(false) 结束进程
        let mut close_out = Vec::new();
        let mut forward_closed = |_msg: Value| json!({ "ok": false, "appRunning": false });
        let mut recv_none = |_| None;
        let keep_going = run_push_poll_cycle(
            json!({ "type": "poll_host_queries", "pollerId": "stdio-1" }),
            "stdio-1",
            &mut seq,
            &mut close_out,
            &mut forward_closed,
            &mut recv_none,
        )
        .unwrap();
        assert!(!keep_going);
        let mut close_cursor = io::Cursor::new(close_out);
        let closing = read_native_frame(&mut close_cursor).unwrap().unwrap();
        assert_eq!(closing["type"], json!("host_closing"));
        assert_eq!(closing["appRunning"], json!(false));
    }

    #[test]
    fn safari_loopback_channel_binds_caller_and_video_validation() {
        let safari_payload = json!({ "browser": "safari" });
        let chrome_payload = json!({ "browser": "chrome", "_caller": "chromium" });
        let firefox_payload = json!({ "browser": "firefox", "_caller": "firefox" });

        // loopback 通道只认 Safari，非 loopback 通道绝不把伪造 browser: "safari" 判为 Safari
        assert_eq!(
            parse_request_browser(&safari_payload, true),
            Some(BrowserKind::Safari)
        );
        assert_eq!(parse_request_browser(&chrome_payload, true), None);
        assert_eq!(parse_request_browser(&safari_payload, false), None);
        assert_eq!(
            parse_request_browser(&chrome_payload, false),
            Some(BrowserKind::Chrome)
        );

        // choose_video 调用方校验：Safari 经可信回环通过，伪造非回环或未信任全部拒绝
        assert!(is_valid_video_caller(
            BrowserKind::Safari,
            true,
            true,
            &safari_payload
        ));
        assert!(!is_valid_video_caller(
            BrowserKind::Safari,
            false,
            true,
            &safari_payload
        ));
        assert!(!is_valid_video_caller(
            BrowserKind::Safari,
            true,
            false,
            &safari_payload
        ));
        assert!(is_valid_video_caller(
            BrowserKind::Chrome,
            false,
            true,
            &chrome_payload
        ));
        assert!(is_valid_video_caller(
            BrowserKind::Firefox,
            false,
            true,
            &firefox_payload
        ));
        assert!(!is_valid_video_caller(
            BrowserKind::Chrome,
            true,
            true,
            &chrome_payload
        ));
    }
}
