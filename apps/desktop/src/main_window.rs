//! 主窗口与它背后的任务状态。[`Tasks`] 由这里持有到应用退出，主窗口关掉后任务照常进行；点托盘、程序坞或再次打开
//! 应用时重新打开窗口（或带到前面）。退出应用的请求（托盘、macOS 的程序坞与菜单、注销、关机）也从这里进来。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, BorrowAppContext as _, Bounds, Context, Entity, Global,
    Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, point, px,
    size,
};
use solen_app::Settings;
use solen_instance::Handoff;
use tokio::sync::mpsc;

use crate::clipboard::{ClipboardMonitor, ClipboardPollOutcome, ClipboardSuppression};
use crate::notifications::{NotificationTarget, NotificationTracker, dispatch_native};
use crate::pages::Host;
use crate::player::Player;
use crate::shell::{By, Leave, MIN_HEIGHT, MIN_WIDTH, Shell};
use crate::tasks::{Departure, Quit, Tasks, TasksEvent};
use crate::theme;
use crate::tray::{Action, Tray};
use crate::ui::TITLE_HEIGHT;
use crate::updates::Updates;

type OpenWaiter = Box<dyn FnOnce(Result<(AnyWindowHandle, Entity<Shell>), String>, &mut App)>;

/// 正在异步打开主窗口的在途任务与等待队列（避免并发触发多次 `open_window`）。
struct Opening {
    _task: gpui_kit::Task<()>,
    /// 任一在途请求要求将应用与主窗口带到前台时置为真，建窗完成后统一激活
    activate: bool,
    waiters: Vec<OpenWaiter>,
}

/// 任务状态、更新与开着的主窗口（同时最多一个；Shell 已释放即窗口已关）。
struct MainWindow {
    tasks: Entity<Tasks>,
    /// 服务开内置网页的一端：每次开主窗口时接上它
    pages: Arc<Host>,
    /// 应用级内置边下边播播放器（不随左栏任务切换或主窗口收进托盘中断）
    player: Entity<Player>,
    updates: Entity<Updates>,
    last_proxy: hs_m3u8_core::Proxy,
    clipboard: ClipboardMonitor,
    clipboard_poll: Option<gpui_kit::Task<()>>,
    notify_tx: mpsc::UnboundedSender<NotificationTarget>,
    _notify_rx: gpui_kit::Task<()>,
    _notify_observe: Subscription,
    _player_quit: Subscription,
    _external_urls_rx: gpui_kit::Task<()>,
    open: Option<(AnyWindowHandle, WeakEntity<Shell>)>,
    opening: Option<Opening>,
}

/// 独立的后台通知状态，避免在高频刷新时克隆任务列表。
struct NotificationState(NotificationTracker);

impl Global for NotificationState {}

struct ExternalUrlQueue {
    tx: Option<mpsc::UnboundedSender<Vec<String>>>,
    pending: Vec<Vec<String>>,
}

static EXTERNAL_URL_QUEUE: Mutex<ExternalUrlQueue> = Mutex::new(ExternalUrlQueue {
    tx: None,
    pending: Vec::new(),
});

/// 接收操作系统（如 macOS Dock 拖入 `.torrent` / `.webloc` / 链接或协议唤起）转交来的 URL 列表。
/// 若主窗口尚未安装（冷启动阶段），暂存到待处理队列，待 `install` 就绪后立即转发。
pub fn queue_external_urls(urls: Vec<String>) {
    if urls.is_empty() {
        return;
    }
    if let Ok(mut guard) = EXTERNAL_URL_QUEUE.lock() {
        if let Some(tx) = guard.tx.as_ref() {
            let _ = tx.send(urls);
        } else {
            guard.pending.push(urls);
        }
    }
}

impl Global for MainWindow {}

/// 主窗口：标题栏透明，顶栏由应用自己画（红绿灯嵌在顶栏里）。
pub fn options(cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1440.), px(900.)),
            cx,
        ))),
        window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some("Solen".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(20.), px(TITLE_HEIGHT / 2. - 6.))),
        }),
        ..TitleBar::window_options()
    }
}

