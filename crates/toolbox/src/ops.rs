//! 离线无损工具箱核心执行引擎：
//! - 无损转封装（MKV ↔ MP4 / MOV）与多路归并混流外挂音轨/软字幕（`.srt`/`.vtt`/`.ass`）；
//! - 关键帧对齐无损截取（统一主视频流基准 + 严格关键帧门控，保证首个输出视频包必为关键帧）；
//! - 无损提取单条或多条原音轨为原生音频容器（`.m4a`/`.opus`/`.flac`/`.mp3`/`.ac3`/`.eac3`/`.mka`）；
//! - 同规格兼容多段无损拼接（严格编码/分辨率/像素格式/extradata 预检 + 可选分段章节）；
//! - 全程原子临时文件写出 + 回读终验 + 零覆盖原文件红线。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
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
use crate::flv::{FlvPacket, FlvStreamReader, is_flv_file};
use crate::lang::{to_mkv_language, to_mp4_language};
use crate::probe::{probe_media, scan_keyframe_before};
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

struct ClipWindow {
    /// 主参考流起点绝对时刻（微秒）
    origin_abs_us: i64,
    /// 对齐后的实际关键帧绝对时刻（微秒）
    aligned_abs_us: i64,
    /// 相对起点的偏移（微秒，`aligned_abs_us - origin_abs_us`）
    aligned_rel_us: i64,
    /// 相对起点的终点（微秒）；None 为到结尾
    end_rel_us: Option<i64>,
}

struct RemuxWritePlan<'a> {
    req: &'a RemuxRequest,
    input_size: u64,
    temp_path: &'a Path,
    clip: Option<ClipWindow>,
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
    seen_keyframe: bool,
}

/// 外挂音轨流式预读槽（供多路按 DTS 归并交错写入，确保常量级内存占用）。
struct ExtAudioMergeLane {
    input: InputContext,
    src_index: usize,
    mapped: MappedInputStream,
    out_tb: AVRational,
    origin_us: Option<i64>,
    pending: Option<(Packet, i64)>,
    eof: bool,
}

impl ExtAudioMergeLane {
    fn peek_dts_us(
        &mut self,
        clip_start_rel_us: i64,
        clip_end_rel_us: Option<i64>,
        has_clip: bool,
    ) -> Result<Option<i64>, ToolboxError> {
        if let Some((_, dts)) = self.pending {
            return Ok(Some(dts));
        }
        if self.eof {
            return Ok(None);
        }
        let mut pkt = Packet::new()?;
        while self.input.read_packet(&mut pkt)? {
            if pkt.stream_index() != Some(self.src_index) {
                continue;
            }
            let raw_ts = if pkt.raw_ref().pts != AV_NOPTS_VALUE {
                pkt.raw_ref().pts
            } else {
                pkt.raw_ref().dts
            };
            let ts_us = if raw_ts != AV_NOPTS_VALUE {
                rescale_ts(raw_ts, self.mapped.src_tb, MICROS_TB)
            } else {
                0
            };
            let base = *self.origin_us.get_or_insert(ts_us);
            let rel_us = ts_us - base;
            if has_clip {
                if rel_us < clip_start_rel_us {
                    continue;
                }
                if let Some(end_us) = clip_end_rel_us
                    && rel_us >= end_us
                {
                    continue;
                }
            }
            let out_dts_us = (rel_us - if has_clip { clip_start_rel_us } else { 0 }).max(0);
            self.pending = Some((pkt, out_dts_us));
            return Ok(Some(out_dts_us));
        }
        self.eof = true;
        Ok(None)
    }

    fn write_pending(
        &mut self,
        out: &mut OutputContext,
        clip_start_rel_us: i64,
        has_clip: bool,
    ) -> Result<(), ToolboxError> {
        let Some((mut pkt, _)) = self.pending.take() else {
            return Ok(());
        };
        let shift_us = self.origin_us.unwrap_or(0).saturating_add(if has_clip {
            clip_start_rel_us
        } else {
            0
        });
        if self.mapped.strip_adts
            && let Some((raw, _)) = strip_adts_header(pkt.data())
        {
            let mut clean = Packet::from_bytes(raw)?;
            copy_and_rescale_timing(
                &pkt,
                &mut clean,
                &mut self.mapped,
                self.out_tb,
                shift_us,
                true,
            );
            out.write_packet(&mut clean)
        } else {
            retime_packet_in_place(&mut pkt, &mut self.mapped, self.out_tb, shift_us, true);
            out.write_packet(&mut pkt)
        }
    }
}

