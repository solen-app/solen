//! 选清晰度（HLS，稿 C2）与选画质（网页视频）：各档列在圆盘右边；HLS 的各档另画成圆盘外的细环，圆盘的大小即选中的
//! 那一档。下面几组：音轨与输出（HLS）、保存到。

use hs_m3u8_core::Probe;
use solen_app::web::{AudioCodec, Choice, Container, VideoCodec};
use solen_app::{Ask, Offer, OutputKind, Resolved, SubtitleDelivery, SubtitleSupport};

use super::choose::{self, Chip, Choosing, Group, GroupBody, Item, Options};
use super::{Act, Around, Big, DISCARD, DiscAt, Note, Pick, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

/// HLS 各档的环的半径对舞台圆盘半径之比：最高一档最外，最低一档最内，其余等距。
const OUTER_RING: f32 = 1.;
const INNER_RING: f32 = 0.85;

/// 构造单档画质行的精确技术指标读数：分辨率、千分之一 fps 帧率、显式 HDR/SDR `video_range`、视频编码、码率与预估体积。
pub(crate) fn hls_variant_detail(
    variant: &hs_m3u8_core::VariantInfo,
    live: bool,
    duration: std::time::Duration,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(res) = variant.resolution {
        parts.push(format!("{}×{}", res.width, res.height));
    }
    if let Some(rate) = variant.frame_rate {
        parts.push(format::frame_rate_milli(rate));
    }
    parts.push(format::video_range_label(variant.video_range.as_deref()));
    if let Some(codec) = format::variant_codec(variant) {
        parts.push(codec.to_owned());
    }
    if let Some(bandwidth) = variant.bandwidth {
        parts.push(format::bitrate(bandwidth));
        if !live && !duration.is_zero() {
            parts.push(format::size_bound(bandwidth, duration));
        }
    }
    parts.join(" · ")
}

/// 格式化必选音轨/字幕语言缺失的醒目警告文案。
pub(crate) fn format_missing_required_warning(check: &solen_app::RequiredTracksCheck) -> String {
    let join_sep = tr!("、", "、", ", ");
    let mut clauses = Vec::new();
    if !check.missing_audio_languages.is_empty() {
        let langs = check.missing_audio_languages.join(join_sep);
        clauses.push(tr_format!(
            "必选音轨语言（{langs}）",
            "必選音軌語言（{langs}）",
            "required audio ({langs})"
        ));
    }
    if !check.missing_subtitle_languages.is_empty() {
        let langs = check.missing_subtitle_languages.join(join_sep);
        clauses.push(tr_format!(
            "必选字幕语言（{langs}）",
            "必選字幕語言（{langs}）",
            "required subtitles ({langs})"
        ));
    }
    let missing_what = clauses.join(tr!(" 与 ", " 與 ", " and "));
    tr_format!(
        "来源缺少预设的{missing_what}，未自动替换为其他语言，请手动确认轨道",
        "來源缺少預設的{missing_what}，未自動替換為其他語言，請手動確認軌道",
        "Source is missing {missing_what}. No fallback language was substituted; confirm tracks manually."
    )
}

/// HLS / DASH 主播放列表的多音轨选择组（支持多选、声明式内嵌音轨及默认自动折叠 `alternate` 低码率备选轨）。
pub(crate) fn hls_audio_groups(probe: &Probe, picks: &Picks) -> Vec<Group> {
    let Some(master) = &probe.master else {
        return Vec::new();
    };
    let selected = master
        .variants
        .get(picks.tier)
        .unwrap_or(&master.selected.variant);
    let Some(group_id) = selected.audio_group.as_ref() else {
        if picks.audio_only {
            return Vec::new();
        }
        // 无独立 AUDIO 组的复用流（如双音轨 TS）：允许切换保留默认首轨或全部内嵌音轨
        return vec![Group {
            caption: tr!("内嵌音轨", "內嵌音軌", "Muxed audio"),
            body: GroupBody::Chips(vec![
                Chip::new(
                    tr!("默认主音轨", "預設主音軌", "Primary track").to_owned(),
                    !picks.muxed_all_audio,
                    Pick::MuxedAudioAll(false),
                ),
                Chip::new(
                    tr!(
                        "保留全部内嵌音轨",
                        "保留全部內嵌音軌",
                        "Keep all muxed tracks"
                    )
                    .to_owned(),
                    picks.muxed_all_audio,
                    Pick::MuxedAudioAll(true),
                ),
            ]),
        }];
    };

    let all_in_group: Vec<&hs_m3u8_core::AudioInfo> = master
        .audio
        .iter()
        .filter(|a| &a.group == group_id)
        .collect();
    if all_in_group.is_empty() {
        return Vec::new();
    }
    let alternate_count = all_in_group.iter().filter(|a| a.alternate).count();
    let mut chips: Vec<Chip> = all_in_group
        .iter()
        .filter(|audio| !audio.alternate || picks.show_alternate_audio)
        .map(|audio| {
            let mut name = audio
                .name
                .clone()
                .or_else(|| audio.language.clone())
                .unwrap_or_else(|| tr_format!("音轨 {}", "音軌 {}", "Track {}", audio.index + 1));
            if let Some(lang) = &audio.language
                && audio
                    .name
                    .as_ref()
                    .is_some_and(|n| !n.eq_ignore_ascii_case(lang))
            {
                name = format!("{name} ({lang})");
            }
            if let Some(ch) = &audio.channels
                && !ch.trim().is_empty()
            {
                name = format!("{name} · {ch}ch");
            }
            if let Some(bw) = audio.bandwidth {
                name = format!("{name} · {}", format::bitrate(bw));
            }
            if !audio.separate {
                name = tr_format!("{name} · 内嵌", "{name} · 內嵌", "{name} · Muxed");
            }
            if audio.alternate {
                name = tr_format!("{name} · 备选", "{name} · 備選", "{name} · Backup");
            } else if audio.default {
                name = tr_format!("{name} · 默认", "{name} · 預設", "{name} · Default");
            }
            let is_selected = picks.audios.contains(&audio.index);
            Chip::new(name, is_selected, Pick::Audio(audio.index))
        })
        .collect();

    if alternate_count > 0 {
        let toggle_label = if picks.show_alternate_audio {
            tr!("收起备选音轨", "收合備選音軌", "Hide backup audio").to_owned()
        } else {
            tr_format!(
                "展开 {alternate_count} 条备选音轨",
                "展開 {alternate_count} 條備選音軌",
                "Show {alternate_count} backup audio"
            )
        };
        chips.push(Chip::new(toggle_label, false, Pick::ToggleAlternateAudio));
    }

    vec![Group {
        caption: tr!("音轨（可多选）", "音軌（可多選）", "Audio tracks"),
        body: GroupBody::Chips(chips),
    }]
}

/// HLS / DASH 的主播放列表有多个画质或独立音轨。
pub(super) fn hls(row: &Row, probe: &Probe, picks: &Picks, around: &Around<'_>) -> Scene {
    let master = probe.master.as_ref().expect("停下选清晰度时必有主播放列表");
    let duration = format::probe_duration(probe);
    // 高分辨率在前，同分辨率按码率降序
    let mut order: Vec<usize> = (0..master.variants.len()).collect();
    order.sort_by_key(|&index| {
        let variant = &master.variants[index];
        let pixels = variant
            .resolution
            .map_or(0, |r| u64::from(r.width) * u64::from(r.height));
        std::cmp::Reverse((pixels, variant.bandwidth.unwrap_or(0)))
    });
    let step = (OUTER_RING - INNER_RING) / (order.len().max(2) - 1) as f32;
    let rings: Vec<(usize, f32)> = order
        .iter()
        .enumerate()
        .map(|(place, &index)| (index, OUTER_RING - step * place as f32))
        .collect();
    let scale = rings
        .iter()
        .find(|(index, _)| *index == picks.tier)
        .map_or(1., |(_, ratio)| *ratio);
    let items = order
        .iter()
        .map(|&index| Item {
            at: index,
            title: format::variant(&master.variants[index]),
            detail: hls_variant_detail(&master.variants[index], probe.live, duration),
            tag: None,
            tooltip: None,
            selected: index == picks.tier,
            usable: true,
        })
        .collect();
    let selected = &master.variants[picks.tier];
    let mut groups = hls_audio_groups(probe, picks);
    groups.extend(super::live_options::hls_groups(probe, picks));
    groups.extend(subtitle_groups(probe, picks));
    groups.push(outputs(picks.output, picks.audio_only, picks.more_formats));
    groups.push(choose::folder(picks, around));
    let tier = format::variant(selected);
    let verb = if probe.live {
        tr!("开始录制", "開始錄製", "Record")
    } else {
        tr!("开始下载", "開始下載", "Download")
    };
    let last = match (picks.output, picks.audio_only) {
        (OutputKind::Hls, _) => tr!("写出本地 HLS", "輸出本地 HLS", "Save local HLS"),
        (OutputKind::Matroska, true) => tr!("写出 MKA", "輸出 MKA", "Save MKA"),
        (OutputKind::Matroska, false) => tr!("写出 MKV", "輸出 MKV", "Save MKV"),
        (_, true) => tr!("写出 M4A", "輸出 M4A", "Save M4A"),
        (_, false) => tr!("写出 MP4", "輸出 MP4", "Save MP4"),
    };
    let chosen_label = if picks.audio_only {
        tr!("仅音频", "僅音訊", "Audio only").to_owned()
    } else {
        tier.clone()
    };
    let disc_line = if picks.audio_only {
        if picks.output == OutputKind::Matroska {
            tr!("MKA · 原音轨", "MKA · 原音軌", "MKA · Original audio").to_owned()
        } else {
            tr!("M4A · 原音轨", "M4A · 原音軌", "M4A · Original audio").to_owned()
        }
    } else {
        let mut brief: Vec<String> = Vec::new();
        if let Some(rate) = selected.frame_rate {
            brief.push(format::frame_rate_milli(rate));
        }
        brief.push(format::video_range_label(selected.video_range.as_deref()));
        if let Some(codec) = format::variant_codec(selected) {
            brief.push(codec.to_owned());
        }
        if let Some(bandwidth) = selected.bandwidth {
            brief.push(format::bitrate(bandwidth));
        }
        brief.join(" · ")
    };
    let offer_ref = Offer::Quality(Box::new(probe.clone()));
    let missing_required = picks.missing_required_languages(&offer_ref, around.settings);
    let clip_check = picks.clip_validation(&offer_ref);
    let clip_ready = clip_check.is_ok() && !picks.requires_manual_audio_choice(&offer_ref);
    let start_detail = match &clip_check {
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
            .map(|bandwidth| format::size_bound(bandwidth, duration)),
    };
    let mut scene = choose::waiting(
        Readout {
            state: tr!("选择画质", "選擇畫質", "Choose quality").into(),
            tone: tone(),
            big: Big::Phrase(chosen_label.clone()),
            line: disc_line,
        },
        steps::waiting(row, Ask::Quality, &[tr!("下载", "下載", "Download"), last]),
        Some(Choosing {
            options: Options::Tiers { items, rings },
            groups,
            can_clip: !probe.live,
            missing_required: missing_required.clone(),
        }),
        vec![
            DISCARD,
            Act::Start {
                label: format!("{verb} · {chosen_label}"),
                detail: start_detail,
                ready: clip_ready,
            },
        ],
    );
    if let Some(ref missing) = missing_required {
        scene
            .notes
            .push(Note::warn(format_missing_required_warning(missing)));
    }
    if picks.subtitles.len() >= 2
        && picks.output == OutputKind::Mp4
        && matches!(
            picks.subtitle_delivery,
            SubtitleDelivery::Embed | SubtitleDelivery::Both
        )
    {
        scene.notes.push(Note::plain(tr!(
            "已选多条内封软字幕；如需完整保留多轨字幕名称与默认标记，可切换为 MKV",
            "已選多條內封軟字幕；如需完整保留多軌字幕名稱與預設標記，可切換為 MKV",
            "Multiple embedded soft subtitles selected. Switch to MKV for full multi-track metadata support."
        )));
    }
    scene.disc = DiscAt::Stage { scale };
    scene
}

/// 网页视频单档画质行的精确技术指标读数。
pub(crate) fn web_choice_detail(option: &Choice) -> String {
    let mut parts = Vec::new();
    if let (Some(w), Some(h)) = (option.width, option.height) {
        parts.push(format!("{w}×{h}"));
    }
    if let Some(fps) = option.fps.and_then(format::frame_rate_f64) {
        parts.push(fps);
    }
    if option.video.is_some() && !option.is_generic_asset() {
        parts.push(format::video_range_label(option.dynamic_range.as_deref()));
    }
    parts.push(codecs(option));
    if let Some(sz) = option.size {
        let approx = if sz.exact {
            ""
        } else {
            tr!("约 ", "約 ", "≈ ")
        };
        parts.push(format!("{approx}{}", format::bytes(sz.bytes)));
    }
    parts.join(" · ")
}

/// 网页视频的选画质：可选项已按设置里的画质取向排好。
pub(super) fn web(row: &Row, resolved: &Resolved, picks: &Picks, around: &Around<'_>) -> Scene {
    let size = |option: &Choice| {
        option.size.map(|size| {
            let approx = if size.exact {
                ""
            } else {
                tr!("约 ", "約 ", "≈ ")
            };
            format!("{approx}{}", format::bytes(size.bytes))
        })
    };
    let items = resolved
        .choices
        .iter()
        .enumerate()
        .map(|(index, option)| Item {
            at: index,
            title: web_tier(option),
            detail: web_choice_detail(option),
            tag: None,
            tooltip: None,
            selected: index == picks.tier,
            usable: true,
        })
        .collect();
    let option = &resolved.choices[picks.tier];
    if option.is_generic_asset() && resolved.choices.len() == 1 {
        return choose::waiting(
            Readout {
                state: tr!("文件", "檔案", "File").into(),
                tone: tone(),
                big: option.size.map_or_else(Big::none, |s| Big::bytes(s.bytes)),
                line: option.ext.to_uppercase(),
            },
            steps::waiting(row, Ask::Quality, &[tr!("下载", "下載", "Download")]),
            Some(Choosing::new(
                Options::None,
                vec![choose::folder(picks, around)],
            )),
            vec![
                DISCARD,
                Act::Start {
                    label: tr!("开始下载", "開始下載", "Start download").to_owned(),
                    detail: None,
                    ready: true,
                },
            ],
        );
    }
    let tier = web_tier(option);
    let mut groups = Vec::new();
    groups.extend(web_subtitle_groups(resolved, picks));
    if let Some(container_group) = web_containers(option, picks.web_container) {
        groups.push(container_group);
    }
    groups.push(choose::folder(picks, around));
    let offer_ref = Offer::WebQuality(Box::new(resolved.clone()));
    let missing_required = picks.missing_required_languages(&offer_ref, around.settings);
    let mut scene = choose::waiting(
        Readout {
            state: tr!("选择画质", "選擇畫質", "Choose quality").into(),
            tone: tone(),
            big: Big::Phrase(tier.clone()),
            line: web_choice_detail(option),
        },
        steps::waiting(row, Ask::Quality, &[tr!("下载", "下載", "Download")]),
        Some(Choosing {
            options: Options::Tiers {
                items,
                rings: Vec::new(),
            },
            groups,
            can_clip: false,
            missing_required: missing_required.clone(),
        }),
        vec![
            DISCARD,
            Act::Start {
                label: tr_format!(
                    "开始下载 · {tier}",
                    "開始下載 · {tier}",
                    "Download · {tier}"
                ),
                detail: size(option),
                ready: true,
            },
        ],
    );
    if let Some(ref missing) = missing_required {
        scene
            .notes
            .push(Note::warn(format_missing_required_warning(missing)));
    }
    if let Some(reason) = option.mp4_incompatible_reason() {
        let _ = reason;
        scene.notes.push(Note::plain(tr!(
            "当前画质编码不支持封装为 MP4，已自动联动为兼容容器",
            "目前畫質編碼不支援封裝為 MP4，已自動聯動為相容容器",
            "Selected codecs are incompatible with MP4; switched to a compatible container."
        )));
    }
    scene
}

/// 「成品格式」一组：默认先展示常用的 MP4 与 MKV，其余（原格式 / 两者 / 仅音频）按需展开以减轻确认页视觉负担。
pub(crate) fn outputs(selected: OutputKind, audio_only: bool, expanded: bool) -> Group {
    let show_all = expanded || audio_only || matches!(selected, OutputKind::Hls | OutputKind::Both);
    let mut chips: Vec<Chip> = if show_all {
        let mut all: Vec<Chip> = [
            OutputKind::Mp4,
            OutputKind::Matroska,
            OutputKind::Hls,
            OutputKind::Both,
        ]
        .into_iter()
        .map(|kind| {
            Chip::new(
                format::output(kind).to_owned(),
                !audio_only && kind == selected,
                Pick::Output(kind),
            )
        })
        .collect();
        all.push(Chip::new(
            tr!("仅音频 (M4A)", "僅音訊 (M4A)", "Audio only (M4A)").to_owned(),
            audio_only && selected != OutputKind::Matroska,
            Pick::AudioOnly(OutputKind::Mp4),
        ));
        all.push(Chip::new(
            tr!("仅音频 (MKA)", "僅音訊 (MKA)", "Audio only (MKA)").to_owned(),
            audio_only && selected == OutputKind::Matroska,
            Pick::AudioOnly(OutputKind::Matroska),
        ));
        all
    } else {
        vec![
            Chip::new(
                format::output(OutputKind::Mp4).to_owned(),
                selected == OutputKind::Mp4,
                Pick::Output(OutputKind::Mp4),
            ),
            Chip::new(
                format::output(OutputKind::Matroska).to_owned(),
                selected == OutputKind::Matroska,
                Pick::Output(OutputKind::Matroska),
            ),
            Chip::new(
                tr!("更多格式…", "更多格式…", "More formats…").to_owned(),
                false,
                Pick::MoreFormats,
            ),
        ]
    };
    if show_all && !audio_only && matches!(selected, OutputKind::Mp4 | OutputKind::Matroska) {
        chips.push(Chip::new(
            tr!("收起", "收合", "Fewer").to_owned(),
            false,
            Pick::MoreFormats,
        ));
    }
    Group {
        caption: tr!("成品格式", "成品格式", "Format"),
        body: GroupBody::Chips(chips),
    }
}

/// HLS / DASH 多选字幕轨（含 WebVTT、fMP4 `wvtt`/`stpp`、DASH TTML）与字幕交付方式。
pub(crate) fn subtitle_groups(probe: &Probe, picks: &Picks) -> Vec<Group> {
    let Some(master) = &probe.master else {
        return Vec::new();
    };
    let selected = master
        .variants
        .get(picks.tier)
        .unwrap_or(&master.selected.variant);
    let Some(group_id) = selected.subtitle_group.as_ref() else {
        return Vec::new();
    };
    let tracks: Vec<_> = master
        .subtitles
        .iter()
        .filter(|sub| &sub.group == group_id)
        .collect();
    if tracks.is_empty() {
        return Vec::new();
    }
    let supported_count = tracks
        .iter()
        .filter(|s| matches!(s.support, SubtitleSupport::Supported))
        .count();
    let mut chips = vec![Chip::new(
        tr!("不下载字幕", "不下載字幕", "No subtitles").to_owned(),
        picks.subtitles.is_empty(),
        Pick::ClearSubtitles,
    )];
    for sub in &tracks {
        let mut label = sub
            .name
            .clone()
            .or_else(|| sub.language.clone())
            .unwrap_or_else(|| tr_format!("字幕 {}", "字幕 {}", "Subtitle {}", sub.index + 1));
        if let Some(lang) = &sub.language
            && sub
                .name
                .as_ref()
                .is_some_and(|n| !n.eq_ignore_ascii_case(lang))
        {
            label = format!("{label} ({lang})");
        }
        let fmt_badge = solen_app::subtitle_format_label(sub);
        if fmt_badge != "WebVTT" {
            label = format!("{label} · {fmt_badge}");
        }
        if sub.forced {
            label = tr_format!("{label} · 强制", "{label} · 強制", "{label} · Forced");
        }
        match &sub.support {
            SubtitleSupport::Supported => {
                chips.push(Chip::new(
                    label,
                    picks.subtitles.contains(&sub.index),
                    Pick::ToggleSubtitle(sub.index),
                ));
            }
            SubtitleSupport::Unsupported(_) => {
                chips.push(Chip::disabled(tr_format!(
                    "{label} · 格式不支持",
                    "{label} · 格式不支援",
                    "{label} · Unsupported"
                )));
            }
            SubtitleSupport::Unreadable(_) => {
                chips.push(Chip::disabled(tr_format!(
                    "{label} · 无法读取",
                    "{label} · 無法讀取",
                    "{label} · Unreadable"
                )));
            }
            SubtitleSupport::NotRead => {
                chips.push(Chip::disabled(tr_format!(
                    "{label} · 不可用",
                    "{label} · 不可用",
                    "{label} · Unavailable"
                )));
            }
        }
    }
    if supported_count >= 2 {
        let all_checked = picks.subtitles.len() == supported_count;
        chips.push(Chip::new(
            tr!("全选字幕", "全選字幕", "Select all").to_owned(),
            all_checked,
            Pick::SelectAllSubtitles,
        ));
    }
    let mut groups = vec![Group {
        caption: tr!("字幕（可多选）", "字幕（可多選）", "Subtitles"),
        body: GroupBody::Chips(chips),
    }];
    if !picks.subtitles.is_empty() && picks.output != OutputKind::Hls {
        groups.push(Group {
            caption: tr!("字幕方式", "字幕方式", "Subtitle delivery"),
            body: GroupBody::Chips(vec![
                Chip::new(
                    tr!("内封软字幕", "內封軟字幕", "Embedded").to_owned(),
                    picks.subtitle_delivery == SubtitleDelivery::Embed,
                    Pick::SubtitleDelivery(SubtitleDelivery::Embed),
                ),
                Chip::new(
                    tr!("外挂 .srt", "外掛 .srt", "Sidecar .srt").to_owned(),
                    picks.subtitle_delivery == SubtitleDelivery::SidecarSrt,
                    Pick::SubtitleDelivery(SubtitleDelivery::SidecarSrt),
                ),
                Chip::new(
                    tr!("内封 + 外挂 .srt", "內封 + 外掛 .srt", "Embedded + .srt").to_owned(),
                    picks.subtitle_delivery == SubtitleDelivery::Both,
                    Pick::SubtitleDelivery(SubtitleDelivery::Both),
                ),
            ]),
        });
    }
    groups
}

/// 网页视频（插件解析）的多选文本字幕轨与字幕交付方式。
pub(crate) fn web_subtitle_groups(resolved: &Resolved, picks: &Picks) -> Vec<Group> {
    let Some(option) = resolved.choices.get(picks.tier) else {
        return Vec::new();
    };
    if option.video.is_none() || option.is_generic_asset() || resolved.media.subtitles.is_empty() {
        return Vec::new();
    }
    let total = resolved.media.subtitles.len();
    let mut chips = vec![Chip::new(
        tr!("不下载字幕", "不下載字幕", "No subtitles").to_owned(),
        picks.subtitles.is_empty(),
        Pick::ClearSubtitles,
    )];
    if total >= 2 {
        chips.push(Chip::new(
            tr!("全选", "全選", "Select all").to_owned(),
            picks.subtitles.len() == total,
            Pick::SelectAllSubtitles,
        ));
    }
    for (idx, sub) in resolved.media.subtitles.iter().enumerate() {
        let mut label = sub.name.clone().unwrap_or_else(|| sub.language.clone());
        if sub.auto {
            label = tr_format!("{label} · 自动", "{label} · 自動", "{label} · Auto");
        }
        chips.push(Chip::new(
            label,
            picks.subtitles.contains(&idx),
            Pick::ToggleSubtitle(idx),
        ));
    }
    let mut groups = vec![Group {
        caption: tr!("字幕", "字幕", "Subtitles"),
        body: GroupBody::Chips(chips),
    }];
    if !picks.subtitles.is_empty() {
        let can_embed = super::picks::web_choice_supports_embed(option, picks.web_container);
        let delivery_chips = if can_embed {
            vec![
                Chip::new(
                    tr!("内封", "內封", "Embedded").to_owned(),
                    picks.subtitle_delivery == SubtitleDelivery::Embed,
                    Pick::SubtitleDelivery(SubtitleDelivery::Embed),
                ),
                Chip::new(
                    tr!("外挂 .srt", "外掛 .srt", "Sidecar .srt").to_owned(),
                    picks.subtitle_delivery == SubtitleDelivery::SidecarSrt,
                    Pick::SubtitleDelivery(SubtitleDelivery::SidecarSrt),
                ),
                Chip::new(
                    tr!("内封 + 外挂 .srt", "內封 + 外掛 .srt", "Embedded + .srt").to_owned(),
                    picks.subtitle_delivery == SubtitleDelivery::Both,
                    Pick::SubtitleDelivery(SubtitleDelivery::Both),
                ),
            ]
        } else {
            vec![
                Chip::disabled(
                    tr!(
                        "内封 · 需 MP4/MKV",
                        "內封 · 需 MP4/MKV",
                        "Embedded · MP4/MKV"
                    )
                    .to_owned(),
                ),
                Chip::new(
                    tr!("外挂 .srt", "外掛 .srt", "Sidecar .srt").to_owned(),
                    true,
                    Pick::SubtitleDelivery(SubtitleDelivery::SidecarSrt),
                ),
            ]
        };
        groups.push(Group {
            caption: tr!("字幕方式", "字幕方式", "Subtitle delivery"),
            body: GroupBody::Chips(delivery_chips),
        });
    }
    groups
}

/// 网页视频的「成品格式」选项：按编码能力提供原格式 / MP4 / MKV，不兼容 MP4 时弱化标明原因。
pub(crate) fn web_containers(option: &Choice, picked: Option<Container>) -> Option<Group> {
    let allowed = option.allowed_containers();
    if allowed.len() <= 1 && option.mp4_incompatible_reason().is_none() {
        return None;
    }
    let effective = picked
        .filter(|c| allowed.contains(c))
        .unwrap_or(option.container);
    let mut chips = Vec::new();
    for container in [Container::Original, Container::Mp4, Container::Matroska] {
        if allowed.contains(&container) {
            let label = match container {
                Container::Original => {
                    let ext = option
                        .output_extension_for(Container::Original)
                        .to_uppercase();
                    tr_format!("原格式 ({ext})", "原格式 ({ext})", "Original ({ext})")
                }
                Container::Mp4 => if option.video.is_none() { "M4A" } else { "MP4" }.to_owned(),
                Container::Matroska => {
                    if option.video.is_none() { "MKA" } else { "MKV" }.to_owned()
                }
            };
            chips.push(Chip::new(
                label,
                effective == container,
                Pick::WebContainer(container),
            ));
        } else if container == Container::Mp4 && option.mp4_incompatible_reason().is_some() {
            chips.push(Chip::disabled(
                tr!(
                    "MP4 · 编码不兼容",
                    "MP4 · 編碼不相容",
                    "MP4 · Incompatible codec"
                )
                .to_owned(),
            ));
        }
    }
    Some(Group {
        caption: tr!("成品格式", "成品格式", "Format"),
        body: GroupBody::Chips(chips),
    })
}

/// 网页视频一档画质的清晰度：`1080p60`、`2160p HDR10`；只要音频的为「音频」，不知道分辨率的为「原画」。
pub fn web_tier(option: &Choice) -> String {
    if option.is_generic_asset() {
        return option.ext.to_uppercase();
    }
    let resolution = match (option.video.is_some(), option.short_side()) {
        (false, _) => tr!("音频", "音訊", "Audio").to_owned(),
        (true, Some(side)) => {
            let fps = option
                .fps
                .filter(|fps| *fps > 30.5)
                .map_or_else(String::new, |fps| format!("{}", fps.round()));
            format!("{side}p{fps}")
        }
        (true, None) => tr!("原画", "原畫", "Original").to_owned(),
    };
    let hdr = option
        .dynamic_range
        .as_ref()
        .map_or_else(String::new, |range| format!(" {range}"));
    format!("{resolution}{hdr}")
}

/// 编码与容器：`H.264 + AAC · MP4`。
fn codecs(option: &Choice) -> String {
    let video = option.video_codec.as_ref().map(|codec| match codec {
        VideoCodec::H264 => "H.264".to_owned(),
        VideoCodec::Hevc => "HEVC".to_owned(),
        VideoCodec::Vp9 => "VP9".to_owned(),
        VideoCodec::Av1 => "AV1".to_owned(),
        VideoCodec::Other(name) => name.clone(),
        VideoCodec::Unknown => tr!("视频", "影片", "Video").to_owned(),
    });
    let audio = option.audio_codec.as_ref().map(|codec| match codec {
        AudioCodec::Aac => "AAC".to_owned(),
        AudioCodec::Opus => "Opus".to_owned(),
        AudioCodec::Mp3 => "MP3".to_owned(),
        AudioCodec::Ac3 => "AC-3".to_owned(),
        AudioCodec::Eac3 => "E-AC-3".to_owned(),
        AudioCodec::Flac => "FLAC".to_owned(),
        AudioCodec::Alac => "ALAC".to_owned(),
        AudioCodec::Vorbis => "Vorbis".to_owned(),
        AudioCodec::Other(name) => name.clone(),
        AudioCodec::Unknown => tr!("音频", "音訊", "Audio").to_owned(),
    });
    let streams = [video, audio]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" + ");
    let container = if option.video.is_none() {
        option.ext.to_uppercase()
    } else {
        match option.container {
            Container::Mp4 => "MP4".to_owned(),
            Container::Matroska => "MKV".to_owned(),
            Container::Original => option.ext.to_uppercase(),
        }
    };
    format!("{streams} · {container}")
}
