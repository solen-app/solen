//! 离线无损工具箱核心执行引擎：
//! - 无损转封装（MKV ↔ MP4 / MOV）与混流外挂音轨/软字幕（`.srt`/`.vtt`/`.ass`）；
//! - 关键帧对齐无损截取；
//! - 无损提取单条或多条原音轨为原生音频容器（`.m4a`/`.opus`/`.flac`/`.mp3`/`.ac3`/`.eac3`/`.mka`）；
//! - 同规格兼容多段无损拼接（带严格参数一致性预检与可选分段章节生成）；
//! - 全程原子临时文件写出 + 回读终验 + 零覆盖原文件红线。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use hs_m3u8_ffmpeg_sys::{
    AV_DISPOSITION_DEFAULT, AV_DISPOSITION_FORCED, AV_NOPTS_VALUE, AV_PKT_FLAG_KEY,
    AVMEDIA_TYPE_AUDIO, AVMEDIA_TYPE_SUBTITLE, AVMEDIA_TYPE_VIDEO, AVRational,
};

use crate::audio_writer::{
    OggOpusWriter, RawFlacWriter, RawFrameAudioWriter, resolve_audio_export_format,
    strip_adts_header,
};
use crate::compat::check_remux_compatibility;
use crate::error::ToolboxError;
use crate::ffi::{
    CustomStreamSpec, ExtractedCover, InputContext, MICROS_TB, MILLIS_TB, OutputContext, Packet,
    StreamSnapshot, SubtitleCodecKind, build_disposition, codec_ids, rescale_duration, rescale_ts,
    subtitle_codec_id,
};
use crate::flv::{is_flv_file, read_flv};
use crate::lang::{to_mkv_language, to_mp4_language};
use crate::probe::{probe_keyframe_before, probe_media};
use crate::safety::{TempOutput, default_output_path, resolve_output_path, validate_regular_input};
use crate::subtitles::{
    EncodedSubtitlePacket, SubtitleFormat, decode_mkv_ass_packet, decode_mov_text_packet,
    encode_cues_for_mkv_ass, encode_cues_for_mov_text, encode_cues_for_subrip,
    encode_mov_text_packet, parse_subtitle_file,
};
use crate::types::{
    AudioExportFormat, CancelToken, ChapterInfo, CompatLevel, ConcatRequest, ExtractAudioRequest,
    ProgressUpdate, RemuxRequest, StreamKind, TargetContainer, ToolboxOutput, ToolboxRequest,
    TrackSelection,
};

/// 进度回调别名。
pub type ProgressCallback<'a> = &'a mut dyn FnMut(ProgressUpdate);

/// 统一执行入口。
pub fn execute(
    request: &ToolboxRequest,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<ToolboxOutput, ToolboxError> {
    match request {
        ToolboxRequest::Remux(req) => run_remux(req, cancel, progress),
        ToolboxRequest::ExtractAudio(req) => run_extract_audio(req, cancel, progress),
        ToolboxRequest::Concat(req) => run_concat(req, cancel, progress),
    }
}

/// 构造目标流元数据字典（按目标容器写入规范语言代码与标题）。
fn build_stream_metadata(
    base: &BTreeMap<String, String>,
    language_override: Option<&str>,
    title_override: Option<&str>,
    container: TargetContainer,
) -> BTreeMap<String, String> {
    let mut meta = BTreeMap::new();
    for (k, v) in base {
        let lower = k.to_ascii_lowercase();
        // 跳过 FFmpeg 容器自动生成的统计和默认处理器标签，防止跨容器污染
        if lower == "handler_name"
            || lower == "vendor_id"
            || lower.starts_with("bps")
            || lower.starts_with("duration")
            || lower.starts_with("number_of_frames")
            || lower.starts_with("number_of_bytes")
            || lower.starts_with("_statistics_")
        {
            continue;
        }
        meta.insert(k.clone(), v.clone());
    }
    let existing_lang = base
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("language"))
        .map(|(_, v)| v.as_str());
    if let Some(lang) = language_override.or(existing_lang) {
        let trimmed = lang.trim();
        if !trimmed.is_empty() {
            let mapped = if container.is_isobmff() {
                to_mp4_language(trimmed)
            } else {
                to_mkv_language(trimmed)
            };
            meta.retain(|k, _| !k.eq_ignore_ascii_case("language"));
            meta.insert("language".to_owned(), mapped);
        }
    }
    if let Some(title) = title_override {
        let trimmed = title.trim();
        meta.retain(|k, _| !k.eq_ignore_ascii_case("title"));
        if !trimmed.is_empty() {
            meta.insert("title".to_owned(), trimmed.to_owned());
        }
    }
    meta
}

struct PreparedSubtitleSpec {
    codec_kind: SubtitleCodecKind,
    extradata: Option<Vec<u8>>,
    metadata: BTreeMap<String, String>,
    disposition: i32,
    packets: Vec<EncodedSubtitlePacket>,
}

struct RemuxWritePlan<'a> {
    req: &'a RemuxRequest,
    input_size: u64,
    temp_path: &'a Path,
    clip_start_us: i64,
    clip_end_us: Option<i64>,
    ext_subs: &'a [PreparedSubtitleSpec],
}

/// 软字幕转码方式（源流 → 输出流）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtitleTransfer {
    DirectCopy,
    SubripToMovText,
    AssToMovText,
    MovTextToSubrip,
}

struct MappedInputStream {
    out_index: usize,
    kind: StreamKind,
    src_tb: AVRational,
    codec_id: u32,
    strip_adts: bool,
    sub_transfer: SubtitleTransfer,
    last_dts: Option<i64>,
}