/// 外挂软字幕归并队列。
struct ExtSubMergeLane {
    out_index: usize,
    out_tb: AVRational,
    queue: VecDeque<EncodedSubtitlePacket>,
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

    // 1. 先校验全部输入路径均为常规本地文件（防止 FIFO 阻塞与设备文件读取）
    let input_size = validate_regular_input(&req.input)?;
    let mut all_inputs = vec![req.input.clone()];
    for a in &req.external_audios {
        let _ = validate_regular_input(&a.path)?;
        all_inputs.push(a.path.clone());
    }
    for s in &req.external_subtitles {
        let _ = validate_regular_input(&s.path)?;
        all_inputs.push(s.path.clone());
    }

    // 2. 校验轨道去重与裁切区间合法性
    let mut seen_tracks = HashSet::new();
    for t in &req.tracks {
        if !seen_tracks.insert(t.stream_index) {
            return Err(ToolboxError::InvalidInput(format!(
                "轨道列表中存在重复流下标 #{}",
                t.stream_index
            )));
        }
    }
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
    let _ = resolve_output_path(&desired_output, &all_inputs, req.conflict)?;

    // 3. 离线计算主参考流起点与关键帧对齐绝对时刻（与写出端共享同一基准）
    let clip_window = if let Some(clip) = req.clip {
        let scan = scan_keyframe_before(&req.input, clip.start_us, cancel)?;
        if let Some(end_us) = clip.end_us
            && end_us <= scan.align.aligned_us
        {
            return Err(ToolboxError::InvalidInput(
                "截取终点早于对齐后的实际关键帧起点".to_owned(),
            ));
        }
        Some(ClipWindow {
            origin_abs_us: scan.origin_abs_us,
            aligned_abs_us: scan.aligned_abs_us,
            aligned_rel_us: scan.align.aligned_us,
            end_rel_us: clip.end_us,
        })
    } else {
        None
    };
    let clip_start_rel_us = clip_window.as_ref().map_or(0, |c| c.aligned_rel_us);
    let clip_end_rel_us = clip_window.as_ref().and_then(|c| c.end_rel_us);