/// 接管 `tasks`、`pages`（已注册给服务）与 `updates` 到应用退出，并把后打开的实例转交来的交给主窗口；之后才能开主窗口。
pub fn install(tasks: Entity<Tasks>, pages: Arc<Host>, updates: Entity<Updates>, cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        cx.on_action(|_: &OpenMain, cx| reopen(cx));
        cx.on_action(|_: &QuitApp, cx| quit(cx));
        menus(cx);
    }
    cx.subscribe(&tasks, |_, event: &TasksEvent, cx| match event {
        TasksEvent::HandedOver(handoff) => hand_over(handoff.clone(), cx),
        TasksEvent::Configured(settings) => configured(settings, cx),
        TasksEvent::BrowserUi(action) => match *action {
            crate::native_messaging::BrowserUiAction::HintUpdateVersion(version) => {
                if let Some(updates) = self::updates(cx) {
                    updates.update(cx, |u, cx| u.hint_newer_version(version, cx));
                }
            }
            other => {
                let action = other;
                show(None, cx, move |opened, cx| {
                    let Ok((window, shell)) = opened else {
                        return;
                    };
                    match action {
                        crate::native_messaging::BrowserUiAction::Activate
                        | crate::native_messaging::BrowserUiAction::HintUpdateVersion(_) => {}
                        crate::native_messaging::BrowserUiAction::OpenBrowserSettings => {
                            let _ = window.update(cx, |_, window, cx| {
                                shell.update(cx, |shell, cx| {
                                    shell.open_browser_settings(window, cx);
                                });
                            });
                        }
                        crate::native_messaging::BrowserUiAction::SelectTask(id) => {
                            let _ = window.update(cx, |_, window, cx| {
                                shell.update(cx, |shell, cx| {
                                    shell.show_browser_task(id, window, cx)
                                });
                            });
                        }
                        crate::native_messaging::BrowserUiAction::SelectBatch(batch_id) => {
                            let _ = window.update(cx, |_, window, cx| {
                                shell.update(cx, |shell, cx| {
                                    shell.show_browser_batch(batch_id, window, cx);
                                });
                            });
                        }
                    }
                });
            }
        },
        TasksEvent::PluginsChanged
        | TasksEvent::PluginBrowserCookiesApplied { .. }
        | TasksEvent::PluginReposChanged
        | TasksEvent::BrowserChanged
        | TasksEvent::ToolboxChanged
        | TasksEvent::TranscodeChanged
        | TasksEvent::TranscodeConfigChanged
        | TasksEvent::PostprocessChanged
        | TasksEvent::PostprocessPresetsChanged
        | TasksEvent::LiveReservationChanged
        | TasksEvent::BatchCreated { .. }
        | TasksEvent::VideoStateChanged => {}
    })
    .detach();
    let (monitor, initial_proxy) = {
        let s = tasks.read(cx).settings();
        (s.clipboard_monitor, s.proxy.clone())
    };
    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
    let notify_task = cx.spawn(async move |cx| {
        while let Some(target) = notify_rx.recv().await {
            cx.update(|cx| focus_notification_target(target, cx));
        }
    });
    let (ext_tx, mut ext_rx) = mpsc::unbounded_channel::<Vec<String>>();
    if let Ok(mut guard) = EXTERNAL_URL_QUEUE.lock() {
        for urls in std::mem::take(&mut guard.pending) {
            let _ = ext_tx.send(urls);
        }
        guard.tx = Some(ext_tx);
    }
    let ext_task = cx.spawn(async move |cx| {
        while let Some(urls) = ext_rx.recv().await {
            cx.update(|cx| handle_external_urls(urls, cx));
        }
    });
    let player = {
        let data_dir = tasks.read(cx).data_dir().to_path_buf();
        let theme = theme::current();
        let lang = crate::i18n::current();
        cx.new(|_| Player::new(&data_dir, theme, lang))
    };
    let player_for_quit = player.clone();
    let player_quit = cx.on_app_quit(move |cx| {
        player_for_quit.update(cx, |p, _| p.shutdown_blocking());
        async {}
    });
    let player_for_observe = player.clone();
    let notify_observe = cx.observe(&tasks, move |tasks_entity, cx| {
        poll_notifications(&tasks_entity, cx);
        sync_player_with_tasks(&tasks_entity, &player_for_observe, cx);
    });
    cx.set_global(NotificationState(NotificationTracker::new()));
    cx.set_global(MainWindow {
        tasks,
        pages,
        player,
        updates,
        last_proxy: initial_proxy,
        clipboard: ClipboardMonitor::new(),
        clipboard_poll: None,
        notify_tx,
        _notify_rx: notify_task,
        _notify_observe: notify_observe,
        _player_quit: player_quit,
        _external_urls_rx: ext_task,
        open: None,
        opening: None,
    });
    monitor_clipboard(monitor, cx);
}

