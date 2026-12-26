//! 按数据类型复用的统一视频选轨预览组件（同时挂载于下载舞台与 `⌘K` 粘贴浮层外壳）。
//!
//! 包含五大同源视图积木：
//! 1. 媒体头部读数卡（HTTPS 封面经宿主 `ContractImageCache` 受控代理渲染，无图时低饱和几何色板占位，展示标题、来源、时长与协议/档数摘要）；
//! 2. 降噪后的画质档位与候选流列表（`Item::tooltip` 悬停展示原始技术地址，支持键盘 `Tab` 焦点环与空格/回车选择）；
//! 3. 多音轨（含 `alternate` 备选折叠与内嵌复用全轨开关）、多字幕（含交付方式联动）与容器格式选项组；
//! 4. 点播关键帧精确时间段裁切控件（即时起止时间校验 + 首帧向后对齐关键帧说明）；
//! 5. 保存位置单行可展开摘要条（默认单行降密，重名冲突询问或路径/磁盘异常时自动原地展开）。

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement as _, ParentElement as _, RenderImage, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use hs_m3u8_core::Url;
use solen_app::plugin::ImageAspect;
use solen_app::{
    ClipRange, DuplicatePolicy, Offer, OutputKind, OutputPreview, Recognized, RequiredTracksCheck,
    Settings, SubtitleDelivery,
};

use crate::places::image_cache::render_artwork;
use crate::stage::{Choosing, FolderSource, Group, GroupBody, Item, Note, Options, Pick, Picks};
use crate::widgets::{self, Button, CONTROL_CONTEXT, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

/// 媒体头部卡片展示的结构化元数据。
#[derive(Debug, Clone, PartialEq)]
pub struct VodMediaMeta {
    pub title: String,
    pub source_label: Option<String>,
    pub duration: Option<Duration>,
    pub live: bool,
    pub kind_badge: String,
    pub tier_summary: Option<String>,
    pub thumbnail_url: Option<String>,
    pub seed: String,
}

impl VodMediaMeta {
    /// 从任意待选轨/待确认 `Offer` 提取统一媒体头部元数据。
    pub fn from_offer(
        offer: &Offer,
        fallback_title: &str,
        url: &Url,
        thumbnail_override: Option<&str>,
        uploader_override: Option<&str>,
    ) -> Self {
        let host = url.host_str().map(str::to_owned);
        let sanitize_https = |raw: Option<&str>| -> Option<String> {
            let trimmed = raw?.trim();
            trimmed
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
                .then(|| trimmed.to_owned())
        };

        match offer {
            Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) => {
                let dur = format::probe_duration(probe);
                let duration = (!probe.live && !dur.is_zero()).then_some(dur);
                let is_dash = url.path().to_ascii_lowercase().ends_with(".mpd");
                let kind_badge = if is_dash {
                    "DASH".to_owned()
                } else {
                    "HLS".to_owned()
                };
                let tier_summary = if let Some(master) = &probe.master {
                    let count = master.variants.len();
                    let best = master
                        .variants
                        .iter()
                        .max_by_key(|v| {
                            v.resolution
                                .map_or(0, |r| u64::from(r.width) * u64::from(r.height))
                        })
                        .map(format::variant);
                    match (count, best) {
                        (n, Some(top)) if n > 1 => Some(tr_format!(
                            "{n} 档 · 最高 {top}",
                            "{n} 檔 · 最高 {top}",
                            "{n} tiers · up to {top}"
                        )),
                        (_, Some(top)) => Some(top),
                        _ => None,
                    }
                } else {
                    probe
                        .tracks
                        .first()
                        .map(|t| tr_format!("{} 分片", "{} 片段", "{} segments", t.segments))
                };
                Self {
                    title: fallback_title.to_owned(),
                    source_label: uploader_override
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .or(host),
                    duration,
                    live: probe.live,
                    kind_badge,
                    tier_summary,
                    thumbnail_url: sanitize_https(thumbnail_override),
                    seed: url.as_str().to_owned(),
                }
            }
            Offer::WebQuality(resolved) => {
                let title = if resolved.media.title.trim().is_empty() {
                    fallback_title.to_owned()
                } else {
                    resolved.media.title.clone()
                };
                let duration = resolved
                    .media
                    .duration
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .map(Duration::from_secs_f64);
                let live = !matches!(resolved.media.live, solen_app::plugin::Live::No);
                let video_tiers = resolved
                    .choices
                    .iter()
                    .filter(|c| c.video.is_some())
                    .count();
                let top_tier = resolved.choices.first().map(crate::stage::web_tier);
                let tier_summary = match (video_tiers, top_tier) {
                    (n, Some(top)) if n > 1 => Some(tr_format!(
                        "{n} 档 · 最高 {top}",
                        "{n} 檔 · 最高 {top}",
                        "{n} tiers · up to {top}"
                    )),
                    (_, top) => top,
                };
                let source_label = uploader_override
                    .or(resolved.media.uploader.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        (!resolved.media.source.trim().is_empty())
                            .then(|| resolved.media.source.clone())
                    })
                    .or(host);
                Self {
                    title,
                    source_label,
                    duration,
                    live,
                    kind_badge: tr!("在线视频", "線上影片", "Web Video").to_owned(),
                    tier_summary,
                    thumbnail_url: sanitize_https(
                        thumbnail_override.or(resolved.media.thumbnail.as_deref()),
                    ),
                    seed: url.as_str().to_owned(),
                }
            }
            Offer::Confirm(Recognized::File(file)) => {
                let ext = Path::new(&fallback_title)
                    .extension()
                    .and_then(|e| e.to_str())
                    .filter(|e| !e.is_empty())
                    .map_or_else(
                        || tr!("直链媒体", "直鏈媒體", "Direct Media").to_owned(),
                        |e| e.to_ascii_uppercase(),
                    );
                Self {
                    title: fallback_title.to_owned(),
                    source_label: uploader_override
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .or(host),
                    duration: None,
                    live: false,
                    kind_badge: ext,
                    tier_summary: file.length.map(format::bytes),
                    thumbnail_url: sanitize_https(thumbnail_override),
                    seed: url.as_str().to_owned(),
                }
            }
            Offer::Confirm(Recognized::FlvLive(_)) => Self {
                title: fallback_title.to_owned(),
                source_label: uploader_override
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .or(host),
                duration: None,
                live: true,
                kind_badge: "HTTP-FLV".to_owned(),
                tier_summary: None,
                thumbnail_url: sanitize_https(thumbnail_override),
                seed: url.as_str().to_owned(),
            },
            _ => Self {
                title: fallback_title.to_owned(),
                source_label: host,
                duration: None,
                live: false,
                kind_badge: "MEDIA".to_owned(),
                tier_summary: None,
                thumbnail_url: sanitize_https(thumbnail_override),
                seed: url.as_str().to_owned(),
            },
        }
    }
}

