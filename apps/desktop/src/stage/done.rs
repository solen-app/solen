//! 完成与做种。

use std::path::Path;

use gpui_kit::{Div, Entity, ParentElement as _, Styled as _, div, px};
use solen_app::{
    MediaSummary, RecordingMark, Seeding, Status, SubtitleOutcome, TorrentPhase, TrackOutcome,
    UnpreservedItem,
};
use solen_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, stats, steps, stopped};
use crate::tasks::{Disk, Row, Tasks, main_output};
use crate::widgets::{self, Button, Kind, Size, Stat, Step};
use crate::{clock, format, theme};

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let result = row.task.result.as_ref();
    let output = row
        .present
        .as_ref()
        .and_then(|p| p.shown.clone())
        .or_else(|| main_output(&row.task.spec).map(Path::to_path_buf));
    let mut cells: Vec<Stat> = output
        .into_iter()
        .map(|output| {
            let full = format::path(&output, around.home);
            let shown = format::path_keep_filename(&output, around.home, 28);
            Stat::text(tr!("保存为", "儲存為", "Saved as"), shown)
                .span_full()
                .wrap()
                .tooltip(full)
        })
        .collect();
    let mut notes = Vec::new();
    if let Some(media) = result.and_then(|r| r.media.as_deref()) {
        append_media_details(row, media, &mut cells, &mut notes);
    }
    // 存储里没有完成时刻的（0.6.0 之前完成的）不写
    if let Some(at) = row.task.finished_at.and_then(clock::day) {
        let elapsed_note = if row.task.active.is_zero() {
            tr_format!("{at} 完成", "{at} 完成", "Completed {at}")
        } else {
            let elapsed = format::duration(row.task.active);
            let live_realtime = row.task.spec.is_live()
                && result
                    .and_then(|r| r.duration)
                    .is_some_and(|media| row.task.active >= media);
            if live_realtime {
                tr_format!(
                    "{at} 完成 · 录制耗时 {elapsed}",
                    "{at} 完成 · 錄製耗時 {elapsed}",
                    "Completed {at} · Recorded in {elapsed}"
                )
            } else {
                tr_format!(
                    "{at} 完成 · 下载耗时 {elapsed}",
                    "{at} 完成 · 下載耗時 {elapsed}",
                    "Completed {at} · Downloaded in {elapsed}"
                )
            }
        };
        notes.push(Note::plain(elapsed_note));
    }
    let skipped = match &row.disk {
        Disk::Cloud(files) => files.iter().filter(|file| file.skipped).count(),
        _ => 0,
    };
    if skipped > 0 {
        notes.push(Note::warn(tr_format!(
            "{skipped} 个文件已从网盘删除，没有取回",
            "{skipped} 個檔案已從雲端硬碟刪除，沒有取回",
            "Files removed from cloud storage and skipped · {skipped}"
        )));
    }
    match &row.present {
        Some(at) => {
            if let Some(issue) = &at.issue {
                notes.push(if at.shown.is_none() {
                    Note::warn(issue.clone())
                } else {
                    Note::plain(issue.clone())
                });
            }
        }
        None => notes.push(Note::plain(
            tr!("正在核对文件…", "正在核對檔案…", "Checking file…").to_owned(),
        )),
    }
    let big = match result {
        Some(result) => result
            .duration
            .map_or_else(|| Big::bytes(result.bytes), stopped::time),
        None => Big::Phrase(tr!("下载完成", "下載完成", "Download complete").to_owned()),
    };
    let has_checksums = !row.task.checksums.is_empty();
    let show_checksum = row.checksum_progress.is_some() || has_checksums;
    let after: Vec<(&'static str, Step)> = if has_checksums {
        vec![(tr!("校验", "驗證", "Verify"), Step::Done)]
    } else if row.checksum_progress.is_some() {
        vec![(tr!("校验", "驗證", "Verify"), Step::Now)]
    } else {
        vec![(tr!("完成", "完成", "Done"), Step::Done)]
    };
    Scene {
        stats: cells,
        notes,
        show_checksum,
        ..Scene::new(
            Readout {
                state: tr!("已完成", "已完成", "Completed").into(),
                tone: theme::ink_2(),
                big,
                line: result.map_or_else(
                    || row.file_name.clone(),
                    |result| row.finished_caption(result),
                ),
            },
            Mode::Done,
            steps::finished(row, &after),
        )
    }
}

