//! 完成与做种。

use std::path::Path;

use solen_app::{Seeding, TorrentPhase};
use solen_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, stats, steps, stopped};
use crate::tasks::{Disk, Row, finished_text, main_output};
use crate::widgets::{Stat, Step};
use crate::{clock, format, theme};

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let result = row.task.result.as_ref();
    let mut cells = Vec::new();
    if let Some(result) = result {
        cells.extend(
            result.duration.map(|duration| {
                Stat::new(tr!("时长", "時長", "Duration"), format::clock(duration))
            }),
        );
        cells.push(stats::bytes(tr!("大小", "大小", "Size"), result.bytes));
        cells.extend(result.resolution.map(|(width, height)| {
            Stat::new(
                tr!("画面", "畫面", "Resolution"),
                format!("{width}×{height}"),
            )
        }));
    }
    let output = main_output(&row.task.spec).map(Path::to_path_buf);
    cells.extend(output.map(|output| {
        Stat::text(
            tr!("保存为", "儲存為", "Saved as"),
            format::path(&output, around.home),
        )
    }));
    let mut notes = Vec::new();
    // 存储里没有完成时刻的（0.6.0 之前完成的）不写
    if let Some(at) = row.task.finished_at.and_then(clock::day) {
        notes.push(Note::plain(if row.task.active.is_zero() {
            tr_format!("{at} 完成", "{at} 完成", "Completed {at}")
        } else {
            tr_format!(
                "{at} 完成 · 用时 {}",
                "{at} 完成 · 用時 {}",
                "Completed {at} · Took {}",
                format::duration(row.task.active)
            )
        }));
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
    if row.present.as_ref().is_some_and(|at| at.shown.is_none()) {
        notes.push(Note::warn(tr!(
            "文件已不在原处",
            "檔案已不在原處",
            "File no longer at this location"
        )));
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
                    |result| finished_text(&row.task.spec, result),
                ),
            },
            Mode::Done,
            steps::finished(row, &after),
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