/// 独立外壳（如 `⌘K` 粘贴浮层）渲染选轨预览所需的派生视图规格。
pub struct StandaloneVodSpec {
    pub choosing: Choosing,
    pub notes: Vec<Note>,
    pub primary_label: String,
    pub primary_detail: Option<String>,
    pub ready: bool,
    pub total_duration: Option<Duration>,
}

/// 从 `Offer` 与 `Picks` 构造与主下载舞台同源的选轨规格（无 `Row` 依赖，供 `⌘K` 浮层及单测直接驱动）。
pub fn build_standalone_vod_spec(
    offer: &Offer,
    picks: &Picks,
    settings: Option<&Settings>,
) -> StandaloneVodSpec {
    match offer {
        Offer::Quality(probe) => {
            let master = probe.master.as_ref().expect("Quality 必含主播放列表");
            let duration = format::probe_duration(probe);
            let total_duration = (!probe.live && !duration.is_zero()).then_some(duration);
            let mut order: Vec<usize> = (0..master.variants.len()).collect();
            order.sort_by_key(|&index| {
                let variant = &master.variants[index];
                let pixels = variant
                    .resolution
                    .map_or(0, |r| u64::from(r.width) * u64::from(r.height));
                std::cmp::Reverse((pixels, variant.bandwidth.unwrap_or(0)))
            });
            let items: Vec<Item> = order
                .iter()
                .map(|&index| Item {
                    at: index,
                    title: format::variant(&master.variants[index]),
                    detail: crate::stage::hls_variant_detail(
                        &master.variants[index],
                        probe.live,
                        duration,
                    ),
                    tag: None,
                    tooltip: None,
                    selected: index == picks.tier,
                    usable: true,
                })
                .collect();
            let selected = master
                .variants
                .get(picks.tier)
                .unwrap_or(&master.selected.variant);
            let mut groups = crate::stage::hls_audio_groups(probe, picks);
            groups.extend(crate::stage::live_hls_groups(probe, picks));
            groups.extend(crate::stage::subtitle_groups(probe, picks));
            groups.push(crate::stage::outputs(
                picks.output,
                picks.audio_only,
                picks.more_formats,
            ));

            let missing_required = picks.missing_required_languages(offer, settings);
            let clip_check = picks.clip_validation(offer);
            let ready = clip_check.is_ok() && !picks.requires_manual_audio_choice(offer);
            let chosen_label = if picks.audio_only {
                tr!("仅音频", "僅音訊", "Audio only").to_owned()
            } else {
                format::variant(selected)
            };
            let verb = if probe.live {
                tr!("开始录制", "開始錄製", "Record")
            } else {
                tr!("开始下载", "開始下載", "Download")
            };
            let primary_detail = match &clip_check {
                Ok(Some(range)) => {
                    let s = format::clock_ms_compact(range.start_ms());
                    let e = range.end_ms().map_or_else(
                        || tr!("结尾", "結尾", "end").to_owned(),
                        format::clock_ms_compact,
                    );
                    Some(tr_format!("截取 {s}–{e}", "截取 {s}–{e}", "Clip {s}–{e}"))
                }
                _ => selected
                    .bandwidth
                    .filter(|_| !probe.live && !picks.audio_only && !duration.is_zero())
                    .map(|bw| format::size_bound(bw, duration)),
            };
            let mut notes = Vec::new();
            if picks.subtitles.len() >= 2
                && picks.output == OutputKind::Mp4
                && matches!(
                    picks.subtitle_delivery,
                    SubtitleDelivery::Embed | SubtitleDelivery::Both
                )
            {
                notes.push(Note::plain(tr!(
                    "已选多条内封软字幕；如需完整保留多轨字幕名称与默认标记，可切换为 MKV",
                    "已選多條內封軟字幕；如需完整保留多軌字幕名稱與預設標記，可切換為 MKV",
                    "Multiple embedded soft subtitles selected. Switch to MKV for full multi-track metadata support."
                )));
            }
            StandaloneVodSpec {
                choosing: Choosing {
                    options: Options::Tiers {
                        items,
                        rings: Vec::new(),
                    },
                    groups,
                    can_clip: !probe.live,
                    missing_required,
                },
                notes,
                primary_label: format!("{verb} · {chosen_label}"),
                primary_detail,
                ready,
                total_duration,
            }
        }
        Offer::Confirm(Recognized::Hls(probe)) => {
            let duration = format::probe_duration(probe);
            let total_duration = (!probe.live && !duration.is_zero()).then_some(duration);
            let mut groups = crate::stage::hls_audio_groups(probe, picks);
            groups.extend(crate::stage::live_hls_groups(probe, picks));
            groups.extend(crate::stage::subtitle_groups(probe, picks));
            groups.push(crate::stage::outputs(
                picks.output,
                picks.audio_only,
                picks.more_formats,
            ));
            let missing_required = picks.missing_required_languages(offer, settings);
            let clip_check = picks.clip_validation(offer);
            let ready = clip_check.is_ok() && !picks.requires_manual_audio_choice(offer);
            let primary_detail = match &clip_check {
                Ok(Some(range)) => {
                    let s = format::clock_ms_compact(range.start_ms());
                    let e = range.end_ms().map_or_else(
                        || tr!("结尾", "結尾", "end").to_owned(),
                        format::clock_ms_compact,
                    );
                    Some(tr_format!("截取 {s}–{e}", "截取 {s}–{e}", "Clip {s}–{e}"))
                }
                _ => probe
                    .master
                    .as_ref()
                    .and_then(|m| m.selected.variant.bandwidth)
                    .filter(|_| !probe.live && !picks.audio_only && !duration.is_zero())
                    .map(|bw| format::size_bound(bw, duration)),
            };
            let verb = if probe.live {
                tr!("开始录制", "開始錄製", "Start recording")
            } else {
                tr!("开始下载", "開始下載", "Start download")
            };
            let mut notes = Vec::new();
            if picks.subtitles.len() >= 2
                && picks.output == OutputKind::Mp4
                && matches!(
                    picks.subtitle_delivery,
                    SubtitleDelivery::Embed | SubtitleDelivery::Both
                )
            {
                notes.push(Note::plain(tr!(
                    "已选多条内封软字幕；如需完整保留多轨字幕名称与默认标记，可切换为 MKV",
                    "已選多條內封軟字幕；如需完整保留多軌字幕名稱與預設標記，可切換為 MKV",
                    "Multiple embedded soft subtitles selected. Switch to MKV for full multi-track metadata support."
                )));
            }
            StandaloneVodSpec {
                choosing: Choosing {
                    options: Options::None,
                    groups,
                    can_clip: !probe.live,
                    missing_required,
                },
                notes,
                primary_label: verb.to_owned(),
                primary_detail,
                ready,
                total_duration,
            }
        }
        Offer::WebQuality(resolved) => {
            let items: Vec<Item> = resolved
                .choices
                .iter()
                .enumerate()
                .map(|(index, option)| Item {
                    at: index,
                    title: crate::stage::web_tier(option),
                    detail: crate::stage::web_choice_detail(option),
                    tag: None,
                    tooltip: None,
                    selected: index == picks.tier,
                    usable: true,
                })
                .collect();
            let option = &resolved.choices[picks.tier];
            let mut groups = Vec::new();
            groups.extend(crate::stage::web_subtitle_groups(resolved, picks));
            if let Some(container_group) = crate::stage::web_containers(option, picks.web_container)
            {
                groups.push(container_group);
            }
            let missing_required = picks.missing_required_languages(offer, settings);
            let mut notes = Vec::new();
            if option.mp4_incompatible_reason().is_some() {
                notes.push(Note::plain(tr!(
                    "当前画质编码不支持封装为 MP4，已自动联动为兼容容器",
                    "目前畫質編碼不支援封裝為 MP4，已自動聯動為相容容器",
                    "Selected codecs are incompatible with MP4; switched to a compatible container."
                )));
            }
            let tier = crate::stage::web_tier(option);
            let primary_label = if option.is_generic_asset() && resolved.choices.len() == 1 {
                tr!("开始下载", "開始下載", "Start download").to_owned()
            } else {
                tr_format!(
                    "开始下载 · {tier}",
                    "開始下載 · {tier}",
                    "Download · {tier}"
                )
            };
            let primary_detail = option.size.map(|sz| {
                let approx = if sz.exact {
                    ""
                } else {
                    tr!("约 ", "約 ", "≈ ")
                };
                format!("{approx}{}", format::bytes(sz.bytes))
            });
            let total_duration = resolved
                .media
                .duration
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(Duration::from_secs_f64);
            StandaloneVodSpec {
                choosing: Choosing {
                    options: if option.is_generic_asset() && resolved.choices.len() == 1 {
                        Options::None
                    } else {
                        Options::Tiers {
                            items,
                            rings: Vec::new(),
                        }
                    },
                    groups,
                    can_clip: false,
                    missing_required,
                },
                notes,
                primary_label,
                primary_detail,
                ready: true,
                total_duration,
            }
        }
        Offer::Confirm(Recognized::FlvLive(_)) => StandaloneVodSpec {
            choosing: Choosing::new(Options::None, crate::stage::live_flv_groups(picks)),
            notes: Vec::new(),
            primary_label: tr!("开始录制", "開始錄製", "Start recording").to_owned(),
            primary_detail: None,
            ready: true,
            total_duration: None,
        },
        Offer::Confirm(Recognized::File(file)) => StandaloneVodSpec {
            choosing: Choosing::new(Options::None, Vec::new()),
            notes: Vec::new(),
            primary_label: tr!("开始下载", "開始下載", "Start download").to_owned(),
            primary_detail: file.length.map(format::bytes),
            ready: true,
            total_duration: None,
        },
        _ => StandaloneVodSpec {
            choosing: Choosing::new(Options::None, Vec::new()),
            notes: Vec::new(),
            primary_label: tr!("开始下载", "開始下載", "Start download").to_owned(),
            primary_detail: None,
            ready: true,
            total_duration: None,
        },
    }
}

