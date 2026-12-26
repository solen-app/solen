//! 本机 `aria2` JSON-RPC 2.0 兼容层：
//! - 默认关闭，用户显式开启时严格仅绑定 `127.0.0.1:<port>`；
//! - 强制 `token:<secret>` 常量时间鉴权（含 `system.multicall` 每条子调用）；
//! - 拒绝非法 `dir`/`out` 路径穿越与 `file://`、`ftp://` 等非安全协议；
//! - 支持 `aria2.addUri`、`aria2.addTorrent`、`aria2.tellActive`、`aria2.tellWaiting`、
//!   `aria2.tellStopped`、`aria2.tellStatus`、`aria2.pause`、`aria2.forcePause`、
//!   `aria2.unpause`、`aria2.remove`、`aria2.forceRemove`、`aria2.removeDownloadResult`、
//!   `aria2.getVersion` 与 `system.multicall`（兼容单条与批量 JSON-RPC 数组请求）。

use std::net::{Ipv4Addr, TcpListener};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{options, post};
use base64::Engine as _;
use serde_json::{Value, json};
use solen_app::{Handle, Intake, Status, Task, TaskId, TaskProxy};
use tokio::runtime::Runtime;
use tokio::sync::watch;

use crate::server::StartError;

/// 单次 JSON-RPC 请求体大小上限（24 MiB，足以容纳 16 MiB Base64 种子）。
const MAX_RPC_BODY_BYTES: usize = 24 * 1024 * 1024;
/// Base64 解码后的 `.torrent` 大小上限（16 MiB）。
const MAX_TORRENT_BYTES: usize = 16 * 1024 * 1024;
/// 顶层批量 JSON-RPC 数组最大条数。
const MAX_BATCH_ITEMS: usize = 64;
/// 单次 HTTP 请求（含所有 `system.multicall` 展开项）累计最大调用次数，防放大 DoS。
const MAX_TOTAL_CALLS_PER_REQUEST: usize = 256;

/// 启动本机 `aria2` JSON-RPC 2.0 服务所需参数。
pub struct Aria2Options {
    pub port: u16,
    pub secret: String,
    pub default_folder: PathBuf,
    pub temp_dir: PathBuf,
}

/// 运行中的本机 `aria2` JSON-RPC 2.0 服务；释放即优雅停机并释放端口。
pub struct Aria2Server {
    runtime: Option<Runtime>,
    port: u16,
    stop: watch::Sender<bool>,
}

#[derive(Clone)]
struct Aria2Context {
    handle: Handle,
    secret: String,
    default_folder: PathBuf,
    temp_dir: PathBuf,
}

