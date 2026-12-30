//! 新建首页一体化双模单行输入栏：
//! - 「立即下载」模式下接收链接、磁力、多行地址或带请求头的 cURL，内嵌无外框「后处理」浮动触发器与「种子文件」入口，栏下方零挂件；
//! - 「直播预约」模式下复用同一输入框接收未开播直播流地址或 cURL，主按钮切换为直播色「开始守候 ↵」。
//!
//! 回车或点击提交后，拒绝原因显示在输入栏下方。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, canvas, div,
    px,
};
use solen_app::curl;

use crate::i18n::LocaleChanged;
use crate::tasks::{Refusal, Tasks};
use crate::theme;
use crate::widgets::{self, Button, Kind, Size, ring};

/// 一体化单行输入栏的高度与圆角。
const BAR_HEIGHT: f32 = 54.;
const BAR_RADIUS: f32 = 14.;
/// 栏下面最多写几行没建成的原因；多的合成一行。
const SHOWN_REFUSALS: usize = 3;

/// 新建首页单行输入栏当前所处的工作模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeMode {
    #[default]
    Download,
    LiveReservation,
}

impl HomeMode {
    fn to_u8(self) -> u8 {
        match self {
            Self::Download => 0,
            Self::LiveReservation => 1,
        }
    }

    fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::LiveReservation,
            _ => Self::Download,
        }
    }
}

/// 「立即下载」模式下内嵌在单行输入栏右侧的后处理触发器渲染快照。
#[derive(Debug, Clone, Default)]
pub struct InlinePostprocessView {
    pub label: SharedString,
    pub explicit: bool,
    pub open: bool,
    pub show_prefix: bool,
}

fn placeholder_for_mode(mode: HomeMode) -> &'static str {
    match mode {
        HomeMode::Download => tr!(
            "粘贴链接、磁力或 cURL，可一次粘贴多条",
            "貼上連結、磁力或 cURL，可一次貼上多條",
            "Paste links, magnets, or cURL…"
        ),
        HomeMode::LiveReservation => tr!(
            "粘贴未开播直播间链接或 .m3u8 / .flv 流地址…",
            "貼上未開播直播間連結或 .m3u8 / .flv 串流網址…",
            "Paste offline live room or .m3u8 / .flv stream URL…"
        ),
    }
}

pub enum PasteEvent {
    /// 要建任务或直播预约的文字：粘贴的原样（含换行），或框里的；框里是放进来的 curl 命令的地址时为整条命令
    Submit(String),
    /// 选定或拖入的一个或多个本机文件（`.torrent` 或 `.txt` 链接列表）
    SubmitPaths(Vec<std::path::PathBuf>),
    /// 点击输入栏内嵌的「后处理 ▾」触发器
    TogglePostprocess,
    /// 用户通过编辑或剪切将原本非空的输入框清空（供已开启的剪贴板监听同步基线，防止 `Cmd+X` 剪切误触发建单）
    Cleared,
}

pub struct PasteBar {
    tasks: Entity<Tasks>,
    input: Entity<InputState>,
    mode: HomeMode,
    mode_flag: Arc<AtomicU8>,
    inline_pp: Rc<RefCell<InlinePostprocessView>>,
    anchors: widgets::AnchorStore,
    /// 多行链接和 cURL 的简写与原文。只有内容仍匹配时才提交原文。
    command: Option<(SharedString, String, bool)>,
    submitting: bool,
    /// 提交或选择文件失败的原因，编辑输入框或切换模式时清空。
    problems: Vec<String>,
    /// 上一次观察到框内是否有非空白文字
    had_text: bool,
    _typed: Subscription,
}

impl EventEmitter<PasteEvent> for PasteBar {}

