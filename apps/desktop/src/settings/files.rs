//! 「下载」一组的文件规则：按类型分目录、重名时、完成后校验（稿 E1）。

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, PathPromptOptions, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, px,
};
use solen_app::{Category, CategoryRules, ChecksumMode, DuplicatePolicy, Settings};

use super::{SettingsView, row};
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

/// 文件相关设置的状态。
pub(super) struct FileSettings {
    pub categorize: bool,
    pub categories: CategoryRules,
    pub on_duplicate: DuplicatePolicy,
    pub checksum: ChecksumMode,
    pub clipboard_monitor: bool,
    pub system_notifications: bool,
    /// 正在编辑扩展名的类型与输入框
    editing_ext: Option<(Category, Entity<InputState>, Subscription)>,
    pub categorize_error: Option<String>,
    pub duplicate_error: Option<String>,
    pub checksum_error: Option<String>,
    pub clipboard_error: Option<String>,
    pub notifications_error: Option<String>,
}

impl FileSettings {
    pub fn new(settings: &Settings) -> Self {
        Self {
            categorize: settings.categorize,
            categories: settings.categories.clone(),
            on_duplicate: settings.on_duplicate,
            checksum: settings.checksum,
            clipboard_monitor: settings.clipboard_monitor,
            system_notifications: settings.system_notifications,
            editing_ext: None,
            categorize_error: None,
            duplicate_error: None,
            checksum_error: None,
            clipboard_error: None,
            notifications_error: None,
        }
    }

    pub fn follow(&mut self, settings: &Settings) {
        self.categorize = settings.categorize;
        self.categories = settings.categories.clone();
        self.on_duplicate = settings.on_duplicate;
        self.checksum = settings.checksum;
        self.clipboard_monitor = settings.clipboard_monitor;
        self.system_notifications = settings.system_notifications;
    }
}

