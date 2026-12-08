//! 插件进程生命周期管理：启动引导、`hello` 握手与自检、常驻解析池、轻量查询槽与独占下载进程。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::manifest::{Isolation, LoadedPlugin, Op, PROTOCOL_VERSION, Permission, RuntimeKind};
use crate::protocol::{
    ClaimAnswer, CookieReason, DownloadBy, DownloadRequest, FormatKey, HelloAck, HookKind,
    KEY_RAW_LIMIT, KeyRequest, OptionItem, PluginError, ResolveOutput, ResolveRequest,
    SegmentRequest, WireError, WireResolveOk, format_key_wire,
};

/// 随应用分发的 Python 辅助与引导模块源码。
pub const PYTHON_SDK: &str = include_str!("solen_plugin.py");

/// 单个插件同时运行的最大常驻 `resolve` 进程数。
pub const WORKERS: usize = 2;
/// 标准错误输出保留的末尾字节数。
const STDERR_TAIL: usize = 8192;
/// 单行协议消息的最大字节数（64 MiB）。
const REPLY_LIMIT: usize = 64 << 20;
/// `hello` 握手与自检的最长等待时间。
const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
/// 声明了 `browser-cookies` 权限的插件在发出首个 `stage` 前的最长等待时间（等待钥匙串或密钥环授权）。
const COOKIE_WAIT: Duration = Duration::from_secs(3 * 60);
/// 交由插件执行 `download` 时允许无进度输出的最长时间。
const STALL: Duration = Duration::from_secs(5 * 60);
/// 进程退出后等待读取完标准错误管道的时限。
const STDERR_WAIT: Duration = Duration::from_secs(1);
/// 发送强制终止信号后等待进程退出的时限。
const STOP_WAIT: Duration = Duration::from_secs(5);

/// 创建 [`Runner`] 所需的运行环境配置。
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub plugin: LoadedPlugin,
    /// 运行时可执行文件路径（须覆盖清单 `runtimes` 声明的全部项）。
    pub runtimes: BTreeMap<RuntimeKind, PathBuf>,
    /// 插件第三方 Python 依赖目录（`pip --target` 装出的目录）；无依赖时为 `None`。
    pub site_dir: Option<PathBuf>,
    /// 插件专属可读写数据目录（同时作为子进程工作目录）。
    pub data_dir: PathBuf,
    /// 插件专属缓存目录。
    pub cache_dir: PathBuf,
    /// 存放按内容哈希命名的 `sdk-<hash>/solen_plugin.py` 的目录。
    pub sdk_dir: PathBuf,
    /// 用户保存的插件设置项值（缺省项自动按清单默认值填充）。
    pub settings: BTreeMap<String, serde_json::Value>,
    /// 单次 `resolve`、`claim`、`options` 的超时时间。
    pub timeout: Duration,
}

/// 一个已通过 `hello` 握手的常驻插件子进程。
struct Worker {
    child: Option<Child>,
    dying: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: Arc<Mutex<String>>,
    reading: tokio::task::JoinHandle<()>,
    next_id: u64,
}

impl Worker {
    /// 终止进程及其整个进程组/进程树并等待退出（至多 [`STOP_WAIT`]），确保文件句柄已释放。
    async fn stop(mut self) {
        let Some(pid) = self.child.as_ref().and_then(Child::id) else {
            return;
        };
        let killed = tokio::process::Command::from(killer(pid)).status().await;
        if !killed.is_ok_and(|status| status.success())
            && let Some(child) = self.child.as_mut()
        {
            let _signalled = child.start_kill();
        }
        if let Some(child) = self.child.as_mut()
            && tokio::time::timeout(STOP_WAIT, child.wait()).await.is_ok()
        {
            self.child = None;
        }
    }

    fn alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        let Some(pid) = child.id() else {
            return;
        };
        let mut child = child;
        if tokio::runtime::Handle::try_current().is_ok() {
            let handle = tokio::spawn(async move {
                let killed = tokio::process::Command::from(killer(pid)).status().await;
                if !killed.is_ok_and(|status| status.success()) {
                    let _signalled = child.start_kill();
                }
                let _exited = tokio::time::timeout(STOP_WAIT, child.wait()).await;
            });
            let mut dying = self.dying.lock().expect("dying 锁不会中毒");
            dying.retain(|task| !task.is_finished());
            dying.push(handle);
        } else {
            let killed = killer(pid).status();
            if !killed.is_ok_and(|status| status.success()) {
                let _signalled = child.start_kill();
            }
            let _exited = child.wait();
        }
    }
}

