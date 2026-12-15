//! 「外观」一组：界面语言与主题。

use gpui_kit::{Context, Div, ParentElement as _, Styled as _, div, px};

use super::{SettingsView, row};
use crate::theme::{self, Theme};
use crate::widgets::{self, Toward};

impl SettingsView {
    pub(super) fn render_language(&self, cx: &mut Context<Self>) -> Div {
        use solen_app::{Language, Setting};
        let chips = [
            (
                "lang-system",
                tr!("跟随系统", "跟隨系統", "System default"),
                None,
            ),
            ("lang-hans", "简体中文", Some(Language::Hans)),
            ("lang-hant", "繁體中文", Some(Language::Hant)),
            ("lang-en", "English", Some(Language::English)),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.language == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.language_error = this
                        .tasks
                        .read(cx)
                        .service()
                        .configure(vec![Setting::Language(value)])
                        .err()
                        .map(|error| crate::i18n::error(&error));
                    cx.notify();
                }),
            )
        });
        row(
            tr!("语言", "語言", "Language"),
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(self.language_error.clone().map(widgets::error_text)),
        )
    }

    /// 换外观：存进了才换（见 main_window）。
    fn pick_theme(&mut self, picked: Theme, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_theme(picked) {
            Ok(()) => self.theme_error = None,
            Err(error) => self.theme_error = Some(crate::i18n::error(&error)),
        }
        cx.notify();
    }

    pub(super) fn render_theme(&self, cx: &mut Context<Self>) -> Div {
        let chip = |id: &'static str, label: &'static str, value: Theme, cx: &mut Context<Self>| {
            widgets::chip(
                id,
                label,
                theme::current() == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.pick_theme(value, cx)),
            )
        };
        row(
            tr!("外观", "外觀", "Appearance"),
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(chip(
                            "theme-eclipse",
                            tr!("日蚀", "日蝕", "Eclipse"),
                            Theme::Eclipse,
                            cx,
                        ))
                        .child(chip(
                            "theme-blood-moon",
                            tr!("血月", "血月", "Blood Moon"),
                            Theme::BloodMoon,
                            cx,
                        )),
                )
                .children(self.theme_error.clone().map(widgets::error_text)),
        )
    }
}
