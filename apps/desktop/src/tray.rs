//! 托盘图标（macOS 菜单栏、Windows 通知区域、Linux 的 StatusNotifierItem）：一个环，空闲时是应用的标志，在下点播时
//! 按它们的平均进度走，在录直播时中间加一个实心点；macOS 在图标旁写百分比与 REC。菜单依次是等你处理的任务与待看的
//! 提示（点了打开窗口，是任务时选中它）、进行中的数量与速度、打开主窗口、粘贴剪贴板里的链接、全部暂停与退出。Windows、
//! Linux 上左键点图标即打开窗口。
//!
//! Linux 上桌面没有托盘宿主（如没装扩展的 GNOME）时图标建得起却看不见，所以它不是回到窗口的唯一入口：再次打开应用
//! 也会回到窗口（见 solen-instance）。

use std::time::{Duration, Instant};

use gpui_kit::{App, AppContext as _, Context, Entity, Global, Rgba, Subscription, Task};
use solen_app::{BatchId, BatchPhase, TaskId};
use tokio::sync::mpsc;
use tray_icon::menu::{IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::shell::waiting;
use crate::tasks::Tasks;
use crate::widgets::ring::LOGO_ARC;
use crate::{format, theme};

/// 两次刷新托盘之间至少隔多久：进度每秒变好几次，菜单栏重画与 D-Bus 往返都不必跟这么快。
const REFRESH: Duration = Duration::from_secs(1);
/// 推给系统出错后第一次重试等多久，之后每次翻倍、最多等 [`RETRY_MAX`]：出错多在系统托盘重启的那一会儿。
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// 图标的边长（像素）：macOS 菜单栏高 22 点，按 2 倍屏画；别处系统再缩放。
#[cfg(target_os = "macos")]
const ICON: u32 = 44;
#[cfg(not(target_os = "macos"))]
const ICON: u32 = 32;

/// 菜单里最多列几个等你处理的任务，其余只写数量；任务的名字最多写几个字。
const WAITING_LISTED: usize = 5;
const TITLE_CHARS: usize = 30;

/// 菜单各项的编号；等你处理的任务为前缀加任务编号。
const OPEN: &str = "open";
const PASTE: &str = "paste";
const PAUSE: &str = "pause";
const QUIT: &str = "quit";
const VIEW: &str = "view-";
const VIEW_BATCH: &str = "view-batch-";

/// 用户在托盘上点的。
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    /// 打开主窗口
    Open,
    /// 打开主窗口并选中这个任务
    View(TaskId),
    /// 打开主窗口并选中这个待确认批次
    ViewBatch(BatchId),
    /// 打开主窗口，用剪贴板里的文字建任务
    Paste,
    /// 暂停所有在准备、运行的任务
    Pause,
    Quit,
}

