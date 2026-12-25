//! 本地媒体文件离线探测与关键帧时刻对齐探测。

use std::path::Path;

use hs_m3u8_ffmpeg_sys::{AV_DISPOSITION_DEFAULT, AV_DISPOSITION_FORCED, AV_NOPTS_VALUE};

use crate::audio_writer::recommended_format_for_codec;
use crate::error::ToolboxError;
use crate::ffi::{InputContext, MICROS_TB, Packet, rescale_ts};
use crate::flv::{FlvStreamReader, is_flv_file, probe_flv};
use crate::lang::normalize_language;
use crate::safety::validate_regular_input;
use crate::types::{CancelToken, CoverInfo, KeyframeAlign, MediaProbe, StreamKind, TrackInfo};

/// 离线探测任意本地受支持的媒体文件（零网络流量）。
pub fn probe_media(path: &Path) -> Result<MediaProbe, ToolboxError> {
    let file_size = validate_regular_input(path)?;
    if is_flv_file(path) {
        return probe_flv(path);
    }
    let cancel = CancelToken::new();
    let input = InputContext::open(path, cancel)?;
    let snaps = input.streams();
    let chapters = input.chapters();
    let extracted_covers = input.extract_covers();
    let covers: Vec<CoverInfo> = extracted_covers
        .iter()
        .map(|c| CoverInfo {
            stream_index: c.stream_index,
            codec: crate::ffi::codec_name(c.codec_id),
            mime_type: c.mime_type.clone(),
            size_bytes: c.bytes.len(),
            width: c.width,
            height: c.height,
        })
        .collect();

    let mut tracks = Vec::new();
    for snap in snaps {
        if snap.kind == StreamKind::Attachment || snap.is_attached_pic {
            continue;
        }
        let language = snap
            .metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("language"))
            .and_then(|(_, v)| normalize_language(v));
        let title = snap
            .metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("title"))
            .map(|(_, v)| v.clone())
            .filter(|s| !s.trim().is_empty());
        let recommended_audio_ext = if snap.kind == StreamKind::Audio {
            recommended_format_for_codec(snap.codec_id)
                .extension()
                .map(str::to_owned)
        } else {
            None
        };
        tracks.push(TrackInfo {
            index: snap.index,
            kind: snap.kind,
            codec: snap.codec_name,
            codec_id: snap.codec_id,
            language,
            title,
            is_default: (snap.disposition & AV_DISPOSITION_DEFAULT) != 0,
            is_forced: (snap.disposition & AV_DISPOSITION_FORCED) != 0,
            is_attached_pic: false,
            bitrate: snap.bitrate,
            width: snap.width,
            height: snap.height,
            frame_rate_milli: snap.frame_rate_milli,
            pixel_format: snap.pixel_format,
            dynamic_range: snap.dynamic_range,
            sample_rate: snap.sample_rate,
            channels: snap.channels,
            recommended_audio_ext,
        });
    }

    Ok(MediaProbe {
        path: path.to_path_buf(),
        file_size,
        container: input.format_name(),
        container_long: input.format_long_name(),
        duration_us: input.duration_us(),
        bitrate: input.bitrate(),
        tracks,
        chapters,
        covers,
        metadata: input.metadata(),
    })
}

/// 内部关键帧定位结果：含主参考流起点 `origin_us` 与实际关键帧绝对时刻 `aligned_abs_us`，
/// 供 `ops.rs` 与 `probe_keyframe_before` 共享同一基准，消除跨流基准错位。
#[derive(Debug, Clone)]
pub(crate) struct KeyframeScan {
    pub align: KeyframeAlign,
    pub origin_abs_us: i64,
    pub aligned_abs_us: i64,
}

/// 离线扫描并定位不晚于 `requested_us` 的最近关键帧时刻（供界面提前展示实际起点）。
pub fn probe_keyframe_before(
    path: &Path,
    requested_us: i64,
    cancel: &CancelToken,
) -> Result<KeyframeAlign, ToolboxError> {
    Ok(scan_keyframe_before(path, requested_us, cancel)?.align)
}

