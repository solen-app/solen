//! 方向 A · 自适应剧场导轨 + 100% 片源动态分类筛选带 + 严格 `2:3` 响应海报墙 + 页内即时搜索。

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ObjectFit, ParentElement as _, RenderImage, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Window, div, img, linear_color_stop, linear_gradient, px, rgb,
};
use solen_app::{FollowedWork, InstanceContractKind, MergedVideoWork, SourceQueryState};

use super::{
    VideoEvent, VideoFilterMenu, VideoState, WorkDetailTab, localize_category_kind,
    localize_kind_code, unix_now_ms,
};
use crate::format;
use crate::places::PlacesState;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};

const STAGE_PAD_X: f32 = 22.;
const GRID_GAP: f32 = 16.;

/// 传给影视全宽舞台的布局与导航锚点属性。
pub struct VideoStageProps<'a> {
    pub mode_switcher: AnyElement,
    pub viewport_width: f32,
    pub playing_remote_key: Option<&'a str>,
}

struct FilterDropdownModel {
    id_prefix: &'static str,
    options: Vec<(Option<String>, String)>,
    active_val: Option<String>,
}

impl VideoState {
    /// 方向 A 全宽影视舞台：顶部自适应剧场导轨（最左锚定与下载区同坐标的主导航胶囊）+ 动态分类与 100% 全宽内容。
    pub fn render_stage(
        &mut self,
        props: VideoStageProps<'_>,
        open_cmdk: impl Fn(&mut Window, &mut gpui_kit::App) + 'static,
        places: &mut PlacesState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let VideoStageProps {
            mode_switcher,
            viewport_width,
            playing_remote_key,
        } = props;
        let has_dropdown = self.source_dropdown_open || self.open_filter_menu.is_some();
        let top_bar = self.render_theater_bar(mode_switcher, open_cmdk, cx);
        let source_dropdown = self
            .source_dropdown_open
            .then(|| self.render_source_dropdown(cx));
        let filter_dropdown = self
            .open_filter_menu
            .and_then(|menu| self.render_filter_dropdown(menu, cx));

        let body: AnyElement = if self.active_work.is_some() {
            self.render_work_detail_stage(viewport_width, playing_remote_key, places, window, cx)
                .into_any_element()
        } else {
            self.render_catalog_or_empty(viewport_width, places, cx)
                .into_any_element()
        };

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top_bar)
            .child(body)
            .when(has_dropdown, |root| {
                root.child(
                    div()
                        .id("vid-popup-dismiss-backdrop")
                        .occlude()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_popups(cx);
                            }),
                        ),
                )
            })
            .children(source_dropdown)
            .children(filter_dropdown)
    }

    /// 方向 A 自适应剧场导轨：左上与下载左栏顶冠精确同坐标，右侧展开片源下拉 + 页内直搜框 + ⌘K + 片源管理。
    fn render_theater_bar(
        &self,
        mode_switcher: AnyElement,
        open_cmdk: impl Fn(&mut Window, &mut gpui_kit::App) + 'static,
        cx: &Context<Self>,
    ) -> Div {
        let now_ms = unix_now_ms();
        let healthy_count = self
            .video_instances
            .iter()
            .filter(|i| i.enabled && !i.is_adult && !i.is_circuit_open(now_ms))
            .count();
        let has_video_sources = self.has_configured_video_sources(cx);
        let active_source_name = self.source_filter.as_deref().and_then(|id| {
            self.video_instances
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.name.clone())
        });
        let source_btn_label = if !has_video_sources {
            tr!("未配置片源", "未設定片源", "No sources").to_owned()
        } else if let Some(name) = active_source_name {
            name
        } else if healthy_count > 0 {
            tr_format!(
                "全部片源 ({healthy_count})",
                "全部片源 ({healthy_count})",
                "All sources ({healthy_count})"
            )
        } else {
            tr!("全部片源", "全部片源", "All sources").to_owned()
        };
        let source_dot_color = if healthy_count > 0 || has_video_sources {
            rgb(0x4AE3A7).into()
        } else {
            theme::warn()
        };
        let has_query = !self.search_query.is_empty();
        let cmdk_shortcut = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl+K"
        };

        div()
            .flex_none()
            .px(px(STAGE_PAD_X))
            .pt(px(10.))
            .pb(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::bg(), 0.42))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(mode_switcher)
            .child(div().flex_none().w(px(1.)).h(px(18.)).bg(theme::rule()))
            // 片源切换器
            .child(
                div()
                    .id("vid-source-picker-btn")
                    .flex_none()
                    .h(px(34.))
                    .px(px(12.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if self.source_dropdown_open {
                        theme::alpha(theme::accent(), 0.52)
                    } else {
                        theme::outline()
                    })
                    .bg(if self.source_dropdown_open {
                        theme::alpha(theme::accent(), 0.12)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()).border_color(theme::outline()))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_filter_menu = None;
                        this.source_dropdown_open = !this.source_dropdown_open;
                        cx.notify();
                    }))
                    .child(widgets::dot(source_dot_color, 7.))
                    .child(div().max_w(px(164.)).truncate().child(source_btn_label))
                    .child(div().text_size(px(11.)).text_color(theme::ink_3()).child(
                        if self.source_dropdown_open {
                            "▴"
                        } else {
                            "▾"
                        },
                    )),
            )
            // 页内直接可打字、不丢焦点的即时搜索框
            .child(
                div()
                    .flex_1()
                    .min_w(px(180.))
                    .max_w(px(440.))
                    .h(px(34.))
                    .px(px(11.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if has_query {
                        theme::alpha(theme::accent(), 0.5)
                    } else {
                        theme::outline()
                    })
                    .bg(theme::sunken())
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(14.))
                            .text_color(if has_query {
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
                            .child(Input::new(&self.search_input).appearance(false)),
                    )
                    .when(has_query, |box_el| {
                        box_el.child(
                            div()
                                .id("vid-inpage-search-clear")
                                .w(px(19.))
                                .h(px(19.))
                                .rounded_full()
                                .bg(theme::wash())
                                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.))
                                .text_color(theme::ink_2())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_inpage_search(window, cx);
                                }))
                                .child("✕"),
                        )
                    })
                    .when(!has_query, |box_el| {
                        box_el.child(
                            div()
                                .px(px(6.))
                                .py(px(1.5))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(theme::rule())
                                .text_size(px(10.5))
                                .text_color(theme::ink_3())
                                .child(tr!("直搜", "直搜", "Search")),
                        )
                    }),
            )
            .child(div().flex_1())
            // 右侧 ⌘K 全局命令面板触发与片源管理入口
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("vid-open-cmdk-btn")
                            .h(px(34.))
                            .px(px(10.))
                            .rounded(px(10.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .hover(|s| s.bg(theme::hover()).border_color(theme::outline()))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .cursor_pointer()
                            .on_click(move |_, window, cx| {
                                open_cmdk(window, cx);
                            })
                            .child(widgets::kbd(cmdk_shortcut)),
                    )
                    .child(
                        div()
                            .id("vid-open-source-mgr-btn")
                            .h(px(34.))
                            .px(px(13.))
                            .rounded(px(10.))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::wash())
                            .hover(|s| {
                                s.bg(theme::hover())
                                    .border_color(theme::alpha(theme::accent(), 0.48))
                            })
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_instances_modal(InstanceContractKind::Video, true, cx);
                            }))
                            .child(widgets::dot(source_dot_color, 6.5))
                            .child(tr!("片源管理", "片源管理", "Sources")),
                    ),
            )
    }

    fn render_source_dropdown(&self, cx: &Context<Self>) -> AnyElement {
        let now_ms = unix_now_ms();
        let enabled_sources: Vec<_> = self
            .video_instances
            .iter()
            .filter(|i| i.enabled && !i.is_adult)
            .collect();
        let healthy_count = enabled_sources
            .iter()
            .filter(|i| !i.is_circuit_open(now_ms))
            .count();
        let all_on = self.source_filter.is_none();

        let source_items: Vec<AnyElement> = enabled_sources
            .iter()
            .map(|inst| {
                let active = self.source_filter.as_deref() == Some(inst.id.as_str());
                let circuit = inst.is_circuit_open(now_ms);
                let id_click = inst.id.clone();
                let meta = if circuit {
                    tr!("超时已跳过", "逾時已略過", "Timed out").to_owned()
                } else if let Some(ms) = inst.last_latency_ms.filter(|&m| m > 0) {
                    format!("{ms} ms")
                } else {
                    tr!("就绪", "就緒", "Ready").to_owned()
                };
                div()
                    .id(SharedString::from(format!("vid-src-opt-{}", inst.id)))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(9.))
                    .bg(if active {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(!circuit, |el| {
                        el.hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_source(Some(id_click.clone()), cx);
                            }))
                    })
                    .when(circuit, |el| el.opacity(0.55))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(widgets::dot(
                                if circuit {
                                    theme::warn()
                                } else {
                                    rgb(0x4AE3A7).into()
                                },
                                7.,
                            ))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if active { theme::ink() } else { theme::ink_2() })
                                    .child(inst.name.clone()),
                            ),
                    )
                    .child(
                        widgets::mono(div())
                            .flex_none()
                            .text_size(px(11.5))
                            .text_color(if circuit {
                                theme::warn()
                            } else {
                                theme::ink_3()
                            })
                            .child(meta),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("vid-source-dropdown-panel")
            .occlude()
            .absolute()
            .top(px(50.))
            .left(px(STAGE_PAD_X + 228.))
            .w(px(286.))
            .p(px(6.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::alpha(theme::bg(), 0.98))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(3.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("vid-src-opt-all")
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(9.))
                    .bg(if all_on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_source(None, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(if all_on {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if all_on { theme::ink() } else { theme::ink_2() })
                            .child(tr!(
                                "全部片源（跨源聚合）",
                                "全部片源（跨源聚合）",
                                "All sources"
                            )),
                    )
                    .child(
                        widgets::mono(div())
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr_format!(
                                "{healthy_count} 个可用",
                                "{healthy_count} 個可用",
                                "{healthy_count} online"
                            )),
                    ),
            )
            .when(!source_items.is_empty(), |panel| {
                panel
                    .child(div().my(px(4.)).h(px(1.)).bg(theme::rule()))
                    .child(
                        div()
                            .px(px(10.))
                            .py(px(2.))
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "切换至单片源浏览其原生分类目录",
                                "切換至單片源瀏覽其原生分類目錄",
                                "Switch to a single source for its native catalog"
                            )),
                    )
                    .children(source_items)
            })
            .child(div().my(px(4.)).h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .id("vid-src-opt-manage")
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(9.))
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_instances_modal(InstanceContractKind::Video, true, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(12.8))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::accent())
                            .child(tr!(
                                "管理与批量导入片源…",
                                "管理與批次匯入片源…",
                                "Manage & batch import sources…"
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(tr!("测速 / 启停", "測速 / 啟停", "Test / toggle")),
                    ),
            )
            .into_any_element()
    }

    fn render_filter_dropdown(
        &self,
        menu: VideoFilterMenu,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let filters = self.catalog_tree.filters.as_ref()?;
        let FilterDropdownModel {
            id_prefix: title_all,
            options,
            active_val,
        } = match menu {
            VideoFilterMenu::Region => {
                if filters.regions.is_empty() {
                    return None;
                }
                let mut opts = vec![(None, tr!("全部地区", "全部地區", "All regions").to_owned())];
                opts.extend(filters.regions.iter().map(|r| (Some(r.clone()), r.clone())));
                FilterDropdownModel {
                    id_prefix: "region",
                    options: opts,
                    active_val: self.active_region.clone(),
                }
            }
            VideoFilterMenu::Year => {
                if filters.years.is_empty() {
                    return None;
                }
                let mut opts = vec![(None, tr!("全部年份", "全部年份", "All years").to_owned())];
                opts.extend(filters.years.iter().map(|y| (Some(y.clone()), y.clone())));
                FilterDropdownModel {
                    id_prefix: "year",
                    options: opts,
                    active_val: self.active_year.clone(),
                }
            }
            VideoFilterMenu::Sort => {
                if filters.sorts.is_empty() {
                    return None;
                }
                let opts: Vec<(Option<String>, String)> = filters
                    .sorts
                    .iter()
                    .map(|s| (Some(s.id.clone()), s.label.clone()))
                    .collect();
                let current = self
                    .active_sort
                    .clone()
                    .or_else(|| filters.sorts.first().map(|s| s.id.clone()));
                FilterDropdownModel {
                    id_prefix: "sort",
                    options: opts,
                    active_val: current,
                }
            }
        };

        let right_offset = match menu {
            VideoFilterMenu::Sort => STAGE_PAD_X,
            VideoFilterMenu::Year => {
                if filters.sorts.is_empty() {
                    STAGE_PAD_X
                } else {
                    STAGE_PAD_X + 108.
                }
            }
            VideoFilterMenu::Region => {
                let mut off = STAGE_PAD_X;
                if !filters.sorts.is_empty() {
                    off += 108.;
                }
                if !filters.years.is_empty() {
                    off += 108.;
                }
                off
            }
        };

        let rows: Vec<AnyElement> = options
            .into_iter()
            .enumerate()
            .map(|(idx, (val, label))| {
                let on = active_val == val;
                let val_click = val.clone();
                div()
                    .id(SharedString::from(format!("vid-flt-{title_all}-{idx}")))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .bg(if on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .text_size(px(12.5))
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| match menu {
                        VideoFilterMenu::Region => this.set_region_filter(val_click.clone(), cx),
                        VideoFilterMenu::Year => this.set_year_filter(val_click.clone(), cx),
                        VideoFilterMenu::Sort => this.set_sort_filter(val_click.clone(), cx),
                    }))
                    .child(label)
                    .into_any_element()
            })
            .collect();

        Some(
            div()
                .id("vid-filter-dropdown-panel")
                .occlude()
                .absolute()
                .top(px(104.))
                .right(px(right_offset))
                .w(px(164.))
                .max_h(px(300.))
                .p(px(5.))
                .rounded(px(CONTROL_RADIUS + 4.))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::alpha(theme::bg(), 0.98))
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(2.))
                .overflow_y_scrollbar()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_catalog_or_empty(
        &mut self,
        viewport_width: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let has_query = !self.search_query.trim().is_empty();
        let has_video = self.has_configured_video_sources(cx);
        let has_torrent = self.has_configured_torrent_sources(cx);

        // 即使暂未配置在线影视源，只要已配置磁力源并在顶部输入搜索词，照常展示磁力检索结果（绝不死锁！）
        if !has_video && !(has_query && has_torrent) {
            return self.render_pure_empty_stage(cx);
        }

        let filter_deck = (has_video && !has_query).then(|| self.render_filter_deck(cx));

        let main_body = if has_query {
            self.render_inpage_search_results(viewport_width, places, cx)
        } else if self.active_primary_id == "follow" {
            self.render_followed_works_stage(viewport_width, places, cx)
        } else {
            self.render_poster_wall_body(viewport_width, places, cx)
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .children(filter_deck)
            .child(
                div()
                    .id("vid-catalog-scroll")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px(px(STAGE_PAD_X))
                    .pt(px(16.))
                    .pb(px(28.))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(main_body),
            )
    }

    /// 100% 片源动态驱动的一二级分类条与服务端筛选器行（无子类自动 0 高度收起；源不支持筛选时右侧下拉完全隐藏）。
    fn render_filter_deck(&self, cx: &Context<Self>) -> Div {
        let primaries = &self.catalog_tree.primaries;
        let is_single_source = self.catalog_tree.single_source_name.is_some();

        let mut primary_tabs: Vec<AnyElement> = Vec::with_capacity(primaries.len() + 2);
        if primaries.is_empty() {
            // 尚未返回分类元数据时仅展示「全部」占位，绝不编造静态假分类
            primary_tabs.push(self.render_primary_tab(
                "all".to_owned(),
                tr!("全部", "全部", "All").to_owned(),
                self.active_primary_id == "all",
                cx,
            ));
        } else {
            for node in primaries {
                let label = if node.id == "all" {
                    tr!("全部", "全部", "All").to_owned()
                } else if !is_single_source && let Some(k) = node.kind {
                    localize_category_kind(k).to_owned()
                } else {
                    node.label.clone()
                };
                primary_tabs.push(self.render_primary_tab(
                    node.id.clone(),
                    label,
                    self.active_primary_id == node.id,
                    cx,
                ));
            }
        }

        // 末尾附本机持久化的「★ 追更」
        let follow_active = self.active_primary_id == "follow";
        let follow_count = self.followed_works.len();
        primary_tabs.push(
            div()
                .id("vid-pcat-follow")
                .h(px(32.))
                .px(px(13.))
                .rounded(px(9.))
                .border_1()
                .border_color(if follow_active {
                    theme::alpha(theme::accent(), 0.45)
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if follow_active {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(13.5))
                .font_weight(if follow_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if follow_active {
                    theme::ink()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.select_primary_category("follow".to_owned(), cx);
                }))
                .child(tr!("★ 追更", "★ 追更", "★ Following"))
                .when(follow_count > 0, |btn| {
                    btn.child(
                        widgets::mono(div())
                            .px(px(5.5))
                            .h(px(17.))
                            .rounded_full()
                            .bg(theme::alpha(theme::accent(), 0.16))
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .text_color(theme::accent())
                            .child(follow_count.to_string()),
                    )
                })
                .into_any_element(),
        );

        // 右侧地区 / 年份 / 排序下拉触发器：严格由 `catalog_tree.filters` 动态控制显隐！
        let right_filters = if self.active_primary_id == "follow" {
            Some(
                Button::new(
                    "vid-check-follow-now",
                    tr!("检查追更新集", "檢查追更新集", "Check updates"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.check_follow_updates_now(cx);
                }))
                .into_any_element(),
            )
        } else {
            self.catalog_tree.filters.as_ref().map(|f| {
                let region_label = self
                    .active_region
                    .clone()
                    .unwrap_or_else(|| tr!("全部地区", "全部地區", "All regions").to_owned());
                let year_label = self
                    .active_year
                    .clone()
                    .unwrap_or_else(|| tr!("全部年份", "全部年份", "All years").to_owned());
                let sort_label = self
                    .active_sort
                    .as_deref()
                    .and_then(|sid| {
                        f.sorts
                            .iter()
                            .find(|o| o.id == sid)
                            .map(|o| o.label.clone())
                    })
                    .or_else(|| f.sorts.first().map(|o| o.label.clone()))
                    .unwrap_or_else(|| tr!("最新更新", "最新更新", "Latest").to_owned());

                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(!f.regions.is_empty(), |row| {
                        row.child(self.render_filter_trigger(
                            "vid-flt-btn-region",
                            region_label,
                            self.open_filter_menu == Some(VideoFilterMenu::Region),
                            self.active_region.is_some(),
                            VideoFilterMenu::Region,
                            cx,
                        ))
                    })
                    .when(!f.years.is_empty(), |row| {
                        row.child(self.render_filter_trigger(
                            "vid-flt-btn-year",
                            year_label,
                            self.open_filter_menu == Some(VideoFilterMenu::Year),
                            self.active_year.is_some(),
                            VideoFilterMenu::Year,
                            cx,
                        ))
                    })
                    .when(!f.sorts.is_empty(), |row| {
                        row.child(self.render_filter_trigger(
                            "vid-flt-btn-sort",
                            sort_label,
                            self.open_filter_menu == Some(VideoFilterMenu::Sort),
                            self.active_sort.is_some(),
                            VideoFilterMenu::Sort,
                            cx,
                        ))
                    })
                    .into_any_element()
            })
        };

        // 第二排二级子分类：仅在选中具体一级分类且存在真实子类，或单片源模式下需标识原生目录时显示；
        // 「全部」下恒为 None（0 高度收起，绝不硬塞假专题词）！
        let active_primary = self
            .catalog_tree
            .primaries
            .iter()
            .find(|p| p.id == self.active_primary_id);
        let sub_children = active_primary.map(|p| p.children.as_slice()).unwrap_or(&[]);
        let single_source_badge = self.catalog_tree.single_source_name.as_ref().map(|name| {
            let suffix = if self.catalog_tree.filters.is_none() {
                tr!(
                    "原生分类（仅支持按分类浏览）",
                    "原生分類（僅支援按分類瀏覽）",
                    "Native catalog (category browse)"
                )
            } else {
                tr!("原生分类目录", "原生分類目錄", "Native catalog")
            };
            format!("{name} · {suffix}")
        });

        let show_sub_row = !sub_children.is_empty()
            || (single_source_badge.is_some() && self.active_primary_id != "follow");

        let sub_row = show_sub_row.then(|| {
            let mut pills: Vec<AnyElement> = Vec::new();
            if let Some(badge) = single_source_badge {
                pills.push(
                    div()
                        .h(px(26.))
                        .px(px(10.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme::alpha(theme::accent(), 0.32))
                        .bg(theme::alpha(theme::accent(), 0.08))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(11.8))
                        .text_color(theme::accent())
                        .child(widgets::dot(theme::accent(), 6.))
                        .child(badge)
                        .into_any_element(),
                );
            }
            if !sub_children.is_empty() {
                let all_sub_on = self.active_sub_id.is_none();
                pills.push(
                    div()
                        .id("vid-sub-all")
                        .h(px(26.))
                        .px(px(11.))
                        .rounded_full()
                        .border_1()
                        .border_color(if all_sub_on {
                            theme::alpha(theme::accent(), 0.48)
                        } else {
                            theme::rule()
                        })
                        .bg(if all_sub_on {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(if all_sub_on {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if all_sub_on {
                            theme::accent()
                        } else {
                            theme::ink_2()
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_sub_category(None, cx);
                        }))
                        .child(tr!("全部类型", "全部類型", "All types"))
                        .into_any_element(),
                );

                for (idx, sub) in sub_children.iter().enumerate() {
                    let on = self.active_sub_id.as_deref() == Some(sub.id.as_str());
                    let sid = sub.id.clone();
                    pills.push(
                        div()
                            .id(SharedString::from(format!("vid-sub-{idx}")))
                            .h(px(26.))
                            .px(px(11.))
                            .rounded_full()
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
                                FontWeight::NORMAL
                            })
                            .text_color(if on { theme::accent() } else { theme::ink_2() })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_sub_category(Some(sid.clone()), cx);
                            }))
                            .child(sub.label.clone())
                            .into_any_element(),
                    );
                }
            }
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(7.))
                .children(pills)
        });

        div()
            .flex_none()
            .px(px(STAGE_PAD_X))
            .py(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(9.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(4.))
                            .children(primary_tabs),
                    )
                    .children(right_filters),
            )
            .children(sub_row)
    }

    fn render_primary_tab(
        &self,
        id: String,
        label: String,
        active: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let click_id = id.clone();
        div()
            .id(SharedString::from(format!("vid-pcat-{id}")))
            .h(px(32.))
            .px(px(13.))
            .rounded(px(9.))
            .border_1()
            .border_color(if active {
                theme::outline()
            } else {
                gpui_kit::transparent_black()
            })
            .bg(if active {
                theme::alpha(theme::ink(), 0.08)
            } else {
                gpui_kit::transparent_black()
            })
            .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
            .flex()
            .items_center()
            .text_size(px(13.5))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active { theme::ink() } else { theme::ink_2() })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_primary_category(click_id.clone(), cx);
            }))
            .child(label)
            .into_any_element()
    }

    fn render_filter_trigger(
        &self,
        id: &'static str,
        label: String,
        open: bool,
        active: bool,
        menu: VideoFilterMenu,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .h(px(30.))
            .px(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(if open || active {
                theme::alpha(theme::accent(), 0.48)
            } else {
                theme::rule()
            })
            .bg(if open {
                theme::alpha(theme::accent(), 0.13)
            } else {
                theme::wash()
            })
            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.2))
            .text_color(if active {
                theme::accent()
            } else {
                theme::ink_2()
            })
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.source_dropdown_open = false;
                this.open_filter_menu = if this.open_filter_menu == Some(menu) {
                    None
                } else {
                    Some(menu)
                };
                cx.notify();
            }))
            .child(label)
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(theme::ink_3())
                    .child(if open { "▴" } else { "▾" }),
            )
            .into_any_element()
    }

    /// 0 片源或未装连接器时的纯净引导空态（彻底零工程黑话）。
    fn render_pure_empty_stage(&self, cx: &Context<Self>) -> Div {
        let video_plugins = self.contract_plugins(InstanceContractKind::Video, cx);
        let has_plugin = !video_plugins.is_empty();
        let has_torrent = self.has_configured_torrent_sources(cx);

        let (heading, subtitle) = if has_plugin {
            (
                tr!(
                    "添加你的片源开始浏览",
                    "新增你的片源開始瀏覽",
                    "Add your sources to start"
                ),
                tr!(
                    "Solen 不预设固定站点。粘贴你常用的片源地址即可开启跨源聚合、在线秒播与离线下载。",
                    "Solen 不預設固定站點。貼上你常用的片源位址即可開啟跨源聚合、線上秒播與離線下載。",
                    "Solen ships with zero built-in sites. Paste your preferred catalog URLs to unlock cross-source browsing, instant playback, and downloads."
                ),
            )
        } else {
            (
                tr!(
                    "请先安装影视连接插件",
                    "請先安裝影視連接外掛",
                    "Install a video connector plugin first"
                ),
                tr!(
                    "前往插件市场安装并启用支持视频目录的连接插件后，即可自由导入你的片源地址。",
                    "前往外掛市場安裝並啟用支援視訊目錄的連接外掛後，即可自由匯入你的片源位址。",
                    "Install and enable a video catalog connector from the Plugin Market to start adding your own sources."
                ),
            )
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(28.))
            .py(px(36.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(
                div()
                    .max_w(px(460.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(16.))
                    .child(
                        div()
                            .size(px(64.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::alpha(theme::accent(), 0.42))
                            .bg(theme::alpha(theme::accent(), 0.08))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(22.))
                            .text_color(theme::accent())
                            .child("▶"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_center()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .text_color(theme::ink_3())
                                    .child(subtitle),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .when(has_plugin, |row| {
                                row.child(
                                    Button::new(
                                        "vid-empty-import-btn",
                                        tr!(
                                            "批量导入或添加片源",
                                            "批次匯入或新增片源",
                                            "Import or add sources"
                                        ),
                                        Kind::Primary,
                                    )
                                    .size(Size::Regular)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_instances_modal(
                                            InstanceContractKind::Video,
                                            true,
                                            cx,
                                        );
                                    })),
                                )
                            })
                            .child(
                                Button::new(
                                    "vid-empty-plugins-btn",
                                    tr!("前往插件市场", "前往外掛市場", "Plugin Market"),
                                    if has_plugin {
                                        Kind::Secondary
                                    } else {
                                        Kind::Primary
                                    },
                                )
                                .size(Size::Regular)
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(VideoEvent::OpenPlugins);
                                })),
                            ),
                    )
                    .when(has_torrent, |col| {
                        col.child(
                            div()
                                .mt(px(4.))
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(tr!(
                                    "提示：你已配置磁力源，可直接在上方的搜索框或 ⌘K 中检索磁力资源",
                                    "提示：你已設定磁力源，可直接在上方搜尋框或 ⌘K 中檢索磁力資源",
                                    "Tip: Magnet sources are already configured — search directly in the bar above or via ⌘K."
                                )),
                        )
                    }),
            )
    }

    fn render_inpage_search_results(
        &mut self,
        viewport_width: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let q = self.search_query.trim().to_owned();
        let works = self.search_works.clone();
        let magnets = self.search_magnets.clone();
        let statuses = self.search_statuses.clone();
        let ok_latencies: Vec<u64> = statuses
            .iter()
            .filter_map(|s| match s.state {
                SourceQueryState::Ok { latency_ms, .. } => Some(latency_ms),
                _ => None,
            })
            .collect();
        let timeout_count = statuses
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    SourceQueryState::TimedOut { .. } | SourceQueryState::CircuitOpen { .. }
                )
            })
            .count();
        let status_summary = if self.search_loading {
            tr!(
                "正在跨片源并发检索…",
                "正在跨片源並行檢索…",
                "Searching across sources…"
            )
            .to_owned()
        } else if !ok_latencies.is_empty() {
            let min_ms = ok_latencies.iter().copied().min().unwrap_or(0);
            let max_ms = ok_latencies.iter().copied().max().unwrap_or(0);
            let n = ok_latencies.len();
            let base = if max_ms > 0 && min_ms == max_ms {
                tr_format!(
                    "已并发查询 {n} 个可用片源（{min_ms} ms）",
                    "已並行查詢 {n} 個可用片源（{min_ms} ms）",
                    "Queried {n} source(s) ({min_ms} ms)"
                )
            } else if max_ms > 0 {
                tr_format!(
                    "已并发查询 {n} 个可用片源（{min_ms}–{max_ms} ms）",
                    "已並行查詢 {n} 個可用片源（{min_ms}–{max_ms} ms）",
                    "Queried {n} source(s) ({min_ms}–{max_ms} ms)"
                )
            } else {
                tr_format!(
                    "已并发查询 {n} 个可用片源",
                    "已並行查詢 {n} 個可用片源",
                    "Queried {n} source(s)"
                )
            };
            if timeout_count > 0 {
                format!(
                    "{base} · {}",
                    tr_format!(
                        "{timeout_count} 个慢速源已跳过",
                        "{timeout_count} 個慢速源已略過",
                        "{timeout_count} slow source(s) skipped"
                    )
                )
            } else {
                base
            }
        } else {
            String::new()
        };

        let banner = div()
            .px(px(14.))
            .py(px(10.))
            .rounded(px(CONTROL_RADIUS + 2.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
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
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr_format!(
                                "「{q}」检索到 {} 部作品",
                                "「{q}」檢索到 {} 部作品",
                                "{} result(s) for \"{q}\"",
                                works.len()
                            )),
                    )
                    .when(!status_summary.is_empty(), |row| {
                        row.child(
                            widgets::mono(div())
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(status_summary),
                        )
                    }),
            )
            .child(
                Button::new(
                    "vid-search-back-wall",
                    tr!("返回海报墙", "返回海報牆", "Back to catalog"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.clear_inpage_search(window, cx);
                })),
            );

        let grid_el = if self.search_loading && works.is_empty() && magnets.is_empty() {
            div()
                .py(px(64.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在并发汇总各片源搜索结果…",
                    "正在並行彙整各片源搜尋結果…",
                    "Searching across sources…"
                ))
                .into_any_element()
        } else if works.is_empty() && magnets.is_empty() {
            div()
                .py(px(56.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink_2())
                        .child(tr!(
                            "未找到匹配作品",
                            "找不到相符作品",
                            "No matching works found"
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "可尝试简化片名关键词，或切换到「全部片源」重试",
                            "可嘗試簡化片名關鍵字，或切換至「全部片源」重試",
                            "Try a shorter keyword or switch to All Sources."
                        )),
                )
                .into_any_element()
        } else {
            self.render_responsive_poster_grid(&works, viewport_width, true, places, cx)
                .into_any_element()
        };

        // 若搜索也命中了磁力资源，底部清爽附带磁力结果快达区（解决 0 影视源但有磁力源时不死锁）
        let magnet_block = (!magnets.is_empty()).then(|| {
            let rows: Vec<AnyElement> = magnets
                .iter()
                .take(8)
                .enumerate()
                .map(|(idx, item)| {
                    let dl_item = item.clone();
                    let st_item = item.clone();
                    div()
                        .px(px(14.))
                        .py(px(10.))
                        .rounded(px(CONTROL_RADIUS + 2.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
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
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink())
                                        .child(item.name.clone()),
                                )
                                .child(
                                    widgets::mono(div())
                                        .flex()
                                        .items_center()
                                        .gap(px(10.))
                                        .text_size(px(11.8))
                                        .text_color(theme::ink_3())
                                        .child(format::bytes(item.size))
                                        .child(div().text_color(rgb(0x4AE3A7)).child(tr_format!(
                                            "{} 做种",
                                            "{} 做種",
                                            "{} seeds",
                                            item.seeders
                                        )))
                                        .child(tr_format!(
                                            "{} 个磁力源命中",
                                            "{} 個磁力源命中",
                                            "{} source(s)",
                                            item.hit_sources.len()
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    Button::new(
                                        SharedString::from(format!("vid-qbt-stream-{idx}")),
                                        tr!("▶ 边下边播", "▶ 邊下邊播", "▶ Stream"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.enqueue_magnet_item(st_item.clone(), true, cx);
                                        },
                                    )),
                                )
                                .child(
                                    Button::new(
                                        SharedString::from(format!("vid-qbt-dl-{idx}")),
                                        tr!("↓ 下载", "↓ 下載", "↓ Download"),
                                        Kind::Primary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.enqueue_magnet_item(dl_item.clone(), false, cx);
                                        },
                                    )),
                                ),
                        )
                        .into_any_element()
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .pt(px(8.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink_2())
                        .child(tr_format!(
                            "关联磁力资源 ({})",
                            "關聯磁力資源 ({})",
                            "Matching Magnets ({})",
                            magnets.len()
                        )),
                )
                .children(rows)
        });

        let load_more_bar = self.search_has_more.then(|| {
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme::rule())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    widgets::mono(div())
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(tr_format!(
                            "已加载 {} 部搜索结果",
                            "已載入 {} 部搜尋結果",
                            "Loaded {} results",
                            works.len()
                        )),
                )
                .child(
                    Button::new(
                        "vid-search-load-more",
                        if self.search_loading_more {
                            tr!("正在加载更多…", "正在載入更多…", "Loading more…")
                        } else {
                            tr!("加载更多结果", "載入更多結果", "Load more results")
                        },
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .disabled(self.search_loading_more)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.run_inpage_search(true, cx);
                    })),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(banner)
            .when_some(self.search_error.clone(), |col, err| {
                col.child(widgets::error_text(err).text_size(px(12.5)))
            })
            .when(!works.is_empty() || magnets.is_empty(), |col| {
                col.child(grid_el)
            })
            .children(load_more_bar)
            .children(magnet_block)
    }

    fn render_followed_works_stage(
        &mut self,
        viewport_width: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.followed_works.is_empty() {
            return div()
                .py(px(72.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(15.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(tr!(
                            "尚未加入任何追更作品",
                            "尚未加入任何追更作品",
                            "No followed works yet"
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.8))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "在任意影视详情页点击「☆ 追更」，即可在此统一追踪最新剧集更新",
                            "在任意影視詳情頁點擊「☆ 追更」，即可在此統一追蹤最新劇集更新",
                            "Click \"☆ Follow\" on any title to track new episodes here."
                        )),
                );
        }

        let synthetic: Vec<MergedVideoWork> = self
            .followed_works
            .iter()
            .map(followed_to_merged_work)
            .collect();
        self.render_responsive_poster_grid(&synthetic, viewport_width, false, places, cx)
    }

    fn render_poster_wall_body(
        &mut self,
        viewport_width: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let works = self.wall_works.clone();
        let statuses = self.wall_statuses.clone();
        let slow_names: Vec<String> = statuses
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    SourceQueryState::TimedOut { .. } | SourceQueryState::CircuitOpen { .. }
                )
            })
            .map(|s| s.source_name.clone())
            .collect();

        if self.wall_loading && works.is_empty() {
            return div()
                .py(px(72.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在并发加载片源海报墙…",
                    "正在並行載入片源海報牆…",
                    "Loading poster wall…"
                ));
        }

        if let Some(err) = self.wall_error.clone()
            && works.is_empty()
        {
            return div()
                .py(px(64.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.))
                .child(widgets::error_text(err).text_size(px(13.)))
                .child(
                    Button::new(
                        "vid-wall-retry",
                        tr!("重新加载", "重新載入", "Retry"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_wall(cx);
                    })),
                );
        }

        if works.is_empty() {
            return div()
                .py(px(64.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink_2())
                        .child(tr!(
                            "当前筛选条件下暂无作品",
                            "目前篩選條件下暫無作品",
                            "No works match the current filters"
                        )),
                )
                .child(
                    Button::new(
                        "vid-wall-reset-filters",
                        tr!("重置筛选", "重設篩選", "Reset filters"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.reset_all_filters(window, cx);
                    })),
                );
        }

        let grid = self.render_responsive_poster_grid(&works, viewport_width, false, places, cx);
        let footer = div()
            .pt(px(14.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        widgets::mono(div())
                            .text_size(px(12.2))
                            .text_color(theme::ink_3())
                            .child(tr_format!(
                                "已加载 {} 部作品",
                                "已載入 {} 部作品",
                                "Loaded {} titles",
                                works.len()
                            )),
                    )
                    .when(!slow_names.is_empty(), |row| {
                        row.child(div().text_size(px(12.)).text_color(theme::ink_3()).child(
                            tr_format!(
                                "· {} 个慢速源已静默跳过",
                                "· {} 個慢速源已靜默略過",
                                "· {} slow source(s) skipped",
                                slow_names.len()
                            ),
                        ))
                    }),
            )
            .when(self.wall_has_more, |bar| {
                bar.child(
                    Button::new(
                        "vid-wall-load-more",
                        if self.wall_loading_more {
                            tr!("正在加载更多…", "正在載入更多…", "Loading more…")
                        } else {
                            tr!("加载更多作品", "載入更多作品", "Load more")
                        },
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .disabled(self.wall_loading_more)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_more_wall(cx);
                    })),
                )
            })
            .when(!self.wall_has_more, |bar| {
                bar.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(tr!("已加载全部内容", "已載入全部內容", "End of catalog")),
                )
            });

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(grid)
            .child(footer)
    }

    /// 响应式 6/5/4/3 列严格 `2:3` 电影海报网格（彻底告别矮胖固定 `h(270.)` 与死写 4 列！）。
    fn render_responsive_poster_grid(
        &self,
        works: &[MergedVideoWork],
        viewport_width: f32,
        is_search_mode: bool,
        places: &mut PlacesState,
        cx: &Context<Self>,
    ) -> Div {
        let stage_w = (viewport_width - STAGE_PAD_X * 2.).max(520.);
        let cols: usize = if stage_w >= 1260. {
            6
        } else if stage_w >= 1000. {
            5
        } else if stage_w >= 720. {
            4
        } else {
            3
        };
        let card_w = ((stage_w - GRID_GAP * (cols.saturating_sub(1) as f32)) / cols as f32)
            .floor()
            .max(132.);
        let poster_h = (card_w * 1.5).round();

        let mut rows: Vec<AnyElement> = Vec::new();
        for (row_idx, chunk) in works.chunks(cols).enumerate() {
            let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
            for (col_idx, work) in chunk.iter().enumerate() {
                let idx = row_idx * cols + col_idx;
                cells.push(self.render_poster_card(
                    idx,
                    work,
                    poster_h,
                    is_search_mode,
                    places,
                    cx,
                ));
            }
            while cells.len() < cols {
                cells.push(div().flex_1().min_w_0().into_any_element());
            }
            rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px(GRID_GAP))
                    .children(cells)
                    .into_any_element(),
            );
        }

        div().w_full().flex().flex_col().gap(px(20.)).children(rows)
    }

    fn render_poster_card(
        &self,
        idx: usize,
        work: &MergedVideoWork,
        poster_h: f32,
        is_search_mode: bool,
        places: &mut PlacesState,
        cx: &Context<Self>,
    ) -> AnyElement {
        let decoded: Option<Arc<RenderImage>> = work
            .poster
            .as_deref()
            .and_then(|url| places.get_or_queue_image(url));
        let kind_label = localize_kind_code(&work.kind);
        let src_count = work.sources.len().max(1);
        let mut sub_parts = Vec::new();
        if let Some(year) = work.year {
            sub_parts.push(year.to_string());
        }
        sub_parts.push(kind_label.to_owned());
        if self.source_filter.is_none() {
            sub_parts.push(tr_format!(
                "{src_count} 个片源",
                "{src_count} 個片源",
                "{src_count} source(s)"
            ));
        } else if let Some(region) = &work.region {
            sub_parts.push(region.clone());
        }
        let sub_text = sub_parts.join(" · ");

        let rating_pill = work.rating.as_deref().filter(|r| !r.is_empty()).map(|r| {
            widgets::mono(div())
                .absolute()
                .top(px(8.))
                .right(px(8.))
                .px(px(6.5))
                .py(px(2.))
                .rounded(px(6.))
                .border_1()
                .border_color(theme::alpha(theme::ink(), 0.14))
                .bg(theme::alpha(theme::moon(), 0.78))
                .text_size(px(11.2))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::ink())
                .child(r.to_owned())
        });

        let follow_new_pill =
            (work.is_following && self.active_primary_id == "follow").then(|| {
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(theme::alpha(theme::moon(), 0.80))
                    .border_1()
                    .border_color(theme::alpha(theme::accent(), 0.42))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(10.8))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::accent())
                    .child(widgets::dot(theme::accent(), 5.))
                    .child(tr!("追更", "追更", "Following"))
            });

        let bottom_caption = work
            .update_badge
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                work.episodes_total
                    .map(|n| tr_format!("全 {n} 集", "全 {n} 集", "{n} eps"))
            });

        let search_chips = is_search_mode.then(|| {
            let chips: Vec<AnyElement> = work
                .sources
                .iter()
                .take(3)
                .map(|src| {
                    div()
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .text_size(px(10.5))
                        .text_color(theme::ink_3())
                        .truncate()
                        .child(src.instance_name.clone())
                        .into_any_element()
                })
                .collect();
            div()
                .mt(px(4.))
                .flex()
                .flex_wrap()
                .gap(px(4.))
                .children(chips)
        });

        let work_click = work.clone();
        div()
            .id(SharedString::from(format!("vid-poster-card-{idx}")))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_work(work_click.clone(), WorkDetailTab::Online, cx);
            }))
            // 严格 2:3 电影海报画框（极简表面微标，彻底告别四角黑膏药与虚假 +BT 角标）
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(poster_h))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::sunken())
                    .overflow_hidden()
                    .hover(|s| s.border_color(theme::alpha(theme::accent(), 0.56)))
                    .child(if let Some(image) = decoded {
                        img(image)
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                            .into_any_element()
                    } else {
                        render_film_poster_placeholder(
                            &work.title,
                            work.year,
                            &kind_label,
                            &work.merge_key,
                        )
                    })
                    .children(follow_new_pill)
                    .children(rating_pill)
                    .when_some(bottom_caption, |frame, cap| {
                        frame.child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .pt(px(28.))
                                .pb(px(8.))
                                .px(px(10.))
                                .bg(linear_gradient(
                                    180.,
                                    linear_color_stop(gpui_kit::transparent_black(), 0.),
                                    linear_color_stop(theme::alpha(theme::moon(), 0.88), 1.),
                                ))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::alpha(theme::ink(), 0.92))
                                        .child(cap),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(2.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(work.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.8))
                            .text_color(theme::ink_3())
                            .child(sub_text),
                    )
                    .children(search_chips),
            )
            .into_any_element()
    }
}

