//! 有损转码执行器：
//! - 限制目标文件大小码率预算器（严格计入保留音轨数、时长与 MP4 封装开销，超限硬拒收）；
//! - 实时读取 FFmpeg `-progress pipe:1` 进度并支持随时取消杀进程；
//! - 硬件编码器启动失败自动回退同格式软件编码器；
//! - 磁盘余量预检 + 同目录临时文件 + 终验可读性与大小上限 + 永不覆盖原文件的原子落盘。

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use solen_toolbox::safety::{
    TempOutput, default_output_path, resolve_output_path, validate_output_parent,
    validate_regular_input,
};
use solen_toolbox::{CancelToken, ConflictPolicy, MediaProbe, StreamKind, probe_media};

use super::component::sha256_file;
use super::probe::hidden_command;
use super::{
    EncoderChoice, FfmpegCapabilities, HwAccelKind, TargetVideoCodec, TranscodeConfig,
    TranscodeError, TranscodePreset,
};

/// 限大小模式下的精确码率分配方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSizeBudget {
    pub target_bytes: u64,
    pub duration_secs_ms: u64,
    pub audio_track_count: usize,
    pub audio_bitrate_per_track_bps: u64,
    pub video_bitrate_bps: u64,
    pub container_overhead_bytes: u64,
}

/// 最低可用视频码率（32 kbps），低于此值认为目标体积物理上无法满足。
const MIN_VIDEO_BITRATE_BPS: u64 = 32_000;
/// MP4 封装索引（moov/stbl/ftyp）与码率波动保守开销下限（64 KiB）。
const MIN_CONTAINER_OVERHEAD_BYTES: u64 = 64 * 1024;

/// 计算「限制目标文件大小」模式的码率预算：
/// - 严格计入全部保留音轨总码率与容器封装开销；
/// - 预留 6% 编码器码率波动余量；
/// - 音频单轨码率按 `128k -> 96k -> 64k -> 48k` 阶梯自适配，确保视频仍有足够码率；
/// - 若目标体积连最低音轨 + 容器开销 + 最低可用视频码率都无法容纳，直接返回 [`TranscodeError::TargetSizeImpossible`]。
pub fn compute_target_size_budget(
    max_bytes: u64,
    duration_us: i64,
    audio_track_count: usize,
) -> Result<TargetSizeBudget, TranscodeError> {
    if duration_us <= 0 {
        return Err(TranscodeError::InvalidInput(
            "无法识别原视频有效时长，不能计算限制目标文件大小预算".to_owned(),
        ));
    }
    let duration_secs = (duration_us as f64) / 1_000_000.0;
    let duration_secs_ms = u64::try_from(duration_us / 1000).unwrap_or(1).max(1);
    let container_overhead_bytes =
        MIN_CONTAINER_OVERHEAD_BYTES.max((max_bytes as f64 * 0.03).ceil() as u64);
    // 预留 6% 编码器瞬时码率上冲余量
    let safe_total_bytes = ((max_bytes as f64) * 0.94).floor() as u64;
    let payload_bytes = safe_total_bytes.saturating_sub(container_overhead_bytes);

    let min_audio_per_track: u64 = if audio_track_count == 0 { 0 } else { 48_000 };
    let min_audio_bytes = ((min_audio_per_track as f64 * audio_track_count as f64 * duration_secs)
        / 8.0)
        .ceil() as u64;
    let min_video_bytes = ((MIN_VIDEO_BITRATE_BPS as f64 * duration_secs) / 8.0).ceil() as u64;
    let min_required_bytes = ((min_audio_bytes
        .saturating_add(min_video_bytes)
        .saturating_add(container_overhead_bytes) as f64)
        / 0.94)
        .ceil() as u64;

    if payload_bytes < min_audio_bytes.saturating_add(min_video_bytes) {
        return Err(TranscodeError::TargetSizeImpossible {
            target_bytes: max_bytes,
            min_required_bytes,
        });
    }

    let total_bps = ((payload_bytes as f64 * 8.0) / duration_secs).floor() as u64;
    let audio_bitrate_per_track_bps = if audio_track_count == 0 {
        0
    } else {
        let mut chosen = 48_000u64;
        for cand in [128_000u64, 96_000, 64_000, 48_000] {
            let total_audio = cand.saturating_mul(audio_track_count as u64);
            // 音频总码率不超过总预算 35% 且剩余视频码率不低于最低下限
            if total_audio <= (total_bps * 35) / 100
                && total_bps.saturating_sub(total_audio) >= MIN_VIDEO_BITRATE_BPS
            {
                chosen = cand;
                break;
            }
        }
        chosen
    };
    let total_audio_bps = audio_bitrate_per_track_bps.saturating_mul(audio_track_count as u64);
    let video_bitrate_bps = total_bps.saturating_sub(total_audio_bps);
    if video_bitrate_bps < MIN_VIDEO_BITRATE_BPS {
        return Err(TranscodeError::TargetSizeImpossible {
            target_bytes: max_bytes,
            min_required_bytes,
        });
    }

    Ok(TargetSizeBudget {
        target_bytes: max_bytes,
        duration_secs_ms,
        audio_track_count,
        audio_bitrate_per_track_bps,
        video_bitrate_bps,
        container_overhead_bytes,
    })
}

