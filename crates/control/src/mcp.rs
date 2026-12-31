//! 默认关闭的分权本机 MCP（Model Context Protocol，JSON-RPC 2.0）服务端与 `--mcp-stdio` 桥接器：
//!
//! 安全边界：
//! - 严格仅监听 `127.0.0.1:<port>`（绝不绑定 `0.0.0.0`），连接信息文件 `mcp.json` 权限仅限当前用户（`0o600` + ACL）；
//! - 强制独立高熵 MCP Bearer Token 常量时间鉴权，绝不复用主控制协议 Token；
//! - 强制校验 `Host` 与 `Origin` 为本机回环地址，防止 DNS Rebinding 与跨站网页窃权；
//! - 每次请求实时读取持久化设置，默认全关；三级独立权限开关（`mcp_allow_query` / `mcp_allow_search` /
//!   `mcp_allow_create`）分别门控对应工具组；
//! - 删除本地文件、安装/卸载/升级插件、修改安全设置、读取或授予插件账号凭据等高危操作绝不通过 MCP 自动执行，
//!   任何越权调用一律硬拒绝（JSON-RPC `-32003`）；
//! - 查询输出全程经 [`solen_app::redact`] 剥离 Cookie、Authorization、Token 与签名参数；
//! - 搜索/列表/详情/解析强制排除所有标记 `adult` 的插件或实例，并发聚合单源超时不阻塞；
//! - 创建下载强制支持 `idempotency_key` 与同归一化 URL 在途查重，防止客户端超时重试引发重复建单重下。

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use solen_app::plugin::{
    ContainerRef, GenericItem, GenericItemOpen, GenericListQuery, Op, StorageEntry,
};
use solen_app::redact::{redact_text_with_home, redact_url};
use solen_app::{Handle, PasteResolution, PluginInfo, Status, Task, TaskId};
use tokio::runtime::Runtime;
use tokio::sync::watch;

use crate::server::{StartError, forget, record};

fn redact_text(input: &str) -> String {
    static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    });
    redact_text_with_home(input, home.as_deref())
}

/// MCP 协议版本。
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
/// 单次 HTTP JSON-RPC 请求体上限（1 MiB）。
const MAX_MCP_BODY_BYTES: usize = 1024 * 1024;
/// 聚合搜索单源默认超时时间（毫秒）。
const DEFAULT_SEARCH_TIMEOUT_MS: u64 = 10_000;
/// 聚合搜索单源超时时间上限（毫秒）。
const MAX_SEARCH_TIMEOUT_MS: u64 = 30_000;
/// stdio 桥接向本机 HTTP 端点转发时的单次读写超时。
const STDIO_BRIDGE_TIMEOUT: Duration = Duration::from_secs(60);
/// stdio 桥接单次响应体读取上限（16 MiB，防异常响应 OOM）。
const STDIO_MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// 权限拒绝或越权操作返回的 JSON-RPC 2.0 自定义错误码。
pub const ERR_PERMISSION_DENIED: i64 = -32003;
/// MCP 服务未就绪或宿主未启动错误码。
pub const ERR_UNAVAILABLE: i64 = -32001;

/// 启动本机分权 MCP Server 所需参数。
pub struct McpOptions {
    /// 监听端口（0 为系统分配）
    pub port: u16,
    /// 独立高熵 MCP Bearer 令牌（严禁复用主控制协议令牌）
    pub token: String,
    /// 运行期间端口、令牌与进程号写入的连接信息文件（`<data_dir>/mcp.json`，仅本人可读写）
    pub file: PathBuf,
}

/// 运行中的本机分权 MCP Server；释放即优雅停机并删除 `mcp.json`。
pub struct McpServer {
    runtime: Option<Runtime>,
    port: u16,
    file: PathBuf,
    stop: watch::Sender<bool>,
}

#[derive(Clone)]
struct McpContext {
    handle: Handle,
    token: String,
}

impl McpServer {
    /// 严格在 `127.0.0.1:<port>` 上启动 MCP Streamable HTTP 服务端并原子写入 `mcp.json`。
    /// 不能在 tokio 运行时内调用。
    pub fn start(handle: Handle, options: McpOptions) -> Result<Self, StartError> {
        if options.token.len() < 8 {
            return Err(StartError::Other(
                "MCP Bearer 令牌长度至少为 8 个字符".to_owned(),
            ));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.port)).map_err(|cause| {
            StartError::Port {
                port: options.port,
                cause,
            }
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|cause| StartError::Other(format!("无法设置非阻塞监听：{cause}")))?;
        let port = listener
            .local_addr()
            .map_err(|cause| StartError::Other(format!("无法读取 MCP 监听端口：{cause}")))?
            .port();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("solen-mcp")
            .enable_all()
            .build()
            .map_err(|cause| StartError::Other(format!("无法启动 MCP 运行时：{cause}")))?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener)
                .map_err(|cause| StartError::Other(format!("无法接管 MCP 监听端口：{cause}")))?
        };
        record(&options.file, port, &options.token).map_err(|cause| {
            StartError::Other(format!("无法写入 {}：{cause}", options.file.display()))
        })?;
        let (stop, mut stopped) = watch::channel(false);
        let ctx = Arc::new(McpContext {
            handle,
            token: options.token,
        });
        let router = Router::new()
            .route("/mcp", post(handle_mcp_post))
            .route("/mcp", get(handle_mcp_method_not_allowed))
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
            file: options.file,
            stop,
        })
    }

    /// 实际监听的本机回环端口。
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let _ = forget(&self.file);
        if let Some(runtime) = self.runtime.take() {
            // 移交独立短线程有界收尾；极端资源耗尽建线程失败时自动在闭包释放时转后台清理，绝不阻塞 GPUI 主线程
            let _ = std::thread::Builder::new()
                .name("solen-mcp-stop".to_owned())
                .spawn(move || runtime.shutdown_timeout(Duration::from_secs(2)));
        }
    }
}

async fn handle_mcp_method_not_allowed(headers: HeaderMap) -> Response {
    if !validate_loopback_host(&headers) || !validate_mcp_origin(&headers) {
        return (StatusCode::FORBIDDEN, "Forbidden host or origin").into_response();
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "Use POST /mcp for JSON-RPC 2.0 requests",
    )
        .into_response()
}

