//! 应用的更新：
//! - 开启自动检查（[`UpdateMode::AutoPrepare`] 或 [`UpdateMode::NotifyOnly`]）且主窗口可见时，
//!   前台订阅官网只读休眠 WebSocket（`wss://solenapp.org/updates/live`），发版秒级感知；主窗口收起至托盘或关闭、
//!   或切至「不自动检查」时立即主动断连，确保托盘常驻零保活耗电。
//! - 在主窗口打开/唤出、系统睡眠唤醒或浏览器扩展握手捎带更高版本号时，若距上次有效实时帧超过冷却窗口（15 分钟），
//!   以 `If-None-Match` (`ETag`) 条件请求 `https://solenapp.org/release.json`（失败回退 GitHub Releases API）兜底。
//! - 在「自动预下载更新」模式下，对非外部管理安装（无 `.solen-managed-by`）于队列空闲时后台低优静默完成下载与
//!   内置公钥 `minisign` 强制离线验签进入 [`UpdateState::Ready`]（不提前覆写运行中应用、不弹窗打扰），待用户在顶栏
//!   点击「重启更新」或选择「当前队列完成后自动重启更新」后再安装并重启。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui_kit::{Context, Entity, Subscription, Task};
use solen_app::{
    Downloaded, LiveUpdateEvent, ManagedBy, Release, Restart, UpdateCheckOutcome, UpdateFeed,
    UpdateMode, Version,
};

use crate::tasks::Tasks;

/// 距离上次收到有效实时帧不超过该时长时，唤出窗口/唤醒不重复发起 HTTP 条件请求兜底。
const LIVE_FRESH_WINDOW: Duration = Duration::from_secs(15 * 60);
/// HTTP 条件检查的最小防抖间隔，避免反复切窗/握手触发多余请求。
const HTTP_CHECK_COOLDOWN: Duration = Duration::from_secs(2 * 60);
/// 后台静默预下载失败后的冷却时长，避免反复失败消耗带宽。
const SILENT_RETRY_COOLDOWN: Duration = Duration::from_secs(15 * 60);
/// 本地零网络系统睡眠唤醒检测间隔。
const WAKE_TICK: Duration = Duration::from_secs(30);
/// 墙钟相对单调时钟跃迁超过该阈值时判定发生过系统睡眠唤醒。
const WAKE_JUMP_THRESHOLD: Duration = Duration::from_secs(30);

/// 发布的更新源：官网实时广播 + 官网 ETag 条件核验 + 官网 `/dl/` 边缘加速 + GitHub Releases 权威回退，
/// 安装包强制使用内置 `update.pub` 校验 `minisign` 签名。
/// 调试构建同时设置 `SOLEN_UPDATE_FEED` 与 `SOLEN_UPDATE_KEY` 时切换为自定义测试源（可选覆写
/// `SOLEN_UPDATE_SITE`、`SOLEN_UPDATE_WS`、`SOLEN_UPDATE_MIRROR`）。
pub fn feed(dir: PathBuf) -> UpdateFeed {
    let managed_by = solen_app::detect_managed_by();
    #[cfg(debug_assertions)]
    if let (Ok(latest), Ok(public_key)) = (
        std::env::var("SOLEN_UPDATE_FEED"),
        std::env::var("SOLEN_UPDATE_KEY"),
    ) {
        let mut custom = UpdateFeed::github_only(
            hs_m3u8_core::Url::parse(&latest).expect("SOLEN_UPDATE_FEED 要是地址"),
            public_key,
            dir,
            managed_by,
        );
        if let Ok(site) = std::env::var("SOLEN_UPDATE_SITE") {
            custom.site_release = hs_m3u8_core::Url::parse(&site).ok();
        }
        if let Ok(ws) = std::env::var("SOLEN_UPDATE_WS") {
            custom.live_ws = hs_m3u8_core::Url::parse(&ws).ok();
        }
        if let Ok(mirror) = std::env::var("SOLEN_UPDATE_MIRROR") {
            custom.mirror_dl_base = hs_m3u8_core::Url::parse(&mirror).ok();
        }
        return custom;
    }
    UpdateFeed::official(
        include_str!("../update.pub")
            .lines()
            .nth(1)
            .expect("minisign 公钥文件的第二行是公钥")
            .to_owned(),
        dir,
        managed_by,
    )
}

