//! 步骤条：一条任务从粘贴到完成走的各步，横排，放不下时换行。

use gpui_kit::{
    Div, Hsla, IntoElement, ParentElement as _, SharedString, Styled as _, div, linear_color_stop,
    linear_gradient, px,
};

use crate::theme;

/// 一步走到哪了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// 走过了
    Done,
    /// 正在走
    Now,
    /// 暂停在这一步
    Paused,
    /// 停在这一步：没成，或等用户
    Stopped,
    /// 还没到
    Waiting,
}

/// 各步按先后排开，之间连线按阶段分层呈现微光引线过渡：
/// - 已完成段：静态低亮度主色实线（`now @ 0.35`）；
/// - 当前活跃段：从前驱节点向当前节点渐亮的单色光痕（`now @ 0.15 → core @ 0.85`）；
/// - 暂停段：静态低亮度中性线（`ink @ 0.22`）；
/// - 失败/待处理段：收敛为静态警告色标示（`warn @ 0.65`）；
/// - 未到达段：`rule`（`ink @ 0.10`）。
pub fn steps(items: impl IntoIterator<Item = (SharedString, Step)>, now: Hsla) -> Div {
    let mut row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(10.))
        .gap_y(px(6.))
        .text_size(px(12.));
    let mut prev_step: Option<Step> = None;
    for (index, (text, step)) in items.into_iter().enumerate() {
        if index > 0 {
            let connector = div().w(px(20.)).h(px(1.)).rounded_full();
            let connector = match (prev_step, step) {
                (_, Step::Now) => connector.bg(linear_gradient(
                    90.,
                    linear_color_stop(theme::alpha(now, 0.15), 0.),
                    linear_color_stop(theme::alpha(theme::core(), 0.85), 1.),
                )),
                (_, Step::Stopped) => connector.bg(theme::alpha(theme::warn(), 0.65)),
                (_, Step::Paused) => connector.bg(theme::alpha(theme::ink(), 0.22)),
                (Some(Step::Done), Step::Done) => connector.bg(theme::alpha(now, 0.35)),
                _ => connector.bg(theme::rule()),
            };
            row = row.child(connector);
        }
        prev_step = Some(step);
        let (dot, color, ring) = match step {
            Step::Done => (theme::ink_2(), theme::ink_2(), false),
            Step::Now => (now, now, true),
            Step::Paused => (theme::ink_2(), theme::ink(), true),
            Step::Stopped => (theme::warn(), theme::warn(), true),
            Step::Waiting => (theme::alpha(theme::ink(), 0.3), theme::ink_3(), false),
        };
        row = row.child(
            div()
                .flex()
                .items_center()
                // 圆点占 12 宽、两边各空 3：离字 6
                .gap(px(3.))
                .whitespace_nowrap()
                .text_color(color)
                .child(marker(dot, ring))
                .child(text),
        );
    }
    row
}

/// 一步前面的圆点：直径 6；正在走与停下的外面多一圈同色的淡环（实边，不是光）。
fn marker(color: Hsla, ring: bool) -> impl IntoElement {
    let dot = div().size(px(6.)).rounded_full().bg(color);
    if ring {
        div()
            .size(px(12.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme::alpha(color, 0.22))
            .child(dot)
    } else {
        div()
            .size(px(12.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .child(dot)
    }
}
