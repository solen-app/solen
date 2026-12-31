//! 协议第 2 版跨代际全局槽位互斥锁、全双工多路复用常驻子进程（`multiplex`）与两阶段取消/超时隔离。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::Deserialize;
use solen_sandbox::{Child, ChildStdin, ChildStdout, SpawnError, StdioMode};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{
    Notify, OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, mpsc, oneshot,
};
use tokio_util::sync::CancellationToken;

use crate::contracts::{ContractKind, runtime_hello_contracts};
use crate::host_ops::{HostOpFrame, HostOpsContext, extract_request_instance_hosts};
use crate::manifest::{
    LoadedPlugin, Manifest, Op, PROTOCOL_V2, PROTOCOL_V3, Permission, RuntimeKind, SessionMode,
    SessionScope, UI_VERSIONS,
};
use crate::protocol::{CookieReason, HelloAck, PluginError, WireError};
use crate::runner::{
    HELLO_TIMEOUT, QUICKJS_MEMORY_LIMIT_KB, QUICKJS_STACK_SIZE_KB, REPLY_LIMIT, STDERR_TAIL,
    STDERR_WAIT, STOP_WAIT, classify_spawn_error, clean_spawn_spec, materialize_qjs_sdk,
    materialize_sdk,
};

/// `login` / `browse` 打开会话（`event: "open"`）的单次请求终态限时（30 秒）。
pub const FLOW_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// `login` / `browse` 提交动作（`event: "submit"`）的单次请求终态限时（60 秒）。
pub const FLOW_SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);
/// `login` 二维码或 `browse` 首栏轮询（`event: "poll"`）的单次请求终态限时（15 秒）。
pub const FLOW_POLL_TIMEOUT: Duration = Duration::from_secs(15);
/// `login` / `browse` 会话释放（`event: "cancel"`）的确认限时（5 秒）。
pub const FLOW_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// 请求级协作取消（`op: "cancel"`）控制帧自身确认的限时（5 秒）。
pub const OP_CANCEL_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// 用户主动取消收到控制确认后，等待目标请求底层单次阻塞 I/O 自然返回终态的宽限期（10 秒）。
pub const OP_CANCEL_SETTLE_WAIT: Duration = Duration::from_secs(10);
/// 运行期动态更新限速与代理（`op: "control"`）的控制确认限时（5 秒）。
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
/// `op: "logout"` 与 `op: "cleanup"` 尽最大努力执行的限时（5 秒）。
pub const BEST_EFFORT_OP_TIMEOUT: Duration = Duration::from_secs(5);
/// 协议 2 子进程优雅退出（`op: "shutdown"`）自发出至进程退出的总宽限期（3 秒）。
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// 快速认领确认（`claim`）终态限时（15 秒）。
pub const CLAIM_TIMEOUT: Duration = Duration::from_secs(15);
/// 动态设置项查询（`options`）终态限时（30 秒）。
pub const OPTIONS_TIMEOUT: Duration = Duration::from_secs(30);
/// 常驻多路复用进程无在途请求且无活跃交互 `flow` 时的空闲自动回收时限（300 秒）。
pub const MULTIPLEX_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 插件物理进程槽标识，配合 `plugin_id` 构成跨 `Runner` 代际的排他生命周期锁键。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SlotKey {
    /// `scope: "plugin"` 下的唯一常驻多路复用工作槽。
    PluginShared,
    /// `scope: "account"` 下的已登录账号槽（值为 `account_dir_key(account_id)`）。
    Account(String),
    /// `scope: "account"` 下的单次登录临时槽（值为 `flow`）。
    Login(String),
    /// `scope: "account"` 下的无账号匿名槽。
    Anonymous,
    /// 与账号无关的快速查询槽（`claim` / `options`）。
    Quick,
}

/// 协议 2 `hello.session.role` 取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    Account,
    Login,
    Anonymous,
    Quick,
    Worker,
}

impl SessionRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Login => "login",
            Self::Anonymous => "anonymous",
            Self::Quick => "quick",
            Self::Worker => "worker",
        }
    }
}

struct GateSlot {
    mutex: Arc<tokio::sync::Mutex<()>>,
    evict: Mutex<Option<CancellationToken>>,
}

/// 宿主服务层跨 `Runner` 实例/代际全局共享的槽位生命周期互斥闸门。
///
/// 同一 `(plugin_id, SlotKey)` 的子进程在存活期间始终持有对应的 [`OwnedMutexGuard`]，
/// 保证新代进程 `spawn`、目录移交或退登删目录严格排在旧进程完成 `shutdown` / 强杀并释放内核句柄之后。
#[derive(Default)]
pub struct SlotGateRegistry {
    gates: Mutex<HashMap<(String, SlotKey), Arc<GateSlot>>>,
    shared_dir_locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
    tracked_procs: Mutex<HashMap<String, Vec<Weak<MultiplexProc>>>>,
}

impl std::fmt::Debug for SlotGateRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.gates.lock().map_or(0, |map| map.len());
        f.debug_struct("SlotGateRegistry")
            .field("tracked_slots", &count)
            .finish()
    }
}

impl SlotGateRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn shared_dir_lock(&self, plugin_id: &str) -> Arc<RwLock<()>> {
        let mut map = self
            .shared_dir_locks
            .lock()
            .expect("shared_dir_locks 锁不会中毒");
        map.retain(|_, lock| Arc::strong_count(lock) > 1);
        map.entry(plugin_id.to_owned())
            .or_insert_with(|| Arc::new(RwLock::new(())))
            .clone()
    }

    /// 获取插件共享根 `data_dir` / `cache_dir` 的读守卫（子进程存活期间一直持有，防止在途进程运行时被退登整目录删除）。
    pub async fn acquire_shared_dir_read(
        &self,
        plugin_id: &str,
        cancel: &CancellationToken,
    ) -> Result<OwnedRwLockReadGuard<()>, PluginError> {
        let lock = self.shared_dir_lock(plugin_id);
        tokio::select! {
            guard = lock.read_owned() => Ok(guard),
            () = cancel.cancelled() => Err(PluginError::Cancelled),
        }
    }

    /// 非阻塞尝试获取插件共享根 `data_dir` / `cache_dir` 的独占写守卫（仅在跨所有代际无任何共享目录子进程存活时成功）。
    pub fn try_acquire_shared_dir_write(
        &self,
        plugin_id: &str,
    ) -> Option<OwnedRwLockWriteGuard<()>> {
        self.shared_dir_lock(plugin_id).try_write_owned().ok()
    }

    /// 跨 `Runner` 代际登记存活的 `MultiplexProc`，供热换后等待旧代排干进程的目标任务 I/O 收尾。
    pub(crate) fn register_proc(&self, plugin_id: &str, proc: &Arc<MultiplexProc>) {
        let mut map = self.tracked_procs.lock().expect("tracked_procs 锁不会中毒");
        let list = map.entry(plugin_id.to_owned()).or_default();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(proc));
    }

    /// 跨所有 `Runner` 代际等待插件 `plugin_id` 关联的全部常驻进程在给定 `task_id` 上的阻塞 I/O 完全收尾（或进程已退出）。
    pub async fn wait_task_settled(&self, plugin_id: &str, task_id: i64) {
        let procs = {
            let mut map = self.tracked_procs.lock().expect("tracked_procs 锁不会中毒");
            let mut active = Vec::new();
            if let Some(list) = map.get_mut(plugin_id) {
                list.retain(|weak| {
                    if let Some(strong) = weak.upgrade() {
                        active.push(strong);
                        true
                    } else {
                        false
                    }
                });
                if list.is_empty() {
                    map.remove(plugin_id);
                }
            }
            active
        };
        for proc in procs {
            proc.wait_task_settled(task_id).await;
        }
    }

    fn entry(&self, plugin_id: &str, key: SlotKey) -> Arc<GateSlot> {
        let mut map = self.gates.lock().expect("SlotGateRegistry 锁不会中毒");
        map.retain(|_, slot| Arc::strong_count(slot) > 1 || Arc::strong_count(&slot.mutex) > 1);
        map.entry((plugin_id.to_owned(), key))
            .or_insert_with(|| {
                Arc::new(GateSlot {
                    mutex: Arc::new(tokio::sync::Mutex::new(())),
                    evict: Mutex::new(None),
                })
            })
            .clone()
    }

    /// 通知指定槽上的常驻进程尽快退场，并等待获取该槽的独占生命周期锁。
    pub async fn evict_and_lock(&self, plugin_id: &str, key: SlotKey) -> OwnedMutexGuard<()> {
        let slot = self.entry(plugin_id, key);
        let token = slot.evict.lock().expect("evict 锁不会中毒").clone();
        if let Some(tok) = token {
            tok.cancel();
        }
        slot.mutex.clone().lock_owned().await
    }

    /// 获取指定槽的独占生命周期锁（支持取消）。
    pub async fn lock_cancellable(
        &self,
        plugin_id: &str,
        key: SlotKey,
        cancel: &CancellationToken,
    ) -> Result<(OwnedMutexGuard<()>, CancellationToken), PluginError> {
        let slot = self.entry(plugin_id, key);
        let guard = tokio::select! {
            guard = slot.mutex.clone().lock_owned() => guard,
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        let evict_token = CancellationToken::new();
        *slot.evict.lock().expect("evict 锁不会中毒") = Some(evict_token.clone());
        Ok((guard, evict_token))
    }
}

