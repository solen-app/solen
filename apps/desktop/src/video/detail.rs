//! 电影感影视作品详情页：
//! - 点进即显已有封面（严格三态，加载中为暗场骨架）、标题与元信息，线路与分集骨架过渡；
//! - 主按钮与任意分集单击经自动切流直起内置无边框 `mpv` 在线秒播（左侧 3px 强调条 + `▶` 明确区分播放态）；
//! - 50–200+ 集长剧自动提供每 50 集分段选集范围条（`1–50`、`51–100`…）与正倒序切换；
//! - 批量多选模式下 Hero 主播放钮退居 Secondary，底部单行磨砂结算坞「加入下载队列」成为唯一 Primary CTA。

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Window, div, img, linear_color_stop, linear_gradient, px, rgb,
};
use solen_app::plugin::{VideoLine, VideoLineFormat};
use solen_app::{InstanceContractKind, MergedVideoWork, MergedWorkDetail};

use super::wall::{render_film_poster_placeholder, render_poster_loading_skeleton};
use super::{
    DEFAULT_MAGNET_RENDER_LIMIT, DETAIL_EPISODE_PAGE_SIZE, MAGNET_RENDER_PAGE_STEP,
    MagnetSortOrder, VideoState, WorkDetailTab, display_rating, episode_stream_key,
    filter_and_sort_magnets, localize_kind_code, magnet_has_chinese_sub_tag,
};
use crate::format;
use crate::places::PlacesState;
use crate::places::image_cache::ImageSlotState;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};

const DETAIL_PAD_X: f32 = 24.;

