use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _, ListAlignment,
    ListState, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, div, img, list, px,
};
use serde_json::{Value, json};
use solen_app::PluginFlowPhase;
use solen_app::plugin::{UiBlock, UiListItem, ui::MAX_MULTI_SELECTION};

use super::{FlowViewInputs, MediaCallbacks, SelectValueFn};
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{i18n, theme};

impl FlowViewInputs {
    fn cached_avatar(&self, item: &UiListItem) -> Option<&super::Avatar> {
        item.avatar_jpeg
            .as_ref()
            .map(|data| self.avatars.get(data).expect("绘制头像前已解码"))
    }

    pub fn avatar_error(&self, item: &UiListItem) -> Option<Div> {
        let label = if item.avatar_error.is_some() {
            tr!("头像未加载", "頭像未載入", "Avatar unavailable")
        } else {
            self.cached_avatar(item)?.as_ref().err()?;
            tr!("头像损坏", "頭像損壞", "Damaged avatar")
        };
        let notice = div()
            .text_size(px(12.))
            .text_color(theme::warn())
            .truncate()
            .child(label);
        let Some(reason) = item.avatar_error.clone() else {
            return Some(notice);
        };
        Some(
            div().child(
                notice
                    .id(SharedString::from(format!("avatar-error-{}", item.id)))
                    .tooltip(move |window, cx| {
                        let reason = reason.clone();
                        Tooltip::element(move |_, _| {
                            div()
                                .max_w(px(300.))
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .child(reason.clone())
                        })
                        .build(window, cx)
                    }),
            ),
        )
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

/// 有后续数据时，末行在进入预绘制范围时请求下一批。空列表保留一行用于加载或空状态。
pub(super) struct MediaList {
    state: ListState,
    loaded: usize,
}

impl MediaList {
    pub(super) fn new(loaded: usize, more: bool) -> Self {
        Self {
            state: ListState::new(Self::rows(loaded, more), ListAlignment::Top, px(240.)),
            loaded,
        }
    }

    fn rows(loaded: usize, more: bool) -> usize {
        loaded + usize::from(more || loaded == 0)
    }

    pub(super) fn append(&mut self, loaded: usize, more: bool) {
        let old = self.state.item_count();
        let rows = Self::rows(loaded, more);
        if loaded != self.loaded || old != rows {
            // 从原先的加载行开始替换，保留已有条目的实测行高和滚动位置。
            self.state.splice(self.loaded..old, rows - self.loaded);
            self.loaded = loaded;
        }
    }
}

pub(super) struct Choices<'a, V> {
    pub inputs: Option<&'a FlowViewInputs>,
    pub busy: bool,
    pub toward: Toward,
    pub select: &'a SelectValueFn<V>,
}

impl<V: 'static> Choices<'_, V> {
    fn header(&self, block: &UiBlock, cx: &Context<V>) -> Div {
        let (key, label, items, multi, continuous) = match block {
            UiBlock::List {
                key,
                label,
                label_i18n,
                items,
                ..
            } => (key, i18n::plugin(label, label_i18n), items, false, false),
            UiBlock::MultiList {
                key,
                label,
                label_i18n,
                items,
                more,
                ..
            } => (
                key,
                i18n::plugin(label, label_i18n),
                items,
                true,
                more.is_some(),
            ),
            _ => unreachable!("只有列表块使用列表渲染器"),
        };
        let selected = self
            .inputs
            .and_then(|i| i.values.get(key)?.as_array())
            .map_or(0, Vec::len);
        let over_limit = items.len() > MAX_MULTI_SELECTION;
        let clear = selected == items.len() || over_limit;
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                widgets::caption(label.to_owned())
                    .flex_1()
                    .min_w_0()
                    .truncate(),
            )
            .when(over_limit, |row| {
                row.child(widgets::caption(tr_format!(
                    "最多选 {MAX_MULTI_SELECTION} 项",
                    "最多選 {MAX_MULTI_SELECTION} 項",
                    "Up to {MAX_MULTI_SELECTION}"
                )))
            })
            .when(
                multi && !items.is_empty() && (!over_limit || selected != 0),
                |row| {
                    let k = key.clone();
                    let select = self.select.clone();
                    let ids = if clear {
                        Vec::new()
                    } else {
                        items.iter().map(|item| item.id.clone()).collect()
                    };
                    row.child(
                        Button::new(
                            format!("flow-all-{key}"),
                            if over_limit {
                                tr!("清空选择", "清空選取", "Clear selection")
                            } else if clear {
                                tr!("取消全选", "取消全選", "Clear all")
                            } else if continuous {
                                tr!("全选已加载", "全選已載入", "Select loaded")
                            } else {
                                tr!("全选本页", "全選本頁", "Select page")
                            },
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .px(px(7.))
                        .disabled(self.busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            select(this, k.clone(), json!(ids), cx);
                        })),
                    )
                },
            )
    }

    fn row(
        &self,
        key: &str,
        idx: usize,
        item: &UiListItem,
        multi: bool,
        cx: &Context<V>,
    ) -> AnyElement {
        let (checked, at_limit) = match self.inputs.and_then(|i| i.values.get(key)) {
            Some(Value::String(id)) => (item.id == *id, false),
            Some(Value::Array(ids)) => (
                ids.iter().any(|id| id.as_str() == Some(&item.id)),
                ids.len() >= MAX_MULTI_SELECTION,
            ),
            _ => (false, false),
        };
        let color = if checked {
            theme::accent()
        } else {
            theme::outline()
        };
        let marker = div()
            .size(px(if multi { 17. } else { 14. }))
            .when(item.caption.is_some(), |d| d.mt(px(2.)))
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
            .when(item.caption.is_none(), |d| d.items_center())
            .when(item.caption.is_some(), |d| d.items_start())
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
                            .when(!multi, |d| d.truncate())
                            .when(multi, |d| d.line_height(px(19.)))
                            .child(title),
                    )
                    .children(self.inputs.and_then(|inputs| inputs.avatar_error(item)))
                    .when_some(detail, |col, det| {
                        col.child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .when(!multi, |d| d.truncate())
                                .when(multi, |d| d.line_height(px(17.)))
                                .child(det),
                        )
                    })
                    .when_some(item.caption.as_ref(), |col, text| {
                        col.child(
                            div()
                                .mt(px(4.))
                                .border_l_2()
                                .border_color(if checked {
                                    theme::alpha(color, 0.5)
                                } else {
                                    theme::outline()
                                })
                                .pl(px(9.))
                                .text_size(px(13.))
                                .line_height(px(20.))
                                .text_color(theme::ink_2())
                                .child(text.clone()),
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
        if self.busy || (!checked && at_limit) {
            return row.opacity(0.65).into_any_element();
        }
        let select = self.select.clone();
        let k = key.to_owned();
        let id = item.id.clone();
        row.cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                select(this, k.clone(), Value::String(id.clone()), cx);
            }))
            .into_any_element()
    }

    pub fn render(&self, block: &UiBlock, cx: &Context<V>) -> Div {
        let (key, items, multi) = match block {
            UiBlock::List { key, items, .. } => (key, items, false),
            UiBlock::MultiList { key, items, .. } => (key, items, true),
            _ => unreachable!("只有列表块使用列表渲染器"),
        };
        let rows = items
            .iter()
            .enumerate()
            .map(|(idx, item)| self.row(key, idx, item, multi, cx));
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(self.header(block, cx))
            .children(rows)
    }

    pub fn render_media(
        &self,
        block: &UiBlock,
        callbacks: &MediaCallbacks<V>,
        cx: &Context<V>,
    ) -> Div {
        let inputs = self.inputs.expect("浏览视图已同步输入");
        let state = &inputs.media.as_ref().expect("连续列表已初始化").state;
        let current = callbacks.current;
        let request = callbacks.more;
        let flow_id = inputs.flow_id.clone();
        let rev = inputs.rev;
        let toward = self.toward;
        let select = self.select.clone();
        let render = cx.processor(move |this, index: usize, window, cx| {
            let Some((snap, inputs)) = current(this) else {
                return div().into_any_element();
            };
            let PluginFlowPhase::Showing {
                view,
                busy_action,
                media_loading,
                media_error,
                ..
            } = &snap.phase
            else {
                return div().into_any_element();
            };
            if snap.flow_id != flow_id || view.rev != rev {
                return div().into_any_element();
            }
            let Some(UiBlock::MultiList {
                key,
                items,
                more: Some(more),
                progress,
                ..
            }) = view.blocks.last()
            else {
                unreachable!("连续列表是当前视图的末块")
            };
            if let Some(item) = items.get(index) {
                inputs.prepare_visible_avatar(item, window);
                let choices = Choices {
                    inputs: Some(inputs),
                    busy: busy_action.is_some(),
                    toward,
                    select: &select,
                };
                return div()
                    .pb(px(4.))
                    .child(choices.row(key, index, item, true, cx))
                    .into_any_element();
            }
            if *more && media_error.is_none() && !media_loading && busy_action.is_none() {
                let flow = flow_id.clone();
                let key = key.clone();
                let progress = *progress;
                // 等本帧排版完成再通知宿主。空批次也会推进 progress，不能按条数去重。
                cx.defer_in(window, move |this, _, cx| {
                    if let Some((snap, _)) = current(this)
                        && snap.flow_id == flow
                        && matches!(&snap.phase, PluginFlowPhase::Showing {
                            view, busy_action: None, media_loading:false, media_error:None, ..
                        } if view.rev == rev)
                    {
                        request(this, &flow, rev, &key, progress, cx);
                    }
                });
            }
            let label = if media_error.is_some() || busy_action.is_some() {
                ""
            } else if *more {
                tr!("加载中…", "載入中…", "Loading…")
            } else {
                tr!("暂无内容", "暫無內容", "No items")
            };
            widgets::caption(label)
                .py(px(12.))
                .px(px(10.))
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .min_h_0()
            .flex_1()
            .gap(px(4.))
            .child(self.header(block, cx))
            .child(
                div()
                    .relative()
                    .min_h_0()
                    .flex_1()
                    .child(list(state.clone(), render).size_full())
                    .vertical_scrollbar(state),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::ListOffset;

    #[test]
    fn appending_results_keeps_scroll_and_only_the_previously_checked_items() {
        let mut inputs = FlowViewInputs {
            flow_id: "browse".into(),
            rev: 1,
            text_inputs: Default::default(),
            input_subs: Vec::new(),
            values: Default::default(),
            qr_cache: None,
            avatars: Default::default(),
            visible_avatars: Default::default(),
            media: None,
        };
        let results = |len: usize, more: bool| {
            let items: Vec<_> = (0..len)
                .map(|i| {
                    json!({
                        "id":i.to_string(), "title":"Video", "caption":"First line\nSecond line"
                    })
                })
                .collect();
            serde_json::from_value(json!({
                "rev":1,"title":"Videos",
                "blocks":[{"type":"multi_list","key":"files","label":"Videos","items":items,"value":[],"more":more}],
                "actions":[{"id":"import","label":"Import","send":["files"]}]
            })).unwrap()
        };
        inputs.sync_lists(&results(0, true), None);
        let list = inputs.media.as_ref().unwrap().state.clone();
        assert_eq!(list.item_count(), 1);
        inputs.sync_lists(&results(20, true), None);
        let selected: Vec<_> = (0..20).map(|i| i.to_string()).collect();
        inputs.set_value("files".into(), json!(selected));
        let position = ListOffset {
            item_ix: 14,
            offset_in_item: px(21.),
        };
        list.scroll_to(position);
        inputs.sync_lists(&results(20, true), None);
        inputs.sync_lists(&results(40, true), None);
        assert_eq!(list.item_count(), 41);
        let count = MAX_MULTI_SELECTION + 1;
        inputs.sync_lists(&results(count, false), None);
        assert_eq!(list.item_count(), count);
        assert_eq!(list.logical_scroll_top(), position);
        assert_eq!(inputs.values["files"], json!(selected));

        for i in 20..count {
            inputs.set_value("files".into(), Value::String(i.to_string()));
        }
        let last = Value::String(MAX_MULTI_SELECTION.to_string());
        let selected = inputs.values["files"].as_array().unwrap();
        assert_eq!(selected.len(), MAX_MULTI_SELECTION);
        assert!(!selected.contains(&last));
        inputs.set_value("files".into(), json!("0"));
        inputs.set_value("files".into(), last.clone());
        let selected = inputs.values["files"].as_array().unwrap();
        assert_eq!(selected.len(), MAX_MULTI_SELECTION);
        assert!(!selected.contains(&json!("0")));
        assert!(selected.contains(&last));
    }
}
