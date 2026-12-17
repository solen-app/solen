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
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, px,
};
use solen_app::PluginFlowPhase;
use solen_app::plugin::{UiBlock, UiView};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Navigation {
    // 二级列表按父项记住滚动位置，父项消失即释放。
    positions: HashMap<String, ScrollHandle>,
    search: Option<PageSearch>,
    pub show_content: bool,
}

struct PageSearch {
    group: String,
    first: Option<String>,
    input: Entity<InputState>,
    _subscription: Subscription,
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

impl ActiveDetailFlow {
    pub(super) fn has_secondary_navigation(&self) -> bool {
        self.navigation.search.is_some()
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
            UiBlock::Navigation { items, .. },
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
        nav.positions
            .retain(|id, _| id == group || parents.iter().any(|p| p.id == *id));
        let scroll = nav.positions.entry(group.to_owned()).or_default();
        let first = items.first().map(|item| item.id.clone());
        if nav
            .search
            .as_ref()
            .is_some_and(|s| s.group == group && s.first == first)
        {
            return;
        }
        if nav.search.as_ref().is_some_and(|s| s.group == group) {
            scroll.set_offset(Default::default());
        }
        let input = cx.new(|cx| {
            i18n::input(window, cx, || {
                tr!("搜索本页", "搜尋本頁", "Search this page")
            })
        });
        let tracked = scroll.clone();
        let sub = cx.subscribe_in(&input, window, move |_, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                tracked.set_offset(Default::default());
                cx.notify();
            }
        });
        nav.search = Some(PageSearch {
            group: group.to_owned(),
            first,
            input,
            _subscription: sub,
        });
    }

    pub(super) fn back_to_list(&mut self) -> bool {
        if self.navigation.show_content && self.navigation.search.is_some() {
            self.navigation.show_content = false;
            return true;
        }
        false
    }

    fn can_navigate(&self, rev: u32) -> bool {
        matches!(&self.snapshot.phase, PluginFlowPhase::Showing {view,busy_action:None,..} if view.rev == rev)
    }

    fn navigation_column(&self, view: &UiView, index: usize, cx: &Context<PluginsView>) -> Div {
        let UiBlock::Navigation {
            label,
            label_i18n,
            items,
            key,
            value,
            action,
            tools,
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
        let inputs = self.inputs.as_ref().expect("交互视图已同步输入状态");
        let search = self.navigation.search.as_ref().filter(|_| index == 1);
        let query = search
            .map(|s| s.input.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();
        let mut rows = div()
            .w_full()
            .flex()
            .flex_col()
            .px(px(8.))
            .pb(px(10.))
            .gap(px(3.));
        let mut visible = 0;
        for item in items {
            let title = i18n::plugin(&item.title, &item.title_i18n).to_owned();
            let detail = item
                .detail
                .as_deref()
                .map(|s| i18n::plugin(s, &item.detail_i18n).to_owned());
            if !query.is_empty()
                && !title.to_lowercase().contains(&query)
                && !detail
                    .as_ref()
                    .is_some_and(|s| s.to_lowercase().contains(&query))
            {
                continue;
            }
            visible += 1;
            let selected = value.as_ref() == Some(&item.id);
            let button = div()
                .id(SharedString::from(format!("flow-nav-{index}-{}", item.id)))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(if index == 0 { 7. } else { 10. }))
                .min_h(px(43.))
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
                        .children(inputs.avatar_error(item))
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
            rows = rows.child(button.when(!busy, |b| {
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
            }));
        }
        let empty_notice = index == 1
            && items.is_empty()
            && matches!(view.blocks.get(2), Some(UiBlock::Note { .. }));
        if visible == 0 && !empty_notice {
            rows = rows.child(
                widgets::note(
                    if query.is_empty() {
                        tr!("暂无内容", "暫無內容", "No items")
                    } else {
                        tr!(
                            "本页没有匹配项",
                            "本頁沒有相符項目",
                            "No matches on this page"
                        )
                    },
                    false,
                )
                .px(px(9.))
                .py(px(12.)),
            );
        }
        let mut column = div().flex().flex_col().min_h_0().min_w_0().child(
            div()
                .flex_none()
                .px(px(16.))
                .py(px(14.))
                .truncate()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::ink_2())
                .child(i18n::plugin(label, label_i18n).to_owned()),
        );
        let id = SharedString::from(format!("navigation-{}-{key}", self.snapshot.flow_id));
        if let Some(search) = search.filter(|_| !items.is_empty()) {
            let position = &self.navigation.positions[&search.group];
            column = column
                .child(
                    widgets::input_frame()
                        .flex_none()
                        .mx(px(12.))
                        .mb(px(10.))
                        .child(Input::new(&search.input).appearance(false)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .child(
                            div()
                                .id(id)
                                .size_full()
                                .overflow_y_scroll()
                                .track_scroll(position)
                                .child(rows),
                        )
                        .vertical_scrollbar(position),
                );
        } else {
            column = column.child(rows.flex_1().min_h_0().overflow_y_scrollbar().id(id));
        }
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
        let nested = self.navigation.search.is_some();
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
