//! 插件进程生命周期管理：启动引导、`hello` 握手与自检、协议 1 无状态进程池、协议 2 全双工多路复用槽与交互会话 `FlowSession`。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use solen_sandbox::{Child, ChildStdin, ChildStdout, SpawnError, SpawnSpec, StdioMode};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{RwLock, RwLockReadGuard, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::contracts::{
    CloudCleanupOutput, CloudFilesOutput, CloudLinkOutput, CloudOffloadOutput, CloudPollOutput,
    CloudScheme, GenericPage, InstanceCallPayload, PostprocessProgress, PostprocessRunOutput,
    PostprocessRunRequest, ResolveUrlOutput, StorageListOutput, StorageResolveOutput, StorageRoot,
    TorrentFileEntry, TorrentSearchOutput, TorrentSearchQuery, ValidateInstanceOutput,
    VideoBrowseQuery, VideoCategoriesOutput, VideoDetail, VideoResolveOutput, VideoWorkPage,
    parse_cloud_cleanup_ok, parse_cloud_files_ok, parse_cloud_link_ok, parse_cloud_offload_ok,
    parse_cloud_poll_ok, parse_generic_page_ok, parse_postprocess_run_ok, parse_resolve_url_ok,
    parse_storage_list_ok, parse_storage_resolve_ok, parse_storage_roots_ok,
    parse_torrent_files_ok, parse_torrent_search_ok, parse_validate_instance_ok,
    parse_video_categories_ok, parse_video_detail_ok, parse_video_resolve_ok, parse_video_works_ok,
    validate_cursor, validate_path_string,
};
use crate::host_ops::{HostOpFrame, HostOpsContext, extract_request_instance_hosts};
use crate::manifest::{
    Isolation, LoadedPlugin, Op, PROTOCOL_V2, PROTOCOL_V3, PROTOCOL_VERSION, Permission,
    RuntimeKind, SessionMode, SessionScope, UiEntryOp,
};
use crate::multiplex::{
    BEST_EFFORT_OP_TIMEOUT, CLAIM_TIMEOUT, CallOptions, CallTimeout, FLOW_CANCEL_TIMEOUT,
    FLOW_OPEN_TIMEOUT, FLOW_POLL_TIMEOUT, FLOW_SUBMIT_TIMEOUT, IntermediateEvent,
    MultiplexFlowLease, MultiplexProc, MultiplexSpawnSpec, OPTIONS_TIMEOUT, SessionRole,
    SlotGateRegistry, SlotKey, TerminalReply, V2HelloParams, build_v2_hello, force_kill_child,
    shutdown_single_process, slot_paths_and_role, validate_hello_ack,
};
use crate::protocol::{
    ClaimAnswer, CookieReason, DownloadBy, DownloadRequest, FormatKey, HelloAck, HookKind,
    KEY_RAW_LIMIT, KeyRequest, OptionItem, PluginError, ResolveOutput, ResolveRequest,
    SegmentRequest, WireError, WireResolveOk, format_key_wire,
};
use crate::ui::{
    BrowseStep, LoginStep, UiView, account_dir_key, parse_login_step, validate_account_id,
    validate_ui_key,
};

/// 随应用分发的 Python 辅助与引导模块源码。
pub const PYTHON_SDK: &str = include_str!("solen_plugin.py");
/// 随应用分发的 QuickJS-NG 受控引导脚本源码。
pub const QUICKJS_SDK: &str = include_str!("solen_plugin_qjs.js");
/// QuickJS-NG 单个插件进程的内存上限（KiB，128 MiB）。
pub(crate) const QUICKJS_MEMORY_LIMIT_KB: &str = "131072";
/// QuickJS-NG 单个插件进程的调用栈上限（KiB，1 MiB）。
pub(crate) const QUICKJS_STACK_SIZE_KB: &str = "1024";

/// 单个无状态插件同时运行的最大常驻 `resolve` 进程数。
pub const WORKERS: usize = 2;
/// 声明多源 `instances` 的无状态插件最大并发槽位数（防止 2 个慢源阻塞其余健康实例）。
const MULTI_INSTANCE_WORKERS: usize = 8;
/// 本地并发槽位排队超时的明确提示（调用方据此不计入远端节点熔断失败）。
pub const LOCAL_SLOT_BUSY_REASON: &str = "本地并发槽位已满，本次等待超时";
/// 无状态插件常驻子进程（`idle` 与 `quick`）空闲超过此时长后自动优雅退出，释放后台 Python 进程内存。
const STATELESS_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
/// 标准错误输出保留的末尾字节数。
pub(crate) const STDERR_TAIL: usize = 8192;
/// 单行协议消息的最大字节数（64 MiB）。
pub(crate) const REPLY_LIMIT: usize = 64 << 20;
/// `hello` 握手与自检的最长等待时间。
pub(crate) const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
/// 声明了 `browser-cookies` 权限的插件在发出首个 `stage` 前的最长等待时间（等待钥匙串或密钥环授权）。
const COOKIE_WAIT: Duration = Duration::from_secs(3 * 60);
/// 交由插件执行 `download` 时允许无进度输出的最长时间。
const STALL: Duration = Duration::from_secs(5 * 60);
/// 交由插件执行 `postprocess.run` 时允许无进度输出的最长时间（适应重型本地推理/处理）。
const POSTPROCESS_STALL: Duration = Duration::from_secs(15 * 60);
/// 进程退出后等待读取完标准错误管道的时限。
pub(crate) const STDERR_WAIT: Duration = Duration::from_secs(1);
/// 发送强制终止信号后等待进程退出的时限。
pub(crate) const STOP_WAIT: Duration = Duration::from_secs(5);

/// 创建 [`Runner`] 所需的运行环境配置。
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub plugin: LoadedPlugin,
    /// 运行时可执行文件路径（须覆盖清单 `runtimes` 声明的全部项）。
    pub runtimes: BTreeMap<RuntimeKind, PathBuf>,
    /// 插件第三方 Python 依赖目录（`pip --target` 装出的目录）；无依赖时为 `None`。
    pub site_dir: Option<PathBuf>,
    /// 插件专属可读写数据目录（无状态与 `scope: "plugin"` 直接使用，`scope: "account"` 按槽划分子目录）。
    pub data_dir: PathBuf,
    /// 插件专属缓存目录。
    pub cache_dir: PathBuf,
    /// 存放按内容哈希命名的 `sdk-<hash>/solen_plugin.py` 的目录。
    pub sdk_dir: PathBuf,
    /// 用户保存的插件设置项值（缺省项自动按清单默认值填充）。
    pub settings: BTreeMap<String, serde_json::Value>,
    /// 单次 `resolve` 的常规超时时间。
    pub timeout: Duration,
    /// 服务层跨 `Runner` 代际全局共享的槽位生命周期互斥锁表。
    pub slot_gates: Arc<SlotGateRegistry>,
    /// 协议 2 子进程启动握手 `hello.proxy` 初始代理 URL（直连为空字符串）。
    pub initial_proxy: String,
    /// 协议 2 子进程启动握手 `hello.speed_limit` 初始限速（字节/秒）。
    pub initial_speed_limit: Option<u64>,
}

/// 拉起单请求插件子进程的沙盒与角色选项。
struct SpawnRoleOptions<'a> {
    extra_rw_dirs: &'a [PathBuf],
    extra_ro_files: &'a [PathBuf],
    role: SessionRole,
    suppress_stderr: bool,
    route: Option<&'a str>,
    dying: &'a Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

/// 一个已通过 `hello` 握手的单请求插件子进程（无状态模式或 `hello_check` 使用）。
struct Worker {
    protocol: u32,
    /// 单请求进程当前收到的代理，用于在分发错误前移除插件回显的地址与凭据。
    proxy: String,
    suppress_stderr: bool,
    host_ops: HostOpsContext,
    request_hosts: BTreeSet<String>,
    req_host_cancel: CancellationToken,
    child: Option<Child>,
    dying: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    stdin_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    stdin_writer: Option<tokio::task::JoinHandle<Result<ChildStdin, String>>>,
    stdout: Option<BufReader<ChildStdout>>,
    stderr: Arc<Mutex<String>>,
    reading: Option<tokio::task::JoinHandle<()>>,
    next_id: u64,
    shared_dir_guard: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

impl Worker {
    fn reply(&self, line: &str) -> Result<Envelope, serde_json::Error> {
        let mut reply: Envelope = serde_json::from_str(line)?;
        if let Some(error) = &mut reply.error {
            error.redact_proxy(&self.proxy);
        }
        Ok(reply)
    }

    async fn reclaim_stdin(&mut self) -> Option<ChildStdin> {
        drop(self.stdin_tx.take());
        let writer = self.stdin_writer.take()?;
        tokio::time::timeout(STOP_WAIT, writer)
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(Result::ok)
    }

    /// 停止进程（协议 >= 2 先发 3 秒 `op: "shutdown"`，逾时再强杀进程组并等待至多 [`STOP_WAIT`]）。
    async fn stop(mut self) {
        self.req_host_cancel.cancel();
        let dir_guard = self.shared_dir_guard.take();
        let mut stdin = self.reclaim_stdin().await;
        let Some(mut child) = self.child.take() else {
            drop(dir_guard);
            return;
        };
        if self.protocol >= PROTOCOL_V2
            && let (Some(stdin), Some(stdout)) = (stdin.take(), self.stdout.take())
        {
            let _ =
                shutdown_single_process(stdin, stdout, &mut child, self.next_id, Vec::new()).await;
            drop(dir_guard);
            return;
        }
        drop(stdin);
        drop(self.stdout.take());
        force_kill_child(&mut child).await;
        drop(dir_guard);
    }

    /// 供协议 >= 2 的 `hello_check` / `plugin-check` 使用：严格校验 `shutdown` 收到 `ok` 且子进程以退出码 0 正常结束。
    async fn stop_strict(mut self) -> Result<(), String> {
        self.req_host_cancel.cancel();
        let dir_guard = self.shared_dir_guard.take();
        let stdin = self.reclaim_stdin().await;
        let Some(mut child) = self.child.take() else {
            drop(dir_guard);
            return Ok(());
        };
        let res = if self.protocol >= PROTOCOL_V2 {
            let stdin = stdin.ok_or_else(|| "子进程标准输入写入任务已异常关闭".to_owned())?;
            let stdout = self.stdout.take().expect("worker stdout 存在");
            shutdown_single_process(stdin, stdout, &mut child, self.next_id, Vec::new()).await
        } else {
            drop(stdin);
            drop(self.stdout.take());
            force_kill_child(&mut child).await;
            Ok(())
        };
        drop(dir_guard);
        res
    }

    fn alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.req_host_cancel.cancel();
        drop(self.stdin_tx.take());
        if let Some(writer) = self.stdin_writer.take() {
            writer.abort();
        }
        let dir_guard = self.shared_dir_guard.take();
        let Some(mut child) = self.child.take() else {
            drop(dir_guard);
            return;
        };
        if child.id().is_none() {
            drop(dir_guard);
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let handle = tokio::spawn(async move {
                let _keep_dir = dir_guard;
                child.terminate_tree(STOP_WAIT).await;
            });
            let mut dying = self.dying.lock().expect("dying 锁不会中毒");
            dying.retain(|task| !task.is_finished());
            dying.push(handle);
        } else {
            child.terminate_tree_sync(STOP_WAIT);
            drop(dir_guard);
        }
    }
}

type ProxyResolver = Arc<dyn Fn(Option<&Url>) -> Result<Option<Url>, PluginError> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct RunnerControlState {
    proxy: String,
    proxy_revision: u64,
    resolver: Option<ProxyResolver>,
    proxy_error: Option<PluginError>,
    process_speed_limit: Option<u64>,
    slot_speed_limits: BTreeMap<SlotKey, Option<u64>>,
    pub(crate) task_limits: BTreeMap<i64, Option<u64>>,
}

/// 与单次调用一起保留。无状态进程不接收代理变更，因而没有版本号。
struct RequestProxy {
    url: Option<Url>,
    revision: Option<u64>,
}

struct PreparedRequest<'a> {
    frame: (serde_json::Value, RwLockReadGuard<'a, RunnerControlState>),
    proxy: RequestProxy,
}

fn proxy_from_wire(wire: &str) -> Result<Option<Url>, PluginError> {
    (!wire.is_empty())
        .then(|| {
            Url::parse(wire).map_err(|error| PluginError::Proxy(format!("代理地址无效：{error}")))
        })
        .transpose()
}

impl RunnerControlState {
    fn limit_for(&self, key: &SlotKey) -> Option<u64> {
        self.slot_speed_limits
            .get(key)
            .copied()
            .unwrap_or(self.process_speed_limit)
    }
}

/// 空闲池中等待复用的无状态子进程及其归还时刻。
struct IdleWorker {
    worker: Worker,
    parked_at: std::time::Instant,
}

/// 单个插件的进程管理器。
pub struct Runner {
    config: RunnerConfig,
    effective_settings: BTreeMap<String, serde_json::Value>,
    idle: Arc<Mutex<VecDeque<IdleWorker>>>,
    slots: Semaphore,
    slot_capacity: usize,
    dying: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// 无状态模式专供 `claim`、`options` 使用的快速槽。
    quick: Arc<tokio::sync::Mutex<Option<IdleWorker>>>,
    /// 按需拉起的无状态空闲子进程回收协程（池空时在持锁核对后自动退出）。
    idle_reaper: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// 新子进程归还时唤醒回收协程重算最早过期时刻。
    reaper_wake: Arc<tokio::sync::Notify>,
    /// 排干空闲池时通知回收协程在当前子进程停止完成后优雅退出（避免 `abort` 截断内核句柄回收）。
    reaper_stop: CancellationToken,
    /// 无状态空闲子进程回收超时（默认 [`STATELESS_IDLE_TIMEOUT`]）。
    stateless_idle_timeout: Duration,
    /// 协议 2 `multiplex` 模式下按槽复用的常驻进程表。
    multiplex_slots: tokio::sync::Mutex<HashMap<SlotKey, Arc<MultiplexProc>>>,
    /// 记录本 `Runner` 曾拉起的全部 `MultiplexProc`（含排干中尚未退出的实例），供 `wait_task_settled` 与 `stop_workers` 追踪。
    tracked_multiplex: Mutex<Vec<Weak<MultiplexProc>>>,
    /// 运行期最新代理与限速快照（用于新拉起槽的 `hello` 及运行中槽的 `op: "control"` 广播）。
    control_state: RwLock<RunnerControlState>,
    // 与存储提交顺序一致。后台广播和请求准入都在取得控制锁后读取它。
    desired_proxy: Mutex<Option<ProxyResolver>>,
    /// 活跃的 HLS 回调会话（以弱引用追踪，供 `wait_idle` / `stop_workers` 统一排干与回收）。
    hooks: Mutex<Vec<Weak<HookSessionInner>>>,
    /// 插件正在卸载或服务正在关闭时取消，立即中止活跃回调并禁止拉起新回调进程。
    closing: CancellationToken,
    /// 插件已热换为新运行器：不再留存空闲子进程，允许在途任务自然收尾后退场。
    retired: AtomicBool,
    /// 用户经浏览器扩展或本机浏览器读取的纯内存站点 Cookie 状态（单锁原子维护代际、来源与授权站点，绝不落盘）。
    browser_cookies: Mutex<BrowserCookieState>,
    /// 按槽数据目录共享的 `host.kv` 互斥锁，消除无状态多 Worker 并发写 `.solen-kv.json` 丢写竞态。
    kv_locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Default)]
struct BrowserCookieState {
    cookies: Vec<crate::Cookie>,
    source: Option<String>,
    site: Option<String>,
    generation: u64,
}

impl Runner {
    /// 创建插件运行器（子进程在首次请求时按需启动；相对路径规整为绝对路径）。
    pub fn new(mut config: RunnerConfig) -> Self {
        let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
        config.plugin.dir = abs(config.plugin.dir);
        for path in config.runtimes.values_mut() {
            if path.components().count() > 1 || path.is_relative() && path.exists() {
                *path = abs(path.clone());
            }
        }
        config.site_dir = config.site_dir.map(abs);
        config.data_dir = abs(config.data_dir);
        config.cache_dir = abs(config.cache_dir);
        config.sdk_dir = abs(config.sdk_dir);

        let effective_settings = config.plugin.manifest.effective_settings(&config.settings);
        let control_state = RunnerControlState {
            proxy: config.initial_proxy.clone(),
            proxy_revision: 0,
            resolver: None,
            proxy_error: None,
            process_speed_limit: config.initial_speed_limit,
            slot_speed_limits: BTreeMap::new(),
            task_limits: BTreeMap::new(),
        };
        let has_multi_instances = config.plugin.manifest.provides.as_ref().is_some_and(|p| {
            p.video
                .as_ref()
                .and_then(|v| v.instances.as_ref())
                .is_some()
                || p.torrent
                    .as_ref()
                    .and_then(|t| t.instances.as_ref())
                    .is_some()
        });
        let worker_slots = if has_multi_instances {
            MULTI_INSTANCE_WORKERS
        } else {
            WORKERS
        };
        Runner {
            config,
            effective_settings,
            idle: Arc::new(Mutex::new(VecDeque::new())),
            slots: Semaphore::new(worker_slots),
            slot_capacity: worker_slots,
            dying: Arc::new(Mutex::new(Vec::new())),
            quick: Arc::new(tokio::sync::Mutex::new(None)),
            idle_reaper: Arc::new(Mutex::new(None)),
            reaper_wake: Arc::new(tokio::sync::Notify::new()),
            reaper_stop: CancellationToken::new(),
            stateless_idle_timeout: STATELESS_IDLE_TIMEOUT,
            multiplex_slots: tokio::sync::Mutex::new(HashMap::new()),
            tracked_multiplex: Mutex::new(Vec::new()),
            control_state: RwLock::new(control_state),
            desired_proxy: Mutex::new(None),
            hooks: Mutex::new(Vec::new()),
            closing: CancellationToken::new(),
            retired: AtomicBool::new(false),
            browser_cookies: Mutex::new(BrowserCookieState::default()),
            kv_locks: Mutex::new(HashMap::new()),
        }
    }

