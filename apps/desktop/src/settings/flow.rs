//! 「下载」一组里管粘贴之后怎么走的几行：开始前先停下确认、内置网页同时开几个、画质怎么排。

use gpui_kit::{Context, Div, ParentElement as _, Styled as _, div, px};
use solen_app::web::Preference;
use solen_app::{Error, Service};

use super::{SettingsView, row};
use crate::widgets::{self, Toward};

/// 存着的。
pub(super) struct Flow {
    pub confirm: bool,
    pub preference: Preference,
    /// 哪一行最近一次没存进去与原因
    pub error: Option<(Line, String)>,
}

/// 这里的一行。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Line {
    Confirm,
    Pages,
    Preference,
}

impl SettingsView {
    /// 换一项：`save` 存进了才换（`change`）。
    fn pick_flow(
        &mut self,
        line: Line,
        save: impl FnOnce(&Service) -> Result<(), Error>,
        change: impl FnOnce(&mut Flow),
        cx: &mut Context<Self>,
    ) {
        match save(self.tasks.read(cx).service()) {
            Ok(()) => {
                self.flow.error = None;
                change(&mut self.flow);
            }
            Err(error) => self.flow.error = Some((line, crate::i18n::error(&error))),
        }
        cx.notify();
    }

    /// 没存进去的原因写在它那一行的选项下面。
    fn flow_choices(&self, line: Line, chips: Vec<gpui_kit::Stateful<Div>>) -> Div {
        let error = self
            .flow
            .error
            .as_ref()
            .filter(|(at, _)| *at == line)
            .map(|(_, reason)| widgets::error_text(reason.clone()));
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
            .children(error)
    }

    pub(super) fn render_confirm(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "confirm-off",
                tr!("直接开始", "直接開始", "Start immediately"),
                false,
            ),
            ("confirm-on", tr!("先确认", "先確認", "Ask first"), true),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.flow.confirm == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.pick_flow(
                        Line::Confirm,
                        |service| service.set_confirm_before_start(value),
                        |flow| flow.confirm = value,
                        cx,
                    )
                }),
            )
        });
        row(
            tr!("开始下载", "開始下載", "Start download"),
            Some(tr!(
                "适用于没有可选项的任务",
                "適用於沒有可選項的任務",
                "For tasks with no options to select"
            )),
            self.flow_choices(Line::Confirm, chips.into()),
        )
    }

    pub(super) fn render_pages(&self, cx: &mut Context<Self>) -> Div {
        let pages = self.tasks.read(cx).web_pages();
        let chips = solen_app::Settings::WEB_PAGES
            .map(|count| {
                widgets::chip(
                    ("web-pages", usize::from(count)),
                    tr_format!("{count} 个", "{count} 個", "{count}"),
                    pages == count,
                    Toward::Right,
                    cx.listener(move |this, _, _, cx| {
                        let saved = this
                            .tasks
                            .update(cx, |tasks, cx| tasks.set_web_pages(count, cx));
                        this.flow.error = saved.err().map(|reason| (Line::Pages, reason));
                        cx.notify();
                    }),
                )
            })
            .collect();
        row(
            tr!("内置网页", "內建網頁", "Browser pages"),
            Some(tr!(
                "同时打开的数量，超出的任务排队",
                "同時開啟的數量，超出的任務排隊",
                "Maximum open pages. Additional tasks wait in line."
            )),
            self.flow_choices(Line::Pages, chips),
        )
    }

    pub(super) fn render_preference(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            (
                "web-compatible",
                tr!("兼容优先", "相容優先", "Compatibility"),
                Preference::Compatible,
            ),
            (
                "web-quality",
                tr!("画质优先", "畫質優先", "Quality"),
                Preference::Quality,
            ),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                self.flow.preference == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.pick_flow(
                        Line::Preference,
                        |service| service.set_web_preference(value),
                        |flow| flow.preference = value,
                        cx,
                    )
                }),
            )
        });
        row(
            tr!("网页视频的画质", "網頁影片的畫質", "Web video quality"),
            Some(tr!(
                "兼容优先为 H.264 与 AAC，画质优先多为 AV1 或 VP9",
                "相容優先為 H.264 與 AAC，畫質優先多為 AV1 或 VP9",
                "Compatibility favors H.264 and AAC. Quality usually selects AV1 or VP9."
            )),
            self.flow_choices(Line::Preference, chips.into()),
        )
    }
}