/// 计算指定槽在插件 `data_dir` 与 `cache_dir` 下的物理隔离目录与 `hello` 角色。
pub fn slot_paths_and_role(
    scope: SessionScope,
    base_data_dir: &Path,
    base_cache_dir: &Path,
    slot_key: &SlotKey,
) -> (PathBuf, PathBuf, SessionRole) {
    match scope {
        SessionScope::Plugin => match slot_key {
            SlotKey::Quick => (
                base_data_dir.to_path_buf(),
                base_cache_dir.to_path_buf(),
                SessionRole::Quick,
            ),
            SlotKey::PluginShared
            | SlotKey::Account(_)
            | SlotKey::Login(_)
            | SlotKey::Anonymous => (
                base_data_dir.to_path_buf(),
                base_cache_dir.to_path_buf(),
                SessionRole::Worker,
            ),
        },
        SessionScope::Account => match slot_key {
            SlotKey::Account(account_key) => (
                base_data_dir.join("accounts").join(account_key),
                base_cache_dir.join("accounts").join(account_key),
                SessionRole::Account,
            ),
            SlotKey::Login(flow) => (
                base_data_dir.join("ephemeral").join(flow),
                base_cache_dir.join("ephemeral").join(flow),
                SessionRole::Login,
            ),
            SlotKey::Anonymous => (
                base_data_dir.join("anonymous"),
                base_cache_dir.join("anonymous"),
                SessionRole::Anonymous,
            ),
            SlotKey::Quick | SlotKey::PluginShared => (
                base_data_dir.join("shared"),
                base_cache_dir.join("shared"),
                SessionRole::Quick,
            ),
        },
    }
}

/// 构造协议 2 / 3 `hello` 握手消息的参数。
pub(crate) struct V2HelloParams<'a> {
    pub protocol: u32,
    pub session_mode: SessionMode,
    pub session_scope: SessionScope,
    pub role: SessionRole,
    pub account_id: Option<&'a str>,
    pub runtimes_wire: &'a BTreeMap<&'a str, String>,
    pub data_dir: &'a Path,
    pub cache_dir: &'a Path,
    pub settings: &'a BTreeMap<String, serde_json::Value>,
    pub proxy: &'a str,
    pub speed_limit: Option<u64>,
}

/// 构造协议 2 / 3 的 `hello` 握手 JSON 对象。
pub(crate) fn build_v2_hello(params: &V2HelloParams<'_>) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "id": 0,
        "op": "hello",
        "protocol": params.protocol,
        "ui_versions": UI_VERSIONS,
        "session": {
            "mode": params.session_mode.as_str(),
            "scope": params.session_scope.as_str(),
            "role": params.role.as_str(),
            "account_id": params.account_id,
        },
        "runtimes": params.runtimes_wire,
        "data_dir": params.data_dir.to_string_lossy(),
        "cache_dir": params.cache_dir.to_string_lossy(),
        "settings": params.settings,
        "proxy": params.proxy,
        "speed_limit": params.speed_limit,
    });
    if params.protocol >= PROTOCOL_V3 {
        obj.as_object_mut().expect("JSON 对象").insert(
            "contracts".to_owned(),
            serde_json::to_value(runtime_hello_contracts()).expect("契约版本表可序列化"),
        );
    }
    obj
}

/// 校验插件返回的 `HelloAck` 与清单声明完全一致。
pub fn validate_hello_ack(manifest: &Manifest, ack: &HelloAck) -> Result<(), String> {
    if ack.id != manifest.id || ack.version != manifest.version {
        return Err(format!(
            "hello 返回的身份（{} {}）与清单（{} {}）不一致",
            ack.id, ack.version, manifest.id, manifest.version
        ));
    }
    let implemented: BTreeSet<Op> = ack.ops.iter().copied().collect();
    for required in &manifest.ops {
        if !implemented.contains(required) {
            return Err(format!("清单声明了操作 {required}，但插件 hello 未实现它"));
        }
    }
    if manifest.protocol >= PROTOCOL_V2 {
        if let Some(proto) = ack.protocol
            && proto != manifest.protocol
        {
            return Err(format!(
                "hello 返回的 protocol ({proto}) 与清单 ({}) 不一致",
                manifest.protocol
            ));
        }
        let expected_ui = manifest.ui_version();
        if ack.ui_version != expected_ui {
            return Err(format!(
                "hello 返回的 ui_version ({:?}) 与清单 ({expected_ui:?}) 不一致",
                ack.ui_version
            ));
        }
        let (expected_mode, _) = manifest.effective_session();
        let reported_mode = ack.session.unwrap_or(SessionMode::Stateless);
        if (manifest.session.is_some() && ack.session != Some(expected_mode))
            || reported_mode != expected_mode
        {
            return Err(format!(
                "hello 返回的 session ({:?}) 与清单 ({}) 不一致",
                ack.session,
                expected_mode.as_str()
            ));
        }
    }
    if manifest.protocol >= PROTOCOL_V3 {
        let declared_all = manifest
            .provides
            .as_ref()
            .map(|p| p.declared_versions())
            .unwrap_or_default();
        let declared_open = manifest
            .provides
            .as_ref()
            .map(|p| p.runtime_declared_versions())
            .unwrap_or_default();
        for (raw_name, &ver) in &ack.contracts {
            let Some(kind) = ContractKind::parse_known(raw_name) else {
                return Err(format!("hello 返回了未知契约名 {raw_name:?}"));
            };
            let Some(&expected) = declared_all.get(&kind) else {
                return Err(format!("hello 返回了清单未声明的契约 {raw_name}"));
            };
            if ver != expected {
                return Err(format!(
                    "hello 返回的契约 {raw_name} 版本 ({ver}) 与清单 ({expected}) 不一致"
                ));
            }
        }
        for (kind, expected) in declared_open {
            if ack.contracts.get(kind.as_str()).copied() != Some(expected) {
                return Err(format!(
                    "清单声明了契约 {} 第 {expected} 版，但插件 hello 未完成协商",
                    kind.as_str()
                ));
            }
        }
    } else if !ack.contracts.is_empty() {
        return Err("protocol < 3 的插件不得在 hello 中返回 contracts".to_owned());
    }
    Ok(())
}

/// 强制终止进程组 / Job Object 并等待退出（至多 [`STOP_WAIT`]）。
pub(crate) async fn force_kill_child(child: &mut Child) {
    child.terminate_tree(STOP_WAIT).await;
}

/// 在单进程管道上执行协议 2 优雅退出：发送 `op: "shutdown"` 并在 3 秒宽限期内等待 `ok` 与退出状态码；
/// 逾时或出错时自动强杀进程组并等待 `STOP_WAIT`。返回优雅退出的状态检查结果（供 `hello_check` 校验退出码 0）。
pub(crate) async fn shutdown_single_process(
    mut stdin: ChildStdin,
    mut stdout: BufReader<ChildStdout>,
    child: &mut Child,
    shutdown_id: u64,
    mut partial: Vec<u8>,
) -> Result<(), String> {
    let req = serde_json::json!({
        "id": shutdown_id,
        "op": "shutdown",
    });
    let outcome = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
        stdin
            .write_all(format!("{req}\n").as_bytes())
            .await
            .map_err(|err| format!("发送 shutdown 失败：{err}"))?;
        stdin
            .flush()
            .await
            .map_err(|err| format!("刷新 shutdown 失败：{err}"))?;

        let mut got_ok = false;
        loop {
            let line = read_bounded_line(&mut stdout, &mut partial)
                .await
                .map_err(|err| format!("读取 shutdown 响应失败：{err}"))?;
            if line.is_empty() {
                break;
            }
            if !line.ends_with('\n') {
                return Err(format!("shutdown 响应单行超过 {REPLY_LIMIT} 字节"));
            }
            let env: RawFrame = serde_json::from_str(&line)
                .map_err(|err| format!("shutdown 响应 JSON 解析失败：{err}"))?;
            if env.id == shutdown_id {
                if env.ok.is_some() && env.error.is_none() {
                    got_ok = true;
                    break;
                }
                if let Some(err) = env.error {
                    return Err(format!("shutdown 返回错误：{}", err.message));
                }
            }
        }
        drop(stdin);
        if !got_ok {
            return Err("插件进程未返回 shutdown 确认即退出".to_owned());
        }
        let status = child
            .wait()
            .await
            .map_err(|err| format!("等待插件进程退出失败：{err}"))?;
        if !status.success() {
            return Err(format!("插件进程收到 shutdown 后以非零状态退出：{status}"));
        }
        Ok(())
    })
    .await;

    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(reason)) => {
            force_kill_child(child).await;
            Err(reason)
        }
        Err(_elapsed) => {
            force_kill_child(child).await;
            Err(format!(
                "插件进程未在 {} 秒宽限期内完成 shutdown",
                SHUTDOWN_TIMEOUT.as_secs()
            ))
        }
    }
}

