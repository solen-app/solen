//! 完成与做种。

use std::path::Path;

use hs_dlx_app::{Seeding, TorrentPhase};
use hs_dlx_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, stats, steps, stopped};
use crate::tasks::{Disk, Row, finished_text, main_output};
use crate::widgets::{Stat, Step};
use crate::{clock, format, theme};

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let result = row.task.result.as_ref();
    let mut cells = Vec::new();
    if let Some(result) = result {
        cells.extend(
            result
                .duration
                .map(|duration| Stat::new("时长", format::clock(duration))),
        );
        cells.push(stats::bytes("大小", result.bytes));
        cells.extend(
            result
                .resolution
                .map(|(width, height)| Stat::new("画面", format!("{width}×{height}"))),
        );
    }
    let output = main_output(&row.task.spec).map(Path::to_path_buf);
    cells.extend(output.map(|output| Stat::text("保存为", format::path(&output, around.home))));
    let mut notes = Vec::new();
    // 存储里没有完成时刻的（0.6.0 之前完成的）不写
    if let Some(at) = row.task.finished_at.and_then(clock::day) {
        notes.push(Note::plain(if row.task.active.is_zero() {
            format!("{at} 完成")
        } else {
            format!("{at} 完成 · 用时 {}", format::duration(row.task.active))
        }));
    }
    let skipped = match &row.disk {
        Disk::Cloud(files) => files.iter().filter(|file| file.skipped).count(),
        _ => 0,
    };
    if skipped > 0 {
        notes.push(Note::warn(format!(
            "{skipped} 个文件已从网盘删除，没有取回"
        )));
    }
    if row.present.as_ref().is_some_and(|at| at.shown.is_none()) {
        notes.push(Note::warn("文件已不在原处"));
    }
    let big = match result {
        Some(result) => result
            .duration
            .map_or_else(|| Big::bytes(result.bytes), stopped::time),
        None => Big::Phrase("下载完成".to_owned()),
    };
    Scene {
        stats: cells,
        notes,
        ..Scene::new(
            Readout {
                state: "已完成".into(),
                tone: theme::ink_2(),
                big,
                line: result.map_or_else(
                    || row.file_name.clone(),
                    |result| finished_text(&row.task.spec, result),
                ),
            },
            Mode::Done,
            steps::finished(row, &[("完成", Step::Done)]),
        )
    }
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
            format!("分享率 · 已上传 {}", format::bytes(progress.uploaded)),
        ),
        (Some(progress), None) => match progress.phase {
            TorrentPhase::Checking { progress: share } => {
                (Big::percent(share), "校验已下载的文件".to_owned())
            }
            _ => (Big::none(), "加入 BT 会话".to_owned()),
        },
        (None, _) => (Big::none(), "加入 BT 会话".to_owned()),
    };
    let upload = uploading.map_or(0., |progress| progress.upload_rate as f64);
    let mut cells = Vec::new();
    if let Some(progress) = uploading {
        cells.push(stats::speed("上传", upload, None));
        // 两边都下完了的节点互相断开（libtorrent 的 close_redundant_connections），连着的都是在下的
        cells.push(Stat::new("节点", progress.peers.to_string()));
        cells.push(Stat::new(
            "已做种",
            format::duration(std::time::Duration::from_secs(progress.seeding_seconds)),
        ));
    }
    cells.extend(
        around
            .seeding
            .map(|seeding| Stat::text("停止条件", until(seeding))),
    );
    let mut notes = Vec::new();
    if let Some(problem) = progress.and_then(|progress| progress.proxy_problem.as_ref()) {
        notes.push(Note::warn(format!("BT 代理：{problem}")));
    }
    if let Some(error) = progress.and_then(|progress| progress.tracker_error.as_ref()) {
        notes.push(Note::warn(format!("tracker 报错：{error}")));
    }
    Scene {
        stats: cells,
        notes,
        diagnose: true,
        ..Scene::new(
            Readout {
                state: "做种中".into(),
                tone: theme::deep(),
                big,
                line,
            },
            Mode::Seeding { upload },
            steps::finished(row, &[("做种", Step::Now)]),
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
        return "下载完成后停止".to_owned();
    };
    let ratio =
        ratio_percent.map(|percent| format!("分享率 {:.1}", f64::from(percent.get()) / 100.));
    let time = minutes.map(|minutes| {
        let minutes = minutes.get();
        if minutes % 60 == 0 {
            format!("{} 小时", minutes / 60)
        } else {
            format!("{minutes} 分钟")
        }
    });
    let parts: Vec<String> = ratio.into_iter().chain(time).collect();
    if parts.is_empty() {
        "手动停止".to_owned()
    } else {
        parts.join(" 或 ")
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use hs_dlx_app::{Finished, Status};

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
            resolution: Some((1920, 1080)),
        });
        let seen = scene(&done, &around());
        assert_eq!(number(&seen), "48:12");
        assert_eq!(seen.readout.line, "MP4 · 1920×1080 · 1.4 GB");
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
}