impl VideoState {
    pub(super) fn render_work_detail_stage(
        &mut self,
        viewport_width: f32,
        playing_remote_key: Option<&str>,
        places: &mut PlacesState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(work) = self.active_work.clone() else {
            return div();
        };
        let detail = self.detail_data.clone();
        let active_inst = self.active_source_instance_id.clone();
        let active_line = self.active_line_id.clone();
        let first_ep_target = detail.as_ref().and_then(|d| {
            let group = active_inst
                .as_deref()
                .and_then(|id| d.source_groups.iter().find(|g| g.source.instance_id == id))
                .or_else(|| d.source_groups.iter().find(|g| !g.lines.is_empty()))?;
            let line = active_line
                .as_deref()
                .and_then(|lid| group.lines.iter().find(|l| l.id == lid))
                .or_else(|| group.lines.first())?;
            let ep = line.episodes.first()?;
            Some((
                group.source.instance_id.clone(),
                line.id.clone(),
                ep.id.clone(),
                ep.name.clone(),
            ))
        });

        let total_episodes = detail
            .as_ref()
            .and_then(|d| {
                let group = active_inst
                    .as_deref()
                    .and_then(|id| d.source_groups.iter().find(|g| g.source.instance_id == id))
                    .or_else(|| d.source_groups.first())?;
                let line = active_line
                    .as_deref()
                    .and_then(|lid| group.lines.iter().find(|l| l.id == lid))
                    .or_else(|| group.lines.first())?;
                Some(line.episodes.len())
            })
            .unwrap_or(0);

        let magnet_count = self.magnet_state.items.len();
        let hero = self.render_detail_hero(&work, first_ep_target.as_ref(), places, cx);
        let tabs_bar = self.render_detail_tabs_bar(total_episodes, magnet_count, cx);
        let tab_body = match self.work_tab {
            WorkDetailTab::Online => self.render_online_episodes_section(
                detail.as_deref(),
                viewport_width,
                playing_remote_key,
                cx,
            ),
            WorkDetailTab::Magnet => self.render_magnet_resources_section(cx),
        };
        let batch_dock = (self.work_tab == WorkDetailTab::Online && self.batch_mode)
            .then(|| self.render_batch_download_dock(window, cx));

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("vid-detail-scroll")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px(px(DETAIL_PAD_X))
                    .pt(px(16.))
                    .pb(px(if batch_dock.is_some() { 96. } else { 32. }))
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    .child(hero)
                    .child(tabs_bar)
                    .child(tab_body),
            )
            .children(batch_dock)
    }

    fn render_detail_hero(
        &self,
        work: &MergedVideoWork,
        first_ep: Option<&(String, String, String, String)>,
        places: &mut PlacesState,
        cx: &Context<Self>,
    ) -> Div {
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
        let src_count = work.sources.len();

        let top_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                Button::new(
                    "vid-detail-back-wall",
                    tr!("‹ 返回目录", "‹ 返回目錄", "‹ Back"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.back_to_wall(cx);
                })),
            )
            .when_some(work.identities.imdb.clone(), |bar, imdb| {
                bar.child(
                    widgets::mono(div())
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(format!("IMDb {imdb}")),
                )
            });

        let play_label = match first_ep {
            Some((_, _, _, ep_name)) => tr_format!(
                "▶ 立即播放 {ep_name}",
                "▶ 立即播放 {ep_name}",
                "▶ Play {ep_name}"
            ),
            None => tr!("▶ 立即播放", "▶ 立即播放", "▶ Play now").to_owned(),
        };
        let play_target = first_ep.cloned();

        let mut meta_items: Vec<AnyElement> = Vec::new();
        if let Some(rating) = display_rating(work.rating.as_deref()) {
            meta_items.push(
                widgets::mono(div())
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(theme::alpha(theme::accent(), 0.16))
                    .border_1()
                    .border_color(theme::alpha(theme::accent(), 0.36))
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::accent())
                    .child(format!("★ {rating}"))
                    .into_any_element(),
            );
        }
        if let Some(y) = work.year {
            meta_items.push(
                div()
                    .text_size(px(13.))
                    .text_color(theme::ink_2())
                    .child(y.to_string())
                    .into_any_element(),
            );
        }
        if let Some(region) = &work.region {
            meta_items.push(
                div()
                    .text_size(px(13.))
                    .text_color(theme::ink_2())
                    .child(region.clone())
                    .into_any_element(),
            );
        }
        meta_items.push(
            div()
                .text_size(px(13.))
                .text_color(theme::ink_2())
                .child(kind_label.clone())
                .into_any_element(),
        );
        if let Some(badge) = &work.update_badge {
            meta_items.push(
                div()
                    .text_size(px(13.))
                    .text_color(theme::ink_2())
                    .child(badge.clone())
                    .into_any_element(),
            );
        }
        if src_count > 1 {
            meta_items.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(12.5))
                    .text_color(theme::ink_3())
                    .child(tr_format!(
                        "已合并 {src_count} 个片源",
                        "已合併 {src_count} 個片源",
                        "Merged {src_count} sources"
                    ))
                    .child(
                        div()
                            .id("vid-detail-split-merge")
                            .text_color(theme::ink_2())
                            .underline()
                            .hover(|s| s.text_color(theme::accent()))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.split_active_work_merge(cx);
                            }))
                            .child(tr!("拆开", "拆開", "Split")),
                    )
                    .into_any_element(),
            );
        }

        // 批量多选模式下把 Hero 播放按钮降级为 Secondary，让沉底结算坞成为唯一主焦点
        let hero_play_kind = if self.batch_mode {
            Kind::Secondary
        } else {
            Kind::Primary
        };

        div()
            .p(px(22.))
            .rounded(px(CONTAINER_RADIUS + 4.))
            .border_1()
            .border_color(theme::rule())
            .bg(linear_gradient(
                145.,
                linear_color_stop(theme::alpha(theme::accent(), 0.06), 0.),
                linear_color_stop(theme::alpha(theme::moon(), 0.65), 1.),
            ))
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(top_bar)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(22.))
                    // 严格 2:3 电影海报（156 × 234）
                    .child(
                        div()
                            .flex_none()
                            .w(px(156.))
                            .h(px(234.))
                            .rounded(px(12.))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::sunken())
                            .overflow_hidden()
                            .shadow_md()
                            .child(poster_el),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .child(
                                div()
                                    .text_size(px(24.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme::ink())
                                    .child(work.title.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(10.))
                                    .children(meta_items),
                            )
                            .when_some(work.summary.clone(), |col, summary| {
                                let display_summary = truncate_summary_cleanly(&summary, 280);
                                col.child(
                                    div()
                                        .max_w(px(960.))
                                        .line_clamp(3)
                                        .text_size(px(13.2))
                                        .line_height(px(21.))
                                        .text_color(theme::ink_2())
                                        .child(display_summary),
                                )
                            })
                            .child(
                                div()
                                    .pt(px(4.))
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(
                                        Button::new(
                                            "vid-detail-play-hero",
                                            play_label,
                                            hero_play_kind,
                                        )
                                        .size(Size::Regular)
                                        .disabled(
                                            play_target.is_none()
                                                || self.resolving_episode_key.is_some(),
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                if let Some((inst, line, ep_id, ep_name)) =
                                                    play_target.clone()
                                                {
                                                    this.play_episode_online(
                                                        inst, line, ep_id, ep_name, cx,
                                                    );
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .id("vid-detail-follow-btn")
                                            .h(px(36.))
                                            .px(px(15.))
                                            .rounded(px(10.))
                                            .border_1()
                                            .border_color(if work.is_following {
                                                theme::alpha(theme::accent(), 0.5)
                                            } else {
                                                theme::outline()
                                            })
                                            .bg(if work.is_following {
                                                theme::alpha(theme::accent(), 0.14)
                                            } else {
                                                theme::wash()
                                            })
                                            .hover(|s| {
                                                s.bg(theme::hover()).text_color(theme::ink())
                                            })
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if work.is_following {
                                                theme::accent()
                                            } else {
                                                theme::ink()
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_follow_active_work(cx);
                                            }))
                                            .child(if work.is_following {
                                                tr!("★ 已追更", "★ 已追更", "★ Following")
                                            } else {
                                                tr!("☆ 追更", "☆ 追更", "☆ Follow")
                                            }),
                                    )
                                    .when(self.work_tab == WorkDetailTab::Online, |row| {
                                        row.child(
                                            div()
                                                .id("vid-detail-batch-btn")
                                                .h(px(36.))
                                                .px(px(15.))
                                                .rounded(px(10.))
                                                .border_1()
                                                .border_color(if self.batch_mode {
                                                    theme::alpha(theme::accent(), 0.5)
                                                } else {
                                                    theme::outline()
                                                })
                                                .bg(if self.batch_mode {
                                                    theme::alpha(theme::accent(), 0.14)
                                                } else {
                                                    theme::wash()
                                                })
                                                .hover(|s| {
                                                    s.bg(theme::hover()).text_color(theme::ink())
                                                })
                                                .flex()
                                                .items_center()
                                                .gap(px(6.))
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if self.batch_mode {
                                                    theme::accent()
                                                } else {
                                                    theme::ink()
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.batch_mode = !this.batch_mode;
                                                    if !this.batch_mode {
                                                        this.selected_episodes.clear();
                                                    }
                                                    cx.notify();
                                                }))
                                                .child(if self.batch_mode {
                                                    tr!("✕ 退出多选", "✕ 退出多選", "✕ Exit select")
                                                } else {
                                                    tr!(
                                                        "↓ 批量下载",
                                                        "↓ 批次下載",
                                                        "↓ Batch download"
                                                    )
                                                }),
                                        )
                                    }),
                            ),
                    ),
            )
    }

    /// 利落的底边高亮线 Underline Tab（在线选集 / 磁力资源）+ 右侧磁力规格快筛。
    fn render_detail_tabs_bar(
        &self,
        episodes_count: usize,
        magnet_count: usize,
        cx: &Context<Self>,
    ) -> Div {
        let right_slot = (self.work_tab == WorkDetailTab::Magnet).then(|| {
            let specs: [(Option<&'static str>, &'static str); 5] = [
                (None, tr!("全部规格", "全部規格", "All")),
                (Some("4K"), "4K UHD"),
                (Some("1080P"), "1080P"),
                (Some("REMUX"), tr!("原盘 REMUX", "原盤 REMUX", "REMUX")),
                (Some("SUB"), tr!("中字", "中字", "Chinese Sub")),
            ];
            div()
                .pb(px(8.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .children(specs.into_iter().enumerate().map(|(idx, (code, label))| {
                    let on = self.magnet_state.spec_filter.as_deref() == code;
                    let code_owned = code.map(str::to_owned);
                    div()
                        .id(SharedString::from(format!("vid-mag-spec-{idx}")))
                        .h(px(26.))
                        .px(px(10.))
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
                        .text_size(px(11.8))
                        .text_color(if on { theme::accent() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.magnet_state.spec_filter = code_owned.clone();
                            this.magnet_state.visible_limit = DEFAULT_MAGNET_RENDER_LIMIT;
                            cx.notify();
                        }))
                        .child(label)
                }))
        });

        div()
            .border_b_1()
            .border_color(theme::rule())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(20.))
                    .child(self.render_underline_tab(
                        "vid-dtab-online",
                        tr!("在线选集", "線上選集", "Episodes"),
                        episodes_count,
                        self.work_tab == WorkDetailTab::Online,
                        WorkDetailTab::Online,
                        cx,
                    ))
                    .child(self.render_underline_tab(
                        "vid-dtab-magnet",
                        tr!("磁力资源", "磁力資源", "Magnets"),
                        magnet_count,
                        self.work_tab == WorkDetailTab::Magnet,
                        WorkDetailTab::Magnet,
                        cx,
                    )),
            )
            .children(right_slot)
    }

    fn render_underline_tab(
        &self,
        id: &'static str,
        label: &'static str,
        count: usize,
        active: bool,
        target: WorkDetailTab,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .pb(px(10.))
            .border_b_2()
            .border_color(if active {
                theme::accent()
            } else {
                gpui_kit::transparent_black()
            })
            .flex()
            .items_center()
            .gap(px(7.))
            .text_size(px(14.))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if active { theme::ink() } else { theme::ink_2() })
            .hover(|s| s.text_color(theme::ink()))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_work_tab(target, cx);
            }))
            .child(label)
            .when(count > 0, |tab| {
                tab.child(
                    widgets::mono(div())
                        .px(px(6.))
                        .h(px(18.))
                        .rounded_full()
                        .bg(if active {
                            theme::alpha(theme::accent(), 0.16)
                        } else {
                            theme::wash()
                        })
                        .flex()
                        .items_center()
                        .text_size(px(11.))
                        .text_color(if active {
                            theme::accent()
                        } else {
                            theme::ink_3()
                        })
                        .child(count.to_string()),
                )
            })
            .into_any_element()
    }

    fn render_online_episodes_section(
        &self,
        detail: Option<&MergedWorkDetail>,
        viewport_width: f32,
        playing_remote_key: Option<&str>,
        cx: &Context<Self>,
    ) -> Div {
        if self.detail_loading {
            return render_detail_episodes_skeleton(viewport_width);
        }

        if let Some(err) = self.detail_error.clone() {
            return div()
                .py(px(36.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(widgets::error_text(err).text_size(px(13.)));
        }

        let Some(detail) = detail else {
            return div();
        };

        let active_group = self
            .active_source_instance_id
            .as_deref()
            .and_then(|id| {
                detail
                    .source_groups
                    .iter()
                    .find(|g| g.source.instance_id == id)
            })
            .or_else(|| detail.source_groups.first());

        let active_line: Option<&VideoLine> = active_group.and_then(|g| {
            self.active_line_id
                .as_deref()
                .and_then(|lid| g.lines.iter().find(|l| l.id == lid))
                .or_else(|| g.lines.first())
        });

        let source_capsules: Vec<AnyElement> = detail
            .source_groups
            .iter()
            .enumerate()
            .map(|(idx, g)| {
                let on =
                    active_group.is_some_and(|ag| ag.source.instance_id == g.source.instance_id);
                let is_err = g.source.circuit_open || g.lines.is_empty();
                let inst_id = g.source.instance_id.clone();
                let first_line_id = g.lines.first().map(|l| l.id.clone());
                let latency_tag = if is_err {
                    tr!("暂不可用", "暫不可用", "Unavailable").to_owned()
                } else if let Some(ms) = g.source.latency_ms.filter(|&m| m > 0) {
                    format!("{ms}ms")
                } else {
                    String::new()
                };
                div()
                    .id(SharedString::from(format!("vid-dsrc-{idx}")))
                    .h(px(30.))
                    .px(px(11.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if on {
                        theme::alpha(theme::accent(), 0.5)
                    } else {
                        theme::rule()
                    })
                    .bg(if on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .when(!is_err, |el| {
                        el.hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active_source_instance_id = Some(inst_id.clone());
                                this.active_line_id = first_line_id.clone();
                                this.detail_ep_range_idx = 0;
                                this.selected_episodes.clear();
                                cx.notify();
                            }))
                    })
                    .when(is_err, |el| el.opacity(0.5))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.2))
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .child(widgets::dot(
                        if is_err {
                            theme::warn()
                        } else {
                            rgb(0x4AE3A7).into()
                        },
                        6.5,
                    ))
                    .child(g.source.instance_name.clone())
                    .when(!latency_tag.is_empty(), |cap| {
                        cap.child(
                            widgets::mono(div())
                                .text_size(px(11.))
                                .text_color(if is_err {
                                    theme::warn()
                                } else {
                                    rgb(0x4AE3A7).into()
                                })
                                .child(latency_tag),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let line_capsules: Vec<AnyElement> = active_group
            .map(|g| {
                g.lines
                    .iter()
                    .enumerate()
                    .map(|(idx, line)| {
                        let on = active_line.is_some_and(|al| al.id == line.id);
                        let lid = line.id.clone();
                        let fmt_badge = line.format.map(format_line_protocol);
                        let clean_name = prettify_line_name(&line.name, idx, line.format);
                        let name_lower = clean_name.to_ascii_lowercase();
                        let mut suffix_parts: Vec<&str> = Vec::new();
                        if let Some(q) = line.quality.as_deref()
                            && !q.is_empty()
                            && !name_lower.contains(&q.to_ascii_lowercase())
                        {
                            suffix_parts.push(q);
                        }
                        if let Some(f) = fmt_badge
                            && !name_lower.contains(&f.to_ascii_lowercase())
                        {
                            suffix_parts.push(f);
                        }
                        let label = if suffix_parts.is_empty() {
                            clean_name
                        } else {
                            format!("{clean_name} · {}", suffix_parts.join(" "))
                        };
                        div()
                            .id(SharedString::from(format!("vid-dline-{idx}")))
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(if on {
                                theme::alpha(theme::accent(), 0.5)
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
                            .text_color(if on { theme::accent() } else { theme::ink_2() })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active_line_id = Some(lid.clone());
                                this.detail_ep_range_idx = 0;
                                this.selected_episodes.clear();
                                cx.notify();
                            }))
                            .child(label)
                            .into_any_element()
                    })
                    .collect()
            })
            .unwrap_or_default();

        let route_bar = div()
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
                    .gap(px(7.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr!("片源：", "片源：", "Source:")),
                    )
                    .children(source_capsules),
            )
            .when(!line_capsules.is_empty(), |bar| {
                bar.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(tr!("线路：", "線路：", "Line:")),
                        )
                        .children(line_capsules),
                )
            });

        let Some(group) = active_group else {
            return div().child(route_bar);
        };
        let Some(line) = active_line else {
            let msg = group.error.clone().unwrap_or_else(|| {
                tr!(
                    "当前片源暂无可用直链线路，可切换其他片源或查看磁力资源",
                    "目前片源暫無可用直連線路，可切換其他片源或查看磁力資源",
                    "No playable lines on this source. Try another source or Magnets."
                )
                .to_owned()
            });
            return div().flex().flex_col().gap(px(14.)).child(route_bar).child(
                div()
                    .p(px(20.))
                    .rounded(px(CONTROL_RADIUS + 2.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .text_size(px(13.))
                    .text_color(theme::ink_3())
                    .child(msg),
            );
        };

        // 支持正倒序与 50 集一段的范围切片（轻松承载 50–200+ 集长剧/番剧）
        let total_eps = line.episodes.len();
        let ordered_eps: Vec<&solen_app::plugin::VideoEpisode> = if self.detail_ep_ascending {
            line.episodes.iter().collect()
        } else {
            line.episodes.iter().rev().collect()
        };
        let page_count = total_eps.div_ceil(DETAIL_EPISODE_PAGE_SIZE).max(1);
        let cur_page = self.detail_ep_range_idx.min(page_count.saturating_sub(1));
        let slice_start = cur_page * DETAIL_EPISODE_PAGE_SIZE;
        let slice_end = (slice_start + DETAIL_EPISODE_PAGE_SIZE).min(total_eps);
        let visible_eps = &ordered_eps[slice_start..slice_end];

        let show_controls_row = total_eps > 1 || self.batch_mode;
        let ascending = self.detail_ep_ascending;
        let controls_row = show_controls_row.then(|| {
            let range_pills: Vec<AnyElement> = if page_count > 1 {
                (0..page_count)
                    .map(|p_idx| {
                        let range_label = if ascending {
                            let s = p_idx * DETAIL_EPISODE_PAGE_SIZE + 1;
                            let e = ((p_idx + 1) * DETAIL_EPISODE_PAGE_SIZE).min(total_eps);
                            format!("{s}–{e}")
                        } else {
                            let high = total_eps.saturating_sub(p_idx * DETAIL_EPISODE_PAGE_SIZE);
                            let low = total_eps
                                .saturating_sub((p_idx + 1) * DETAIL_EPISODE_PAGE_SIZE)
                                .saturating_add(1);
                            format!("{high}–{low}")
                        };
                        let on = p_idx == cur_page;
                        div()
                            .id(SharedString::from(format!("vid-ep-range-{p_idx}")))
                            .h(px(26.))
                            .px(px(10.))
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
                            .hover(|st| st.bg(theme::hover()).text_color(theme::ink()))
                            .flex()
                            .items_center()
                            .text_size(px(11.8))
                            .font_weight(if on {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if on { theme::accent() } else { theme::ink_2() })
                            .cursor_pointer()
                            .key_context(widgets::CONTROL_CONTEXT)
                            .tab_index(0)
                            .focus_visible(widgets::focus_ring_style)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.detail_ep_range_idx = p_idx;
                                cx.notify();
                            }))
                            .on_key_down(cx.listener(move |this, event, _, cx| {
                                if widgets::is_keyboard_activate(event) {
                                    cx.stop_propagation();
                                    this.detail_ep_range_idx = p_idx;
                                    cx.notify();
                                }
                            }))
                            .child(range_label)
                            .into_any_element()
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let slice_ids: Vec<String> = visible_eps.iter().map(|e| e.id.clone()).collect();
            let all_ep_ids: Vec<String> = line.episodes.iter().map(|e| e.id.clone()).collect();

            div()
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
                        .children(range_pills)
                        .when(page_count <= 1 && self.batch_mode, |row| {
                            row.child(div().text_size(px(12.)).text_color(theme::ink_3()).child(
                                tr!(
                                    "点选要下载的集数",
                                    "點選要下載的集數",
                                    "Select episodes to download"
                                ),
                            ))
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .when(self.batch_mode && page_count > 1, |row| {
                            row.child(
                                Button::new(
                                    "vid-batch-select-range",
                                    tr!("全选本段", "全選本段", "Select range"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.confirm_batch_enqueue = false;
                                        for id in &slice_ids {
                                            this.selected_episodes.insert(id.clone());
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .when(self.batch_mode, |row| {
                            row.child(
                                Button::new(
                                    "vid-batch-select-all",
                                    tr_format!(
                                        "全选 ({total_eps})",
                                        "全選 ({total_eps})",
                                        "Select all ({total_eps})"
                                    ),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.confirm_batch_enqueue = false;
                                        for id in &all_ep_ids {
                                            this.selected_episodes.insert(id.clone());
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "vid-batch-clear-sel",
                                    tr!("清空", "清空", "Clear"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.confirm_batch_enqueue = false;
                                        this.selected_episodes.clear();
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .when(total_eps > 1, |row| {
                            row.child(
                                div()
                                    .id("vid-ep-order-toggle")
                                    .h(px(26.))
                                    .px(px(10.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(theme::rule())
                                    .bg(theme::wash())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.8))
                                    .text_color(theme::ink_2())
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.detail_ep_ascending = !this.detail_ep_ascending;
                                        this.detail_ep_range_idx = 0;
                                        cx.notify();
                                    }))
                                    .child(if self.detail_ep_ascending {
                                        tr!("正序 ⇅", "正序 ⇅", "Asc ⇅")
                                    } else {
                                        tr!("倒序 ⇅", "倒序 ⇅", "Desc ⇅")
                                    }),
                            )
                        }),
                )
        });

        let stage_w = (viewport_width - DETAIL_PAD_X * 2.).max(520.);
        let cols: usize = if stage_w >= 1260. {
            8
        } else if stage_w >= 1020. {
            7
        } else if stage_w >= 780. {
            5
        } else {
            4
        };

        let mut ep_rows: Vec<AnyElement> = Vec::new();
        for (row_idx, chunk) in visible_eps.chunks(cols).enumerate() {
            let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
            for (col_idx, ep) in chunk.iter().enumerate() {
                let idx = slice_start + row_idx * cols + col_idx;
                let skey = episode_stream_key(
                    &detail.work.merge_key,
                    &group.source.instance_id,
                    &line.id,
                    &ep.id,
                );
                let is_playing = playing_remote_key == Some(skey.as_str());
                let is_resolving = self.resolving_episode_key.as_deref() == Some(skey.as_str());
                let is_selected = self.selected_episodes.contains(&ep.id);
                let is_queueing = self.queueing_episodes.contains(&skey);
                let is_queued = self.queued_episodes.contains(&skey);

                let inst_play = group.source.instance_id.clone();
                let line_play = line.id.clone();
                let ep_id_play = ep.id.clone();
                let ep_name_play = ep.name.clone();

                let inst_dl = group.source.instance_id.clone();
                let line_dl = line.id.clone();
                let ep_id_dl = ep.id.clone();
                let ep_name_dl = ep.name.clone();
                let ep_id_sel = ep.id.clone();
                let batch_mode = self.batch_mode;

                // 紧凑单行分集瓦片：播放态以左侧 3px 强调竖条 + ▶ 识别；批量多选以 ☑ + 淡底识别
                cells.push(
                    div()
                        .id(SharedString::from(format!("vid-ep-card-{idx}")))
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h(px(40.))
                        .pl(px(if is_playing { 12. } else { 11. }))
                        .pr(px(8.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(if is_playing {
                            theme::alpha(theme::accent(), 0.58)
                        } else if batch_mode && is_selected {
                            theme::alpha(theme::accent(), 0.54)
                        } else {
                            theme::rule()
                        })
                        .bg(if is_playing {
                            theme::alpha(theme::accent(), 0.14)
                        } else if batch_mode && is_selected {
                            theme::alpha(theme::accent(), 0.12)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| {
                            s.bg(theme::hover())
                                .border_color(theme::alpha(theme::accent(), 0.45))
                        })
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .cursor_pointer()
                        .key_context(widgets::CONTROL_CONTEXT)
                        .tab_index(0)
                        .focus_visible(widgets::focus_ring_style)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if batch_mode {
                                this.confirm_batch_enqueue = false;
                                if !this.selected_episodes.remove(&ep_id_sel) {
                                    this.selected_episodes.insert(ep_id_sel.clone());
                                }
                                cx.notify();
                            } else {
                                this.play_episode_online(
                                    inst_play.clone(),
                                    line_play.clone(),
                                    ep_id_play.clone(),
                                    ep_name_play.clone(),
                                    cx,
                                );
                            }
                        }))
                        .when(is_playing, |tile| {
                            tile.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(6.))
                                    .bottom(px(6.))
                                    .w(px(3.))
                                    .rounded_r(px(2.))
                                    .bg(theme::accent()),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .when(batch_mode, |row| {
                                    row.child(
                                        div()
                                            .flex_none()
                                            .text_size(px(12.5))
                                            .text_color(if is_selected {
                                                theme::accent()
                                            } else {
                                                theme::ink_3()
                                            })
                                            .child(if is_selected { "☑" } else { "☐" }),
                                    )
                                })
                                .when(!batch_mode && is_playing, |row| {
                                    row.child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.))
                                            .text_color(theme::accent())
                                            .child("▶"),
                                    )
                                })
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.8))
                                        .font_weight(if is_playing || (batch_mode && is_selected) {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if is_playing {
                                            theme::accent()
                                        } else {
                                            theme::ink()
                                        })
                                        .child(if is_resolving {
                                            tr_format!("连接… {}", "連線… {}", "… {}", ep.name)
                                        } else {
                                            ep.name.clone()
                                        }),
                                ),
                        )
                        .when(!batch_mode, |tile| {
                            tile.child(
                                div()
                                    .flex_none()
                                    .pl(px(5.))
                                    .border_l_1()
                                    .border_color(theme::rule())
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("vid-ep-dl-{idx}")))
                                            .w(px(22.))
                                            .h(px(22.))
                                            .rounded(px(6.))
                                            .bg(if is_queued {
                                                theme::alpha(rgb(0x4AE3A7).into(), 0.14)
                                            } else {
                                                gpui_kit::transparent_black()
                                            })
                                            .when(!is_queueing && !is_queued, |btn| {
                                                btn.hover(|s| {
                                                    s.bg(theme::sunken())
                                                        .text_color(theme::accent())
                                                })
                                                .cursor_pointer()
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(11.5))
                                            .text_color(if is_queued {
                                                rgb(0x4AE3A7).into()
                                            } else if is_queueing {
                                                theme::accent()
                                            } else {
                                                theme::ink_3()
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.enqueue_single_episode_silently(
                                                    inst_dl.clone(),
                                                    line_dl.clone(),
                                                    ep_id_dl.clone(),
                                                    ep_name_dl.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(if is_queued {
                                                "✓"
                                            } else if is_queueing {
                                                "…"
                                            } else {
                                                "↓"
                                            }),
                                    ),
                            )
                        })
                        .into_any_element(),
                );
            }
            while cells.len() < cols {
                cells.push(div().flex_1().min_w_0().into_any_element());
            }
            ep_rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_stretch()
                    .gap(px(8.))
                    .children(cells)
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(route_bar)
            .children(controls_row)
            .child(div().flex().flex_col().gap(px(8.)).children(ep_rows))
    }

    /// 沉底单行磨砂黑曜石批量下载结算坞。
    fn render_batch_download_dock(&self, _window: &Window, cx: &Context<Self>) -> AnyElement {
        let count = self.selected_episodes.len();
        let folder_label = self.effective_batch_folder_label(cx);
        let has_cloud = self.has_cloud_offload_plugin(cx);

        div()
            .id("vid-batch-dock")
            .occlude()
            .absolute()
            .left(px(DETAIL_PAD_X))
            .right(px(DETAIL_PAD_X))
            .bottom(px(16.))
            .h(px(56.))
            .px(px(18.))
            .rounded(px(14.))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::alpha(theme::bg(), 0.94))
            .shadow_lg()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(14.))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .child(
                        widgets::mono(div())
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr_format!(
                                "已选 {count} 集",
                                "已選 {count} 集",
                                "{count} selected"
                            )),
                    )
                    .child(div().w(px(1.)).h(px(16.)).bg(theme::rule()))
                    .child(
                        div()
                            .id("vid-batch-pick-folder")
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.2))
                            .text_color(theme::ink_2())
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pick_batch_folder(window, cx);
                            }))
                            .child(tr!("保存至", "儲存至", "Save to"))
                            .child(
                                widgets::mono(div())
                                    .max_w(px(240.))
                                    .truncate()
                                    .text_color(theme::ink())
                                    .child(folder_label),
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
                            "vid-batch-cancel",
                            tr!("取消", "取消", "Cancel"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.batch_mode = false;
                            this.confirm_batch_enqueue = false;
                            this.selected_episodes.clear();
                            cx.notify();
                        })),
                    )
                    .when(has_cloud, |row| {
                        row.child(
                            Button::new(
                                "vid-batch-cloud-btn",
                                tr!("☁ 云离线", "☁ 雲離線", "☁ Cloud"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .disabled(count == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.enqueue_batch_episodes_silently(true, cx);
                            })),
                        )
                    })
                    .child(
                        Button::new(
                            "vid-batch-enqueue-btn",
                            if self.confirm_batch_enqueue {
                                tr_format!(
                                    "确认加入队列（共 {count} 集）",
                                    "確認加入佇列（共 {count} 集）",
                                    "Confirm queue ({count} eps)"
                                )
                            } else {
                                tr_format!(
                                    "↓ 加入下载队列 ({count})",
                                    "↓ 加入下載佇列 ({count})",
                                    "↓ Queue ({count})"
                                )
                            },
                            if self.confirm_batch_enqueue {
                                Kind::Warn
                            } else {
                                Kind::Primary
                            },
                        )
                        .size(Size::Regular)
                        .disabled(count == 0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.enqueue_batch_episodes_silently(false, cx);
                        })),
                    ),
            )
            .into_any_element()
    }

    /// 磁力资源页签（清爽分割线列表、翠绿做种四格信号条、规格提炼徽章、主下载按钮置前）。
    fn render_magnet_resources_section(&self, cx: &Context<Self>) -> Div {
        if !self.has_configured_torrent_sources(cx) {
            return div()
                .py(px(44.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(tr!(
                            "尚未配置磁力源",
                            "尚未設定磁力源",
                            "No magnet sources configured"
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "添加磁力源后，打开任意影视作品都会自动关联检索 4K / 原盘磁力资源",
                            "新增磁力源後，開啟任意影視作品都會自動關聯檢索 4K / 原盤磁力資源",
                            "Add magnet sources to automatically discover 4K & Remux releases for any title."
                        )),
                )
                .child(
                    Button::new(
                        "vid-mag-open-mgr",
                        tr!("配置磁力源", "設定磁力源", "Configure magnet sources"),
                        Kind::Primary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_instances_modal(InstanceContractKind::Torrent, true, cx);
                    })),
                );
        }

        if self.magnet_state.loading {
            return div()
                .py(px(44.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在并发检索关联磁力资源…",
                    "正在並行檢索關聯磁力資源…",
                    "Searching related magnet releases…"
                ));
        }

        if let Some(err) = self.magnet_state.error.clone() {
            return div()
                .py(px(36.))
                .flex()
                .items_center()
                .justify_center()
                .child(widgets::error_text(err).text_size(px(13.)));
        }

        let spec_filter = self.magnet_state.spec_filter.as_deref();
        let active_sort = self.magnet_state.sort;
        let filtered = filter_and_sort_magnets(&self.magnet_state.items, spec_filter, active_sort);
        let total_filtered = filtered.len();
        let total_all = self.magnet_state.items.len();

        let sort_options: [(MagnetSortOrder, &'static str); 3] = [
            (
                MagnetSortOrder::Seeders,
                tr!("做种健康度", "做種健康度", "Seeders"),
            ),
            (MagnetSortOrder::Size, tr!("文件体积", "檔案大小", "Size")),
            (
                MagnetSortOrder::Published,
                tr!("发布时间", "發佈時間", "Published"),
            ),
        ];
        let sort_toolbar = (total_all > 0).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    widgets::mono(div())
                        .text_size(px(12.))
                        .text_color(theme::ink_3())
                        .child(if spec_filter.is_some() {
                            tr_format!(
                                "匹配 {total_filtered} / {total_all} 条磁力资源",
                                "符合 {total_filtered} / {total_all} 條磁力資源",
                                "Showing {total_filtered} of {total_all} releases"
                            )
                        } else {
                            tr_format!(
                                "共 {total_all} 条去重磁力资源",
                                "共 {total_all} 條去重磁力資源",
                                "{total_all} deduplicated magnet releases"
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(11.8))
                                .text_color(theme::ink_3())
                                .child(tr!("排序：", "排序：", "Sort:")),
                        )
                        .children(sort_options.into_iter().enumerate().map(
                            |(s_idx, (order, label))| {
                                let on = active_sort == order;
                                div()
                                    .id(SharedString::from(format!("vid-mag-sort-{s_idx}")))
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
                                        this.magnet_state.sort = order;
                                        cx.notify();
                                    }))
                                    .child(label)
                            },
                        )),
                )
        });

        if filtered.is_empty() {
            return div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .children(sort_toolbar)
                .child(
                    div()
                        .py(px(44.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "当前规格筛选下未检索到磁力资源",
                            "目前規格篩選下未檢索到磁力資源",
                            "No matching magnet releases for this filter"
                        )),
                );
        }

        let limit = if self.magnet_state.visible_limit == 0 {
            DEFAULT_MAGNET_RENDER_LIMIT
        } else {
            self.magnet_state.visible_limit
        };
        let shown_count = total_filtered.min(limit);
        let remaining = total_filtered.saturating_sub(shown_count);

        let has_cloud = self.has_cloud_offload_plugin(cx);
        let rows: Vec<AnyElement> = filtered
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(idx, item)| {
                let tags = extract_release_tags(&item.name);
                let dl_item = item.clone();
                let stream_item = item.clone();
                let cloud_item = item.clone();
                let files_item = item.clone();
                let hash_for_all = item.infohash.clone();
                let expanded = self.magnet_state.expanded_files.get(&item.infohash);
                let show_all_files = self
                    .magnet_state
                    .expanded_all_files
                    .contains(&item.infohash);
                let loading_files =
                    self.magnet_state.loading_files_hash.as_deref() == Some(item.infohash.as_str());
                let pub_date = item
                    .published_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(16).collect::<String>());

                div()
                    .p(px(14.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(14.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(7.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.5))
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
                                                        .px(px(7.))
                                                        .py(px(1.5))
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
                                                        .text_size(px(11.))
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
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme::ink())
                                                    .child(format::bytes(item.size)),
                                            )
                                            .child(render_seeder_signal(item.seeders))
                                            .child(
                                                div()
                                                    .text_size(px(11.8))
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
                                                        .text_size(px(11.4))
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
                                                                "vid-mag-files-{idx}"
                                                            )))
                                                            .text_size(px(11.8))
                                                            .text_color(theme::ink_2())
                                                            .underline()
                                                            .hover(|s| {
                                                                s.text_color(theme::accent())
                                                            })
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.load_magnet_files(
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
                                                                    item.files_count.unwrap_or(0)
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
                                            SharedString::from(format!("vid-mag-dl-{idx}")),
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
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("vid-mag-stream-{idx}")),
                                            tr!("▶ 边下边播", "▶ 邊下邊播", "▶ Stream"),
                                            Kind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.enqueue_magnet_item(
                                                    stream_item.clone(),
                                                    true,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .when(has_cloud, |acts| {
                                        acts.child(
                                            Button::new(
                                                SharedString::from(format!("vid-mag-cloud-{idx}")),
                                                tr!("☁ 云离线", "☁ 雲離線", "☁ Cloud"),
                                                Kind::Secondary,
                                            )
                                            .size(Size::Small)
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.offload_magnet_item(
                                                        cloud_item.clone(),
                                                        cx,
                                                    );
                                                }),
                                            ),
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
                                        .text_size(px(11.5))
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
                                                "vid-mag-files-all-{idx}"
                                            )))
                                            .pt(px(2.))
                                            .text_size(px(11.5))
                                            .text_color(theme::accent())
                                            .hover(|s| s.underline())
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.magnet_state
                                                    .expanded_all_files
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
                            "vid-detail-mag-more",
                            tr_format!(
                                "显示更多 (+{step})",
                                "顯示更多 (+{step})",
                                "Show more (+{step})"
                            ),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let cur = if this.magnet_state.visible_limit == 0 {
                                DEFAULT_MAGNET_RENDER_LIMIT
                            } else {
                                this.magnet_state.visible_limit
                            };
                            this.magnet_state.visible_limit = cur.saturating_add(step);
                            cx.notify();
                        })),
                    )
                })
                .child(
                    Button::new(
                        "vid-detail-mag-expand-all",
                        tr_format!(
                            "展开全部 {total_filtered} 条（剩余 {remaining} 条）",
                            "展開全部 {total_filtered} 條（剩餘 {remaining} 條）",
                            "Show all {total_filtered} ({remaining} more)"
                        ),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.magnet_state.visible_limit = total_filtered;
                        cx.notify();
                    })),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .children(sort_toolbar)
            .children(rows)
            .children(more_footer)
    }
}

