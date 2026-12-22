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
/// - 已完成段：静态低亮度主色实线（`now @ 0.45`）；
/// - 当前活跃段：从前驱节点向当前节点渐亮的单色光痕（`now @ 0.24 → 0.78`，右端 `10px` 叠加 `core @ 0.0 → 0.96`）；
/// - 暂停段：静态低亮度中性线（`ink @ 0.28`）；
/// - 失败/待处理段：收敛为静态警告色标示（`warn @ 0.75`）；
/// - 未到达段：`rule`（`ink @ 0.10`）。
pub fn steps(items: impl IntoIterator<Item = (SharedString, Step)>, now: Hsla) -> Div {
    let mut row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(6.))
        .gap_y(px(6.))
        .text_size(px(12.));
    let mut prev_step: Option<Step> = None;
    for (index, (text, step)) in items.into_iter().enumerate() {
        let connector = (index > 0).then(|| {
            let line = div()
                .relative()
                .w(px(18.))
                .h(px(2.))
                .rounded_full()
                .overflow_hidden();
            match (prev_step, step) {
                (_, Step::Now) => line
                    .bg(linear_gradient(
                        90.,
                        linear_color_stop(theme::alpha(now, 0.24), 0.),
                        linear_color_stop(theme::alpha(now, 0.78), 1.),
                    ))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(px(10.))
                            .rounded_full()
                            .bg(linear_gradient(
                                90.,
                                linear_color_stop(theme::alpha(theme::core(), 0.0), 0.),
                                linear_color_stop(theme::alpha(theme::core(), 0.96), 1.),
                            )),
                    ),
                (_, Step::Stopped) => line.bg(theme::alpha(theme::warn(), 0.75)),
                (_, Step::Paused) => line.bg(theme::alpha(theme::ink(), 0.28)),
                (Some(Step::Done), Step::Done) => line.bg(theme::alpha(now, 0.45)),
                _ => line.bg(theme::rule()),
            }
        });
        prev_step = Some(step);
        let (dot, color, ring, done_check) = match step {
            Step::Done => (theme::alpha(now, 0.85), theme::ink_2(), false, true),
            Step::Now => (now, now, true, false),
            Step::Paused => (theme::ink_2(), theme::ink(), true, false),
            Step::Stopped => (theme::warn(), theme::warn(), true, false),
            Step::Waiting => (
                theme::alpha(theme::ink(), 0.3),
                theme::ink_3(),
                false,
                false,
            ),
        };
        let mut node = div().flex().items_center().gap(px(6.));
        if let Some(line) = connector {
            node = node.child(line);
        }
        node = node.child(
            div()
                .flex()
                .items_center()
                .gap(px(5.))
                .whitespace_nowrap()
                .text_color(color)
                .child(marker(dot, ring, done_check))
                .child(text),
        );
        row = row.child(node);
    }
    row
}

/// 一步前面的标记：走过为低饱和主题色微勾环，正在走与停下为同色实点加淡环。
fn marker(color: Hsla, ring: bool, done_check: bool) -> impl IntoElement {
    if done_check {
        return div()
            .size(px(14.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme::alpha(color, 0.16))
            .border_1()
            .border_color(theme::alpha(color, 0.46))
            .text_size(px(9.))
            .text_color(color)
            .child("✓");
    }
    let dot = div().size(px(6.)).rounded_full().bg(color);
    if ring {
        div()
            .size(px(14.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme::alpha(color, 0.30))
            .border_1()
            .border_color(theme::alpha(theme::core(), 0.32))
            .child(dot)
    } else {
        div()
            .size(px(14.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .child(dot)
    }
}
