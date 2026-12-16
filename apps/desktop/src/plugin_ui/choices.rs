use std::collections::BTreeSet;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, div, img, px,
};
use serde_json::{Value, json};
use solen_app::plugin::{UiBlock, UiListItem};

use super::{FlowViewInputs, SelectValueFn};
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{i18n, theme};

impl FlowViewInputs {
    fn cached_avatar(&self, item: &UiListItem) -> Option<&super::Avatar> {
        item.avatar_jpeg.as_ref().map(|data| {
            self.avatars
                .get(data)
                .expect("视图中的头像已在同步输入状态时解码")
        })
    }

    pub fn avatar_error(&self, item: &UiListItem) -> Option<Div> {
        self.cached_avatar(item)?.as_ref().err().map(|_| {
            div()
                .text_size(px(12.))
                .text_color(theme::warn())
                .truncate()
                .child(tr!("头像损坏", "頭像損壞", "Damaged avatar"))
        })
    }

    /// 头像仅在当前会话视图内复用，视图销毁时从窗口图集清除。
    pub fn avatar(&self, item: &UiListItem, size: f32) -> Div {
        let base = div().size(px(size)).flex_none().rounded_full();
        if let Some(Ok(image)) = self.cached_avatar(item) {
            return base.child(
                img(image.clone())
                    .size_full()
                    .rounded_full()
                    .object_fit(gpui_kit::ObjectFit::Cover),
            );
        }
        let name = i18n::plugin(&item.title, &item.title_i18n);
        let initial = name
            .trim()
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_default();
        base.bg(theme::alpha(theme::accent(), 0.10))
            .text_color(theme::accent())
            .text_size(px(size * 0.40))
            .font_weight(FontWeight::MEDIUM)
            .flex()
            .items_center()
            .justify_center()
            .child(initial)
    }
}

pub(super) struct Choices<'a, V> {
    pub inputs: Option<&'a FlowViewInputs>,
    pub busy: bool,
    pub toward: Toward,
    pub select: &'a SelectValueFn<V>,
}

impl<V: 'static> Choices<'_, V> {
    pub fn render(&self, block: &UiBlock, cx: &Context<V>) -> Div {
        let (key, label, items, multi) = match block {
            UiBlock::List {
                key,
                label,
                label_i18n,
                items,
                ..
            } => (key, i18n::plugin(label, label_i18n), items, false),
            UiBlock::MultiList {
                key,
                label,
                label_i18n,
                items,
                ..
            } => (key, i18n::plugin(label, label_i18n), items, true),
            _ => unreachable!("只有列表块使用列表渲染器"),
        };
        let selected: BTreeSet<&str> = match self.inputs.and_then(|i| i.values.get(key)) {
            Some(Value::String(id)) => BTreeSet::from([id.as_str()]),
            Some(Value::Array(ids)) => ids.iter().filter_map(Value::as_str).collect(),
            _ => BTreeSet::new(),
        };
        let all = selected.len() == items.len();
        let header = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                widgets::caption(label.to_owned())
                    .flex_1()
                    .min_w_0()
                    .truncate(),
            )
            .when(multi, |row| {
                let k = key.clone();
                let select = self.select.clone();
                let ids: Vec<_> = items
                    .iter()
                    .filter(|_| !all)
                    .map(|item| item.id.clone())
                    .collect();
                row.child(
                    Button::new(
                        format!("flow-all-{key}"),
                        if all {
                            tr!("取消全选", "取消全選", "Clear all")
                        } else {
                            tr!("全选本页", "全選本頁", "Select page")
                        },
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .disabled(self.busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        select(this, k.clone(), json!(ids), cx);
                    })),
                )
            });
        let rows = items.iter().enumerate().map(|(idx, item)| {
            let checked = selected.contains(item.id.as_str());
            let color = if checked {
                theme::accent()
            } else {
                theme::outline()
            };
            let marker = div()
                .size(px(if multi { 17. } else { 14. }))
                .flex_none()
                .rounded(px(if multi { 5. } else { 7. }))
                .border_1()
                .border_color(color)
                .flex()
                .items_center()
                .justify_center()
                .when(checked, |d| {
                    if multi {
                        d.bg(color)
                            .text_color(theme::on())
                            .text_size(px(12.))
                            .child("✓")
                    } else {
                        d.child(widgets::dot(color, 6.))
                    }
                });
            let title = i18n::plugin(&item.title, &item.title_i18n).to_owned();
            let detail = item
                .detail
                .as_deref()
                .map(|d| i18n::plugin(d, &item.detail_i18n).to_owned());
            let row = div()
                .id(SharedString::from(format!("flow-list-{key}-{idx}")))
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .flex()
                .items_center()
                .gap(px(12.))
                .child(marker)
                .when_some(
                    self.inputs.filter(|_| item.avatar_jpeg.is_some()),
                    |row, inputs| row.child(inputs.avatar(item, 36.)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink())
                                .truncate()
                                .child(title),
                        )
                        .children(self.inputs.and_then(|inputs| inputs.avatar_error(item)))
                        .when_some(detail, |col, det| {
                            col.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_2())
                                    .truncate()
                                    .child(det),
                            )
                        }),
                );
            let row = if checked {
                widgets::lit(row, self.toward, theme::accent())
            } else {
                row.border_1()
                    .border_color(gpui_kit::transparent_black())
                    .hover(|s| s.bg(theme::wash()))
            };
            if self.busy {
                return row.opacity(0.65).into_any_element();
            }
            let select = self.select.clone();
            let k = key.clone();
            let id = item.id.clone();
            row.cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    select(this, k.clone(), Value::String(id.clone()), cx);
                }))
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(header)
            .children(rows)
    }
}