/// 单次转码成功后的终验结果。
#[derive(Debug, Clone)]
pub struct TranscodeOutcome {
    pub final_path: PathBuf,
    pub output_bytes: u64,
    pub encoder_used: String,
    pub hw_accel: HwAccelKind,
    pub source_sha256: String,
}

/// 转码进度回调事件。
#[derive(Debug, Clone)]
pub struct TranscodeProgress {
    pub permille: u16,
    pub stage: &'static str,
    pub encoder_used: Option<String>,
    pub hw_accel: Option<HwAccelKind>,
}

/// 单次转码作业的输入参数集合。
pub struct RunTranscodeParams<'a> {
    pub ffmpeg: &'a FfmpegCapabilities,
    pub config: &'a TranscodeConfig,
    pub source_path: &'a Path,
    pub expected_source_sha256: Option<&'a str>,
    pub preset: &'a TranscodePreset,
    pub output_dir: Option<&'a Path>,
    pub output_name: Option<&'a str>,
    pub conflict: ConflictPolicy,
    pub prefer_hw_accel: bool,
    pub cancel: &'a CancelToken,
}

/// 执行单条有损转码作业（在阻塞线程池运行）。
pub fn run_transcode(
    params: &RunTranscodeParams<'_>,
    mut on_progress: impl FnMut(TranscodeProgress),
) -> Result<TranscodeOutcome, TranscodeError> {
    params.preset.validate()?;
    if params.cancel.is_cancelled() {
        return Err(TranscodeError::Cancelled);
    }

    on_progress(TranscodeProgress {
        permille: 0,
        stage: "probing",
        encoder_used: None,
        hw_accel: None,
    });

    // 1. 核验原件存在、为常规文件，并计算/核对 SHA-256（保障原件绝对不可变与重试一致性）
    let source_bytes = validate_regular_input(params.source_path)?;
    let source_sha = sha256_file(params.source_path)?;
    if let Some(expected) = params.expected_source_sha256
        && !expected.is_empty()
        && expected != source_sha
    {
        return Err(TranscodeError::SourceModified {
            path: params.source_path.to_path_buf(),
        });
    }

    let probe = probe_media(params.source_path)?;
    let duration_us = probe.duration_us.unwrap_or(0);
    let video_count = probe
        .tracks
        .iter()
        .filter(|t| t.kind == StreamKind::Video && !t.is_attached_pic)
        .count();
    let audio_tracks: Vec<&solen_toolbox::TrackInfo> = probe
        .tracks
        .iter()
        .filter(|t| t.kind == StreamKind::Audio)
        .collect();

    match params.preset {
        TranscodePreset::ExportMp3 {
            audio_stream_index, ..
        } => {
            if audio_tracks.is_empty() {
                return Err(TranscodeError::InvalidInput(
                    "原文件不含音轨，无法导出 MP3".to_owned(),
                ));
            }
            if let Some(idx) = audio_stream_index
                && !audio_tracks.iter().any(|t| t.index == *idx)
            {
                return Err(TranscodeError::InvalidInput(format!(
                    "原文件不存在指定音轨下标 {idx}"
                )));
            }
        }
        _ => {
            if video_count == 0 {
                return Err(TranscodeError::InvalidInput(
                    "原文件不含视频轨，无法执行视频转码预设".to_owned(),
                ));
            }
        }
    }

    // 2. 解析目标输出路径（绝不覆盖原文件、尊重冲突策略）并预检磁盘可用空间
    let desired = compute_desired_output(
        params.source_path,
        params.preset,
        params.output_dir,
        params.output_name,
    )?;
    let target_path = resolve_output_path(
        &desired,
        &[params.source_path.to_path_buf()],
        params.conflict,
    )?;
    let parent = validate_output_parent(&target_path)?;
    let estimated_bytes = match params.preset {
        TranscodePreset::TargetSize { max_bytes, .. } => *max_bytes,
        TranscodePreset::ExportMp3 { bitrate_kbps, .. } => {
            let secs = (duration_us.max(1_000_000) as f64) / 1_000_000.0;
            ((f64::from(*bitrate_kbps) * 1000.0 * secs) / 8.0).ceil() as u64 + 64 * 1024
        }
        _ => source_bytes.max(1024 * 1024),
    };
    let required_free = params
        .config
        .min_free_bytes
        .max(estimated_bytes.saturating_mul(2));
    let available = fs4::available_space(parent).map_err(|cause| TranscodeError::Io {
        action: "检查目标磁盘可用空间",
        path: parent.to_path_buf(),
        cause,
    })?;
    if available < required_free {
        return Err(TranscodeError::InsufficientDiskSpace {
            available_bytes: available,
            required_bytes: required_free,
        });
    }

    // 3. 选择编码器候选列表（首选硬件加速 + 软编回退）
    let encoder_candidates = pick_encoders(params.ffmpeg, params.preset, params.prefer_hw_accel)?;
    let aac_encoder = params
        .ffmpeg
        .aac_encoders
        .first()
        .cloned()
        .unwrap_or_else(|| "aac".to_owned());

    // 4. 若为限制目标文件大小，前置计算精确码率预算（物理上不可行直接拒收）
    let mut target_budget = match params.preset {
        TranscodePreset::TargetSize { max_bytes, .. } => Some(compute_target_size_budget(
            *max_bytes,
            duration_us,
            audio_tracks.len(),
        )?),
        _ => None,
    };

    let ext = params.preset.default_extension();
    let mut chosen_encoder = encoder_candidates[0].clone();
    let mut attempt_idx = 0usize;
    let mut size_retries = 0u8;

    let final_temp = loop {
        if params.cancel.is_cancelled() {
            return Err(TranscodeError::Cancelled);
        }
        let temp = TempOutput::create_near(&target_path, ext)?;
        on_progress(TranscodeProgress {
            permille: 10,
            stage: "encoding",
            encoder_used: Some(chosen_encoder.name.clone()),
            hw_accel: Some(chosen_encoder.accel),
        });

        let args = build_ffmpeg_args(
            params.source_path,
            temp.path(),
            &probe,
            params.preset,
            &chosen_encoder,
            &aac_encoder,
            target_budget,
        );
        let run_res = exec_ffmpeg_with_progress(
            &params.ffmpeg.path,
            &args,
            duration_us,
            params.cancel,
            |permille| {
                on_progress(TranscodeProgress {
                    permille,
                    stage: "encoding",
                    encoder_used: Some(chosen_encoder.name.clone()),
                    hw_accel: Some(chosen_encoder.accel),
                });
            },
        );

        match run_res {
            Err(TranscodeError::Cancelled) => return Err(TranscodeError::Cancelled),
            Err(err) => {
                // 若硬件编码器不可用（如主机无对应显卡驱动），自动回退下一候选（软件编码器）
                if chosen_encoder.accel.is_hardware() && attempt_idx + 1 < encoder_candidates.len()
                {
                    attempt_idx += 1;
                    chosen_encoder = encoder_candidates[attempt_idx].clone();
                    continue;
                }
                return Err(err);
            }
            Ok(()) => {}
        }

        // 5. 限大小硬门禁：核对实际体积 <= 目标上限，超限最多自动缩码率重试 1 轮，仍超限严禁标为成功
        let actual_bytes = fs::metadata(temp.path())
            .map_err(|cause| TranscodeError::Io {
                action: "核对转码输出大小",
                path: temp.path().to_path_buf(),
                cause,
            })?
            .len();
        if let Some(budget) = target_budget
            && actual_bytes > budget.target_bytes
        {
            if size_retries == 0 {
                // 按实际超标比例压低视频码率再试一次，留 10% 额外收敛裕量
                let ratio = (budget.target_bytes as f64 * 0.88) / (actual_bytes as f64);
                let shrunk = ((budget.video_bitrate_bps as f64) * ratio).floor() as u64;
                if shrunk >= MIN_VIDEO_BITRATE_BPS {
                    size_retries += 1;
                    target_budget = Some(TargetSizeBudget {
                        video_bitrate_bps: shrunk,
                        ..budget
                    });
                    continue;
                }
            }
            // Drop temp 自动删除超限临时文件，严禁标为成功
            return Err(TranscodeError::TargetSizeExceeded {
                target_bytes: budget.target_bytes,
                actual_bytes,
            });
        }

        break temp;
    };

    on_progress(TranscodeProgress {
        permille: 980,
        stage: "verifying",
        encoder_used: Some(chosen_encoder.name.clone()),
        hw_accel: Some(chosen_encoder.accel),
    });

    // 6. 终验：回读确认成品可正常解复用且包含预期轨道
    let verified = probe_media(final_temp.path())?;
    let expected_stream_ok = match params.preset {
        TranscodePreset::ExportMp3 { .. } => {
            verified.tracks.iter().any(|t| t.kind == StreamKind::Audio)
        }
        _ => verified
            .tracks
            .iter()
            .any(|t| t.kind == StreamKind::Video && !t.is_attached_pic),
    };
    if !expected_stream_ok {
        return Err(TranscodeError::EncoderFailed(
            "转码输出缺少预期的媒体轨道，已中止发布".to_owned(),
        ));
    }

    let output_bytes = fs::metadata(final_temp.path())
        .map_err(|cause| TranscodeError::Io {
            action: "读取最终成品大小",
            path: final_temp.path().to_path_buf(),
            cause,
        })?
        .len();
    let final_path = final_temp.publish(
        &target_path,
        &[params.source_path.to_path_buf()],
        params.conflict,
    )?;

    on_progress(TranscodeProgress {
        permille: 1000,
        stage: "done",
        encoder_used: Some(chosen_encoder.name.clone()),
        hw_accel: Some(chosen_encoder.accel),
    });

    Ok(TranscodeOutcome {
        final_path,
        output_bytes,
        encoder_used: chosen_encoder.name,
        hw_accel: chosen_encoder.accel,
        source_sha256: source_sha,
    })
}

