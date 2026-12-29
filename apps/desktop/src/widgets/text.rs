//! 文字与小件：窗口根的排字、等宽字、说明、出错的一行与说明、「复制」、圆点、检测的一项。

use gpui_kit::{
    Div, ElementId, FontFallbacks, FontFeatureTag, FontFeatures, Hsla, InteractiveElement as _,
    ParentElement as _, SharedString, Stateful, StatefulInteractiveElement as _, Styled, div, px,
};

use super::{MONO, TEXT_LINE};
use crate::theme;

/// 窗口的根：字体（[`super::SANS`]）里没有的字（中文）落到系统界面字体；数字一律用等宽字形，跳动时不左右晃。
pub fn typeset<E: Styled>(mut root: E) -> E {
    #[cfg(target_os = "macos")]
    let (sc, tc) = ("PingFang SC", "PingFang TC");
    #[cfg(target_os = "windows")]
    let (sc, tc) = ("Microsoft YaHei UI", "Microsoft JhengHei UI");
    #[cfg(target_os = "linux")]
    let (sc, tc) = ("Noto Sans CJK SC", "Noto Sans CJK TC");
    let mut fonts = [
        sc,
        tc,
        ".SystemUIFont",
        "Noto Sans CJK JP",
        "Noto Sans CJK KR",
    ];
    if crate::i18n::current() == solen_app::Language::Hant {
        fonts.swap(0, 1);
    }
    root.text_style().font_fallbacks =
        Some(FontFallbacks::from_fonts(fonts.map(str::to_owned).into()));
    root.font_family(super::SANS)
        .font_features(FontFeatures::new([(
            FontFeatureTag::expect_valid(*b"tnum"),
            1,
        )]))
}

/// 用等宽字（地址、路径、时刻）；同一段里的中文落到系统字体。
pub fn mono<E: Styled>(element: E) -> E {
    element.font_family(MONO)
}

/// 一段说明；`warn` 时为要处理的，用警告色。
pub fn note(text: impl Into<SharedString>, warn: bool) -> Div {
    div()
        .min_w_0()
        .text_size(px(13.))
        .line_height(px(TEXT_LINE))
        .text_color(if warn { theme::warn() } else { theme::ink_2() })
        .child(text.into())
}

/// 要用户留意的一行字（操作没成、输入不对）。
pub fn error_text(text: impl Into<SharedString>) -> Div {
    note(text, true)
}

/// 小字的「复制」：轻量描边微按钮，与静态字段标签清晰区分。点了把 `text` 原样放进剪贴板。
pub fn copy_link(id: impl Into<ElementId>, text: String) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px(px(7.))
        .py(px(1.))
        .rounded(px(super::KEY_RADIUS))
        .bg(theme::wash())
        .border_1()
        .border_color(theme::rule())
        .text_size(px(11.5))
        .text_color(theme::ink_2())
        .cursor_pointer()
        .hover(|s| {
            s.bg(theme::hover())
                .border_color(theme::outline())
                .text_color(theme::ink())
        })
        .on_click(move |_, _, cx| crate::clipboard::write_text(text.clone(), cx))
        .child(tr!("复制", "複製", "Copy"))
}

/// 实心的小圆点，`size` 为直径。
pub fn dot(color: Hsla, size: f32) -> Div {
    div().size(px(size)).flex_none().rounded_full().bg(color)
}

/// 检测或诊断的一项：按结论着色的圆点与说明。
pub fn check_line(level: solen_app::CheckLevel, text: &str) -> Div {
    let color = match level {
        solen_app::CheckLevel::Ok => theme::accent(),
        solen_app::CheckLevel::Warn => theme::alpha(theme::warn(), 0.55),
        solen_app::CheckLevel::Bad => theme::warn(),
    };
    div()
        .flex()
        .items_start()
        .gap(px(10.))
        .child(div().pt(px(7.)).child(dot(color, 6.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.))
                .line_height(px(TEXT_LINE))
                .child(text.to_owned()),
        )
}
