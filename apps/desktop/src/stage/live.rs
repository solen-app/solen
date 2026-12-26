//! 录制直播（HLS / DASH 直播与 HTTP-FLV 实时流）：
//! 盘里写已录时长与可选定时收尾倒计时，日冕为这一小时走到哪，圆盘外缘的细环标出这一小时里断在哪里。

use std::time::Duration;

use solen_app::{FlvLiveStage, Stage, Step};
use solen_scene::Mode;

use super::{Around, Note, Readout, Scene, live_options, stats, steps, stopped};
use crate::tasks::{Amount, Row, hour_share, this_hour};
use crate::widgets::Stat;
use crate::{clock, format, theme};

pub(super) fn scene(row: &Row, _around: &Around<'_>) -> Scene {
    if row.task.spec.flv_live().is_some() {
        return flv_scene(row);
    }
    hls_scene(row)
}

fn hls_scene(row: &Row) -> Scene {
    let amount = Amount::of(row).unwrap_or_default();
    let recorded = amount.duration;
    let seconds = recorded.as_secs_f64();
    let rate = if seconds > 0. {
        amount.bytes as f64 / seconds
    } else {
        0.
    };
    let refreshing = matches!(
        &row.preparation,
        Some(Stage::Working(Step::Resolving { .. } | Step::Probing))
    );
    let state_label = match &row.preparation {
        Some(Stage::Working(Step::Resolving { .. })) => {
            tr!("获取直播流", "取得直播串流", "Fetching stream")
        }
        Some(Stage::Working(Step::Probing)) => tr!("检测直播流", "檢測直播串流", "Probing stream"),
        _ => tr!("录制中", "錄製中", "Recording"),
    };
    let live_opts = row
        .task
        .spec
        .hls()
        .map(|h| h.live_options)
        .unwrap_or_default();
    let max_dur = live_opts.max_duration();
    let size = format::bytes(amount.bytes);
    let line = if refreshing {
        tr!(
            "正在从来源页获取最新直播地址…",
            "正在從來源頁取得最新直播位址…",
            "Fetching latest live stream URL…"
        )
        .to_owned()
    } else {
        let mut parts = Vec::new();
        if let Some(mode_label) = live_options::describe_live_mode(live_opts) {
            parts.push(mode_label);
        }
        if let Some(limit) = max_dur {
            let remaining = limit.saturating_sub(recorded);
            let rem = format::clock(remaining);
            parts.push(tr_format!("剩余 {rem}", "剩餘 {rem}", "{rem} remaining"));
        } else if let Some(at) = clock::day(row.task.created_at) {
            parts.push(tr_format!("{at} 开始", "{at} 開始", "Started {at}"));
        }
        parts.push(size);
        parts.join(" · ")
    };

    let bitrate = if rate > 0. {
        let (number, unit) = stats::split(format::bitrate((rate * 8.) as u64));
        Stat::new(tr!("码率", "碼率", "Bitrate"), number).unit(unit)
    } else {
        Stat::new(tr!("码率", "碼率", "Bitrate"), "—")
    };

    let mut notes = vec![Note::plain(tr!(
        "直播录制不受总限速",
        "直播錄製不受總限速",
        "Live recording is not affected by the global speed limit"
    ))];
    if let Some(limit) = max_dur {
        let target = format::clock(limit);
        notes.push(Note::plain(tr_format!(
            "已设定时收尾：录满 {target} 后自动安全写出（重启可续录剩余时长）",
            "已設定時收尾：錄滿 {target} 後自動安全輸出（重啟可續錄剩餘時長）",
            "Timed capture: will save automatically at {target} (resumes remaining time after restart)"
        )));
    }
    // 实时监控字幕轨尾部缺口（TrackProgress::unrecorded_tail）
    if let Some(progress) = row.progress.as_ref() {
        let interrupted_tracks: Vec<usize> = progress
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.unrecorded_tail.then_some(i + 1))
            .collect();
        if !interrupted_tracks.is_empty() {
            let tracks_str = interrupted_tracks
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            notes.push(Note::warn(tr_format!(
                "字幕轨（第 {tracks_str} 轨）已中断，音视频主录制未受影响；写出后将在详情中标明缺口时刻",
                "字幕軌（第 {tracks_str} 軌）已中斷，影音主錄製未受影響；輸出後將在詳情中標明缺口時刻",
                "Subtitle track ({tracks_str}) interrupted; main audio/video recording continues unaffected"
            )));
        }
    }
    if !refreshing && amount.done == 0 {
        let has_errors = row.progress.as_ref().is_some_and(|progress| {
            progress.segments.failed > 0 || progress.refresh_errors.iter().any(Option::is_some)
        });
        if has_errors {
            notes.push(Note::warn(tr!(
                "当前流暂未获取到可用分片，正在自动重试；可暂停后重试以重新获取直播地址",
                "目前串流暫未取得可用分片，正在自動重試；可暫停後重試以重新取得直播位址",
                "No playable segments received yet, retrying automatically. Pause and retry to refresh the live stream URL."
            )));
        }
    }
    Scene {
        stats: vec![
            bitrate,
            stats::bytes(tr!("已录", "已錄", "Recorded"), amount.bytes),
            stats::count(tr!("分片", "分片", "Segment"), amount.done, None),
            breaks(row),
        ],
        notes,
        gaps: Some(this_hour(row.breaks.marks(), recorded)),
        ..Scene::new(
            Readout {
                state: state_label.into(),
                tone: theme::live(),
                big: stopped::time(recorded),
                line,
            },
            Mode::Recording {
                hour: hour_share(recorded),
                rate,
            },
            steps::running(row, steps::sequence(&steps::stages(row), 0)),
        )
    }
}

