//! 登录用的网页：插件说网站要登录时，经网页的名额开一个网页、打开任务的网址，显示给用户，等用户说登录好了。两处
//! 用到：准备中解析报要登录（[`Shared::login`]），与定下的任务以要登录失败之后用户要到网页里登录
//! （[`Shared::open_login`]）。
//!
//! 这个网页只为登录：它报来的定论、流、人机验证都不处理，故障留给用户刷新。登录好了时读网页引擎里发往任务网址的
//! Cookie、并进任务的请求头，关掉网页、让出名额：没定下的任务带着它再解析，定下的任务继续。用户说不登录了时任务以
//! 要登录失败。
//!
//! 定下的任务开着登录用的网页的期间，存储里的状态仍是失败：这一轮登记在运行表里（占着名额；继续、改请求头等因此报
//! 在运行，暂停、放弃、关闭服务即关掉网页），排着与开着由 [`Event::Stage`] 报出，结束时发可选项没有了的
//! [`Event::Stage`]。

use std::sync::Arc;

use hs_m3u8_core::{CancellationToken, Proxy, Url};
use tokio::sync::mpsc;

use super::in_page::within_cookie_timeout;
use super::prepare::{Asked, Flow, LoginAnswer, Stage, Step, Stop};
use super::{Control, Ending, Event, Run, Shared, lock};
use crate::page::{Cookie, PageEvent, merge_cookies};
use crate::store;
use crate::{Error, Failure, FailureKind, Kind, Settings, Status, Task, TaskId};

impl Shared {
    /// 准备中插件 `plugin` 说要登录（`failure`）：开登录用的网页，停下等用户（[`crate::PageAsk::Login`]）。登录好了
    /// 时返回任务和本轮有效请求头，只有主来源的 Cookie 写入任务；不登录了时以 `failure` 结束。
    pub(super) async fn login(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        settings: &Settings,
        failure: Failure,
        plugin: &str,
    ) -> Result<(Task, Vec<(String, String)>), Stop> {
        let step = Step::Resolving {
            plugin: plugin.to_owned(),
        };
        let cookies = self
            .login_page(
                flow,
                &task.spec.url,
                &settings.proxy,
                &failure,
                false,
                step.clone(),
            )
            .await?;
        // 网页已关掉：让出名额，之后的解析不占它
        let id = flow.id;
        self.leave_page(flow, step)?;
        let base = self.persistent_base_headers(id, &task.spec.headers);
        let headers = merge_cookies(&base, &cookies);
        // 补充来源的登录信息仅属于正在解析的候选。
        if self.saved_videos(id).is_some() {
            return Ok((task.clone(), headers));
        }
        if !cookies.is_empty() {
            self.remove_extension_cookies(id);
        }
        let mut store = lock(&self.store);
        self.live(flow)?;
        let task = self
            .write_in(&mut store, |tx| {
                self.persist_headers_respecting_ephemeral(tx, id, headers.clone())?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            })
            .map_err(|error| Stop::of(&error))?;
        self.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        Ok((task, headers))
    }