/// 更新进行到哪一步。
#[derive(Clone)]
pub enum UpdateState {
    /// 还没查过
    Idle,
    Checking,
    /// 查过，已是最新
    Latest,
    /// 有新版本
    Available(Release),
    /// 在下载 `release` 的安装包，已下 `received` 字节；`silent` 为后台静默预下载
    Downloading {
        release: Release,
        received: u64,
        silent: bool,
    },
    /// 后台静默下载并完成 `minisign` 离线强验签就绪，等待用户点击重启或队列完成后重启生效
    Ready(Release),
    /// 下完验过签名，在装
    Installing(Version),
    /// 装好了：macOS 已换上新版本；Windows 已准备退出后静默安装（见
    /// [`solen_app::INSTALLED_BEFORE_RESTART`]）
    Installed(Version),
    /// 这一步没成：`release` 为查到的新版本（查的时候没成为 None），可再试
    Failed {
        release: Option<Release>,
        reason: Arc<solen_app::Error>,
    },
    /// 换到一半，新旧两份都不在原处：说明里写明各在哪，要手动处理，不再自动更新
    Stranded(String),
}

pub struct Updates {
    tasks: Entity<Tasks>,
    feed: UpdateFeed,
    state: UpdateState,
    /// 三档自动更新策略（自动预下载 / 仅提示不自动下载 / 不自动检查）
    mode: UpdateMode,
    /// 主窗口当前是否在前台可见（收起至托盘或关闭后为 false，立即断开 WebSocket）
    window_visible: bool,
    /// 官网 `release.json` 缓存的 ETag，供条件请求复用
    etag: Option<String>,
    /// 最近一次收到有效实时广播帧的时刻
    last_live_frame_at: Option<Instant>,
    /// 最近一次发起 HTTP 条件检查的时刻
    last_http_check_at: Option<Instant>,
    /// 最近一次后台静默预下载失败的版本与时刻（冷却防重）
    last_silent_fail: Option<(Version, Instant)>,
    /// 已下载并通过 `minisign` 离线验签的安装包（[`UpdateState::Ready`] 时有）
    staged: Option<Downloaded>,
    /// 装好后退出时要起的（[`UpdateState::Installed`] 时有）
    restart: Option<Restart>,
    /// 用户勾选「当前队列完成后自动重启更新」
    restart_after_queue: bool,
    /// 点了重启、还没撤回的那次退出：撤回前的 [`Tasks::stays`]。退出不可撤回时起 `restart` 并打开新版本；撤回即清掉
    restarting: Option<u64>,
    /// 当前活跃的检查/下载/安装异步任务；释放即取消
    _work: Option<Task<()>>,
    /// 前台只读 WebSocket 实时订阅任务；窗口隐藏、关闭或切至 Manual 时释放即断连
    _live_ws: Option<Task<()>>,
    /// 本地零网络系统睡眠唤醒检测任务；仅窗口可见且开启自动检查时活跃
    _wake_watch: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl Updates {
    /// `mode` 为设置里存着的三档更新策略。
    pub fn new(
        tasks: Entity<Tasks>,
        feed: UpdateFeed,
        mode: UpdateMode,
        cx: &mut Context<Self>,
    ) -> Self {
        // 观察任务状态：
        // 1. 退出被撤回时清理 `restarting`；
        // 2. 队列空闲时趁空闲启动静默预下载；
        // 3. 勾选「当前队列完成后自动重启更新」且队列清空（无录制/下载/后处理）时自动安装并重启。
        let watched = cx.observe(&tasks, |this: &mut Self, tasks, cx| {
            let (stays, busy, recording) = {
                let t = tasks.read(cx);
                (t.stays(), t.busy(), t.recording())
            };
            if this.restarting.is_some_and(|saved| stays != saved) {
                this.restarting = None;
                this.restart_after_queue = false;
                cx.notify();
            }
            if busy == 0 && !recording {
                if this.restart_after_queue && this.ready_version().is_some() {
                    this.restart_after_queue = false;
                    this.apply_ready_and_restart(cx);
                    return;
                }
                this.maybe_start_silent_prepare(cx);
            }
        });
        // 退出已不可撤回、而且是为重启而退出（点了重启之后没有撤回过）：打开新版本（Windows 先装）
        let quitting = cx.on_app_quit(|this: &mut Self, cx| {
            this._live_ws = None;
            this._wake_watch = None;
            let stays = this.tasks.read(cx).stays();
            if this.restarting == Some(stays)
                && let Some(restart) = this.restart.take()
                && let Err(error) = restart.spawn()
            {
                // 已在退出，界面没了：下次启动时报出来
                let _unrecorded =
                    solen_app::record_update_failure(&this.feed.dir, &error.to_string());
            }
            async {}
        });
        Updates {
            tasks,
            feed,
            state: UpdateState::Idle,
            mode,
            window_visible: false,
            etag: None,
            last_live_frame_at: None,
            last_http_check_at: None,
            last_silent_fail: None,
            staged: None,
            restart: None,
            restart_after_queue: false,
            restarting: None,
            _work: None,
            _live_ws: None,
            _wake_watch: None,
            _subscriptions: [watched, quitting],
        }
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    pub fn mode(&self) -> UpdateMode {
        self.mode
    }

    /// 外部包管理器或便携版标记；存在时禁止应用内原地覆盖安装。
    pub fn managed_by(&self) -> Option<&ManagedBy> {
        self.feed.managed_by.as_ref()
    }

    /// 点了重启、在等退出。
    pub fn restarting(&self) -> bool {
        self.restarting.is_some()
    }

    /// 已勾选「当前队列完成后自动重启更新」。
    pub fn restart_after_queue(&self) -> bool {
        self.restart_after_queue
    }

    /// 已预下载并完成 `minisign` 离线验签就绪（或已安装待重启）的版本号，供顶栏一键重启胶囊展示。
    pub fn ready_version(&self) -> Option<Version> {
        match &self.state {
            UpdateState::Ready(release) => Some(release.version),
            UpdateState::Installed(version) => Some(*version),
            _ => None,
        }
    }

    /// 有待用户关注的新版本（顶栏在未就绪时展示简洁入口，点击直达设置页）。
    pub fn pending(&self) -> Option<Version> {
        match &self.state {
            UpdateState::Available(release)
            | UpdateState::Ready(release)
            | UpdateState::Downloading {
                release,
                silent: false,
                ..
            }
            | UpdateState::Failed {
                release: Some(release),
                ..
            } => Some(release.version),
            UpdateState::Installing(version) | UpdateState::Installed(version) => Some(*version),
            UpdateState::Idle
            | UpdateState::Checking
            | UpdateState::Latest
            | UpdateState::Downloading { silent: true, .. }
            | UpdateState::Failed { release: None, .. }
            | UpdateState::Stranded(_) => None,
        }
    }

    /// 可以主动查：没查过、已是最新，或上次查没成。
    fn checkable(&self) -> bool {
        matches!(
            self.state,
            UpdateState::Idle | UpdateState::Latest | UpdateState::Failed { release: None, .. }
        )
    }

    /// 已知最高版本号（用于判断是否收到更高版本推送或扩展提示）。
    fn known_version(&self) -> Version {
        match &self.state {
            UpdateState::Available(r)
            | UpdateState::Ready(r)
            | UpdateState::Downloading { release: r, .. }
            | UpdateState::Failed {
                release: Some(r), ..
            } => r.version,
            UpdateState::Installing(v) | UpdateState::Installed(v) => *v,
            _ => Version::current(),
        }
    }

    /// 设置里的更新策略或代理变更时调用。
    pub fn follow(&mut self, mode: UpdateMode, proxy_changed: bool, cx: &mut Context<Self>) {
        let mode_changed = self.mode != mode;
        if !mode_changed && !proxy_changed {
            return;
        }
        self.mode = mode;

        if !mode.checks_automatically() {
            // 切至「不自动检查」：立即断开 WebSocket、停睡眠观察、并取消进行中的静默预下载
            self._live_ws = None;
            self._wake_watch = None;
            if let UpdateState::Downloading {
                release,
                silent: true,
                ..
            } = self.state.clone()
            {
                self._work = None;
                self.state = UpdateState::Available(release);
            }
            cx.notify();
            return;
        }

        if proxy_changed {
            self._live_ws = None;
        }
        if self.window_visible {
            self.ensure_live_subscription(cx);
            self.ensure_wake_watch(cx);
            if mode_changed && self.checkable() {
                self.maybe_fallback_http_check(false, cx);
            }
        }
        if mode.auto_prepares() {
            self.maybe_start_silent_prepare(cx);
        } else if let UpdateState::Downloading {
            release,
            silent: true,
            ..
        } = self.state.clone()
        {
            self._work = None;
            self.state = UpdateState::Available(release);
        }
        cx.notify();
    }

    /// 主窗口显示/隐藏（含托盘收起与唤出、关闭与重开）时调用。
    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }
        self.window_visible = visible;
        if !visible {
            // 主窗口退居托盘或关闭：立即主动断开 WebSocket 与唤醒看门狗，零后台保活耗电
            self._live_ws = None;
            self._wake_watch = None;
            return;
        }
        if !self.mode.checks_automatically() {
            return;
        }
        self.ensure_live_subscription(cx);
        self.ensure_wake_watch(cx);
        self.maybe_fallback_http_check(false, cx);
    }