fn display_codec(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" | "avc3" => "H.264".to_owned(),
        "h265" | "hevc" | "hvc1" | "hev1" => "HEVC".to_owned(),
        "vp9" | "vp09" => "VP9".to_owned(),
        "av1" | "av01" => "AV1".to_owned(),
        "aac" => "AAC".to_owned(),
        "opus" => "Opus".to_owned(),
        _ => raw.to_uppercase(),
    }
}

fn format_single_audio_outcome(outcome: &TrackOutcome, unknown: &str, none_label: &str) -> String {
    match outcome {
        TrackOutcome::Unknown => unknown.to_owned(),
        TrackOutcome::Absent => none_label.to_owned(),
        TrackOutcome::Present {
            codec,
            sample_rate,
            channels,
            language,
            ..
        } => {
            let mut parts = vec![display_codec(codec)];
            if let Some(sr) = sample_rate {
                let khz = *sr as f32 / 1000.0;
                if (khz - khz.round()).abs() < 0.01 {
                    parts.push(format!("{:.0} kHz", khz));
                } else {
                    parts.push(format!("{khz:.1} kHz"));
                }
            }
            if let Some(ch) = channels {
                parts.push(tr_format!("{ch} 声道", "{ch} 聲道", "{ch} ch"));
            }
            if let Some(lang) = language {
                parts.push(lang.clone());
            }
            parts.join(" · ")
        }
    }
}

fn format_single_subtitle_outcome(
    outcome: &SubtitleOutcome,
    unknown: &str,
    none_label: &str,
) -> String {
    match outcome {
        SubtitleOutcome::None => none_label.to_owned(),
        SubtitleOutcome::Unknown => unknown.to_owned(),
        SubtitleOutcome::Produced {
            embedded_codec,
            sidecar_format,
            language,
            cues,
        } => {
            let mut parts = Vec::new();
            if let Some(codec) = embedded_codec {
                parts.push(tr_format!(
                    "内封 ({codec})",
                    "內封 ({codec})",
                    "Embedded ({codec})"
                ));
            }
            if let Some(fmt) = sidecar_format {
                parts.push(tr_format!("外挂 .{fmt}", "外掛 .{fmt}", "Sidecar .{fmt}"));
            }
            if let Some(lang) = language {
                parts.push(lang.clone());
            }
            if let Some(count) = cues {
                parts.push(tr_format!("{count} 条", "{count} 條", "{count} cues"));
            }
            if parts.is_empty() {
                unknown.to_owned()
            } else {
                parts.join(" · ")
            }
        }
    }
}

fn localize_stream_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "video" => tr!("视频", "視訊", "video"),
        "audio" => tr!("音频", "音訊", "audio"),
        "subtitle" | "subtitles" => tr!("字幕", "字幕", "subtitle"),
        "data" | "metadata" => tr!("元数据", "詮釋資料", "metadata"),
        _ => tr!("媒体", "媒體", "media"),
    }
}

