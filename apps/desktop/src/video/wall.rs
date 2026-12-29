//! 影视功能区右侧主舞台：
//! 1. 0 实例源纯净日冕暗场空态（零内置第三方站点，克制引导用户自行添加或批量导入）；
//! 2. 跨源聚合海报墙（顶部实例筛选与排序工具条、单源熔断非阻塞提示条、自适应海报网格）；
//! 3. 精密暗场光学几何占位封面 Canvas（同心星盘环 / 光谱三棱镜 / 偏心日食弧，杜绝破图与灰块）。

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, PathBuilder, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, canvas, div, img, point, px, size,
};
use solen_app::plugin::VideoCategoryKind;
use solen_app::{InstanceContractKind, MergedVideoWork, SourceQueryState};

use super::{
    VideoCategoryFilter, VideoEvent, VideoState, VideoWallSort, WorkDetailTab, unix_now_ms,
};
use crate::places::PlacesState;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size, ring};

impl VideoState {
    /// 渲染影视右侧主舞台（空态 / 海报墙 / 作品详情双 Tab）。
    pub fn render_stage(&mut self, places: &mut PlacesState, cx: &mut Context<Self>) -> AnyElement {
        if !self.has_configured_video_sources(cx) {
            return self.render_pure_empty_stage(cx).into_any_element();
        }
        if self.active_work.is_some() {
            return self.render_work_detail_stage(places, cx).into_any_element();
        }
        self.render_poster_wall_stage(places, cx).into_any_element()
    }

