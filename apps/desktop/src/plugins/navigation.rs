//! 浏览视图的导航由宿主统一布局。搜索和滚动仅保留在当前插件会话内。

use super::{ActiveDetailFlow, PluginsView};
use crate::plugin_ui::FlowAction;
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
use std::time::{Duration, Instant};

pub(super) fn continuous(view: &UiView) -> bool {
    matches!(
        view.blocks.last(),
        Some(UiBlock::MultiList { more: Some(_), .. })
    )
}

const ROW_HEIGHT: f32 = 60.;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ListPath {
    parent_key: String,
    parent_action: String,
    parent_value: Option<String>,
    key: String,
    action: String,
}

impl ListPath {
    fn new(parent: &UiBlock, child: &UiBlock) -> Self {
        let (
            UiBlock::Navigation {
                key: parent_key,
                action: parent_action,
                value,
                ..
            },
            UiBlock::Navigation { key, action, .. },
        ) = (parent, child)
        else {
            unreachable!("只有相邻导航栏能组成路径")
        };
        Self {
            parent_key: parent_key.clone(),
            parent_action: parent_action.clone(),
            parent_value: value.clone(),
            key: key.clone(),
            action: action.clone(),
        }
    }

    fn same_parent(&self, other: &Self) -> bool {
        self.parent_key == other.parent_key && self.parent_action == other.parent_action
    }
}

#[derive(Default)]
pub(super) struct Navigation {
    // ID 只在本栏内唯一。每个父项只保存最近一次打开的子栏。
    groups: HashMap<ListPath, GroupList>,
    group: Option<ListPath>,
    folders: UniformListScrollHandle,
    pub show_content: bool,
    avatars: AvatarRequests,
}

// 布局时虚拟列表还会先测量一行。每栏仅保留最终绘制范围，帧结束后再请求。
#[derive(Default)]
struct AvatarRequests {
    visible: std::collections::BTreeMap<usize, Vec<String>>,
    retry: HashMap<(usize, String), (Instant, Duration)>,
    wake: Option<gpui_kit::Task<()>>,
}

impl AvatarRequests {
    fn next(
        &mut self,
        view: &UiView,
        flow_id: &str,
        service: &solen_app::Service,
        show_title: bool,
    ) -> Option<Duration> {
        // 标题可见时，即便选中项已经滚出列表，仍需更新标题头像。
        if show_title
            && let Some(UiBlock::Navigation {
                value: Some(id),
                items,
                ..
            }) = view.blocks.get(1)
            && items
                .iter()
                .any(|item| item.id == *id && item.avatar_pending == Some(true))
        {
            let ids = self.visible.entry(1).or_default();
            ids.retain(|item| item != id);
            ids.insert(0, id.clone());
        }
        let now = Instant::now();
        self.retry
            .retain(|(col, id), _| self.visible.get(col).is_some_and(|ids| ids.contains(id)));
        let mut due = Vec::new();
        for (&col, ids) in &self.visible {
            for id in ids {
                let pair = (col, id.clone());
                let at = self.retry.get(&pair).map(|(at, _)| *at);
                due.push((at, pair));
            }
        }
        due.sort_by_key(|(at, _)| *at);
        let (at, (col, _)) = due.first()?;
        if let Some(deadline) = at
            && *deadline > now
        {
            return Some((*deadline - now).min(Duration::from_millis(250)));
        }
        let UiBlock::Navigation { key, .. } = &view.blocks[*col] else {
            unreachable!("可见头像只来自导航栏")
        };
        let ids = due
            .iter()
            .filter(|(at, (idx, _))| idx == col && at.is_none_or(|t| t <= now))
            .take(2)
            .map(|(_, (_, id))| id.clone())
            .collect::<Vec<_>>();
        if service.load_plugin_avatars(flow_id, view.rev, key, &ids) {
            for id in ids {
                let pair = (*col, id);
                let delay = self
                    .retry
                    .get(&pair)
                    .map_or(Duration::from_millis(200), |(_, delay)| {
                        (*delay * 2).min(Duration::from_secs(2))
                    });
                self.retry.insert(pair, (now + delay, delay));
            }
        }
        None
    }
}

struct GroupList {
    position: ListPosition,
    topics: Topics,
    input: Entity<InputState>,
    _subscription: Subscription,
}

#[derive(Default)]
struct Topics {
    path: Option<ListPath>,
    position: ListPosition,
}

impl Topics {
    fn sync(&mut self, parent: &UiBlock, next: Option<&UiBlock>) {
        let Some(column @ UiBlock::Navigation { items, more, .. }) = next else {
            // 查看内容时第三栏暂时隐藏，返回同一列表时仍需恢复位置。
            self.position.remember();
            return;
        };
        let path = ListPath::new(parent, column);
        if self.path.as_ref() != Some(&path) {
            self.path = Some(path);
            self.position = ListPosition::default();
        }
        self.position
            .restore_position(*more == Some(true), items.len());
    }
}

#[derive(Default)]
struct ListPosition {
    scroll: UniformListScrollHandle,
    restore: Option<Pixels>,
}

