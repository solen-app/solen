//! 退出时的询问：关主窗口（有任务在跑时可以在后台继续）或退出应用（托盘、macOS 的程序坞与菜单、注销、关机）时在
//! 窗口里盖上一块面板问；要不要问由 [`Tasks::departure`] 定，选了退出就交给 Tasks 等任务停下、补写状态后退出。

use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::{
    Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Window, div, px,
};
use solen_app::{Stage, Status, Step};

use super::Shell;
use crate::tasks::{Asked, Departure, Quit, Row, Tasks};
use crate::theme;
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size};

/// 面板的宽（窗口窄时两边各留 [`SIDE`]）。
const WIDTH: f32 = 540.;
const SIDE: f32 = 20.;
/// 次一级的选择的高。
const CHOICE_HEIGHT: f32 = 44.;

/// 要走的是什么。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    /// 有路回到窗口时可以在后台继续。
    Window,
    /// 退出应用
    App,
}

/// 问出的选择。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Retry,
    /// 有任务的状态没写进存储，仍然退出
    Leave,
    Background,
    Pause,
    StopRecordings,
    Cancel,
}

/// 答完之后窗口这边还要做的。
enum After {
    Nothing,
    /// 在后台继续：关掉窗口
    Close,
    /// 问的期间又要退出应用：按退出应用再问
    AskQuit,
}

/// 正在问的。
pub(super) struct Question {
    prompt: Prompt,
    /// 问之前的焦点：不退出时回到那里
    before: Option<FocusHandle>,
}

enum Prompt {
    Unsaved(Box<solen_app::Error>),
    Busy { background: bool },
}

impl Prompt {
    fn choices(&self, tasks: &Tasks, cx: &gpui_kit::App) -> Vec<Choice> {
        let Self::Busy { background } = self else {
            return vec![Choice::Retry, Choice::Leave];
        };
        let mut choices = Vec::new();
        if *background && crate::main_window::back(cx).is_some() {
            choices.push(Choice::Background);
        }
        choices.push(Choice::Pause);
        if tasks.recording() {
            choices.push(Choice::StopRecordings);
        }
        choices
    }

    fn text(&self, tasks: &Tasks, cx: &gpui_kit::App) -> (String, String) {
        match self {
            Self::Unsaved(error) => {
                let error = crate::i18n::error(error);
                (
                    tr!(
                        "有任务的状态未能写入存储",
                        "部分任務狀態未能儲存",
                        "Some task states could not be saved"
                    )
                    .to_owned(),
                    tr_format!(
                        "现在退出，这些任务下次打开时显示为已暂停。原因：{error}",
                        "現在結束，這些任務下次開啟時顯示為已暫停。原因：{error}",
                        "If you quit now, these tasks will appear paused next time. {error}"
                    ),
                )
            }
            Self::Busy { background } => {
                let busy = tasks.busy();
                let pages = tasks.rows().iter().filter(|row| needs_window(row)).count();
                let mut detail = Vec::new();
                if *background && let Some(back) = crate::main_window::back(cx) {
                    detail.push(tr_format!(
                        "在后台继续时，{back}。",
                        "在背景繼續時，{back}。",
                        "While Solen runs in the background, {back}."
                    ));
                    if pages > 0 {
                        detail.push(tr_format!(
                            "{pages} 个任务需要内置网页，窗口打开后才继续。",
                            "{pages} 個任務需要內建網頁，視窗開啟後才繼續。",
                            "Tasks that need an open window will resume when you return ({pages})."
                        ));
                    }
                }
                if tasks.recording() {
                    detail.push(
                        tr!(
                            "录制暂停期间的直播内容无法补录。",
                            "錄製暫停期間的直播內容無法補錄。",
                            "Live content missed while paused cannot be recovered."
                        )
                        .to_owned(),
                    );
                }
                (
                    tr_format!(
                        "还有 {busy} 个任务未停止",
                        "還有 {busy} 個任務未停止",
                        "Still active · {busy}"
                    ),
                    detail.join(tr!("", "", " ")),
                )
            }
        }
    }
}

impl Choice {
    fn label(self) -> &'static str {
        match self {
            Self::Retry => tr!("重试保存并退出", "重試儲存並結束", "Retry saving and quit"),
            Self::Leave => tr!("仍然退出", "仍然結束", "Quit anyway"),
            Self::Background => tr!("在后台继续", "在背景繼續", "Keep running in background"),
            Self::Pause => tr!("全部暂停并退出", "全部暫停並結束", "Pause all and quit"),
            Self::StopRecordings => tr!(
                "停止录制、写出后退出",
                "停止錄製、輸出後結束",
                "Save recordings and quit"
            ),
            Self::Cancel => tr!("取消", "取消", "Cancel"),
        }
    }
}

