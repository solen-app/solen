//! 「下载」一组里管粘贴之后怎么走的几行：开始前先停下确认、内置网页同时开几个、画质怎么排。

use gpui_kit::{Context, Div, ParentElement as _, Styled as _, div, px};
use hs_dlx_app::web::Preference;
use hs_dlx_app::{Error, Service};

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
            Err(error) => self.flow.error = Some((line, error.to_string())),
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
            ("confirm-off", "直接开始", false),
            ("confirm-on", "先确认", true),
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
            "开始下载",
            Some("适用于没有可选项的任务"),
            self.flow_choices(Line::Confirm, chips.into()),
        )
    }

    pub(super) fn render_pages(&self, cx: &mut Context<Self>) -> Div {
        let pages = self.tasks.read(cx).web_pages();
        let chips = hs_dlx_app::Settings::WEB_PAGES
            .map(|count| {
                widgets::chip(
                    ("web-pages", usize::from(count)),
                    format!("{count} 个"),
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
            "内置网页",
            Some("同时打开的数量，超出的任务排队"),
            self.flow_choices(Line::Pages, chips),
        )
    }

    pub(super) fn render_preference(&self, cx: &mut Context<Self>) -> Div {
        let chips = [
            ("web-compatible", "兼容优先", Preference::Compatible),
            ("web-quality", "画质优先", Preference::Quality),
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
            "网页视频的画质",
            Some("兼容优先为 H.264 与 AAC，画质优先多为 AV1 或 VP9"),
            self.flow_choices(Line::Preference, chips.into()),
        )
    }
}
