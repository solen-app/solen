//! 直播滑窗回看起点、定时收尾与 HTTP-FLV 输出容器的原生选项控件（简/繁/英三语）。

use std::time::Duration;

use hs_m3u8_core::Probe;
use solen_app::{FlvLiveContainer, LiveRecordOptions, LiveStartMode};

use super::choose::{Chip, Group, GroupBody};
use super::{Pick, Picks};

/// 从探测结果中提取当前直播滑窗的可用时长（主轨声明时长）。
pub(super) fn probe_window_duration(probe: &Probe) -> Option<Duration> {
    if !probe.live {
        return None;
    }
    probe
        .tracks
        .first()
        .map(|t| t.duration)
        .filter(|d| !d.is_zero())
}

/// 为 HLS / DASH 直播构建「录制起点（滑窗回看）」与「定时收尾」控件组。
pub(super) fn hls_groups(probe: &Probe, picks: &Picks) -> Vec<Group> {
    if !probe.live {
        return Vec::new();
    }
    let window_dur = probe_window_duration(probe);
    let window_secs = window_dur.map(|d| d.as_secs().max(1));
    let is_window_only = window_secs.is_some_and(|ws| {
        picks.live_options.start == LiveStartMode::WindowStart
            && picks.live_options.max_duration_secs == Some(ws)
    });

    let mut start_chips = vec![
        Chip::new(
            tr!("当前实时", "目前即時", "Live edge").to_owned(),
            picks.live_options.start == LiveStartMode::LiveEdge,
            Pick::LiveStart(LiveStartMode::LiveEdge),
        ),
        Chip::new(
            tr!("滑窗最早起点", "滑窗最早起點", "Window start").to_owned(),
            picks.live_options.start == LiveStartMode::WindowStart && !is_window_only,
            Pick::LiveStart(LiveStartMode::WindowStart),
        ),
        Chip::new(
            tr!("回看 15 分钟", "回看 15 分鐘", "Back 15 min").to_owned(),
            picks.live_options.start == LiveStartMode::FromEnd { secs: 900 },
            Pick::LiveStart(LiveStartMode::FromEnd { secs: 900 }),
        ),
        Chip::new(
            tr!("回看 30 分钟", "回看 30 分鐘", "Back 30 min").to_owned(),
            picks.live_options.start == LiveStartMode::FromEnd { secs: 1800 },
            Pick::LiveStart(LiveStartMode::FromEnd { secs: 1800 }),
        ),
        Chip::new(
            tr!("回看 1 小时", "回看 1 小時", "Back 1 hr").to_owned(),
            picks.live_options.start == LiveStartMode::FromEnd { secs: 3600 },
            Pick::LiveStart(LiveStartMode::FromEnd { secs: 3600 }),
        ),
    ];
    if let Some(ws) = window_secs {
        let label = format_window_only_label(ws);
        start_chips.push(Chip::new(
            label,
            is_window_only,
            Pick::LiveCurrentWindow(ws),
        ));
    }

    let max_secs = picks.live_options.max_duration_secs;
    let duration_chips = vec![
        Chip::new(
            tr!("不限时", "不限時", "Unlimited").to_owned(),
            max_secs.is_none(),
            Pick::LiveMaxDuration(None),
        ),
        Chip::new(
            tr!("30 分钟", "30 分鐘", "30 min").to_owned(),
            max_secs == Some(1800),
            Pick::LiveMaxDuration(Some(1800)),
        ),
        Chip::new(
            tr!("1 小时", "1 小時", "1 hr").to_owned(),
            max_secs == Some(3600),
            Pick::LiveMaxDuration(Some(3600)),
        ),
        Chip::new(
            tr!("2 小时", "2 小時", "2 hr").to_owned(),
            max_secs == Some(7200),
            Pick::LiveMaxDuration(Some(7200)),
        ),
    ];

    vec![
        Group {
            caption: tr!("录制起点", "錄製起點", "Start point"),
            body: GroupBody::Chips(start_chips),
        },
        Group {
            caption: tr!("定时收尾", "定時收尾", "Max duration"),
            body: GroupBody::Chips(duration_chips),
        },
    ]
}

