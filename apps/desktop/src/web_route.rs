//! 同一进程内的网页共用代理。租约存续期间不改出口，连接方式不同的网页须等现有页面全部关闭。
//! 直连与指定代理使用本机中转。中转端口保持不变以兼容 WebView2，最后一个页面关闭时撤销上游。

use std::net::Ipv4Addr;
use std::rc::{Rc, Weak};
use std::sync::{Arc, RwLock};

use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task};
use hs_m3u8_core::Proxy;
use solen_relay::{Relay, Target, Upstream};
use solen_webview::WebProxy;
use tokio::sync::mpsc;

/// 中转报来、还没分发的连不过去的最多积多少条：网页能让中转连不过去任意多次，再多的丢掉。
const FAILURES: usize = 64;

/// 中转连不过去：目标与原因（网页引擎拿到中转的 502 多半不报原因，网页据此报打不开）。
pub struct RelayFailure {
    pub target: Target,
    pub reason: String,
}

/// 开着的网页共用的出口，网页开着期间持有；最后一个网页关掉即释放，中转随之没有上游。
pub struct Lease {
    pub proxy: WebProxy,
    setting: Proxy,
    /// 经中转时它此刻的上游（与 [`WebRoute`] 里中转用的是同一份）；跟随系统时为 None
    upstream: Option<Current>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(upstream) = &self.upstream {
            *upstream.write().expect(POISON) = None;
        }
    }
}

/// 中转此刻的上游，中转与开着的网页的租约共用；没有网页开着时为 None（中转回 502）。
type Current = Arc<RwLock<Option<Upstream>>>;

/// 读写上游的锁只在赋值与克隆时持有，不会 panic 留下中毒的锁。
const POISON: &str = "持锁时只赋值与克隆，不会 panic 留下中毒的锁";

/// 进程里的出口：开着的网页照的出口、中转，与把中转报来的连不过去发给网页。
pub struct WebRoute {
    /// 开着的网页照的；都关了时升级不成
    open: Weak<Lease>,
    /// 中转与它此刻的上游：第一个经中转的网页建出时开，开到应用退出；没有网页开着时上游为 None
    relay: Option<(Relay, Current)>,
    /// 进程里第一个网页照的是不是跟随系统；还没建过网页时为 None
    first_system: Option<bool>,
    /// 中转报来的连不过去，由 `_dispatching` 在界面线程上发给订阅的网页
    failed: mpsc::Sender<RelayFailure>,
    _dispatching: Task<()>,
}

impl EventEmitter<RelayFailure> for WebRoute {}

struct Installed(Entity<WebRoute>);

impl Global for Installed {}

impl WebRoute {
    /// 进程里的出口；第一次调时建。
    pub fn get(cx: &mut App) -> Entity<WebRoute> {
        if let Some(route) = WebRoute::existing(cx) {
            return route;
        }
        let route = cx.new(|cx: &mut Context<WebRoute>| {
            let (failed, mut receiving) = mpsc::channel(FAILURES);
            let dispatching = cx.spawn(async move |this, cx| {
                while let Some(failure) = receiving.recv().await {
                    if this.update(cx, |_, cx| cx.emit(failure)).is_err() {
                        break;
                    }
                }
            });
            WebRoute {
                open: Weak::new(),
                relay: None,
                first_system: None,
                failed,
                _dispatching: dispatching,
            }
        });
        cx.set_global(Installed(route.clone()));
        route
    }

    /// 已建出的出口；还没开过网页时为 None（那时也没有要改出口的网页）。
    pub fn existing(cx: &App) -> Option<Entity<WebRoute>> {
        cx.try_global::<Installed>()
            .map(|Installed(route)| route.clone())
    }

    /// 同时打开的网页必须使用相同的出口，避免任务请求或登录凭据经其他任务的代理发送。
    pub fn acquire(&mut self, setting: &Proxy) -> Result<Rc<Lease>, String> {
        let system = *setting == Proxy::System;
        if let Some(open) = self.open.upgrade() {
            if open.setting != *setting {
                return Err(tr!(
                    "其他内置网页正在使用不同的代理，请关闭这些网页后重试",
                    "其他內建網頁正在使用不同的代理，請關閉這些網頁後重試",
                    "Close pages using a different proxy and try again."
                )
                .to_owned());
            }
            return Ok(open);
        }
        if solen_webview::PROXY_FIXED_FOR_PROCESS
            && self.first_system.is_some_and(|first| first != system)
        {
            return Err(tr!(
                "代理设置已更改，重启应用后才能打开内置网页",
                "代理伺服器設定已更改，重新啟動應用程式後才能開啟內建網頁",
                "Proxy changed. Restart Solen to open web pages."
            )
            .to_owned());
        }
        let lease = match upstream_of(setting) {
            None => Lease {
                proxy: WebProxy::System,
                setting: Proxy::System,
                upstream: None,
            },
            Some(upstream) => {
                solen_webview::custom_proxy_supported().map_err(|reason| {
                    tr_format!(
                        "{reason}，将代理改为跟随系统后才能打开内置网页",
                        "{reason}，將代理改為跟隨系統後才能開啟內建網頁",
                        "{reason}. Switch to the system proxy to open web pages."
                    )
                })?;
                let (port, current) = self.relay()?;
                *current.write().expect(POISON) = Some(upstream);
                Lease {
                    setting: setting.clone(),
                    proxy: WebProxy::Http {
                        host: Ipv4Addr::LOCALHOST.to_string(),
                        port,
                    },
                    upstream: Some(current),
                }
            }
        };
        let lease = Rc::new(lease);
        self.open = Rc::downgrade(&lease);
        self.first_system.get_or_insert(system);
        Ok(lease)
    }

    /// 中转的端口与它的上游；还没开时开一个（没有上游，等租约填上）。
    fn relay(&mut self) -> Result<(u16, Current), String> {
        if let Some((relay, current)) = &self.relay {
            return Ok((relay.port(), current.clone()));
        }
        let current: Current = Arc::new(RwLock::new(None));
        let route: solen_relay::Route = {
            let current = current.clone();
            Arc::new(move |_: &Target| {
                current.read().expect(POISON).clone().ok_or_else(|| {
                    tr!("内置网页都已关掉", "內建網頁都已關掉", "All pages closed").to_owned()
                })
            })
        };
        let failed = self.failed.clone();
        let report: solen_relay::Report = Arc::new(move |target, reason| {
            // 积满了（网页一下连不过去很多次）时丢掉
            let _dropped = failed.try_send(RelayFailure {
                target: target.clone(),
                reason: reason.to_owned(),
            });
        });
        let relay = Relay::start(route, report)?;
        let port = relay.port();
        self.relay = Some((relay, current.clone()));
        Ok((port, current))
    }
}

/// 设置要中转经哪里出去；跟随系统（交给网页引擎）时为 None。
fn upstream_of(setting: &Proxy) -> Option<Upstream> {
    match setting {
        Proxy::System => None,
        Proxy::Direct => Some(Upstream::Direct),
        Proxy::Url(url) => Some(Upstream::Proxy(url.clone())),
    }
}
