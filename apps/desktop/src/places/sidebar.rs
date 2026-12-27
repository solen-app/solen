//! 「浏览」原生功能区布局：
//! 1. 外层平铺总览页（顶部「范围下拉 + 内容搜索/粘贴网址框」、常用收藏快捷胶囊、已启用可浏览插件响应式平铺卡片网格）；
//! 2. 内层单插件专属页（点击插件卡片后进入：插件下拉快切、账号切换与原地内嵌登录/服务器连接、页内搜索、本插件收藏与数据列表）；
//! 3. 两阶段整体下载统计与确认浮层。

use std::collections::BTreeSet;
use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, CursorStyle, Div, FontWeight, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, div, img, px,
};
use solen_app::plugin::{Op, PLUGIN_MANIFEST_ICON_URI, StorageRootKind};
use solen_app::{
    BulkDownloadSummary, PinnedPlace, PlaceAccountListEntry, PluginAccountState, PluginInfo,
    PluginState, RecentPlace,
};

use super::dataset::{BreadcrumbTarget, DatasetBody, DatasetHost, DatasetState};
use super::image_cache::{plugin_badge_code, render_circle_avatar, render_glyph};
use super::{
    AccountGenericListReq, BrowsePluginCategory, BrowseRoute, PlacesEvent, PlacesState,
    StorageRailState,
};
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, KEY_RADIUS, Kind, Size};
use crate::{format, i18n, theme};

/// 平铺总览页与单插件页的最大居中内容宽度。
const BROWSE_MAX_WIDTH: f32 = 1060.;
/// 轨道栏收起宽度（仅图标 / 短标）。
const RAIL_COLLAPSED_W: f32 = 56.;
/// 轨道栏展开默认宽度（图标 + 完整名称）。
const RAIL_EXPANDED_DEFAULT_W: f32 = 176.;
/// 轨道栏展开后的最小/最大宽度与吸附阈值。
const RAIL_EXPANDED_MIN_W: f32 = 148.;
const RAIL_EXPANDED_MAX_W: f32 = 240.;
const RAIL_SNAP_THRESHOLD_W: f32 = 96.;

/// 两阶段整体下载（文件夹递归 / 频道筛选结果）的确认面板状态。
#[derive(Debug, Clone)]
pub enum BulkModalState {
    /// 阶段一：正在按游标遍历统计文件总数与合计大小（未写入任务库，随时可取消）。
    Preparing { req_seq: u64 },
    /// 阶段一完成：展示统计摘要，等待用户确认目标保存目录并开始入队。
    Ready {
        summary: BulkDownloadSummary,
        folder: Option<PathBuf>,
    },
    /// 阶段二：正在分批解析并原子入队（中途取消不残留未确认半批）。
    Confirming {
        req_seq: u64,
        source_title: String,
        file_count: usize,
    },
    /// 统计或入队失败提示。
    Failed { message: String },
}

