//! 插件账号服务与原生交互会话管理：
//! - 单插件单飞 `login`（跨插件详情页与任务舞台挂载同一活跃 `flow`、二维码串行 `poll` 与到期归零、敏感输入即用即擦）；
//! - 临时登录槽关停后转正移交（新号重命名、同号重登三步 `.bak` 崩溃安全替换）；
//! - 登录完成后两步核对恢复（账号目标匹配 + 原任务身份核对，受准备信号量与下载队列并发名额约束）；
//! - 默认账号切换与严格 5 步顺序 `logout`；
//! - `browse` 多步筛选会话、候选条目认领归属核对（仅同插件认领地址继承 `account_id`）与建任务闭环。

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hs_m3u8_core::{CancellationToken, Url};
use solen_plugin::{
    AccountMeta, AccountReason, BrowseStep, Entry as RawBrowseEntry, FlowSession, LoginStep, Op,
    PluginError, Runner, SessionScope, UiBlock, UiSubmitError, UiView,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::plugins::Claim;
use super::prepare::{Asked, Offer, Stage};
use super::{Ending, Event, Handle, Run, Shared, lock, unix_now};
use crate::plugins::{
    AccountMismatchNotice, AccountOffer, BrowseEntryItem, BrowseOutcome, PluginAccountInfo,
    PluginFlowPhase, PluginFlowSnapshot,
};
use crate::store;
use crate::{
    AccountWait, AccountWaitPrompt, AccountWaitTarget, Ask, Error, Failure, FailureKind, Status,
    TaskId,
};

/// 服务内管理全部活跃 `login` 与 `browse` 交互会话的状态表（锁排在 `store` 之后，不与其他锁嵌套）。
pub(super) struct PluginEntriesMeta<'a> {
    pub(super) plugin_id: &'a str,
    pub(super) source_name: &'a str,
    pub(super) title: Option<String>,
    pub(super) account_id: Option<&'a str>,
    pub(super) context: &'a str,
}

pub(super) struct PluginFlows {
    seq: AtomicU64,
    changes: watch::Sender<u64>,
    logins: Mutex<HashMap<String, Arc<ActiveLoginFlow>>>,
    browses: Mutex<HashMap<String, Arc<ActiveBrowseFlow>>>,
}

impl PluginFlows {
    pub(super) fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            changes: watch::Sender::new(0),
            logins: Mutex::new(HashMap::new()),
            browses: Mutex::new(HashMap::new()),
        }
    }

    fn next_flow_id(&self, prefix: char) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}{n}")
    }

    fn bump(&self) {
        self.changes
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub(super) fn active_login(&self, plugin_id: &str) -> Option<Arc<ActiveLoginFlow>> {
        let mut logins = lock(&self.logins);
        match logins.get(plugin_id) {
            Some(flow) if !flow.is_terminal() => Some(flow.clone()),
            Some(_) => {
                logins.remove(plugin_id);
                None
            }
            None => None,
        }
    }

    pub(super) fn has_active_flow(&self, plugin_id: &str) -> bool {
        if self.active_login(plugin_id).is_some() {
            return true;
        }
        lock(&self.browses)
            .values()
            .any(|b| b.plugin_id == plugin_id && !b.cancel.is_cancelled())
    }
}

pub(super) struct ActiveLoginFlow {
    plugin_id: String,
    flow_id: String,
    /// 固定记录创建该 `flow` 的最初发起入口（`true` 为插件详情页，`false` 为任务舞台）。
    from_plugin_detail: bool,
    route: crate::TaskProxy,
    runner: Arc<Runner>,
    state_tx: watch::Sender<PluginFlowSnapshot>,
    session: tokio::sync::Mutex<Option<FlowSession>>,
    poll_cancel: Mutex<Option<CancellationToken>>,
    closed: CancellationToken,
}

impl ActiveLoginFlow {
    fn is_terminal(&self) -> bool {
        self.closed.is_cancelled()
            || matches!(
                self.state_tx.borrow().phase,
                PluginFlowPhase::Failed { .. }
                    | PluginFlowPhase::LoginDone { .. }
                    | PluginFlowPhase::Cancelled { .. }
            )
    }

    fn subscribe(&self) -> watch::Receiver<PluginFlowSnapshot> {
        self.state_tx.subscribe()
    }

    fn stop_polling(&self) {
        if let Some(token) = lock(&self.poll_cancel).take() {
            token.cancel();
        }
    }
}

enum NavigationRequest {
    Poll,
    Extend,
    Media,
    Avatars { key: String, ids: Vec<String> },
}

pub(super) struct ActiveBrowseFlow {
    runner: Arc<Runner>,
    plugin_id: String,
    source_name: String,
    entry_label: String,
    flow_id: String,
    account_id: Option<String>,
    state_tx: watch::Sender<PluginFlowSnapshot>,
    session: tokio::sync::Mutex<Option<FlowSession>>,
    cancel: CancellationToken,
}

/// 从视图中提取唯一的 `qr` 块参数 `(expires_in_secs, poll_interval_ms)`。
fn extract_qr_timing(view: &UiView) -> Option<(u64, u64)> {
    view.blocks.iter().find_map(|block| match block {
        UiBlock::Qr {
            expires_in,
            poll_ms,
            ..
        } => Some((
            u64::from(*expires_in),
            (*poll_ms).max(solen_plugin::MIN_QR_POLL_MS),
        )),
        _ => None,
    })
}

/// 原地擦除提交映射表中的字符串内容并清空映射表，缩短一次性验证码与密码在内存中的驻留时间。
fn wipe_submission_values(values: &mut BTreeMap<String, serde_json::Value>) {
    for val in values.values_mut() {
        if let serde_json::Value::String(text) = val {
            let len = text.len();
            if len > 0 {
                text.replace_range(.., &"0".repeat(len));
            }
            text.clear();
        }
    }
    values.clear();
}

fn format_submit_validation_error(err: &UiSubmitError) -> String {
    err.message.clone()
}

impl Shared {
    /// 组装某个 `AccountWait` 对应的非敏感舞台引导摘要 [`AccountOffer`]。
    pub(super) fn build_account_offer(
        &self,
        wait: &AccountWait,
        mismatch: Option<AccountMismatchNotice>,
    ) -> AccountOffer {
        let lang = (*self.language.borrow()).unwrap_or_else(crate::Language::system);
        let message = wait
            .prompt
            .map_or_else(|| wait.message.clone(), |p| p.text(lang).to_owned());
        let notice = mismatch.as_ref().map(|m| m.format(lang));
        let (name, name_i18n, version, source, commit) = self.plugins.source_summary(&wait.plugin);
        AccountOffer {
            plugin: wait.plugin.clone(),
            name,
            name_i18n,
            version,
            source,
            commit,
            reason: wait.reason,
            target: wait.target.clone(),
            message,
            prompt: wait.prompt,
            notice,
            mismatch: mismatch.map(Box::new),
        }
    }

    /// 计算插件 `plugin_id` 启动握手或控制类请求（`login` / `browse` / `logout`）使用的上游代理 URL。
    ///
    /// 当应用代理为 `Proxy::System` 时，按插件首个非 `any_host` 认领规则基准主机探测系统代理，无固定主机时回退 `https://example.com/`。
    pub(super) fn plugin_proxy_url(&self, plugin_id: &str) -> Result<Option<Url>, Error> {
        let proxy = self.settings()?.proxy;
        let probe_url = self.plugins.probe_url_for_proxy(plugin_id);
        super::resolve::proxy_url_for(&proxy, &probe_url)
            .map_err(|err| Error::InvalidInput(err.to_string()))
    }