fn compute_desired_output(
    source_path: &Path,
    preset: &TranscodePreset,
    output_dir: Option<&Path>,
    output_name: Option<&str>,
) -> Result<PathBuf, TranscodeError> {
    let ext = preset.default_extension();
    if let Some(name) = output_name.map(str::trim).filter(|n| !n.is_empty()) {
        if name.contains(['/', '\\']) {
            return Err(TranscodeError::InvalidInput(
                "输出文件名不得包含路径分隔符".to_owned(),
            ));
        }
        let dir = output_dir
            .or_else(|| source_path.parent())
            .ok_or_else(|| TranscodeError::InvalidInput("无法确定输出目录".to_owned()))?;
        return Ok(dir.join(name));
    }
    let default_path = default_output_path(source_path, preset.default_suffix(), ext)?;
    match output_dir {
        Some(dir) => {
            let file_name = default_path
                .file_name()
                .ok_or_else(|| TranscodeError::InvalidInput("无法生成输出文件名".to_owned()))?;
            Ok(dir.join(file_name))
        }
        None => Ok(default_path),
    }
}

fn pick_encoders(
    caps: &FfmpegCapabilities,
    preset: &TranscodePreset,
    prefer_hw: bool,
) -> Result<Vec<EncoderChoice>, TranscodeError> {
    match preset {
        TranscodePreset::ExportMp3 { .. } => {
            let Some(mp3) = caps.mp3_encoders.first() else {
                return Err(TranscodeError::EncoderFailed(
                    "当前 FFmpeg 未编译 MP3 编码器（libmp3lame）".to_owned(),
                ));
            };
            Ok(vec![EncoderChoice {
                name: mp3.clone(),
                accel: HwAccelKind::Software,
            }])
        }
        TranscodePreset::CompatibleMp4
        | TranscodePreset::TargetSize {
            codec: TargetVideoCodec::H264,
            ..
        } => {
            let list = order_candidates(&caps.h264_encoders, prefer_hw);
            if list.is_empty() {
                return Err(TranscodeError::EncoderFailed(
                    "当前 FFmpeg 缺少可用的 H.264 编码器".to_owned(),
                ));
            }
            Ok(list)
        }
        TranscodePreset::CompactHevc
        | TranscodePreset::TargetSize {
            codec: TargetVideoCodec::Hevc,
            ..
        } => {
            let list = order_candidates(&caps.hevc_encoders, prefer_hw);
            if list.is_empty() {
                return Err(TranscodeError::EncoderFailed(
                    "当前 FFmpeg 缺少可用的 HEVC 编码器".to_owned(),
                ));
            }
            Ok(list)
        }
    }
}

