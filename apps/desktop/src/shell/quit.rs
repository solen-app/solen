//! 退出时的询问：关主窗口（有任务在跑时可以在后台继续）或退出应用（托盘、macOS 的程序坞与菜单、注销、关机）时在
//! 窗口里盖上一块面板问；要不要问由 [`Tasks::departure`] 定，选了退出就交给 Tasks 等任务停下、补写状态后退出。

use gpui_kit::base::FocusTrapElement as _;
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

/// 面板的宽（窗口窄时两边各留 [`SIDE`]）与离窗口顶最多多远。
const WIDTH: f32 = 540.;
const SIDE: f32 = 20.;
const TOP: f32 = 280.;
/// 次一级的选择的高。
const CHOICE_HEIGHT: f32 = 44.;

/// 要走的是什么。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    /// 关主窗口；`back` 为关掉后怎么回到窗口（写进说明），有路回来时才能在后台继续
    Window { back: Option<&'static str> },
    /// 退出应用
    App,
}

/// 问出的选择。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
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
    title: String,
    detail: String,
    /// 第一项为默认的，回车即它；另有「取消」，Esc 即它
    choices: Vec<(&'static str, Choice)>,
    /// 问之前的焦点：不退出时回到那里
    before: Option<FocusHandle>,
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
        match departure {
            Departure::Now => true,
            Departure::Underway => {
                if leave == Leave::App {
                    self.tasks
                        .update(cx, |tasks, _| tasks.request_quit_while_asking());
                }
                false
            }
            Departure::Unsaved(error) => {
                // 没有要等的任务时关窗即退出应用
                self.ask(
                    Asked::App,
                    tr!(
                        "有任务的状态未能写入存储",
                        "有任務的狀態未能寫入存儲",
                        "Some task states could not be saved"
                    )
                    .to_owned(),
                    tr_format!(
                        "现在退出，这些任务下次打开时显示为已暂停。原因：{error}",
                        "現在結束，這些任務下次開啟時顯示為已暫停。原因：{error}",
                        "If you quit now, these tasks will appear paused next time. {error}"
                    ),
                    vec![(tr!("仍然退出", "仍然結束", "Quit anyway"), Choice::Leave)],
                    window,
                    cx,
                );
                false
            }
            Departure::Busy { busy, recording } => {
                self.ask_busy(leave, busy, recording, window, cx);
                false
            }
        }
    }

    /// 还有 `busy` 个任务没停下（`recording` 为有在录的直播）：问在后台继续（关窗且有路回来时）、全部暂停或停止
    /// 录制并写出后退出。
    fn ask_busy(
        &mut self,
        leave: Leave,
        busy: usize,
        recording: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 能撤回的（在后台继续、暂停）在前
        let back = match leave {
            Leave::Window { back } => back,
            Leave::App => None,
        };
        let mut choices = Vec::new();
        let mut detail = Vec::new();
        if let Some(back) = back {
            choices.push((
                tr!("在后台继续", "在背景繼續", "Keep running in background"),
                Choice::Background,
            ));
            detail.push(tr_format!(
                "在后台继续时，{back}。",
                "在背景繼續時，{back}。",
                "While Solen runs in the background, {back}."
            ));
            let pages = self
                .tasks
                .read(cx)
                .rows()
                .iter()
                .filter(|row| needs_window(row))
                .count();
            if pages > 0 {
                detail.push(tr_format!(
                    "{pages} 个任务需要内置网页，窗口打开后才继续。",
                    "{pages} 個任務需要內建網頁，視窗開啟後才繼續。",
                    "Tasks that need an open window will resume when you return ({pages})."
                ));
            }
        }
        choices.push((
            tr!("全部暂停并退出", "全部暫停並結束", "Pause all and quit"),
            Choice::Pause,
        ));
        detail.push(
            tr!(
                "暂停的任务下次打开后可以继续。",
                "暫停的任務下次開啟後可以繼續。",
                "Resume paused tasks when you reopen Solen."
            )
            .to_owned(),
        );
        if recording {
            choices.push((
                tr!(
                    "停止录制、写出后退出",
                    "停止錄製、輸出後結束",
                    "Save recordings and quit"
                ),
                Choice::StopRecordings,
            ));
            detail.push(
                tr!(
                    "录制暂停期间的直播内容无法补录。",
                    "錄製暫停期間的直播內容無法補錄。",
                    "Live content missed while paused cannot be recovered."
                )
                .to_owned(),
            );
        }
        let asked = match leave {
            Leave::App => Asked::App,
            Leave::Window { .. } => Asked::Window {
                quit_requested: false,
            },
        };
        self.ask(
            asked,
            tr_format!(
                "还有 {busy} 个任务未停止",
                "還有 {busy} 個任務未停止",
                "Still active · {busy}"
            ),
            detail.join(tr!("", "", " ")),
            choices,
            window,
            cx,
        );
    }

    /// 盖上面板问；面板开着时焦点在它上面。
    fn ask(
        &mut self,
        asked: Asked,
        title: String,
        detail: String,
        choices: Vec<(&'static str, Choice)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.question = Some(Question {
            title,
            detail,
            choices,
            before: window.focused(cx),
        });
        self.question_focus.focus(window, cx);
        self.tasks.update(cx, |tasks, cx| {
            tasks.ask(asked);
            cx.notify();
        });
        cx.notify();
    }

    /// 选默认的一项。
    pub(super) fn answer_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, choice)) = self
            .question
            .as_ref()
            .and_then(|question| question.choices.first())
        {
            self.answer(*choice, window, cx);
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
            After::Nothing => {}
            After::Close => window.remove_window(),
            After::AskQuit => {
                let departure = self.tasks.read(cx).departure();
                if self.leave(Leave::App, departure, window, cx) {
                    self.tasks.update(cx, |tasks, cx| tasks.leave(cx));
                }
            }
        }
    }

    /// 窗口没了：还在问的算取消。
    pub(super) fn released(&mut self, cx: &mut gpui_kit::App) {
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
        let choices = question
            .choices
            .iter()
            .enumerate()
            .map(|(index, &(label, choice))| {
                let button = if index == 0 {
                    Button::new(("leave", index), label, Kind::Primary).size(Size::Large)
                } else {
                    Button::new(("leave", index), label, Kind::Secondary).h(px(CHOICE_HEIGHT))
                };
                button.on_click(
                    cx.listener(move |this, _, window, cx| this.answer(choice, window, cx)),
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
                    .child(question.title.clone()),
            )
            .child(widgets::note(question.detail.clone(), false).line_height(px(22.)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .children(choices)
                    .child(
                        Button::new("leave-cancel", tr!("取消", "取消", "Cancel"), Kind::Text)
                            .on_click(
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
                        .pt(px(TOP.min(height * 0.31) - TITLE_HEIGHT))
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