impl Aria2Server {
    /// 仅在 `127.0.0.1:<port>` 上启动兼容服务（严禁绑定非回环地址）。
    pub fn start(handle: Handle, cfg: Aria2Options) -> Result<Self, StartError> {
        if cfg.secret.trim().is_empty() {
            return Err(StartError::Other(
                "aria2 RPC 密钥不能为空，请先配置鉴权密钥".to_owned(),
            ));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, cfg.port)).map_err(|cause| {
            StartError::Port {
                port: cfg.port,
                cause,
            }
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|cause| StartError::Other(format!("无法设置非阻塞监听：{cause}")))?;
        let port = listener
            .local_addr()
            .map_err(|cause| StartError::Other(format!("无法读取监听端口：{cause}")))?
            .port();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("aria2-rpc")
            .enable_all()
            .build()
            .map_err(|cause| StartError::Other(format!("无法启动 aria2 RPC 运行时：{cause}")))?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener)
                .map_err(|cause| StartError::Other(format!("无法接管监听端口：{cause}")))?
        };
        let (stop, mut stopped) = watch::channel(false);
        let ctx = Arc::new(Aria2Context {
            handle,
            secret: cfg.secret,
            default_folder: cfg.default_folder,
            temp_dir: cfg.temp_dir,
        });
        let router = Router::new()
            .route("/jsonrpc", post(handle_jsonrpc))
            .route("/jsonrpc", options(handle_cors_preflight))
            .with_state(ctx);
        runtime.spawn(async move {
            let server = axum::serve(listener, router).with_graceful_shutdown(async move {
                let _ = stopped.wait_for(|&flag| flag).await;
            });
            let _ = server.await;
        });
        Ok(Self {
            runtime: Some(runtime),
            port,
            stop,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Aria2Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

impl Aria2Context {
    /// 动态读取最新默认保存目录（设置变更后立即生效，读取失败时回退到启动目录）。
    fn effective_default_folder(&self) -> PathBuf {
        self.handle
            .settings()
            .ok()
            .and_then(|s| s.folder)
            .unwrap_or_else(|| self.default_folder.clone())
    }
}

/// 校验 HTTP `Host` 仅允许本机回环地址，防止 DNS Rebinding 绕过。
fn validate_loopback_host(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let host = raw.trim();
    if host.is_empty() {
        return false;
    }
    if let Some(rest) = host.strip_prefix("[::1]") {
        return rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let name = match host.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1"
}

/// 校验浏览器 `Origin`：无 `Origin`（本地 CLI / 脚本）直接放行；带 `Origin` 时仅白名单放行扩展协议或本机回环，绝不反射外站网页 Origin。
fn allowed_cors_origin(headers: &HeaderMap) -> Result<Option<HeaderValue>, StatusCode> {
    let Some(raw_val) = headers.get(header::ORIGIN) else {
        return Ok(None);
    };
    let Ok(origin) = raw_val.to_str() else {
        return Err(StatusCode::FORBIDDEN);
    };
    let origin = origin.trim();
    if origin.starts_with("chrome-extension://")
        || origin.starts_with("moz-extension://")
        || origin.starts_with("safari-web-extension://")
        || origin.starts_with("extension://")
    {
        return Ok(Some(raw_val.clone()));
    }
    if let Ok(parsed) = hs_m3u8_core::Url::parse(origin)
        && matches!(parsed.scheme(), "http" | "https")
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return Ok(Some(raw_val.clone()));
    }
    Err(StatusCode::FORBIDDEN)
}

async fn handle_cors_preflight(headers: HeaderMap) -> Response {
    if !validate_loopback_host(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(allowed_origin) = allowed_cors_origin(&headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut resp = StatusCode::NO_CONTENT.into_response();
    attach_cors_headers(allowed_origin, resp.headers_mut());
    resp
}

async fn handle_jsonrpc(
    State(ctx): State<Arc<Aria2Context>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !validate_loopback_host(&headers) {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(rpc_error(Value::Null, -32600, "Forbidden host")),
        )
            .into_response();
    }
    let Ok(allowed_origin) = allowed_cors_origin(&headers) else {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(rpc_error(Value::Null, -32600, "Forbidden origin")),
        )
            .into_response();
    };
    if body.len() > MAX_RPC_BODY_BYTES {
        let mut resp = (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(rpc_error(Value::Null, -32600, "Request body too large")),
        )
            .into_response();
        attach_cors_headers(allowed_origin, resp.headers_mut());
        return resp;
    }

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => {
            let mut resp = (
                StatusCode::BAD_REQUEST,
                axum::Json(rpc_error(
                    Value::Null,
                    -32700,
                    &format!("Parse error: {err}"),
                )),
            )
                .into_response();
            attach_cors_headers(allowed_origin, resp.headers_mut());
            return resp;
        }
    };

    let mut remaining_calls = MAX_TOTAL_CALLS_PER_REQUEST;
    let response_body = match parsed {
        Value::Array(items) => {
            if items.is_empty() {
                rpc_error(Value::Null, -32600, "Invalid Request: empty batch")
            } else if items.len() > MAX_BATCH_ITEMS {
                rpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: batch size exceeds limit",
                )
            } else {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(dispatch_one(&ctx, item, &mut remaining_calls).await);
                }
                Value::Array(out)
            }
        }
        single => dispatch_one(&ctx, single, &mut remaining_calls).await,
    };

    let mut resp = (StatusCode::OK, axum::Json(response_body)).into_response();
    attach_cors_headers(allowed_origin, resp.headers_mut());
    resp
}

fn attach_cors_headers(allowed_origin: Option<HeaderValue>, resp_headers: &mut HeaderMap) {
    if let Some(origin) = allowed_origin {
        resp_headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        resp_headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, OPTIONS"),
    );
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
}