fn is_in_background(cx: &mut App) -> bool {
    let Some((handle, _)) = find(cx) else {
        return true;
    };
    handle
        .update(cx, |_, window, _| !window.is_window_active())
        .unwrap_or(true)
}

fn poll_notifications(tasks_entity: &Entity<Tasks>, cx: &mut App) {
    let Some(tx) = cx.try_global::<MainWindow>().map(|m| m.notify_tx.clone()) else {
        return;
    };
    let in_background = is_in_background(cx);
    let notices = cx.update_global::<NotificationState, _>(|state, cx| {
        let tasks_read = tasks_entity.read(cx);
        let enabled = tasks_read.settings().system_notifications;
        let task_ptrs: Vec<&solen_app::Task> = tasks_read.rows().iter().map(|r| &r.task).collect();
        let batch_ptrs: Vec<&solen_app::Batch> = tasks_read.batches().iter().collect();
        state.0.poll(
            &task_ptrs,
            &batch_ptrs,
            enabled,
            in_background,
            Instant::now(),
        )
    });
    for notice in notices {
        dispatch_native(notice, tx.clone());
    }
}

/// 同步内置播放窗与任务状态：
/// 1. 若动态 HLS 边下边播期间任务刚完成，自动保留进度无缝切流到成品 Range 流；
/// 2. 当任务被移除、进入放弃中/放弃未完成，或经桌面端/控制协议取消勾选了当前播放的 BT 文件导致流令牌被吊销时，优雅关闭内置播放窗。
fn sync_player_with_tasks(tasks_entity: &Entity<Tasks>, player: &Entity<Player>, cx: &mut App) {
    let Some(snap) = player.read(cx).snapshot().cloned() else {
        return;
    };
    let Some(task_id) = snap.task_id else {
        // 远端影视在线秒播不绑定本地下载任务，绝不随任务队列变动误关播放窗
        return;
    };
    let upgrade = {
        let tasks_read = tasks_entity.read(cx);
        if snap.is_dynamic_hls
            && let Some(row) = tasks_read.row(task_id)
            && !row.discarding
            && row.task.status == solen_app::Status::Done
            && let Ok(target) = tasks_read.service().stream_url(task_id, None)
        {
            let title = if !row.task.spec.title.trim().is_empty() {
                row.task.spec.title.clone()
            } else {
                row.file_name.clone()
            };
            Some((target.url, title))
        } else {
            None
        }
    };
    if let Some((url, title)) = upgrade {
        player.update(cx, |p, cx| p.upgrade_to_finished_stream(url, title, cx));
        return;
    }
    let invalid = {
        let tasks_read = tasks_entity.read(cx);
        match tasks_read.row(task_id) {
            None => true,
            Some(row) => {
                row.discarding
                    || row.task.status == solen_app::Status::DiscardUnfinished
                    || (snap.uses_stream_token
                        && !tasks_read
                            .service()
                            .is_stream_active(task_id, snap.file_index))
            }
        }
    };
    if invalid {
        player.update(cx, |p, cx| p.stop_if_task(task_id, cx));
    }
}

fn focus_notification_target(target: NotificationTarget, cx: &mut App) {
    match target {
        NotificationTarget::Task(id) => {
            with_shell(cx, move |shell, window, cx| {
                shell.reveal_task(id, By::Click, window, cx);
            });
        }
        NotificationTarget::Batch(bid) => {
            with_shell(cx, move |shell, window, cx| {
                shell.reveal_batch(bid, By::Click, window, cx);
            });
        }
    }
}

fn handle_external_urls(urls: Vec<String>, cx: &mut App) {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    for raw in urls {
        if let Ok(parsed) = hs_m3u8_core::Url::parse(&raw)
            && parsed.scheme() == "file"
            && let Ok(path) = parsed.to_file_path()
        {
            paths.push(path);
            continue;
        }
        let extracted = solen_app::intake::extract_links_from_text(&raw);
        if extracted.is_empty() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                links.push(trimmed.to_owned());
            }
        } else {
            links.extend(extracted);
        }
    }
    if !paths.is_empty() {
        with_shell(cx, move |shell, window, cx| {
            shell.submit_paths(paths, window, cx);
        });
    }
    if !links.is_empty() {
        let joined = links.join("\n");
        with_shell(cx, move |shell, window, cx| {
            shell.handed_over(Handoff::Link(joined), window, cx);
        });
    }
}

#[cfg(target_os = "macos")]
gpui_kit::actions!(app_menu, [OpenMain, QuitApp]);

