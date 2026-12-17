//! 浏览视图的导航由宿主统一布局。搜索和滚动仅保留在当前插件会话内。

use super::{ActiveDetailFlow, PluginsView};
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{i18n, theme};
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _, ParentElement as _,
    Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use solen_app::PluginFlowPhase;
use solen_app::plugin::{UiBlock, UiView};
use std::collections::HashMap;
use std::ops::Range;

const ROW_HEIGHT: f32 = 60.;

#[derive(Default)]
pub(super) struct Navigation {
    // 二级列表按父项记住滚动位置，父项消失即释放。
    groups: HashMap<String, GroupList>,
    group: Option<String>,
    folders: UniformListScrollHandle,
    topics: UniformListScrollHandle,
    selected: Option<String>,
    pub show_content: bool,
}

struct GroupList {
    scroll: UniformListScrollHandle,
    restore: Option<Pixels>,
    input: Entity<InputState>,
    _subscription: Subscription,
}

impl GroupList {
    fn remember(&mut self) {
        let handle = &self.scroll.0.borrow().base_handle;
        let offset = handle.offset();
        if offset.y < px(0.) {
            self.restore = Some(offset.y);
            handle.set_offset(Default::default());
        }
    }

    fn restore_position(&mut self, more: bool, count: usize) {
        let Some(y) = self.restore else { return };
        let state = self.scroll.0.borrow();
        let handle = &state.base_handle;
        let mut offset = handle.offset();
        if offset.y != px(0.) {
            // 等待后续条目时用户已主动滚动。
            self.restore = None;
            return;
        }
        if more
            && let Some(size) = state.last_item_size
            && px(ROW_HEIGHT) * count < size.item.height - y
        {
            return;
        }
        offset.y = y;
        handle.set_offset(offset);
        self.restore = None;
    }
}

impl Navigation {
    pub(super) fn advance(&mut self, before: &PluginFlowPhase, after: &PluginFlowPhase) {
        let PluginFlowPhase::Showing {
            view,
            busy_action: Some(action),
            ..
        } = before
        else {
            return;
        };
        if let PluginFlowPhase::Showing { view: next, .. } = after
            && next.rev != view.rev
        {
            for (index, block) in view.blocks.iter().enumerate() {
                let UiBlock::Navigation {
                    action: target,
                    tools,
                    ..
                } = block
                else {
                    break;
                };
                if action == target || tools.iter().any(|tool| &tool.id == action) {
                    // 第三级操作期间用户可能已返回列表，不能再替用户展开内容区。
                    if index < 2 {
                        self.show_content = index == 1 && action == target;
                    }
                    break;
                }
            }
        }
    }
}

fn matches_query(item: &solen_app::plugin::UiListItem, query: &str) -> bool {
    query.is_empty()
        || i18n::plugin(&item.title, &item.title_i18n)
            .to_lowercase()
            .contains(query)
        || item.detail.as_deref().is_some_and(|detail| {
            i18n::plugin(detail, &item.detail_i18n)
                .to_lowercase()
                .contains(query)
        })
}

impl ActiveDetailFlow {
    pub(super) fn has_secondary_navigation(&self) -> bool {
        self.navigation.group.is_some()
    }

    pub(super) fn current_avatar(&self) -> Option<Div> {
        let UiBlock::Navigation {
            items,
            value: Some(id),
            ..
        } = self.browser()?.blocks.get(1)?
        else {
            return None;
        };
        let item = items.iter().find(|item| &item.id == id)?;
        Some(self.inputs.as_ref()?.avatar(item, 30.))
    }

    pub(super) fn browser(&self) -> Option<&UiView> {
        let PluginFlowPhase::Showing { view, .. } = &self.snapshot.phase else {
            return None;
        };
        matches!(view.blocks.first(), Some(UiBlock::Navigation { .. })).then_some(view)
    }

