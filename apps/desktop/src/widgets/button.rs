//! 按钮：四种（[`Kind`]）、三种高（[`Size`]）。

use std::rc::Rc;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Refineable as _, RenderOnce, SharedString, StatefulInteractiveElement as _,
    StyleRefinement, Styled, Window, div, px,
};

use super::{CONTROL_CONTEXT, CONTROL_RADIUS, focus_ring_style, is_keyboard_activate};
use crate::theme;

/// 按钮的种类。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 实底主色：这一屏最该按的那一个
    Primary,
    /// 描边
    Secondary,
    /// 只有文字：退出当前流程、次要的去处
    Text,
    /// 警告色描边：要处理时最该按的那一个
    Warn,
}

/// 按钮的高：小 30、常规 36、大 48。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Small,
    Regular,
    /// 一屏的主操作
    Large,
}

type OnClick = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// 按钮。外面可以再加布局的样式（`flex_1`、`w_full` 等）。
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    detail: Option<SharedString>,
    tooltip: Option<SharedString>,
    kind: Kind,
    size: Size,
    fill: Option<Hsla>,
    disabled: bool,
    on_click: Option<OnClick>,
    style: StyleRefinement,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, kind: Kind) -> Button {
        Button {
            id: id.into(),
            label: label.into(),
            detail: None,
            tooltip: None,
            kind,
            size: Size::Regular,
            fill: None,
            disabled: false,
            on_click: None,
            style: StyleRefinement::default(),
        }
    }

    pub fn size(mut self, size: Size) -> Button {
        self.size = size;
        self
    }

    /// 写在名字后面的小字：按下去的后果（「开始下载 · 1080p」后面的「约 810 MB」）。
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Button {
        self.detail = Some(detail.into());
        self
    }

    /// 悬停提示：按钮文本被截断时用于展示完整内容。
    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Button {
        self.tooltip = Some(tooltip.into());
        self
    }

    /// 实底按钮（[`Kind::Primary`]）换成 `fill` 色：直播录制时的主操作用直播色。
    pub fn fill(mut self, fill: Hsla) -> Button {
        self.fill = Some(fill);
        self
    }

    /// 为 true 时变淡、不可点。
    pub fn disabled(mut self, disabled: bool) -> Button {
        self.disabled = disabled;
        self
    }

    pub fn on_click(
        mut self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Button {
        self.on_click = Some(Rc::new(on_click));
        self
    }
}

impl Styled for Button {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let (height, pad, text) = match self.size {
            Size::Small => (30., 12., 12.),
            Size::Regular => (36., 16., 13.),
            Size::Large => (48., 24., 15.),
        };
        let mut button = div()
            .id(self.id)
            .h(px(height))
            .px(px(pad))
            .overflow_hidden()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .rounded(px(CONTROL_RADIUS))
            .text_size(px(text))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap();
        let fill = self.fill.unwrap_or_else(theme::accent);
        if self.disabled {
            button = match self.kind {
                Kind::Primary => button
                    .bg(theme::alpha(fill, 0.28))
                    .border_1()
                    .border_color(theme::alpha(fill, 0.55))
                    .text_color(theme::alpha(theme::ink(), 0.82))
                    .font_weight(FontWeight::SEMIBOLD),
                Kind::Secondary => button
                    .bg(theme::alpha(theme::ink(), 0.04))
                    .border_1()
                    .border_color(theme::alpha(theme::ink(), 0.22))
                    .text_color(theme::ink_2()),
                Kind::Text => button.text_color(theme::ink_3()),
                Kind::Warn => button
                    .bg(theme::alpha(theme::warn(), 0.06))
                    .border_1()
                    .border_color(theme::alpha(theme::warn(), 0.32))
                    .text_color(theme::alpha(theme::warn(), 0.65)),
            };
        } else {
            button = match self.kind {
                Kind::Primary => button
                    .bg(fill)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .text_color(theme::on())
                    .font_weight(FontWeight::SEMIBOLD),
                Kind::Secondary => button
                    .bg(theme::wash())
                    .border_1()
                    .border_color(theme::outline())
                    .text_color(theme::ink()),
                Kind::Text => button
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .text_color(theme::ink_2()),
                Kind::Warn => button
                    .bg(theme::alpha(theme::warn(), 0.1))
                    .border_1()
                    .border_color(theme::alpha(theme::warn(), 0.6))
                    .text_color(theme::warn()),
            };
            let kind = self.kind;
            button = button.hover(move |s| match kind {
                Kind::Primary => s.bg(theme::alpha(fill, 0.86)),
                Kind::Secondary => s.bg(theme::hover()),
                Kind::Text => s.text_color(theme::ink()).bg(theme::wash()),
                Kind::Warn => s.bg(theme::alpha(theme::warn(), 0.16)),
            });
            if let Some(on_click) = self.on_click {
                let on_key = Rc::clone(&on_click);
                button = button
                    .cursor_pointer()
                    .key_context(CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(focus_ring_style)
                    .on_click(move |event, window, cx| on_click(event, window, cx))
                    .on_key_down(move |event, window, cx| {
                        if is_keyboard_activate(event) {
                            cx.stop_propagation();
                            on_key(&ClickEvent::default(), window, cx);
                        }
                    });
            }
        }
        let detail_opacity = match self.kind {
            Kind::Primary => 0.92,
            _ => 0.78,
        };
        button.style().refine(&self.style);
        button
            .when_some(self.tooltip, |el, tip| {
                el.tooltip(move |window, cx| {
                    let tip = tip.clone();
                    Tooltip::element(move |_, _| {
                        div()
                            .max_w(px(460.))
                            .text_size(px(12.))
                            .text_color(theme::ink())
                            .child(tip.clone())
                    })
                    .build(window, cx)
                })
            })
            .child(div().min_w_0().truncate().child(self.label))
            .children(self.detail.map(|detail| {
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::NORMAL)
                    .opacity(detail_opacity)
                    .child(detail)
            }))
    }
}
