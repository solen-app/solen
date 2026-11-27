//! 下载中 · 云离线：提交给网盘、网盘下载、列出文件、取回本机、按 GCID 校验。网盘在下时盘里是网盘报的百分比（状态
//! 小字暗一档，与之后本机的百分比分开），取回与校验时是本机按字节的百分比；取回时的读数同文件任务。

use hs_dlx_app::{CloudPhase, CloudProgress};
use hs_dlx_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, running_acts, stats, steps, tone};
use crate::tasks::{FileAmount, Row};
use crate::widgets::Stat;
use crate::{format, theme};

const STAGES: [&str; 5] = ["提交", "网盘下载", "列文件", "取回", "校验"];

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let speed = row.rate.bytes_per_second(around.now);
    let amount = FileAmount::of(row);
    let fraction = amount.as_ref().and_then(FileAmount::fraction).unwrap_or(0.);
    let which = |index: usize, count: usize| {
        if count > 1 {
            format!("第 {} / {count} 个文件 · ", index + 1)
        } else {
            String::new()
        }
    };
    let taken = |amount: &FileAmount| {
        format!(
            "{} / {}",
            format::bytes(amount.bytes),
            format::bytes(amount.total.unwrap_or(0))
        )
    };
    let file = |index: usize, count: usize| stats::count("文件", index + 1, Some(count));
    let mut notes = Vec::new();
    let (state, color, big, line, shown, at, cells): (_, _, _, _, _, _, Vec<Stat>) =
        match (row.cloud_progress.as_ref(), amount.as_ref()) {
            (None, _) => (
                "下载中",
                tone(),
                Big::none(),
                "连接 PikPak".to_owned(),
                0.,
                0,
                Vec::new(),
            ),
            (Some(CloudProgress::Remote { phase, percent }), _) => {
                let share = f32::from(*percent) / 100.;
                let (state, color, line) = match phase {
                    CloudPhase::Queued => ("网盘排队", dim(), "PikPak 收下了，在排队"),
                    CloudPhase::Running => ("网盘在下", dim(), "PikPak 在下，下完后取回本机"),
                    CloudPhase::Paused => {
                        notes.push(Note::warn(
                            "在 PikPak 的网页或 App 里被暂停了，恢复后才接着下",
                        ));
                        ("网盘暂停", theme::warn(), "等你在 PikPak 里恢复")
                    }
                };
                (
                    state,
                    color,
                    Big::percent(share),
                    line.to_owned(),
                    share,
                    1,
                    Vec::new(),
                )
            }
            (Some(CloudProgress::Listing), _) => (
                "列文件",
                tone(),
                Big::none(),
                "PikPak 下完了，列出文件".to_owned(),
                0.,
                2,
                Vec::new(),
            ),
            (Some(CloudProgress::Skipped { output, .. }), _) => (
                "取回中",
                tone(),
                Big::percent(fraction),
                format!("网盘上删了 {}，跳过", output.display()),
                fraction,
                3,
                Vec::new(),
            ),
            (Some(CloudProgress::Fetching { index, count, .. }), Some(amount)) => (
                "取回中",
                tone(),
                Big::percent(fraction),
                format!("{}{}", which(*index, *count), taken(amount)),
                fraction,
                3,
                vec![
                    stats::download_speed(row, around.now),
                    stats::left_bytes(
                        row,
                        around.now,
                        amount.total.map(|total| total.saturating_sub(amount.bytes)),
                    ),
                    file(*index, *count),
                ],
            ),
            (Some(CloudProgress::Verifying { index, count, .. }), Some(amount)) => (
                "校验中",
                tone(),
                Big::percent(fraction),
                format!("{}按 GCID 校验 · {}", which(*index, *count), taken(amount)),
                fraction,
                4,
                vec![file(*index, *count)],
            ),
            (Some(CloudProgress::Fetching { .. } | CloudProgress::Verifying { .. }), None) => {
                unreachable!("取回与校验的进度总能算出字节数")
            }
        };
    let mut cells = cells;
    cells.push(stats::saved_to(row, around));
    Scene {
        readout: Readout {
            state: state.into(),
            tone: color,
            big,
            line,
        },
        mode: Mode::Downloading {
            progress: shown,
            speed,
        },
        steps: steps::running(row, steps::sequence(&STAGES, at)),
        stats: cells,
        notes,
        diagnose: false,
        disc: super::DiscAt::STAGE,
        choosing: None,
        acts: running_acts(),
    }
}

/// 网盘那边的进度用的颜色：比本机的暗一档。
fn dim() -> gpui_kit::Hsla {
    theme::alpha(theme::accent(), 0.6)
}