    /// 0 实例源时的纯净日冕暗场空态（零内置预设站点）。
    fn render_pure_empty_stage(&self, cx: &Context<Self>) -> Div {
        let has_video_plugin = !self
            .contract_plugins(InstanceContractKind::Video, cx)
            .is_empty();
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(28.))
            .py(px(32.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(
                div()
                    .max_w(px(480.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(16.))
                    .child(
                        canvas(
                            |_, _, _| {},
                            |bounds, (), window, _| {
                                ring::arc(bounds, 1.8, 0., 1., theme::outline(), window);
                                ring::arc(
                                    bounds,
                                    2.4,
                                    0.10,
                                    0.36,
                                    theme::alpha(theme::accent(), 0.78),
                                    window,
                                );
                                let inset = px(14.);
                                let inner = Bounds::new(
                                    point(bounds.origin.x + inset, bounds.origin.y + inset),
                                    size(
                                        bounds.size.width - inset * 2.,
                                        bounds.size.height - inset * 2.,
                                    ),
                                );
                                ring::arc(
                                    inner,
                                    1.2,
                                    0.,
                                    1.,
                                    theme::alpha(theme::ink(), 0.16),
                                    window,
                                );
                            },
                        )
                        .size(px(64.)),
                    )
                    .child(
                        div()
                            .px(px(10.))
                            .py(px(3.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::alpha(theme::accent(), 0.36))
                            .bg(theme::alpha(theme::accent(), 0.12))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::accent())
                            .child(tr!(
                                "零内置预设站点 · 用户自配多源实例",
                                "零內建預設站點 · 使用者自配多源實例",
                                "Zero built-in sites · User-configured instances"
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr!(
                                "尚未配置影视与磁力实例源",
                                "尚未配置影視與磁力實例源",
                                "No video or torrent source instances yet"
                            )),
                    )
                    .child(
                        div()
                            .text_center()
                            .text_size(px(13.))
                            .line_height(px(21.))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "Solen 主程序不内置任何具体第三方影视或种子站点。安装协议第 3 版影视或磁力适配器插件后，可在此单条添加或批量导入多个自建/公开接口，自动跨源去重、故障切线并关联高清磁力源。",
                                "Solen 主程式不內建任何具體第三方影視或種子站點。安裝協議第 3 版影視或磁力適配器外掛後，可在此單條新增或批次匯入多個自建/公開介面，自動跨源去重、故障切線並關聯高畫質磁力源。",
                                "Solen bundles no third-party media or torrent sites. Install protocol v3 video or torrent adapter plugins, then add or batch-import endpoints for cross-source merging, failover, and magnet linking."
                            )),
                    )
                    .child(
                        div()
                            .pt(px(4.))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap(px(10.))
                            .child(
                                Button::new(
                                    "video-empty-add-instances",
                                    tr!(
                                        "添加或批量导入实例源",
                                        "新增或批次匯入實例源",
                                        "Add or batch import instances"
                                    ),
                                    Kind::Primary,
                                )
                                .size(Size::Regular)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_instances_modal(InstanceContractKind::Video, true, cx);
                                })),
                            )
                            .when(!has_video_plugin, |row| {
                                row.child(
                                    Button::new(
                                        "video-empty-open-plugins",
                                        tr!("前往插件管理…", "前往外掛管理…", "Open Plugins…"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Regular)
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(VideoEvent::OpenPlugins);
                                    })),
                                )
                            }),
                    ),
            )
    }

    fn render_poster_wall_stage(
        &mut self,
        places: &mut PlacesState,
        cx: &mut Context<Self>,
    ) -> Div {
        let now_ms = unix_now_ms();
        let active_vods: Vec<_> = self
            .video_instances
            .iter()
            .filter(|i| i.enabled && !i.is_adult)
            .cloned()
            .collect();
        let healthy_cnt = active_vods
            .iter()
            .filter(|i| !i.is_circuit_open(now_ms))
            .count();
        let circuit_names: Vec<String> = active_vods
            .iter()
            .filter(|i| i.is_circuit_open(now_ms))
            .map(|i| i.name.clone())
            .collect();
        let bt_count = self
            .torrent_instances
            .iter()
            .filter(|i| i.enabled && !i.is_adult && !i.is_circuit_open(now_ms))
            .count();

        let filter_pills = {
            let all_on = self.source_filter.is_none();
            let mut pills: Vec<AnyElement> = vec![
                div()
                    .id("vid-wall-filter-all")
                    .h(px(30.))
                    .px(px(11.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if all_on {
                        theme::alpha(theme::accent(), 0.48)
                    } else {
                        theme::rule()
                    })
                    .bg(if all_on {
                        theme::alpha(theme::accent(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(if all_on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if all_on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_source_filter(None, cx);
                    }))
                    .child(tr_format!(
                        "全部已启用实例 ({healthy_cnt}/{} 正常)",
                        "全部已啟用實例 ({healthy_cnt}/{} 正常)",
                        "All enabled ({healthy_cnt}/{})",
                        active_vods.len()
                    ))
                    .into_any_element(),
            ];
            for inst in active_vods.iter().take(3) {
                let on = self.source_filter.as_deref() == Some(inst.id.as_str());
                let inst_id = inst.id.clone();
                let ms_str = inst.last_latency_ms.map(|m| format!("{m}ms"));
                pills.push(
                    div()
                        .id(SharedString::from(format!("vid-wall-filter-{}", inst.id)))
                        .h(px(30.))
                        .px(px(10.))
                        .rounded(px(8.))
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
                        .gap(px(6.))
                        .text_size(px(12.))
                        .text_color(if on { theme::ink() } else { theme::ink_2() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_source_filter(Some(inst_id.clone()), cx);
                        }))
                        .child(inst.name.clone())
                        .when_some(ms_str, |el, ms| {
                            el.child(
                                widgets::mono(div())
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(ms),
                            )
                        })
                        .into_any_element(),
                );
            }
            pills
        };

        let toolbar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .children(filter_pills),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .when(
                        matches!(self.category_filter, VideoCategoryFilter::Follow),
                        |row| {
                            row.child(
                                Button::new(
                                    "vid-check-follow-updates",
                                    tr!("立即检查更新", "立即檢查更新", "Check updates"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.check_follow_updates_now(cx);
                                    },
                                )),
                            )
                        },
                    )
                    .child(
                        Button::new("vid-wall-sort-cycle", self.sort.label(), Kind::Secondary)
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = match this.sort {
                                    VideoWallSort::Latest => VideoWallSort::Rating,
                                    VideoWallSort::Rating => VideoWallSort::Sources,
                                    VideoWallSort::Sources => VideoWallSort::Latest,
                                };
                                this.set_sort(next, cx);
                            })),
                    )
                    .child(
                        Button::new(
                            "vid-wall-manage-instances",
                            tr!("管理实例源", "管理實例源", "Manage instances"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_instances_modal(InstanceContractKind::Video, false, cx);
                        })),
                    ),
            );

        // 非阻塞熔断提示条
        let circuit_banner = (!self.circuit_dismissed && !circuit_names.is_empty()).then(|| {
            let names_joined = circuit_names.join("、");
            div()
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(theme::alpha(theme::warn(), 0.36))
                .bg(theme::alpha(theme::warn(), 0.08))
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
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .child(widgets::dot(theme::warn(), 6.))
                        .child(
                            div().min_w_0().truncate().child(tr_format!(
                                "{names_joined} 响应超时（>3.5s）已自动熔断，不影响其余 {healthy_cnt} 个影视源与 {bt_count} 个磁力源",
                                "{names_joined} 回應逾時（>3.5s）已自動熔斷，不影響其餘 {healthy_cnt} 個影視源與 {bt_count} 個磁力源",
                                "{names_joined} timed out (>3.5s) and tripped circuit breaker; {healthy_cnt} video & {bt_count} torrent sources unaffected"
                            )),
                        ),
                )
                .child(
                    Button::new(
                        "vid-circuit-inspect",
                        tr!("查看探活明细", "查看探活明細", "Inspect"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_instances_modal(InstanceContractKind::Video, false, cx);
                    })),
                )
        });

        // 构造待渲染作品列表（追更分类优先使用持久化追更表 + 海报墙交集）
        let visible_works: Vec<MergedVideoWork> = match &self.category_filter {
            VideoCategoryFilter::All => self.wall_works.clone(),
            VideoCategoryFilter::Follow => {
                if !self.followed_works.is_empty() {
                    self.followed_works
                        .iter()
                        .map(|fw| MergedVideoWork {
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
                            update_badge: (fw.new_episodes_count > 0).then(|| {
                                tr_format!("+{} 新集", "+{} 新集", "+{} new", fw.new_episodes_count)
                            }),
                            identities: fw.identities.clone(),
                            is_fuzzy_match: false,
                            is_split: false,
                            is_following: true,
                            sources: fw.sources.clone(),
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            }
            VideoCategoryFilter::Kind(k) => {
                let code = match k {
                    VideoCategoryKind::Movie => "movie",
                    VideoCategoryKind::Series => "series",
                    VideoCategoryKind::Anime => "anime",
                    VideoCategoryKind::Doc => "doc",
                    VideoCategoryKind::Variety => "variety",
                    VideoCategoryKind::Other => "other",
                };
                self.wall_works
                    .iter()
                    .filter(|w| w.kind.eq_ignore_ascii_case(code))
                    .cloned()
                    .collect()
            }
        };

        let failed_summary = self.wall_statuses.iter().find_map(|st| match &st.state {
            SourceQueryState::Failed { message } => Some(format!("{}：{message}", st.source_name)),
            _ => None,
        });

        let grid_body: AnyElement = if self.wall_loading && visible_works.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::ink_3())
                .child(tr!(
                    "正在并发聚合各实例源目录…",
                    "正在並行聚合各實例源目錄…",
                    "Loading works from enabled instances…"
                ))
                .into_any_element()
        } else if visible_works.is_empty() {
            let empty_text = self
                .wall_error
                .clone()
                .or(failed_summary)
                .unwrap_or_else(|| {
                    if matches!(self.category_filter, VideoCategoryFilter::Follow) {
                        tr!(
                            "暂无追更作品，进入作品详情点击「★ 追更」即可追踪新集",
                            "暫無追更作品，進入作品詳情點擊「★ 追更」即可追蹤新集",
                            "No followed works yet. Click ★ Follow in any work detail."
                        )
                        .to_owned()
                    } else {
                        tr!(
                            "当前筛选条件下暂无可展示的作品",
                            "目前篩選條件下暫無可顯示的作品",
                            "No works match the current filter"
                        )
                        .to_owned()
                    }
                });
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child(empty_text),
                )
                .child(
                    Button::new(
                        "vid-wall-reload",
                        tr!("重新加载", "重新載入", "Reload"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_wall(cx);
                    })),
                )
                .into_any_element()
        } else {
            let cards: Vec<AnyElement> = visible_works
                .into_iter()
                .enumerate()
                .map(|(idx, work)| {
                    let poster_img = work
                        .poster
                        .as_deref()
                        .and_then(|u| places.get_or_queue_image(u));
                    self.render_poster_card(idx, work, poster_img, bt_count, cx)
                })
                .collect();
            div()
                .id("video-poster-wall-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .pr(px(6.))
                .child(
                    div()
                        .grid()
                        .grid_cols(4)
                        .gap(px(14.))
                        .pb(px(16.))
                        .children(cards),
                )
                .into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(18.))
            .pt(px(12.))
            .pb(px(14.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(toolbar)
            .children(circuit_banner)
            .child(grid_body)
    }

    fn render_poster_card(
        &self,
        idx: usize,
        work: MergedVideoWork,
        poster_img: Option<std::sync::Arc<gpui_kit::RenderImage>>,
        bt_count: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let work_click = work.clone();
        let src_count = work.sources.len().max(1);
        let sub_line = match (work.year, work.region.as_deref()) {
            (Some(y), Some(r)) => format!("{y} · {r}"),
            (Some(y), None) => format!("{y} · {}", work.kind),
            (None, Some(r)) => format!("{r} · {}", work.kind),
            (None, None) => work.kind.clone(),
        };
        let art: AnyElement = if let Some(decoded) = poster_img {
            img(decoded)
                .size_full()
                .object_fit(ObjectFit::Cover)
                .into_any_element()
        } else {
            render_optical_placeholder(&work)
        };

        div()
            .id(SharedString::from(format!("vid-poster-card-{idx}")))
            .flex()
            .flex_col()
            .gap(px(7.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_work(work_click.clone(), WorkDetailTab::Online, cx);
            }))
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(270.))
                    .rounded(px(CONTAINER_RADIUS - 4.))
                    .border_1()
                    .border_color(theme::rule())
                    .hover(|s| s.border_color(theme::alpha(theme::accent(), 0.55)))
                    .bg(theme::moon())
                    .overflow_hidden()
                    .child(art)
                    // 左上：多源可用角标
                    .child(
                        div()
                            .absolute()
                            .top(px(8.))
                            .left(px(8.))
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::alpha(theme::ink(), 0.14))
                            .bg(theme::alpha(theme::moon(), 0.82))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(10.8))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(widgets::dot(theme::accent(), 5.))
                            .child(tr_format!(
                                "{src_count} 源可用",
                                "{src_count} 源可用",
                                "{src_count} src"
                            )),
                    )
                    // 右上：评分角标
                    .when_some(work.rating.clone(), |card, rating| {
                        card.child(
                            widgets::mono(div())
                                .absolute()
                                .top(px(8.))
                                .right(px(8.))
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(theme::alpha(theme::ink(), 0.14))
                                .bg(theme::alpha(theme::moon(), 0.82))
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ink())
                                .child(rating),
                        )
                    })
                    // 底栏：更新集数 + BT 关联数
                    .child(
                        div()
                            .absolute()
                            .left(px(8.))
                            .right(px(8.))
                            .bottom(px(8.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .max_w(px(130.))
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(theme::alpha(theme::moon(), 0.84))
                                    .truncate()
                                    .text_size(px(10.8))
                                    .text_color(theme::ink_2())
                                    .child(work.update_badge.clone().unwrap_or_else(|| {
                                        if work.is_fuzzy_match {
                                            tr!("可能是同一部", "可能是同一部", "Fuzzy match")
                                                .to_owned()
                                        } else if let Some(eps) = work.episodes_total {
                                            tr_format!("共 {eps} 集", "共 {eps} 集", "{eps} eps")
                                        } else {
                                            work.kind.clone()
                                        }
                                    })),
                            )
                            .when(bt_count > 0, |row| {
                                row.child(
                                    widgets::mono(div())
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(theme::alpha(theme::accent(), 0.42))
                                        .bg(theme::alpha(theme::moon(), 0.86))
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::accent())
                                        .child(format!("+{bt_count} BT")),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(work.title),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(11.8))
                    .text_color(theme::ink_3())
                    .child(sub_line),
            )
            .into_any_element()
    }
}

