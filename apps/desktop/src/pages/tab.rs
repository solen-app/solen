//! 一个任务的网页：把网页引擎报来的事换成 [`PageEvent`] 报给服务，记着显示给用户时要写的（地址、故障、拦下的新窗口与
//! 下载），并照用户的操作后退、刷新、换地址。

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{App, Entity, Task};
use hs_m3u8_core::Url;
use solen_app::page::Stream;
use solen_app::{PageEvent, TaskId, Verdict};
use solen_webview::WebView;

use super::Reports;
use super::http_url;
use super::inbox::Engine;
use super::script::{self, Report};
use super::verdict::{Judge, Ruling};
use crate::web_route::{Lease, RelayFailure};

/// 网页要做而没放行的事，最近的一件。
#[derive(Clone)]
pub enum Blocked {
    /// 在新窗口里打开这个地址
    Popup(Url),
    /// 下载这个文件
    Download(Url),
}

/// 同一 `magnet:` 链接在这么长时间内重复触发时去重，避免网页双重回调或误双击建出重复任务。
const MAGNET_DEDUP_WINDOW: Duration = Duration::from_secs(2);

pub struct Tab {
    id: u64,
    task: TaskId,
    /// 打开的地址
    opened: Url,
    webview: Entity<WebView>,
    reports: Reports,
    judge: Judge,
    /// 正显示的顶层页面的地址，网页引擎报的；还没开始显示时为 None
    top: Option<String>,
    on_screen: bool,
    /// 地址栏里的地址：页面不换文档就改了地址时与 `top` 不同
    address: String,
    /// 当前页面的故障（导航没成、网页进程退出）：要刷新才回来
    failure: Option<String>,
    blocked: Option<Blocked>,
    /// 最近一次操作没成的原因
    error: Option<String>,
    /// 网页的出口没照此刻的设置的原因（见 [`crate::web_route::WebRoute::acquire`]）
    proxy_note: Option<String>,
    /// 最近一次在可见状态下转交新建任务的 `magnet:` 链接与时刻，用于短窗口去重
    recent_magnet: Option<(Url, Instant)>,
    /// 网页开着期间持有的出口
    _lease: Rc<Lease>,
    _engine: Task<()>,
}