    /// 打开或挂载插件 `plugin_id` 的单飞原生 `login` 会话。
    pub(super) fn open_plugin_login(
        self: &Arc<Self>,
        plugin_id: &str,
        from_plugin_detail: bool,
        route: crate::TaskProxy,
    ) -> Result<watch::Receiver<PluginFlowSnapshot>, Error> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let runner = self
            .plugins
            .runner(plugin_id)
            .ok_or_else(|| Error::InvalidInput(self.plugins.unavailable_reason(plugin_id)))?;
        if !runner.plugin().manifest.ops.contains(&Op::Login) {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未声明原生登录能力"
            )));
        }
        super::resolve::check_route(&runner, route.0.is_some())
            .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let setting = route.effective(self.settings()?.proxy);
        let proxy_url =
            super::resolve::proxy_url_for(&setting, &self.plugins.probe_url_for_proxy(plugin_id))
                .map_err(|e| Error::InvalidInput(e.to_string()))?;
        let (plugin_name, plugin_name_i18n, plugin_version, plugin_source, plugin_commit) =
            self.plugins.source_summary(plugin_id);

        let flow = {
            // 代理读取可能阻塞。解析后再持存储锁核对，保证会话注册与切换代理串行。
            let mut store = lock(&self.store);
            if route.0.is_none() && store::settings(&store.transaction()?)?.proxy != setting {
                return Err(Error::InvalidInput("代理设置已更改，请重新登录".to_owned()));
            }
            let mut logins = lock(&self.plugin_flows.logins);
            if let Some(existing) = logins.get(plugin_id)
                && !existing.is_terminal()
            {
                if existing.route != route {
                    return Err(Error::InvalidInput(
                        "该插件正通过其他代理登录，请先完成或取消登录".to_owned(),
                    ));
                }
                return Ok(existing.subscribe());
            }
            let flow_id = self.plugin_flows.next_flow_id('l');
            let initial = PluginFlowSnapshot {
                plugin_id: plugin_id.to_owned(),
                plugin_name,
                plugin_name_i18n,
                plugin_version,
                plugin_source,
                plugin_commit,
                account_label: None,
                flow_id: flow_id.clone(),
                phase: PluginFlowPhase::Opening,
            };
            let (state_tx, _) = watch::channel(initial);
            let flow = Arc::new(ActiveLoginFlow {
                plugin_id: plugin_id.to_owned(),
                flow_id,
                from_plugin_detail,
                route,
                runner: runner.clone(),
                state_tx,
                session: tokio::sync::Mutex::new(None),
                poll_cancel: Mutex::new(None),
                closed: CancellationToken::new(),
            });
            logins.insert(plugin_id.to_owned(), flow.clone());
            flow
        };
        let rx = flow.subscribe();
        self.plugin_flows.bump();

        let shared = self.clone();
        self.runtime.spawn(async move {
            let mut session_guard = flow.session.lock().await;
            if flow.closed.is_cancelled() {
                return;
            }
            if let Err(err) = shared.plugins.ensure_runtimes().await {
                shared.fail_login_flow(&flow, err).await;
                return;
            }
            if flow.closed.is_cancelled() {
                return;
            }
            let opened = flow
                .runner
                .open_login(&flow.flow_id, proxy_url.as_ref(), &flow.closed)
                .await;
            if flow.closed.is_cancelled() {
                if let Ok((sess, _)) = opened {
                    let _ = sess.cancel().await;
                }
                shared
                    .plugins
                    .home()
                    .discard_ephemeral_login(&flow.plugin_id, &flow.flow_id)
                    .await;
                return;
            }
            match opened {
                Ok((sess, step)) => {
                    *session_guard = Some(sess);
                    drop(session_guard);
                    shared.apply_login_step(&flow, step).await;
                }
                Err(err) => {
                    drop(session_guard);
                    shared.fail_login_flow(&flow, err).await;
                }
            }
        });

        Ok(rx)
    }

    async fn apply_login_step(self: &Arc<Self>, flow: &Arc<ActiveLoginFlow>, step: LoginStep) {
        if flow.closed.is_cancelled() {
            return;
        }
        match step {
            LoginStep::View(view) => {
                flow.stop_polling();
                let qr_timing = extract_qr_timing(&view);
                let qr_expires_at =
                    qr_timing.map(|(secs, _)| Instant::now() + Duration::from_secs(secs));
                flow.state_tx.send_modify(|snap| {
                    snap.phase = PluginFlowPhase::Showing {
                        view: view.clone(),
                        busy_action: None,
                        qr_expires_at,
                        qr_expired: false,
                        inline_error: None,
                        group_error: None,
                        navigation_error: None,
                        media_loading: false,
                        media_error: None,
                        avatar_loading: false,
                        avatar_error: None,
                    };
                });
                self.plugin_flows.bump();
                if let Some((expires_secs, poll_ms)) = qr_timing {
                    self.spawn_login_qr_watcher(flow.clone(), view.rev, expires_secs, poll_ms);
                }
            }
            LoginStep::Pending => {}
            LoginStep::Account(account) => {
                flow.stop_polling();
                if let Ok(mut guard) = flow.session.try_lock() {
                    *guard = None;
                }
                match self
                    .finalize_login_account(
                        &flow.plugin_id,
                        &flow.flow_id,
                        &flow.runner,
                        account,
                        flow.from_plugin_detail,
                    )
                    .await
                {
                    Ok((account, resumed_tasks)) => {
                        self.remove_login_flow(&flow.plugin_id, &flow.flow_id);
                        flow.state_tx.send_modify(|snap| {
                            snap.phase = PluginFlowPhase::LoginDone {
                                account,
                                resumed_tasks,
                            };
                        });
                        self.plugin_flows.bump();
                    }
                    Err(err) => {
                        self.remove_login_flow(&flow.plugin_id, &flow.flow_id);
                        flow.state_tx.send_modify(|snap| {
                            snap.phase = PluginFlowPhase::Failed {
                                message: err.to_string(),
                                timed_out: false,
                                account_required: false,
                            };
                        });
                        self.plugin_flows.bump();
                    }
                }
            }
        }
    }

    fn spawn_login_qr_watcher(
        self: &Arc<Self>,
        flow: Arc<ActiveLoginFlow>,
        expected_rev: u32,
        expires_secs: u64,
        poll_ms: u64,
    ) {
        let poll_token = CancellationToken::new();
        if let Some(prev) = lock(&flow.poll_cancel).replace(poll_token.clone()) {
            prev.cancel();
        }
        let shared = self.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(expires_secs);
        self.runtime.spawn(async move {
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let wait = Duration::from_millis(poll_ms).min(deadline - now);
                tokio::select! {
                    () = poll_token.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                if tokio::time::Instant::now() >= deadline || poll_token.is_cancelled() {
                    break;
                }
                let mut session_guard = flow.session.lock().await;
                if poll_token.is_cancelled() || flow.closed.is_cancelled() {
                    return;
                }
                let still_same_rev = match &flow.state_tx.borrow().phase {
                    PluginFlowPhase::Showing {
                        view,
                        busy_action: None,
                        qr_expired: false,
                        ..
                    } => view.rev == expected_rev,
                    _ => false,
                };
                if !still_same_rev {
                    return;
                }
                let Some(sess) = session_guard.as_mut() else {
                    return;
                };
                // 切换登录方式和二维码到期只停止后续轮询。已写入的请求必须收完响应，
                // 以便下一次提交使用同一连接。只有关闭整个会话才终止请求。
                let polled = sess.poll_login(&flow.closed).await;
                match polled {
                    Ok(LoginStep::Pending) => {
                        drop(session_guard);
                    }
                    Ok(step) => {
                        if matches!(step, LoginStep::Account(_)) {
                            *session_guard = None;
                        }
                        drop(session_guard);
                        shared.apply_login_step(&flow, step).await;
                        return;
                    }
                    Err(PluginError::Cancelled) if poll_token.is_cancelled() => return,
                    Err(err) => {
                        *session_guard = None;
                        drop(session_guard);
                        shared.fail_login_flow(&flow, err).await;
                        return;
                    }
                }
            }

            if poll_token.is_cancelled() || flow.closed.is_cancelled() {
                return;
            }
            let mut marked = false;
            flow.state_tx.send_modify(|snap| {
                if let PluginFlowPhase::Showing {
                    view,
                    qr_expired,
                    busy_action: None,
                    ..
                } = &mut snap.phase
                    && view.rev == expected_rev
                    && !*qr_expired
                {
                    *qr_expired = true;
                    marked = true;
                }
            });
            if marked {
                shared.plugin_flows.bump();
            }
        });
    }

    async fn fail_login_flow(&self, flow: &Arc<ActiveLoginFlow>, err: PluginError) {
        flow.stop_polling();
        self.remove_login_flow(&flow.plugin_id, &flow.flow_id);
        self.plugins
            .home()
            .discard_ephemeral_login(&flow.plugin_id, &flow.flow_id)
            .await;
        if flow.closed.is_cancelled() {
            return;
        }
        if let PluginError::Broken(reason) = &err {
            self.plugin_broken(&flow.plugin_id, &flow.runner, reason.clone());
        }
        let timed_out = matches!(err, PluginError::TimedOut(_));
        let message = err.to_string();
        flow.state_tx.send_modify(|snap| {
            snap.phase = PluginFlowPhase::Failed {
                message,
                timed_out,
                account_required: false,
            };
        });
        self.plugin_flows.bump();
    }

    fn remove_login_flow(&self, plugin_id: &str, flow_id: &str) {
        let mut logins = lock(&self.plugin_flows.logins);
        if logins
            .get(plugin_id)
            .is_some_and(|existing| existing.flow_id == flow_id)
        {
            logins.remove(plugin_id);
        }
    }

    // 校验版本、输入并登记动作必须共用一次写锁，等待在途请求期间仍禁止重复提交。
    fn prepare_flow_submission(
        &self,
        state: &watch::Sender<PluginFlowSnapshot>,
        expected_rev: u32,
        action: &str,
        mut values: BTreeMap<String, serde_json::Value>,
    ) -> Result<BTreeMap<String, serde_json::Value>, Error> {
        let mut prepared = Err(Error::InvalidInput("插件页面尚未就绪".to_owned()));
        if state.send_if_modified(|snap| {
            let PluginFlowPhase::Showing {
                view,
                busy_action,
                inline_error,
                ..
            } = &mut snap.phase
            else {
                return false;
            };
            if view.rev != expected_rev {
                prepared = Err(Error::InvalidInput("插件页面已更新，请重新选择".to_owned()));
                return false;
            }
            if busy_action.is_some() {
                prepared = Err(Error::InvalidInput("正在提交上一步操作，请稍候".to_owned()));
                return false;
            }
            prepared = match view.prepare_submission(action, &values) {
                Ok(values) => {
                    *busy_action = Some(action.to_owned());
                    *inline_error = None;
                    Ok(values)
                }
                Err(err) => {
                    let hint = format_submit_validation_error(&err);
                    *inline_error = Some(hint.clone());
                    Err(Error::InvalidInput(hint))
                }
            };
            true
        }) {
            self.plugin_flows.bump();
        }
        wipe_submission_values(&mut values);
        prepared
    }

    /// 提交插件 `login` 当前视图的一个动作（敏感字段在构造请求后立即擦除）。
    pub(super) fn submit_plugin_login(
        self: &Arc<Self>,
        plugin_id: &str,
        flow_id: &str,
        rev: u32,
        action_id: &str,
        mut values: BTreeMap<String, serde_json::Value>,
    ) -> JoinHandle<Result<(), Error>> {
        let flow = lock(&self.plugin_flows.logins)
            .get(plugin_id)
            .filter(|f| f.flow_id == flow_id && !f.is_terminal())
            .cloned();
        let action = action_id.to_owned();
        let shared = self.clone();
        self.runtime.spawn(async move {
            let Some(flow) = flow else {
                wipe_submission_values(&mut values);
                return Err(Error::InvalidInput("登录会话已结束，请重新打开".to_owned()));
            };
            let mut prepared_to_send =
                shared.prepare_flow_submission(&flow.state_tx, rev, &action, values)?;
            let mut session_guard = flow.session.lock().await;
            if flow.closed.is_cancelled() {
                wipe_submission_values(&mut prepared_to_send);
                return Ok(());
            }
            let Some(sess) = session_guard.as_mut() else {
                wipe_submission_values(&mut prepared_to_send);
                return Err(Error::InvalidInput("登录会话已关闭".to_owned()));
            };
            if sess.current_rev() != rev {
                wipe_submission_values(&mut prepared_to_send);
                return Err(Error::InvalidInput("登录页面已更新，请重新选择".to_owned()));
            }
            flow.stop_polling();
            let submitted = sess
                .submit_login(&action, &prepared_to_send, &flow.closed)
                .await;
            wipe_submission_values(&mut prepared_to_send);
            if flow.closed.is_cancelled() {
                return Ok(());
            }
            match submitted {
                Ok(step) => {
                    if matches!(step, LoginStep::Account(_)) {
                        *session_guard = None;
                    }
                    drop(session_guard);
                    shared.apply_login_step(&flow, step).await;
                    Ok(())
                }
                Err(err) => {
                    *session_guard = None;
                    drop(session_guard);
                    let msg = err.to_string();
                    shared.fail_login_flow(&flow, err).await;
                    Err(Error::InvalidInput(msg))
                }
            }
        })
    }

    /// 持存储锁调用。无状态登录的出口在握手时确定，不能交给切换代理后新打开的任务。
    pub(super) fn cancel_inherited_logins(self: &Arc<Self>) {
        let inherited: Vec<_> = lock(&self.plugin_flows.logins)
            .values()
            .filter(|flow| flow.route.0.is_none() && !flow.runner.is_multiplex())
            .map(|flow| (flow.plugin_id.clone(), flow.flow_id.clone()))
            .collect();
        for (plugin, flow) in inherited {
            drop(self.cancel_plugin_login(&plugin, Some(&flow)));
        }
    }

    /// 幂等取消插件 `login` 会话：立即关闭本地视图、擦除二维码与轮询并异步释放子进程会话与临时目录。
    pub(super) fn cancel_plugin_login(
        self: &Arc<Self>,
        plugin_id: &str,
        flow_id: Option<&str>,
    ) -> JoinHandle<()> {
        let flow = {
            let mut logins = lock(&self.plugin_flows.logins);
            let matched = logins
                .get(plugin_id)
                .is_some_and(|f| flow_id.is_none_or(|wanted| f.flow_id == wanted));
            if matched {
                logins.remove(plugin_id)
            } else {
                None
            }
        };
        if let Some(flow) = &flow {
            flow.closed.cancel();
            flow.stop_polling();
        }
        let shared = self.clone();
        self.runtime.spawn(async move {
            let Some(flow) = flow else {
                return;
            };
            flow.state_tx.send_modify(|snap| {
                snap.phase = PluginFlowPhase::Cancelled { timed_out: false };
            });
            shared.plugin_flows.bump();

            let sess = flow.session.lock().await.take();
            let mut timed_out = false;
            if let Some(sess) = sess
                && let Err(PluginError::TimedOut(_)) = sess.cancel().await
            {
                timed_out = true;
            }
            shared
                .plugins
                .home()
                .discard_ephemeral_login(&flow.plugin_id, &flow.flow_id)
                .await;
            if timed_out {
                flow.state_tx.send_modify(|snap| {
                    snap.phase = PluginFlowPhase::Cancelled { timed_out: true };
                });
                shared.plugin_flows.bump();
            }
        })
    }

    /// 完成临时槽目录移交、落盘 `plugin_account` 元数据并按两步核对规则唤醒等待该插件授权的任务。
    async fn finalize_login_account(
        self: &Arc<Self>,
        plugin_id: &str,
        flow_id: &str,
        runner: &Arc<Runner>,
        account: AccountMeta,
        from_plugin_detail: bool,
    ) -> Result<(AccountMeta, usize), Error> {
        let account_already_exists = {
            let mut store = lock(&self.store);
            let tx = store.transaction()?;
            store::plugin_accounts(&tx, plugin_id)?
                .into_iter()
                .any(|item| item.account_id == account.id)
        };

        // 同账号重登：先协作停止正在使用旧会话运行的下载并关停旧账号进程，确保排他文件锁释放后再做三步 .bak 替换；
        // 记录本次临时暂停的在途任务，以便目录替换完成后一并自动恢复。
        let (relogin_paused_pending, relogin_paused_web) = if account_already_exists {
            let paused = self
                .pause_running_tasks_for_account(plugin_id, &account.id, false)
                .await;
            if runner.is_multiplex() && runner.session_scope() == SessionScope::Account {
                runner.shutdown_account_slot(&account.id).await;
            }
            paused
        } else {
            (Vec::new(), Vec::new())
        };

        if runner.is_multiplex() && runner.session_scope() == SessionScope::Account {
            self.plugins
                .home()
                .commit_ephemeral_account(plugin_id, flow_id, &account.id)
                .await?;
        }

        let (mut matched_pending, mut matched_web) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let plugin_usable = self.plugins.runner(plugin_id).is_some();
            let now = unix_now();
            let (pending_ids, web_ids, updated_tasks, mismatched_notices) =
                self.write_in(&mut store, |tx| {
                    if store::plugins(tx)?.iter().all(|row| row.id != plugin_id) {
                        return Err(Error::PluginNotFound(plugin_id.to_owned()));
                    }
                    store::upsert_plugin_account(tx, plugin_id, &account, from_plugin_detail, now)?;
                    let mut pending_ids = Vec::new();
                    let mut web_ids = Vec::new();
                    let mut updated_tasks = Vec::new();
                    let mut mismatched = Vec::new();
                    if plugin_usable {
                        for id in store::waiting_for(tx, Ask::AccountRequired)? {
                            let Some(task) = store::get(tx, id)? else {
                                continue;
                            };
                            let Some(wait) = &task.account_wait else {
                                continue;
                            };
                            if wait.plugin != plugin_id {
                                continue;
                            }
                            if wait.target.matches(&account.id) {
                                store::set_task_plugin_account(tx, id, Some(&account.id))?;
                                if let Some(after) = store::get(tx, id)? {
                                    if after.spec.pending().is_some() {
                                        pending_ids.push(id);
                                    } else if after.spec.web().is_some() {
                                        web_ids.push(id);
                                    }
                                    updated_tasks.push(after);
                                }
                            } else {
                                let mismatch = match &wait.target {
                                    AccountWaitTarget::Specific(expected) => {
                                        AccountMismatchNotice::BoundToSpecific {
                                            logged_in_name: account.name.clone(),
                                            expected_id: expected.clone(),
                                        }
                                    }
                                    AccountWaitTarget::OtherAccount(_) => {
                                        AccountMismatchNotice::AccountForbidden {
                                            logged_in_name: account.name.clone(),
                                        }
                                    }
                                    AccountWaitTarget::AnyAccount => {
                                        unreachable!("AnyAccount 恒匹配")
                                    }
                                };
                                mismatched.push((id, wait.clone(), mismatch));
                            }
                        }
                    }
                    Ok((pending_ids, web_ids, updated_tasks, mismatched))
                })?;

            if !pending_ids.is_empty() {
                let mut owners = lock(&self.pending_account_owners);
                for &id in &pending_ids {
                    owners.insert(id, plugin_id.to_owned());
                }
            }

            for task in updated_tasks {
                self.events.send(Event::Changed {
                    task: Box::new(task),
                });
            }
            for (id, wait, mismatch) in mismatched_notices {
                let offer = Offer::AccountRequired(self.build_account_offer(&wait, Some(mismatch)));
                lock(&self.offers).insert(id, Asked::account_required(offer.clone(), wait));
                self.events.send(Event::Stage {
                    id,
                    stage: Some(Box::new(Stage::Asking(offer))),
                });
            }
            (pending_ids, web_ids)
        };

        for tid in relogin_paused_pending {
            if !matched_pending.contains(&tid) {
                matched_pending.push(tid);
            }
        }
        for tid in relogin_paused_web {
            if !matched_web.contains(&tid) {
                matched_web.push(tid);
            }
        }

        self.plugin_changed(plugin_id);
        self.refresh_plugin_preview_batches(plugin_id, Some(&account.id), true);

        let resumed_count = matched_pending.len() + matched_web.len();
        // 已定稿 Web 任务直接走下载队列并发名额调度（超出 max_concurrent 自动进入 Queued）
        for id in matched_web {
            let _ = self.resume(id, Run::Resume, false);
        }
        // 未定稿 Pending 任务直接切入准备流程，在解析前统一共用 Shared.prepare_permits（容量 8）限流防洪泛
        for id in matched_pending {
            let _ = self.resume(id, Run::Resume, false);
        }

        Ok((account, resumed_count))
    }

    /// 停止正在使用 `(plugin_id, account_id)` 运行或排队的任务；`into_account_required` 为真时（如退登）将它们置为
    /// `Waiting(Ask::AccountRequired, Specific(account_id))`，否则置为 `Paused` 并返回被临时暂停的 `(pending_ids, web_ids)`。
    async fn pause_running_tasks_for_account(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: &str,
        into_account_required: bool,
    ) -> (Vec<TaskId>, Vec<TaskId>) {
        let logout_wait_and_offer = into_account_required.then(|| {
            let wait = AccountWait {
                plugin: plugin_id.to_owned(),
                reason: AccountReason::Expired,
                target: AccountWaitTarget::Specific(account_id.to_owned()),
                message: String::new(),
                prompt: Some(AccountWaitPrompt::BoundAccountLoggedOut),
            };
            let offer = Offer::AccountRequired(self.build_account_offer(&wait, None));
            (wait, offer)
        });

        let (wait_stopped, mut paused_pending, mut paused_web) = {
            let mut store = lock(&self.store);
            let tasks = match self.tasks_in(&mut store) {
                Ok(t) => t,
                Err(_) => return (Vec::new(), Vec::new()),
            };
            let mut wait_stopped = Vec::new();
            let mut immediate_to_park = Vec::new();
            let mut immediate_to_pause = Vec::new();
            {
                let running = lock(&self.running);
                let discarding = lock(&self.discarding);
                for task in tasks {
                    if task.plugin_account.as_deref() != Some(account_id) {
                        continue;
                    }
                    let is_pending = task.spec.pending().is_some();
                    let belongs = match &task.spec.kind {
                        crate::Kind::Web(web) => web.plugin == plugin_id,
                        crate::Kind::Pending(_) => {
                            self.plugins
                                .claims()
                                .matching_plugins_sync(&task.spec.url)
                                .0
                                .iter()
                                .any(|p| p == plugin_id)
                                || running
                                    .get(&task.id)
                                    .and_then(|r| r.step.as_ref())
                                    .is_some_and(|step| {
                                        matches!(
                                            step,
                                            super::Step::Resolving { plugin }
                                                | super::Step::Installing { plugin, .. }
                                                if plugin == plugin_id
                                        )
                                    })
                        }
                        _ => false,
                    };
                    if !belongs {
                        continue;
                    }
                    if let Some(run_entry) = running.get(&task.id) {
                        run_entry.control.cancel();
                        wait_stopped.push((task.id, is_pending, run_entry.stopped.clone()));
                    } else if !discarding.contains(&task.id) && task.status == Status::Queued {
                        if into_account_required {
                            immediate_to_park.push(task.id);
                        } else {
                            immediate_to_pause.push((task.id, is_pending));
                        }
                    }
                }
            }

            // 在释放 store 锁等待 running 任务停止前，原子将同账号 Queued 任务移出队列，防止在跑任务退出调用 drain_queue() 时将其唤醒
            if let Some((wait, offer)) = &logout_wait_and_offer {
                for tid in immediate_to_park {
                    let mut ending = Ending::of(Status::Waiting(Ask::AccountRequired));
                    ending.account_wait = Some(wait.clone());
                    let saved = self.save_in(&mut store, tid, &ending);
                    lock(&self.offers)
                        .insert(tid, Asked::account_required(offer.clone(), wait.clone()));
                    self.announce_in(
                        &mut store,
                        tid,
                        ending,
                        Some(offer.clone()),
                        Vec::new(),
                        saved,
                    );
                }
            }
            let mut init_pending = Vec::new();
            let mut init_web = Vec::new();
            for (tid, is_pending) in immediate_to_pause {
                let ending = Ending::of(Status::Paused);
                let saved = self.save_in(&mut store, tid, &ending);
                self.announce_in(&mut store, tid, ending, None, Vec::new(), saved);
                if is_pending {
                    init_pending.push(tid);
                } else {
                    init_web.push(tid);
                }
            }
            (wait_stopped, init_pending, init_web)
        };

        for (_, _, mut stopped) in wait_stopped.iter().cloned() {
            let _ = stopped.wait_for(|done| *done).await;
        }
        for (tid, _, _) in &wait_stopped {
            self.plugins
                .home()
                .slot_gates()
                .wait_task_settled(plugin_id, tid.0)
                .await;
        }

        if let Some((wait, offer)) = logout_wait_and_offer {
            if !wait_stopped.is_empty() {
                let mut store = lock(&self.store);
                for (tid, _, _) in wait_stopped {
                    if lock(&self.running).contains_key(&tid)
                        || lock(&self.discarding).contains(&tid)
                    {
                        continue;
                    }
                    if let Ok(current) = self.task_in(&mut store, tid)
                        && matches!(current.status, Status::Paused | Status::Queued)
                    {
                        let mut ending = Ending::of(Status::Waiting(Ask::AccountRequired));
                        ending.account_wait = Some(wait.clone());
                        let saved = self.save_in(&mut store, tid, &ending);
                        lock(&self.offers)
                            .insert(tid, Asked::account_required(offer.clone(), wait.clone()));
                        self.announce_in(
                            &mut store,
                            tid,
                            ending,
                            Some(offer.clone()),
                            Vec::new(),
                            saved,
                        );
                    }
                }
            }
            return (Vec::new(), Vec::new());
        }

        let mut store = lock(&self.store);
        for (tid, is_pending, _) in wait_stopped {
            if let Ok(current) = self.task_in(&mut store, tid)
                && current.status == Status::Paused
            {
                if is_pending {
                    paused_pending.push(tid);
                } else {
                    paused_web.push(tid);
                }
            }
        }
        (paused_pending, paused_web)
    }

    /// 统计此刻正在使用 `(plugin_id, account_id)` 运行或排队的未完成任务个数（供界面退登确认框展示）。
    pub(super) fn active_tasks_using_account(
        &self,
        plugin_id: &str,
        account_id: &str,
    ) -> Result<usize, Error> {
        let mut store = lock(&self.store);
        let tasks = self.tasks_in(&mut store)?;
        let running = lock(&self.running);
        let mut count = 0;
        for task in tasks {
            if task.plugin_account.as_deref() != Some(account_id) {
                continue;
            }
            let is_active = running.contains_key(&task.id)
                || matches!(
                    task.status,
                    Status::Running | Status::Preparing | Status::Queued
                );
            if !is_active {
                continue;
            }
            let belongs = match &task.spec.kind {
                crate::Kind::Web(web) => web.plugin == plugin_id,
                crate::Kind::Pending(_) => self
                    .plugins
                    .claims()
                    .matching_plugins_sync(&task.spec.url)
                    .0
                    .iter()
                    .any(|p| p == plugin_id),
                _ => false,
            };
            if belongs {
                count += 1;
            }
        }
        Ok(count)
    }

    fn account_signing_out(&self, plugin_id: &str, account_id: &str) -> bool {
        lock(&self.logging_out_accounts)
            .iter()
            .any(|(plugin, account)| plugin == plugin_id && account == account_id)
    }

    fn account_signing_out_error(&self) -> Error {
        let message = match (*self.language.borrow()).unwrap_or_else(crate::Language::system) {
            crate::Language::Hans => "此账号正在退出登录，请稍候。",
            crate::Language::Hant => "此帳號正在登出，請稍候。",
            crate::Language::English => "This account is signing out. Please wait.",
        };
        Error::InvalidInput(message.to_owned())
    }

    /// 严格按 5 步生命周期顺序执行账号退登（撤销）。
    async fn logout_plugin_account(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: &str,
    ) -> Result<(), Error> {
        // 浏览在存储锁内核对退出标记并注册。拿到锁后，先前获准的会话已全部可见。
        let remaining_other_accounts = {
            let mut store = lock(&self.store);
            let tx = store.transaction()?;
            let accounts = store::plugin_accounts(&tx, plugin_id)?;
            if !accounts.iter().any(|a| a.account_id == account_id) {
                return Err(Error::InvalidInput(format!(
                    "插件 {plugin_id} 没有已登录账号 {account_id}"
                )));
            }
            accounts.len().saturating_sub(1)
        };

        // 第 1 步：使绑定该账号的活跃 browse flow 立即失效、取消并等待所有在途预览探测退出（防止删目录与删表窗口复活孤儿账号目录），
        // 并将正在使用该账号运行的任务停在 account_required(Specific)
        self.invalidate_browse_flows(plugin_id, Some(account_id))
            .await;
        self.cancel_and_wait_all_preview_probers().await;
        self.pause_running_tasks_for_account(plugin_id, account_id, true)
            .await;

        // 第 2 & 3 步：尽最大努力 5s `op: "logout"`，随后 3s `shutdown` + 5s `STOP_WAIT` 关停子进程释放文件锁
        let runner = self.plugins.runner(plugin_id);
        let proxy_url = self.plugin_proxy_url(plugin_id).ok().flatten();
        if let Some(ref runner) = runner {
            let has_logout = runner.plugin().manifest.ops.contains(&Op::Logout);
            let acct_dir_exists =
                if runner.is_multiplex() && runner.session_scope() == SessionScope::Account {
                    let key = solen_plugin::account_dir_key(account_id);
                    self.plugins
                        .home()
                        .data_dir(plugin_id)
                        .join("accounts")
                        .join(key)
                        .is_dir()
                } else {
                    self.plugins.home().data_dir(plugin_id).is_dir()
                };
            if has_logout && acct_dir_exists && self.plugins.ensure_runtimes().await.is_ok() {
                let _best_effort = runner
                    .logout(
                        Some(account_id),
                        proxy_url.as_ref(),
                        &CancellationToken::new(),
                    )
                    .await;
            }
            if runner.is_multiplex() && runner.session_scope() == SessionScope::Account {
                runner.shutdown_account_slot(account_id).await;
            } else if !runner.is_multiplex() {
                runner.drain_idle_stateless().await;
            }
        }

        // 第 4 步：确认子进程完全退出后，整目录删除该账号的本地会话与缓存目录；
        // 对非 account 作用域插件退登最后一个账号时，仅在无活跃交互 flow 且成功获取跨代际独占写锁（零存活子进程）时清理共享目录。
        let is_account_scoped = runner
            .as_ref()
            .is_some_and(|r| r.is_multiplex() && r.session_scope() == SessionScope::Account);
        if is_account_scoped || runner.is_none() {
            self.plugins
                .home()
                .remove_account_dirs(plugin_id, account_id)
                .await;
        }
        if !is_account_scoped
            && remaining_other_accounts == 0
            && !self.plugin_flows.has_active_flow(plugin_id)
        {
            if let Some(ref runner) = runner {
                let _ = runner.purge_shared_dirs_if_idle().await;
            } else if let Some(write_guard) = self
                .plugins
                .home()
                .slot_gates()
                .try_acquire_shared_dir_write(plugin_id)
            {
                let data_dir = self.plugins.home().data_dir(plugin_id);
                let cache_dir = self.plugins.home().cache_dir(plugin_id);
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
            }
        }

        // 第 5 步：统计宿主私有 verified/ 中已通过核验的完整轨字节，在同一 SQLite 事务内删除 plugin_account、
        // 清零未核验进度、顺位提升下一个默认账号并广播变更
        let verified_bytes = self
            .verified_bytes_for_account_tasks(plugin_id, account_id)
            .await;
        let mut store = lock(&self.store);
        let updated = self.write_in(&mut store, |tx| {
            store::logout_plugin_account(tx, plugin_id, account_id, &verified_bytes)
        })?;
        for task in updated {
            self.events.send(Event::Changed {
                task: Box::new(task),
            });
        }
        Ok(())
    }

    async fn verified_bytes_for_account_tasks(
        &self,
        plugin_id: &str,
        account_id: &str,
    ) -> HashMap<TaskId, u64> {
        let candidates: Vec<(TaskId, crate::WebSpec)> = {
            let mut store = lock(&self.store);
            let Ok(tasks) = self.tasks_in(&mut store) else {
                return HashMap::new();
            };
            tasks
                .into_iter()
                .filter(|t| {
                    t.plugin_account.as_deref() == Some(account_id)
                        && !matches!(t.status, Status::Done | Status::DiscardUnfinished)
                })
                .filter_map(|t| {
                    let web = t.spec.web()?.clone();
                    (web.plugin == plugin_id).then_some((t.id, web))
                })
                .collect()
        };
        let mut out = HashMap::new();
        for (tid, spec) in candidates {
            let dir = self.plugins.home().verified_task_dir(plugin_id, tid.0);
            let bytes = super::web_task::verified_task_bytes(&spec, &dir).await;
            if bytes > 0 {
                out.insert(tid, bytes);
            }
        }
        out
    }

    async fn invalidate_browse_flows(&self, plugin_id: &str, only_account: Option<&str>) {
        let removed: Vec<Arc<ActiveBrowseFlow>> = {
            let mut browses = lock(&self.plugin_flows.browses);
            let keys: Vec<String> = browses
                .iter()
                .filter(|(_, flow)| {
                    flow.plugin_id == plugin_id
                        && only_account.is_none_or(|acc| flow.account_id.as_deref() == Some(acc))
                })
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| browses.remove(&k))
                .collect()
        };
        for flow in removed {
            flow.cancel.cancel();
            flow.state_tx.send_modify(|snap| {
                snap.phase = PluginFlowPhase::Cancelled { timed_out: false };
            });
            self.plugin_flows.bump();
            if let Some(sess) = flow.session.lock().await.take() {
                let _ = sess.cancel().await;
            }
        }
    }

    /// 已装插件版本更新或回退切入新版 `Runner` 后的旧代清理（6.1 / 8.1.3）：
    /// 1. 立即使该插件关联的所有活跃 `login` / `browse` 交互 `flow` 失效；
    /// 2. 对 `multiplex` 插件，协作暂停仍跑在旧代进程上的解析/下载任务（不中断 `Step::Installing`），
    ///    调用 `old_runner.stop_workers()` 彻底退出并释放排他文件锁与跨代际槽锁，随后在新版 `Runner` 上自动恢复刚刚暂停的任务；
    /// 3. 对 `stateless` 插件，保持无状态在途请求自然完成，仅回收空闲池。
    pub(super) async fn retire_replaced_version_runner(
        self: &Arc<Self>,
        plugin_id: &str,
        old_runner: Option<Arc<Runner>>,
    ) {
        let Some(old) = old_runner else {
            return;
        };
        let login_task = self.cancel_plugin_login(plugin_id, None);
        self.invalidate_browse_flows(plugin_id, None).await;
        let _ = login_task.await;

        if !old.is_multiplex() {
            old.retire_idle_workers().await;
            return;
        }

        let to_wait: Vec<(TaskId, watch::Receiver<bool>)> = {
            let mut store = lock(&self.store);
            let tasks = self.tasks_in(&mut store).unwrap_or_default();
            let running = lock(&self.running);
            let mut list = Vec::new();
            for task in tasks {
                let uses_old_worker = match &task.spec.kind {
                    crate::Kind::Web(web) => web.plugin == plugin_id,
                    crate::Kind::Pending(_) => running
                        .get(&task.id)
                        .and_then(|r| r.step.as_ref())
                        .is_some_and(|step| {
                            matches!(step, super::Step::Resolving { plugin } if plugin == plugin_id)
                        }),
                    _ => false,
                };
                if uses_old_worker && let Some(entry) = running.get(&task.id) {
                    entry.control.cancel();
                    list.push((task.id, entry.stopped.clone()));
                }
            }
            list
        };
        for (_, mut rx) in to_wait.iter().cloned() {
            let _ = rx.wait_for(|done| *done).await;
        }
        old.stop_workers().await;

        for (tid, _) in to_wait {
            if self.closed.load(Ordering::Relaxed) {
                break;
            }
            if self.task(tid).is_ok_and(|t| t.status == Status::Paused) {
                let _ = self.resume(tid, Run::Resume, false);
            }
        }
    }

    /// 插件停用或卸载时：取消该插件关联的全部活跃 `login` / `browse` `flow`、在途预览探测与正在运行的任务并等待其收尾。
    pub(super) async fn stop_plugin_activity(self: &Arc<Self>, plugin_id: &str) {
        let login_task = self.cancel_plugin_login(plugin_id, None);
        self.invalidate_browse_flows(plugin_id, None).await;
        self.cancel_and_wait_all_preview_probers().await;
        let _ = login_task.await;

        let to_wait: Vec<watch::Receiver<bool>> = {
            let mut store = lock(&self.store);
            let tasks = self.tasks_in(&mut store).unwrap_or_default();
            let running = lock(&self.running);
            let mut receivers = Vec::new();
            for task in tasks {
                let uses_plugin = match &task.spec.kind {
                    crate::Kind::Web(web) => web.plugin == plugin_id,
                    crate::Kind::Pending(_) => running
                        .get(&task.id)
                        .and_then(|r| r.step.as_ref())
                        .is_some_and(|step| {
                            matches!(
                                step,
                                super::Step::Resolving { plugin }
                                    | super::Step::Installing { plugin, .. }
                                    if plugin == plugin_id
                            )
                        }),
                    _ => false,
                };
                if uses_plugin && let Some(entry) = running.get(&task.id) {
                    entry.control.cancel();
                    receivers.push(entry.stopped.clone());
                }
            }
            receivers
        };
        for mut rx in to_wait {
            let _ = rx.wait_for(|done| *done).await;
        }
    }

    /// 服务关闭时立即中止所有活跃的交互 `flow`。
    pub(super) async fn cancel_all_plugin_flows(self: &Arc<Self>) {
        let login_ids: Vec<String> = lock(&self.plugin_flows.logins).keys().cloned().collect();
        let mut tasks = Vec::new();
        for pid in login_ids {
            tasks.push(self.cancel_plugin_login(&pid, None));
        }
        let browse_flows: Vec<Arc<ActiveBrowseFlow>> = lock(&self.plugin_flows.browses)
            .drain()
            .map(|(_, f)| f)
            .collect();
        for flow in browse_flows {
            flow.cancel.cancel();
            if let Some(sess) = flow.session.lock().await.take() {
                let _ = sess.cancel().await;
            }
        }
        for t in tasks {
            let _ = t.await;
        }
    }

    /// 打开插件 `plugin_id` 声明的一个 `browse` 入口 `entry_key`（选用当前有效默认账号）。
    pub(super) fn open_plugin_browse(
        self: &Arc<Self>,
        plugin_id: &str,
        entry_key: &str,
    ) -> Result<watch::Receiver<PluginFlowSnapshot>, Error> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let runner = self
            .plugins
            .runner(plugin_id)
            .ok_or_else(|| Error::InvalidInput(self.plugins.unavailable_reason(plugin_id)))?;
        if !runner.plugin().manifest.ops.contains(&Op::Browse) {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未声明浏览能力"
            )));
        }
        let target_entry = runner
            .plugin()
            .manifest
            .ui
            .as_ref()
            .and_then(|ui| ui.entries.iter().find(|e| e.key == entry_key));
        let requires_account = target_entry.is_some_and(|e| e.requires_account);
        let proxy_url = self.plugin_proxy_url(plugin_id)?;
        let (plugin_name, plugin_name_i18n, plugin_version, plugin_source, plugin_commit) =
            self.plugins.source_summary(plugin_id);
        let lang = (*self.language.borrow()).unwrap_or_else(crate::Language::system);
        // 读取默认账号与登记浏览会话之间不能插入退出登录操作。
        let mut store = lock(&self.store);
        let (account_id, account_label, has_any_account) = {
            let tx = store.transaction()?;
            let accounts = store::plugin_accounts(&tx, plugin_id)?;
            let active_default = PluginAccountInfo::for_browse(&accounts);
            let id = active_default.map(|a| a.account_id.clone());
            let label = active_default.map(|a| a.name.clone());
            (id, label, !accounts.is_empty())
        };
        if requires_account && account_id.is_none() {
            let msg = if has_any_account {
                "默认账号已过期，请重新登录或切换默认账号后再浏览"
            } else {
                "此浏览入口需要登录账号后才能使用"
            };
            return Err(Error::InvalidInput(msg.to_owned()));
        }
        if let Some(id) = &account_id
            && self.account_signing_out(plugin_id, id)
        {
            return Err(self.account_signing_out_error());
        }
        let source_name = plugin_name_i18n
            .get(lang.tag())
            .unwrap_or(&plugin_name)
            .to_owned();
        let entry_label = target_entry
            .map(|e| e.label_i18n.get(lang.tag()).unwrap_or(&e.label).to_owned())
            .unwrap_or_else(|| source_name.clone());
        let flow_id = self.plugin_flows.next_flow_id('b');
        let initial = PluginFlowSnapshot {
            plugin_id: plugin_id.to_owned(),
            plugin_name,
            plugin_name_i18n,
            plugin_version,
            plugin_source,
            plugin_commit,
            account_label,
            flow_id: flow_id.clone(),
            phase: PluginFlowPhase::Opening,
        };
        let (state_tx, rx) = watch::channel(initial);
        let flow = Arc::new(ActiveBrowseFlow {
            runner: runner.clone(),
            plugin_id: plugin_id.to_owned(),
            source_name,
            entry_label,
            flow_id: flow_id.clone(),
            account_id: account_id.clone(),
            state_tx,
            session: tokio::sync::Mutex::new(None),
            cancel: CancellationToken::new(),
        });
        lock(&self.plugin_flows.browses).insert(flow_id.clone(), flow.clone());
        drop(store);
        self.plugin_flows.bump();

        let shared = self.clone();
        let entry_owned = entry_key.to_owned();
        self.runtime.spawn(async move {
            let mut session_guard = flow.session.lock().await;
            if flow.cancel.is_cancelled() {
                return;
            }
            if let Err(err) = shared.plugins.ensure_runtimes().await {
                shared.fail_browse_flow(&flow, &runner, err);
                return;
            }
            let opened = runner
                .open_browse(
                    &flow.flow_id,
                    &entry_owned,
                    account_id.as_deref(),
                    proxy_url.as_ref(),
                    &flow.cancel,
                )
                .await;
            if flow.cancel.is_cancelled() {
                if let Ok((sess, _)) = opened {
                    let _ = sess.cancel().await;
                }
                return;
            }
            match opened {
                Ok((sess, step)) => {
                    *session_guard = Some(sess);
                    drop(session_guard);
                    shared.apply_browse_step(&flow, &runner, step).await;
                }
                Err(err) => {
                    drop(session_guard);
                    shared.fail_browse_flow(&flow, &runner, err);
                }
            }
        });

        Ok(rx)
    }

    async fn apply_browse_step(
        self: &Arc<Self>,
        flow: &Arc<ActiveBrowseFlow>,
        runner: &Arc<Runner>,
        step: BrowseStep,
    ) {
        if flow.cancel.is_cancelled() {
            return;
        }
        match step {
            BrowseStep::View(view) => {
                let rev = view.rev;
                let pending = view.navigation_pending();
                let more = view.navigation_more();
                flow.state_tx.send_modify(|snap| {
                    if flow.cancel.is_cancelled() {
                        return;
                    }
                    snap.phase = PluginFlowPhase::Showing {
                        view,
                        busy_action: None,
                        qr_expires_at: None,
                        qr_expired: false,
                        inline_error: None,
                        group_error: None,
                        navigation_error: None,
                        media_loading: false,
                        media_error: None,
                        avatar_loading: false,
                        avatar_error: None,
                    };
                });
                self.plugin_flows.bump();
                if pending {
                    self.watch_navigation(flow.clone(), rev, NavigationRequest::Poll);
                }
                if more {
                    self.watch_navigation(flow.clone(), rev, NavigationRequest::Extend);
                }
            }
            BrowseStep::Entries(raw_entries) => {
                let lang = (*self.language.borrow()).unwrap_or_else(crate::Language::system);
                let view_title = match &flow.state_tx.borrow().phase {
                    PluginFlowPhase::Showing { view, .. } => {
                        let localized = view
                            .title_i18n
                            .get(lang.tag())
                            .unwrap_or(&view.title)
                            .trim();
                        (!localized.is_empty()).then(|| localized.to_owned())
                    }
                    _ => None,
                }
                .or_else(|| {
                    let fallback = flow.entry_label.trim();
                    (!fallback.is_empty()).then(|| fallback.to_owned())
                });
                lock(&self.plugin_flows.browses).remove(&flow.flow_id);
                if let Ok(mut guard) = flow.session.try_lock() {
                    *guard = None;
                }
                match self
                    .verify_plugin_entries(
                        PluginEntriesMeta {
                            plugin_id: &flow.plugin_id,
                            source_name: &flow.source_name,
                            title: view_title,
                            account_id: flow.account_id.as_deref(),
                            context: "browse",
                        },
                        raw_entries,
                        &flow.cancel,
                    )
                    .await
                {
                    Ok(outcome) => {
                        flow.state_tx.send_modify(|snap| {
                            snap.phase = PluginFlowPhase::BrowseDone(outcome);
                        });
                        self.plugin_flows.bump();
                    }
                    Err(err) => {
                        self.fail_browse_flow(flow, runner, err);
                    }
                }
            }
        }
    }

    // 各栏分别等待和重试。同一会话的收发和快照更新串行执行，防止并发请求覆盖已追加的内容。
    fn watch_navigation(
        self: &Arc<Self>,
        flow: Arc<ActiveBrowseFlow>,
        rev: u32,
        request: NavigationRequest,
    ) {
        let weak = Arc::downgrade(self);
        self.runtime.spawn(async move {
            let mut wait = match request {
                NavigationRequest::Poll => Duration::from_millis(500),
                NavigationRequest::Extend => Duration::from_millis(16),
                NavigationRequest::Media | NavigationRequest::Avatars { .. } => Duration::ZERO,
            };
            loop {
                tokio::select! {
                    () = flow.cancel.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                let mut guard = flow.session.lock().await;
                let Some(session) = guard.as_mut() else {
                    return;
                };
                if flow.cancel.is_cancelled()
                    || flow.state_tx.is_closed()
                    || !matches!(&flow.state_tx.borrow().phase, PluginFlowPhase::Showing {
                        view, busy_action: None, ..
                    } if view.rev == rev)
                {
                    return;
                }
                let Some(shared) = weak.upgrade() else { return };
                let update = match &request {
                    NavigationRequest::Poll => session.poll_navigation(&flow.cancel).await,
                    NavigationRequest::Extend => {
                        session.extend_navigation(&flow.cancel).await.map(Some)
                    }
                    NavigationRequest::Media => session.extend_media(&flow.cancel).await.map(Some),
                    NavigationRequest::Avatars { key, ids } => {
                        session.load_avatars(key, ids, &flow.cancel).await.map(Some)
                    }
                };
                // 取消方等待会话锁后统一读取清理结果，包括请求在途时的取消超时。
                if flow.cancel.is_cancelled() {
                    return;
                }
                match update {
                    Ok(None) => {
                        wait = (wait * 2).min(Duration::from_secs(5));
                    }
                    Ok(Some(updated)) => {
                        let again = match request {
                            NavigationRequest::Poll => updated.navigation_pending(),
                            NavigationRequest::Extend => updated.navigation_more(),
                            NavigationRequest::Media | NavigationRequest::Avatars { .. } => false,
                        };
                        // 保留同步期间用户刚提交的动作和输入校验错误。
                        if flow.state_tx.send_if_modified(|snap| {
                            if let PluginFlowPhase::Showing {
                                view,
                                media_loading,
                                avatar_loading,
                                ..
                            } = &mut snap.phase
                                && view.rev == rev
                                && !flow.cancel.is_cancelled()
                            {
                                match request {
                                    NavigationRequest::Media => *media_loading = false,
                                    NavigationRequest::Avatars { .. } => *avatar_loading = false,
                                    _ => {}
                                }
                                *view = updated;
                                return true;
                            }
                            false
                        }) {
                            shared.plugin_flows.bump();
                        }
                        if !again {
                            return;
                        }
                    }
                    Err(err) if !session.is_finished() => {
                        // 仅暂停本次自动加载。持锁期间登记的前台操作仍会使用这个会话。
                        if flow.state_tx.send_if_modified(|snap| {
                            if let PluginFlowPhase::Showing {
                                view,
                                group_error,
                                navigation_error,
                                media_loading,
                                media_error,
                                avatar_loading,
                                avatar_error,
                                ..
                            } = &mut snap.phase
                                && view.rev == rev
                                && !flow.cancel.is_cancelled()
                            {
                                let error = match request {
                                    NavigationRequest::Poll => group_error,
                                    NavigationRequest::Extend => navigation_error,
                                    NavigationRequest::Media => {
                                        *media_loading = false;
                                        media_error
                                    }
                                    NavigationRequest::Avatars { .. } => {
                                        *avatar_loading = false;
                                        avatar_error
                                    }
                                };
                                *error = Some(err.to_string());
                                return true;
                            }
                            false
                        }) {
                            shared.plugin_flows.bump();
                        }
                        return;
                    }
                    Err(err) => {
                        *guard = None;
                        drop(guard);
                        shared.fail_browse_flow(&flow, &flow.runner, err);
                        return;
                    }
                }
            }
        });
    }

    pub(super) async fn verify_plugin_entries(
        self: &Arc<Self>,
        meta: PluginEntriesMeta<'_>,
        raw_entries: Vec<RawBrowseEntry>,
        cancel: &CancellationToken,
    ) -> Result<BrowseOutcome, PluginError> {
        let PluginEntriesMeta {
            plugin_id,
            source_name,
            title,
            account_id,
            context,
        } = meta;
        if raw_entries.is_empty() {
            return Err(PluginError::Crashed(format!(
                "{context} 返回的有效条目不能为空"
            )));
        }
        if raw_entries.len() > crate::intake::MAX_LINES {
            return Err(PluginError::Crashed(format!(
                "{context} 返回的条目数（{}）超过上限 {}",
                raw_entries.len(),
                crate::intake::MAX_LINES
            )));
        }
        let mut entries = Vec::with_capacity(raw_entries.len());
        for raw in raw_entries {
            if cancel.is_cancelled() {
                return Err(PluginError::Cancelled);
            }
            let Some(url_str) = raw.url.as_deref() else {
                return Err(PluginError::Crashed(format!(
                    "{context} 返回条目缺少必填的 url"
                )));
            };
            let url = Url::parse(url_str).map_err(|err| {
                PluginError::Crashed(format!("{context} 返回条目 url 无效（{url_str}）：{err}"))
            })?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(PluginError::Crashed(format!(
                    "{context} 返回条目仅允许 http/https 地址：{url}"
                )));
            }
            if let Some(d) = raw.duration
                && (!d.is_finite() || d < 0.0)
            {
                return Err(PluginError::Crashed(format!(
                    "{context} 返回条目的 duration 无效：{d}"
                )));
            }
            // 仅对仍由当前同一插件认领的 url 继承绑定本次 account_id，严禁跨插件携带账号上下文；
            // 重复 URL 交由宿主批量预览统一去重合并（展示 ×N 已合并），不在此静默丢弃。
            let inherited_account_id = match account_id {
                Some(acc) => match self.claim(&url, cancel).await {
                    Claim::Plugin(claimed) if claimed == plugin_id => Some(acc.to_owned()),
                    _ => None,
                },
                None => None,
            };
            if cancel.is_cancelled() {
                return Err(PluginError::Cancelled);
            }
            entries.push(BrowseEntryItem {
                url,
                id: raw.id,
                title: raw.title,
                duration: raw.duration,
                size: raw.size,
                expected_checksum: raw
                    .expected_checksum
                    .as_deref()
                    .and_then(solen_plugin::protocol::normalize_expected_checksum),
                inherited_account_id,
            });
        }
        Ok(BrowseOutcome {
            plugin_id: plugin_id.to_owned(),
            source_name: source_name.to_owned(),
            title,
            account_id: account_id.map(str::to_owned),
            entries,
        })
    }

    fn fail_browse_flow(
        &self,
        flow: &Arc<ActiveBrowseFlow>,
        runner: &Arc<Runner>,
        err: PluginError,
    ) {
        lock(&self.plugin_flows.browses).remove(&flow.flow_id);
        if flow.cancel.is_cancelled() {
            return;
        }
        if let PluginError::Broken(reason) = &err {
            self.plugin_broken(&flow.plugin_id, runner, reason.clone());
        }
        let account_required = matches!(err, PluginError::AccountRequired { .. });
        if matches!(
            err,
            PluginError::AccountRequired {
                reason: AccountReason::Expired,
                ..
            }
        ) && let Some(bound) = flow.account_id.as_deref()
            && matches!(
                self.write(|tx| store::mark_plugin_account_expired(tx, &flow.plugin_id, bound)),
                Ok(true)
            )
        {
            self.plugin_changed(&flow.plugin_id);
        }
        let timed_out = matches!(err, PluginError::TimedOut(_));
        let message = err.to_string();
        flow.state_tx.send_modify(|snap| {
            snap.phase = PluginFlowPhase::Failed {
                message,
                timed_out,
                account_required,
            };
        });
        self.plugin_flows.bump();
    }

    pub(super) fn submit_plugin_browse(
        self: &Arc<Self>,
        flow_id: &str,
        rev: u32,
        action_id: &str,
        mut values: BTreeMap<String, serde_json::Value>,
    ) -> JoinHandle<Result<(), Error>> {
        let flow = lock(&self.plugin_flows.browses).get(flow_id).cloned();
        let action = action_id.to_owned();
        let shared = self.clone();
        self.runtime.spawn(async move {
            let Some(flow) = flow else {
                wipe_submission_values(&mut values);
                return Err(Error::InvalidInput("浏览会话已结束，请重新打开".to_owned()));
            };
            let Some(runner) = shared.plugins.runner(&flow.plugin_id) else {
                wipe_submission_values(&mut values);
                return Err(Error::InvalidInput(
                    shared.plugins.unavailable_reason(&flow.plugin_id),
                ));
            };
            let mut prepared_to_send =
                shared.prepare_flow_submission(&flow.state_tx, rev, &action, values)?;
            let mut session_guard = flow.session.lock().await;
            if flow.cancel.is_cancelled() {
                wipe_submission_values(&mut prepared_to_send);
                return Ok(());
            }
            let Some(sess) = session_guard.as_mut() else {
                wipe_submission_values(&mut prepared_to_send);
                return Err(Error::InvalidInput("浏览会话已关闭".to_owned()));
            };
            let submitted = sess
                .submit_browse(&action, &prepared_to_send, &flow.cancel)
                .await;
            wipe_submission_values(&mut prepared_to_send);
            if flow.cancel.is_cancelled() {
                return Ok(());
            }
            match submitted {
                Ok(step) => {
                    if matches!(step, BrowseStep::Entries(_)) {
                        *session_guard = None;
                    }
                    drop(session_guard);
                    shared.apply_browse_step(&flow, &runner, step).await;
                    Ok(())
                }
                Err(err) => {
                    *session_guard = None;
                    drop(session_guard);
                    let msg = err.to_string();
                    shared.fail_browse_flow(&flow, &runner, err);
                    Err(Error::InvalidInput(msg))
                }
            }
        })
    }

    pub(super) fn cancel_plugin_browse(self: &Arc<Self>, flow_id: &str) -> JoinHandle<()> {
        let flow = lock(&self.plugin_flows.browses).remove(flow_id);
        let shared = self.clone();
        self.runtime.spawn(async move {
            let Some(flow) = flow else {
                return;
            };
            flow.cancel.cancel();
            flow.state_tx.send_modify(|snap| {
                snap.phase = PluginFlowPhase::Cancelled { timed_out: false };
            });
            shared.plugin_flows.bump();
            let sess = flow.session.lock().await.take();
            if let Some(sess) = sess
                && let Err(PluginError::TimedOut(_)) = sess.cancel().await
            {
                flow.state_tx.send_modify(|snap| {
                    snap.phase = PluginFlowPhase::Cancelled { timed_out: true };
                });
                shared.plugin_flows.bump();
            }
        })
    }

    /// 插件卸载前：把所有等待该插件 `account_required` 授权的任务转为 `Status::Failed(FailureKind::Plugin)`。
    pub(super) fn fail_account_waiting_tasks_for_uninstalled_plugin(&self, plugin_id: &str) {
        let mut store = lock(&self.store);
        let Ok(tx) = store.transaction() else {
            return;
        };
        let Ok(waiting) = store::waiting_for(&tx, Ask::AccountRequired) else {
            return;
        };
        let mut target_ids = Vec::new();
        for id in waiting {
            if let Ok(Some(task)) = store::get(&tx, id)
                && task
                    .account_wait
                    .as_ref()
                    .is_some_and(|w| w.plugin == plugin_id)
            {
                target_ids.push(id);
            }
        }
        drop(tx);
        for id in target_ids {
            if lock(&self.running).contains_key(&id) || lock(&self.discarding).contains(&id) {
                continue;
            }
            if lock(&self.offers).remove(&id).is_some() {
                self.events.send(Event::Stage { id, stage: None });
            }
            let ending = Ending::of(Status::Failed(Failure {
                kind: FailureKind::Plugin,
                message: format!("插件 {plugin_id} 已卸载"),
                detail: None,
            }));
            let saved = self.save_in(&mut store, id, &ending);
            self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
        }
    }
}