    /// 经名额开登录用的网页（打开 `url`，出口照 `proxy`），显示给用户，等到用户说登录好了：返回网页引擎里发往 `url`
    /// 的 Cookie，这时网页已关掉、步骤为 `then`，名额还占着。`settled` 为定下的任务：不改任务的状态，只报出网页
    /// 开着；没定下的任务状态记为等用户，登录好了回到准备中。
    ///
    /// 没有网页宿主、用户说不登录了时以 `failure`（要登录）结束；建不出网页、读不出 Cookie 时以各自的原因失败；宿主
    /// 关掉了网页时为 [`Stop::Lapsed`]。
    async fn login_page(
        &self,
        flow: &Flow,
        url: &Url,
        proxy: &Proxy,
        failure: &Failure,
        settled: bool,
        then: Step,
    ) -> Result<Vec<Cookie>, Stop> {
        let Some((host, _pace)) = self.pages.host() else {
            return Err(Stop::Failed(Failure {
                kind: failure.kind,
                message: format!("{}；这里没有内置网页，无法在网页中登录", failure.message),
                detail: None,
            }));
        };
        let order = self.queue_for_page(flow)?;
        let (mut session, since) = loop {
            let since = self.seated(flow, order, false).await?;
            match host.open(flow.id, url, proxy) {
                Some(session) => break (session, since),
                None => self.host_away(flow, order, since, false)?,
            }
        };
        let mut pages_changed = self.pages.subscribe();
        let (answers, mut answered) = mpsc::unbounded_channel();
        let asked = Asked::login(answers);
        if settled {
            self.offer_login(flow, order, asked)?;
        } else {
            self.ask_in_page(flow, order, asked)?;
        }
        loop {
            pages_changed.borrow_and_update();
            if self.pages.should_yield(order) {
                if let Ok(cookies) = within_cookie_timeout(session.page.cookies(url)).await
                    && !cookies.is_empty()
                {
                    self.stash_yielded_page_cookies(flow, &cookies);
                }
                return Err(Stop::Lapsed);
            }
            tokio::select! {
                event = session.events.recv() => match event {
                    Some(PageEvent::Unbuilt(reason)) => {
                        let message = if reason.trim().is_empty() {
                            "无法创建网页".to_owned()
                        } else {
                            reason
                        };
                        return Err(Stop::failed(FailureKind::Network, message));
                    }
                    Some(PageEvent::Closed) => {
                        self.host_away(flow, order, since, true)?;
                        return Err(Stop::Lapsed);
                    }
                    // 只为登录：定论、流、标题、人机验证不处理；故障由用户刷新，宿主写着原因
                    Some(
                        PageEvent::Verdict(_)
                        | PageEvent::Challenge(_)
                        | PageEvent::Stream(_) | PageEvent::Pair(_)
                        | PageEvent::Download(_)
                        | PageEvent::Title(_)
                        | PageEvent::Navigated
                        | PageEvent::Failed(_),
                    ) => {}
                    None => {
                        return Err(Stop::failed(
                            FailureKind::Other,
                            "网页宿主没有交代就关掉了网页",
                        ));
                    }
                },
                answer = answered.recv() => match answer {
                    Some(LoginAnswer::Done) => break,
                    Some(LoginAnswer::GaveUp) => return Err(Stop::Failed(failure.clone())),
                    // 发送端在记着的可选项里：可选项只随这一轮结束、被顶掉或被取消去掉
                    None => return Err(Stop::Cancelled),
                },
                Ok(()) = pages_changed.changed() => {}
            }
        }
        if settled {
            self.login_answered(flow, order, then)?;
        } else {
            self.answered_in_page(flow, order, then)?;
        }
        let cookies = within_cookie_timeout(session.page.cookies(url)).await;
        drop(session);
        cookies.map_err(|reason| {
            Stop::failed(
                FailureKind::WebLogin,
                format!("未能读取网页中的 Cookie：{reason}"),
            )
        })
    }

    /// 定下的任务的登录用的网页开着了：记下可选项 `asked`，发 [`Event::Stage`]；任务的状态不动。
    fn offer_login(&self, flow: &Flow, order: u64, asked: Asked) -> Result<(), Stop> {
        let _store = lock(&self.store);
        self.live(flow)?;
        if let Some(running) = lock(&self.running).get_mut(&flow.id) {
            running.step = None;
        }
        self.offer_in(flow, asked);
        self.pages.set_waiting(order, true);
        Ok(())
    }

    /// 定下的任务的用户说登录好了：去掉可选项，步骤记为 `step`，发 [`Event::Stage`]。
    fn login_answered(&self, flow: &Flow, order: u64, step: Step) -> Result<(), Stop> {
        let _store = lock(&self.store);
        self.live(flow)?;
        self.pages.set_waiting(order, false);
        lock(&self.offers).remove(&flow.id);
        self.step_in(flow, step);
        Ok(())
    }