async fn handle_mcp_post(
    State(ctx): State<Arc<McpContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // 1. 严格校验 Host 与 Origin 防 DNS Rebinding / 跨站网页访问
    if !validate_loopback_host(&headers) {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(rpc_error(Value::Null, -32600, "Forbidden host")),
        )
            .into_response();
    }
    if !validate_mcp_origin(&headers) {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(rpc_error(Value::Null, -32600, "Forbidden origin")),
        )
            .into_response();
    }
    // 2. 独立高熵 MCP Bearer Token 常量时间鉴权
    if !verify_bearer_token(&headers, &ctx.token) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer realm=\"solen-mcp\"")],
            axum::Json(rpc_error(
                Value::Null,
                -32001,
                "Unauthorized: valid MCP Bearer token required",
            )),
        )
            .into_response();
    }
    if body.len() > MAX_MCP_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(rpc_error(Value::Null, -32600, "Request body too large")),
        )
            .into_response();
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => {
            return (
                StatusCode::OK,
                axum::Json(rpc_error(
                    Value::Null,
                    -32700,
                    &format!("Parse error: {err}"),
                )),
            )
                .into_response();
        }
    };
    match dispatch_mcp_json(&ctx, parsed).await {
        Some(response) => (StatusCode::OK, axum::Json(response)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// 处理单条或批量 JSON-RPC 2.0 MCP 消息；通知类消息返回 `None`（HTTP 202）。
async fn dispatch_mcp_json(ctx: &McpContext, payload: Value) -> Option<Value> {
    if let Value::Array(items) = payload {
        if items.is_empty() {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        }
        if items.len() > 32 {
            return Some(rpc_error(
                Value::Null,
                -32600,
                "Batch size exceeds maximum of 32 requests",
            ));
        }
        let mut responses = Vec::new();
        for item in items {
            if let Some(resp) = dispatch_single(ctx, item).await {
                responses.push(resp);
            }
        }
        return if responses.is_empty() {
            None
        } else {
            Some(Value::Array(responses))
        };
    }
    dispatch_single(ctx, payload).await
}

async fn dispatch_single(ctx: &McpContext, message: Value) -> Option<Value> {
    let Value::Object(map) = message else {
        return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
    };
    let id = map.get("id").cloned();
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid jsonrpc version",
        ));
    }
    let Some(method) = map.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Missing method",
        ));
    };
    let params = map.get("params").cloned().unwrap_or_else(|| json!({}));

    // JSON-RPC 通知（无 id 或 notifications/*）：不返回响应体
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let req_id = id.unwrap_or(Value::Null);

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "solen-mcp",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Solen local least-privilege MCP server. Permissions (query/search/create) are disabled by default and controlled independently in Solen Settings -> External Control. High-risk operations (deleting local files, installing/removing plugins, changing security settings, reading credentials) are strictly prohibited."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => handle_tools_list(ctx),
        "tools/call" => handle_tools_call(ctx, params).await,
        other => Err((
            -32601,
            format!("Method '{other}' is not supported by solen-mcp"),
        )),
    };

    Some(match result {
        Ok(value) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": value,
        }),
        Err((code, msg)) => rpc_error(req_id, code, &msg),
    })
}

fn handle_tools_list(ctx: &McpContext) -> Result<Value, (i64, String)> {
    let settings = ctx
        .handle
        .settings()
        .map_err(|err| (-32603, format!("Failed to read settings: {err}")))?;
    if !settings.mcp_enabled {
        return Err((
            ERR_PERMISSION_DENIED,
            "MCP server is disabled in Solen settings".to_owned(),
        ));
    }
    let mut tools = Vec::new();
    if settings.mcp_allow_query {
        tools.push(json!({
            "name": "solen_summary",
            "description": "Return overall Solen task counts by status and enabled MCP permission flags (credentials and tokens are never returned).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "solen_list_tasks",
            "description": "List Solen download tasks with redacted URLs and sanitized errors (no cookies, tokens, or private account details).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": ["preparing", "running", "queued", "paused", "waiting", "done", "failed"]
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200
                    }
                },
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "solen_get_task",
            "description": "Get detailed status and progress of a single Solen download task (fully redacted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "integer", "minimum": 1 }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }
        }));
    }
    if settings.mcp_allow_search {
        tools.push(json!({
            "name": "solen_search",
            "description": "Search enabled non-adult Solen plugins (fan-out with per-source timeout isolation; adult-flagged instances are strictly excluded).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "plugin_id": { "type": "string" },
                    "cursor": { "type": "string" },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 30000 }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "solen_list",
            "description": "List items from an enabled non-adult Solen plugin (storage_roots, storage_list, or generic_list).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "plugin_id": { "type": "string", "minLength": 1 },
                    "kind": { "type": "string", "enum": ["storage_roots", "storage_list", "generic_list"] },
                    "account_id": { "type": "string" },
                    "root": { "type": "string" },
                    "path": { "type": "string" },
                    "target": { "type": "string" },
                    "cursor": { "type": "string" }
                },
                "required": ["plugin_id", "kind"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "solen_detail",
            "description": "Fetch item/container detail from an enabled non-adult Solen plugin.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "plugin_id": { "type": "string", "minLength": 1 },
                    "target": { "type": "string", "minLength": 1 },
                    "account_id": { "type": "string" },
                    "cursor": { "type": "string" }
                },
                "required": ["plugin_id", "target"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "solen_resolve_url",
            "description": "Inspect and resolve a URL using enabled non-adult Solen plugins without starting a download (sensitive headers are stripped).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "minLength": 1 },
                    "preferred_plugin": { "type": "string" }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }));
    }
    if settings.mcp_allow_create {
        tools.push(json!({
            "name": "solen_create_download",
            "description": "Idempotently create a download task. Supports idempotency_key and deduplicates in-flight tasks with the same normalized URL to prevent duplicate downloads on timeout retry.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "minLength": 1 },
                    "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 128 },
                    "folder": { "type": "string" },
                    "filename": { "type": "string" },
                    "paused": { "type": "boolean" }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }));
    }
    Ok(json!({ "tools": tools }))
}