fn order_candidates(list: &[EncoderChoice], prefer_hw: bool) -> Vec<EncoderChoice> {
    if prefer_hw {
        list.to_vec()
    } else {
        let mut sw: Vec<EncoderChoice> = list
            .iter()
            .filter(|e| !e.accel.is_hardware())
            .cloned()
            .collect();
        let hw: Vec<EncoderChoice> = list
            .iter()
            .filter(|e| e.accel.is_hardware())
            .cloned()
            .collect();
        sw.extend(hw);
        sw
    }
}

fn build_ffmpeg_args(
    source_path: &Path,
    temp_output: &Path,
    probe: &MediaProbe,
    preset: &TranscodePreset,
    encoder: &EncoderChoice,
    aac_encoder: &str,
    budget: Option<TargetSizeBudget>,
) -> Vec<String> {
    let mut args = vec![
        "-nostdin".to_owned(),
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-progress".to_owned(),
        "pipe:1".to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        source_path.to_string_lossy().into_owned(),
    ];

    match preset {
        TranscodePreset::ExportMp3 {
            bitrate_kbps,
            audio_stream_index,
        } => {
            args.push("-vn".to_owned());
            args.push("-map".to_owned());
            if let Some(idx) = audio_stream_index {
                args.push(format!("0:{idx}"));
            } else {
                args.push("0:a:0".to_owned());
            }
            args.extend([
                "-map_metadata".to_owned(),
                "0".to_owned(),
                "-c:a".to_owned(),
                encoder.name.clone(),
                "-b:a".to_owned(),
                format!("{bitrate_kbps}k"),
                "-f".to_owned(),
                "mp3".to_owned(),
            ]);
        }
        TranscodePreset::CompatibleMp4 => {
            push_video_audio_maps(&mut args, probe);
            args.extend([
                "-c:v".to_owned(),
                encoder.name.clone(),
                "-pix_fmt".to_owned(),
                "yuv420p".to_owned(),
            ]);
            push_quality_flags(&mut args, encoder, false);
            args.extend([
                "-c:a".to_owned(),
                aac_encoder.to_owned(),
                "-b:a".to_owned(),
                "192k".to_owned(),
                "-movflags".to_owned(),
                "+faststart".to_owned(),
                "-f".to_owned(),
                "mp4".to_owned(),
            ]);
        }
        TranscodePreset::CompactHevc => {
            push_video_audio_maps(&mut args, probe);
            args.extend([
                "-c:v".to_owned(),
                encoder.name.clone(),
                "-pix_fmt".to_owned(),
                "yuv420p".to_owned(),
                "-tag:v".to_owned(),
                "hvc1".to_owned(),
            ]);
            push_quality_flags(&mut args, encoder, true);
            args.extend([
                "-c:a".to_owned(),
                aac_encoder.to_owned(),
                "-b:a".to_owned(),
                "128k".to_owned(),
                "-movflags".to_owned(),
                "+faststart".to_owned(),
                "-f".to_owned(),
                "mp4".to_owned(),
            ]);
        }
        TranscodePreset::TargetSize { codec, .. } => {
            let budget = budget.expect("TargetSize 必已计算码率预算");
            push_video_audio_maps(&mut args, probe);
            args.extend([
                "-c:v".to_owned(),
                encoder.name.clone(),
                "-pix_fmt".to_owned(),
                "yuv420p".to_owned(),
            ]);
            if *codec == TargetVideoCodec::Hevc {
                args.extend(["-tag:v".to_owned(), "hvc1".to_owned()]);
            }
            let vb = budget.video_bitrate_bps;
            let maxrate = (vb as f64 * 1.15).round() as u64;
            let bufsize = (vb as f64 * 1.5).round() as u64;
            args.extend([
                "-b:v".to_owned(),
                vb.to_string(),
                "-maxrate".to_owned(),
                maxrate.to_string(),
                "-bufsize".to_owned(),
                bufsize.to_string(),
            ]);
            if budget.audio_track_count > 0 {
                args.extend([
                    "-c:a".to_owned(),
                    aac_encoder.to_owned(),
                    "-b:a".to_owned(),
                    budget.audio_bitrate_per_track_bps.to_string(),
                ]);
            }
            args.extend([
                "-movflags".to_owned(),
                "+faststart".to_owned(),
                "-f".to_owned(),
                "mp4".to_owned(),
            ]);
        }
    }

    args.push(temp_output.to_string_lossy().into_owned());
    args
}