fn killer(pid: u32) -> std::process::Command {
    #[cfg(unix)]
    let mut cmd = {
        let mut cmd = std::process::Command::new("kill");
        cmd.args(["-KILL", "--", &format!("-{pid}")]);
        cmd
    };
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt as _;
        const NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("taskkill");
        cmd.args(["/T", "/F", "/PID", &pid.to_string()])
            .creation_flags(NO_WINDOW);
        cmd
    };
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd
}

/// 单个插件的进程管理器。
pub struct Runner {
    config: RunnerConfig,
    effective_settings: BTreeMap<String, serde_json::Value>,
    idle: Mutex<VecDeque<Worker>>,
    slots: Semaphore,
    dying: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// 专供 `claim`、`options` 等快速无网络请求使用的独立进程槽，不被耗时解析阻塞。
    quick: tokio::sync::Mutex<Option<Worker>>,
    /// 活跃的 HLS 回调会话（以弱引用追踪，供 `wait_idle` / `stop_workers` 统一排干与回收）。
    hooks: Mutex<Vec<Weak<HookSessionInner>>>,
    /// 插件正在卸载或服务正在关闭时取消，立即中止活跃回调并禁止拉起新回调进程。
    closing: CancellationToken,
    /// 插件已热换为新运行器（如版本更新、回退或设置修改）：不再把归还的常驻子进程留进空闲池，但允许在途任务与 `HookSession` 自然完成。
    retired: AtomicBool,
}