#[cfg(target_os = "macos")]
fn menus(cx: &mut App) {
    use gpui_kit::{Menu, MenuItem};
    cx.set_menus([Menu::new("Solen").items([
        MenuItem::action(
            tr!("打开主窗口", "開啟主視窗", "Open main window"),
            OpenMain,
        ),
        MenuItem::action(tr!("设置", "設定", "Settings"), crate::shell::OpenSettings),
        MenuItem::separator(),
        MenuItem::action(tr!("退出 Solen", "結束 Solen", "Quit Solen"), QuitApp),
    ])]);
}

/// 应用级设置也在主窗口关闭期间生效。
fn configured(settings: &Settings, cx: &mut App) {
    let Some((tasks, updates)) = tasks(cx).zip(updates(cx)) else {
        return;
    };
    let language = settings
        .language
        .unwrap_or_else(solen_app::Language::system);
    let changed = crate::i18n::current() != language;
    if changed {
        crate::i18n::set(language, cx);
        #[cfg(target_os = "macos")]
        menus(cx);
    }
    if changed || theme::current() != settings.theme {
        theme::set(settings.theme);
        #[cfg(target_os = "linux")]
        if let Some((handle, _)) = find(cx) {
            let _ = handle.update(cx, |_, window, _| {
                solen_webview::apply_dark_window_theme(window);
            });
        }
        if let Some(player) = player(cx) {
            player.update(cx, |p, _| {
                p.set_theme(settings.theme);
                p.set_language(language);
            });
        }
        Tray::appearance_changed(&tasks, cx);
        crate::disk_access::DiskAccessGuide::appearance_changed(cx);
        cx.refresh_windows();
    }
    let proxy_changed = cx
        .try_global::<MainWindow>()
        .is_some_and(|main| main.last_proxy != settings.proxy);
    if proxy_changed {
        cx.global_mut::<MainWindow>().last_proxy = settings.proxy.clone();
    }
    updates.update(cx, |updates, cx| {
        updates.follow(settings.update_mode, proxy_changed, cx)
    });
    monitor_clipboard(settings.clipboard_monitor, cx);
}

pub(crate) fn clipboard_monitor(cx: &mut App) -> &mut ClipboardMonitor {
    &mut cx.global_mut::<MainWindow>().clipboard
}

/// 窗口关到托盘时仍监听。重开窗口不重新取基线，以免漏掉刚复制的链接。
fn monitor_clipboard(enabled: bool, cx: &mut App) {
    if enabled == clipboard_monitor(cx).is_enabled() {
        return;
    }
    let baseline = if enabled {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        clipboard_monitor(cx).enable_with_baseline(text.as_deref());
        let poll = cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(750))
                    .await;
                cx.update(poll_clipboard);
            }
        });
        cx.global_mut::<MainWindow>().clipboard_poll = Some(poll);
        text
    } else {
        cx.global_mut::<MainWindow>().clipboard_poll = None;
        clipboard_monitor(cx).disable();
        None
    };
    if let Some((_, shell)) = find(cx) {
        shell.update(cx, |shell, cx| shell.clipboard_baseline(baseline, cx));
    }
}

fn poll_clipboard(cx: &mut App) {
    let main = cx.global::<MainWindow>();
    let tasks = main.tasks.read(cx);
    if !main.clipboard.is_enabled() || tasks.quit() != Quit::Staying {
        return;
    }
    let service = tasks.service().clone();
    let current = cx.read_from_clipboard().and_then(|item| item.text());
    let open = find(cx);
    let suppression = if let Some((handle, shell)) = &open {
        match handle.update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.clipboard_state(current.as_deref(), window, cx)
            })
        }) {
            Ok(state) => state,
            // 关窗过程中暂缓，下一轮按实际窗口状态重新判断。
            Err(_) => return,
        }
    } else {
        ClipboardSuppression::None
    };
    let own = current
        .as_ref()
        .and_then(|_| crate::clipboard::take_own_digest());
    match clipboard_monitor(cx).poll(current.as_deref(), own.as_deref(), suppression, |url| {
        service.is_claimed(url)
    }) {
        ClipboardPollOutcome::Ignore => {}
        ClipboardPollOutcome::Submit(text) => with_shell(cx, |shell, window, cx| {
            shell.submit_from_clipboard_monitor(text, window, cx);
        }),
        ClipboardPollOutcome::Suggest(url) => {
            if let Some((_, shell)) = open {
                let text = current.expect("网页提示只能来自非空的剪贴板文本");
                shell.update(cx, |shell, cx| shell.offer_clipboard(text, url, cx));
            }
        }
        // 解析错误可能携带凭据、路径和请求头，后台提示不回显参数。
        ClipboardPollOutcome::InvalidCurl(error) => {
            use solen_app::curl::CurlError;
            let reason = match error {
                CurlError::Method(_) | CurlError::Data(_) => tr!(
                    "剪贴板中的 cURL 未添加，仅支持无请求体的 GET 请求",
                    "剪貼簿中的 cURL 未加入，僅支援無請求本文的 GET 請求",
                    "Clipboard cURL not added. Only GET requests without a body are supported."
                ),
                _ => tr!(
                    "剪贴板中的 cURL 无效或包含不支持的参数",
                    "剪貼簿中的 cURL 無效或含有不支援的參數",
                    "Invalid or unsupported cURL command on the clipboard."
                ),
            };
            tell(reason.to_owned(), cx);
        }
    }
}