impl Shell {
    /// 要走（`leave`），`departure` 为调用方刚从 Tasks 取的。照办时为 true（调用方随即关窗或退出）；要问时在这个窗口里
    /// 问，为 false，问完由 Tasks 退出、留下或再问。已在问、在等任务停下时不再问（退出应用的请求记下，答完再问）。
    pub fn leave(
        &mut self,
        leave: Leave,
        departure: Departure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (asked, prompt) = match departure {
            Departure::Now => return true,
            Departure::Underway => {
                if leave == Leave::App {
                    self.tasks
                        .update(cx, |tasks, _| tasks.request_quit_while_asking());
                }
                return false;
            }
            Departure::Unsaved(error) => (Asked::App, Prompt::Unsaved(Box::new(error))),
            Departure::Busy { .. } => {
                let asked = match leave {
                    Leave::App => Asked::App,
                    Leave::Window => Asked::Window {
                        quit_requested: false,
                    },
                };
                let background = leave == Leave::Window;
                (asked, Prompt::Busy { background })
            }
        };
        self.confirm_bulk = None;
        let before = window.focused(cx);
        let keep_plugin = self.stage_waiting_account_plugin(cx);
        self.places.update(cx, |places, cx| {
            places.set_browse_visible(false, keep_plugin.as_deref(), window, cx);
        });
        self.question = Some(Question { prompt, before });
        self.question_focus.focus(window, cx);
        self.tasks.update(cx, |tasks, cx| {
            tasks.ask(asked);
            cx.notify();
        });
        cx.notify();
        false
    }

    /// 选默认的一项。
    pub(super) fn answer_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(question) = &self.question {
            let choice = question.prompt.choices(self.tasks.read(cx), cx)[0];
            self.answer(choice, window, cx);
        }
    }

    /// 不退出。
    pub(super) fn cancel_leaving(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.answer(Choice::Cancel, window, cx);
    }

    fn answer(&mut self, choice: Choice, window: &mut Window, cx: &mut Context<Self>) {
        // 一次点击与一次按键可能同时到：先到的算
        let Some(question) = self.question.take() else {
            return;
        };
        match &question.before {
            Some(before) => before.focus(window, cx),
            None => self.focus.focus(window, cx),
        }
        cx.notify();
        match self
            .tasks
            .update(cx, |tasks, cx| answered(tasks, choice, cx))
        {
            After::Nothing => {
                if self.overlay.is_none()
                    && self.question.is_none()
                    && self.section == super::WorkspaceSection::Places
                {
                    self.places.update(cx, |places, cx| {
                        places.set_browse_visible(true, None, window, cx);
                    });
                }
            }
            After::Close => window.remove_window(),
            After::AskQuit => {
                let departure = self.tasks.read(cx).departure();
                if self.leave(Leave::App, departure, window, cx) {
                    self.tasks.update(cx, |tasks, cx| tasks.leave(cx));
                }
            }
        }
    }

    /// 窗口没了：还在问的算取消；断开前台更新实时广播；若舞台上有活跃登录流则通知服务释放。
    pub(super) fn released(&mut self, cx: &mut gpui_kit::App) {
        self.updates
            .update(cx, |updates, cx| updates.set_window_visible(false, cx));
        self.places
            .update(cx, |places, cx| places.release_on_window_close(cx));
        if let Some(prev) = self.stage_login.take() {
            drop(
                self.tasks
                    .read(cx)
                    .service()
                    .cancel_plugin_login(&prev.plugin_id, Some(&prev.flow_id)),
            );
        }
        if self.question.take().is_some() {
            self.tasks.update(cx, |tasks, _| tasks.stay());
        }
    }

    /// 问着时盖在整个窗口上的一层：底下变暗、点不到；`width` 与 `height` 为窗口的宽高。
    pub(super) fn render_question(
        &self,
        width: f32,
        height: f32,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let question = self.question.as_ref()?;
        let (title, detail) = question.prompt.text(self.tasks.read(cx), cx);
        let choices = question
            .prompt
            .choices(self.tasks.read(cx), cx)
            .into_iter()
            .enumerate()
            .map(|(index, choice)| {
                let label = choice.label();
                let button = if index == 0 {
                    Button::new(("leave", index), label, Kind::Primary).size(Size::Large)
                } else {
                    Button::new(("leave", index), label, Kind::Secondary).h(px(CHOICE_HEIGHT))
                };
                button.on_click(
                    cx.listener(move |this, _, window, cx| this.answer(choice, window, cx)),
                )
            });
        let restart = self
            .tasks
            .read(cx)
            .rows()
            .iter()
            .filter(|row| {
                matches!(question.prompt, Prompt::Busy { .. }) && super::multi::loses_progress(row)
            })
            .map(|row| {
                let mut label = row.task.spec.title.clone();
                if let Some(amount) = crate::tasks::FileAmount::of(row) {
                    let bytes = crate::format::bytes(amount.bytes);
                    label.push_str(&tr_format!(
                        " · 已下载 {bytes}",
                        " · 已下載 {bytes}",
                        " · {bytes} downloaded"
                    ));
                }
                widgets::note(label, true)
            })
            .collect::<Vec<_>>();
        let warning = (!restart.is_empty()).then(|| {
            widgets::note(
                tr!(
                    "以下任务不支持续传，暂停后将从头下载",
                    "以下任務不支援續傳，暫停後將從頭下載",
                    "These downloads will restart from the beginning if paused"
                ),
                true,
            )
        });
        let panel = div()
            .w(px(WIDTH.min(width - 2. * SIDE)))
            .p(px(30.))
            .flex()
            .flex_col()
            .gap(px(18.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .max_h(px(height - TITLE_HEIGHT - 28.))
            .child(
                div()
                    .id("quit-details")
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .children(
                        (!detail.is_empty())
                            .then(|| widgets::note(detail, false).line_height(px(22.))),
                    )
                    .children(warning)
                    .children(restart),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .children(choices)
                    .child(
                        Button::new("leave-cancel", Choice::Cancel.label(), Kind::Text).on_click(
                            cx.listener(|this, _, window, cx| this.cancel_leaving(window, cx)),
                        ),
                    ),
            );
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(theme::alpha(gpui_kit::black(), 0.62))
                // 顶栏照样能拖动窗口
                .child(
                    div()
                        .id("question")
                        .occlude()
                        .absolute()
                        .top(px(TITLE_HEIGHT))
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .justify_center()
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(panel)
                        .focus_trap("question-trap", &self.question_focus),
                ),
        )
    }
}