async fn handle_tools_call(ctx: &McpContext, params: Value) -> Result<Value, (i64, String)> {
    let settings = ctx
        .handle
        .settings()
        .map_err(|err| (-32603, format!("Failed to read settings: {err}")))?;
    if !settings.mcp_enabled {
        return Err((
            ERR_PERMISSION_DENIED,
            "MCP server is disabled in Solen settings".to_owned(),
        ));
    }
    let Value::Object(obj) = params else {
        return Err((-32602, "tools/call params must be an object".to_owned()));
    };
    let Some(name) = obj.get("name").and_then(Value::as_str) else {
        return Err((-32602, "tools/call requires string 'name'".to_owned()));
    };
    let args = obj
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    if !args.is_object() {
        return Err((
            -32602,
            "tools/call 'arguments' must be a JSON object".to_owned(),
        ));
    }

    let structured = match name {
        // 权限组 1：只读查询（脱敏）
        "solen_summary" => {
            if !settings.mcp_allow_query {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_query is disabled".to_owned(),
                ));
            }
            tool_summary(&ctx.handle, &settings)?
        }
        "solen_list_tasks" => {
            if !settings.mcp_allow_query {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_query is disabled".to_owned(),
                ));
            }
            tool_list_tasks(&ctx.handle, &args)?
        }
        "solen_get_task" => {
            if !settings.mcp_allow_query {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_query is disabled".to_owned(),
                ));
            }
            tool_get_task(&ctx.handle, &args)?
        }

        // 权限组 2：搜索 / 列表 / 详情 / 解析（强制排除 adult）
        "solen_search" => {
            if !settings.mcp_allow_search {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_search is disabled".to_owned(),
                ));
            }
            tool_search(&ctx.handle, &settings, &args).await?
        }
        "solen_list" => {
            if !settings.mcp_allow_search {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_search is disabled".to_owned(),
                ));
            }
            tool_list(&ctx.handle, &settings, &args).await?
        }
        "solen_detail" => {
            if !settings.mcp_allow_search {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_search is disabled".to_owned(),
                ));
            }
            tool_detail(&ctx.handle, &settings, &args).await?
        }
        "solen_resolve_url" => {
            if !settings.mcp_allow_search {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_search is disabled".to_owned(),
                ));
            }
            tool_resolve_url(&ctx.handle, &settings, &args).await?
        }

        // 权限组 3：幂等创建下载任务
        "solen_create_download" => {
            if !settings.mcp_allow_create {
                return Err((
                    ERR_PERMISSION_DENIED,
                    "Permission denied: mcp_allow_create is disabled".to_owned(),
                ));
            }
            tool_create_download(&ctx.handle, &args).await?
        }

        // 越权高危操作（场景 L）：删除本地文件、安装/卸载/升级插件、修改安全设置、读取/授予凭据等一律硬拒绝
        other => {
            return Err((
                ERR_PERMISSION_DENIED,
                format!(
                    "Permission denied: operation '{other}' is not permitted via MCP (destructive, plugin-management, security-setting, and credential operations require explicit user confirmation in Solen desktop UI)"
                ),
            ));
        }
    };

    let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| "{}".to_owned());
    Ok(json!({
        "content": [
            {
                "type": "text",
                "text": text
            }
        ],
        "structuredContent": structured,
        "isError": false
    }))
}

fn tool_summary(handle: &Handle, settings: &solen_app::Settings) -> Result<Value, (i64, String)> {
    let tasks = handle
        .tasks()
        .map_err(|err| (-32603, redact_text(&err.to_string())))?;
    let mut preparing = 0usize;
    let mut running = 0usize;
    let mut queued = 0usize;
    let mut paused = 0usize;
    let mut waiting = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    for task in &tasks {
        match task.status {
            Status::Preparing => preparing += 1,
            Status::Running => running += 1,
            Status::Queued => queued += 1,
            Status::Paused => paused += 1,
            Status::Waiting(_) => waiting += 1,
            Status::Done => done += 1,
            Status::Failed(_) | Status::DiscardUnfinished => failed += 1,
        }
    }
    let plugins = handle.plugins();
    let searchable_plugins: Vec<String> = plugins
        .iter()
        .filter(|p| {
            p.enabled
                && !is_plugin_marked_adult(p)
                && p.ops.contains(&Op::GenericSearch)
                && is_plugin_mcp_granted(p, settings, false, None)
        })
        .map(|p| p.id.clone())
        .collect();
    Ok(json!({
        "totalTasks": tasks.len(),
        "counts": {
            "preparing": preparing,
            "running": running,
            "queued": queued,
            "paused": paused,
            "waiting": waiting,
            "done": done,
            "failed": failed
        },
        "permissions": {
            "query": settings.mcp_allow_query,
            "search": settings.mcp_allow_search,
            "create": settings.mcp_allow_create,
            "allowLan": settings.mcp_allow_lan,
            "authorizedStorageCount": settings.mcp_storage_grants.len()
        },
        "searchablePlugins": searchable_plugins
    }))
}

fn tool_list_tasks(handle: &Handle, args: &Value) -> Result<Value, (i64, String)> {
    let status_filter = args.get("status").and_then(Value::as_str);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 200) as usize)
        .unwrap_or(50);
    let tasks = handle
        .tasks()
        .map_err(|err| (-32603, redact_text(&err.to_string())))?;
    let mut items = Vec::new();
    for task in tasks {
        let code = status_code(&task.status);
        if let Some(wanted) = status_filter
            && code != wanted
        {
            continue;
        }
        items.push(sanitized_task_json(&task, false));
        if items.len() >= limit {
            break;
        }
    }
    Ok(json!({
        "count": items.len(),
        "tasks": items
    }))
}

fn tool_get_task(handle: &Handle, args: &Value) -> Result<Value, (i64, String)> {
    let Some(id_num) = args.get("task_id").and_then(Value::as_i64) else {
        return Err((-32602, "task_id must be a positive integer".to_owned()));
    };
    if id_num <= 0 {
        return Err((-32602, "task_id must be a positive integer".to_owned()));
    }
    let id = TaskId(id_num);
    let task = handle
        .task(id)
        .map_err(|err| (-32602, redact_text(&err.to_string())))?;
    let mut detail = sanitized_task_json(&task, true);
    if let Value::Object(ref mut map) = detail
        && let Ok(files) = handle.cloud_files(id)
        && !files.is_empty()
    {
        let total = files.len();
        let done = files.iter().filter(|f| f.done).count();
        let skipped = files.iter().filter(|f| f.skipped).count();
        map.insert(
            "cloudFilesSummary".to_owned(),
            json!({ "total": total, "done": done, "skipped": skipped }),
        );
    }
    Ok(detail)
}