fn flv_scene(row: &Row) -> Scene {
    let spec = row
        .task
        .spec
        .flv_live()
        .expect("调用方已确认是 HTTP-FLV 直播");
    let prog = row.flv_live_progress.as_ref();
    let amount = Amount::of(row).unwrap_or_default();
    let recorded = amount.duration;
    let seconds = recorded.as_secs_f64();
    let rate = if seconds > 0. {
        amount.bytes as f64 / seconds
    } else {
        0.
    };
    let stage = prog.map_or(FlvLiveStage::Connecting, |p| p.stage);
    let state_label = match stage {
        FlvLiveStage::Connecting => tr!("连接直播流", "連線直播串流", "Connecting stream"),
        FlvLiveStage::Recording => tr!("FLV 录制中", "FLV 錄製中", "Recording FLV"),
        FlvLiveStage::Reconnecting => tr!("断流重连中", "斷流重連中", "Reconnecting"),
        FlvLiveStage::Finalizing => tr!("正在封尾写出", "正在封尾輸出", "Finalizing"),
    };
    let max_dur = spec.max_duration_secs.map(Duration::from_secs);
    let size = format::bytes(amount.bytes);
    let line = match stage {
        FlvLiveStage::Reconnecting => {
            let attempt = prog.map_or(1, |p| p.reconnect_attempts.max(1));
            tr_format!(
                "已安全保存前序分段，正在第 {attempt} 次自动重连 · {size}",
                "已安全儲存前序分段，正在第 {attempt} 次自動重連 · {size}",
                "Previous segments saved safely · Reconnect attempt {attempt} · {size}"
            )
        }
        FlvLiveStage::Finalizing => tr_format!(
            "正在安全封装并写入成品文件 · {size}",
            "正在安全封裝並寫入成品檔案 · {size}",
            "Finalizing recorded segments · {size}"
        ),
        _ => {
            let mut parts = vec!["HTTP-FLV".to_owned()];
            if let Some(limit) = max_dur {
                let rem = format::clock(limit.saturating_sub(recorded));
                parts.push(tr_format!("剩余 {rem}", "剩餘 {rem}", "{rem} remaining"));
            } else if let Some(at) = clock::day(row.task.created_at) {
                parts.push(tr_format!("{at} 开始", "{at} 開始", "Started {at}"));
            }
            parts.push(size);
            parts.join(" · ")
        }
    };

    let bitrate = if rate > 0. {
        let (number, unit) = stats::split(format::bitrate((rate * 8.) as u64));
        Stat::new(tr!("码率", "碼率", "Bitrate"), number).unit(unit)
    } else {
        Stat::new(tr!("码率", "碼率", "Bitrate"), "—")
    };

    let seg_count = prog.map_or(row.task.flv_segments.len().max(1), |p| {
        (p.current_segment as usize).max(p.completed_segments)
    });
    let interruptions = prog.map_or(row.breaks.marks().len(), |p| {
        (p.interruptions as usize).max(row.breaks.marks().len())
    });
    let break_stat = Stat::new(
        tr!("断流", "斷流", "Interruptions"),
        interruptions.to_string(),
    );
    let break_stat = if stage == FlvLiveStage::Reconnecting {
        break_stat.unit(tr!("次 · 正在重连", "次 · 正在重連", " · Reconnecting"))
    } else {
        break_stat.unit(tr!("次", "次", ""))
    };

    let mut notes = vec![Note::plain(tr!(
        "直播录制不受总限速；断流或编码变更时自动封尾前序分段并重连",
        "直播錄製不受總限速；斷流或編碼變更時自動封尾前序分段並重連",
        "Live recording bypasses the global limit; segments are sealed safely on drops or codec changes"
    ))];
    if let Some(limit) = max_dur {
        let target = format::clock(limit);
        notes.push(Note::plain(tr_format!(
            "已设定时收尾：累计录满 {target} 后自动停止写出",
            "已設定時收尾：累計錄滿 {target} 後自動停止輸出",
            "Timed capture: will stop and save at {target}"
        )));
    }
    if let Some(err) = prog.and_then(|p| p.last_error.as_deref()) {
        notes.push(Note::warn(err.to_owned()));
    }

    Scene {
        stats: vec![
            bitrate,
            stats::bytes(tr!("已录", "已錄", "Recorded"), amount.bytes),
            Stat::new(tr!("分段", "分段", "Segments"), seg_count.to_string()),
            break_stat,
        ],
        notes,
        gaps: Some(this_hour(row.breaks.marks(), recorded)),
        ..Scene::new(
            Readout {
                state: state_label.into(),
                tone: theme::live(),
                big: stopped::time(recorded),
                line,
            },
            Mode::Recording {
                hour: hour_share(recorded),
                rate,
            },
            steps::running(row, steps::sequence(&steps::stages(row), 0)),
        )
    }
}

/// 断流：断过几次，此刻接没接上。
fn breaks(row: &Row) -> Stat {
    let lost = row
        .progress
        .as_ref()
        .is_some_and(|progress| progress.refresh_errors.iter().any(Option::is_some));
    let count = row.breaks.marks().len();
    let stat = Stat::new(tr!("断流", "斷流", "Interruptions"), count.to_string());
    if lost {
        stat.unit(tr!("次 · 正在重连", "次 · 正在重連", " · Reconnecting"))
    } else {
        stat.unit(tr!("次", "次", ""))
    }
}
