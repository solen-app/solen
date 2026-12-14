//! 粘贴栏：链接、磁力链接或 curl 命令，可以一次多条。回车发出框里的；框里空着或全选时粘贴的不进框，直接发出
//! （[`PasteEvent::Submit`]）。右端是保存目录（点了选目录，选了即成为默认保存目录）、「种子文件」与粘贴键的键帽。
//! 外面交回结果（[`PasteBar::finish`]）：都建成了清空；没建成的行把原因写在栏下面，整段都没建成的原文留在框里。

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, Focusable as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _, Subscription, Window,
    div, px,
};
use solen_app::curl;

use crate::tasks::{Refusal, Tasks};
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size};
use crate::{format, theme};

/// 列表一栏顶上的高；待机时在圆盘下面，高一档。
const HEIGHT: f32 = 44.;
const STANDBY_HEIGHT: f32 = 52.;
/// 栏下面最多写几行没建成的原因；多的合成一行。
const SHOWN_REFUSALS: usize = 3;

/// 粘贴键的写法。
const PASTE_KEY: &str = if cfg!(target_os = "macos") {
    "⌘V"
} else {
    "Ctrl+V"
};

pub enum PasteEvent {
    /// 要建任务的文字：粘贴的原样（含换行），或框里的；框里是放进来的 curl 命令的地址时为整条命令
    Submit(String),
    /// 选定或拖入的一个或多个本机文件（`.torrent` 或 `.txt` 链接列表）
    SubmitPaths(Vec<std::path::PathBuf>),
    /// 框里空着时按了回车（有剪贴板提示时用它）
    UseClipboard,
    /// 用户通过编辑或剪切将原本非空的输入框清空（供已开启的剪贴板监听同步基线，防止 `Cmd+X` 剪切误触发建单）
    Cleared,
}

pub struct PasteBar {
    tasks: Entity<Tasks>,
    home: Option<std::path::PathBuf>,
    input: Entity<InputState>,
    /// 放进框里的 curl 命令：框里显示的它的地址与整条命令；改了框里的内容即清掉
    command: Option<(SharedString, String)>,
    /// 写在栏下面的：上次没建成的行与原因、选目录没成的原因；改了框里的内容即清掉
    problems: Vec<String>,
    /// 在待机页的圆盘下面（高一档）
    standby: bool,
    /// 上一次观察到框内是否有非空白文字
    had_text: bool,
    _typed: Subscription,
}

impl EventEmitter<PasteEvent> for PasteBar {}

