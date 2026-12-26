//! macOS「完全磁盘访问权限」引导状态机与原生悬浮窗桥接（稿 `D1`、`D2`、`D3`）。
//!
//! - 仅当三条件同时满足时弹出原生非抢焦点悬浮窗（`NSPanel`）：
//!   1. 用户在插件设置中选择从浏览器读取登录信息、插件声明了 `browser-cookies` 权限；
//!   2. 插件访问浏览器数据目录被拒（`FailureKind::WebCookiesDenied`），任务停在失败；
//!   3. 用户主动点击失败页的「打开系统设置」。
//! - 用户关闭悬浮窗后绝不自动再弹；再次点击失败页的「打开系统设置」可重新显示。
//! - 完整支持「直接重新检查并继续」与「需要重新打开 Solen 才能生效 → 持久化一次性重试标记 → 重启后自动对原任务重试一次读取」双路径。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use gpui_kit::Task;
use gpui_kit::{App, AppContext as _, Context, Entity, Global, Subscription};
use solen_app::{FailureKind, Restart, Status, TaskId, WebProgress};
use solen_control::{DiskAccessGuideAction, DiskAccessGuideStatus};

use crate::signals::{Level, Message};
use crate::tasks::Tasks;
#[cfg(target_os = "macos")]
use crate::theme;

/// 系统设置里「隐私与安全性 → 完全磁盘访问权限」那一页。
#[cfg(target_os = "macos")]
const FULL_DISK_ACCESS_URL: &str =
    "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles";

/// 只受完全磁盘访问权限保护的目录（相对用户目录）：访问被拒时系统通常会把当前应用登记到设置页列表中。
#[cfg(target_os = "macos")]
const PROTECTED_PROBE_DIR: &str = "Library/Safari";

/// 随应用打包的 128×128 图标，用于原生悬浮窗内的可拖拽图标块与拖拽预览图。
#[cfg(target_os = "macos")]
const ICON_PNG: &[u8] = include_bytes!("../assets/icons/128.png");

/// 正在等待某次「重新检查并继续」结果的追踪状态。
#[derive(Debug, Clone, Copy)]
struct RecheckTrack {
    task_id: TaskId,
    /// 发起重检前任务行的 `since` 序号，用于区分旧的失败快照与本次重检后的新结果
    before_since: u64,
    /// 是否已经观测到 `row.resuming == true`（`Kind::Web` 异步读盘准备期，尚未真正调用 `service.resume`）
    saw_resuming: bool,
    /// 是否已经观测到任务状态真正离开失败进入运行/排队/准备态
    saw_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecheckOutcome {
    Removed,
    Resuming,
    StillActive,
    Succeeded,
    DeniedAgain(String),
    OtherFailure,
    OtherSettled,
    Aborted,
    Unchanged,
}

/// 已定稿网页视频任务正处于插件解析阶段（尚未拿到实际流开始下载或写入）。
fn is_web_resolving(row: &crate::tasks::Row) -> bool {
    row.task.spec.web().is_some()
        && row.task.status == Status::Running
        && matches!(row.web_progress, None | Some(WebProgress::Resolving))
}

/// 任务是否仍处于「完全磁盘访问权限」引导需要保留痕迹的状态（含失败态、重检排队/解析期）。
fn is_disk_access_tracked(row: &crate::tasks::Row) -> bool {
    row.resuming
        || matches!(row.task.status, Status::Preparing | Status::Queued)
        || is_web_resolving(row)
        || matches!(
            &row.task.status,
            Status::Failed(failure) if failure.kind == FailureKind::WebCookiesDenied
        )
}

/// 根据任务行最新快照判定当前「重新检查并继续」的阶段与结果。
fn classify_recheck(track: RecheckTrack, row: Option<&crate::tasks::Row>) -> RecheckOutcome {
    let Some(row) = row else {
        return RecheckOutcome::Removed;
    };
    if row.resuming {
        return RecheckOutcome::Resuming;
    }
    if matches!(row.task.status, Status::Preparing | Status::Queued) || is_web_resolving(row) {
        return RecheckOutcome::StillActive;
    }
    if matches!(
        row.task.status,
        Status::Running | Status::Waiting(_) | Status::Done
    ) {
        return RecheckOutcome::Succeeded;
    }
    if track.saw_active || row.since != track.before_since {
        match &row.task.status {
            Status::Failed(failure) if failure.kind == FailureKind::WebCookiesDenied => {
                RecheckOutcome::DeniedAgain(failure.message.clone())
            }
            Status::Failed(_) => RecheckOutcome::OtherFailure,
            _ => RecheckOutcome::OtherSettled,
        }
    } else if track.saw_resuming {
        RecheckOutcome::Aborted
    } else {
        RecheckOutcome::Unchanged
    }
}

/// 单个任务在失败页（稿 `D3`）上展示所需的权限引导状态快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskGuideState {
    /// 本会话内用户是否已点过该任务的「打开系统设置」
    pub opened: bool,
    /// 点过「重新检查并继续」后仍被拒时的系统原因原文
    pub recheck_denied: Option<String>,
    /// 是否已进入「需要重新打开 Solen 才能生效」提示态
    pub needs_relaunch: bool,
}