/// 执行无损转封装 / 混流外挂音轨与软字幕 / 关键帧截取。
pub fn run_remux(
    req: &RemuxRequest,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<ToolboxOutput, ToolboxError> {
    if cancel.is_cancelled() {
        return Err(ToolboxError::Cancelled);
    }
    progress(ProgressUpdate {
        done: 0,
        total: 100,
        stage: "probing",
    });

    let input_size = validate_regular_input(&req.input)?;
    if let Some(clip) = req.clip {
        if clip.start_us < 0 {
            return Err(ToolboxError::InvalidInput("截取起点不能为负数".to_owned()));
        }
        if let Some(end_us) = clip.end_us
            && end_us <= clip.start_us
        {
            return Err(ToolboxError::InvalidInput(
                "截取终点必须晚于起点".to_owned(),
            ));
        }
    }

    let probe = probe_media(&req.input)?;
    let compat = check_remux_compatibility(&probe, req)?;
    if !compat.compatible {
        let reason = compat
            .issues
            .iter()
            .filter(|i| i.level == CompatLevel::Error)
            .map(|i| i.message.as_str())
            .collect::<Vec<_>>()
            .join("；");
        return Err(ToolboxError::Incompatible(reason));
    }
    let warnings: Vec<String> = compat
        .issues
        .iter()
        .filter(|i| i.level == CompatLevel::Warning)
        .map(|i| i.message.clone())
        .collect();

    // 收集所有输入路径（供防覆盖校验）
    let mut all_inputs = vec![req.input.clone()];
    for a in &req.external_audios {
        let _ = validate_regular_input(&a.path)?;
        all_inputs.push(a.path.clone());
    }
    for s in &req.external_subtitles {
        let _ = validate_regular_input(&s.path)?;
        all_inputs.push(s.path.clone());
    }

    let suffix = if req.clip.is_some() {
        "clip"
    } else if !req.external_audios.is_empty() || !req.external_subtitles.is_empty() {
        "mux"
    } else {
        "remux"
    };
    let desired_output = match &req.output {
        Some(path) => path.clone(),
        None => default_output_path(&req.input, suffix, req.container.extension())?,
    };
    // 提前校验一次（防止跑完才发现路径非法或冲突）
    let _ = resolve_output_path(&desired_output, &all_inputs, req.conflict)?;

    // 离线计算关键帧对齐起点（若有截取区间）
    let (aligned_start_us, clip_end_us) = if let Some(clip) = req.clip {
        let align = probe_keyframe_before(&req.input, clip.start_us, cancel)?;
        (Some(align.aligned_us), clip.end_us)
    } else {
        (None, None)
    };
    let clip_start_us = aligned_start_us.unwrap_or(0);

    // 准备外挂字幕包
    let mut ext_sub_specs: Vec<PreparedSubtitleSpec> = Vec::new();
    for ext_sub in &req.external_subtitles {
        let parsed = parse_subtitle_file(&ext_sub.path)?;
        let (codec_kind, extradata, packets) = match (req.container, parsed.format) {
            (TargetContainer::Mkv, SubtitleFormat::Ass) => (
                SubtitleCodecKind::Ass,
                parsed.ass_header,
                encode_cues_for_mkv_ass(&parsed.cues, clip_start_us, clip_end_us),
            ),
            (TargetContainer::Mkv, _) => (
                SubtitleCodecKind::SubRip,
                None,
                encode_cues_for_subrip(&parsed.cues, clip_start_us, clip_end_us),
            ),
            (TargetContainer::Mp4 | TargetContainer::Mov, _) => (
                SubtitleCodecKind::MovText,
                None,
                encode_cues_for_mov_text(&parsed.cues, clip_start_us, clip_end_us)?,
            ),
        };
        let metadata = build_stream_metadata(
            &BTreeMap::new(),
            ext_sub.language.as_deref(),
            ext_sub.title.as_deref(),
            req.container,
        );
        let disposition = build_disposition(ext_sub.default, ext_sub.forced);
        ext_sub_specs.push(PreparedSubtitleSpec {
            codec_kind,
            extradata,
            metadata,
            disposition,
            packets,
        });
    }

    // 在目标同目录创建受控临时文件
    let temp = TempOutput::create_near(&desired_output, req.container.extension())?;
    let plan = RemuxWritePlan {
        req,
        input_size,
        temp_path: temp.path(),
        clip_start_us,
        clip_end_us,
        ext_subs: &ext_sub_specs,
    };

    // 分支处理 FLV 输入与常规 FFmpeg 容器输入
    let (chapters_written, covers_written, expected_media_streams) = if is_flv_file(&req.input) {
        write_from_flv_input(&plan, cancel, progress)?
    } else {
        write_from_ffmpeg_input(&plan, cancel, progress)?
    };

    if cancel.is_cancelled() {
        return Err(ToolboxError::Cancelled);
    }

    // 回读终验临时文件：非空、容器头尾完整、流数量匹配
    progress(ProgressUpdate {
        done: 95,
        total: 100,
        stage: "verifying",
    });
    let (verified_streams, total_bytes) =
        verify_ffmpeg_output(temp.path(), expected_media_streams, cancel)?;

    progress(ProgressUpdate {
        done: 99,
        total: 100,
        stage: "finalizing",
    });
    let final_path = temp.publish(&desired_output, &all_inputs, req.conflict)?;

    progress(ProgressUpdate {
        done: 100,
        total: 100,
        stage: "finalizing",
    });

    Ok(ToolboxOutput {
        outputs: vec![final_path],
        total_bytes,
        aligned_start_us,
        chapters_written,
        covers_written,
        verified_streams,
        warnings,
    })
}

fn write_from_ffmpeg_input(
    plan: &RemuxWritePlan<'_>,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<(usize, usize, usize), ToolboxError> {
    let req = plan.req;
    let input_size = plan.input_size;
    let temp_path = plan.temp_path;
    let clip_start_us = plan.clip_start_us;
    let clip_end_us = plan.clip_end_us;
    let ext_sub_specs = plan.ext_subs;
    let mut main_in = InputContext::open(&req.input, cancel.clone())?;
    let main_snaps = main_in.streams();
    let main_covers: Vec<ExtractedCover> = if req.preserve_cover {
        main_in.extract_covers()
    } else {
        Vec::new()
    };
    let raw_chapters = if req.preserve_chapters {
        main_in.chapters()
    } else {
        Vec::new()
    };
    let chapters = filter_and_shift_chapters(&raw_chapters, clip_start_us, clip_end_us);

    let selections: Vec<TrackSelection> = if req.tracks.is_empty() {
        main_snaps
            .iter()
            .filter(|s| !s.is_attached_pic && s.kind != StreamKind::Attachment)
            .map(|s| TrackSelection {
                stream_index: s.index,
                language: None,
                title: None,
                default: None,
                forced: None,
            })
            .collect()
    } else {
        req.tracks.clone()
    };

    if selections.is_empty() && req.external_audios.is_empty() && ext_sub_specs.is_empty() {
        return Err(ToolboxError::InvalidInput(
            "至少需要选择一条视频、音频或字幕轨道".to_owned(),
        ));
    }

    let mut out = OutputContext::create(temp_path, req.container.ffmpeg_muxer(), cancel.clone())?;
    if req.preserve_metadata {
        out.set_metadata(&main_in.metadata())?;
    }
    if !chapters.is_empty() {
        out.set_chapters(&chapters)?;
    }

    // 1. 注册主输入选中流
    let mut main_map: HashMap<usize, MappedInputStream> = HashMap::new();
    let mut expected_media_streams = 0usize;

    for sel in &selections {
        let snap = main_snaps
            .iter()
            .find(|s| s.index == sel.stream_index)
            .ok_or_else(|| {
                ToolboxError::InvalidInput(format!("源文件中不存在流 #{}", sel.stream_index))
            })?;
        let is_default = sel
            .default
            .unwrap_or((snap.disposition & AV_DISPOSITION_DEFAULT) != 0);
        let is_forced = sel
            .forced
            .unwrap_or((snap.disposition & AV_DISPOSITION_FORCED) != 0);
        let disp = build_disposition(is_default, is_forced);
        let meta = build_stream_metadata(
            &snap.metadata,
            sel.language.as_deref(),
            sel.title.as_deref(),
            req.container,
        );

        let (out_index, sub_transfer, strip_adts) = match snap.kind {
            StreamKind::Subtitle => {
                let (transfer, target_codec, extra) = match (req.container, snap.codec_id) {
                    (TargetContainer::Mp4 | TargetContainer::Mov, codec_ids::MOV_TEXT) => (
                        SubtitleTransfer::DirectCopy,
                        SubtitleCodecKind::MovText,
                        None,
                    ),
                    (
                        TargetContainer::Mp4 | TargetContainer::Mov,
                        codec_ids::ASS | codec_ids::SSA,
                    ) => (
                        SubtitleTransfer::AssToMovText,
                        SubtitleCodecKind::MovText,
                        None,
                    ),
                    (TargetContainer::Mp4 | TargetContainer::Mov, _) => (
                        SubtitleTransfer::SubripToMovText,
                        SubtitleCodecKind::MovText,
                        None,
                    ),
                    (TargetContainer::Mkv, codec_ids::MOV_TEXT) => (
                        SubtitleTransfer::MovTextToSubrip,
                        SubtitleCodecKind::SubRip,
                        None,
                    ),
                    (TargetContainer::Mkv, codec_ids::ASS | codec_ids::SSA) => (
                        SubtitleTransfer::DirectCopy,
                        SubtitleCodecKind::Ass,
                        Some(snap.extradata.as_slice()),
                    ),
                    (TargetContainer::Mkv, _) => (
                        SubtitleTransfer::DirectCopy,
                        SubtitleCodecKind::SubRip,
                        None,
                    ),
                };
                let idx = out.add_custom_stream(CustomStreamSpec {
                    codec_type: AVMEDIA_TYPE_SUBTITLE,
                    codec_id: subtitle_codec_id(target_codec),
                    time_base: MILLIS_TB,
                    extradata: extra.unwrap_or(&[]),
                    width: None,
                    height: None,
                    sample_rate: None,
                    channels: None,
                    disposition: disp,
                    metadata: &meta,
                })?;
                (idx, transfer, false)
            }
            _ => {
                // TS / 裸 AAC 进 MP4/MOV 且无 extradata 时需剥离 ADTS 并从首个包构造 ASC
                let needs_adts_strip = snap.codec_id == codec_ids::AAC
                    && req.container.is_isobmff()
                    && snap.extradata.is_empty();
                let override_extra = if needs_adts_strip {
                    probe_adts_asc_from_file(&req.input, snap.index, cancel)?
                } else {
                    None
                };
                let idx = out.add_copied_stream_from(
                    &main_in,
                    snap.index,
                    snap.time_base,
                    override_extra.as_deref(),
                    disp,
                    &meta,
                )?;
                (idx, SubtitleTransfer::DirectCopy, needs_adts_strip)
            }
        };

        expected_media_streams += 1;
        main_map.insert(
            snap.index,
            MappedInputStream {
                out_index,
                kind: snap.kind,
                src_tb: snap.time_base,
                codec_id: snap.codec_id,
                strip_adts,
                sub_transfer,
                last_dts: None,
            },
        );
    }

    // 2. 注册外挂音轨
    let mut ext_audio_inputs: Vec<(InputContext, usize, MappedInputStream)> = Vec::new();
    for ext_audio in &req.external_audios {
        let ext_in = InputContext::open(&ext_audio.path, cancel.clone())?;
        let ext_snaps = ext_in.streams();
        let snap = match ext_audio.stream_index {
            Some(idx) => ext_snaps
                .iter()
                .find(|s| s.index == idx && s.kind == StreamKind::Audio),
            None => ext_snaps.iter().find(|s| s.kind == StreamKind::Audio),
        }
        .ok_or_else(|| {
            ToolboxError::InvalidInput(format!(
                "外挂音轨 {} 中没有可用音频流",
                ext_audio.path.display()
            ))
        })?
        .clone();
        let meta = build_stream_metadata(
            &snap.metadata,
            ext_audio.language.as_deref(),
            ext_audio.title.as_deref(),
            req.container,
        );
        let disp = build_disposition(ext_audio.default, false);
        let needs_adts_strip = snap.codec_id == codec_ids::AAC
            && req.container.is_isobmff()
            && snap.extradata.is_empty();
        let override_extra = if needs_adts_strip {
            probe_adts_asc_from_file(&ext_audio.path, snap.index, cancel)?
        } else {
            None
        };
        let out_index = out.add_copied_stream_from(
            &ext_in,
            snap.index,
            snap.time_base,
            override_extra.as_deref(),
            disp,
            &meta,
        )?;
        expected_media_streams += 1;
        let mapped = MappedInputStream {
            out_index,
            kind: StreamKind::Audio,
            src_tb: snap.time_base,
            codec_id: snap.codec_id,
            strip_adts: needs_adts_strip,
            sub_transfer: SubtitleTransfer::DirectCopy,
            last_dts: None,
        };
        ext_audio_inputs.push((ext_in, snap.index, mapped));
    }

    // 3. 注册外挂软字幕流
    let mut ext_sub_out_indices = Vec::with_capacity(ext_sub_specs.len());
    for sub in ext_sub_specs {
        let idx = out.add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_SUBTITLE,
            codec_id: subtitle_codec_id(sub.codec_kind),
            time_base: MILLIS_TB,
            extradata: sub.extradata.as_deref().unwrap_or(&[]),
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            disposition: sub.disposition,
            metadata: &sub.metadata,
        })?;
        expected_media_streams += 1;
        ext_sub_out_indices.push(idx);
    }

    // 4. 注册封面流（MKV 附件 / MP4 attached_pic）
    let mut pending_cover_packets: Vec<(usize, Vec<u8>)> = Vec::new();
    for cover in &main_covers {
        if let Some(stream_idx) = out.add_cover_stream(cover, req.container)? {
            pending_cover_packets.push((stream_idx, cover.bytes.clone()));
        }
    }

    out.write_header(req.container)?;

    // MP4/MOV 写头后立即写出封面包
    for (stream_idx, bytes) in &pending_cover_packets {
        out.write_cover_packet(*stream_idx, bytes)?;
    }

    // 5. 写出主输入媒体包（支持关键帧裁切与字幕包格式互转）
    let mut pkt = Packet::new()?;
    let mut main_origin_us: Option<i64> = None;
    let mut packet_counter: u64 = 0;
    let mut mov_text_last_end_us: HashMap<usize, i64> = HashMap::new();

    while main_in.read_packet(&mut pkt)? {
        let in_idx = pkt.stream_index();
        let Some(mapped) = main_map.get_mut(&in_idx) else {
            continue;
        };
        let raw_pts = pkt.raw_ref().pts;
        let raw_dts = pkt.raw_ref().dts;
        let ref_ts = if raw_pts != AV_NOPTS_VALUE {
            raw_pts
        } else {
            raw_dts
        };
        let ts_us = if ref_ts != AV_NOPTS_VALUE {
            rescale_ts(ref_ts, mapped.src_tb, MICROS_TB)
        } else {
            0
        };
        let base_us = *main_origin_us.get_or_insert(ts_us);
        let rel_us = ts_us - base_us;

        if req.clip.is_some() {
            if rel_us < clip_start_us {
                continue;
            }
            if let Some(end_us) = clip_end_us
                && rel_us >= end_us
            {
                continue;
            }
        }

        let shift_us = if req.clip.is_some() {
            base_us + clip_start_us
        } else {
            0
        };
        let out_tb = out
            .stream_time_base(mapped.out_index)
            .unwrap_or(mapped.src_tb);

        match mapped.sub_transfer {
            SubtitleTransfer::DirectCopy => {
                // MKV/MP4 mov_text 空清屏包直接跳过避免重复叠加
                if mapped.kind == StreamKind::Subtitle
                    && mapped.codec_id == codec_ids::MOV_TEXT
                    && pkt.data() == [0, 0]
                {
                    continue;
                }
                if mapped.strip_adts
                    && let Some((raw, _)) = strip_adts_header(pkt.data())
                {
                    let mut clean = Packet::from_bytes(raw)?;
                    copy_and_rescale_timing(
                        &pkt,
                        &mut clean,
                        mapped,
                        out_tb,
                        shift_us,
                        req.clip.is_some(),
                    );
                    out.write_packet(&mut clean)?;
                } else {
                    retime_packet_in_place(&mut pkt, mapped, out_tb, shift_us, req.clip.is_some());
                    out.write_packet(&mut pkt)?;
                }
            }
            SubtitleTransfer::SubripToMovText | SubtitleTransfer::AssToMovText => {
                let text = if mapped.sub_transfer == SubtitleTransfer::AssToMovText {
                    decode_mkv_ass_packet(pkt.data())
                } else {
                    std::str::from_utf8(pkt.data())
                        .ok()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let Some(text) = text else { continue };
                let dur_us =
                    rescale_duration(pkt.raw_ref().duration, mapped.src_tb, MICROS_TB).max(1000);
                let mut start_us = (ts_us - shift_us).max(0);
                let last_end = mov_text_last_end_us.entry(mapped.out_index).or_insert(0);
                if start_us < *last_end {
                    start_us = *last_end;
                }
                let end_us = (ts_us - shift_us + dur_us).max(start_us + 1000);
                *last_end = end_us;
                let payload = encode_mov_text_packet(&text)?;
                write_encoded_subtitle_packet(
                    &mut out,
                    mapped.out_index,
                    out_tb,
                    start_us,
                    end_us - start_us,
                    &payload,
                )?;
            }
            SubtitleTransfer::MovTextToSubrip => {
                let Some(text) = decode_mov_text_packet(pkt.data()) else {
                    continue;
                };
                let dur_us =
                    rescale_duration(pkt.raw_ref().duration, mapped.src_tb, MICROS_TB).max(1000);
                let start_us = (ts_us - shift_us).max(0);
                write_encoded_subtitle_packet(
                    &mut out,
                    mapped.out_index,
                    out_tb,
                    start_us,
                    dur_us,
                    text.as_bytes(),
                )?;
            }
        }

        packet_counter += 1;
        if packet_counter.is_multiple_of(128) {
            let pos = pkt.raw_ref().pos.max(0) as u64;
            let pct = pos
                .saturating_mul(90)
                .checked_div(input_size)
                .map_or(50, |v| v.min(90));
            progress(ProgressUpdate {
                done: pct,
                total: 100,
                stage: "processing",
            });
        }
    }

    // 6. 写出外挂音轨包（各自归零对齐到输出时间线，支持按裁切窗口同步截取）
    for (ext_in, src_idx, mapped) in &mut ext_audio_inputs {
        let mut ext_origin_us: Option<i64> = None;
        let out_tb = out
            .stream_time_base(mapped.out_index)
            .unwrap_or(mapped.src_tb);
        while ext_in.read_packet(&mut pkt)? {
            if pkt.stream_index() != *src_idx {
                continue;
            }
            let raw_ts = if pkt.raw_ref().pts != AV_NOPTS_VALUE {
                pkt.raw_ref().pts
            } else {
                pkt.raw_ref().dts
            };
            let ts_us = if raw_ts != AV_NOPTS_VALUE {
                rescale_ts(raw_ts, mapped.src_tb, MICROS_TB)
            } else {
                0
            };
            let base = *ext_origin_us.get_or_insert(ts_us);
            let rel_us = ts_us - base;
            if req.clip.is_some() {
                if rel_us < clip_start_us {
                    continue;
                }
                if let Some(end_us) = clip_end_us
                    && rel_us >= end_us
                {
                    continue;
                }
            }
            let shift_us = base + clip_start_us;
            if mapped.strip_adts
                && let Some((raw, _)) = strip_adts_header(pkt.data())
            {
                let mut clean = Packet::from_bytes(raw)?;
                copy_and_rescale_timing(&pkt, &mut clean, mapped, out_tb, shift_us, true);
                out.write_packet(&mut clean)?;
            } else {
                retime_packet_in_place(&mut pkt, mapped, out_tb, shift_us, true);
                out.write_packet(&mut pkt)?;
            }
        }
    }

    // 7. 写出外挂软字幕包
    for (out_idx, sub) in ext_sub_out_indices.iter().zip(ext_sub_specs.iter()) {
        let out_tb = out.stream_time_base(*out_idx).unwrap_or(MILLIS_TB);
        for sp in &sub.packets {
            write_encoded_subtitle_packet(
                &mut out,
                *out_idx,
                out_tb,
                sp.start_us,
                sp.duration_us,
                &sp.data,
            )?;
        }
    }

    out.finish()?;
    Ok((chapters.len(), main_covers.len(), expected_media_streams))
}