async fn dispatch_one(ctx: &Aria2Context, item: Value, remaining_calls: &mut usize) -> Value {
    let Some(obj) = item.as_object() else {
        return rpc_error(Value::Null, -32600, "Invalid Request");
    };
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return rpc_error(id, -32600, "Invalid Request: missing method");
    };
    let params = match obj.get("params") {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => return rpc_error(id, -32602, "Invalid params: expected array"),
    };

    match execute_method(ctx, method, params, remaining_calls).await {
        Ok(result) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
        Err((code, message)) => rpc_error(id, code, &message),
    }
}

async fn execute_method(
    ctx: &Aria2Context,
    method: &str,
    params: Vec<Value>,
    remaining_calls: &mut usize,
) -> Result<Value, (i64, String)> {
    if method == "system.multicall" {
        return execute_multicall(ctx, params, remaining_calls).await;
    }
    if *remaining_calls == 0 {
        return Err((-32600, "Request exceeds maximum call budget".to_owned()));
    }
    *remaining_calls -= 1;
    // 所有 aria2.* 方法均强制首参为 "token:<secret>" 常量时间鉴权
    let args = verify_secret_owned(&ctx.secret, params)?;
    dispatch_authenticated(ctx, method, &args).await
}

async fn execute_multicall(
    ctx: &Aria2Context,
    params: Vec<Value>,
    remaining_calls: &mut usize,
) -> Result<Value, (i64, String)> {
    let calls = params.first().and_then(Value::as_array).ok_or_else(|| {
        (
            -32602,
            "system.multicall expects an array of call objects".to_owned(),
        )
    })?;
    if calls.len() > *remaining_calls {
        return Err((
            -32602,
            "system.multicall exceeds maximum calls per HTTP request".to_owned(),
        ));
    }
    *remaining_calls -= calls.len();
    let mut results = Vec::with_capacity(calls.len());
    for call in calls {
        let Some(obj) = call.as_object() else {
            results.push(json!({ "code": -32600, "message": "Invalid multicall entry" }));
            continue;
        };
        let Some(method_name) = obj.get("methodName").and_then(Value::as_str) else {
            results.push(json!({ "code": -32600, "message": "Missing methodName" }));
            continue;
        };
        if method_name == "system.multicall" {
            results.push(
                json!({ "code": -32602, "message": "Nested system.multicall is not allowed" }),
            );
            continue;
        }
        let sub_params = match obj.get("params") {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr.clone(),
            Some(_) => {
                results
                    .push(json!({ "code": -32602, "message": "Invalid params: expected array" }));
                continue;
            }
        };
        let sub_outcome = match verify_secret_owned(&ctx.secret, sub_params) {
            Ok(args) => dispatch_authenticated(ctx, method_name, &args).await,
            Err(err) => Err(err),
        };
        match sub_outcome {
            Ok(val) => results.push(json!([val])),
            Err((code, message)) => results.push(json!({ "code": code, "message": message })),
        }
    }
    Ok(Value::Array(results))
}

async fn dispatch_authenticated(
    ctx: &Aria2Context,
    method: &str,
    args: &[Value],
) -> Result<Value, (i64, String)> {
    match method {
        "aria2.getVersion" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "enabledFeatures": ["BitTorrent", "HTTPS", "Message Digest"],
        })),
        "aria2.addUri" => handle_add_uri(ctx, args).await,
        "aria2.addTorrent" => handle_add_torrent(ctx, args).await,
        "aria2.tellStatus" => handle_tell_status(ctx, args),
        "aria2.tellActive" => handle_tell_active(ctx),
        "aria2.tellWaiting" => handle_tell_waiting(ctx, args),
        "aria2.tellStopped" => handle_tell_stopped(ctx, args),
        "aria2.pause" | "aria2.forcePause" => handle_pause(ctx, args),
        "aria2.unpause" => handle_unpause(ctx, args),
        "aria2.remove" | "aria2.forceRemove" => handle_remove(ctx, args).await,
        "aria2.removeDownloadResult" => handle_remove_result(ctx, args).await,
        other => Err((
            -32601,
            format!("Method '{other}' is not implemented by Solen aria2 compatibility layer"),
        )),
    }
}