/// 详情页线路与分集加载时的紧凑黑曜石骨架条（点进详情即显 Hero，绝不整屏白字空等）。
fn render_detail_episodes_skeleton(viewport_width: f32) -> Div {
    let stage_w = (viewport_width - DETAIL_PAD_X * 2.).max(520.);
    let cols: usize = if stage_w >= 1260. {
        8
    } else if stage_w >= 1020. {
        7
    } else if stage_w >= 780. {
        5
    } else {
        4
    };
    let mut rows: Vec<AnyElement> = Vec::with_capacity(2);
    for _ in 0..2 {
        rows.push(
            div()
                .w_full()
                .flex()
                .gap(px(8.))
                .children((0..cols).map(|_| {
                    div()
                        .flex_1()
                        .h(px(40.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::alpha(theme::ink(), 0.04))
                }))
                .into_any_element(),
        );
    }
    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(104.))
                        .h(px(28.))
                        .rounded(px(8.))
                        .bg(theme::alpha(theme::ink(), 0.06)),
                )
                .child(
                    div()
                        .w(px(88.))
                        .h(px(28.))
                        .rounded(px(8.))
                        .bg(theme::alpha(theme::ink(), 0.05)),
                ),
        )
        .child(div().flex().flex_col().gap(px(8.)).children(rows))
}