fn append_media_details(
    row: &Row,
    media: &MediaSummary,
    cells: &mut Vec<Stat>,
    notes: &mut Vec<Note>,
) {
    let unknown = tr!("未知", "未知", "Unknown");
    let none_label = tr!("无", "無", "None");
    cells.push(Stat::text(
        tr!("封装格式", "封裝格式", "Format"),
        media.container.as_deref().unwrap_or(unknown).to_owned(),
    ));
    let video_text = match &media.video {
        TrackOutcome::Unknown => unknown.to_owned(),
        TrackOutcome::Absent => none_label.to_owned(),
        TrackOutcome::Present {
            codec,
            width,
            height,
            ..
        } => {
            let mut parts = Vec::new();
            if let (Some(w), Some(h)) = (width, height) {
                parts.push(format!("{w}×{h}"));
            }
            parts.push(display_codec(codec));
            parts.join(" · ")
        }
    };
    cells.push(
        Stat::text(tr!("画质", "畫質", "Video"), video_text.clone())
            .wrap()
            .tooltip(video_text),
    );

    let (audio_shown, audio_tip) = if media.audio_tracks.len() >= 2 {
        let count = media.audio_tracks.len();
        let briefs: Vec<String> = media
            .audio_tracks
            .iter()
            .enumerate()
            .map(|(idx, t)| match t {
                TrackOutcome::Present {
                    codec, language, ..
                } => match language {
                    Some(lang) if !lang.is_empty() => format!("{lang} ({})", display_codec(codec)),
                    _ => display_codec(codec),
                },
                _ => format!("#{}", idx + 1),
            })
            .collect();
        let full: Vec<String> = media
            .audio_tracks
            .iter()
            .map(|t| format_single_audio_outcome(t, unknown, none_label))
            .collect();
        (
            tr_format!(
                "{count} 条 · {}",
                "{count} 條 · {}",
                "{count} tracks · {}",
                briefs.join(", ")
            ),
            full.join(" | "),
        )
    } else if let Some(first) = media.audio_tracks.first() {
        let s = format_single_audio_outcome(first, unknown, none_label);
        (s.clone(), s)
    } else {
        let s = format_single_audio_outcome(&media.audio, unknown, none_label);
        (s.clone(), s)
    };
    cells.push(
        Stat::text(tr!("音轨", "音軌", "Audio"), audio_shown)
            .wrap()
            .tooltip(audio_tip),
    );

    let (sub_shown, sub_tip) = if media.subtitle_tracks.len() >= 2 {
        let count = media.subtitle_tracks.len();
        let briefs: Vec<String> = media
            .subtitle_tracks
            .iter()
            .enumerate()
            .map(|(idx, s)| match s {
                SubtitleOutcome::Produced {
                    language: Some(lang),
                    ..
                } if !lang.is_empty() => lang.clone(),
                SubtitleOutcome::Produced {
                    embedded_codec: Some(codec),
                    ..
                } => codec.clone(),
                SubtitleOutcome::Produced {
                    sidecar_format: Some(fmt),
                    ..
                } => format!(".{fmt}"),
                _ => format!("#{}", idx + 1),
            })
            .collect();
        let full: Vec<String> = media
            .subtitle_tracks
            .iter()
            .map(|s| format_single_subtitle_outcome(s, unknown, none_label))
            .collect();
        (
            tr_format!(
                "{count} 条 · {}",
                "{count} 條 · {}",
                "{count} tracks · {}",
                briefs.join(", ")
            ),
            full.join(" | "),
        )
    } else if let Some(first) = media.subtitle_tracks.first() {
        let s = format_single_subtitle_outcome(first, unknown, none_label);
        (s.clone(), s)
    } else {
        let s = format_single_subtitle_outcome(&media.subtitle, unknown, none_label);
        (s.clone(), s)
    };
    cells.push(
        Stat::text(tr!("字幕", "字幕", "Subtitles"), sub_shown)
            .wrap()
            .tooltip(sub_tip),
    );

    if let Some(actual_clip) = media.clip {
        let actual_start = format::clock_ms(actual_clip.start_ms);
        let actual_end = actual_clip
            .end_ms
            .map_or_else(|| tr!("结尾", "結尾", "end").to_owned(), format::clock_ms);
        let range_text = format!("{actual_start} – {actual_end}");
        let requested_clip = row.task.spec.hls().and_then(|h| h.clip);
        let offset_note = requested_clip.map(|req| {
            let req_start_ms = req.start_ms();
            if req_start_ms > actual_clip.start_ms {
                let delta_ms = req_start_ms - actual_clip.start_ms;
                let delta_str = if delta_ms < 1000 {
                    format!("{delta_ms} ms")
                } else {
                    format!("{:.3} s", delta_ms as f64 / 1000.0)
                };
                let req_str = format::clock_ms(req_start_ms);
                tr_format!(
                    "首帧关键帧向前偏移 {delta_str}（请求起点 {req_str}，实际关键帧 {actual_start}）",
                    "首幀關鍵影格向前偏移 {delta_str}（請求起點 {req_str}，實際關鍵影格 {actual_start}）",
                    "First keyframe aligned -{delta_str} earlier (requested {req_str}, keyframe {actual_start})"
                )
            } else {
                tr_format!(
                    "起点命中关键帧（偏移 0 ms · {actual_start}）",
                    "起點命中關鍵影格（偏移 0 ms · {actual_start}）",
                    "Start hit exact keyframe (0 ms offset · {actual_start})"
                )
            }
        });
        let tip = offset_note.clone().unwrap_or_else(|| range_text.clone());
        cells.push(
            Stat::text(tr!("裁切区间", "裁切區間", "Clip range"), range_text)
                .wrap()
                .tooltip(tip),
        );
        if let Some(note_str) = offset_note {
            notes.push(Note::plain(note_str));
        }
    }

    if !media.sidecar_files.is_empty() {
        let names: Vec<String> = media
            .sidecar_files
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        if !names.is_empty() {
            notes.push(Note::plain(tr_format!(
                "关联外挂字幕：{}",
                "關聯外掛字幕：{}",
                "Sidecar subtitles: {}",
                names.join(", ")
            )));
        }
    }
    for item in &media.unpreserved {
        let (is_plain, text) = match item {
            UnpreservedItem::UnusedStream {
                stream_kind,
                codec,
                language,
            } => {
                let kind_label = localize_stream_kind(stream_kind);
                let codec_label = display_codec(codec);
                let lang = language
                    .as_deref()
                    .map(|l| format!(" ({l})"))
                    .unwrap_or_default();
                (
                    false,
                    tr_format!(
                        "未保留额外{kind_label}轨：{codec_label}{lang}",
                        "未保留額外{kind_label}軌：{codec_label}{lang}",
                        "Unpreserved extra {kind_label} track: {codec_label}{lang}"
                    ),
                )
            }
            UnpreservedItem::SkippedSubtitle { language, reason } => {
                let lang = language.as_deref().unwrap_or(unknown);
                let localized_reason =
                    solen_app::translate_stream_probe_reason(reason, crate::i18n::current());
                (
                    false,
                    tr_format!(
                        "未保留字幕（{lang}）：{localized_reason}",
                        "未保留字幕（{lang}）：{localized_reason}",
                        "Skipped subtitle ({lang}): {localized_reason}"
                    ),
                )
            }
            UnpreservedItem::DiscardedCues { count } => (
                false,
                tr_format!(
                    "字幕对齐时丢弃 {count} 条无效条目",
                    "字幕對齊時丟棄 {count} 條無效條目",
                    "Discarded {count} invalid subtitle cues"
                ),
            ),
            UnpreservedItem::LiveGap {
                missing_segments,
                unrecorded_subtitle_tails,
            } => (
                false,
                tr_format!(
                    "直播未完整保留：缺片 {missing_segments} 个，字幕尾部缺失 {unrecorded_subtitle_tails} 处",
                    "直播未完整保留：缺片 {missing_segments} 個，字幕尾部缺失 {unrecorded_subtitle_tails} 處",
                    "Incomplete live capture: {missing_segments} missing segments, {unrecorded_subtitle_tails} subtitle gaps"
                ),
            ),
            UnpreservedItem::SkippedSegments {
                count,
                unmergeable: true,
            } => (
                true,
                tr_format!(
                    "已自动跳过 {count} 个不兼容插播片段（如贴片广告）",
                    "已自動跳過 {count} 個不相容插播片段（如貼片廣告）",
                    "Automatically skipped {count} incompatible inserted segments (e.g. ads)"
                ),
            ),
            UnpreservedItem::SkippedSegments {
                count,
                unmergeable: false,
            } => (
                false,
                tr_format!(
                    "来源声明跳过了 {count} 个空白分片",
                    "來源宣告跳過了 {count} 個空白分片",
                    "Skipped {count} gap segments declared by source"
                ),
            ),
        };
        if is_plain {
            notes.push(Note::plain(text));
        } else {
            notes.push(Note::warn(text));
        }
    }
    for tail in &media.live_tails {
        let track_num = tail.track + 1;
        let at_text = tail
            .at_ms
            .map(|ms| format::clock(std::time::Duration::from_millis(ms)));
        let cause_text = match tail.cause.as_deref() {
            Some("ended") => tr!("源已结束", "來源已結束", "source ended"),
            Some("failed") => tr!(
                "拉取失败或停滞",
                "擷取失敗或停滯",
                "fetch failed or stalled"
            ),
            Some("broken") => tr!("时间线不连续", "時間軸不連續", "timeline discontinuity"),
            _ => tr!("中断", "中斷", "interrupted"),
        };
        let line = match at_text {
            Some(at) => tr_format!(
                "字幕轨 #{track_num} 约 {at} 后未录到（{cause_text}）",
                "字幕軌 #{track_num} 約 {at} 後未錄到（{cause_text}）",
                "Subtitle track #{track_num} unrecorded after ~{at} ({cause_text})"
            ),
            None => tr_format!(
                "字幕轨 #{track_num} 尾部未录到（{cause_text}）",
                "字幕軌 #{track_num} 尾部未錄到（{cause_text}）",
                "Subtitle track #{track_num} tail unrecorded ({cause_text})"
            ),
        };
        notes.push(Note::warn(line));
    }
    if media.live_segments.len() > 1 {
        let count = media.live_segments.len();
        let names: Vec<String> = media
            .live_segments
            .iter()
            .filter_map(|s| s.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        notes.push(Note::plain(tr_format!(
            "本次直播安全保存为 {count} 个分段：{}",
            "本次直播安全儲存為 {count} 個分段：{}",
            "Safely saved as {count} live segments: {}",
            names.join(", ")
        )));
    }
}

/// 一页只创建少量行，长时间断续的录制也能逐页核对。
pub fn recording_review(row: &Row, tasks: &Entity<Tasks>) -> Option<Div> {
    const PER_PAGE: usize = 6;
    let marks = row.task.recording.marks();
    if row.task.status != Status::Done || marks.is_empty() || row.discarding {
        return None;
    }
    let id = row.task.id;
    let button = |key: &'static str, label: &'static str, page| {
        let tasks = tasks.clone();
        Button::new(key, label, Kind::Text)
            .size(Size::Small)
            .on_click(move |_, _, cx| {
                tasks.update(cx, |tasks, cx| tasks.show_recording_page(id, page, cx));
            })
    };
    let toggle = match row.recording_page {
        Some(_) => button("recording-toggle", tr!("收起", "收合", "Collapse"), None),
        None => button(
            "recording-toggle",
            tr!("查看时间点", "查看時間點", "Show times"),
            Some(0),
        ),
    };
    let count = marks.len();
    let missing = marks
        .iter()
        .fold(0usize, |sum, mark| sum.saturating_add(mark.missing));
    let summary = if missing > 0 {
        tr_format!(
            "录制记录 · {count} 处 · 检测到缺片 {missing} 次",
            "錄製記錄 · {count} 處 · 偵測到缺片 {missing} 次",
            "Recording · {missing} missing segments detected"
        )
    } else {
        tr_format!(
            "录制记录 · 重连 {count} 次",
            "錄製記錄 · 重新連線 {count} 次",
            "Recording · Reconnects {count}"
        )
    };
    let mut review = div().flex().flex_col().gap(px(6.)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(widgets::note(summary, missing > 0))
            .child(toggle),
    );
    if let Some(page) = row.recording_page {
        let pages = count.div_ceil(PER_PAGE);
        let start = page * PER_PAGE;
        let hint = tr!(
            "时间为检测时的已录时长。续录可能补回缺片，请在附近复查成片。",
            "時間為偵測時的已錄時長。續錄可能補回缺片，請在附近複查成片。",
            "Check the footage near each recorded time. Resuming may have restored missing segments."
        );
        review = review
            .child(widgets::note(hint, false))
            .children(marks[start..].iter().take(PER_PAGE).map(recording_line));
        if pages > 1 {
            review = review.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        button(
                            "recording-prev",
                            tr!("上一页", "上一頁", "Previous"),
                            page.checked_sub(1),
                        )
                        .disabled(page == 0),
                    )
                    .child(widgets::note(format!("{} / {pages}", page + 1), false))
                    .child(
                        button(
                            "recording-next",
                            tr!("下一页", "下一頁", "Next"),
                            Some(page + 1),
                        )
                        .disabled(page + 1 == pages),
                    ),
            );
        }
    }
    Some(review)
}

