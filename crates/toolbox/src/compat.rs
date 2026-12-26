//! 容器与编码兼容性预检引擎：
//! 在启动无损转封装 / 混流前完整核查每一条源轨道与外挂轨道，提前给出清晰的兼容性提示或拒绝不兼容组合，
//! 严禁在写到一半时静默丢弃轨道！

use crate::error::ToolboxError;
use crate::ffi::codec_ids;
use crate::probe::probe_media;
use crate::subtitles::{SubtitleFormat, parse_subtitle_file};
use crate::types::{
    CompatIssue, CompatLevel, CompatibilityReport, MediaProbe, RemuxRequest, StreamKind,
    SubtitleCompatPolicy, TargetContainer,
};

/// 判断视频编码是否可直接无损封装进目标容器。
pub fn video_codec_supported(codec_id: u32, container: TargetContainer) -> bool {
    match container {
        TargetContainer::Mkv => matches!(
            codec_id,
            codec_ids::H264
                | codec_ids::HEVC
                | codec_ids::VP9
                | codec_ids::AV1
                | codec_ids::MPEG4
                | codec_ids::MJPEG
                | codec_ids::PNG
        ),
        TargetContainer::Mp4 => matches!(
            codec_id,
            codec_ids::H264 | codec_ids::HEVC | codec_ids::VP9 | codec_ids::AV1 | codec_ids::MPEG4
        ),
        TargetContainer::Mov => matches!(
            codec_id,
            codec_ids::H264 | codec_ids::HEVC | codec_ids::MPEG4 | codec_ids::MJPEG
        ),
    }
}

/// 判断音频编码是否可直接无损封装进目标容器。
pub fn audio_codec_supported(codec_id: u32, container: TargetContainer) -> bool {
    match container {
        TargetContainer::Mkv => matches!(
            codec_id,
            codec_ids::AAC
                | codec_ids::MP3
                | codec_ids::AC3
                | codec_ids::EAC3
                | codec_ids::OPUS
                | codec_ids::FLAC
                | codec_ids::VORBIS
                | codec_ids::ALAC
        ),
        TargetContainer::Mp4 => matches!(
            codec_id,
            codec_ids::AAC
                | codec_ids::MP3
                | codec_ids::AC3
                | codec_ids::EAC3
                | codec_ids::OPUS
                | codec_ids::FLAC
                | codec_ids::ALAC
        ),
        TargetContainer::Mov => matches!(
            codec_id,
            codec_ids::AAC | codec_ids::MP3 | codec_ids::AC3 | codec_ids::EAC3 | codec_ids::ALAC
        ),
    }
}

/// 判断字幕编码是否为可无损转换的文本软字幕。
pub fn is_text_subtitle_codec(codec_id: u32) -> bool {
    matches!(
        codec_id,
        codec_ids::SUBRIP
            | codec_ids::ASS
            | codec_ids::SSA
            | codec_ids::MOV_TEXT
            | codec_ids::WEBVTT
    )
}

