//! 方向 A · 自适应全宽剧场导轨 + 单片源原生分类导轨（层级树 & 40+ 平铺矩阵）+
//! 按行视口虚拟化严格 `2:3` 海报墙（三态封面）+ 跨源流式搜索结果舞台。

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Window, div, img, linear_color_stop, linear_gradient, px, rgb,
};
use solen_app::{
    FollowedWork, InstanceContractKind, MergedVideoWork, PluginInstance, SourceQueryState,
};

use super::detail::{extract_release_tags, render_seeder_signal};
use super::{
    DEFAULT_MAGNET_RENDER_LIMIT, MAGNET_RENDER_PAGE_STEP, MagnetSortOrder, VideoEvent,
    VideoFilterMenu, VideoState, WorkDetailTab, display_rating, filter_and_sort_magnets,
    localize_category_kind, localize_kind_code, unix_now_ms,
};
use crate::format;
use crate::places::PlacesState;
use crate::places::image_cache::ImageSlotState;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};

const STAGE_PAD_X: f32 = 22.;
const GRID_GAP: f32 = 16.;
const ROW_GAP: f32 = 20.;
/// 视口上下预渲染缓冲行数，保障快速滚动时零白屏并提前触发近屏封面解码。
const VIRTUAL_BUFFER_ROWS: usize = 3;
/// 平铺大站阈值：无父子层级且一级分类超过该数时启用「单行紧凑轨 + 8 列全部分类矩阵浮层」。
const FLAT_CATEGORY_MATRIX_THRESHOLD: usize = 12;
/// 剧场顶控条切换为上下双行响应式分区的视口宽度阈值（彻底防止 `560px–859px` 窄窗口下控件文字挤压重叠）。
const NARROW_THEATER_BREAKPOINT: f32 = 860.;

/// 传给影视全宽舞台的布局与导航锚点属性。
pub struct VideoStageProps<'a> {
    pub mode_switcher: AnyElement,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub playing_remote_key: Option<&'a str>,
}

struct FilterDropdownModel {
    id_prefix: &'static str,
    options: Vec<(Option<String>, String)>,
    active_val: Option<String>,
}

struct VirtualGridLayout {
    cols: usize,
    poster_h: f32,
    meta_h: f32,
    is_search_mode: bool,
    viewport_height: f32,
    header_offset_px: f32,
    enable_infinite_prefetch: bool,
}

fn grid_cols_for_width(viewport_width: f32) -> usize {
    let stage_w = (viewport_width - STAGE_PAD_X * 2.).max(520.);
    if stage_w >= 1260. {
        6
    } else if stage_w >= 1000. {
        5
    } else if stage_w >= 720. {
        4
    } else {
        3
    }
}

fn poster_height_for(viewport_width: f32, cols: usize) -> f32 {
    let stage_w = (viewport_width - STAGE_PAD_X * 2.).max(520.);
    let card_w = ((stage_w - GRID_GAP * (cols.saturating_sub(1) as f32)) / cols as f32)
        .floor()
        .max(132.);
    (card_w * 1.5).round()
}