fn recording_line(mark: &RecordingMark) -> Div {
    let mut line = div().flex().items_center().gap(px(12.)).child(
        widgets::mono(div())
            .min_w(px(74.))
            .text_size(px(12.))
            .text_color(theme::ink())
            .child(format::clock(mark.at)),
    );
    if mark.reconnected {
        line = line.child(widgets::note(
            tr!("已重连", "已重新連線", "Reconnected"),
            false,
        ));
    }
    let count = mark.missing;
    if count > 0 {
        line = line.child(widgets::note(
            tr_format!(
                "检测时缺少 {count} 个分片",
                "偵測時缺少 {count} 個片段",
                "Missing at the time · {count}"
            ),
            true,
        ));
    }
    line
}

/// 做种：开始时先校验已下载的文件，之后大字为分享率。
pub(super) fn seeding(row: &Row, around: &Around<'_>) -> Scene {
    let progress = row.torrent_progress.as_ref();
    let uploading = progress.filter(|progress| progress.phase == TorrentPhase::Seeding);
    let (big, line) = match (progress, uploading) {
        (_, Some(progress)) => (
            Big::Figure {
                number: format::ratio(progress.uploaded, progress.wanted),
                unit: None,
            },
            tr_format!(
                "分享率 · 已上传 {}",
                "分享率 · 已上傳 {}",
                "Ratio · Uploaded {}",
                format::bytes(progress.uploaded)
            ),
        ),
        (Some(progress), None) => match progress.phase {
            TorrentPhase::Checking { progress: share } => (
                Big::percent(share),
                tr!(
                    "校验已下载的文件",
                    "驗證已下載的檔案",
                    "Verifying downloaded files"
                )
                .to_owned(),
            ),
            _ => (
                Big::none(),
                tr!("加入 BT 会话", "加入 BT 會話", "Joining BT session").to_owned(),
            ),
        },
        (None, _) => (
            Big::none(),
            tr!("加入 BT 会话", "加入 BT 會話", "Joining BT session").to_owned(),
        ),
    };
    let upload = uploading.map_or(0., |progress| progress.upload_rate as f64);
    let mut cells = Vec::new();
    if let Some(progress) = uploading {
        cells.push(stats::speed(tr!("上传", "上傳", "Upload"), upload, None));
        // 两边都下完了的节点互相断开（libtorrent 的 close_redundant_connections），连着的都是在下的
        cells.push(Stat::new(
            tr!("节点", "節點", "Peers"),
            progress.peers.to_string(),
        ));
        cells.push(Stat::new(
            tr!("已做种", "已做種", "Seeding time"),
            format::duration(std::time::Duration::from_secs(progress.seeding_seconds)),
        ));
    }
    cells.extend(
        around
            .seeding
            .map(|seeding| Stat::text(tr!("停止条件", "停止條件", "Stop at"), until(seeding))),
    );
    let mut notes = Vec::new();
    if let Some(problem) = progress.and_then(|progress| progress.proxy_problem.as_ref()) {
        notes.push(Note::warn(tr_format!(
            "BT 代理：{problem}",
            "BT 代理：{problem}",
            "BT proxy · {problem}"
        )));
    }
    if let Some(error) = progress.and_then(|progress| progress.tracker_error.as_ref()) {
        notes.push(Note::warn(tr_format!(
            "tracker 报错：{error}",
            "tracker 報錯：{error}",
            "Tracker error · {error}"
        )));
    }
    Scene {
        stats: cells,
        notes,
        diagnose: true,
        ..Scene::new(
            Readout {
                state: tr!("做种中", "做種中", "Seeding").into(),
                tone: theme::deep(),
                big,
                line,
            },
            Mode::Seeding { upload },
            steps::finished(row, &[(tr!("做种", "做種", "Seed"), Step::Now)]),
        )
    }
}