/// 对 `RemuxRequest` 执行完整离线兼容性预检（含源轨道、外挂音轨与外挂字幕）。
pub fn check_remux_compatibility(
    probe: &MediaProbe,
    request: &RemuxRequest,
) -> Result<CompatibilityReport, ToolboxError> {
    let mut issues = Vec::new();
    let selected_indices: Vec<usize> = if request.tracks.is_empty() {
        probe.tracks.iter().map(|t| t.index).collect()
    } else {
        request.tracks.iter().map(|t| t.stream_index).collect()
    };

    for idx in &selected_indices {
        let Some(track) = probe.tracks.iter().find(|t| t.index == *idx) else {
            return Err(ToolboxError::InvalidInput(format!(
                "源文件中不存在流下标 #{idx}"
            )));
        };
        let label = format!(
            "#{} {} ({})",
            track.index,
            match track.kind {
                StreamKind::Video => "视频",
                StreamKind::Audio => "音频",
                StreamKind::Subtitle => "字幕",
                StreamKind::Attachment => "附件",
            },
            track.codec
        );
        match track.kind {
            StreamKind::Video => {
                if !video_codec_supported(track.codec_id, request.container) {
                    issues.push(CompatIssue {
                        level: CompatLevel::Error,
                        stream_label: label,
                        codec: track.codec.clone(),
                        code: "unsupported-video-codec".to_owned(),
                        message: format!(
                            "{} 容器不支持直接封装 {} 视频轨，建议改选 MKV 容器",
                            request.container.extension().to_uppercase(),
                            track.codec.to_uppercase()
                        ),
                        suggestion: Some(TargetContainer::Mkv),
                    });
                }
            }
            StreamKind::Audio => {
                if !audio_codec_supported(track.codec_id, request.container) {
                    issues.push(CompatIssue {
                        level: CompatLevel::Error,
                        stream_label: label,
                        codec: track.codec.clone(),
                        code: "unsupported-audio-codec".to_owned(),
                        message: format!(
                            "{} 容器不支持直接封装 {} 音频轨（如 Vorbis/Opus/FLAC），建议改选 MKV 容器",
                            request.container.extension().to_uppercase(),
                            track.codec.to_uppercase()
                        ),
                        suggestion: Some(TargetContainer::Mkv),
                    });
                }
            }
            StreamKind::Subtitle => {
                if !is_text_subtitle_codec(track.codec_id) {
                    if request.container != TargetContainer::Mkv {
                        issues.push(CompatIssue {
                            level: CompatLevel::Error,
                            stream_label: label,
                            codec: track.codec.clone(),
                            code: "unsupported-bitmap-subtitle".to_owned(),
                            message: format!(
                                "{} 容器不支持图形字幕 {}，建议改选 MKV 容器或取消勾选该字幕轨",
                                request.container.extension().to_uppercase(),
                                track.codec
                            ),
                            suggestion: Some(TargetContainer::Mkv),
                        });
                    }
                } else if request.container.is_isobmff() && track.codec_id != codec_ids::MOV_TEXT {
                    let is_ass = matches!(track.codec_id, codec_ids::ASS | codec_ids::SSA);
                    let level = match request.subtitle_policy {
                        SubtitleCompatPolicy::ConvertToMovText => CompatLevel::Warning,
                        SubtitleCompatPolicy::StrictReject => CompatLevel::Error,
                    };
                    let msg = if is_ass {
                        format!(
                            "{} 容器不支持原生 ASS 样式字幕：{}（如需保留全部 ASS 样式特效建议改选 MKV）",
                            request.container.extension().to_uppercase(),
                            if request.subtitle_policy == SubtitleCompatPolicy::ConvertToMovText {
                                "将自动无损文本转换为兼容软字幕 mov_text"
                            } else {
                                "当前策略已拒绝自动转换"
                            }
                        )
                    } else {
                        format!(
                            "{} 容器将把 {} 软字幕自动封装为兼容的 mov_text 软字幕",
                            request.container.extension().to_uppercase(),
                            track.codec
                        )
                    };
                    issues.push(CompatIssue {
                        level,
                        stream_label: label,
                        codec: track.codec.clone(),
                        code: if is_ass {
                            "ass-to-mov-text".to_owned()
                        } else {
                            "subtitle-to-mov-text".to_owned()
                        },
                        message: msg,
                        suggestion: Some(TargetContainer::Mkv),
                    });
                }
            }
            StreamKind::Attachment => {}
        }
    }

    // 检查外挂音轨
    for (i, ext_audio) in request.external_audios.iter().enumerate() {
        if crate::flv::is_flv_file(&ext_audio.path) {
            issues.push(CompatIssue {
                level: CompatLevel::Error,
                stream_label: format!("外挂音轨 #{}", i + 1),
                codec: "flv".to_owned(),
                code: "unsupported-flv-external-audio".to_owned(),
                message:
                    "外挂音轨暂不支持直接使用 FLV 文件，请先提取为 .m4a / .mp3 / .mka 后再混流"
                        .to_owned(),
                suggestion: None,
            });
            continue;
        }
        let ext_probe = probe_media(&ext_audio.path)?;
        let audio_track = match ext_audio.stream_index {
            Some(idx) => ext_probe
                .tracks
                .iter()
                .find(|t| t.index == idx && t.kind == StreamKind::Audio),
            None => ext_probe
                .tracks
                .iter()
                .find(|t| t.kind == StreamKind::Audio),
        };
        let Some(track) = audio_track else {
            issues.push(CompatIssue {
                level: CompatLevel::Error,
                stream_label: format!("外挂音轨 #{}", i + 1),
                codec: "none".to_owned(),
                code: "missing-external-audio".to_owned(),
                message: format!("外挂文件 {} 中未找到可用音轨", ext_audio.path.display()),
                suggestion: None,
            });
            continue;
        };
        if !audio_codec_supported(track.codec_id, request.container) {
            issues.push(CompatIssue {
                level: CompatLevel::Error,
                stream_label: format!("外挂音轨 #{} ({})", i + 1, track.codec),
                codec: track.codec.clone(),
                code: "unsupported-external-audio".to_owned(),
                message: format!(
                    "{} 容器不支持封装外挂 {} 音轨，建议改选 MKV 容器",
                    request.container.extension().to_uppercase(),
                    track.codec.to_uppercase()
                ),
                suggestion: Some(TargetContainer::Mkv),
            });
        }
    }

    // 检查外挂软字幕
    for (i, ext_sub) in request.external_subtitles.iter().enumerate() {
        let parsed = parse_subtitle_file(&ext_sub.path)?;
        if request.container.is_isobmff() && parsed.format == SubtitleFormat::Ass {
            let level = match request.subtitle_policy {
                SubtitleCompatPolicy::ConvertToMovText => CompatLevel::Warning,
                SubtitleCompatPolicy::StrictReject => CompatLevel::Error,
            };
            issues.push(CompatIssue {
                level,
                stream_label: format!("外挂字幕 #{} (ASS)", i + 1),
                codec: "ass".to_owned(),
                code: "external-ass-to-mov-text".to_owned(),
                message: format!(
                    "{} 容器不支持原生 ASS 样式，将自动转为 mov_text 纯文本软字幕；如需完整保留样式建议输出 MKV",
                    request.container.extension().to_uppercase()
                ),
                suggestion: Some(TargetContainer::Mkv),
            });
        }
    }

    let has_error = issues.iter().any(|i| i.level == CompatLevel::Error);
    let recommended_container = if has_error {
        issues.iter().find_map(|i| i.suggestion)
    } else {
        None
    };

    Ok(CompatibilityReport {
        compatible: !has_error,
        target: request.container,
        issues,
        recommended_container,
    })
}