impl ListPosition {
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
            self.avatars = AvatarRequests::default();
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
    pub(super) fn compact_list(&self, single: bool) -> bool {
        single && self.has_secondary_navigation() && !self.navigation.show_content
    }

    pub(super) fn begin_avatars(&mut self, single: bool, cx: &mut Context<PluginsView>) {
        let avatars = &mut self.navigation.avatars;
        avatars.visible.clear();
        if avatars.wake.is_some()
            || !matches!(&self.snapshot.phase, PluginFlowPhase::Showing {
            view, busy_action: None, avatar_error: None, avatar_loading: false, ..
        } if matches!(view.blocks.get(1), Some(UiBlock::Navigation { .. })))
        {
            return;
        }
        avatars.wake = Some(cx.spawn(async move |this, cx| {
            let delay = this.update(cx, |this, cx| {
                let active = this.active_flow.as_mut()?;
                let PluginFlowPhase::Showing {
                    view,
                    busy_action: None,
                    avatar_loading: false,
                    avatar_error: None,
                    ..
                } = &active.snapshot.phase
                else {
                    return None;
                };
                active.navigation.avatars.next(
                    view,
                    &active.snapshot.flow_id,
                    this.tasks.read(cx).service(),
                    !active.compact_list(single),
                )
            });
            let retry = matches!(delay, Ok(Some(_)));
            if let Ok(Some(delay)) = delay {
                cx.background_executor().timer(delay).await;
            }
            let _closed = this.update(cx, |this, cx| {
                if let Some(active) = &mut this.active_flow {
                    active.navigation.avatars.wake = None;
                    if retry {
                        cx.notify();
                    }
                }
            });
        }));
    }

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
            parent @ UiBlock::Navigation { items: parents, .. },
            child @ UiBlock::Navigation { items, more, .. },
            ..,
        ] = view.blocks.as_slice()
        else {
            self.navigation = Navigation::default();
            return;
        };
        let group = ListPath::new(parent, child);
        let nav = &mut self.navigation;
        if view.blocks.len() == 2 && view.actions.is_empty() {
            nav.show_content = false;
        }
        if nav.group.as_ref() != Some(&group) {
            if let Some(previous) = nav.group.take() {
                if !previous.same_parent(&group) {
                    nav.groups.clear();
                    nav.folders = UniformListScrollHandle::new();
                } else if let Some(list) = nav.groups.get_mut(&previous) {
                    list.position.remember();
                    list.topics.position.remember();
                }
            }
            nav.group = Some(group.clone());
        }
        nav.groups.retain(|path, _| {
            if path.parent_value == group.parent_value {
                path == &group
            } else {
                path.parent_value
                    .as_ref()
                    .is_some_and(|id| parents.iter().any(|p| p.id == *id))
            }
        });
        let list = nav.groups.entry(group.clone()).or_insert_with(|| {
            let input = cx.new(|cx| i18n::input(window, cx, || tr!("搜索", "搜尋", "Search")));
            let sub = cx.subscribe_in(&input, window, move |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(active) = this.active_flow.as_mut()
                    && let Some(list) = active.navigation.groups.get_mut(&group)
                {
                    list.position.restore = None;
                    list.position
                        .scroll
                        .0
                        .borrow()
                        .base_handle
                        .set_offset(Default::default());
                    cx.notify();
                }
            });
            GroupList {
                position: ListPosition::default(),
                topics: Topics::default(),
                input,
                _subscription: sub,
            }
        });
        list.topics.sync(child, view.blocks.get(2));
        if list.position.restore.is_some() {
            let query = list.input.read(cx).value().trim().to_lowercase();
            let count = items
                .iter()
                .filter(|item| matches_query(item, &query))
                .count();
            list.position.restore_position(*more == Some(true), count);
        }
    }

    pub(super) fn back_to_list(&mut self) -> bool {
        if self.navigation.show_content && self.navigation.group.is_some() {
            self.navigation.show_content = false;
            return true;
        }
        false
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
            .map(|s| i18n::plugin(s, &item.detail_i18n).to_owned());
        let three_lines = avatar_error.is_some() && detail.is_some();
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
            .py(px(if three_lines { 3. } else { 7. }))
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
                    .when(three_lines, |d| d.line_height(px(16.)))
                    .when(!three_lines, |d| d.gap(px(3.)))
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
                    .when_some(detail, |d, text| {
                        d.child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::ink_2())
                                .child(text),
                        )
                    })
                    .children(avatar_error),
            );
        let button = if selected {
            widgets::lit(button, Toward::Right, theme::accent())
        } else {
            button
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
        };
        let has_content = matches!(view.blocks.get(2), Some(UiBlock::Navigation { .. }))
            || !view.actions.is_empty();
        let picked = item.id.clone();
        let key = key.clone();
        let action = FlowAction::new(&self.snapshot.flow_id, view.rev, action);
        let button = button.when(!busy, |b| {
            b.cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| {
                    let Some(active) = this.active_flow.as_mut() else {
                        return;
                    };
                    if !matches!(&active.snapshot.phase, PluginFlowPhase::Showing {
                        view, busy_action: None, ..
                    } if action.matches(&active.snapshot.flow_id, view.rev))
                    {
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
                    this.submit_active_flow(&action, window, cx);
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
        let incomplete = *more == Some(true);
        let loading = incomplete
            && !matches!(
                &self.snapshot.phase,
                PluginFlowPhase::Showing {
                    navigation_error: Some(_),
                    ..
                }
            );
        let current = self
            .navigation
            .group
            .as_ref()
            .map(|id| &self.navigation.groups[id]);
        let group = current.filter(|_| index == 1);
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
        if let Some(search) = group.filter(|_| !items.is_empty() || incomplete || !query.is_empty())
        {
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
            let scroll = match (index, current) {
                (0, _) => &self.navigation.folders,
                (1, Some(list)) => &list.position.scroll,
                (2, Some(list)) => &list.topics.position.scroll,
                _ => unreachable!("子栏必须有对应的上级导航状态"),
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
                    if index > 0
                        && let PluginFlowPhase::Showing { view, .. } = &active.snapshot.phase
                        && let UiBlock::Navigation { items, .. } = &view.blocks[index]
                    {
                        let visible = active.navigation.avatars.visible.entry(index).or_default();
                        visible.clear();
                        for n in range.clone() {
                            let item = &items[filtered.as_ref().map_or(n, |indices| indices[n])];
                            if item.avatar_pending == Some(true) {
                                visible.push(item.id.clone());
                            }
                        }
                    }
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
        } else if !incomplete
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
                        let action = FlowAction::new(&self.snapshot.flow_id, view.rev, &tool.id);
                        Button::new(
                            format!("flow-tool-{}-{}-{}", action.flow_id, action.rev, action.id),
                            i18n::plugin(&tool.label, &tool.label_i18n).to_owned(),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .px(px(8.))
                        .max_w_full()
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.submit_active_flow(&action, w, cx);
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
                .when(!topics, |d| d.flex_1());
            content = if continuous(view) {
                content.child(panel.flex().flex_col())
            } else {
                content.child(panel.overflow_y_scrollbar().id(SharedString::from(format!(
                    "flow-results-{}-{}",
                    self.snapshot.flow_id, view.rev
                ))))
            };
        }
        layout.child(content.when(
            view.actions.iter().any(|a| !view.is_change_action(&a.id)),
            |col| {
                col.child(
                    div()
                        .flex_none()
                        .px(px(14.))
                        .py(px(12.))
                        .border_t_1()
                        .border_color(theme::rule())
                        .child(actions),
                )
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn column(key: &str, action: &str, selected: &str) -> UiBlock {
        serde_json::from_value(json!({
            "type": "navigation", "key": key, "label": "Items", "action": action,
            "items": [
                {"id": "1", "title": "One"},
                {"id": "2", "title": "Two"},
                {"id": "3", "title": "Three"}
            ],
            "value": selected
        }))
        .unwrap()
    }

    #[test]
    fn search_follows_parent_selection_and_column_identity() {
        let parent = column("group", "pick", "1");
        let child = column("album", "open", "1");
        let path = ListPath::new(&parent, &child);
        assert_eq!(path, ListPath::new(&parent, &column("album", "open", "2")));
        for other in [
            column("folder", "pick", "1"),
            column("group", "switch", "1"),
            column("group", "pick", "2"),
        ] {
            assert_ne!(path, ListPath::new(&other, &child));
        }
        for other in [column("book", "open", "1"), column("album", "read", "1")] {
            assert_ne!(path, ListPath::new(&parent, &other));
        }
    }

    #[test]
    fn topic_scroll_waits_for_rows_and_respects_user_scroll_and_changed_path() {
        let parent = column("album", "open", "1");
        let mut topics = Topics::default();
        let mut page = column("topic", "pick", "1");
        topics.sync(&parent, Some(&page));
        let handle = {
            let mut state = topics.position.scroll.0.borrow_mut();
            state.last_item_size.get_or_insert_default().item.height = px(ROW_HEIGHT);
            state.base_handle.clone()
        };
        let original = gpui_kit::point(px(0.), px(-2. * ROW_HEIGHT));
        handle.set_offset(original);
        topics.sync(&parent, None);
        if let UiBlock::Navigation { more, items, .. } = &mut page {
            *more = Some(true);
            items.truncate(2);
        }
        topics.sync(&parent, Some(&page));
        assert_eq!(handle.offset().y, px(0.));
        let full = column("topic", "pick", "1");
        topics.sync(&parent, Some(&full));
        assert_eq!(handle.offset(), original);
        topics.sync(&parent, None);
        topics.sync(&parent, Some(&page));
        let user = gpui_kit::point(px(0.), px(-12.));
        handle.set_offset(user);
        topics.sync(&parent, Some(&full));
        assert_eq!(handle.offset(), user);
        topics.sync(&column("album", "open", "2"), Some(&full));
        assert_eq!(
            topics.position.scroll.0.borrow().base_handle.offset().y,
            px(0.)
        );
    }
}