/// 做种到什么时候停。
fn until(seeding: Seeding) -> String {
    let Seeding::Until {
        ratio_percent,
        minutes,
    } = seeding
    else {
        return tr!("下载完成后停止", "下載完成後停止", "Stop after download").to_owned();
    };
    let ratio = ratio_percent.map(|percent| {
        tr_format!(
            "分享率 {:.1}",
            "分享率 {:.1}",
            "Ratio {:.1}",
            f64::from(percent.get()) / 100.
        )
    });
    let time = minutes.map(|minutes| {
        let minutes = minutes.get();
        if minutes % 60 == 0 {
            tr_format!("{} 小时", "{} 小時", "{} h", minutes / 60)
        } else {
            tr_format!("{minutes} 分钟", "{minutes} 分鐘", "{minutes} min")
        }
    });
    let parts: Vec<String> = ratio.into_iter().chain(time).collect();
    if parts.is_empty() {
        tr!("手动停止", "手動停止", "Stop manually").to_owned()
    } else {
        parts.join(tr!(" 或 ", " 或 ", " or "))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use solen_app::{Finished, Status};

    use super::*;
    use crate::stage::testing::{around, number};
    use crate::tasks::sample::row;

    /// 大字为时长，下面写输出的种类、画面与大小。
    #[test]
    fn finished_tasks_describe_their_output() {
        let mut done = row(Status::Done, false, Some(10));
        done.task.result = Some(Finished {
            duration: Some(Duration::from_secs(48 * 60 + 12)),
            bytes: 1_420_000_000,
            segment_bytes: false,
            resolution: Some((1920, 1080)),
            media: None,
        });
        let seen = scene(&done, &around());
        assert_eq!(number(&seen), "48:12");
        assert_eq!(seen.readout.line, "MP4 · 1920×1080 · 1.4 GB");

        done.task.result.as_mut().unwrap().duration = None;
        let seen = scene(&done, &around());
        assert_eq!(number(&seen), "1.4");
        assert_eq!(seen.readout.line, "MP4 · 1920×1080");
    }

    #[test]
    fn finished_elapsed_note_distinguishes_dvr_download_from_realtime_recording() {
        let mut live = row(Status::Done, true, Some(10));
        live.task.finished_at = Some(1_700_000_000);
        live.task.active = Duration::from_secs(16);
        live.task.result = Some(Finished {
            duration: Some(Duration::from_secs(10 * 60 + 6)),
            bytes: 60_000_000,
            segment_bytes: false,
            resolution: Some((1280, 720)),
            media: None,
        });
        let dvr = scene(&live, &around());
        assert!(
            dvr.notes
                .iter()
                .any(|note| note.text.contains("下载耗时 16 秒")),
            "{:?}",
            dvr.notes
                .iter()
                .map(|n| n.text.as_str())
                .collect::<Vec<_>>()
        );

        live.task.active = Duration::from_secs(25);
        live.task.result.as_mut().unwrap().duration = Some(Duration::from_secs(20));
        let realtime = scene(&live, &around());
        assert!(
            realtime
                .notes
                .iter()
                .any(|note| note.text.contains("录制耗时 25 秒")),
            "{:?}",
            realtime
                .notes
                .iter()
                .map(|n| n.text.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn seeding_says_when_it_stops() {
        let limit = |ratio, minutes| Seeding::Until {
            ratio_percent: NonZeroU32::new(ratio),
            minutes: NonZeroU32::new(minutes),
        };
        assert_eq!(until(Seeding::default()), "分享率 1.0 或 24 小时");
        assert_eq!(until(limit(0, 90)), "90 分钟");
        assert_eq!(until(limit(0, 0)), "手动停止");
    }

    #[test]
    fn done_stage_renders_multi_tracks_clip_keyframe_offset_localized_unused_and_file_symmetry() {
        let mut done = row(Status::Done, false, Some(10));
        if let solen_app::Kind::Hls(ref mut hls) = done.task.spec.kind {
            hls.clip = Some(solen_app::ClipRange {
                start: Duration::from_secs(3),
                end: Some(Duration::from_secs(7)),
            });
        }
        let summary = MediaSummary {
            container: Some("MP4".into()),
            video: TrackOutcome::Present {
                codec: "avc1".into(),
                width: Some(1920),
                height: Some(1080),
                sample_rate: None,
                channels: None,
                language: None,
            },
            audio: TrackOutcome::Absent,
            audio_tracks: vec![
                TrackOutcome::Present {
                    codec: "aac".into(),
                    width: None,
                    height: None,
                    sample_rate: Some(48_000),
                    channels: Some(2),
                    language: Some("zh".into()),
                },
                TrackOutcome::Present {
                    codec: "aac".into(),
                    width: None,
                    height: None,
                    sample_rate: Some(48_000),
                    channels: Some(6),
                    language: Some("en".into()),
                },
            ],
            subtitle: SubtitleOutcome::None,
            subtitle_tracks: vec![
                SubtitleOutcome::Produced {
                    embedded_codec: Some("mov_text".into()),
                    sidecar_format: None,
                    language: Some("zh-Hans".into()),
                    cues: Some(12),
                },
                SubtitleOutcome::Produced {
                    embedded_codec: None,
                    sidecar_format: Some("srt".into()),
                    language: Some("en".into()),
                    cues: Some(10),
                },
            ],
            clip: Some(solen_app::ClipSummary {
                start_ms: 2_000,
                end_ms: Some(7_000),
            }),
            unpreserved: vec![UnpreservedItem::UnusedStream {
                stream_kind: "audio".into(),
                codec: "eac3".into(),
                language: Some("ja".into()),
            }],
            sidecar_files: vec!["/m/talk.en.srt".into()],
            ..Default::default()
        };
        done.task.result = Some(Finished {
            duration: Some(Duration::from_secs(5)),
            bytes: 4_200_000,
            segment_bytes: false,
            resolution: Some((1920, 1080)),
            media: Some(Box::new(summary.clone())),
        });
        let seen = scene(&done, &around());
        assert!(
            seen.notes
                .iter()
                .any(|n| n.text.contains("向前偏移 1.000 s")),
            "{:?}",
            seen.notes.iter().map(|n| &n.text).collect::<Vec<_>>()
        );
        assert!(
            seen.notes
                .iter()
                .any(|n| n.text.contains("未保留额外音频轨：EAC3 (ja)")),
            "{:?}",
            seen.notes.iter().map(|n| &n.text).collect::<Vec<_>>()
        );

        // 验证直链音视频单文件（Kind::File）具备对称的容器与分辨率标题展示
        done.task.spec.kind = solen_app::Kind::File(solen_app::FileSpec {
            path: "/m/direct.mp4".into(),
            expected: solen_app::Expected::default(),
            chunk_size: None,
        });
        let file_seen = scene(&done, &around());
        assert_eq!(file_seen.readout.line, "MP4 · 1920×1080 · 4.2 MB");
    }
}
