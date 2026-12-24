//! 录制直播：盘里写已录的时长，日冕为这一小时走到哪，圆盘外缘的细环标出这一小时里断在哪里。

use solen_app::{Stage, Step};
use solen_scene::Mode;

use super::{Around, Note, Readout, Scene, stats, steps, stopped};
use crate::tasks::{Amount, Row, hour_share, this_hour};
use crate::widgets::Stat;
use crate::{clock, format, theme};

pub(super) fn scene(row: &Row, _around: &Around<'_>) -> Scene {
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
    let size = format::bytes(amount.bytes);
    let line = if refreshing {
        tr!(
            "正在从来源页获取最新直播地址…",
            "正在從來源頁取得最新直播位址…",
            "Fetching latest live stream URL…"
        )
        .to_owned()
    } else {
        match clock::day(row.task.created_at) {
            Some(at) => tr_format!(
                "{at} 开始 · {size}",
                "{at} 開始 · {size}",
                "Started {at} · {size}"
            ),
            None => size,
        }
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