impl VideoState {
    /// 方向 A 全宽影视舞台：洗练单排顶控条 + 单片源原生分类导轨 + 按行虚拟化全宽剧场。
    pub fn render_stage(
        &mut self,
        props: VideoStageProps<'_>,
        places: &mut PlacesState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let VideoStageProps {
            mode_switcher,
            viewport_width,
            viewport_height,
            playing_remote_key,
        } = props;
        self.last_grid_cols = grid_cols_for_width(viewport_width);

        let has_popup = self.source_dropdown_open
            || self.flat_categories_open
            || self.open_filter_menu.is_some();
        let top_bar = self.render_theater_bar(mode_switcher, viewport_width, cx);
        let source_dropdown = self
            .source_dropdown_open
            .then(|| self.render_source_dropdown(viewport_width, cx));
        let flat_cat_popover = self
            .flat_categories_open
            .then(|| self.render_flat_categories_popover(viewport_width, cx))
            .flatten();
        let filter_dropdown = self
            .open_filter_menu
            .and_then(|menu| self.render_filter_dropdown(menu, viewport_width, cx));

        let body: AnyElement = if self.active_work.is_some() {
            self.render_work_detail_stage(viewport_width, playing_remote_key, places, window, cx)
                .into_any_element()
        } else {
            self.render_catalog_or_empty(viewport_width, viewport_height, places, cx)
                .into_any_element()
        };

        // 弹出 30 源选择器或 40+ 分类矩阵时叠一层克制暗场遮罩，避免与底层海报字幕打架
        let dim_backdrop = self.source_dropdown_open || self.flat_categories_open;

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top_bar)
            .child(body)
            .when(has_popup, |root| {
                root.child(
                    div()
                        .id("vid-popup-dismiss-backdrop")
                        .occlude()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .when(dim_backdrop, |bg| bg.bg(theme::alpha(theme::moon(), 0.42)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_popups(cx);
                            }),
                        ),
                )
            })
            .children(source_dropdown)
            .children(flat_cat_popover)
            .children(filter_dropdown)
    }

    /// 洗练剧场顶控条：
    /// 左 `[下载 | 影视 | 浏览] | 单片源胶囊 | 纯净流式搜索框` · 右 `[18+] [★ 追更] [片源管理]`。
    /// 窄屏下自动收缩左侧胶囊与搜索框，确保右侧功能按钮绝不裁切；宽屏下居中舒展无冗余死白。
    fn render_theater_bar(
        &self,
        mode_switcher: AnyElement,
        viewport_width: f32,
        cx: &Context<Self>,
    ) -> Div {
        let now_ms = unix_now_ms();
        let is_narrow = viewport_width < NARROW_THEATER_BREAKPOINT;
        let is_ultra_narrow = viewport_width < 640.;
        let compact = viewport_width < 1140.;
        let visible_sources = self.visible_video_instances();
        let visible_count = visible_sources.len();
        let has_configured = self.has_configured_video_sources(cx);
        let has_visible = self.has_visible_video_sources(cx);
        let active_inst = self
            .source_filter
            .as_deref()
            .and_then(|id| self.video_instances.iter().find(|i| i.id == id));

        let (source_label, source_latency, source_dot_color) = if !has_configured {
            (
                tr!("未配置片源", "未設定片源", "No sources").to_owned(),
                None,
                theme::warn(),
            )
        } else if !has_visible {
            (
                tr!(
                    "仅 18+ 片源（已隐藏）",
                    "僅 18+ 片源（已隱藏）",
                    "18+ hidden"
                )
                .to_owned(),
                None,
                theme::ink_3(),
            )
        } else if let Some(inst) = active_inst {
            let circuit = inst.is_circuit_open(now_ms);
            let unhealthy = circuit || inst.consecutive_failures > 0;
            let lat = (!unhealthy && !compact)
                .then_some(inst.last_latency_ms)
                .flatten()
                .filter(|&m| m > 0)
                .map(|m| format!("{m}ms"));
            let dot = if unhealthy {
                theme::warn()
            } else if inst.last_latency_ms.is_some_and(|m| m > 0) {
                rgb(0x4AE3A7).into()
            } else {
                theme::ink_3()
            };
            (inst.name.clone(), lat, dot)
        } else {
            (
                tr!("默认片源", "預設片源", "Default source").to_owned(),
                None,
                rgb(0x4AE3A7).into(),
            )
        };

        let has_query = !self.search_query.is_empty();
        let scope_label = if self.search_scope_all {
            if visible_count > 0 {
                if compact {
                    tr_format!(
                        "全部 ({visible_count})",
                        "全部 ({visible_count})",
                        "All ({visible_count})"
                    )
                } else {
                    tr_format!(
                        "全部片源 ({visible_count})",
                        "全部片源 ({visible_count})",
                        "All ({visible_count})"
                    )
                }
            } else {
                tr!("全部片源", "全部片源", "All sources").to_owned()
            }
        } else if compact {
            tr!("当前源", "目前源", "Current").to_owned()
        } else {
            tr!("仅当前源", "僅目前源", "Current").to_owned()
        };

        let show_adult_toggle = self.has_any_adult_video_sources();
        let rose: gpui_kit::Hsla = rgb(0xE87A8D).into();
        let follow_active =
            self.active_primary_id == "follow" && self.search_query.trim().is_empty();
        let follow_updates: u32 = self
            .followed_works
            .iter()
            .map(|w| w.new_episodes_count)
            .sum();
        let follow_total = self.followed_works.len();
        let follow_badge = if follow_updates > 0 {
            Some((follow_updates.to_string(), true))
        } else if follow_total > 0 {
            Some((follow_total.to_string(), false))
        } else {
            None
        };

        let source_picker_pill = div()
            .id("vid-source-picker-btn")
            .flex_shrink(1.)
            .min_w(px(if is_narrow { 92. } else { 88. }))
            .when(is_narrow, |el| el.max_w(px(168.)))
            .h(px(34.))
            .px(px(11.))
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
            .gap(px(6.))
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::ink())
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.toggle_source_dropdown(window, cx);
                }
            }))
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_source_dropdown(window, cx);
            }))
            .child(widgets::dot(source_dot_color, 7.))
            .child(
                div()
                    .min_w_0()
                    .max_w(px(if is_narrow {
                        116.
                    } else if compact {
                        108.
                    } else {
                        140.
                    }))
                    .truncate()
                    .child(source_label),
            )
            .when_some(source_latency, |pill, lat| {
                pill.child(
                    widgets::mono(div())
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(lat),
                )
            })
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.5))
                    .text_color(theme::ink_3())
                    .child(if self.source_dropdown_open {
                        "▴"
                    } else {
                        "▾"
                    }),
            );

        let search_box = div()
            .flex_1()
            .min_w(px(if is_narrow { 148. } else { 140. }))
            .when(!is_narrow, |el| el.max_w(px(580.)))
            .h(px(34.))
            .pl(px(10.))
            .pr(px(5.))
            .rounded(px(10.))
            .border_1()
            .border_color(if has_query {
                theme::alpha(theme::accent(), 0.52)
            } else {
                theme::outline()
            })
            .bg(theme::sunken())
            .flex()
            .items_center()
            .gap(px(6.))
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
                        .flex_none()
                        .w(px(20.))
                        .h(px(20.))
                        .rounded_full()
                        .bg(theme::wash())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(theme::ink_2())
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .on_key_down(cx.listener(|this, event, window, cx| {
                            if widgets::is_keyboard_activate(event) {
                                cx.stop_propagation();
                                this.clear_inpage_search(window, cx);
                            }
                        }))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_inpage_search(window, cx);
                        }))
                        .child("✕"),
                )
            })
            .when(has_visible, |box_el| {
                box_el.child(
                    div()
                        .id("vid-search-scope-pill")
                        .flex_none()
                        .h(px(24.))
                        .px(px(7.5))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(if self.search_scope_all {
                            theme::alpha(theme::accent(), 0.34)
                        } else {
                            theme::rule()
                        })
                        .bg(if self.search_scope_all {
                            theme::alpha(theme::accent(), 0.10)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .text_size(px(11.2))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if self.search_scope_all {
                            theme::accent()
                        } else {
                            theme::ink_2()
                        })
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .on_key_down(cx.listener(|this, event, _, cx| {
                            if widgets::is_keyboard_activate(event) {
                                cx.stop_propagation();
                                this.toggle_search_scope(cx);
                            }
                        }))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_search_scope(cx);
                        }))
                        .child(scope_label),
                )
            });

        let btn_pad_x = if is_ultra_narrow { 9. } else { 12. };
        let right_actions = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(if is_ultra_narrow { 5. } else { 7. }))
            .when(show_adult_toggle, |row| {
                row.child(
                    div()
                        .id("vid-toggle-adult-btn")
                        .h(px(34.))
                        .px(px(if is_ultra_narrow { 8. } else { 10. }))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(if self.show_adult {
                            theme::alpha(rose, 0.55)
                        } else {
                            theme::rule()
                        })
                        .bg(if self.show_adult {
                            theme::alpha(rose, 0.14)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if self.show_adult {
                            rose
                        } else {
                            theme::ink_3()
                        })
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .on_key_down(cx.listener(|this, event, _, cx| {
                            if widgets::is_keyboard_activate(event) {
                                cx.stop_propagation();
                                this.toggle_show_adult(cx);
                            }
                        }))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_show_adult(cx);
                        }))
                        .child(widgets::dot(
                            if self.show_adult {
                                rose
                            } else {
                                theme::alpha(theme::ink(), 0.25)
                            },
                            5.5,
                        ))
                        .child("18+"),
                )
            })
            .child(
                div()
                    .id("vid-open-follow-btn")
                    .h(px(34.))
                    .px(px(btn_pad_x))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if follow_active {
                        theme::alpha(theme::accent(), 0.5)
                    } else {
                        theme::rule()
                    })
                    .bg(if follow_active {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .gap(px(5.5))
                    .text_size(px(12.8))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if follow_active {
                        theme::accent()
                    } else {
                        theme::ink_2()
                    })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.toggle_follow_view(window, cx);
                        }
                    }))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_follow_view(window, cx);
                    }))
                    .child(tr!("★ 追更", "★ 追更", "★ Follow"))
                    .when_some(follow_badge, |btn, (badge, has_new)| {
                        btn.child(
                            widgets::mono(div())
                                .px(px(5.5))
                                .h(px(17.))
                                .rounded_full()
                                .bg(if has_new {
                                    theme::alpha(theme::accent(), 0.22)
                                } else {
                                    theme::sunken()
                                })
                                .flex()
                                .items_center()
                                .text_size(px(10.8))
                                .text_color(if has_new {
                                    theme::accent()
                                } else {
                                    theme::ink_3()
                                })
                                .child(badge),
                        )
                    }),
            )
            .child(
                div()
                    .id("vid-open-source-mgr-btn")
                    .h(px(34.))
                    .px(px(btn_pad_x))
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
                    .gap(px(6.))
                    .text_size(px(12.8))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_key_down(cx.listener(|this, event, _, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.open_instances_modal(InstanceContractKind::Video, false, cx);
                        }
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_instances_modal(InstanceContractKind::Video, false, cx);
                    }))
                    .child(tr!("片源管理", "片源管理", "Sources")),
            );

        if is_narrow {
            return div()
                .flex_none()
                .w_full()
                .min_w_0()
                .px(px(STAGE_PAD_X))
                .pt(px(10.))
                .pb(px(10.))
                .border_b_1()
                .border_color(theme::rule())
                .bg(theme::alpha(theme::bg(), 0.42))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(mode_switcher)
                        .child(right_actions),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(source_picker_pill)
                        .child(search_box),
                );
        }

        div()
            .flex_none()
            .w_full()
            .min_w_0()
            .px(px(STAGE_PAD_X))
            .pt(px(10.))
            .pb(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::bg(), 0.42))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(mode_switcher)
                    .child(div().flex_none().w(px(1.)).h(px(18.)).bg(theme::rule()))
                    .child(source_picker_pill)
                    .child(search_box),
            )
            .child(right_actions)
    }

    /// 30–100 片源工业级切换浮层：顶部实时快筛 + 固定最大高度独立滚动列表 + 吸底「管理与批量导入片源」。
    fn render_source_dropdown(&self, viewport_width: f32, cx: &Context<Self>) -> AnyElement {
        let now_ms = unix_now_ms();
        let needle = self.source_filter_query.trim().to_lowercase();
        let visible = self.visible_video_instances();
        let hidden_adult_count = if self.show_adult {
            0
        } else {
            self.video_instances
                .iter()
                .filter(|i| i.enabled && i.is_adult)
                .count()
        };

        let mut sorted: Vec<&PluginInstance> = visible
            .into_iter()
            .filter(|inst| {
                if needle.is_empty() {
                    return true;
                }
                let name_hit = inst.name.to_lowercase().contains(&needle);
                let url_hit = inst
                    .display_url()
                    .is_some_and(|u| u.to_lowercase().contains(&needle));
                name_hit || url_hit
            })
            .collect();

        sorted.sort_by_key(|inst| {
            let circuit = inst.is_circuit_open(now_ms);
            let unhealthy = circuit || inst.consecutive_failures > 0;
            let unprobed = !unhealthy && inst.last_latency_ms.is_none();
            let lat = inst
                .last_latency_ms
                .filter(|&m| m > 0)
                .unwrap_or(i64::MAX / 2);
            (unhealthy, unprobed, inst.is_adult, lat, inst.name.as_str())
        });

        let unhealthy_cnt = sorted
            .iter()
            .filter(|i| i.is_circuit_open(now_ms) || i.consecutive_failures > 0)
            .count();
        let online_cnt = sorted
            .iter()
            .filter(|i| {
                !i.is_circuit_open(now_ms)
                    && i.consecutive_failures == 0
                    && i.last_latency_ms.is_some_and(|m| m > 0)
            })
            .count();
        let unprobed_cnt = sorted
            .len()
            .saturating_sub(online_cnt)
            .saturating_sub(unhealthy_cnt);
        let rose: gpui_kit::Hsla = rgb(0xE87A8D).into();

        let source_items: Vec<AnyElement> = sorted
            .iter()
            .map(|inst| {
                let active = self.source_filter.as_deref() == Some(inst.id.as_str());
                let circuit = inst.is_circuit_open(now_ms);
                let unhealthy = circuit || inst.consecutive_failures > 0;
                let id_click = inst.id.clone();
                let meta = if circuit {
                    tr!("冷却 · 点此重连", "冷卻 · 點此重連", "Cooldown · Retry").to_owned()
                } else if inst.consecutive_failures > 0 {
                    tr_format!(
                        "连接异常 ({}) · 重试",
                        "連線異常 ({}) · 重試",
                        "Failed ({}) · Retry",
                        inst.consecutive_failures
                    )
                } else if let Some(ms) = inst.last_latency_ms.filter(|&m| m > 0) {
                    format!("{ms} ms")
                } else {
                    tr!("未探测", "未探測", "Untested").to_owned()
                };
                let dot_color = if unhealthy {
                    theme::warn()
                } else if inst.last_latency_ms.is_some_and(|m| m > 0) {
                    rgb(0x4AE3A7).into()
                } else {
                    theme::ink_3()
                };
                div()
                    .id(SharedString::from(format!("vid-src-opt-{}", inst.id)))
                    .flex_none()
                    .h(px(36.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .bg(if active {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_source(Some(id_click.clone()), cx);
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            // 左侧圆点严格表达真实三态（翠绿在线 / 中性灰未探测 / 琥珀异常）
                            .child(widgets::dot(dot_color, 6.5))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if active {
                                        theme::ink()
                                    } else if unhealthy {
                                        theme::ink_3()
                                    } else {
                                        theme::ink_2()
                                    })
                                    .child(inst.name.clone()),
                            )
                            .when(inst.is_adult, |row| {
                                row.child(
                                    widgets::mono(div())
                                        .flex_none()
                                        .px(px(4.5))
                                        .py(px(0.5))
                                        .rounded(px(4.))
                                        .border_1()
                                        .border_color(theme::alpha(rose, 0.36))
                                        .bg(theme::alpha(rose, 0.10))
                                        .text_size(px(9.8))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rose)
                                        .child("18+"),
                                )
                            }),
                    )
                    .child(
                        widgets::mono(div())
                            .flex_none()
                            .text_size(px(11.2))
                            .text_color(if unhealthy {
                                theme::warn()
                            } else if active {
                                theme::accent()
                            } else {
                                theme::ink_3()
                            })
                            .child(meta),
                    )
                    .into_any_element()
            })
            .collect();

        let total_configured = self.video_instances.len();
        let summary_text = {
            let mut segs: Vec<String> = Vec::new();
            if online_cnt > 0 {
                segs.push(tr_format!(
                    "{online_cnt} 在线",
                    "{online_cnt} 線上",
                    "{online_cnt} online"
                ));
            }
            if unprobed_cnt > 0 {
                segs.push(tr_format!(
                    "{unprobed_cnt} 未探测",
                    "{unprobed_cnt} 未探測",
                    "{unprobed_cnt} untested"
                ));
            }
            if unhealthy_cnt > 0 {
                segs.push(tr_format!(
                    "{unhealthy_cnt} 异常",
                    "{unhealthy_cnt} 異常",
                    "{unhealthy_cnt} failing"
                ));
            }
            if segs.is_empty() {
                tr!("0 个可见片源", "0 個可見片源", "0 visible sources").to_owned()
            } else {
                segs.join(" · ")
            }
        };

        let is_narrow = viewport_width < NARROW_THEATER_BREAKPOINT;
        let dd_w = 348.0_f32.min((viewport_width - STAGE_PAD_X * 2.).max(260.));
        let dd_top = if is_narrow { 94. } else { 50. };
        let switcher_w = if matches!(crate::i18n::current(), solen_app::Language::English) {
            236.
        } else {
            216.
        };
        let dd_left = if is_narrow {
            STAGE_PAD_X
        } else {
            (STAGE_PAD_X + switcher_w + 21.)
                .min((viewport_width - dd_w - STAGE_PAD_X).max(STAGE_PAD_X))
        };

        div()
            .id("vid-source-dropdown-panel")
            .occlude()
            .absolute()
            .top(px(dd_top))
            .left(px(dd_left))
            .w(px(dd_w))
            .rounded(px(CONTAINER_RADIUS + 2.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::bg())
            .shadow_lg()
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // 顶部实时筛选框
            .child(
                div()
                    .flex_none()
                    .p(px(10.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::sunken())
                            .flex()
                            .items_center()
                            .gap(px(7.))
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
                                    .child(Input::new(&self.source_filter_input).appearance(false)),
                            ),
                    )
                    .child(
                        div()
                            .px(px(2.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.2))
                            .text_color(theme::ink_3())
                            .child(summary_text)
                            .when(hidden_adult_count > 0, |row| {
                                row.child(
                                    div()
                                        .id("vid-src-dd-unlock-adult")
                                        .text_color(rose)
                                        .hover(|s| s.underline())
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_show_adult(true, cx);
                                        }))
                                        .child(tr_format!(
                                            "+ 显示 {hidden_adult_count} 个 18+ 源",
                                            "+ 顯示 {hidden_adult_count} 個 18+ 源",
                                            "+ Show {hidden_adult_count} 18+"
                                        )),
                                )
                            }),
                    ),
            )
            // 固定整行高度独立滚动列表（9 行完整呈现 352px，右侧清晰原生细滚动条，绝不硬腰斩）
            .child({
                let has_overflow = source_items.len() > 9;
                div()
                    .relative()
                    .when(has_overflow, |box_el| box_el.h(px(352.)))
                    .max_h(px(352.))
                    .overflow_hidden()
                    .flex()
                    .child(
                        div()
                            .id("vid-src-dropdown-list")
                            .size_full()
                            .max_h(px(352.))
                            .p(px(6.))
                            .overflow_y_scroll()
                            .track_scroll(&self.source_dd_scroll)
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .when(source_items.is_empty(), |box_el| {
                                box_el.child(
                                    div()
                                        .py(px(28.))
                                        .text_center()
                                        .text_size(px(12.5))
                                        .text_color(theme::ink_3())
                                        .child(if needle.is_empty() {
                                            tr!(
                                                "当前无可见片源",
                                                "目前無可見片源",
                                                "No visible sources"
                                            )
                                        } else {
                                            tr!(
                                                "未匹配到该片源名称",
                                                "未符合該片源名稱",
                                                "No matching source"
                                            )
                                        }),
                                )
                            })
                            .children(source_items),
                    )
                    .vertical_scrollbar(&self.source_dd_scroll)
            })
            // 吸底固定入口（永不滚出视口）
            .child(
                div()
                    .flex_none()
                    .p(px(6.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .bg(theme::alpha(theme::sunken(), 0.5))
                    .child(
                        div()
                            .id("vid-src-opt-manage")
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(8.))
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .items_center()
                            .justify_between()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_instances_modal(InstanceContractKind::Video, false, cx);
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
                                widgets::mono(div())
                                    .text_size(px(11.2))
                                    .text_color(theme::ink_3())
                                    .child(tr_format!(
                                        "共 {total_configured} 源",
                                        "共 {total_configured} 源",
                                        "{total_configured} total"
                                    )),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 40+ 平铺分类大站的 8 列无边框矩阵展开浮层（左右与海报墙精确对齐）。
    fn render_flat_categories_popover(
        &self,
        viewport_width: f32,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let primaries = &self.catalog_tree.primaries;
        if primaries.len() <= 1 {
            return None;
        }
        let cols: usize = 8;
        let mut rows: Vec<AnyElement> = Vec::new();
        for chunk in primaries.chunks(cols) {
            let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
            for node in chunk {
                let active = self.active_primary_id == node.id;
                let click_id = node.id.clone();
                let label = if node.id == "all" {
                    tr!("全部", "全部", "All").to_owned()
                } else {
                    node.label.clone()
                };
                cells.push(
                    div()
                        .id(SharedString::from(format!("vid-flatcat-{}", node.id)))
                        .flex_1()
                        .min_w_0()
                        .h(px(34.))
                        .px(px(10.))
                        .rounded(px(8.))
                        .bg(if active {
                            theme::alpha(theme::accent(), 0.16)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .text_size(px(12.8))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if active {
                            theme::accent()
                        } else {
                            theme::ink_2()
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_primary_category(click_id.clone(), cx);
                        }))
                        .child(div().truncate().child(label))
                        .into_any_element(),
                );
            }
            while cells.len() < cols {
                cells.push(div().flex_1().min_w_0().into_any_element());
            }
            rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .children(cells)
                    .into_any_element(),
            );
        }

        let source_name = self
            .catalog_tree
            .single_source_name
            .clone()
            .unwrap_or_default();
        let total = primaries.len().saturating_sub(1);

        let pop_top = if viewport_width < NARROW_THEATER_BREAKPOINT {
            142.
        } else {
            100.
        };

        Some(
            div()
                .id("vid-flat-categories-popover")
                .occlude()
                .absolute()
                .top(px(pop_top))
                .left(px(STAGE_PAD_X))
                .right(px(STAGE_PAD_X))
                .max_h(px(420.))
                .rounded(px(CONTAINER_RADIUS + 2.))
                .border_1()
                .border_color(theme::outline())
                .bg(theme::alpha(theme::bg(), 0.98))
                .shadow_lg()
                .flex()
                .flex_col()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .px(px(16.))
                        .py(px(10.))
                        .border_b_1()
                        .border_color(theme::rule())
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink_2())
                                .child(tr_format!(
                                    "{source_name} · 全部 {total} 个原生分类",
                                    "{source_name} · 全部 {total} 個原生分類",
                                    "{source_name} · All {total} categories"
                                )),
                        )
                        .child(
                            div()
                                .id("vid-flatcat-close")
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.flat_categories_open = false;
                                    cx.notify();
                                }))
                                .child(tr!("收起 ▴", "收起 ▴", "Collapse ▴")),
                        ),
                )
                .child(
                    div()
                        .id("vid-flatcat-matrix-scroll")
                        .p(px(12.))
                        .overflow_y_scrollbar()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .children(rows),
                )
                .into_any_element(),
        )
    }

    fn render_filter_dropdown(
        &self,
        menu: VideoFilterMenu,
        viewport_width: f32,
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

        let pop_top = if viewport_width < NARROW_THEATER_BREAKPOINT {
            142.
        } else {
            100.
        };

        Some(
            div()
                .id("vid-filter-dropdown-panel")
                .occlude()
                .absolute()
                .top(px(pop_top))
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
        viewport_height: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let has_query = !self.search_query.trim().is_empty();
        let has_configured = self.has_configured_video_sources(cx);
        let has_visible = self.has_visible_video_sources(cx);
        let has_torrent = self.has_configured_torrent_sources(cx);

        // 0 个已启用影视源且未在搜磁力时展示引导空态
        if !has_configured && !(has_query && has_torrent) {
            return self.render_pure_empty_stage(cx);
        }

        // 已配置影视源但全部被 18+ 开关隐藏时，给出简洁清晰的一键显示入口
        if has_configured && !has_visible && !has_query && self.active_primary_id != "follow" {
            return self.render_adult_hidden_stage(cx);
        }

        // 仅当片源已具备真实分类（`> 1`，排除孤零零的「全部」占位）或动态筛选器时渲染分类导轨，
        // 彻底根绝未探测/断流源加载期闪现单「全部」标签与 48px 纵向跳动。
        let has_catalog_controls =
            self.catalog_tree.primaries.len() > 1 || self.catalog_tree.filters.is_some();

        let filter_deck = (has_visible
            && !has_query
            && self.active_primary_id != "follow"
            && has_catalog_controls)
            .then(|| self.render_filter_deck(viewport_width, cx));

        let follow_header =
            (!has_query && self.active_primary_id == "follow").then(|| self.render_follow_deck(cx));

        let main_body = if has_query {
            self.render_inpage_search_results(viewport_width, viewport_height, places, cx)
        } else if self.active_primary_id == "follow" {
            self.render_followed_works_stage(viewport_width, viewport_height, places, cx)
        } else {
            self.render_poster_wall_body(viewport_width, viewport_height, places, cx)
        };

        // 使用显式 `ScrollHandle` + `.track_scroll` + `.vertical_scrollbar` 驱动按行虚拟化与无缝续页
        let scroll_content = div()
            .id("vid-catalog-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.wall_scroll)
            .px(px(STAGE_PAD_X))
            .pt(px(16.))
            .pb(px(32.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(main_body);

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .children(filter_deck)
            .children(follow_header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .flex()
                    .child(scroll_content)
                    .vertical_scrollbar(&self.wall_scroll),
            )
    }

    /// 追更视图顶部栏（带一键返回目录与手动检查新集更新）。
    fn render_follow_deck(&self, cx: &Context<Self>) -> Div {
        let count = self.followed_works.len();
        div()
            .flex_none()
            .px(px(STAGE_PAD_X))
            .py(px(10.))
            .border_b_1()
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
                        Button::new(
                            "vid-follow-back-catalog",
                            tr!("‹ 返回目录", "‹ 返回目錄", "‹ Back to catalog"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_follow_view(window, cx);
                        })),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr_format!(
                                "追更清单 ({count})",
                                "追更清單 ({count})",
                                "Following ({count})"
                            )),
                    ),
            )
            .child(
                Button::new(
                    "vid-check-follow-now",
                    tr!("检查新集更新", "檢查新集更新", "Check updates"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.check_follow_updates_now(cx);
                })),
            )
    }

    /// 单片源原生分类导轨：
    /// - Mode A（层级树或 `<= 12` 项）：一级原生大类 + 轻盈二级子分类行 + 按需右侧筛选器；
    /// - Mode B（`> 12` 项平铺大站）：单行紧凑精选轨 + 右侧 `全部分类 (N) ▾` 展开 8 列矩阵。
    fn render_filter_deck(&self, viewport_width: f32, cx: &Context<Self>) -> Div {
        let primaries = &self.catalog_tree.primaries;
        let is_single_source = self.catalog_tree.single_source_name.is_some();
        let has_children = primaries.iter().any(|p| !p.children.is_empty());
        let real_count = primaries.len().saturating_sub(1);
        let is_large_flat = !has_children && real_count > FLAT_CATEGORY_MATRIX_THRESHOLD;

        let mut primary_tabs: Vec<AnyElement> = Vec::new();
        if primaries.is_empty() {
            primary_tabs.push(self.render_primary_tab(
                "all".to_owned(),
                tr!("全部", "全部", "All").to_owned(),
                self.active_primary_id == "all",
                false,
                cx,
            ));
        } else if is_large_flat {
            // Mode B：单行紧凑轨（根据视口宽度自动决定可见槽位数，若当前选中项在折叠区则自动前置展示）
            let inline_cap = ((viewport_width - 280.) / 88.).floor().clamp(6., 11.) as usize;
            let mut shown: Vec<usize> = Vec::with_capacity(inline_cap + 1);
            shown.push(0); // "all"
            for idx in 1..primaries.len() {
                if shown.len() > inline_cap {
                    break;
                }
                shown.push(idx);
            }
            if let Some(active_idx) = primaries
                .iter()
                .position(|p| p.id == self.active_primary_id)
                && !shown.contains(&active_idx)
                && shown.len() > 1
            {
                let last_slot = shown.len() - 1;
                shown[last_slot] = active_idx;
            }
            for idx in shown {
                let node = &primaries[idx];
                let label = if node.id == "all" {
                    tr!("全部", "全部", "All").to_owned()
                } else {
                    node.label.clone()
                };
                primary_tabs.push(self.render_primary_tab(
                    node.id.clone(),
                    label,
                    self.active_primary_id == node.id,
                    false,
                    cx,
                ));
            }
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
                    !node.children.is_empty(),
                    cx,
                ));
            }
        }

        let flat_expand_btn = is_large_flat.then(|| {
            div()
                .id("vid-flat-cat-expand-btn")
                .flex_none()
                .h(px(30.))
                .px(px(11.))
                .rounded(px(8.))
                .border_1()
                .border_color(if self.flat_categories_open {
                    theme::alpha(theme::accent(), 0.5)
                } else {
                    theme::rule()
                })
                .bg(if self.flat_categories_open {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    theme::wash()
                })
                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                .flex()
                .items_center()
                .gap(px(5.))
                .text_size(px(12.2))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if self.flat_categories_open {
                    theme::accent()
                } else {
                    theme::ink_2()
                })
                .cursor_pointer()
                .key_context(widgets::CONTROL_CONTEXT)
                .tab_index(0)
                .focus_visible(widgets::focus_ring_style)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|this, event, _, cx| {
                    if widgets::is_keyboard_activate(event) {
                        cx.stop_propagation();
                        this.source_dropdown_open = false;
                        this.open_filter_menu = None;
                        this.flat_categories_open = !this.flat_categories_open;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.source_dropdown_open = false;
                    this.open_filter_menu = None;
                    this.flat_categories_open = !this.flat_categories_open;
                    cx.notify();
                }))
                .child(tr_format!(
                    "全部分类 ({real_count})",
                    "全部分類 ({real_count})",
                    "All ({real_count})"
                ))
                .child(div().text_size(px(10.)).text_color(theme::ink_3()).child(
                    if self.flat_categories_open {
                        "▴"
                    } else {
                        "▾"
                    },
                ))
                .into_any_element()
        });

        let right_filters = self.catalog_tree.filters.as_ref().map(|f| {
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
        });

        // 第二行轻盈无重边框二级子分类（仅在选中大类含子类时展开）
        let sub_children = self
            .catalog_tree
            .primaries
            .iter()
            .find(|p| p.id == self.active_primary_id)
            .map(|p| p.children.as_slice())
            .unwrap_or(&[]);

        let sub_row = (!sub_children.is_empty()).then(|| {
            let all_sub_on = self.active_sub_id.is_none();
            let mut pills: Vec<AnyElement> = Vec::with_capacity(sub_children.len() + 1);
            pills.push(
                div()
                    .id("vid-sub-all")
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(7.))
                    .bg(if all_sub_on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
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
                        theme::ink_3()
                    })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_key_down(cx.listener(|this, event, _, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.select_sub_category(None, cx);
                        }
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_sub_category(None, cx);
                    }))
                    .child(tr!("全部类型", "全部類型", "All types"))
                    .into_any_element(),
            );

            for (idx, sub) in sub_children.iter().enumerate() {
                let on = self.active_sub_id.as_deref() == Some(sub.id.as_str());
                let sid = sub.id.clone();
                let sid_key = sub.id.clone();
                pills.push(
                    div()
                        .id(SharedString::from(format!("vid-sub-{idx}")))
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(7.))
                        .bg(if on {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(if on {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if on { theme::accent() } else { theme::ink_3() })
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .on_key_down(cx.listener(move |this, event, _, cx| {
                            if widgets::is_keyboard_activate(event) {
                                cx.stop_propagation();
                                this.select_sub_category(Some(sid_key.clone()), cx);
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_sub_category(Some(sid.clone()), cx);
                        }))
                        .child(sub.label.clone())
                        .into_any_element(),
                );
            }
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .children(pills)
        });

        div()
            .flex_none()
            .px(px(STAGE_PAD_X))
            .py(px(9.))
            .border_b_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(7.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(4.))
                            .children(primary_tabs),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .children(flat_expand_btn)
                            .children(right_filters),
                    ),
            )
            .children(sub_row)
    }

    fn render_primary_tab(
        &self,
        id: String,
        label: String,
        active: bool,
        has_children: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let click_id = id.clone();
        let key_id = id.clone();
        div()
            .id(SharedString::from(format!("vid-pcat-{id}")))
            .h(px(30.))
            .px(px(12.))
            .rounded(px(8.))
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
            .gap(px(4.))
            .text_size(px(13.))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active { theme::ink() } else { theme::ink_2() })
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_key_down(cx.listener(move |this, event, _, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.select_primary_category(key_id.clone(), cx);
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_primary_category(click_id.clone(), cx);
            }))
            .child(label)
            .when(has_children, |tab| {
                tab.child(
                    div()
                        .text_size(px(9.5))
                        .text_color(if active {
                            theme::accent()
                        } else {
                            theme::ink_3()
                        })
                        .child(if active { "▴" } else { "▾" }),
                )
            })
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
                this.flat_categories_open = false;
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

    /// 仅配置了 18+ 片源且当前处于隐藏状态时的清晰提示与一键开启入口。
    fn render_adult_hidden_stage(&self, cx: &Context<Self>) -> Div {
        let count = self
            .video_instances
            .iter()
            .filter(|i| i.enabled && i.is_adult)
            .count();
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(28.))
            .py(px(48.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(14.))
            .child(
                div()
                    .text_size(px(16.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(tr_format!(
                        "当前有 {count} 个 18+ 片源处于隐藏状态",
                        "目前有 {count} 個 18+ 片源處於隱藏狀態",
                        "{count} adult source(s) are currently hidden"
                    )),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "开启顶栏 18+ 开关即可浏览与检索这些片源，或在片源管理中添加常规片源",
                        "開啟頂欄 18+ 開關即可瀏覽與檢索這些片源，或在片源管理中新增一般片源",
                        "Enable the 18+ switch above to browse them, or add standard sources in Sources."
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        Button::new(
                            "vid-stage-enable-adult",
                            tr!("开启 18+ 内容显示", "開啟 18+ 內容顯示", "Show 18+ sources"),
                            Kind::Primary,
                        )
                        .size(Size::Regular)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_show_adult(true, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "vid-stage-open-mgr",
                            tr!("管理片源", "管理片源", "Manage sources"),
                            Kind::Secondary,
                        )
                        .size(Size::Regular)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_instances_modal(InstanceContractKind::Video, false, cx);
                        })),
                    ),
            )
    }

    /// 0 片源或未装连接器时的纯净引导空态。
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
                    "Solen 不预设固定站点。粘贴你常用的片源地址即可开启极速目录浏览、跨源流式搜索与离线下载。",
                    "Solen 不預設固定站點。貼上你常用的片源位址即可開啟極速目錄瀏覽、跨源串流搜尋與離線下載。",
                    "Solen ships with zero built-in sites. Paste your catalog URLs to unlock fast browsing, streaming search, and downloads."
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
                                    "提示：你已配置磁力源，可直接在上方的搜索框检索磁力资源",
                                    "提示：你已設定磁力源，可直接在上方搜尋框檢索磁力資源",
                                    "Tip: Magnet sources are configured — search directly in the bar above."
                                )),
                        )
                    }),
            )
    }

    /// 跨源真流式搜索结果舞台：实时进度条 + 已响应源数 + 随到随排海报墙 + 关联磁力结果。
    fn render_inpage_search_results(
        &mut self,
        viewport_width: f32,
        viewport_height: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let q = self.search_query.trim().to_owned();
        let works = Arc::clone(&self.search_works_arc);
        let magnets = self.search_magnets.clone();
        let total = self.search_total_sources;
        let done = self.search_completed_sources;
        let ratio = if !self.search_loading {
            1.0_f32
        } else if total > 0 {
            (done as f32 / total as f32).clamp(0.06, 0.96)
        } else {
            0.15
        };

        let headline = if self.search_loading {
            if total > 0 {
                tr_format!(
                    "正在搜索「{q}」· 已检查 {done}/{total} 个片源",
                    "正在搜尋「{q}」· 已檢查 {done}/{total} 個片源",
                    "Searching \"{q}\" · checked {done}/{total} sources"
                )
            } else {
                tr_format!("正在搜索「{q}」…", "正在搜尋「{q}」…", "Searching \"{q}\"…")
            }
        } else if works.is_empty() && !magnets.is_empty() {
            tr_format!(
                "「{q}」共找到 {} 条磁力资源",
                "「{q}」共找到 {} 條磁力資源",
                "{} magnet release(s) for \"{q}\"",
                magnets.len()
            )
        } else {
            tr_format!(
                "「{q}」共找到 {} 部作品",
                "「{q}」共找到 {} 部作品",
                "{} result(s) for \"{q}\"",
                works.len()
            )
        };

        let mut meta_parts: Vec<String> = Vec::new();
        if self.search_loading {
            if !works.is_empty() {
                meta_parts.push(tr_format!(
                    "已找到 {} 部",
                    "已找到 {} 部",
                    "{} works",
                    works.len()
                ));
            }
            if !magnets.is_empty() {
                meta_parts.push(tr_format!(
                    "{} 条磁力",
                    "{} 條磁力",
                    "{} magnets",
                    magnets.len()
                ));
            }
        } else {
            let checked_done = self.search_statuses.len();
            let checked_total = total.max(checked_done);
            let ok_cnt = self
                .search_statuses
                .iter()
                .filter(|s| matches!(s.state, SourceQueryState::Ok { .. }))
                .count();
            let timed_out_cnt = self
                .search_statuses
                .iter()
                .filter(|s| matches!(s.state, SourceQueryState::TimedOut { .. }))
                .count();
            let unavailable_cnt = self
                .search_statuses
                .iter()
                .filter(|s| {
                    matches!(
                        s.state,
                        SourceQueryState::CircuitOpen { .. } | SourceQueryState::Failed { .. }
                    )
                })
                .count();
            if checked_total > 0 {
                meta_parts.push(tr_format!(
                    "已检查 {checked_done}/{checked_total} 个片源 · {ok_cnt} 个可用",
                    "已檢查 {checked_done}/{checked_total} 個片源 · {ok_cnt} 個可用",
                    "Checked {checked_done}/{checked_total} source(s) · {ok_cnt} available"
                ));
            }
            if let Some(elapsed) = self.search_elapsed_ms {
                let sec = elapsed as f64 / 1000.0;
                meta_parts.push(if elapsed >= 1000 {
                    format!("{sec:.1}s")
                } else {
                    format!("{elapsed} ms")
                });
            }
            if timed_out_cnt > 0 {
                meta_parts.push(tr_format!(
                    "{timed_out_cnt} 个超时跳过",
                    "{timed_out_cnt} 個逾時略過",
                    "{timed_out_cnt} timed out"
                ));
            }
            if unavailable_cnt > 0 {
                meta_parts.push(tr_format!(
                    "{unavailable_cnt} 个不可用",
                    "{unavailable_cnt} 個無法使用",
                    "{unavailable_cnt} unavailable"
                ));
            }
        }
        let meta_summary = meta_parts.join(" · ");

        let bar_w = ((viewport_width - STAGE_PAD_X * 2. - 28.).max(240.) * ratio).round();
        let banner = div()
            .rounded(px(CONTROL_RADIUS + 2.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(14.))
                    .py(px(10.))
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
                            .when(self.search_loading, |row| {
                                row.child(widgets::dot(theme::accent(), 7.))
                            })
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(headline),
                            )
                            .when(!meta_summary.is_empty(), |row| {
                                row.child(
                                    widgets::mono(div())
                                        .text_size(px(12.))
                                        .text_color(theme::ink_3())
                                        .child(meta_summary),
                                )
                            }),
                    )
                    .child(
                        Button::new(
                            "vid-search-back-wall",
                            tr!("返回目录", "返回目錄", "Back to catalog"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_inpage_search(window, cx);
                        })),
                    ),
            )
            // 流式检索实时进度细轨
            .when(self.search_loading, |card| {
                card.child(
                    div()
                        .w_full()
                        .h(px(2.))
                        .bg(theme::sunken())
                        .child(div().h_full().w(px(bar_w)).bg(theme::accent())),
                )
            });

        let cols = grid_cols_for_width(viewport_width);
        let poster_h = poster_height_for(viewport_width, cols);

        let grid_el = if self.search_loading && works.is_empty() && magnets.is_empty() {
            render_skeleton_poster_grid(cols, poster_h, 2).into_any_element()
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
                            "可尝试简化关键词，或在搜索框右侧切换为「全部片源」范围重试",
                            "可嘗試簡化關鍵字，或在搜尋框右側切換為「全部片源」範圍重試",
                            "Try a shorter keyword or switch search scope to All Sources."
                        )),
                )
                .into_any_element()
        } else {
            self.render_virtualized_poster_grid(
                &works,
                VirtualGridLayout {
                    cols,
                    poster_h,
                    meta_h: 90.,
                    is_search_mode: true,
                    viewport_height,
                    header_offset_px: 64.,
                    enable_infinite_prefetch: false,
                },
                places,
                cx,
            )
            .into_any_element()
        };

        let magnet_block = (!magnets.is_empty()).then(|| {
            let spec_filter = self.search_magnet_spec_filter.as_deref();
            let active_sort = self.search_magnet_sort;
            let filtered = filter_and_sort_magnets(&magnets, spec_filter, active_sort);
            let total_all = magnets.len();
            let total_filtered = filtered.len();
            let limit = self.search_magnet_limit.max(DEFAULT_MAGNET_RENDER_LIMIT);
            let shown_count = total_filtered.min(limit);
            let remaining = total_filtered.saturating_sub(shown_count);
            let has_cloud = self.has_cloud_offload_plugin(cx);

            let specs: [(Option<&'static str>, &'static str); 5] = [
                (None, tr!("全部", "全部", "All")),
                (Some("4K"), "4K UHD"),
                (Some("1080P"), "1080P"),
                (Some("REMUX"), tr!("原盘 REMUX", "原盤 REMUX", "REMUX")),
                (Some("SUB"), tr!("中字", "中字", "Chinese Sub")),
            ];
            let sort_options: [(MagnetSortOrder, &'static str); 3] = [
                (
                    MagnetSortOrder::Seeders,
                    tr!("做种健康度", "做種健康度", "Seeders"),
                ),
                (
                    MagnetSortOrder::Size,
                    tr!("文件体积", "檔案大小", "Size"),
                ),
                (
                    MagnetSortOrder::Published,
                    tr!("发布时间", "發佈時間", "Published"),
                ),
            ];

            let header_toolbar = div()
                .pt(px(8.))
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
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(if spec_filter.is_some() {
                                    tr_format!(
                                        "关联磁力资源 ({total_filtered}/{total_all})",
                                        "關聯磁力資源 ({total_filtered}/{total_all})",
                                        "Matching Magnets ({total_filtered}/{total_all})"
                                    )
                                } else {
                                    tr_format!(
                                        "关联磁力资源 ({total_all})",
                                        "關聯磁力資源 ({total_all})",
                                        "Matching Magnets ({total_all})"
                                    )
                                }),
                        )
                        .children(specs.into_iter().enumerate().map(|(s_idx, (code, label))| {
                            let on = spec_filter == code;
                            let code_owned = code.map(str::to_owned);
                            div()
                                .id(SharedString::from(format!("vid-qbt-spec-{s_idx}")))
                                .h(px(25.))
                                .px(px(9.5))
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
                                .text_size(px(11.5))
                                .text_color(if on { theme::accent() } else { theme::ink_2() })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.search_magnet_spec_filter = code_owned.clone();
                                    this.search_magnet_limit = DEFAULT_MAGNET_RENDER_LIMIT;
                                    cx.notify();
                                }))
                                .child(label)
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(tr!("排序：", "排序：", "Sort:")),
                        )
                        .children(sort_options.into_iter().enumerate().map(
                            |(o_idx, (order, label))| {
                                let on = active_sort == order;
                                div()
                                    .id(SharedString::from(format!("vid-qbt-sort-{o_idx}")))
                                    .h(px(25.))
                                    .px(px(9.))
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
                                    .text_size(px(11.5))
                                    .text_color(if on { theme::accent() } else { theme::ink_2() })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.search_magnet_sort = order;
                                        cx.notify();
                                    }))
                                    .child(label)
                            },
                        )),
                );

            let rows: Vec<AnyElement> = filtered
                .into_iter()
                .take(limit)
                .enumerate()
                .map(|(idx, item)| {
                    let tags = extract_release_tags(&item.name);
                    let dl_item = item.clone();
                    let st_item = item.clone();
                    let cloud_item = item.clone();
                    let files_item = item.clone();
                    let hash_for_all = item.infohash.clone();
                    let expanded = self.search_magnet_expanded_files.get(&item.infohash);
                    let show_all_files = self
                        .search_magnet_expanded_all_files
                        .contains(&item.infohash);
                    let loading_files = self.search_magnet_loading_files_hash.as_deref()
                        == Some(item.infohash.as_str());
                    let pub_date = item
                        .published_at
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(16).collect::<String>());

                    div()
                        .px(px(14.))
                        .py(px(11.))
                        .rounded(px(CONTROL_RADIUS + 2.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .flex()
                        .flex_col()
                        .gap(px(9.))
                        .child(
                            div()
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
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(13.2))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme::ink())
                                                .child(item.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(8.))
                                                .children(tags.into_iter().enumerate().map(
                                                    |(ti, t)| {
                                                        let accent_tag = ti == 0;
                                                        div()
                                                            .px(px(6.5))
                                                            .py(px(1.))
                                                            .rounded(px(5.))
                                                            .border_1()
                                                            .border_color(if accent_tag {
                                                                theme::alpha(theme::accent(), 0.42)
                                                            } else {
                                                                theme::rule()
                                                            })
                                                            .bg(if accent_tag {
                                                                theme::alpha(theme::accent(), 0.12)
                                                            } else {
                                                                theme::sunken()
                                                            })
                                                            .text_size(px(10.8))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(if accent_tag {
                                                                theme::accent()
                                                            } else {
                                                                theme::ink_2()
                                                            })
                                                            .child(t)
                                                    },
                                                ))
                                                .child(
                                                    widgets::mono(div())
                                                        .text_size(px(11.8))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(theme::ink())
                                                        .child(format::bytes(item.size)),
                                                )
                                                .child(render_seeder_signal(item.seeders))
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(theme::ink_3())
                                                        .child(tr_format!(
                                                            "{} 个磁力源命中",
                                                            "{} 個磁力源命中",
                                                            "{} source(s)",
                                                            item.hit_sources.len()
                                                        )),
                                                )
                                                .when_some(pub_date, |meta, dt| {
                                                    meta.child(
                                                        widgets::mono(div())
                                                            .text_size(px(11.2))
                                                            .text_color(theme::ink_3())
                                                            .child(dt),
                                                    )
                                                })
                                                .when(
                                                    item.files_count.is_some_and(|c| c > 0),
                                                    |meta| {
                                                        meta.child(
                                                            div()
                                                                .id(SharedString::from(format!(
                                                                    "vid-qbt-files-{idx}"
                                                                )))
                                                                .text_size(px(11.5))
                                                                .text_color(theme::ink_2())
                                                                .underline()
                                                                .hover(|s| {
                                                                    s.text_color(theme::accent())
                                                                })
                                                                .cursor_pointer()
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.load_search_magnet_files(
                                                                            files_item.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child(if loading_files {
                                                                    tr!(
                                                                        "读取文件中…",
                                                                        "讀取檔案中…",
                                                                        "Loading files…"
                                                                    )
                                                                    .to_owned()
                                                                } else {
                                                                    tr_format!(
                                                                        "{} 个文件",
                                                                        "{} 個檔案",
                                                                        "{} files",
                                                                        item.files_count
                                                                            .unwrap_or(0)
                                                                    )
                                                                }),
                                                        )
                                                    },
                                                ),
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
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.enqueue_magnet_item(
                                                        st_item.clone(),
                                                        true,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                        .child(
                                            Button::new(
                                                SharedString::from(format!("vid-qbt-dl-{idx}")),
                                                tr!("↓ 下载", "↓ 下載", "↓ Download"),
                                                Kind::Primary,
                                            )
                                            .size(Size::Small)
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.enqueue_magnet_item(
                                                        dl_item.clone(),
                                                        false,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                        .when(has_cloud, |acts| {
                                            acts.child(
                                                Button::new(
                                                    SharedString::from(format!(
                                                        "vid-qbt-cloud-{idx}"
                                                    )),
                                                    tr!("☁ 云离线", "☁ 雲離線", "☁ Cloud"),
                                                    Kind::Secondary,
                                                )
                                                .size(Size::Small)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.offload_magnet_item(
                                                        cloud_item.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        }),
                                ),
                        )
                        .when_some(expanded, |card, files| {
                            let file_cap = if show_all_files { files.len() } else { 16 };
                            let hidden_files = files.len().saturating_sub(file_cap);
                            card.child(
                                div()
                                    .pt(px(8.))
                                    .border_t_1()
                                    .border_color(theme::rule())
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .children(files.iter().take(file_cap).map(|f| {
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(10.))
                                            .text_size(px(11.4))
                                            .text_color(theme::ink_3())
                                            .child(div().truncate().child(f.path.clone()))
                                            .child(
                                                widgets::mono(div())
                                                    .flex_none()
                                                    .child(format::bytes(f.size)),
                                            )
                                    }))
                                    .when(hidden_files > 0, |col| {
                                        let total_f = files.len();
                                        col.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "vid-qbt-files-all-{idx}"
                                                )))
                                                .pt(px(2.))
                                                .text_size(px(11.4))
                                                .text_color(theme::accent())
                                                .hover(|s| s.underline())
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.search_magnet_expanded_all_files
                                                        .insert(hash_for_all.clone());
                                                    cx.notify();
                                                }))
                                                .child(tr_format!(
                                                    "展开全部 {total_f} 个文件（还有 {hidden_files} 个）",
                                                    "展開全部 {total_f} 個檔案（還有 {hidden_files} 個）",
                                                    "Show all {total_f} files ({hidden_files} more)"
                                                )),
                                        )
                                    }),
                            )
                        })
                        .into_any_element()
                })
                .collect();

            let empty_filter_hint = rows.is_empty().then(|| {
                div()
                    .py(px(28.))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "当前规格筛选下无匹配的磁力资源",
                        "目前規格篩選下無符合的磁力資源",
                        "No magnet releases match the selected filter"
                    ))
            });

            let more_footer = (remaining > 0).then(|| {
                div()
                    .pt(px(4.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .when(remaining > MAGNET_RENDER_PAGE_STEP, |row| {
                        let step = MAGNET_RENDER_PAGE_STEP;
                        row.child(
                            Button::new(
                                "vid-qbt-show-more",
                                tr_format!(
                                    "显示更多 (+{step})",
                                    "顯示更多 (+{step})",
                                    "Show more (+{step})"
                                ),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.search_magnet_limit = this
                                    .search_magnet_limit
                                    .max(DEFAULT_MAGNET_RENDER_LIMIT)
                                    .saturating_add(step);
                                cx.notify();
                            })),
                        )
                    })
                    .child(
                        Button::new(
                            "vid-qbt-expand-all",
                            tr_format!(
                                "展开全部 {total_filtered} 条（剩余 {remaining} 条）",
                                "展開全部 {total_filtered} 條（剩餘 {remaining} 條）",
                                "Show all {total_filtered} ({remaining} more)"
                            ),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.search_magnet_limit = total_filtered;
                            cx.notify();
                        })),
                    )
            });

            div()
                .flex()
                .flex_col()
                .gap(px(9.))
                .child(header_toolbar)
                .children(empty_filter_hint)
                .children(rows)
                .children(more_footer)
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
            .children(magnet_block)
    }

    fn render_followed_works_stage(
        &mut self,
        viewport_width: f32,
        viewport_height: f32,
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
        let cols = grid_cols_for_width(viewport_width);
        let poster_h = poster_height_for(viewport_width, cols);
        self.render_virtualized_poster_grid(
            &synthetic,
            VirtualGridLayout {
                cols,
                poster_h,
                meta_h: 62.,
                is_search_mode: false,
                viewport_height,
                header_offset_px: 0.,
                enable_infinite_prefetch: false,
            },
            places,
            cx,
        )
    }

    fn render_poster_wall_body(
        &mut self,
        viewport_width: f32,
        viewport_height: f32,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let works = Arc::clone(&self.wall_works_arc);
        let cols = grid_cols_for_width(viewport_width);
        let poster_h = poster_height_for(viewport_width, cols);

        // 切源/切分类或首屏加载中：展示 2 满行 2:3 暗场骨架网格，彻底消除白字空屏闪烁
        if self.wall_loading && works.is_empty() {
            return render_skeleton_poster_grid(cols, poster_h, 2);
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
                .child(widgets::error_text(localize_source_failure_reason(&err)).text_size(px(13.)))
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
            // 严禁吞掉片源故障错误：优先检视 wall_statuses，如实向用户披露连接失败、超时或停服原因
            let any_ok = self
                .wall_statuses
                .iter()
                .any(|s| matches!(s.state, SourceQueryState::Ok { .. }));
            let first_failure = (!any_ok).then(|| {
                self.wall_statuses.iter().find_map(|s| match &s.state {
                    SourceQueryState::Failed { message } => Some((
                        s.source_name.clone(),
                        localize_source_failure_reason(message),
                    )),
                    SourceQueryState::TimedOut { timeout_ms } => Some((
                        s.source_name.clone(),
                        tr_format!(
                            "请求超时（>{timeout_ms} ms），片源服务器响应过慢或暂时不可达",
                            "請求逾時（>{timeout_ms} ms），片源伺服器回應過慢或暫時無法連線",
                            "Timed out (>{timeout_ms} ms); source is unreachable or too slow"
                        ),
                    )),
                    SourceQueryState::CircuitOpen { .. } => Some((
                        s.source_name.clone(),
                        tr!(
                            "该片源连续请求失败，已自动暂停连接以保护浏览速度",
                            "該片源連續請求失敗，已自動暫停連線以保護瀏覽速度",
                            "Source failed repeatedly and is temporarily paused"
                        )
                        .to_owned(),
                    )),
                    SourceQueryState::Pending | SourceQueryState::Ok { .. } => None,
                })
            });

            if let Some(Some((src_name, reason))) = first_failure {
                let has_selected_inst = self.source_filter.is_some();
                return div()
                    .py(px(64.))
                    .px(px(24.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(widgets::dot(theme::warn(), 8.))
                            .child(
                                div()
                                    .text_size(px(15.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(tr_format!(
                                        "片源「{src_name}」当前不可用",
                                        "片源「{src_name}」目前無法使用",
                                        "Source \"{src_name}\" is unavailable"
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .max_w(px(520.))
                            .text_center()
                            .text_size(px(12.8))
                            .line_height(px(19.5))
                            .text_color(theme::ink_3())
                            .child(reason),
                    )
                    .child(
                        div()
                            .pt(px(4.))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "vid-wall-retry-source",
                                    tr!("重试连接", "重試連線", "Retry"),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.retry_current_source(cx);
                                    },
                                )),
                            )
                            .when(has_selected_inst, |row| {
                                row.child(
                                    Button::new(
                                        "vid-wall-disable-source",
                                        tr!("停用此片源", "停用此片源", "Disable source"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.disable_current_source(cx);
                                        },
                                    )),
                                )
                            })
                            .child(
                                Button::new(
                                    "vid-wall-switch-source",
                                    tr!("切换其他片源", "切換其他片源", "Switch source"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.toggle_source_dropdown(window, cx);
                                    },
                                )),
                            ),
                    );
            }

            let active_filter_label = self.active_category_display_label();
            let has_selected_inst = self.source_filter.is_some();
            let (title, hint) = match &active_filter_label {
                Some(label) => (
                    tr_format!(
                        "该片源的「{label}」下暂无收录作品",
                        "該片源的「{label}」下暫無收錄作品",
                        "No titles listed under \"{label}\""
                    ),
                    tr!(
                        "上游片源此分类当前返回 0 条记录，可切换同组其他分类或查看全部作品",
                        "上游片源此分類目前回傳 0 筆記錄，可切換同組其他分類或檢視全部作品",
                        "This source currently returns 0 items for this category."
                    )
                    .to_owned(),
                ),
                None => (
                    tr!(
                        "该片源接口在线，但当前片库为空（0 部作品）",
                        "該片源介面線上，但目前片庫為空（0 部作品）",
                        "Source is online but returned 0 titles"
                    )
                    .to_owned(),
                    tr!(
                        "该片源可能已清空内容或仅支持特定分类，可切换其他片源或停用此源",
                        "該片源可能已清空內容或僅支援特定分類，可切換其他片源或停用此源",
                        "This source may be empty; try switching or disabling it."
                    )
                    .to_owned(),
                ),
            };
            return div()
                .py(px(64.))
                .px(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink_2())
                        .child(title),
                )
                .child(
                    div()
                        .max_w(px(480.))
                        .text_center()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(hint),
                )
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .when(active_filter_label.is_some(), |row| {
                            row.child(
                                Button::new(
                                    "vid-wall-reset-filters",
                                    tr!(
                                        "查看该片源全部",
                                        "檢視該片源全部",
                                        "Show all in this source"
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.reset_all_filters(window, cx);
                                    },
                                )),
                            )
                        })
                        .when(active_filter_label.is_none(), |row| {
                            row.child(
                                Button::new(
                                    "vid-wall-reload-empty",
                                    tr!("重新加载", "重新載入", "Reload"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.refresh_wall(cx);
                                    },
                                )),
                            )
                            .when(has_selected_inst, |row| {
                                row.child(
                                    Button::new(
                                        "vid-wall-disable-empty-source",
                                        tr!("停用此片源", "停用此片源", "Disable source"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.disable_current_source(cx);
                                        },
                                    )),
                                )
                            })
                        })
                        .child(
                            Button::new(
                                "vid-wall-empty-switch-source",
                                tr!("切换其他片源", "切換其他片源", "Switch source"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_source_dropdown(window, cx);
                                },
                            )),
                        ),
                );
        }

        let grid = self.render_virtualized_poster_grid(
            &works,
            VirtualGridLayout {
                cols,
                poster_h,
                meta_h: 62.,
                is_search_mode: false,
                viewport_height,
                header_offset_px: 0.,
                enable_infinite_prefetch: true,
            },
            places,
            cx,
        );

        let footer = div()
            .pt(px(14.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                widgets::mono(div())
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr_format!(
                        "已加载 {} 部作品",
                        "已載入 {} 部作品",
                        "Loaded {} titles",
                        works.len()
                    )),
            )
            .when(self.wall_has_more, |bar| {
                bar.child(
                    Button::new(
                        "vid-wall-load-more",
                        if self.wall_loading_more {
                            tr!("正在加载下一页…", "正在載入下一頁…", "Loading next page…")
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
                        .child(tr!("已浏览至末尾", "已瀏覽至末尾", "End of catalog")),
                )
            });

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(grid)
            .child(footer)
    }

    /// 按行视口虚拟化海报网格：
    /// 每帧仅构建并向图片缓存请求可见视口 ± 3 行缓冲区内的海报，彻底根绝百图/千图内存与网络风暴，
    /// 并在滚动距底 2 行时自动静默预取下一页。
    fn render_virtualized_poster_grid(
        &mut self,
        works: &[MergedVideoWork],
        layout: VirtualGridLayout,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let cols = layout.cols.max(1);
        let total_rows = works.len().div_ceil(cols);
        if total_rows == 0 {
            return div();
        }
        let row_stride = layout.poster_h + 8. + layout.meta_h + ROW_GAP;
        let scroll_y = (-f32::from(self.wall_scroll.offset().y)).max(0.);
        let visible_h = (layout.viewport_height - 150.).max(420.);

        let rel_top = (scroll_y - layout.header_offset_px).max(0.);
        let rel_bot = (scroll_y + visible_h - layout.header_offset_px).max(0.);
        let first_vis = (rel_top / row_stride).floor() as usize;
        let last_vis = (rel_bot / row_stride).ceil() as usize;

        let first_row = first_vis
            .saturating_sub(VIRTUAL_BUFFER_ROWS)
            .min(total_rows);
        let last_row = (last_vis + VIRTUAL_BUFFER_ROWS).min(total_rows);

        if layout.enable_infinite_prefetch
            && scroll_y > 0.
            && !self.wall_prefetch_paused
            && last_vis + 2 >= total_rows
            && self.wall_has_more
            && !self.wall_loading
            && !self.wall_loading_more
        {
            self.schedule_wall_prefetch(cx);
        }

        let top_spacer_h = (first_row as f32) * row_stride;
        let bottom_spacer_h = (total_rows.saturating_sub(last_row) as f32) * row_stride;

        let mut rows: Vec<AnyElement> = Vec::with_capacity(last_row.saturating_sub(first_row));
        for row_idx in first_row..last_row {
            let start = row_idx * cols;
            let end = (start + cols).min(works.len());
            let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
            for (offset, work) in works[start..end].iter().enumerate() {
                cells.push(self.render_poster_card(start + offset, work, &layout, places, cx));
            }
            while cells.len() < cols {
                cells.push(div().flex_1().min_w_0().into_any_element());
            }
            rows.push(
                div()
                    .w_full()
                    .pb(px(ROW_GAP))
                    .flex()
                    .items_start()
                    .gap(px(GRID_GAP))
                    .children(cells)
                    .into_any_element(),
            );
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .when(top_spacer_h > 0.5, |col| {
                col.child(div().w_full().h(px(top_spacer_h)))
            })
            .children(rows)
            .when(bottom_spacer_h > 0.5, |col| {
                col.child(div().w_full().h(px(bottom_spacer_h)))
            })
    }

    fn render_poster_card(
        &self,
        idx: usize,
        work: &MergedVideoWork,
        layout: &VirtualGridLayout,
        places: &mut PlacesState,
        cx: &Context<Self>,
    ) -> AnyElement {
        let poster_h = layout.poster_h;
        let meta_h = layout.meta_h;
        let is_search_mode = layout.is_search_mode;
        let kind_label = localize_kind_code(&work.kind);
        let poster_el: AnyElement = match work.poster.as_deref() {
            Some(url) => match places.query_or_queue_image(url) {
                ImageSlotState::Ready(image) => img(image)
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element(),
                ImageSlotState::Loading => render_poster_loading_skeleton(),
                ImageSlotState::Failed => render_film_poster_placeholder(
                    &work.title,
                    work.year,
                    &kind_label,
                    &work.merge_key,
                ),
            },
            None => {
                render_film_poster_placeholder(&work.title, work.year, &kind_label, &work.merge_key)
            }
        };

        let src_count = work.sources.len().max(1);
        let mut left_sub_parts = Vec::new();
        left_sub_parts.push(kind_label.clone());
        if let Some(year) = work.year {
            left_sub_parts.push(year.to_string());
        }
        let left_sub = left_sub_parts.join(" · ");

        // 浏览态右侧仅以中性色展示地区；搜索态多源命中以柔和琥珀强调色标出 `N 个片源`
        let right_sub: Option<(String, bool)> = if is_search_mode && src_count > 1 {
            Some((
                tr_format!(
                    "{src_count} 个片源",
                    "{src_count} 個片源",
                    "{src_count} sources"
                ),
                true,
            ))
        } else {
            work.region
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(|r| (r.to_owned(), false))
        };

        let rating_pill = display_rating(work.rating.as_deref()).map(|r| {
            widgets::mono(div())
                .absolute()
                .top(px(8.))
                .right(px(8.))
                .px(px(6.5))
                .py(px(2.))
                .rounded(px(6.))
                .border_1()
                .border_color(theme::alpha(theme::ink(), 0.14))
                .bg(theme::alpha(theme::moon(), 0.80))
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
                    .bg(theme::alpha(theme::moon(), 0.82))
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

        let is_adult_only_work = self.show_adult
            && is_search_mode
            && !work.sources.is_empty()
            && work.sources.iter().all(|s| {
                self.video_instances
                    .iter()
                    .any(|i| i.id == s.instance_id && i.is_adult)
            });

        let search_chips = is_search_mode.then(|| {
            let max_visible = if is_adult_only_work { 2 } else { 3 };
            let mut chips: Vec<AnyElement> = Vec::with_capacity(max_visible + 2);
            if is_adult_only_work {
                let rose: gpui_kit::Hsla = rgb(0xE87A8D).into();
                chips.push(
                    widgets::mono(div())
                        .flex_none()
                        .px(px(4.5))
                        .py(px(1.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(theme::alpha(rose, 0.38))
                        .bg(theme::alpha(rose, 0.12))
                        .text_size(px(9.8))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rose)
                        .child("18+")
                        .into_any_element(),
                );
            }
            for src in work.sources.iter().take(max_visible) {
                chips.push(
                    div()
                        .max_w(px(76.))
                        .px(px(5.5))
                        .py(px(1.5))
                        .rounded(px(4.5))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::wash())
                        .text_size(px(10.2))
                        .text_color(theme::ink_3())
                        .truncate()
                        .child(src.instance_name.clone())
                        .into_any_element(),
                );
            }
            let extra = work.sources.len().saturating_sub(max_visible);
            if extra > 0 {
                chips.push(
                    widgets::mono(div())
                        .flex_none()
                        .px(px(5.))
                        .py(px(1.5))
                        .rounded(px(4.5))
                        .border_1()
                        .border_color(theme::alpha(theme::accent(), 0.34))
                        .bg(theme::alpha(theme::accent(), 0.10))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::accent())
                        .child(format!("+{extra}"))
                        .into_any_element(),
                );
            }
            div()
                .mt(px(3.))
                .flex()
                .items_center()
                .gap(px(4.))
                .overflow_hidden()
                .children(chips)
        });

        let work_click = work.clone();
        let work_key = work.clone();
        div()
            .id(SharedString::from(format!("vid-poster-card-{idx}")))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .on_key_down(cx.listener(move |this, event, _, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.open_work(work_key.clone(), WorkDetailTab::Online, cx);
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_work(work_click.clone(), WorkDetailTab::Online, cx);
            }))
            // 严格 2:3 电影海报画框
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
                    .child(poster_el)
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
                                    linear_color_stop(theme::alpha(theme::moon(), 0.90), 1.),
                                ))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.4))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::alpha(theme::ink(), 0.92))
                                        .child(cap),
                                ),
                        )
                    }),
            )
            // 固定总高容器（保障虚拟滚动行高 100% 精确），内部标题自然高度紧贴副标题
            .child(
                div()
                    .h(px(meta_h))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .px(px(2.))
                    .child(
                        div()
                            .flex_none()
                            .h(px(37.))
                            .overflow_hidden()
                            .line_clamp(2)
                            .text_size(px(13.2))
                            .line_height(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(work.title.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .text_size(px(11.4))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme::ink_3())
                                    .child(left_sub),
                            )
                            .when_some(right_sub, |row, (txt, is_accent)| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .max_w(px(72.))
                                        .truncate()
                                        .text_color(if is_accent {
                                            theme::accent()
                                        } else {
                                            theme::ink_3()
                                        })
                                        .child(txt),
                                )
                            }),
                    )
                    .children(search_chips),
            )
            .into_any_element()
    }
}