async fn tool_search(
    handle: &Handle,
    settings: &solen_app::Settings,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (-32602, "query must be a non-empty string".to_owned()))?;
    let plugin_filter = args
        .get("plugin_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cursor = args
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS)
        .clamp(100, MAX_SEARCH_TIMEOUT_MS);
    let timeout = Duration::from_millis(timeout_ms);

    let plugins = handle.plugins();
    let mut excluded_adult_count = 0usize;
    let mut targets: Vec<PluginInfo> = Vec::new();
    for plugin in plugins {
        if !plugin.enabled {
            continue;
        }
        let adult = is_plugin_marked_adult(&plugin);
        if let Some(wanted) = plugin_filter {
            if plugin.id != wanted {
                continue;
            }
            if adult {
                return Err((
                    ERR_PERMISSION_DENIED,
                    format!(
                        "Permission denied: plugin '{wanted}' is marked adult and excluded from MCP"
                    ),
                ));
            }
            if !plugin.ops.contains(&Op::GenericSearch) {
                return Err((
                    -32602,
                    format!("Plugin '{wanted}' does not support generic.search"),
                ));
            }
            ensure_mcp_storage_or_account_granted(handle, settings, wanted, false, None)?;
            targets.push(plugin);
            break;
        }
        if adult {
            excluded_adult_count += 1;
            continue;
        }
        if !is_plugin_mcp_granted(&plugin, settings, false, None) {
            continue;
        }
        if plugin.ops.contains(&Op::GenericSearch) {
            targets.push(plugin);
        }
    }

    if let Some(wanted) = plugin_filter
        && targets.is_empty()
    {
        return Err((
            -32602,
            format!("Plugin '{wanted}' is not enabled or not found"),
        ));
    }

    let mut set = tokio::task::JoinSet::new();
    for plugin in targets {
        let h = handle.clone();
        let pid = plugin.id.clone();
        let pname = plugin.name.clone();
        let q = query.to_owned();
        let cur = cursor.clone();
        set.spawn(async move {
            let fut = h.generic_search(&pid, None, q, BTreeMap::new(), cur);
            match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(Ok(page))) => (pid, pname, Ok(page)),
                Ok(Ok(Err(err))) => (pid, pname, Err(("error", redact_text(&err.to_string())))),
                Ok(Err(join_err)) => (
                    pid,
                    pname,
                    Err(("error", format!("task join error: {join_err}"))),
                ),
                Err(_) => (
                    pid,
                    pname,
                    Err(("timeout", format!("source timed out after {timeout_ms}ms"))),
                ),
            }
        });
    }

    let mut sources = Vec::new();
    let mut results = Vec::new();
    while let Some(joined) = set.join_next().await {
        let Ok((pid, pname, outcome)) = joined else {
            continue;
        };
        match outcome {
            Ok(page) => {
                let mut kept = 0usize;
                for section in page.sections {
                    for item in section.items {
                        if is_generic_item_adult(&item) {
                            excluded_adult_count += 1;
                            continue;
                        }
                        kept += 1;
                        results.push(sanitized_generic_item(&pid, &item));
                    }
                }
                sources.push(json!({
                    "pluginId": pid,
                    "pluginName": pname,
                    "status": "ok",
                    "count": kept,
                    "nextCursor": page.next_cursor.as_deref().map(redact_text)
                }));
            }
            Err((status, msg)) => {
                sources.push(json!({
                    "pluginId": pid,
                    "pluginName": pname,
                    "status": status,
                    "count": 0,
                    "error": msg
                }));
            }
        }
    }

    Ok(json!({
        "query": redact_text(query),
        "excludedAdultCount": excluded_adult_count,
        "untrustedExternalData": true,
        "sources": sources,
        "results": results
    }))
}

fn is_plugin_mcp_granted(
    plugin: &PluginInfo,
    settings: &solen_app::Settings,
    is_storage_op: bool,
    account_id: Option<&str>,
) -> bool {
    let clean_acc = account_id.map(str::trim).filter(|s| !s.is_empty());
    let has_secret_setting = plugin.settings.iter().any(|s| {
        matches!(s.def.kind, solen_app::plugin::SettingKind::Secret)
            && match &s.value {
                Value::Null => false,
                Value::String(v) => !v.trim().is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !o.is_empty(),
                _ => true,
            }
    });
    let requires_grant = is_storage_op
        || clean_acc.is_some()
        || plugin
            .provides
            .as_ref()
            .is_some_and(|p| p.storage.is_some())
        || !plugin.accounts.is_empty()
        || has_secret_setting;
    if !requires_grant {
        return true;
    }
    let grants = &settings.mcp_storage_grants;
    if let Some(acc) = clean_acc {
        let exact = format!("{}:{acc}", plugin.id);
        grants.iter().any(|g| g == &exact || g == &plugin.id)
    } else if let Some(default_acc) = plugin
        .accounts
        .iter()
        .find(|a| a.is_default)
        .or_else(|| plugin.accounts.first())
    {
        let exact = format!("{}:{}", plugin.id, default_acc.account_id);
        grants.iter().any(|g| g == &exact || g == &plugin.id)
    } else {
        grants.iter().any(|g| g == &plugin.id)
    }
}

fn ensure_mcp_storage_or_account_granted(
    handle: &Handle,
    settings: &solen_app::Settings,
    plugin_id: &str,
    is_storage_op: bool,
    account_id: Option<&str>,
) -> Result<(), (i64, String)> {
    let Some(plugin) = handle.plugins().into_iter().find(|p| p.id == plugin_id) else {
        return Err((-32602, format!("Plugin '{plugin_id}' not found")));
    };
    if !is_plugin_mcp_granted(&plugin, settings, is_storage_op, account_id) {
        return Err((
            ERR_PERMISSION_DENIED,
            format!(
                "Permission denied: private storage or account access for plugin '{plugin_id}' requires explicit user authorization in Solen Settings -> External Control"
            ),
        ));
    }
    Ok(())
}

