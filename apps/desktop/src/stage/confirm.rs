//! 开始前确认：没有要选的（单个文件、只有一档的 HLS、单文件种子），设置里开了「开始前先停下确认」。盘里是识别出的是
//! 什么与大小；下面是输出（HLS）与保存到。

use solen_app::web::Container;
use solen_app::{Ask, Offer, Recognized};

use super::choose::{self, Chip, Choosing, Group, GroupBody, Options};
use super::choose_quality::{
    format_missing_required_warning, hls_audio_groups, outputs, subtitle_groups,
};
use super::{
    Act, Around, Big, DISCARD, Note, Pick, Picks, Readout, Scene, live_options, steps, tone,
};
use crate::format;
use crate::tasks::Row;

pub(super) fn scene(
    row: &Row,
    recognized: &Recognized,
    picks: &Picks,
    around: &Around<'_>,
) -> Scene {
    let mut groups = Vec::new();
    let mut live = false;
    let mut can_clip = false;
    let mut missing_required = None;
    let mut ready = true;
    let mut start_detail = None;
    let (state, big, line) = match recognized {
        Recognized::Paired { bytes } => {
            let container = picks.web_container.unwrap_or(Container::Mp4);
            groups.push(Group {
                caption: tr!("成品格式", "成品格式", "Format"),
                body: GroupBody::Chips(vec![
                    Chip::new(
                        "MP4".to_owned(),
                        container == Container::Mp4,
                        Pick::WebContainer(Container::Mp4),
                    ),
                    Chip::new(
                        "MKV".to_owned(),
                        container == Container::Matroska,
                        Pick::WebContainer(Container::Matroska),
                    ),
                ]),
            });
            let container_name = if container == Container::Matroska {
                "MKV"
            } else {
                "MP4"
            };
            (
                tr!("合并视频与音频", "合併影片與音訊", "Merge video and audio"),
                bytes.map_or_else(Big::none, Big::bytes),
                tr_format!(
                    "分轨合计 · {container_name}",
                    "分軌合計 · {container_name}",
                    "Track total · {container_name}"
                ),
            )
        }
        Recognized::File(info) => {
            let name = row.task.spec.title.as_str();
            let resume = if info.accepts_ranges {
                tr!("可续传", "可續傳", "Resumable")
            } else {
                tr!("不支持续传", "不支援續傳", "Cannot resume")
            };
            (
                tr!("识别为文件", "識別為檔案", "File detected"),
                info.length.map_or_else(Big::none, Big::bytes),
                format!("{name} · {resume}"),
            )
        }
        Recognized::Hls(probe) => {
            live = probe.live;
            can_clip = !probe.live;
            let offer_ref = Offer::Confirm(Recognized::Hls(probe.clone()));
            missing_required = picks.missing_required_languages(&offer_ref, around.settings);
            if picks.requires_manual_audio_choice(&offer_ref) {
                ready = false;
            }
            match picks.clip_validation(&offer_ref) {
                Ok(Some(range)) => {
                    let s = format::clock_ms(range.start_ms());
                    let e = range
                        .end_ms()
                        .map_or_else(|| tr!("结尾", "結尾", "end").to_owned(), format::clock_ms);
                    start_detail = Some(tr_format!("截取 {s}–{e}", "截取 {s}–{e}", "Clip {s}–{e}"));
                }
                Ok(None) => {}
                Err(_) => {
                    ready = false;
                }
            }
            groups.extend(hls_audio_groups(probe, picks));
            groups.extend(live_options::hls_groups(probe, picks));
            groups.extend(subtitle_groups(probe, picks));
            groups.push(outputs(picks.output, picks.audio_only, picks.more_formats));
            let big = if probe.live {
                Big::Phrase(tr!("直播", "直播", "Live").to_owned())
            } else {
                Big::Phrase(format::clock(format::probe_duration(probe)))
            };
            (
                match format::stream_kind(&row.task.spec.url) {
                    format::StreamKind::Dash => tr!("识别为 DASH", "識別為 DASH", "DASH detected"),
                    format::StreamKind::Hls => tr!("识别为 HLS", "識別為 HLS", "HLS detected"),
                    format::StreamKind::Generic => {
                        tr!("识别为视频流", "識別為影音串流", "Stream detected")
                    }
                },
                big,
                format::describe(probe).join(" · "),
            )
        }
        Recognized::FlvLive(probed) => {
            live = true;
            groups.extend(live_options::flv_groups(picks));
            let detail = match (probed.has_video, probed.has_audio) {
                (true, true) => tr!(
                    "HTTP-FLV 实时音视频流 · 断流自动重连并分段安全保存",
                    "HTTP-FLV 即時影音串流 · 斷流自動重連並分段安全儲存",
                    "HTTP-FLV live A/V stream · Auto-reconnect & segmented capture"
                ),
                (true, false) => tr!(
                    "HTTP-FLV 实时视频流 · 断流自动重连并分段安全保存",
                    "HTTP-FLV 即時影片串流 · 斷流自動重連並分段安全儲存",
                    "HTTP-FLV live video stream · Auto-reconnect & segmented capture"
                ),
                _ => tr!(
                    "HTTP-FLV 实时直播流 · 断流自动重连并分段安全保存",
                    "HTTP-FLV 即時直播串流 · 斷流自動重連並分段安全儲存",
                    "HTTP-FLV live stream · Auto-reconnect & segmented capture"
                ),
            };
            (
                tr!(
                    "识别为 HTTP-FLV 直播",
                    "識別為 HTTP-FLV 直播",
                    "HTTP-FLV live detected"
                ),
                Big::Phrase(tr!("直播", "直播", "Live").to_owned()),
                detail.to_owned(),
            )
        }
        Recognized::Torrent(info) => (
            tr!("识别为种子", "識別為種子", "Torrent detected"),
            Big::bytes(info.files.iter().map(|file| file.size).sum()),
            info.name.clone(),
        ),
    };
    groups.push(choose::folder(picks, around));
    let mut scene = choose::waiting(
        Readout {
            state: state.into(),
            tone: tone(),
            big,
            line,
        },
        steps::waiting(row, Ask::Confirm, &[tr!("下载", "下載", "Download")]),
        Some(Choosing {
            options: Options::None,
            groups,
            can_clip,
            missing_required: missing_required.clone(),
        }),
        vec![
            DISCARD,
            Act::Start {
                label: if live {
                    tr!("开始录制", "開始錄製", "Start recording")
                } else {
                    tr!("开始下载", "開始下載", "Start download")
                }
                .to_owned(),
                detail: start_detail,
                ready,
            },
        ],
    );
    if let Some(ref missing) = missing_required {
        scene
            .notes
            .push(Note::warn(format_missing_required_warning(missing)));
    }
    scene
}