fn write_from_flv_input(
    plan: &RemuxWritePlan<'_>,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<(usize, usize, usize), ToolboxError> {
    let req = plan.req;
    let temp_path = plan.temp_path;
    let clip_start_us = plan.clip_start_us;
    let clip_end_us = plan.clip_end_us;
    let ext_sub_specs = plan.ext_subs;
    let flv = read_flv(&req.input)?;
    let mut out = OutputContext::create(temp_path, req.container.ffmpeg_muxer(), cancel.clone())?;
    let selections: Vec<TrackSelection> = if req.tracks.is_empty() {
        flv.tracks
            .iter()
            .map(|t| TrackSelection {
                stream_index: t.index,
                language: None,
                title: None,
                default: Some(true),
                forced: None,
            })
            .collect()
    } else {
        req.tracks.clone()
    };

    let mut map: HashMap<usize, (usize, Option<i64>)> = HashMap::new();
    let mut expected_streams = 0usize;
    for sel in &selections {
        let Some(track) = flv.tracks.iter().find(|t| t.index == sel.stream_index) else {
            continue;
        };
        let meta = build_stream_metadata(
            &BTreeMap::new(),
            sel.language.as_deref(),
            sel.title.as_deref(),
            req.container,
        );
        let disp = build_disposition(sel.default.unwrap_or(true), sel.forced.unwrap_or(false));
        let codec_type = match track.kind {
            StreamKind::Video => AVMEDIA_TYPE_VIDEO,
            StreamKind::Audio => AVMEDIA_TYPE_AUDIO,
            _ => continue,
        };
        let idx = out.add_custom_stream(CustomStreamSpec {
            codec_type,
            codec_id: track.codec_id,
            time_base: MILLIS_TB,
            extradata: &track.extradata,
            width: None,
            height: None,
            sample_rate: track.sample_rate,
            channels: track.channels,
            disposition: disp,
            metadata: &meta,
        })?;
        map.insert(track.index, (idx, None));
        expected_streams += 1;
    }

    let mut ext_sub_out_indices = Vec::with_capacity(ext_sub_specs.len());
    for sub in ext_sub_specs {
        let idx = out.add_custom_stream(CustomStreamSpec {
            codec_type: AVMEDIA_TYPE_SUBTITLE,
            codec_id: subtitle_codec_id(sub.codec_kind),
            time_base: MILLIS_TB,
            extradata: sub.extradata.as_deref().unwrap_or(&[]),
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            disposition: sub.disposition,
            metadata: &sub.metadata,
        })?;
        ext_sub_out_indices.push(idx);
        expected_streams += 1;
    }

    out.write_header(req.container)?;

    let origin_us = flv.packets.first().map_or(0, |p| p.dts_us);
    let total_pkts = flv.packets.len().max(1) as u64;
    for (idx, fp) in flv.packets.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        let Some((out_idx, last_dts)) = map.get_mut(&fp.track_index) else {
            continue;
        };
        let rel_us = fp.pts_us - origin_us;
        if req.clip.is_some() {
            if rel_us < clip_start_us {
                continue;
            }
            if let Some(end_us) = clip_end_us
                && rel_us >= end_us
            {
                continue;
            }
        }
        let out_tb = out.stream_time_base(*out_idx).unwrap_or(MILLIS_TB);
        let shift = origin_us + clip_start_us;
        let mut dts = rescale_ts((fp.dts_us - shift).max(0), MICROS_TB, out_tb);
        let mut pts = rescale_ts((fp.pts_us - shift).max(0), MICROS_TB, out_tb);
        if let Some(prev) = *last_dts
            && dts <= prev
        {
            dts = prev + 1;
        }
        if pts < dts {
            pts = dts;
        }
        *last_dts = Some(dts);

        let mut pkt = Packet::from_bytes(&fp.data)?;
        let p = pkt.raw_mut();
        p.stream_index = *out_idx as i32;
        p.pts = pts;
        p.dts = dts;
        p.duration = 0;
        p.flags = if fp.keyframe { AV_PKT_FLAG_KEY } else { 0 };
        p.pos = -1;
        out.write_packet(&mut pkt)?;

        if idx % 128 == 0 {
            progress(ProgressUpdate {
                done: ((idx as u64) * 90 / total_pkts).min(90),
                total: 100,
                stage: "processing",
            });
        }
    }

    for (out_idx, sub) in ext_sub_out_indices.iter().zip(ext_sub_specs.iter()) {
        let out_tb = out.stream_time_base(*out_idx).unwrap_or(MILLIS_TB);
        for sp in &sub.packets {
            write_encoded_subtitle_packet(
                &mut out,
                *out_idx,
                out_tb,
                sp.start_us,
                sp.duration_us,
                &sp.data,
            )?;
        }
    }

    out.finish()?;
    Ok((0, 0, expected_streams))
}