async fn tool_list(
    handle: &Handle,
    settings: &solen_app::Settings,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let plugin_id = args
        .get("plugin_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (-32602, "plugin_id is required".to_owned()))?;
    let kind = args
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "kind is required".to_owned()))?;
    ensure_non_adult_enabled_plugin(handle, plugin_id)?;
    let account_id = args
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let is_storage_op = matches!(kind, "storage_roots" | "storage_list");
    ensure_mcp_storage_or_account_granted(
        handle,
        settings,
        plugin_id,
        is_storage_op,
        account_id.as_deref(),
    )?;
    let cursor = args
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::to_owned);

    match kind {
        "storage_roots" => {
            let roots = handle
                .storage_roots(plugin_id, account_id)
                .await
                .map_err(|e| (-32603, format!("task join error: {e}")))?
                .map_err(|e| (-32603, redact_text(&e.to_string())))?;
            let items: Vec<Value> = roots
                .into_iter()
                .map(|r| {
                    json!({
                        "id": redact_text(&r.id),
                        "name": redact_text(&r.name),
                        "kind": r.kind
                    })
                })
                .collect();
            Ok(json!({ "pluginId": plugin_id, "untrustedExternalData": true, "roots": items }))
        }
        "storage_list" => {
            let root = args
                .get("root")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("/")
                .to_owned();
            let out = handle
                .storage_list(plugin_id, account_id, root, path, cursor)
                .await
                .map_err(|e| (-32603, format!("task join error: {e}")))?
                .map_err(|e| (-32603, redact_text(&e.to_string())))?;
            let entries: Vec<Value> = out.entries.iter().map(sanitized_storage_entry).collect();
            Ok(json!({
                "pluginId": plugin_id,
                "untrustedExternalData": true,
                "nextCursor": out.next.as_deref().map(redact_text),
                "entries": entries
            }))
        }
        "generic_list" => {
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let page = handle
                .generic_list(
                    plugin_id,
                    account_id,
                    target,
                    GenericListQuery::default(),
                    cursor,
                )
                .await
                .map_err(|e| (-32603, format!("task join error: {e}")))?
                .map_err(|e| (-32603, redact_text(&e.to_string())))?;
            let items: Vec<Value> = page
                .sections
                .iter()
                .flat_map(|s| s.items.iter())
                .filter(|item| !is_generic_item_adult(item))
                .map(|item| sanitized_generic_item(plugin_id, item))
                .collect();
            Ok(json!({
                "pluginId": plugin_id,
                "untrustedExternalData": true,
                "nextCursor": page.next_cursor.as_deref().map(redact_text),
                "items": items
            }))
        }
        other => Err((-32602, format!("unsupported list kind '{other}'"))),
    }
}

async fn tool_detail(
    handle: &Handle,
    settings: &solen_app::Settings,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let plugin_id = args
        .get("plugin_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (-32602, "plugin_id is required".to_owned()))?;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (-32602, "target is required".to_owned()))?;
    ensure_non_adult_enabled_plugin(handle, plugin_id)?;
    let account_id = args
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    ensure_mcp_storage_or_account_granted(
        handle,
        settings,
        plugin_id,
        false,
        account_id.as_deref(),
    )?;
    let cursor = args
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let page = handle
        .generic_list(
            plugin_id,
            account_id,
            target.to_owned(),
            GenericListQuery::default(),
            cursor,
        )
        .await
        .map_err(|e| (-32603, format!("task join error: {e}")))?
        .map_err(|e| (-32603, redact_text(&e.to_string())))?;
    let items: Vec<Value> = page
        .sections
        .iter()
        .flat_map(|s| s.items.iter())
        .filter(|item| !is_generic_item_adult(item))
        .map(|item| sanitized_generic_item(plugin_id, item))
        .collect();
    Ok(json!({
        "pluginId": plugin_id,
        "target": redact_url_str(target),
        "untrustedExternalData": true,
        "nextCursor": page.next_cursor.as_deref().map(redact_text),
        "items": items
    }))
}

async fn tool_resolve_url(
    handle: &Handle,
    settings: &solen_app::Settings,
    args: &Value,
) -> Result<Value, (i64, String)> {
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (-32602, "url is required".to_owned()))?;
    let preferred = args
        .get("preferred_plugin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(pid) = preferred {
        ensure_non_adult_enabled_plugin(handle, pid)?;
        ensure_mcp_storage_or_account_granted(handle, settings, pid, false, None)?;
    }

    let all_plugins = handle.plugins();
    let adult_plugins: HashSet<String> = all_plugins
        .iter()
        .filter(|p| is_plugin_marked_adult(p))
        .map(|p| p.id.clone())
        .collect();
    let ungranted_plugins: HashSet<String> = all_plugins
        .iter()
        .filter(|p| !is_plugin_mcp_granted(p, settings, false, None))
        .map(|p| p.id.clone())
        .collect();
    let mut excluded_plugins = adult_plugins.clone();
    excluded_plugins.extend(ungranted_plugins.iter().cloned());

    // 在启动任何插件进程前前置预检 URL 归属：若命中的已安装插件均为 adult 或均未获私有账号/存储授权，直接硬拒绝
    if preferred.is_none()
        && let Ok(parsed_url) = hs_m3u8_core::Url::parse(url)
    {
        let matched = handle.match_plugins(&parsed_url);
        if !matched.installed.is_empty()
            && matched
                .installed
                .iter()
                .all(|pid| adult_plugins.contains(pid))
        {
            return Err((
                ERR_PERMISSION_DENIED,
                "Permission denied: matched adult-flagged plugin is excluded from MCP".to_owned(),
            ));
        }
        if !matched.installed.is_empty()
            && matched
                .installed
                .iter()
                .all(|pid| excluded_plugins.contains(pid))
        {
            let blocked_id = matched
                .installed
                .iter()
                .find(|pid| ungranted_plugins.contains(*pid))
                .unwrap_or(&matched.installed[0]);
            ensure_mcp_storage_or_account_granted(handle, settings, blocked_id, false, None)?;
        }
    }

    let resolved = handle
        .inspect_paste_excluding(url, preferred.map(str::to_owned), excluded_plugins.clone())
        .await
        .map_err(|e| (-32603, format!("task join error: {e}")))?
        .map_err(|e| (-32603, redact_text(&e.to_string())))?;

    let check_resolved_plugin = |pid: &str| -> Result<(), (i64, String)> {
        if adult_plugins.contains(pid) {
            return Err((
                ERR_PERMISSION_DENIED,
                "Permission denied: matched adult-flagged plugin is excluded from MCP".to_owned(),
            ));
        }
        ensure_mcp_storage_or_account_granted(handle, settings, pid, false, None)
    };

    match resolved {
        PasteResolution::PlainUrl { url } => Ok(json!({
            "kind": "plain_url",
            "url": redact_url_str(&url)
        })),
        PasteResolution::Drm { url, plugin_id } => {
            check_resolved_plugin(&plugin_id)?;
            Ok(json!({
                "kind": "drm",
                "pluginId": plugin_id,
                "url": redact_url_str(&url)
            }))
        }
        PasteResolution::DirectDownload {
            plugin_id, item, ..
        } => {
            check_resolved_plugin(&plugin_id)?;
            Ok(json!({
                "kind": "direct_download",
                "pluginId": plugin_id,
                "title": item.title.as_deref().map(redact_text),
                "url": redact_url_str(&item.url),
                "size": item.size,
                "expectedChecksum": item.expected_checksum
            }))
        }
        PasteResolution::DownloadBatch {
            plugin_id, items, ..
        } => {
            check_resolved_plugin(&plugin_id)?;
            let safe_items: Vec<Value> = items
                .into_iter()
                .map(|item| {
                    json!({
                        "title": item.title.as_deref().map(redact_text),
                        "url": redact_url_str(&item.url),
                        "size": item.size,
                        "expectedChecksum": item.expected_checksum
                    })
                })
                .collect();
            Ok(json!({
                "kind": "download_batch",
                "pluginId": plugin_id,
                "items": safe_items
            }))
        }
        PasteResolution::OpenContainer {
            plugin_id,
            container,
            ..
        } => {
            check_resolved_plugin(&plugin_id)?;
            let safe_container = match container {
                ContainerRef::Storage(s) => json!({
                    "kind": "storage",
                    "root": redact_text(&s.root),
                    "path": redact_text(&s.path)
                }),
                ContainerRef::Generic(g) => json!({
                    "kind": "generic",
                    "target": redact_url_str(&g.target)
                }),
                ContainerRef::Video(v) => json!({
                    "kind": "video",
                    "instance": v.instance.as_deref().map(redact_text),
                    "workId": redact_text(&v.work_id)
                }),
            };
            Ok(json!({
                "kind": "open_container",
                "pluginId": plugin_id,
                "container": safe_container
            }))
        }
        PasteResolution::Ambiguous {
            url,
            candidates,
            allow_plain_download,
        } => {
            let safe: Vec<Value> = candidates
                .into_iter()
                .filter(|c| !excluded_plugins.contains(&c.plugin_id))
                .map(|c| {
                    json!({
                        "pluginId": c.plugin_id,
                        "pluginName": c.plugin_name,
                        "protocol": c.protocol,
                        "hasProvides": c.has_provides
                    })
                })
                .collect();
            Ok(json!({
                "kind": "ambiguous",
                "url": redact_url_str(&url),
                "allowPlainDownload": allow_plain_download,
                "candidates": safe
            }))
        }
        PasteResolution::LegacyPlugin { url, plugin_id } => {
            check_resolved_plugin(&plugin_id)?;
            Ok(json!({
                "kind": "legacy_plugin",
                "pluginId": plugin_id,
                "url": redact_url_str(&url)
            }))
        }
    }
}