/// 渲染统一媒体头部信息卡（支持 HTTPS 缩略图安全代理与无图程序化几何色板占位）。
/// `show_title = false` 用于下载舞台（左上标题区已有主标题，仅补充封面、上传者、总时长与档数徽章）。
pub fn render_media_header(
    meta: &VodMediaMeta,
    decoded_thumb: Option<Arc<RenderImage>>,
    show_title: bool,
) -> Div {
    let (thumb_w, thumb_h) = if show_title { (96., 54.) } else { (76., 43.) };
    let artwork = render_artwork(
        decoded_thumb,
        &meta.seed,
        &meta.title,
        ImageAspect::Wide,
        thumb_w,
        thumb_h,
        8.,
    );

    let mut pills: Vec<String> = Vec::new();
    if let Some(src) = &meta.source_label {
        pills.push(src.clone());
    }
    if meta.live {
        pills.push(tr!("直播流", "直播串流", "LIVE").to_owned());
    } else if let Some(dur) = meta.duration {
        pills.push(format::clock(dur));
    }
    if let Some(summary) = &meta.tier_summary {
        pills.push(summary.clone());
    }

    let badge = div()
        .px(px(7.))
        .py(px(2.))
        .rounded(px(5.))
        .border_1()
        .border_color(theme::outline())
        .bg(theme::wash())
        .flex_none()
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::ink_2())
        .child(meta.kind_badge.clone());

    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(artwork)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .when(show_title, |col| {
                    col.child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .truncate()
                            .child(meta.title.clone()),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(7.))
                        .child(badge)
                        .when(!pills.is_empty(), |row| {
                            row.child(
                                div()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_2())
                                    .truncate()
                                    .child(pills.join(" · ")),
                            )
                        }),
                ),
        )
}