/// 常量时间校验首个参数是否为 `"token:<secret>"`，返回去除密钥后的剩余参数列表。
fn verify_secret_owned(
    expected_secret: &str,
    mut params: Vec<Value>,
) -> Result<Vec<Value>, (i64, String)> {
    let Some(first) = params.first().and_then(Value::as_str) else {
        return Err((1, "Unauthorized".to_owned()));
    };
    let expected = format!("token:{expected_secret}");
    if !constant_time_eq(first.as_bytes(), expected.as_bytes()) {
        return Err((1, "Unauthorized".to_owned()));
    }
    params.remove(0);
    Ok(params)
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

fn task_to_gid(id: TaskId) -> String {
    format!("{:016x}", id.0 as u64)
}

fn gid_to_task(gid: &str) -> Result<TaskId, (i64, String)> {
    if gid.is_empty() || gid.len() > 16 || !gid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err((1, format!("Invalid GID: {gid}")));
    }
    let raw = u64::from_str_radix(gid, 16)
        .ok()
        .and_then(|v| i64::try_from(v).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| (1, format!("Invalid GID: {gid}")))?;
    Ok(TaskId(raw))
}

/// 校验 aria2 `options.dir`：必须为绝对路径且严禁包含 `..` 路径穿越段。
fn validate_dir(dir: &str) -> Result<PathBuf, (i64, String)> {
    if dir.is_empty() || dir.contains('\0') {
        return Err((-32602, "Invalid dir option".to_owned()));
    }
    let path = Path::new(dir);
    if !path.is_absolute() {
        return Err((-32602, "dir option must be an absolute path".to_owned()));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err((
                -32602,
                "dir option must not contain '..' path traversal".to_owned(),
            ));
        }
    }
    Ok(path.to_path_buf())
}