/// 更新；还没 [`install`] 时（启动失败）为 None。
pub fn updates(cx: &App) -> Option<Entity<Updates>> {
    Some(cx.try_global::<MainWindow>()?.updates.clone())
}

/// 内置播放器；还没 [`install`] 时为 None。
pub fn player(cx: &App) -> Option<Entity<Player>> {
    Some(cx.try_global::<MainWindow>()?.player.clone())
}

/// 任务状态；还没 [`install`] 时（启动失败）为 None。
pub fn tasks(cx: &App) -> Option<Entity<Tasks>> {
    Some(cx.try_global::<MainWindow>()?.tasks.clone())
}

/// 开着的主窗口与它的视图。
fn find(cx: &App) -> Option<(AnyWindowHandle, Entity<Shell>)> {
    let (handle, shell) = cx.try_global::<MainWindow>()?.open.as_ref()?;
    Some((*handle, shell.upgrade()?))
}

/// 开主窗口并带到前面；`link` 为要探测的链接（启动参数里给的），已开着时不用。还没 [`install`] 时返回 false；
/// 窗口就绪或创建失败时在界面线程回调 `on_ready`。若窗口已在异步打开途中则并入同一等待队列，不重复建窗。
pub fn show(
    link: Option<String>,
    cx: &mut App,
    on_ready: impl FnOnce(Result<(AnyWindowHandle, Entity<Shell>), String>, &mut App) + 'static,
) -> bool {
    ensure_open(link, true, cx, on_ready)
}