fn write_encoded_subtitle_packet(
    out: &mut OutputContext,
    out_index: usize,
    out_tb: AVRational,
    start_us: i64,
    duration_us: i64,
    payload: &[u8],
) -> Result<(), ToolboxError> {
    let mut pkt = Packet::from_bytes(payload)?;
    let ts = rescale_ts(start_us.max(0), MICROS_TB, out_tb);
    let dur = rescale_duration(duration_us.max(1000), MICROS_TB, out_tb).max(1);
    let p = pkt.raw_mut();
    p.stream_index = out_index as i32;
    p.pts = ts;
    p.dts = ts;
    p.duration = dur;
    p.flags = AV_PKT_FLAG_KEY;
    p.pos = -1;
    out.write_packet(&mut pkt)
}

fn retime_packet_in_place(
    pkt: &mut Packet,
    mapped: &mut MappedInputStream,
    out_tb: AVRational,
    shift_us: i64,
    apply_shift: bool,
) {
    let (pts, dts, dur) = compute_retimed(pkt, mapped, out_tb, shift_us, apply_shift);
    let p = pkt.raw_mut();
    p.stream_index = mapped.out_index as i32;
    p.pts = pts;
    p.dts = dts;
    p.duration = dur;
    p.pos = -1;
}

fn copy_and_rescale_timing(
    src: &Packet,
    dst: &mut Packet,
    mapped: &mut MappedInputStream,
    out_tb: AVRational,
    shift_us: i64,
    apply_shift: bool,
) {
    let (pts, dts, dur) = compute_retimed(src, mapped, out_tb, shift_us, apply_shift);
    let flags = src.raw_ref().flags;
    let p = dst.raw_mut();
    p.stream_index = mapped.out_index as i32;
    p.pts = pts;
    p.dts = dts;
    p.duration = dur;
    p.flags = flags;
    p.pos = -1;
}