/// 海报封面下载解码中（`ImageSlotState::Loading`）的黑曜石暗场骨架卡：
/// 纯粹微光暗场材质，绝不叠杂物横杠与底部集数字幕冲突，也严禁误显「暂无封面」。
pub(super) fn render_poster_loading_skeleton() -> AnyElement {
    div()
        .size_full()
        .bg(linear_gradient(
            150.,
            linear_color_stop(rgb(0x161920), 0.),
            linear_color_stop(rgb(0x1E232D), 1.),
        ))
        .into_any_element()
}

/// 切源 / 切分类 / 流式检索首屏等待时的 2 满行 `2:3` 暗场骨架海报网格。
fn render_skeleton_poster_grid(cols: usize, poster_h: f32, rows_count: usize) -> Div {
    let mut rows: Vec<AnyElement> = Vec::with_capacity(rows_count);
    for _ in 0..rows_count {
        let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
        for _ in 0..cols {
            cells.push(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .w_full()
                            .h(px(poster_h))
                            .rounded(px(12.))
                            .border_1()
                            .border_color(theme::rule())
                            .overflow_hidden()
                            .child(render_poster_loading_skeleton()),
                    )
                    .child(
                        div()
                            .h(px(58.))
                            .px(px(2.))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .w(px(120.))
                                    .h(px(12.))
                                    .rounded(px(4.))
                                    .bg(theme::alpha(theme::ink(), 0.08)),
                            )
                            .child(
                                div()
                                    .w(px(76.))
                                    .h(px(10.))
                                    .rounded(px(4.))
                                    .bg(theme::alpha(theme::ink(), 0.05)),
                            ),
                    )
                    .into_any_element(),
            );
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
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(ROW_GAP))
        .children(rows)
}

