//! 主窗口的键盘：粘贴、换任务、主操作、暂停与继续、关掉盖着的、打开设置。打字用的键（上下键、回车、空格）只在焦点不在
//! 输入框里、任务的舞台没被设置或面板盖着时用。

use gpui_kit::{App, Context, KeyBinding, Window, actions};
use solen_app::Action;

use super::Shell;
use crate::stage::{Act, Choosing, Options, Pick, Rank};

actions!(
    shell,
    [
        PasteLink,
        OpenSettings,
        FocusSearch,
        SelectAll,
        Dismiss,
        Previous,
        Next,
        FindVideoPlugin,
        OpenVideoPage,
        NextSound,
        ReselectVideo,
        Primary,
        TogglePause
    ]
);

/// 主窗口的键盘上下文：一直有的、能对选中的任务操作时另有的；问要不要退出时只有 [`LEAVING`]。
pub(super) const SHELL: &str = "Shell";
pub(super) const SHELL_AND_TASKS: &str = "Shell Tasks";
pub(super) const LEAVING: &str = "Leaving";
/// 能对选中的任务操作，且焦点不在输入框里。
const TASKS: &str = "Tasks && !Input && !TaskProxy";

/// 主窗口的按键。
pub fn key_bindings() -> [KeyBinding; 15] {
    let (paste, settings, find, select_all) = if cfg!(target_os = "macos") {
        ("cmd-v", "cmd-,", "cmd-f", "cmd-a")
    } else {
        ("ctrl-v", "ctrl-,", "ctrl-f", "ctrl-a")
    };
    [
        KeyBinding::new(paste, PasteLink, Some(SHELL)),
        KeyBinding::new(settings, OpenSettings, Some(SHELL)),
        KeyBinding::new(find, FocusSearch, Some(SHELL)),
        KeyBinding::new(select_all, SelectAll, Some(TASKS)),
        KeyBinding::new("escape", Dismiss, Some(SHELL)),
        KeyBinding::new("escape", Dismiss, Some(LEAVING)),
        KeyBinding::new("enter", Primary, Some(LEAVING)),
        KeyBinding::new("enter", Primary, Some(TASKS)),
        KeyBinding::new("up", Previous, Some(TASKS)),
        KeyBinding::new("p", FindVideoPlugin, Some(TASKS)),
        KeyBinding::new("a", NextSound, Some(TASKS)),
        KeyBinding::new("r", ReselectVideo, Some(TASKS)),
        KeyBinding::new("o", OpenVideoPage, Some(TASKS)),
        KeyBinding::new("down", Next, Some(TASKS)),
        KeyBinding::new("space", TogglePause, Some(TASKS)),
    ]
}