/// 高级 35mm 胶片齿孔 + 双环光学星盘无封面艺术占位卡：
/// 彻底废弃神似 Loading 转圈的单缺口弧与纯中文退化成 `SOL·58` 乱码的缺陷。
pub(super) fn render_film_poster_placeholder(
    title: &str,
    year: Option<u32>,
    kind_label: &str,
    seed: &str,
) -> AnyElement {
    let mut hash: u32 = 2_166_136_261;
    for b in seed.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(16_777_619);
    }
    const PALETTES: [(u32, u32); 6] = [
        (0x101827, 0x1E2F45),
        (0x1B1426, 0x2F1F3E),
        (0x0E1F21, 0x1A3538),
        (0x211712, 0x38251A),
        (0x13192B, 0x222D4A),
        (0x1E151B, 0x33202A),
    ];
    let (top_hex, bot_hex) = PALETTES[(hash as usize) % PALETTES.len()];
    let emblem_char = title
        .trim()
        .chars()
        .find(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "影".to_owned());
    let meta = match year {
        Some(y) => format!(
            "{y} · {kind_label} · {}",
            tr!("暂无封面", "暫無封面", "No poster")
        ),
        None => format!(
            "{kind_label} · {}",
            tr!("暂无封面", "暫無封面", "No poster")
        ),
    };

    let make_sprocket_rail = || {
        div()
            .flex_none()
            .w(px(10.))
            .h_full()
            .py(px(10.))
            .flex()
            .flex_col()
            .items_center()
            .justify_between()
            .children((0..12).map(|_| {
                div()
                    .w(px(4.))
                    .h(px(6.))
                    .rounded(px(1.))
                    .bg(theme::alpha(theme::ink(), 0.08))
            }))
    };

    div()
        .size_full()
        .bg(linear_gradient(
            165.,
            linear_color_stop(rgb(top_hex), 0.),
            linear_color_stop(rgb(bot_hex), 1.),
        ))
        .flex()
        .items_stretch()
        .child(make_sprocket_rail())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .px(px(10.))
                .py(px(16.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .child(
                    div()
                        .size(px(54.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme::alpha(theme::accent(), 0.34))
                        .bg(theme::alpha(theme::moon(), 0.38))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(px(42.))
                                .rounded_full()
                                .border_1()
                                .border_color(theme::alpha(theme::ink(), 0.10))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::alpha(theme::ink(), 0.88))
                                .child(emblem_char),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .line_clamp(2)
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .truncate()
                        .text_size(px(10.8))
                        .text_color(theme::ink_3())
                        .child(meta),
                ),
        )
        .child(make_sprocket_rail())
        .into_any_element()
}

fn followed_to_merged_work(fw: &FollowedWork) -> MergedVideoWork {
    let badge = if fw.new_episodes_count > 0 {
        Some(tr_format!(
            "有 {} 集新更新",
            "有 {} 集新更新",
            "{} new episode(s)",
            fw.new_episodes_count
        ))
    } else if !fw.known_episodes.is_empty() {
        Some(tr_format!(
            "已更新至 {} 集",
            "已更新至 {} 集",
            "{} episodes",
            fw.known_episodes.len()
        ))
    } else {
        None
    };
    MergedVideoWork {
        merge_key: fw.merge_key.clone(),
        title: fw.title.clone(),
        year: fw.year,
        kind: fw.kind.clone(),
        region: None,
        language: None,
        poster: fw.poster.clone(),
        summary: None,
        episodes_total: u32::try_from(fw.known_episodes.len()).ok(),
        rating: None,
        update_badge: badge,
        identities: fw.identities.clone(),
        is_fuzzy_match: false,
        is_split: false,
        is_following: true,
        sources: fw.sources.clone(),
    }
}
