//! 控制协议（见 solen-control）的开关：设置里开着时随应用开，启动参数 `--control-port` 只对这一次运行开、不受设置影响。
//! 外部程序要退出应用时在这里照界面上的规矩办。

use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::{App, AppContext as _, Context, Entity, Global, Subscription, Task};
use solen_app::Handle;
use solen_control::{
    Aria2Options, Aria2Server, DiskAccessGuideAction, DiskAccessGuideStatus, Host, McpOptions,
    McpServer, Options, Quitting, Server, WindowNavigateAction, WindowNavigateStatus,
};
use tokio::sync::{mpsc, oneshot};

use crate::tasks::{Departure, Quit, Tasks};

/// 外部程序要退出应用：有任务在运行时也退出，与答复的一端。
type QuitRequest = (bool, oneshot::Sender<Quitting>);
/// 外部程序查询或驱动 macOS 权限引导悬浮窗的请求。
type GuideRequest = (
    DiskAccessGuideAction,
    oneshot::Sender<Result<DiskAccessGuideStatus, String>>,
);
type NavigateRequest = (
    WindowNavigateAction,
    oneshot::Sender<Result<WindowNavigateStatus, String>>,
);

/// 把退出的请求与权限引导请求交给界面线程，并向诊断包导出提供宿主运行信息。
struct Exit {
    quit: mpsc::UnboundedSender<QuitRequest>,
    guide: mpsc::UnboundedSender<GuideRequest>,
    navigate: mpsc::UnboundedSender<NavigateRequest>,
    portable: bool,
}

impl Host for Exit {
    fn quit(&self, force: bool) -> oneshot::Receiver<Quitting> {
        let (reply, receiver) = oneshot::channel();
        // 应用已在退出、没人收时答复的一端随之释放，请求方得到错误
        let _leaving = self.quit.send((force, reply));
        receiver
    }

    fn disk_access_guide(
        &self,
        action: DiskAccessGuideAction,
    ) -> oneshot::Receiver<Result<DiskAccessGuideStatus, String>> {
        let (reply, receiver) = oneshot::channel();
        let _leaving = self.guide.send((action, reply));
        receiver
    }

    fn navigate_window(
        &self,
        action: WindowNavigateAction,
    ) -> oneshot::Receiver<Result<WindowNavigateStatus, String>> {
        let (reply, receiver) = oneshot::channel();
        let _leaving = self.navigate.send((action, reply));
        receiver
    }

    fn diagnostics_context(&self) -> solen_app::DiagnosticsContext {
        solen_app::DiagnosticsContext {
            portable: Some(self.portable),
            managed_by: None,
            renderer: Some(crate::backdrop::renderer_summary()),
            home_dir: dirs::home_dir(),
            extra_logs: Vec::new(),
        }
    }
}

/// 在监听的：端口与令牌用来在换不成时照原样再开。
struct Running {
    server: Server,
    token: String,
}

struct RunningAria2 {
    server: Aria2Server,
    token: String,
}

struct RunningMcp {
    server: McpServer,
    token: String,
}

pub struct Control {
    tasks: Entity<Tasks>,
    host: Arc<Exit>,
    /// 告诉外部程序怎么连的文件
    file: PathBuf,
    /// 告诉本机 MCP 客户端与 `--mcp-stdio` 桥接器怎么连的文件
    mcp_file: PathBuf,
    running: Option<Running>,
    aria2: Option<RunningAria2>,
    mcp: Option<RunningMcp>,
    last_mcp_error: Option<String>,
    /// 由启动参数开的：改设置里的开关与端口要下次打开才生效
    by_argument: bool,
    /// 连着的程序数
    connected: usize,
    _connected: Task<()>,
    _quitting: Task<()>,
    _guiding: Task<()>,
    _navigating: Task<()>,
    _closing: Subscription,
    _sync_external: Subscription,
}

struct Installed(Entity<Control>);

impl Global for Installed {}