/// 在途请求的中间进度或阶段通知。
#[derive(Debug, Clone)]
pub enum IntermediateEvent {
    Stage(String),
    Progress { bytes: u64, total: Option<u64> },
}

/// 在途请求的唯一终态响应。
#[derive(Debug)]
pub(crate) struct TerminalReply {
    pub raw_len: usize,
    pub ok: Option<serde_json::Value>,
    pub error: Option<WireError>,
}

/// 单次 `MultiplexProc::call` 的调度选项。
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallOptions {
    pub timeout_policy: CallTimeout,
    pub task_id: Option<i64>,
    pub download_speed_limit: Option<u64>,
    pub is_download: bool,
    pub suppress_stderr: bool,
    pub allow_when_draining: bool,
}

impl CallOptions {
    pub const fn standard(timeout_policy: CallTimeout, suppress_stderr: bool) -> Self {
        Self {
            timeout_policy,
            task_id: None,
            download_speed_limit: None,
            is_download: false,
            suppress_stderr,
            allow_when_draining: false,
        }
    }
}

/// 请求超时计时策略。
#[derive(Debug, Clone, Copy)]
pub enum CallTimeout {
    /// 固定终态截止时间。
    Fixed(Duration),
    /// `resolve` 计时：常规 `normal`，收到 `stage: "cookies"` 时切换至 `cookie_wait`，收到下一 `stage` 切回 `normal`。
    Resolve {
        normal: Duration,
        cookie_wait: Option<Duration>,
    },
    /// `download` 连续无进度/阶段通知静默限时。
    Stall(Duration),
}

#[derive(Deserialize)]
struct RawProgress {
    #[serde(default)]
    bytes: Option<f64>,
    #[serde(default)]
    total: Option<f64>,
}

#[derive(Deserialize)]
struct RawFrame {
    id: u64,
    #[serde(default)]
    stage: Option<String>,
    #[serde(default)]
    progress: Option<RawProgress>,
    #[serde(default)]
    ok: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<WireError>,
}

struct PendingEntry {
    intermediate_tx: Option<mpsc::UnboundedSender<IntermediateEvent>>,
    done_tx: oneshot::Sender<Result<TerminalReply, PluginError>>,
    cancel: CancellationToken,
    request_hosts: BTreeSet<String>,
    task_id: Option<i64>,
    download_speed_limit: Option<u64>,
    is_download: bool,
    suppress_stderr: bool,
}

/// 启动 `MultiplexProc` 所需的环境参数。
pub struct MultiplexSpawnSpec {
    pub plugin: LoadedPlugin,
    pub slot_key: SlotKey,
    pub account_id: Option<String>,
    pub runtimes: BTreeMap<RuntimeKind, PathBuf>,
    pub site_dir: Option<PathBuf>,
    pub base_data_dir: PathBuf,
    pub base_cache_dir: PathBuf,
    pub sdk_dir: PathBuf,
    pub effective_settings: BTreeMap<String, serde_json::Value>,
    /// 仅包含用户实际保存的设置项（绝不含 `manifest.settings[*].default`，供 `host.http` 判定用户显式配置的实例主机）。
    pub user_settings: BTreeMap<String, serde_json::Value>,
    pub initial_proxy: String,
    pub initial_speed_limit: Option<u64>,
    pub slot_gates: Arc<SlotGateRegistry>,
    pub kv_lock: Option<Arc<tokio::sync::Mutex<()>>>,
}

/// 绑定在某 `MultiplexProc` 上的活跃交互 `flow` 守卫：存活期间阻止空闲回收与提前排干，进程重置时自动感知。
pub struct MultiplexFlowLease {
    proc: Arc<MultiplexProc>,
    reset_token: CancellationToken,
}

impl MultiplexFlowLease {
    pub fn is_reset(&self) -> bool {
        self.reset_token.is_cancelled()
    }

    pub fn proc(&self) -> &Arc<MultiplexProc> {
        &self.proc
    }
}

impl Drop for MultiplexFlowLease {
    fn drop(&mut self) {
        self.reset_token.cancel();
        let prev = self.proc.active_flows.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.proc.state_notify.notify_waiters();
        }
    }
}

/// 一个常驻全双工协议 2 子进程实例。
pub struct MultiplexProc {
    slot_key: SlotKey,
    slot_data_dir: PathBuf,
    slot_cache_dir: PathBuf,
    suppress_stderr: bool,
    host_ops: HostOpsContext,
    busy_reply_tx: tokio::sync::mpsc::Sender<String>,
    proc_cancel: CancellationToken,
    current_proxy: Mutex<String>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PendingEntry>>,
    unsettled_tasks: Mutex<HashMap<i64, usize>>,
    settled_notify: Notify,
    active_flows: AtomicUsize,
    flow_tokens: Mutex<Vec<CancellationToken>>,
    draining: AtomicBool,
    closed: AtomicBool,
    // 仅调速的控制帧省略 proxy，连接故障仍按上次确认的进程代理归类。
    control_direct: AtomicBool,
    control_error: Mutex<Option<PluginError>>,
    force_kill_cause: Mutex<Option<(Option<u64>, String)>>,
    force_kill_notify: Notify,
    shutdown_now_flag: AtomicBool,
    state_notify: Notify,
    stderr: Arc<Mutex<String>>,
    lifecycle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl MultiplexProc {
    /// 获取跨代际槽锁后拉起协议 2 `multiplex` 子进程并完成 `hello` 握手。
    pub async fn spawn(
        spec: MultiplexSpawnSpec,
        cancel: &CancellationToken,
    ) -> Result<(Arc<Self>, HelloAck), PluginError> {
        let (_, raw_scope) = spec.plugin.manifest.effective_session();
        let scope = raw_scope.unwrap_or(SessionScope::Plugin);
        let (slot_guard, evict_token) = spec
            .slot_gates
            .lock_cancellable(&spec.plugin.manifest.id, spec.slot_key.clone(), cancel)
            .await?;

        let (slot_data_dir, slot_cache_dir, role) = slot_paths_and_role(
            scope,
            &spec.base_data_dir,
            &spec.base_cache_dir,
            &spec.slot_key,
        );
        let uses_root_shared_dir = slot_data_dir == spec.base_data_dir;
        let shared_dir_guard = if uses_root_shared_dir {
            Some(
                spec.slot_gates
                    .acquire_shared_dir_read(&spec.plugin.manifest.id, cancel)
                    .await?,
            )
        } else {
            None
        };
        let suppress_stderr = role == SessionRole::Login;

        for kind in &spec.plugin.manifest.runtimes {
            let Some(path) = spec.runtimes.get(kind) else {
                return Err(PluginError::Broken(format!("缺少运行时 {kind}")));
            };
            if !path.is_file() {
                return Err(PluginError::Broken(format!(
                    "运行时 {kind} 文件不存在：{}",
                    path.display()
                )));
            }
        }

        let tmp_dir = slot_cache_dir.join("tmp");
        let roots = [spec.base_data_dir.as_path(), spec.base_cache_dir.as_path()];
        for dir in [&slot_data_dir, &slot_cache_dir, &tmp_dir] {
            solen_sandbox::ensure_verified_dir(&roots, dir).map_err(|err| {
                PluginError::Broken(format!("创建或核验槽目录 {} 失败：{err}", dir.display()))
            })?;
        }
        std::fs::create_dir_all(&spec.sdk_dir).map_err(|err| {
            PluginError::Broken(format!("创建目录 {} 失败：{err}", spec.sdk_dir.display()))
        })?;
        let is_qjs_only = spec.plugin.manifest.is_quickjs_only();
        let (sdk_path, mut command, primary_program) = if is_qjs_only {
            let qjs_sdk = materialize_qjs_sdk(&spec.sdk_dir)?;
            let qjs = spec
                .runtimes
                .get(&RuntimeKind::QuickJs)
                .expect("上方已核对 QuickJS 运行时存在");
            let plugin_root =
                std::fs::canonicalize(&spec.plugin.dir).unwrap_or_else(|_| spec.plugin.dir.clone());
            let mut cmd = clean_spawn_spec(qjs);
            cmd.current_dir(&slot_data_dir)
                .env("TMPDIR", &tmp_dir)
                .env("TEMP", &tmp_dir)
                .env("TMP", &tmp_dir)
                .arg("--std")
                .arg("--memory-limit")
                .arg(QUICKJS_MEMORY_LIMIT_KB)
                .arg("--stack-size")
                .arg(QUICKJS_STACK_SIZE_KB)
                .arg("--plugin-root")
                .arg(plugin_root)
                .arg("-I")
                .arg(&qjs_sdk)
                .arg("-m")
                .arg(spec.plugin.entry_path())
                .arg("serve");
            (qjs_sdk, cmd, qjs.clone())
        } else {
            let py_sdk = materialize_sdk(&spec.sdk_dir)?;
            let python = spec
                .runtimes
                .get(&RuntimeKind::Python)
                .expect("上方已核对 Python 运行时存在");
            let mut cmd = clean_spawn_spec(python);
            cmd.current_dir(&slot_data_dir)
                .env("TMPDIR", &tmp_dir)
                .env("TEMP", &tmp_dir)
                .env("TMP", &tmp_dir)
                .arg("-I")
                .arg("-X")
                .arg("utf8")
                .arg(&py_sdk)
                .arg("--boot")
                .arg(&spec.plugin.dir)
                .arg(&spec.plugin.manifest.entry);
            if let Some(site_dir) = &spec.site_dir {
                cmd.arg(site_dir);
            }
            (py_sdk, cmd, python.clone())
        };
        command
            .stdin(StdioMode::Piped)
            .stdout(StdioMode::Piped)
            .stderr(if suppress_stderr {
                StdioMode::Null
            } else {
                StdioMode::Piped
            })
            .kill_on_drop(true);

        let mut effective_primary = primary_program.clone();
        let mut sandbox_policy: Option<solen_sandbox::Policy> = None;
        if !spec
            .plugin
            .manifest
            .permissions
            .contains(&Permission::BrowserCookies)
        {
            for name in [
                "SSH_AUTH_SOCK",
                "GPG_AGENT_INFO",
                "DBUS_SESSION_BUS_ADDRESS",
            ] {
                command.env_remove(name);
            }
            if solen_sandbox::support_for_path(&slot_data_dir).is_supported() {
                let policy = build_slot_sandbox_policy(
                    &spec.plugin,
                    &spec.runtimes,
                    &primary_program,
                    &sdk_path,
                    spec.site_dir.as_deref(),
                    &slot_data_dir,
                    &slot_cache_dir,
                )?;
                effective_primary = policy.effective_program(&primary_program);
                sandbox_policy = Some(policy);
            }
        }

        let mut child =
            solen_sandbox::spawn(&command, sandbox_policy.as_ref()).map_err(|err| match err {
                SpawnError::Sandbox(sbx) => PluginError::Broken(format!("配置插件沙盒失败：{sbx}")),
                SpawnError::Process(io_err) => classify_spawn_error(io_err),
            })?;
        let mut stdin = child.stdin.take().expect("stdin 已设为 piped");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout 已设为 piped"));
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_task = if suppress_stderr {
            None
        } else {
            let mut pipe = child.stderr.take().expect("非登录槽 stderr 已设为 piped");
            let tail = stderr.clone();
            Some(tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(read) = pipe.read(&mut buf).await {
                    if read == 0 {
                        break;
                    }
                    let mut tail = tail.lock().expect("stderr 锁不会中毒");
                    tail.push_str(&String::from_utf8_lossy(&buf[..read]));
                    if tail.len() > STDERR_TAIL {
                        let cut = tail.len() - STDERR_TAIL;
                        let cut = (cut..tail.len())
                            .find(|idx| tail.is_char_boundary(*idx))
                            .unwrap_or(tail.len());
                        tail.drain(..cut);
                    }
                }
            }))
        };

