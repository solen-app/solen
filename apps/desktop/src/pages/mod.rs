//! 内置网页：服务为任务开的网页（[`solen_app::PageHost`]）由主窗口里的 wry 网页实现。
//!
//! 网页只能在界面线程上建与操作，服务在它自己的线程上要：[`Host`] 把要做的事经通道交给主窗口的 [`Pages`]，由它建出
//! 网页（[`Tab`]）、把网页引擎报来的事换成 [`PageEvent`] 发回去。主窗口关着时没有人收，[`Host`] 开不了
//! 网页；主窗口关掉时网页随之释放，每个都报 [`PageEvent::Closed`]（见 [`Reports`]）。
//!
//! 页面的地址、加载、标题、故障与顶层文档的 HTTP 状态码由网页引擎报；脚本发回的只有找到的流与顶层文档的情况，按不可信
//! 数据校验、限量（见 [`script`]、[`inbox`]）。打开的地址是不是网页按第一个顶层文档定论（见 [`verdict`]）。

pub mod engine;
pub mod inbox;
pub mod script;
mod tab;
pub mod verdict;

use std::future::Future;
use std::path::PathBuf;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gpui_kit::{Context, Entity, Subscription, Task, Window};
use hs_m3u8_core::{Proxy, Url};
use solen_app::page::Cookie;
use solen_app::{Page, PageEvent, PageHost, PageSession, TaskId};
use solen_webview::cookies::cookies_for;
use tokio::sync::{mpsc, oneshot};

pub use self::tab::{Blocked, Tab};
use crate::tasks::Tasks;
use crate::wait::within;
use crate::web_route::{RelayFailure, WebRoute};

/// 服务要主窗口做的事；`id` 为开网页时定的编号（同一个任务先后开的各有一个）。
enum Command {
    Open(Opening),
    Cookies(u64, Url, oneshot::Sender<Result<Vec<Cookie>, String>>),
    Close(u64),
}

/// 要开的网页。
struct Opening {
    id: u64,
    task: TaskId,
    url: Url,
    proxy: Proxy,
    reports: Reports,
}

/// 一个网页向服务报事的一端；释放即报 [`PageEvent::Closed`]：网页只在服务自己关掉它（那时没有人收）与主窗口关掉时释放。
pub struct Reports(mpsc::UnboundedSender<PageEvent>);

impl Reports {
    fn send(&self, event: PageEvent) {
        // 服务已不再看着这个网页时没有人收，关掉它的命令随后就到
        let _closed = self.0.send(event);
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.send(PageEvent::Closed);
    }
}

/// 服务开网页的一端，应用运行期间一个。
pub struct Host {
    /// 开着的主窗口收命令的一端；窗口关掉后发不进去
    window: Mutex<Option<mpsc::UnboundedSender<Command>>>,
    next: AtomicU64,
    /// 内置网页引擎的自定义用户数据目录（Windows 上放进应用数据根目录；macOS/Linux 用系统默认位置）
    data_dir: Option<PathBuf>,
}

impl Host {
    pub fn new(data_dir: Option<PathBuf>) -> Host {
        Host {
            window: Mutex::new(None),
            next: AtomicU64::new(0),
            data_dir,
        }
    }
}

impl PageHost for Host {
    fn open(&self, task: TaskId, url: &Url, proxy: &Proxy) -> Option<PageSession> {
        let commands = self
            .window
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reports, events) = mpsc::unbounded_channel();
        commands
            .send(Command::Open(Opening {
                id,
                task,
                url: url.clone(),
                proxy: proxy.clone(),
                reports: Reports(reports),
            }))
            .ok()?;
        Some(PageSession {
            events,
            page: Box::new(Remote { id, commands }),
        })
    }
}

/// 服务手里的一个网页；主窗口已关时命令没有人收，那时已报过 [`PageEvent::Closed`]。
struct Remote {
    id: u64,
    commands: mpsc::UnboundedSender<Command>,
}

impl Remote {
    fn send(&self, command: Command) {
        let _closed = self.commands.send(command);
    }
}

impl Page for Remote {
    fn cookies(
        &self,
        url: &Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
        let (reply, answer) = oneshot::channel();
        self.send(Command::Cookies(self.id, url.clone(), reply));
        Box::pin(async {
            answer
                .await
                .unwrap_or_else(|_| Err(tr!("网页已关闭", "網頁已關閉", "Page closed").to_owned()))
        })
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.send(Command::Close(self.id));
    }
}

/// 主窗口里开着的网页；随主窗口释放。
pub struct Pages {
    tabs: Vec<Tab>,
    /// 在屏幕上的网页：同时最多一个
    on_screen: Option<u64>,
    data_dir: Option<PathBuf>,
    tasks: Entity<Tasks>,
    _relay: Subscription,
    _commands: Task<()>,
}