/// 精密暗场光学几何无封面占位（同心星盘环 / 光谱棱镜 / 偏心日食弧 + 等宽代号，杜绝破图与灰块）。
pub(super) fn render_optical_placeholder(work: &MergedVideoWork) -> AnyElement {
    let hash: usize = work.merge_key.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(b as usize)
    });
    let variant = hash % 3;
    let code_prefix: String = work
        .title
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(3)
        .collect::<String>()
        .to_ascii_uppercase();
    let code = if code_prefix.is_empty() {
        format!("SOL·{:02}", hash % 97 + 1)
    } else {
        format!("{code_prefix}·{:02}", work.year.unwrap_or(26) % 100)
    };
    let caption = work.region.clone().unwrap_or_else(|| work.kind.clone());

    div()
        .size_full()
        .bg(gpui_kit::linear_gradient(
            180.,
            gpui_kit::linear_color_stop(theme::alpha(theme::accent(), 0.06), 0.),
            gpui_kit::linear_color_stop(theme::moon(), 1.),
        ))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(10.))
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let accent = theme::accent();
                    let outline = theme::alpha(theme::ink(), 0.22);
                    match variant {
                        // 0: 同心星盘测距环
                        0 => {
                            ring::arc(bounds, 1.3, 0., 1., theme::alpha(accent, 0.45), window);
                            let in1 = px(14.);
                            let b1 = Bounds::new(
                                point(bounds.origin.x + in1, bounds.origin.y + in1),
                                size(bounds.size.width - in1 * 2., bounds.size.height - in1 * 2.),
                            );
                            ring::arc(b1, 1.1, 0., 1., outline, window);
                            let in2 = px(28.);
                            let b2 = Bounds::new(
                                point(bounds.origin.x + in2, bounds.origin.y + in2),
                                size(bounds.size.width - in2 * 2., bounds.size.height - in2 * 2.),
                            );
                            ring::arc(b2, 1.8, 0.08, 0.62, accent, window);
                        }
                        // 1: 光谱折射三棱镜
                        1 => {
                            let cx = bounds.origin.x + bounds.size.width * 0.5;
                            let top = point(cx, bounds.origin.y + px(12.));
                            let right = point(
                                bounds.origin.x + bounds.size.width - px(10.),
                                bounds.origin.y + bounds.size.height - px(14.),
                            );
                            let left = point(
                                bounds.origin.x + px(10.),
                                bounds.origin.y + bounds.size.height - px(14.),
                            );
                            let mut pb = PathBuilder::stroke(px(1.6));
                            pb.move_to(top);
                            pb.line_to(right);
                            pb.line_to(left);
                            pb.line_to(top);
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, theme::alpha(accent, 0.72));
                            }
                            let mut ray = PathBuilder::stroke(px(1.3));
                            ray.move_to(point(
                                bounds.origin.x + px(4.),
                                bounds.origin.y + bounds.size.height * 0.54,
                            ));
                            ray.line_to(point(
                                cx - px(8.),
                                bounds.origin.y + bounds.size.height * 0.50,
                            ));
                            ray.move_to(point(
                                cx + px(8.),
                                bounds.origin.y + bounds.size.height * 0.50,
                            ));
                            ray.line_to(point(
                                bounds.origin.x + bounds.size.width - px(4.),
                                bounds.origin.y + bounds.size.height * 0.40,
                            ));
                            if let Ok(path) = ray.build() {
                                window.paint_path(path, outline);
                            }
                        }
                        // 2: 偏心日食弧
                        _ => {
                            ring::arc(bounds, 1.1, 0., 1., outline, window);
                            ring::arc(bounds, 2.2, 0.14, 0.72, accent, window);
                            let inset = px(18.);
                            let inner = Bounds::new(
                                point(
                                    bounds.origin.x + inset - px(3.),
                                    bounds.origin.y + inset + px(2.),
                                ),
                                size(
                                    bounds.size.width - inset * 2.,
                                    bounds.size.height - inset * 2.,
                                ),
                            );
                            ring::arc(inner, 1.3, 0., 1., theme::alpha(theme::ink(), 0.34), window);
                        }
                    }
                },
            )
            .size(px(88.)),
        )
        .child(
            widgets::mono(div())
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::ink_2())
                .child(code),
        )
        .child(
            div()
                .max_w(px(140.))
                .truncate()
                .text_size(px(11.))
                .text_color(theme::ink_3())
                .child(caption),
        )
        .into_any_element()
}