    fn kv_lock_for(&self, slot_data_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.kv_locks.lock().expect("kv_locks 锁不会中毒");
        locks
            .entry(slot_data_dir.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 开始一次异步浏览器 Cookie 导入并返回新代际号；提交时须核对代际仍一致，防止慢任务覆盖新状态或复活已断开登录态。
    pub fn begin_browser_cookie_import(&self) -> u64 {
        let mut guard = self
            .browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.generation = guard.generation.wrapping_add(1);
        guard.generation
    }

    /// 仅当当前代际仍等于 `expected_generation` 时原子写入导入的纯内存 Cookie；已被取消或覆盖时返回 `false`。
    pub fn commit_browser_cookie_import(
        &self,
        expected_generation: u64,
        cookies: Vec<crate::Cookie>,
        source: Option<String>,
        site: Option<String>,
    ) -> bool {
        let mut guard = self
            .browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.generation != expected_generation {
            return false;
        }
        let empty = cookies.is_empty();
        guard.cookies = cookies;
        guard.source = if empty { None } else { source };
        guard.site = if empty { None } else { site };
        true
    }

    /// 写入纯内存站点 Cookie（替换旧值，空列表即清除）。
    pub fn set_browser_cookies(&self, cookies: Vec<crate::Cookie>) {
        self.set_browser_cookies_with_meta(cookies, None, None);
    }

    /// 写入纯内存站点 Cookie 并记录来源标签与扩展授权站点（推进代际，使在途旧导入自动失效）。
    pub fn set_browser_cookies_with_meta(
        &self,
        cookies: Vec<crate::Cookie>,
        source: Option<String>,
        site: Option<String>,
    ) {
        let mut guard = self
            .browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.generation = guard.generation.wrapping_add(1);
        let empty = cookies.is_empty();
        guard.cookies = cookies;
        guard.source = if empty { None } else { source };
        guard.site = if empty { None } else { site };
    }

    /// 清除本插件持有的纯内存浏览器 Cookie 与元数据，并推进代际作废一切在途导入。
    pub fn clear_browser_cookies(&self) {
        self.set_browser_cookies_with_meta(Vec::new(), None, None);
    }

    /// 本插件当前是否持有纯内存浏览器 Cookie。
    pub fn has_browser_cookies(&self) -> bool {
        !self
            .browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cookies
            .is_empty()
    }

    /// 本插件当前纯内存浏览器 Cookie 的来源标签（无 Cookie 时恒为 `None`）。
    pub fn browser_cookie_source(&self) -> Option<String> {
        self.browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source
            .clone()
    }

    /// 本插件当前经浏览器扩展授权加载的站点标签（如 `huggingface.co` 或 `https://localhost`）。
    pub fn browser_cookie_site(&self) -> Option<String> {
        self.browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .site
            .clone()
    }

    fn browser_cookies_snapshot(&self) -> Vec<crate::Cookie> {
        self.browser_cookies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cookies
            .clone()
    }

    pub fn plugin(&self) -> &LoadedPlugin {
        &self.config.plugin
    }

    /// 返回用户实际保存的插件设置键值映射（绝不含 `manifest.settings[*].default`，供宿主安全核验用户显式配置的实例主机）。
    pub fn user_settings(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.config.settings
    }

    /// 覆盖无状态空闲子进程的自动回收时限（默认 180 秒）。
    pub fn with_stateless_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stateless_idle_timeout = timeout;
        self
    }

    pub fn id(&self) -> &str {
        &self.config.plugin.manifest.id
    }

    pub fn config(&self) -> &RunnerConfig {
        &self.config
    }

    pub fn is_multiplex(&self) -> bool {
        self.config.plugin.manifest.effective_session().0 == SessionMode::Multiplex
    }

    pub fn session_scope(&self) -> SessionScope {
        self.config
            .plugin
            .manifest
            .effective_session()
            .1
            .unwrap_or(SessionScope::Plugin)
    }

    /// 该插件在当前机器及配置的数据目录上的子进程隔离状态。
    pub fn isolation(&self) -> Isolation {
        self.config
            .plugin
            .manifest
            .isolation_in(Some(&self.config.data_dir))
    }

    /// 返回指定业务请求（带可选 `account_id`）所属的常驻进程槽位键。
    pub fn business_slot_key_for(&self, account_id: Option<&str>) -> SlotKey {
        self.business_slot_key(account_id)
    }

    /// 计算 `multiplex` 下载在所属槽沙盒缓存目录下的每任务专属暂存目录 `<proc_cache_dir>/staging/task-<task_id>`。
    pub fn slot_staging_task_dir(&self, account_id: Option<&str>, task_id: i64) -> PathBuf {
        let scope = self.session_scope();
        let slot_key = self.business_slot_key(account_id);
        let (_, slot_cache_dir, _) = slot_paths_and_role(
            scope,
            &self.config.data_dir,
            &self.config.cache_dir,
            &slot_key,
        );
        slot_cache_dir
            .join("staging")
            .join(format!("task-{task_id}"))
    }

    /// 在本插件受控缓存根下安全校验并创建暂存子目录（拒绝任何符号链接或 NTFS Junction 重解析点）。
    pub fn prepare_staging_subdir(&self, subdir: &Path) -> Result<PathBuf, PluginError> {
        let roots = [
            self.config.cache_dir.as_path(),
            self.config.data_dir.as_path(),
        ];
        solen_sandbox::ensure_verified_dir(&roots, subdir).map_err(|err| {
            PluginError::Disk(format!(
                "校验或创建暂存目录 {} 失败：{err}",
                subdir.display()
            ))
        })
    }

    /// 核验插件暂存输出文件 `staging_file` 所在的父目录链（相对本插件 `cache_dir`）不含任何符号链接或重解析点。
    pub fn verify_staging_file_parent(&self, staging_file: &Path) -> Result<(), String> {
        let Some(parent) = staging_file.parent() else {
            return Err(format!("暂存路径缺少父目录：{}", staging_file.display()));
        };
        solen_sandbox::verify_no_reparse_under(&self.config.cache_dir, parent).map_err(|err| {
            format!(
                "暂存目录包含非法符号链接或重解析点（{}）：{err}",
                parent.display()
            )
        })
    }

    /// 等待给定 `task_id` 在此插件跨代际所有常驻子进程上的阻塞 I/O 完全收尾（或进程已退出）。
    pub async fn wait_task_settled(&self, task_id: i64) {
        self.config
            .slot_gates
            .wait_task_settled(self.id(), task_id)
            .await;
        let procs = self.active_tracked_multiplex();
        for proc in procs {
            proc.wait_task_settled(task_id).await;
        }
    }

    /// 同步发布常驻进程的代理设置。解析器以 `None` 选择插件默认线路，以 `Some(url)` 按站点选路。
    /// 发布后可异步调用 [`Self::refresh_proxy`] 更新在途请求，后续业务请求也会主动同步。
    pub fn set_proxy_resolver(
        &self,
        resolve: impl Fn(Option<&Url>) -> Result<Option<Url>, PluginError> + Send + Sync + 'static,
    ) {
        *self.desired_proxy.lock().expect("代理设置锁不会中毒") = Some(Arc::new(resolve));
    }

    fn pending_proxy(&self, state: &RunnerControlState) -> Option<ProxyResolver> {
        let desired = self.desired_proxy.lock().expect("代理设置锁不会中毒");
        let desired = desired.as_ref()?;
        if state.proxy_error.is_none()
            && state
                .resolver
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, desired))
        {
            return None;
        }
        Some(desired.clone())
    }

    /// 异步任务只触发同步，不携带设置值，避免较早提交的代理在较晚的任务之后生效。
    pub async fn refresh_proxy(&self) {
        let mut state = self.control_state.write().await;
        let Some(resolve) = self.pending_proxy(&state) else {
            return;
        };
        let proxy = resolve(None).map(|url| url.map_or_else(String::new, |url| url.to_string()));
        if let Ok(proxy) = &proxy {
            self.record_proxy(&mut state, proxy);
        }
        state.proxy_error = proxy.as_ref().err().cloned();
        self.broadcast_control(proxy.map(Some), |_| None, None)
            .await;
        state.resolver = Some(resolve);
    }

    async fn current_control(
        &self,
    ) -> Result<RwLockReadGuard<'_, RunnerControlState>, PluginError> {
        let mut refreshed = false;
        loop {
            let state = self.control_state.read().await;
            // 系统代理查询失败时阻止本次请求，下次请求重新查询。
            if refreshed && let Some(error) = &state.proxy_error {
                return Err(error.clone());
            }
            if self.pending_proxy(&state).is_none() {
                return Ok(state);
            }
            drop(state);
            self.refresh_proxy().await;
            refreshed = true;
        }
    }

    fn record_proxy(&self, state: &mut RunnerControlState, proxy: &str) {
        if state.proxy != proxy || state.proxy_error.is_some() {
            proxy.clone_into(&mut state.proxy);
            state.proxy_revision += 1;
            // 改正代理配置后，已退出槽的上一条控制错误不再适用。
            for proc in self.active_tracked_multiplex() {
                proc.clear_control_error();
            }
        }
    }

    /// 动态更新代理地址与限速分配器配额，并向所有存活的 `multiplex` 进程实时推送 `op: "control"`。
    pub async fn update_control(
        &self,
        proxy: Option<Option<&Url>>,
        process_speed_limit: Option<Option<u64>>,
        task_limits: Option<&BTreeMap<i64, Option<u64>>>,
    ) {
        let mut st = self.control_state.write().await;
        let proxy_wire = proxy.map(|opt| opt.map_or_else(String::new, Url::to_string));
        if let Some(p) = &proxy_wire {
            self.record_proxy(&mut st, p);
        }
        if let Some(limit) = process_speed_limit {
            st.process_speed_limit = limit;
            st.slot_speed_limits.clear();
        }
        if let Some(tasks) = task_limits {
            st.task_limits.clone_from(tasks);
        }
        self.broadcast_control(Ok(proxy_wire), |_| process_speed_limit, task_limits)
            .await;
    }

    /// 多账号并发时，按各进程在途下载数分配速率配额。
    pub async fn update_slot_speed_limits(
        &self,
        slot_limits: &BTreeMap<SlotKey, Option<u64>>,
        default_process_limit: Option<u64>,
    ) {
        let mut st = self.control_state.write().await;
        st.process_speed_limit = default_process_limit;
        st.slot_speed_limits.clone_from(slot_limits);
        self.broadcast_control(Ok(None), |key| Some(st.limit_for(key)), None)
            .await;
    }

    // 写锁一直持有到所有进程确认或退出。并行更新不同槽，同一槽不会发生控制帧乱序。
    async fn broadcast_control(
        &self,
        proxy: Result<Option<String>, PluginError>,
        limit_for: impl Fn(&SlotKey) -> Option<Option<u64>>,
        tasks: Option<&BTreeMap<i64, Option<u64>>>,
    ) {
        let mut pending = tokio::task::JoinSet::new();
        for proc in self.active_tracked_multiplex() {
            let proxy = proxy.clone();
            let limit = limit_for(proc.slot_key());
            let tasks = tasks.cloned();
            pending.spawn(async move {
                let result = match proxy {
                    Ok(proxy) => {
                        proc.push_control(proxy.as_deref(), limit, tasks.as_ref())
                            .await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    proc.reject_control(error).await;
                }
            });
        }
        while let Some(done) = pending.join_next().await {
            done.expect("插件控制消息发送任务不应中途退出");
        }
    }

    /// 系统代理按网页地址选路。未注册解析器的独立调用方保留入参，仅在握手或排队期间变更时同步。
    async fn prepare_request(
        &self,
        mut payload: serde_json::Value,
        previous_proxy: &str,
    ) -> Result<PreparedRequest<'_>, PluginError> {
        let state = self.current_control().await?;
        let mut selected = None;
        if let Some(wire) = payload.get("proxy") {
            selected = if let Some(resolve) = &state.resolver {
                let url = payload["url"]
                    .as_str()
                    .map(|raw| Url::parse(raw).expect("请求网址由 Url 序列化"));
                resolve(url.as_ref())?
            } else if previous_proxy != state.proxy {
                proxy_from_wire(&state.proxy)?
            } else {
                proxy_from_wire(wire.as_str().expect("代理地址由宿主序列化为字符串"))?
            };
            payload["proxy"] = serde_json::Value::String(
                selected.as_ref().map_or_else(String::new, Url::to_string),
            );
        }
        Ok(PreparedRequest {
            proxy: RequestProxy {
                url: selected,
                revision: Some(state.proxy_revision),
            },
            frame: (payload, state),
        })
    }

    /// 关停指定账号的常驻多路复用子进程并等待跨代际槽锁彻底释放（供退登与同号重登目录替换前调用）。
    pub async fn shutdown_account_slot(&self, account_id: &str) {
        let key = SlotKey::Account(account_dir_key(account_id));
        let taken = self.multiplex_slots.lock().await.remove(&key);
        if let Some(proc) = taken {
            proc.shutdown_now().await;
        }
        let _guard = self.config.slot_gates.evict_and_lock(self.id(), key).await;
    }

    /// 在不废止当前运行器的前提下，优雅回收无状态空闲进程池中的子进程（供无状态插件 `logout` 后清理残留进程）。
    pub async fn drain_idle_stateless(&self) {
        self.drain_idle_pools().await;
    }

    /// 非 `account` 作用域插件退登最后一个账号时：先优雅关停当前空闲的共享目录子进程（含 `PluginShared`、`Quick` 与无状态空闲池），
    /// 随后仅在获得跨代际独占写守卫（确认此刻无任何存活子进程持有根 `data_dir` / `cache_dir`）时物理清扫 `data_dir` 与非 `staging/` 的 `cache_dir`。
    pub async fn purge_shared_dirs_if_idle(&self) -> bool {
        if self.is_multiplex() {
            let idle_procs = {
                let mut slots = self.multiplex_slots.lock().await;
                let shared_busy = slots
                    .get(&SlotKey::PluginShared)
                    .is_some_and(|p| !p.is_idle_now());
                let quick_busy = slots.get(&SlotKey::Quick).is_some_and(|p| !p.is_idle_now());
                if shared_busy || quick_busy {
                    return false;
                }
                let mut removed = Vec::new();
                if let Some(p) = slots.remove(&SlotKey::PluginShared) {
                    removed.push(p);
                }
                if let Some(q) = slots.remove(&SlotKey::Quick) {
                    removed.push(q);
                }
                removed
            };
            for proc in idle_procs {
                proc.shutdown_now().await;
            }
        } else {
            self.drain_idle_pools().await;
        }

        let Some(write_guard) = self
            .config
            .slot_gates
            .try_acquire_shared_dir_write(self.id())
        else {
            return false;
        };
        let data_dir = self.config.data_dir.clone();
        let cache_dir = self.config.cache_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(&data_dir);
            if let Ok(entries) = std::fs::read_dir(&cache_dir) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy() != "staging" {
                        let path = entry.path();
                        if path.is_dir() {
                            let _ = std::fs::remove_dir_all(&path);
                        } else {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
        })
        .await;
        drop(write_guard);
        true
    }

    /// 等待所有在跑和排队的 `resolve` 请求与活跃的 HLS 回调会话完成后关闭名额（后续调用返回 [`PluginError::Replacing`]）。
    pub async fn wait_idle(&self) {
        self.retired.store(true, Ordering::Release);
        self.closing.cancel();
        if let Ok(all) = self
            .slots
            .acquire_many(u32::try_from(self.slot_capacity).unwrap_or(WORKERS as u32))
            .await
        {
            self.slots.close();
            drop(all);
        }
        self.close_active_hooks().await;
        self.shutdown_all_multiplex().await;
    }

    /// 热换运行器后回收空闲子进程：无状态空闲池立即停止；`multiplex` 常驻槽转入排干态（空闲即退，在途请求完成后自动优雅退出）。
    pub async fn retire_idle_workers(&self) {
        self.retired.store(true, Ordering::Release);
        let multiplex_list: Vec<Arc<MultiplexProc>> = self
            .multiplex_slots
            .lock()
            .await
            .drain()
            .map(|(_, p)| p)
            .collect();
        for proc in multiplex_list {
            proc.mark_draining();
        }
        self.drain_idle_pools().await;
    }

    /// 并发停止所有解析进程、快速查询进程、多路复用常驻进程与活跃回调会话，并等待内核句柄与文件锁释放。
    pub async fn stop_workers(&self) {
        self.retired.store(true, Ordering::Release);
        self.closing.cancel();
        let (_, _, ()) = tokio::join!(
            self.close_active_hooks(),
            self.shutdown_all_multiplex(),
            self.drain_idle_pools(),
        );
    }

    async fn shutdown_all_multiplex(&self) {
        let from_map: Vec<Arc<MultiplexProc>> = self
            .multiplex_slots
            .lock()
            .await
            .drain()
            .map(|(_, p)| p)
            .collect();
        let mut all = self.active_tracked_multiplex();
        for p in from_map {
            if !all.iter().any(|existing| Arc::ptr_eq(existing, &p)) {
                all.push(p);
            }
        }
        let mut set = tokio::task::JoinSet::new();
        for proc in all {
            set.spawn(async move {
                proc.shutdown_now().await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    fn active_tracked_multiplex(&self) -> Vec<Arc<MultiplexProc>> {
        let mut tracked = self
            .tracked_multiplex
            .lock()
            .expect("tracked_multiplex 锁不会中毒");
        let mut out = Vec::new();
        tracked.retain(|weak| {
            if let Some(strong) = weak.upgrade() {
                out.push(strong);
                true
            } else {
                false
            }
        });
        out
    }

    async fn drain_idle_pools(&self) {
        self.reaper_stop.cancel();
        let reaper = self
            .idle_reaper
            .lock()
            .expect("idle_reaper 锁不会中毒")
            .take();
        if let Some(reaper) = reaper {
            let _joined = reaper.await;
        }
        if let Some(entry) = self.quick.lock().await.take() {
            entry.worker.stop().await;
        }
        let idle: Vec<Worker> = self
            .idle
            .lock()
            .expect("idle 锁不会中毒")
            .drain(..)
            .map(|entry| entry.worker)
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for worker in idle {
            set.spawn(async move {
                worker.stop().await;
            });
        }
        while set.join_next().await.is_some() {}

        let dying: Vec<tokio::task::JoinHandle<()>> = self
            .dying
            .lock()
            .expect("dying 锁不会中毒")
            .drain(..)
            .collect();
        for task in dying {
            let _joined = task.await;
        }
    }

    /// 归还一个可复用的无状态 `Worker` 到 `idle` 池：若已退役、正在关闭或超出 [`WORKERS`] 上限则立即停止。
    async fn park_idle_worker(&self, worker: Worker) {
        worker.req_host_cancel.cancel();
        if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
            worker.stop().await;
            return;
        }
        let overflow = {
            let mut guard = self.idle.lock().expect("idle 锁不会中毒");
            if guard.len() >= WORKERS {
                Some(worker)
            } else {
                guard.push_back(IdleWorker {
                    worker,
                    parked_at: std::time::Instant::now(),
                });
                None
            }
        };
        if let Some(worker) = overflow {
            worker.stop().await;
        } else {
            self.ensure_idle_reaper();
        }
    }

    /// 池非空时确保有一个回收协程按最早过期时刻清理超时空闲的无状态子进程，池空时在持 `idle_reaper` 锁复核后退出。
    fn ensure_idle_reaper(&self) {
        if self.retired.load(Ordering::Acquire)
            || self.closing.is_cancelled()
            || self.reaper_stop.is_cancelled()
        {
            return;
        }
        let mut slot = self.idle_reaper.lock().expect("idle_reaper 锁不会中毒");
        if slot.is_some() {
            drop(slot);
            self.reaper_wake.notify_one();
            return;
        }
        let idle = self.idle.clone();
        let quick = self.quick.clone();
        let reaper_slot = self.idle_reaper.clone();
        let wake = self.reaper_wake.clone();
        let closing = self.closing.clone();
        let stop = self.reaper_stop.clone();
        let timeout = self.stateless_idle_timeout;
        *slot = Some(tokio::spawn(async move {
            loop {
                if closing.is_cancelled() || stop.is_cancelled() {
                    break;
                }
                let now = std::time::Instant::now();
                let mut expired = Vec::new();
                let mut next_deadline: Option<std::time::Instant> = None;
                {
                    let mut guard = idle.lock().expect("idle 锁不会中毒");
                    let mut remaining = VecDeque::with_capacity(guard.len());
                    while let Some(entry) = guard.pop_front() {
                        let deadline = entry.parked_at + timeout;
                        if deadline <= now {
                            expired.push(entry.worker);
                        } else {
                            next_deadline = Some(match next_deadline {
                                Some(cur) => cur.min(deadline),
                                None => deadline,
                            });
                            remaining.push_back(entry);
                        }
                    }
                    *guard = remaining;
                }
                // `try_lock` 避免被正在执行耗时 RPC 的 `call_quick` 阻塞；拿不到锁说明槽内当前无空闲进程。
                if let Ok(mut q) = quick.try_lock()
                    && let Some(entry) = q.as_ref()
                {
                    let deadline = entry.parked_at + timeout;
                    if deadline <= now {
                        if let Some(taken) = q.take() {
                            expired.push(taken.worker);
                        }
                    } else {
                        next_deadline = Some(match next_deadline {
                            Some(cur) => cur.min(deadline),
                            None => deadline,
                        });
                    }
                }
                if !expired.is_empty() {
                    for worker in expired {
                        worker.stop().await;
                    }
                    // 停止期间可能有新进程归还，立即复扫一轮。
                    continue;
                }
                let Some(deadline) = next_deadline else {
                    // 持 `idle_reaper` 锁复核两池均为空后再清槽退出，闭合与 `ensure_idle_reaper` 的并发窗口。
                    let mut guard = reaper_slot.lock().expect("idle_reaper 锁不会中毒");
                    let idle_empty = idle.lock().expect("idle 锁不会中毒").is_empty();
                    let quick_empty = quick.try_lock().map_or(true, |q| q.is_none());
                    if idle_empty && quick_empty {
                        *guard = None;
                        break;
                    }
                    drop(guard);
                    continue;
                };
                let wait = deadline.saturating_duration_since(std::time::Instant::now());
                tokio::select! {
                    () = closing.cancelled() => break,
                    () = stop.cancelled() => break,
                    () = wake.notified() => {}
                    () = tokio::time::sleep(wait) => {}
                }
            }
        }));
    }

    async fn close_active_hooks(&self) {
        let active: Vec<Arc<HookSessionInner>> = {
            let mut hooks = self.hooks.lock().expect("hooks 锁不会中毒");
            hooks.retain(|weak| weak.strong_count() > 0);
            hooks.iter().filter_map(Weak::upgrade).collect()
        };
        for session in active {
            session.close().await;
        }
    }

    /// 独立启动一次插件进程完成 `hello` 握手与自检后立即优雅关闭（协议 2 以 `role: "quick"` 启动并严格核对 `shutdown` 以退出码 0 结束）。
    pub async fn hello_check(&self, cancel: &CancellationToken) -> Result<HelloAck, PluginError> {
        let (worker, ack) = self
            .spawn_and_greet_role(&[], SessionRole::Quick, false, None, &self.dying, cancel)
            .await?;
        if self.config.plugin.manifest.protocol >= PROTOCOL_V2 {
            worker.stop_strict().await.map_err(PluginError::Broken)?;
        } else {
            worker.stop().await;
        }
        Ok(ack)
    }

    /// 调用插件的 `claim` 操作（不占解析名额）。
    pub async fn claim(
        &self,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Result<ClaimAnswer, PluginError> {
        self.ensure_op(Op::Claim)?;
        #[derive(Deserialize)]
        struct ClaimOk {
            claim: ClaimAnswer,
        }
        let req = serde_json::json!({
            "op": "claim",
            "url": url.as_str(),
        });
        let limit = self.config.timeout.min(CLAIM_TIMEOUT);
        let ok = if self.is_multiplex() {
            self.call_multiplex_json(
                SlotKey::Quick,
                None,
                req,
                CallOptions::standard(CallTimeout::Fixed(limit), false),
                cancel,
            )
            .await?
        } else {
            self.call_quick(req, limit, cancel).await?
        };
        serde_json::from_value::<ClaimOk>(ok)
            .map(|res| res.claim)
            .map_err(|error| PluginError::Crashed(format!("claim 响应格式错误：{error}")))
    }

    /// 调用插件的 `options` 操作查询 `choice` 类型设置项的可选项（不占解析名额）。
    pub async fn options(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<OptionItem>, PluginError> {
        self.ensure_op(Op::Options)?;
        #[derive(Deserialize)]
        struct OptionsOk {
            options: Vec<OptionItem>,
        }
        let req = serde_json::json!({
            "op": "options",
            "key": key,
        });
        let limit = self.config.timeout.min(OPTIONS_TIMEOUT);
        let ok = if self.is_multiplex() {
            let slot_key = match self.session_scope() {
                SessionScope::Plugin => SlotKey::PluginShared,
                SessionScope::Account => SlotKey::Quick,
            };
            self.call_multiplex_json(
                slot_key,
                None,
                req,
                CallOptions::standard(CallTimeout::Fixed(limit), false),
                cancel,
            )
            .await?
        } else {
            self.call_quick(req, limit, cancel).await?
        };
        serde_json::from_value::<OptionsOk>(ok)
            .map(|res| res.options)
            .map_err(|error| PluginError::Crashed(format!("options 响应格式错误：{error}")))
    }

    /// 调用协议 3 `claims.resolve_url` 解析网址为下载项或带类型容器引用。
    pub async fn resolve_url(
        &self,
        url: &Url,
        account_id: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<ResolveUrlOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::ClaimsResolveUrl.as_str(),
            "url": url.as_str(),
            "account_id": account_id,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::ClaimsResolveUrl,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout,
                cancel,
            )
            .await?;
        parse_resolve_url_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `storage.roots` 列出指定账号（或公开存储源）的根节点列表。
    pub async fn storage_roots(
        &self,
        account_id: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<Vec<StorageRoot>, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::StorageRoots.as_str(),
            "account": account_id,
            "account_id": account_id,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::StorageRoots,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout.min(FLOW_SUBMIT_TIMEOUT),
                cancel,
            )
            .await?;
        parse_storage_roots_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `storage.list` 分页列出目录或对话条目。
    pub async fn storage_list(
        &self,
        account_id: Option<&str>,
        root: &str,
        path: &str,
        cursor: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<StorageListOutput, PluginError> {
        if root.trim().is_empty() {
            return Err(PluginError::Other(
                "storage.list 的 root 不能为空".to_owned(),
            ));
        }
        validate_path_string(path, "storage.list.path").map_err(PluginError::Other)?;
        if let Some(c) = cursor {
            validate_cursor(c, "storage.list.cursor").map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::StorageList.as_str(),
            "account": account_id,
            "account_id": account_id,
            "root": root,
            "path": path,
            "cursor": cursor,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::StorageList,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout.min(FLOW_SUBMIT_TIMEOUT),
                cancel,
            )
            .await?;
        parse_storage_list_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `storage.resolve` 解析单个存储文件的真实下载地址与临时请求头。
    pub async fn storage_resolve(
        &self,
        account_id: Option<&str>,
        root: &str,
        path: &str,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<StorageResolveOutput, PluginError> {
        if root.trim().is_empty() {
            return Err(PluginError::Other(
                "storage.resolve 的 root 不能为空".to_owned(),
            ));
        }
        validate_path_string(path, "storage.resolve.path").map_err(PluginError::Other)?;
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::StorageResolve.as_str(),
            "account": account_id,
            "account_id": account_id,
            "root": root,
            "path": path,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::StorageResolve,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout,
                cancel,
            )
            .await?;
        parse_storage_resolve_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `generic.search` 执行通用源搜索。
    pub async fn generic_search(
        &self,
        account_id: Option<&str>,
        q: &str,
        filters: &BTreeMap<String, serde_json::Value>,
        cursor: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<GenericPage, PluginError> {
        if let Some(c) = cursor {
            validate_cursor(c, "generic.search.cursor").map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::GenericSearch.as_str(),
            "account": account_id,
            "account_id": account_id,
            "q": q,
            "filters": filters,
            "cursor": cursor,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::GenericSearch,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout.min(FLOW_SUBMIT_TIMEOUT),
                cancel,
            )
            .await?;
        parse_generic_page_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `generic.list` 加载通用列表页（可选透传结构化 `tab` / `filters` / `sort`，保持 `target` 不透明）。
    pub async fn generic_list(
        &self,
        account_id: Option<&str>,
        target: &str,
        query: &crate::contracts::GenericListQuery,
        cursor: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<GenericPage, PluginError> {
        if target.trim().is_empty() {
            return Err(PluginError::Other(
                "generic.list 的 target 不能为空".to_owned(),
            ));
        }
        if let Some(c) = cursor {
            validate_cursor(c, "generic.list.cursor").map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::GenericList.as_str(),
            "account": account_id,
            "account_id": account_id,
            "target": target,
            "cursor": cursor,
            "proxy": proxy_url,
        });
        if let Some(obj) = req.as_object_mut() {
            if let Some(tab) = query
                .tab
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("tab".to_owned(), serde_json::Value::String(tab.to_owned()));
            }
            if !query.filters.is_empty() {
                obj.insert("filters".to_owned(), serde_json::json!(&query.filters));
            }
            if let Some(sort) = query
                .sort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert(
                    "sort".to_owned(),
                    serde_json::Value::String(sort.to_owned()),
                );
            }
        }
        let ok = self
            .call_contract_rpc(
                Op::GenericList,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout.min(FLOW_SUBMIT_TIMEOUT),
                cancel,
            )
            .await?;
        parse_generic_page_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `video.categories` 获取影视分类树与可选筛选能力。
    pub async fn video_categories(
        &self,
        instance: Option<&InstanceCallPayload>,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<VideoCategoriesOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::VideoCategories.as_str(),
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::VideoCategories,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_video_categories_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `video.search` 按关键词搜索影视作品。
    pub async fn video_search(
        &self,
        instance: Option<&InstanceCallPayload>,
        q: &str,
        cursor: Option<&str>,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<VideoWorkPage, PluginError> {
        if let Some(c) = cursor {
            validate_cursor(c, "video.search.cursor").map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::VideoSearch.as_str(),
            "q": q,
            "cursor": cursor,
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::VideoSearch,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_video_works_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `video.browse` 按分类与筛选浏览影视作品。
    pub async fn video_browse(
        &self,
        instance: Option<&InstanceCallPayload>,
        query: &VideoBrowseQuery,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<VideoWorkPage, PluginError> {
        if let Some(c) = query.cursor.as_deref() {
            validate_cursor(c, "video.browse.cursor").map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::VideoBrowse.as_str(),
            "category": query.category,
            "year": query.year,
            "region": query.region,
            "sort": query.sort,
            "cursor": query.cursor,
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::VideoBrowse,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_video_works_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `video.detail` 获取作品详情、多线路与分集列表。
    pub async fn video_detail(
        &self,
        instance: Option<&InstanceCallPayload>,
        work_id: &str,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<VideoDetail, PluginError> {
        if work_id.trim().is_empty() {
            return Err(PluginError::Other(
                "video.detail 的 work_id 不能为空".to_owned(),
            ));
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::VideoDetail.as_str(),
            "work_id": work_id,
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::VideoDetail,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_video_detail_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `video.resolve` 解析指定分集的播放/下载直链与临时请求头。
    pub async fn video_resolve(
        &self,
        instance: Option<&InstanceCallPayload>,
        episode_id: &str,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<VideoResolveOutput, PluginError> {
        if episode_id.trim().is_empty() {
            return Err(PluginError::Other(
                "video.resolve 的 episode_id 不能为空".to_owned(),
            ));
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::VideoResolve.as_str(),
            "episode_id": episode_id,
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or(self.config.timeout);
        let ok = self
            .call_contract_rpc(
                Op::VideoResolve,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_video_resolve_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `video.validate_instance` 校验影视实例配置并返回站点名称。
    pub async fn video_validate_instance(
        &self,
        fields: &BTreeMap<String, serde_json::Value>,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<ValidateInstanceOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::VideoValidateInstance.as_str(),
            "fields": fields,
            "proxy": proxy_url,
        });
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::VideoValidateInstance,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_validate_instance_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `torrent.search` 在磁力索引源中检索种子。
    pub async fn torrent_search(
        &self,
        instance: Option<&InstanceCallPayload>,
        query: &TorrentSearchQuery,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<TorrentSearchOutput, PluginError> {
        if let Some(c) = query.cursor.as_deref() {
            validate_cursor(c, "torrent.search.cursor").map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::TorrentSearch.as_str(),
            "q": query.q,
            "category": query.category,
            "sort": query.sort,
            "cursor": query.cursor,
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::TorrentSearch,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_torrent_search_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `torrent.files` 获取种子文件清单。
    pub async fn torrent_files(
        &self,
        instance: Option<&InstanceCallPayload>,
        infohash: &str,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<Vec<TorrentFileEntry>, PluginError> {
        let Some(norm_hash) = crate::contracts::normalize_infohash(infohash) else {
            return Err(PluginError::Other(format!(
                "torrent.files 的 infohash {infohash:?} 格式不合法"
            )));
        };
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::TorrentFiles.as_str(),
            "infohash": norm_hash,
            "proxy": proxy_url,
        });
        if let Some(inst) = instance {
            req["instance"] = serde_json::json!(inst);
        }
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::TorrentFiles,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_torrent_files_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `torrent.validate_instance` 校验磁力实例配置并返回站点名称。
    pub async fn torrent_validate_instance(
        &self,
        fields: &BTreeMap<String, serde_json::Value>,
        proxy: Option<&Url>,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<ValidateInstanceOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::TorrentValidateInstance.as_str(),
            "fields": fields,
            "proxy": proxy_url,
        });
        let limit = timeout.unwrap_or_else(|| self.config.timeout.min(FLOW_SUBMIT_TIMEOUT));
        let ok = self
            .call_contract_rpc(
                Op::TorrentValidateInstance,
                None,
                req,
                proxy_url.is_empty(),
                limit,
                cancel,
            )
            .await?;
        parse_validate_instance_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `cloud.offload` 提交磁力、eD2k 或种子到云离线插件。
    pub async fn cloud_offload(
        &self,
        request: CloudOffloadRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<CloudOffloadOutput, PluginError> {
        let proxy_url = request.proxy.map_or_else(String::new, Url::to_string);
        let mut req = serde_json::json!({
            "op": Op::CloudOffload.as_str(),
            "account": request.account_id,
            "account_id": request.account_id,
            "scheme": request.scheme.as_str(),
            "proxy": proxy_url,
        });
        if let Some(obj) = req.as_object_mut() {
            if let Some(u) = request.uri {
                obj.insert("uri".to_owned(), serde_json::Value::String(u.to_owned()));
            }
            if let Some(tb) = request.torrent_base64 {
                obj.insert(
                    "torrent_base64".to_owned(),
                    serde_json::Value::String(tb.to_owned()),
                );
            }
            if let Some(n) = request.name {
                obj.insert("name".to_owned(), serde_json::Value::String(n.to_owned()));
            }
        }
        let ok = self
            .call_contract_rpc(
                Op::CloudOffload,
                request.account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout,
                cancel,
            )
            .await?;
        parse_cloud_offload_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `cloud.poll` 轮询云端离线任务进度与状态。
    pub async fn cloud_poll(
        &self,
        account_id: Option<&str>,
        job_id: &str,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<CloudPollOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::CloudPoll.as_str(),
            "account": account_id,
            "account_id": account_id,
            "job_id": job_id,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::CloudPoll,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout.min(FLOW_SUBMIT_TIMEOUT),
                cancel,
            )
            .await?;
        parse_cloud_poll_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `cloud.files` 列出云端离线任务完成后的全部文件与摘要。
    pub async fn cloud_files(
        &self,
        account_id: Option<&str>,
        job_id: &str,
        file_ref: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<CloudFilesOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::CloudFiles.as_str(),
            "account": account_id,
            "account_id": account_id,
            "job_id": job_id,
            "file_ref": file_ref,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::CloudFiles,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout.min(FLOW_SUBMIT_TIMEOUT),
                cancel,
            )
            .await?;
        parse_cloud_files_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `cloud.link` 获取或刷新单个云端文件的下载直链与附加请求头。
    pub async fn cloud_link(
        &self,
        account_id: Option<&str>,
        job_id: &str,
        file_id: &str,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<CloudLinkOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::CloudLink.as_str(),
            "account": account_id,
            "account_id": account_id,
            "job_id": job_id,
            "file_id": file_id,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::CloudLink,
                account_id,
                req,
                proxy_url.is_empty(),
                self.config.timeout,
                cancel,
            )
            .await?;
        parse_cloud_link_ok(ok).map_err(PluginError::Crashed)
    }

    /// 调用协议 3 `cloud.cleanup` 清理云离线插件自建的临时离线任务或副本。
    pub async fn cloud_cleanup(
        &self,
        account_id: Option<&str>,
        job_id: &str,
        file_ids: &[String],
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<CloudCleanupOutput, PluginError> {
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": Op::CloudCleanup.as_str(),
            "account": account_id,
            "account_id": account_id,
            "job_id": job_id,
            "file_ids": file_ids,
            "proxy": proxy_url,
        });
        let ok = self
            .call_contract_rpc(
                Op::CloudCleanup,
                account_id,
                req,
                proxy_url.is_empty(),
                BEST_EFFORT_OP_TIMEOUT,
                cancel,
            )
            .await?;
        parse_cloud_cleanup_ok(ok).map_err(PluginError::Crashed)
    }

    /// 执行协议 3 契约 RPC（自动适配 `multiplex` 与 `stateless` 双模式）。
    async fn call_contract_rpc(
        &self,
        op: Op,
        account_id: Option<&str>,
        mut payload: serde_json::Value,
        direct: bool,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value, PluginError> {
        if self.config.plugin.manifest.protocol < PROTOCOL_V3 {
            return Err(PluginError::Unsupported(format!(
                "插件 {} 为协议第 {} 版，不支持契约操作 {op}",
                self.id(),
                self.config.plugin.manifest.protocol
            )));
        }
        self.ensure_op(op)?;
        if let Some(acc) = account_id {
            validate_account_id(acc).map_err(PluginError::Other)?;
        }
        let browser_cookies = self.browser_cookies_snapshot();
        if !browser_cookies.is_empty()
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("cookies".to_owned(), serde_json::json!(browser_cookies));
        }
        if self.is_multiplex() {
            if self.closing.is_cancelled() || self.slots.is_closed() {
                return Err(PluginError::Replacing);
            }
            let slot_key = self.business_slot_key(account_id);
            let first = self
                .call_multiplex_json(
                    slot_key.clone(),
                    account_id,
                    payload.clone(),
                    CallOptions::standard(CallTimeout::Fixed(limit), false),
                    cancel,
                )
                .await;
            return match first {
                Err(PluginError::CollateralReset(_)) if !cancel.is_cancelled() => {
                    self.call_multiplex_json(
                        slot_key,
                        account_id,
                        payload,
                        CallOptions::standard(CallTimeout::Fixed(limit), false),
                        cancel,
                    )
                    .await
                }
                other => other,
            };
        }

        let deadline = tokio::time::Instant::now() + limit;
        let timeout_secs = limit.as_secs().max(1);
        let _slot = tokio::select! {
            waited = tokio::time::timeout_at(deadline, self.slots.acquire()) => match waited {
                Ok(Ok(slot)) => slot,
                Ok(Err(_)) => return Err(PluginError::Replacing),
                Err(_) => return Err(PluginError::Other(LOCAL_SLOT_BUSY_REASON.to_owned())),
            },
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(PluginError::TimedOut(timeout_secs));
        }
        let idle = self
            .idle
            .lock()
            .expect("idle 锁不会中毒")
            .pop_front()
            .map(|entry| entry.worker);
        let alive = idle.and_then(|mut w| w.alive().then_some(w));
        let mut worker = match alive {
            Some(w) => w,
            None => {
                match tokio::time::timeout(remaining, self.spawn_and_greet(&[], cancel)).await {
                    Ok(res) => res?.0,
                    Err(_) => return Err(PluginError::TimedOut(timeout_secs)),
                }
            }
        };
        if let Some(proxy_str) = payload.get("proxy").and_then(serde_json::Value::as_str) {
            proxy_str.clone_into(&mut worker.proxy);
        } else {
            worker.proxy.clear();
        }
        let id = worker.next_id;
        worker.next_id += 1;
        payload
            .as_object_mut()
            .expect("JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));

        if let Err(reason) = send_line(&mut worker, &payload).await {
            await_worker_stderr(&mut worker).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }
        let io_remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if io_remaining.is_zero() {
            worker.stop().await;
            return Err(PluginError::TimedOut(timeout_secs));
        }
        let (env, worker) = recv_final_envelope(worker, id, io_remaining, cancel, || {
            PluginError::TimedOut(timeout_secs)
        })
        .await?;
        match (env.ok, env.error) {
            (Some(ok), None) => {
                self.park_idle_worker(worker).await;
                Ok(ok)
            }
            (None, Some(err)) => {
                self.park_idle_worker(worker).await;
                Err(self.sanitize_wire_error(err, direct))
            }
            _ => {
                let detail = with_stderr("响应须恰好包含 ok 或 error 之一", &worker);
                worker.stop().await;
                Err(PluginError::Crashed(detail))
            }
        }
    }

    /// 尽最大努力通知插件吊销指定账号的服务端会话（5 秒限时）。
    pub async fn logout(
        &self,
        account_id: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<(), PluginError> {
        self.ensure_op(Op::Logout)?;
        if let Some(acc) = account_id {
            validate_account_id(acc).map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let req = serde_json::json!({
            "op": "logout",
            "account_id": account_id,
            "proxy": proxy_url,
        });
        let ok = if self.is_multiplex() {
            let slot_key = self.business_slot_key(account_id);
            self.call_multiplex_json(
                slot_key,
                account_id,
                req,
                CallOptions::standard(CallTimeout::Fixed(BEST_EFFORT_OP_TIMEOUT), false),
                cancel,
            )
            .await?
        } else {
            self.call_quick(req, BEST_EFFORT_OP_TIMEOUT, cancel).await?
        };
        if ok.is_object() {
            Ok(())
        } else {
            Err(PluginError::Crashed(
                "logout 响应的 ok 须为 JSON 对象".to_owned(),
            ))
        }
    }

    /// 放弃未完成任务后尽最大努力通知插件清理其内部缓存块（5 秒限时）。
    pub async fn cleanup(
        &self,
        url: &Url,
        account_id: Option<&str>,
        media_id: &str,
        format_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PluginError> {
        self.ensure_op(Op::Cleanup)?;
        if let Some(acc) = account_id {
            validate_account_id(acc).map_err(PluginError::Other)?;
        }
        let req = serde_json::json!({
            "op": "cleanup",
            "url": url.as_str(),
            "account_id": account_id,
            "media_id": media_id,
            "format_id": format_id,
        });
        let ok = if self.is_multiplex() {
            let slot_key = self.business_slot_key(account_id);
            self.call_multiplex_json(
                slot_key,
                account_id,
                req,
                CallOptions::standard(CallTimeout::Fixed(BEST_EFFORT_OP_TIMEOUT), false),
                cancel,
            )
            .await?
        } else {
            self.call_quick(req, BEST_EFFORT_OP_TIMEOUT, cancel).await?
        };
        if ok.is_object() {
            Ok(())
        } else {
            Err(PluginError::Crashed(
                "cleanup 响应的 ok 须为 JSON 对象".to_owned(),
            ))
        }
    }

    /// 打开一次分步 `login` 会话（30 秒 `open` 限时，`stderr` 全程屏蔽）。
    pub async fn open_login(
        self: &Arc<Self>,
        flow: &str,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<(FlowSession, LoginStep), PluginError> {
        self.ensure_op(Op::Login)?;
        if self.config.plugin.manifest.protocol < PROTOCOL_V2 {
            return Err(PluginError::Unsupported(format!(
                "插件 {} 为协议第 1 版，不支持原生 login 会话",
                self.id()
            )));
        }
        validate_ui_key(flow, "flow").map_err(PluginError::Other)?;
        if self.closing.is_cancelled() || self.slots.is_closed() {
            return Err(PluginError::Replacing);
        }

        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let direct = proxy_url.is_empty();
        let req = serde_json::json!({
            "op": "login",
            "flow": flow,
            "event": "open",
            "proxy": proxy_url,
        });

        let (mut session, reply) = if self.is_multiplex() {
            let previous_proxy = self.current_control().await?.proxy.clone();
            let ephemeral = self.session_scope() == SessionScope::Account;
            let proc = if ephemeral {
                let (proc, _) = self
                    .spawn_multiplex_instance(SlotKey::Login(flow.to_owned()), None, cancel)
                    .await?;
                proc
            } else {
                self.get_or_spawn_multiplex(SlotKey::PluginShared, None, cancel)
                    .await?
            };
            let lease = match proc.acquire_flow_lease() {
                Ok(lease) => lease,
                Err(err) => {
                    if ephemeral {
                        proc.shutdown_now().await;
                    }
                    return Err(err);
                }
            };
            let prepared = match self.prepare_request(req, &previous_proxy).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    drop(lease);
                    if ephemeral {
                        proc.shutdown_now().await;
                    }
                    return Err(error);
                }
            };
            let direct = prepared.proxy.url.is_none();
            let reply = match proc
                .call(
                    prepared.frame,
                    CallOptions::standard(CallTimeout::Fixed(FLOW_OPEN_TIMEOUT), true),
                    |_| {},
                    cancel,
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    drop(lease);
                    if ephemeral {
                        proc.shutdown_now().await;
                    } else if needs_flow_cancel(&err, &proc) {
                        self.cancel_multiplex_flow(&proc, Op::Login, flow, 0, direct)
                            .await?;
                    }
                    return Err(err);
                }
            };
            let sess = FlowSession {
                runner: self.clone(),
                op: Op::Login,
                flow: flow.to_owned(),
                current_rev: 0,
                current_view: None,
                ephemeral_login: ephemeral,
                direct,
                backend: FlowBackend::Multiplex(Some(lease)),
            };
            (sess, reply)
        } else {
            let (mut worker, _) = self
                .spawn_and_greet_role(
                    &[],
                    SessionRole::Worker,
                    true,
                    Some(&proxy_url),
                    &self.dying,
                    cancel,
                )
                .await?;
            let reply = self
                .call_stateless_flow_step(&mut worker, req, FLOW_OPEN_TIMEOUT, true, cancel)
                .await?;
            let sess = FlowSession {
                runner: self.clone(),
                op: Op::Login,
                flow: flow.to_owned(),
                current_rev: 0,
                current_view: None,
                ephemeral_login: false,
                direct,
                backend: FlowBackend::Stateless(Some(Box::new(worker))),
            };
            (sess, reply)
        };
        let (raw_len, ok_val) = session.accept_reply(reply, false).await?;

        match parse_login_step(raw_len, ok_val, 0, false) {
            Ok(step) => {
                session.apply_login_step(&step).await;
                Ok((session, step))
            }
            Err(violation) => Err(session
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    /// 打开一次分步 `browse` 会话（30 秒 `open` 限时）。
    pub async fn open_browse(
        self: &Arc<Self>,
        flow: &str,
        entry: &str,
        account_id: Option<&str>,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<(FlowSession, BrowseStep), PluginError> {
        self.ensure_op(Op::Browse)?;
        if self.config.plugin.manifest.protocol < PROTOCOL_V2 {
            return Err(PluginError::Unsupported(format!(
                "插件 {} 为协议第 1 版，不支持原生 browse 会话",
                self.id()
            )));
        }
        validate_ui_key(flow, "flow").map_err(PluginError::Other)?;
        validate_ui_key(entry, "entry").map_err(PluginError::Other)?;
        let declared_entry = self.config.plugin.manifest.ui.as_ref().is_some_and(|ui| {
            ui.entries
                .iter()
                .any(|e| e.key == entry && e.op == UiEntryOp::Browse)
        });
        if !declared_entry {
            return Err(PluginError::Unsupported(format!(
                "插件 {} 未声明 browse 入口 {entry}",
                self.id()
            )));
        }
        if let Some(acc) = account_id {
            validate_account_id(acc).map_err(PluginError::Other)?;
        }
        if self.closing.is_cancelled() || self.slots.is_closed() {
            return Err(PluginError::Replacing);
        }

        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let direct = proxy_url.is_empty();
        let req = serde_json::json!({
            "op": "browse",
            "flow": flow,
            "event": "open",
            "entry": entry,
            "account_id": account_id,
            "proxy": proxy_url,
        });

        let (mut session, reply) = if self.is_multiplex() {
            let slot_key = self.business_slot_key(account_id);
            let (lease, reply, direct) = self
                .open_browse_on_multiplex(slot_key, account_id, flow, req, cancel)
                .await?;
            let sess = FlowSession {
                runner: self.clone(),
                op: Op::Browse,
                flow: flow.to_owned(),
                current_rev: 0,
                current_view: None,
                ephemeral_login: false,
                direct,
                backend: FlowBackend::Multiplex(Some(lease)),
            };
            (sess, reply)
        } else {
            let idle = self
                .idle
                .lock()
                .expect("idle 锁不会中毒")
                .pop_front()
                .map(|entry| entry.worker);
            let alive = idle.and_then(|mut w| w.alive().then_some(w));
            let mut worker = match alive {
                Some(w) => w,
                None => {
                    self.spawn_and_greet_role(
                        &[],
                        SessionRole::Worker,
                        false,
                        None,
                        &self.dying,
                        cancel,
                    )
                    .await?
                    .0
                }
            };
            let reply = self
                .call_stateless_flow_step(&mut worker, req, FLOW_OPEN_TIMEOUT, false, cancel)
                .await?;
            let sess = FlowSession {
                runner: self.clone(),
                op: Op::Browse,
                flow: flow.to_owned(),
                current_rev: 0,
                current_view: None,
                ephemeral_login: false,
                direct,
                backend: FlowBackend::Stateless(Some(Box::new(worker))),
            };
            (sess, reply)
        };
        let (raw_len, ok_val) = session.accept_reply(reply, false).await?;

        match session.parse_browse_reply(raw_len, ok_val, false) {
            Ok(step) => {
                session.apply_browse_step(&step).await;
                Ok((session, step))
            }
            Err(violation) => Err(session
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    /// 经可选的代理地址 `proxy`（`None` 为直连）调用插件的 `resolve` 操作解析网址。
    pub async fn resolve(
        &self,
        request: &ResolveRequest,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<ResolveOutput, PluginError> {
        self.resolve_once(request, proxy, cancel)
            .await
            .map(|(output, _)| output)
    }

    /// 返回与本次解析出的地址配对的出口，供宿主直接下载。代理由宿主选择，插件不能指定。
    pub async fn resolve_with_proxy(
        &self,
        request: &ResolveRequest,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<(ResolveOutput, Option<Url>), PluginError> {
        let mut proxy = proxy.cloned();
        for _ in 0..2 {
            let (output, selected) = self.resolve_once(request, proxy.as_ref(), cancel).await?;
            if let Some(revision) = selected.revision {
                let state = self.control_state.read().await;
                if let Some(error) = &state.proxy_error {
                    return Err(error.clone());
                }
                // SDK 排队期间也会同步代理。在途切换后无法确定签发地址的出口，重新解析一次。
                if revision != state.proxy_revision {
                    proxy = proxy_from_wire(&state.proxy)?;
                    continue;
                }
            }
            return Ok((output, selected.url));
        }
        Err(PluginError::Network(
            "解析期间代理多次变更，请稍后重试".to_owned(),
        ))
    }

    async fn resolve_once(
        &self,
        request: &ResolveRequest,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<(ResolveOutput, RequestProxy), PluginError> {
        self.ensure_op(Op::Resolve)?;
        if let Some(acc) = &request.account_id {
            validate_account_id(acc).map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let direct = proxy_url.is_empty();
        let has_browser_perm = self
            .config
            .plugin
            .manifest
            .permissions
            .contains(&Permission::BrowserCookies);

        let mut payload = serde_json::json!({
            "op": "resolve",
            "url": request.url.as_str(),
            "proxy": proxy_url,
            "cookies": request.cookies,
            "site": site_of(&request.url),
            "expected_id": request.expected_id,
        });
        if self.config.plugin.manifest.protocol >= PROTOCOL_V2 {
            payload.as_object_mut().expect("JSON 对象").insert(
                "account_id".to_owned(),
                request
                    .account_id
                    .as_deref()
                    .map_or(serde_json::Value::Null, serde_json::Value::from),
            );
        }

        if self.is_multiplex() {
            if self.closing.is_cancelled() || self.slots.is_closed() {
                return Err(PluginError::Replacing);
            }
            let slot_key = self.business_slot_key(request.account_id.as_deref());
            let timeout_policy = CallTimeout::Resolve {
                normal: self.config.timeout,
                cookie_wait: has_browser_perm.then_some(COOKIE_WAIT),
            };
            let (raw_ok, selected) = self
                .call_multiplex_streaming(
                    slot_key,
                    request.account_id.as_deref(),
                    payload,
                    CallOptions::standard(timeout_policy, false),
                    |_| {},
                    cancel,
                )
                .await?;
            let output = self.validate_resolve_ok(raw_ok, None).await?;
            return Ok((output, selected));
        }

        let _slot = tokio::select! {
            slot = self.slots.acquire() => slot.map_err(|_| PluginError::Replacing)?,
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        let idle = self
            .idle
            .lock()
            .expect("idle 锁不会中毒")
            .pop_front()
            .map(|entry| entry.worker);
        let alive = idle.and_then(|mut w| w.alive().then_some(w));
        let mut worker = match alive {
            Some(w) => w,
            None => self.spawn_and_greet(&[], cancel).await?.0,
        };

        let id = worker.next_id;
        worker.next_id += 1;
        payload
            .as_object_mut()
            .expect("JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));

        let mut deadline = tokio::time::Instant::now() + self.config.timeout;
        let mut waiting_cookies = false;

        if let Err(reason) = send_line(&mut worker, &payload).await {
            await_worker_stderr(&mut worker).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }

        let (envelope, worker) = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let waited = wait_line(&mut worker, remaining, cancel).await;
            let on_timeout = if waiting_cookies {
                PluginError::Cookies {
                    reason: CookieReason::Stalled,
                    message: format!("等待读取浏览器 Cookie 超过 {} 秒", COOKIE_WAIT.as_secs()),
                }
            } else {
                PluginError::TimedOut(self.config.timeout.as_secs())
            };
            let (env, next_worker) = parse_envelope(waited, worker, id, on_timeout).await?;
            worker = next_worker;
            if env.ok.is_none()
                && env.error.is_none()
                && (env.stage.is_some() || env.progress.is_some())
            {
                if has_browser_perm && env.stage.as_deref() == Some("cookies") {
                    waiting_cookies = true;
                    deadline = tokio::time::Instant::now() + COOKIE_WAIT;
                } else if waiting_cookies && env.stage.is_some() {
                    waiting_cookies = false;
                    deadline = tokio::time::Instant::now() + self.config.timeout;
                }
                continue;
            }
            break (env, worker);
        };

        match (envelope.ok, envelope.error) {
            (Some(raw_ok), None) => {
                let output = self.validate_resolve_ok(raw_ok, Some(worker)).await?;
                Ok((
                    output,
                    RequestProxy {
                        url: proxy.cloned(),
                        revision: None,
                    },
                ))
            }
            (None, Some(err)) => {
                self.park_idle_worker(worker).await;
                Err(self.sanitize_wire_error(err, direct))
            }
            _ => {
                let detail = with_stderr("响应须恰好包含 ok 或 error 之一", &worker);
                worker.stop().await;
                Err(PluginError::Crashed(detail))
            }
        }
    }

    async fn validate_resolve_ok(
        &self,
        raw_ok: serde_json::Value,
        worker: Option<Worker>,
    ) -> Result<ResolveOutput, PluginError> {
        let decorate = |msg: &str, w: &Option<Worker>| -> String {
            match w {
                Some(worker) => with_stderr(msg, worker),
                None => msg.to_owned(),
            }
        };
        let wire: WireResolveOk = match serde_json::from_value(raw_ok) {
            Ok(wire) => wire,
            Err(error) => {
                let detail = decorate(&format!("resolve 响应解析失败：{error}"), &worker);
                if let Some(w) = worker {
                    w.stop().await;
                }
                return Err(PluginError::Crashed(detail));
            }
        };
        let output = match wire.into_output(self.id()) {
            Ok(output) => output,
            Err(msg) => {
                let detail = decorate(&msg, &worker);
                if let Some(w) = worker {
                    w.stop().await;
                }
                return Err(PluginError::Crashed(detail));
            }
        };
        if let ResolveOutput::Media(media) = &output {
            let ops = &self.config.plugin.manifest.ops;
            if !ops.contains(&Op::Download)
                && media
                    .formats
                    .iter()
                    .any(|fmt| fmt.download == DownloadBy::Plugin)
            {
                if let Some(w) = worker {
                    w.stop().await;
                }
                return Err(PluginError::Crashed(format!(
                    "插件 {} 返回了 download: \"plugin\" 的格式，但清单 ops 未声明 download",
                    self.id()
                )));
            }
            if !ops.contains(&Op::Key)
                && media
                    .formats
                    .iter()
                    .any(|fmt| fmt.hooks.contains(&HookKind::Key))
            {
                if let Some(w) = worker {
                    w.stop().await;
                }
                return Err(PluginError::Crashed(format!(
                    "插件 {} 返回了 hooks 含 key 的格式，但清单 ops 未声明 key",
                    self.id()
                )));
            }
            if !ops.contains(&Op::Segment)
                && media
                    .formats
                    .iter()
                    .any(|fmt| fmt.hooks.contains(&HookKind::Segment))
            {
                if let Some(w) = worker {
                    w.stop().await;
                }
                return Err(PluginError::Crashed(format!(
                    "插件 {} 返回了 hooks 含 segment 的格式，但清单 ops 未声明 segment",
                    self.id()
                )));
            }
        }
        if let Some(worker) = worker {
            self.park_idle_worker(worker).await;
        }
        if let ResolveOutput::Media(media) = &output
            && media.incomplete
        {
            self.check_runtimes_present()?;
        }
        Ok(output)
    }

    /// 把 `format` 指定的格式下载到 `output`（`proxy` 为 `None` 表示直连），进度回调 `(bytes, total)`。
    ///
    /// 无状态模式另起独占子进程并在结束时终止进程组；`multiplex` 模式在对应常驻槽内全双工写出暂存文件并支持请求级协作取消与动态调速。
    pub async fn download(
        &self,
        request: &DownloadRequest,
        format: &FormatKey,
        output: &Path,
        proxy: Option<&Url>,
        progress: &(dyn Fn(u64, Option<u64>) + Sync),
        cancel: &CancellationToken,
    ) -> Result<(), PluginError> {
        self.ensure_op(Op::Download)?;
        if let Some(acc) = &request.account_id {
            validate_account_id(acc).map_err(PluginError::Other)?;
        }
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let direct = proxy_url.is_empty();
        let (Some(dir), Some(raw_name)) = (output.parent(), output.file_name()) else {
            return Err(PluginError::Other(format!(
                "输出路径缺少目录或文件名：{}",
                output.display()
            )));
        };
        let Some(name_str) = raw_name.to_str() else {
            return Err(PluginError::Other(format!(
                "输出文件名不是有效的 UTF-8：{}",
                output.display()
            )));
        };
        if name_str.is_empty()
            || matches!(name_str, "." | "..")
            || name_str
                .chars()
                .any(|c| matches!(c, '/' | '\\' | '$' | '~') || c.is_control())
        {
            return Err(PluginError::Other(format!(
                "输出文件名包含不允许的字符：{name_str:?}"
            )));
        }

        let roots = [
            self.config.cache_dir.as_path(),
            self.config.data_dir.as_path(),
        ];
        let abs_dir = solen_sandbox::ensure_verified_dir(&roots, dir).map_err(|err| {
            PluginError::Disk(format!("创建下载暂存目录 {} 失败：{err}", dir.display()))
        })?;

        let mut payload = serde_json::json!({
            "op": "download",
            "url": request.url.as_str(),
            "format": format_key_wire(format),
            "dir": abs_dir.to_string_lossy(),
            "name": name_str,
            "proxy": proxy_url,
            "cookies": request.cookies,
            "site": site_of(&request.url),
        });
        if self.config.plugin.manifest.protocol >= PROTOCOL_V2 {
            let obj = payload.as_object_mut().expect("JSON 对象");
            obj.insert(
                "account_id".to_owned(),
                request
                    .account_id
                    .as_deref()
                    .map_or(serde_json::Value::Null, serde_json::Value::from),
            );
            obj.insert(
                "media_id".to_owned(),
                serde_json::Value::String(request.media_id.clone()),
            );
            obj.insert(
                "speed_limit".to_owned(),
                request
                    .speed_limit
                    .map_or(serde_json::Value::Null, serde_json::Value::from),
            );
        }

        if self.is_multiplex() {
            if self.closing.is_cancelled() || self.slots.is_closed() {
                return Err(PluginError::Replacing);
            }
            let slot_key = self.business_slot_key(request.account_id.as_deref());
            let dl_opts = CallOptions {
                timeout_policy: CallTimeout::Stall(STALL),
                task_id: request.task_id,
                download_speed_limit: request.speed_limit,
                is_download: true,
                suppress_stderr: false,
                allow_when_draining: false,
            };
            let _ok = self
                .call_multiplex_streaming(
                    slot_key,
                    request.account_id.as_deref(),
                    payload,
                    dl_opts,
                    |ev| {
                        if let IntermediateEvent::Progress { bytes, total } = ev {
                            progress(bytes, total);
                        }
                    },
                    cancel,
                )
                .await?;
            return Ok(());
        }

        let (mut worker, _) = self
            .spawn_and_greet(std::slice::from_ref(&abs_dir), cancel)
            .await?;
        let id = worker.next_id;
        worker.next_id += 1;
        payload
            .as_object_mut()
            .expect("JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));

        if let Err(reason) = send_line(&mut worker, &payload).await {
            await_worker_stderr(&mut worker).await;
            let err = PluginError::Crashed(with_stderr(&reason, &worker));
            worker.stop().await;
            return Err(err);
        }

        let result = loop {
            let waited = wait_line(&mut worker, STALL, cancel).await;
            let line = match waited {
                Waited::Line(Ok(line)) => line,
                Waited::Line(Err(reason)) => {
                    await_worker_stderr(&mut worker).await;
                    break Err(PluginError::Crashed(with_stderr(&reason, &worker)));
                }
                Waited::TimedOut => break Err(PluginError::TimedOut(STALL.as_secs())),
                Waited::Cancelled => break Err(PluginError::Cancelled),
            };
            let env = match worker.reply(&line) {
                Ok(env) => env,
                Err(error) => {
                    break Err(PluginError::Crashed(with_stderr(
                        &format!("download 响应解析失败：{error}"),
                        &worker,
                    )));
                }
            };
            if env.id != id {
                break Err(PluginError::Crashed(format!(
                    "响应编号 {} 与请求编号 {id} 不一致",
                    env.id
                )));
            }
            if let Some(prog) = env.progress {
                progress(
                    prog.bytes.unwrap_or(0.0).max(0.0) as u64,
                    prog.total.map(|t| t.max(0.0) as u64),
                );
                continue;
            }
            if env.stage.is_some() && env.ok.is_none() && env.error.is_none() {
                continue;
            }
            match (env.ok, env.error) {
                (Some(_), None) => break Ok(()),
                (None, Some(err)) => break Err(self.sanitize_wire_error(err, direct)),
                _ => {
                    break Err(PluginError::Crashed(with_stderr(
                        "download 最终响应须包含 ok 或 error",
                        &worker,
                    )));
                }
            }
        };

        worker.stop().await;
        result
    }

    /// 执行协议第 3 版 `postprocess.run` 后处理动作：
    /// - 源文件仅以只读方式暴露给隔离沙盒进程，绝不授予源下载目录写权限，执行前后双检原文件指纹防篡改；
    /// - 宿主在受控缓存目录下创建专属临时目录 `.solen-pp-tmp-<uuid>` 供插件写出，校验输出严格位于该目录内且非空、非符号链接；
    /// - 返回的 [`PostprocessRunLease`] 持有该临时目录生命周期，释放（Drop）或失败/取消时自动彻底清理 `.solen-pp-tmp-*`。
    pub async fn postprocess_run(
        &self,
        request: &PostprocessRunRequest,
        progress: &(dyn Fn(PostprocessProgress) + Sync),
        cancel: &CancellationToken,
    ) -> Result<PostprocessRunLease, PluginError> {
        if self.closing.is_cancelled() || self.slots.is_closed() {
            return Err(PluginError::Replacing);
        }
        if self.config.plugin.manifest.protocol < PROTOCOL_V3 {
            return Err(PluginError::Unsupported(format!(
                "插件 {} 为协议第 {} 版，不支持 postprocess.run",
                self.id(),
                self.config.plugin.manifest.protocol
            )));
        }
        self.ensure_op(Op::PostprocessRun)?;
        let action_spec = self
            .config
            .plugin
            .manifest
            .provides
            .as_ref()
            .and_then(|p| p.postprocess.as_ref())
            .and_then(|pp| pp.action(&request.action))
            .ok_or_else(|| {
                PluginError::Unsupported(format!(
                    "插件 {} 未声明后处理动作 {:?}",
                    self.id(),
                    request.action
                ))
            })?;
        let normalized_params = action_spec
            .validate_and_normalize_params(&request.params)
            .map_err(PluginError::Other)?;

        let input_for_before = request.input.clone();
        let (canon_input, before_len, before_sha) =
            tokio::task::spawn_blocking(move || fingerprint_regular_file(&input_for_before))
                .await
                .map_err(|err| PluginError::Crashed(format!("校验源文件任务异常中止：{err}")))??;

        let pp_root = self.config.cache_dir.join("postprocess");
        let roots = [
            self.config.cache_dir.as_path(),
            self.config.data_dir.as_path(),
        ];
        solen_sandbox::ensure_verified_dir(&roots, &pp_root).map_err(|err| {
            PluginError::Disk(format!(
                "创建后处理暂存根目录 {} 失败：{err}",
                pp_root.display()
            ))
        })?;
        let tmp_name = format!(".solen-pp-tmp-{}", new_postprocess_uuid());
        let tmp_dir = pp_root.join(&tmp_name);
        solen_sandbox::ensure_verified_dir(&roots, &tmp_dir).map_err(|err| {
            PluginError::Disk(format!(
                "创建后处理专属临时目录 {} 失败：{err}",
                tmp_dir.display()
            ))
        })?;
        let canon_tmp = std::fs::canonicalize(&tmp_dir).map_err(|err| {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            PluginError::Disk(format!(
                "规整后处理临时目录 {} 失败：{err}",
                tmp_dir.display()
            ))
        })?;
        if canon_input.starts_with(&canon_tmp) {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return Err(PluginError::Other(
                "源输入文件不能位于插件后处理临时目录内".to_owned(),
            ));
        }

        let lease_guard = TempDirCleanupGuard::new(tmp_dir.clone());

        let (mut worker, _) = self
            .spawn_and_greet_with_options(
                SpawnRoleOptions {
                    extra_rw_dirs: std::slice::from_ref(&tmp_dir),
                    extra_ro_files: std::slice::from_ref(&canon_input),
                    role: SessionRole::Worker,
                    suppress_stderr: false,
                    route: None,
                    dying: &self.dying,
                },
                cancel,
            )
            .await?;

        let id = worker.next_id;
        worker.next_id += 1;
        let payload = serde_json::json!({
            "id": id,
            "op": Op::PostprocessRun.as_str(),
            "action": request.action,
            "input": canon_input.to_string_lossy(),
            "output_dir": canon_tmp.to_string_lossy(),
            "params": normalized_params,
        });

        if let Err(reason) = send_line(&mut worker, &payload).await {
            await_worker_stderr(&mut worker).await;
            let err = PluginError::Crashed(with_stderr(&reason, &worker));
            worker.stop().await;
            return Err(err);
        }

        let result = loop {
            let waited = wait_line(&mut worker, POSTPROCESS_STALL, cancel).await;
            let line = match waited {
                Waited::Line(Ok(line)) => line,
                Waited::Line(Err(reason)) => {
                    await_worker_stderr(&mut worker).await;
                    break Err(PluginError::Crashed(with_stderr(&reason, &worker)));
                }
                Waited::TimedOut => break Err(PluginError::TimedOut(POSTPROCESS_STALL.as_secs())),
                Waited::Cancelled => break Err(PluginError::Cancelled),
            };
            let env = match worker.reply(&line) {
                Ok(env) => env,
                Err(error) => {
                    break Err(PluginError::Crashed(with_stderr(
                        &format!("postprocess.run 响应解析失败：{error}"),
                        &worker,
                    )));
                }
            };
            if env.id != id {
                break Err(PluginError::Crashed(format!(
                    "响应编号 {} 与请求编号 {id} 不一致",
                    env.id
                )));
            }
            if env.ok.is_none()
                && env.error.is_none()
                && (env.progress.is_some() || env.stage.is_some())
            {
                let permille = env.progress.as_ref().and_then(|p| {
                    if let Some(pct) = p.percent
                        && pct.is_finite()
                    {
                        return Some(((pct.clamp(0.0, 100.0)) * 10.0).round() as u16);
                    }
                    if let (Some(done), Some(total)) = (p.bytes, p.total)
                        && done.is_finite()
                        && total.is_finite()
                        && total > 0.0
                    {
                        let ratio = (done / total).clamp(0.0, 1.0);
                        return Some((ratio * 1000.0).round() as u16);
                    }
                    None
                });
                let detail = env.progress.as_ref().and_then(|p| p.detail.clone());
                progress(PostprocessProgress {
                    permille,
                    stage: env.stage,
                    detail,
                });
                continue;
            }
            match (env.ok, env.error) {
                (Some(ok_val), None) => break Ok(ok_val),
                (None, Some(err)) => break Err(self.sanitize_wire_error(err, true)),
                _ => {
                    break Err(PluginError::Crashed(with_stderr(
                        "postprocess.run 最终响应须恰好包含 ok 或 error 之一",
                        &worker,
                    )));
                }
            }
        };

        worker.stop().await;
        let ok_val = result?;

        // 严格核验执行前后源输入文件未被任何方式修改或覆盖（放入阻塞池，避免大视频阻塞 Tokio worker）
        let input_for_after = canon_input.clone();
        let (_, after_len, after_sha) =
            tokio::task::spawn_blocking(move || fingerprint_regular_file(&input_for_after))
                .await
                .map_err(|err| {
                    PluginError::Crashed(format!("后处理执行后校验源文件任务异常中止：{err}"))
                })?
                .map_err(|err| {
                    PluginError::Crashed(format!(
                        "后处理执行后源输入文件不可用，已拒绝采纳输出：{err}"
                    ))
                })?;
        if after_len != before_len || after_sha != before_sha {
            return Err(PluginError::Crashed(
                "检测到源输入文件在插件后处理期间被篡改，已中止并清理临时输出".to_owned(),
            ));
        }

        let output = parse_postprocess_run_ok(ok_val, &canon_tmp).map_err(PluginError::Crashed)?;
        let temp_dir = lease_guard.disarm();
        Ok(PostprocessRunLease { output, temp_dir })
    }

    /// 创建一次 HLS 下载专属的回调会话，用于复用子进程处理 `key` / `segment` 回调。
    pub fn hook_session(self: &Arc<Self>, work_dir: Option<&Path>) -> HookSession {
        self.hook_session_for_account(work_dir, None)
    }

    /// 创建绑定可选 `account_id` 的 HLS 回调会话（`multiplex` 模式下直接复用对应常驻槽进程，不争用账号排他文件锁）。
    pub fn hook_session_for_account(
        self: &Arc<Self>,
        work_dir: Option<&Path>,
        account_id: Option<&str>,
    ) -> HookSession {
        self.hook_session_with_proxy(work_dir, account_id, None)
    }

    /// 无状态回调进程的握手使用本次解析所走的出口，空字符串代表直连。
    pub fn hook_session_with_proxy(
        self: &Arc<Self>,
        work_dir: Option<&Path>,
        account_id: Option<&str>,
        proxy: Option<&str>,
    ) -> HookSession {
        let work_dir =
            work_dir.map(|dir| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()));
        let inner = Arc::new(HookSessionInner {
            runner: self.clone(),
            account_id: account_id.map(str::to_owned),
            proxy: proxy.map(str::to_owned),
            work_dir,
            idle: Mutex::new(VecDeque::new()),
            slots: Semaphore::new(WORKERS),
            dying: Arc::new(Mutex::new(Vec::new())),
            closing_gate: tokio::sync::Mutex::new(()),
        });
        let mut hooks = self.hooks.lock().expect("hooks 锁不会中毒");
        hooks.retain(|weak| weak.strong_count() > 0);
        if self.closing.is_cancelled() || self.slots.is_closed() {
            inner.slots.close();
        } else {
            hooks.push(Arc::downgrade(&inner));
        }
        HookSession { inner }
    }

    fn business_slot_key(&self, account_id: Option<&str>) -> SlotKey {
        match self.session_scope() {
            SessionScope::Plugin => SlotKey::PluginShared,
            SessionScope::Account => match account_id {
                Some(acc) => SlotKey::Account(account_dir_key(acc)),
                None => SlotKey::Anonymous,
            },
        }
    }

    fn sanitize_wire_error(&self, err: WireError, direct: bool) -> PluginError {
        let mapped = err.into_plugin_error(direct);
        if matches!(mapped, PluginError::AccountRequired { .. })
            && !self.config.plugin.manifest.ops.contains(&Op::Login)
        {
            return PluginError::Crashed(format!(
                "插件 {} 返回了 account_required 错误，但清单 ops 未声明 login",
                self.id()
            ));
        }
        mapped
    }

    async fn get_or_spawn_multiplex(
        &self,
        slot_key: SlotKey,
        account_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Arc<MultiplexProc>, PluginError> {
        if self.closing.is_cancelled() || self.retired.load(Ordering::Acquire) {
            return Err(PluginError::Replacing);
        }
        let mut map = self.multiplex_slots.lock().await;
        if let Some(existing) = map.get(&slot_key) {
            if existing.is_usable() {
                return Ok(existing.clone());
            }
            if let Some(error) = existing.control_error() {
                map.remove(&slot_key);
                return Err(error);
            }
        }
        map.remove(&slot_key);
        let (proc, _) = self
            .spawn_multiplex_instance(slot_key.clone(), account_id, cancel)
            .await?;
        map.insert(slot_key, proc.clone());
        Ok(proc)
    }

    async fn spawn_multiplex_instance(
        &self,
        slot_key: SlotKey,
        account_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(Arc<MultiplexProc>, HelloAck), PluginError> {
        let (initial_proxy, initial_speed_limit) = {
            let st = self.current_control().await?;
            (st.proxy.clone(), st.limit_for(&slot_key))
        };
        let (_, raw_scope) = self.config.plugin.manifest.effective_session();
        let scope = raw_scope.unwrap_or(SessionScope::Plugin);
        let (slot_data_dir_key, _, _) = crate::multiplex::slot_paths_and_role(
            scope,
            &self.config.data_dir,
            &self.config.cache_dir,
            &slot_key,
        );
        let kv_lock = Some(self.kv_lock_for(&slot_data_dir_key));
        let spec = MultiplexSpawnSpec {
            plugin: self.config.plugin.clone(),
            slot_key,
            account_id: account_id.map(str::to_owned),
            runtimes: self.config.runtimes.clone(),
            site_dir: self.config.site_dir.clone(),
            base_data_dir: self.config.data_dir.clone(),
            base_cache_dir: self.config.cache_dir.clone(),
            sdk_dir: self.config.sdk_dir.clone(),
            effective_settings: self.effective_settings.clone(),
            user_settings: self.config.settings.clone(),
            initial_proxy: initial_proxy.clone(),
            initial_speed_limit,
            slot_gates: self.config.slot_gates.clone(),
            kv_lock,
        };
        let (proc, ack) = MultiplexProc::spawn(spec, cancel).await?;
        // hello 等待期间进程尚未加入广播。补齐差异与登记必须在同一读锁内完成。
        let state = match self.current_control().await {
            Ok(state) => state,
            Err(error) => {
                proc.shutdown_now().await;
                return Err(error);
            }
        };
        let proxy = (state.proxy != initial_proxy).then_some(state.proxy.as_str());
        let limit = state.limit_for(proc.slot_key());
        let speed = (limit != initial_speed_limit).then_some(limit);
        if (proxy.is_some() || speed.is_some())
            && let Err(error) = proc.push_control(proxy, speed, None).await
        {
            proc.shutdown_now().await;
            return Err(error);
        }
        let mut tracked = self
            .tracked_multiplex
            .lock()
            .expect("tracked_multiplex 锁不会中毒");
        tracked.retain(|w| w.strong_count() > 0);
        tracked.push(Arc::downgrade(&proc));
        Ok((proc, ack))
    }

    async fn open_browse_on_multiplex(
        &self,
        slot_key: SlotKey,
        account_id: Option<&str>,
        flow: &str,
        req: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<(MultiplexFlowLease, TerminalReply, bool), PluginError> {
        let previous_proxy = self.current_control().await?.proxy.clone();
        let mut attempt = 0u8;
        loop {
            let proc = self
                .get_or_spawn_multiplex(slot_key.clone(), account_id, cancel)
                .await?;
            let Ok(lease) = proc.acquire_flow_lease() else {
                attempt += 1;
                if attempt > 1 {
                    return Err(PluginError::Replacing);
                }
                continue;
            };
            let prepared = self.prepare_request(req.clone(), &previous_proxy).await?;
            match proc
                .call(
                    prepared.frame,
                    CallOptions::standard(CallTimeout::Fixed(FLOW_OPEN_TIMEOUT), false),
                    |_| {},
                    cancel,
                )
                .await
            {
                Ok(reply) => return Ok((lease, reply, prepared.proxy.url.is_none())),
                Err(PluginError::Replacing)
                    if attempt == 0
                        && !self.closing.is_cancelled()
                        && !self.retired.load(Ordering::Acquire) =>
                {
                    attempt += 1;
                    drop(lease);
                    continue;
                }
                Err(err) => {
                    drop(lease);
                    if needs_flow_cancel(&err, &proc) {
                        self.cancel_multiplex_flow(
                            &proc,
                            Op::Browse,
                            flow,
                            0,
                            prepared.proxy.url.is_none(),
                        )
                        .await?;
                    }
                    return Err(err);
                }
            }
        }
    }

    async fn call_multiplex_json(
        &self,
        slot_key: SlotKey,
        account_id: Option<&str>,
        payload: serde_json::Value,
        options: CallOptions,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value, PluginError> {
        self.call_multiplex_streaming(slot_key, account_id, payload, options, |_| {}, cancel)
            .await
            .map(|(ok, _)| ok)
    }

    async fn call_multiplex_streaming(
        &self,
        slot_key: SlotKey,
        account_id: Option<&str>,
        payload: serde_json::Value,
        options: CallOptions,
        mut on_intermediate: impl FnMut(IntermediateEvent),
        cancel: &CancellationToken,
    ) -> Result<(serde_json::Value, RequestProxy), PluginError> {
        let previous_proxy = self.current_control().await?.proxy.clone();
        let mut attempt = 0u8;
        let (reply, selected) = loop {
            let proc = self
                .get_or_spawn_multiplex(slot_key.clone(), account_id, cancel)
                .await?;
            let prepared = self
                .prepare_request(payload.clone(), &previous_proxy)
                .await?;
            match proc
                .call(prepared.frame, options, &mut on_intermediate, cancel)
                .await
            {
                Ok(reply) => break (reply, prepared.proxy),
                Err(PluginError::Replacing)
                    if attempt == 0
                        && !self.closing.is_cancelled()
                        && !self.retired.load(Ordering::Acquire) =>
                {
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(err),
            }
        };

        match (reply.ok, reply.error) {
            (Some(ok), None) => Ok((ok, selected)),
            (None, Some(mut err)) => {
                if let Some(proxy) = &selected.url {
                    err.redact_proxy(proxy.as_str());
                }
                Err(self.sanitize_wire_error(err, selected.url.is_none()))
            }
            _ => Err(PluginError::Crashed(
                "响应须恰好包含 ok 或 error 之一".to_owned(),
            )),
        }
    }

    async fn cancel_multiplex_flow(
        &self,
        proc: &MultiplexProc,
        op: Op,
        flow: &str,
        rev: u32,
        direct: bool,
    ) -> Result<(), PluginError> {
        let reply = proc
            .call_control_frame(
                flow_cancel_message(op, flow, rev),
                FLOW_CANCEL_TIMEOUT,
                op == Op::Login,
            )
            .await?;
        self.check_flow_cancel(reply, direct)
    }

    fn check_flow_cancel(&self, reply: TerminalReply, direct: bool) -> Result<(), PluginError> {
        match (reply.ok, reply.error) {
            (Some(_), None) => Ok(()),
            (None, Some(err)) => Err(self.sanitize_wire_error(err, direct)),
            _ => Err(PluginError::Crashed("cancel 响应格式错误".to_owned())),
        }
    }

    async fn call_stateless_flow_step(
        &self,
        worker: &mut Worker,
        mut req_obj: serde_json::Value,
        limit: Duration,
        suppress_stderr: bool,
        cancel: &CancellationToken,
    ) -> Result<TerminalReply, PluginError> {
        let id = worker.next_id;
        worker.next_id += 1;
        req_obj
            .as_object_mut()
            .expect("JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));
        if let Err(reason) = send_line(worker, &req_obj).await {
            await_worker_stderr(worker).await;
            let detail = if suppress_stderr {
                reason
            } else {
                with_stderr(&reason, worker)
            };
            return Err(PluginError::Crashed(detail));
        }

        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let waited = wait_line(worker, remaining, cancel).await;
            let line = match waited {
                Waited::Line(Ok(line)) => line,
                Waited::Line(Err(reason)) => {
                    await_worker_stderr(worker).await;
                    let detail = if suppress_stderr {
                        reason
                    } else {
                        with_stderr(&reason, worker)
                    };
                    return Err(PluginError::Crashed(detail));
                }
                Waited::TimedOut => return Err(PluginError::TimedOut(limit.as_secs())),
                Waited::Cancelled => return Err(PluginError::Cancelled),
            };
            let raw_len = line.len();
            let env = worker.reply(&line).map_err(|err| {
                let msg = format!("响应不是合法的协议 JSON：{err}");
                PluginError::Crashed(if suppress_stderr {
                    msg
                } else {
                    with_stderr(&msg, worker)
                })
            })?;
            if env.id != id {
                return Err(PluginError::Crashed(format!(
                    "响应编号 {} 与请求编号 {id} 不一致",
                    env.id
                )));
            }
            if env.ok.is_none()
                && env.error.is_none()
                && (env.stage.is_some() || env.progress.is_some())
            {
                continue;
            }
            return Ok(TerminalReply {
                raw_len,
                ok: env.ok,
                error: env.error,
            });
        }
    }

    async fn call_quick(
        &self,
        mut req_obj: serde_json::Value,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value, PluginError> {
        let mut slot = tokio::select! {
            slot = self.quick.lock() => slot,
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        if self.slots.is_closed() {
            return Err(PluginError::Replacing);
        }
        let alive = slot
            .take()
            .map(|entry| entry.worker)
            .and_then(|mut w| w.alive().then_some(w));
        let mut worker = match alive {
            Some(w) => w,
            None => {
                self.spawn_and_greet_role(&[], SessionRole::Quick, false, None, &self.dying, cancel)
                    .await?
                    .0
            }
        };
        let id = worker.next_id;
        worker.next_id += 1;
        req_obj
            .as_object_mut()
            .expect("内部构造为 JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));

        if let Err(reason) = send_line(&mut worker, &req_obj).await {
            await_worker_stderr(&mut worker).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }
        let timeout_secs = limit.as_secs();
        let (env, worker) = recv_final_envelope(worker, id, limit, cancel, || {
            PluginError::TimedOut(timeout_secs)
        })
        .await?;
        match (env.ok, env.error) {
            (Some(ok), None) => {
                if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    *slot = Some(IdleWorker {
                        worker,
                        parked_at: std::time::Instant::now(),
                    });
                    drop(slot);
                    self.ensure_idle_reaper();
                }
                Ok(ok)
            }
            (None, Some(err)) => {
                if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    *slot = Some(IdleWorker {
                        worker,
                        parked_at: std::time::Instant::now(),
                    });
                    drop(slot);
                    self.ensure_idle_reaper();
                }
                Err(self.sanitize_wire_error(err, true))
            }
            _ => {
                let detail = with_stderr("响应须恰好包含 ok 或 error 之一", &worker);
                worker.stop().await;
                Err(PluginError::Crashed(detail))
            }
        }
    }

    fn ensure_op(&self, op: Op) -> Result<(), PluginError> {
        if self.config.plugin.manifest.ops.contains(&op) {
            Ok(())
        } else {
            Err(PluginError::Unsupported(format!(
                "插件 {} 未声明 {} 操作",
                self.id(),
                op
            )))
        }
    }

    fn check_runtimes_present(&self) -> Result<(), PluginError> {
        for kind in &self.config.plugin.manifest.runtimes {
            let Some(path) = self.config.runtimes.get(kind) else {
                return Err(PluginError::Broken(format!("缺少运行时 {kind}")));
            };
            if !path.is_file() {
                return Err(PluginError::Broken(format!(
                    "运行时 {kind} 文件不存在：{}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    async fn spawn_and_greet(
        &self,
        extra_rw_dirs: &[PathBuf],
        cancel: &CancellationToken,
    ) -> Result<(Worker, HelloAck), PluginError> {
        self.spawn_and_greet_role(
            extra_rw_dirs,
            SessionRole::Worker,
            false,
            None,
            &self.dying,
            cancel,
        )
        .await
    }

    async fn spawn_and_greet_role(
        &self,
        extra_rw_dirs: &[PathBuf],
        role: SessionRole,
        suppress_stderr: bool,
        route: Option<&str>,
        dying: &Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
        cancel: &CancellationToken,
    ) -> Result<(Worker, HelloAck), PluginError> {
        self.spawn_and_greet_with_options(
            SpawnRoleOptions {
                extra_rw_dirs,
                extra_ro_files: &[],
                role,
                suppress_stderr,
                route,
                dying,
            },
            cancel,
        )
        .await
    }

    async fn spawn_and_greet_with_options(
        &self,
        opts: SpawnRoleOptions<'_>,
        cancel: &CancellationToken,
    ) -> Result<(Worker, HelloAck), PluginError> {
        let SpawnRoleOptions {
            extra_rw_dirs,
            extra_ro_files,
            role,
            suppress_stderr,
            route,
            dying,
        } = opts;
        self.check_runtimes_present()?;
        let protocol = self.config.plugin.manifest.protocol;
        let (mode, raw_scope) = self.config.plugin.manifest.effective_session();
        let scope = raw_scope.unwrap_or(SessionScope::Plugin);
        let (proc_data_dir, proc_cache_dir) = if protocol >= PROTOCOL_V2
            && scope == SessionScope::Account
        {
            let slot_key = match role {
                SessionRole::Quick => SlotKey::Quick,
                SessionRole::Anonymous => SlotKey::Anonymous,
                SessionRole::Login | SessionRole::Account | SessionRole::Worker => SlotKey::Quick,
            };
            let (d, c, _) = slot_paths_and_role(
                scope,
                &self.config.data_dir,
                &self.config.cache_dir,
                &slot_key,
            );
            (d, c)
        } else {
            (self.config.data_dir.clone(), self.config.cache_dir.clone())
        };

        let uses_root_shared_dir = proc_data_dir == self.config.data_dir;
        let shared_dir_guard = if uses_root_shared_dir {
            Some(
                self.config
                    .slot_gates
                    .acquire_shared_dir_read(self.id(), cancel)
                    .await?,
            )
        } else {
            None
        };

        let is_qjs_only = self.config.plugin.manifest.is_quickjs_only();
        let (sdk_path, tmp_dir) = prepare_dirs_and_sdk_at(
            &self.config.data_dir,
            &self.config.cache_dir,
            &proc_data_dir,
            &proc_cache_dir,
            &self.config.sdk_dir,
            is_qjs_only,
        )?;
        let roots = [
            self.config.cache_dir.as_path(),
            self.config.data_dir.as_path(),
        ];
        for extra in extra_rw_dirs {
            solen_sandbox::ensure_verified_dir(&roots, extra).map_err(|err| {
                PluginError::Broken(format!(
                    "可写工作目录 {} 包含非法符号链接或重解析点：{err}",
                    extra.display()
                ))
            })?;
        }
        let (mut command, primary_program) = if is_qjs_only {
            let qjs = self
                .config
                .runtimes
                .get(&RuntimeKind::QuickJs)
                .expect("上方已核对 QuickJS 运行时在列");
            let plugin_root = std::fs::canonicalize(&self.config.plugin.dir)
                .unwrap_or_else(|_| self.config.plugin.dir.clone());
            let mut cmd = clean_spawn_spec(qjs);
            cmd.current_dir(&proc_data_dir)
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
                .arg(&sdk_path)
                .arg("-m")
                .arg(self.config.plugin.entry_path())
                .arg("serve");
            (cmd, qjs.clone())
        } else {
            let python = self
                .config
                .runtimes
                .get(&RuntimeKind::Python)
                .expect("上方已核对 Python 运行时在列");
            let mut cmd = clean_spawn_spec(python);
            cmd.current_dir(&proc_data_dir)
                .env("TMPDIR", &tmp_dir)
                .env("TEMP", &tmp_dir)
                .env("TMP", &tmp_dir)
                .arg("-I")
                .arg("-X")
                .arg("utf8")
                .arg(&sdk_path)
                .arg("--boot")
                .arg(&self.config.plugin.dir)
                .arg(&self.config.plugin.manifest.entry);
            if let Some(site_dir) = &self.config.site_dir {
                cmd.arg(site_dir);
            }
            (cmd, python.clone())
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
        if !self
            .config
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
            if solen_sandbox::support_for_path(&proc_data_dir).is_supported() {
                let policy = self.build_sandbox_policy_at(
                    &primary_program,
                    &sdk_path,
                    &proc_data_dir,
                    &proc_cache_dir,
                    extra_rw_dirs,
                    extra_ro_files,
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
        let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let stdin_writer = tokio::spawn(async move {
            while let Some(mut line) = stdin_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| format!("写入子进程标准输入失败：{e}"))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| format!("刷新子进程标准输入失败：{e}"))?;
            }
            Ok(stdin)
        });
        let stdout = BufReader::new(child.stdout.take().expect("stdout 已设为 piped"));
        let stderr = Arc::new(Mutex::new(String::new()));
        let reading = if suppress_stderr {
            None
        } else {
            let mut stderr_pipe = child.stderr.take().expect("stderr 已设为 piped");
            let tail = stderr.clone();
            Some(tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                while let Ok(read) = stderr_pipe.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    let mut tail = tail.lock().expect("stderr 锁不会中毒");
                    tail.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    if tail.len() > STDERR_TAIL {
                        let cut = tail.len() - STDERR_TAIL;
                        let cut = (cut..tail.len())
                            .find(|index| tail.is_char_boundary(*index))
                            .unwrap_or(tail.len());
                        tail.drain(..cut);
                    }
                }
            }))
        };

        let host_ops = HostOpsContext::new_with_kv_lock(
            &self.config.plugin.manifest,
            &self.config.settings,
            proc_data_dir.clone(),
            self.kv_lock_for(&proc_data_dir),
        );
        let mut worker = Worker {
            protocol,
            proxy: String::new(),
            suppress_stderr,
            host_ops,
            request_hosts: BTreeSet::new(),
            req_host_cancel: CancellationToken::new(),
            child: Some(child),
            dying: dying.clone(),
            stdin_tx: Some(stdin_tx),
            stdin_writer: Some(stdin_writer),
            stdout: Some(stdout),
            stderr,
            reading,
            next_id: 1,
            shared_dir_guard,
        };

        let runtimes_wire: BTreeMap<&str, String> = self
            .config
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
                    self.config.runtimes.get(kind)
                };
                path.map(|p| (kind.as_str(), p.to_string_lossy().into_owned()))
            })
            .collect();

        let hello = if protocol >= PROTOCOL_V2 {
            let (proxy, speed_limit) = {
                let st = self.control_state.read().await;
                (
                    route.unwrap_or(&st.proxy).to_owned(),
                    st.process_speed_limit,
                )
            };
            build_v2_hello(&V2HelloParams {
                protocol,
                session_mode: mode,
                session_scope: scope,
                role,
                account_id: None,
                runtimes_wire: &runtimes_wire,
                data_dir: &proc_data_dir,
                cache_dir: &proc_cache_dir,
                settings: &self.effective_settings,
                proxy: &proxy,
                speed_limit,
            })
        } else {
            serde_json::json!({
                "id": 0,
                "op": "hello",
                "protocol": PROTOCOL_VERSION,
                "runtimes": runtimes_wire,
                "data_dir": proc_data_dir.to_string_lossy(),
                "cache_dir": proc_cache_dir.to_string_lossy(),
                "settings": self.effective_settings,
            })
        };

        if let Err(reason) = send_line(&mut worker, &hello).await {
            await_worker_stderr(&mut worker).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Broken(detail));
        }

        let (env, worker) = match recv_final_envelope(worker, 0, HELLO_TIMEOUT, cancel, || {
            PluginError::Broken(format!(
                "hello 自检超过 {} 秒未响应",
                HELLO_TIMEOUT.as_secs()
            ))
        })
        .await
        {
            Ok(pair) => pair,
            Err(PluginError::Crashed(detail)) => return Err(PluginError::Broken(detail)),
            Err(other) => return Err(other),
        };

        let ack: HelloAck = match (env.ok, env.error) {
            (Some(ok), None) => match serde_json::from_value::<HelloAck>(ok) {
                Ok(ack) => ack,
                Err(error) => {
                    let detail = with_stderr(&format!("hello 响应格式错误：{error}"), &worker);
                    worker.stop().await;
                    return Err(PluginError::Broken(detail));
                }
            },
            (None, Some(err)) => {
                worker.stop().await;
                return Err(PluginError::Broken(err.message));
            }
            _ => {
                let detail = with_stderr("hello 响应须包含 ok 或 error", &worker);
                worker.stop().await;
                return Err(PluginError::Broken(detail));
            }
        };

        if let Err(problem) = validate_hello_ack(&self.config.plugin.manifest, &ack) {
            worker.stop().await;
            return Err(PluginError::Broken(problem));
        }

        Ok((worker, ack))
    }

    fn build_sandbox_policy_at(
        &self,
        primary_runtime: &Path,
        sdk_path: &Path,
        data_dir: &Path,
        cache_dir: &Path,
        extra_rw_dirs: &[PathBuf],
        extra_ro_files: &[PathBuf],
    ) -> Result<solen_sandbox::Policy, PluginError> {
        let mut policy = solen_sandbox::Policy::new();
        let is_qjs_only = self.config.plugin.manifest.is_quickjs_only();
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
            for kind in &self.config.plugin.manifest.runtimes {
                if *kind == RuntimeKind::Python {
                    continue;
                }
                if let Some(rt_path) = self.config.runtimes.get(kind) {
                    policy.allow_exec_file(rt_path);
                    if let Ok(real_rt) = std::fs::canonicalize(rt_path)
                        && real_rt != *rt_path
                    {
                        policy.allow_exec_file(real_rt);
                    }
                }
            }
        }
        policy.allow_read_only_dir(&self.config.plugin.dir);
        let sdk_version_dir = sdk_path
            .parent()
            .expect("materialize_sdk 始终写出到 sdk-<hash> 子目录下");
        policy.allow_read_only_dir(sdk_version_dir);
        if !is_qjs_only {
            if let Some(site_dir) = &self.config.site_dir {
                policy.allow_read_map_dir(site_dir);
            }
            policy
                .allow_read_write_dir(data_dir)
                .allow_read_write_dir(cache_dir);
        }
        for dir in extra_rw_dirs {
            policy.allow_read_write_dir(dir);
        }
        for file in extra_ro_files {
            policy.allow_read_only_file(file);
        }
        Ok(policy)
    }
}

/// 调用协议 3 `cloud.offload` 的入参。
#[derive(Debug, Clone, Copy)]
pub struct CloudOffloadRequest<'a> {
    pub account_id: Option<&'a str>,
    pub scheme: CloudScheme,
    pub uri: Option<&'a str>,
    pub torrent_base64: Option<&'a str>,
    pub name: Option<&'a str>,
    pub proxy: Option<&'a Url>,
}

fn prepare_dirs_and_sdk_at(
    root_data_dir: &Path,
    root_cache_dir: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    sdk_dir: &Path,
    is_qjs_only: bool,
) -> Result<(PathBuf, PathBuf), PluginError> {
    let tmp_dir = cache_dir.join("tmp");
    let roots = [root_data_dir, root_cache_dir];
    for dir in [data_dir, cache_dir, &tmp_dir] {
        solen_sandbox::ensure_verified_dir(&roots, dir).map_err(|error| {
            PluginError::Broken(format!("创建或核验目录 {} 失败：{error}", dir.display()))
        })?;
    }
    std::fs::create_dir_all(sdk_dir).map_err(|error| {
        PluginError::Broken(format!("创建目录 {} 失败：{error}", sdk_dir.display()))
    })?;
    let sdk = if is_qjs_only {
        materialize_qjs_sdk(sdk_dir)?
    } else {
        materialize_sdk(sdk_dir)?
    };
    Ok((sdk, tmp_dir))
}

enum FlowBackend {
    Multiplex(Option<MultiplexFlowLease>),
    Stateless(Option<Box<Worker>>),
    // 后台请求已结束且已释放租约，稍后的显式取消须报告此次会话清理的结果。
    CleanupFailed(PluginError),
}

#[derive(serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum FlowEvent<'a> {
    Submit {
        action: &'a str,
        values: BTreeMap<String, serde_json::Value>,
    },
    Poll,
    Extend {
        key: String,
        offset: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        progress: Option<usize>,
    },
    Avatars {
        key: &'a str,
        ids: &'a [String],
    },
}

/// 绑定在同一插件子进程上的分步交互会话（`login` 或 `browse`）。
///
/// 无状态模式的交互请求须等待终态。中途丢弃已开始通信的 future 会关闭会话及其独占进程。
///
/// 对 `scope: "account"` 的 `login` 临时槽会话，一旦进入 `LoginStep::Account` 终态、出错或取消，
/// 会话立即优雅关停临时子进程并等待句柄释放，确保调用方可随即原子移交或清理 `ephemeral/<flow>`。
pub struct FlowSession {
    runner: Arc<Runner>,
    op: Op,
    flow: String,
    current_rev: u32,
    current_view: Option<UiView>,
    ephemeral_login: bool,
    direct: bool,
    backend: FlowBackend,
}

impl FlowSession {
    pub fn flow(&self) -> &str {
        &self.flow
    }

    pub fn op(&self) -> Op {
        self.op
    }

    pub fn current_rev(&self) -> u32 {
        self.current_rev
    }

    pub fn current_view(&self) -> Option<&UiView> {
        self.current_view.as_ref()
    }

    /// 后台读取失败后，未结束的会话可保留当前视图，原地重试或提交已有选项。
    pub fn is_finished(&self) -> bool {
        matches!(
            self.backend,
            FlowBackend::Multiplex(None)
                | FlowBackend::Stateless(None)
                | FlowBackend::CleanupFailed(_)
        )
    }

    /// 校验并提交 `login` 当前视图的动作（仅提交 `action.send` 列出的输入键，60 秒限时）。
    pub async fn submit_login(
        &mut self,
        action: &str,
        raw_inputs: &BTreeMap<String, serde_json::Value>,
        cancel: &CancellationToken,
    ) -> Result<LoginStep, PluginError> {
        if self.op != Op::Login || self.is_finished() {
            return Err(PluginError::Other("login 会话已结束".to_owned()));
        }
        let view = self
            .current_view
            .as_ref()
            .ok_or_else(|| PluginError::Other("login 会话当前没有可提交的视图".to_owned()))?;
        let values = view
            .prepare_submission(action, raw_inputs)
            .map_err(|err| PluginError::Other(err.message))?;
        let (raw_len, ok) = self
            .call_step(FlowEvent::Submit { action, values }, cancel)
            .await?;
        match parse_login_step(raw_len, ok, self.current_rev, false) {
            Ok(step) => {
                self.apply_login_step(&step).await;
                Ok(step)
            }
            Err(violation) => Err(self
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    /// 轮询 `login` 当前视图的二维码状态（15 秒限时，仅当前视图包含 `qr` 块时可调用）。
    pub async fn poll_login(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<LoginStep, PluginError> {
        if self.op != Op::Login || self.is_finished() {
            return Err(PluginError::Other("login 会话已结束".to_owned()));
        }
        let has_qr = self
            .current_view
            .as_ref()
            .is_some_and(|v| v.qr_block().is_some());
        if !has_qr {
            return Err(PluginError::Other(
                "当前 login 视图不含二维码，无法发起 poll".to_owned(),
            ));
        }
        let (raw_len, ok) = self.call_step(FlowEvent::Poll, cancel).await?;
        match parse_login_step(raw_len, ok, self.current_rev, true) {
            Ok(step) => {
                self.apply_login_step(&step).await;
                Ok(step)
            }
            Err(violation) => Err(self
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    /// 在当前 `rev` 补齐首栏。None 表示插件尚未同步完成，Some 返回保留其余内容的完整视图。
    pub async fn poll_navigation(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<UiView>, PluginError> {
        if self.op != Op::Browse || self.is_finished() {
            return Err(PluginError::Other("browse 会话已结束".to_owned()));
        }
        if !self
            .current_view
            .as_ref()
            .is_some_and(UiView::navigation_pending)
        {
            return Err(PluginError::Other(
                "当前浏览视图没有待同步的导航栏".to_owned(),
            ));
        }
        let (raw_len, ok) = self.call_step(FlowEvent::Poll, cancel).await?;
        let current = self
            .current_view
            .as_ref()
            .expect("轮询请求成功时当前浏览视图仍然有效");
        match current.navigation_update(raw_len, ok) {
            Ok(None) => Ok(None),
            Ok(Some(view)) => {
                self.current_view = Some(view.clone());
                Ok(Some(view))
            }
            Err(violation) => Err(self
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    /// 向最深的未完成导航栏追加一批条目，保持当前选择、输入和视图版本。
    pub async fn extend_navigation(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<UiView, PluginError> {
        self.extend_list(crate::ui::ListKind::Navigation, cancel)
            .await
    }

    /// 追加一批连续多选条目。空批次也会推进进度，是否还有内容以返回视图为准。
    pub async fn extend_media(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<UiView, PluginError> {
        self.extend_list(crate::ui::ListKind::Multi, cancel).await
    }

    async fn extend_list(
        &mut self,
        kind: crate::ui::ListKind,
        cancel: &CancellationToken,
    ) -> Result<UiView, PluginError> {
        let Some((idx, key, offset, progress)) = self.browse_view()?.next_batch(kind) else {
            return Err(PluginError::Other(
                "当前浏览视图没有待加载的列表条目".to_owned(),
            ));
        };
        let (raw_len, ok) = self
            .call_step(
                FlowEvent::Extend {
                    key: key.to_owned(),
                    offset,
                    progress,
                },
                cancel,
            )
            .await?;
        let updated = self.browse_view()?.append_batch(idx, raw_len, ok);
        self.apply_update(updated).await
    }

    /// 为同一导航栏中至多两个可见条目请求头像，保留视图版本和其他输入。
    pub async fn load_avatars(
        &mut self,
        key: &str,
        ids: &[String],
        cancel: &CancellationToken,
    ) -> Result<UiView, PluginError> {
        let idx = self
            .browse_view()?
            .avatar_target(key, ids)
            .map_err(PluginError::Other)?;
        let (raw_len, ok) = self
            .call_step(FlowEvent::Avatars { key, ids }, cancel)
            .await?;
        let updated = self.browse_view()?.avatar_update(idx, ids, raw_len, ok);
        self.apply_update(updated).await
    }

    fn browse_view(&self) -> Result<&UiView, PluginError> {
        if self.op != Op::Browse || self.is_finished() {
            return Err(PluginError::Other("browse 会话已结束".to_owned()));
        }
        self.current_view
            .as_ref()
            .ok_or_else(|| PluginError::Other("browse 会话当前没有视图".to_owned()))
    }

    async fn apply_update(
        &mut self,
        updated: Result<UiView, String>,
    ) -> Result<UiView, PluginError> {
        match updated {
            Ok(view) => {
                self.current_view = Some(view.clone());
                Ok(view)
            }
            Err(violation) => Err(self
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    fn parse_browse_reply(
        &self,
        raw_len: usize,
        ok: serde_json::Value,
        navigating: bool,
    ) -> Result<BrowseStep, String> {
        let ui_version = self
            .runner
            .plugin()
            .manifest
            .ui_version()
            .expect("打开浏览会话前已核对清单中的入口与界面版本");
        let step = crate::ui::parse_browse_reply(
            raw_len,
            ok,
            self.current_rev,
            ui_version,
            self.current_view.as_ref(),
        )?;
        if navigating && matches!(step, BrowseStep::Entries(_)) {
            return Err("导航和筛选操作必须返回新视图，不能导入条目".to_owned());
        }
        Ok(step)
    }

    /// 校验并提交 `browse` 当前视图的动作（60 秒限时）。
    pub async fn submit_browse(
        &mut self,
        action: &str,
        raw_inputs: &BTreeMap<String, serde_json::Value>,
        cancel: &CancellationToken,
    ) -> Result<BrowseStep, PluginError> {
        let view = self.browse_view()?;
        let values = view
            .prepare_submission(action, raw_inputs)
            .map_err(|err| PluginError::Other(err.message))?;
        // 直接切换导航或筛选项不能触发导入。
        let navigating =
            view.is_change_action(action) || !view.actions.iter().any(|button| button.id == action);
        let (raw_len, ok) = self
            .call_step(FlowEvent::Submit { action, values }, cancel)
            .await?;
        match self.parse_browse_reply(raw_len, ok, navigating) {
            Ok(step) => {
                self.apply_browse_step(&step).await;
                Ok(step)
            }
            Err(violation) => Err(self
                .terminate_on_error(PluginError::Crashed(violation))
                .await),
        }
    }

    /// 幂等取消交互会话：发送 `event: "cancel"`（5 秒确认限时），若为 `login` 临时槽则随即优雅关停临时子进程。
    /// 若在途请求已触发会话清理，直接返回清理结果，不重复发送。
    pub async fn cancel(mut self) -> Result<(), PluginError> {
        self.current_view = None;
        match &mut self.backend {
            FlowBackend::CleanupFailed(error) => Err(error.clone()),
            FlowBackend::Multiplex(lease_opt) => {
                let Some(lease) = lease_opt.take() else {
                    return Ok(());
                };
                let proc = lease.proc().clone();
                let was_reset = lease.is_reset();
                drop(lease);
                if was_reset {
                    if self.ephemeral_login {
                        proc.shutdown_now().await;
                    }
                    return Ok(());
                }
                let result = self
                    .runner
                    .cancel_multiplex_flow(
                        &proc,
                        self.op,
                        &self.flow,
                        self.current_rev,
                        self.direct,
                    )
                    .await;
                if self.ephemeral_login {
                    proc.shutdown_now().await;
                }
                result
            }
            FlowBackend::Stateless(worker_opt) => {
                let Some(mut worker) = worker_opt.take() else {
                    return Ok(());
                };
                let step = self
                    .runner
                    .call_stateless_flow_step(
                        &mut worker,
                        flow_cancel_message(self.op, &self.flow, self.current_rev),
                        FLOW_CANCEL_TIMEOUT,
                        self.op == Op::Login,
                        &CancellationToken::new(),
                    )
                    .await
                    .and_then(|reply| self.runner.check_flow_cancel(reply, self.direct));
                if self.op == Op::Login || step.is_err() {
                    (*worker).stop().await;
                } else {
                    self.runner.park_idle_worker(*worker).await;
                }
                step
            }
        }
    }

    async fn call_step(
        &mut self,
        event: FlowEvent<'_>,
        cancel: &CancellationToken,
    ) -> Result<(usize, serde_json::Value), PluginError> {
        let background = self.op == Op::Browse && !matches!(event, FlowEvent::Submit { .. });
        let timeout = match event {
            FlowEvent::Poll | FlowEvent::Avatars { .. } => FLOW_POLL_TIMEOUT,
            FlowEvent::Submit { .. } | FlowEvent::Extend { .. } => FLOW_SUBMIT_TIMEOUT,
        };
        let mut req = serde_json::json!(event);
        req["op"] = self.op.as_str().into();
        req["flow"] = self.flow.as_str().into();
        req["rev"] = self.current_rev.into();
        let suppress_stderr = self.op == Op::Login;
        let result = match &mut self.backend {
            FlowBackend::Multiplex(Some(lease)) if lease.is_reset() => Err(
                PluginError::CollateralReset("插件进程已重置，请重新打开".to_owned()),
            ),
            FlowBackend::Multiplex(Some(lease)) => {
                let mut opts = CallOptions::standard(CallTimeout::Fixed(timeout), suppress_stderr);
                opts.allow_when_draining = true;
                match self.runner.current_control().await {
                    Ok(state) => {
                        // 后续请求不携带代理参数，插件使用已确认的进程代理。
                        self.direct = state.proxy.is_empty();
                        lease.proc().call((req, state), opts, |_| {}, cancel).await
                    }
                    Err(error) => Err(error),
                }
            }
            FlowBackend::Stateless(slot) => {
                // 串行管道中途丢弃请求时可能残留半条消息。请求持有进程和视图，读完终态后才可继续使用。
                let mut worker = slot.take().expect("未结束的会话必须持有进程");
                let view = self.current_view.take();
                let result = self
                    .runner
                    .call_stateless_flow_step(&mut worker, req, timeout, suppress_stderr, cancel)
                    .await;
                *slot = Some(worker);
                self.current_view = view;
                result
            }
            FlowBackend::Multiplex(None) | FlowBackend::CleanupFailed(_) => {
                unreachable!("未结束的会话必须持有进程")
            }
        };
        match result {
            Ok(reply) => self.accept_reply(reply, background).await,
            Err(error) => Err(self.terminate_on_error(error).await),
        }
    }

    async fn accept_reply(
        &mut self,
        reply: TerminalReply,
        background: bool,
    ) -> Result<(usize, serde_json::Value), PluginError> {
        let error = match (reply.ok, reply.error) {
            (Some(ok), None) => return Ok((reply.raw_len, ok)),
            (None, Some(err)) => self.runner.sanitize_wire_error(err, self.direct),
            _ => PluginError::Crashed("交互响应须恰好包含 ok 或 error 之一".to_owned()),
        };
        // 只有插件明确拒绝了本次后台读取，才能确认双方仍持有同一版列表和偏移。
        if background
            && matches!(
                error,
                PluginError::Network(_)
                    | PluginError::Connection { .. }
                    | PluginError::RateLimited(_)
                    | PluginError::Changed(_)
            )
        {
            return Err(error);
        }
        Err(self.terminate_on_error(error).await)
    }

    async fn apply_login_step(&mut self, step: &LoginStep) {
        match step {
            LoginStep::View(view) => {
                self.current_rev = view.rev;
                self.current_view = Some(view.clone());
            }
            LoginStep::Pending => {}
            LoginStep::Account(_) => {
                self.current_view = None;
                self.finish_backend_cleanly().await;
            }
        }
    }

    async fn apply_browse_step(&mut self, step: &BrowseStep) {
        match step {
            BrowseStep::View(view) => {
                self.current_rev = view.rev;
                self.current_view = Some(view.clone());
            }
            BrowseStep::Entries(_) => {
                self.current_view = None;
                self.finish_backend_cleanly().await;
            }
        }
    }

    async fn finish_backend_cleanly(&mut self) {
        match &mut self.backend {
            FlowBackend::CleanupFailed(_) => unreachable!("清理失败的会话不能继续请求"),
            FlowBackend::Multiplex(lease_opt) => {
                if let Some(lease) = lease_opt.take() {
                    let proc = lease.proc().clone();
                    drop(lease);
                    if self.ephemeral_login {
                        proc.shutdown_now().await;
                    }
                }
            }
            FlowBackend::Stateless(worker_opt) => {
                if let Some(worker) = worker_opt.take() {
                    if self.op == Op::Login {
                        (*worker).stop().await;
                    } else {
                        self.runner.park_idle_worker(*worker).await;
                    }
                }
            }
        }
    }

    async fn terminate_on_error(&mut self, mut error: PluginError) -> PluginError {
        self.current_view = None;
        match &mut self.backend {
            FlowBackend::CleanupFailed(_) => unreachable!("清理失败的会话不能继续请求"),
            FlowBackend::Multiplex(lease_opt) => {
                if let Some(lease) = lease_opt.take() {
                    let proc = lease.proc();
                    if self.ephemeral_login {
                        proc.shutdown_now().await;
                    } else if proc.is_usable()
                        && let Err(cleanup) = self
                            .runner
                            .cancel_multiplex_flow(
                                proc,
                                self.op,
                                &self.flow,
                                self.current_rev,
                                self.direct,
                            )
                            .await
                    {
                        let message = format!("{error}。清理插件会话失败：{cleanup}");
                        self.backend = FlowBackend::CleanupFailed(cleanup);
                        if matches!(error, PluginError::Cancelled) {
                            return error;
                        }
                        // 账号失效仍需由服务层更新本地登录状态。
                        if let PluginError::AccountRequired {
                            message: detail, ..
                        } = &mut error
                        {
                            *detail = message;
                        } else {
                            return PluginError::Crashed(message);
                        }
                    }
                }
            }
            FlowBackend::Stateless(worker_opt) => {
                if let Some(worker) = worker_opt.take() {
                    (*worker).stop().await;
                }
            }
        }
        error
    }
}

impl Drop for FlowSession {
    fn drop(&mut self) {
        if self.ephemeral_login
            && let FlowBackend::Multiplex(lease_opt) = &mut self.backend
            && let Some(lease) = lease_opt.take()
        {
            let proc = lease.proc().clone();
            drop(lease);
            if tokio::runtime::Handle::try_current().is_ok() {
                let handle = tokio::spawn(async move {
                    proc.shutdown_now().await;
                });
                let mut dying = self.runner.dying.lock().expect("dying 锁不会中毒");
                dying.retain(|t| !t.is_finished());
                dying.push(handle);
            }
        }
    }
}

// 请求级取消只终止当前操作。常驻进程还需释放该 flow 保存的登录或浏览状态。
fn needs_flow_cancel(error: &PluginError, proc: &MultiplexProc) -> bool {
    matches!(error, PluginError::TimedOut(_) | PluginError::Cancelled) && proc.is_usable()
}

fn flow_cancel_message(op: Op, flow: &str, rev: u32) -> serde_json::Value {
    serde_json::json!({
        "op": op.as_str(),
        "flow": flow,
        "event": "cancel",
        "rev": rev,
    })
}

/// 一次 HLS 下载专属的回调进程池（或 `multiplex` 常驻槽转发器），处理 `key` 与 `segment`。
pub struct HookSession {
    inner: Arc<HookSessionInner>,
}

struct HookSessionInner {
    proxy: Option<String>,
    runner: Arc<Runner>,
    account_id: Option<String>,
    work_dir: Option<PathBuf>,
    idle: Mutex<VecDeque<Worker>>,
    slots: Semaphore,
    dying: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    closing_gate: tokio::sync::Mutex<()>,
}

impl HookSession {
    /// 调用插件的 `key` 操作，将密钥接口原始字节（上限 [`KEY_RAW_LIMIT`]）变换为 16 字节 AES 解密密钥。
    pub async fn key(
        &self,
        request: &KeyRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<[u8; 16], PluginError> {
        self.inner.key(request, cancel).await
    }

    /// 调用插件的 `segment` 操作，将 `request.input` 中的原始分片处理并写出到 `request.output`。
    pub async fn segment(
        &self,
        request: &SegmentRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<(), PluginError> {
        self.inner.segment(request, cancel).await
    }

    /// 等待在途回调结束、关闭会话并停止所有独占回调子进程。
    pub async fn close(&self) {
        self.inner.close().await;
    }
}

impl HookSessionInner {
    async fn key(
        &self,
        request: &KeyRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<[u8; 16], PluginError> {
        self.runner.ensure_op(Op::Key)?;
        if request.raw.len() > KEY_RAW_LIMIT {
            return Err(PluginError::Other(format!(
                "密钥响应 {} 字节，超过 {KEY_RAW_LIMIT} 字节上限",
                request.raw.len()
            )));
        }
        let raw_b64 = base64::engine::general_purpose::STANDARD.encode(request.raw);
        let mut payload = serde_json::json!({
            "op": "key",
            "url": request.url.as_str(),
            "key_url": request.key_url.as_str(),
            "raw": raw_b64,
            "iv": request.iv,
        });
        if self.runner.config.plugin.manifest.protocol >= PROTOCOL_V2 {
            payload.as_object_mut().expect("JSON 对象").insert(
                "account_id".to_owned(),
                self.account_id
                    .as_deref()
                    .map_or(serde_json::Value::Null, serde_json::Value::from),
            );
        }
        self.call_and_parse(payload, cancel, |ok| {
            #[derive(Deserialize)]
            struct KeyOk {
                key: String,
            }
            let parsed = serde_json::from_value::<KeyOk>(ok)
                .map_err(|error| format!("key 响应格式错误：{error}"))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(parsed.key.trim())
                .map_err(|error| format!("key 响应不是合法的 Base64：{error}"))?;
            bytes.try_into().map_err(|vec: Vec<u8>| {
                format!("key 响应解码后为 {} 字节，应为 16 字节", vec.len())
            })
        })
        .await
    }

    async fn segment(
        &self,
        request: &SegmentRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<(), PluginError> {
        self.runner.ensure_op(Op::Segment)?;
        let Some(work_dir) = &self.work_dir else {
            return Err(PluginError::Other(
                "未为分片回调配置专属临时目录".to_owned(),
            ));
        };
        let work_dir_canon = std::fs::canonicalize(work_dir).map_err(|error| {
            PluginError::Disk(format!(
                "分片回调临时目录 {} 不可访问：{error}",
                work_dir.display()
            ))
        })?;
        let input = resolve_in_work_dir(&work_dir_canon, request.input, true)?;
        let output = resolve_in_work_dir(&work_dir_canon, request.output, false)?;
        let mut payload = serde_json::json!({
            "op": "segment",
            "url": request.url.as_str(),
            "segment_url": request.segment_url.as_str(),
            "sequence": request.sequence,
            "init": request.init,
            "input": input.to_string_lossy(),
            "output": output.to_string_lossy(),
        });
        if self.runner.config.plugin.manifest.protocol >= PROTOCOL_V2 {
            payload.as_object_mut().expect("JSON 对象").insert(
                "account_id".to_owned(),
                self.account_id
                    .as_deref()
                    .map_or(serde_json::Value::Null, serde_json::Value::from),
            );
        }
        self.call_and_parse(payload, cancel, |ok| {
            if ok.is_object() {
                Ok(())
            } else {
                Err("segment 响应的 ok 须为 JSON 对象".to_owned())
            }
        })
        .await
    }

    async fn close(&self) {
        let _gate = self.closing_gate.lock().await;
        if let Ok(all) = self.slots.acquire_many(WORKERS as u32).await {
            self.slots.close();
            drop(all);
        }
        let idle: Vec<Worker> = self
            .idle
            .lock()
            .expect("idle 锁不会中毒")
            .drain(..)
            .collect();
        for worker in idle {
            worker.stop().await;
        }
        let dying: Vec<tokio::task::JoinHandle<()>> = self
            .dying
            .lock()
            .expect("dying 锁不会中毒")
            .drain(..)
            .collect();
        for task in dying {
            let _joined = task.await;
        }
    }

    async fn call_and_parse<T>(
        &self,
        mut req_obj: serde_json::Value,
        cancel: &CancellationToken,
        parse: impl FnOnce(serde_json::Value) -> Result<T, String>,
    ) -> Result<T, PluginError> {
        if self.runner.closing.is_cancelled() || self.runner.slots.is_closed() {
            return Err(PluginError::Replacing);
        }
        if self.runner.is_multiplex() {
            let _slot = tokio::select! {
                slot = self.slots.acquire() => slot.map_err(|_| PluginError::Replacing)?,
                () = self.runner.closing.cancelled() => return Err(PluginError::Replacing),
                () = cancel.cancelled() => return Err(PluginError::Cancelled),
            };
            let slot_key = self.runner.business_slot_key(self.account_id.as_deref());
            let ok = self
                .runner
                .call_multiplex_json(
                    slot_key,
                    self.account_id.as_deref(),
                    req_obj,
                    CallOptions::standard(CallTimeout::Fixed(self.runner.config.timeout), false),
                    cancel,
                )
                .await?;
            return parse(ok).map_err(PluginError::Crashed);
        }

        let _slot = tokio::select! {
            slot = self.slots.acquire() => slot.map_err(|_| {
                if self.runner.closing.is_cancelled() || self.runner.slots.is_closed() {
                    PluginError::Replacing
                } else {
                    PluginError::Cancelled
                }
            })?,
            () = self.runner.closing.cancelled() => return Err(PluginError::Replacing),
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        if self.runner.closing.is_cancelled() || self.runner.slots.is_closed() {
            return Err(PluginError::Replacing);
        }
        let merged = self.runner.closing.child_token();
        let idle = self.idle.lock().expect("idle 锁不会中毒").pop_front();
        let alive = idle.and_then(|mut w| w.alive().then_some(w));
        let mut worker = match alive {
            Some(w) => w,
            None => {
                let extra = self.work_dir.as_slice();
                let spawned = tokio::select! {
                    res = self.runner.spawn_and_greet_role(extra, SessionRole::Worker, false, self.proxy.as_deref(), &self.dying, &merged) => res,
                    () = cancel.cancelled() => {
                        merged.cancel();
                        return Err(PluginError::Cancelled);
                    }
                };
                match spawned {
                    Ok((worker, _)) => worker,
                    Err(PluginError::Cancelled) if self.runner.closing.is_cancelled() => {
                        return Err(PluginError::Replacing);
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        let id = worker.next_id;
        worker.next_id += 1;
        req_obj
            .as_object_mut()
            .expect("内部构造为 JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));

        if let Err(reason) = send_line(&mut worker, &req_obj).await {
            await_worker_stderr(&mut worker).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }
        let timeout_secs = self.runner.config.timeout.as_secs();
        let recv = tokio::select! {
            res = recv_final_envelope(worker, id, self.runner.config.timeout, &merged, || {
                PluginError::TimedOut(timeout_secs)
            }) => res,
            () = cancel.cancelled() => {
                merged.cancel();
                return Err(PluginError::Cancelled);
            }
        };
        let (env, worker) = match recv {
            Ok(pair) => pair,
            Err(PluginError::Cancelled) if self.runner.closing.is_cancelled() => {
                return Err(PluginError::Replacing);
            }
            Err(error) => return Err(error),
        };
        match (env.ok, env.error) {
            (Some(ok), None) => match parse(ok) {
                Ok(value) => {
                    if self.runner.closing.is_cancelled() {
                        worker.stop().await;
                    } else {
                        self.idle.lock().expect("idle 锁不会中毒").push_back(worker);
                    }
                    Ok(value)
                }
                Err(reason) => {
                    let detail = with_stderr(&reason, &worker);
                    worker.stop().await;
                    Err(PluginError::Crashed(detail))
                }
            },
            (None, Some(err)) => {
                if self.runner.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    self.idle.lock().expect("idle 锁不会中毒").push_back(worker);
                }
                Err(self.runner.sanitize_wire_error(err, true))
            }
            _ => {
                let detail = with_stderr("响应须恰好包含 ok 或 error 之一", &worker);
                worker.stop().await;
                Err(PluginError::Crashed(detail))
            }
        }
    }
}

/// 校验分片回调路径严格落在已规范化的 `work_dir` 顶层目录内（拒绝 `..`、`.` 与符号链接），并返回规范化路径。
fn resolve_in_work_dir(
    work_dir_canon: &Path,
    path: &Path,
    must_be_regular_file: bool,
) -> Result<PathBuf, PluginError> {
    let Some(Component::Normal(name)) = path.components().next_back() else {
        return Err(PluginError::Other(
            "分片回调的输入或输出路径必须是临时目录内的普通文件名".to_owned(),
        ));
    };
    let Some(parent) = path.parent() else {
        return Err(PluginError::Other(
            "分片回调的输入或输出路径不在临时目录内".to_owned(),
        ));
    };
    let parent_canon = std::fs::canonicalize(parent)
        .map_err(|_| PluginError::Other("分片回调的输入或输出路径不在临时目录内".to_owned()))?;
    if parent_canon != work_dir_canon {
        return Err(PluginError::Other(
            "分片回调的输入或输出路径不在临时目录内".to_owned(),
        ));
    }
    let resolved = parent_canon.join(name);
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(PluginError::Other(
                    "分片回调的输入或输出路径不得为符号链接".to_owned(),
                ));
            }
            if must_be_regular_file && !meta.file_type().is_file() {
                return Err(PluginError::Other(
                    "分片回调的输入路径必须是普通文件".to_owned(),
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if must_be_regular_file {
                return Err(PluginError::Other("分片回调的输入文件不存在".to_owned()));
            }
        }
        Err(error) => {
            return Err(PluginError::Disk(format!(
                "检查分片回调路径 {} 失败：{error}",
                resolved.display()
            )));
        }
    }
    Ok(resolved)
}

/// 将内嵌的 `solen_plugin.py` 原子写出为 `<sdk_dir>/sdk-<hash>/solen_plugin.py` 并返回其路径。
pub fn materialize_sdk(sdk_dir: &Path) -> Result<PathBuf, PluginError> {
    materialize_embedded_file(sdk_dir, "sdk", "solen_plugin.py", PYTHON_SDK.as_bytes())
}

/// 将内嵌的 `solen_plugin_qjs.js` 原子写出为 `<sdk_dir>/sdk-qjs-<hash>/solen_plugin_qjs.js` 并返回其路径。
pub fn materialize_qjs_sdk(sdk_dir: &Path) -> Result<PathBuf, PluginError> {
    materialize_embedded_file(
        sdk_dir,
        "sdk-qjs",
        "solen_plugin_qjs.js",
        QUICKJS_SDK.as_bytes(),
    )
}

fn materialize_embedded_file(
    sdk_dir: &Path,
    prefix: &str,
    filename: &str,
    content: &[u8],
) -> Result<PathBuf, PluginError> {
    let mut hasher = Sha256::new();
    hasher.update(content);
    let hex: String = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        });
    let versioned_dir = sdk_dir.join(format!("{prefix}-{}", &hex[..12]));
    let target = versioned_dir.join(filename);
    if target.is_file() {
        return Ok(target);
    }
    std::fs::create_dir_all(&versioned_dir).map_err(|error| {
        PluginError::Broken(format!(
            "创建辅助模块目录 {} 失败：{error}",
            versioned_dir.display()
        ))
    })?;
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = versioned_dir.join(format!("{filename}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&temp, content).map_err(|error| {
        PluginError::Broken(format!("写入辅助模块 {} 失败：{error}", temp.display()))
    })?;
    if let Err(error) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        if !target.is_file() {
            return Err(PluginError::Broken(format!(
                "放置辅助模块 {} 失败：{error}",
                target.display()
            )));
        }
    }
    Ok(target)
}

/// 构造干净的跨平台子进程启动描述：移除代理环境变量（进程树与无窗口属性由 [`solen_sandbox::spawn`] 统一施加）。
pub fn clean_spawn_spec(program: &Path) -> SpawnSpec {
    let mut spec = SpawnSpec::new(program);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        spec.env_remove(name);
        spec.env_remove(name.to_ascii_lowercase());
    }
    spec
}

pub(crate) fn classify_spawn_error(error: std::io::Error) -> PluginError {
    let unusable: &[i32] = if cfg!(windows) {
        &[193, 216, 225, 226]
    } else {
        &[8]
    };
    let broken = matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ) || error
        .raw_os_error()
        .is_some_and(|code| unusable.contains(&code));
    if broken {
        PluginError::Broken(format!("启动失败：{error}"))
    } else {
        PluginError::System(error.to_string())
    }
}

/// 网址所在的可注册域名（如 `www.bilibili.com` 为 `bilibili.com`）。
pub fn site_of(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    Some(psl::domain_str(host).unwrap_or(host).to_owned())
}

#[derive(Deserialize)]
struct Envelope {
    id: u64,
    #[serde(default)]
    stage: Option<String>,
    #[serde(default)]
    progress: Option<WireProgress>,
    #[serde(default)]
    ok: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<WireError>,
}

#[derive(Deserialize)]
struct WireProgress {
    #[serde(default)]
    bytes: Option<f64>,
    #[serde(default)]
    total: Option<f64>,
    #[serde(default)]
    percent: Option<f64>,
    #[serde(default)]
    detail: Option<String>,
}

/// `postprocess.run` 成功返回的受控临时沙盒租约：持有结果文件路径及临时目录，Drop 时自动清理 `.solen-pp-tmp-*`。
#[derive(Debug)]
pub struct PostprocessRunLease {
    pub output: PostprocessRunOutput,
    temp_dir: PathBuf,
}

impl PostprocessRunLease {
    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }
}

impl Drop for PostprocessRunLease {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

struct TempDirCleanupGuard {
    dir: Option<PathBuf>,
}

impl TempDirCleanupGuard {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn disarm(mut self) -> PathBuf {
        self.dir.take().expect("TempDirCleanupGuard 尚未释放")
    }
}

impl Drop for TempDirCleanupGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

static PP_UUID_SEQ: AtomicU64 = AtomicU64::new(1);

fn new_postprocess_uuid() -> String {
    let seq = PP_UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn fingerprint_regular_file(path: &Path) -> Result<(PathBuf, u64, [u8; 32]), PluginError> {
    let meta = std::fs::symlink_metadata(path).map_err(|err| {
        PluginError::Disk(format!("无法访问后处理输入文件 {}：{err}", path.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(PluginError::Other(format!(
            "后处理输入文件不能为符号链接：{}",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(PluginError::Other(format!(
            "后处理输入路径必须为常规文件：{}",
            path.display()
        )));
    }
    let canon = std::fs::canonicalize(path).map_err(|err| {
        PluginError::Disk(format!("规整后处理输入路径 {} 失败：{err}", path.display()))
    })?;
    let mut file = std::fs::File::open(&canon).map_err(|err| {
        PluginError::Disk(format!(
            "打开后处理输入文件 {} 失败：{err}",
            canon.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = std::io::Read::read(&mut file, &mut buf).map_err(|err| {
            PluginError::Disk(format!(
                "读取后处理输入文件 {} 失败：{err}",
                canon.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((canon, total, digest))
}

enum Waited {
    Line(Result<String, String>),
    TimedOut,
    Cancelled,
}

async fn send_line(worker: &mut Worker, request: &serde_json::Value) -> Result<(), String> {
    worker.req_host_cancel.cancel();
    worker.req_host_cancel = CancellationToken::new();
    worker.request_hosts = extract_request_instance_hosts(request);
    if let Some(proxy) = request.get("proxy").and_then(serde_json::Value::as_str) {
        if worker.proxy != proxy {
            worker.stderr.lock().expect("stderr 锁不会中毒").clear();
            proxy.clone_into(&mut worker.proxy);
        }
        // 有凭据的请求不能拼接可能被截断的标准错误。
        worker.suppress_stderr |= proxy.contains('@');
    }
    let encoded =
        serde_json::to_string(request).map_err(|error| format!("编码请求失败：{error}"))?;
    let tx = worker
        .stdin_tx
        .as_ref()
        .ok_or_else(|| "子进程标准输入已关闭".to_owned())?;
    tx.send(encoded)
        .map_err(|_| "写入请求失败：子进程标准输入通道已关闭".to_owned())
}

async fn wait_line(worker: &mut Worker, limit: Duration, cancel: &CancellationToken) -> Waited {
    let deadline = tokio::time::Instant::now() + limit;
    let mut partial = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                worker.req_host_cancel.cancel();
                return Waited::Cancelled;
            }
            line = tokio::time::timeout(remaining, read_line_buffered(worker, &mut partial)) => {
                match line {
                    Err(_elapsed) => {
                        worker.req_host_cancel.cancel();
                        return Waited::TimedOut;
                    }
                    Ok(Err(err)) => {
                        worker.req_host_cancel.cancel();
                        return Waited::Line(Err(err));
                    }
                    Ok(Ok(text)) => {
                        if let Ok(host_frame) = serde_json::from_str::<HostOpFrame>(&text) {
                            let Some(stdin_tx) = worker.stdin_tx.clone() else {
                                return Waited::Line(Err("子进程标准输入已关闭".to_owned()));
                            };
                            let Some(permit) = worker.host_ops.try_acquire_permit() else {
                                let _ = stdin_tx.send(
                                    HostOpsContext::busy_reply(host_frame.host_id).to_string(),
                                );
                                continue;
                            };
                            let host_ops = worker.host_ops.clone();
                            let proxy = worker.proxy.clone();
                            let req_hosts = worker.request_hosts.clone();
                            let req_cancel = worker.req_host_cancel.child_token();
                            let caller_cancel = cancel.clone();
                            tokio::spawn(async move {
                                let op_cancel = CancellationToken::new();
                                let op_cancel_child = op_cancel.clone();
                                let bridge = tokio::spawn(async move {
                                    tokio::select! {
                                        () = req_cancel.cancelled() => op_cancel_child.cancel(),
                                        () = caller_cancel.cancelled() => op_cancel_child.cancel(),
                                    }
                                });
                                let reply = host_ops
                                    .execute_with_permit(
                                        permit,
                                        host_frame,
                                        Some(&proxy),
                                        &req_hosts,
                                        op_cancel,
                                    )
                                    .await;
                                bridge.abort();
                                let _ = stdin_tx.send(reply.to_string());
                            });
                            continue;
                        }
                        return Waited::Line(Ok(text));
                    }
                }
            }
        }
    }
}

async fn read_line_buffered(worker: &mut Worker, partial: &mut Vec<u8>) -> Result<String, String> {
    let stdout = worker
        .stdout
        .as_mut()
        .ok_or_else(|| "子进程标准输出已关闭".to_owned())?;
    let read = stdout
        .take((REPLY_LIMIT - partial.len()) as u64)
        .read_until(b'\n', partial)
        .await
        .map_err(|error| format!("读取响应失败：{error}"))?;
    if read == 0 {
        return Err("进程意外退出".to_owned());
    }
    let reply = String::from_utf8(std::mem::take(partial))
        .map_err(|error| format!("响应不是合法 UTF-8：{error}"))?;
    if !reply.ends_with('\n') {
        return Err(format!("单行响应超过 {REPLY_LIMIT} 字节"));
    }
    Ok(reply)
}

async fn await_worker_stderr(worker: &mut Worker) {
    if let Some(reading) = worker.reading.as_mut() {
        let _ = tokio::time::timeout(STDERR_WAIT, reading).await;
    }
}

async fn recv_final_envelope(
    mut worker: Worker,
    expected_id: u64,
    limit: Duration,
    cancel: &CancellationToken,
    mut on_timeout: impl FnMut() -> PluginError,
) -> Result<(Envelope, Worker), PluginError> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let waited = wait_line(&mut worker, remaining, cancel).await;
        let (env, next_worker) = parse_envelope(waited, worker, expected_id, on_timeout()).await?;
        worker = next_worker;
        if env.ok.is_none()
            && env.error.is_none()
            && (env.stage.is_some() || env.progress.is_some())
        {
            continue;
        }
        return Ok((env, worker));
    }
}

async fn parse_envelope(
    waited: Waited,
    mut worker: Worker,
    expected_id: u64,
    on_timeout: PluginError,
) -> Result<(Envelope, Worker), PluginError> {
    let line = match waited {
        Waited::Line(Ok(line)) => line,
        Waited::Line(Err(reason)) => {
            await_worker_stderr(&mut worker).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }
        Waited::TimedOut => {
            worker.stop().await;
            return Err(on_timeout);
        }
        Waited::Cancelled => {
            worker.stop().await;
            return Err(PluginError::Cancelled);
        }
    };
    let parsed = match worker.reply(&line) {
        Ok(env) => env,
        Err(error) => {
            let detail = with_stderr(&format!("响应不是合法的协议 JSON：{error}"), &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }
    };
    if parsed.id != expected_id {
        worker.stop().await;
        return Err(PluginError::Crashed(format!(
            "响应编号 {} 与请求编号 {expected_id} 不一致",
            parsed.id
        )));
    }
    Ok((parsed, worker))
}

fn with_stderr(reason: &str, worker: &Worker) -> String {
    if worker.suppress_stderr {
        return reason.to_owned();
    }
    let tail = worker.stderr.lock().expect("stderr 锁不会中毒").clone();
    let tail = tail.trim();
    if tail.is_empty() {
        reason.to_owned()
    } else {
        let detail = format!("{reason}；{tail}");
        if worker.proxy.is_empty() {
            detail
        } else {
            detail.replace(&worker.proxy, "<redacted>")
        }
    }
}
