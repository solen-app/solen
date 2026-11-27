//! 舞台的骨架：标题块在左上；圆盘与盘内读数；下半部自下而上是操作一行（左边是最近的信号）、分隔线、内容区（读数、
//! 说明、BT 的诊断）、步骤条。各状态填什么见 [`crate::stage`]；这里排版、把操作接到任务上。舞台的各块按窗口坐标
//! 绝对定位（[`Layout`]），圆心报给窗口背景，日冕从它边上放出。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Task, div, point, px,
};
use hs_dlx_app::{Check, Status, TaskId};

use super::Shell;
use crate::stage::{self, Act, Scene};
use crate::tasks::Row;
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, Kind, Size};
use crate::{format, theme};

/// 列表一栏右边到舞台的内容的间距、舞台的内容离窗口右边多远。
pub(super) const STAGE_GAP: f32 = 44.;
pub(super) const STAGE_RIGHT: f32 = 24.;
/// 舞台的最小宽：一行放得下四格读数与操作。
pub(super) const STAGE_MIN_WIDTH: f32 = 560.;
/// 有舞台时窗口的最小高：圆盘（半径最小时）与下半部不重叠。
pub(super) const STAGE_MIN_HEIGHT: f32 = 700.;
/// 标题块离顶栏多远、最宽多少。
const TITLE_TOP: f32 = 20.;
const TITLE_WIDTH: f32 = 360.;
/// 下半部离窗口底边多远、最高到圆盘下方多远：内容多时内容区在这之间滚动，不压到圆盘上。
const BOTTOM: f32 = 24.;
const BELOW_DISC: f32 = 24.;
/// 以 900 点高的窗口为准（稿）：圆心离窗口顶 372。圆盘半径为窗口高的六分之一，限在这两者之间。
const CENTER_SHARE: f32 = 372. / 900.;
const MIN_RADIUS: f32 = 110.;
const MAX_RADIUS: f32 = 168.;
/// 圆心在舞台的内容（列表一栏右边 [`STAGE_GAP`] 到窗口右边 [`STAGE_RIGHT`]）宽的中点偏左多少：1440 × 900 的窗口
/// 里圆心在 (1030, 372)（稿）。
const CENTER_LEFT: f32 = 6.;

/// 舞台的位置（窗口坐标，逻辑点）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Layout {
    /// 舞台的内容的左边
    pub left: f32,
    pub center: (f32, f32),
    pub radius: f32,
}

/// 窗口宽 `width`、高 `height`，列表一栏宽 `column`（左边距 `column_left`）时舞台的位置。
pub(super) fn layout(width: f32, height: f32, column_left: f32, column: f32) -> Layout {
    let left = column_left + column + STAGE_GAP;
    let right = width - STAGE_RIGHT;
    Layout {
        left,
        center: ((left + right) / 2. - CENTER_LEFT, height * CENTER_SHARE),
        radius: (height / 6.).clamp(MIN_RADIUS, MAX_RADIUS),
    }
}

/// 一个 BT 任务的诊断：在诊断中，或诊断的结果（诊断不了时为原因）。只对诊断时那一次运行（任务停过、开始或停止了做种
/// 之后不再显示）。
pub(super) struct Diagnosis {
    id: TaskId,
    /// 诊断时任务的运行：停下的次数（[`Row::reading`]）与在不在做种
    run: (u64, bool),
    result: Option<Result<Vec<Check>, String>>,
    _running: Task<()>,
}