impl PasteBar {
    pub fn new(
        tasks: Entity<Tasks>,
        anchors: widgets::AnchorStore,
        inline_pp: Rc<RefCell<InlinePostprocessView>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mode_flag = Arc::new(AtomicU8::new(HomeMode::Download.to_u8()));
        let flag_for_locale = Arc::clone(&mode_flag);
        let input = cx.new(|cx| {
            let state =
                InputState::new(window, cx).placeholder(placeholder_for_mode(HomeMode::Download));
            cx.observe_global_in::<LocaleChanged>(window, move |state, window, cx| {
                let current_mode = HomeMode::from_u8(flag_for_locale.load(Ordering::Relaxed));
                state.set_placeholder(placeholder_for_mode(current_mode), window, cx);
            })
            .detach();
            state
        });
        let typed = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => this.send(cx),
                InputEvent::Change => {
                    this.problems.clear();
                    if this
                        .command
                        .as_ref()
                        .is_some_and(|(shown, _, _)| *shown != this.input.read(cx).value())
                    {
                        this.command = None;
                    }
                    let now_has_text = !this.input.read(cx).value().trim().is_empty();
                    let cleared = this.had_text && !now_has_text;
                    this.had_text = now_has_text;
                    if cleared {
                        cx.emit(PasteEvent::Cleared);
                    }
                    cx.notify();
                }
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
            },
        );
        PasteBar {
            tasks,
            input,
            mode: HomeMode::Download,
            mode_flag,
            inline_pp,
            anchors,
            command: None,
            submitting: false,
            problems: Vec::new(),
            had_text: false,
            _typed: typed,
        }
    }

    /// 切换单行输入栏的工作模式，保留框内已输入的草稿文本，仅更新占位提示并清除旧错误。
    pub fn set_mode(&mut self, mode: HomeMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.mode_flag.store(mode.to_u8(), Ordering::Relaxed);
        self.submitting = false;
        self.problems.clear();
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder_for_mode(mode), window, cx);
        });
        cx.notify();
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        if self.submitting {
            return;
        }
        let text = self.submission(cx);
        if !text.trim().is_empty() {
            self.submitting = true;
            cx.emit(PasteEvent::Submit(text));
        }
    }

    pub fn fill(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        crate::clipboard::mark_consumed(text);
        self.put(text, window, cx);
        self.focus(window, cx);
        cx.notify();
    }

    /// 回车时发出的：框里是放进来的 curl 命令的地址时为整条命令，否则为框里的内容。
    fn submission(&self, cx: &gpui_kit::App) -> String {
        let value = self.input.read(cx).value();
        match &self.command {
            Some((shown, command, _)) if *shown == value => command.clone(),
            _ => value.to_string(),
        }
    }

    /// 交回一次提交的结果：`text` 为提交的文字，`refused` 为没建成的行。都建成了清空框与栏下面的；整段没建成时原因
    /// 写在下面，只有一行（或是一条 curl 命令）的原文放回框里；其余没建成的行连同原因写在下面，框清空。
    pub fn finish(
        &mut self,
        text: &str,
        refused: &[Refusal],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submitting = false;
        let pending = self.submission(cx);
        if !pending.trim().is_empty() && pending.trim() != text.trim() {
            self.problems = refused.iter().map(|r| r.reason.clone()).collect();
            cx.notify();
            return;
        }
        let whole = refused.len() == 1 && refused[0].text.trim() == text.trim();
        if whole && (text.trim().lines().count() == 1 || curl::is_command(text)) {
            self.put(text, window, cx);
        } else {
            self.set_text(String::new(), window, cx);
        }
        self.problems = if whole {
            vec![refused[0].reason.clone()]
        } else {
            let mut lines: Vec<String> = refused
                .iter()
                .take(SHOWN_REFUSALS)
                .map(|refusal| {
                    tr_format!(
                        "{}：{}",
                        "{}：{}",
                        "{} · {}",
                        tr!("未添加", "未加入", "Not added"),
                        refusal.reason
                    )
                })
                .collect();
            if refused.len() > SHOWN_REFUSALS {
                lines.push(tr_format!(
                    "另有 {} 行未能新建",
                    "另有 {} 行未能新建",
                    "Additional rejected lines · {}",
                    refused.len() - SHOWN_REFUSALS
                ));
            }
            lines
        };
        cx.notify();
    }

    /// 外面没能提交（正在退出、系统时钟不对或直播流地址校验未过）：原因写在栏下面，框里的留着。
    pub fn refuse(&mut self, reason: String, cx: &mut Context<Self>) {
        self.submitting = false;
        self.problems = vec![reason];
        cx.notify();
    }

    /// 含请求头的原文只用于提交，解析失败也不把命令回填到输入框。
    fn put(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((shown, multiple)) = summary(text) else {
            self.set_text(text.trim().to_owned(), window, cx);
            return;
        };
        self.set_text(shown.clone(), window, cx);
        self.command = Some((shown.into(), text.to_owned(), multiple));
    }

    fn set_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.had_text = !text.trim().is_empty();
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        self.command = None;
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// 键盘焦点在框里（用户可能正在输入）。
    pub fn typing(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
    }

    /// 框里是否有非空未提交的文字（供剪贴板监听判断是否应避让正在编辑的粘贴栏）。
    pub fn has_uncommitted_text(&self, cx: &gpui_kit::App) -> bool {
        !self.input.read(cx).value().trim().is_empty()
    }

    /// 选一个或多个种子文件（或 `.txt` 链接文本），多个有效项自动进入批量预览。
    fn open_torrent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr!("打开", "開啟", "Open").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picked.await;
            // 选择期间视图被释放时不再需要结果
            let _gone = this.update(cx, |this, cx| {
                let paths = match result {
                    Ok(Ok(Some(paths))) if !paths.is_empty() => paths,
                    Ok(Ok(_)) => return,
                    Ok(Err(error)) => {
                        return this.refuse(
                            tr_format!(
                                "无法打开文件选择：{error}",
                                "無法開啟檔案選擇：{error}",
                                "Could not open the file picker. {error}"
                            ),
                            cx,
                        );
                    }
                    Err(_) => {
                        return this.refuse(
                            tr!(
                                "文件选择没有返回结果",
                                "檔案選擇沒有回傳結果",
                                "The file picker did not respond"
                            )
                            .to_owned(),
                            cx,
                        );
                    }
                };
                cx.emit(PasteEvent::SubmitPaths(paths));
            });
        })
        .detach();
    }
}