/// 全局权限引导管理器。
pub struct DiskAccessGuide {
    tasks: Entity<Tasks>,
    relaunch_retry_file: PathBuf,
    control_port: Option<u16>,
    opened_tasks: HashSet<TaskId>,
    recheck_denied: HashMap<TaskId, String>,
    needs_relaunch_tasks: HashSet<TaskId>,
    active_task: Option<TaskId>,
    rechecking: Option<RecheckTrack>,
    relaunch_pending: Option<(TaskId, u64, Restart)>,
    #[cfg(target_os = "macos")]
    _panel_events: Task<()>,
    #[cfg(target_os = "macos")]
    _reposition: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

struct Installed(Entity<DiskAccessGuide>);

impl Global for Installed {}

impl DiskAccessGuide {
    /// 安装全局权限引导状态机；须在 `Tasks` 建好后、`main_window::show` 前调用。
    pub fn install(
        tasks: Entity<Tasks>,
        relaunch_retry_file: PathBuf,
        control_port: Option<u16>,
        cx: &mut App,
    ) {
        let guide = cx.new(|cx| {
            #[cfg(target_os = "macos")]
            let panel_events = {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                solen_macos::set_guide_handler(move |event| {
                    let _closed = tx.send(event);
                });
                cx.spawn(async move |this, cx| {
                    while let Some(event) = rx.recv().await {
                        let alive = this.update(cx, |this: &mut DiskAccessGuide, cx| {
                            this.handle_panel_event(event, cx);
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
            };

            let watched = cx.observe(&tasks, |this: &mut Self, _, cx| {
                this.on_tasks_changed(cx);
            });
            let quitting = cx.on_app_quit(|this: &mut Self, cx| {
                this.on_app_quit(cx);
                async {}
            });

            DiskAccessGuide {
                tasks,
                relaunch_retry_file,
                control_port,
                opened_tasks: HashSet::new(),
                recheck_denied: HashMap::new(),
                needs_relaunch_tasks: HashSet::new(),
                active_task: None,
                rechecking: None,
                relaunch_pending: None,
                #[cfg(target_os = "macos")]
                _panel_events: panel_events,
                #[cfg(target_os = "macos")]
                _reposition: None,
                _subscriptions: [watched, quitting],
            }
        });
        cx.set_global(Installed(guide));
    }

    pub fn try_get(cx: &App) -> Option<Entity<DiskAccessGuide>> {
        cx.try_global::<Installed>().map(|g| g.0.clone())
    }

    /// 读取任务 `id` 在失败页 D3 上的引导状态快照。
    pub fn task_state(id: TaskId, cx: &App) -> TaskGuideState {
        let Some(guide) = Self::try_get(cx) else {
            return TaskGuideState::default();
        };
        let guide = guide.read(cx);
        TaskGuideState {
            opened: guide.opened_tasks.contains(&id),
            recheck_denied: guide.recheck_denied.get(&id).cloned(),
            needs_relaunch: guide.needs_relaunch_tasks.contains(&id),
        }
    }

    /// 查找与 `WebCookiesDenied` 任务关联的插件编号（`Kind::Web` 直接取 `web.plugin`，`Kind::Pending` 反查认领插件）。
    pub fn denied_plugin_id(tasks: &Tasks, id: TaskId) -> Option<String> {
        let row = tasks.row(id)?;
        if !matches!(
            &row.task.status,
            Status::Failed(failure) if failure.kind == FailureKind::WebCookiesDenied
        ) {
            return None;
        }
        let service = tasks.service();
        if let Some(web) = row.task.spec.web() {
            return Some(web.plugin.clone());
        }
        let plugins = service.plugins();
        let matched = service.match_plugins(&row.task.spec.url);
        matched
            .installed
            .into_iter()
            .find(|pid| {
                plugins.iter().any(|info| {
                    info.id == *pid
                        && info
                            .permissions
                            .contains(&solen_app::plugin::Permission::BrowserCookies)
                })
            })
            .or_else(|| {
                plugins
                    .into_iter()
                    .find(|info| {
                        info.enabled
                            && info
                                .permissions
                                .contains(&solen_app::plugin::Permission::BrowserCookies)
                    })
                    .map(|info| info.id)
            })
    }

    /// 主题或语言切换时调用：若原生悬浮窗正打开，原地热刷新配色与文案（绝不重弹已关闭的悬浮窗）。
    pub fn appearance_changed(cx: &mut App) {
        #[cfg(target_os = "macos")]
        if let Some(guide) = Self::try_get(cx) {
            guide.update(cx, |guide, cx| {
                if let Some(id) = guide.active_task
                    && solen_macos::is_guide_visible()
                {
                    let content = guide.build_content(id, cx);
                    solen_macos::update_guide(&content);
                }
            });
        }
        #[cfg(not(target_os = "macos"))]
        let _ = cx;
    }

    /// 启动完成后一次性消费重启自动重试标记：先删除标记文件，仅当原任务仍处于 `WebCookiesDenied` 时自动重试一次读取。
    pub fn consume_relaunch_retry(cx: &mut App) {
        let Some(guide) = Self::try_get(cx) else {
            return;
        };
        guide.update(cx, |guide, cx| {
            let task_id = match solen_app::take_relaunch_retry(&guide.relaunch_retry_file) {
                Ok(Some(id)) => id,
                Ok(None) => return,
                Err(reason) => {
                    guide.tasks.update(cx, |tasks, cx| {
                        tasks.tell(
                            tr_format!(
                                "未能恢复重启前的自动重试记录：{reason}",
                                "未能恢復重新啟動前的自動重試記錄：{reason}",
                                "Could not restore the post-relaunch retry record. {reason}"
                            ),
                            cx,
                        );
                    });
                    return;
                }
            };
            let eligible = guide.tasks.read(cx).row(task_id).is_some_and(|row| {
                matches!(
                    &row.task.status,
                    Status::Failed(failure) if failure.kind == FailureKind::WebCookiesDenied
                )
            });
            if !eligible {
                return;
            }
            guide.tasks.update(cx, |tasks, cx| {
                tasks.record_signal(task_id, Level::Info, Message::DiskAccessAutoRetried, cx);
                let _started = tasks.resume(task_id, cx);
            });
            crate::main_window::show_and_select(task_id, cx);
        });
    }

    /// 在失败页 D3 点击「打开系统设置」时调用。
    pub fn open_for_task(id: TaskId, cx: &mut App) {
        if let Some(guide) = Self::try_get(cx) {
            guide.update(cx, |guide, cx| {
                let _ignored = guide.open(id, true, cx);
            });
        }
    }

    /// 在失败页 D3 点击「重新检查并继续」时调用。
    pub fn recheck_task(id: TaskId, cx: &mut App) {
        if let Some(guide) = Self::try_get(cx) {
            guide.update(cx, |guide, cx| {
                let _ignored = guide.recheck(id, cx);
            });
        }
    }

    /// 在失败页 D3 点击「重新打开 Solen」时调用。
    pub fn relaunch_for_task(id: TaskId, cx: &mut App) {
        if let Some(guide) = Self::try_get(cx) {
            guide.update(cx, |guide, cx| {
                let _ignored = guide.relaunch(id, cx);
            });
        }
    }

    /// 在失败页 D3 点击「改用内置网页登录」时调用。
    pub fn switch_task_to_login(id: TaskId, cx: &mut App) {
        if let Some(guide) = Self::try_get(cx) {
            guide.update(cx, |guide, cx| {
                let _ignored = guide.switch_to_login(id, cx);
            });
        }
    }

    /// 响应控制协议 `app.diskAccessGuide` 请求。
    pub fn handle_control(
        action: DiskAccessGuideAction,
        cx: &mut App,
    ) -> Result<DiskAccessGuideStatus, String> {
        let Some(guide) = Self::try_get(cx) else {
            return Err("权限引导模块尚未初始化".to_owned());
        };
        guide.update(cx, |guide, cx| match action {
            DiskAccessGuideAction::Status => Ok(guide.snapshot(cx)),
            DiskAccessGuideAction::Open {
                task,
                open_system_settings,
            } => {
                guide.open(task, open_system_settings, cx)?;
                Ok(guide.snapshot(cx))
            }
            DiskAccessGuideAction::Close => {
                guide.close_panel();
                cx.notify();
                Ok(guide.snapshot(cx))
            }
            DiskAccessGuideAction::Recheck => {
                let id = guide
                    .active_task
                    .ok_or_else(|| "当前没有打开的权限引导任务".to_owned())?;
                guide.recheck(id, cx)?;
                Ok(guide.snapshot(cx))
            }
            DiskAccessGuideAction::SwitchToLogin => {
                let id = guide
                    .active_task
                    .ok_or_else(|| "当前没有打开的权限引导任务".to_owned())?;
                guide.switch_to_login(id, cx)?;
                Ok(guide.snapshot(cx))
            }
            DiskAccessGuideAction::Relaunch => {
                let id = guide
                    .active_task
                    .ok_or_else(|| "当前没有打开的权限引导任务".to_owned())?;
                guide.relaunch(id, cx)?;
                Ok(guide.snapshot(cx))
            }
        })
    }

    fn snapshot(&self, cx: &App) -> DiskAccessGuideStatus {
        let supported = cfg!(target_os = "macos");
        #[cfg(target_os = "macos")]
        let open = solen_macos::is_guide_visible();
        #[cfg(not(target_os = "macos"))]
        let open = false;
        #[cfg(target_os = "macos")]
        let window_number = solen_macos::guide_window_number().map(|n| n as i64);
        #[cfg(not(target_os = "macos"))]
        let window_number = None;

        let focus_id = self.active_task;
        let denied_reason = focus_id.and_then(|id| {
            self.recheck_denied.get(&id).cloned().or_else(|| {
                self.tasks
                    .read(cx)
                    .row(id)
                    .and_then(|row| match &row.task.status {
                        Status::Failed(failure)
                            if failure.kind == FailureKind::WebCookiesDenied =>
                        {
                            Some(failure.message.clone())
                        }
                        _ => None,
                    })
            })
        });
        DiskAccessGuideStatus {
            supported,
            open,
            task_id: focus_id,
            needs_relaunch: focus_id.is_some_and(|id| self.needs_relaunch_tasks.contains(&id)),
            denied_reason,
            draggable_app_path: app_bundle().map(|path| path.display().to_string()),
            opened_system_settings: focus_id.is_some_and(|id| self.opened_tasks.contains(&id)),
            window_number,
        }
    }

    fn verify_eligible(&self, id: TaskId, cx: &App) -> Result<(), String> {
        if !cfg!(target_os = "macos") {
            return Err("当前平台不支持 macOS 完全磁盘访问权限引导".to_owned());
        }
        let tasks = self.tasks.read(cx);
        let Some(row) = tasks.row(id) else {
            return Err(format!("找不到任务 {}", id.0));
        };
        let is_denied = matches!(
            &row.task.status,
            Status::Failed(failure) if failure.kind == FailureKind::WebCookiesDenied
        );
        if !is_denied {
            return Err("该任务当前未因浏览器登录信息权限被拒而失败".to_owned());
        }
        Ok(())
    }

    fn open(
        &mut self,
        id: TaskId,
        open_system_settings: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.verify_eligible(id, cx)?;
        self.opened_tasks.insert(id);
        self.active_task = Some(id);
        self.tasks.update(cx, |tasks, cx| {
            tasks.record_signal(id, Level::Info, Message::OpenedDiskAccessSettings, cx);
        });
        #[cfg(target_os = "macos")]
        {
            if open_system_settings {
                if let Some(home) = dirs::home_dir() {
                    let _probed = std::fs::read_dir(home.join(PROTECTED_PROBE_DIR));
                }
                cx.open_url(FULL_DISK_ACCESS_URL);
            }
            let content = self.build_content(id, cx);
            solen_macos::show_guide(&content);
            if open_system_settings {
                self._reposition = Some(cx.spawn(async move |this, cx| {
                    for delay_ms in [350u64, 900u64] {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(delay_ms))
                            .await;
                        let alive = this.update(cx, |_, _| {
                            solen_macos::reposition_guide_beside_settings();
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                }));
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = open_system_settings;
        cx.notify();
        Ok(())
    }

    fn close_panel(&mut self) {
        #[cfg(target_os = "macos")]
        solen_macos::hide_guide();
        self.active_task = None;
    }

    fn recheck(&mut self, id: TaskId, cx: &mut Context<Self>) -> Result<(), String> {
        self.verify_eligible(id, cx)?;
        let before_since = self
            .tasks
            .read(cx)
            .row(id)
            .map(|row| row.since)
            .ok_or_else(|| format!("找不到任务 {}", id.0))?;
        let started = self.tasks.update(cx, |tasks, cx| tasks.resume(id, cx));
        if !started {
            return Err("任务当前无法重新检查".to_owned());
        }
        self.rechecking = Some(RecheckTrack {
            task_id: id,
            before_since,
            saw_resuming: false,
            saw_active: false,
        });
        #[cfg(target_os = "macos")]
        if self.active_task == Some(id) && solen_macos::is_guide_visible() {
            let content = self.build_content(id, cx);
            solen_macos::update_guide(&content);
        }
        cx.notify();
        Ok(())
    }

    fn switch_to_login(&mut self, id: TaskId, cx: &mut Context<Self>) -> Result<(), String> {
        self.verify_eligible(id, cx)?;
        self.rechecking = None;
        self.close_panel();
        self.tasks.update(cx, |tasks, cx| tasks.open_page(id, cx));
        // 延迟到当前窗口更新周期结束后再激活/选中，避免从主窗口 D3 同步触发时重入正被取出的 Window
        cx.defer(move |cx| crate::main_window::show_and_select(id, cx));
        cx.notify();
        Ok(())
    }

    fn relaunch(&mut self, id: TaskId, cx: &mut Context<Self>) -> Result<(), String> {
        self.verify_eligible(id, cx)?;
        let restart = Restart::relaunch_current(self.control_port)
            .map_err(|error| crate::i18n::error(&error))?;
        solen_app::write_relaunch_retry(&self.relaunch_retry_file, id)?;
        let stays = self.tasks.read(cx).stays();
        self.relaunch_pending = Some((id, stays, restart));
        self.rechecking = None;
        self.close_panel();
        cx.notify();
        // 延迟到当前窗口更新周期结束后再调用 quit，保证 may_quit 可正常访问主窗口并展示退出确认
        cx.defer(crate::main_window::quit);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn handle_panel_event(&mut self, event: solen_macos::GuideEvent, cx: &mut Context<Self>) {
        match event {
            solen_macos::GuideEvent::Closed => {
                // 忽略在重新打开悬浮窗之前排队残留的旧关闭事件；关闭仅解绑悬浮窗，不中止进行中的重检
                if solen_macos::is_guide_visible() {
                    return;
                }
                self.active_task = None;
                cx.notify();
            }
            solen_macos::GuideEvent::Recheck => {
                if let Some(id) = self.active_task
                    && let Err(reason) = self.recheck(id, cx)
                {
                    self.tasks.update(cx, |tasks, cx| tasks.tell(reason, cx));
                }
            }
            solen_macos::GuideEvent::Relaunch => {
                if let Some(id) = self.active_task
                    && let Err(reason) = self.relaunch(id, cx)
                {
                    self.tasks.update(cx, |tasks, cx| tasks.tell(reason, cx));
                }
            }
            solen_macos::GuideEvent::SwitchToLogin => {
                if let Some(id) = self.active_task
                    && let Err(reason) = self.switch_to_login(id, cx)
                {
                    self.tasks.update(cx, |tasks, cx| tasks.tell(reason, cx));
                }
            }
        }
    }

    fn on_tasks_changed(&mut self, cx: &mut Context<Self>) {
        let stays = self.tasks.read(cx).stays();
        if let Some((_, expected_stays, _)) = &self.relaunch_pending
            && *expected_stays != stays
        {
            // 用户在退出确认中选择了「留下」，取消自动重启并清掉重试标记
            self.relaunch_pending = None;
            let _cleared = solen_app::clear_relaunch_retry(&self.relaunch_retry_file);
        }

        if let Some(mut track) = self.rechecking {
            let id = track.task_id;
            let outcome = classify_recheck(track, self.tasks.read(cx).row(id));
            match outcome {
                RecheckOutcome::Removed => {
                    self.rechecking = None;
                    if self.active_task == Some(id) {
                        self.close_panel();
                    }
                }
                RecheckOutcome::Resuming => {
                    track.saw_resuming = true;
                    self.rechecking = Some(track);
                }
                RecheckOutcome::StillActive => {
                    track.saw_active = true;
                    self.rechecking = Some(track);
                }
                RecheckOutcome::Succeeded => {
                    self.rechecking = None;
                    self.recheck_denied.remove(&id);
                    self.needs_relaunch_tasks.remove(&id);
                    if self.active_task == Some(id) {
                        self.close_panel();
                    }
                    cx.defer(move |cx| crate::main_window::show_and_select(id, cx));
                }
                RecheckOutcome::DeniedAgain(reason) => {
                    self.rechecking = None;
                    self.opened_tasks.insert(id);
                    self.recheck_denied.insert(id, reason);
                    self.needs_relaunch_tasks.insert(id);
                    self.tasks.update(cx, |tasks, cx| {
                        tasks.record_signal(id, Level::Warn, Message::DiskAccessRecheckDenied, cx);
                    });
                    #[cfg(target_os = "macos")]
                    if self.active_task == Some(id) && solen_macos::is_guide_visible() {
                        let content = self.build_content(id, cx);
                        solen_macos::update_guide(&content);
                    }
                }
                RecheckOutcome::OtherFailure => {
                    // 已不是权限被拒（可能已通过权限读取，遇到网站登录或网络错误）：关闭悬浮窗并回前台
                    self.rechecking = None;
                    self.recheck_denied.remove(&id);
                    self.needs_relaunch_tasks.remove(&id);
                    if self.active_task == Some(id) {
                        self.close_panel();
                    }
                    cx.defer(move |cx| crate::main_window::show_and_select(id, cx));
                }
                RecheckOutcome::OtherSettled | RecheckOutcome::Aborted => {
                    self.rechecking = None;
                    #[cfg(target_os = "macos")]
                    if self.active_task == Some(id) && solen_macos::is_guide_visible() {
                        let content = self.build_content(id, cx);
                        solen_macos::update_guide(&content);
                    }
                }
                RecheckOutcome::Unchanged => {}
            }
        } else if let Some(id) = self.active_task {
            // 外部操作（如在主窗口直接放弃/重试成功/切换登录）使任务离开引导追踪态时自动收起悬浮窗
            let keep = self
                .tasks
                .read(cx)
                .row(id)
                .is_some_and(|row| !row.logging_in() && is_disk_access_tracked(row));
            if !keep {
                self.close_panel();
            }
        }

        // 清理已移除或已成功恢复任务的痕迹
        let retain_ids: HashSet<TaskId> = {
            let tasks = self.tasks.read(cx);
            self.opened_tasks
                .iter()
                .copied()
                .filter(|id| tasks.row(*id).is_some_and(is_disk_access_tracked))
                .collect()
        };
        self.opened_tasks = retain_ids;
        self.recheck_denied
            .retain(|id, _| self.opened_tasks.contains(id));
        self.needs_relaunch_tasks
            .retain(|id| self.opened_tasks.contains(id));
    }

    fn on_app_quit(&mut self, cx: &mut Context<Self>) {
        let stays = self.tasks.read(cx).stays();
        if let Some((_, expected_stays, restart)) = self.relaunch_pending.take() {
            if expected_stays == stays {
                #[cfg(target_os = "macos")]
                solen_macos::hide_guide();
                let _spawned = restart.spawn();
                return;
            }
            // 退出确认曾被取消（含经由 Shell::released 未触发 on_tasks_changed 的情形）：清掉残留标记
            let _cleared = solen_app::clear_relaunch_retry(&self.relaunch_retry_file);
        }
        // 若用户在系统设置弹出的「退出并重新打开」系统对话框中确认重开，悬浮窗此刻仍指向该任务：
        // 写下一次性重试标记，新实例启动后自动对原任务重试一次读取。
        #[cfg(target_os = "macos")]
        if let Some(id) = self.active_task
            && solen_macos::is_guide_visible()
            && self.verify_eligible(id, cx).is_ok()
        {
            let _saved = solen_app::write_relaunch_retry(&self.relaunch_retry_file, id);
            solen_macos::hide_guide();
        }
    }

    #[cfg(target_os = "macos")]
    fn build_content(&self, id: TaskId, cx: &App) -> solen_macos::GuideContent {
        let palette = match theme::current() {
            theme::Theme::Eclipse => solen_macos::GuidePalette {
                bg: 0x04060A,
                ink: 0xEEF1F6,
                accent: 0x5BE7F5,
                on_accent: 0x04141A,
                warn: 0xFFAC60,
            },
            theme::Theme::BloodMoon => solen_macos::GuidePalette {
                bg: 0x090504,
                ink: 0xF7F0EA,
                accent: 0xFF7C4A,
                on_accent: 0x200A04,
                warn: 0xFFD870,
            },
        };
        let drag_app_path = app_bundle();
        let busy = self.rechecking.is_some_and(|track| track.task_id == id);
        let needs_relaunch = self.needs_relaunch_tasks.contains(&id);
        let denied_reason = self.recheck_denied.get(&id).cloned();

        let drag_hint = if drag_app_path.is_some() {
            tr!("拖到列表中", "拖到清單中", "Drag into the list").to_owned()
        } else {
            tr!(
                "当前非 Solen.app 运行，请用列表下方的 ＋ 选择",
                "目前非 Solen.app 執行，請使用清單下方的 ＋ 選取",
                "Not running from Solen.app. Use ＋ below the list."
            )
            .to_owned()
        };

        let warning = match (denied_reason, needs_relaunch) {
            (Some(reason), true) => {
                let reason = reason.trim_end_matches(['.', '。']);
                Some(tr_format!(
                    "仍无法读取：{reason}。需要重新打开 Solen 才能生效。",
                    "仍無法讀取：{reason}。需要重新開啟 Solen 才能生效。",
                    "Still denied: {reason}. Reopen Solen for the change to take effect."
                ))
            }
            (Some(reason), false) => Some(tr_format!(
                "仍无法读取：{reason}",
                "仍無法讀取：{reason}",
                "Still denied: {reason}"
            )),
            (None, true) => Some(
                tr!(
                    "需要重新打开 Solen 才能生效",
                    "需要重新開啟 Solen 才能生效",
                    "Reopen Solen for this permission to take effect"
                )
                .to_owned(),
            ),
            (None, false) => None,
        };

        let primary_label = if busy {
            tr!("正在重新检查…", "正在重新檢查…", "Checking again…").to_owned()
        } else if needs_relaunch {
            tr!("重新打开 Solen", "重新開啟 Solen", "Reopen Solen").to_owned()
        } else {
            tr!("重新检查并继续", "重新檢查並繼續", "Check again & continue").to_owned()
        };

        let secondary_recheck_label = (needs_relaunch && !busy)
            .then(|| tr!("重新检查并继续", "重新檢查並繼續", "Check again & continue").to_owned());

        let _ = cx;
        solen_macos::GuideContent {
            palette,
            title: tr!(
                "允许 Solen 读取浏览器的登录信息",
                "允許 Solen 讀取瀏覽器的登入資訊",
                "Allow browser sign-in access"
            )
            .to_owned(),
            close_tooltip: tr!("关闭", "關閉", "Close").to_owned(),
            step_heading: tr!(
                "把 Solen 拖到左侧列表中，并打开它的开关",
                "將 Solen 拖到左側清單中，並開啟它的開關",
                "Drag Solen into the list, then turn on its switch"
            )
            .to_owned(),
            app_name: "Solen".to_owned(),
            drag_hint,
            alt_hint: tr!(
                "列表里已有 Solen 时直接打开开关；也可以点列表下方的 ＋，在「应用程序」中选择 Solen。",
                "清單裡已有 Solen 時直接開啟開關；也可以點一下清單下方的 ＋，在「應用程式」中選取 Solen。",
                "If Solen is already listed, turn on its switch. You can also click ＋ below the list and choose Solen in Applications."
            )
            .to_owned(),
            scope_note: tr!(
                "授权对象是 Solen 整个应用，完全磁盘访问权限可读取浏览器数据以外的文件，Solen 运行的插件同样获得。可随时在这里关闭。",
                "授權對象是 Solen 整個應用程式，完整磁碟存取權可讀取瀏覽器資料以外的檔案，Solen 執行的外掛同樣會取得。可隨時在這裡關閉。",
                "Permission applies to Solen as a whole and reaches beyond browser data, including plugins it runs. You can turn it off here anytime."
            )
            .to_owned(),
            warning,
            primary_label,
            primary_is_relaunch: needs_relaunch,
            primary_busy: busy,
            secondary_recheck_label,
            builtin_login_label: tr!(
                "改用内置网页登录",
                "改用內建網頁登入",
                "Sign in with built-in browser"
            )
            .to_owned(),
            drag_app_path,
            icon_png: ICON_PNG,
        }
    }
}

/// 本应用的 `.app` 包（可执行文件位于 `<包>/Contents/MacOS/` 内）；开发态裸二进制运行时为 `None`。
pub fn app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    app_bundle_from_exe(&exe)
}

fn app_bundle_from_exe(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|dir| dir.extension().is_some_and(|ext| ext == "app"))
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use solen_app::{Failure, Kind, WebSpec, web};

    use super::*;
    use crate::tasks::sample::row;

    fn web_row(status: Status, progress: Option<WebProgress>) -> crate::tasks::Row {
        let mut r = row(status, false, None);
        r.task.spec.kind = Kind::Web(WebSpec {
            extractor: "Demo".to_owned(),
            video_id: "1".to_owned(),
            video: None,
            audio: None,
            container: web::Container::Mp4,
            path: PathBuf::from("/tmp/demo.mp4"),
            plugin: "probe".to_owned(),
            subtitles: Vec::new(),
            subtitle_delivery: solen_app::SubtitleDelivery::Embed,
        });
        r.web_progress = progress;
        r
    }

    #[test]
    fn app_bundle_extracts_dot_app_ancestor_and_ignores_bare_binary() {
        assert_eq!(
            app_bundle_from_exe(Path::new("/Applications/Solen.app/Contents/MacOS/solen")),
            Some(PathBuf::from("/Applications/Solen.app"))
        );
        assert_eq!(
            app_bundle_from_exe(Path::new("/Users/dev/target/release/solen")),
            None
        );
    }

    #[test]
    fn web_recheck_stays_active_during_queued_and_resolving_and_handles_abort() {
        let track = RecheckTrack {
            task_id: TaskId(1),
            before_since: 10,
            saw_resuming: false,
            saw_active: false,
        };

        // Web 任务在异步 inspect 阶段只置 resuming，不进入 saw_active
        let mut r = web_row(
            Status::Failed(Failure {
                kind: FailureKind::WebCookiesDenied,
                message: "denied".to_owned(),
                detail: None,
            }),
            None,
        );
        r.since = 10;
        r.resuming = true;
        assert_eq!(classify_recheck(track, Some(&r)), RecheckOutcome::Resuming);
        assert!(is_disk_access_tracked(&r));

        // 若 inspect 后 service.resume 失败导致 resuming 复原且状态未变：应判 Aborted 而非 DeniedAgain
        r.resuming = false;
        let after_resuming = RecheckTrack {
            saw_resuming: true,
            ..track
        };
        assert_eq!(
            classify_recheck(after_resuming, Some(&r)),
            RecheckOutcome::Aborted
        );

        // 排队与 Running+Resolving 期间既不判成功，也不会被清出 tracked 集合
        r.task.status = Status::Queued;
        assert_eq!(
            classify_recheck(after_resuming, Some(&r)),
            RecheckOutcome::StillActive
        );
        assert!(is_disk_access_tracked(&r));

        r.task.status = Status::Running;
        r.web_progress = None;
        assert_eq!(
            classify_recheck(after_resuming, Some(&r)),
            RecheckOutcome::StillActive
        );
        assert!(is_disk_access_tracked(&r));

        r.web_progress = Some(WebProgress::Resolving);
        assert_eq!(
            classify_recheck(after_resuming, Some(&r)),
            RecheckOutcome::StillActive
        );
        assert!(is_disk_access_tracked(&r));

        // 真正进入下载传输后才判 Succeeded
        r.web_progress = Some(WebProgress::Fetching {
            part: 0,
            parts: 1,
            bytes: 128,
            total: Some(1024),
            received: 128,
        });
        assert_eq!(
            classify_recheck(
                RecheckTrack {
                    saw_active: true,
                    ..after_resuming
                },
                Some(&r)
            ),
            RecheckOutcome::Succeeded
        );
        assert!(!is_disk_access_tracked(&r));

        // 解析阶段再次遭遇 WebCookiesDenied 应准确判为 DeniedAgain
        r.task.status = Status::Failed(Failure {
            kind: FailureKind::WebCookiesDenied,
            message: "Chrome denied again".to_owned(),
            detail: None,
        });
        r.web_progress = None;
        assert_eq!(
            classify_recheck(
                RecheckTrack {
                    saw_active: true,
                    ..after_resuming
                },
                Some(&r)
            ),
            RecheckOutcome::DeniedAgain("Chrome denied again".to_owned())
        );
    }
}
