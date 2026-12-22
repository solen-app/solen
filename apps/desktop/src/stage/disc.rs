//! 圆盘与盘内读数：圆盘的位置与它代表的状态报给窗口背景（日冕从它边上放出），圆盘本身由背景画；读数放在铺着的那一
//! 帧里日冕的圆心，日冕滑动时跟着走（见 [`crate::backdrop`]）。

use gpui_kit::{
    App, Div, FontWeight, Hsla, IntoElement, ParentElement as _, Pixels, Point, SharedString,
    Styled as _, canvas, div, point, px,
};
use solen_scene::Mode;

use crate::{backdrop, theme};

/// 盘里一行字最宽多少；圆盘小时再收到离盘边各 [`DISC_PADDING`]。
const TEXT_WIDTH: f32 = 250.;
const DISC_PADDING: f32 = 20.;
/// 大字的字号：数字（百分比、时长）与一句话（准备到哪一步）。
const FIGURE_SIZE: f32 = 68.;
const PHRASE_SIZE: f32 = 26.;

/// 设置开着时圆盘的半径、圆心在窗口右下角外多远；圆心的横坐标不小于 [`CORNER_LEAST`]：窗口窄时不压到设置的内容上。
const CORNER_RADIUS: f32 = 330.;
const CORNER_OUT: (f32, f32) = (60., 110.);
const CORNER_LEAST: f32 = 1355.;

/// 盘内读数：最上面的小字（状态）、大字与下面一行说明。
pub struct Readout {
    pub state: SharedString,
    /// 状态小字的颜色
    pub tone: Hsla,
    pub big: Big,
    /// 说明；没有时为空
    pub line: String,
}

/// 盘里的大字。
pub enum Big {
    /// 数，`unit` 小一号写在后面（`42` `%`）
    Figure {
        number: String,
        unit: Option<String>,
    },
    /// 一句话
    Phrase(String),
}

impl Big {
    /// 向下取整的百分比（`fraction` 为 0 到 1）：没做完不写 100%。
    pub fn percent(fraction: f32) -> Big {
        Big::Figure {
            number: format!("{}", (fraction.clamp(0., 1.) * 100.).floor()),
            unit: Some("%".to_owned()),
        }
    }

    /// 字节数（`1.2 GB`：数与单位分开写）。
    pub fn bytes(bytes: u64) -> Big {
        let (number, unit) = crate::stage::stats::split(crate::format::bytes(bytes));
        Big::Figure {
            number,
            unit: Some(unit),
        }
    }

    /// 还没有数（准备中、不知道合计）。
    pub fn none() -> Big {
        Big::Figure {
            number: "—".to_owned(),
            unit: None,
        }
    }
}

/// 圆盘：圆心 `center`（窗口坐标）、半径 `radius`，代表的状态 `mode` 报给窗口背景；盘里放 `content`（一般是
/// [`readout`]）。返回的一层放在窗口的根上（它的原点即窗口的原点）。
pub fn disc(
    center: Point<Pixels>,
    radius: f32,
    mode: Mode,
    content: impl IntoElement,
    cx: &App,
) -> Div {
    let at = backdrop::shown_disc(cx).map_or(center, |(shown, _)| shown);
    let place = |center: Point<Pixels>| {
        div()
            .absolute()
            .left(center.x - px(radius))
            .top(center.y - px(radius))
            .size(px(2. * radius))
    };
    div()
        .absolute()
        .top_0()
        .left_0()
        .child(
            place(center).child(backdrop::disc_floor()).child(
                canvas(
                    move |_, _, cx| {
                        backdrop::report_disc(
                            backdrop::Disc {
                                center,
                                radius,
                                mode,
                            },
                            cx,
                        );
                    },
                    |_, _, _, _| {},
                )
                .size_full(),
            ),
        )
        .child(
            place(at)
                .flex()
                .items_center()
                .justify_center()
                .child(content),
        )
}

/// 设置开着时的圆盘：圆心在窗口右下角外，只露出一道弧（稿 C8）。`width` 与 `height` 为窗口的宽高。
pub fn corner_disc(width: f32, height: f32, cx: &App) -> Div {
    let center = (
        (width + CORNER_OUT.0).max(CORNER_LEAST),
        height + CORNER_OUT.1,
    );
    disc(
        point(px(center.0), px(center.1)),
        CORNER_RADIUS,
        Mode::Settings,
        div(),
        cx,
    )
}

/// 盘内读数，圆盘半径为 `radius`：状态小字、大字与一行说明，居中。
pub fn readout(readout: &Readout, radius: f32) -> Div {
    let width = TEXT_WIDTH.min(2. * (radius - DISC_PADDING));
    let figure_size = FIGURE_SIZE.min(width / 4.);
    let phrase_size = PHRASE_SIZE.min(width / 5.);
    let big = match &readout.big {
        Big::Figure { number, unit } => div()
            .flex()
            .items_baseline()
            .text_size(px(figure_size))
            .line_height(px(figure_size))
            .font_weight(FontWeight::LIGHT)
            .child(number.clone())
            .children(unit.clone().map(|unit| {
                div()
                    .ml(px(4.))
                    .text_size(px(figure_size * 0.36))
                    .line_height(px(figure_size * 0.36))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(theme::ink_2())
                    .child(unit)
            })),
        Big::Phrase(text) => div()
            .max_w(px(width))
            .text_size(px(phrase_size))
            .line_height(px(phrase_size * 1.3))
            .font_weight(FontWeight::MEDIUM)
            .truncate()
            .child(text.clone()),
    };
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(if radius < 100. { 5. } else { 10. }))
        .text_center()
        .child(
            div()
                .text_size(px(12.))
                .text_color(readout.tone)
                .child(readout.state.clone()),
        )
        .child(big)
        .child(
            div()
                .max_w(px(width))
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(theme::ink_2())
                .line_clamp(2)
                .child(readout.line.clone()),
        )
}