fn compute_retimed(
    pkt: &Packet,
    mapped: &mut MappedInputStream,
    out_tb: AVRational,
    shift_us: i64,
    apply_shift: bool,
) -> (i64, i64, i64) {
    let raw_pts = pkt.raw_ref().pts;
    let raw_dts = pkt.raw_ref().dts;
    let raw_dur = pkt.raw_ref().duration;
    let shift_in_out = if apply_shift {
        rescale_ts(shift_us, MICROS_TB, out_tb)
    } else {
        0
    };
    let mut dts = if raw_dts != AV_NOPTS_VALUE {
        rescale_ts(raw_dts, mapped.src_tb, out_tb) - shift_in_out
    } else if raw_pts != AV_NOPTS_VALUE {
        rescale_ts(raw_pts, mapped.src_tb, out_tb) - shift_in_out
    } else {
        mapped.last_dts.map_or(0, |prev| prev + 1)
    };
    let mut pts = if raw_pts != AV_NOPTS_VALUE {
        rescale_ts(raw_pts, mapped.src_tb, out_tb) - shift_in_out
    } else {
        dts
    };
    if let Some(prev) = mapped.last_dts
        && dts <= prev
    {
        let bump = (prev + 1) - dts;
        dts += bump;
        if pts < dts {
            pts = dts;
        }
    }
    if pts < dts {
        pts = dts;
    }
    mapped.last_dts = Some(dts);
    let dur = if raw_dur > 0 {
        rescale_duration(raw_dur, mapped.src_tb, out_tb)
    } else {
        0
    };
    (pts, dts, dur)
}

/// 裁切模式下筛选并平移章节时间轴。
fn filter_and_shift_chapters(
    chapters: &[ChapterInfo],
    clip_start_us: i64,
    clip_end_us: Option<i64>,
) -> Vec<ChapterInfo> {
    if clip_start_us == 0 && clip_end_us.is_none() {
        return chapters.to_vec();
    }
    let mut out = Vec::new();
    for ch in chapters {
        let s = ch.start_us.max(clip_start_us);
        let e = match clip_end_us {
            Some(limit) => ch.end_us.min(limit),
            None => ch.end_us,
        };
        if e <= s {
            continue;
        }
        out.push(ChapterInfo {
            id: ch.id,
            start_us: s - clip_start_us,
            end_us: e - clip_start_us,
            title: ch.title.clone(),
        });
    }
    out
}

/// 扫描输入文件首个 ADTS AAC 数据包，推导 2 字节 AudioSpecificConfig。
fn probe_adts_asc_from_file(
    path: &Path,
    stream_index: usize,
    cancel: &CancelToken,
) -> Result<Option<Vec<u8>>, ToolboxError> {
    let mut input = InputContext::open(path, cancel.clone())?;
    let mut pkt = Packet::new()?;
    for _ in 0..256 {
        if !input.read_packet(&mut pkt)? {
            break;
        }
        if pkt.stream_index() != stream_index {
            continue;
        }
        if let Some((_, asc)) = strip_adts_header(pkt.data()) {
            return Ok(Some(asc.to_vec()));
        }
        break;
    }
    Ok(None)
}

/// 执行无损提取单条或多条原音轨。
pub fn run_extract_audio(
    req: &ExtractAudioRequest,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<ToolboxOutput, ToolboxError> {
    if cancel.is_cancelled() {
        return Err(ToolboxError::Cancelled);
    }
    if req.audio_streams.is_empty() {
        return Err(ToolboxError::InvalidInput("请至少选择一条音轨".to_owned()));
    }
    if req.output_file.is_some() && req.audio_streams.len() > 1 {
        return Err(ToolboxError::InvalidInput(
            "提取多条音轨时请指定输出目录而不是单个文件路径".to_owned(),
        ));
    }

    progress(ProgressUpdate {
        done: 0,
        total: 100,
        stage: "probing",
    });
    let _ = validate_regular_input(&req.input)?;
    let probe = probe_media(&req.input)?;

    // 校验所有勾选音轨并确定目标格式与默认文件名
    struct AudioTask {
        stream_index: usize,
        format: AudioExportFormat,
        desired_path: PathBuf,
    }
    let mut tasks = Vec::with_capacity(req.audio_streams.len());
    let out_dir = req
        .output_dir
        .clone()
        .or_else(|| req.input.parent().map(Path::to_path_buf))
        .ok_or_else(|| ToolboxError::InvalidPath {
            path: req.input.clone(),
            reason: "无法确定输出目录".to_owned(),
        })?;
    let base_stem = req
        .input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("audio");

    for (pos, &stream_idx) in req.audio_streams.iter().enumerate() {
        let track = probe
            .tracks
            .iter()
            .find(|t| t.index == stream_idx && t.kind == StreamKind::Audio)
            .ok_or_else(|| {
                ToolboxError::InvalidInput(format!("源文件中不存在音频流 #{stream_idx}"))
            })?;
        let fmt = resolve_audio_export_format(track.codec_id, &track.codec, req.format)?;
        let ext = fmt.extension().unwrap_or("mka");
        let desired_path = if let Some(explicit) = &req.output_file {
            explicit.clone()
        } else {
            let tag = track
                .language
                .as_deref()
                .map(|l| format!("track{}.{l}", pos + 1))
                .unwrap_or_else(|| format!("track{}", pos + 1));
            out_dir.join(format!("{base_stem}.{tag}.{ext}"))
        };
        let _ = resolve_output_path(
            &desired_path,
            std::slice::from_ref(&req.input),
            req.conflict,
        )?;
        tasks.push(AudioTask {
            stream_index: stream_idx,
            format: fmt,
            desired_path,
        });
    }

    let mut outputs = Vec::with_capacity(tasks.len());
    let mut total_bytes = 0u64;
    let total_tasks = tasks.len() as u64;

    for (i, task) in tasks.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        let ext = task.format.extension().unwrap_or("mka");
        let temp = TempOutput::create_near(&task.desired_path, ext)?;
        let packets_written = extract_single_audio_stream(
            &req.input,
            task.stream_index,
            task.format,
            temp.path(),
            cancel,
        )?;
        if packets_written == 0 {
            return Err(ToolboxError::VerificationFailed(format!(
                "音轨 #{} 未写出任何音频数据包",
                task.stream_index
            )));
        }

        // 回读验证临时文件
        let bytes = verify_audio_output(temp.path(), task.format, cancel)?;
        let published = temp.publish(
            &task.desired_path,
            std::slice::from_ref(&req.input),
            req.conflict,
        )?;
        outputs.push(published);
        total_bytes = total_bytes.saturating_add(bytes);

        progress(ProgressUpdate {
            done: (((i as u64) + 1) * 100 / total_tasks).min(100),
            total: 100,
            stage: "processing",
        });
    }

    Ok(ToolboxOutput {
        outputs,
        total_bytes,
        aligned_start_us: None,
        chapters_written: 0,
        covers_written: 0,
        verified_streams: req.audio_streams.len(),
        warnings: Vec::new(),
    })
}

