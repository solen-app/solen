//! 选清晰度（HLS，稿 C2）与选画质（网页视频）：各档列在圆盘右边；HLS 的各档另画成圆盘外的细环，圆盘的大小即选中的
//! 那一档。下面几组：音轨与输出（HLS）、保存到。

use hs_m3u8_core::Probe;
use solen_app::web::{AudioCodec, Choice, Container, VideoCodec};
use solen_app::{Ask, OutputKind, Resolved};

use super::choose::{self, Chip, Choosing, Group, GroupBody, Item, Options};
use super::{Act, Around, Big, DISCARD, DiscAt, Pick, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

/// HLS 各档的环的半径对舞台圆盘半径之比：最高一档最外，最低一档最内，其余等距。
const OUTER_RING: f32 = 1.27;
const INNER_RING: f32 = 0.6;

/// HLS 的选清晰度：`probe` 有主播放列表（两档以上才停下来选）。
pub(super) fn hls(row: &Row, probe: &Probe, picks: &Picks, around: &Around<'_>) -> Scene {
    let master = probe
        .master
        .as_ref()
        .expect("两档以上才停下选清晰度，两档以上即有主播放列表");
    let duration = format::probe_duration(probe);
    // 高的在前；不知道码率的排在后面
    let mut order: Vec<usize> = (0..master.variants.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(master.variants[index].bandwidth.unwrap_or(0)));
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
        let mut parts: Vec<String> = variant.bandwidth.map(format::bitrate).into_iter().collect();
        if !probe.live
            && let Some(bandwidth) = variant.bandwidth
        {
            parts.push(format::size_bound(bandwidth, duration));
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
    // 选中的变体引用的音频组里另有媒体播放列表的音轨
    let audio: Vec<Chip> = master
        .audio
        .iter()
        .filter(|audio| {
            audio.separate
                && !audio.alternate
                && Some(&audio.group) == selected.audio_group.as_ref()
        })
        .map(|audio| {
            let name = audio
                .name
                .clone()
                .or_else(|| audio.language.clone())
                .unwrap_or_else(|| tr_format!("音轨 {}", "音軌 {}", "Track {}", audio.index + 1));
            Chip {
                label: if audio.default {
                    tr_format!("{name} · 默认", "{name} · 預設", "{name} · Default")
                } else {
                    name
                },
                selected: picks
                    .audio
                    .map_or(audio.default, |picked| picked == audio.index),
                pick: Pick::Audio(audio.index),
            }
        })
        .collect();
    let mut groups = Vec::new();
    if !audio.is_empty() {
        groups.push(Group {
            caption: tr!("音轨", "音軌", "Audio track"),
            body: GroupBody::Chips(audio),
        });
    }
    groups.push(outputs(picks.output));
    groups.push(choose::folder(picks, around));
    let tier = format::variant(selected);
    let verb = if probe.live {
        tr!("开始录制", "開始錄製", "Start recording")
    } else {
        tr!("开始下载", "開始下載", "Start download")
    };
    let last = if picks.output == OutputKind::Hls {
        tr!("写出本地 HLS", "輸出本地 HLS", "Save local HLS")
    } else {
        tr!("写出 MP4", "輸出 MP4", "Save MP4")
    };
    let mut scene = choose::waiting(
        Readout {
            state: tr!("选择清晰度", "選擇解析度", "Select quality").into(),
            tone: tone(),
            big: Big::Phrase(tier.clone()),
            line: size(picks.tier),
        },
        steps::waiting(row, Ask::Quality, &[tr!("下载", "下載", "Download"), last]),
        Some(Choosing {
            options: Options::Tiers { items, rings },
            groups,
        }),
        choose::headers(row)
            .into_iter()
            .chain([
                DISCARD,
                Act::Start {
                    label: format!("{verb} · {tier}"),
                    detail: selected
                        .bandwidth
                        .filter(|_| !probe.live)
                        .map(|bandwidth| format::size_bound(bandwidth, duration)),
                    ready: true,
                },
            ])
            .collect(),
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
    let tier = web_tier(option);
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
            groups: vec![choose::folder(picks, around)],
        }),
        choose::headers(row)
            .into_iter()
            .chain([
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
            ])
            .collect(),
    )
}

/// 「输出」一组：MP4、本地 HLS、两者。
pub(super) fn outputs(selected: OutputKind) -> Group {
    Group {
        caption: tr!("输出", "輸出", "Output"),
        body: GroupBody::Chips(
            [OutputKind::Mp4, OutputKind::Hls, OutputKind::Both]
                .into_iter()
                .map(|kind| Chip {
                    label: format::output(kind).to_owned(),
                    selected: kind == selected,
                    pick: Pick::Output(kind),
                })
                .collect(),
        ),
    }
}

/// 网页视频一档画质的清晰度：`1080p60`、`2160p HDR10`；只要音频的为「音频」，不知道高度的为「原画」。
pub fn web_tier(option: &Choice) -> String {
    let resolution = match (option.video.is_some(), option.height) {
        (false, _) => tr!("音频", "音訊", "Audio").to_owned(),
        (true, Some(height)) => {
            let fps = option
                .fps
                .filter(|fps| *fps > 30.5)
                .map_or_else(String::new, |fps| format!("{}", fps.round()));
            format!("{height}p{fps}")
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
    let container = match option.container {
        Container::Mp4 => "MP4".to_owned(),
        Container::Matroska => "MKV".to_owned(),
        Container::Original => option.ext.to_uppercase(),
    };
    format!("{streams} · {container}")
}