async fn tool_create_download(handle: &Handle, args: &Value) -> Result<Value, (i64, String)> {
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (-32602, "url is required".to_owned()))?
        .to_owned();
    let idempotency_key = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let folder = match args.get("folder").and_then(Value::as_str) {
        None => None,
        Some(raw) => {
            let path = PathBuf::from(raw.trim());
            if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err((
                    -32602,
                    "folder must be an absolute path without '..' segments".to_owned(),
                ));
            }
            Some(path)
        }
    };
    let filename = match args.get("filename").and_then(Value::as_str) {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed == "."
                || trimmed == ".."
                || trimmed.contains('/')
                || trimmed.contains('\\')
                || trimmed.contains(':')
                || trimmed.chars().any(char::is_control)
            {
                return Err((
                    -32602,
                    "filename contains illegal path characters".to_owned(),
                ));
            }
            Some(trimmed.to_owned())
        }
    };
    let paused = args.get("paused").and_then(Value::as_bool).unwrap_or(false);

    let outcome = handle
        .mcp_create_download(url, folder, filename, idempotency_key, paused)
        .await
        .map_err(|e| (-32603, format!("task join error: {e}")))?
        .map_err(|e| (-32602, redact_text(&e.to_string())))?;

    Ok(json!({
        "taskId": outcome.task.id.0,
        "title": redact_text(&outcome.task.spec.title),
        "status": status_code(&outcome.task.status),
        "url": redact_url(&outcome.task.spec.url),
        "deduplicated": outcome.deduplicated,
        "deduplicationReason": outcome.deduplication_reason
    }))
}

fn ensure_non_adult_enabled_plugin(handle: &Handle, plugin_id: &str) -> Result<(), (i64, String)> {
    let Some(plugin) = handle.plugins().into_iter().find(|p| p.id == plugin_id) else {
        return Err((-32602, format!("Plugin '{plugin_id}' not found")));
    };
    if !plugin.enabled {
        return Err((-32602, format!("Plugin '{plugin_id}' is disabled")));
    }
    if is_plugin_marked_adult(&plugin) {
        return Err((
            ERR_PERMISSION_DENIED,
            format!(
                "Permission denied: plugin '{plugin_id}' is marked adult and excluded from MCP"
            ),
        ));
    }
    Ok(())
}