        let runtimes_wire: BTreeMap<&str, String> = spec
            .plugin
            .manifest
            .runtimes
            .iter()
            .filter_map(|kind| {
                let path = if (!is_qjs_only && *kind == RuntimeKind::Python)
                    || (is_qjs_only && *kind == RuntimeKind::QuickJs)
                {
                    Some(&effective_primary)
                } else {
                    spec.runtimes.get(kind)
                };
                path.map(|p| (kind.as_str(), p.to_string_lossy().into_owned()))
            })
            .collect();

        let host_ops = HostOpsContext::new_with_kv_lock(
            &spec.plugin.manifest,
            &spec.user_settings,
            slot_data_dir.clone(),
            spec.kv_lock
                .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(()))),
        );
        let hello_account = if role == SessionRole::Account {
            spec.account_id.as_deref()
        } else {
            None
        };
        let hello = build_v2_hello(&V2HelloParams {
            protocol: spec.plugin.manifest.protocol,
            session_mode: SessionMode::Multiplex,
            session_scope: scope,
            role,
            account_id: hello_account,
            runtimes_wire: &runtimes_wire,
            data_dir: &slot_data_dir,
            cache_dir: &slot_cache_dir,
            settings: &spec.effective_settings,
            proxy: &spec.initial_proxy,
            speed_limit: spec.initial_speed_limit,
        });

        let greeted = greet_multiplex(
            &mut stdin,
            &mut stdout,
            &spec.plugin.manifest,
            &hello,
            &host_ops,
            &spec.initial_proxy,
            cancel,
        )
        .await;

        let ack = match greeted {
            Ok(ack) => ack,
            Err(err) => {
                drop(stdin);
                force_kill_child(&mut child).await;
                if let Some(mut reading) = stderr_task {
                    let _ = tokio::time::timeout(STDERR_WAIT, &mut reading).await;
                }
                let final_err = match err {
                    GreetFailure::Cancelled => PluginError::Cancelled,
                    GreetFailure::Broken(reason) => {
                        PluginError::Broken(format_reason(&reason, &stderr, suppress_stderr))
                    }
                };
                drop(slot_guard);
                drop(shared_dir_guard);
                return Err(final_err);
            }
        };

        let plugin_id = spec.plugin.manifest.id.clone();
        let (busy_reply_tx, mut busy_reply_rx) = tokio::sync::mpsc::channel::<String>(64);
        let proc = Arc::new(Self {
            slot_key: spec.slot_key,
            slot_data_dir,
            slot_cache_dir,
            suppress_stderr,
            host_ops,
            busy_reply_tx,
            proc_cancel: CancellationToken::new(),
            current_proxy: Mutex::new(spec.initial_proxy.clone()),
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            unsettled_tasks: Mutex::new(HashMap::new()),
            settled_notify: Notify::new(),
            active_flows: AtomicUsize::new(0),
            flow_tokens: Mutex::new(Vec::new()),
            draining: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            control_direct: AtomicBool::new(spec.initial_proxy.is_empty()),
            control_error: Mutex::new(None),
            force_kill_cause: Mutex::new(None),
            force_kill_notify: Notify::new(),
            shutdown_now_flag: AtomicBool::new(false),
            state_notify: Notify::new(),
            stderr,
            lifecycle: tokio::sync::Mutex::new(None),
        });
        spec.slot_gates.register_proc(&plugin_id, &proc);

        let proc_bg = proc.clone();
        // 单一常驻有界拒绝帧回写任务：满额时不再为每条超限帧无界 spawn，彻底防 stdout 刷帧 OOM；
        // 写 stdin 全程监听 proc_cancel，强杀子进程时立即释放 stdin 锁，绝不与 lifecycle 死锁。
        let proc_busy = proc.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = proc_busy.proc_cancel.cancelled() => break,
                    maybe_line = busy_reply_rx.recv() => {
                        let Some(reply) = maybe_line else {
                            break;
                        };
                        let write_fut = async {
                            let mut stdin_guard = proc_busy.stdin.lock().await;
                            if let Some(stdin) = stdin_guard.as_mut() {
                                let line = format!("{reply}\n");
                                if stdin.write_all(line.as_bytes()).await.is_ok() {
                                    let _ = stdin.flush().await;
                                }
                                true
                            } else {
                                false
                            }
                        };
                        let keep_going = tokio::select! {
                            () = proc_busy.proc_cancel.cancelled() => false,
                            ok = write_fut => ok,
                        };
                        if !keep_going {
                            break;
                        }
                    }
                }
            }
        });
        let handle = tokio::spawn(async move {
            run_multiplex_lifecycle(
                proc_bg,
                stdout,
                child,
                stderr_task,
                evict_token,
                slot_guard,
                shared_dir_guard,
            )
            .await;
        });
        *proc.lifecycle.lock().await = Some(handle);

        Ok((proc, ack))
    }

    pub fn slot_key(&self) -> &SlotKey {
        &self.slot_key
    }

    pub fn slot_data_dir(&self) -> &Path {
        &self.slot_data_dir
    }

    pub fn slot_cache_dir(&self) -> &Path {
        &self.slot_cache_dir
    }

    /// 该常驻进程是否仍可承接新的业务请求或新会话。
    pub fn is_usable(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && !self.draining.load(Ordering::Acquire)
            && !self.shutdown_now_flag.load(Ordering::Acquire)
    }

    /// 申请绑定到当前进程的交互 `flow` 租约。
    pub fn acquire_flow_lease(self: &Arc<Self>) -> Result<MultiplexFlowLease, PluginError> {
        if !self.is_usable() {
            return Err(PluginError::Replacing);
        }
        self.active_flows.fetch_add(1, Ordering::AcqRel);
        if self.closed.load(Ordering::Acquire) || self.shutdown_now_flag.load(Ordering::Acquire) {
            let prev = self.active_flows.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 {
                self.state_notify.notify_waiters();
            }
            return Err(PluginError::Replacing);
        }
        let tok = CancellationToken::new();
        let mut tokens = self.flow_tokens.lock().expect("flow_tokens 锁不会中毒");
        tokens.retain(|t| !t.is_cancelled());
        tokens.push(tok.clone());
        Ok(MultiplexFlowLease {
            proc: self.clone(),
            reset_token: tok,
        })
    }

    /// 标记进程进入排干态：不再接纳新请求，待已有在途请求与活跃 `flow` 全部归零后自动执行优雅 `shutdown`。
    pub fn mark_draining(&self) {
        self.draining.store(true, Ordering::Release);
        self.state_notify.notify_waiters();
    }

    /// 检查给定 `task_id` 在此进程上是否仍有尚未落定终态的 `download` 请求。
    pub fn has_unsettled_task(&self, task_id: i64) -> bool {
        self.unsettled_tasks
            .lock()
            .expect("unsettled_tasks 锁不会中毒")
            .get(&task_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// 等待给定 `task_id` 在此进程上的所有 `download` I/O 收尾完成（或子进程完全退出）。
    pub async fn wait_task_settled(&self, task_id: i64) {
        loop {
            let notified = self.settled_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.has_unsettled_task(task_id) {
                return;
            }
            notified.await;
        }
    }

    /// 立即通知并等待此常驻进程优雅 `shutdown`（3 秒）或强杀退出（5 秒 `STOP_WAIT`），返回时跨代际槽锁已释放。
    pub async fn shutdown_now(&self) {
        self.draining.store(true, Ordering::Release);
        self.shutdown_now_flag.store(true, Ordering::Release);
        self.state_notify.notify_waiters();
        let handle = self.lifecycle.lock().await.take();
        if let Some(handle) = handle {
            let _joined = handle.await;
        }
    }

    /// 因控制消息超时或某请求两阶段宽限期超时而强杀整个进程组，并等待内核句柄与槽锁彻底释放。
    pub async fn force_kill_due_to(&self, cause_id: Option<u64>, reason: &str) {
        {
            let mut slot = self
                .force_kill_cause
                .lock()
                .expect("force_kill_cause 锁不会中毒");
            if slot.is_none() {
                *slot = Some((cause_id, reason.to_owned()));
            }
        }
        self.closed.store(true, Ordering::Release);
        self.force_kill_notify.notify_waiters();
        self.state_notify.notify_waiters();
        let handle = self.lifecycle.lock().await.take();
        if let Some(handle) = handle {
            let _joined = handle.await;
        }
    }

    // 控制帧可能只应用了一部分。终止进程，并将失败原因交给在途请求和当前槽的下一次调用。
    pub(crate) async fn reject_control(&self, error: PluginError) {
        *self.control_error.lock().expect("control_error 锁不会中毒") = Some(error);
        self.shutdown_now().await;
    }

    pub(crate) fn clear_control_error(&self) {
        *self.control_error.lock().expect("control_error 锁不会中毒") = None;
    }

    pub(crate) fn control_error(&self) -> Option<PluginError> {
        self.control_error
            .lock()
            .expect("control_error 锁不会中毒")
            .clone()
    }

    /// 向运行中的 `multiplex` 进程推送 `op: "control"` 动态代理与限速快照（5 秒控制确认限时）。
    pub async fn push_control(
        &self,
        proxy: Option<&str>,
        process_speed_limit: Option<Option<u64>>,
        task_limits: Option<&BTreeMap<i64, Option<u64>>>,
    ) -> Result<(), PluginError> {
        if self.closed.load(Ordering::Acquire) || self.shutdown_now_flag.load(Ordering::Acquire) {
            return Ok(());
        }

        let mut downloads_wire: Option<serde_json::Map<String, serde_json::Value>> = None;
        if let Some(task_limits) = task_limits {
            let mut pending = self.pending.lock().expect("pending 锁不会中毒");
            let mut map = serde_json::Map::new();
            for (&req_id, entry) in pending.iter_mut() {
                if !entry.is_download {
                    continue;
                }
                let effective = entry
                    .task_id
                    .and_then(|tid| task_limits.get(&tid).copied())
                    .unwrap_or(entry.download_speed_limit);
                entry.download_speed_limit = effective;
                map.insert(
                    req_id.to_string(),
                    effective.map_or(serde_json::Value::Null, serde_json::Value::from),
                );
            }
            downloads_wire = Some(map);
        }

        let mut obj = serde_json::Map::new();
        obj.insert(
            "op".to_owned(),
            serde_json::Value::String("control".to_owned()),
        );
        if let Some(proxy) = proxy {
            obj.insert(
                "proxy".to_owned(),
                serde_json::Value::String(proxy.to_owned()),
            );
        }
        if let Some(limit) = process_speed_limit {
            obj.insert(
                "speed_limit".to_owned(),
                limit.map_or(serde_json::Value::Null, serde_json::Value::from),
            );
        }
        if let Some(downloads) = downloads_wire {
            obj.insert("downloads".to_owned(), serde_json::Value::Object(downloads));
        }

        let mut ctrl_opts = CallOptions::standard(CallTimeout::Fixed(CONTROL_TIMEOUT), false);
        ctrl_opts.allow_when_draining = true;
        let (ctrl_id, done_rx) = self
            .enqueue_request(serde_json::Value::Object(obj), ctrl_opts)
            .await?;

        match tokio::time::timeout(CONTROL_TIMEOUT, done_rx).await {
            Ok(Ok(Ok(reply))) => match (reply.ok, reply.error) {
                (Some(_), None) => {
                    if let Some(proxy) = proxy {
                        self.control_direct
                            .store(proxy.is_empty(), Ordering::Release);
                        proxy.clone_into(
                            &mut self.current_proxy.lock().expect("current_proxy 锁不会中毒"),
                        );
                    }
                    Ok(())
                }
                (None, Some(err)) => {
                    let direct = proxy.map_or_else(
                        || self.control_direct.load(Ordering::Acquire),
                        str::is_empty,
                    );
                    Err(err.into_plugin_error(direct))
                }
                _ => {
                    self.force_kill_due_to(Some(ctrl_id), "control 响应格式违例")
                        .await;
                    Err(PluginError::Crashed(
                        "control 响应须恰好包含 ok 或 error".to_owned(),
                    ))
                }
            },
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_closed)) => Err(PluginError::Crashed("插件进程意外退出".to_owned())),
            Err(_elapsed) => {
                self.force_kill_due_to(Some(ctrl_id), "control 控制确认超过 5 秒未响应")
                    .await;
                Err(PluginError::TimedOut(CONTROL_TIMEOUT.as_secs()))
            }
        }
    }

    /// 在此常驻进程上发送一条协议请求，按 `options` 与 `cancel` 执行全双工等待与两阶段取消/超时处置。
    pub(crate) async fn call(
        &self,
        (mut payload, state): (
            serde_json::Value,
            tokio::sync::RwLockReadGuard<'_, crate::runner::RunnerControlState>,
        ),
        mut options: CallOptions,
        mut on_intermediate: impl FnMut(IntermediateEvent),
        cancel: &CancellationToken,
    ) -> Result<TerminalReply, PluginError> {
        let timeout_policy = options.timeout_policy;
        let suppress_stderr = options.suppress_stderr;
        // 只在入队期间阻止配置切换，等待响应时仍允许并发控制与业务请求。
        if let Some(error) = self.control_error() {
            return Err(error);
        }
        if let Some(task_id) = options.task_id
            && let Some(&limit) = state.task_limits.get(&task_id)
        {
            options.download_speed_limit = limit;
            payload["speed_limit"] = serde_json::Value::from(limit);
        }
        let (req_id, mut inter_rx, mut done_rx) =
            self.enqueue_request_with_stream(payload, options).await?;
        drop(state);

        let mut waiting_cookies = false;
        let mut deadline = initial_deadline(timeout_policy);

        loop {
            let sleep_until = deadline;
            tokio::select! {
                biased;
                res = &mut done_rx => {
                    while let Ok(ev) = inter_rx.try_recv() {
                        on_intermediate(ev);
                    }
                    return match res {
                        Ok(result) => result,
                        Err(_) => Err(PluginError::Crashed(self.decorate_reason(
                            "插件进程意外退出",
                            suppress_stderr,
                        ))),
                    };
                }
                Some(ev) = inter_rx.recv() => {
                    match (&ev, timeout_policy) {
                        (
                            IntermediateEvent::Stage(stage),
                            CallTimeout::Resolve {
                                normal,
                                cookie_wait: Some(cookie_dur),
                            },
                        ) => {
                            if stage == "cookies" {
                                waiting_cookies = true;
                                deadline = tokio::time::Instant::now() + cookie_dur;
                            } else if waiting_cookies {
                                waiting_cookies = false;
                                deadline = tokio::time::Instant::now() + normal;
                            }
                        }
                        (_, CallTimeout::Stall(stall)) => {
                            deadline = tokio::time::Instant::now() + stall;
                        }
                        _ => {}
                    }
                    on_intermediate(ev);
                }
                () = cancel.cancelled() => {
                    return self.handle_user_cancel(req_id, done_rx).await;
                }
                () = tokio::time::sleep_until(sleep_until) => {
                    let timeout_err = timeout_error_for(timeout_policy, waiting_cookies);
                    return self
                        .handle_request_timeout(req_id, done_rx, timeout_err)
                        .await;
                }
            }
        }
    }

    /// 发送一条控制面短消息（如会话级 `event: "cancel"`），超时直接升级为强杀进程组。
    pub(crate) async fn call_control_frame(
        &self,
        payload: serde_json::Value,
        timeout: Duration,
        suppress_stderr: bool,
    ) -> Result<TerminalReply, PluginError> {
        let mut opts = CallOptions::standard(CallTimeout::Fixed(timeout), suppress_stderr);
        opts.allow_when_draining = true;
        let (req_id, done_rx) = self.enqueue_request(payload, opts).await?;
        match tokio::time::timeout(timeout, done_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(PluginError::Crashed(
                self.decorate_reason("插件进程意外退出", suppress_stderr),
            )),
            Err(_elapsed) => {
                self.force_kill_due_to(Some(req_id), "控制消息超时未响应")
                    .await;
                Err(PluginError::TimedOut(timeout.as_secs()))
            }
        }
    }

    async fn handle_user_cancel(
        &self,
        target_id: u64,
        mut target_done_rx: oneshot::Receiver<Result<TerminalReply, PluginError>>,
    ) -> Result<TerminalReply, PluginError> {
        if let Some(entry) = self
            .pending
            .lock()
            .expect("pending 锁不会中毒")
            .get(&target_id)
        {
            entry.cancel.cancel();
        }
        let cancel_payload = serde_json::json!({
            "op": "cancel",
            "target_id": target_id,
        });
        let mut cancel_opts =
            CallOptions::standard(CallTimeout::Fixed(OP_CANCEL_ACK_TIMEOUT), true);
        cancel_opts.allow_when_draining = true;
        let enqueued = self.enqueue_request(cancel_payload, cancel_opts).await;
        let (_cancel_req_id, cancel_ack_rx) = match enqueued {
            Ok(pair) => pair,
            Err(_) => {
                if let Ok(res) = target_done_rx.try_recv() {
                    let _ = res;
                }
                return Err(PluginError::Cancelled);
            }
        };

        let ack_ok = match tokio::time::timeout(OP_CANCEL_ACK_TIMEOUT, cancel_ack_rx).await {
            Ok(Ok(Ok(reply))) => reply.ok.is_some() && reply.error.is_none(),
            Ok(Ok(Err(_))) | Ok(Err(_)) => return Err(PluginError::Cancelled),
            Err(_elapsed) => false,
        };

        if !ack_ok {
            self.force_kill_due_to(Some(target_id), "op:cancel 控制帧 5 秒未确认")
                .await;
            return Err(PluginError::Cancelled);
        }

        if tokio::time::timeout(OP_CANCEL_SETTLE_WAIT, &mut target_done_rx)
            .await
            .is_err()
        {
            self.force_kill_due_to(Some(target_id), "op:cancel 确认后目标请求 10 秒未收敛")
                .await;
        }
        Err(PluginError::Cancelled)
    }

    async fn handle_request_timeout(
        &self,
        target_id: u64,
        target_done_rx: oneshot::Receiver<Result<TerminalReply, PluginError>>,
        timeout_err: PluginError,
    ) -> Result<TerminalReply, PluginError> {
        if let Some(entry) = self
            .pending
            .lock()
            .expect("pending 锁不会中毒")
            .get(&target_id)
        {
            entry.cancel.cancel();
        }
        let cancel_payload = serde_json::json!({
            "op": "cancel",
            "target_id": target_id,
        });
        let mut cancel_opts =
            CallOptions::standard(CallTimeout::Fixed(OP_CANCEL_ACK_TIMEOUT), true);
        cancel_opts.allow_when_draining = true;
        let enqueued = self.enqueue_request(cancel_payload, cancel_opts).await;
        let Ok((_, cancel_ack_rx)) = enqueued else {
            return Err(timeout_err);
        };

        let both_settled = tokio::time::timeout(OP_CANCEL_ACK_TIMEOUT, async {
            let (ack_res, target_res) = tokio::join!(cancel_ack_rx, target_done_rx);
            let ack_valid =
                matches!(ack_res, Ok(Ok(reply)) if reply.ok.is_some() && reply.error.is_none());
            let target_settled = target_res.is_ok();
            ack_valid && target_settled
        })
        .await;

        if !matches!(both_settled, Ok(true)) {
            self.force_kill_due_to(
                Some(target_id),
                "请求超时后未在 5 秒协作取消宽限期内完成退出",
            )
            .await;
        }
        Err(timeout_err)
    }

    async fn enqueue_request(
        &self,
        payload: serde_json::Value,
        options: CallOptions,
    ) -> Result<(u64, oneshot::Receiver<Result<TerminalReply, PluginError>>), PluginError> {
        self.enqueue_inner(payload, None, options).await
    }

    async fn enqueue_request_with_stream(
        &self,
        payload: serde_json::Value,
        options: CallOptions,
    ) -> Result<
        (
            u64,
            mpsc::UnboundedReceiver<IntermediateEvent>,
            oneshot::Receiver<Result<TerminalReply, PluginError>>,
        ),
        PluginError,
    > {
        let (inter_tx, inter_rx) = mpsc::unbounded_channel();
        let (req_id, done_rx) = self.enqueue_inner(payload, Some(inter_tx), options).await?;
        Ok((req_id, inter_rx, done_rx))
    }

    async fn enqueue_inner(
        &self,
        mut payload: serde_json::Value,
        intermediate_tx: Option<mpsc::UnboundedSender<IntermediateEvent>>,
        options: CallOptions,
    ) -> Result<(u64, oneshot::Receiver<Result<TerminalReply, PluginError>>), PluginError> {
        let mut stdin_guard = self.stdin.lock().await;
        if self.closed.load(Ordering::Acquire) || self.shutdown_now_flag.load(Ordering::Acquire) {
            return Err(PluginError::Replacing);
        }
        if !options.allow_when_draining && self.draining.load(Ordering::Acquire) {
            return Err(PluginError::Replacing);
        }
        let Some(stdin) = stdin_guard.as_mut() else {
            return Err(PluginError::Replacing);
        };

        let request_hosts = extract_request_instance_hosts(&payload);
        let req_id = self.next_id.fetch_add(1, Ordering::AcqRel);
        payload
            .as_object_mut()
            .expect("内部构造的协议请求必为 JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(req_id));
        let line = format!("{payload}\n");

        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().expect("pending 锁不会中毒");
            pending.insert(
                req_id,
                PendingEntry {
                    intermediate_tx,
                    done_tx,
                    cancel: CancellationToken::new(),
                    request_hosts,
                    task_id: options.task_id,
                    download_speed_limit: options.download_speed_limit,
                    is_download: options.is_download,
                    suppress_stderr: options.suppress_stderr,
                },
            );
        }
        if let Some(tid) = options.task_id {
            let mut unsettled = self
                .unsettled_tasks
                .lock()
                .expect("unsettled_tasks 锁不会中毒");
            *unsettled.entry(tid).or_insert(0) += 1;
        }
        self.state_notify.notify_waiters();

        let wrote = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        }
        .await;

        if let Err(err) = wrote {
            self.remove_pending_and_settle(req_id);
            *stdin_guard = None;
            self.closed.store(true, Ordering::Release);
            self.state_notify.notify_waiters();
            return Err(PluginError::Crashed(self.decorate_reason(
                &format!("写入请求失败：{err}"),
                options.suppress_stderr,
            )));
        }

        Ok((req_id, done_rx))
    }

    fn remove_pending_and_settle(&self, req_id: u64) -> Option<PendingEntry> {
        let removed = self
            .pending
            .lock()
            .expect("pending 锁不会中毒")
            .remove(&req_id);
        if let Some(entry) = &removed
            && let Some(tid) = entry.task_id
        {
            let mut unsettled = self
                .unsettled_tasks
                .lock()
                .expect("unsettled_tasks 锁不会中毒");
            if let Some(count) = unsettled.get_mut(&tid) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    unsettled.remove(&tid);
                    drop(unsettled);
                    self.settled_notify.notify_waiters();
                }
            }
        }
        self.state_notify.notify_waiters();
        removed
    }

    pub fn decorate_reason(&self, reason: &str, suppress_stderr: bool) -> String {
        format_reason(
            reason,
            &self.stderr,
            self.suppress_stderr || suppress_stderr,
        )
    }

    pub(crate) fn is_idle_now(&self) -> bool {
        self.active_flows.load(Ordering::Acquire) == 0
            && self.pending.lock().expect("pending 锁不会中毒").is_empty()
    }
}