impl SettingsView {
    fn set_categorize(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_categorize(enabled, cx))
        {
            Ok(()) => {
                self.files.categorize = enabled;
                self.files.categorize_error = None;
            }
            Err(error) => self.files.categorize_error = Some(error),
        }
        cx.notify();
    }

    fn save_categories(&mut self, rules: CategoryRules, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_categories(rules.clone(), cx))
        {
            Ok(()) => {
                self.files.categories = rules;
                self.files.categorize_error = None;
            }
            Err(error) => self.files.categorize_error = Some(error),
        }
        cx.notify();
    }

    fn start_edit_extensions(
        &mut self,
        category: Category,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((prev, _, _)) = &self.files.editing_ext {
            let prev = *prev;
            self.commit_edit_extensions(prev, cx);
        }
        let initial = self.files.categories.get(category).extensions.join(" ");
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder(tr!(
                "空格或逗号分隔扩展名",
                "空格或逗號分隔副檔名",
                "Extensions separated by spaces"
            ));
            state.set_value(initial, window, cx);
            state
        });
        input.update(cx, |state, cx| state.focus(window, cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Self, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_edit_extensions(category, cx);
                }
                InputEvent::Change | InputEvent::Focus => {}
            },
        );
        self.files.editing_ext = Some((category, input, sub));
        cx.notify();
    }

    fn commit_edit_extensions(&mut self, category: Category, cx: &mut Context<Self>) {
        let Some((editing, input, _)) = self.files.editing_ext.take() else {
            return;
        };
        if editing != category {
            return;
        }
        let text = input.read(cx).value().to_string();
        let exts = solen_app::parse_extensions(&text);
        let mut rules = self.files.categories.clone();
        let mut rule = rules.get(category).clone();
        rule.extensions = exts;
        rules.set(category, rule);
        self.save_categories(rules, cx);
    }

    fn pick_category_folder(&mut self, category: Category, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择", "選擇", "Choose").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            let _closed = this.update(cx, |this, cx| match result {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                    let chosen: PathBuf = paths.swap_remove(0);
                    let mut rules = this.files.categories.clone();
                    let mut rule = rules.get(category).clone();
                    rule.folder = Some(chosen);
                    rules.set(category, rule);
                    this.save_categories(rules, cx);
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    this.files.categorize_error = Some(tr_format!(
                        "无法打开目录选择：{error}",
                        "無法開啟目錄選擇：{error}",
                        "Could not open the folder picker. {error}"
                    ));
                    cx.notify();
                }
                Err(_) => {
                    this.files.categorize_error = Some(
                        tr!(
                            "目录选择没有返回结果",
                            "目錄選擇沒有回傳結果",
                            "The folder picker did not respond"
                        )
                        .to_owned(),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn reset_category_folder(&mut self, category: Category, cx: &mut Context<Self>) {
        let mut rules = self.files.categories.clone();
        let mut rule = rules.get(category).clone();
        if rule.folder.is_none() {
            return;
        }
        rule.folder = None;
        rules.set(category, rule);
        self.save_categories(rules, cx);
    }

    fn set_on_duplicate(&mut self, policy: DuplicatePolicy, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_on_duplicate(policy, cx))
        {
            Ok(()) => {
                self.files.on_duplicate = policy;
                self.files.duplicate_error = None;
            }
            Err(error) => self.files.duplicate_error = Some(error),
        }
        cx.notify();
    }

    fn set_checksum(&mut self, mode: ChecksumMode, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_checksum(mode, cx))
        {
            Ok(()) => {
                self.files.checksum = mode;
                self.files.checksum_error = None;
            }
            Err(error) => self.files.checksum_error = Some(error),
        }
        cx.notify();
    }

    fn set_clipboard_monitor(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_clipboard_monitor(enabled, cx))
        {
            Ok(()) => {
                self.files.clipboard_monitor = enabled;
                self.files.clipboard_error = None;
            }
            Err(error) => self.files.clipboard_error = Some(error),
        }
        cx.notify();
    }

    fn set_system_notifications(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match self
            .tasks
            .update(cx, |tasks, cx| tasks.set_system_notifications(enabled, cx))
        {
            Ok(()) => {
                self.files.system_notifications = enabled;
                self.files.notifications_error = None;
            }
            Err(error) => self.files.notifications_error = Some(error),
        }
        cx.notify();
    }

    /// 「按类型分目录」一行（稿 E1）。
    pub(super) fn render_categorize(&self, cx: &mut Context<Self>) -> Div {
        let on = self.files.categorize;
        let base_folder = self.tasks.read(cx).folder().clone();
        let lang = crate::i18n::current();
        let toggle = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(widgets::chip(
                "cat-off",
                tr!("关闭", "關閉", "Off"),
                !on,
                Toward::Right,
                cx.listener(|this, _, _, cx| this.set_categorize(false, cx)),
            ))
            .child(widgets::chip(
                "cat-on",
                tr!("按类型分目录", "依類型分目錄", "Sort by type"),
                on,
                Toward::Right,
                cx.listener(|this, _, _, cx| this.set_categorize(true, cx)),
            ));
        let table = on.then(|| {
            let rows = Category::ALL
                .into_iter()
                .enumerate()
                .map(|(idx, category)| {
                    let rule = self.files.categories.get(category);
                    let resolved = self
                        .files
                        .categories
                        .folder_for(category, &base_folder, lang);
                    let dir_text = format::path(&resolved, self.home.as_deref());
                    let editable_ext = !matches!(category, Category::Torrent | Category::Other);
                    let editing = self
                        .files
                        .editing_ext
                        .as_ref()
                        .filter(|(c, _, _)| *c == category)
                        .map(|(_, input, _)| input.clone());
                    let ext_cell = if let Some(input) = editing {
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(28.))
                            .px(px(8.))
                            .flex()
                            .items_center()
                            .rounded(px(6.))
                            .bg(theme::sunken())
                            .border_1()
                            .border_color(theme::alpha(theme::accent(), 0.5))
                            .text_size(px(12.))
                            .child(Input::new(&input).appearance(false))
                            .into_any_element()
                    } else {
                        let ext_text = match category {
                            Category::Torrent => {
                                tr!("整个种子", "整個種子", "Entire torrent").to_owned()
                            }
                            Category::Other => "—".to_owned(),
                            _ if rule.extensions.is_empty() => "—".to_owned(),
                            _ => rule.extensions.join(" "),
                        };
                        let mut el = widgets::mono(div())
                            .id(("cat-ext", idx))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .text_size(px(12.))
                            .text_color(theme::ink_3());
                        if editable_ext {
                            el = el
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::wash()).text_color(theme::ink_2()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_edit_extensions(category, window, cx);
                                }));
                        }
                        el.child(ext_text).into_any_element()
                    };
                    div()
                        .h(px(38.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .when(idx > 0, |r| r.border_t_1().border_color(theme::rule()))
                        .child(
                            div()
                                .w(px(66.))
                                .flex_none()
                                .text_size(px(13.))
                                .child(crate::i18n::category(category)),
                        )
                        .child(ext_cell)
                        .child(
                            widgets::mono(div())
                                .w(px(164.))
                                .flex_none()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(dir_text),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(4.))
                                .when(rule.folder.is_some(), |actions| {
                                    actions.child(
                                        Button::new(
                                            ("cat-dir-reset", idx),
                                            tr!("默认", "預設", "Default"),
                                            Kind::Text,
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.reset_category_folder(category, cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(
                                        ("cat-dir", idx),
                                        tr!("更改", "更改", "Change"),
                                        Kind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.pick_category_folder(category, cx);
                                        },
                                    )),
                                ),
                        )
                });
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::sunken())
                        .children(rows),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(widgets::caption(tr!(
                            "点击扩展名可编辑，回车保存；目录留默认时随主保存目录变化",
                            "按一下副檔名可編輯，按 Enter 儲存；目錄保持預設時隨主儲存目錄變化",
                            "Click extensions to edit, press Enter to save"
                        )))
                        .child(
                            Button::new(
                                "cat-reset",
                                tr!("恢复默认", "恢復預設", "Reset defaults"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.files.editing_ext = None;
                                this.save_categories(CategoryRules::default(), cx);
                            })),
                        ),
                )
        });
        row(
            tr!("按类型分目录", "依類型分目錄", "Sort by type"),
            Some(tr!(
                "HLS、DASH 与网页视频按输出归入视频，只要音频归入音频，BT 按整个种子归入 BT",
                "HLS、DASH 與網頁影片依輸出歸入影片，只要音訊歸入音訊，BT 依整個種子歸入 BT",
                "HLS, DASH and web videos go to Videos, audio-only to Audio, and BT to BT"
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(toggle)
                .children(table)
                .children(self.files.categorize_error.clone().map(widgets::error_text)),
        )
    }

    /// 「重名时」一行（稿 E1）。
    pub(super) fn render_on_duplicate(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "dup-auto",
                tr!("自动编号", "自動編號", "Auto-number"),
                DuplicatePolicy::AutoNumber,
            ),
            ("dup-ask", tr!("询问", "詢問", "Ask"), DuplicatePolicy::Ask),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.files.on_duplicate == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.set_on_duplicate(value, cx)),
            )
        });
        row(
            tr!("重名时", "重名時", "When file exists"),
            Some(tr!(
                "a.mp4 已存在时自动保存为 a 2.mp4，或停下询问",
                "a.mp4 已存在時自動儲存為 a 2.mp4，或停下詢問",
                "Save a.mp4 as a 2.mp4 automatically, or ask each time"
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(self.files.duplicate_error.clone().map(widgets::error_text)),
        )
    }

    /// 「完成后校验」一行（稿 E1）。
    pub(super) fn render_checksum(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "chk-sha256",
                tr!("计算 SHA-256", "計算 SHA-256", "SHA-256"),
                ChecksumMode::Sha256,
            ),
            (
                "chk-both",
                tr!("SHA-256 与 MD5", "SHA-256 與 MD5", "SHA-256 & MD5"),
                ChecksumMode::Sha256AndMd5,
            ),
            ("chk-off", tr!("不计算", "不計算", "Off"), ChecksumMode::Off),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.files.checksum == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.set_checksum(value, cx)),
            )
        });
        row(
            tr!("完成后校验", "完成後驗證", "Verify after download"),
            Some(tr!(
                "只对单个输出文件计算；BT 已按分片校验",
                "只對單一輸出檔案計算；BT 已依分片驗證",
                "Computed for single-file outputs only; BT verifies pieces automatically"
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(self.files.checksum_error.clone().map(widgets::error_text)),
        )
    }

    /// 「监听剪贴板」一行（稿 E1）。
    pub(super) fn render_clipboard_monitor(&self, cx: &mut Context<Self>) -> Div {
        let on = self.files.clipboard_monitor;
        let chips = [
            ("clip-off", tr!("关闭", "關閉", "Off"), false),
            ("clip-on", tr!("开启", "開啟", "On"), true),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                on == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.set_clipboard_monitor(value, cx)),
            )
        });
        row(
            tr!("监听剪贴板", "監聽剪貼簿", "Monitor clipboard"),
            Some(tr!(
                "复制下载链接、磁力或 cURL 后弹出任务。普通网页仅提示，编辑时暂停识别",
                "複製下載連結、磁力或 cURL 後顯示任務。一般網頁僅提示，編輯時暫停辨識",
                "Show tasks for copied download links, magnets or cURL. Other pages need a click. Paused while editing."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(self.files.clipboard_error.clone().map(widgets::error_text)),
        )
    }

    /// 「后台系统通知」一行。
    pub(super) fn render_system_notifications(&self, cx: &mut Context<Self>) -> Div {
        let on = self.files.system_notifications;
        let chips = [
            ("notif-off", tr!("关闭", "關閉", "Off"), false),
            ("notif-on", tr!("开启", "開啟", "On"), true),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                on == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.set_system_notifications(value, cx)),
            )
        });
        row(
            tr!("后台系统通知", "背景系統通知", "Background notifications"),
            Some(tr!(
                "窗口最小化或关闭至后台时，仅在整批/长时任务完成、需要登录或确认、磁盘不足或失败时提醒",
                "視窗最小化或關閉至背景時，僅於整批/長時任務完成、需要登入或確認、磁碟不足或失敗時提醒",
                "When minimized or in the background, notify only on batch/long finishes, needed action, or disk/download failures."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(
                    self.files
                        .notifications_error
                        .clone()
                        .map(widgets::error_text),
                ),
        )
    }
}