    pub(super) fn sync_navigation(&mut self, window: &mut Window, cx: &mut Context<PluginsView>) {
        let PluginFlowPhase::Showing { view, .. } = &self.snapshot.phase else {
            self.navigation = Navigation::default();
            return;
        };
        let [
            UiBlock::Navigation {
                items: parents,
                value,
                ..
            },
            UiBlock::Navigation {
                items,
                value: selected,
                more,
                ..
            },
            ..,
        ] = view.blocks.as_slice()
        else {
            self.navigation = Navigation::default();
            return;
        };
        let group = value.as_deref().unwrap_or_default();
        let nav = &mut self.navigation;
        if view.blocks.len() == 2 && view.actions.is_empty() {
            nav.show_content = false;
        }
        if nav.group.as_deref() != Some(group) {
            if let Some(previous) = nav.group.take()
                && let Some(list) = nav.groups.get_mut(&previous)
            {
                list.remember();
            }
            nav.group = Some(group.to_owned());
        }
        if &nav.selected != selected {
            nav.selected = selected.clone();
            nav.topics = UniformListScrollHandle::new();
        }
        nav.groups
            .retain(|id, _| id == group || parents.iter().any(|p| p.id == *id));
        let list = nav.groups.entry(group.to_owned()).or_insert_with(|| {
            let input = cx.new(|cx| i18n::input(window, cx, || tr!("搜索", "搜尋", "Search")));
            let id = group.to_owned();
            let sub = cx.subscribe_in(&input, window, move |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(active) = this.active_flow.as_mut()
                    && let Some(list) = active.navigation.groups.get_mut(&id)
                {
                    list.restore = None;
                    list.scroll
                        .0
                        .borrow()
                        .base_handle
                        .set_offset(Default::default());
                    cx.notify();
                }
            });
            GroupList {
                scroll: UniformListScrollHandle::new(),
                restore: None,
                input,
                _subscription: sub,
            }
        });
        if list.restore.is_some() {
            let query = list.input.read(cx).value().trim().to_lowercase();
            let count = items
                .iter()
                .filter(|item| matches_query(item, &query))
                .count();
            list.restore_position(*more == Some(true), count);
        }
    }

    pub(super) fn back_to_list(&mut self) -> bool {
        if self.navigation.show_content && self.navigation.group.is_some() {
            self.navigation.show_content = false;
            return true;
        }
        false
    }

    fn can_navigate(&self, rev: u32) -> bool {
        matches!(&self.snapshot.phase, PluginFlowPhase::Showing {view,busy_action:None,..} if view.rev == rev)
    }

    fn navigation_row(
        &mut self,
        index: usize,
        i: usize,
        height: f32,
        window: &mut Window,
        cx: &Context<PluginsView>,
    ) -> Div {
        let PluginFlowPhase::Showing {
            view, busy_action, ..
        } = &self.snapshot.phase
        else {
            unreachable!("当前视图包含导航栏")
        };
        let UiBlock::Navigation {
            items,
            key,
            value,
            action,
            ..
        } = &view.blocks[index]
        else {
            unreachable!("只为导航块创建列表行")
        };
        let busy = busy_action.is_some();
        let inputs = self.inputs.as_mut().expect("交互视图已同步输入状态");
        let item = &items[i];
        inputs.prepare_visible_avatar(item, window);
        let title = i18n::plugin(&item.title, &item.title_i18n).to_owned();
        let avatar_error = inputs.avatar_error(item);
        let detail = item
            .detail
            .as_deref()
            .filter(|_| avatar_error.is_none())
            .map(|s| i18n::plugin(s, &item.detail_i18n).to_owned());
        let selected = value.as_ref() == Some(&item.id);
        let button = div()
            .id(SharedString::from(format!("flow-nav-{index}-{}", item.id)))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(if index == 0 { 7. } else { 10. }))
            .w_full()
            .h_full()
            .px(px(if index == 0 { 7. } else { 10. }))
            .py(px(7.))
            .rounded(px(CONTROL_RADIUS))
            .when(index == 1 || item.avatar_jpeg.is_some(), |row| {
                row.child(inputs.avatar(item, 36.))
            })
            .when(index != 1 && item.avatar_jpeg.is_none(), |row| {
                let row = row.text_color(if selected {
                    theme::accent()
                } else {
                    theme::ink_2()
                });
                if index == 0 {
                    row.child(Icon::new(IconName::Folder).size(px(16.)))
                } else {
                    row.child(div().w(px(16.)).text_size(px(16.)).child("#"))
                }
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if selected {
                                theme::accent()
                            } else {
                                theme::ink()
                            })
                            .child(title),
                    )
                    .children(avatar_error)
                    .when_some(detail, |d, text| {
                        d.child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(text),
                        )
                    }),
            );
        let button = if selected {
            widgets::lit(button, Toward::Right, theme::accent())
        } else {
            button
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        let rev = view.rev;
        let has_content = matches!(view.blocks.get(2), Some(UiBlock::Navigation { .. }))
            || !view.actions.is_empty();
        let picked = item.id.clone();
        let key = key.clone();
        let action = action.clone();
        let button = button.when(!busy, |b| {
            b.cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    let Some(active) = this.active_flow.as_mut() else {
                        return;
                    };
                    if !active.can_navigate(rev) {
                        return;
                    }
                    if selected
                        && crate::shell::single_column(window)
                        && active.has_secondary_navigation()
                        && ((index == 0 && active.navigation.show_content)
                            || (index == 1 && has_content))
                    {
                        active.navigation.show_content = index == 1;
                        cx.notify();
                        return;
                    }
                    this.select_flow_value(
                        key.clone(),
                        serde_json::Value::String(picked.clone()),
                        cx,
                    );
                    this.submit_active_flow(action.clone(), window, cx);
                }))
        });
        div()
            .w_full()
            .h(px(height))
            .px(px(8.))
            .pb(px(3.))
            .child(button)
    }

    fn navigation_column(&self, view: &UiView, index: usize, cx: &Context<PluginsView>) -> Div {
        let UiBlock::Navigation {
            label,
            label_i18n,
            items,
            key,
            tools,
            more,
            ..
        } = &view.blocks[index]
        else {
            unreachable!("只为导航块创建导航栏")
        };
        let busy = matches!(
            &self.snapshot.phase,
            PluginFlowPhase::Showing {
                busy_action: Some(_),
                ..
            }
        );
        let loading = *more == Some(true);
        let group = self
            .navigation
            .group
            .as_ref()
            .filter(|_| index == 1)
            .map(|id| &self.navigation.groups[id]);
        let query = group
            .map(|g| g.input.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();
        let filtered = (!query.is_empty()).then(|| {
            items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| matches_query(item, &query).then_some(i))
                .collect::<Vec<_>>()
        });
        let count = filtered.as_ref().map_or(items.len(), Vec::len);
        let mut column = div().flex().flex_col().min_h_0().min_w_0().child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(16.))
                .py(px(14.))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::ink_2())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(i18n::plugin(label, label_i18n).to_owned()),
                )
                .when(loading, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr!("加载中…", "載入中…", "Loading…")),
                    )
                }),
        );
        if let Some(search) = group.filter(|_| !items.is_empty() || loading || !query.is_empty()) {
            column = column.child(
                widgets::input_frame()
                    .flex_none()
                    .mx(px(12.))
                    .mb(px(10.))
                    .child(Input::new(&search.input).appearance(false)),
            );
        }
        let mut body = div().flex_1().min_h_0().relative();
        if count > 0 {
            let scroll = match group {
                Some(list) => &list.scroll,
                None if index == 0 => &self.navigation.folders,
                None => &self.navigation.topics,
            };
            let id = SharedString::from(format!("navigation-{}-{key}", self.snapshot.flow_id));
            let height = if index == 0
                && items
                    .iter()
                    .all(|item| item.detail.is_none() && item.avatar_jpeg.is_none())
            {
                46.
            } else {
                ROW_HEIGHT
            };
            let rows = uniform_list(
                id,
                count,
                cx.processor(move |this, range: Range<usize>, window, cx| {
                    let active = this
                        .active_flow
                        .as_mut()
                        .expect("渲染导航时会话处于打开状态");
                    range
                        .map(|n| {
                            let i = filtered.as_ref().map_or(n, |indices| indices[n]);
                            active.navigation_row(index, i, height, window, cx)
                        })
                        .collect()
                }),
            )
            .track_scroll(scroll)
            .size_full();
            body = body.child(rows).vertical_scrollbar(scroll);
        } else if !loading
            && !(index == 1
                && items.is_empty()
                && matches!(view.blocks.get(2), Some(UiBlock::Note { .. })))
        {
            body = body.child(
                widgets::note(
                    if query.is_empty() {
                        tr!("暂无内容", "暫無內容", "No items")
                    } else {
                        tr!("没有匹配项", "沒有相符項目", "No matches")
                    },
                    false,
                )
                .px(px(16.))
                .py(px(12.)),
            );
        }
        column = column.child(body);
        column.when(!tools.is_empty(), |col| {
            col.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .gap(px(4.))
                    .p(px(8.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .children(tools.iter().map(|tool| {
                        let rev = view.rev;
                        let id = tool.id.clone();
                        Button::new(
                            format!("flow-tool-{id}"),
                            i18n::plugin(&tool.label, &tool.label_i18n).to_owned(),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .px(px(8.))
                        .max_w_full()
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this
                                .active_flow
                                .as_ref()
                                .is_some_and(|flow| flow.can_navigate(rev))
                            {
                                this.submit_active_flow(id.clone(), w, cx);
                            }
                        }))
                    })),
            )
        })
    }

    pub(super) fn render_browser(
        &self,
        view: &UiView,
        single: bool,
        body: Div,
        actions: Div,
        cx: &Context<PluginsView>,
    ) -> Div {
        let nested = self.navigation.group.is_some();
        let compact = single && nested;
        let split = !compact || self.navigation.show_content;
        let topics = matches!(view.blocks.get(2), Some(UiBlock::Navigation { .. }));
        let label = if let Some(UiBlock::Navigation {
            label, label_i18n, ..
        }) = view.blocks.get(1)
        {
            i18n::plugin(label, label_i18n)
        } else {
            ""
        };
        let mut layout = div().flex_1().min_h_0().min_w_0().flex().child(
            self.navigation_column(view, 0, cx)
                .flex_none()
                .w(px(if single { 128. } else { 158. }))
                .bg(theme::wash())
                .border_r_1()
                .border_color(theme::rule()),
        );
        if nested && (!compact || !split) {
            let middle = self
                .navigation_column(view, 1, cx)
                .when(compact, |col| col.flex_1())
                .when(!compact, |col| {
                    col.w(px(278.))
                        .flex_none()
                        .border_r_1()
                        .border_color(theme::rule())
                });
            if compact
                && matches!(
                    view.blocks.get(1),
                    Some(UiBlock::Navigation { value: None, .. })
                )
            {
                // 尚无选中项时，内容区也可能包含消息、表单或其他入口。
                let middle = if topics || !view.actions.is_empty() {
                    middle.child(
                        Button::new(
                            "flow-show-content",
                            tr!("查看内容", "檢視內容", "View content"),
                            Kind::Text,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(active) = &mut this.active_flow {
                                active.navigation.show_content = true;
                                cx.notify();
                            }
                        })),
                    )
                } else if view.blocks.len() > 2 {
                    middle.child(
                        div()
                            .max_h(px(110.))
                            .p(px(12.))
                            .child(body)
                            .overflow_y_scrollbar()
                            .id("flow-notice"),
                    )
                } else {
                    middle
                };
                return layout.child(middle);
            }
            layout = layout.child(middle);
        }
        if !split {
            return layout;
        }
        let mut content = div().flex_1().min_w_0().min_h_0().flex().flex_col();
        if compact {
            content = content.child(
                div().flex().flex_none().px(px(10.)).pt(px(8.)).child(
                    Button::new("flow-show-navigation", format!("‹ {label}"), Kind::Text)
                        .size(Size::Small)
                        .max_w_full()
                        .on_click(cx.listener(|this: &mut PluginsView, _, _, cx| {
                            if let Some(active) = &mut this.active_flow {
                                active.back_to_list();
                            }
                            cx.notify();
                        })),
                ),
            );
        }
        if topics {
            content = content.child(self.navigation_column(view, 2, cx).flex_1());
        }
        if !topics || view.blocks.len() > 3 {
            let panel = div()
                .min_h_0()
                .px(px(18.))
                .py(px(14.))
                .child(body)
                .when(topics, |d| d.max_h(px(128.)))
                .when(!topics, |d| d.flex_1())
                .overflow_y_scrollbar()
                .id(SharedString::from(format!(
                    "flow-results-{}-{}",
                    self.snapshot.flow_id, view.rev
                )));
            content = content.child(panel);
        }
        layout.child(content.when(!view.actions.is_empty(), |col| {
            col.child(
                div()
                    .flex_none()
                    .px(px(14.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .child(actions),
            )
        }))
    }
}