impl Shell {
    /// 任务 `row` 的舞台：`scene` 为它此刻要填的，放在 `layout`。返回的一层撑满窗口（原点即窗口的原点）。
    pub(super) fn render_stage(
        &self,
        row: &Row,
        scene: Scene,
        layout: Layout,
        cx: &Context<Self>,
    ) -> Div {
        let Scene {
            readout,
            mode,
            steps,
            stats,
            notes,
            diagnose,
            acts,
        } = scene;
        let disc = stage::disc(
            point(px(layout.center.0), px(layout.center.1)),
            layout.radius,
            mode,
            stage::readout(&readout, layout.radius),
            cx,
        );
        let mut content: Vec<AnyElement> = Vec::new();
        if !stats.is_empty() {
            let columns = stats.len();
            content.push(widgets::stats(stats, columns).into_any_element());
        }
        if !notes.is_empty() {
            content.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(
                        notes
                            .into_iter()
                            .map(|note| widgets::note(note.text, note.warn)),
                    )
                    .into_any_element(),
            );
        }
        if diagnose && let Some(section) = self.diagnosis_section(row, cx) {
            content.push(section.into_any_element());
        }
        let below = div()
            .absolute()
            .left(px(layout.left))
            .right(px(STAGE_RIGHT))
            .top(px(layout.center.1 + layout.radius + BELOW_DISC))
            .bottom(px(BOTTOM))
            .flex()
            .flex_col()
            .justify_end()
            .gap(px(20.))
            .child(widgets::steps(steps, theme::accent()).flex_none())
            .when(!content.is_empty(), |below| {
                below.child(
                    div()
                        .id("stage-content")
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .children(content),
                )
            })
            .child(div().flex_none().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_end()
                    .gap(px(24.))
                    .child(stage::record(row).flex_1().min_w_0())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .gap(px(10.))
                            .children(acts.into_iter().map(|act| self.act(row, act, cx))),
                    ),
            );
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(title(row, layout.left))
            .child(disc)
            .child(below)
    }

    /// 操作一行里的一个按钮。
    fn act(&self, row: &Row, act: Act, cx: &Context<Self>) -> Button {
        let id = row.task.id;
        match act {
            Act::Discard { confirm } => {
                let confirming = confirm && self.confirm_discard == Some(id);
                let (label, kind) = if confirming {
                    ("再点一次：删除已下的内容", Kind::Warn)
                } else {
                    ("放弃任务", Kind::Text)
                };
                Button::new("discard", label, kind).on_click(
                    cx.listener(move |this, _, _, cx| this.discard(id, confirming || !confirm, cx)),
                )
            }
            Act::Pause => Button::new("pause", "暂停", Kind::Secondary)
                .on_click(cx.listener(move |this, _, _, cx| this.tasks.read(cx).pause(id))),
            Act::Offload => {
                Button::new("offload", "交给 PikPak 云离线", Kind::Secondary).on_click(cx.listener(
                    move |this, _, _, cx| this.tasks.update(cx, |tasks, cx| tasks.offload(id, cx)),
                ))
            }
        }
    }
    /// 在下或做种的 BT 任务的诊断一节：没诊断过时是「诊断」按钮，诊断中写在诊断，诊断过的逐项列出结论（可再诊断）。
    pub(super) fn diagnosis_section(&self, row: &Row, cx: &Context<Self>) -> Option<Div> {
        let active = row.task.status == Status::Running || row.task.seeding;
        if row.task.spec.torrent().is_none() || !active {
            return None;
        }
        let id = row.task.id;
        let run = (row.reading, row.task.seeding);
        let shown = self
            .diagnosis
            .as_ref()
            .filter(|diagnosis| diagnosis.id == id && diagnosis.run == run);
        let button = |label: &'static str| {
            Button::new("diagnose", label, Kind::Secondary)
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| this.diagnose(id, run, cx)))
        };
        let body: AnyElement =
            match shown.map(|diagnosis| &diagnosis.result) {
                None => button("诊断网络与节点").into_any_element(),
                Some(None) => widgets::note("在诊断…", false).into_any_element(),
                Some(Some(Err(reason))) => div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.))
                    .child(widgets::error_text(reason.clone()))
                    .child(button("再诊断一次"))
                    .into_any_element(),
                Some(Some(Ok(checks))) => div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.))
                    .children(checks.iter().map(|check| {
                        widgets::check_line(check.level, &check.text).into_any_element()
                    }))
                    .child(button("再诊断一次"))
                    .into_any_element(),
            };
        Some(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(widgets::caption("诊断"))
                .child(body),
        )
    }

    /// 诊断 BT 任务 `id`（这时的运行为 `run`），结果写进诊断一节；之前的结果作废。
    fn diagnose(&mut self, id: TaskId, run: (u64, bool), cx: &mut Context<Self>) {
        let handle = self.tasks.read(cx).service().diagnose(id);
        let running = cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(checks)) => Ok(checks),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("诊断中途出错：{join}")),
            };
            // 诊断期间窗口关掉时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                if let Some(diagnosis) = this.diagnosis.as_mut().filter(|d| d.id == id) {
                    diagnosis.result = Some(result);
                    cx.notify();
                }
            });
        });
        self.diagnosis = Some(Diagnosis {
            id,
            run,
            result: None,
            _running: running,
        });
        cx.notify();
    }
}

/// 标题块：任务名（20 号，最多两行）与下面一行来源与种类。
fn title(row: &Row, left: f32) -> Div {
    let spec = &row.task.spec;
    let kind = match &spec.kind {
        hs_dlx_app::Kind::Pending(_) => None,
        hs_dlx_app::Kind::Hls(_) => Some("HLS"),
        hs_dlx_app::Kind::File(_) => Some("文件"),
        hs_dlx_app::Kind::Torrent(_) => Some("BT"),
        hs_dlx_app::Kind::Cloud(_) => Some("PikPak 云离线"),
        hs_dlx_app::Kind::Web(_) => Some("网页视频"),
    };
    let source = format::source(&spec.url);
    div()
        .absolute()
        .left(px(left))
        .top(px(TITLE_HEIGHT + TITLE_TOP))
        .w(px(TITLE_WIDTH))
        .child(
            div()
                .text_size(px(20.))
                .line_height(px(26.))
                .font_weight(FontWeight::SEMIBOLD)
                .line_clamp(2)
                .child(spec.title.clone()),
        )
        .child(
            div()
                .mt(px(4.))
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .truncate()
                .child(match kind {
                    Some(kind) => format!("{source} · {kind}"),
                    None => source,
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1440 × 900、列表一栏 592 宽时与稿一致：舞台从 656 起，圆心 (1030, 372)，半径 150。
    #[test]
    fn the_stage_matches_the_mockup() {
        let layout = layout(1440., 900., 20., 592.);
        assert_eq!(layout.left, 656.);
        assert_eq!(layout.center, (1030., 372.));
        assert_eq!(layout.radius, 150.);
        assert_eq!(super::layout(1440., 500., 20., 592.).radius, MIN_RADIUS);
    }
}