impl Tab {
    /// 编号为 `id`、为任务 `task` 打开 `opened` 的网页；`engine` 把网页引擎的事交给 [`Tab::on_engine`]。
    pub(super) fn new(
        id: u64,
        task: TaskId,
        opened: Url,
        webview: Entity<WebView>,
        (lease, proxy_note): (Rc<Lease>, Option<String>),
        reports: Reports,
        engine: Task<()>,
    ) -> Tab {
        Tab {
            id,
            task,
            address: opened.to_string(),
            opened,
            webview,
            reports,
            judge: Judge::new(),
            top: None,
            on_screen: false,
            failure: None,
            blocked: None,
            error: None,
            proxy_note,
            recent_magnet: None,
            _lease: lease,
            _engine: engine,
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub fn task(&self) -> TaskId {
        self.task
    }

    pub fn webview(&self) -> &Entity<WebView> {
        &self.webview
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn blocked(&self) -> Option<&Blocked> {
        self.blocked.as_ref()
    }

    /// 网页下面要写给用户的：故障、没做成的操作、出口没照设置。
    pub fn notes(&self, cx: &App) -> Vec<String> {
        [
            self.failure.clone(),
            self.error.clone(),
            self.webview.read(cx).trouble(),
            self.proxy_note.clone(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// 处理网页引擎一起报来的一批事；返回期间在可见状态下拦截到的 `magnet:` 协议链接。
    pub(super) fn on_engine(&mut self, batch: Vec<Engine>, cx: &App) -> Vec<Url> {
        let mut finished = false;
        let mut titled = false;
        let mut magnets = Vec::new();
        for event in batch {
            match event {
                Engine::Started(url) => {
                    finished = false;
                    self.judge.started(&url);
                    self.failure = None;
                    self.blocked = None;
                    self.error = None;
                    self.address.clone_from(&url);
                    self.top = Some(url);
                    self.reports.send(PageEvent::Navigated);
                    // 新页面照当前是否显示决定放不放
                    self.silence(cx);
                }
                // 定论放到这一批处理完：WebView2 对没成的导航也先报加载完、再报失败（同一次回调），失败要先定
                Engine::Finished(url) => {
                    finished = true;
                    self.address = url;
                }
                Engine::LoadFailed(reason) => self.failed(reason),
                Engine::Crashed => self.failed(
                    tr!(
                        "网页进程意外退出",
                        "網頁程序意外結束",
                        "The web process quit unexpectedly"
                    )
                    .to_owned(),
                ),
                Engine::Responded { url, status } => self.judge.responded(url, status),
                Engine::Completed(status) => {
                    let decided = self.judge.completed(status);
                    self.decided(decided);
                }
                Engine::Message { body, frame } => {
                    if let Some(report) = script::parse(&body) {
                        self.on_report(report, frame.as_deref());
                    }
                }
                Engine::Title(title) => {
                    titled = true;
                    self.reports.send(PageEvent::Title(title));
                }
                Engine::Popup(url) => self.blocked = url.map(Blocked::Popup),
                Engine::Download(url) => {
                    // 还没显示任何页面：打开的地址本身就是要下载的文件
                    if self.top.is_none() {
                        let decided = self.judge.download();
                        self.decided(decided);
                    }
                    self.blocked = url.map(Blocked::Download);
                }
                Engine::Magnet(url) => {
                    // 仅在网页可见（用户正在交互）时转为新建磁力任务，防止后台探测网页静默跳转建任务；
                    // 并在批内与短窗口内对相同链接去重，避免部分网页平台双重回调。
                    if self.on_screen {
                        let now = Instant::now();
                        let duplicate_recent =
                            self.recent_magnet.as_ref().is_some_and(|(prev, at)| {
                                prev == &url && now.duration_since(*at) < MAGNET_DEDUP_WINDOW
                            });
                        if !duplicate_recent && !magnets.contains(&url) {
                            self.recent_magnet = Some((url.clone(), now));
                            magnets.push(url);
                        }
                    }
                }
            }
        }
        // 单页应用换页时地址变了而不重新加载，常伴着改标题：顺带读一次地址。网页有故障时（进程退出时标题也变）没有地址
        if titled && self.failure.is_none() {
            match self.webview.read(cx).raw().url() {
                Ok(url) => self.address = url,
                Err(error) => {
                    self.error = Some(tr_format!(
                        "无法读取网页地址：{error}",
                        "無法讀取網頁位址：{error}",
                        "Could not read the page URL. {error}"
                    ))
                }
            }
        }
        if finished && self.top.is_some() {
            let decided = self.judge.finished();
            self.decided(decided);
        }
        magnets
    }

    fn on_report(&mut self, report: Report, frame: Option<&str>) {
        let from_top = script::from_top(frame, self.top.as_deref());
        match report {
            Report::Stream { url, agent, label } => {
                self.reports.send(PageEvent::Stream(Box::new(Stream {
                    url,
                    frame: frame.and_then(http_url),
                    top: self.top.as_deref().and_then(http_url),
                    agent,
                    label,
                })))
            }
            Report::Document {
                content_type,
                status,
            } if from_top => {
                let decided = self.judge.document(&content_type, status);
                self.decided(decided);
            }
            Report::Content {
                playlist,
                challenge,
            } if from_top => {
                let decided = self.judge.content(playlist, challenge);
                self.decided(decided);
                self.reports.send(PageEvent::Challenge(challenge));
            }
            // 子框架冒充顶层文档的
            Report::Document { .. } | Report::Content { .. } => {}
        }
    }

    /// `decided` 为打开的地址是不是网页刚有了结论：报给服务。
    fn decided(&self, decided: bool) {
        if decided && let Ruling::Decided(verdict) = self.judge.ruling() {
            let verdict: Verdict = verdict.clone();
            self.reports.send(PageEvent::Verdict(verdict));
        }
    }

    fn failed(&mut self, reason: String) {
        // 之后的文档（网页引擎自带的错误页）不再是打开的地址的
        self.judge.fail(reason.clone());
        self.reports.send(PageEvent::Failed(reason.clone()));
        self.failure = Some(reason);
    }

    /// 中转连不过去：打开的地址还没开始显示、连的正是它的主机与端口时，网页打不开（网页引擎拿到中转的 502 不报
    /// 原因）；页面里别的请求连不过去由页面自己处理。
    ///
    /// 简化：中转是开着的网页共用的，分不出连接来自哪个网页；另一个网页恰在这时连同一主机与端口失败，也会算到这里。要
    /// 分开时给每个网页一个单独的中转端口。
    pub(super) fn relay_failed(&mut self, failure: &RelayFailure) {
        let opened = self.opened.host().map(|host| host.to_owned());
        if self.top.is_none()
            && opened.as_ref() == Some(&failure.target.host)
            && self.opened.port_or_known_default() == Some(failure.target.port)
        {
            self.failed(failure.reason.clone());
        }
    }

    /// 在屏幕上（`on_screen`）或不在：不在时藏起来、不出声，在时随画面摆出来。
    pub(super) fn put_on_screen(&mut self, on_screen: bool, cx: &App) {
        self.on_screen = on_screen;
        if !on_screen && let Err(error) = self.webview.read(cx).hide() {
            self.error = Some(tr_format!(
                "无法收起网页：{error}",
                "無法收起網頁：{error}",
                "Could not hide the page. {error}"
            ));
        }
        self.silence(cx);
    }

    /// 在屏幕上时放视频与音频，否则由网页引擎暂停（macOS）或静音（Windows、Linux）。
    fn silence(&mut self, cx: &App) {
        if let Err(error) = self.webview.read(cx).silence_media(!self.on_screen) {
            self.error = Some(tr_format!(
                "无法暂停或恢复网页播放：{error}",
                "無法暫停或恢復網頁播放：{error}",
                "Could not pause or resume playback. {error}"
            ));
        }
    }

    pub fn back(&mut self, cx: &App) {
        let done = self.webview.read(cx).raw().go_back();
        self.error = done.err().map(|error| {
            tr_format!(
                "无法后退：{error}",
                "無法後退：{error}",
                "Could not go back. {error}"
            )
        });
    }

    /// 刷新；还没显示过任何页面时重新打开。
    pub fn reload(&mut self, cx: &App) {
        let webview = self.webview.read(cx).raw();
        let done = if self.top.is_some() {
            webview.reload()
        } else {
            webview.load_url(self.opened.as_str())
        };
        self.failure = None;
        self.error = done.err().map(|error| {
            tr_format!(
                "无法刷新：{error}",
                "無法重新整理：{error}",
                "Could not reload. {error}"
            )
        });
    }

    /// 用户要处理拦下的那一件：新窗口的地址就在这个网页里打开；下载由调用方另建任务。
    pub fn take_blocked(&mut self, cx: &App) {
        if let Some(Blocked::Popup(url)) = self.blocked.take() {
            let done = self.webview.read(cx).raw().load_url(url.as_str());
            self.error = done.err().map(|error| {
                tr_format!(
                    "无法打开：{error}",
                    "無法開啟：{error}",
                    "Could not open. {error}"
                )
            });
        }
    }
}