/// 渲染缺失预设必选音轨/字幕语言的醒目提示条。
pub fn render_missing_required_banner(check: &RequiredTracksCheck) -> Div {
    let text = crate::stage::format_missing_required_warning(check);
    div()
        .px(px(12.))
        .py(px(9.))
        .rounded(px(CONTROL_RADIUS))
        .border_1()
        .border_color(theme::alpha(theme::warn(), 0.48))
        .bg(theme::alpha(theme::warn(), 0.11))
        .flex()
        .items_start()
        .gap(px(8.))
        .child(widgets::dot(theme::warn(), 6.).mt(px(6.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5))
                .text_color(theme::warn())
                .child(text),
        )
}

/// 渲染画质档位或候选流列表（带悬停技术地址 Tooltip、单一光源选中画法与键盘 `Tab` 激活）。
pub fn render_options_list(
    id_prefix: &'static str,
    items: Vec<Item>,
    toward: Toward,
    on_pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> Div {
    let on_pick = Rc::new(on_pick);
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .children(items.into_iter().map(|item| {
            let at = item.at;
            let row_id = SharedString::from(format!("{id_prefix}-opt-{at}"));
            let tooltip = item.tooltip;
            let row = div()
                .id(row_id)
                .flex()
                .items_center()
                .gap(px(14.))
                .px(px(14.))
                .py(px(8.))
                .rounded(px(CONTROL_RADIUS))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .text_color(if item.usable {
                                    theme::ink()
                                } else {
                                    theme::ink_3()
                                })
                                .child(item.title),
                        )
                        .child(
                            div()
                                .mt(px(2.))
                                .text_size(px(12.))
                                .truncate()
                                .text_color(if item.usable {
                                    theme::ink_2()
                                } else {
                                    theme::warn()
                                })
                                .child(item.detail),
                        ),
                )
                .children(item.tag.map(|tag| {
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(theme::ink_2())
                        .child(tag)
                }))
                .when_some(tooltip, |el, tip| {
                    el.tooltip(move |window, cx| {
                        let tip = tip.clone();
                        Tooltip::element(move |_, _| {
                            widgets::mono(div())
                                .max_w(px(520.))
                                .text_size(px(11.5))
                                .text_color(theme::ink())
                                .child(tip.clone())
                        })
                        .build(window, cx)
                    })
                });
            let row = if item.selected && item.usable {
                widgets::lit(row, toward, theme::accent())
            } else {
                row.border_1().border_color(gpui_kit::transparent_black())
            };
            if item.usable {
                let on_click = Rc::clone(&on_pick);
                let on_key = Rc::clone(&on_pick);
                row.cursor_pointer()
                    .key_context(CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .hover(|style| style.bg(theme::wash()))
                    .on_click(move |_, window, cx| on_click(at, window, cx))
                    .on_key_down(move |event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            on_key(at, window, cx);
                        }
                    })
            } else {
                row
            }
        }))
}