// 并发请求或调速通知会在 select! 里打断读取。保留未完成的行，整行收齐后再校验 UTF-8。
async fn read_bounded_line(
    stdout: &mut BufReader<ChildStdout>,
    partial: &mut Vec<u8>,
) -> std::io::Result<String> {
    stdout
        .take((REPLY_LIMIT - partial.len()) as u64)
        .read_until(b'\n', partial)
        .await?;
    String::from_utf8(std::mem::take(partial))
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

enum GreetFailure {
    Cancelled,
    Broken(String),
}

async fn greet_multiplex(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    manifest: &Manifest,
    hello: &serde_json::Value,
    host_ops: &HostOpsContext,
    initial_proxy: &str,
    cancel: &CancellationToken,
) -> Result<HelloAck, GreetFailure> {
    let wrote = async {
        stdin.write_all(format!("{hello}\n").as_bytes()).await?;
        stdin.flush().await
    }
    .await;
    if let Err(err) = wrote {
        return Err(GreetFailure::Broken(format!("写入 hello 失败：{err}")));
    }

    let deadline = tokio::time::Instant::now() + HELLO_TIMEOUT;
    let empty_hosts = BTreeSet::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut partial = Vec::new();
        let read_res = tokio::select! {
            res = tokio::time::timeout(remaining, read_bounded_line(stdout, &mut partial)) => res,
            () = cancel.cancelled() => return Err(GreetFailure::Cancelled),
        };
        let line = match read_res {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => return Err(GreetFailure::Broken(format!("读取 hello 失败：{err}"))),
            Err(_) => {
                return Err(GreetFailure::Broken(format!(
                    "hello 自检超过 {} 秒未响应",
                    HELLO_TIMEOUT.as_secs()
                )));
            }
        };
        if line.is_empty() {
            return Err(GreetFailure::Broken("进程在 hello 阶段意外退出".to_owned()));
        }
        if !line.ends_with('\n') {
            return Err(GreetFailure::Broken(format!(
                "hello 单行响应超过 {REPLY_LIMIT} 字节"
            )));
        }
        if let Ok(host_frame) = serde_json::from_str::<HostOpFrame>(&line) {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let reply = match tokio::time::timeout(
                rem,
                host_ops.execute(
                    host_frame,
                    Some(initial_proxy),
                    &empty_hosts,
                    cancel.child_token(),
                ),
            )
            .await
            {
                Ok(reply) => reply,
                Err(_) => {
                    return Err(GreetFailure::Broken(format!(
                        "hello 阶段 host_op 超过 {} 秒未响应",
                        HELLO_TIMEOUT.as_secs()
                    )));
                }
            };
            let write_rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let write_res = tokio::time::timeout(write_rem, async {
                stdin.write_all(format!("{reply}\n").as_bytes()).await?;
                stdin.flush().await
            })
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    return Err(GreetFailure::Broken(format!(
                        "写入 hello 阶段 host_op 响应失败：{err}"
                    )));
                }
                Err(_) => {
                    return Err(GreetFailure::Broken(format!(
                        "写入 hello 阶段 host_op 响应超过 {} 秒超时",
                        HELLO_TIMEOUT.as_secs()
                    )));
                }
            }
            continue;
        }
        let env: RawFrame = serde_json::from_str(&line)
            .map_err(|err| GreetFailure::Broken(format!("hello 响应不是合法 JSON：{err}")))?;
        if env.id != 0 {
            return Err(GreetFailure::Broken(format!(
                "hello 响应编号为 {}，应为 0",
                env.id
            )));
        }
        if env.ok.is_none()
            && env.error.is_none()
            && (env.stage.is_some() || env.progress.is_some())
        {
            continue;
        }
        match (env.ok, env.error) {
            (Some(ok), None) => {
                let ack: HelloAck = serde_json::from_value(ok)
                    .map_err(|err| GreetFailure::Broken(format!("hello 响应格式错误：{err}")))?;
                validate_hello_ack(manifest, &ack).map_err(GreetFailure::Broken)?;
                return Ok(ack);
            }
            (None, Some(err)) => return Err(GreetFailure::Broken(err.message)),
            _ => {
                return Err(GreetFailure::Broken(
                    "hello 响应须恰好包含 ok 或 error 之一".to_owned(),
                ));
            }
        }
    }
}