/// 规范化线路流格式展示。
fn format_line_protocol(fmt: VideoLineFormat) -> &'static str {
    match fmt {
        VideoLineFormat::M3u8 => "HLS",
        VideoLineFormat::Mp4 => "MP4",
    }
}

/// 将采集站内部裸英文线路代号（如 `gsm3u8`、`lzm3u8`、`ffm3u8`）美化为清晰的三语线路名称；已有可读名称保持不变。
fn prettify_line_name(raw: &str, idx: usize, fmt: Option<VideoLineFormat>) -> String {
    let trimmed = raw.trim();
    let is_ascii_slug = !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !trimmed.chars().any(char::is_uppercase);
    if is_ascii_slug {
        let lower = trimmed.to_ascii_lowercase();
        let n = idx + 1;
        if lower.contains("m3u8") || fmt == Some(VideoLineFormat::M3u8) {
            return tr_format!("HLS 线路 {n}", "HLS 線路 {n}", "HLS Line {n}");
        }
        if lower.contains("mp4") || fmt == Some(VideoLineFormat::Mp4) {
            return tr_format!("MP4 线路 {n}", "MP4 線路 {n}", "MP4 Line {n}");
        }
        return tr_format!("线路 {n}", "線路 {n}", "Line {n}");
    }
    trimmed.to_owned()
}