impl Handle {
    /// 订阅插件登录、退出与浏览会话的变更计数。
    pub fn subscribe_plugin_flows(&self) -> watch::Receiver<u64> {
        self.shared.plugin_flows.subscribe()
    }

    /// 若插件 `plugin_id` 当前已有活跃的单飞 `login` 会话，返回其本地视图订阅接收端。
    pub fn active_plugin_login(
        &self,
        plugin_id: &str,
    ) -> Option<watch::Receiver<PluginFlowSnapshot>> {
        self.active_plugin_login_for(plugin_id, &crate::TaskProxy::default())
    }

    /// 只挂载使用相同代理设置的会话，防止跨任务提交登录凭据。
    pub fn active_plugin_login_for(
        &self,
        plugin_id: &str,
        route: &crate::TaskProxy,
    ) -> Option<watch::Receiver<PluginFlowSnapshot>> {
        self.shared
            .plugin_flows
            .active_login(plugin_id)
            .filter(|flow| &flow.route == route)
            .map(|flow| flow.subscribe())
    }

    /// 任务舞台的原生登录沿用发起任务的连接方式。
    pub fn open_task_plugin_login(
        &self,
        id: TaskId,
        plugin_id: &str,
    ) -> Result<watch::Receiver<PluginFlowSnapshot>, Error> {
        let _entered = self.runtime().enter();
        let task = self.shared.get(id)?;
        if task
            .account_wait
            .as_ref()
            .is_none_or(|wait| wait.plugin != plugin_id)
        {
            return Err(Error::InvalidInput("当前任务未等待此插件登录".to_owned()));
        }
        self.shared.open_plugin_login(plugin_id, false, task.proxy)
    }

