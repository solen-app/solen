//! 下载中 · 云离线：提交给网盘、网盘下载、列出文件、取回本机、按 GCID 校验。网盘在下时盘里是网盘报的百分比（状态
//! 小字暗一档，与之后本机的百分比分开），取回与校验时是本机按字节的百分比；取回时的读数同文件任务。

use solen_app::{CloudPhase, CloudProgress};
use solen_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, files, stats, steps, tone};
use crate::tasks::{FileAmount, Row};
use crate::widgets::Stat;
use crate::{format, theme};

/// 云离线的各步。
pub(super) fn stages() -> [&'static str; 5] {
    [
        tr!("提交", "提交", "Submit"),
        tr!("网盘下载", "雲端硬碟下載", "Cloud download"),
        tr!("读取文件列表", "讀取檔案清單", "List files"),
        tr!("取回", "取回", "Fetch"),
        tr!("校验", "驗證", "Verify"),
    ]
}

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let speed = row.rate.bytes_per_second(around.now);
    let amount = FileAmount::of(row);
    let fraction = amount.as_ref().and_then(FileAmount::fraction).unwrap_or(0.);
    let which = |index: usize, count: usize| {
        if count > 1 {
            tr_format!(
                "第 {} / {count} 个文件 · ",
                "第 {} / {count} 個檔案 · ",
                "File {} / {count} · ",
                index + 1
            )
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
    let file = |index: usize, count: usize| {
        stats::count(tr!("文件", "檔案", "File"), index + 1, Some(count))
    };
    let mut notes = Vec::new();
    let (state, color, big, line, shown, at, cells): (_, _, _, _, _, _, Vec<Stat>) =
        match (row.cloud_progress.as_ref(), amount.as_ref()) {
            (None, _) => (
                tr!("下载中", "下載中", "Downloading"),
                tone(),
                Big::none(),
                tr!(
                    "连接云离线服务",
                    "連接雲離線服務",
                    "Connecting to cloud service"
                )
                .to_owned(),
                0.,
                0,
                Vec::new(),
            ),
            (Some(CloudProgress::Remote { phase, percent }), _) => {
                let share = f32::from(*percent) / 100.;
                let (state, color, line) = match phase {
                    CloudPhase::Queued => (
                        tr!("网盘排队", "雲端硬碟排隊", "Queued in cloud"),
                        dim(),
                        tr!(
                            "云端已接受，正在排队",
                            "雲端已接受，正在排隊",
                            "Queued in cloud"
                        ),
                    ),
                    CloudPhase::Running => (
                        tr!("网盘下载中", "雲端硬碟下載中", "Cloud download"),
                        dim(),
                        tr!(
                            "云端正在离线下载，完成后取回本机",
                            "雲端正在離線下載，完成後取回本機",
                            "Downloading in cloud before transfer"
                        ),
                    ),
                    CloudPhase::Paused => {
                        notes.push(Note::warn(tr!(
                            "已在云端暂停，恢复后继续",
                            "已在雲端暫停，恢復後繼續",
                            "Paused in cloud. Resume there to continue."
                        )));
                        (
                            tr!("网盘已暂停", "雲端硬碟已暫停", "Cloud paused"),
                            theme::warn(),
                            tr!(
                                "请在云端网盘中恢复",
                                "請在雲端硬碟中恢復",
                                "Resume in cloud storage"
                            ),
                        )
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
                tr!("读取文件列表", "讀取檔案清單", "List files"),
                tone(),
                Big::none(),
                tr!(
                    "云端离线完成，读取文件列表",
                    "雲端離線完成，讀取檔案清單",
                    "Cloud download complete. Listing files…"
                )
                .to_owned(),
                0.,
                2,
                Vec::new(),
            ),
            (Some(CloudProgress::Skipped { output, .. }), _) => (
                tr!("取回中", "取回中", "Fetching"),
                tone(),
                Big::percent(fraction),
                tr_format!(
                    "{} 已从网盘删除，跳过",
                    "{} 已從雲端硬碟刪除，跳過",
                    "{} removed from cloud storage. Skipping.",
                    output.display()
                ),
                fraction,
                3,
                Vec::new(),
            ),
            (Some(CloudProgress::Fetching { index, count, .. }), Some(amount)) => (
                tr!("取回中", "取回中", "Fetching"),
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
                tr!("校验中", "驗證中", "Verifying"),
                tone(),
                Big::percent(fraction),
                tr_format!(
                    "{}按 GCID 校验 · {}",
                    "{}按 GCID 驗證 · {}",
                    "{}Checking GCID · {}",
                    which(*index, *count),
                    taken(amount)
                ),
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
        stats: cells,
        notes,
        files: files::lines(row),
        ..Scene::new(
            Readout {
                state: state.into(),
                tone: color,
                big,
                line,
            },
            Mode::Downloading {
                progress: shown,
                speed,
            },
            steps::running(row, steps::sequence(&stages(), at)),
        )
    }
}

/// 网盘那边的进度用的颜色：比本机的暗一档。
fn dim() -> gpui_kit::Hsla {
    theme::alpha(theme::accent(), 0.6)
}