/// 渲染多音轨、多字幕、交付方式与成品格式选项芯片组。
pub fn render_groups_row(
    id_prefix: &'static str,
    groups: Vec<Group>,
    toward: Toward,
    on_pick: impl Fn(Pick, &mut Window, &mut App) + 'static,
    on_pick_folder: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    let on_pick = Rc::new(on_pick);
    let on_pick_folder = Rc::new(on_pick_folder);
    div()
        .flex()
        .flex_wrap()
        .gap_x(px(26.))
        .gap_y(px(10.))
        .children(groups.into_iter().enumerate().map(|(index, group)| {
            let body: AnyElement = match group.body {
                GroupBody::Chips(chips) => div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .children(chips.into_iter().enumerate().map(|(at, chip)| {
                        let chip_id = SharedString::from(format!("{id_prefix}-chip-{index}-{at}"));
                        if let Some(pick) = chip.pick {
                            let cb = Rc::clone(&on_pick);
                            widgets::chip(
                                chip_id,
                                chip.label,
                                chip.selected,
                                toward,
                                move |_, window, cx| cb(pick.clone(), window, cx),
                            )
                        } else {
                            widgets::chip_disabled(chip_id, chip.label)
                        }
                    }))
                    .into_any_element(),
                GroupBody::Folder(path) => {
                    let cb = Rc::clone(&on_pick_folder);
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(widgets::field(path).w(px(220.)))
                        .child(
                            Button::new(
                                SharedString::from(format!("{id_prefix}-group-folder")),
                                tr!("更改", "更改", "Change"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(move |_, window, cx| cb(window, cx)),
                        )
                        .into_any_element()
                }
            };
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(widgets::caption(group.caption))
                .child(body)
        }))
}

/// 点播关键帧精确时间段裁切控件的渲染输入。
pub struct ClipSectionSpec<'a> {
    pub id_prefix: &'static str,
    pub clip_enabled: bool,
    pub has_input_text: bool,
    pub start_input: &'a Entity<InputState>,
    pub end_input: &'a Entity<InputState>,
    pub validation: Result<Option<ClipRange>, String>,
    pub total_duration: Option<Duration>,
    pub toward: Toward,
}

/// 渲染点播关键帧精确时间段裁切折叠/开关控件。
pub fn render_clip_section(
    spec: ClipSectionSpec<'_>,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    on_clear: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    let toggle_id = SharedString::from(format!("{}-clip-toggle", spec.id_prefix));
    let clear_id = SharedString::from(format!("{}-clip-clear", spec.id_prefix));
    let toggle_chip = widgets::chip(
        toggle_id,
        tr!("截取片段", "截取片段", "Clip segment"),
        spec.clip_enabled,
        spec.toward,
        move |_, window, cx| on_toggle(window, cx),
    );

    if !spec.clip_enabled {
        return div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(widgets::caption(tr!(
                "时间段裁切",
                "時間段裁切",
                "Time-range clip"
            )))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .child(toggle_chip)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "仅拉取指定时间区间分片，起点对齐最近关键帧",
                                "僅拉取指定時間區間片段，起點對齊最近關鍵影格",
                                "Downloads only segments in range; start aligns to nearest keyframe"
                            )),
                    ),
            );
    }

    let hint_note = match &spec.validation {
        Err(reason) => widgets::note(reason.clone(), true),
        Ok(Some(range)) => {
            let start = format::clock_ms(range.start_ms());
            let end = range
                .end_ms()
                .map_or_else(|| tr!("结尾", "結尾", "end").to_owned(), format::clock_ms);
            widgets::note(
                tr_format!(
                    "将截取 {start} – {end} · 起点自动对齐至不晚于目标时刻的最近关键帧",
                    "將截取 {start} – {end} · 起點自動對齊至不晚於目標時刻的最近關鍵影格",
                    "Will clip {start} – {end} · Start aligns to the nearest keyframe not after target"
                ),
                false,
            )
        }
        Ok(None) => widgets::note(
            tr!(
                "起点自动对齐至不晚于目标时刻的最近关键帧（格式如 00:00:03 或 00:00:03.500，终点留空至结尾）",
                "起點自動對齊至不晚於目標時刻的最近關鍵影格（格式如 00:00:03 或 00:00:03.500，終點留空至結尾）",
                "Start aligns to the nearest keyframe not after target (e.g. 00:00:03 or 00:00:03.500; leave end blank for end)"
            ),
            false,
        ),
    };

    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(widgets::caption(tr!(
            "时间段裁切",
            "時間段裁切",
            "Time-range clip"
        )))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(toggle_chip)
                .child(
                    widgets::input_frame()
                        .w(px(164.))
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(tr!("起", "起", "From")),
                        )
                        .child(
                            widgets::mono(div())
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(spec.start_input).appearance(false)),
                        ),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(theme::ink_3())
                        .child("–"),
                )
                .child(
                    widgets::input_frame()
                        .w(px(164.))
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(tr!("止", "止", "To")),
                        )
                        .child(
                            widgets::mono(div())
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(spec.end_input).appearance(false)),
                        ),
                )
                .when_some(spec.total_duration, |row, dur| {
                    let total = format::clock(dur);
                    row.child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr_format!("总长 {total}", "總長 {total}", "Total {total}")),
                    )
                })
                .when(spec.has_input_text, |row| {
                    row.child(
                        Button::new(clear_id, tr!("清空", "清空", "Clear"), Kind::Text)
                            .size(Size::Small)
                            .on_click(move |_, window, cx| on_clear(window, cx)),
                    )
                }),
        )
        .child(hint_note)
}

/// 判断保存位置摘要条是否因错误或需确认的重名冲突而必须强制展开。
pub fn destination_force_expanded(
    on_duplicate: DuplicatePolicy,
    result: Option<&Result<OutputPreview, String>>,
    free: Option<&Result<u64, String>>,
) -> bool {
    matches!(result, Some(Err(_)))
        || matches!(free, Some(Err(_)))
        || (on_duplicate == DuplicatePolicy::Ask
            && matches!(result, Some(Ok(preview)) if preview.conflict))
}

/// 单行可展开保存位置摘要条的数据输入。
pub struct DestinationBarSpec<'a> {
    pub id_prefix: &'static str,
    pub input: &'a Entity<InputState>,
    pub custom_name: Option<&'a str>,
    pub initial_stem: Option<&'a str>,
    pub raw_suffix: &'a str,
    pub folder: &'a Path,
    pub folder_source: FolderSource,
    pub recent_folder: Option<PathBuf>,
    pub home: Option<&'a Path>,
    pub on_duplicate: DuplicatePolicy,
    pub over_limit: Option<u32>,
    pub result: Option<&'a Result<OutputPreview, String>>,
    pub free: Option<&'a Result<u64, String>>,
    pub user_expanded: bool,
}

pub type ExpandCallback = Box<dyn Fn(bool, &mut Window, &mut App)>;
pub type ActionCallback = Box<dyn Fn(&mut Window, &mut App)>;
pub type PathCallback = Box<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type StemCallback = Box<dyn Fn(String, &mut Window, &mut App)>;

/// 单行可展开保存位置摘要条的动作回调集合。
pub struct DestinationBarCallbacks {
    pub on_set_expanded: ExpandCallback,
    pub on_pick_folder: ActionCallback,
    pub on_reset_folder: ActionCallback,
    pub on_use_recent_folder: PathCallback,
    pub on_use_suggested_stem: StemCallback,
    pub on_recheck: ActionCallback,
}

