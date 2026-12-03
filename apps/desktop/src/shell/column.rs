//! 有任务时的主体：左边一栏（粘贴栏、剪贴板提示、分组的任务列表），右边是设置页，或选中任务的舞台（另一层，见
//! skeleton）。

use gpui_kit::{
    AnyElement, Context, Div, IntoElement, ParentElement as _, StyleRefinement, Styled as _, div,
    px,
};

use super::{COLUMN_GAP, COLUMN_LEFT, COLUMN_TOP, Clip, Shell};
use crate::theme;
use crate::ui::PAD;
use crate::widgets::{self, Button, Kind, Size};

impl Shell {
    /// 主体：`column` 为列表一栏的宽。
    pub(super) fn render_body(&self, column: f32, cx: &Context<Self>) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .gap(px(COLUMN_GAP))
            .pl(px(COLUMN_LEFT))
            .pr(px(PAD))
            .pt(px(COLUMN_TOP))
            .pb(px(PAD))
            .child(self.render_column(column, cx))
            .children(self.settings.as_ref().map(|(view, _)| view.clone()))
    }

    /// 列表一栏，宽 `width`。
    fn render_column(&self, width: f32, cx: &Context<Self>) -> Div {
        div()
            .w(px(width))
            .flex_none()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(self.paste.clone())
            .children(self.clipboard.as_ref().map(|clip| clipboard_hint(clip, cx)))
            // 撑满一栏剩下的高
            .child(
                self.list
                    .clone()
                    .cached(StyleRefinement::default().flex_1().w_full().min_h_0()),
            )
    }
}

/// 剪贴板里有一条还不是任务的链接：「剪贴板里有一条链接 … 用它 ↵」（粘贴栏空着时回车即用它）。
pub(super) fn clipboard_hint(clip: &Clip, cx: &Context<Shell>) -> AnyElement {
    let shown = match clip.url.scheme() {
        "magnet" => clip
            .url
            .query_pairs()
            .find(|(name, _)| name == "dn")
            .map_or_else(|| "磁力链接".to_owned(), |(_, name)| name.into_owned()),
        _ => format!(
            "{}{}",
            clip.url.host_str().unwrap_or_default(),
            clip.url.path()
        ),
    };
    div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(10.))
        .px(px(4.))
        .text_size(px(12.))
        .child(
            div()
                .flex_none()
                .text_color(theme::ink_3())
                .child("剪贴板里有一条链接"),
        )
        .child(
            widgets::mono(div())
                .min_w_0()
                .truncate()
                .text_color(theme::ink_2())
                .child(shown),
        )
        .child(
            Button::new("use-clipboard", "用它", Kind::Secondary)
                .size(Size::Small)
                .detail("↵")
                .on_click(cx.listener(|this, _, window, cx| this.use_clipboard(window, cx))),
        )
        .into_any_element()
}