pub(crate) fn scan_keyframe_before(
    path: &Path,
    requested_us: i64,
    cancel: &CancelToken,
) -> Result<KeyframeScan, ToolboxError> {
    let _ = validate_regular_input(path)?;
    if requested_us < 0 {
        return Err(ToolboxError::InvalidInput("起始时间不能为负数".to_owned()));
    }
    if is_flv_file(path) {
        let (summary, mut reader) = FlvStreamReader::open(path, cancel.clone())?;
        let video_idx = summary
            .tracks
            .iter()
            .find(|t| t.kind == StreamKind::Video)
            .map(|t| t.index);
        let audio_idx = summary
            .tracks
            .iter()
            .find(|t| t.kind == StreamKind::Audio)
            .map(|t| t.index);
        let target_idx = video_idx.or(audio_idx);
        let has_video = video_idx.is_some();
        let mut origin_us: Option<i64> = None;
        let mut best_rel_us = 0i64;
        let mut best_abs_us: Option<i64> = None;

        while let Some(pkt) = reader.next_packet()? {
            if Some(pkt.track_index) != target_idx {
                continue;
            }
            let base = *origin_us.get_or_insert(pkt.pts_us);
            let rel = (pkt.pts_us - base).max(0);
            if rel > requested_us {
                if best_abs_us.is_some() {
                    break;
                }
                if !has_video || pkt.keyframe {
                    best_rel_us = rel;
                    best_abs_us = Some(pkt.pts_us);
                    break;
                }
                continue;
            }
            if !has_video || pkt.keyframe {
                best_rel_us = rel;
                best_abs_us = Some(pkt.pts_us);
            }
        }
        let origin_abs_us = origin_us.unwrap_or(0);
        let aligned_abs_us = best_abs_us.unwrap_or(origin_abs_us);
        return Ok(KeyframeScan {
            align: KeyframeAlign {
                requested_us,
                aligned_us: best_rel_us,
                has_video,
                duration_us: summary.duration_us,
            },
            origin_abs_us,
            aligned_abs_us,
        });
    }

    let mut input = InputContext::open(path, cancel.clone())?;
    let snaps = input.streams();
    let video_stream = snaps
        .iter()
        .find(|s| s.kind == StreamKind::Video && !s.is_attached_pic)
        .map(|s| (s.index, s.time_base));
    let audio_stream = snaps
        .iter()
        .find(|s| s.kind == StreamKind::Audio)
        .map(|s| (s.index, s.time_base));
    let target = video_stream.or(audio_stream);
    let duration_us = input.duration_us();

    let Some((target_idx, tb)) = target else {
        return Ok(KeyframeScan {
            align: KeyframeAlign {
                requested_us,
                aligned_us: 0,
                has_video: false,
                duration_us,
            },
            origin_abs_us: 0,
            aligned_abs_us: 0,
        });
    };

    let mut pkt = Packet::new()?;
    let mut origin_us: Option<i64> = None;
    let mut best_rel_us = 0i64;
    let mut best_abs_us: Option<i64> = None;
    let has_video = video_stream.is_some();

    while input.read_packet(&mut pkt)? {
        if pkt.stream_index() != Some(target_idx) {
            continue;
        }
        let raw_ts = if pkt.raw_ref().pts != AV_NOPTS_VALUE {
            pkt.raw_ref().pts
        } else {
            pkt.raw_ref().dts
        };
        if raw_ts == AV_NOPTS_VALUE {
            continue;
        }
        let ts_us = rescale_ts(raw_ts, tb, MICROS_TB);
        let base = *origin_us.get_or_insert(ts_us);
        let rel_us = (ts_us - base).max(0);
        if rel_us > requested_us {
            if best_abs_us.is_some() {
                break;
            }
            if !has_video || pkt.is_keyframe() {
                best_rel_us = rel_us;
                best_abs_us = Some(ts_us);
                break;
            }
            continue;
        }
        if !has_video || pkt.is_keyframe() {
            best_rel_us = rel_us;
            best_abs_us = Some(ts_us);
        }
    }

    let origin_abs_us = origin_us.unwrap_or(0);
    let aligned_abs_us = best_abs_us.unwrap_or(origin_abs_us);
    Ok(KeyframeScan {
        align: KeyframeAlign {
            requested_us,
            aligned_us: best_rel_us,
            has_video,
            duration_us,
        },
        origin_abs_us,
        aligned_abs_us,
    })
}