impl Shell {
    /// 此刻的键盘上下文。
    pub(super) fn key_context(&self) -> &'static str {
        if self.question.is_some() || self.confirm_bulk.is_some() {
            LEAVING
        } else if self.overlay.is_some()
            || self.popover.is_some()
            || self.editing_headers.is_some()
            || self.task_proxy.is_some()
            || self.has_open_batch_popup()
        {
            SHELL
        } else {
            SHELL_AND_TASKS
        }
    }

    pub(super) fn open_settings_key(
        &mut self,
        _: &OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings(window, cx);
    }

    pub(super) fn focus_search_key(
        &mut self,
        _: &FocusSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tasks = self.tasks.read(cx);
        if self.question.is_some()
            || self.overlay.is_some()
            || (tasks.rows().is_empty() && tasks.batches().is_empty())
        {
            return;
        }
        self.popover = None;
        self.speed_popover = None;
        self.viewing = false;
        self.search_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub(super) fn select_all_key(
        &mut self,
        _: &SelectAll,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.question.is_some() || self.overlay.is_some() || self.popover.is_some() {
            return;
        }
        if self.stage_focus.is_focused(window) && self.batch_select_all(cx) {
            return;
        }
        if super::single_column(window) && self.viewing {
            return;
        }
        self.list.update(cx, |list, cx| list.select_all_visible(cx));
        cx.notify();
    }

    /// Esc 按 2.12 优先级：退出询问 → 弹出层（popover / 更多 / 批次二级面板）→ 盖着的面板 → 舞台内插件登录会话 → 取消多选 → 编辑请求头 → 返回父批次 → 单栏回列表 → 清搜索。
    pub(super) fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() {
            self.cancel_leaving(window, cx);
        } else if self.confirm_bulk.take().is_some() {
            self.focus.focus(window, cx);
        } else if self.popover.take().is_some() || self.more.take().is_some() {
            self.speed_popover = None;
        } else if self.overlay.is_some() {
            self.dismiss_overlay(window, cx);
        } else if self.dismiss_batch_layer(window, cx) {
            return;
        } else if self.stage_login.is_some() {
            self.cancel_stage_login(window, cx);
        } else if self.list.read(cx).is_multi() {
            self.list.update(cx, |list, cx| list.clear_multi(cx));
        } else if self.task_proxy.take().is_some() || self.editing_headers.take().is_some() {
            self.sync_clipboard_baseline_if_enabled(cx);
        } else if self.video_key(Act::BackToStreams, window, cx) {
            self.stage_focus.focus(window, cx);
        } else if let Some(tid) = self.selected(cx)
            && let Some((bid, _)) = self.active_parent_batch(tid, cx)
        {
            self.return_to_batch = None;
            self.select_batch(bid, super::list::By::Key, cx);
        } else if super::single_column(window) && self.viewing {
            self.viewing = false;
        } else if !self.list.read(cx).search().is_empty() {
            self.clear_search(window, cx);
        } else {
            self.viewing = false;
        }
        cx.notify();
    }

    fn video_key(&mut self, action: Act, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.list.read(cx).is_multi() || (super::single_column(window) && !self.viewing) {
            return false;
        }
        let Some(id) = self.selected(cx) else {
            return false;
        };
        let Some(scene) = self.scene(std::time::Instant::now(), cx) else {
            return false;
        };
        if !scene
            .acts
            .iter()
            .any(|a| std::mem::discriminant(a) == std::mem::discriminant(&action))
        {
            return false;
        }
        self.run(id, action, window, cx);
        true
    }

    pub(super) fn find_video_plugin(
        &mut self,
        _: &FindVideoPlugin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.video_key(Act::FindPlugin, window, cx);
    }

    pub(super) fn open_video_page(
        &mut self,
        _: &OpenVideoPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.video_key(Act::OpenPage, window, cx);
    }

    pub(super) fn next_sound(
        &mut self,
        _: &NextSound,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.stage_focus.is_focused(window) {
            return;
        }
        let Some(id) = self.selected(cx) else { return };
        let Some(Choosing {
            options: Options::Streams(_),
            groups,
        }) = self
            .scene(std::time::Instant::now(), cx)
            .and_then(|scene| scene.choosing)
        else {
            return;
        };
        for group in groups {
            if let crate::stage::GroupBody::Chips(chips) = group.body
                && let Some(at) = chips
                    .iter()
                    .position(|c| c.selected && matches!(c.pick, Pick::Sound(_)))
            {
                self.pick(id, chips[(at + 1) % chips.len()].pick.clone(), cx);
                break;
            }
        }
    }

    pub(super) fn reselect_key(
        &mut self,
        _: &ReselectVideo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.task_proxy.is_none()
            && self.editing_headers.is_none()
            && !self.list.read(cx).is_multi()
            && (!super::single_column(window) || self.viewing)
            && let Some(id) = self.selected(cx)
            && self
                .tasks
                .read(cx)
                .row(id)
                .is_some_and(|r| r.idle() && r.task.can_reselect_video())
        {
            self.reselect_video(id, cx);
        }
    }

    pub(super) fn previous(&mut self, _: &Previous, window: &mut Window, cx: &mut Context<Self>) {
        self.step(false, window, cx);
    }

    pub(super) fn next(&mut self, _: &Next, window: &mut Window, cx: &mut Context<Self>) {
        self.step(true, window, cx);
    }

    /// 焦点在舞台上、有几档或几条流可选（或处于批量预览表）时换一项，否则换选中的任务/批次。
    fn step(&mut self, down: bool, window: &Window, cx: &mut Context<Self>) {
        if self.stage_focus.is_focused(window) && self.batch_step_focus(down, cx) {
            return;
        }
        let pick = if self.stage_focus.is_focused(window) {
            self.next_tier(down, cx)
        } else {
            None
        };
        match (pick, self.selected(cx)) {
            (Some(pick), Some(id)) => self.pick(id, pick, cx),
            _ => self.list.update(cx, |list, cx| list.step(down, cx)),
        }
    }

    /// 舞台上选中的一档（或一条流）的下一项（`down` 为 false 时上一项），按显示的顺序、跳过不能选的；没有可选的时为
    /// None，已在头尾时为选中的那一项。
    fn next_tier(&self, down: bool, cx: &App) -> Option<Pick> {
        let scene = self.scene(std::time::Instant::now(), cx)?;
        let Some(Choosing {
            options: Options::Tiers { items, .. } | Options::Streams(items),
            ..
        }) = scene.choosing
        else {
            return None;
        };
        let usable: Vec<_> = items.iter().filter(|item| item.usable).collect();
        let at = usable.iter().position(|item| item.selected)?;
        let next = if down {
            (at + 1).min(usable.len() - 1)
        } else {
            at.saturating_sub(1)
        };
        Some(Pick::Tier(usable[next].at))
    }

    /// 回车：问要不要退出时选默认的一项；单栏的列表里打开选中的任务/批次；批次预览中进入表格或编辑当前行，单任务只执行可撤销的主操作。
    pub(super) fn primary(&mut self, _: &Primary, window: &mut Window, cx: &mut Context<Self>) {
        if self.question.is_some() {
            return self.answer_default(window, cx);
        }
        if self.confirm_bulk.take().is_some() {
            self.focus.focus(window, cx);
            return cx.notify();
        }
        if self.list.read(cx).is_multi() {
            return;
        }
        if super::single_column(window) && !self.viewing {
            self.viewing = self.list.read(cx).selected_item().is_some();
            return cx.notify();
        }
        if let Some((id, heading)) = self.web_page(cx)
            && let Some(usable) = heading.usable
        {
            if usable > 0 {
                self.tasks.update(cx, |tasks, cx| {
                    let _chosen = tasks.choose(id, solen_app::Answer::Found, cx);
                });
            }
            return;
        }
        if self.batch_primary_action(window, cx) {
            return;
        }
        let act = self.scene(std::time::Instant::now(), cx).and_then(|scene| {
            scene.acts.into_iter().find(|act| match act {
                Act::Do(action, Rank::Primary) => !irreversible(*action),
                Act::Start { ready, .. } => *ready && self.output_for_selected(cx).is_none(),
                Act::ShowPage
                | Act::PluginLogin { .. }
                | Act::OpenDiskAccessSettings { primary: true }
                | Act::RecheckDiskAccess => true,
                _ => false,
            })
        });
        if let (Some(act), Some(id)) = (act, self.selected(cx)) {
            self.run(id, act, window, cx);
        }
    }

    /// 空格：批量预览中切换当前行勾选，已开始批次暂停/继续整批；单任务能暂停时暂停，能继续时继续。
    pub(super) fn toggle_pause(
        &mut self,
        _: &TogglePause,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.list.read(cx).is_multi() {
            return;
        }
        if self.batch_space_action(window, cx) {
            return;
        }
        let act = self.scene(std::time::Instant::now(), cx).and_then(|scene| {
            scene
                .acts
                .into_iter()
                .find(|act| matches!(act, Act::Do(Action::Pause | Action::Resume, _)))
        });
        if let (Some(act), Some(id)) = (act, self.selected(cx)) {
            self.run(id, act, window, cx);
        }
    }
}

/// 做了回不去的操作：只能点，不能按回车。
fn irreversible(action: Action) -> bool {
    matches!(
        action,
        Action::Discard | Action::Forget | Action::Stop | Action::WriteRecorded
    )
}
