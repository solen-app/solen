//! 浮在内容上的提示与窗口的尺寸。基础部件在 [`crate::widgets`]。

use gpui_kit::{Div, Hsla, Styled as _, div, px};

use crate::theme;
use crate::widgets::CONTAINER_RADIUS;

/// 顶栏高度；macOS 的红绿灯按它垂直居中。
pub const TITLE_HEIGHT: f32 = 52.;
/// 主体左右与底部的内边距。
pub const PAD: f32 = 14.;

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