impl Control {
    /// 照 `port`（启动参数给的，0 为由系统分配）或设置开，并留到应用退出；`file` 为告诉外部程序怎么连的文件。没能开成时
    /// 提示原因，可在设置里再开。
    pub fn install(
        tasks: Entity<Tasks>,
        file: PathBuf,
        mcp_file: PathBuf,
        port: Option<u16>,
        portable: bool,
        cx: &mut App,
    ) {
        let control = cx.new(|cx| {
            let (sender, mut requests) = mpsc::unbounded_channel::<QuitRequest>();
            let (guide_tx, mut guide_rx) = mpsc::unbounded_channel::<GuideRequest>();
            let (nav_tx, mut nav_rx) = mpsc::unbounded_channel::<NavigateRequest>();
            let quitting = cx.spawn(async move |this, cx| {
                while let Some((force, reply)) = requests.recv().await {
                    let asked = this.update(cx, |this: &mut Control, cx| {
                        this.tasks
                            .update(cx, |tasks, cx| quit(tasks, force, reply, cx))
                    });
                    if asked.is_err() {
                        break;
                    }
                }
            });
            let guiding = cx.spawn(async move |this, cx| {
                while let Some((action, reply)) = guide_rx.recv().await {
                    let alive = this.update(cx, |_, cx| {
                        let outcome =
                            crate::disk_access::DiskAccessGuide::handle_control(action, cx);
                        let _gone = reply.send(outcome);
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            });
            let navigating = cx.spawn(async move |this, cx| {
                while let Some((action, reply)) = nav_rx.recv().await {
                    let alive = this.update(cx, |_, cx| {
                        crate::main_window::handle_navigate_control(action, reply, cx);
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            });
            // 先于应用退出停下：各连接收完已有的消息
            let closing = cx.on_app_quit(|this: &mut Control, _| {
                this.running = None;
                this.aria2 = None;
                this.mcp = None;
                async {}
            });
            let sync_external = cx.observe(&tasks, |this: &mut Control, _, cx| {
                this.sync_aria2_from_settings(cx);
                this.sync_mcp_from_settings(cx);
            });
            Control {
                tasks,
                host: Arc::new(Exit {
                    quit: sender,
                    guide: guide_tx,
                    navigate: nav_tx,
                    portable,
                }),
                file,
                mcp_file,
                running: None,
                aria2: None,
                mcp: None,
                last_mcp_error: None,
                by_argument: port.is_some(),
                connected: 0,
                _connected: Task::ready(()),
                _quitting: quitting,
                _guiding: guiding,
                _navigating: navigating,
                _closing: closing,
                _sync_external: sync_external,
            }
        });
        cx.set_global(Installed(control.clone()));
        control.update(cx, |control, cx| {
            if let Err(error) = control.open(port, cx) {
                control.tasks.update(cx, |tasks, cx| {
                    tasks.tell(
                        tr_format!(
                            "外部控制未能开启：{error}",
                            "外部控制未能開啟：{error}",
                            "Could not start external control. {error}"
                        ),
                        cx,
                    );
                });
            }
        });
    }

    /// 已 [`Control::install`] 的。
    pub fn get(cx: &App) -> Entity<Control> {
        cx.global::<Installed>().0.clone()
    }

    fn open(&mut self, port: Option<u16>, cx: &mut Context<Self>) -> Result<(), String> {
        // 上次异常退出留下的，里面的端口已连不上
        solen_control::forget(&self.file).map_err(|error| {
            tr_format!(
                "无法删除 {}：{error}",
                "無法刪除 {}：{error}",
                "Could not delete {}. {error}",
                self.file.display()
            )
        })?;
        let _ = solen_control::forget(&self.mcp_file);
        let settings = self
            .service(cx)
            .settings()
            .map_err(|error| crate::i18n::error(&error))?;
        if settings.aria2_enabled {
            let aria2_res = self
                .aria2_token(cx)
                .and_then(|token| self.start_aria2(settings.aria2_port.get(), token, cx));
            if let Err(error) = aria2_res {
                self.tasks.update(cx, |tasks, cx| {
                    tasks.tell(
                        tr_format!(
                            "aria2 兼容层未能开启：{error}",
                            "aria2 相容層未能開啟：{error}",
                            "Could not start aria2 compatibility layer. {error}"
                        ),
                        cx,
                    );
                });
            }
        }
        if settings.mcp_enabled {
            let mcp_res = self
                .mcp_token(cx)
                .and_then(|token| self.start_mcp(settings.mcp_port.get(), token, cx));
            if let Err(error) = mcp_res {
                self.tasks.update(cx, |tasks, cx| {
                    tasks.tell(
                        tr_format!(
                            "本机 MCP Server 未能开启：{error}",
                            "本機 MCP Server 未能開啟：{error}",
                            "Could not start local MCP server. {error}"
                        ),
                        cx,
                    );
                });
            }
        }
        let port = match port {
            Some(port) => port,
            None if settings.control_enabled => settings.control_port.get(),
            None => return Ok(()),
        };
        let token = self.token(cx)?;
        self.start(port, token, cx)
    }

    fn aria2_token(&self, cx: &App) -> Result<String, String> {
        let service = self.service(cx);
        match service
            .aria2_token()
            .map_err(|error| crate::i18n::error(&error))?
        {
            Some(token) => Ok(token),
            None => self.renew_aria2_token(cx),
        }
    }

    fn renew_aria2_token(&self, cx: &App) -> Result<String, String> {
        let token = solen_control::new_token()?;
        self.service(cx)
            .set_aria2_token(&token)
            .map_err(|error| crate::i18n::error(&error))?;
        Ok(token)
    }

    fn start_aria2(
        &mut self,
        port: u16,
        token: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let temp_dir = self
            .file
            .parent()
            .map(|p| p.join("tmp"))
            .unwrap_or_else(std::env::temp_dir);
        let options = Aria2Options {
            port,
            secret: token.clone(),
            default_folder: self.tasks.read(cx).folder().clone(),
            temp_dir,
        };
        let server =
            Aria2Server::start(self.service(cx), options).map_err(|error| error.to_string())?;
        self.aria2 = Some(RunningAria2 { server, token });
        cx.notify();
        Ok(())
    }

    fn service(&self, cx: &App) -> Handle {
        Handle::clone(self.tasks.read(cx).service())
    }

    /// 存着的令牌；还没有时生成一个存进去。
    fn token(&self, cx: &App) -> Result<String, String> {
        let service = self.service(cx);
        match service
            .control_token()
            .map_err(|error| crate::i18n::error(&error))?
        {
            Some(token) => Ok(token),
            None => self.renew(cx),
        }
    }

    /// 生成新令牌并存进去。
    fn renew(&self, cx: &App) -> Result<String, String> {
        let token = solen_control::new_token()?;
        self.service(cx)
            .set_control_token(&token)
            .map_err(|error| crate::i18n::error(&error))?;
        Ok(token)
    }

    fn start(&mut self, port: u16, token: String, cx: &mut Context<Self>) -> Result<(), String> {
        let options = Options {
            port,
            token: token.clone(),
            folder: self.tasks.read(cx).folder().clone(),
            file: self.file.clone(),
        };
        let server = Server::start(self.service(cx), self.host.clone(), options)
            .map_err(|error| error.to_string())?;
        let mut connected = server.connected();
        self.connected = 0;
        self._connected = cx.spawn(async move |this, cx| {
            while connected.changed().await.is_ok() {
                let count = *connected.borrow_and_update();
                let alive = this.update(cx, |this, cx| {
                    this.connected = count;
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self.running = Some(Running { server, token });
        cx.notify();
        Ok(())
    }

    /// 停下在监听的（连着的程序断开），改为监听 `port`、凭 `token`；没能开成时照原样再开，返回原因。
    fn restart(&mut self, port: u16, token: String, cx: &mut Context<Self>) -> Result<(), String> {
        let before = self
            .running
            .take()
            .map(|Running { server, token }| (server.port(), token));
        let Err(reason) = self.start(port, token, cx) else {
            return Ok(());
        };
        match before.map(|(port, token)| self.start(port, token, cx)) {
            Some(Err(again)) => Err(tr_format!(
                "{reason}；也未能恢复：{again}",
                "{reason}；也未能恢復：{again}",
                "{reason}. Recovery also failed. {again}"
            )),
            Some(Ok(())) | None => Err(reason),
        }
    }

    /// 在监听的端口与令牌；没开时为 None。
    pub fn running(&self) -> Option<(u16, &str)> {
        let Running { server, token } = self.running.as_ref()?;
        Some((server.port(), token))
    }

    /// 由启动参数开的。
    pub fn by_argument(&self) -> bool {
        self.by_argument
    }

    pub fn connected(&self) -> usize {
        self.connected
    }

    /// 开或关，成了才存进设置。
    pub fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) -> Result<(), String> {
        let service = self.service(cx);
        let settings = service
            .settings()
            .map_err(|error| crate::i18n::error(&error))?;
        if !self.by_argument {
            if !enabled {
                self.running = None;
            } else if self.running.is_none() {
                let token = self.token(cx)?;
                self.start(settings.control_port.get(), token, cx)?;
            }
        }
        cx.notify();
        service
            .set_control_enabled(enabled)
            .map_err(|error| crate::i18n::error(&error))
    }

    /// 换端口，开着时换成了才存进设置。
    pub fn set_port(&mut self, port: NonZeroU16, cx: &mut Context<Self>) -> Result<(), String> {
        if !self.by_argument
            && let Some((now, token)) = self.running()
            && now != port.get()
        {
            let token = token.to_owned();
            self.restart(port.get(), token, cx)?;
        }
        self.service(cx)
            .set_control_port(port)
            .map_err(|error| crate::i18n::error(&error))
    }

    /// 换一个令牌：旧的不再能用，连着的程序断开。
    pub fn reset_token(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let token = self.renew(cx)?;
        match self.running().map(|(port, _)| port) {
            // 已存进新令牌，没开成时不能凭旧的再开
            Some(port) => {
                self.running = None;
                cx.notify();
                self.start(port, token, cx)
            }
            None => Ok(()),
        }
    }

    /// 正在运行的本机 aria2 JSON-RPC 2.0 兼容层端口与鉴权密钥；未开启时为 None。
    pub fn aria2_running(&self) -> Option<(u16, &str)> {
        let RunningAria2 { server, token } = self.aria2.as_ref()?;
        Some((server.port(), token))
    }

    /// 开启或关闭本机 aria2 JSON-RPC 2.0 兼容层（默认关闭，开启时仅绑 127.0.0.1 并强制 token 鉴权）。
    pub fn set_aria2_enabled(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let service = self.service(cx);
        let settings = service
            .settings()
            .map_err(|error| crate::i18n::error(&error))?;
        if !enabled {
            self.aria2 = None;
        } else if self.aria2.is_none() {
            let token = self.aria2_token(cx)?;
            self.start_aria2(settings.aria2_port.get(), token, cx)?;
        }
        cx.notify();
        service
            .set_aria2_enabled(enabled)
            .map_err(|error| crate::i18n::error(&error))
    }

    /// 根据最新持久化设置热同步 aria2 兼容层启停与端口（经 `settings.set` 修改时自动生效）。
    fn sync_aria2_from_settings(&mut self, cx: &mut Context<Self>) {
        let Ok(settings) = self.service(cx).settings() else {
            return;
        };
        let desired_port = settings.aria2_port.get();
        match (settings.aria2_enabled, self.aria2_running().map(|(p, _)| p)) {
            (false, Some(_)) => {
                self.aria2 = None;
                cx.notify();
            }
            (true, None) => {
                if let Ok(token) = self.aria2_token(cx) {
                    let _ = self.start_aria2(desired_port, token, cx);
                }
            }
            (true, Some(current_port)) if current_port != desired_port => {
                if let Ok(token) = self.aria2_token(cx) {
                    let before = self
                        .aria2
                        .take()
                        .map(|RunningAria2 { server, token }| (server.port(), token));
                    if self.start_aria2(desired_port, token, cx).is_err()
                        && let Some((old_port, old_token)) = before
                    {
                        let _ = self.start_aria2(old_port, old_token, cx);
                    }
                }
            }
            _ => {}
        }
    }

    /// 重置本机 aria2 JSON-RPC 2.0 兼容层密钥并重启监听。
    pub fn reset_aria2_token(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let token = self.renew_aria2_token(cx)?;
        match self.aria2_running().map(|(port, _)| port) {
            Some(port) => {
                self.aria2 = None;
                cx.notify();
                self.start_aria2(port, token, cx)
            }
            None => Ok(()),
        }
    }

    fn mcp_token(&self, cx: &App) -> Result<String, String> {
        let service = self.service(cx);
        match service
            .mcp_token()
            .map_err(|error| crate::i18n::error(&error))?
        {
            Some(token) => Ok(token),
            None => self.renew_mcp_token(cx),
        }
    }

    fn renew_mcp_token(&self, cx: &App) -> Result<String, String> {
        let token = solen_control::new_token()?;
        self.service(cx)
            .set_mcp_token(&token)
            .map_err(|error| crate::i18n::error(&error))?;
        Ok(token)
    }

    fn start_mcp(
        &mut self,
        port: u16,
        token: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let options = McpOptions {
            port,
            token: token.clone(),
            file: self.mcp_file.clone(),
        };
        let server =
            McpServer::start(self.service(cx), options).map_err(|error| error.to_string())?;
        self.mcp = Some(RunningMcp { server, token });
        self.last_mcp_error = None;
        cx.notify();
        Ok(())
    }

    /// 正在运行的本机分权 MCP Server 端口与独立高熵 Bearer 令牌；未开启时为 None。
    pub fn mcp_running(&self) -> Option<(u16, &str)> {
        let RunningMcp { server, token } = self.mcp.as_ref()?;
        Some((server.port(), token))
    }

    /// 最近一次自动同步或启动 MCP Server 失败的原因（供设置界面直接呈现）。
    pub fn last_mcp_error(&self) -> Option<&str> {
        self.last_mcp_error.as_deref()
    }

    /// 开启或关闭本机分权 MCP Server（默认关闭，开启后仅绑定 127.0.0.1 并要求独立 Bearer 令牌）。
    pub fn set_mcp_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) -> Result<(), String> {
        let service = self.service(cx);
        let settings = service
            .settings()
            .map_err(|error| crate::i18n::error(&error))?;
        let (started_now, stopped_previous) = if !enabled {
            self.last_mcp_error = None;
            let prev = self
                .mcp
                .take()
                .map(|RunningMcp { server, token }| (server.port(), token));
            (false, prev)
        } else if self.mcp.is_none() {
            let token = self.mcp_token(cx)?;
            self.start_mcp(settings.mcp_port.get(), token, cx)?;
            (true, None)
        } else {
            (false, None)
        };
        if let Err(error) = service.set_mcp_enabled(enabled) {
            if started_now {
                self.mcp = None;
            } else if let Some((old_port, old_token)) = stopped_previous {
                let _ = self.start_mcp(old_port, old_token, cx);
            }
            cx.notify();
            return Err(crate::i18n::error(&error));
        }
        cx.notify();
        Ok(())
    }

    /// 修改本机 MCP Server 监听端口（运行中时无缝重启至新端口，失败则回退原端口）。
    pub fn set_mcp_port(&mut self, port: NonZeroU16, cx: &mut Context<Self>) -> Result<(), String> {
        if let Some((current, token)) = self.mcp_running()
            && current != port.get()
        {
            let token = token.to_owned();
            let before = self
                .mcp
                .take()
                .map(|RunningMcp { server, token }| (server.port(), token));
            if let Err(reason) = self.start_mcp(port.get(), token, cx) {
                if let Some((old_port, old_token)) = before {
                    let _ = self.start_mcp(old_port, old_token, cx);
                }
                return Err(reason);
            }
        }
        self.service(cx)
            .set_mcp_port(port)
            .map_err(|error| crate::i18n::error(&error))
    }

    /// 一键轮换本机 MCP Server 独立高熵 Bearer 令牌（旧令牌立即失效）。
    pub fn reset_mcp_token(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let token = self.renew_mcp_token(cx)?;
        match self.mcp_running().map(|(port, _)| port) {
            Some(port) => {
                self.mcp = None;
                cx.notify();
                self.start_mcp(port, token, cx)
            }
            None => Ok(()),
        }
    }

    pub fn set_mcp_allow_query(
        &mut self,
        allow: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service(cx)
            .set_mcp_allow_query(allow)
            .map_err(|error| crate::i18n::error(&error))
    }

    pub fn set_mcp_allow_search(
        &mut self,
        allow: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service(cx)
            .set_mcp_allow_search(allow)
            .map_err(|error| crate::i18n::error(&error))
    }

    pub fn set_mcp_allow_create(
        &mut self,
        allow: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.service(cx)
            .set_mcp_allow_create(allow)
            .map_err(|error| crate::i18n::error(&error))
    }

    pub fn set_mcp_allow_lan(&mut self, allow: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.service(cx)
            .set_mcp_allow_lan(allow)
            .map_err(|error| crate::i18n::error(&error))
    }

    pub fn toggle_mcp_storage_grant(
        &mut self,
        grant: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let service = self.service(cx);
        let mut grants = service
            .settings()
            .map_err(|error| crate::i18n::error(&error))?
            .mcp_storage_grants;
        if let Some(pos) = grants.iter().position(|g| g == &grant) {
            grants.remove(pos);
        } else {
            grants.push(grant);
        }
        service
            .set_mcp_storage_grants(grants)
            .map_err(|error| crate::i18n::error(&error))
    }

    fn sync_mcp_from_settings(&mut self, cx: &mut Context<Self>) {
        let Ok(settings) = self.service(cx).settings() else {
            return;
        };
        let desired_port = settings.mcp_port.get();
        match (settings.mcp_enabled, self.mcp_running().map(|(p, _)| p)) {
            (false, Some(_)) => {
                self.mcp = None;
                cx.notify();
            }
            (true, None) => match self
                .mcp_token(cx)
                .and_then(|token| self.start_mcp(desired_port, token, cx))
            {
                Ok(()) => {}
                Err(reason) => {
                    let _ = self.service(cx).set_mcp_enabled(false);
                    self.last_mcp_error = Some(reason.clone());
                    self.tasks.update(cx, |tasks, cx| {
                        tasks.tell(
                            tr_format!(
                                "本机 MCP Server 未能开启：{reason}",
                                "本機 MCP Server 未能開啟：{reason}",
                                "Could not start local MCP server. {reason}"
                            ),
                            cx,
                        );
                    });
                    cx.notify();
                }
            },
            (true, Some(current_port)) if current_port != desired_port => {
                if let Ok(token) = self.mcp_token(cx) {
                    let before = self
                        .mcp
                        .take()
                        .map(|RunningMcp { server, token }| (server.port(), token));
                    if self.start_mcp(desired_port, token, cx).is_err()
                        && let Some((old_port, old_token)) = before
                    {
                        let _ = self.start_mcp(old_port, old_token, cx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// 外部程序要退出：有任务在运行时，只有 `force` 才暂停它们再退出；正在问用户时由用户定。
fn quit(tasks: &mut Tasks, force: bool, reply: oneshot::Sender<Quitting>, cx: &mut Context<Tasks>) {
    let departure = tasks.departure();
    let answer = match &departure {
        Departure::Now => Quitting::Leaving,
        Departure::Underway if tasks.quitting() => Quitting::Leaving,
        Departure::Underway => Quitting::Asking,
        Departure::Unsaved(_) | Departure::Busy { .. } if force => Quitting::Leaving,
        Departure::Unsaved(error) => Quitting::Unsaved(error.to_string()),
        Departure::Busy { busy, recording } => Quitting::Busy {
            tasks: *busy,
            recording: *recording,
        },
    };
    let leaving = answer == Quitting::Leaving;
    // 先答复再退出；请求方已断开时照样退出
    let _gone = reply.send(answer);
    if !leaving {
        return;
    }
    match departure {
        Departure::Busy { .. } => tasks.quit_after_stopping(false, cx),
        Departure::Now | Departure::Unsaved(_) if tasks.quit() != Quit::Leaving => tasks.leave(cx),
        Departure::Now | Departure::Unsaved(_) | Departure::Underway => {}
    }
}