fn summary(text: &str) -> Option<(String, bool)> {
    let count = text.lines().filter(|line| !line.trim().is_empty()).count();
    if curl::is_command(text) {
        match curl::parse(text) {
            Ok(request) => return Some((request.url.to_string(), false)),
            Err(_) if count > 1 => {}
            Err(_) => {
                return Some((
                    tr!(
                        "无法解析的 cURL 命令",
                        "無法解析的 cURL 指令",
                        "Invalid cURL command"
                    )
                    .to_owned(),
                    false,
                ));
            }
        }
    }
    (count > 1).then(|| {
        (
            tr_format!(
                "{count} 行待预览",
                "{count} 行待預覽",
                "{count} lines to review"
            ),
            true,
        )
    })
}

impl Render for PasteBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.typing(window, cx);
        let is_live = self.mode == HomeMode::LiveReservation;
        let can_submit = !self.submitting && self.has_uncommitted_text(cx);
        let pp = self.inline_pp.borrow().clone();

        let lead_icon = if is_live {
            div()
                .relative()
                .flex_none()
                .size(px(16.))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    canvas(
                        |_, _, _| {},
                        |bounds, (), window, _| {
                            ring::arc(
                                bounds,
                                1.4,
                                0.,
                                1.,
                                theme::alpha(theme::live(), 0.45),
                                window,
                            );
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size(px(16.)),
                )
                .child(widgets::dot(theme::live(), 6.))
                .into_any_element()
        } else {
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::accent())
                .child(Icon::new(IconName::Link).size(px(15.)))
                .into_any_element()
        };

        let dock_base = div()
            .id("paste-bar-dock")
            .w_full()
            .h(px(BAR_HEIGHT))
            .pl(px(15.))
            .pr(px(8.))
            .rounded(px(BAR_RADIUS))
            .bg(theme::sunken())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.));
        let dock = if focused {
            dock_base.border_1().border_color(if is_live {
                theme::alpha(theme::live(), 0.62)
            } else {
                theme::alpha(theme::accent(), 0.56)
            })
        } else {
            dock_base.border_1().border_color(if is_live {
                theme::alpha(theme::live(), 0.36)
            } else {
                theme::outline()
            })
        };

        let bar = if is_live {
            let live_submit = if self.submitting {
                tr!("添加中…", "新增中…", "Scheduling…")
            } else {
                tr!("开始守候 ↵", "開始守候 ↵", "Watch live ↵")
            };
            dock.child(lead_icon)
                .child(
                    div()
                        .id("paste-field")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| this.focus(window, cx)))
                        .text_size(px(14.))
                        .child(Input::new(&self.input).appearance(false).on_paste({
                            let bar = cx.entity().downgrade();
                            let input = self.input.clone();
                            move |item, window, cx| {
                                let raw = item.text();
                                let Some(text) =
                                    raw.as_ref().filter(|text| !text.trim().is_empty()).cloned()
                                else {
                                    return false;
                                };
                                if !widgets::pastes_over(&input, cx) {
                                    crate::clipboard::mark_consumed(&text);
                                    return false;
                                }
                                bar.update(cx, |bar, cx| bar.fill(&text, window, cx))
                                    .is_ok()
                            }
                        })),
                )
                .child(
                    Button::new("submit-live-watch", live_submit, Kind::Primary)
                        .size(Size::Regular)
                        .h(px(38.))
                        .fill(theme::live())
                        .disabled(!can_submit)
                        .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
                )
        } else {
            let confirm = self.tasks.read(cx).settings().confirm_before_start;
            let submit = if self.submitting {
                tr!("解析中…", "解析中…", "Checking…")
            } else if self
                .command
                .as_ref()
                .is_some_and(|(_, _, multiple)| *multiple)
            {
                tr!("预览批次 ↵", "預覽批次 ↵", "Preview ↵")
            } else if confirm {
                tr!("查看详情 ↵", "查看詳情 ↵", "Details ↵")
            } else {
                tr!("直接开始 ↵", "直接開始 ↵", "Start ↵")
            };

            let inline_pp_chip =
                div()
                    .id("standby-postprocess-trigger")
                    .relative()
                    .flex_none()
                    .h(px(34.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if pp.open {
                        theme::alpha(theme::accent(), 0.48)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .bg(if pp.open || pp.explicit {
                        theme::alpha(theme::accent(), 0.12)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(12.5))
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(PasteEvent::TogglePostprocess);
                    }))
                    .on_key_down(cx.listener(|_, event, _, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            cx.emit(PasteEvent::TogglePostprocess);
                        }
                    }))
                    .child(Icon::new(IconName::ListFilter).size(px(13.)).text_color(
                        if pp.explicit {
                            theme::accent()
                        } else {
                            theme::ink_3()
                        },
                    ))
                    .when(pp.show_prefix, |chip| {
                        chip.child(div().text_color(theme::ink_3()).child(tr!(
                            "后处理",
                            "後處理",
                            "Post"
                        )))
                    })
                    .child(
                        div()
                            .max_w(px(116.))
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if pp.explicit {
                                theme::accent()
                            } else {
                                theme::ink()
                            })
                            .child(pp.label),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(if pp.open {
                                theme::accent()
                            } else {
                                theme::ink_3()
                            })
                            .child(if pp.open { "▴" } else { "▾" }),
                    )
                    .child(widgets::anchor_probe(&self.anchors, "standby-postprocess"));

            dock.child(lead_icon)
                .child(
                    div()
                        .id("paste-field")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| this.focus(window, cx)))
                        .text_size(px(14.))
                        .child(Input::new(&self.input).appearance(false).on_paste({
                            let bar = cx.entity().downgrade();
                            let input = self.input.clone();
                            move |item, window, cx| {
                                let raw = item.text();
                                let Some(text) =
                                    raw.as_ref().filter(|text| !text.trim().is_empty()).cloned()
                                else {
                                    return false;
                                };
                                if !widgets::pastes_over(&input, cx) {
                                    crate::clipboard::mark_consumed(&text);
                                    return false;
                                }
                                bar.update(cx, |bar, cx| bar.fill(&text, window, cx))
                                    .is_ok()
                            }
                        })),
                )
                .child(inline_pp_chip)
                .child(div().flex_none().w(px(1.)).h(px(18.)).bg(theme::rule()))
                .child(
                    Button::new(
                        "open-torrent",
                        tr!("种子文件", "種子檔案", "Torrent file"),
                        Kind::Secondary,
                    )
                    .size(Size::Regular)
                    .on_click(cx.listener(|this, _, window, cx| this.open_torrent(window, cx))),
                )
                .child(
                    Button::new("submit-link", submit, Kind::Primary)
                        .size(Size::Regular)
                        .h(px(38.))
                        .disabled(!can_submit)
                        .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
                )
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(bar)
            .when(!self.problems.is_empty(), |column| {
                column.child(div().flex().flex_col().gap(px(2.)).px(px(6.)).children(
                    self.problems.iter().map(|problem| {
                        widgets::error_text(problem.clone())
                            .text_size(px(12.))
                            .truncate()
                    }),
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::summary;
    #[test]
    fn request_headers_stay_out_of_the_paste_bar() {
        let cmd = "curl 'https://example.org/video' -H 'Cookie: session=example-secret'";
        for (text, many) in [
            (cmd.to_owned(), false),
            (format!("{cmd}\nhttps://example.org/b"), true),
            ("curl -H 'Cookie: session=example-secret'".to_owned(), false),
        ] {
            let (shown, batch) = summary(&text).unwrap();
            assert_eq!(batch, many);
            assert!(!shown.contains("example-secret"));
        }
    }
}