enum StopDecision {
    GracefulShutdown,
    ForceKill {
        cause_id: Option<u64>,
        reason: String,
    },
    UnexpectedExit(String),
}

async fn run_multiplex_lifecycle(
    proc: Arc<MultiplexProc>,
    mut stdout: BufReader<ChildStdout>,
    mut child: Child,
    mut stderr_task: Option<tokio::task::JoinHandle<()>>,
    evict_token: CancellationToken,
    _slot_guard: OwnedMutexGuard<()>,
    _shared_dir_guard: Option<OwnedRwLockReadGuard<()>>,
) {
    let mut idle_since: Option<tokio::time::Instant> = Some(tokio::time::Instant::now());

    let mut partial = Vec::new();
    let decision = loop {
        // 先注册并启用通知等待，再检查空闲状态与终止条件，闭合状态检查与 select 之间的全部漏唤醒窗口。
        let state_notified = proc.state_notify.notified();
        let kill_notified = proc.force_kill_notify.notified();
        tokio::pin!(state_notified, kill_notified);
        state_notified.as_mut().enable();
        kill_notified.as_mut().enable();

        if !proc.is_idle_now() {
            idle_since = None;
        } else if idle_since.is_none() {
            idle_since = Some(tokio::time::Instant::now());
        }

        if proc.force_kill_cause.lock().expect("锁不会中毒").is_some() {
            let (cause_id, reason) = proc
                .force_kill_cause
                .lock()
                .expect("锁不会中毒")
                .take()
                .unwrap_or((None, "插件进程被强制重置".to_owned()));
            break StopDecision::ForceKill { cause_id, reason };
        }

        if proc.shutdown_now_flag.load(Ordering::Acquire) {
            break StopDecision::GracefulShutdown;
        }

        if (proc.draining.load(Ordering::Acquire) || evict_token.is_cancelled())
            && proc.is_idle_now()
        {
            break StopDecision::GracefulShutdown;
        }

        let idle_deadline = idle_since.map(|since| since + MULTIPLEX_IDLE_TIMEOUT);

        tokio::select! {
            biased;
            () = &mut kill_notified => {
                continue;
            }
            read_res = read_bounded_line(&mut stdout, &mut partial) => {
                match read_res {
                    Ok(line) if line.is_empty() => {
                        break StopDecision::UnexpectedExit("进程意外退出".to_owned());
                    }
                    Ok(line) if !line.ends_with('\n') => {
                        break StopDecision::ForceKill {
                            cause_id: None,
                            reason: format!("单行响应超过 {REPLY_LIMIT} 字节"),
                        };
                    }
                    Ok(line) => {
                        if let Err(violation) = dispatch_multiplex_line(&proc, &line) {
                            break StopDecision::ForceKill {
                                cause_id: None,
                                reason: violation,
                            };
                        }
                    }
                    Err(err) => {
                        break StopDecision::UnexpectedExit(format!("读取响应失败：{err}"));
                    }
                }
            }
            () = &mut state_notified => {
                continue;
            }
            () = evict_token.cancelled(), if !evict_token.is_cancelled() => {
                proc.draining.store(true, Ordering::Release);
            }
            () = async {
                match idle_deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if proc.is_idle_now() {
                    break StopDecision::GracefulShutdown;
                }
            }
        }
    };

    proc.closed.store(true, Ordering::Release);
    proc.proc_cancel.cancel();

    match decision {
        StopDecision::GracefulShutdown => {
            let taken_stdin = tokio::time::timeout(Duration::from_secs(2), async {
                proc.stdin.lock().await.take()
            })
            .await
            .ok()
            .flatten();
            if let Some(stdin) = taken_stdin {
                let shutdown_id = proc.next_id.fetch_add(1, Ordering::AcqRel);
                let _ =
                    shutdown_single_process(stdin, stdout, &mut child, shutdown_id, partial).await;
            } else {
                force_kill_child(&mut child).await;
            }
            if let Some(mut reading) = stderr_task.take() {
                let _ = tokio::time::timeout(STDERR_WAIT, &mut reading).await;
            }
            fail_all_remaining(&proc, None, "插件进程已关闭", false);
        }
        StopDecision::ForceKill { cause_id, reason } => {
            // 先强杀子进程（立刻关闭管道读端并唤醒所有阻塞于 stdin 的回写任务），再回收 stdin 锁，杜绝死锁。
            force_kill_child(&mut child).await;
            let _ = proc.stdin.lock().await.take();
            if let Some(mut reading) = stderr_task.take() {
                let _ = tokio::time::timeout(STDERR_WAIT, &mut reading).await;
            }
            fail_all_remaining(&proc, cause_id, &reason, cause_id.is_some());
        }
        StopDecision::UnexpectedExit(reason) => {
            force_kill_child(&mut child).await;
            let _ = proc.stdin.lock().await.take();
            if let Some(mut reading) = stderr_task.take() {
                let _ = tokio::time::timeout(STDERR_WAIT, &mut reading).await;
            }
            let count = proc.pending.lock().expect("pending 锁不会中毒").len();
            fail_all_remaining(&proc, None, &reason, count > 1);
        }
    }
}