impl Pages {
    /// 接上 `host`：服务要开的网页从此开在 `window` 里，排着的随即放行。
    pub fn new(
        host: &Arc<Host>,
        tasks: &Entity<Tasks>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Pages {
        let (commands, mut receiving) = mpsc::unbounded_channel();
        *host.window.lock().unwrap_or_else(PoisonError::into_inner) = Some(commands);
        tasks.read(cx).service().set_page_host_ready(true);
        let route = WebRoute::get(cx);
        let relay = cx.subscribe(&route, |this, _, failure: &RelayFailure, cx| {
            for tab in &mut this.tabs {
                tab.relay_failed(failure);
            }
            cx.notify();
        });
        let receiving = cx.spawn_in(window, async move |this, cx| {
            while let Some(command) = receiving.recv().await {
                let handled =
                    this.update_in(cx, |this, window, cx| this.on_command(command, window, cx));
                // 窗口关了
                if handled.is_err() {
                    break;
                }
            }
        });
        Pages {
            tabs: Vec::new(),
            on_screen: None,
            data_dir: host.data_dir.clone(),
            tasks: tasks.clone(),
            _relay: relay,
            _commands: receiving,
        }
    }

    fn on_command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::Open(opening) => self.open(opening, window, cx),
            Command::Cookies(id, url, reply) => self.read_cookies(id, &url, reply, cx),
            Command::Close(id) => self.tabs.retain(|tab| tab.id() != id),
        }
        cx.notify();
    }

    /// 建出网页，在后台加载、不出声；建不出时报 [`PageEvent::Unbuilt`]。
    fn open(&mut self, opening: Opening, window: &mut Window, cx: &mut Context<Self>) {
        let Opening {
            id,
            task,
            url,
            proxy,
            reports,
        } = opening;
        let data_dir = self.data_dir.clone();
        let built = WebRoute::get(cx)
            .update(cx, |route, _| route.acquire(&proxy))
            .map_err(engine::BuildError::Other)
            .and_then(|lease| {
                let built = engine::build(data_dir, &url, &lease.proxy, window, cx)?;
                Ok((lease, built))
            });
        let (lease, built) = match built {
            Ok(built) => built,
            Err(engine::BuildError::RuntimeMissing) => {
                self.tasks
                    .update(cx, |tasks, cx| tasks.tell_webview2_missing(cx));
                reports.send(PageEvent::Unbuilt(engine::webview2_missing_message()));
                return;
            }
            Err(engine::BuildError::Other(reason)) => {
                reports.send(PageEvent::Unbuilt(reason));
                return;
            }
        };
        let engine::Built {
            webview,
            inbox,
            mut events,
        } = built;
        let engine = cx.spawn(async move |this, cx| {
            while let Some(first) = events.recv().await {
                // 网页引擎在同一次回调里报的事件一起到（回调与这里都在界面线程上）：一批处理完再按加载完定论
                let mut batch = vec![first];
                while let Ok(next) = events.try_recv() {
                    batch.push(next);
                }
                for event in &batch {
                    inbox.received(event);
                }
                let alive = this.update(cx, |this, cx| {
                    if let Some(tab) = this.tabs.iter_mut().find(|tab| tab.id() == id) {
                        tab.on_engine(batch, cx);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let mut tab = Tab::new(id, task, url, webview, lease, reports, engine);
        tab.put_on_screen(false, cx);
        self.tabs.push(tab);
    }

    /// 读编号为 `id` 的网页里会随请求发往 `url` 的 Cookie，交给 `reply`；要的一方不再等时不再读。
    fn read_cookies(
        &self,
        id: u64,
        url: &Url,
        mut reply: oneshot::Sender<Result<Vec<Cookie>, String>>,
        cx: &mut Context<Self>,
    ) {
        // 网页已不在：回复的一端随之释放，要的一方得知原因
        let Some(tab) = self.tabs.iter().find(|tab| tab.id() == id) else {
            return;
        };
        let cookies = cookies_for(tab.webview().read(cx).raw(), url);
        cx.spawn(async move |_, _| {
            let Some(answer) = within(pin!(cookies), reply.closed()).await else {
                return;
            };
            let _closed = reply.send(answer.map(for_service));
        })
        .detach();
    }

    /// 任务 `task` 的网页；没开着时为 None。
    pub fn of(&self, task: TaskId) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.task() == task)
    }

    /// 操作任务 `task` 的网页；没开着时什么也不做（旧帧上的点击）。
    pub fn act(
        &mut self,
        task: TaskId,
        act: impl FnOnce(&mut Tab, &gpui_kit::App),
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.task() == task) {
            act(tab, cx);
            cx.notify();
        }
    }

    /// 此刻在屏幕上的是任务 `task` 的网页（None 为都不在）：换下去的藏起来、不出声。原生网页不随 GPUI 的画面消失，每次
    /// 画主窗口时都要说。
    pub fn put_on_screen(&mut self, task: Option<TaskId>, cx: &gpui_kit::App) {
        let id = task.and_then(|task| self.of(task)).map(Tab::id);
        if self.on_screen == id {
            return;
        }
        let was = std::mem::replace(&mut self.on_screen, id);
        for tab in &mut self.tabs {
            if Some(tab.id()) == was || Some(tab.id()) == id {
                tab.put_on_screen(Some(tab.id()) == id, cx);
            }
        }
    }
}

/// 网页引擎给的 Cookie 换成服务用的写法。
pub fn for_service(cookies: Vec<solen_webview::cookies::Cookie>) -> Vec<Cookie> {
    cookies
        .into_iter()
        .map(|cookie| Cookie {
            name: cookie.name,
            value: cookie.value,
            cross_site: cookie.cross_site,
        })
        .collect()
}

/// `text`（去掉首尾空白）是 http 或 https 链接时为它。
fn http_url(text: &str) -> Option<hs_m3u8_core::Url> {
    hs_m3u8_core::Url::parse(text.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
}
