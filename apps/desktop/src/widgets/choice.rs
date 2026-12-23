//! 「选中」的画法与选项。

use std::rc::Rc;

use gpui_kit::{
    App, ClickEvent, Div, ElementId, FontWeight, Hsla, InteractiveElement as _, MouseButton,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement as _, Styled, Window, div,
    linear_color_stop, linear_gradient, px,
};

use super::{CONTROL_RADIUS, focus_ring_style, is_keyboard_activate};
use crate::theme;

/// 选中的那一项朝着圆盘的哪条边（光从那边来）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Toward {
    Left,
    Right,
}

/// 「选中」的画法，全界面只有这一种：朝着圆盘的那条边亮（`color` 的 .75），底为从那条边起的 `color` 渐变（.13 到
/// .03），其余三边是极淡的线。`color` 平常为主色，等用户处理的为警告色，直播录制的为直播色。`element` 是圆角为
/// [`CONTROL_RADIUS`] 的控件；没选中时它带 1 点透明的描边，选中前后大小不变。
pub fn lit<E: ParentElement + Styled>(element: E, toward: Toward, color: Hsla) -> E {
    // 渐变的方向：从亮的那条边往对边（0 度为朝上，顺时针）
    let angle = match toward {
        Toward::Left => 90.,
        Toward::Right => 270.,
    };
    let edge = div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .rounded(px(CONTROL_RADIUS))
        .border_color(theme::alpha(color, 0.85));
    let edge = match toward {
        Toward::Left => edge.border_l_2(),
        Toward::Right => edge.border_r_2(),
    };
    element
        .relative()
        .bg(linear_gradient(
            angle,
            linear_color_stop(theme::alpha(color, 0.18), 0.),
            linear_color_stop(theme::alpha(color, 0.06), 1.),
        ))
        .border_1()
        .border_color(theme::alpha(color, 0.42))
        .child(edge)
}

/// 一组里可选的一项（输出格式、代理方式、主题）：选中时按 [`lit`] 画，`toward` 为圆盘所在的一边。
pub fn chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    toward: Toward,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let on_click = Rc::new(on_click);
    let on_key = Rc::clone(&on_click);
    let chip = div()
        .id(id)
        .h(px(30.))
        .px(px(12.))
        .flex()
        .flex_none()
        .items_center()
        .rounded(px(CONTROL_RADIUS))
        .text_size(px(12.5))
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(focus_ring_style)
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .on_click(move |event, window, cx| on_click(event, window, cx))
        .on_key_down(move |event, window, cx| {
            if is_keyboard_activate(event) {
                cx.stop_propagation();
                on_key(&ClickEvent::default(), window, cx);
            }
        })
        .child(label.into());
    if selected {
        lit(chip, toward, theme::accent())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::ink())
    } else {
        chip.border_1()
            .border_color(theme::outline())
            .text_color(theme::ink_2())
            .hover(|s| s.bg(theme::wash()))
    }
}

/// 不可选的占位选项（如格式不兼容或暂不支持的字幕轨）：弱化展示、不可点击。
pub fn chip_disabled(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(30.))
        .px(px(12.))
        .flex()
        .flex_none()
        .items_center()
        .rounded(px(CONTROL_RADIUS))
        .border_1()
        .border_color(theme::outline())
        .text_size(px(12.5))
        .text_color(theme::ink_3())
        .opacity(0.65)
        .child(label.into())
}
