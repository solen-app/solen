//! 设置页的骨架（整页面板与它的标题栏）、浮在内容上的提示，与窗口的尺寸。基础部件在 [`crate::widgets`]。

use gpui_kit::{AnyElement, Div, Hsla, ParentElement as _, SharedString, Styled as _, div, px};

use crate::widgets::CONTAINER_RADIUS;
use crate::{backdrop, theme};

/// 顶栏高度；macOS 的红绿灯按它垂直居中，右上角的提示从它下面开始。
pub const TITLE_HEIGHT: f32 = 52.;
/// 主体左右与底部的内边距。
pub const PAD: f32 = 14.;
/// 两个尺寸里大的一个（常量表达式里用）。
pub const fn max(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

/// 整页面板的外框（细边、容器圆角）；底见 [`backdrop::panel_floor`]。
pub fn deck() -> Div {
    div()
        .relative()
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_hidden()
        .rounded(px(CONTAINER_RADIUS))
        .border_1()
        .border_color(theme::rule())
        .child(backdrop::panel_floor())
}

/// 整页面板的标题栏：左边 `lead`（图形）、标题 `title` 与下面一行 `sub`，右边 `actions`（这一页的操作）。
pub fn page_head(
    lead: Option<AnyElement>,
    title: impl Into<SharedString>,
    sub: Option<SharedString>,
    actions: impl IntoIterator<Item = AnyElement>,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(14.))
        .pl(px(20.))
        .pr(px(16.))
        .py(px(14.))
        .border_b_1()
        .border_color(theme::rule())
        .children(lead)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(17.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .truncate()
                        .child(title.into()),
                )
                .children(sub.map(|sub| {
                    div()
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .truncate()
                        .child(sub)
                })),
        )
        .children(actions)
}

/// 浮在内容上的提示：窗口底色、容器圆角，描边 `edge` 表示级别（普通、要留意）。
pub fn card(edge: Hsla) -> Div {
    div()
        .px(px(14.))
        .py(px(12.))
        .rounded(px(CONTAINER_RADIUS))
        .bg(theme::bg())
        .border_1()
        .border_color(edge)
        .text_size(px(13.))
        .line_height(px(19.))
}