/// 校验 aria2 `options.out`：禁止控制字符、路径分隔符（`/`、`\`）、Windows 盘符（`:`）及 `.`/`..` 穿越。
fn validate_out_filename(out: &str) -> Result<String, (i64, String)> {
    if out.chars().any(char::is_control)
        || out.contains('/')
        || out.contains('\\')
        || out.contains(':')
    {
        return Err((
            -32602,
            "out option must be a plain filename without control chars, path separators, or drive colons"
                .to_owned(),
        ));
    }
    let trimmed = out.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.len() > 200 {
        return Err((
            -32602,
            "out option must be a valid single filename (1..=200 bytes)".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

struct ParsedAddOptions {
    folder: PathBuf,
    out: Option<String>,
    headers: Vec<(String, String)>,
    proxy: TaskProxy,
    max_download_limit: Option<std::num::NonZeroU64>,
    pause: bool,
}

fn parse_aria2_speed_limit(raw: &str) -> Result<Option<u64>, (i64, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    let (num_part, mult) = if let Some(s) = trimmed.strip_suffix(['K', 'k']) {
        (s, 1024u64)
    } else if let Some(s) = trimmed.strip_suffix(['M', 'm']) {
        (s, 1024u64 * 1024)
    } else if let Some(s) = trimmed.strip_suffix(['G', 'g']) {
        (s, 1024u64 * 1024 * 1024)
    } else {
        (trimmed, 1u64)
    };
    let base: u64 = num_part
        .trim()
        .parse()
        .map_err(|_| (-32602, format!("Invalid max-download-limit: {raw}")))?;
    let bytes = base
        .checked_mul(mult)
        .filter(|&v| v <= i64::MAX as u64)
        .ok_or_else(|| (-32602, format!("max-download-limit out of range: {raw}")))?;
    Ok((bytes > 0).then_some(bytes))
}

fn parse_aria2_options(
    default_folder: &Path,
    opt: Option<&Value>,
) -> Result<ParsedAddOptions, (i64, String)> {
    let mut folder = default_folder.to_path_buf();
    let mut out = None;
    let mut headers = Vec::new();
    let mut proxy = TaskProxy::default();
    let mut max_download_limit = None;
    let mut pause = false;

    let Some(map) = opt.and_then(Value::as_object) else {
        return Ok(ParsedAddOptions {
            folder,
            out,
            headers,
            proxy,
            max_download_limit,
            pause,
        });
    };
    if let Some(dir) = map.get("dir").and_then(Value::as_str) {
        folder = validate_dir(dir)?;
    }
    if let Some(raw_out) = map.get("out").and_then(Value::as_str) {
        out = Some(validate_out_filename(raw_out)?);
    }
    if let Some(ua) = map.get("user-agent").and_then(Value::as_str)
        && !ua.trim().is_empty()
    {
        headers.push(("User-Agent".to_owned(), ua.trim().to_owned()));
    }
    if let Some(referer) = map.get("referer").and_then(Value::as_str)
        && !referer.trim().is_empty()
    {
        headers.push(("Referer".to_owned(), referer.trim().to_owned()));
    }
    if let Some(hdr_val) = map.get("header") {
        let lines: Vec<&str> = match hdr_val {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let name = name.trim();
                let val = val.trim();
                if !name.is_empty() {
                    headers.push((name.to_owned(), val.to_owned()));
                }
            }
        }
    }
    if let Some(proxy_str) = map
        .get("all-proxy")
        .or_else(|| map.get("http-proxy"))
        .or_else(|| map.get("https-proxy"))
        .and_then(Value::as_str)
        && !proxy_str.trim().is_empty()
    {
        let parsed = hs_m3u8_core::Url::parse(proxy_str.trim())
            .map_err(|_| (-32602, format!("Invalid proxy URL: {proxy_str}")))?;
        proxy = TaskProxy(Some(hs_m3u8_core::Proxy::Url(parsed)));
    }
    if let Some(limit_str) = map.get("max-download-limit").and_then(Value::as_str) {
        max_download_limit =
            parse_aria2_speed_limit(limit_str)?.and_then(std::num::NonZeroU64::new);
    }
    if let Some(pause_val) = map.get("pause") {
        pause = match pause_val {
            Value::Bool(b) => *b,
            Value::String(s) => s.eq_ignore_ascii_case("true"),
            _ => false,
        };
    }
    Ok(ParsedAddOptions {
        folder,
        out,
        headers,
        proxy,
        max_download_limit,
        pause,
    })
}

async fn handle_add_uri(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let uris = args.first().and_then(Value::as_array).ok_or_else(|| {
        (
            -32602,
            "aria2.addUri requires a non-empty array of URIs".to_owned(),
        )
    })?;
    let first_uri = uris
        .first()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                -32602,
                "aria2.addUri requires a non-empty URI string".to_owned(),
            )
        })?;

    let url = hs_m3u8_core::Url::parse(first_uri)
        .map_err(|_| (-32602, format!("Invalid URI: {first_uri}")))?;
    if !matches!(url.scheme(), "http" | "https" | "magnet") {
        return Err((
            -32602,
            format!(
                "Unsupported URI scheme '{}' (only http, https, and magnet are permitted)",
                url.scheme()
            ),
        ));
    }

    let default_folder = ctx.effective_default_folder();
    let opts = parse_aria2_options(&default_folder, args.get(1))?;
    let intake = Intake {
        url,
        headers: opts.headers,
        post_body: None,
        folder: opts.folder,
    };
    let add_options = solen_app::AddOptions {
        suggested_filename: opts.out,
        proxy: opts.proxy,
        speed_limit: opts.max_download_limit,
        start_paused: opts.pause,
        postprocess: None,
    };
    let now = current_unix_secs();
    let task = ctx
        .handle
        .add_with_options(intake, add_options, now)
        .await
        .map_err(|e| (-32603, format!("Task creation failed: {e}")))?
        .map_err(|e| (1, e.to_string()))?;
    Ok(Value::String(task_to_gid(task.id)))
}

struct TempTorrentGuard(PathBuf);