    /// 打开或挂载插件 `plugin_id` 的单飞 `login` 会话（`from_plugin_detail` 仅在新建会话时决定默认账号规则）。
    pub fn open_plugin_login(
        &self,
        plugin_id: &str,
        from_plugin_detail: bool,
    ) -> Result<watch::Receiver<PluginFlowSnapshot>, Error> {
        let _entered = self.runtime().enter();
        self.shared
            .open_plugin_login(plugin_id, from_plugin_detail, Default::default())
    }

    /// 只提交用户所见 `rev` 上的登录动作。验证码与密码在构造请求后立即擦除。
    pub fn submit_plugin_login(
        &self,
        plugin_id: &str,
        flow_id: &str,
        rev: u32,
        action_id: &str,
        values: BTreeMap<String, serde_json::Value>,
    ) -> JoinHandle<Result<(), Error>> {
        self.shared
            .submit_plugin_login(plugin_id, flow_id, rev, action_id, values)
    }

    /// 幂等取消插件 `login` 会话。
    pub fn cancel_plugin_login(&self, plugin_id: &str, flow_id: Option<&str>) -> JoinHandle<()> {
        self.shared.cancel_plugin_login(plugin_id, flow_id)
    }

    /// 退出期间账号仍可能在已登录列表里，但不再接受浏览请求。
    pub fn plugin_account_signing_out(&self, plugin_id: &str, account_id: &str) -> bool {
        self.shared.account_signing_out(plugin_id, account_id)
    }