fn dispatch_multiplex_line(proc: &Arc<MultiplexProc>, raw_line: &str) -> Result<(), String> {
    // 优先识别插件发出的宿主受控反向调用帧（含 `host_id` 与 `host_op`），在 spawn 前先取信号量防无界 spawn OOM。
    if let Ok(host_frame) = serde_json::from_str::<HostOpFrame>(raw_line) {
        let Some(permit) = proc.host_ops.try_acquire_permit() else {
            let busy = HostOpsContext::busy_reply(host_frame.host_id);
            if proc.busy_reply_tx.try_send(busy.to_string()).is_err() {
                return Err(
                    "插件反向宿主调用并发超限且有界拒绝队列已满，强制终止异常子进程".to_owned(),
                );
            }
            return Ok(());
        };
        let (req_cancel, req_hosts) = match host_frame.req_id {
            Some(req_id) => proc
                .pending
                .lock()
                .expect("pending 锁不会中毒")
                .get(&req_id)
                .map(|entry| (entry.cancel.child_token(), entry.request_hosts.clone()))
                .unwrap_or_else(|| (proc.proc_cancel.child_token(), BTreeSet::new())),
            None => (proc.proc_cancel.child_token(), BTreeSet::new()),
        };
        let proxy = proc
            .current_proxy
            .lock()
            .expect("current_proxy 锁不会中毒")
            .clone();
        let proc_bg = proc.clone();
        tokio::spawn(async move {
            let reply = proc_bg
                .host_ops
                .execute_with_permit(permit, host_frame, Some(&proxy), &req_hosts, req_cancel)
                .await;
            let write_fut = async {
                let mut stdin_guard = proc_bg.stdin.lock().await;
                if let Some(stdin) = stdin_guard.as_mut() {
                    let line = format!("{reply}\n");
                    if stdin.write_all(line.as_bytes()).await.is_ok() {
                        let _ = stdin.flush().await;
                    }
                }
            };
            tokio::select! {
                () = proc_bg.proc_cancel.cancelled() => {}
                () = write_fut => {}
            }
        });
        return Ok(());
    }

    let frame: RawFrame =
        serde_json::from_str(raw_line).map_err(|err| format!("响应不是合法的协议 JSON：{err}"))?;
    let max_allocated = proc.next_id.load(Ordering::Acquire);
    if frame.id == 0 || frame.id >= max_allocated {
        return Err(format!("收到未分配请求编号 {} 的响应", frame.id));
    }

    let is_intermediate = frame.ok.is_none()
        && frame.error.is_none()
        && (frame.stage.is_some() || frame.progress.is_some());

    if is_intermediate {
        let tx = proc
            .pending
            .lock()
            .expect("pending 锁不会中毒")
            .get(&frame.id)
            .and_then(|entry| entry.intermediate_tx.clone());
        // 8.2.2：已结束 id 的迟到 stage / progress 直接静默丢弃
        if let Some(tx) = tx {
            if let Some(stage) = frame.stage {
                let _ = tx.send(IntermediateEvent::Stage(stage));
            }
            if let Some(prog) = frame.progress {
                let _ = tx.send(IntermediateEvent::Progress {
                    bytes: prog.bytes.unwrap_or(0.0).max(0.0) as u64,
                    total: prog.total.map(|t| t.max(0.0) as u64),
                });
            }
        }
        return Ok(());
    }

    if frame.ok.is_some() == frame.error.is_some() {
        return Err(format!(
            "请求 {} 的终态响应须恰好包含 ok 或 error 之一",
            frame.id
        ));
    }

    let Some(entry) = proc.remove_pending_and_settle(frame.id) else {
        // 8.2.2：未知 id 的终态或同一 id 的第二次终态按协议违例判定进程异常
        return Err(format!(
            "收到已完成或未知请求编号 {} 的重复终态响应",
            frame.id
        ));
    };

    let _ = entry.done_tx.send(Ok(TerminalReply {
        raw_len: raw_line.len(),
        ok: frame.ok,
        error: frame.error,
    }));
    Ok(())
}