/// 是否启用后台静默无抢焦实测模式（`SOLEN_NO_ACTIVATE=1`）。
pub fn is_background_no_activate() -> bool {
    std::env::var_os("SOLEN_NO_ACTIVATE")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// 冷启动建主窗口：`activate` 为 `false`（如控制协议后台静默实测 `SOLEN_NO_ACTIVATE=1`）时不调用系统激活且不抢占前台焦点。
pub fn open_initial(
    link: Option<String>,
    activate: bool,
    cx: &mut App,
    on_ready: impl FnOnce(Result<(AnyWindowHandle, Entity<Shell>), String>, &mut App) + 'static,
) -> bool {
    ensure_open(link, activate, cx, on_ready)
}

fn ensure_open(
    link: Option<String>,
    activate: bool,
    cx: &mut App,
    on_ready: impl FnOnce(Result<(AnyWindowHandle, Entity<Shell>), String>, &mut App) + 'static,
) -> bool {
    let Some(tasks) = tasks(cx) else {
        return false;
    };
    let Some(updates) = updates(cx) else {
        return false;
    };
    let Some(player) = player(cx) else {
        return false;
    };
    let pages = cx.global::<MainWindow>().pages.clone();
    // 先于 `find(cx)` 检查 `opening`：建窗闭包同步写入 `MainWindow.open` 后至 `finish_open` 清理 `opening`
    // 之前，后续请求须按 FIFO 排入同一等待队列并合流 `activate`，避免抢跑覆盖先到请求或早于启动回调执行。
    if let Some(opening) = cx.global_mut::<MainWindow>().opening.as_mut() {
        opening.activate |= activate;
        let waiter: OpenWaiter = match link {
            Some(link) => Box::new(move |opened, cx| {
                if let Ok((handle, shell)) = &opened {
                    let _ = handle.update(cx, |_, window, cx| {
                        shell.update(cx, |shell, cx| {
                            shell.handed_over(Handoff::Link(link), window, cx)
                        });
                    });
                }
                on_ready(opened, cx);
            }),
            None => Box::new(on_ready),
        };
        opening.waiters.push(waiter);
        return true;
    }
    if let Some((handle, shell)) = find(cx) {
        if activate {
            cx.activate(true);
            let result = handle
                .update(cx, |_, window, _app| -> gpui_kit::Result<_> {
                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                    shell.update(_app, |shell, cx| shell.set_in_tray(false, window, cx))?;
                    window.activate_window();
                    Ok((handle, shell))
                })
                .and_then(std::convert::identity);
            if result.is_ok() {
                updates.update(cx, |u, cx| u.set_window_visible(true, cx));
            }
            on_ready(result.map_err(|error| error.to_string()), cx);
        } else {
            on_ready(Ok((handle, shell)), cx);
        }
        return true;
    }
    let updates_for_build = updates.clone();
    let win_opts = WindowOptions {
        focus: activate,
        ..options(cx)
    };
    let open_task = gpui_kit::open_window(win_opts, cx, move |window, cx| {
        #[cfg(target_os = "linux")]
        solen_webview::apply_dark_window_theme(window);
        let shell = cx.new(|cx| {
            Shell::new(
                tasks,
                &pages,
                player,
                updates_for_build.clone(),
                link,
                window,
                cx,
            )
        });
        // 同步注册关闭拦截钩子与登记主窗口句柄，消除窗口已展示但异步回调尚未跑到的保护空窗期
        let view = shell.downgrade();
        window.on_window_should_close(cx, move |window, cx| should_close(&view, window, cx));
        if cx.has_global::<MainWindow>() {
            cx.global_mut::<MainWindow>().open = Some((window.window_handle(), shell.downgrade()));
        }
        updates_for_build.update(cx, |u, cx| u.set_window_visible(true, cx));
        shell
    });
    let task = cx.spawn(async move |cx| {
        let opened = open_task.await;
        cx.update(|cx| finish_open(opened, cx));
    });
    cx.global_mut::<MainWindow>().opening = Some(Opening {
        _task: task,
        activate,
        waiters: vec![Box::new(on_ready)],
    });
    true
}

fn finish_open(opened: gpui_kit::Result<(AnyWindowHandle, Entity<Shell>)>, cx: &mut App) {
    let (activate, waiters) = if cx.has_global::<MainWindow>() {
        cx.global_mut::<MainWindow>()
            .opening
            .take()
            .map(|opening| (opening.activate, opening.waiters))
            .unwrap_or((false, Vec::new()))
    } else {
        (false, Vec::new())
    };
    let result: Result<(AnyWindowHandle, Entity<Shell>), String> = match opened {
        Ok((handle, shell)) => {
            if activate {
                cx.activate(true);
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            } else if is_background_no_activate() {
                #[cfg(target_os = "macos")]
                solen_macos::park_background_test_window();
            }
            Ok((handle, shell))
        }
        Err(error) => Err(error.to_string()),
    };
    for waiter in waiters {
        waiter(result.clone(), cx);
    }
}

/// 经控制协议 `app.navigate` 查询或切换当前主窗口界面（若主窗口已打开则就地刷新，不抢占系统前台焦点）。
pub fn handle_navigate_control(
    action: solen_control::WindowNavigateAction,
    reply: tokio::sync::oneshot::Sender<Result<solen_control::WindowNavigateStatus, String>>,
    cx: &mut App,
) {
    if !cx.has_global::<MainWindow>() {
        let _gone = reply.send(Err("主窗口尚未初始化".to_owned()));
        return;
    }
    let _ = ensure_open(None, false, cx, move |opened, cx| {
        let outcome = opened.and_then(|(handle, shell)| {
            handle
                .update(cx, |_, window, cx| {
                    shell.update(cx, |shell, cx| {
                        shell.apply_control_navigation(action, window, cx)
                    })
                })
                .map_err(|err| err.to_string())?
        });
        #[cfg(target_os = "macos")]
        if is_background_no_activate() {
            solen_macos::flush_background_frame_then(move || {
                let _gone = reply.send(outcome);
            });
            return;
        }
        let _gone = reply.send(outcome);
    });
}

/// 主窗口带到前面（关着时重新打开）并选中任务 `id`。
pub fn show_and_select(id: solen_app::TaskId, cx: &mut App) {
    with_shell(cx, move |shell, _, cx| shell.select(id, By::Click, cx));
}

/// 点托盘或程序坞要回到窗口：开着时带到前面，关着时重新打开。开不了时提示原因（下次窗口打开时看得到）。
pub fn reopen(cx: &mut App) {
    show(None, cx, |opened, cx| {
        if let Err(error) = opened {
            tell(
                tr_format!(
                    "无法打开窗口：{error}",
                    "無法開啟視窗：{error}",
                    "Could not open the window. {error}"
                ),
                cx,
            );
        }
    });
}

/// 再次打开应用时转交来的（已接手）：主窗口带到前面（关着时重新打开），有链接就在里面探测。开不了窗口时提示原因。
fn hand_over(handoff: Handoff, cx: &mut App) {
    with_shell(cx, move |shell, window, cx| {
        shell.handed_over(handoff, window, cx)
    });
}

/// 托盘上点了 `action`。
pub fn from_tray(action: Action, cx: &mut App) {
    match action {
        Action::Open => reopen(cx),
        Action::View(id) => with_shell(cx, move |shell, window, cx| {
            shell.reveal_task(id, By::Click, window, cx)
        }),
        Action::ViewBatch(id) => with_shell(cx, move |shell, window, cx| {
            shell.reveal_batch(id, By::Click, window, cx)
        }),
        Action::Paste => with_shell(cx, |shell, window, cx| shell.paste_clipboard(window, cx)),
        Action::Pause => {
            if let Some(tasks) = tasks(cx) {
                tasks.read(cx).pause_all();
            }
        }
        Action::Quit => quit(cx),
    }
}

/// 主窗口带到前面（关着时重新打开），在它上面做 `act`；开不了窗口时提示原因。
fn with_shell(
    cx: &mut App,
    act: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) + 'static,
) {
    show(None, cx, move |shown, cx| {
        let done = shown.and_then(|(handle, shell)| {
            handle
                .update(cx, |_, window, cx| {
                    shell.update(cx, |shell, cx| act(shell, window, cx))
                })
                .map_err(|error| error.to_string())
        });
        if let Err(error) = done {
            tell(
                tr_format!(
                    "无法打开窗口：{error}",
                    "無法開啟視窗：{error}",
                    "Could not open the window. {error}"
                ),
                cx,
            );
        }
    });
}