/// 判定插件或其实例配置是否标记了 `adult` / `nsfw` / `18+`（强制从 MCP 全部搜索/浏览/解析结果中排除）。
fn is_plugin_marked_adult(plugin: &PluginInfo) -> bool {
    for setting in &plugin.settings {
        let key_lower = setting.def.key.to_ascii_lowercase();
        let is_adult_key = matches!(
            key_lower.as_str(),
            "adult" | "is_adult" | "adult_only" | "nsfw" | "r18" | "content_rating" | "rating"
        ) || key_lower.contains("adult");
        if is_adult_key {
            match &setting.value {
                Value::Bool(true) => return true,
                Value::String(s) => {
                    let v = s.trim().to_ascii_lowercase();
                    if matches!(
                        v.as_str(),
                        "true" | "1" | "yes" | "adult" | "nsfw" | "18+" | "r18"
                    ) {
                        return true;
                    }
                }
                Value::Number(n) if n.as_i64() == Some(1) => return true,
                _ => {}
            }
        }
        // 同时检查插件设置中 JSON 数组或对象形式的多实例字段（如 `instances: [{ ..., adult: true }]`）：
        // 只要存在任一标记为 adult 的实例，即排除该多实例源，防普通/成人混排绕过
        if let Value::Array(arr) = &setting.value
            && arr.iter().any(value_object_marked_adult)
        {
            return true;
        }
        if value_object_marked_adult(&setting.value) {
            return true;
        }
    }
    false
}

fn value_object_marked_adult(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("adult").and_then(Value::as_bool) == Some(true)
        || obj.get("nsfw").and_then(Value::as_bool) == Some(true)
        || obj.get("is_adult").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if let Some(rating) = obj
        .get("rating")
        .or_else(|| obj.get("content_rating"))
        .and_then(Value::as_str)
    {
        let r = rating.trim().to_ascii_lowercase();
        if matches!(r.as_str(), "adult" | "nsfw" | "18+" | "r18") {
            return true;
        }
    }
    false
}

fn is_generic_item_adult(item: &GenericItem) -> bool {
    item.badges.iter().any(|b| {
        let low = b.trim().to_ascii_lowercase();
        matches!(low.as_str(), "adult" | "nsfw" | "18+" | "r18" | "成人")
    })
}

fn redact_url_str(raw: &str) -> String {
    hs_m3u8_core::Url::parse(raw)
        .map(|u| redact_url(&u))
        .unwrap_or_else(|_| redact_text(raw))
}

fn sanitized_generic_item(plugin_id: &str, item: &GenericItem) -> Value {
    let open = match &item.open {
        GenericItemOpen::Page { target } => {
            json!({ "kind": "page", "target": redact_url_str(target) })
        }
        GenericItemOpen::Expand { target } => {
            json!({ "kind": "expand", "target": redact_url_str(target) })
        }
        GenericItemOpen::Download {
            url,
            expected_checksum,
            ..
        } => json!({
            "kind": "download",
            "url": url.as_deref().map(redact_url_str),
            "expectedChecksum": expected_checksum
        }),
    };
    let badges: Vec<String> = item.badges.iter().map(|b| redact_text(b)).collect();
    json!({
        "pluginId": plugin_id,
        "id": redact_text(&item.id),
        "title": redact_text(&item.title),
        "subtitle": item.subtitle.as_deref().map(redact_text),
        "badges": badges,
        "open": open
    })
}

fn sanitized_storage_entry(entry: &StorageEntry) -> Value {
    json!({
        "name": redact_text(&entry.name),
        "path": redact_text(&entry.path),
        "kind": if entry.dir { "dir" } else { "file" },
        "size": entry.size,
        "modifiedAt": entry.mtime
    })
}

fn status_code(status: &Status) -> &'static str {
    match status {
        Status::Preparing => "preparing",
        Status::Running => "running",
        Status::Queued => "queued",
        Status::Paused => "paused",
        Status::Waiting(_) => "waiting",
        Status::Done => "done",
        Status::Failed(_) | Status::DiscardUnfinished => "failed",
    }
}

fn sanitized_task_json(task: &Task, include_detail: bool) -> Value {
    let kind = match &task.spec.kind {
        solen_app::Kind::Pending(_) => "pending",
        solen_app::Kind::Hls(_) => "hls",
        solen_app::Kind::FlvLive(_) => "flv_live",
        solen_app::Kind::File(_) => "file",
        solen_app::Kind::Torrent(_) => "torrent",
        solen_app::Kind::Web(_) => "web",
        solen_app::Kind::Cloud(_) => "cloud",
    };
    let failure = match &task.status {
        Status::Failed(f) => Some(json!({
            "kind": format!("{:?}", f.kind),
            "message": redact_text(&f.message)
        })),
        _ => None,
    };
    let waiting_for = match &task.status {
        Status::Waiting(ask) => Some(ask.code()),
        _ => None,
    };
    let mut obj = json!({
        "taskId": task.id.0,
        "title": redact_text(&task.spec.title),
        "kind": kind,
        "status": status_code(&task.status),
        "url": redact_url(&task.spec.url),
        "createdAt": task.created_at,
        "finishedAt": task.finished_at,
        "waitingFor": waiting_for,
        "failure": failure
    });
    if include_detail && let Value::Object(ref mut map) = obj {
        map.insert("activeMs".to_owned(), json!(task.active.as_millis() as u64));
        if let Some(finished) = &task.result {
            map.insert("finishedBytes".to_owned(), json!(finished.bytes));
        }
    }
    obj
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// 校验 HTTP `Host` 仅允许本机回环地址，防止 DNS Rebinding。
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

/// 校验全部 `Origin` 请求头：无 `Origin`（本地 CLI / MCP 客户端）直接放行；存在时所有值均须为本机回环来源。
fn validate_mcp_origin(headers: &HeaderMap) -> bool {
    for raw in headers.get_all(header::ORIGIN) {
        let Ok(origin) = raw.to_str() else {
            return false;
        };
        let Ok(parsed) = hs_m3u8_core::Url::parse(origin.trim()) else {
            return false;
        };
        let ok = matches!(parsed.scheme(), "http" | "https")
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if !ok {
            return false;
        }
    }
    true
}

/// 常量时间校验 `Authorization: Bearer <token>`。
fn verify_bearer_token(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(token) = raw.trim().strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    let mut diff = len_diff;
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// `solen --mcp-stdio` 标准输入输出桥接入口：
/// 从 `stdin` 逐行读取 MCP JSON-RPC 2.0 请求，读取 `mcp_file`（`<data_dir>/mcp.json`）中的本机回环端口与
/// 独立 MCP Bearer 令牌，转发至运行中的 Solen 桌面宿主 `POST /mcp`，将响应逐行写回 `stdout`。
pub fn run_mcp_stdio_bridge(mcp_file: &Path) -> i32 {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut out = stdout.lock();
    run_mcp_stdio_bridge_io(mcp_file, &mut reader, &mut out)
}

/// 可测试的 stdio 桥接核心循环（接受任意 `BufRead` / `Write`，支持单条与 JSON-RPC 2.0 批量数组，限单行与响应体上限）。
pub fn run_mcp_stdio_bridge_io<R: std::io::BufRead, W: std::io::Write>(
    mcp_file: &Path,
    reader: &mut R,
    writer: &mut W,
) -> i32 {
    let mut raw_buf = Vec::new();
    loop {
        raw_buf.clear();
        let mut limited = reader.take((MAX_MCP_BODY_BYTES + 1) as u64);
        match limited.read_until(b'\n', &mut raw_buf) {
            Ok(0) => return 0,
            Ok(n) if n > MAX_MCP_BODY_BYTES => {
                // 分块限额排干剩余超长行，防止无换行巨行耗尽内存
                let mut sink = Vec::new();
                while !raw_buf.ends_with(b"\n") {
                    sink.clear();
                    match reader.take(64 * 1024).read_until(b'\n', &mut sink) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if sink.ends_with(b"\n") => break,
                        Ok(_) => {}
                    }
                }
                let resp = rpc_error(Value::Null, -32600, "Request line exceeds 1 MiB limit");
                if writeln!(writer, "{resp}").is_err() || writer.flush().is_err() {
                    return 1;
                }
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "solen-mcp-stdio read error: {err}");
                return 1;
            }
        }
        let Ok(line) = std::str::from_utf8(&raw_buf) else {
            let resp = rpc_error(Value::Null, -32700, "Parse error: invalid UTF-8");
            if writeln!(writer, "{resp}").is_err() || writer.flush().is_err() {
                return 1;
            }
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let resp = rpc_error(Value::Null, -32700, &format!("Parse error: {err}"));
                if writeln!(writer, "{resp}").is_err() || writer.flush().is_err() {
                    return 1;
                }
                continue;
            }
        };
        let (req_id, is_notification) = match &parsed {
            Value::Array(items) => {
                let all_notif = !items.is_empty() && items.iter().all(is_jsonrpc_notification);
                (None, all_notif)
            }
            other => (other.get("id").cloned(), is_jsonrpc_notification(other)),
        };

        match forward_to_local_mcp(mcp_file, trimmed.as_bytes()) {
            Ok(Some(body)) => {
                if !is_notification {
                    let single_line = body.trim();
                    if !single_line.is_empty()
                        && (writeln!(writer, "{single_line}").is_err() || writer.flush().is_err())
                    {
                        return 1;
                    }
                }
            }
            Ok(None) => {}
            Err(msg) => {
                if !is_notification {
                    let resp = rpc_error(req_id.unwrap_or(Value::Null), ERR_UNAVAILABLE, &msg);
                    if writeln!(writer, "{resp}").is_err() || writer.flush().is_err() {
                        return 1;
                    }
                }
            }
        }
    }
}