fn push_video_audio_maps(args: &mut Vec<String>, probe: &MediaProbe) {
    // 映射首条正片视频轨与全部音轨（保留多音轨及其语言、默认轨标记），外加兼容文本软字幕
    args.extend(["-map".to_owned(), "0:v:0".to_owned()]);
    if probe.tracks.iter().any(|t| t.kind == StreamKind::Audio) {
        args.extend(["-map".to_owned(), "0:a".to_owned()]);
    }
    let text_subs: Vec<usize> = probe
        .tracks
        .iter()
        .filter(|t| {
            t.kind == StreamKind::Subtitle
                && matches!(
                    t.codec.to_ascii_lowercase().as_str(),
                    "subrip" | "srt" | "webvtt" | "mov_text" | "ass" | "ssa" | "text"
                )
        })
        .map(|t| t.index)
        .collect();
    for idx in &text_subs {
        args.extend(["-map".to_owned(), format!("0:{idx}")]);
    }
    if !text_subs.is_empty() {
        args.extend(["-c:s".to_owned(), "mov_text".to_owned()]);
    }
    args.extend([
        "-map_metadata".to_owned(),
        "0".to_owned(),
        "-map_chapters".to_owned(),
        "0".to_owned(),
    ]);
}

fn push_quality_flags(args: &mut Vec<String>, encoder: &EncoderChoice, is_hevc: bool) {
    match encoder.accel {
        HwAccelKind::VideoToolbox => {
            args.extend([
                "-q:v".to_owned(),
                if is_hevc { "58" } else { "65" }.to_owned(),
            ]);
        }
        HwAccelKind::Nvenc => {
            args.extend([
                "-preset".to_owned(),
                "p5".to_owned(),
                "-cq".to_owned(),
                if is_hevc { "26" } else { "22" }.to_owned(),
            ]);
        }
        HwAccelKind::Qsv => {
            args.extend([
                "-global_quality".to_owned(),
                if is_hevc { "26" } else { "22" }.to_owned(),
            ]);
        }
        HwAccelKind::Amf => {
            args.extend([
                "-quality".to_owned(),
                "balanced".to_owned(),
                "-rc".to_owned(),
                "cqp".to_owned(),
            ]);
        }
        HwAccelKind::Vaapi => {
            args.extend([
                "-qp".to_owned(),
                if is_hevc { "26" } else { "22" }.to_owned(),
            ]);
        }
        HwAccelKind::Software => {
            if encoder.name == "libx264" || encoder.name == "libx265" {
                args.extend([
                    "-preset".to_owned(),
                    "medium".to_owned(),
                    "-crf".to_owned(),
                    if is_hevc { "26" } else { "21" }.to_owned(),
                ]);
            }
        }
    }
}