    // 4. 准备外挂软字幕包
    let mut ext_sub_specs: Vec<PreparedSubtitleSpec> = Vec::new();
    for ext_sub in &req.external_subtitles {
        let parsed = parse_subtitle_file(&ext_sub.path)?;
        let (codec_kind, extradata, packets) = match (req.container, parsed.format) {
            (TargetContainer::Mkv, SubtitleFormat::Ass) => (
                SubtitleCodecKind::Ass,
                parsed.ass_header,
                encode_cues_for_mkv_ass(&parsed.cues, clip_start_rel_us, clip_end_rel_us),
            ),
            (TargetContainer::Mkv, _) => (
                SubtitleCodecKind::SubRip,
                None,
                encode_cues_for_subrip(&parsed.cues, clip_start_rel_us, clip_end_rel_us),
            ),
            (TargetContainer::Mp4 | TargetContainer::Mov, _) => (
                SubtitleCodecKind::MovText,
                None,
                encode_cues_for_mov_text(&parsed.cues, clip_start_rel_us, clip_end_rel_us)?,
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

    let aligned_start_us = clip_window.as_ref().map(|c| c.aligned_rel_us);
    let temp = TempOutput::create_near(&desired_output, req.container.extension())?;
    let plan = RemuxWritePlan {
        req,
        input_size,
        temp_path: temp.path(),
        clip: clip_window,
        ext_subs: &ext_sub_specs,
    };

    let (chapters_written, covers_written, expected_media_streams) = if is_flv_file(&req.input) {
        write_from_flv_input(&plan, cancel, progress)?
    } else {
        write_from_ffmpeg_input(&plan, cancel, progress)?
    };

    if cancel.is_cancelled() {
        return Err(ToolboxError::Cancelled);
    }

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

fn open_ext_audio_lanes(
    req: &RemuxRequest,
    out: &mut OutputContext,
    cancel: &CancelToken,
) -> Result<(Vec<ExtAudioMergeLane>, usize), ToolboxError> {
    let mut lanes = Vec::with_capacity(req.external_audios.len());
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
        lanes.push(ExtAudioMergeLane {
            input: ext_in,
            src_index: snap.index,
            mapped: MappedInputStream {
                out_index,
                kind: StreamKind::Audio,
                src_tb: snap.time_base,
                codec_id: snap.codec_id,
                strip_adts: needs_adts_strip,
                sub_transfer: SubtitleTransfer::DirectCopy,
                last_dts: None,
                seen_keyframe: true,
            },
            out_tb: snap.time_base,
            origin_us: None,
            pending: None,
            eof: false,
        });
    }
    let count = lanes.len();
    Ok((lanes, count))
}

fn write_from_ffmpeg_input(
    plan: &RemuxWritePlan<'_>,
    cancel: &CancelToken,
    progress: ProgressCallback<'_>,
) -> Result<(usize, usize, usize), ToolboxError> {
    let req = plan.req;
    let input_size = plan.input_size;
    let clip_start_rel_us = plan.clip.as_ref().map_or(0, |c| c.aligned_rel_us);
    let clip_end_rel_us = plan.clip.as_ref().and_then(|c| c.end_rel_us);
    let has_clip = plan.clip.is_some();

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
    let chapters = filter_and_shift_chapters(&raw_chapters, clip_start_rel_us, clip_end_rel_us);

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

    if selections.is_empty() && req.external_audios.is_empty() && plan.ext_subs.is_empty() {
        return Err(ToolboxError::InvalidInput(
            "至少需要选择一条视频、音频或字幕轨道".to_owned(),
        ));
    }

    let mut out =
        OutputContext::create(plan.temp_path, req.container.ffmpeg_muxer(), cancel.clone())?;
    if req.preserve_metadata {
        out.set_metadata(&main_in.metadata())?;
    }
    if !chapters.is_empty() {
        out.set_chapters(&chapters)?;
    }

    // 1. 注册主输入选中流（DirectCopy 字幕直接走 add_copied_stream_from，完整保留原 codec_id 与 extradata）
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
                let transfer = match (req.container, snap.codec_id) {
                    (TargetContainer::Mp4 | TargetContainer::Mov, codec_ids::MOV_TEXT) => {
                        SubtitleTransfer::DirectCopy
                    }
                    (
                        TargetContainer::Mp4 | TargetContainer::Mov,
                        codec_ids::ASS | codec_ids::SSA,
                    ) => SubtitleTransfer::AssToMovText,
                    (TargetContainer::Mp4 | TargetContainer::Mov, _) => {
                        SubtitleTransfer::SubripToMovText
                    }
                    (TargetContainer::Mkv, codec_ids::MOV_TEXT) => {
                        SubtitleTransfer::MovTextToSubrip
                    }
                    (TargetContainer::Mkv, _) => SubtitleTransfer::DirectCopy,
                };
                let idx = match transfer {
                    SubtitleTransfer::DirectCopy => out.add_copied_stream_from(
                        &main_in,
                        snap.index,
                        snap.time_base,
                        None,
                        disp,
                        &meta,
                    )?,
                    SubtitleTransfer::SubripToMovText | SubtitleTransfer::AssToMovText => out
                        .add_custom_stream(CustomStreamSpec {
                            codec_type: AVMEDIA_TYPE_SUBTITLE,
                            codec_id: subtitle_codec_id(SubtitleCodecKind::MovText),
                            time_base: MILLIS_TB,
                            extradata: &[],
                            width: None,
                            height: None,
                            sample_rate: None,
                            channels: None,
                            disposition: disp,
                            metadata: &meta,
                        })?,
                    SubtitleTransfer::MovTextToSubrip => {
                        out.add_custom_stream(CustomStreamSpec {
                            codec_type: AVMEDIA_TYPE_SUBTITLE,
                            codec_id: subtitle_codec_id(SubtitleCodecKind::SubRip),
                            time_base: MILLIS_TB,
                            extradata: &[],
                            width: None,
                            height: None,
                            sample_rate: None,
                            channels: None,
                            disposition: disp,
                            metadata: &meta,
                        })?
                    }
                };
                (idx, transfer, false)
            }
            _ => {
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
                seen_keyframe: !has_clip || snap.kind != StreamKind::Video,
            },
        );
    }

