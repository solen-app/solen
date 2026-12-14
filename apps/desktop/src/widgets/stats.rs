//! 读数：一排标签与数，之间以竖线分开；速度的一格下面带最近 60 秒的折线。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, ClickEvent, Div, InteractiveElement as _, IntoElement, ParentElement as _, PathBuilder,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, canvas, div, point, px,
};

use crate::{format, theme};

/// 读数里的一格。
pub struct Stat {
    label: SharedString,
    value: SharedString,
    /// 小一号写在数后面的单位（`MB/s`、`/ 8`）
    unit: Option<SharedString>,
    /// 读数是一段文字（保存位置、代理）：字小一号，放不下时截断
    plain: bool,
    /// 文字读数放不下时折行完整显示（用于插件详情的安全隔离机制与未隔离原因）
    wrap: bool,
    /// 最近一段时间的速度（字节每秒，旧的在前）
    history: Option<Vec<f64>>,
    /// 单任务限速标签：Some(None) 表示不限，Some(Some(bps)) 表示已限速
    speed_limit: Option<Option<std::num::NonZeroU64>>,
}

impl Stat {
    /// 数：20 号字。
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Stat {
        Stat {
            label: label.into(),
            value: value.into(),
            unit: None,
            plain: false,
            wrap: false,
            history: None,
            speed_limit: None,
        }
    }

    /// 一段文字（保存位置）：15 号字。
    pub fn text(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Stat {
        Stat {
            plain: true,
            ..Stat::new(label, value)
        }
    }

    /// 文字读数放不下时折行完整展示，不做单行省略截断。
    pub fn wrap(mut self) -> Stat {
        self.wrap = true;
        self
    }

    /// 数后面小一号的单位。
    pub fn unit(mut self, unit: impl Into<SharedString>) -> Stat {
        self.unit = Some(unit.into());
        self
    }

    /// 下面画 `history` 的折线。
    pub fn history(mut self, history: Vec<f64>) -> Stat {
        self.history = Some(history);
        self
    }

    /// 在标签右侧显示单任务限速入口（`None` 为不限，`Some(bps)` 为限速值）。
    pub fn speed_limit(mut self, limit: Option<std::num::NonZeroU64>) -> Stat {
        self.speed_limit = Some(limit);
        self
    }
}

/// 读数，每行 `columns` 格（舞台上一行放下全部，窄的地方两格一行）；每行第一格左边不画竖线。
pub fn stats(cells: Vec<Stat>, columns: usize) -> Div {
    render_stats(
        cells,
        columns,
        None::<fn(&ClickEvent, &mut Window, &mut App)>,
    )
}

/// 带单任务限速点击回调的读数。
pub fn stats_with_limit(
    cells: Vec<Stat>,
    columns: usize,
    on_limit: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    render_stats(cells, columns, Some(on_limit))
}

fn render_stats(
    cells: Vec<Stat>,
    columns: usize,
    on_limit: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
) -> Div {
    let columns = columns.max(1);
    let mut on_limit = on_limit;
    div()
        .grid()
        .grid_cols(columns as u16)
        .gap_y(px(16.))
        .children(cells.into_iter().enumerate().map(|(index, stat)| {
            let first = index % columns == 0;
            let limit_el = stat.speed_limit.map(|limit| {
                let (text, active) = match limit {
                    Some(bps) => (
                        tr_format!("限 {}", "限 {}", "Limit {}", format::speed_limit(bps.get())),
                        true,
                    ),
                    None => (
                        tr!("限速 不限 ▾", "限速 不限 ▾", "Limit None ▾").to_owned(),
                        false,
                    ),
                };
                let el = div()
                    .id(("stat-limit", index))
                    .flex_none()
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .text_size(px(11.))
                    .text_color(if active {
                        theme::accent()
                    } else {
                        theme::ink_3()
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                    .child(text);
                if let Some(cb) = on_limit.take() {
                    el.on_click(cb)
                } else {
                    el
                }
            });
            div()
                .min_w_0()
                .pr(px(20.))
                .when(!first, |cell| {
                    cell.pl(px(20.)).border_l_1().border_color(theme::rule())
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(stat.label)
                        .children(limit_el),
                )
                .child(value(stat.value, stat.unit, stat.plain, stat.wrap))
                .children(stat.history.map(spark))
        }))
}

/// 读数：数 20 号，单位 12 号；文字 15 号，默认与数同高且放不下时截断，`wrap` 时折行完整展示。
fn value(value: SharedString, unit: Option<SharedString>, plain: bool, wrap: bool) -> Div {
    if wrap {
        return div()
            .mt(px(4.))
            .min_h(px(26.))
            .flex()
            .items_center()
            .text_size(px(if plain { 15. } else { 20. }))
            .line_height(px(22.))
            .child(div().min_w_0().child(value).children(unit.map(|unit| {
                div()
                    .ml(px(4.))
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .child(unit)
            })));
    }
    div()
        .mt(px(4.))
        .h(px(26.))
        .flex()
        .items_center()
        .text_size(px(if plain { 15. } else { 20. }))
        .child(
            div()
                .min_w_0()
                .flex()
                .items_baseline()
                .child(div().min_w_0().truncate().child(value))
                .children(unit.map(|unit| {
                    div()
                        .flex_none()
                        .ml(px(4.))
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .child(unit)
                })),
        )
}

/// 折线的高。
const SPARK_HEIGHT: f32 = 26.;

/// 速度的折线：按其中最大的一格归一，最大的一格贴着上边；全为 0 时是贴着下边的一条直线。
fn spark(history: Vec<f64>) -> impl IntoElement {
    let peak = history.iter().copied().fold(0., f64::max);
    let color = theme::accent();
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            if history.len() < 2 {
                return;
            }
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            // 线宽 1.4：上下各留半个线宽，峰值与 0 都不被裁掉
            let span = height - 1.4;
            let step = width / (history.len() - 1) as f32;
            let mut path = PathBuilder::stroke(px(1.4));
            for (index, speed) in history.iter().enumerate() {
                let share = if peak > 0. { (speed / peak) as f32 } else { 0. };
                let at = point(
                    bounds.origin.x + px(index as f32 * step),
                    bounds.origin.y + px(0.7 + span * (1. - share)),
                );
                if index == 0 {
                    path.move_to(at);
                } else {
                    path.line_to(at);
                }
            }
            window.paint_path(
                path.build().expect("折线只有直线段，宽高都是有限的数"),
                color,
            );
        },
    )
    .mt(px(8.))
    .w_full()
    .h(px(SPARK_HEIGHT))
}
