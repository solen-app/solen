//! 读数：一排标签与数，之间以竖线分开；速度的一格下面带最近 60 秒的折线。

use gpui_kit::component::tooltip::Tooltip;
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
    /// 读数是一段文字（保存位置、代理）：字小一号，放不下时截断或按 `wrap` 换行
    plain: bool,
    /// 允许文字读数自然换行而不截断（用于插件详情的安全隔离状态与英文长能力摘要）
    wrap: bool,
    /// 单独占满一整行（用于完成页完整文件路径展示）
    span_full: bool,
    /// 鼠标悬停时展示的完整全文（如完整绝对路径）
    tooltip: Option<SharedString>,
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
            span_full: false,
            tooltip: None,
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

    /// 允许文字读数自然换行，避免插件详情的长隔离说明或英文能力摘要被省略号截断。
    pub fn wrap(mut self) -> Stat {
        self.wrap = true;
        self
    }

    /// 占满整行（独立于下方多列网格），用于长路径等需要完整展示的字段。
    pub fn span_full(mut self) -> Stat {
        self.span_full = true;
        self
    }

    /// 悬停时展示完整原文。
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Stat {
        self.tooltip = Some(text.into());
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
    let mut on_limit = on_limit;
    let mut full_rows = Vec::new();
    let mut grid_cells = Vec::new();
    for cell in cells {
        if cell.span_full {
            full_rows.push(cell);
        } else {
            grid_cells.push(cell);
        }
    }
    let mut container = div().flex().flex_col().gap(px(14.));
    for (idx, stat) in full_rows.into_iter().enumerate() {
        let val = value(
            stat.value,
            stat.unit,
            stat.plain,
            stat.wrap,
            stat.tooltip,
            ("stat-full-val", idx),
        );
        container = container.child(
            div()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(stat.label),
                )
                .child(val),
        );
    }
    if !grid_cells.is_empty() {
        let grid_cols = columns.min(grid_cells.len()).max(1);
        let grid = div()
            .grid()
            .grid_cols(grid_cols as u16)
            .gap_y(px(16.))
            .children(grid_cells.into_iter().enumerate().map(|(index, stat)| {
                let first = index % grid_cols == 0;
                let limit_el = stat.speed_limit.map(|limit| {
                    let (text, active) = match limit {
                        Some(bps) => (
                            tr_format!(
                                "限 {}",
                                "限 {}",
                                "Limit {}",
                                format::speed_limit(bps.get())
                            ),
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
                    .pr(px(16.))
                    .when(!first, |cell| {
                        cell.pl(px(16.)).border_l_1().border_color(theme::rule())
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
                    .child(value(
                        stat.value,
                        stat.unit,
                        stat.plain,
                        stat.wrap,
                        stat.tooltip,
                        ("stat-grid-val", index),
                    ))
                    .children(stat.history.map(spark))
            }));
        container = container.child(grid);
    }
    container
}

/// 读数：数 20 号，单位 12 号；文字 15 号，与数同高。默认放不下时截断，`wrap` 为真时允许自然换行。
fn value(
    value: SharedString,
    unit: Option<SharedString>,
    plain: bool,
    wrap: bool,
    tooltip: Option<SharedString>,
    id: (&'static str, usize),
) -> Div {
    let text_el = if wrap {
        div().min_w_0().line_height(px(21.)).child(value)
    } else {
        div().min_w_0().truncate().child(value)
    };
    let inner = div()
        .id(id)
        .min_w_0()
        .flex()
        .items_baseline()
        .child(text_el)
        .children(unit.map(|unit| {
            div()
                .flex_none()
                .ml(px(4.))
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .child(unit)
        }))
        .when_some(tooltip, |el, tip| {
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
        });
    let box_el = div()
        .mt(px(4.))
        .flex()
        .items_center()
        .text_size(px(if plain { 15. } else { 20. }))
        .child(inner);
    if wrap {
        box_el.min_h(px(26.))
    } else {
        box_el.h(px(26.))
    }
}

/// 折线的高。
const SPARK_HEIGHT: f32 = 30.;

/// 速度的面积折线：柔和单色面积漫射 + 1.6px 折线 + 末端实时亮点；起步期自适应展开前导零窗，避免缩成右端尖刺。
fn spark(history: Vec<f64>) -> impl IntoElement {
    let clean: Vec<f64> = history
        .into_iter()
        .map(|v| if v.is_finite() { v.max(0.) } else { 0. })
        .collect();
    let peak = clean.iter().copied().fold(0., f64::max);
    let visible: Vec<f64> = if peak > 0. {
        let first_nz = clean.iter().position(|&v| v > 0.).unwrap_or(0);
        let start = first_nz
            .saturating_sub(1)
            .min(clean.len().saturating_sub(2));
        clean[start..].to_vec()
    } else {
        clean
    };
    let scale = (peak * 1.18).max(1.);
    let color = theme::accent();
    let fill_color = theme::alpha(color, 0.16);
    let head_color = theme::core();
    let baseline_color = theme::rule();
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            if visible.len() < 2 {
                return;
            }
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let pad_top = 3.0;
            let pad_bot = 1.5;
            let span = (height - pad_top - pad_bot).max(1.);
            let step = width / (visible.len() - 1) as f32;
            let bottom_y = bounds.origin.y + px(height - pad_bot);
            let mut pts = Vec::with_capacity(visible.len());
            for (index, speed) in visible.iter().enumerate() {
                let share = if peak > 0. {
                    ((speed / scale) as f32).clamp(0., 1.)
                } else {
                    0.
                };
                pts.push(point(
                    bounds.origin.x + px(index as f32 * step),
                    bounds.origin.y + px(pad_top + span * (1. - share)),
                ));
            }
            // 底基准细线
            let mut base = PathBuilder::stroke(px(1.));
            base.move_to(point(bounds.origin.x, bottom_y));
            base.line_to(point(bounds.origin.x + bounds.size.width, bottom_y));
            if let Ok(path) = base.build() {
                window.paint_path(path, baseline_color);
            }
            // 单色面积柔和填充
            if peak > 0. {
                let mut area = PathBuilder::fill();
                area.move_to(point(pts[0].x, bottom_y));
                for &pt in &pts {
                    area.line_to(pt);
                }
                area.line_to(point(pts[pts.len() - 1].x, bottom_y));
                area.close();
                if let Ok(path) = area.build() {
                    window.paint_path(path, fill_color);
                }
            }
            // 折线本体
            let mut line = PathBuilder::stroke(px(1.6));
            for (index, &pt) in pts.iter().enumerate() {
                if index == 0 {
                    line.move_to(pt);
                } else {
                    line.line_to(pt);
                }
            }
            window.paint_path(
                line.build().expect("折线只有直线段，宽高都是有限的数"),
                color,
            );
            // 末端实时亮点（有速度时点亮）
            if peak > 0.
                && let Some(&last) = pts.last()
            {
                let mut dot = PathBuilder::fill();
                let r = px(2.4);
                dot.move_to(point(last.x, last.y - r));
                dot.line_to(point(last.x + r, last.y));
                dot.line_to(point(last.x, last.y + r));
                dot.line_to(point(last.x - r, last.y));
                dot.close();
                if let Ok(path) = dot.build() {
                    window.paint_path(path, head_color);
                }
            }
        },
    )
    .mt(px(6.))
    .w_full()
    .h(px(SPARK_HEIGHT))
}