impl Drop for TempTorrentGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_private_torrent(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

async fn handle_add_torrent(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let b64 = args.first().and_then(Value::as_str).ok_or_else(|| {
        (
            -32602,
            "aria2.addTorrent requires base64 torrent data".to_owned(),
        )
    })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| (-32602, "Invalid base64 torrent payload".to_owned()))?;
    if bytes.is_empty() || bytes.len() > MAX_TORRENT_BYTES {
        return Err((
            -32602,
            "Torrent payload size out of allowed bounds".to_owned(),
        ));
    }
    let default_folder = ctx.effective_default_folder();
    let opts = parse_aria2_options(&default_folder, args.get(2))?;

    let torrent_dir = ctx.temp_dir.join("aria2-torrents");
    std::fs::create_dir_all(&torrent_dir)
        .map_err(|e| (-32603, format!("Failed to prepare torrent temp dir: {e}")))?;
    let mut rand_bytes = [0u8; 8];
    getrandom::fill(&mut rand_bytes)
        .map_err(|e| (-32603, format!("Failed to generate temp filename: {e}")))?;
    let name: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let torrent_path = torrent_dir.join(format!("{name}.torrent"));
    write_private_torrent(&torrent_path, &bytes)
        .map_err(|e| (-32603, format!("Failed to write torrent file: {e}")))?;
    let _temp_guard = TempTorrentGuard(torrent_path.clone());
    let file_url = hs_m3u8_core::Url::from_file_path(&torrent_path)
        .map_err(|()| (-32603, "Failed to build file URL for torrent".to_owned()))?;
    let intake = Intake {
        url: file_url,
        headers: Vec::new(),
        post_body: None,
        folder: opts.folder,
    };
    let add_options = solen_app::AddOptions {
        suggested_filename: opts.out,
        proxy: TaskProxy::default(),
        speed_limit: opts.max_download_limit,
        start_paused: opts.pause,
        postprocess: None,
    };
    let now = current_unix_secs();
    let task = ctx
        .handle
        .add_with_options(intake, add_options, now)
        .await
        .map_err(|e| (-32603, format!("Torrent task creation failed: {e}")))?
        .map_err(|e| (1, e.to_string()))?;
    Ok(Value::String(task_to_gid(task.id)))
}

fn handle_tell_status(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let gid = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "Missing GID".to_owned()))?;
    let id = gid_to_task(gid)?;
    let task = ctx.handle.task(id).map_err(|e| (1, e.to_string()))?;
    Ok(task_to_aria2_status(&task))
}

fn handle_tell_active(ctx: &Aria2Context) -> Result<Value, (i64, String)> {
    let tasks = ctx.handle.tasks().map_err(|e| (1, e.to_string()))?;
    let active: Vec<Value> = tasks
        .iter()
        .filter(|t| matches!(t.status, Status::Running | Status::Preparing))
        .map(task_to_aria2_status)
        .collect();
    Ok(Value::Array(active))
}

fn handle_tell_waiting(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let (offset, num) = parse_offset_num(args)?;
    let tasks = ctx.handle.tasks().map_err(|e| (1, e.to_string()))?;
    let waiting: Vec<Value> = tasks
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                Status::Queued | Status::Paused | Status::Waiting(_)
            )
        })
        .skip(offset)
        .take(num)
        .map(task_to_aria2_status)
        .collect();
    Ok(Value::Array(waiting))
}

fn handle_tell_stopped(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let (offset, num) = parse_offset_num(args)?;
    let tasks = ctx.handle.tasks().map_err(|e| (1, e.to_string()))?;
    let stopped: Vec<Value> = tasks
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                Status::Done | Status::Failed(_) | Status::DiscardUnfinished
            )
        })
        .skip(offset)
        .take(num)
        .map(task_to_aria2_status)
        .collect();
    Ok(Value::Array(stopped))
}

fn handle_pause(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let gid = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "Missing GID".to_owned()))?;
    let id = gid_to_task(gid)?;
    ctx.handle.pause(id);
    Ok(Value::String(task_to_gid(id)))
}

fn handle_unpause(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let gid = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "Missing GID".to_owned()))?;
    let id = gid_to_task(gid)?;
    ctx.handle.resume(id).map_err(|e| (1, e.to_string()))?;
    Ok(Value::String(task_to_gid(id)))
}

async fn handle_remove(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let gid = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "Missing GID".to_owned()))?;
    let id = gid_to_task(gid)?;
    ctx.handle
        .discard(id)
        .await
        .map_err(|e| (-32603, e.to_string()))?
        .map_err(|e| (1, e.to_string()))?;
    Ok(Value::String(task_to_gid(id)))
}

async fn handle_remove_result(ctx: &Aria2Context, args: &[Value]) -> Result<Value, (i64, String)> {
    let gid = args
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "Missing GID".to_owned()))?;
    let id = gid_to_task(gid)?;
    ctx.handle
        .forget(id)
        .await
        .map_err(|e| (-32603, e.to_string()))?
        .map_err(|e| (1, e.to_string()))?;
    Ok(Value::String("OK".to_owned()))
}

fn parse_offset_num(args: &[Value]) -> Result<(usize, usize), (i64, String)> {
    let offset = args.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
    let num = args.get(1).and_then(Value::as_u64).unwrap_or(100).min(1000) as usize;
    Ok((offset, num))
}