impl PasteBar {
    pub fn new(tasks: Entity<Tasks>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "粘贴链接、磁力或 curl 命令，可以一次粘贴多条",
                    "貼上連結、磁力或 curl 指令，可以一次貼上多條",
                    "Paste links, magnets or cURL"
                )
            })
        });
        let typed = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let text = this.submission(cx);
                    cx.emit(if text.trim().is_empty() {
                        PasteEvent::UseClipboard
                    } else {
                        PasteEvent::Submit(text)
                    });
                }
                InputEvent::Change => {
                    this.problems.clear();
                    this.command = None;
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
            home: dirs::home_dir(),
            input,
            command: None,
            problems: Vec::new(),
            standby: false,
            had_text: false,
            _typed: typed,
        }
    }

    /// 回车时发出的：框里是放进来的 curl 命令的地址时为整条命令，否则为框里的内容。
    fn submission(&self, cx: &gpui_kit::App) -> String {
        let value = self.input.read(cx).value();
        match &self.command {
            Some((shown, command)) if *shown == value => command.clone(),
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
                        first_line(&refusal.text),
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

    /// 外面没能提交（正在退出、系统时钟不对）：原因写在栏下面，框里的留着。
    pub fn refuse(&mut self, reason: String, cx: &mut Context<Self>) {
        self.problems = vec![reason];
        cx.notify();
    }

    /// 把 `text` 放进框里：curl 命令换成它的地址（命令里的凭据不明文显示）并记下整条命令，认不出的命令照原样放。
    fn put(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let command = curl::is_command(text)
            .then(|| curl::parse(text).ok())
            .flatten()
            .map(|request| SharedString::from(request.url.to_string()));
        match command {
            Some(shown) => {
                self.set_text(shown.to_string(), window, cx);
                self.command = Some((shown, text.to_owned()));
            }
            None => self.set_text(text.trim().to_owned(), window, cx),
        }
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

    /// 在待机页的圆盘下面（高一档）还是在列表一栏顶上。
    pub fn set_standby(&mut self, standby: bool, cx: &mut Context<Self>) {
        if self.standby != standby {
            self.standby = standby;
            cx.notify();
        }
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

    /// 选保存目录：选了即成为默认保存目录（之后新建的都存到这里）；记不下时原因写在栏下面。
    fn change_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择", "選擇", "Choose").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picked.await;
            // 选择期间视图被释放时不再需要结果
            let _gone = this.update(cx, |this, cx| {
                let problem = match result {
                    Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                        let folder = paths.swap_remove(0);
                        this.tasks
                            .update(cx, |tasks, cx| tasks.set_folder(folder, cx))
                            .err()
                            .map(|error| {
                                tr_format!(
                                    "保存目录更改失败：{error}",
                                    "儲存目錄更改失敗：{error}",
                                    "Could not change folder. {error}"
                                )
                            })
                    }
                    Ok(Ok(_)) => None,
                    Ok(Err(error)) => Some(tr_format!(
                        "无法打开目录选择：{error}",
                        "無法開啟目錄選擇：{error}",
                        "Could not open the folder picker. {error}"
                    )),
                    Err(_) => Some(
                        tr!(
                            "目录选择没有返回结果",
                            "目錄選擇沒有回傳結果",
                            "The folder picker did not respond"
                        )
                        .to_owned(),
                    ),
                };
                if let Some(problem) = problem {
                    this.refuse(problem, cx);
                }
            });
        })
        .detach();
    }
}

/// 多行文字的第一行，后面还有时加省略号。
fn first_line(text: &str) -> String {
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or_default();
    if lines.next().is_some() {
        format!("{first}…")
    } else {
        first.to_owned()
    }
}

impl Render for PasteBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.typing(window, cx);
        let tasks = self.tasks.read(cx);
        let folder = {
            let base = format::path(tasks.folder(), self.home.as_deref());
            if tasks.settings().categorize {
                tr_format!("{base} · 按类型", "{base} · 依類型", "{base} · By type")
            } else {
                base
            }
        };
        let bar = div()
            .w_full()
            .h(px(if self.standby { STANDBY_HEIGHT } else { HEIGHT }))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .pl(px(if self.standby { 18. } else { 14. }))
            .pr(px(10.))
            .rounded(px(CONTROL_RADIUS))
            .bg(theme::wash())
            .border_1()
            // 输入时描边换成淡的主色
            .border_color(if focused {
                theme::alpha(theme::accent(), 0.5)
            } else {
                theme::rule()
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(if self.standby { 14. } else { 13. }))
                    .child(Input::new(&self.input).appearance(false).on_paste({
                        let bar = cx.entity().downgrade();
                        let input = self.input.clone();
                        move |item, _, cx| {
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
                            // 视图已释放时照常粘贴进框
                            bar.update(cx, |_, cx| cx.emit(PasteEvent::Submit(text)))
                                .is_ok()
                        }
                    })),
            )
            .child(
                Button::new("change-folder", folder, Kind::Text)
                    .size(Size::Small)
                    .max_w(px(180.))
                    .on_click(cx.listener(|this, _, window, cx| this.change_folder(window, cx))),
            )
            .child(
                Button::new(
                    "open-torrent",
                    tr!("种子文件", "種子檔案", "Torrent file"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, window, cx| this.open_torrent(window, cx))),
            )
            .child(widgets::kbd(PASTE_KEY));
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(bar)
            .when(!self.problems.is_empty(), |column| {
                column.child(div().flex().flex_col().gap(px(2.)).px(px(4.)).children(
                    self.problems.iter().map(|problem| {
                        widgets::error_text(problem.clone())
                            .text_size(px(12.))
                            .truncate()
                    }),
                ))
            })
    }
}