    /// 浏览器扩展 Native Messaging 握手捎带了其已知的最新桌面版本号：
    /// 仅作触发信号，必须走官网/GitHub 条件核验与后续 `minisign` 验签，绝不轻信未验签版本号。
    pub fn hint_newer_version(&mut self, hinted: Version, cx: &mut Context<Self>) {
        if !self.mode.checks_automatically() || hinted <= self.known_version() {
            return;
        }
        self.maybe_fallback_http_check(true, cx);
    }

    /// 启动前台只读 WebSocket 实时更新订阅（已有订阅时不重复建立）。
    fn ensure_live_subscription(&mut self, cx: &mut Context<Self>) {
        if self._live_ws.is_some() || !self.window_visible || !self.mode.checks_automatically() {
            return;
        }
        let Ok(Some(mut sub)) = self.tasks.read(cx).service().subscribe_updates(&self.feed) else {
            return;
        };
        self._live_ws = Some(cx.spawn(async move |this, cx| {
            while let Some(event) = sub.events.recv().await {
                let alive = this.update(cx, |this, cx| {
                    this.on_live_event(event, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// 纯本地零网络系统睡眠唤醒检测：仅在主窗口可见且开启自动检查时活跃。
    fn ensure_wake_watch(&mut self, cx: &mut Context<Self>) {
        if self._wake_watch.is_some() || !self.window_visible || !self.mode.checks_automatically() {
            return;
        }
        self._wake_watch = Some(cx.spawn(async move |this, cx| {
            let mut prev_mono = Instant::now();
            let mut prev_wall = SystemTime::now();
            loop {
                cx.background_executor().timer(WAKE_TICK).await;
                let now_mono = Instant::now();
                let now_wall = SystemTime::now();
                let mono_delta = now_mono.saturating_duration_since(prev_mono);
                let woke_from_sleep =
                    now_wall
                        .duration_since(prev_wall)
                        .ok()
                        .is_some_and(|wall_delta| {
                            wall_delta.saturating_sub(mono_delta) >= WAKE_JUMP_THRESHOLD
                        });
                prev_mono = now_mono;
                prev_wall = now_wall;
                if woke_from_sleep {
                    let alive = this.update(cx, |this, cx| {
                        this.on_system_wake(cx);
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            }
        }));
    }

    /// 检测到系统从睡眠唤醒：重建 WebSocket 并在冷却窗口外执行一次 ETag 条件核验兜底。
    fn on_system_wake(&mut self, cx: &mut Context<Self>) {
        if !self.window_visible || !self.mode.checks_automatically() {
            return;
        }
        // 睡眠后旧 TCP 句柄往往已半开失效，直接重建干净连接
        self._live_ws = None;
        self.ensure_live_subscription(cx);
        self.maybe_fallback_http_check(false, cx);
    }

    /// 处理只读 WebSocket 收到的实时快照帧。
    fn on_live_event(&mut self, event: LiveUpdateEvent, cx: &mut Context<Self>) {
        self.last_live_frame_at = Some(Instant::now());
        match event {
            LiveUpdateEvent::Snapshot(Some(release)) => {
                self.adopt_discovered_release(release, cx);
            }
            LiveUpdateEvent::Snapshot(None) => {
                if matches!(self.state, UpdateState::Idle | UpdateState::Checking) {
                    self.state = UpdateState::Latest;
                    cx.notify();
                }
            }
        }
    }

    /// 接纳新发现的正式版本：高于已知版本时更新状态，并在「自动预下载」且队列空闲时触发静默预下载。
    fn adopt_discovered_release(&mut self, release: Release, cx: &mut Context<Self>) {
        if self.restarting.is_some()
            || matches!(
                self.state,
                UpdateState::Installing(_)
                    | UpdateState::Installed(_)
                    | UpdateState::Stranded(_)
                    | UpdateState::Downloading { silent: false, .. }
            )
        {
            return;
        }
        let known = self.known_version();
        if release.version < known {
            return;
        }
        if release.version == known
            && matches!(
                self.state,
                UpdateState::Available(_)
                    | UpdateState::Downloading { .. }
                    | UpdateState::Ready(_)
                    | UpdateState::Installed(_)
            )
        {
            return;
        }
        // 收到比先前就绪版本更新的正式版时，清理旧预下载态并切向新版
        if release.version > known {
            self._work = None;
            self.staged = None;
            self.restart = None;
            self.restart_after_queue = false;
        }
        self.state = UpdateState::Available(release);
        self.maybe_start_silent_prepare(cx);
        cx.notify();
    }

    /// 条件请求兜底（`If-None-Match` ETag）：
    /// - 非强制时，若 15 分钟内刚收到过有效实时帧则跳过；
    /// - 均受 2 分钟最小防抖保护，且不打断正在下载/安装/已就绪状态。
    fn maybe_fallback_http_check(&mut self, ignore_live_freshness: bool, cx: &mut Context<Self>) {
        if !self.mode.checks_automatically() {
            return;
        }
        if matches!(
            self.state,
            UpdateState::Checking
                | UpdateState::Downloading { .. }
                | UpdateState::Installing(_)
                | UpdateState::Stranded(_)
        ) {
            return;
        }
        let now = Instant::now();
        if !ignore_live_freshness
            && self
                .last_live_frame_at
                .is_some_and(|at| now.saturating_duration_since(at) < LIVE_FRESH_WINDOW)
        {
            return;
        }
        if self
            .last_http_check_at
            .is_some_and(|at| now.saturating_duration_since(at) < HTTP_CHECK_COOLDOWN)
        {
            return;
        }
        self.last_http_check_at = Some(now);
        let etag = self.etag.clone();
        let Ok(handle) = self
            .tasks
            .read(cx)
            .service()
            .check_update_conditional(&self.feed, etag)
        else {
            return;
        };
        let show_checking = matches!(self.state, UpdateState::Idle);
        if show_checking {
            self.state = UpdateState::Checking;
            cx.notify();
        }
        self._work = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _closed = this.update(cx, |this, cx| {
                this._work = None;
                match result {
                    Ok(Ok(UpdateCheckOutcome::NotModified { etag })) => {
                        if etag.is_some() {
                            this.etag = etag;
                        }
                        if matches!(this.state, UpdateState::Checking) {
                            this.state = UpdateState::Latest;
                        }
                    }
                    Ok(Ok(UpdateCheckOutcome::Checked { release, etag })) => {
                        if etag.is_some() {
                            this.etag = etag;
                        }
                        match release {
                            Some(rel) => this.adopt_discovered_release(*rel, cx),
                            None if matches!(
                                this.state,
                                UpdateState::Idle | UpdateState::Checking
                            ) =>
                            {
                                this.state = UpdateState::Latest;
                            }
                            None => {}
                        }
                    }
                    Ok(Err(_)) | Err(_) => {
                        // 后台静默兜底失败不覆盖已有提示，仅把 Checking 退回 Idle
                        if matches!(this.state, UpdateState::Checking) {
                            this.state = UpdateState::Idle;
                        }
                    }
                }
                // 兜底检查期间若队列刚好变为空闲，清零 `_work` 后补触发一次静默预下载
                this.maybe_start_silent_prepare(cx);
                cx.notify();
            });
        }));
    }

    /// 用户手动点击「检查更新」：无视冷却与 ETag 缓存立即执行完整检查并如实展示结果或错误。
    pub fn check(&mut self, cx: &mut Context<Self>) {
        if !self.checkable() {
            return;
        }
        let handle = match self
            .tasks
            .read(cx)
            .service()
            .check_update_conditional(&self.feed, None)
        {
            Ok(handle) => handle,
            Err(error) => {
                self.fail(None, error, cx);
                return;
            }
        };
        self.last_http_check_at = Some(Instant::now());
        self.state = UpdateState::Checking;
        self._work = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _closed = this.update(cx, |this, cx| {
                this._work = None;
                match result {
                    Ok(Ok(UpdateCheckOutcome::NotModified { etag })) => {
                        if etag.is_some() {
                            this.etag = etag;
                        }
                        this.state = UpdateState::Latest;
                    }
                    Ok(Ok(UpdateCheckOutcome::Checked { release, etag })) => {
                        if etag.is_some() {
                            this.etag = etag;
                        }
                        match release {
                            Some(rel) => this.adopt_discovered_release(*rel, cx),
                            None => this.state = UpdateState::Latest,
                        }
                    }
                    Ok(Err(error)) => {
                        this.state = UpdateState::Failed {
                            release: None,
                            reason: Arc::new(error),
                        };
                    }
                    Err(error) => {
                        this.state = UpdateState::Failed {
                            release: None,
                            reason: Arc::new(solen_app::Error::Update(error.to_string())),
                        };
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn fail(&mut self, release: Option<Release>, reason: solen_app::Error, cx: &mut Context<Self>) {
        self.state = UpdateState::Failed {
            release,
            reason: Arc::new(reason),
        };
        self._work = None;
        cx.notify();
    }

    /// 趁任务队列空闲时在后台静默预下载并强制 `minisign` 验签，落盘进入 [`UpdateState::Ready`]。
    /// 不覆写运行中的应用，不弹窗打扰。
    fn maybe_start_silent_prepare(&mut self, cx: &mut Context<Self>) {
        if !self.mode.auto_prepares() || self.feed.managed_by.is_some() || self._work.is_some() {
            return;
        }
        let UpdateState::Available(release) = self.state.clone() else {
            return;
        };
        if release.package.is_none() {
            return;
        }
        if self.tasks.read(cx).busy() > 0 {
            return;
        }
        if let Some((failed_ver, failed_at)) = self.last_silent_fail
            && failed_ver == release.version
            && failed_at.elapsed() < SILENT_RETRY_COOLDOWN
        {
            return;
        }
        let Ok(download) = self
            .tasks
            .read(cx)
            .service()
            .download_update(&self.feed, &release)
        else {
            return;
        };
        self.state = UpdateState::Downloading {
            release: release.clone(),
            received: 0,
            silent: true,
        };
        let mut received = download.received;
        let done = download.done;
        self._work = Some(cx.spawn(async move |this, cx| {
            let progress = {
                let this = this.clone();
                cx.spawn(async move |cx| {
                    while received.changed().await.is_ok() {
                        let bytes = *received.borrow_and_update();
                        let alive = this.update(cx, |this, cx| {
                            if let UpdateState::Downloading { received, .. } = &mut this.state {
                                *received = bytes;
                                cx.notify();
                            }
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
            };
            let downloaded = done.await;
            drop(progress);
            let _closed = this.update(cx, |this, cx| {
                this._work = None;
                match downloaded {
                    Ok(Ok(downloaded)) => {
                        this.staged = Some(downloaded);
                        this.state = UpdateState::Ready(release);
                    }
                    Ok(Err(_)) | Err(_) => {
                        // 静默预下载失败不弹错打扰用户，退回 Available 并记录冷却，用户仍可手动重试
                        this.last_silent_fail = Some((release.version, Instant::now()));
                        this.state = UpdateState::Available(release);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 用户主动点击「更新并重启」：若已静默预下载就绪则直接安装重启，否则下载、验签、安装并重启。
    pub fn install(&mut self, cx: &mut Context<Self>) {
        if self.feed.managed_by.is_some() {
            return;
        }
        if matches!(
            self.state,
            UpdateState::Ready(_) | UpdateState::Installed(_)
        ) {
            self.apply_ready_and_restart(cx);
            return;
        }
        let release = match &self.state {
            UpdateState::Available(release)
            | UpdateState::Failed {
                release: Some(release),
                ..
            } => release.clone(),
            _ => return,
        };
        // 若此前已预下载并通过离线验签且安装包仍在磁盘上，直接复用免重下
        if let Some(staged) = self.staged.clone()
            && staged.version == release.version
            && staged.is_present()
        {
            self.install_downloaded(release, staged, cx);
            return;
        }
        let download = match self
            .tasks
            .read(cx)
            .service()
            .download_update(&self.feed, &release)
        {
            Ok(download) => download,
            Err(error) => {
                self.fail(Some(release), error, cx);
                return;
            }
        };
        self.state = UpdateState::Downloading {
            release: release.clone(),
            received: 0,
            silent: false,
        };
        let mut received = download.received;
        let done = download.done;
        self._work = Some(cx.spawn(async move |this, cx| {
            let progress = {
                let this = this.clone();
                cx.spawn(async move |cx| {
                    while received.changed().await.is_ok() {
                        let bytes = *received.borrow_and_update();
                        let alive = this.update(cx, |this, cx| {
                            if let UpdateState::Downloading { received, .. } = &mut this.state {
                                *received = bytes;
                                cx.notify();
                            }
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
            };
            let downloaded = done.await;
            drop(progress);
            let downloaded = match downloaded {
                Ok(Ok(downloaded)) => downloaded,
                Ok(Err(error)) => {
                    let _closed = this.update(cx, |this, cx| this.fail(Some(release), error, cx));
                    return;
                }
                Err(error) => {
                    let _closed = this.update(cx, |this, cx| {
                        this.fail(
                            Some(release),
                            solen_app::Error::Update(error.to_string()),
                            cx,
                        )
                    });
                    return;
                }
            };
            let _closed = this.update(cx, |this, cx| {
                this.install_downloaded(release, downloaded, cx);
            });
        }));
        cx.notify();
    }

    /// 对已下载并验签的安装包执行安装，完成后立即进入重启退出流程。
    fn install_downloaded(
        &mut self,
        release: Release,
        downloaded: Downloaded,
        cx: &mut Context<Self>,
    ) {
        let version = downloaded.version;
        self.staged = Some(downloaded.clone());
        self.state = UpdateState::Installing(version);
        let installing = self.tasks.read(cx).service().install_update(downloaded);
        self._work = Some(cx.spawn(async move |this, cx| {
            let installed = installing.await;
            let _closed = this.update(cx, |this, cx| match installed {
                Ok(Ok(restart)) => {
                    this.staged = None;
                    this.state = UpdateState::Installed(version);
                    this.restart = Some(restart);
                    this._work = None;
                    this.restart_now(cx);
                }
                Ok(Err(solen_app::Error::UpdateStranded(reason))) => {
                    this.staged = None;
                    this.tasks.update(cx, |tasks, cx| {
                        tasks.tell(
                            tr_format!(
                                "更新未完成：{reason}",
                                "更新未完成：{reason}",
                                "Update incomplete. {reason}"
                            ),
                            cx,
                        );
                    });
                    this.state = UpdateState::Stranded(reason);
                    this._work = None;
                    cx.notify();
                }
                Ok(Err(error)) => this.fail(Some(release), error, cx),
                Err(error) => this.fail(
                    Some(release),
                    solen_app::Error::Update(error.to_string()),
                    cx,
                ),
            });
        }));
        cx.notify();
    }

    /// 将已预下载就绪（或已安装）的新版本立即应用并重启；仅在无在途任务时立刻安装，
    /// 存在在途任务时请优先使用 [`Updates::set_restart_after_queue`] 或 [`Updates::pause_tasks_and_restart_ready`]，
    /// 避免在任务未安全停下前提前覆写运行中应用。
    pub fn apply_ready_and_restart(&mut self, cx: &mut Context<Self>) {
        self.restart_after_queue = false;
        if self.restart.is_some() {
            self.restart_now(cx);
            return;
        }
        if let UpdateState::Ready(release) = self.state.clone()
            && let Some(downloaded) = self.staged.clone()
        {
            self.install_downloaded(release, downloaded, cx);
        }
    }

    /// 先安全暂停排队与进行中的下载任务（直播录制调用安全停止并写出），待所有任务彻底落盘空闲后再执行安装并重启，
    /// 绝不强杀正在写盘或录制的任务，也不在任务未停下前提前覆写磁盘上的应用包。
    pub fn pause_tasks_and_restart_ready(&mut self, cx: &mut Context<Self>) {
        if self.ready_version().is_none() {
            return;
        }
        let busy = self.tasks.read(cx).busy();
        if busy == 0 {
            self.apply_ready_and_restart(cx);
            return;
        }
        self.restart_after_queue = true;
        self.tasks.update(cx, |tasks, _| {
            let service = tasks.service().clone();
            let mut queued = Vec::new();
            let mut active_pause = Vec::new();
            let mut active_stop = Vec::new();
            for row in tasks.rows() {
                match row.task.status {
                    solen_app::Status::Queued => queued.push(row.task.id),
                    solen_app::Status::Running | solen_app::Status::Preparing => {
                        if row.stoppable() {
                            active_stop.push(row.task.id);
                        } else {
                            active_pause.push(row.task.id);
                        }
                    }
                    _ => {}
                }
            }
            // 先暂停排队中任务，再停运行/准备中任务，避免释放槽位瞬间拉起排队任务
            for id in queued {
                service.pause(id);
            }
            for id in active_pause {
                service.pause(id);
            }
            for id in active_stop {
                service.stop(id);
            }
        });
        cx.notify();
    }

    /// 设置/取消「当前队列完成后自动重启更新」；开启时若队列已经空闲且无直播录制，立即触发重启更新。
    pub fn set_restart_after_queue(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.ready_version().is_none() {
            self.restart_after_queue = false;
            cx.notify();
            return;
        }
        self.restart_after_queue = enabled;
        if enabled {
            let (busy, recording) = {
                let t = self.tasks.read(cx);
                (t.busy(), t.recording())
            };
            if busy == 0 && !recording {
                self.restart_after_queue = false;
                self.apply_ready_and_restart(cx);
                return;
            }
        }
        cx.notify();
    }

    /// 装好后重启：照常退出（有任务在运行时问，同退出应用），退出不可撤回时打开新版本。还没装好时什么也不做。
    pub fn restart_now(&mut self, cx: &mut Context<Self>) {
        if self.restart.is_none() {
            return;
        }
        self.restarting = Some(self.tasks.read(cx).stays());
        cx.notify();
        crate::main_window::quit(cx);
    }
}
