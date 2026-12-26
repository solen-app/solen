//! 选清晰度（HLS，稿 C2）与选画质（网页视频）：各档列在圆盘右边；HLS 的各档另画成圆盘外的细环，圆盘的大小即选中的
//! 那一档。下面几组：音轨与输出（HLS）、保存到。

use hs_m3u8_core::Probe;
use solen_app::web::{AudioCodec, Choice, Container, VideoCodec};
use solen_app::{Ask, OutputKind, Resolved, SubtitleDelivery, SubtitleSupport};

use super::choose::{self, Chip, Choosing, Group, GroupBody, Item, Options};
use super::{Act, Around, Big, DISCARD, DiscAt, Pick, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

/// HLS 各档的环的半径对舞台圆盘半径之比：最高一档最外，最低一档最内，其余等距。
const OUTER_RING: f32 = 1.;
const INNER_RING: f32 = 0.85;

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
    let size = |index: usize| {
        let variant = &master.variants[index];
        let mut parts: Vec<String> = format::variant_codec(variant)
            .map(str::to_owned)
            .into_iter()
            .collect();
        if let Some(bandwidth) = variant.bandwidth {
            parts.push(format::bitrate(bandwidth));
            if !probe.live {
                parts.push(format::size_bound(bandwidth, duration));
            }
        }
        parts.join(" · ")
    };
    let items = order
        .iter()
        .map(|&index| Item {
            at: index,
            title: format::variant(&master.variants[index]),
            detail: size(index),
            tag: None,
            selected: index == picks.tier,
            usable: true,
        })
        .collect();
    let selected = &master.variants[picks.tier];
    // 选中的变体引用的音频组里另有媒体播放列表的音轨（收起同轨低码率 alternate）
    let audio: Vec<Chip> = master
        .audio
        .iter()
        .filter(|audio| {
            audio.separate
                && !audio.alternate
                && Some(&audio.group) == selected.audio_group.as_ref()
        })
        .map(|audio| {
            let mut name = audio
                .name
                .clone()
                .or_else(|| audio.language.clone())
                .unwrap_or_else(|| tr_format!("音轨 {}", "音軌 {}", "Track {}", audio.index + 1));
            if let Some(bw) = audio.bandwidth {
                name = format!("{name} · {}", format::bitrate(bw));
            }
            Chip::new(
                if audio.default {
                    tr_format!("{name} · 默认", "{name} · 預設", "{name} · Default")
                } else {
                    name
                },
                picks
                    .audio
                    .map_or(audio.default, |picked| picked == audio.index),
                Pick::Audio(audio.index),
            )
        })
        .collect();
    let mut groups = Vec::new();
    if !audio.is_empty() {
        groups.push(Group {
            caption: tr!("音轨", "音軌", "Audio track"),
            body: GroupBody::Chips(audio),
        });
    }
    groups.extend(super::live_options::hls_groups(probe, picks));
    groups.extend(subtitle_groups(probe, picks));
    groups.push(outputs(picks.output, picks.audio_only, picks.more_formats));
    groups.push(choose::folder(picks, around));
    let tier = format::variant(selected);
    let verb = if probe.live {
        tr!("开始录制", "開始錄製", "Start recording")
    } else {
        tr!("开始下载", "開始下載", "Start download")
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
        let mut brief: Vec<String> = format::variant_codec(selected)
            .map(str::to_owned)
            .into_iter()
            .collect();
        if let Some(bandwidth) = selected.bandwidth {
            brief.push(format::bitrate(bandwidth));
        }
        brief.join(" · ")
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
        }),
        vec![
            DISCARD,
            Act::Start {
                label: format!("{verb} · {chosen_label}"),
                detail: selected
                    .bandwidth
                    .filter(|_| !probe.live && !picks.audio_only)
                    .map(|bandwidth| format::size_bound(bandwidth, duration)),
                ready: true,
            },
        ],
    );
    scene.disc = DiscAt::Stage { scale };
    scene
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
            detail: [Some(codecs(option)), size(option)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
            tag: None,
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
            Some(Choosing {
                options: Options::None,
                groups: vec![choose::folder(picks, around)],
            }),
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
    if let Some(container_group) = web_containers(option, picks.web_container) {
        groups.push(container_group);
    }
    groups.push(choose::folder(picks, around));
    choose::waiting(
        Readout {
            state: tr!("选择画质", "選擇畫質", "Choose quality").into(),
            tone: tone(),
            big: Big::Phrase(tier.clone()),
            line: [Some(codecs(option)), size(option)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
        },
        steps::waiting(row, Ask::Quality, &[tr!("下载", "下載", "Download")]),
        Some(Choosing {
            options: Options::Tiers {
                items,
                rings: Vec::new(),
            },
            groups,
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
    )
}

/// 「成品格式」一组：默认先展示常用的 MP4 与 MKV，其余（原格式 / 两者 / 仅音频）按需展开以减轻确认页视觉负担。
pub(super) fn outputs(selected: OutputKind, audio_only: bool, expanded: bool) -> Group {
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

/// HLS / DASH 字幕轨与字幕输出方式（单条 `.srt` 基础字幕，不可用字幕以禁用项标明原因）。
pub(super) fn subtitle_groups(probe: &Probe, picks: &Picks) -> Vec<Group> {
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
    let mut chips = vec![Chip::new(
        tr!("不下载字幕", "不下載字幕", "No subtitles").to_owned(),
        picks.subtitle.is_none(),
        Pick::Subtitle(None),
    )];
    for sub in tracks {
        let mut label = sub
            .name
            .clone()
            .or_else(|| sub.language.clone())
            .unwrap_or_else(|| tr_format!("字幕 {}", "字幕 {}", "Subtitle {}", sub.index + 1));
        if sub.forced {
            label = tr_format!("{label} · 强制", "{label} · 強制", "{label} · Forced");
        }
        match &sub.support {
            SubtitleSupport::Supported => {
                chips.push(Chip::new(
                    label,
                    picks.subtitle == Some(sub.index),
                    Pick::Subtitle(Some(sub.index)),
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
    let mut groups = vec![Group {
        caption: tr!("字幕", "字幕", "Subtitles"),
        body: GroupBody::Chips(chips),
    }];
    if picks.subtitle.is_some() && picks.output != OutputKind::Hls {
        groups.push(Group {
            caption: tr!("字幕方式", "字幕方式", "Subtitle delivery"),
            body: GroupBody::Chips(vec![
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
            ]),
        });
    }
    groups
}

/// 网页视频的「成品格式」选项：按编码能力提供原格式 / MP4 / MKV，不兼容 MP4 时弱化标明原因。
pub(super) fn web_containers(option: &Choice, picked: Option<Container>) -> Option<Group> {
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