fn task_to_aria2_status(task: &Task) -> Value {
    let (status_str, error_code, error_message) = match &task.status {
        Status::Running | Status::Preparing => ("active", None, None),
        Status::Queued => ("waiting", None, None),
        Status::Paused | Status::Waiting(_) => ("paused", None, None),
        Status::Done => ("complete", Some("0"), None),
        Status::Failed(f) => ("error", Some("1"), Some(f.message.as_str())),
        Status::DiscardUnfinished => ("removed", Some("1"), Some("Incomplete discard")),
    };
    let total_length = task
        .result
        .as_ref()
        .map(|r| r.bytes)
        .or_else(|| task.spec.file().and_then(|f| f.expected.length))
        .unwrap_or(0);
    let completed_length = if task.status == Status::Done {
        total_length
    } else {
        task.web_saved_bytes
    };
    let output_path = task
        .spec
        .outputs()
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let dir = task
        .spec
        .outputs()
        .first()
        .and_then(|p| p.parent())
        .map(|p| p.display().to_string())
        .or_else(|| task.spec.pending().map(|p| p.folder.display().to_string()))
        .unwrap_or_default();

    let mut map = serde_json::Map::new();
    map.insert("gid".to_owned(), Value::String(task_to_gid(task.id)));
    map.insert("status".to_owned(), Value::String(status_str.to_owned()));
    map.insert(
        "totalLength".to_owned(),
        Value::String(total_length.to_string()),
    );
    map.insert(
        "completedLength".to_owned(),
        Value::String(completed_length.to_string()),
    );
    map.insert("uploadLength".to_owned(), Value::String("0".to_owned()));
    map.insert("downloadSpeed".to_owned(), Value::String("0".to_owned()));
    map.insert("uploadSpeed".to_owned(), Value::String("0".to_owned()));
    map.insert("dir".to_owned(), Value::String(dir));
    map.insert(
        "files".to_owned(),
        json!([{
            "index": "1",
            "path": output_path,
            "length": total_length.to_string(),
            "completedLength": completed_length.to_string(),
            "selected": "true",
            "uris": [{
                "uri": task.spec.url.as_str(),
                "status": if task.status == Status::Done { "used" } else { "waiting" },
            }],
        }]),
    );
    if let Some(code) = error_code {
        map.insert("errorCode".to_owned(), Value::String(code.to_owned()));
    }
    if let Some(msg) = error_message {
        map.insert("errorMessage".to_owned(), Value::String(msg.to_owned()));
    }
    Value::Object(map)
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn current_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_verification_is_strict_and_constant_time() {
        assert!(verify_secret_owned("my-secret-123", vec![]).is_err());
        assert!(verify_secret_owned("my-secret-123", vec![json!("token:wrong")]).is_err());
        assert!(verify_secret_owned("my-secret-123", vec![json!("my-secret-123")]).is_err());
        let rest = verify_secret_owned(
            "my-secret-123",
            vec![json!("token:my-secret-123"), json!(["https://a.example/f"])],
        )
        .unwrap();
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn dir_and_out_validators_block_traversal_and_unsafe_paths() {
        let abs_dir = std::env::temp_dir().join("solen-aria2-downloads");
        let traversal_dir = std::env::temp_dir().join("..").join("etc");
        assert!(validate_dir("relative/path").is_err());
        assert!(validate_dir(&traversal_dir.to_string_lossy()).is_err());
        assert!(validate_dir(&abs_dir.to_string_lossy()).is_ok());

        assert!(validate_out_filename("../evil.sh").is_err());
        assert!(validate_out_filename("sub/file.bin").is_err());
        assert!(validate_out_filename("sub\\file.bin").is_err());
        assert!(validate_out_filename("C:evil.txt").is_err());
        assert!(validate_out_filename("..").is_err());
        assert_eq!(validate_out_filename("archive.zip").unwrap(), "archive.zip");
        assert_eq!(
            validate_out_filename("archive..v2.zip").unwrap(),
            "archive..v2.zip"
        );
    }

    #[test]
    fn gid_roundtrips_with_task_id() {
        let gid = task_to_gid(TaskId(42));
        assert_eq!(gid, "000000000000002a");
        assert_eq!(gid_to_task(&gid).unwrap(), TaskId(42));
        assert!(gid_to_task("not-hex").is_err());
        assert!(gid_to_task("0000000000000000").is_err());
    }
}
