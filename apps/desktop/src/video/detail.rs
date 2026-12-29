//! 影视作品详情页：
//! - 头部：海报（或光学几何封面）、标题与年份、TMDB/豆瓣/IMDb 跨源对齐状态芯片、拆开合并按钮、★ 追更与隔离收藏；
//! - Tab 1 `在线选集与线路`：多实例线路延迟卡片（含熔断标注与故障自动切源说明）、选集多选网格、底部结算坞（内置播放器边下边播 / 加入下载队列）；
//! - Tab 2 `高清磁力源（自动关联 · infohash 去重）`：多源命中计数、四格做种健康度信号条、文件清单展开预览、本地下载 / 边下边播。

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, div, img, px,
};
use solen_app::InstanceContractKind;

use super::wall::render_optical_placeholder;
use super::{VideoState, WorkDetailTab};
use crate::places::PlacesState;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};
use crate::{format, theme};

impl VideoState {
    pub(super) fn render_work_detail_stage(
        &mut self,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(work) = self.active_work.clone() else {
            return div().flex_1().into_any_element();
        };
        let poster_img = work
            .poster
            .as_deref()
            .and_then(|u| places.get_or_queue_image(u));
        let bt_enabled = self.has_configured_torrent_sources(cx);

        let identity_label = {
            let mut tags = Vec::new();
            if let Some(tmdb) = &work.identities.tmdb {
                tags.push(format!("TMDB #{tmdb}"));
            }
            if let Some(imdb) = &work.identities.imdb {
                tags.push(format!("IMDb {imdb}"));
            }
            if let Some(douban) = &work.identities.douban {
                tags.push(format!("豆瓣 {douban}"));
            }
            let src_n = work.sources.len().max(1);
            let bt_n = self
                .torrent_instances
                .iter()
                .filter(|i| i.enabled && !i.is_adult)
                .count();
            if tags.is_empty() {
                if work.is_fuzzy_match {
                    tr_format!(
                        "按名称与年份归组（可能是同一部 · 已合并 {src_n} 个影视源）",
                        "按名稱與年份歸組（可能是同一部 · 已合併 {src_n} 個影視源）",
                        "Grouped by title & year (possible match · {src_n} sources)"
                    )
                } else {
                    tr_format!(
                        "已对齐 {src_n} 个影视源 + {bt_n} 个磁力源",
                        "已對齊 {src_n} 個影視源 + {bt_n} 個磁力源",
                        "Aligned {src_n} video + {bt_n} torrent sources"
                    )
                }
            } else {
                let id_str = tags.join(" · ");
                tr_format!(
                    "{id_str} · 已对齐 {src_n} 个影视源 + {bt_n} 个磁力源",
                    "{id_str} · 已對齊 {src_n} 個影視源 + {bt_n} 個磁力源",
                    "{id_str} · {src_n} video + {bt_n} torrent sources"
                )
            }
        };

        let poster_el: AnyElement = if let Some(decoded) = poster_img {
            img(decoded)
                .size_full()
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        } else {
            render_optical_placeholder(&work)
        };

        let top_bar = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                Button::new(
                    "vid-detail-back",
                    tr!("‹ 返回海报墙", "‹ 返回海報牆", "‹ Back to wall"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.back_to_wall(cx);
                })),
            )
            .child(
                Button::new(
                    "vid-detail-manage-instances",
                    tr!(
                        "管理影视与磁力实例",
                        "管理影視與磁力實例",
                        "Manage video & torrent instances"
                    ),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_instances_modal(InstanceContractKind::Torrent, false, cx);
                })),
            );

        let hero = div()
            .flex_none()
            .p(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .gap(px(18.))
            .child(
                div()
                    .w(px(124.))
                    .h(px(178.))
                    .flex_none()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme::rule())
                    .overflow_hidden()
                    .child(poster_el),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(20.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme::ink())
                                            .child(work.title.clone()),
                                    )
                                    .when_some(work.year, |row, y| {
                                        row.child(
                                            widgets::mono(div())
                                                .text_size(px(13.))
                                                .text_color(theme::ink_3())
                                                .child(y.to_string()),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        Button::new(
                                            "vid-detail-fav-btn",
                                            tr!("收藏", "收藏", "Favorite"),
                                            Kind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.toggle_favorite_active_work(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(
                                            "vid-detail-follow-btn",
                                            if work.is_following {
                                                tr!("★ 已追更", "★ 已追更", "★ Following")
                                            } else {
                                                tr!("☆ 追更", "☆ 追更", "☆ Follow")
                                            },
                                            if work.is_following {
                                                Kind::Primary
                                            } else {
                                                Kind::Secondary
                                            },
                                        )
                                        .size(Size::Small)
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.toggle_follow_active_work(cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(if work.is_fuzzy_match {
                                        theme::alpha(theme::warn(), 0.42)
                                    } else {
                                        theme::alpha(theme::accent(), 0.36)
                                    })
                                    .bg(if work.is_fuzzy_match {
                                        theme::alpha(theme::warn(), 0.10)
                                    } else {
                                        theme::alpha(theme::accent(), 0.10)
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(11.8))
                                    .text_color(theme::ink_2())
                                    .child(widgets::dot(
                                        if work.is_fuzzy_match {
                                            theme::warn()
                                        } else {
                                            theme::accent()
                                        },
                                        6.,
                                    ))
                                    .child(identity_label),
                            )
                            .when(work.sources.len() > 1, |row| {
                                row.child(
                                    Button::new(
                                        "vid-detail-split-merge",
                                        tr!("拆开合并", "拆開合併", "Split merge"),
                                        Kind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.split_active_work_merge(cx);
                                        },
                                    )),
                                )
                            }),
                    )
                    .when_some(work.summary.clone(), |col, summary| {
                        col.child(
                            div()
                                .text_size(px(12.5))
                                .line_height(px(19.))
                                .text_color(theme::ink_2())
                                .child(summary),
                        )
                    }),
            );

        let ep_count_total = self
            .detail_data
            .as_ref()
            .and_then(|d| {
                d.source_groups
                    .iter()
                    .flat_map(|g| g.lines.iter())
                    .map(|l| l.episodes.len())
                    .max()
            })
            .unwrap_or(0);
        let mag_count = self.magnet_state.items.len();

        let tabs_bar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.))
            .border_b_1()
            .border_color(theme::rule())
            .pb(px(10.))
            .child(self.render_work_tab_btn(
                "vid-tab-online",
                WorkDetailTab::Online,
                tr!(
                    "在线选集与线路",
                    "線上選集與線路",
                    "Online lines & episodes"
                ),
                tr_format!(
                    "{} 源 · {ep_count_total} 集",
                    "{} 源 · {ep_count_total} 集",
                    "{} src · {ep_count_total} eps",
                    work.sources.len().max(1)
                ),
                cx,
            ))
            .child(self.render_work_tab_btn(
                "vid-tab-magnet",
                WorkDetailTab::Magnet,
                tr!(
                    "高清磁力源（自动关联）",
                    "高畫質磁力源（自動關聯）",
                    "HD Magnets (auto-linked)"
                ),
                if bt_enabled {
                    format!("{mag_count} · infohash")
                } else {
                    tr!("未配置", "未配置", "Unconfigured").to_owned()
                },
                cx,
            ));

        let tab_body: AnyElement = match self.work_tab {
            WorkDetailTab::Online => self.render_online_lines_tab(cx),
            WorkDetailTab::Magnet => self.render_magnet_tab(bt_enabled, cx),
        };

        div()
            .id("vid-detail-scroll")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scrollbar()
            .px(px(18.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(top_bar)
            .child(hero)
            .child(tabs_bar)
            .child(tab_body)
            .into_any_element()
    }

    fn render_work_tab_btn(
        &self,
        id: &'static str,
        tab: WorkDetailTab,
        label: &'static str,
        badge: String,
        cx: &Context<Self>,
    ) -> AnyElement {
        let on = self.work_tab == tab;
        div()
            .id(id)
            .h(px(34.))
            .px(px(13.))
            .rounded(px(9.))
            .border_1()
            .border_color(if on {
                theme::alpha(theme::accent(), 0.50)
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
            .gap(px(8.))
            .text_size(px(13.))
            .font_weight(if on {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if on { theme::ink() } else { theme::ink_2() })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_work_tab(tab, cx);
            }))
            .child(label)
            .child(
                widgets::mono(div())
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .bg(theme::sunken())
                    .text_size(px(11.))
                    .text_color(if on { theme::accent() } else { theme::ink_3() })
                    .child(badge),
            )
            .into_any_element()
    }

    fn render_online_lines_tab(&self, cx: &Context<Self>) -> AnyElement {
        if self.detail_loading {
            return div()
                .py(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在从各已对齐实例拉取线路与分集…",
                    "正在從各已對齊實例拉取線路與分集…",
                    "Loading lines and episodes from aligned sources…"
                ))
                .into_any_element();
        }
        if let Some(err) = &self.detail_error {
            return widgets::error_text(err.clone()).into_any_element();
        }
        let Some(detail) = &self.detail_data else {
            return div().into_any_element();
        };

        // 展平所有来源下的线路卡片
        let mut line_cards: Vec<AnyElement> = Vec::new();
        for group in &detail.source_groups {
            let src = &group.source;
            if group.lines.is_empty() {
                line_cards.push(
                    div()
                        .p(px(10.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme::alpha(theme::warn(), 0.35))
                        .bg(theme::alpha(theme::warn(), 0.06))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(12.5))
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::ink_2())
                                        .child(src.instance_name.clone()),
                                )
                                .child(
                                    widgets::mono(div())
                                        .text_size(px(11.))
                                        .text_color(theme::warn())
                                        .child(if src.circuit_open {
                                            tr!("熔断", "熔斷", "Circuit")
                                        } else {
                                            tr!("无线路", "無線路", "No lines")
                                        }),
                                ),
                        )
                        .when_some(group.error.clone(), |el, msg| {
                            el.child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(msg),
                            )
                        })
                        .into_any_element(),
                );
                continue;
            }
            for line in &group.lines {
                let on = self.active_source_instance_id.as_deref()
                    == Some(src.instance_id.as_str())
                    && self.active_line_id.as_deref() == Some(line.id.as_str());
                let inst_id = src.instance_id.clone();
                let line_id = line.id.clone();
                let ms_str = src
                    .latency_ms
                    .map(|m| format!("{m}ms"))
                    .unwrap_or_else(|| "OK".to_owned());
                let sub = match (&line.quality, line.format) {
                    (Some(q), Some(fmt)) => format!("{} · {q} · {fmt:?}", line.name),
                    (Some(q), None) => format!("{} · {q}", line.name),
                    (None, Some(fmt)) => format!("{} · {fmt:?}", line.name),
                    (None, None) => line.name.clone(),
                };
                line_cards.push(
                    div()
                        .id(SharedString::from(format!(
                            "vid-line-{}-{}",
                            src.instance_id, line.id
                        )))
                        .p(px(10.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(if on {
                            theme::alpha(theme::accent(), 0.58)
                        } else {
                            theme::rule()
                        })
                        .bg(if on {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            theme::wash()
                        })
                        .hover(|s| s.bg(theme::hover()))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.active_source_instance_id = Some(inst_id.clone());
                            this.active_line_id = Some(line_id.clone());
                            this.selected_episodes.clear();
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .text_size(px(12.5))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::ink())
                                        .child(src.instance_name.clone()),
                                )
                                .child(
                                    widgets::mono(div())
                                        .text_size(px(11.))
                                        .text_color(theme::accent())
                                        .child(ms_str),
                                ),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.3))
                                .text_color(theme::ink_3())
                                .child(sub),
                        )
                        .into_any_element(),
                );
            }
        }

        // 当前激活线路的分集网格
        let active_episodes = self
            .active_source_instance_id
            .as_deref()
            .and_then(|iid| {
                detail
                    .source_groups
                    .iter()
                    .find(|g| g.source.instance_id == iid)
            })
            .and_then(|g| {
                self.active_line_id
                    .as_deref()
                    .and_then(|lid| g.lines.iter().find(|l| l.id == lid))
            })
            .map(|l| l.episodes.clone())
            .unwrap_or_default();

        let ep_cells: Vec<AnyElement> = active_episodes
            .iter()
            .enumerate()
            .map(|(idx, ep)| {
                let selected = self.selected_episodes.contains(&ep.id);
                let ep_id = ep.id.clone();
                div()
                    .id(SharedString::from(format!("vid-ep-{idx}")))
                    .h(px(38.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if selected {
                        theme::alpha(theme::accent(), 0.62)
                    } else {
                        theme::rule()
                    })
                    .bg(if selected {
                        theme::alpha(theme::accent(), 0.16)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.selected_episodes.remove(&ep_id) {
                            this.selected_episodes.insert(ep_id.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if selected {
                                theme::ink()
                            } else {
                                theme::ink_2()
                            })
                            .child(ep.name.clone()),
                    )
                    .when(selected, |el| {
                        el.child(
                            widgets::mono(div())
                                .text_size(px(11.))
                                .text_color(theme::accent())
                                .child("✓"),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let sel_count = self.selected_episodes.len();
        let all_ids: Vec<String> = active_episodes.iter().map(|e| e.id.clone()).collect();

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "已对齐实例线路（点击切换主源）",
                        "已對齊實例線路（點擊切換主源）",
                        "Aligned source lines (click to switch)"
                    ))
                    .child(tr!(
                        "遇失效自动按「同源其他线路 → 其他来源同一集」无缝切源",
                        "遇失效自動按「同源其他線路 → 其他來源同一集」無縫切源",
                        "Auto-failover: same source other line → other source same episode"
                    )),
            )
            .child(div().grid().grid_cols(3).gap(px(8.)).children(line_cards))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink_2())
                            .child(tr_format!(
                                "选集（共 {} 集，可多选）",
                                "選集（共 {} 集，可多選）",
                                "Episodes ({} total, multi-select)",
                                active_episodes.len()
                            )),
                    )
                    .child(
                        Button::new(
                            "vid-ep-select-all",
                            if sel_count == active_episodes.len() && sel_count > 0 {
                                tr!("取消全选", "取消全選", "Clear selection")
                            } else {
                                tr!("全选本线路", "全選本線", "Select all")
                            },
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.selected_episodes.len() == all_ids.len() {
                                this.selected_episodes.clear();
                            } else {
                                this.selected_episodes = all_ids.iter().cloned().collect();
                            }
                            cx.notify();
                        })),
                    ),
            )
            .child(div().grid().grid_cols(6).gap(px(7.)).children(ep_cells))
            // 底部结算坞
            .child(
                div()
                    .p(px(12.))
                    .rounded(px(CONTROL_RADIUS + 2.))
                    .border_1()
                    .border_color(theme::outline())
                    .bg(theme::sunken())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(div().text_size(px(12.5)).text_color(theme::ink_2()).child(
                        if sel_count > 0 {
                            tr_format!(
                                "已选 {sel_count} 集 · 跨源凭据严格隔离",
                                "已選 {sel_count} 集 · 跨源憑據嚴格隔離",
                                "{sel_count} selected · Credential isolated"
                            )
                        } else {
                            tr!(
                                "未勾选时将默认操作首集",
                                "未勾選時將預設操作首集",
                                "Defaults to first episode if none selected"
                            )
                            .to_owned()
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                Button::new(
                                    "vid-dock-stream",
                                    tr!("▶ 边下边播", "▶ 邊下邊播", "▶ Stream now"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .disabled(active_episodes.is_empty())
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.enqueue_selected_episodes(true, cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "vid-dock-enqueue",
                                    tr_format!(
                                        "↓ 加入下载队列 ({})",
                                        "↓ 加入下載佇列 ({})",
                                        "↓ Add to queue ({})",
                                        sel_count.max(usize::from(!active_episodes.is_empty()))
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .disabled(active_episodes.is_empty())
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.enqueue_selected_episodes(false, cx);
                                    },
                                )),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_magnet_tab(&self, bt_enabled: bool, cx: &Context<Self>) -> AnyElement {
        if !bt_enabled {
            return div()
                .p(px(24.))
                .rounded(px(CONTROL_RADIUS + 2.))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::sunken())
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(tr!(
                            "尚未配置磁力索引源",
                            "尚未配置磁力索引源",
                            "No torrent indexers configured"
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "添加协议第 3 版磁力索引实例后，作品详情页将按 IMDb / 片名与年份自动关联高清磁力源并按 infohash 去重。",
                            "新增協議第 3 版磁力索引實例後，作品詳情頁將按 IMDb / 片名與年份自動關聯高畫質磁力源並按 infohash 去重。",
                            "Configure protocol v3 torrent indexers to auto-link deduplicated HD magnets by IMDb ID or title."
                        )),
                )
                .child(
                    Button::new(
                        "vid-magnet-configure-btn",
                        tr!("配置磁力索引源", "設定磁力索引源", "Configure torrent indexers"),
                        Kind::Primary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_instances_modal(InstanceContractKind::Torrent, true, cx);
                    })),
                )
                .into_any_element();
        }

        if self.magnet_state.loading {
            return div()
                .py(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在按 IMDb / 片名并发检索磁力索引源并执行 infohash 去重…",
                    "正在按 IMDb / 片名並行檢索磁力索引源並執行 infohash 去重…",
                    "Searching torrent indexers and deduplicating by infohash…"
                ))
                .into_any_element();
        }

        if let Some(err) = &self.magnet_state.error {
            return widgets::error_text(err.clone()).into_any_element();
        }

        if self.magnet_state.items.is_empty() {
            return div()
                .py(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "未在已启用的磁力索引源中检索到匹配的高清资源",
                            "未在已啟用的磁力索引源中檢索到相符的高畫質資源",
                            "No matching magnets found across enabled indexers"
                        )),
                )
                .into_any_element();
        }

        let spec_filters: [(Option<&'static str>, &'static str); 4] = [
            (None, tr!("全部规格", "全部規格", "All")),
            (Some("4k"), "4K / 2160p"),
            (Some("1080"), "1080p"),
            (Some("remux"), "REMUX"),
        ];
        let active_spec = self.magnet_state.spec_filter.as_deref();
        let spec_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .children(spec_filters.into_iter().map(|(val, label)| {
                let on = active_spec == val;
                let next = val.map(str::to_owned);
                div()
                    .id(SharedString::from(format!(
                        "vid-mag-spec-{}",
                        val.unwrap_or("all")
                    )))
                    .h(px(24.))
                    .px(px(9.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if on {
                        theme::alpha(theme::accent(), 0.45)
                    } else {
                        theme::rule()
                    })
                    .bg(if on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.magnet_state.spec_filter = next.clone();
                        cx.notify();
                    }))
                    .child(label)
            }));

        let rows: Vec<AnyElement> = self
            .magnet_state
            .items
            .iter()
            .filter(|m| match active_spec {
                None => true,
                Some("4k") => {
                    let lower = m.name.to_ascii_lowercase();
                    lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd")
                }
                Some(key) => m.name.to_ascii_lowercase().contains(key),
            })
            .enumerate()
            .map(|(idx, m)| {
                let pips: usize = if m.seeders > 200 {
                    4
                } else if m.seeders > 80 {
                    3
                } else if m.seeders > 15 {
                    2
                } else {
                    1
                };
                let src_names: String = m
                    .hit_sources
                    .iter()
                    .map(|s| s.instance_name.as_str())
                    .collect::<Vec<_>>()
                    .join(" + ");
                let short_hash: String = m.infohash.chars().take(12).collect();
                let item_dl = m.clone();
                let item_stream = m.clone();
                let item_cloud = m.clone();
                let item_files = m.clone();
                let expanded_files = self.magnet_state.expanded_files.get(&m.infohash);
                let loading_files =
                    self.magnet_state.loading_files_hash.as_deref() == Some(m.infohash.as_str());

                div()
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .p(px(11.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme::ink())
                                            .child(m.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(8.))
                                            .text_size(px(11.3))
                                            .text_color(theme::ink_3())
                                            .child(
                                                widgets::mono(div())
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(5.))
                                                    .bg(theme::alpha(theme::accent(), 0.14))
                                                    .text_color(theme::accent())
                                                    .child(tr_format!(
                                                        "{} 源命中",
                                                        "{} 源命中",
                                                        "{} hits",
                                                        m.hit_sources.len()
                                                    )),
                                            )
                                            .child(src_names)
                                            .child(widgets::mono(div()).child(format!(
                                                "infohash: {short_hash}…"
                                            ))),
                                    ),
                            )
                            // 做种健康度四格信号条 + 体积
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_end()
                                                    .gap(px(2.))
                                                    .children((1..=4).map(|k| {
                                                        div()
                                                            .w(px(3.))
                                                            .h(px(4. + (k as f32) * 2.5))
                                                            .rounded(px(1.))
                                                            .bg(if k <= pips {
                                                                theme::accent()
                                                            } else {
                                                                theme::alpha(theme::ink(), 0.16)
                                                            })
                                                    })),
                                            )
                                            .child(
                                                widgets::mono(div())
                                                    .text_size(px(11.5))
                                                    .text_color(theme::ink_2())
                                                    .child(format!(
                                                        "S:{} / L:{}",
                                                        m.seeders, m.leechers
                                                    )),
                                            ),
                                    )
                                    .child(
                                        widgets::mono(div())
                                            .min_w(px(64.))
                                            .text_size(px(12.))
                                            .text_color(theme::ink())
                                            .child(format::bytes(m.size)),
                                    ),
                            )
                            // 操作按钮组
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("vid-mag-files-{idx}")),
                                            if loading_files {
                                                "…"
                                            } else {
                                                tr!("文件", "檔案", "Files")
                                            },
                                            Kind::Text,
                                        )
                                        .size(Size::Small)
                                        .on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.load_magnet_files(item_files.clone(), cx);
                                            },
                                        )),
                                    )
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("vid-mag-stream-{idx}")),
                                            tr!("▶ 边下边播", "▶ 邊下邊播", "▶ Stream"),
                                            Kind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.enqueue_magnet_item(
                                                    item_stream.clone(),
                                                    true,
                                                    cx,
                                                );
                                            },
                                        )),
                                    )
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("vid-mag-cloud-{idx}")),
                                            tr!("☁ 云离线", "☁ 雲離線", "☁ Cloud"),
                                            Kind::Secondary,
                                        )
                                        .size(Size::Small)
                                        .on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.offload_magnet_item(item_cloud.clone(), cx);
                                            },
                                        )),
                                    )
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("vid-mag-dl-{idx}")),
                                            tr!("↓ 下载", "↓ 下載", "↓ Download"),
                                            Kind::Primary,
                                        )
                                        .size(Size::Small)
                                        .on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                this.enqueue_magnet_item(
                                                    item_dl.clone(),
                                                    false,
                                                    cx,
                                                );
                                            },
                                        )),
                                    ),
                            ),
                    )
                    .when_some(expanded_files, |card, files| {
                        card.child(
                            div()
                                .pt(px(6.))
                                .border_t_1()
                                .border_color(theme::rule())
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .when(files.is_empty(), |box_el| {
                                    box_el.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::ink_3())
                                            .child(tr!(
                                                "该磁力源未返回预索引文件清单，加入队列后将经 DHT 获取元数据",
                                                "該磁力源未回傳預索引檔案清單，加入佇列後將經 DHT 取得中繼資料",
                                                "No pre-indexed file list; metadata will be fetched via DHT"
                                            )),
                                    )
                                })
                                .children(files.iter().take(12).map(|f| {
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_2())
                                        .child(
                                            widgets::mono(div())
                                                .min_w_0()
                                                .truncate()
                                                .child(f.path.clone()),
                                        )
                                        .child(
                                            widgets::mono(div())
                                                .flex_none()
                                                .text_color(theme::ink_3())
                                                .child(format::bytes(f.size)),
                                        )
                                })),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "已按 infohash 自动跨源去重合并命中源数与做种健康度；下载与边下边播严格零凭据隔离",
                        "已按 infohash 自動跨源去重合併命中源數與做種健康度；下載與邊下邊播嚴格零憑據隔離",
                        "Deduplicated by infohash across indexers; zero credential forwarding"
                    )),
            )
            .child(spec_bar)
            .child(div().flex().flex_col().gap(px(8.)).children(rows))
            .into_any_element()
    }
}
