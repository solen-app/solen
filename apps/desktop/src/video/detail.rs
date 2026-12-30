//! 电影感影视作品详情页：
//! - 严格 `2:3` 海报与柔和氛围头图，彻底清除大绿框、说教小字与孤立收藏黑洞按钮；
//! - 主按钮与任意分集单击直接经自动切流唤起内置无边框 `mpv` 在线秒播（高亮 `▶ 播放中`）；
//! - 单集悬停/快捷 `↓` 与多选批量模式经底部单行磨砂黑曜石结算坞静默入队（绝不踢离当前影视页）；
//! - 底边高亮线 Underline Tab 同框切换「在线选集」与「磁力资源」，支持规格快筛、四格做种信号条、边下边播与云离线。

use std::sync::Arc;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ObjectFit, ParentElement as _, RenderImage, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Window, div, img, linear_color_stop, linear_gradient, px, rgb,
};
use solen_app::plugin::{VideoLine, VideoLineFormat};
use solen_app::{InstanceContractKind, MergedTorrentItem, MergedVideoWork, MergedWorkDetail};

use super::wall::render_film_poster_placeholder;
use super::{VideoState, WorkDetailTab, episode_stream_key, localize_kind_code};
use crate::format;
use crate::places::PlacesState;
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
                detail.as_ref(),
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
        let decoded: Option<Arc<RenderImage>> = work
            .poster
            .as_deref()
            .and_then(|url| places.get_or_queue_image(url));
        let kind_label = localize_kind_code(&work.kind);
        let src_count = work.sources.len();

        let top_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                Button::new(
                    "vid-detail-back-wall",
                    tr!("‹ 返回影视库", "‹ 返回影視庫", "‹ Back to library"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.back_to_wall(cx);
                })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .when_some(work.identities.imdb.clone(), |row, imdb| {
                        row.child(widgets::mono(div()).child(format!("IMDb {imdb}")))
                            .child("·")
                    })
                    .child(tr!(
                        "遇到单线卡顿自动切换备用线路",
                        "遇到單線卡頓自動切換備用線路",
                        "Auto-failover across lines & sources"
                    )),
            );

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
        if let Some(rating) = work.rating.as_deref().filter(|r| !r.is_empty()) {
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
                            .child(tr!("非同一部？拆开", "非同一部？拆開", "Split")),
                    )
                    .into_any_element(),
            );
        }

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
            .gap(px(18.))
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
                            }),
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
                                col.child(
                                    div()
                                        .max_w(px(760.))
                                        .line_clamp(3)
                                        .text_size(px(13.2))
                                        .line_height(px(21.))
                                        .text_color(theme::ink_2())
                                        .child(summary),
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
                                            Kind::Primary,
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
                                                    tr!("↓ 退出多选", "↓ 退出多選", "↓ Exit select")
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

    /// 利落的底边高亮线 Underline Tab（在线选集 / 磁力资源）+ 右侧同行提示或规格快筛。
    fn render_detail_tabs_bar(
        &self,
        episodes_count: usize,
        magnet_count: usize,
        cx: &Context<Self>,
    ) -> Div {
        let right_slot = if self.work_tab == WorkDetailTab::Online {
            div()
                .text_size(px(12.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "点击剧集直接调用内置播放器秒播；点 ↓ 静默加入下载队列不跳走",
                    "點擊劇集直接呼叫內建播放器秒播；點 ↓ 靜默加入下載佇列不跳離",
                    "Click any episode for instant playback, or ↓ to queue silently"
                ))
                .into_any_element()
        } else {
            let specs: [(Option<&'static str>, &'static str); 4] = [
                (None, tr!("全部规格", "全部規格", "All")),
                (Some("4K"), "4K UHD"),
                (Some("1080P"), "1080P"),
                (Some("REMUX"), tr!("原盘 REMUX", "原盤 REMUX", "REMUX")),
            ];
            div()
                .flex()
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
                            cx.notify();
                        }))
                        .child(label)
                }))
                .into_any_element()
        };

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
            .child(div().pb(px(8.)).child(right_slot))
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
            return div()
                .py(px(48.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在并发获取各片源线路与剧集…",
                    "正在並行取得各片源線路與劇集…",
                    "Loading sources and episodes…"
                ));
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

        // 紧凑横向片源 + 线路胶囊栏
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
                        let name_lower = line.name.to_ascii_lowercase();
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
                            line.name.clone()
                        } else {
                            format!("{} · {}", line.name, suffix_parts.join(" "))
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

        let batch_toolbar = self.batch_mode.then(|| {
            let all_ep_ids: Vec<String> = line.episodes.iter().map(|e| e.id.clone()).collect();
            let ep_total = all_ep_ids.len();
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(12.2))
                        .text_color(theme::ink_2())
                        .child(tr!(
                            "点选需要缓存到本地的集数（下载将在后台静默推进，不会离开当前页）",
                            "點選需要快取至本機的集數（下載將在背景靜默推進，不會離開目前頁）",
                            "Select episodes to download silently in the background"
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "vid-batch-select-all",
                                tr_format!(
                                    "全选本季 ({ep_total})",
                                    "全選本季 ({ep_total})",
                                    "Select all ({ep_total})"
                                ),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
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
                                tr!("清空选择", "清空選擇", "Clear"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected_episodes.clear();
                                cx.notify();
                            })),
                        ),
                )
        });

        let stage_w = (viewport_width - DETAIL_PAD_X * 2.).max(520.);
        let cols: usize = if stage_w >= 1220. {
            6
        } else if stage_w >= 960. {
            5
        } else if stage_w >= 680. {
            4
        } else {
            3
        };

        let quality_label = line
            .quality
            .clone()
            .or_else(|| line.format.map(|f| format_line_protocol(f).to_owned()))
            .unwrap_or_else(|| "HLS".to_owned());

        let mut ep_rows: Vec<AnyElement> = Vec::new();
        for (row_idx, chunk) in line.episodes.chunks(cols).enumerate() {
            let mut cells: Vec<AnyElement> = Vec::with_capacity(cols);
            for (col_idx, ep) in chunk.iter().enumerate() {
                let idx = row_idx * cols + col_idx;
                let skey = episode_stream_key(
                    &detail.work.merge_key,
                    &group.source.instance_id,
                    &line.id,
                    &ep.id,
                );
                let is_playing = playing_remote_key == Some(skey.as_str());
                let is_resolving = self.resolving_episode_key.as_deref() == Some(skey.as_str());
                let is_selected = self.selected_episodes.contains(&ep.id);
                let is_queued = self.queued_episodes.contains(&ep.id);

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

                cells.push(
                    div()
                        .id(SharedString::from(format!("vid-ep-card-{idx}")))
                        .flex_1()
                        .min_w_0()
                        .px(px(13.))
                        .py(px(11.))
                        .rounded(px(11.))
                        .border_1()
                        .border_color(if is_playing || is_selected {
                            theme::alpha(theme::accent(), 0.62)
                        } else {
                            theme::rule()
                        })
                        .bg(if is_playing {
                            theme::alpha(theme::accent(), 0.14)
                        } else if is_selected {
                            theme::alpha(theme::accent(), 0.10)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| {
                            s.bg(theme::hover())
                                .border_color(theme::alpha(theme::accent(), 0.45))
                        })
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if batch_mode {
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
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_playing {
                                            theme::accent()
                                        } else {
                                            theme::ink()
                                        })
                                        .child(if batch_mode {
                                            format!(
                                                "{} {}",
                                                if is_selected { "☑" } else { "☐" },
                                                ep.name
                                            )
                                        } else if is_playing {
                                            tr_format!(
                                                "▶ 播放中 · {}",
                                                "▶ 播放中 · {}",
                                                "▶ Playing · {}",
                                                ep.name
                                            )
                                        } else if is_resolving {
                                            tr_format!(
                                                "连接中… {}",
                                                "連線中… {}",
                                                "Opening… {}",
                                                ep.name
                                            )
                                        } else {
                                            ep.name.clone()
                                        }),
                                )
                                .when(!batch_mode, |row| {
                                    row.child(
                                        div()
                                            .id(SharedString::from(format!("vid-ep-dl-{idx}")))
                                            .w(px(24.))
                                            .h(px(24.))
                                            .rounded(px(6.))
                                            .border_1()
                                            .border_color(if is_queued {
                                                theme::alpha(rgb(0x4AE3A7).into(), 0.45)
                                            } else {
                                                theme::rule()
                                            })
                                            .bg(if is_queued {
                                                theme::alpha(rgb(0x4AE3A7).into(), 0.12)
                                            } else {
                                                theme::sunken()
                                            })
                                            .hover(|s| {
                                                s.border_color(theme::alpha(theme::accent(), 0.5))
                                                    .text_color(theme::accent())
                                            })
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(11.5))
                                            .text_color(if is_queued {
                                                rgb(0x4AE3A7).into()
                                            } else {
                                                theme::ink_2()
                                            })
                                            .cursor_pointer()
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
                                            .child(if is_queued { "✓" } else { "↓" }),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child(if is_queued {
                                    tr!("已加入下载队列", "已加入下載佇列", "Queued")
                                } else {
                                    tr!("在线秒播", "線上秒播", "Instant play")
                                })
                                .child(widgets::mono(div()).child(quality_label.clone())),
                        )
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
                    .gap(px(10.))
                    .children(cells)
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(route_bar)
            .children(batch_toolbar)
            .child(div().flex().flex_col().gap(px(10.)).children(ep_rows))
    }

    /// 沉底单行磨砂黑曜石批量下载结算坞（对齐 `shots/08`）。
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
                            tr_format!(
                                "↓ 加入下载队列 ({count})",
                                "↓ 加入下載佇列 ({count})",
                                "↓ Queue ({count})"
                            ),
                            Kind::Primary,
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

    /// 磁力资源页签（对齐 `shots/09`：清爽分割线列表、翠绿做种四格信号条、规格提炼徽章、主下载按钮置前）。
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
                        .child(tr!("尚未配置磁力源", "尚未設定磁力源", "No magnet sources configured")),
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
        let filtered: Vec<&MergedTorrentItem> = self
            .magnet_state
            .items
            .iter()
            .filter(|item| match spec_filter {
                None => true,
                Some("4K") => {
                    let u = item.name.to_ascii_uppercase();
                    u.contains("2160P") || u.contains("4K") || u.contains("UHD")
                }
                Some("1080P") => item.name.to_ascii_uppercase().contains("1080P"),
                Some("REMUX") => {
                    let u = item.name.to_ascii_uppercase();
                    u.contains("REMUX") || u.contains("BLURAY") || u.contains("BDMV")
                }
                _ => true,
            })
            .collect();

        if filtered.is_empty() {
            return div()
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
                ));
        }

        let has_cloud = self.has_cloud_offload_plugin(cx);
        let rows: Vec<AnyElement> = filtered
            .into_iter()
            .enumerate()
            .map(|(idx, item)| {
                let tags = extract_release_tags(&item.name);
                let dl_item = item.clone();
                let stream_item = item.clone();
                let cloud_item = item.clone();
                let files_item = item.clone();
                let expanded = self.magnet_state.expanded_files.get(&item.infohash);
                let loading_files =
                    self.magnet_state.loading_files_hash.as_deref() == Some(item.infohash.as_str());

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
                        card.child(
                            div()
                                .pt(px(8.))
                                .border_t_1()
                                .border_color(theme::rule())
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .children(files.iter().take(8).map(|f| {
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
                                })),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        div().flex().flex_col().gap(px(10.)).children(rows)
    }
}

/// 规范化线路流格式展示（彻底修复 `{fmt:?}` 裸奔打印 `M3u8` / `Mp4` 的问题）。
fn format_line_protocol(fmt: VideoLineFormat) -> &'static str {
    match fmt {
        VideoLineFormat::M3u8 => "HLS",
        VideoLineFormat::Mp4 => "MP4",
    }
}

/// 从磁力种子名称提炼最多 3 个可读规格徽章（对齐 `shots/09`）。
fn extract_release_tags(name: &str) -> Vec<&'static str> {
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
    tags.truncate(3);
    tags
}

/// 翠绿色四格健康信号条 + 做种人数。
fn render_seeder_signal(seeders: u64) -> AnyElement {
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
