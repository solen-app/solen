//! 影视左栏控制脊柱内嵌体（紧接共享顶冠 + `⌘K` 触发框之下）：
//! 上段为分类筛选与「★ 我的追更」，底部固定「实例源健康度」矩阵与管理入口。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::InstanceContractKind;
use solen_app::plugin::VideoCategoryKind;

use super::{VideoCategoryFilter, VideoState, unix_now_ms};
use crate::theme;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size};

impl VideoState {
    /// 渲染影视左栏内嵌体（挂在共享左栏顶冠 + `⌘K` 框正下方）。
    pub fn render_sidebar_inner(&self, cx: &Context<Self>) -> Div {
        let has_sources = self.has_configured_video_sources(cx);
        let now_ms = unix_now_ms();

        let count_of = |filter: &VideoCategoryFilter| -> String {
            if !has_sources {
                return "—".to_owned();
            }
            match filter {
                VideoCategoryFilter::All => self.wall_works.len().to_string(),
                VideoCategoryFilter::Follow => self.followed_works.len().to_string(),
                VideoCategoryFilter::Kind(k) => {
                    let key = match k {
                        VideoCategoryKind::Movie => "movie",
                        VideoCategoryKind::Series => "series",
                        VideoCategoryKind::Anime => "anime",
                        VideoCategoryKind::Doc => "doc",
                        VideoCategoryKind::Variety => "variety",
                        VideoCategoryKind::Other => "other",
                    };
                    self.wall_works
                        .iter()
                        .filter(|w| w.kind.eq_ignore_ascii_case(key))
                        .count()
                        .to_string()
                }
            }
        };

        let cats: [(VideoCategoryFilter, &'static str); 6] = [
            (
                VideoCategoryFilter::All,
                tr!("全部聚合", "全部聚合", "All sources"),
            ),
            (
                VideoCategoryFilter::Kind(VideoCategoryKind::Movie),
                tr!("电影", "電影", "Movies"),
            ),
            (
                VideoCategoryFilter::Kind(VideoCategoryKind::Series),
                tr!("剧集", "劇集", "Series"),
            ),
            (
                VideoCategoryFilter::Kind(VideoCategoryKind::Anime),
                tr!("动漫与短片", "動漫與短片", "Anime & Shorts"),
            ),
            (
                VideoCategoryFilter::Kind(VideoCategoryKind::Doc),
                tr!("纪录片", "紀錄片", "Documentaries"),
            ),
            (
                VideoCategoryFilter::Follow,
                tr!("★ 我的追更", "★ 我的追更", "★ Following"),
            ),
        ];

        let cat_rows: Vec<AnyElement> = cats
            .into_iter()
            .enumerate()
            .map(|(idx, (filter, label))| {
                let active = self.active_work.is_none() && self.category_filter == filter;
                let cnt = count_of(&filter);
                let filter_click = filter.clone();
                div()
                    .id(SharedString::from(format!("vid-side-cat-{idx}")))
                    .h(px(34.))
                    .px(px(11.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if active {
                        theme::alpha(theme::accent(), 0.36)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .bg(if active {
                        theme::alpha(theme::accent(), 0.13)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_category(filter_click.clone(), cx);
                    }))
                    .child(label)
                    .child(
                        widgets::mono(div())
                            .text_size(px(11.5))
                            .text_color(if active {
                                theme::accent()
                            } else {
                                theme::ink_3()
                            })
                            .child(cnt),
                    )
                    .into_any_element()
            })
            .collect();

        // 实例源健康度矩阵卡片（对齐 shots/07-dir-a-video-wall-1440-bloodmoon.png 左下）
        let vod_ok = self
            .video_instances
            .iter()
            .filter(|i| i.enabled && !i.is_adult && !i.is_circuit_open(now_ms))
            .count();
        let bt_ok = self
            .torrent_instances
            .iter()
            .filter(|i| i.enabled && !i.is_adult && !i.is_circuit_open(now_ms))
            .count();

        let health_bars: Vec<AnyElement> = self
            .video_instances
            .iter()
            .chain(self.torrent_instances.iter())
            .take(10)
            .map(|inst| {
                let color = if !inst.enabled {
                    theme::alpha(theme::ink(), 0.18)
                } else if inst.is_circuit_open(now_ms) {
                    theme::warn()
                } else {
                    theme::accent()
                };
                div()
                    .flex_1()
                    .h(px(4.))
                    .rounded_full()
                    .bg(color)
                    .into_any_element()
            })
            .collect();

        let preview_rows: Vec<AnyElement> = self
            .video_instances
            .iter()
            .filter(|i| !i.is_adult)
            .take(4)
            .map(|inst| {
                let circuit = inst.is_circuit_open(now_ms);
                let dot_col = if !inst.enabled {
                    theme::alpha(theme::ink(), 0.25)
                } else if circuit {
                    theme::warn()
                } else {
                    theme::accent()
                };
                let right_text = if !inst.enabled {
                    tr!("已停用", "已停用", "Off").to_owned()
                } else if circuit {
                    tr!("超时熔断", "逾時熔斷", "Circuit").to_owned()
                } else if let Some(ms) = inst.last_latency_ms {
                    format!("{ms} ms")
                } else {
                    tr!("就绪", "就緒", "Ready").to_owned()
                };
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(widgets::dot(dot_col, 6.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme::ink_2())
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
                            .child(right_text),
                    )
                    .into_any_element()
            })
            .collect();

        let has_preview = !preview_rows.is_empty();
        let health_card = div()
            .flex_none()
            .p(px(12.))
            .rounded(px(CONTROL_RADIUS + 2.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink_2())
                            .child(tr!("实例源健康度", "實例源健康度", "Instance health")),
                    )
                    .child(
                        widgets::mono(div())
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(format!("{vod_ok} VOD + {bt_ok} BT")),
                    ),
            )
            .when(!health_bars.is_empty(), |box_el| {
                box_el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .children(health_bars),
                )
            })
            .when(has_preview, |box_el| {
                box_el.child(div().flex().flex_col().gap(px(5.)).children(preview_rows))
            })
            .when(!has_preview, |box_el| {
                box_el.child(
                    div()
                        .text_size(px(11.8))
                        .line_height(px(17.))
                        .text_color(theme::ink_3())
                        .child(tr!(
                            "尚未配置任何实例地址，点击下方按钮添加或批量导入。",
                            "尚未配置任何實例位址，點擊下方按鈕新增或批次匯入。",
                            "No source instances yet. Add or batch import endpoints below."
                        )),
                )
            })
            .when(bt_ok > 0, |box_el| {
                box_el.child(
                    div()
                        .pt(px(6.))
                        .border_t_1()
                        .border_color(theme::rule())
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.8))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_color(theme::ink_2())
                                .child(widgets::dot(theme::accent(), 6.))
                                .child(tr!("磁力关联索引", "磁力關聯索引", "Torrent indexers")),
                        )
                        .child(
                            widgets::mono(div())
                                .text_size(px(11.))
                                .text_color(theme::accent())
                                .child(tr_format!("{bt_ok} 启用", "{bt_ok} 啟用", "{bt_ok} on")),
                        ),
                )
            })
            .child(
                Button::new(
                    "video-sidebar-manage-instances",
                    tr!("管理实例源", "管理實例源", "Manage instances"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_instances_modal(InstanceContractKind::Video, false, cx);
                })),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(10.))
            .child(div().flex().flex_col().gap(px(3.)).children(cat_rows))
            .child(health_card)
    }
}