fn fail_all_remaining(
    proc: &MultiplexProc,
    cause_id: Option<u64>,
    reason: &str,
    collateral_for_peers: bool,
) {
    proc.proc_cancel.cancel();
    {
        let mut tokens = proc.flow_tokens.lock().expect("flow_tokens 锁不会中毒");
        for tok in tokens.drain(..) {
            tok.cancel();
        }
    }
    let drained: Vec<(u64, PendingEntry)> = proc
        .pending
        .lock()
        .expect("pending 锁不会中毒")
        .drain()
        .collect();
    {
        let mut unsettled = proc
            .unsettled_tasks
            .lock()
            .expect("unsettled_tasks 锁不会中毒");
        unsettled.clear();
    }
    proc.settled_notify.notify_waiters();

    for (req_id, entry) in drained {
        entry.cancel.cancel();
        let decorated = proc.decorate_reason(reason, entry.suppress_stderr);
        let err = if let Some(error) = proc.control_error() {
            error
        } else if collateral_for_peers && Some(req_id) != cause_id {
            PluginError::CollateralReset(decorated)
        } else {
            PluginError::Crashed(decorated)
        };
        let _ = entry.done_tx.send(Err(err));
    }
}

fn initial_deadline(policy: CallTimeout) -> tokio::time::Instant {
    let dur = match policy {
        CallTimeout::Fixed(d) | CallTimeout::Resolve { normal: d, .. } | CallTimeout::Stall(d) => d,
    };
    tokio::time::Instant::now() + dur
}

fn timeout_error_for(policy: CallTimeout, waiting_cookies: bool) -> PluginError {
    match policy {
        CallTimeout::Fixed(d) | CallTimeout::Stall(d) => PluginError::TimedOut(d.as_secs()),
        CallTimeout::Resolve {
            normal,
            cookie_wait,
        } => {
            if waiting_cookies && let Some(cw) = cookie_wait {
                PluginError::Cookies {
                    reason: CookieReason::Stalled,
                    message: format!("等待读取浏览器 Cookie 超过 {} 秒", cw.as_secs()),
                }
            } else {
                PluginError::TimedOut(normal.as_secs())
            }
        }
    }
}

fn format_reason(reason: &str, stderr: &Arc<Mutex<String>>, suppress_stderr: bool) -> String {
    if suppress_stderr {
        return reason.to_owned();
    }
    let tail = stderr.lock().expect("stderr 锁不会中毒").clone();
    let tail = tail.trim();
    if tail.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}；{tail}")
    }
}

fn build_slot_sandbox_policy(
    plugin: &LoadedPlugin,
    runtimes: &BTreeMap<RuntimeKind, PathBuf>,
    primary_runtime: &Path,
    sdk_path: &Path,
    site_dir: Option<&Path>,
    slot_data_dir: &Path,
    slot_cache_dir: &Path,
) -> Result<solen_sandbox::Policy, PluginError> {
    let mut policy = solen_sandbox::Policy::new();
    let is_qjs_only = plugin.manifest.is_quickjs_only();
    if is_qjs_only {
        policy.allow_exec_file(primary_runtime);
        if let Ok(real_rt) = std::fs::canonicalize(primary_runtime)
            && real_rt != *primary_runtime
        {
            policy.allow_exec_file(real_rt);
        }
        policy.forbid_network().forbid_fork();
    } else {
        policy
            .allow_python_runtime(primary_runtime)
            .map_err(|err| PluginError::Broken(format!("解析 Python 沙盒路径失败：{err}")))?;
        for kind in &plugin.manifest.runtimes {
            if *kind == RuntimeKind::Python {
                continue;
            }
            if let Some(rt_path) = runtimes.get(kind) {
                policy.allow_exec_file(rt_path);
                if let Ok(real_rt) = std::fs::canonicalize(rt_path)
                    && real_rt != *rt_path
                {
                    policy.allow_exec_file(real_rt);
                }
            }
        }
    }
    policy.allow_read_only_dir(&plugin.dir);
    let sdk_version_dir = sdk_path
        .parent()
        .expect("materialize_sdk 始终写出到 sdk-<hash> 子目录下");
    policy.allow_read_only_dir(sdk_version_dir);
    if !is_qjs_only {
        if let Some(site_dir) = site_dir {
            policy.allow_read_map_dir(site_dir);
        }
        policy
            .allow_read_write_dir(slot_data_dir)
            .allow_read_write_dir(slot_cache_dir);
    }
    Ok(policy)
}