impl Action {
    /// 编号为 `id` 的菜单项是哪一个；不是上面那些编号的（分隔线、只显示的行）为 None。
    fn of(id: &MenuId) -> Option<Action> {
        match id.as_ref() {
            OPEN => Some(Action::Open),
            PASTE => Some(Action::Paste),
            PAUSE => Some(Action::Pause),
            QUIT => Some(Action::Quit),
            id => {
                if let Some(rest) = id.strip_prefix(VIEW_BATCH) {
                    return rest.parse().ok().map(|id| Action::ViewBatch(BatchId(id)));
                }
                id.strip_prefix(VIEW)
                    .and_then(|id| id.parse().ok())
                    .map(|id| Action::View(TaskId(id)))
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitingTarget {
    Task(TaskId),
    Batch(BatchId),
}

/// 托盘此刻显示的内容；与上次推给系统的相同的部分不再推。
#[derive(Clone, PartialEq)]
struct Shown {
    /// 环画到哪里，向下取整到百分之一（与主窗口一致：没做完不写 100%）；None 为空闲时的标志
    percent: Option<u8>,
    recording: bool,
    /// 图标的颜色随主题（macOS 上是模板图，不用主题色）
    theme: theme::Theme,
    language: solen_app::Language,
    /// 进行中的数量与速度
    status: String,
    /// 有能暂停的任务
    running: bool,
    head: Head,
}

/// 菜单最上面要用户看的；都没有时不显示。
#[derive(Clone, PartialEq)]
struct Head {
    /// 等你处理的任务或待确认批次，新的在前
    waiting: Vec<(WaitingTarget, String)>,
    /// 待看的提示有几条
    notices: usize,
}

/// 应用的托盘：建起来后一直留到应用退出，释放即从系统里移除。
struct Installed {
    tray: Entity<Tray>,
}

impl Global for Installed {}

pub struct Tray {
    icon: TrayIcon,
    menu: Menu,
    /// [`Head`] 此刻占菜单最上面几项（连同它下面的分隔线）
    head: usize,
    status: MenuItem,
    actions: [MenuItem; 4],
    /// 上次推给系统的；推的时候出错时为 None，下次整份重推
    shown: Option<Shown>,
    refreshed_at: Option<Instant>,
    /// 还没到刷新间隔时，到点再刷新的那一次
    pending: Option<Task<()>>,
    /// 出错已提示、还没恢复：再出错不再提示
    reported: bool,
    /// 出错后下一次重试等多久；没出错时为 [`RETRY_FIRST`]
    retry_after: Duration,
    /// 出错后到点重推的那一次，推成了即释放
    retry: Option<Task<()>>,
    _actions: Task<()>,
    _tasks: Subscription,
}

fn actions() -> [(&'static str, &'static str); 4] {
    [
        (OPEN, tr!("打开主窗口", "開啟主視窗", "Open main window")),
        (
            PASTE,
            tr!(
                "粘贴剪贴板中的链接",
                "貼上剪貼簿中的連結",
                "Paste links from clipboard"
            ),
        ),
        (PAUSE, tr!("全部暂停", "全部暫停", "Pause all")),
        (QUIT, tr!("退出 Solen", "結束 Solen", "Quit Solen")),
    ]
}

impl Tray {
    /// 托盘已建立且最近一次更新成功。Linux 上仍有可能看不见（见模块说明）。
    pub fn installed(cx: &App) -> bool {
        cx.try_global::<Installed>()
            .is_some_and(|installed| !installed.tray.read(cx).reported)
    }

    /// 语言与主题变动立即生效。
    pub fn appearance_changed(tasks: &Entity<Tasks>, cx: &mut App) {
        if let Some(installed) = cx.try_global::<Installed>() {
            let tray = installed.tray.clone();
            tray.update(cx, |tray, cx| tray.refresh(tasks, cx));
        }
    }

    /// 建托盘图标并留到应用退出，跟着 `tasks` 刷新；用户点的交给 `act`。要在应用跑起来之后调（GPUI 在主线程上调
    /// `run` 的回调）。建不起（如 Linux 上没有 D-Bus 会话）时为原因。
    pub fn install(
        tasks: Entity<Tasks>,
        act: impl Fn(Action, &mut App) + 'static,
        cx: &mut App,
    ) -> Result<(), String> {
        let status = MenuItem::new("", false, None);
        let buttons = actions().map(|(id, label)| MenuItem::with_id(id, label, id != PAUSE, None));
        let [open, paste, pause, quit] = &buttons;
        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            open,
            paste,
            pause,
            &PredefinedMenuItem::separator(),
            quit,
        ])
        .map_err(|error| {
            tr_format!(
                "无法创建托盘菜单：{error}",
                "無法建立系統匣選單：{error}",
                "Could not create tray menu. {error}"
            )
        })?;
        let logo = ring_icon(LOGO_ARC, false)?;
        // macOS 上是模板图：只看透明度，系统按菜单栏的深浅配色
        #[cfg(target_os = "macos")]
        let builder = TrayIconBuilder::new().with_icon_templated(logo);
        #[cfg(not(target_os = "macos"))]
        let builder = TrayIconBuilder::new().with_icon(logo);
        let icon = builder
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("Solen")
            // macOS 上点图标照例弹菜单；别处左键打开窗口、右键弹菜单
            .with_menu_on_left_click(cfg!(target_os = "macos"))
            .build()
            .map_err(|error| {
                tr_format!(
                    "无法创建托盘图标：{error}",
                    "無法建立系統匣圖示：{error}",
                    "Could not create tray icon. {error}"
                )
            })?;

        // 系统在自己的线程或回调里报点击：转进通道，在界面线程上处理。通道随应用存在，发送不会失败；收的一方先
        // 不在时（应用正在退出）丢掉即可
        let (sender, mut actions) = mpsc::unbounded_channel();
        let menu_sender = sender.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if let Some(action) = Action::of(&event.id) {
                let _closing = menu_sender.send(action);
            }
        }));
        // 不设处理函数时事件积在 tray-icon 的全局通道里没人取（macOS 上鼠标移过图标也有事件）；macOS 上点图标照例弹
        // 菜单，事件都不用
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
                && !cfg!(target_os = "macos")
            {
                let _closing = sender.send(Action::Open);
            }
        }));
        let tray = cx.new(|cx| {
            let handling = cx.spawn(async move |_, cx| {
                while let Some(action) = actions.recv().await {
                    cx.update(|cx| act(action, cx));
                }
            });
            let observing =
                cx.observe(&tasks, |tray: &mut Self, tasks, cx| tray.changed(tasks, cx));
            let mut tray = Tray {
                icon,
                menu,
                head: 0,
                status,
                actions: buttons,
                shown: None,
                refreshed_at: None,
                pending: None,
                reported: false,
                retry_after: RETRY_FIRST,
                retry: None,
                _actions: handling,
                _tasks: observing,
            };
            tray.refresh(&tasks, cx);
            tray
        });
        cx.set_global(Installed { tray });
        Ok(())
    }

    /// 任务有变化：离上次刷新已过了间隔就立即刷新，否则到点再刷新一次。
    fn changed(&mut self, tasks: Entity<Tasks>, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let wait = self
            .refreshed_at
            .map_or(Duration::ZERO, |at| REFRESH.saturating_sub(at.elapsed()));
        if wait.is_zero() {
            self.refresh(&tasks, cx);
            return;
        }
        self.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            // 托盘已随应用释放时不再刷新
            let _gone = this.update(cx, |tray, cx| {
                tray.pending = None;
                tray.refresh(&tasks, cx);
            });
        }));
    }

    /// 按此刻的任务刷新图标、标题、提示与菜单。推给系统出错时（如 Windows 资源管理器重启的那一会儿）原因提示一次，
    /// 按退避自己到点整份重推（不等任务再有变化），直到推成；恢复之后再出错再提示。
    fn refresh(&mut self, tasks: &Entity<Tasks>, cx: &mut Context<Self>) {
        self.refreshed_at = Some(Instant::now());
        let read = tasks.read(cx);
        let activity = read.activity();
        let status = format::activity(activity.running, activity.speed).unwrap_or_else(|| {
            tr!("没有进行中的任务", "沒有進行中的任務", "No active tasks").to_owned()
        });
        let shown = Shown {
            percent: activity
                .progress
                .map(|progress| (progress.clamp(0., 1.) * 100.).floor() as u8),
            recording: activity.recording,
            theme: theme::current(),
            language: crate::i18n::current(),
            status,
            running: activity.running > 0,
            head: Head {
                waiting: read
                    .batches()
                    .iter()
                    .filter(|batch| batch.phase == BatchPhase::Previewing)
                    .map(|batch| {
                        (
                            WaitingTarget::Batch(batch.id),
                            entry(&batch.title, tr!("确认批次", "確認批次", "Review batch")),
                        )
                    })
                    .chain(waiting(read.rows()).map(|(row, ask)| {
                        (
                            WaitingTarget::Task(row.task.id),
                            entry(&row.task.spec.title, &ask),
                        )
                    }))
                    .collect(),
                notices: read.notices().len(),
            },
        };
        match self.apply(&shown) {
            Ok(()) => {
                self.shown = Some(shown);
                self.reported = false;
                self.retry_after = RETRY_FIRST;
                self.retry = None;
            }
            Err(error) => {
                if !self.reported {
                    self.reported = true;
                    tasks.update(cx, |tasks, cx| {
                        tasks.tell(
                            tr_format!(
                                "托盘图标更新失败：{error}",
                                "系統匣圖示更新失敗：{error}",
                                "Could not update tray icon. {error}"
                            ),
                            cx,
                        )
                    });
                }
                let wait = self.retry_after;
                self.retry_after = (wait * 2).min(RETRY_MAX);
                let tasks = tasks.clone();
                self.retry = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    // 托盘已随应用释放时不再重推
                    let _gone = this.update(cx, |tray, cx| tray.refresh(&tasks, cx));
                }));
            }
        }
    }

    /// 把 `shown` 与上次推给系统的不同的部分推过去；推成了由调用方记下。
    fn apply(&mut self, shown: &Shown) -> Result<(), String> {
        let was = self.shown.take();
        let was = was.as_ref();
        if was.is_none_or(|was| {
            (was.percent, was.recording, was.theme) != (shown.percent, shown.recording, shown.theme)
        }) {
            let arc = shown
                .percent
                .map_or(LOGO_ARC, |percent| f32::from(percent) / 100.);
            let icon = ring_icon(arc, shown.recording)?;
            #[cfg(target_os = "macos")]
            let set = self.icon.set_icon_templated(Some(icon));
            #[cfg(not(target_os = "macos"))]
            let set = self.icon.set_icon(Some(icon));
            set.map_err(|error| error.to_string())?;
            // 只 macOS 在图标旁显示标题
            let title = match (shown.percent, shown.recording) {
                (Some(percent), false) => Some(format!("{percent}%")),
                (Some(percent), true) => Some(format!("{percent}% · REC")),
                (None, true) => Some("REC".to_owned()),
                (None, false) => None,
            };
            self.icon.set_title(title);
        }
        if was.is_none_or(|was| was.status != shown.status) {
            self.status.set_text(&shown.status);
        }
        let language_changed = was.is_none_or(|was| was.language != shown.language);
        if language_changed || was.is_none_or(|was| was.running != shown.running) {
            for (item, (id, label)) in self.actions.iter().zip(actions()) {
                if language_changed {
                    item.set_text(label);
                }
                if id == PAUSE {
                    item.set_enabled(shown.running);
                }
            }
        }
        if language_changed || was.is_none_or(|was| was.head != shown.head) {
            self.list_head(&shown.head)?;
        }
        let tooltip = |shown: &Shown| match shown.head.waiting.len() {
            0 => format!("Solen · {}", shown.status),
            waiting => tr_format!(
                "Solen · {} · {waiting} 个等你处理",
                "Solen · {} · {waiting} 個等你處理",
                "Solen · {} · Needs attention · {waiting}",
                shown.status
            ),
        };
        if language_changed || was.is_none_or(|was| tooltip(was) != tooltip(shown)) {
            self.icon
                .set_tooltip(Some(tooltip(shown)))
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// 菜单最上面换成 `head`。
    fn list_head(&mut self, head: &Head) -> Result<(), String> {
        while self.head > 0 {
            self.menu.remove_at(0);
            self.head -= 1;
        }
        let mut items: Vec<Box<dyn IsMenuItem>> = Vec::new();
        for (target, text) in head.waiting.iter().take(WAITING_LISTED) {
            let id = match target {
                WaitingTarget::Task(id) => format!("{VIEW}{}", id.0),
                WaitingTarget::Batch(id) => format!("{VIEW_BATCH}{}", id.0),
            };
            items.push(Box::new(MenuItem::with_id(id, text, true, None)));
        }
        let more = head.waiting.len().saturating_sub(WAITING_LISTED);
        for (count, text) in [
            (
                more,
                tr_format!(
                    "还有 {more} 个等你处理",
                    "還有 {more} 個等你處理",
                    "More awaiting input · {more}"
                ),
            ),
            (
                head.notices,
                tr_format!(
                    "{} 条提示待查看",
                    "{} 條提示待查看",
                    "Unread notices · {}",
                    head.notices
                ),
            ),
        ] {
            if count > 0 {
                items.push(Box::new(MenuItem::with_id(OPEN, text, true, None)));
            }
        }
        if !items.is_empty() {
            items.push(Box::new(PredefinedMenuItem::separator()));
        }
        for item in items {
            self.menu
                .insert(item.as_ref(), self.head)
                .map_err(|error| error.to_string())?;
            self.head += 1;
        }
        Ok(())
    }
}

/// 菜单里的一个任务：名字（长的截短）与要做的事。`&` 在菜单里标记快捷字母，写两个才显示一个。
fn entry(title: &str, ask: &str) -> String {
    let mut short: String = title.chars().take(TITLE_CHARS).collect();
    if short.len() < title.len() {
        short.push('…');
    }
    format!("{short} · {ask}").replace('&', "&&")
}

/// 托盘的环：从正上方顺时针画到 `arc`（0 到 1），其余是淡的底环；`dot` 时中间加一个实心点。macOS 上是模板图（只看
/// 透明度，系统按菜单栏配色），别处是应用的主色，点为直播色。
fn ring_icon(arc: f32, dot: bool) -> Result<Icon, String> {
    let (ink, track, mark) = if cfg!(target_os = "macos") {
        ([0, 0, 0, 255], [0, 0, 0, 90], [0, 0, 0, 255])
    } else {
        (
            rgba8(theme::accent()),
            {
                let [r, g, b, _] = rgba8(theme::ink_3());
                [r, g, b, 150]
            },
            rgba8(theme::live()),
        )
    };
    Icon::from_rgba(ring(ICON, arc, dot, ink, track, mark), ICON, ICON).map_err(|error| {
        tr_format!(
            "无法绘制托盘图标：{error}",
            "無法繪製系統匣圖示：{error}",
            "Could not draw tray icon. {error}"
        )
    })
}

fn rgba8(color: gpui_kit::Hsla) -> [u8; 4] {
    let rgba = Rgba::from(color);
    [rgba.r, rgba.g, rgba.b, rgba.a].map(|channel| (channel.clamp(0., 1.) * 255.).round() as u8)
}

/// 画边长 `size` 像素的环，返回逐行的 RGBA（不预乘透明度）。环的中线半径为边长的 0.34、宽为 0.09，点的半径为
/// 0.1；边缘按像素被覆盖的比例抗锯齿。
fn ring(size: u32, arc: f32, dot: bool, ink: [u8; 4], track: [u8; 4], mark: [u8; 4]) -> Vec<u8> {
    let side = size as f32;
    let (center, radius, half_width, dot_radius) =
        (side / 2., side * 0.34, side * 0.045, side * 0.1);
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = (x as f32 + 0.5 - center, y as f32 + 0.5 - center);
            let distance = dx.hypot(dy);
            let band = (half_width + 0.5 - (distance - radius).abs()).clamp(0., 1.);
            // 从正上方起顺时针转过的比例（0 到 1）
            let turned = dx.atan2(-dy).rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
            let color = if turned <= arc { ink } else { track };
            let mut alpha = f32::from(color[3]) * band;
            let mut rgb = [color[0], color[1], color[2]];
            if dot {
                let inside = (dot_radius + 0.5 - distance).clamp(0., 1.);
                if inside > 0. {
                    alpha = f32::from(mark[3]) * inside;
                    rgb = [mark[0], mark[1], mark[2]];
                }
            }
            pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha.round() as u8]);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::ring;

    const INK: [u8; 4] = [0, 0, 255, 255];
    const TRACK: [u8; 4] = [128, 128, 128, 100];
    const MARK: [u8; 4] = [255, 0, 0, 255];

    /// 边长 44 时第 `x`、`y` 个像素。
    fn pixel(pixels: &[u8], x: usize, y: usize) -> [u8; 4] {
        let at = (y * 44 + x) * 4;
        pixels[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn the_ring_fills_clockwise_from_the_top() {
        // 中线半径 44 × 0.34 ≈ 15：正上方、正右、正下、正左各取环上的一个像素
        let quarter = ring(44, 0.3, false, INK, TRACK, MARK);
        assert_eq!(pixel(&quarter, 22, 7), INK, "正上方是起点");
        assert_eq!(pixel(&quarter, 36, 22), INK, "四分之一圈已画到");
        assert_eq!(pixel(&quarter, 22, 36), TRACK, "半圈还没到");
        assert_eq!(pixel(&quarter, 7, 22), TRACK);
        // 环外与环心透明
        assert_eq!(pixel(&quarter, 0, 0)[3], 0);
        assert_eq!(pixel(&quarter, 22, 22)[3], 0);
        // 录制时环心是实心点
        let recording = ring(44, 1., true, INK, TRACK, MARK);
        assert_eq!(pixel(&recording, 22, 22), MARK);
        assert_eq!(pixel(&recording, 7, 22), INK, "满圈");
    }
}