fn exec_ffmpeg_with_progress(
    ffmpeg_path: &Path,
    args: &[String],
    duration_us: i64,
    cancel: &CancelToken,
    mut on_permille: impl FnMut(u16),
) -> Result<(), TranscodeError> {
    let mut child = hidden_command(ffmpeg_path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|cause| TranscodeError::Io {
            action: "启动 FFmpeg 进程",
            path: ffmpeg_path.to_path_buf(),
            cause,
        })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| TranscodeError::EncoderFailed("无法读取 FFmpeg 进度输出".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| TranscodeError::EncoderFailed("无法读取 FFmpeg 错误输出".to_owned()))?;

    let (tx, rx) = mpsc::channel::<u16>();
    let progress_thread = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(us) = parse_progress_out_time_us(&line)
                && duration_us > 0
            {
                let ratio = ((us.max(0) as f64) / (duration_us as f64)).clamp(0.0, 0.97);
                let permille = (ratio * 1000.0).round() as u16;
                let _ = tx.send(permille.clamp(10, 970));
            }
        }
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = std::io::Read::read_to_string(&mut reader, &mut buf);
        buf
    });

    let mut last_permille = 0u16;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    let status = loop {
        while let Ok(p) = rx.try_recv() {
            if p > last_permille && last_emit.elapsed() >= Duration::from_millis(120) {
                last_permille = p;
                last_emit = Instant::now();
                on_permille(p);
            }
        }
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = progress_thread.join();
            let _ = stderr_thread.join();
            return Err(TranscodeError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(cause) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(TranscodeError::Io {
                    action: "等待 FFmpeg 退出",
                    path: ffmpeg_path.to_path_buf(),
                    cause,
                });
            }
        }
    };

    let _ = progress_thread.join();
    let stderr_text = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        let brief = stderr_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("编码器异常退出")
            .trim();
        return Err(TranscodeError::EncoderFailed(format!(
            "退出码 {status}：{brief}"
        )));
    }
    Ok(())
}