/// 按字符上限与自然分句边界整理简介：
/// 1. 拉丁语系自动回退至最近词边界，杜绝在英文/西语单词中间截断；
/// 2. 中文及上游预截断简介（如结尾带 `，重新...` 残词）自动回退至最近标点分句处并补规范省略号 `…`。
fn truncate_summary_cleanly(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    fn strip_dangling_cjk_fragment(s: &str) -> &str {
        if let Some((idx, _)) = s
            .char_indices()
            .rev()
            .find(|(_, c)| matches!(c, '，' | '、' | '；' | '。' | '！' | '？'))
        {
            let tail = &s[idx + s[idx..].chars().next().map_or(0, char::len_utf8)..];
            let tail_chars = tail.chars().count();
            if (1..=4).contains(&tail_chars) {
                return &s[..idx];
            }
        }
        s
    }

    if let Some(stem) = trimmed
        .strip_suffix("...")
        .or_else(|| trimmed.strip_suffix('…'))
    {
        let clean_stem =
            strip_dangling_cjk_fragment(stem.trim_end()).trim_end_matches(|c: char| {
                c.is_whitespace() || matches!(c, ',' | '，' | '、' | '；' | ';')
            });
        return format!("{clean_stem}…");
    }

    let mut iter = trimmed.char_indices();
    let Some((cut_byte, _)) = iter.nth(max_chars) else {
        return trimmed.to_owned();
    };
    let head = &trimmed[..cut_byte];
    let next_char = trimmed[cut_byte..].chars().next();
    let snapped = if next_char.is_some_and(|c| c.is_ascii_alphabetic())
        && head.chars().last().is_some_and(|c| c.is_ascii_alphabetic())
    {
        match head.rfind(|c: char| c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':' | '—'))
        {
            Some(pos) if pos > cut_byte / 2 => &head[..pos],
            _ => head,
        }
    } else {
        strip_dangling_cjk_fragment(head)
    };
    format!(
        "{}…",
        snapped.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | '，' | '、' | '；' | ';')
        })
    )
}