fn extract_single_audio_stream(
    input_path: &Path,
    stream_index: usize,
    format: AudioExportFormat,
    temp_path: &Path,
    cancel: &CancelToken,
) -> Result<u64, ToolboxError> {
    if is_flv_file(input_path) {
        let flv = read_flv(input_path)?;
        let track = flv
            .tracks
            .iter()
            .find(|t| t.index == stream_index && t.kind == StreamKind::Audio)
            .ok_or_else(|| ToolboxError::InvalidInput("FLV 中未找到指定音轨".to_owned()))?;
        return match format {
            AudioExportFormat::M4a | AudioExportFormat::Mka => {
                let container = if format == AudioExportFormat::M4a {
                    TargetContainer::Mp4
                } else {
                    TargetContainer::Mkv
                };
                let mut out =
                    OutputContext::create(temp_path, container.ffmpeg_muxer(), cancel.clone())?;
                let empty_meta = BTreeMap::new();
                let out_idx = out.add_custom_stream(CustomStreamSpec {
                    codec_type: AVMEDIA_TYPE_AUDIO,
                    codec_id: track.codec_id,
                    time_base: MILLIS_TB,
                    extradata: &track.extradata,
                    width: None,
                    height: None,
                    sample_rate: track.sample_rate,
                    channels: track.channels,
                    disposition: build_disposition(true, false),
                    metadata: &empty_meta,
                })?;
                out.write_header(container)?;
                let out_tb = out.stream_time_base(out_idx).unwrap_or(MILLIS_TB);
                let mut count = 0u64;
                let mut last_dts: Option<i64> = None;
                for fp in flv.packets.iter().filter(|p| p.track_index == stream_index) {
                    if cancel.is_cancelled() {
                        return Err(ToolboxError::Cancelled);
                    }
                    let mut dts = rescale_ts(fp.dts_us.max(0), MICROS_TB, out_tb);
                    if let Some(prev) = last_dts
                        && dts <= prev
                    {
                        dts = prev + 1;
                    }
                    last_dts = Some(dts);
                    let mut pkt = Packet::from_bytes(&fp.data)?;
                    let p = pkt.raw_mut();
                    p.stream_index = out_idx as i32;
                    p.pts = dts;
                    p.dts = dts;
                    p.pos = -1;
                    out.write_packet(&mut pkt)?;
                    count += 1;
                }
                out.finish()?;
                Ok(count)
            }
            AudioExportFormat::Mp3 => {
                let mut w = RawFrameAudioWriter::create(temp_path, false, &BTreeMap::new())?;
                for fp in flv.packets.iter().filter(|p| p.track_index == stream_index) {
                    if cancel.is_cancelled() {
                        return Err(ToolboxError::Cancelled);
                    }
                    w.write_packet(temp_path, &fp.data)?;
                }
                w.finish(temp_path)
            }
            _ => Err(ToolboxError::Incompatible(
                "该 FLV 音轨不支持导出为此格式".to_owned(),
            )),
        };
    }

    let mut input = InputContext::open(input_path, cancel.clone())?;
    let snaps = input.streams();
    let snap = snaps
        .iter()
        .find(|s| s.index == stream_index && s.kind == StreamKind::Audio)
        .ok_or_else(|| ToolboxError::InvalidInput(format!("源文件中不存在音频流 #{stream_index}")))?
        .clone();
    let global_meta = input.metadata();
    let mut merged_meta = global_meta.clone();
    for (k, v) in &snap.metadata {
        merged_meta.insert(k.clone(), v.clone());
    }

    match format {
        AudioExportFormat::M4a | AudioExportFormat::Mka => {
            let container = if format == AudioExportFormat::M4a {
                TargetContainer::Mp4
            } else {
                TargetContainer::Mkv
            };
            let covers = input.extract_covers();
            let mut out =
                OutputContext::create(temp_path, container.ffmpeg_muxer(), cancel.clone())?;
            out.set_metadata(&global_meta)?;
            let stream_meta = build_stream_metadata(&snap.metadata, None, None, container);
            let needs_adts_strip = snap.codec_id == codec_ids::AAC
                && container.is_isobmff()
                && snap.extradata.is_empty();
            let override_extra = if needs_adts_strip {
                probe_adts_asc_from_file(input_path, stream_index, cancel)?
            } else {
                None
            };
            let out_idx = out.add_copied_stream_from(
                &input,
                stream_index,
                snap.time_base,
                override_extra.as_deref(),
                build_disposition(true, false),
                &stream_meta,
            )?;
            let mut cover_pkts = Vec::new();
            for c in &covers {
                if let Some(cidx) = out.add_cover_stream(c, container)? {
                    cover_pkts.push((cidx, c.bytes.clone()));
                }
            }
            out.write_header(container)?;
            for (cidx, bytes) in &cover_pkts {
                out.write_cover_packet(*cidx, bytes)?;
            }
            let out_tb = out.stream_time_base(out_idx).unwrap_or(snap.time_base);
            let mut mapped = MappedInputStream {
                out_index: out_idx,
                kind: StreamKind::Audio,
                src_tb: snap.time_base,
                codec_id: snap.codec_id,
                strip_adts: needs_adts_strip,
                sub_transfer: SubtitleTransfer::DirectCopy,
                last_dts: None,
            };
            let mut pkt = Packet::new()?;
            let mut count = 0u64;
            while input.read_packet(&mut pkt)? {
                if pkt.stream_index() != stream_index {
                    continue;
                }
                if mapped.strip_adts
                    && let Some((raw, _)) = strip_adts_header(pkt.data())
                {
                    let mut clean = Packet::from_bytes(raw)?;
                    copy_and_rescale_timing(&pkt, &mut clean, &mut mapped, out_tb, 0, false);
                    out.write_packet(&mut clean)?;
                } else {
                    retime_packet_in_place(&mut pkt, &mut mapped, out_tb, 0, false);
                    out.write_packet(&mut pkt)?;
                }
                count += 1;
            }
            out.finish()?;
            Ok(count)
        }
        AudioExportFormat::Opus => {
            let mut writer = OggOpusWriter::create(
                temp_path,
                &snap.extradata,
                snap.channels.unwrap_or(2) as u8,
                snap.sample_rate.unwrap_or(48000),
                &merged_meta,
            )?;
            let mut pkt = Packet::new()?;
            let tb_48k = AVRational { num: 1, den: 48000 };
            while input.read_packet(&mut pkt)? {
                if pkt.stream_index() != stream_index {
                    continue;
                }
                let samples =
                    rescale_duration(pkt.raw_ref().duration, snap.time_base, tb_48k).max(0) as u64;
                writer.write_packet(temp_path, pkt.data(), samples)?;
            }
            writer.finish(temp_path)
        }
        AudioExportFormat::Flac => {
            let mut writer = RawFlacWriter::create(temp_path, &snap.extradata, &merged_meta)?;
            let mut pkt = Packet::new()?;
            while input.read_packet(&mut pkt)? {
                if pkt.stream_index() != stream_index {
                    continue;
                }
                writer.write_packet(temp_path, pkt.data())?;
            }
            writer.finish(temp_path)
        }
        AudioExportFormat::Mp3 | AudioExportFormat::Ac3 | AudioExportFormat::Eac3 => {
            let mut writer = RawFrameAudioWriter::create(
                temp_path,
                format == AudioExportFormat::Mp3,
                &merged_meta,
            )?;
            let mut pkt = Packet::new()?;
            while input.read_packet(&mut pkt)? {
                if pkt.stream_index() != stream_index {
                    continue;
                }
                writer.write_packet(temp_path, pkt.data())?;
            }
            writer.finish(temp_path)
        }
        AudioExportFormat::Auto => unreachable!(),
    }
}