impl PlacesState {
    /// 渲染完整的「浏览」顶层功能区（方向 A：56px 左侧轨道栏 + 自适应中栏/舞台区 + 全部插件弹窗）。
    pub fn render_places_workspace(
        &mut self,
        viewport_width: f32,
        single: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let all_plugins = self.active_browse_plugins(cx);
        if all_plugins.is_empty() {
            return self.render_empty_browse_workspace(cx);
        }
        let has_open_dropdown =
            self.overview.scope_menu_open || self.plugin_switcher_open || self.account_menu_open;

        let orbital_rail = self.render_orbital_rail(&all_plugins, cx);
        let main_view = match self.route.clone() {
            BrowseRoute::Overview => self.render_browse_overview(viewport_width, single, cx),
            BrowseRoute::Plugin { plugin_id } => {
                self.render_plugin_exclusive_page(&plugin_id, single, done_names, cx)
            }
        };
        let launcher_modal = self
            .launcher_open
            .then(|| self.render_plugin_launcher_modal(&all_plugins, cx));
        let dragging_rail = self.rail_drag.is_some();

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .when(dragging_rail, |root| {
                root.cursor(CursorStyle::ResizeLeftRight)
            })
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some((start_x, start_w)) = this.rail_drag {
                    let cur_x = f32::from(event.position.x);
                    let next_w =
                        (start_w + (cur_x - start_x)).clamp(RAIL_COLLAPSED_W, RAIL_EXPANDED_MAX_W);
                    if (next_w - this.rail_width).abs() >= 0.5 {
                        this.rail_width = next_w;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if this.rail_drag.take().is_some() {
                        this.rail_width = if this.rail_width < RAIL_SNAP_THRESHOLD_W {
                            RAIL_COLLAPSED_W
                        } else {
                            this.rail_width
                                .clamp(RAIL_EXPANDED_MIN_W, RAIL_EXPANDED_MAX_W)
                        };
                        cx.notify();
                    }
                }),
            )
            .when(has_open_dropdown, |root| {
                root.child(
                    div()
                        .id("browse-dropdown-backdrop")
                        .occlude()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.overview.scope_menu_open = false;
                                this.plugin_switcher_open = false;
                                this.account_menu_open = false;
                                cx.notify();
                            }),
                        ),
                )
            })
            .child(orbital_rail)
            .child(main_view)
            .children(launcher_modal)
    }

    /// 0 个已启用可浏览插件时的「浏览」纯净空状态：
    /// 不展示空轨道栏与失效搜索栏，不在主程序代码中硬编码推荐任何特定插件名单。
    fn render_empty_browse_workspace(&self, cx: &Context<Self>) -> Div {
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(24.))
            .py(px(32.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(
                div()
                    .max_w(px(420.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(16.))
                    .child(
                        gpui_kit::canvas(
                            |_, _, _| {},
                            |bounds, (), window, _| {
                                crate::widgets::ring::arc(
                                    bounds,
                                    1.6,
                                    0.,
                                    1.,
                                    theme::outline(),
                                    window,
                                );
                                crate::widgets::ring::arc(
                                    bounds,
                                    2.2,
                                    0.12,
                                    0.32,
                                    theme::alpha(theme::accent(), 0.72),
                                    window,
                                );
                                let inset = px(13.);
                                let inner = gpui_kit::Bounds::new(
                                    gpui_kit::point(
                                        bounds.origin.x + inset,
                                        bounds.origin.y + inset,
                                    ),
                                    gpui_kit::size(
                                        bounds.size.width - inset * 2.,
                                        bounds.size.height - inset * 2.,
                                    ),
                                );
                                crate::widgets::ring::arc(
                                    inner,
                                    1.2,
                                    0.,
                                    1.,
                                    theme::alpha(theme::ink(), 0.14),
                                    window,
                                );
                            },
                        )
                        .size(px(58.)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(tr!(
                                        "暂无可浏览的来源",
                                        "暫無可瀏覽的來源",
                                        "No browsable sources yet"
                                    )),
                            )
                            .child(
                                div()
                                    .text_center()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .text_color(theme::ink_3())
                                    .child(tr!(
                                        "安装或启用支持目录浏览与在线搜索的来源插件后，即可在此统一浏览、筛选并批量加入下载队列。",
                                        "安裝或啟用支援目錄瀏覽與線上搜尋的來源外掛後，即可在此統一瀏覽、篩選並批次加入下載佇列。",
                                        "Install or enable source plugins with directory browsing or search support to explore and queue downloads from one place."
                                    )),
                            ),
                    )
                    .child(
                        Button::new(
                            "browse-empty-open-plugins",
                            tr!("前往插件市场…", "前往外掛市場…", "Browse Plugin Market…"),
                            Kind::Primary,
                        )
                        .size(Size::Regular)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(PlacesEvent::OpenPluginsForPlaces { add_account: false });
                        })),
                    ),
            )
    }

    /// 渲染插件紧凑图标或短标（优先插件包内光栅图标 > 清单 `badge` > 自动提取两字母缩写）。
    fn render_plugin_mark(
        &mut self,
        info: &PluginInfo,
        pname: &str,
        box_size: f32,
        font_size: f32,
    ) -> AnyElement {
        if info.has_icon
            && let Some(decoded) =
                self.images
                    .get_or_queue_for_plugin(Some(&info.id), None, PLUGIN_MANIFEST_ICON_URI)
        {
            return div()
                .w(px(box_size))
                .h(px(box_size))
                .flex_none()
                .rounded(px((box_size * 0.25).clamp(5., 8.)))
                .overflow_hidden()
                .child(img(decoded).size_full().object_fit(ObjectFit::Cover))
                .into_any_element();
        }
        let code = plugin_badge_code(info.badge.as_deref(), pname);
        widgets::mono(div())
            .w(px(box_size))
            .h(px(box_size))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(font_size))
            .font_weight(FontWeight::SEMIBOLD)
            .child(code)
            .into_any_element()
    }

    /// 方向 A：左侧来源轨道栏（默认 56px 图标/短标，向右拖拉右边框或双击手柄可展开为带全名的宽栏，左拉自动吸附回 56px）。
    fn render_orbital_rail(&mut self, all_plugins: &[PluginInfo], cx: &Context<Self>) -> Div {
        let is_search_active = matches!(self.route, BrowseRoute::Overview);
        let active_plugin_id = match &self.route {
            BrowseRoute::Plugin { plugin_id } => Some(plugin_id.clone()),
            BrowseRoute::Overview => None,
        };
        let rail_w = self.rail_width.clamp(RAIL_COLLAPSED_W, RAIL_EXPANDED_MAX_W);
        let expanded = rail_w >= RAIL_SNAP_THRESHOLD_W;
        let dragging = self.rail_drag.is_some();

        let mut rail_plugins: Vec<&PluginInfo> = Vec::new();
        for pinned_id in &self.pinned_rail_plugins {
            if rail_plugins.len() >= 6 {
                break;
            }
            if let Some(p) = all_plugins.iter().find(|p| &p.id == pinned_id) {
                rail_plugins.push(p);
            }
        }
        for p in all_plugins {
            if rail_plugins.len() >= 6 {
                break;
            }
            if !rail_plugins.iter().any(|existing| existing.id == p.id) {
                rail_plugins.push(p);
            }
        }
        if let Some(active_id) = active_plugin_id.as_deref()
            && !rail_plugins.iter().any(|p| p.id == active_id)
            && let Some(active_plugin) = all_plugins.iter().find(|p| p.id == active_id)
        {
            if rail_plugins.len() >= 6 {
                rail_plugins.pop();
            }
            rail_plugins.push(active_plugin);
        }

        let mut slots: Vec<AnyElement> = Vec::with_capacity(rail_plugins.len());
        for info in rail_plugins {
            let pid = info.id.clone();
            let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();
            let active = active_plugin_id.as_deref() == Some(info.id.as_str());
            let signed_in = !info.accounts.is_empty() || info.has_browser_cookies;
            let expired = info
                .accounts
                .iter()
                .any(|a| a.state == PluginAccountState::Expired);
            let mark = self.render_plugin_mark(
                info,
                &pname,
                if expanded { 24. } else { 26. },
                if expanded { 10.5 } else { 11.5 },
            );

            let btn = if expanded {
                div()
                    .id(SharedString::from(format!("orbital-rail-plugin-{pid}")))
                    .w_full()
                    .h(px(36.))
                    .px(px(9.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if active {
                        theme::alpha(theme::accent(), 0.50)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .bg(if active {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .text_color(if active { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.enter_plugin_page(pid.clone(), None, false, window, cx);
                    }))
                    .child(mark)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .child(pname),
                    )
                    .when(signed_in, |row| {
                        row.child(widgets::dot(
                            if expired {
                                theme::warn()
                            } else {
                                theme::accent()
                            },
                            5.,
                        ))
                    })
            } else {
                div()
                    .id(SharedString::from(format!("orbital-rail-plugin-{pid}")))
                    .relative()
                    .w(px(38.))
                    .h(px(38.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if active {
                        theme::alpha(theme::accent(), 0.50)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .bg(if active {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(if active { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.enter_plugin_page(pid.clone(), None, false, window, cx);
                    }))
                    .child(mark)
                    .when(signed_in, |btn| {
                        btn.child(
                            div()
                                .absolute()
                                .right(px(4.))
                                .bottom(px(4.))
                                .w(px(5.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(if expired {
                                    theme::warn()
                                } else {
                                    theme::accent()
                                }),
                        )
                    })
            };

            slots.push(
                div()
                    .relative()
                    .w_full()
                    .when(expanded, |w| w.px(px(8.)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(active, |wrap| {
                        wrap.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(8.))
                                .bottom(px(8.))
                                .w(px(3.))
                                .rounded_r(px(3.))
                                .bg(theme::accent()),
                        )
                    })
                    .child(btn)
                    .into_any_element(),
            );
        }

        let total_count = all_plugins.len();
        let search_btn = if expanded {
            div()
                .id("orbital-rail-search")
                .w_full()
                .h(px(36.))
                .px(px(9.))
                .rounded(px(9.))
                .border_1()
                .border_color(if is_search_active {
                    theme::alpha(theme::accent(), 0.50)
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if is_search_active {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                .flex()
                .items_center()
                .gap(px(9.))
                .text_color(if is_search_active {
                    theme::ink()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.return_to_browse_overview(window, cx);
                    this.overview
                        .input
                        .update(cx, |inp, cx| inp.focus(window, cx));
                }))
                .child(
                    div()
                        .w(px(24.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::Search).size(px(15.))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .child(tr!("跨插件搜索", "跨外掛搜尋", "Search all")),
                )
        } else {
            div()
                .id("orbital-rail-search")
                .w(px(38.))
                .h(px(38.))
                .rounded(px(10.))
                .border_1()
                .border_color(if is_search_active {
                    theme::alpha(theme::accent(), 0.50)
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if is_search_active {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                .flex()
                .items_center()
                .justify_center()
                .text_color(if is_search_active {
                    theme::ink()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.return_to_browse_overview(window, cx);
                    this.overview
                        .input
                        .update(cx, |inp, cx| inp.focus(window, cx));
                }))
                .child(Icon::new(IconName::Search).size(px(16.)))
        };

        let launcher_btn = if expanded {
            div()
                .id("orbital-rail-launcher")
                .w_full()
                .h(px(36.))
                .px(px(9.))
                .rounded(px(9.))
                .border_1()
                .border_color(if self.launcher_open {
                    theme::alpha(theme::accent(), 0.50)
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if self.launcher_open {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                .flex()
                .items_center()
                .gap(px(9.))
                .text_color(if self.launcher_open {
                    theme::ink()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.launcher_open {
                        this.close_plugin_launcher(window, cx);
                    } else {
                        this.open_plugin_launcher(window, cx);
                    }
                }))
                .child(
                    div()
                        .w(px(24.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::LayoutDashboard).size(px(15.))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .child(tr!("全部来源", "全部來源", "All sources")),
                )
                .child(
                    widgets::mono(div())
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(total_count.to_string()),
                )
        } else {
            div()
                .id("orbital-rail-launcher")
                .relative()
                .w(px(38.))
                .h(px(38.))
                .rounded(px(10.))
                .border_1()
                .border_color(if self.launcher_open {
                    theme::alpha(theme::accent(), 0.50)
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if self.launcher_open {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                .flex()
                .items_center()
                .justify_center()
                .text_color(if self.launcher_open {
                    theme::ink()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.launcher_open {
                        this.close_plugin_launcher(window, cx);
                    } else {
                        this.open_plugin_launcher(window, cx);
                    }
                }))
                .child(Icon::new(IconName::LayoutDashboard).size(px(16.)))
                .child(
                    widgets::mono(div())
                        .absolute()
                        .right(px(3.))
                        .bottom(px(2.))
                        .text_size(px(9.))
                        .text_color(theme::ink_3())
                        .child(total_count.to_string()),
                )
        };

        div()
            .relative()
            .w(px(rail_w))
            .flex_none()
            .border_r_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::moon(), 0.45))
            .py(px(12.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .relative()
                    .w_full()
                    .when(expanded, |w| w.px(px(8.)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(is_search_active, |wrap| {
                        wrap.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(8.))
                                .bottom(px(8.))
                                .w(px(3.))
                                .rounded_r(px(3.))
                                .bg(theme::accent()),
                        )
                    })
                    .child(search_btn),
            )
            .child(
                div()
                    .w(px(if expanded { rail_w - 24. } else { 22. }))
                    .h(px(1.))
                    .my(px(4.))
                    .bg(theme::rule()),
            )
            .children(slots)
            .child(div().flex_1())
            .child(
                div()
                    .w_full()
                    .when(expanded, |w| w.px(px(8.)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(launcher_btn),
            )
            // 右边缘隐形拖拽手柄：向右拉展开全名、向左拉吸附回 56px 紧凑短标，双击可一键切换。
            .child(
                div()
                    .id("orbital-rail-resize-handle")
                    .group("rail-resizer")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(px(-3.))
                    .w(px(6.))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if event.click_count >= 2 {
                                this.rail_drag = None;
                                this.rail_width = if this.rail_width >= RAIL_SNAP_THRESHOLD_W {
                                    RAIL_COLLAPSED_W
                                } else {
                                    RAIL_EXPANDED_DEFAULT_W
                                };
                            } else {
                                this.rail_drag =
                                    Some((f32::from(event.position.x), this.rail_width));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(2.))
                            .h_full()
                            .when(dragging, |bar| bar.bg(theme::alpha(theme::accent(), 0.72)))
                            .when(!dragging, |bar| {
                                bar.group_hover("rail-resizer", |s| {
                                    s.bg(theme::alpha(theme::accent(), 0.52))
                                })
                            }),
                    ),
            )
    }

    /// 方向 A：全部已安装来源速切弹窗（支持 20-30 个插件即时过滤、秒切与星标固定到轨道）。
    fn render_plugin_launcher_modal(
        &mut self,
        all_plugins: &[PluginInfo],
        cx: &Context<Self>,
    ) -> AnyElement {
        let q = self.launcher_filter_query.trim().to_ascii_lowercase();
        let active_pid = match &self.route {
            BrowseRoute::Plugin { plugin_id } => Some(plugin_id.clone()),
            BrowseRoute::Overview => None,
        };
        let filtered: Vec<&PluginInfo> = all_plugins
            .iter()
            .filter(|p| {
                if q.is_empty() {
                    return true;
                }
                let name = i18n::plugin(&p.name, &p.name_i18n).to_ascii_lowercase();
                name.contains(&q) || p.id.to_ascii_lowercase().contains(&q)
            })
            .collect();

        let mut grid_rows: Vec<AnyElement> = Vec::new();
        for chunk in filtered.chunks(3) {
            let mut cells: Vec<AnyElement> = Vec::with_capacity(3);
            for info in chunk {
                let pid = info.id.clone();
                let pid_pin = info.id.clone();
                let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();
                let mark = self.render_plugin_mark(info, &pname, 26., 11.);
                let is_active = active_pid.as_deref() == Some(info.id.as_str());
                let is_pinned = self.pinned_rail_plugins.iter().any(|id| id == &info.id);
                let status_text = if !info.accounts.is_empty() {
                    format!(
                        "{} {}",
                        info.accounts.len(),
                        tr!("个账号", "個帳號", "account(s)")
                    )
                } else if self.plugin_requires_account_for_browse(&info.id, cx) {
                    tr!("需登录", "需登入", "Sign in required").to_owned()
                } else {
                    tr!("免登录浏览", "免登入瀏覽", "Direct browse").to_owned()
                };

                cells.push(
                    div()
                        .id(SharedString::from(format!("launcher-item-{pid}")))
                        .flex_1()
                        .min_w_0()
                        .px(px(11.))
                        .py(px(10.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(if is_active {
                            theme::alpha(theme::accent(), 0.50)
                        } else {
                            theme::rule()
                        })
                        .bg(if is_active {
                            theme::alpha(theme::accent(), 0.10)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| {
                            s.border_color(theme::alpha(theme::accent(), 0.45))
                                .bg(theme::hover())
                        })
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_plugin_launcher(window, cx);
                            this.enter_plugin_page(pid.clone(), None, false, window, cx);
                        }))
                        .child(
                            div()
                                .w(px(30.))
                                .h(px(30.))
                                .rounded(px(8.))
                                .bg(theme::alpha(theme::ink(), 0.08))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(theme::ink())
                                .child(mark),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink())
                                        .child(pname),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(theme::ink_3())
                                        .child(status_text),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("launcher-pin-{pid_pin}")))
                                .w(px(22.))
                                .h(px(22.))
                                .rounded(px(6.))
                                .hover(|s| s.bg(theme::wash()))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(if is_pinned {
                                    theme::accent()
                                } else {
                                    theme::ink_3()
                                })
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_rail_pin(pid_pin.clone(), cx);
                                }))
                                .child(if is_pinned { "★" } else { "☆" }),
                        )
                        .into_any_element(),
                );
            }
            while cells.len() < 3 {
                cells.push(div().flex_1().min_w_0().into_any_element());
            }
            grid_rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_stretch()
                    .gap(px(8.))
                    .children(cells)
                    .into_any_element(),
            );
        }

        let input_entity = self.launcher_filter_input.clone();
        div()
            .id("orbital-launcher-mask")
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(theme::alpha(theme::moon(), 0.68))
            .pt(px(76.))
            .px(px(24.))
            .flex()
            .justify_center()
            .items_start()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_plugin_launcher(window, cx);
                }),
            )
            .child(
                div()
                    .id("orbital-launcher-card")
                    .w(px(680.))
                    .max_w_full()
                    .max_h(px(520.))
                    .rounded(px(16.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::alpha(theme::bg(), 0.97))
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px(px(16.))
                            .py(px(12.))
                            .border_b_1()
                            .border_color(theme::rule())
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                Icon::new(IconName::Search)
                                    .size(px(15.))
                                    .text_color(theme::ink_3()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.5))
                                    .child(Input::new(&input_entity).appearance(false)),
                            )
                            .child(
                                div()
                                    .id("orbital-launcher-esc")
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(theme::rule())
                                    .bg(theme::wash())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .text_size(px(11.5))
                                    .text_color(theme::ink_3())
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_plugin_launcher(window, cx);
                                    }))
                                    .child("Esc"),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .p(px(14.))
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .when(grid_rows.is_empty(), |col| {
                                col.child(
                                    div()
                                        .py(px(28.))
                                        .text_center()
                                        .text_size(px(13.))
                                        .text_color(theme::ink_3())
                                        .child(tr!(
                                            "没有匹配的已安装来源",
                                            "沒有符合的已安裝來源",
                                            "No matching installed sources"
                                        )),
                                )
                            })
                            .children(grid_rows)
                            .overflow_y_scrollbar()
                            .id("orbital-launcher-scroll"),
                    ),
            )
            .into_any_element()
    }

    /// 列出所有已启用且正常的可浏览契约插件（`contributes_places()`）。
    pub(super) fn active_browse_plugins(&self, cx: &Context<Self>) -> Vec<PluginInfo> {
        self.tasks
            .read(cx)
            .service()
            .plugins()
            .into_iter()
            .filter(|p| {
                p.enabled
                    && !matches!(p.state, PluginState::Broken(_))
                    && p.provides
                        .as_ref()
                        .is_some_and(|pr| pr.contributes_places())
            })
            .collect()
    }

    // =========================================================================
    // 外层：平铺总览页（顶部「下拉选范围 + 搜索/粘网址」+ 常用收藏 + 插件平铺网格）
    // =========================================================================

    fn render_browse_overview(
        &mut self,
        viewport_width: f32,
        single: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let all_plugins = self.active_browse_plugins(cx);
        let searchable_plugins: Vec<PluginInfo> = all_plugins
            .iter()
            .filter(|p| {
                p.provides
                    .as_ref()
                    .and_then(|pr| pr.generic.as_ref())
                    .is_some_and(|g| g.search.is_some())
            })
            .cloned()
            .collect();

        let pad_x = if single { 18. } else { 28. };
        let search_bar = self.render_overview_search_bar(&all_plugins, &searchable_plugins, cx);

        let has_query = !self.overview.query.trim().is_empty();
        let content_section = if has_query {
            self.render_overview_search_results(cx)
        } else {
            self.render_overview_tiles_body(&all_plugins, viewport_width, pad_x, cx)
        };

        // 范围下拉菜单（浮于搜索栏左下方）
        let scope_dropdown = self
            .overview
            .scope_menu_open
            .then(|| self.render_overview_scope_dropdown(&all_plugins, &searchable_plugins, cx));

        div().flex_1().min_w_0().min_h_0().flex().flex_col().child(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .px(px(pad_x))
                .pt(px(18.))
                .pb(px(28.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .relative()
                        .w_full()
                        .max_w(px(BROWSE_MAX_WIDTH))
                        .mx_auto()
                        .flex()
                        .flex_col()
                        .gap(px(20.))
                        .child(search_bar)
                        .child(content_section)
                        .children(scope_dropdown),
                )
                .overflow_y_scrollbar()
                .id("browse-overview-scroll"),
        )
    }

    fn render_overview_search_bar(
        &self,
        all_plugins: &[PluginInfo],
        _searchable_plugins: &[PluginInfo],
        cx: &Context<Self>,
    ) -> Div {
        let scope_label = match &self.overview.scope_plugin {
            Some(pid) => self.plugin_display_name(pid),
            None => tr!("全部插件", "全部外掛", "All plugins").to_owned(),
        };
        let menu_open = self.overview.scope_menu_open;
        let is_url = super::cmdk::parse_single_http_url(&self.overview.query).is_some();
        let has_text = !self.overview.query.is_empty();
        let input_entity = self.overview.input.clone();

        div()
            .h(px(46.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(if menu_open {
                theme::alpha(theme::accent(), 0.55)
            } else {
                theme::outline()
            })
            .bg(theme::wash())
            .flex()
            .items_center()
            .child(
                div()
                    .id("browse-scope-trigger")
                    .occlude()
                    .h_full()
                    .px(px(14.))
                    .rounded_l(px(CONTAINER_RADIUS))
                    .border_r_1()
                    .border_color(theme::rule())
                    .bg(if menu_open {
                        theme::alpha(theme::accent(), 0.13)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if self.overview.scope_plugin.is_some() || menu_open {
                        theme::ink()
                    } else {
                        theme::ink_2()
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.overview.scope_menu_open = !this.overview.scope_menu_open;
                        cx.notify();
                    }))
                    .child(div().max_w(px(150.)).truncate().child(scope_label))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(if menu_open {
                                theme::accent()
                            } else {
                                theme::ink_3()
                            })
                            .child(if menu_open { "▴" } else { "▾" }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(14.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        Icon::new(if is_url {
                            IconName::Link
                        } else {
                            IconName::Search
                        })
                        .size(px(15.))
                        .text_color(if is_url {
                            theme::accent()
                        } else {
                            theme::ink_3()
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(14.))
                            .map(|el| if is_url { widgets::mono(el) } else { el })
                            .child(Input::new(&input_entity).appearance(false)),
                    )
                    .when(has_text, |row| {
                        row.child(
                            div()
                                .id("browse-overview-clear")
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                                .text_size(px(13.))
                                .text_color(theme::ink_3())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_overview_query(window, cx);
                                }))
                                .child("×"),
                        )
                    })
                    .when(all_plugins.len() > 1 && !has_text, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(widgets::kbd(if cfg!(target_os = "macos") {
                                    "⌘K"
                                } else {
                                    "Ctrl+K"
                                })),
                        )
                    }),
            )
    }

    fn render_overview_scope_dropdown(
        &self,
        all_plugins: &[PluginInfo],
        searchable_plugins: &[PluginInfo],
        cx: &Context<Self>,
    ) -> AnyElement {
        let all_selected = self.overview.scope_plugin.is_none();
        let searchable_ids: BTreeSet<&str> =
            searchable_plugins.iter().map(|p| p.id.as_str()).collect();

        let mut items: Vec<AnyElement> = Vec::new();
        items.push(
            div()
                .id("scope-opt-all")
                .px(px(11.))
                .py(px(8.))
                .rounded(px(CONTROL_RADIUS))
                .bg(if all_selected {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::wash()))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .text_size(px(13.))
                .font_weight(if all_selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if all_selected {
                    theme::ink()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_overview_scope_plugin(None, window, cx);
                }))
                .child(tr!(
                    "搜索全部可搜插件",
                    "搜尋全部可搜外掛",
                    "Search all searchable plugins"
                ))
                .child(
                    widgets::mono(div())
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(searchable_plugins.len().to_string()),
                )
                .into_any_element(),
        );

        if !all_plugins.is_empty() {
            items.push(
                div()
                    .my(px(4.))
                    .h(px(1.))
                    .bg(theme::rule())
                    .into_any_element(),
            );
        }

        for info in all_plugins {
            let pid = info.id.clone();
            let pid_enter = info.id.clone();
            let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();
            let is_searchable = searchable_ids.contains(info.id.as_str());
            let selected = self.overview.scope_plugin.as_deref() == Some(info.id.as_str());

            items.push(
                div()
                    .id(SharedString::from(format!("scope-opt-{}", info.id)))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(if selected {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if is_searchable {
                            this.set_overview_scope_plugin(Some(pid.clone()), window, cx);
                        } else {
                            this.enter_plugin_page(pid.clone(), None, false, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(render_glyph(&pname))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::ink())
                                            .child(pname),
                                    )
                                    .child(
                                        div().text_size(px(11.)).text_color(theme::ink_3()).child(
                                            if is_searchable {
                                                tr!(
                                                    "设为搜索范围",
                                                    "設為搜尋範圍",
                                                    "Filter search to this plugin"
                                                )
                                            } else {
                                                tr!(
                                                    "存储目录插件",
                                                    "儲存目錄外掛",
                                                    "Storage plugin"
                                                )
                                            },
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("scope-enter-{}", info.id)))
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                            .flex_none()
                            .text_size(px(11.5))
                            .text_color(theme::ink_2())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.enter_plugin_page(pid_enter.clone(), None, false, window, cx);
                            }))
                            .child(tr!("打开页面 →", "開啟頁面 →", "Open →")),
                    )
                    .into_any_element(),
            );
        }

        // 滚动组件会把原元素包在相对定位的容器内，绝对坐标必须设置在滚动区外。
        div()
            .id("browse-scope-menu-panel")
            .occlude()
            .absolute()
            .top(px(52.))
            .left_0()
            .w(px(330.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::bg())
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .w_full()
                    .h_auto()
                    .max_h(px(360.))
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(items)
                    .overflow_y_scrollbar()
                    .id("browse-scope-menu"),
            )
            .into_any_element()
    }

    fn render_overview_search_results(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(url) = &self.overview.inspecting_url {
            return div()
                .p(px(24.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::wash())
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(tr!("正在解析网址…", "正在解析網址…", "Inspecting URL…")),
                )
                .child(
                    widgets::mono(div())
                        .max_w(px(520.))
                        .truncate()
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(url.clone()),
                );
        }

        if let Some(err) = &self.overview.inspect_error {
            return div()
                .p(px(18.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::alpha(theme::warn(), 0.4))
                .bg(theme::alpha(theme::warn(), 0.08))
                .text_size(px(13.))
                .text_color(theme::warn())
                .child(err.clone());
        }

        let all_hits = self.collect_overview_hits();
        let total = self.overview.total_sources;
        let done = self.overview.done_sources;
        let failed = self.overview.failed_sources.len();

        // 统计本次实际命中结果的来源桶（仅展示有结果的来源，10+ 插件装满时也只列出真正命中的那几个）
        let mut source_buckets: Vec<(String, String, usize)> = Vec::new();
        for hit in &all_hits {
            let key = Self::overview_hit_source_key(hit);
            if let Some(bucket) = source_buckets.iter_mut().find(|(k, _, _)| k == key) {
                bucket.2 += 1;
            } else {
                let label = match hit {
                    super::cmdk::CmdKSearchHit::RemoteGeneric { plugin_name, .. } => {
                        plugin_name.clone()
                    }
                    _ => tr!("常用与最近", "常用與最近", "Saved & recent").to_owned(),
                };
                source_buckets.push((key.to_owned(), label, 1));
            }
        }
        let active_source = self
            .overview
            .result_source_filter
            .as_deref()
            .filter(|k| source_buckets.iter().any(|(bk, _, _)| bk == k));
        let visible_hits: Vec<&super::cmdk::CmdKSearchHit> = match active_source {
            Some(key) => all_hits
                .iter()
                .filter(|hit| Self::overview_hit_source_key(hit) == key)
                .collect(),
            None => all_hits.iter().collect(),
        };

        let status = if total == 0 {
            tr!(
                "当前所选范围没有声明搜索能力的插件（可粘贴网址直接打开，或点选下方插件进入浏览）",
                "目前所選範圍沒有宣告搜尋能力的外掛（可貼上網址直接開啟，或點選下方外掛進入瀏覽）",
                "No searchable plugins in current scope. Paste a URL or open a plugin below."
            )
            .to_owned()
        } else if done < total {
            tr_format!(
                "正在搜索 {done}/{total} 个插件…",
                "正在搜尋 {done}/{total} 個外掛…",
                "Searching {done}/{total} plugins…"
            )
        } else if failed > 0 {
            let ok = total.saturating_sub(failed);
            tr_format!(
                "{ok} 个插件已返回 · {failed} 个返回错误",
                "{ok} 個外掛已回傳 · {failed} 個回傳錯誤",
                "{ok} responded · {failed} returned errors"
            )
        } else {
            tr_format!(
                "{total} 个插件已返回 · 共 {} 条结果",
                "{total} 個外掛已回傳 · 共 {} 筆結果",
                "{total} plugins responded · {} results",
                all_hits.len()
            )
        };

        let source_filter_bar = (source_buckets.len() >= 2
            || (source_buckets.len() == 1 && self.overview.scope_plugin.is_none()))
        .then(|| {
            let mut pills: Vec<AnyElement> = Vec::with_capacity(source_buckets.len() + 1);
            let all_on = active_source.is_none();
            pills.push(
                div()
                    .id("overview-result-src-all")
                    .h(px(28.))
                    .px(px(11.))
                    .rounded(px(999.))
                    .border_1()
                    .border_color(if all_on {
                        theme::alpha(theme::accent(), 0.55)
                    } else {
                        theme::rule()
                    })
                    .bg(if all_on {
                        theme::alpha(theme::accent(), 0.16)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(12.))
                    .font_weight(if all_on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if all_on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.overview.result_source_filter = None;
                        this.overview.focused_hit = 0;
                        cx.notify();
                    }))
                    .child(tr!("全部结果", "全部結果", "All results"))
                    .child(
                        widgets::mono(div())
                            .text_size(px(11.))
                            .text_color(if all_on {
                                theme::accent()
                            } else {
                                theme::ink_3()
                            })
                            .child(all_hits.len().to_string()),
                    )
                    .into_any_element(),
            );
            for (src_key, src_label, cnt) in &source_buckets {
                let on = active_source == Some(src_key.as_str());
                let key_click = src_key.clone();
                pills.push(
                    div()
                        .id(SharedString::from(format!("overview-result-src-{src_key}")))
                        .h(px(28.))
                        .px(px(11.))
                        .rounded(px(999.))
                        .border_1()
                        .border_color(if on {
                            theme::alpha(theme::accent(), 0.55)
                        } else {
                            theme::rule()
                        })
                        .bg(if on {
                            theme::alpha(theme::accent(), 0.16)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .font_weight(if on {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if on { theme::ink() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.overview.result_source_filter = Some(key_click.clone());
                            this.overview.focused_hit = 0;
                            cx.notify();
                        }))
                        .child(src_label.clone())
                        .child(
                            widgets::mono(div())
                                .text_size(px(11.))
                                .text_color(if on { theme::accent() } else { theme::ink_3() })
                                .child(cnt.to_string()),
                        )
                        .into_any_element(),
                );
            }
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .children(pills)
        });

        let failure_banners =
            self.render_failed_search_banners(&self.overview.failed_sources, false, cx);

        let mut rows: Vec<AnyElement> = Vec::with_capacity(visible_hits.len());
        let focus_idx = self
            .overview
            .focused_hit
            .min(visible_hits.len().saturating_sub(1));
        for (idx, hit) in visible_hits.iter().enumerate() {
            rows.push(self.render_overview_hit_row(idx, hit, idx == focus_idx, cx));
        }

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(status)
                    .child(
                        Button::new(
                            "overview-back-tiles",
                            tr!("返回插件平铺", "返回外掛平鋪", "Back to plugins"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_overview_query(window, cx);
                        })),
                    ),
            )
            .children(source_filter_bar)
            .children(failure_banners)
            .child(if rows.is_empty() {
                div()
                    .p(px(28.))
                    .rounded(px(CONTAINER_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .text_color(theme::ink_3())
                    .child(if total > 0 && done < total {
                        tr!("正在搜索…", "正在搜尋…", "Searching…")
                    } else {
                        tr!(
                            "未找到匹配条目",
                            "找不到相符項目",
                            "No matching items found"
                        )
                    })
                    .into_any_element()
            } else {
                div()
                    .p(px(8.))
                    .rounded(px(CONTAINER_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(rows)
                    .into_any_element()
            })
    }

    fn render_overview_hit_row(
        &mut self,
        idx: usize,
        hit: &super::cmdk::CmdKSearchHit,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hit_clone = hit.clone();
        let (glyph_seed, title, subtitle, badges, action_label) = match hit {
            super::cmdk::CmdKSearchHit::Pinned(pin) => {
                let pname = self.plugin_display_name(&pin.plugin_id);
                (
                    pname.clone(),
                    pin.title.clone(),
                    format!("{} · {}", tr!("常用", "常用", "Pinned"), pname),
                    Vec::new(),
                    tr!("打开", "開啟", "Open"),
                )
            }
            super::cmdk::CmdKSearchHit::Recent(rec) => {
                let pname = self.plugin_display_name(&rec.plugin_id);
                (
                    pname.clone(),
                    rec.title.clone(),
                    format!("{} · {}", tr!("最近", "最近", "Recent"), pname),
                    Vec::new(),
                    tr!("打开", "開啟", "Open"),
                )
            }
            super::cmdk::CmdKSearchHit::RemoteGeneric {
                plugin_name, item, ..
            } => {
                let mut sub = vec![plugin_name.clone()];
                if let Some(s) = &item.subtitle
                    && !s.trim().is_empty()
                {
                    sub.push(s.clone());
                }
                sub.extend(
                    super::attr::summarize_header_attrs(&item.attrs)
                        .into_iter()
                        .take(3),
                );
                let is_dl = super::dataset::generic_item_to_download(item).is_some();
                (
                    plugin_name.clone(),
                    item.title.clone(),
                    sub.join(" · "),
                    item.badges.clone(),
                    if is_dl {
                        tr!("下载", "下載", "Download")
                    } else {
                        tr!("打开 →", "開啟 →", "Open →")
                    },
                )
            }
            _ => (
                "S".to_owned(),
                String::new(),
                String::new(),
                Vec::new(),
                tr!("打开", "開啟", "Open"),
            ),
        };

        div()
            .id(SharedString::from(format!("overview-hit-{idx}")))
            .px(px(12.))
            .py(px(9.))
            .rounded(px(CONTROL_RADIUS))
            .bg(if focused {
                theme::wash()
            } else {
                gpui_kit::transparent_black()
            })
            .hover(|s| s.bg(theme::wash()))
            .flex()
            .items_center()
            .gap(px(11.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.overview.focused_hit = idx;
                this.activate_cmdk_hit(hit_clone.clone(), window, cx);
            }))
            .child(render_glyph(&glyph_seed))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(title),
                            )
                            .children(
                                badges
                                    .into_iter()
                                    .take(2)
                                    .map(|b| super::dataset::render_badge(b, false)),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(subtitle),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(theme::accent())
                    .child(action_label),
            )
            .into_any_element()
    }

    fn render_overview_tiles_body(
        &self,
        all_plugins: &[PluginInfo],
        viewport_width: f32,
        pad_x: f32,
        cx: &Context<Self>,
    ) -> Div {
        // 1. 常用收藏快捷胶囊（有收藏时展示，悬停一键取消收藏；无收藏时完全不渲染）
        let pinned_section = (!self.sidebar.pinned.is_empty()).then(|| {
            let chips: Vec<AnyElement> = self
                .sidebar
                .pinned
                .iter()
                .map(|pin| self.render_pinned_quick_pill(pin, true, cx))
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink_3())
                        .child(tr!("常用", "常用", "Pinned")),
                )
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
        });

        // 2. 插件筛选与分类条
        let active_cat = self.overview.category;
        let q_filter = self.overview.plugin_filter_query.trim().to_lowercase();
        let filtered_plugins: Vec<&PluginInfo> = all_plugins
            .iter()
            .filter(|p| p.provides.as_ref().is_some_and(|pr| active_cat.matches(pr)))
            .filter(|p| {
                if q_filter.is_empty() {
                    return true;
                }
                let pname = i18n::plugin(&p.name, &p.name_i18n).to_lowercase();
                let desc = p
                    .description_i18n
                    .get(i18n::current().tag())
                    .or(p.description.as_deref())
                    .unwrap_or("")
                    .to_lowercase();
                pname.contains(&q_filter)
                    || p.id.to_lowercase().contains(&q_filter)
                    || desc.contains(&q_filter)
            })
            .collect();

        let cat_pills: Vec<AnyElement> = BrowsePluginCategory::ALL
            .into_iter()
            .map(|cat| {
                let on = cat == active_cat;
                div()
                    .id(SharedString::from(format!("browse-cat-{cat:?}")))
                    .h(px(28.))
                    .px(px(11.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(if on {
                        theme::alpha(theme::accent(), 0.48)
                    } else {
                        theme::rule()
                    })
                    .bg(if on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(if on {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.overview.category = cat;
                        cx.notify();
                    }))
                    .child(cat.label())
                    .into_any_element()
            })
            .collect();

        let show_name_filter = all_plugins.len() >= 4 || !q_filter.is_empty();
        let filter_input = self.overview.plugin_filter_input.clone();

        let header_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .children(cat_pills),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .when(show_name_filter, |right| {
                        right.child(
                            div()
                                .w(px(190.))
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(px(CONTROL_RADIUS))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::wash())
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    Icon::new(IconName::Search)
                                        .size(px(12.5))
                                        .text_color(theme::ink_3()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.))
                                        .child(Input::new(&filter_input).appearance(false)),
                                ),
                        )
                    })
                    .child(
                        Button::new(
                            "browse-open-plugin-mgr",
                            tr!("管理插件", "管理外掛", "Manage plugins"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(PlacesEvent::OpenPluginsForPlaces { add_account: false });
                        })),
                    ),
            );

        // 3. 响应式平铺卡片网格（1 / 2 / 3 列等宽对齐）
        let usable_w = (viewport_width - pad_x * 2.).min(BROWSE_MAX_WIDTH);
        let cols: usize = if usable_w >= 880. {
            3
        } else if usable_w >= 560. {
            2
        } else {
            1
        };

        let grid_el: AnyElement = if filtered_plugins.is_empty() {
            div()
                .p(px(32.))
                .rounded(px(CONTAINER_RADIUS))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::wash())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "没有匹配当前筛选条件的插件",
                    "沒有符合目前篩選條件的外掛",
                    "No plugins match the current filter"
                ))
                .into_any_element()
        } else {
            let mut grid_rows: Vec<AnyElement> = Vec::new();
            for chunk in filtered_plugins.chunks(cols) {
                let mut row_cells: Vec<AnyElement> = Vec::with_capacity(cols);
                for info in chunk {
                    row_cells.push(self.render_plugin_tile(info, cx));
                }
                while row_cells.len() < cols {
                    row_cells.push(div().flex_1().min_w_0().into_any_element());
                }
                grid_rows.push(
                    div()
                        .flex()
                        .items_stretch()
                        .gap(px(12.))
                        .children(row_cells)
                        .into_any_element(),
                );
            }
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .children(grid_rows)
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .children(pinned_section)
            .child(header_row)
            .child(grid_el)
    }

    fn render_plugin_tile(&self, info: &PluginInfo, cx: &Context<Self>) -> AnyElement {
        let pid = info.id.clone();
        let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();
        let desc = info
            .description_i18n
            .get(i18n::current().tag())
            .or(info.description.as_deref())
            .unwrap_or("");

        let active_acc_count = info
            .accounts
            .iter()
            .filter(|a| a.state == PluginAccountState::Active)
            .count();
        let expired_count = info.accounts.len().saturating_sub(active_acc_count);
        let requires_acc = info.provides.as_ref().is_some_and(|prov| {
            let storage_anon_ok = prov.storage.as_ref().is_some_and(|s| !s.accounts);
            let generic_anon_ok = prov
                .generic
                .as_ref()
                .is_some_and(|g| g.search.is_some() || g.lists.iter().any(|l| !l.requires_account));
            !storage_anon_ok && !generic_anon_ok
        });

        let (status_text, status_accent, status_warn) = if active_acc_count > 1 {
            (
                tr_format!(
                    "{active_acc_count} 个账号",
                    "{active_acc_count} 個帳號",
                    "{active_acc_count} accounts"
                ),
                true,
                false,
            )
        } else if active_acc_count == 1 {
            let label = info
                .accounts
                .iter()
                .find(|a| a.state == PluginAccountState::Active)
                .and_then(|a| a.handle.clone().or_else(|| Some(a.name.clone())))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| tr!("已登录", "已登入", "Signed in").to_owned());
            (label, true, false)
        } else if expired_count > 0 {
            (
                tr!("账号已过期", "帳號已過期", "Expired").to_owned(),
                false,
                true,
            )
        } else if requires_acc {
            (
                tr!("点击连接", "按一下連接", "Connect").to_owned(),
                false,
                false,
            )
        } else {
            (
                tr!("免登录可用", "免登入可用", "Ready").to_owned(),
                false,
                false,
            )
        };

        let role_tag = match info.provides.as_ref() {
            Some(p) if p.storage.is_some() => tr!("存储目录", "儲存目錄", "Storage"),
            Some(p)
                if p.generic
                    .as_ref()
                    .is_some_and(|g| !g.lists.is_empty() && g.search.is_some()) =>
            {
                tr!("列表与搜索", "清單與搜尋", "Lists & search")
            }
            Some(p) if p.generic.as_ref().is_some_and(|g| g.search.is_some()) => {
                tr!("在线搜索", "線上搜尋", "Search")
            }
            _ => tr!("通用列表", "通用清單", "Lists"),
        };

        div()
            .id(SharedString::from(format!(
                "browse-plugin-tile-{}",
                info.id
            )))
            .flex_1()
            .min_w_0()
            .p(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::wash())
            .hover(|s| {
                s.bg(theme::hover())
                    .border_color(theme::alpha(theme::accent(), 0.48))
            })
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(12.))
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.enter_plugin_page(pid.clone(), None, false, window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(render_glyph(&pname))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme::ink())
                                            .child(pname),
                                    ),
                            )
                            .child(
                                div()
                                    .max_w(px(110.))
                                    .truncate()
                                    .px(px(8.))
                                    .py(px(2.5))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(if status_warn {
                                        theme::alpha(theme::warn(), 0.45)
                                    } else if status_accent {
                                        theme::alpha(theme::accent(), 0.42)
                                    } else {
                                        theme::rule()
                                    })
                                    .bg(if status_warn {
                                        theme::alpha(theme::warn(), 0.11)
                                    } else if status_accent {
                                        theme::alpha(theme::accent(), 0.12)
                                    } else {
                                        theme::wash()
                                    })
                                    .text_size(px(11.))
                                    .text_color(if status_warn {
                                        theme::warn()
                                    } else if status_accent {
                                        theme::accent()
                                    } else {
                                        theme::ink_2()
                                    })
                                    .child(status_text),
                            ),
                    )
                    .when(!desc.is_empty(), |col| {
                        col.child(
                            div()
                                .line_clamp(2)
                                .text_size(px(12.5))
                                .line_height(px(18.5))
                                .text_color(theme::ink_2())
                                .child(desc.to_owned()),
                        )
                    }),
            )
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.5))
                    .child(div().text_color(theme::ink_3()).child(role_tag))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::accent())
                            .child(if requires_acc && active_acc_count == 0 {
                                tr!("连接 →", "連接 →", "Connect →")
                            } else {
                                tr!("打开 →", "開啟 →", "Open →")
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_pinned_quick_pill(
        &self,
        pin: &PinnedPlace,
        show_plugin_sub: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let pin_clone = pin.clone();
        let pin_id = pin.id;
        let pname = self.plugin_display_name(&pin.plugin_id);

        div()
            .id(SharedString::from(format!("browse-pin-pill-{pin_id}")))
            .group("pin-pill")
            .h(px(36.))
            .pl(px(10.))
            .pr(px(8.))
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::wash())
            .hover(|s| {
                s.bg(theme::hover())
                    .border_color(theme::alpha(theme::accent(), 0.45))
            })
            .flex()
            .items_center()
            .gap(px(8.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_pinned_place(&pin_clone, window, cx);
            }))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::accent())
                    .child("★"),
            )
            .child(
                div()
                    .max_w(px(180.))
                    .truncate()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .child(pin.title.clone()),
            )
            .when(show_plugin_sub, |pill| {
                pill.child(
                    div()
                        .max_w(px(100.))
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(pname),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("browse-unpin-pill-{pin_id}")))
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .hover(|s| s.bg(theme::wash()).text_color(theme::warn()))
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.unpin_by_id(pin_id, cx);
                    }))
                    .child("×"),
            )
            .into_any_element()
    }

    // =========================================================================
    // 内层：单插件专属页面（点击某个插件后进入）
    // =========================================================================

    fn render_plugin_exclusive_page(
        &mut self,
        plugin_id: &str,
        single: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let all_plugins = self.active_browse_plugins(cx);
        let plugin_info = all_plugins.iter().find(|p| p.id == plugin_id).cloned();
        let pname = plugin_info
            .as_ref()
            .map(|p| i18n::plugin(&p.name, &p.name_i18n).to_owned())
            .unwrap_or_else(|| self.plugin_display_name(plugin_id));

        let supports_login = plugin_info
            .as_ref()
            .is_some_and(|p| p.ops.contains(&Op::Login));
        let has_web_hosts = plugin_info
            .as_ref()
            .is_some_and(|p| !super::plugin_web_hosts(&p.hosts).is_empty());
        let has_browser_cookies = plugin_info.as_ref().is_some_and(|p| p.has_browser_cookies);
        let browser_cookie_source = plugin_info
            .as_ref()
            .and_then(|p| p.browser_cookie_source.as_deref());
        let has_settings = plugin_info.as_ref().is_some_and(|p| !p.settings.is_empty());
        let has_search = plugin_info
            .as_ref()
            .and_then(|p| p.provides.as_ref())
            .and_then(|pr| pr.generic.as_ref())
            .is_some_and(|g| g.search.is_some());

        let accounts = plugin_info
            .as_ref()
            .map(|p| p.accounts.clone())
            .unwrap_or_default();
        let current_acc_id = self
            .active_accounts
            .get(plugin_id)
            .filter(|aid| accounts.iter().any(|a| &a.account_id == *aid))
            .cloned()
            .or_else(|| self.default_active_account_for(plugin_id, cx))
            .or_else(|| accounts.first().map(|a| a.account_id.clone()));
        let current_acc = current_acc_id
            .as_ref()
            .and_then(|aid| accounts.iter().find(|a| &a.account_id == aid));

        let pad_x = if single { 16. } else { 22. };

        // 多根目录 storage 插件：按 (plugin_id, account_id) 严格匹配，自动展开 276px 自适应中栏
        let rail_snapshot = (!single && self.inline_login.is_none())
            .then(|| {
                self.storage_rail
                    .as_ref()
                    .filter(|r| r.plugin_id == plugin_id && r.account_id == current_acc_id)
                    .cloned()
            })
            .flatten();

        let account_dropdown = self.account_menu_open.then(|| {
            self.render_plugin_account_dropdown(
                PluginAccountDropdownCtx {
                    plugin_id,
                    supports_login,
                    has_web_hosts,
                    has_browser_cookies,
                    browser_cookie_source,
                    has_settings,
                    accounts: &accounts,
                    current_acc_id: current_acc_id.as_deref(),
                },
                pad_x,
                rail_snapshot.is_some().then_some(14.),
                cx,
            )
        });

        // 若正在原地登录 / 连接服务器，居中展示内嵌表单卡片
        if let Some(login_card) = self.render_inline_login_card(plugin_id, cx) {
            let header_bar = self.render_plugin_page_header(
                PluginHeaderCtx {
                    plugin_id,
                    pname: &pname,
                    supports_login,
                    has_web_hosts,
                    has_browser_cookies,
                    browser_cookie_source,
                    has_settings,
                    has_search: false,
                    accounts: &accounts,
                    current_acc,
                },
                cx,
            );
            return div()
                .relative()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .px(px(pad_x))
                .pt(px(12.))
                .pb(px(18.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(header_bar)
                .when_some(self.inline_login_error.clone(), |col, err| {
                    col.child(widgets::error_text(err))
                })
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .child(login_card)
                        .overflow_y_scrollbar()
                        .id("browse-inline-login-scroll"),
                )
                .children(account_dropdown);
        }

        if let Some(rail) = rail_snapshot {
            let middle_col = self.render_storage_middle_column(
                &rail,
                &pname,
                &accounts,
                current_acc,
                has_settings,
                cx,
            );
            let body_area = if let Some(ds_snapshot) = self.stage_dataset.clone() {
                self.render_plugin_dataset_stage(&ds_snapshot, single, done_names, cx)
            } else {
                self.render_plugin_idle_welcome(
                    plugin_id,
                    &pname,
                    has_search,
                    supports_login && !has_browser_cookies && accounts.is_empty(),
                    has_web_hosts,
                    cx,
                )
            };

            return div()
                .relative()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .child(middle_col)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .px(px(pad_x))
                        .pt(px(12.))
                        .pb(px(14.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .when_some(self.inline_login_error.clone(), |col, err| {
                            col.child(widgets::error_text(err))
                        })
                        .child(body_area),
                )
                .children(account_dropdown);
        }

        // generic / 单根 storage 插件：中栏自动收起，单行 52px 通透顶栏（标题 + 页内搜索框 + 账号 + 设置）
        let header_bar = self.render_plugin_page_header(
            PluginHeaderCtx {
                plugin_id,
                pname: &pname,
                supports_login,
                has_web_hosts,
                has_browser_cookies,
                browser_cookie_source,
                has_settings,
                has_search,
                accounts: &accounts,
                current_acc,
            },
            cx,
        );

        let shortcuts_bar = self.render_plugin_shortcuts_bar(
            plugin_id,
            plugin_info.as_ref(),
            current_acc_id.as_deref(),
            cx,
        );

        let body_area = if let Some(ds_snapshot) = self.stage_dataset.clone() {
            self.render_plugin_dataset_stage(&ds_snapshot, single, done_names, cx)
        } else {
            self.render_plugin_idle_welcome(
                plugin_id,
                &pname,
                has_search,
                supports_login && !has_browser_cookies && accounts.is_empty(),
                has_web_hosts,
                cx,
            )
        };

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(pad_x))
            .pt(px(12.))
            .pb(px(14.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(header_bar)
            .when_some(self.inline_login_error.clone(), |col, err| {
                col.child(widgets::error_text(err))
            })
            .children(shortcuts_bar)
            .child(body_area)
            .children(account_dropdown)
    }

    /// 方向 A 自适应中栏（仅多根目录 `storage` 插件出现）：顶部插件名 + 账号胶囊 + Folder 文件夹页签 + 带圆形头像的频道/挂载点列表。
    fn render_storage_middle_column(
        &mut self,
        rail: &StorageRailState,
        pname: &str,
        accounts: &[solen_app::PluginAccountInfo],
        current_acc: Option<&solen_app::PluginAccountInfo>,
        has_settings: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let account_open = self.account_menu_open;
        let pid_settings = rail.plugin_id.clone();

        let folders: Vec<&solen_app::plugin::StorageRoot> = rail
            .roots
            .iter()
            .filter(|r| r.kind == StorageRootKind::Folder)
            .collect();
        let non_folders: Vec<&solen_app::plugin::StorageRoot> = rail
            .roots
            .iter()
            .filter(|r| r.kind != StorageRootKind::Folder)
            .collect();

        let folder_tabs = (!folders.is_empty()).then(|| {
            let all_active = rail.active_folder_id.is_none();
            let mut tabs: Vec<AnyElement> = Vec::with_capacity(folders.len() + 1);
            tabs.push(
                div()
                    .id("storage-rail-folder-all")
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .bg(if all_active {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                    .text_size(px(12.))
                    .font_weight(if all_active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if all_active {
                        theme::ink()
                    } else {
                        theme::ink_3()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_storage_rail_folder(None, window, cx);
                    }))
                    .child(tr!("全部", "全部", "All"))
                    .into_any_element(),
            );
            for (idx, folder) in folders.iter().enumerate() {
                let fid = folder.id.clone();
                let active = rail.active_folder_id.as_deref() == Some(folder.id.as_str());
                tabs.push(
                    div()
                        .id(SharedString::from(format!("storage-rail-folder-{idx}")))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .bg(if active {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                        .text_size(px(12.))
                        .font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if active { theme::ink() } else { theme::ink_3() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_storage_rail_folder(Some(fid.clone()), window, cx);
                        }))
                        .child(folder.name.clone())
                        .into_any_element(),
                );
            }
            div().flex().flex_wrap().gap(px(4.)).children(tabs)
        });

        let filter_q = self.storage_rail_filter_query.trim().to_ascii_lowercase();
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(active_fid) = &rail.active_folder_id {
            if rail.folder_loading {
                rows.push(
                    div()
                        .py(px(24.))
                        .text_center()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(tr!("正在加载…", "正在載入…", "Loading…"))
                        .into_any_element(),
                );
            } else if let Some(entries) = &rail.folder_entries {
                for (idx, entry) in entries.iter().enumerate() {
                    if !filter_q.is_empty() && !entry.name.to_ascii_lowercase().contains(&filter_q)
                    {
                        continue;
                    }
                    let key = format!("entry:{active_fid}:{}", entry.path);
                    let active = rail.active_item_key.as_deref() == Some(key.as_str());
                    let avatar_img = entry.thumb.as_deref().and_then(|url| {
                        self.images.get_or_queue_for_plugin(
                            Some(&rail.plugin_id),
                            rail.account_id.as_deref(),
                            url,
                        )
                    });
                    let fid_clone = active_fid.clone();
                    let entry_clone = entry.clone();
                    rows.push(
                        div()
                            .id(SharedString::from(format!("rail-entry-{idx}")))
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(9.))
                            .border_1()
                            .border_color(if active {
                                theme::alpha(theme::accent(), 0.30)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .bg(if active {
                                theme::alpha(theme::accent(), 0.13)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_storage_rail_folder_entry(
                                    fid_clone.clone(),
                                    entry_clone.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child(render_circle_avatar(
                                avatar_img,
                                &entry.path,
                                &entry.name,
                                34.,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(theme::ink())
                                    .child(entry.name.clone()),
                            )
                            .into_any_element(),
                    );
                }
            }
        } else {
            let list_roots: Vec<&solen_app::plugin::StorageRoot> = if non_folders.is_empty() {
                rail.roots.iter().collect()
            } else {
                non_folders
            };
            for (idx, root) in list_roots.into_iter().enumerate() {
                if !filter_q.is_empty() && !root.name.to_ascii_lowercase().contains(&filter_q) {
                    continue;
                }
                let key = format!("root:{}", root.id);
                let active = rail.active_item_key.as_deref() == Some(key.as_str());
                let avatar_img = root.thumb.as_deref().and_then(|url| {
                    self.images.get_or_queue_for_plugin(
                        Some(&rail.plugin_id),
                        rail.account_id.as_deref(),
                        url,
                    )
                });
                let root_clone = root.clone();
                let kind_label = match root.kind {
                    StorageRootKind::Folder => tr!("目录", "目錄", "Folder"),
                    StorageRootKind::Chat => tr!("频道/对话", "頻道/對話", "Channel"),
                    StorageRootKind::Group => tr!("群组", "群組", "Group"),
                    StorageRootKind::Topic => tr!("话题", "話題", "Topic"),
                };
                rows.push(
                    div()
                        .id(SharedString::from(format!("rail-root-{idx}")))
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(if active {
                            theme::alpha(theme::accent(), 0.30)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .bg(if active {
                            theme::alpha(theme::accent(), 0.13)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_storage_rail_root(root_clone.clone(), window, cx);
                        }))
                        .child(render_circle_avatar(avatar_img, &root.id, &root.name, 34.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(theme::ink())
                                        .child(root.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::ink_3())
                                        .child(kind_label),
                                ),
                        )
                        .into_any_element(),
                );
            }
        }

        let filter_input = self.storage_rail_filter_input.clone();
        let acc_label = current_acc
            .and_then(|a| a.handle.clone().or_else(|| Some(a.name.clone())))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| tr!("账号", "帳號", "Account").to_owned());

        div()
            .w(px(276.))
            .flex_none()
            .border_r_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::bg(), 0.42))
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .px(px(14.))
                    .pt(px(14.))
                    .pb(px(10.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(pname.to_owned()),
                            )
                            .when(!accounts.is_empty(), |head| {
                                head.child(
                                    div()
                                        .id("rail-account-trigger")
                                        .occlude()
                                        .px(px(8.))
                                        .py(px(3.))
                                        .rounded(px(999.))
                                        .border_1()
                                        .border_color(if account_open {
                                            theme::alpha(theme::accent(), 0.55)
                                        } else {
                                            theme::rule()
                                        })
                                        .bg(theme::wash())
                                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_2())
                                        .cursor_pointer()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.plugin_switcher_open = false;
                                            let opening = !this.account_menu_open;
                                            if opening {
                                                this.refresh_local_browsers(cx);
                                            }
                                            this.account_menu_open = opening;
                                            cx.notify();
                                        }))
                                        .child(format!("{acc_label} ▾")),
                                )
                            })
                            .when(has_settings && accounts.is_empty(), |head| {
                                head.child(
                                    Button::new(
                                        "rail-open-settings",
                                        tr!("设置", "設定", "Settings"),
                                        Kind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |_, _, _, cx| {
                                            cx.emit(PlacesEvent::OpenPluginDetail {
                                                plugin_id: pid_settings.clone(),
                                            });
                                        },
                                    )),
                                )
                            }),
                    )
                    .child(
                        div()
                            .h(px(30.))
                            .px(px(9.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::sunken())
                            .flex()
                            .items_center()
                            .gap(px(6.))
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
                                    .child(Input::new(&filter_input).appearance(false)),
                            ),
                    )
                    .children(folder_tabs),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when(rows.is_empty(), |col| {
                        col.child(
                            div()
                                .py(px(24.))
                                .text_center()
                                .text_size(px(12.5))
                                .text_color(theme::ink_3())
                                .child(tr!("无匹配项", "無符合項目", "No matching items")),
                        )
                    })
                    .children(rows)
                    .overflow_y_scrollbar()
                    .id("storage-middle-col-scroll"),
            )
    }

    fn render_plugin_page_header(&self, ctx: PluginHeaderCtx<'_>, cx: &Context<Self>) -> Div {
        let account_open = self.account_menu_open;
        let pid_login = ctx.plugin_id.to_owned();
        let pid_settings = ctx.plugin_id.to_owned();
        let cookie_loading = self.browser_cookie_loading.as_deref() == Some(ctx.plugin_id);

        let browser_source_label = match ctx.browser_cookie_source {
            Some("extension") => tr!("浏览器扩展", "瀏覽器擴充", "Extension").to_owned(),
            Some(other) if !other.trim().is_empty() => other.to_owned(),
            _ => tr!("已连浏览器", "已連瀏覽器", "Browser").to_owned(),
        };

        let right_controls = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .when(!ctx.accounts.is_empty(), |row| {
                let acc_label = ctx
                    .current_acc
                    .and_then(|a| a.handle.clone().or_else(|| Some(a.name.clone())))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| tr!("已登录账号", "已登入帳號", "Account").to_owned());
                let is_expired = ctx
                    .current_acc
                    .is_some_and(|a| a.state == PluginAccountState::Expired);
                row.child(
                    div()
                        .id("plugin-page-account-trigger")
                        .occlude()
                        .h(px(32.))
                        .px(px(11.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(if is_expired {
                            theme::alpha(theme::warn(), 0.5)
                        } else if account_open {
                            theme::alpha(theme::accent(), 0.55)
                        } else {
                            theme::outline()
                        })
                        .bg(if account_open {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()))
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_expired {
                            theme::warn()
                        } else {
                            theme::ink()
                        })
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.plugin_switcher_open = false;
                            let opening = !this.account_menu_open;
                            if opening {
                                this.refresh_local_browsers(cx);
                            }
                            this.account_menu_open = opening;
                            cx.notify();
                        }))
                        .child(widgets::dot(
                            if is_expired {
                                theme::warn()
                            } else {
                                theme::accent()
                            },
                            6.,
                        ))
                        .child(div().max_w(px(160.)).truncate().child(acc_label))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child(if account_open { "▴" } else { "▾" }),
                        ),
                )
            })
            .when(
                ctx.accounts.is_empty() && ctx.has_web_hosts && self.inline_login.is_none(),
                |row| {
                    let linked = ctx.has_browser_cookies;
                    let trigger_label = if cookie_loading {
                        tr!("正在读取…", "正在讀取…", "Reading…").to_owned()
                    } else if linked {
                        browser_source_label.clone()
                    } else {
                        tr!("登录", "登入", "Sign in").to_owned()
                    };
                    row.child(
                        div()
                            .id("plugin-page-auth-trigger")
                            .occlude()
                            .h(px(30.))
                            .px(px(11.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(if account_open || linked {
                                theme::alpha(theme::accent(), 0.5)
                            } else {
                                theme::outline()
                            })
                            .bg(if account_open || linked {
                                theme::alpha(theme::accent(), 0.13)
                            } else {
                                theme::wash()
                            })
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.plugin_switcher_open = false;
                                let opening = !this.account_menu_open;
                                if opening {
                                    this.refresh_local_browsers(cx);
                                }
                                this.account_menu_open = opening;
                                cx.notify();
                            }))
                            .when(linked && !cookie_loading, |el| {
                                el.child(widgets::dot(theme::accent(), 5.5))
                            })
                            .child(div().max_w(px(140.)).truncate().child(trigger_label))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(if account_open { "▴" } else { "▾" }),
                            ),
                    )
                },
            )
            .when(
                ctx.accounts.is_empty()
                    && !ctx.has_web_hosts
                    && ctx.supports_login
                    && self.inline_login.is_none(),
                |row| {
                    row.child(
                        Button::new(
                            "plugin-page-inline-login",
                            tr!("登录账号", "登入帳號", "Sign in"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                let req = this.plugin_requires_account_for_browse(&pid_login, cx);
                                this.start_inline_login(pid_login.clone(), !req, window, cx);
                            },
                        )),
                    )
                },
            )
            .when(ctx.has_settings, |row| {
                row.child(
                    Button::new(
                        "plugin-page-open-settings",
                        tr!("插件设置", "外掛設定", "Settings"),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PlacesEvent::OpenPluginDetail {
                            plugin_id: pid_settings.clone(),
                        });
                    })),
                )
            });

        let inline_search = ctx.has_search.then(|| {
            let is_url = super::cmdk::parse_single_http_url(&self.plugin_search_query).is_some();
            let has_text = !self.plugin_search_query.is_empty();
            let input_entity = self.plugin_search_input.clone();
            div()
                .flex_1()
                .min_w(px(180.))
                .max_w(px(520.))
                .h(px(34.))
                .px(px(11.))
                .rounded(px(9.))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::sunken())
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    Icon::new(if is_url {
                        IconName::Link
                    } else {
                        IconName::Search
                    })
                    .size(px(13.5))
                    .text_color(if is_url {
                        theme::accent()
                    } else {
                        theme::ink_3()
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(13.))
                        .map(|el| if is_url { widgets::mono(el) } else { el })
                        .child(Input::new(&input_entity).appearance(false)),
                )
                .when(has_text, |row| {
                    row.child(
                        div()
                            .id("plugin-inline-search-clear")
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(5.))
                            .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                            .text_size(px(12.5))
                            .text_color(theme::ink_3())
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_plugin_search_query(window, cx);
                            }))
                            .child("×"),
                    )
                })
        });

        div()
            .flex_none()
            .pb(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(14.))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .child(render_glyph(ctx.pname))
                    .child(
                        div()
                            .max_w(px(200.))
                            .truncate()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(ctx.pname.to_owned()),
                    ),
            )
            .children(inline_search)
            .when(!ctx.has_search, |row| row.child(div().flex_1()))
            .child(right_controls)
    }

    fn render_plugin_account_dropdown(
        &self,
        ctx: PluginAccountDropdownCtx<'_>,
        pad_x: f32,
        align_left_px: Option<f32>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut rows: Vec<AnyElement> = Vec::new();
        for acc in ctx.accounts {
            let pid = ctx.plugin_id.to_owned();
            let aid = acc.account_id.clone();
            let on = ctx.current_acc_id == Some(acc.account_id.as_str());
            let expired = acc.state == PluginAccountState::Expired;
            let primary = if !acc.name.trim().is_empty() {
                acc.name.clone()
            } else {
                acc.handle.clone().unwrap_or_else(|| acc.account_id.clone())
            };
            let secondary = acc.handle.clone().filter(|h| h != &primary);

            rows.push(
                div()
                    .id(SharedString::from(format!("acct-opt-{aid}")))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(if on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.account_menu_open = false;
                        this.enter_plugin_page(pid.clone(), Some(aid.clone()), false, window, cx);
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(if on {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(theme::ink())
                                    .child(primary),
                            )
                            .when_some(secondary, |c, sub| {
                                c.child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_3())
                                        .child(sub),
                                )
                            }),
                    )
                    .when(expired, |r| {
                        r.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::warn())
                                .child(tr!("已过期", "已過期", "Expired")),
                        )
                    })
                    .into_any_element(),
            );
        }

        if ctx.has_web_hosts {
            if !rows.is_empty() {
                rows.push(
                    div()
                        .my(px(4.))
                        .h(px(1.))
                        .bg(theme::rule())
                        .into_any_element(),
                );
            }
            rows.push(
                div()
                    .px(px(10.))
                    .pt(px(4.))
                    .pb(px(3.))
                    .text_size(px(11.))
                    .text_color(theme::ink_3())
                    .child(if ctx.has_browser_cookies {
                        tr!(
                            "浏览器登录 · 仅驻留内存",
                            "瀏覽器登入 · 僅駐留記憶體",
                            "Browser session · in-memory only"
                        )
                    } else {
                        tr!(
                            "读取浏览器登录（不落盘）",
                            "讀取瀏覽器登入（不寫入磁碟）",
                            "Use browser session (in-memory)"
                        )
                    })
                    .into_any_element(),
            );

            let has_ext = self.tasks.read(cx).service().has_site_cookie_extension();
            if has_ext {
                let pid_ext = ctx.plugin_id.to_owned();
                let ext_active = ctx.browser_cookie_source == Some("extension");
                rows.push(
                    div()
                        .id("acct-opt-browser-ext")
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(CONTROL_RADIUS))
                        .bg(if ext_active {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.sync_plugin_cookies_from_extension(pid_ext.clone(), cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .when(ext_active, |r| r.child(widgets::dot(theme::accent(), 5.5)))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink())
                                        .child(tr!(
                                            "Solen 浏览器扩展",
                                            "Solen 瀏覽器擴充",
                                            "Solen Extension"
                                        )),
                                ),
                        )
                        .child(div().text_size(px(11.)).text_color(theme::accent()).child(
                            if ext_active {
                                tr!("重新同步", "重新同步", "Refresh")
                            } else {
                                tr!("推荐", "推薦", "Recommended")
                            },
                        ))
                        .into_any_element(),
                );
            }

            for profile in &self.local_browsers {
                let pid_local = ctx.plugin_id.to_owned();
                let prof_id = profile.id.clone();
                let prof_label = profile.label.clone();
                let is_active = ctx.browser_cookie_source == Some(profile.label.as_str());
                rows.push(
                    div()
                        .id(SharedString::from(format!("acct-opt-local-{}", profile.id)))
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(CONTROL_RADIUS))
                        .bg(if is_active {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.import_plugin_cookies_from_local_browser(
                                pid_local.clone(),
                                prof_id.clone(),
                                window,
                                cx,
                            );
                        }))
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .when(is_active, |r| r.child(widgets::dot(theme::accent(), 5.5)))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(if is_active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(theme::ink())
                                        .child(prof_label),
                                ),
                        )
                        .when(is_active, |r| {
                            r.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(tr!("刷新", "重新整理", "Refresh")),
                            )
                        })
                        .into_any_element(),
                );
            }

            if !has_ext && self.local_browsers.is_empty() {
                rows.push(
                    div()
                        .px(px(10.))
                        .py(px(6.))
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "未检测到已安装的本机浏览器",
                            "未偵測到已安裝的本機瀏覽器",
                            "No local browsers detected"
                        ))
                        .into_any_element(),
                );
            }

            if ctx.has_browser_cookies {
                let pid_disc = ctx.plugin_id.to_owned();
                rows.push(
                    div()
                        .id("acct-opt-browser-disconnect")
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(CONTROL_RADIUS))
                        .hover(|s| s.bg(theme::wash()))
                        .text_size(px(12.5))
                        .text_color(theme::danger())
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.disconnect_browser_login(pid_disc.clone(), window, cx);
                        }))
                        .child(tr!(
                            "断开浏览器登录",
                            "中斷瀏覽器登入",
                            "Disconnect browser session"
                        ))
                        .into_any_element(),
                );
            }
        }

        if (ctx.supports_login || ctx.has_settings) && !rows.is_empty() {
            rows.push(
                div()
                    .my(px(4.))
                    .h(px(1.))
                    .bg(theme::rule())
                    .into_any_element(),
            );
        }

        if ctx.supports_login {
            let pid_add = ctx.plugin_id.to_owned();
            rows.push(
                div()
                    .id("acct-opt-add-new")
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(CONTROL_RADIUS))
                    .hover(|s| s.bg(theme::wash()))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if ctx.accounts.is_empty() {
                        theme::ink_2()
                    } else {
                        theme::accent()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.account_menu_open = false;
                        let req = this.plugin_requires_account_for_browse(&pid_add, cx);
                        this.start_inline_login(pid_add.clone(), !req, window, cx);
                    }))
                    .child(if ctx.accounts.is_empty() {
                        tr!(
                            "使用账号 / Token 登录…",
                            "使用帳號 / Token 登入…",
                            "Sign in with account / token…"
                        )
                    } else {
                        tr!("+ 添加新账号…", "+ 新增帳號…", "+ Add account…")
                    })
                    .into_any_element(),
            );
        }

        if !ctx.accounts.is_empty() || ctx.has_settings {
            let pid_manage = ctx.plugin_id.to_owned();
            rows.push(
                div()
                    .id("acct-opt-manage-plugin")
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(CONTROL_RADIUS))
                    .hover(|s| s.bg(theme::wash()))
                    .text_size(px(12.5))
                    .text_color(theme::ink_2())
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.account_menu_open = false;
                        cx.emit(PlacesEvent::OpenPluginDetail {
                            plugin_id: pid_manage.clone(),
                        });
                    }))
                    .child(tr!(
                        "管理账号与插件设置…",
                        "管理帳號與外掛設定…",
                        "Manage accounts & settings…"
                    ))
                    .into_any_element(),
            );
        }

        // 滚动组件会把原元素包在相对定位的容器内，绝对坐标必须设置在滚动区外。
        div()
            .id("plugin-page-account-panel")
            .occlude()
            .absolute()
            .top(px(if align_left_px.is_some() { 46. } else { 52. }))
            .map(|el| match align_left_px {
                Some(left) => el.left(px(left)),
                None => el.right(px(pad_x)),
            })
            .w(px(250.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::bg())
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .w_full()
                    .h_auto()
                    .max_h(px(320.))
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(rows)
                    .overflow_y_scrollbar()
                    .id("plugin-page-account-menu"),
            )
            .into_any_element()
    }

    fn render_plugin_shortcuts_bar(
        &self,
        plugin_id: &str,
        plugin_info: Option<&PluginInfo>,
        current_acc_id: Option<&str>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let mut items: Vec<AnyElement> = Vec::new();

        // 1. 若已登录（或免登录公开列表），渲染插件声明的 generic.lists 页签胶囊（如「我的星标」「我的仓库」）
        if let Some(info) = plugin_info
            && let Some(generic) = info.provides.as_ref().and_then(|p| p.generic.as_ref())
        {
            let has_active_acc = info.has_browser_cookies
                || current_acc_id.is_some_and(|aid| {
                    info.accounts
                        .iter()
                        .any(|a| a.account_id == aid && a.state == PluginAccountState::Active)
                });
            let visible_lists: Vec<PlaceAccountListEntry> = generic
                .lists
                .iter()
                .filter(|l| !l.requires_account || has_active_acc)
                .map(|l| PlaceAccountListEntry {
                    id: l.id.clone(),
                    title: l.title.clone(),
                    title_i18n: l.title_i18n.clone(),
                    requires_account: l.requires_account,
                })
                .collect();

            let active_list_id = self
                .stage_dataset
                .as_ref()
                .and_then(|ds| ds.active_list_id.as_deref());
            let pname = i18n::plugin(&info.name, &info.name_i18n).to_owned();

            for entry in &visible_lists {
                let on = active_list_id == Some(entry.id.as_str());
                let label = i18n::plugin(&entry.title, &entry.title_i18n).to_owned();
                let req = AccountGenericListReq {
                    plugin_id: plugin_id.to_owned(),
                    plugin_name: pname.clone(),
                    account_id: current_acc_id.map(str::to_owned),
                    account_label: None,
                    lists: visible_lists.clone(),
                    list_id: entry.id.clone(),
                };
                items.push(
                    div()
                        .id(SharedString::from(format!("plugin-list-pill-{}", entry.id)))
                        .h(px(30.))
                        .px(px(11.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if on {
                            theme::alpha(theme::accent(), 0.48)
                        } else {
                            theme::rule()
                        })
                        .bg(if on {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(if on {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if on { theme::ink() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_account_generic_list(req.clone(), window, cx);
                        }))
                        .child(label)
                        .into_any_element(),
                );
            }
        }

        // 2. 该插件名下的已收藏目录 / 仓库
        for pin in self
            .sidebar
            .pinned
            .iter()
            .filter(|p| p.plugin_id == plugin_id)
        {
            items.push(self.render_pinned_quick_pill(pin, false, cx));
        }

        // 3. 该插件名下最近打开但尚未收藏的目标
        let pinned_targets: BTreeSet<(&Option<String>, &str)> = self
            .sidebar
            .pinned
            .iter()
            .filter(|p| p.plugin_id == plugin_id)
            .map(|p| (&p.root, p.path_or_target.as_str()))
            .collect();
        for rec in self
            .sidebar
            .recent
            .iter()
            .filter(|r| {
                r.plugin_id == plugin_id
                    && !pinned_targets.contains(&(&r.root, r.path_or_target.as_str()))
            })
            .take(5)
        {
            items.push(self.render_recent_quick_pill(rec, cx));
        }

        (!items.is_empty()).then(|| {
            div()
                .flex_none()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(7.))
                .children(items)
        })
    }

    fn render_recent_quick_pill(&self, rec: &RecentPlace, cx: &Context<Self>) -> AnyElement {
        let rec_clone = rec.clone();
        let rec_id = rec.id;

        div()
            .id(SharedString::from(format!("plugin-recent-pill-{rec_id}")))
            .h(px(30.))
            .pl(px(10.))
            .pr(px(7.))
            .rounded(px(7.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .hover(|s| s.bg(theme::hover()))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_recent_place(&rec_clone, window, cx);
            }))
            .child(
                div()
                    .max_w(px(170.))
                    .truncate()
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .child(rec.title.clone()),
            )
            .child(
                div()
                    .id(SharedString::from(format!("plugin-pin-rec-{rec_id}")))
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .hover(|s| s.bg(theme::wash()).text_color(theme::accent()))
                    .text_size(px(11.))
                    .text_color(theme::ink_3())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.promote_recent_to_pinned(rec_id, cx);
                    }))
                    .child("☆"),
            )
            .into_any_element()
    }

    fn render_plugin_idle_welcome(
        &self,
        plugin_id: &str,
        pname: &str,
        has_search: bool,
        show_login: bool,
        has_web_hosts: bool,
        cx: &Context<Self>,
    ) -> Div {
        let pid_login = plugin_id.to_owned();
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p(px(28.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .child(render_glyph(pname))
            .child(
                div()
                    .text_size(px(15.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(if has_search {
                        tr_format!("搜索或打开 {pname} 内容", "搜尋或開啟 {pname} 內容", "Search or open {pname}")
                    } else {
                        pname.to_owned()
                    }),
            )
            .child(
                div()
                    .max_w(px(400.))
                    .text_center()
                    .text_size(px(13.))
                    .line_height(px(19.5))
                    .text_color(theme::ink_3())
                    .child(if has_search {
                        tr!(
                            "在上方输入框直接输入关键词或粘贴网址即可免登录浏览与下载；登录账号后还可同步个人列表并提升接口配额。",
                            "在上方輸入框直接輸入關鍵字或貼上網址即可免登入瀏覽與下載；登入帳號後還可同步個人清單並提升介面配額。",
                            "Type keywords or paste a URL above to browse and download without signing in. Sign in to access personal lists and higher rate limits."
                        )
                    } else {
                        tr!(
                            "连接账号后即可直接在此浏览目录与批量下载文件。",
                            "連接帳號後即可直接在此瀏覽目錄與批次下載檔案。",
                            "Connect an account to browse folders and batch-download files here."
                        )
                    }),
            )
            .when(show_login, |col| {
                col.child(
                    Button::new(
                        "plugin-idle-login",
                        if has_web_hosts {
                            tr!("登录 ▾", "登入 ▾", "Sign in ▾")
                        } else {
                            tr!("登录账号", "登入帳號", "Sign in")
                        },
                        if has_search {
                            Kind::Secondary
                        } else {
                            Kind::Primary
                        },
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if has_web_hosts {
                            this.plugin_switcher_open = false;
                            this.refresh_local_browsers(cx);
                            this.account_menu_open = true;
                            cx.notify();
                        } else {
                            this.start_inline_login(pid_login.clone(), has_search, window, cx);
                        }
                    })),
                )
            })
    }

    /// 渲染单插件页内已打开的数据视图舞台（面包屑 + 常用收藏标记 + 整体下载 + 数据表 + 结算栏）。
    fn render_plugin_dataset_stage(
        &mut self,
        ds_snapshot: &DatasetState,
        single: bool,
        done_names: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let breadcrumbs = build_breadcrumbs_for(ds_snapshot);
        let existing_pin_id = self.matching_pin_id(ds_snapshot);
        let can_pin = ds_snapshot.pin_descriptor().is_some();
        let bulk_action = ds_snapshot.bulk_download_action();

        let top_bar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(self.render_breadcrumbs_bar(&breadcrumbs, cx))
            .when(can_pin, |row| {
                if let Some(pin_id) = existing_pin_id {
                    row.child(
                        div()
                            .id("places-stage-unpin")
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .hover(|s| s.bg(theme::wash()))
                            .text_size(px(11.5))
                            .text_color(theme::accent())
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.unpin_by_id(pin_id, cx);
                            }))
                            .child(tr!("★ 已加入常用", "★ 已加入常用", "★ Pinned")),
                    )
                } else {
                    row.child(
                        Button::new(
                            "places-stage-pin",
                            tr!("☆ 加入常用", "☆ 加入常用", "☆ Pin"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pin_current_stage(cx);
                        })),
                    )
                }
            })
            .child(div().flex_1())
            .child(
                Button::new(
                    "places-stage-refresh",
                    tr!("刷新", "重新整理", "Refresh"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.reload_dataset(DatasetHost::PlacesStage, window, cx);
                })),
            )
            .when_some(bulk_action, |row, (label, source)| {
                row.child(
                    Button::new("places-stage-bulk-dl", label, Kind::Secondary)
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_bulk_prepare(source.clone(), window, cx);
                        })),
                )
            });

        let filter_input = self.stage_filter_input.clone();
        let surface = self.render_dataset_surface(
            DatasetHost::PlacesStage,
            single,
            &filter_input,
            done_names,
            cx,
        );
        let dock = self.render_places_settlement_dock(cx);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(top_bar)
            .child(surface)
            .children(dock)
    }

    fn render_breadcrumbs_bar(
        &self,
        crumbs: &[(String, Option<BreadcrumbTarget>)],
        cx: &Context<Self>,
    ) -> Div {
        let last_idx = crumbs.len().saturating_sub(1);
        let mut children: Vec<AnyElement> = Vec::new();
        for (idx, (label, target)) in crumbs.iter().enumerate() {
            if idx > 0 {
                children.push(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::alpha(theme::ink(), 0.35))
                        .child("/")
                        .into_any_element(),
                );
            }
            let is_last = idx == last_idx;
            if !is_last && let Some(nav_target) = target.clone() {
                children.push(
                    div()
                        .id(SharedString::from(format!("places-crumb-{idx}")))
                        .max_w(px(180.))
                        .px(px(5.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                        .truncate()
                        .text_size(px(13.5))
                        .text_color(theme::ink_3())
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate_breadcrumb(
                                DatasetHost::PlacesStage,
                                nav_target.clone(),
                                window,
                                cx,
                            );
                        }))
                        .child(label.clone())
                        .into_any_element(),
                );
            } else {
                children.push(
                    div()
                        .max_w(px(260.))
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(if is_last {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_last {
                            theme::ink()
                        } else {
                            theme::ink_3()
                        })
                        .child(label.clone())
                        .into_any_element(),
                );
            }
        }
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .children(children)
    }

    /// 渲染两阶段整体下载统计与确认浮层（由顶层窗口统一挂载，避免嵌套进 `⌘K` 遮罩产生冒泡误关）。
    pub fn render_bulk_download_modal(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let modal = self.bulk_modal.as_ref()?;

        let panel_body: Div = match modal {
            BulkModalState::Preparing { .. } => div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr!(
                            "正在统计可下载文件…",
                            "正在統計可下載檔案…",
                            "Counting downloadable files…"
                        )),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .text_color(theme::ink_2())
                        .child(tr!(
                            "正在按游标遍历子目录与分页条目，确认前不会写入任务列表。",
                            "正在按游標遍歷子目錄與分頁項目，確認前不會寫入任務清單。",
                            "Walking folders and pages by cursor. No tasks are created before confirmation."
                        )),
                )
                .child(
                    div()
                        .pt(px(6.))
                        .flex()
                        .justify_end()
                        .child(
                            Button::new(
                                "bulk-cancel-preparing",
                                tr!("取消", "取消", "Cancel"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_bulk_modal(window, cx);
                            })),
                        ),
                ),
            BulkModalState::Ready { summary, folder } => {
                let count = summary.file_count;
                let size_str = if summary.total_bytes > 0 {
                    if summary.has_unknown_sizes {
                        tr_format!(
                            "约 {}（部分文件未标明大小）",
                            "約 {}（部分檔案未標明大小）",
                            "~{} (some file sizes unknown)",
                            format::bytes(summary.total_bytes)
                        )
                    } else {
                        tr_format!(
                            "约 {}",
                            "約 {}",
                            "~{}",
                            format::bytes(summary.total_bytes)
                        )
                    }
                } else if summary.has_unknown_sizes {
                    tr!("大小待下载时探测", "大小待下載時探測", "Size determined on start")
                        .to_owned()
                } else {
                    "0 B".to_owned()
                };
                let dest = self.effective_dest_display(folder.as_deref(), cx);
                let plan_id = summary.plan_id.clone();
                let src_title = summary.source_title.clone();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(16.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr!("确认整体下载", "確認整體下載", "Confirm bulk download")),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(theme::ink_3())
                                    .child(summary.source_title.clone()),
                            ),
                    )
                    .child(
                        div()
                            .p(px(14.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::wash())
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::accent())
                                    .child(tr_format!(
                                        "共 {count} 个文件 · {size_str}",
                                        "共 {count} 個檔案 · {size_str}",
                                        "{count} files · {size_str}"
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(tr!(
                                        "将按游标分批加入下载队列，并自动保留相对子目录结构。",
                                        "將按游標分批加入下載佇列，並自動保留相對子目錄結構。",
                                        "Enqueued in batches while preserving relative subfolder paths."
                                    )),
                            )
                            .when(summary.truncated_by_limit, |box_el| {
                                box_el.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme::warn())
                                        .child(tr!(
                                            "已达到单次统计上限（5,000 个文件），超出部分可分目录下载。",
                                            "已達到單次統計上限（5,000 個檔案），超出部分可分目錄下載。",
                                            "Reached single-run limit (5,000 files). Download remaining subfolders separately."
                                        )),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .text_size(px(12.5))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme::ink_3())
                                    .child(tr!("保存到", "儲存到", "Save to")),
                            )
                            .child(
                                widgets::mono(
                                    div()
                                        .id("bulk-modal-pick-folder")
                                        .flex_1()
                                        .min_w_0()
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(KEY_RADIUS))
                                        .border_1()
                                        .border_color(theme::outline())
                                        .bg(theme::sunken())
                                        .hover(|s| s.border_color(theme::accent()))
                                        .truncate()
                                        .text_color(theme::ink())
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.pick_bulk_modal_folder(window, cx);
                                        })),
                                )
                                .child(dest),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(6.))
                            .flex()
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                Button::new(
                                    "bulk-modal-cancel",
                                    tr!("取消", "取消", "Cancel"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dismiss_bulk_modal(window, cx);
                                })),
                            )
                            .child(
                                Button::new(
                                    "bulk-modal-confirm",
                                    tr_format!(
                                        "加入队列 · {count} 项",
                                        "加入佇列 · {count} 項",
                                        "Add {count} to queue"
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .disabled(count == 0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_bulk_modal(
                                        plan_id.clone(),
                                        src_title.clone(),
                                        count,
                                        window,
                                        cx,
                                    );
                                })),
                            ),
                    )
            }
            BulkModalState::Confirming {
                source_title,
                file_count,
                ..
            } => div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr_format!(
                            "正在分批加入队列（共 {file_count} 项）…",
                            "正在分批加入佇列（共 {file_count} 項）…",
                            "Adding {file_count} files in batches…"
                        )),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(source_title.clone()),
                )
                .child(
                    div()
                        .pt(px(6.))
                        .flex()
                        .justify_end()
                        .child(
                            Button::new(
                                "bulk-cancel-confirming",
                                tr!("停止后续批次", "停止後續批次", "Stop remaining batches"),
                                Kind::Warn,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_bulk_modal(window, cx);
                            })),
                        ),
                ),
            BulkModalState::Failed { message } => div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::warn())
                        .child(tr!("整体下载未能开始", "整體下載未能開始", "Could not start bulk download")),
                )
                .child(widgets::error_text(message.clone()))
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .justify_end()
                        .child(
                            Button::new(
                                "bulk-close-failed",
                                tr!("关闭", "關閉", "Close"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_bulk_modal(window, cx);
                            })),
                        ),
                ),
        };

        Some(
            div()
                .id("places-bulk-scrim")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(theme::alpha(gpui_kit::black(), 0.56))
                .flex()
                .items_center()
                .justify_center()
                .p(px(20.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("places-bulk-panel")
                        .track_focus(&self.bulk_modal_focus)
                        .w(px(460.))
                        .max_w_full()
                        .p(px(22.))
                        .rounded(px(CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::bg())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(panel_body),
                )
                .into_any_element(),
        )
    }
}