fn is_jsonrpc_notification(val: &Value) -> bool {
    val.get("id").is_none()
        || val
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with("notifications/"))
}

fn read_mcp_connection(mcp_file: &Path) -> Result<(u16, String), String> {
    let raw = std::fs::read_to_string(mcp_file).map_err(|_| {
        format!(
            "Solen 本机 MCP Server 未运行或未开启（找不到 {}）。请在 Solen 桌面端「设置 → 外部控制」中启用本机 MCP Server。",
            mcp_file.display()
        )
    })?;
    let val: Value =
        serde_json::from_str(&raw).map_err(|err| format!("mcp.json 格式无效：{err}"))?;
    let port = val
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| "mcp.json 缺少有效 port".to_owned())?;
    let token = val
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| t.len() >= 8)
        .ok_or_else(|| "mcp.json 缺少有效 token".to_owned())?
        .to_owned();
    Ok((port, token))
}

fn forward_to_local_mcp(mcp_file: &Path, body: &[u8]) -> Result<Option<String>, String> {
    let (port, token) = read_mcp_connection(mcp_file)?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|err| {
        format!(
            "无法连接本机 Solen MCP Server (127.0.0.1:{port})：{err}。请确认 Solen 桌面端正在运行且已开启 MCP Server。"
        )
    })?;
    let _ = stream.set_read_timeout(Some(STDIO_BRIDGE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(STDIO_BRIDGE_TIMEOUT));

    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|err| format!("发送请求到 Solen MCP Server 失败：{err}"))?;

    let mut raw_resp = Vec::new();
    stream
        .take(STDIO_MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut raw_resp)
        .map_err(|err| format!("读取 Solen MCP Server 响应失败：{err}"))?;
    if raw_resp.len() as u64 > STDIO_MAX_RESPONSE_BYTES {
        return Err("Solen MCP Server 响应超过大小上限".to_owned());
    }

    let Some(split) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("Solen MCP Server 返回了无效的 HTTP 响应".to_owned());
    };
    let head = std::str::from_utf8(&raw_resp[..split])
        .map_err(|_| "Solen MCP Server 返回了非 UTF-8 响应头".to_owned())?;
    let status_code: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(500);
    let body_bytes = &raw_resp[split + 4..];
    if status_code == 202 {
        return Ok(None);
    }
    let is_chunked = head.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    let decoded = if is_chunked {
        decode_chunked_body(body_bytes)?
    } else {
        body_bytes.to_vec()
    };
    let text = String::from_utf8(decoded)
        .map_err(|_| "Solen MCP Server 返回了非 UTF-8 响应体".to_owned())?;
    if status_code == 401 {
        return Err("MCP Bearer 令牌鉴权失败，请检查 Solen 桌面端 MCP Server 状态".to_owned());
    }
    if !(200..300).contains(&status_code) {
        return Err(format!("Solen MCP Server 返回 HTTP {status_code}: {text}"));
    }
    Ok(Some(text))
}

fn decode_chunked_body(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        let Some(rel_end) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("无效的 chunked 响应".to_owned());
        };
        let size_str = std::str::from_utf8(&input[pos..pos + rel_end])
            .map_err(|_| "无效的 chunk 长度".to_owned())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| "无效的十六进制 chunk 长度".to_owned())?;
        pos += rel_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > input.len() {
            return Err("截断的 chunked 响应".to_owned());
        }
        out.extend_from_slice(&input[pos..pos + size]);
        pos += size;
        if input.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}
