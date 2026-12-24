//! 列表一栏：粘贴栏、剪贴板提示、分组的任务列表。舞台是另一层，见 skeleton。

use gpui_kit::component::input::Input;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, StyleRefinement, Styled as _, Window, div,
    px,
};

use super::list::KindFilter;
use super::{COLUMN_LEFT, COLUMN_TOP, Clip, Popover, Shell};
use crate::theme;
use crate::ui::PAD;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size};

impl Shell {
    /// 列表一栏，宽 `width`。
    pub(super) fn render_column(
        &self,
        width: f32,
        single: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let tasks = self.tasks.read(cx);
        let has_tasks = !tasks.rows().is_empty() || !tasks.batches().is_empty();
        let caps = self.places.read(cx).capabilities();
        let show_cmdk_bar = caps.show_section_switcher || caps.has_search;
        let cmdk_shortcut = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl+K"
        };
        div()
            .flex_1()
            .min_h_0()
            .ml(px(COLUMN_LEFT))
            .mt(px(COLUMN_TOP))
            .mb(px(PAD))
            .w(px(width))
            .flex()
            .flex_col()
            .gap(px(8.))
            .when(show_cmdk_bar && has_tasks, |col| {
                col.child(
                    div()
                        .id("column-open-cmdk")
                        .flex_none()
                        .h(px(36.))
                        .px(px(11.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::sunken())
                        .hover(|s| {
                            s.border_color(theme::alpha(theme::accent(), 0.48))
                                .bg(theme::wash())
                        })
                        .flex()
                        .items_center()
                        .gap(px(9.))
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_cmdk_palette(None, window, cx);
                        }))
                        .on_key_down(cx.listener(|this, event, window, cx| {
                            if widgets::is_keyboard_activate(event) {
                                cx.stop_propagation();
                                this.open_cmdk_palette(None, window, cx);
                            }
                        }))
                        .child(
                            Icon::new(IconName::Search)
                                .size(px(14.))
                                .text_color(theme::ink_3()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.5))
                                .text_color(theme::ink_3())
                                .child(tr!(
                                    "粘贴链接，或搜索位置与来源",
                                    "貼上連結，或搜尋位置與來源",
                                    "Paste a URL, or search places & sources"
                                )),
                        )
                        .child(widgets::kbd(cmdk_shortcut)),
                )
            })
            .when(has_tasks, |col| {
                col.child(self.render_tools(single, window, cx))
            })
            // 撑满一栏剩下的高
            .child(
                self.list
                    .clone()
                    .cached(StyleRefinement::default().flex_1().w_full().min_h_0()),
            )
    }

    /// 粘贴栏下方的工具行（高 32）：搜索框 + 结果数/多选计数 + 类型筛选按钮（2.2、2.11）。
    fn render_tools(&self, single: bool, window: &Window, cx: &Context<Self>) -> Div {
        let list = self.list.read(cx);
        let multi_count = if list.is_multi() {
            list.multi_selected().len()
        } else {
            0
        };
        let search_text = list.search().to_owned();
        let visible_count = list.visible_task_count();
        let kind_filter = list.kind_filter();
        let filter_open = matches!(self.popover, Some(Popover::KindFilter));
        let filter_active = kind_filter != KindFilter::All;

        let status_hint =
            if multi_count >= 2 {
                Some(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(tr_format!(
                            "已选 {multi_count} 个 · Esc 取消",
                            "已選 {multi_count} 個 · Esc 取消",
                            "{multi_count} selected · Esc"
                        ))
                        .into_any_element(),
                )
            } else if !search_text.trim().is_empty() {
                Some(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().text_size(px(11.5)).text_color(theme::ink_3()).child(
                            tr_format!(
                                "{visible_count} 个结果",
                                "{visible_count} 個結果",
                                "{visible_count} results"
                            ),
                        ))
                        .child(
                            div()
                                .id("clear-search")
                                .px(px(4.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(gpui_kit::transparent_black())
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .cursor_pointer()
                                .key_context(widgets::CONTROL_CONTEXT)
                                .tab_index(0)
                                .focus_visible(widgets::focus_ring_style)
                                .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_search(window, cx);
                                }))
                                .on_key_down(cx.listener(|this, event, window, cx| {
                                    if widgets::is_keyboard_activate(event) {
                                        cx.stop_propagation();
                                        this.clear_search(window, cx);
                                    }
                                }))
                                .child("×"),
                        )
                        .into_any_element(),
                )
            } else {
                None
            };

        let filter_btn = div()
            .id("kind-filter-btn")
            .flex_none()
            .h(px(32.))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(5.))
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(if filter_open || filter_active {
                theme::outline()
            } else {
                theme::rule()
            })
            .bg(if filter_open {
                theme::hover()
            } else {
                theme::wash()
            })
            .text_size(px(12.))
            .text_color(if filter_active {
                theme::accent()
            } else {
                theme::ink_2()
            })
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_popover(Popover::KindFilter, cx);
            }))
            .on_key_down(cx.listener(|this, event, _, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.toggle_popover(Popover::KindFilter, cx);
                }
            }))
            .when(single && !filter_active, |el| {
                el.child(Icon::new(gpui_kit::assets::IconName::ListFilter).size(px(14.)))
            })
            .when(!single || filter_active, |el| {
                el.child(format!("{} ▾", kind_filter.label()))
            });

        let search_focused = self
            .search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        div()
            .h(px(32.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(32.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::sunken())
                    .when(search_focused, |d| {
                        d.border_2().border_color(theme::focus_ring())
                    })
                    .when(!search_focused, |d| {
                        d.border_1().border_color(theme::rule())
                    })
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .text_color(theme::ink_3()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .child(Input::new(&self.search_input).appearance(false)),
                    )
                    .children(status_hint),
            )
            .when(list.selectable_count() >= 2, |d| {
                let selecting = multi_count > 0;
                d.child(
                    div()
                        .id("select-visible")
                        .flex_none()
                        .h(px(32.))
                        .px(px(9.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(if selecting {
                            theme::alpha(theme::accent(), 0.48)
                        } else {
                            theme::rule()
                        })
                        .bg(if selecting {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(if selecting {
                            theme::accent()
                        } else {
                            theme::ink_2()
                        })
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.focus.focus(window, cx);
                            this.list.update(cx, |list, cx| {
                                if list.is_multi() {
                                    list.clear_multi(cx)
                                } else {
                                    list.select_all_visible(cx)
                                }
                            });
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(|this, event, window, cx| {
                            if widgets::is_keyboard_activate(event) {
                                cx.stop_propagation();
                                this.focus.focus(window, cx);
                                this.list.update(cx, |list, cx| {
                                    if list.is_multi() {
                                        list.clear_multi(cx)
                                    } else {
                                        list.select_all_visible(cx)
                                    }
                                });
                                cx.notify();
                            }
                        }))
                        .child(if selecting {
                            tr!("取消", "取消", "Cancel")
                        } else {
                            tr!("全选", "全選", "Select all")
                        }),
                )
            })
            .child({
                let compact = list.compact();
                div()
                    .id("toggle-row-density")
                    .flex_none()
                    .h(px(32.))
                    .px(px(9.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(if compact {
                        theme::alpha(theme::accent(), 0.48)
                    } else {
                        theme::rule()
                    })
                    .bg(if compact {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(if compact {
                        theme::accent()
                    } else {
                        theme::ink_2()
                    })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.list.update(cx, |list, cx| list.toggle_compact(cx));
                    }))
                    .on_key_down(cx.listener(|this, event, _, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.list.update(cx, |list, cx| list.toggle_compact(cx));
                        }
                    }))
                    .child(if compact {
                        tr!("标准", "標準", "Roomy")
                    } else {
                        tr!("紧凑", "緊湊", "Compact")
                    })
            })
            .child(filter_btn)
            .child({
                let at_home = list.selected_item().is_none() && !single;
                div()
                    .id("new-task-home")
                    .flex_none()
                    .h(px(32.))
                    .px(px(11.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(if at_home {
                        theme::outline()
                    } else {
                        theme::alpha(theme::accent(), 0.50)
                    })
                    .bg(if at_home {
                        theme::wash()
                    } else {
                        theme::alpha(theme::accent(), 0.13)
                    })
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(if at_home {
                        theme::ink_2()
                    } else {
                        theme::ink()
                    })
                    .cursor_pointer()
                    .hover(|s| {
                        s.bg(theme::alpha(theme::accent(), 0.20))
                            .border_color(theme::alpha(theme::accent(), 0.72))
                            .text_color(theme::ink())
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_home_stage(true, window, cx);
                    }))
                    .child(tr!("+ 新建", "+ 新增", "+ New"))
            })
    }
}

/// 网页的路径和参数可能含有私密信息，提示只显示主机名。
pub(super) fn clipboard_hint(clip: &Clip, cx: &Context<Shell>) -> AnyElement {
    let shown = match clip.url.scheme() {
        "magnet" => clip
            .url
            .query_pairs()
            .find(|(name, _)| name == "dn")
            .map_or_else(
                || tr!("磁力链接", "磁力連結", "Magnet link").to_owned(),
                |(_, name)| name.into_owned(),
            ),
        _ => clip
            .url
            .host_str()
            .expect("剪贴板中的 HTTP(S) 地址必须有主机名")
            .to_owned(),
    };
    div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(10.))
        .px(px(4.))
        .text_size(px(12.))
        .child(div().flex_none().text_color(theme::ink_3()).child(tr!(
            "剪贴板中有一条链接",
            "剪貼簿中有一條連結",
            "Link on clipboard"
        )))
        .child(
            widgets::mono(div())
                .min_w_0()
                .truncate()
                .text_color(theme::ink_2())
                .child(shown),
        )
        .child(
            Button::new(
                "use-clipboard",
                tr!("新建任务", "新建任務", "New task"),
                Kind::Secondary,
            )
            .size(Size::Small)
            .on_click(cx.listener(|this, _, window, cx| this.use_clipboard(window, cx))),
        )
        .into_any_element()
}
