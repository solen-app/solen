//! 列表一栏：粘贴栏、剪贴板提示、分组的任务列表。舞台是另一层，见 skeleton。

use gpui_kit::component::input::Input;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, StyleRefinement,
    Styled as _, Window, div, px,
};

use super::list::KindFilter;
use super::{COLUMN_LEFT, COLUMN_TOP, Clip, Popover, Shell};
use crate::places::WorkspaceSection;
use crate::theme;
use crate::ui::PAD;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size};

impl Shell {
    /// 方向 A（已拍板）：影视与浏览顶控条最左端锚定的紧凑分段主导航（宽 `206px`、高 `34px`，与下载左栏顶冠同坐标）。
    pub(super) fn render_compact_mode_switcher(&self, cx: &Context<Self>) -> AnyElement {
        let running = self.tasks.read(cx).activity().running;
        let has_follow_updates = self.video.read(cx).has_follow_updates();
        let active_sec = self.overlay.is_none().then_some(self.section);

        let items: [(WorkspaceSection, &'static str); 3] = [
            (WorkspaceSection::Download, tr!("下载", "下載", "Downloads")),
            (WorkspaceSection::Video, tr!("影视", "影視", "Video")),
            (WorkspaceSection::Places, tr!("浏览", "瀏覽", "Browse")),
        ];

        let tabs: Vec<AnyElement> = items
            .into_iter()
            .map(|(sec, label)| {
                let on = active_sec == Some(sec);
                let mut tab = div()
                    .id(SharedString::from(format!("compact-nav-{sec:?}")))
                    .flex_auto()
                    .h_full()
                    .rounded(px(7.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .text_size(px(13.))
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_workspace_tab(sec, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.activate_workspace_tab(sec, window, cx);
                        }
                    }))
                    .child(label);

                if sec == WorkspaceSection::Download && running > 0 {
                    tab = tab.child(
                        widgets::mono(div())
                            .px(px(4.5))
                            .h(px(15.))
                            .rounded_full()
                            .bg(theme::alpha(theme::accent(), 0.18))
                            .flex()
                            .items_center()
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::accent())
                            .child(running.to_string()),
                    );
                } else if sec == WorkspaceSection::Video && has_follow_updates {
                    tab = tab.child(widgets::dot(theme::accent(), 5.));
                }

                let styled = if on {
                    tab.bg(gpui_kit::linear_gradient(
                        180.,
                        gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.05), 0.),
                        gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.16), 1.),
                    ))
                    .border_b_2()
                    .border_color(theme::accent())
                } else {
                    tab.hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                };
                styled.into_any_element()
            })
            .collect();

        div()
            .id("compact-mode-switcher")
            .flex_none()
            .min_w(px(216.))
            .h(px(34.))
            .p(px(3.))
            .rounded(px(10.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::sunken())
            .flex()
            .items_center()
            .gap(px(2.))
            .children(tabs)
            .into_any_element()
    }

    /// 方向 A（已拍板）：共享左栏顶冠分段主导航（与影视/浏览顶栏统一 `34px` 高度、圆角与单光源亮刃材质）。
    pub(super) fn render_sidebar_crown(&self, cx: &Context<Self>) -> impl IntoElement {
        let running = self.tasks.read(cx).activity().running;
        let has_follow_updates = self.video.read(cx).has_follow_updates();
        let active_sec = self.overlay.is_none().then_some(self.section);

        let items: [(WorkspaceSection, &'static str); 3] = [
            (WorkspaceSection::Download, tr!("下载", "下載", "Downloads")),
            (WorkspaceSection::Video, tr!("影视", "影視", "Video")),
            (WorkspaceSection::Places, tr!("浏览", "瀏覽", "Browse")),
        ];

        let tabs: Vec<AnyElement> = items
            .into_iter()
            .map(|(sec, label)| {
                let on = active_sec == Some(sec);
                let mut tab = div()
                    .id(SharedString::from(format!("crown-tab-{sec:?}")))
                    .flex_auto()
                    .h_full()
                    .rounded(px(7.))
                    .px(px(9.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .text_size(px(13.))
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_workspace_tab(sec, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.activate_workspace_tab(sec, window, cx);
                        }
                    }))
                    .child(label);

                if sec == WorkspaceSection::Download && running > 0 {
                    tab = tab.child(
                        widgets::mono(div())
                            .px(px(4.5))
                            .h(px(15.))
                            .rounded_full()
                            .bg(theme::alpha(theme::accent(), 0.18))
                            .flex()
                            .items_center()
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::accent())
                            .child(running.to_string()),
                    );
                } else if sec == WorkspaceSection::Video && has_follow_updates {
                    tab = tab.child(widgets::dot(theme::accent(), 5.));
                }

                let styled = if on {
                    tab.bg(gpui_kit::linear_gradient(
                        180.,
                        gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.05), 0.),
                        gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.16), 1.),
                    ))
                    .border_b_2()
                    .border_color(theme::accent())
                } else {
                    tab.hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                };
                styled.into_any_element()
            })
            .collect();

        div()
            .id("sidebar-crown-nav")
            .flex_none()
            .h(px(34.))
            .p(px(3.))
            .rounded(px(10.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::sunken())
            .flex()
            .items_center()
            .gap(px(2.))
            .children(tabs)
    }

    /// 紧接左栏顶冠正下方的常驻 `⌘K` 统一搜索与粘贴触发框（三个功能区完全共享）。
    pub(super) fn render_sidebar_cmdk_trigger(&self, cx: &Context<Self>) -> impl IntoElement {
        let cmdk_shortcut = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl+K"
        };
        div()
            .id("column-open-cmdk")
            .flex_none()
            .h(px(35.))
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
            .gap(px(8.))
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
                        "粘贴链接，或跨源搜索影视、磁力与位置…",
                        "貼上連結，或跨源搜尋影視、磁力與位置…",
                        "Paste URL, or search video, magnets & places…"
                    )),
            )
            .child(widgets::kbd(cmdk_shortcut))
    }

    /// 列表一栏，宽 `width`（下载区：顶冠 + `⌘K` 框 + 任务工具行与分组列表；0 任务时保持顶冠与静谧空提示）。
    pub(super) fn render_column(
        &self,
        width: f32,
        single: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let tasks = self.tasks.read(cx);
        let has_items = tasks.has_workspace_items();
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
            .child(self.render_sidebar_crown(cx))
            .child(self.render_sidebar_cmdk_trigger(cx))
            .when(has_items, |col| {
                col.child(self.render_tools(single, window, cx))
            })
            .when(has_items, |col| {
                col.child(
                    self.list
                        .clone()
                        .cached(StyleRefinement::default().flex_1().w_full().min_h_0()),
                )
            })
            .when(!has_items, |col| {
                col.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .px(px(12.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink_2())
                                .child(tr!("下载队列为空", "下載佇列為空", "Queue is empty")),
                        )
                        .child(
                            div()
                                .text_center()
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(theme::ink_3())
                                .child({
                                    let cmdk_shortcut = if cfg!(target_os = "macos") {
                                        "⌘K"
                                    } else {
                                        "Ctrl+K"
                                    };
                                    tr_format!(
                                        "在右侧粘贴链接开始下载，或按 {cmdk_shortcut} 跨源搜索影视、磁力与位置。",
                                        "在右側貼上連結開始下載，或按 {cmdk_shortcut} 跨源搜尋影視、磁力與位置。",
                                        "Paste a link on the right, or press {cmdk_shortcut} to search across sources."
                                    )
                                }),
                        ),
                )
            })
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
            .relative()
            .flex_none()
            .h(px(32.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(4.))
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
            })
            .child(widgets::anchor_probe(&self.anchors, "kind-filter-btn"));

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
            .gap(px(6.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(32.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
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
                        .px(px(8.))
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
                    .px(px(8.))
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
                    .px(px(9.))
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