/// 渲染保存位置单行可展开降密摘要条（落实 `#63` 审计补充第 2 条）。
pub fn render_destination_bar(
    spec: DestinationBarSpec<'_>,
    callbacks: DestinationBarCallbacks,
) -> Div {
    let DestinationBarCallbacks {
        on_set_expanded,
        on_pick_folder,
        on_reset_folder,
        on_use_recent_folder,
        on_use_suggested_stem,
        on_recheck,
    } = callbacks;
    let on_set_expanded = Rc::new(on_set_expanded);

    let force_expanded = destination_force_expanded(spec.on_duplicate, spec.result, spec.free);
    let expanded = spec.user_expanded || force_expanded;

    let suffix = if spec.custom_name.is_some_and(|s| {
        !spec.raw_suffix.is_empty()
            && s.to_ascii_lowercase()
                .ends_with(&spec.raw_suffix.to_ascii_lowercase())
    }) {
        String::new()
    } else {
        spec.raw_suffix.to_owned()
    };

    let short_folder = format::path(spec.folder, spec.home);
    let over_warning = spec.over_limit.map(|limit| {
        tr_format!(
            "所选画质超过偏好上限 {limit}p，开始后将按所选画质下载",
            "所選畫質超過偏好上限 {limit}p，開始後將依所選畫質下載",
            "Selected quality exceeds your {limit}p preference. Starting uses the selected quality."
        )
    });

    if !expanded {
        let (shown_file, auto_renumbered, full_tooltip) = match spec.result {
            Some(Ok(preview)) => {
                let fname = preview
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("{}{suffix}", preview.stem));
                let mut tip = format::path(&preview.path, spec.home);
                if let Some(sec) = &preview.secondary {
                    tip.push_str(" · ");
                    tip.push_str(&format::path(sec, spec.home));
                }
                (fname, preview.conflict, tip)
            }
            _ => {
                let stem = spec
                    .custom_name
                    .or(spec.initial_stem)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| tr!("检查中…", "檢查中…", "Checking…"));
                let fname = format!("{stem}{suffix}");
                let tip = format!("{short_folder}/{fname}");
                (fname, false, tip)
            }
        };
        let free_badge = match spec.free {
            Some(Ok(bytes)) => {
                let sz = format::bytes(*bytes);
                Some(tr_format!("可用 {sz}", "可用 {sz}", "{sz} free"))
            }
            _ => None,
        };
        let expand_cb = Rc::clone(&on_set_expanded);
        let row_click_cb = Rc::clone(&on_set_expanded);
        let summary_id = SharedString::from(format!("{}-dest-summary", spec.id_prefix));
        let edit_btn_id = SharedString::from(format!("{}-dest-edit", spec.id_prefix));

        let bar = div()
            .id(summary_id)
            .px(px(12.))
            .py(px(7.))
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::wash())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .tooltip(move |window, cx| {
                let tip = full_tooltip.clone();
                Tooltip::element(move |_, _| {
                    widgets::mono(div())
                        .max_w(px(520.))
                        .text_size(px(11.5))
                        .text_color(theme::ink())
                        .child(tip.clone())
                })
                .build(window, cx)
            })
            .child(
                div()
                    .id(SharedString::from(format!(
                        "{}-dest-summary-left",
                        spec.id_prefix
                    )))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .on_click(move |_: &ClickEvent, window, cx| row_click_cb(true, window, cx))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child(tr!("保存为", "儲存為", "Save as")),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .max_w(px(260.))
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .truncate()
                            .child(shown_file),
                    )
                    .when(auto_renumbered, |line| {
                        line.child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(theme::alpha(theme::accent(), 0.14))
                                .flex_none()
                                .text_size(px(11.))
                                .text_color(theme::accent())
                                .child(tr!("自动编号", "自動編號", "Auto-numbered")),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .child("·"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(12.5))
                            .text_color(theme::ink_2())
                            .truncate()
                            .child(tr_format!(
                                "位于 {short_folder}",
                                "位於 {short_folder}",
                                "in {short_folder}"
                            )),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when_some(free_badge, |right, text| {
                        right.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(text),
                        )
                    })
                    .child(
                        Button::new(edit_btn_id, tr!("修改", "修改", "Edit"), Kind::Secondary)
                            .size(Size::Small)
                            .on_click(move |_, window, cx| expand_cb(true, window, cx)),
                    ),
            );

        return div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(bar)
            .when_some(over_warning, |col, msg| col.child(widgets::note(msg, true)));
    }

    let suggested_stem = spec.result.and_then(|res| {
        let preview = res.as_ref().ok()?;
        if !preview.conflict {
            return None;
        }
        let file_name = preview.path.file_name()?.to_str()?;
        let stem = if !preview.suffix.is_empty()
            && file_name
                .to_ascii_lowercase()
                .ends_with(&preview.suffix.to_ascii_lowercase())
        {
            &file_name[..file_name.len() - preview.suffix.len()]
        } else {
            file_name
        };
        (!stem.is_empty() && stem.len() <= 200).then(|| stem.to_owned())
    });

    let use_suggested_id = SharedString::from(format!("{}-use-suggested", spec.id_prefix));
    let info: Div = match spec.result {
        None => div().child(widgets::note(
            tr!(
                "正在检查保存位置…",
                "正在檢查儲存位置…",
                "Checking destination…"
            ),
            false,
        )),
        Some(Err(reason)) => div().child(widgets::note(reason.clone(), true)),
        Some(Ok(preview)) => {
            let mut target = format::path_keep_filename(&preview.path, spec.home, 28);
            if let Some(other) = &preview.secondary {
                target.push_str(" · ");
                target.push_str(&format::path_keep_filename(other, spec.home, 28));
            }
            if preview.conflict {
                match spec.on_duplicate {
                    DuplicatePolicy::AutoNumber => div().min_w_0().child(widgets::note(
                        tr_format!(
                            "已有同名文件，开始后将自动保存为 {target}",
                            "已有同名檔案，開始後將自動儲存為 {target}",
                            "File exists. Will save as {target}"
                        ),
                        false,
                    )),
                    DuplicatePolicy::Ask => {
                        let msg = tr_format!(
                            "名称已占用。可在此改名，或继续后选择覆盖、改名或另存为 {target}",
                            "名稱已被使用。可在此改名，或繼續後選擇覆寫、改名或另存為 {target}",
                            "Name in use. Rename here, or continue to overwrite, rename, or save as {target}"
                        );
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(px(6.))
                            .child(widgets::note(msg, true).w_full())
                            .when_some(suggested_stem, |line, stem| {
                                line.child(
                                    Button::new(
                                        use_suggested_id,
                                        tr!("改用建议名", "改用建議名", "Use suggested name"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(
                                        move |_, window, cx| {
                                            on_use_suggested_stem(stem.clone(), window, cx)
                                        },
                                    ),
                                )
                            })
                    }
                }
            } else {
                div().child(widgets::note(target, false))
            }
        }
    };

    let label = |s: &'static str| widgets::caption(s).w(px(76.)).flex_none();
    let row = || div().flex().items_center().gap(px(8.));
    let collapse_cb = Rc::clone(&on_set_expanded);
    let collapse_id = SharedString::from(format!("{}-dest-collapse", spec.id_prefix));
    let folder_btn_id = SharedString::from(format!("{}-dest-folder", spec.id_prefix));
    let reset_btn_id = SharedString::from(format!("{}-dest-folder-reset", spec.id_prefix));
    let recent_btn_id = SharedString::from(format!("{}-dest-recent", spec.id_prefix));
    let retry_btn_id = SharedString::from(format!("{}-dest-retry", spec.id_prefix));

    div()
        .p(px(12.))
        .rounded(px(CONTROL_RADIUS))
        .border_1()
        .border_color(theme::outline())
        .bg(theme::wash())
        .flex()
        .flex_col()
        .gap(px(9.))
        .child(
            row()
                .child(label(tr!("文件名", "檔案名稱", "File name")))
                .child(
                    widgets::input_frame()
                        .flex_1()
                        .min_w_0()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(spec.input).appearance(false)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(13.))
                                .text_color(theme::ink_2())
                                .child(suffix),
                        ),
                )
                .when(!force_expanded, |line| {
                    line.child(
                        Button::new(collapse_id, tr!("收起", "收合", "Done"), Kind::Text)
                            .size(Size::Small)
                            .on_click(move |_, window, cx| collapse_cb(false, window, cx)),
                    )
                }),
        )
        .child(
            row()
                .child(label(tr!("保存到", "儲存到", "Save to")))
                .child(widgets::field(short_folder).flex_1().min_w_0())
                .child(
                    Button::new(
                        folder_btn_id,
                        tr!("更改 · 仅本次", "更改 · 僅本次", "Choose once"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(move |_, window, cx| on_pick_folder(window, cx)),
                )
                .when(spec.folder_source == FolderSource::Manual, |line| {
                    line.child(
                        Button::new(reset_btn_id, tr!("默认", "預設", "Default"), Kind::Text)
                            .size(Size::Small)
                            .on_click(move |_, window, cx| on_reset_folder(window, cx)),
                    )
                }),
        )
        .when_some(spec.recent_folder, |col, path| {
            let short = format::path(&path, spec.home);
            col.child(
                row()
                    .child(label(tr!("最近使用", "最近使用", "Recent")))
                    .child(
                        Button::new(recent_btn_id, short, Kind::Text)
                            .max_w(px(320.))
                            .size(Size::Small)
                            .on_click(move |_, window, cx| {
                                on_use_recent_folder(path.clone(), window, cx)
                            }),
                    ),
            )
        })
        .when_some(over_warning, |col, msg| col.child(widgets::note(msg, true)))
        .child(div().pl(px(84.)).min_w_0().child(info))
        .when_some(spec.free, |col, free| {
            let note = match free {
                Ok(n) => {
                    let size = format::bytes(*n);
                    widgets::note(
                        tr_format!(
                            "目标盘可用 {size}",
                            "目標磁碟可用 {size}",
                            "{size} available on target drive"
                        ),
                        false,
                    )
                }
                Err(e) => widgets::note(e.clone(), true),
            };
            col.child(div().pl(px(84.)).child(note))
        })
        .when(
            matches!(spec.result, Some(Err(_))) || matches!(spec.free, Some(Err(_))),
            |col| {
                col.child(
                    div().pl(px(84.)).child(
                        Button::new(
                            retry_btn_id,
                            tr!("重新检查", "重新檢查", "Check again"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(move |_, window, cx| on_recheck(window, cx)),
                    ),
                )
            },
        )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hs_m3u8_core::hls::{RenditionKey, Resolution, VariantKey};
    use hs_m3u8_core::{AudioInfo, MasterInfo, Probe, Selected, SubtitleInfo, VariantInfo};
    use solen_app::{DuplicatePolicy, Offer, OutputEntries, OutputPreview, SubtitleSupport};

    use super::*;

    fn sample_hls_probe() -> Probe {
        let v1080 = VariantInfo {
            name: None,
            roles: Vec::new(),
            index: 0,
            resolution: Some(Resolution {
                width: 1920,
                height: 1080,
            }),
            bandwidth: Some(6_200_000),
            codecs: vec!["avc1.640028".into(), "mp4a.40.2".into()],
            frame_rate: Some(23_976),
            video_range: Some("PQ".into()),
            audio_group: Some("aud".into()),
            subtitle_group: Some("sub".into()),
            key: VariantKey::Stable {
                id: "v1080".into(),
                audio_group: Some("aud".into()),
                occurrence: 0,
            },
        };
        let v720 = VariantInfo {
            name: None,
            roles: Vec::new(),
            index: 1,
            resolution: Some(Resolution {
                width: 1280,
                height: 720,
            }),
            bandwidth: Some(2_800_000),
            codecs: vec!["avc1.4d401f".into()],
            frame_rate: Some(25_000),
            video_range: None,
            audio_group: Some("aud".into()),
            subtitle_group: Some("sub".into()),
            key: VariantKey::Stable {
                id: "v720".into(),
                audio_group: Some("aud".into()),
                occurrence: 0,
            },
        };
        let a_zh = AudioInfo {
            codecs: Vec::new(),
            roles: Vec::new(),
            index: 0,
            group: "aud".into(),
            name: Some("中文".into()),
            language: Some("zh".into()),
            default: true,
            separate: true,
            alternate: false,
            channels: Some("2".into()),
            bandwidth: Some(128_000),
            key: RenditionKey::Stable {
                id: "a_zh".into(),
                occurrence: 0,
            },
        };
        let a_en = AudioInfo {
            codecs: Vec::new(),
            roles: Vec::new(),
            index: 1,
            group: "aud".into(),
            name: Some("English".into()),
            language: Some("en".into()),
            default: false,
            separate: true,
            alternate: false,
            channels: Some("6".into()),
            bandwidth: Some(384_000),
            key: RenditionKey::Stable {
                id: "a_en".into(),
                occurrence: 0,
            },
        };
        Probe {
            live: false,
            tracks: Vec::new(),
            master: Some(MasterInfo {
                periods: Vec::new(),
                variants: vec![v1080.clone(), v720],
                audio: vec![a_zh.clone(), a_en],
                embedded_audio: Vec::new(),
                subtitles: vec![SubtitleInfo {
                    index: 0,
                    group: "sub".into(),
                    name: Some("简体中文".into()),
                    language: Some("zh-Hans".into()),
                    codecs: Vec::new(),
                    roles: Vec::new(),
                    bandwidth: None,
                    default: true,
                    autoselect: true,
                    forced: false,
                    support: SubtitleSupport::Supported,
                    key: RenditionKey::Stable {
                        id: "s_zh".into(),
                        occurrence: 0,
                    },
                }],
                selected: Selected {
                    variant: v1080,
                    muxed_audio: false,
                    audio: vec![a_zh],
                    subtitles: Vec::new(),
                    skipped_subtitles: Vec::new(),
                },
            }),
        }
    }

    #[test]
    fn standalone_vod_spec_exposes_milli_fps_hdr_clip_and_missing_required() {
        let offer = Offer::Quality(Box::new(sample_hls_probe()));
        let settings = Settings {
            required_audio_languages: vec!["ja".into()],
            ..Settings::default()
        };
        let mut picks = Picks::new_with_settings(&offer, 1, PathBuf::from("/tmp"), Some(&settings));
        picks.apply(Pick::ToggleClip, &offer);
        picks.apply(
            Pick::ClipTimes {
                start: "00:00:03".into(),
                end: "00:00:07".into(),
            },
            &offer,
        );

        let spec = build_standalone_vod_spec(&offer, &picks, Some(&settings));
        assert!(spec.choosing.can_clip);
        assert!(
            !spec.ready,
            "必选音轨缺失且尚未手动勾选任何音轨时，主按钮必须禁用以防静默替换"
        );
        assert!(picks.answer_checked(&offer).is_err());
        assert!(
            picks.preview_answer(&offer).is_ok(),
            "只读输出预览在必选音轨待确认态下仍应正常计算默认文件名与后缀，不误触保存区错误展开"
        );
        if let crate::stage::GroupBody::Chips(ref audio_chips) = spec.choosing.groups[0].body {
            assert!(
                audio_chips.iter().all(|c| !c.selected),
                "空选待确认态下不得伪造默认音轨芯片高亮"
            );
        } else {
            panic!("expected audio chips");
        }
        let missing = spec.choosing.missing_required.expect("ja audio missing");
        assert_eq!(missing.missing_audio_languages, vec!["ja".to_owned()]);
        if let Options::Tiers { items, .. } = &spec.choosing.options {
            assert_eq!(items.len(), 2);
            assert!(items[0].detail.contains("23.976 fps"));
            assert!(items[0].detail.contains("HDR10 (PQ)"));
            assert!(items[1].detail.contains("25 fps"));
            assert!(items[1].detail.contains("SDR"));
        } else {
            panic!("expected tier items");
        }

        // 切换画质档位仍保持必选音轨缺失待手动确认，不静默回填默认音轨
        picks.apply(Pick::Tier(1), &offer);
        assert!(picks.audios.is_empty());
        assert!(
            !build_standalone_vod_spec(&offer, &picks, Some(&settings)).ready,
            "切档后仍须等待用户显式勾选替代音轨"
        );

        // 用户手动点选替代音轨后立即可提交
        picks.apply(Pick::Audio(0), &offer);
        assert_eq!(picks.audios, vec![0]);
        assert!(build_standalone_vod_spec(&offer, &picks, Some(&settings)).ready);
        assert!(picks.answer_checked(&offer).is_ok());
    }

    #[test]
    fn destination_bar_forces_expansion_only_on_errors_or_ask_conflicts() {
        let ok_clean = Ok(OutputPreview {
            stem: "movie".into(),
            suffix: ".mp4".into(),
            path: PathBuf::from("/tmp/movie.mp4"),
            secondary: None,
            conflict: false,
            entries: OutputEntries::File,
        });
        let ok_conflict = Ok(OutputPreview {
            conflict: true,
            path: PathBuf::from("/tmp/movie (1).mp4"),
            ..ok_clean.clone().unwrap()
        });
        let free_ok: Result<u64, String> = Ok(10_000_000_000);
        let free_err: Result<u64, String> = Err("disk full".into());

        assert!(!destination_force_expanded(
            DuplicatePolicy::Ask,
            Some(&ok_clean),
            Some(&free_ok)
        ));
        assert!(!destination_force_expanded(
            DuplicatePolicy::AutoNumber,
            Some(&ok_conflict),
            Some(&free_ok)
        ));
        assert!(destination_force_expanded(
            DuplicatePolicy::Ask,
            Some(&ok_conflict),
            Some(&free_ok)
        ));
        assert!(destination_force_expanded(
            DuplicatePolicy::AutoNumber,
            Some(&ok_clean),
            Some(&free_err)
        ));
    }
}