    // 2. 注册外挂音轨
    let (mut ext_audio_lanes, ext_audio_count) = open_ext_audio_lanes(req, &mut out, cancel)?;
    expected_media_streams += ext_audio_count;

    // 3. 注册外挂软字幕流
    let mut ext_sub_lanes: Vec<ExtSubMergeLane> = Vec::with_capacity(plan.ext_subs.len());
    for sub in plan.ext_subs {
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
        ext_sub_lanes.push(ExtSubMergeLane {
            out_index: idx,
            out_tb: MILLIS_TB,
            queue: sub.packets.iter().cloned().collect(),
        });
    }

    // 4. 注册封面流
    let mut pending_cover_packets: Vec<(usize, Vec<u8>)> = Vec::new();
    for cover in &main_covers {
        if let Some(stream_idx) = out.add_cover_stream(cover, req.container)? {
            pending_cover_packets.push((stream_idx, cover.bytes.clone()));
        }
    }

    out.write_header(req.container)?;
    for (stream_idx, bytes) in &pending_cover_packets {
        out.write_cover_packet(*stream_idx, bytes)?;
    }

    // 刷新写头后由封装器最终确定的时间基
    for lane in &mut ext_audio_lanes {
        lane.out_tb = out
            .stream_time_base(lane.mapped.out_index)
            .unwrap_or(lane.mapped.src_tb);
    }
    for lane in &mut ext_sub_lanes {
        lane.out_tb = out.stream_time_base(lane.out_index).unwrap_or(MILLIS_TB);
    }

    // 5. 多路按归一化输出 DTS 归并交错写入（主文件 + 所有外挂音轨 + 外挂字幕），交错缓冲恒定 O(1) 内存
    let has_external = !ext_audio_lanes.is_empty() || !ext_sub_lanes.is_empty();
    let apply_shift = has_clip || has_external;
    let mut main_pending: Option<(Packet, usize, i64)> = None;
    let mut main_eof = false;
    let mut packet_counter: u64 = 0;
    let mut mov_text_last_end_us: HashMap<usize, i64> = HashMap::new();

    let mut main_origin_abs: Option<i64> = plan.clip.as_ref().map(|c| c.origin_abs_us);
    let clip_aligned_abs = plan.clip.as_ref().map_or(0, |c| c.aligned_abs_us);
    let clip_end_abs = plan
        .clip
        .as_ref()
        .and_then(|c| c.end_rel_us.map(|e| c.origin_abs_us.saturating_add(e)));

    loop {
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }

        // 预读主输入下一条落入窗口内的包（严格视频关键帧门控）
        if main_pending.is_none() && !main_eof {
            let mut pkt = Packet::new()?;
            loop {
                if !main_in.read_packet(&mut pkt)? {
                    main_eof = true;
                    break;
                }
                let Some(in_idx) = pkt.stream_index() else {
                    continue;
                };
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
                } else if has_clip {
                    clip_aligned_abs
                } else {
                    main_origin_abs.unwrap_or(0)
                };
                let origin_abs = *main_origin_abs.get_or_insert(ts_us);
                if has_clip {
                    if ts_us < clip_aligned_abs {
                        continue;
                    }
                    if let Some(end_abs) = clip_end_abs
                        && ts_us >= end_abs
                    {
                        continue;
                    }
                    // 视频流首包必须为关键帧，避免 Open-GOP 或前导非关键帧花屏
                    if !mapped.seen_keyframe {
                        if pkt.is_keyframe() {
                            mapped.seen_keyframe = true;
                        } else {
                            continue;
                        }
                    }
                }
                let shift_ref = if has_clip {
                    clip_aligned_abs
                } else if has_external {
                    origin_abs
                } else {
                    0
                };
                let out_dts_us = ts_us.saturating_sub(shift_ref).max(0);
                main_pending = Some((pkt, in_idx, out_dts_us));
                break;
            }
        }

        // 在主输入、所有外挂音轨与外挂字幕中选出归一化 DTS 最小的一路写出
        enum Pick {
            Main(i64),
            ExtAudio(usize, i64),
            ExtSub(usize, i64),
        }
        let mut best: Option<Pick> = main_pending.as_ref().map(|(_, _, dts)| Pick::Main(*dts));
        let best_dts = |p: &Option<Pick>| -> i64 {
            match p {
                Some(Pick::Main(t) | Pick::ExtAudio(_, t) | Pick::ExtSub(_, t)) => *t,
                None => i64::MAX,
            }
        };
        for (i, lane) in ext_audio_lanes.iter_mut().enumerate() {
            if let Some(dts) = lane.peek_dts_us(clip_start_rel_us, clip_end_rel_us, has_clip)?
                && dts < best_dts(&best)
            {
                best = Some(Pick::ExtAudio(i, dts));
            }
        }
        for (i, lane) in ext_sub_lanes.iter().enumerate() {
            if let Some(front) = lane.queue.front()
                && front.start_us < best_dts(&best)
            {
                best = Some(Pick::ExtSub(i, front.start_us));
            }
        }

        match best {
            None => break,
            Some(Pick::ExtAudio(i, _)) => {
                ext_audio_lanes[i].write_pending(&mut out, clip_start_rel_us, has_clip)?;
            }
            Some(Pick::ExtSub(i, _)) => {
                if let Some(sp) = ext_sub_lanes[i].queue.pop_front() {
                    write_encoded_subtitle_packet(
                        &mut out,
                        ext_sub_lanes[i].out_index,
                        ext_sub_lanes[i].out_tb,
                        sp.start_us,
                        sp.duration_us,
                        &sp.data,
                    )?;
                }
            }
            Some(Pick::Main(_)) => {
                let (mut pkt, in_idx, _) = main_pending.take().expect("Pick::Main 必有待写包");
                let mapped = main_map.get_mut(&in_idx).expect("已校验流下标存在");
                let out_tb = out
                    .stream_time_base(mapped.out_index)
                    .unwrap_or(mapped.src_tb);
                let shift_us = if has_clip {
                    clip_aligned_abs
                } else if has_external {
                    main_origin_abs.unwrap_or(0)
                } else {
                    0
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
                    shift_us
                };

                match mapped.sub_transfer {
                    SubtitleTransfer::DirectCopy => {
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
                                apply_shift,
                            );
                            out.write_packet(&mut clean)?;
                        } else {
                            retime_packet_in_place(&mut pkt, mapped, out_tb, shift_us, apply_shift);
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
                            rescale_duration(pkt.raw_ref().duration, mapped.src_tb, MICROS_TB)
                                .max(1000);
                        let mut start_us = ts_us.saturating_sub(shift_us).max(0);
                        let last_end = mov_text_last_end_us.entry(mapped.out_index).or_insert(0);
                        if start_us < *last_end {
                            start_us = *last_end;
                        }
                        let end_us = ts_us
                            .saturating_sub(shift_us)
                            .saturating_add(dur_us)
                            .max(start_us.saturating_add(1000));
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
                            rescale_duration(pkt.raw_ref().duration, mapped.src_tb, MICROS_TB)
                                .max(1000);
                        let start_us = ts_us.saturating_sub(shift_us).max(0);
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
    let has_clip = plan.clip.is_some();
    let clip_start_rel_us = plan.clip.as_ref().map_or(0, |c| c.aligned_rel_us);
    let clip_end_rel_us = plan.clip.as_ref().and_then(|c| c.end_rel_us);
    let clip_aligned_abs = plan.clip.as_ref().map_or(0, |c| c.aligned_abs_us);
    let clip_end_abs = plan
        .clip
        .as_ref()
        .and_then(|c| c.end_rel_us.map(|e| c.origin_abs_us.saturating_add(e)));

    let (summary, mut flv_reader) = FlvStreamReader::open(&req.input, cancel.clone())?;
    let mut out =
        OutputContext::create(plan.temp_path, req.container.ffmpeg_muxer(), cancel.clone())?;
    let selections: Vec<TrackSelection> = if req.tracks.is_empty() {
        summary
            .tracks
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

    struct FlvOutState {
        out_index: usize,
        kind: StreamKind,
        last_dts: Option<i64>,
        seen_keyframe: bool,
    }
    let mut map: HashMap<usize, FlvOutState> = HashMap::new();
    let mut expected_streams = 0usize;
    for sel in &selections {
        let Some(track) = summary.tracks.iter().find(|t| t.index == sel.stream_index) else {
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
            width: track.width,
            height: track.height,
            sample_rate: track.sample_rate,
            channels: track.channels,
            disposition: disp,
            metadata: &meta,
        })?;
        map.insert(
            track.index,
            FlvOutState {
                out_index: idx,
                kind: track.kind,
                last_dts: None,
                seen_keyframe: !has_clip || track.kind != StreamKind::Video,
            },
        );
        expected_streams += 1;
    }

    // 外挂音轨（多路归并）
    let (mut ext_audio_lanes, ext_audio_count) = open_ext_audio_lanes(req, &mut out, cancel)?;
    expected_streams += ext_audio_count;

    // 外挂软字幕（多路归并）
    let mut ext_sub_lanes: Vec<ExtSubMergeLane> = Vec::with_capacity(plan.ext_subs.len());
    for sub in plan.ext_subs {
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
        ext_sub_lanes.push(ExtSubMergeLane {
            out_index: idx,
            out_tb: MILLIS_TB,
            queue: sub.packets.iter().cloned().collect(),
        });
        expected_streams += 1;
    }

    out.write_header(req.container)?;
    for lane in &mut ext_audio_lanes {
        lane.out_tb = out
            .stream_time_base(lane.mapped.out_index)
            .unwrap_or(lane.mapped.src_tb);
    }
    for lane in &mut ext_sub_lanes {
        lane.out_tb = out.stream_time_base(lane.out_index).unwrap_or(MILLIS_TB);
    }

    let mut flv_pending: Option<(FlvPacket, i64)> = None;
    let mut flv_eof = false;
    let mut origin_us: Option<i64> = plan.clip.as_ref().map(|c| c.origin_abs_us);
    let mut pkt_count = 0u64;

    loop {
        if cancel.is_cancelled() {
            return Err(ToolboxError::Cancelled);
        }
        if flv_pending.is_none() && !flv_eof {
            while let Some(fp) = flv_reader.next_packet()? {
                let Some(st) = map.get_mut(&fp.track_index) else {
                    continue;
                };
                let base = *origin_us.get_or_insert(fp.pts_us);
                if has_clip {
                    if fp.pts_us < clip_aligned_abs {
                        continue;
                    }
                    if let Some(end_abs) = clip_end_abs
                        && fp.pts_us >= end_abs
                    {
                        continue;
                    }
                    if !st.seen_keyframe {
                        if fp.keyframe {
                            st.seen_keyframe = true;
                        } else {
                            continue;
                        }
                    }
                }
                let shift = if has_clip { clip_aligned_abs } else { base };
                let out_dts_us = (fp.dts_us - shift).max(0);
                flv_pending = Some((fp, out_dts_us));
                break;
            }
            if flv_pending.is_none() {
                flv_eof = true;
            }
        }

        enum Pick {
            Main(i64),
            ExtAudio(usize, i64),
            ExtSub(usize, i64),
        }
        let mut best: Option<Pick> = flv_pending.as_ref().map(|(_, dts)| Pick::Main(*dts));
        let best_dts = |p: &Option<Pick>| -> i64 {
            match p {
                Some(Pick::Main(t) | Pick::ExtAudio(_, t) | Pick::ExtSub(_, t)) => *t,
                None => i64::MAX,
            }
        };
        for (i, lane) in ext_audio_lanes.iter_mut().enumerate() {
            if let Some(dts) = lane.peek_dts_us(clip_start_rel_us, clip_end_rel_us, has_clip)?
                && dts < best_dts(&best)
            {
                best = Some(Pick::ExtAudio(i, dts));
            }
        }
        for (i, lane) in ext_sub_lanes.iter().enumerate() {
            if let Some(front) = lane.queue.front()
                && front.start_us < best_dts(&best)
            {
                best = Some(Pick::ExtSub(i, front.start_us));
            }
        }

        match best {
            None => break,
            Some(Pick::ExtAudio(i, _)) => {
                ext_audio_lanes[i].write_pending(&mut out, clip_start_rel_us, has_clip)?;
            }
            Some(Pick::ExtSub(i, _)) => {
                if let Some(sp) = ext_sub_lanes[i].queue.pop_front() {
                    write_encoded_subtitle_packet(
                        &mut out,
                        ext_sub_lanes[i].out_index,
                        ext_sub_lanes[i].out_tb,
                        sp.start_us,
                        sp.duration_us,
                        &sp.data,
                    )?;
                }
            }
            Some(Pick::Main(_)) => {
                let (fp, _) = flv_pending.take().expect("Pick::Main 必有待写 FLV 包");
                let st = map.get_mut(&fp.track_index).expect("已校验流下标");
                let out_tb = out.stream_time_base(st.out_index).unwrap_or(MILLIS_TB);
                let shift = if has_clip {
                    clip_aligned_abs
                } else {
                    origin_us.unwrap_or(0)
                };
                let mut dts = rescale_ts((fp.dts_us - shift).max(0), MICROS_TB, out_tb);
                let mut pts = rescale_ts((fp.pts_us - shift).max(0), MICROS_TB, out_tb);
                if let Some(prev) = st.last_dts
                    && dts <= prev
                {
                    dts = prev + 1;
                }
                if pts < dts {
                    pts = dts;
                }
                st.last_dts = Some(dts);

                let mut pkt = Packet::from_bytes(&fp.data)?;
                let p = pkt.raw_mut();
                p.stream_index = st.out_index as i32;
                p.pts = pts;
                p.dts = dts;
                p.duration = 0;
                p.flags = if fp.keyframe || st.kind == StreamKind::Audio {
                    AV_PKT_FLAG_KEY
                } else {
                    0
                };
                p.pos = -1;
                out.write_packet(&mut pkt)?;

                pkt_count += 1;
                if pkt_count.is_multiple_of(128) {
                    let pct = fp
                        .byte_pos
                        .saturating_mul(90)
                        .checked_div(summary.file_size)
                        .map_or(50, |v| v.min(90));
                    progress(ProgressUpdate {
                        done: pct,
                        total: 100,
                        stage: "processing",
                    });
                }
            }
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
        if pkt.stream_index() != Some(stream_index) {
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
        let (summary, mut reader) = FlvStreamReader::open(input_path, cancel.clone())?;
        let track = summary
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
                while let Some(fp) = reader.next_packet()? {
                    if fp.track_index != stream_index {
                        continue;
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
                while let Some(fp) = reader.next_packet()? {
                    if fp.track_index != stream_index {
                        continue;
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
                seen_keyframe: true,
            };
            let mut pkt = Packet::new()?;
            let mut count = 0u64;
            while input.read_packet(&mut pkt)? {
                if pkt.stream_index() != Some(stream_index) {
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
                if pkt.stream_index() != Some(stream_index) {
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
                if pkt.stream_index() != Some(stream_index) {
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
                if pkt.stream_index() != Some(stream_index) {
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

    for (idx, path) in req.inputs.iter().enumerate() {
        let _ = validate_regular_input(path)?;
        if is_flv_file(path) {
            return Err(ToolboxError::UnsupportedFormat {
                path: path.clone(),
                reason: format!(
                    "第 {} 个分段为 FLV 容器，暂不支持直接拼接，请先无损转封装为 MP4/MKV 后再拼接",
                    idx + 1
                ),
            });
        }
    }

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

    let mut warnings = Vec::new();
    if probes
        .iter()
        .any(|p| p.tracks.iter().any(|t| t.kind == StreamKind::Subtitle))
    {
        warnings.push(
            "无损拼接仅保留音视频轨道，源分段中的内封字幕未并入拼接成品（可在拼接后用「混流字幕」补充）"
                .to_owned(),
        );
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
            if a.kind == StreamKind::Video {
                if a.width != b.width || a.height != b.height {
                    return Err(ToolboxError::ConcatMismatch {
                        segment_index: seg_idx + 1,
                        detail: format!(
                            "视频分辨率不一致（{:?}×{:?} 与 {:?}×{:?}）",
                            a.width, a.height, b.width, b.height
                        ),
                    });
                }
                if a.pixel_format != b.pixel_format {
                    return Err(ToolboxError::ConcatMismatch {
                        segment_index: seg_idx + 1,
                        detail: format!(
                            "视频像素格式不一致（{:?} 与 {:?}）",
                            a.pixel_format, b.pixel_format
                        ),
                    });
                }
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
    let mut first_extradatas: Vec<Vec<u8>> = Vec::with_capacity(first_snaps.len());
    let mut strip_adts_flags: Vec<bool> = Vec::with_capacity(first_snaps.len());
    for snap in &first_snaps {
        let meta = build_stream_metadata(&snap.metadata, None, None, req.container);
        let needs_adts_strip = snap.codec_id == codec_ids::AAC
            && req.container.is_isobmff()
            && snap.extradata.is_empty();
        let override_extra = if needs_adts_strip {
            probe_adts_asc_from_file(&req.inputs[0], snap.index, cancel)?
        } else {
            None
        };
        let idx = out.add_copied_stream_from(
            &first_in,
            snap.index,
            snap.time_base,
            override_extra.as_deref(),
            snap.disposition,
            &meta,
        )?;
        out_indices.push(idx);
        first_extradatas.push(snap.extradata.clone());
        strip_adts_flags.push(needs_adts_strip);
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
        if seg_snaps.len() != out_indices.len() {
            return Err(ToolboxError::ConcatMismatch {
                segment_index: seg_idx + 1,
                detail: format!(
                    "分段打开时流数量变化（期望 {} 条，实际 {} 条）",
                    out_indices.len(),
                    seg_snaps.len()
                ),
            });
        }
        // 核对非空 extradata 一致性，防止不同 SPS/PPS 或 ASC 拼接出不可解码成品
        for (pos, snap) in seg_snaps.iter().enumerate() {
            if let Some(base_extra) = first_extradatas.get(pos)
                && !base_extra.is_empty()
                && !snap.extradata.is_empty()
                && base_extra != &snap.extradata
            {
                return Err(ToolboxError::ConcatMismatch {
                    segment_index: seg_idx + 1,
                    detail: format!(
                        "轨道 #{} 的解码配置参数（extradata）与首段不一致，无法无损拼接",
                        pos + 1
                    ),
                });
            }
        }
        let mut seg_stream_to_pos: HashMap<usize, (usize, AVRational)> = HashMap::new();
        for (pos, snap) in seg_snaps.iter().enumerate() {
            seg_stream_to_pos.insert(snap.index, (pos, snap.time_base));
        }

        let mut pkt = Packet::new()?;
        let mut seg_origin_us: Option<i64> = None;
        let mut seg_max_end_us: i64 = 0;

        while seg_in.read_packet(&mut pkt)? {
            let Some(in_idx) = pkt.stream_index() else {
                continue;
            };
            let Some(&(pos, src_tb)) = seg_stream_to_pos.get(&in_idx) else {
                continue;
            };
            let (Some(&out_idx), Some(&out_tb), Some(last_dts_slot)) = (
                out_indices.get(pos),
                out_tbs.get(pos),
                last_dts_per_out.get_mut(pos),
            ) else {
                continue;
            };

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
            if let Some(prev) = *last_dts_slot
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
            *last_dts_slot = Some(dts);

            let dur_out = if raw_dur > 0 {
                rescale_duration(raw_dur, src_tb, out_tb)
            } else {
                0
            };
            let strip_adts = strip_adts_flags.get(pos).copied().unwrap_or(false);
            if strip_adts && let Some((raw, _)) = strip_adts_header(pkt.data()) {
                let mut clean = Packet::from_bytes(raw)?;
                let flags = pkt.raw_ref().flags;
                let p = clean.raw_mut();
                p.stream_index = out_idx as i32;
                p.pts = pts;
                p.dts = dts;
                p.duration = dur_out;
                p.flags = flags;
                p.pos = -1;
                out.write_packet(&mut clean)?;
            } else {
                let p = pkt.raw_mut();
                p.stream_index = out_idx as i32;
                p.pts = pts;
                p.dts = dts;
                p.duration = dur_out;
                p.pos = -1;
                out.write_packet(&mut pkt)?;
            }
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
        warnings,
    })
}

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
