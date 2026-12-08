//! JSON-RPC 2.0 的信封：读出请求，写出结果、错误与通知。不支持批量请求。

use serde_json::{Value, json};
use solen_app::{Error, TaskId};

/// 一条请求。
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// 字符串、数字或 null，答复原样带回；没写时为 None：照做而不答复
    pub id: Option<Value>,
    pub method: String,
    /// 没写时为空对象
    pub params: Value,
}

/// 请求没做成：错误码、固定的英文名与给人看的说明。
#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    pub code: i32,
    pub name: &'static str,
    pub text: String,
    /// 错误说的是哪个任务
    pub task: Option<TaskId>,
}

impl Fault {
    fn new(code: i32, name: &'static str, text: impl Into<String>) -> Fault {
        Fault {
            code,
            name,
            text: text.into(),
            task: None,
        }
    }

    fn invalid_request(text: &str) -> Fault {
        Fault::new(-32600, "invalid-request", text)
    }

    pub fn unknown_method(method: &str) -> Fault {
        Fault::new(-32601, "unknown-method", format!("没有方法 {method}"))
    }

    pub fn invalid_params(text: impl Into<String>) -> Fault {
        Fault::new(-32602, "invalid-params", text)
    }

    pub fn internal(text: impl Into<String>) -> Fault {
        Fault::new(-32603, "internal", text)
    }

    pub fn unauthorized(text: &str) -> Fault {
        Fault::new(-32001, "unauthorized", text)
    }

    pub fn full() -> Fault {
        Fault::new(-32002, "too-many-connections", "连接数已满")
    }
}

impl From<Error> for Fault {
    fn from(error: Error) -> Fault {
        let (code, name, task) = match &error {
            Error::InvalidInput(_) => (1, "invalid-input", None),
            Error::Store(_) => (2, "store", None),
            Error::Corrupt(_) => (3, "corrupt", None),
            Error::NotFound(id) => (4, "not-found", Some(*id)),
            Error::Running(id) => (5, "running", Some(*id)),
            Error::Discarding(id) => (6, "discarding", Some(*id)),
            Error::NotFinished(id) => (7, "not-finished", Some(*id)),
            Error::AlreadyDone(id) => (8, "already-done", Some(*id)),
            Error::NotHls(id) => (9, "not-hls", Some(*id)),
            Error::NoWorkDir(id) => (10, "no-work-dir", Some(*id)),
            Error::WorkDirLeft { id, .. } => (11, "work-dir-left", Some(*id)),
            Error::TimedOut { .. } => (12, "timed-out", None),
            Error::RecordNotDeleted { id, .. } => (13, "record-not-deleted", Some(*id)),
            Error::Closed => (14, "closed", None),
            Error::PathTaken(_) => (15, "path-taken", None),
            Error::DiscardUnfinished(id) => (16, "discard-unfinished", Some(*id)),
            Error::InUse(_) => (17, "in-use", None),
            Error::Core(_) => (18, "core", None),
            Error::Torrent(_) => (19, "torrent", None),
            Error::Update(_) => (20, "update", None),
            Error::UpdateStranded(_) => (21, "update-stranded", None),
            Error::Seeding(id) => (22, "seeding", Some(*id)),
            Error::TorrentTaken(id) => (23, "torrent-taken", Some(*id)),
            Error::ContentLeft { id, .. } => (24, "content-left", Some(*id)),
            Error::NotLoggedIn => (25, "not-logged-in", None),
            Error::PluginUnavailable => (26, "plugin-unavailable", None),
            Error::PluginNotFound(_) => (27, "plugin-not-found", None),
            Error::PluginBusy(_) => (28, "plugin-busy", None),
            Error::PluginIndex(_) => (29, "plugin-index", None),
            Error::PikPak(_) => (30, "pikpak", None),
            Error::Io { .. } => (31, "io", None),
            Error::Permissions { .. } => (32, "permissions", None),
            Error::Install(_) => (33, "install", None),
            Error::SitePlugin(_) => (34, "site-plugin", None),
        };
        Fault {
            code,
            name,
            text: error.to_string(),
            task,
        }
    }
}

/// 读不出的请求：答复要带的编号（认不出编号时为 null）与错误。
pub struct Unread {
    pub id: Value,
    pub fault: Fault,
}

/// 读出一条请求。
pub fn parse(text: &str) -> Result<Request, Box<Unread>> {
    let unread = |id: Option<Value>, fault| {
        Box::new(Unread {
            id: id.unwrap_or(Value::Null),
            fault,
        })
    };
    let value: Value = serde_json::from_str(text)
        .map_err(|error| unread(None, Fault::new(-32700, "parse", error.to_string())))?;
    let invalid = |id, text| Err(unread(id, Fault::invalid_request(text)));
    let Value::Object(mut fields) = value else {
        return invalid(None, "请求应为一个对象，不支持批量请求");
    };
    let id = fields.remove("id");
    if matches!(
        id,
        Some(Value::Bool(_) | Value::Array(_) | Value::Object(_))
    ) {
        return invalid(None, "id 应为字符串、数字或 null");
    }
    if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid(id, "jsonrpc 应为 \"2.0\"");
    }
    let Some(Value::String(method)) = fields.remove("method") else {
        return invalid(id, "method 应为字符串");
    };
    let params = match fields.remove("params") {
        None => json!({}),
        Some(params @ Value::Object(_)) => params,
        Some(_) => return invalid(id, "params 应为对象"),
    };
    Ok(Request { id, method, params })
}

/// 请求 `id` 的答复。
pub fn reply(id: &Value, result: Result<Value, Fault>) -> String {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(fault) => json!({ "jsonrpc": "2.0", "id": id, "error": error(&fault) }),
    }
    .to_string()
}

/// 错误在答复里的写法。
pub fn error(fault: &Fault) -> Value {
    json!({
        "code": fault.code,
        "message": fault.name,
        "data": { "text": fault.text, "task": fault.task.map(|id| id.0) },
    })
}

pub fn notification(method: &str, params: &Value) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}