impl Runner {
    /// 创建插件运行器（子进程在首次请求时按需启动；相对路径按当前工作目录规整为绝对路径，不受子进程切换 `data_dir` 影响）。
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
        Runner {
            config,
            effective_settings,
            idle: Mutex::new(VecDeque::new()),
            slots: Semaphore::new(WORKERS),
            dying: Arc::new(Mutex::new(Vec::new())),
            quick: tokio::sync::Mutex::new(None),
            hooks: Mutex::new(Vec::new()),
            closing: CancellationToken::new(),
            retired: AtomicBool::new(false),
        }
    }

    pub fn plugin(&self) -> &LoadedPlugin {
        &self.config.plugin
    }

    pub fn id(&self) -> &str {
        &self.config.plugin.manifest.id
    }

    pub fn config(&self) -> &RunnerConfig {
        &self.config
    }

    /// 该插件在当前机器上的子进程隔离状态。
    pub fn isolation(&self) -> Isolation {
        self.config.plugin.manifest.isolation()
    }

    /// 等待所有在跑和排队的 `resolve` 请求与活跃的 HLS 回调会话完成后关闭名额（后续调用返回 [`PluginError::Replacing`]）；卸载插件或关闭服务前调用。
    pub async fn wait_idle(&self) {
        self.retired.store(true, Ordering::Release);
        self.closing.cancel();
        if let Ok(all) = self.slots.acquire_many(WORKERS as u32).await {
            self.slots.close();
            drop(all);
        }
        self.close_active_hooks().await;
    }

    /// 热换运行器后回收空闲子进程：停止当前闲置的 `quick` 与 `resolve` 子进程，后续在途请求归还的子进程也将直接停止；
    /// 不打断仍在使用旧运行器的在途下载与活跃 [`HookSession`]（它们随任务结束自然关闭）。
    pub async fn retire_idle_workers(&self) {
        self.retired.store(true, Ordering::Release);
        self.drain_idle_pools().await;
    }

    /// 停止所有解析进程、快速查询进程与活跃回调会话，并等待已终止进程退出释放文件锁（供卸载插件或服务退出使用）。
    pub async fn stop_workers(&self) {
        self.retired.store(true, Ordering::Release);
        self.closing.cancel();
        self.close_active_hooks().await;
        self.drain_idle_pools().await;
    }

    async fn drain_idle_pools(&self) {
        if let Some(worker) = self.quick.lock().await.take() {
            worker.stop().await;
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

    /// 独立启动一次插件进程完成 `hello` 握手与自检后立即关闭进程，返回插件报告的握手信息。
    pub async fn hello_check(&self, cancel: &CancellationToken) -> Result<HelloAck, PluginError> {
        let (worker, ack) = self.spawn_and_greet(&[], cancel).await?;
        worker.stop().await;
        Ok(ack)
    }

    /// 调用插件的 `claim` 操作（不占解析名额）。
    pub async fn claim(
        &self,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Result<ClaimAnswer, PluginError> {
        self.ensure_op(Op::Claim)?;
        let req = serde_json::json!({
            "op": "claim",
            "url": url.as_str(),
        });
        let ok = self.call_quick(req, cancel).await?;
        #[derive(Deserialize)]
        struct ClaimOk {
            claim: ClaimAnswer,
        }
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
        let req = serde_json::json!({
            "op": "options",
            "key": key,
        });
        let ok = self.call_quick(req, cancel).await?;
        #[derive(Deserialize)]
        struct OptionsOk {
            options: Vec<OptionItem>,
        }
        serde_json::from_value::<OptionsOk>(ok)
            .map(|res| res.options)
            .map_err(|error| PluginError::Crashed(format!("options 响应格式错误：{error}")))
    }

    /// 经可选的代理地址 `proxy`（`None` 为直连）调用插件的 `resolve` 操作解析网址。
    pub async fn resolve(
        &self,
        request: &ResolveRequest,
        proxy: Option<&Url>,
        cancel: &CancellationToken,
    ) -> Result<ResolveOutput, PluginError> {
        self.ensure_op(Op::Resolve)?;
        let proxy_url = proxy.map_or_else(String::new, Url::to_string);
        let direct = proxy_url.is_empty();

        let _slot = tokio::select! {
            slot = self.slots.acquire() => slot.map_err(|_| PluginError::Replacing)?,
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        let idle = self.idle.lock().expect("idle 锁不会中毒").pop_front();
        let alive = idle.and_then(|mut w| w.alive().then_some(w));
        let mut worker = match alive {
            Some(w) => w,
            None => self.spawn_and_greet(&[], cancel).await?.0,
        };

        let id = worker.next_id;
        worker.next_id += 1;
        let payload = serde_json::json!({
            "id": id,
            "op": "resolve",
            "url": request.url.as_str(),
            "proxy": proxy_url,
            "cookies": request.cookies,
            "site": site_of(&request.url),
            "expected_id": request.expected_id,
        });

        let has_browser_perm = self
            .config
            .plugin
            .manifest
            .permissions
            .contains(&Permission::BrowserCookies);
        let mut deadline = tokio::time::Instant::now() + self.config.timeout;
        let mut waiting_cookies = false;

        if let Err(reason) = send_line(&mut worker, &payload.to_string()).await {
            let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
            return Err(PluginError::Crashed(with_stderr(&reason, &worker)));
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
                let wire: WireResolveOk = match serde_json::from_value(raw_ok) {
                    Ok(wire) => wire,
                    Err(error) => {
                        let detail =
                            with_stderr(&format!("resolve 响应解析失败：{error}"), &worker);
                        worker.stop().await;
                        return Err(PluginError::Crashed(detail));
                    }
                };
                let output = match wire.into_output(self.id()) {
                    Ok(output) => output,
                    Err(msg) => {
                        let detail = with_stderr(&msg, &worker);
                        worker.stop().await;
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
                        worker.stop().await;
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
                        worker.stop().await;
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
                        worker.stop().await;
                        return Err(PluginError::Crashed(format!(
                            "插件 {} 返回了 hooks 含 segment 的格式，但清单 ops 未声明 segment",
                            self.id()
                        )));
                    }
                }
                if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    self.idle.lock().expect("idle 锁不会中毒").push_back(worker);
                }

                if let ResolveOutput::Media(media) = &output
                    && media.incomplete
                {
                    self.check_runtimes_present()?;
                }
                Ok(output)
            }
            (None, Some(err)) => {
                if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    self.idle.lock().expect("idle 锁不会中毒").push_back(worker);
                }
                Err(err.into_plugin_error(direct))
            }
            _ => {
                let detail = with_stderr("响应须恰好包含 ok 或 error 之一", &worker);
                worker.stop().await;
                Err(PluginError::Crashed(detail))
            }
        }
    }

    /// 另起独占插件进程把 `format` 指定的格式下载到 `output`（`proxy` 为 `None` 表示直连），进度回调 `(bytes, total)`。
    ///
    /// `output` 的文件名须仅含安全字符（不含 `$`、`~`、路径分隔符），结束、出错或取消后均等待整个进程组退出释放文件句柄。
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

        let abs_dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let (mut worker, _) = self
            .spawn_and_greet(std::slice::from_ref(&abs_dir), cancel)
            .await?;
        let id = worker.next_id;
        worker.next_id += 1;
        let payload = serde_json::json!({
            "id": id,
            "op": "download",
            "url": request.url.as_str(),
            "format": format_key_wire(format),
            "dir": abs_dir.to_string_lossy(),
            "name": name_str,
            "proxy": proxy_url,
            "cookies": request.cookies,
            "site": site_of(&request.url),
        });

        if let Err(reason) = send_line(&mut worker, &payload.to_string()).await {
            let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
            let err = PluginError::Crashed(with_stderr(&reason, &worker));
            worker.stop().await;
            return Err(err);
        }

        let result = loop {
            let waited = wait_line(&mut worker, STALL, cancel).await;
            let line = match waited {
                Waited::Line(Ok(line)) => line,
                Waited::Line(Err(reason)) => {
                    let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
                    break Err(PluginError::Crashed(with_stderr(&reason, &worker)));
                }
                Waited::TimedOut => break Err(PluginError::TimedOut(STALL.as_secs())),
                Waited::Cancelled => break Err(PluginError::Cancelled),
            };
            let env: Envelope = match serde_json::from_str(&line) {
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
                (None, Some(err)) => break Err(err.into_plugin_error(direct)),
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

    /// 创建一次 HLS 下载专属的回调会话，用于复用子进程处理 `key` / `segment` 回调。
    ///
    /// 若该次下载启用 `segment` 回调，传入用于中转分片的专属临时目录 `work_dir`（沙盒仅额外放行该目录，不暴露任务目录中的其余文件）；
    /// 仅启用 `key` 回调时传 `None`。下载结束或取消后应调用 [`HookSession::close`] 等待子进程退出释放句柄。
    pub fn hook_session(self: &Arc<Self>, work_dir: Option<&Path>) -> HookSession {
        let work_dir = work_dir.map(|dir| {
            std::fs::canonicalize(dir)
                .or_else(|_| std::path::absolute(dir))
                .unwrap_or_else(|_| dir.to_path_buf())
        });
        let inner = Arc::new(HookSessionInner {
            runner: self.clone(),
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

    async fn call_quick(
        &self,
        mut req_obj: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value, PluginError> {
        let mut slot = tokio::select! {
            slot = self.quick.lock() => slot,
            () = cancel.cancelled() => return Err(PluginError::Cancelled),
        };
        if self.slots.is_closed() {
            return Err(PluginError::Replacing);
        }
        let alive = slot.take().and_then(|mut w| w.alive().then_some(w));
        let mut worker = match alive {
            Some(w) => w,
            None => self.spawn_and_greet(&[], cancel).await?.0,
        };
        let id = worker.next_id;
        worker.next_id += 1;
        req_obj
            .as_object_mut()
            .expect("内部构造为 JSON 对象")
            .insert("id".to_owned(), serde_json::Value::from(id));

        if let Err(reason) = send_line(&mut worker, &req_obj.to_string()).await {
            let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
            let detail = with_stderr(&reason, &worker);
            worker.stop().await;
            return Err(PluginError::Crashed(detail));
        }
        let timeout_secs = self.config.timeout.as_secs();
        let (env, worker) = recv_final_envelope(worker, id, self.config.timeout, cancel, || {
            PluginError::TimedOut(timeout_secs)
        })
        .await?;
        match (env.ok, env.error) {
            (Some(ok), None) => {
                if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    *slot = Some(worker);
                }
                Ok(ok)
            }
            (None, Some(err)) => {
                if self.retired.load(Ordering::Acquire) || self.closing.is_cancelled() {
                    worker.stop().await;
                } else {
                    *slot = Some(worker);
                }
                Err(err.into_plugin_error(true))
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
        self.spawn_and_greet_with_dying(extra_rw_dirs, &self.dying, cancel)
            .await
    }

    async fn spawn_and_greet_with_dying(
        &self,
        extra_rw_dirs: &[PathBuf],
        dying: &Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
        cancel: &CancellationToken,
    ) -> Result<(Worker, HelloAck), PluginError> {
        self.check_runtimes_present()?;
        let (sdk_path, tmp_dir) = self.prepare_dirs_and_sdk()?;
        let python = self
            .config
            .runtimes
            .get(&RuntimeKind::Python)
            .expect("上方已核对 Python 运行时在列");

        let mut command = clean_command(python);
        #[cfg(unix)]
        command.process_group(0);
        command
            .current_dir(&self.config.data_dir)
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
            command.arg(site_dir);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut effective_python = python.clone();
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
            if solen_sandbox::support().is_supported() {
                let policy = self.build_sandbox_policy(python, &sdk_path, extra_rw_dirs)?;
                effective_python = policy.effective_program(python);
                solen_sandbox::apply(&mut command, &policy)
                    .map_err(|err| PluginError::Broken(format!("配置插件沙盒失败：{err}")))?;
            }
        }

        let mut child = command.spawn().map_err(classify_spawn_error)?;
        let stdin = child.stdin.take().expect("stdin 已设为 piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout 已设为 piped"));
        let mut stderr_pipe = child.stderr.take().expect("stderr 已设为 piped");
        let stderr = Arc::new(Mutex::new(String::new()));
        let tail = stderr.clone();
        let reading = tokio::spawn(async move {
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
        });

        let mut worker = Worker {
            child: Some(child),
            dying: dying.clone(),
            stdin,
            stdout,
            stderr,
            reading,
            next_id: 1,
        };

        let runtimes_wire: BTreeMap<&str, String> = self
            .config
            .plugin
            .manifest
            .runtimes
            .iter()
            .filter_map(|kind| {
                let path = if *kind == RuntimeKind::Python {
                    Some(&effective_python)
                } else {
                    self.config.runtimes.get(kind)
                };
                path.map(|p| (kind.as_str(), p.to_string_lossy().into_owned()))
            })
            .collect();

        let hello = serde_json::json!({
            "id": 0,
            "op": "hello",
            "protocol": PROTOCOL_VERSION,
            "runtimes": runtimes_wire,
            "data_dir": self.config.data_dir.to_string_lossy(),
            "cache_dir": self.config.cache_dir.to_string_lossy(),
            "settings": self.effective_settings,
        });

        if let Err(reason) = send_line(&mut worker, &hello.to_string()).await {
            let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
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

        let manifest = &self.config.plugin.manifest;
        if ack.id != manifest.id || ack.version != manifest.version {
            worker.stop().await;
            return Err(PluginError::Broken(format!(
                "hello 返回的身份（{} {}）与清单（{} {}）不一致",
                ack.id, ack.version, manifest.id, manifest.version
            )));
        }
        let implemented: BTreeSet<Op> = ack.ops.iter().copied().collect();
        for required in &manifest.ops {
            if !implemented.contains(required) {
                worker.stop().await;
                return Err(PluginError::Broken(format!(
                    "清单声明了操作 {required}，但插件 hello 未实现它"
                )));
            }
        }

        Ok((worker, ack))
    }

    fn prepare_dirs_and_sdk(&self) -> Result<(PathBuf, PathBuf), PluginError> {
        let tmp_dir = self.config.cache_dir.join("tmp");
        for dir in [
            &self.config.data_dir,
            &self.config.cache_dir,
            &tmp_dir,
            &self.config.sdk_dir,
        ] {
            std::fs::create_dir_all(dir).map_err(|error| {
                PluginError::Broken(format!("创建目录 {} 失败：{error}", dir.display()))
            })?;
        }
        let sdk = materialize_sdk(&self.config.sdk_dir)?;
        Ok((sdk, tmp_dir))
    }

    fn build_sandbox_policy(
        &self,
        python: &Path,
        sdk_path: &Path,
        extra_rw_dirs: &[PathBuf],
    ) -> Result<solen_sandbox::Policy, PluginError> {
        let mut policy = solen_sandbox::Policy::new();
        policy
            .allow_python_runtime(python)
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
        policy.allow_read_only_dir(&self.config.plugin.dir);
        let sdk_version_dir = sdk_path
            .parent()
            .expect("materialize_sdk 始终写出到 sdk-<hash> 子目录下");
        policy.allow_read_only_dir(sdk_version_dir);
        if let Some(site_dir) = &self.config.site_dir {
            policy.allow_read_map_dir(site_dir);
        }
        policy
            .allow_read_write_dir(&self.config.data_dir)
            .allow_read_write_dir(&self.config.cache_dir);
        for dir in extra_rw_dirs {
            policy.allow_read_write_dir(dir);
        }
        Ok(policy)
    }
}

/// 一次 HLS 下载专属的回调进程池，复用至多 [`WORKERS`] 个带专属沙盒目录权限的子进程处理 `key` 与 `segment`。
pub struct HookSession {
    inner: Arc<HookSessionInner>,
}

struct HookSessionInner {
    runner: Arc<Runner>,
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

    /// 等待在途回调结束、关闭会话并停止所有回调子进程，确保文件句柄已释放。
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
        let payload = serde_json::json!({
            "op": "key",
            "url": request.url.as_str(),
            "key_url": request.key_url.as_str(),
            "raw": raw_b64,
            "iv": request.iv,
        });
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
        let payload = serde_json::json!({
            "op": "segment",
            "url": request.url.as_str(),
            "segment_url": request.segment_url.as_str(),
            "sequence": request.sequence,
            "init": request.init,
            "input": input.to_string_lossy(),
            "output": output.to_string_lossy(),
        });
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
                    res = self.runner.spawn_and_greet_with_dying(extra, &self.dying, &merged) => res,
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

        if let Err(reason) = send_line(&mut worker, &req_obj.to_string()).await {
            let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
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
                Err(err.into_plugin_error(true))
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
///
/// 按内容哈希单独建子目录：加入 `sys.path` 时不会把 `sdk_dir` 下的其他文件暴露给模块导入，且应用升级时不会覆盖在跑进程正读取的脚本。
pub fn materialize_sdk(sdk_dir: &Path) -> Result<PathBuf, PluginError> {
    let mut hasher = Sha256::new();
    hasher.update(PYTHON_SDK.as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        });
    let versioned_dir = sdk_dir.join(format!("sdk-{}", &hex[..12]));
    let target = versioned_dir.join("solen_plugin.py");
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
    let temp = versioned_dir.join(format!("solen_plugin.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&temp, PYTHON_SDK.as_bytes()).map_err(|error| {
        PluginError::Broken(format!("写入辅助模块 {} 失败：{error}", temp.display()))
    })?;
    if let Err(error) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        // 目录名含 PYTHON_SDK 的 SHA-256 且只由写完的临时文件改名而来；Windows 上并发线程已先放置并被子进程打开时改名会被拒
        if !target.is_file() {
            return Err(PluginError::Broken(format!(
                "放置辅助模块 {} 失败：{error}",
                target.display()
            )));
        }
    }
    Ok(target)
}

/// 构造干净的子进程命令：移除代理环境变量，Windows 下隐藏控制台窗口。
pub fn clean_command(program: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        command.env_remove(name);
        command.env_remove(name.to_ascii_lowercase());
    }
    #[cfg(windows)]
    {
        const NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(NO_WINDOW);
    }
    command
}

fn classify_spawn_error(error: std::io::Error) -> PluginError {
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
}

enum Waited {
    Line(Result<String, String>),
    TimedOut,
    Cancelled,
}

async fn send_line(worker: &mut Worker, line: &str) -> Result<(), String> {
    worker
        .stdin
        .write_all(format!("{line}\n").as_bytes())
        .await
        .map_err(|error| format!("写入请求失败：{error}"))?;
    worker
        .stdin
        .flush()
        .await
        .map_err(|error| format!("刷新请求失败：{error}"))
}

async fn wait_line(worker: &mut Worker, limit: Duration, cancel: &CancellationToken) -> Waited {
    tokio::select! {
        line = tokio::time::timeout(limit, read_line(worker)) => match line {
            Ok(line) => Waited::Line(line),
            Err(_elapsed) => Waited::TimedOut,
        },
        () = cancel.cancelled() => Waited::Cancelled,
    }
}

async fn read_line(worker: &mut Worker) -> Result<String, String> {
    let mut reply = String::new();
    let read = (&mut worker.stdout)
        .take(REPLY_LIMIT as u64)
        .read_line(&mut reply)
        .await
        .map_err(|error| format!("读取响应失败：{error}"))?;
    if read == 0 {
        return Err("进程意外退出".to_owned());
    }
    if !reply.ends_with('\n') {
        return Err(format!("单行响应超过 {REPLY_LIMIT} 字节"));
    }
    Ok(reply)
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
            let _read = tokio::time::timeout(STDERR_WAIT, &mut worker.reading).await;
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
    let parsed: Envelope = match serde_json::from_str(&line) {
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
    let tail = worker.stderr.lock().expect("stderr 锁不会中毒").clone();
    let tail = tail.trim();
    if tail.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}；{tail}")
    }
}