/// 执行同规格兼容分段无损拼接。
pub fn run_concat(
    req: &ConcatRequest,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<ToolboxOutput, ToolboxError> {
    if cancel.is_cancelled() {
        return Err(ToolboxError::Cancelled);
    }
    if req.inputs.len() < 2 {
        return Err(ToolboxError::InvalidInput(
            "无损拼接至少需要 2 个本地媒体分段".to_owned(),
        ));
    }
    progress(ProgressUpdate {
        done: 0,
        total: 100,
        stage: "probing",
    });

    for path in &req.inputs {
        let _ = validate_regular_input(path)?;
    }

    // 探测全部分段并校验轨道参数严格一致
    let mut probes = Vec::with_capacity(req.inputs.len());
    for path in &req.inputs {
        probes.push(probe_media(path)?);
    }
    let first_probe = &probes[0];
    let first_tracks: Vec<_> = first_probe
        .tracks
        .iter()
        .filter(|t| matches!(t.kind, StreamKind::Video | StreamKind::Audio))
        .collect();
    if first_tracks.is_empty() {
        return Err(ToolboxError::InvalidInput(
            "首段文件中没有可拼接的音视频轨道".to_owned(),
        ));
    }

    for (seg_idx, probe) in probes.iter().enumerate().skip(1) {
        let tracks: Vec<_> = probe
            .tracks
            .iter()
            .filter(|t| matches!(t.kind, StreamKind::Video | StreamKind::Audio))
            .collect();
        if tracks.len() != first_tracks.len() {
            return Err(ToolboxError::ConcatMismatch {
                segment_index: seg_idx + 1,
                detail: format!(
                    "音视频流数量不一致（首段 {} 条，当前段 {} 条）",
                    first_tracks.len(),
                    tracks.len()
                ),
            });
        }
        for (a, b) in first_tracks.iter().zip(tracks.iter()) {
            if a.kind != b.kind || a.codec_id != b.codec_id {
                return Err(ToolboxError::ConcatMismatch {
                    segment_index: seg_idx + 1,
                    detail: format!("轨道编码不一致（{} 与 {}）", a.codec, b.codec),
                });
            }
            if a.kind == StreamKind::Video && (a.width != b.width || a.height != b.height) {
                return Err(ToolboxError::ConcatMismatch {
                    segment_index: seg_idx + 1,
                    detail: format!(
                        "视频分辨率不一致（{:?}×{:?} 与 {:?}×{:?}）",
                        a.width, a.height, b.width, b.height
                    ),
                });
            }
            if a.kind == StreamKind::Audio
                && (a.sample_rate != b.sample_rate || a.channels != b.channels)
            {
                return Err(ToolboxError::ConcatMismatch {
                    segment_index: seg_idx + 1,
                    detail: format!(
                        "音频参数不一致（{:?}Hz/{:?}ch 与 {:?}Hz/{:?}ch）",
                        a.sample_rate, a.channels, b.sample_rate, b.channels
                    ),
                });
            }
        }
    }

    // 校验目标容器与首段编码兼容
    let fake_remux = RemuxRequest {
        input: req.inputs[0].clone(),
        output: req.output.clone(),
        container: req.container,
        tracks: first_tracks
            .iter()
            .map(|t| TrackSelection {
                stream_index: t.index,
                language: None,
                title: None,
                default: None,
                forced: None,
            })
            .collect(),
        external_audios: Vec::new(),
        external_subtitles: Vec::new(),
        clip: None,
        preserve_chapters: false,
        preserve_cover: req.preserve_cover,
        preserve_metadata: req.preserve_metadata,
        subtitle_policy: crate::types::SubtitleCompatPolicy::ConvertToMovText,
        conflict: req.conflict,
    };
    let compat = check_remux_compatibility(first_probe, &fake_remux)?;
    if !compat.compatible {
        let reason = compat
            .issues
            .iter()
            .filter(|i| i.level == CompatLevel::Error)
            .map(|i| i.message.as_str())
            .collect::<Vec<_>>()
            .join("；");
        return Err(ToolboxError::Incompatible(reason));
    }

    let desired_output = match &req.output {
        Some(path) => path.clone(),
        None => default_output_path(&req.inputs[0], "concat", req.container.extension())?,
    };
    let _ = resolve_output_path(&desired_output, &req.inputs, req.conflict)?;

    let temp = TempOutput::create_near(&desired_output, req.container.extension())?;

    // 计算分段章节（基于各段探测时长）
    let mut chapters = Vec::new();
    if req.generate_chapters {
        let mut cursor_us = 0i64;
        for (i, probe) in probes.iter().enumerate() {
            let dur = probe.duration_us.unwrap_or(0).max(1_000_000);
            let title = probe
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Part {}", i + 1));
            chapters.push(ChapterInfo {
                id: (i + 1) as i64,
                start_us: cursor_us,
                end_us: cursor_us + dur,
                title: Some(title),
            });
            cursor_us += dur;
        }
    }

    // 用首段初始化输出上下文与流参数
    let first_in = InputContext::open(&req.inputs[0], cancel.clone())?;
    let first_snaps: Vec<StreamSnapshot> = first_in
        .streams()
        .into_iter()
        .filter(|s| !s.is_attached_pic && matches!(s.kind, StreamKind::Video | StreamKind::Audio))
        .collect();
    let covers = if req.preserve_cover {
        first_in.extract_covers()
    } else {
        Vec::new()
    };

    let mut out = OutputContext::create(temp.path(), req.container.ffmpeg_muxer(), cancel.clone())?;
    if req.preserve_metadata {
        out.set_metadata(&first_in.metadata())?;
    }
    if !chapters.is_empty() {
        out.set_chapters(&chapters)?;
    }

    let mut out_indices = Vec::with_capacity(first_snaps.len());
    for snap in &first_snaps {
        let meta = build_stream_metadata(&snap.metadata, None, None, req.container);
        let idx = out.add_copied_stream_from(
            &first_in,
            snap.index,
            snap.time_base,
            None,
            snap.disposition,
            &meta,
        )?;
        out_indices.push(idx);
    }
    let mut cover_pkts = Vec::new();
    for c in &covers {
        if let Some(cidx) = out.add_cover_stream(c, req.container)? {
            cover_pkts.push((cidx, c.bytes.clone()));
        }
    }
    drop(first_in);

    out.write_header(req.container)?;
    for (cidx, bytes) in &cover_pkts {
        out.write_cover_packet(*cidx, bytes)?;
    }

    let out_tbs: Vec<AVRational> = out_indices
        .iter()
        .map(|&idx| out.stream_time_base(idx).unwrap_or(MICROS_TB))
        .collect();
    let mut last_dts_per_out: Vec<Option<i64>> = vec![None; out_indices.len()];
    let mut segment_offset_us: i64 = 0;
    let total_segs = req.inputs.len() as u64;

    for (seg_idx, seg_path) in req.inputs.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        let mut seg_in = InputContext::open(seg_path, cancel.clone())?;
        let seg_snaps: Vec<StreamSnapshot> = seg_in
            .streams()
            .into_iter()
            .filter(|s| {
                !s.is_attached_pic && matches!(s.kind, StreamKind::Video | StreamKind::Audio)
            })
            .collect();
        let mut seg_stream_to_pos: HashMap<usize, (usize, AVRational)> = HashMap::new();
        for (pos, snap) in seg_snaps.iter().enumerate() {
            seg_stream_to_pos.insert(snap.index, (pos, snap.time_base));
        }

        let mut pkt = Packet::new()?;
        let mut seg_origin_us: Option<i64> = None;
        let mut seg_max_end_us: i64 = 0;

        while seg_in.read_packet(&mut pkt)? {
            let Some(&(pos, src_tb)) = seg_stream_to_pos.get(&pkt.stream_index()) else {
                continue;
            };
            let out_idx = out_indices[pos];
            let out_tb = out_tbs[pos];

            let raw_pts = pkt.raw_ref().pts;
            let raw_dts = pkt.raw_ref().dts;
            let raw_dur = pkt.raw_ref().duration;
            let ref_ts = if raw_pts != AV_NOPTS_VALUE {
                raw_pts
            } else {
                raw_dts
            };
            let ts_us = if ref_ts != AV_NOPTS_VALUE {
                rescale_ts(ref_ts, src_tb, MICROS_TB)
            } else {
                0
            };
            let base = *seg_origin_us.get_or_insert(ts_us);
            let dur_us = rescale_duration(raw_dur, src_tb, MICROS_TB).max(0);
            let rel_end = (ts_us - base).saturating_add(dur_us);
            seg_max_end_us = seg_max_end_us.max(rel_end);

            let rel_dts_us = if raw_dts != AV_NOPTS_VALUE {
                rescale_ts(raw_dts, src_tb, MICROS_TB) - base
            } else {
                ts_us - base
            };
            let rel_pts_us = ts_us - base;

            let mut dts = rescale_ts(segment_offset_us + rel_dts_us, MICROS_TB, out_tb);
            let mut pts = rescale_ts(segment_offset_us + rel_pts_us, MICROS_TB, out_tb);
            if let Some(prev) = last_dts_per_out[pos]
                && dts <= prev
            {
                let bump = (prev + 1) - dts;
                dts += bump;
                if pts < dts {
                    pts = dts;
                }
            }
            if pts < dts {
                pts = dts;
            }
            last_dts_per_out[pos] = Some(dts);

            let dur_out = if raw_dur > 0 {
                rescale_duration(raw_dur, src_tb, out_tb)
            } else {
                0
            };
            let p = pkt.raw_mut();
            p.stream_index = out_idx as i32;
            p.pts = pts;
            p.dts = dts;
            p.duration = dur_out;
            p.pos = -1;
            out.write_packet(&mut pkt)?;
        }

        let advance = seg_max_end_us.max(probes[seg_idx].duration_us.unwrap_or(0));
        segment_offset_us = segment_offset_us.saturating_add(advance);

        progress(ProgressUpdate {
            done: (((seg_idx as u64) + 1) * 90 / total_segs).min(90),
            total: 100,
            stage: "processing",
        });
    }

    out.finish()?;

    progress(ProgressUpdate {
        done: 95,
        total: 100,
        stage: "verifying",
    });
    let (verified_streams, total_bytes) =
        verify_ffmpeg_output(temp.path(), out_indices.len(), cancel)?;

    progress(ProgressUpdate {
        done: 99,
        total: 100,
        stage: "finalizing",
    });
    let final_path = temp.publish(&desired_output, &req.inputs, req.conflict)?;
    progress(ProgressUpdate {
        done: 100,
        total: 100,
        stage: "finalizing",
    });

    Ok(ToolboxOutput {
        outputs: vec![final_path],
        total_bytes,
        aligned_start_us: None,
        chapters_written: chapters.len(),
        covers_written: covers.len(),
        verified_streams,
        warnings: Vec::new(),
    })
}