/// 从磁力种子名称提炼最多 4 个可读规格徽章。
pub(super) fn extract_release_tags(name: &str) -> Vec<&'static str> {
    let up = name.to_ascii_uppercase();
    let mut tags = Vec::new();
    if up.contains("REMUX") {
        tags.push(tr!("原盘 REMUX", "原盤 REMUX", "REMUX"));
    }
    if up.contains("2160P") || up.contains("4K") || up.contains("UHD") {
        tags.push("4K UHD");
    } else if up.contains("1080P") {
        tags.push("1080P");
    } else if up.contains("720P") {
        tags.push("720P");
    }
    if up.contains("DV") || up.contains("DOVI") || name.contains("杜比") {
        tags.push(tr!("杜比视界", "杜比視界", "Dolby Vision"));
    } else if up.contains("HDR") {
        tags.push("HDR");
    }
    if up.contains("ATMOS") || up.contains("TRUEHD") {
        tags.push(tr!("全景声", "全景聲", "Atmos"));
    }
    if magnet_has_chinese_sub_tag(name) {
        tags.push(tr!("中字", "中字", "Chinese Sub"));
    }
    tags.truncate(4);
    tags
}

/// 翠绿色四格健康信号条 + 做种人数。
pub(super) fn render_seeder_signal(seeders: u64) -> AnyElement {
    let level: usize = if seeders >= 200 {
        4
    } else if seeders >= 60 {
        3
    } else if seeders >= 15 {
        2
    } else if seeders > 0 {
        1
    } else {
        0
    };
    let green: gpui_kit::Hsla = rgb(0x4AE3A7).into();
    let dim = theme::alpha(theme::ink(), 0.16);
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div().flex().items_end().gap(px(2.)).h(px(12.)).children(
                [5.0_f32, 7.5, 10.0, 12.0]
                    .into_iter()
                    .enumerate()
                    .map(|(i, h)| {
                        div().w(px(2.5)).h(px(h)).rounded(px(1.)).bg(if i < level {
                            green
                        } else {
                            dim
                        })
                    }),
            ),
        )
        .child(
            widgets::mono(div())
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if level > 0 { green } else { theme::ink_3() })
                .child(tr_format!(
                    "{seeders} 做种",
                    "{seeders} 做種",
                    "{seeders} seeds"
                )),
        )
        .into_any_element()
}