/// 为 HTTP-FLV 直播确认页构建「成品格式（MP4 / MKV）」与「定时收尾」控件组。
pub(super) fn flv_groups(picks: &Picks) -> Vec<Group> {
    let max_secs = picks.live_options.max_duration_secs;
    vec![
        Group {
            caption: tr!("成品格式", "成品格式", "Format"),
            body: GroupBody::Chips(vec![
                Chip::new(
                    "MP4".to_owned(),
                    picks.flv_container == FlvLiveContainer::Mp4,
                    Pick::FlvContainer(FlvLiveContainer::Mp4),
                ),
                Chip::new(
                    "MKV".to_owned(),
                    picks.flv_container == FlvLiveContainer::Matroska,
                    Pick::FlvContainer(FlvLiveContainer::Matroska),
                ),
            ]),
        },
        Group {
            caption: tr!("定时收尾", "定時收尾", "Max duration"),
            body: GroupBody::Chips(vec![
                Chip::new(
                    tr!("不限时", "不限時", "Unlimited").to_owned(),
                    max_secs.is_none(),
                    Pick::LiveMaxDuration(None),
                ),
                Chip::new(
                    tr!("30 分钟", "30 分鐘", "30 min").to_owned(),
                    max_secs == Some(1800),
                    Pick::LiveMaxDuration(Some(1800)),
                ),
                Chip::new(
                    tr!("1 小时", "1 小時", "1 hr").to_owned(),
                    max_secs == Some(3600),
                    Pick::LiveMaxDuration(Some(3600)),
                ),
                Chip::new(
                    tr!("2 小时", "2 小時", "2 hr").to_owned(),
                    max_secs == Some(7200),
                    Pick::LiveMaxDuration(Some(7200)),
                ),
            ]),
        },
    ]
}

/// 简短描述当前生效的直播滑窗模式（供直播舞台状态说明行与提示条展示）。
pub(super) fn describe_live_mode(opts: LiveRecordOptions) -> Option<String> {
    match opts.start {
        LiveStartMode::LiveEdge => None,
        LiveStartMode::WindowStart => {
            if opts.max_duration_secs.is_some() {
                Some(
                    tr!(
                        "滑窗回看 · 定时收尾",
                        "滑窗回看 · 定時收尾",
                        "Window DVR · Timed"
                    )
                    .to_owned(),
                )
            } else {
                Some(tr!("从滑窗起点开始", "從滑窗起點開始", "From window start").to_owned())
            }
        }
        LiveStartMode::FromEnd { secs } => {
            let mins = secs / 60;
            if mins >= 60 && secs % 3600 == 0 {
                let hrs = secs / 3600;
                Some(tr_format!(
                    "回看 {hrs} 小时",
                    "回看 {hrs} 小時",
                    "Lookback {hrs} hr"
                ))
            } else if mins > 0 && secs % 60 == 0 {
                Some(tr_format!(
                    "回看 {mins} 分钟",
                    "回看 {mins} 分鐘",
                    "Lookback {mins} min"
                ))
            } else {
                Some(tr_format!(
                    "回看 {secs} 秒",
                    "回看 {secs} 秒",
                    "Lookback {secs}s"
                ))
            }
        }
    }
}

fn format_window_only_label(secs: u64) -> String {
    if secs >= 60 {
        let mins = (secs + 30) / 60;
        tr_format!(
            "只下当前滑窗（约 {mins} 分钟）",
            "只下目前滑窗（約 {mins} 分鐘）",
            "Current window (~{mins}m)"
        )
    } else {
        tr_format!(
            "只下当前滑窗（约 {secs} 秒）",
            "只下目前滑窗（約 {secs} 秒）",
            "Current window (~{secs}s)"
        )
    }
}