/// 回读终验 FFmpeg 封装输出（非空、容器头尾可完整打开、音视频与字幕流数量匹配）。
fn verify_ffmpeg_output(
    path: &Path,
    expected_media_streams: usize,
    cancel: &CancelToken,
) -> Result<(usize, u64), ToolboxError> {
    let meta = fs::metadata(path).map_err(|e| ToolboxError::io("检查临时输出文件", path, e))?;
    if meta.len() == 0 {
        return Err(ToolboxError::VerificationFailed("输出文件为空".to_owned()));
    }
    let verified_in = InputContext::open(path, cancel.clone())?;
    let actual_streams = verified_in
        .streams()
        .into_iter()
        .filter(|s| {
            !s.is_attached_pic
                && s.kind != StreamKind::Attachment
                // 跳过 MP4 movenc 为章节表生成的内部隐藏字幕轨（如有）
                && !(s.kind == StreamKind::Subtitle
                    && s.codec_id == codec_ids::WEBVTT
                    && s.metadata.is_empty())
        })
        .count();
    if actual_streams < expected_media_streams {
        return Err(ToolboxError::VerificationFailed(format!(
            "输出流数量不足：期望至少 {expected_media_streams} 条，实际仅 {actual_streams} 条"
        )));
    }
    Ok((actual_streams, meta.len()))
}

/// 终验导出的原生音频文件。
fn verify_audio_output(
    path: &Path,
    format: AudioExportFormat,
    cancel: &CancelToken,
) -> Result<u64, ToolboxError> {
    let meta = fs::metadata(path).map_err(|e| ToolboxError::io("检查音频输出", path, e))?;
    if meta.len() == 0 {
        return Err(ToolboxError::VerificationFailed(
            "导出音频文件为空".to_owned(),
        ));
    }
    match format {
        AudioExportFormat::M4a | AudioExportFormat::Mka => {
            let (_, bytes) = verify_ffmpeg_output(path, 1, cancel)?;
            Ok(bytes)
        }
        AudioExportFormat::Opus => {
            let head = read_head_bytes(path, 4)?;
            if head.as_slice() != b"OggS" {
                return Err(ToolboxError::VerificationFailed(
                    "导出的 Opus 文件缺少有效 Ogg 头".to_owned(),
                ));
            }
            Ok(meta.len())
        }
        AudioExportFormat::Flac => {
            let head = read_head_bytes(path, 4)?;
            if head.as_slice() != b"fLaC" {
                return Err(ToolboxError::VerificationFailed(
                    "导出的 FLAC 文件缺少有效 fLaC 头".to_owned(),
                ));
            }
            Ok(meta.len())
        }
        AudioExportFormat::Mp3 | AudioExportFormat::Ac3 | AudioExportFormat::Eac3 => Ok(meta.len()),
        AudioExportFormat::Auto => unreachable!(),
    }
}

fn read_head_bytes(path: &Path, len: usize) -> Result<Vec<u8>, ToolboxError> {
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(|e| ToolboxError::io("核对文件头", path, e))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)
        .map_err(|e| ToolboxError::io("核对文件头", path, e))?;
    Ok(buf)
}