/// 任务 `row` 要等窗口开着才能往下走：在网页里找流，或排队等着（含定下的任务排队等登录用的网页）。
fn needs_window(row: &Row) -> bool {
    matches!(
        (&row.task.status, &row.preparation),
        (
            Status::Preparing | Status::Failed(_),
            Some(Stage::Working(Step::Page { .. } | Step::PageQueued { .. }))
        )
    )
}

/// 问出了 `choice`：照办，返回窗口这边还要做的。问的期间再次打开过应用的，选了退出也不退出、在后台
/// 继续也不关窗；期间又要退出应用的（问的是关窗），在后台继续与取消都改为按退出应用再问。
fn answered(tasks: &mut Tasks, choice: Choice, cx: &mut Context<Tasks>) -> After {
    let (reopened, quit_requested) = match tasks.quit() {
        Quit::Asking {
            asked: Asked::Window { quit_requested },
            reopened,
        } => (reopened, quit_requested),
        Quit::Asking {
            asked: Asked::App,
            reopened,
        } => (reopened, false),
        Quit::Staying | Quit::Waiting | Quit::Leaving => (false, false),
    };
    let after = match choice {
        Choice::Retry => {
            if tasks.reopened_while_asking() {
                After::Nothing
            } else {
                tasks.stay_unanswered();
                After::AskQuit
            }
        }
        Choice::Leave => {
            if !tasks.reopened_while_asking() {
                tasks.leave(cx);
            }
            After::Nothing
        }
        Choice::Pause | Choice::StopRecordings => {
            if reopened {
                tasks.stay_after_reopen();
            } else {
                tasks.quit_after_stopping(choice == Choice::StopRecordings, cx);
            }
            After::Nothing
        }
        Choice::Background | Choice::Cancel if quit_requested && !reopened => {
            tasks.stay_unanswered();
            After::AskQuit
        }
        Choice::Background if !reopened => {
            tasks.stay();
            After::Close
        }
        Choice::Background | Choice::Cancel => {
            tasks.stay();
            After::Nothing
        }
    };
    cx.notify();
    after
}