/// 加一条提示（窗口关着时，下次打开窗口时看得到）。
fn tell(text: String, cx: &mut App) {
    if let Some(tasks) = tasks(cx) {
        tasks.update(cx, |tasks, cx| tasks.tell(text, cx));
    }
}

/// macOS 可从程序坞恢复，Windows 需要可用的托盘。显式退出与保存失败仍走退出流程。
fn should_close(view: &WeakEntity<Shell>, window: &mut Window, cx: &mut App) -> bool {
    let (Some(shell), Some(tasks)) = (view.upgrade(), tasks(cx)) else {
        return true;
    };
    let departure = tasks.read(cx).departure();
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if ((cfg!(target_os = "macos") && !window.is_fullscreen())
        || (cfg!(target_os = "windows") && Tray::installed(cx)))
        && tasks.read(cx).quit() == Quit::Staying
        && matches!(departure, Departure::Now | Departure::Busy { .. })
    {
        if let Err(error) = shell.update(cx, |shell, cx| shell.set_in_tray(true, window, cx)) {
            tell(
                tr_format!(
                    "无法隐藏窗口：{error}",
                    "無法隱藏視窗：{error}",
                    "Could not hide the window. {error}"
                ),
                cx,
            );
        }
        return false;
    }
    let leave = Leave::Window;
    let close = shell.update(cx, |shell, cx| shell.leave(leave, departure, window, cx));
    if close {
        if let Some(updates) = updates(cx) {
            updates.update(cx, |u, cx| u.set_window_visible(false, cx));
        }
        cx.defer(move |cx| {
            tasks.update(cx, |tasks, cx| {
                if tasks.quit() != Quit::Leaving {
                    tasks.leave(cx);
                }
            })
        });
    }
    close
}

/// 主窗口关掉后怎么回来（写进关窗时的提示）；回不来时为 None（不给在后台继续）。macOS 上总能点程序坞里的图标；
/// Linux 上托盘建得起也可能看不见（桌面没有托盘宿主），只算再次打开应用（要收得了转交）。
#[cfg(target_os = "macos")]
pub(crate) fn back(cx: &App) -> Option<&'static str> {
    Some(if Tray::installed(cx) {
        tr!(
            "点菜单栏或程序坞里的图标回到窗口",
            "點選單列或 Dock裡的圖示回到視窗",
            "click the menu bar or Dock icon to return"
        )
    } else {
        tr!(
            "点程序坞里的图标回到窗口",
            "點選 Dock裡的圖示回到視窗",
            "click the Dock icon to return"
        )
    })
}