fn parse_progress_out_time_us(line: &str) -> Option<i64> {
    if let Some(val) = line.strip_prefix("out_time_us=") {
        return val.trim().parse::<i64>().ok();
    }
    if let Some(val) = line.strip_prefix("out_time_ms=") {
        // FFmpeg -progress 历史字段 out_time_ms 实际单位也是微秒
        return val.trim().parse::<i64>().ok();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_size_budget_accounts_for_multiple_audio_tracks_and_container_overhead() {
        // 12 秒双音轨视频，目标上限 1 MiB
        let budget = compute_target_size_budget(1024 * 1024, 12_000_000, 2).unwrap();
        assert_eq!(budget.audio_track_count, 2);
        assert!(budget.container_overhead_bytes >= MIN_CONTAINER_OVERHEAD_BYTES);
        let projected_bytes =
            ((budget.video_bitrate_bps + budget.audio_bitrate_per_track_bps * 2) as f64 * 12.0
                / 8.0) as u64
                + budget.container_overhead_bytes;
        assert!(
            projected_bytes <= budget.target_bytes,
            "预算总字节 {projected_bytes} 不得超过目标 {}",
            budget.target_bytes
        );

        // 120 秒双音轨视频却要求压到 200 KiB：物理上不可行，必须前置拒收
        let err = compute_target_size_budget(200 * 1024, 120_000_000, 2).unwrap_err();
        assert!(matches!(err, TranscodeError::TargetSizeImpossible { .. }));
    }
}