struct PluginHeaderCtx<'a> {
    plugin_id: &'a str,
    pname: &'a str,
    supports_login: bool,
    has_web_hosts: bool,
    has_browser_cookies: bool,
    browser_cookie_source: Option<&'a str>,
    has_settings: bool,
    has_search: bool,
    accounts: &'a [solen_app::PluginAccountInfo],
    current_acc: Option<&'a solen_app::PluginAccountInfo>,
}

struct PluginAccountDropdownCtx<'a> {
    plugin_id: &'a str,
    supports_login: bool,
    has_web_hosts: bool,
    has_browser_cookies: bool,
    browser_cookie_source: Option<&'a str>,
    has_settings: bool,
    accounts: &'a [solen_app::PluginAccountInfo],
    current_acc_id: Option<&'a str>,
}

pub(super) fn build_breadcrumbs_for(ds: &DatasetState) -> Vec<(String, Option<BreadcrumbTarget>)> {
    let mut out: Vec<(String, Option<BreadcrumbTarget>)> = Vec::new();
    match &ds.body {
        DatasetBody::StorageRoots { .. } => {
            let root_title = ds
                .account_label
                .clone()
                .unwrap_or_else(|| ds.plugin_name.clone());
            out.push((root_title, None));
        }
        DatasetBody::StorageFolder {
            root,
            root_name,
            root_kind,
            has_multiple_roots,
            path,
            ..
        } => {
            if *has_multiple_roots {
                let acct_title = ds
                    .account_label
                    .clone()
                    .unwrap_or_else(|| ds.plugin_name.clone());
                out.push((acct_title, Some(BreadcrumbTarget::AccountRoots)));
            }
            let segments: Vec<&str> = path
                .trim_matches('/')
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            if segments.is_empty() {
                out.push((root_name.clone(), None));
            } else {
                out.push((
                    root_name.clone(),
                    Some(BreadcrumbTarget::StoragePath {
                        root: root.clone(),
                        root_name: root_name.clone(),
                        root_kind: *root_kind,
                        path: String::new(),
                    }),
                ));
                let mut acc_path = String::new();
                for (i, seg) in segments.iter().enumerate() {
                    if !acc_path.is_empty() {
                        acc_path.push('/');
                    }
                    acc_path.push_str(seg);
                    let target = (i + 1 < segments.len()).then(|| BreadcrumbTarget::StoragePath {
                        root: root.clone(),
                        root_name: root_name.clone(),
                        root_kind: *root_kind,
                        path: format!("/{acc_path}"),
                    });
                    out.push(((*seg).to_owned(), target));
                }
            }
        }
        DatasetBody::Generic {
            search_origin,
            parent_search,
            history,
            page,
            ..
        } => {
            if search_origin.is_none()
                && let Some((q, filters)) = parent_search
                && !q.trim().is_empty()
            {
                out.push((
                    tr_format!("搜索：{q}", "搜尋：{q}", "Search: {q}"),
                    Some(BreadcrumbTarget::PluginSearch {
                        query: q.clone(),
                        filters: filters.clone(),
                    }),
                ));
            }
            if !page.path.is_empty() {
                let last = page.path.len().saturating_sub(1);
                for (idx, crumb) in page.path.iter().enumerate() {
                    let target = (idx < last).then(|| BreadcrumbTarget::GenericTarget {
                        target: crumb.target.clone(),
                        history_len: 0,
                    });
                    out.push((crumb.label.clone(), target));
                }
            } else {
                for (idx, (lbl, tgt)) in history.iter().enumerate() {
                    out.push((
                        lbl.clone(),
                        Some(BreadcrumbTarget::GenericTarget {
                            target: tgt.clone(),
                            history_len: idx,
                        }),
                    ));
                }
                out.push((page.title.clone(), None));
            }
        }
        DatasetBody::Loading { title } | DatasetBody::Error { title, .. } => {
            out.push((title.clone(), None));
        }
        DatasetBody::DownloadBatch { title, .. } => {
            out.push((title.clone(), None));
        }
    }
    out
}