/// 高级 35mm 胶片齿孔 + 双环光学星盘无封面艺术占位卡（仅在确实无封面或拉取失败时渲染）。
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
        (0x131720, 0x1D2432),
        (0x17151C, 0x24202C),
        (0x12191C, 0x1B262B),
        (0x1B1714, 0x2A231E),
        (0x141722, 0x202636),
        (0x191518, 0x272025),
    ];
    let (top_hex, bot_hex) = PALETTES[(hash as usize) % PALETTES.len()];
    let trimmed_title = title.trim();
    let emblem_char = trimmed_title
        .chars()
        .find(|c| c.is_alphabetic())
        .or_else(|| trimmed_title.chars().find(|c| c.is_alphanumeric()))
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| tr!("影", "影", "V").to_owned());
    let meta = match year {
        Some(y) => format!("{y} · {kind_label}"),
        None => kind_label.to_owned(),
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

fn localize_source_failure_reason(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return tr!(
            "片源服务器暂时无法连接，请稍后重试或切换其他片源",
            "片源伺服器暫時無法連線，請稍後重試或切換其他片源",
            "Source server is currently unreachable; retry later or switch sources"
        )
        .to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("被对端断开")
        || trimmed.contains("被重置")
        || lower.contains("eof occurred")
        || lower.contains("ssleoferror")
        || lower.contains("connection reset")
    {
        return tr!(
            "片源连接被远端服务器断开（站点可能已停服或拒绝访问）",
            "片源連線被遠端伺服器中斷（站點可能已停服或拒絕存取）",
            "Connection closed by remote server (the source may be offline or blocking requests)"
        )
        .to_owned();
    }
    if trimmed.contains("超时") || lower.contains("timed out") || lower.contains("timeout") {
        return tr!(
            "连接片源服务器超时，请稍后重试或切换其他片源",
            "連線片源伺服器逾時，請稍後重試或切換其他片源",
            "Connection to source server timed out; retry later or switch sources"
        )
        .to_owned();
    }
    if trimmed.contains("无法解析")
        || lower.contains("nodename nor servname")
        || lower.contains("name or service not known")
        || lower.contains("getaddrinfo")
    {
        return tr!(
            "无法解析该片源域名（域名可能已失效或当前网络不可达）",
            "無法解析該片源網域（網域可能已失效或目前網路無法連線）",
            "Could not resolve source domain (domain may have expired or network is offline)"
        )
        .to_owned();
    }
    if lower.contains("certificate_verify_failed")
        || lower.contains("_ssl.c")
        || lower.contains("ssl:")
        || lower.contains("tls")
    {
        return tr!(
            "片源 HTTPS 证书校验失败或加密连接异常",
            "片源 HTTPS 憑證校驗失敗或加密連線異常",
            "HTTPS certificate verification or TLS handshake failed for this source"
        )
        .to_owned();
    }
    if lower.contains("http 403") || lower.contains("status 403") || lower.contains(" 403") {
        return tr!(
            "片源服务器拒绝访问（HTTP 403）",
            "片源伺服器拒絕存取（HTTP 403）",
            "Access denied by source server (HTTP 403)"
        )
        .to_owned();
    }
    if lower.contains("http 404") || lower.contains("status 404") || lower.contains(" 404") {
        return tr!(
            "片源接口地址不存在（HTTP 404）",
            "片源介面位址不存在（HTTP 404）",
            "Source endpoint not found (HTTP 404)"
        )
        .to_owned();
    }
    if lower.contains("http 5")
        || lower.contains(" 500")
        || lower.contains(" 502")
        || lower.contains(" 503")
        || lower.contains(" 504")
    {
        return tr!(
            "片源服务器暂时故障（HTTP 5xx）",
            "片源伺服器暫時故障（HTTP 5xx）",
            "Source server error (HTTP 5xx)"
        )
        .to_owned();
    }
    if trimmed.contains("不是有效 JSON")
        || trimmed.contains("不是合法 XML")
        || trimmed.contains("解析失败")
    {
        return tr!(
            "片源返回内容格式异常（接口可能已失效或被网页验证拦截）",
            "片源回傳內容格式異常（介面可能已失效或被網頁驗證攔截）",
            "Invalid response format from source (endpoint may be defunct or behind a challenge page)"
        )
        .to_owned();
    }
    trimmed.to_owned()
}

fn followed_to_merged_work(fw: &FollowedWork) -> MergedVideoWork {
    let ep_count = fw.unique_episode_count();
    let badge = if fw.new_episodes_count > 0 {
        Some(tr_format!(
            "有 {} 集新更新",
            "有 {} 集新更新",
            "{} new episode(s)",
            fw.new_episodes_count
        ))
    } else if ep_count > 0 {
        Some(tr_format!(
            "已更新至 {} 集",
            "已更新至 {} 集",
            "{} episodes",
            ep_count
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
        episodes_total: u32::try_from(ep_count).ok(),
        rating: None,
        update_badge: badge,
        identities: fw.identities.clone(),
        is_fuzzy_match: false,
        is_split: false,
        is_following: true,
        sources: fw.sources.clone(),
    }
}