    /// 读取插件 `plugin_id` 已登录的账号列表（只读非敏感元数据）。
    pub fn plugin_accounts(&self, plugin_id: &str) -> Result<Vec<PluginAccountInfo>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        store::plugin_accounts(&tx, plugin_id)
    }

    /// 将已登录账号 `(plugin_id, account_id)` 设为该插件的默认账号（仅影响此后新打开的 `browse` 与新建未绑定任务）。
    pub fn set_default_plugin_account(
        &self,
        plugin_id: &str,
        account_id: &str,
    ) -> Result<(), Error> {
        {
            let mut store = lock(&self.shared.store);
            self.shared.write_in(&mut store, |tx| {
                store::set_default_plugin_account(tx, plugin_id, account_id)
            })?;
        }
        self.shared.plugin_changed(plugin_id);
        Ok(())
    }

    /// 统计此刻正在使用 `(plugin_id, account_id)` 运行或排队的任务数量（供桌面端退登确认提示使用）。
    pub fn active_tasks_using_account(
        &self,
        plugin_id: &str,
        account_id: &str,
    ) -> Result<usize, Error> {
        self.shared
            .active_tasks_using_account(plugin_id, account_id)
    }

    /// 退出登录插件 `plugin_id` 的指定账号 `account_id`，清除其本地会话目录并重置未完成任务的未核验暂存进度。
    pub fn logout_plugin_account(
        &self,
        plugin_id: &str,
        account_id: &str,
    ) -> JoinHandle<Result<(), Error>> {
        // 在交给运行时之前占用账号，下一次点击无需等待后台调度或存储锁。
        let shared = self.shared.clone();
        let (plugin, account) = (plugin_id.to_owned(), account_id.to_owned());
        let logout_key = (plugin.clone(), account.clone());
        if !lock(&shared.logging_out_accounts).insert(logout_key.clone()) {
            return self
                .runtime()
                .spawn(async move { Err(shared.account_signing_out_error()) });
        }
        // 退出过程中的提前返回也必须释放标记。
        struct LogoutGuard {
            shared: Arc<Shared>,
            key: (String, String),
        }
        impl Drop for LogoutGuard {
            fn drop(&mut self) {
                lock(&self.shared.logging_out_accounts).remove(&self.key);
                self.shared.plugin_flows.bump();
            }
        }
        let logout_guard = LogoutGuard {
            shared: shared.clone(),
            key: logout_key,
        };
        shared.plugin_flows.bump();

        self.runtime().spawn(async move {
            shared.logout_plugin_account(&plugin, &account).await?;
            drop(logout_guard);
            shared.plugin_changed(&plugin);
            shared.refresh_plugin_preview_batches(&plugin, Some(&account), false);
            shared.restore_batch_probers();
            Ok(())
        })
    }

    /// 统计此刻因同一插件且相同等待目标停在 `Ask::AccountRequired` 的其他任务数量（即排除 `exclude_task` 后的 `K`）。
    pub fn count_other_tasks_waiting_for_account(
        &self,
        plugin_id: &str,
        target: &AccountWaitTarget,
        exclude_task: Option<TaskId>,
    ) -> usize {
        let mut store = lock(&self.shared.store);
        let Ok(tasks) = self.shared.tasks_in(&mut store) else {
            return 0;
        };
        tasks
            .into_iter()
            .filter(|task| {
                exclude_task != Some(task.id)
                    && task.status == Status::Waiting(Ask::AccountRequired)
                    && task
                        .account_wait
                        .as_ref()
                        .is_some_and(|w| w.plugin == plugin_id && &w.target == target)
            })
            .count()
    }

    /// 打开插件 `plugin_id` 声明的 `browse` 浏览入口 `entry_key`。
    pub fn open_plugin_browse(
        &self,
        plugin_id: &str,
        entry_key: &str,
    ) -> Result<watch::Receiver<PluginFlowSnapshot>, Error> {
        let _entered = self.runtime().enter();
        self.shared.open_plugin_browse(plugin_id, entry_key)
    }

    /// 列表接近末尾时请求下一批。重复绘制、切换筛选或会话关闭后到达的旧请求不产生读操作。
    pub fn extend_plugin_media(&self, flow_id: &str, rev: u32, key: &str, progress: usize) {
        self.request_visible(flow_id, rev, NavigationRequest::Media, |view| {
            matches!(view.blocks.last(), Some(UiBlock::MultiList {
                key: current, more: Some(true), progress: seen, ..
            }) if current == key && *seen == progress)
        });
    }

    /// 请求同一导航栏内仍待更新的可见头像。返回是否登记成功，供界面安排下一次刷新。
    pub fn load_plugin_avatars(&self, flow_id: &str, rev: u32, key: &str, ids: &[String]) -> bool {
        self.request_visible(
            flow_id,
            rev,
            NavigationRequest::Avatars {
                key: key.to_owned(),
                ids: ids.to_vec(),
            },
            |view| view.avatar_target(key, ids).is_ok(),
        )
    }

    fn request_visible(
        &self,
        flow_id: &str,
        rev: u32,
        request: NavigationRequest,
        current: impl FnOnce(&UiView) -> bool,
    ) -> bool {
        let Some(flow) = lock(&self.shared.plugin_flows.browses)
            .get(flow_id)
            .cloned()
        else {
            return false;
        };
        if !flow.state_tx.send_if_modified(|snap| {
            let PluginFlowPhase::Showing {
                view,
                busy_action: None,
                media_loading,
                media_error,
                avatar_loading,
                avatar_error,
                ..
            } = &mut snap.phase
            else {
                return false;
            };
            let (loading, error) = match request {
                NavigationRequest::Media => (media_loading, media_error),
                NavigationRequest::Avatars { .. } => (avatar_loading, avatar_error),
                _ => unreachable!("只有按需加载的列表和头像会登记请求"),
            };
            if view.rev != rev
                || *loading
                || error.is_some()
                || flow.cancel.is_cancelled()
                || !current(view)
            {
                return false;
            }
            *loading = true;
            true
        }) {
            return false;
        }
        self.shared.plugin_flows.bump();
        self.shared.watch_navigation(flow, rev, request);
        true
    }

    /// 从当前偏移继续补全列表。消费错误和确认版本在同一次写锁内完成，避免重复启动。
    pub fn retry_plugin_navigation(&self, flow_id: &str, rev: u32) -> Result<(), Error> {
        let flow = lock(&self.shared.plugin_flows.browses)
            .get(flow_id)
            .cloned()
            .ok_or_else(|| Error::InvalidInput("浏览会话已结束，请重新打开".to_owned()))?;
        let mut retry_groups = false;
        let mut retry_items = false;
        if !flow.state_tx.send_if_modified(|snap| {
            if let PluginFlowPhase::Showing {
                view,
                busy_action: None,
                group_error,
                navigation_error,
                media_error,
                avatar_error,
                ..
            } = &mut snap.phase
                && view.rev == rev
                && !flow.cancel.is_cancelled()
            {
                retry_groups = group_error.take().is_some();
                retry_items = navigation_error.take().is_some();
                // 按需加载的内容由下一次绘制按当前可见范围重新请求。
                let retry_media = media_error.take().is_some();
                let retry_avatars = avatar_error.take().is_some();
                return retry_groups || retry_items || retry_media || retry_avatars;
            }
            false
        }) {
            return Err(Error::InvalidInput("当前列表无法重试".to_owned()));
        }
        self.shared.plugin_flows.bump();
        if retry_groups {
            self.shared
                .watch_navigation(flow.clone(), rev, NavigationRequest::Poll);
        }
        if retry_items {
            self.shared
                .watch_navigation(flow, rev, NavigationRequest::Extend);
        }
        Ok(())
    }

    /// 提交 `browse` 动作。只有用户看到的视图版本 `rev` 仍然有效时才发送。
    pub fn submit_plugin_browse(
        &self,
        flow_id: &str,
        rev: u32,
        action_id: &str,
        values: BTreeMap<String, serde_json::Value>,
    ) -> JoinHandle<Result<(), Error>> {
        self.shared
            .submit_plugin_browse(flow_id, rev, action_id, values)
    }

    /// 幂等取消 `browse` 会话。
    pub fn cancel_plugin_browse(&self, flow_id: &str) -> JoinHandle<()> {
        self.shared.cancel_plugin_browse(flow_id)
    }

    /// 将插件 `browse` 返回的非空候选条目一律转换为持久化批量预览（无论单条还是多条，严禁绕过批量预览确认直建任务）。
    pub fn create_batch_from_browse(
        &self,
        outcome: BrowseOutcome,
        folder: &Path,
        auto_categorize: bool,
        created_at: i64,
    ) -> Result<crate::Batch, Error> {
        self.shared
            .create_batch_from_browse(outcome, folder, auto_categorize, created_at)
    }
}