    /// 见 [`crate::Handle::open_page`]；调用方须在运行时里。
    pub(super) fn open_login(self: &Arc<Self>, id: TaskId) -> Result<(), Error> {
        let mut store = lock(&self.store);
        if self.closed.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let task = self.stopped(&tx, id)?;
        let failure = match (&task.spec.kind, &task.status) {
            (Kind::Web(_), Status::Failed(failure))
                if matches!(
                    failure.kind,
                    FailureKind::WebLogin | FailureKind::WebCookiesDenied
                ) =>
            {
                failure.clone()
            }
            (Kind::Pending(_), Status::Failed(failure))
                if failure.kind == FailureKind::WebCookiesDenied =>
            {
                failure.clone()
            }
            _ => {
                return Err(Error::InvalidInput(format!(
                    "{id}不是因网站要求登录或浏览器登录信息被拒而失败的网页视频任务"
                )));
            }
        };
        if self.pages.host().is_none() {
            return Err(Error::InvalidInput(
                "这里没有内置网页，无法在网页中登录".to_owned(),
            ));
        }
        let proxy = task.proxy.effective(store::settings(&tx)?.proxy);
        self.commit(tx, applied)?;
        let cancel = CancellationToken::new();
        let step = Step::PageQueued {
            ahead: 0,
            away: false,
        };
        let guard = self.register_with(id, Control::Prepare(cancel.clone()), Some(step.clone()));
        self.events.send(Event::Stage {
            id,
            stage: Some(Box::new(Stage::Working(step))),
        });
        let shared = self.clone();
        self.tracker.spawn(async move {
            shared
                .run_login(Flow { id, cancel, guard }, task, failure, proxy)
                .await;
        });
        Ok(())
    }

    /// 定下的任务 `task`（以 `failure` 即要登录失败着）的登录用的网页这一轮，到结束：登录好了的把 Cookie 并进请求头、
    /// 撤掉登记并继续任务（同 [`crate::Handle::resume`]；开始不了时任务以那个原因失败）；没登录成（建不出网页、读
    /// 不出 Cookie、用户说不登录了）的把原因记为任务的失败；被取消（暂停、放弃、关闭服务）或宿主关掉了网页时任务
    /// 照旧。都在 `store` 锁内做，最后撤掉登记（名额随之让出）。
    async fn run_login(self: Arc<Self>, flow: Flow, task: Task, failure: Failure, proxy: Proxy) {
        let page = self.login_page(
            &flow,
            &task.spec.url,
            &proxy,
            &failure,
            true,
            Step::Starting,
        );
        let ended = flow
            .cancel
            .run_until_cancelled(page)
            .await
            .unwrap_or(Err(Stop::Cancelled));
        let id = flow.id;
        let mut store = lock(&self.store);
        let ended = match ended {
            _ if self.live(&flow).is_err() => Err(Stop::Cancelled),
            ended => ended,
        };
        lock(&self.offers).remove(&id);
        self.events.send(Event::Stage { id, stage: None });
        let failed = match ended {
            Ok(cookies) => {
                let base = self.persistent_base_headers(id, &task.spec.headers);
                let headers = merge_cookies(&base, &cookies);
                if !cookies.is_empty() {
                    self.remove_extension_cookies(id);
                }
                let saved = self.write_in(&mut store, |tx| {
                    self.persist_headers_respecting_ephemeral(tx, id, headers.clone())
                        .map(drop)
                });
                // 继续要任务不在运行表里：先撤掉这一轮的登记，同一把锁内接着继续
                drop(flow);
                match saved.and_then(|()| self.resume_in(&mut store, id, Run::Resume, false)) {
                    Ok(_) | Err(Error::Closed | Error::Discarding(_)) => None,
                    // 开始了而状态没写进存储：这次运行已登记，由它停下时收尾
                    Err(_) if lock(&self.running).contains_key(&id) => None,
                    Err(error) => match Stop::of(&error) {
                        Stop::Failed(failure) => Some(failure),
                        Stop::Cancelled | Stop::Lapsed => None,
                    },
                }
            }
            Err(Stop::Failed(failure)) => {
                drop(flow);
                Some(failure)
            }
            Err(Stop::Cancelled | Stop::Lapsed) => {
                drop(flow);
                None
            }
        };
        if let Some(failure) = failed {
            let ending = Ending::of(Status::Failed(failure));
            let saved = self.save_in(&mut store, id, &ending);
            self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
        }
    }
}