#[cfg(target_os = "windows")]
pub(crate) fn back(cx: &App) -> Option<&'static str> {
    let reopen = tasks(cx).is_some_and(|tasks| tasks.read(cx).receives_handoffs());
    match (Tray::installed(cx), reopen) {
        (true, true) => Some(tr!(
            "点通知区域的图标或再次打开应用回到窗口",
            "點通知區域的圖示或再次開啟應用程式回到視窗",
            "click the notification area icon or reopen Solen to return"
        )),
        (true, false) => Some(tr!(
            "点通知区域的图标回到窗口",
            "點通知區域的圖示回到視窗",
            "click the notification area icon to return"
        )),
        (false, true) => Some(tr!(
            "再次打开应用回到窗口",
            "再次開啟應用程式回到視窗",
            "reopen Solen to return"
        )),
        (false, false) => None,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn back(cx: &App) -> Option<&'static str> {
    let reopen = tasks(cx).is_some_and(|tasks| tasks.read(cx).receives_handoffs());
    match (Tray::installed(cx), reopen) {
        (true, true) => Some(tr!(
            "点托盘图标或再次打开应用回到窗口",
            "點系統匣圖示或再次開啟應用程式回到視窗",
            "click the tray icon or reopen Solen to return"
        )),
        (false, true) => Some(tr!(
            "再次打开应用回到窗口",
            "再次開啟應用程式回到視窗",
            "reopen Solen to return"
        )),
        (_, false) => None,
    }
}

/// 要退出应用：不用问时（见 [`Tasks::departure`]）为 true；要问时把主窗口带到前面（关着时重新打开）问，为 false，问完
/// 由 Tasks 退出、留下或再问。开不了窗口、问不了时照常退出，任务在退出时暂停（见 `Tasks::new`）。
pub fn may_quit(cx: &mut App) -> bool {
    let Some(tasks) = tasks(cx) else {
        return true;
    };
    let departure = tasks.read(cx).departure();
    if matches!(departure, Departure::Now) {
        return true;
    }
    if let Some((handle, shell)) = find(cx) {
        cx.activate(true);
        let asked = handle
            .update(cx, |_, window, cx| {
                #[cfg(any(target_os = "windows", target_os = "macos"))]
                let _ = shell.update(cx, |shell, cx| shell.set_in_tray(false, window, cx));
                window.activate_window();
                shell.update(cx, |shell, cx| {
                    shell.leave(Leave::App, departure, window, cx)
                })
            })
            .unwrap_or(true);
        return asked;
    }
    // 窗口已关闭且退出流程已在后台进行（如等待任务停下）：不重开主窗口，待后台退出流程结束自动答复系统
    if matches!(departure, Departure::Underway) {
        return false;
    }
    let installed = show(None, cx, move |opened, cx| {
        let should_leave = match opened {
            Ok((handle, shell)) => {
                let latest = tasks.read(cx).departure();
                if matches!(latest, Departure::Now) {
                    true
                } else {
                    handle
                        .update(cx, |_, window, cx| {
                            shell
                                .update(cx, |shell, cx| shell.leave(Leave::App, latest, window, cx))
                        })
                        .unwrap_or(true)
                }
            }
            Err(_) => true,
        };
        if should_leave && tasks.read(cx).quit() != Quit::Leaving {
            tasks.update(cx, |tasks, cx| tasks.leave(cx));
        }
    });
    !installed
}

/// 退出应用（托盘、安装更新）：不用问时立即退出，否则问（见 [`may_quit`]）。
pub fn quit(cx: &mut App) {
    if may_quit(cx)
        && let Some(tasks) = tasks(cx)
    {
        tasks.update(cx, |tasks, cx| tasks.leave(cx));
    }
}

/// macOS 的程序坞、菜单、注销、关机要退出时先问（见 [`may_quit`]）：要问时先不答复，问完、等完由
/// [`Tasks::leave`] 或 [`Tasks::stay`] 答复，注销、关机随之接着进行或取消。启动时没装上询问的方法时为原因。
#[cfg(target_os = "macos")]
pub fn ask_before_terminate(cx: &mut App) -> Result<(), solen_macos::Error> {
    let app = cx.to_async();
    // 系统在主线程的事件循环里调，不在 GPUI 持有应用状态时：GPUI 的退出是异步发出的
    solen_macos::ask_before_terminate(move || {
        app.update(|cx| {
            if may_quit(cx) {
                solen_macos::Reply::Now
            } else {
                solen_macos::Reply::Later
            }
        })
    })
}
