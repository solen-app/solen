//! 下载中 · HLS（点播）：盘里写百分比与片数、已下的大小；读数为速度、剩余、分片与保存到；下完写出 MP4 或本地 HLS
//! （不联网），写出时按写了的文件数。

use hs_m3u8_core::Stage;
use solen_scene::Mode;

use super::{Around, Big, Readout, Scene, stats, steps, tone};
use crate::format;
use crate::tasks::{Amount, Output, Row};

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let amount = Amount::of(row).unwrap_or_default();
    let stage = row.progress.as_ref().map_or(Stage::Preparing, |p| p.stage);
    let speed = row.rate.bytes_per_second(around.now);
    let writing = row.writing();
    let written = row.written_share();
    let audio_only = row.task.spec.hls().is_some_and(|hls| hls.audio_only);
    let last = match writing
        .map(|(output, _)| output)
        .or(row.task.spec.hls().map(|hls| match hls.output {
            solen_app::OutputSpec::Hls(_) => Output::Hls,
            solen_app::OutputSpec::Matroska(_) => Output::Matroska,
            solen_app::OutputSpec::Mp4(_) | solen_app::OutputSpec::Both { .. } => Output::Mp4,
        })) {
        Some(Output::Hls) => tr!("写出本地 HLS", "輸出本地 HLS", "Save local HLS"),
        Some(Output::Matroska) if audio_only => tr!("写出 MKA", "輸出 MKA", "Save MKA"),
        Some(Output::Matroska) => tr!("写出 MKV", "輸出 MKV", "Save MKV"),
        Some(Output::Mp4) | None if audio_only => tr!("写出 M4A", "輸出 M4A", "Save M4A"),
        Some(Output::Mp4) | None => tr!("写出 MP4", "輸出 MP4", "Save MP4"),
    };
    let (state, big, line, fraction) = if let Some(written) = written {
        let line = writing.map_or_else(
            || tr!("不联网", "不聯網", "Offline").to_owned(),
            |(_, count)| {
                tr_format!(
                    "已写 {} / {} 个文件 · 不联网",
                    "已寫 {} / {} 個檔案 · 不聯網",
                    "Files saved · {} / {} · Offline",
                    count.done,
                    count.total
                )
            },
        );
        (last, Big::percent(written), line, written)
    } else if row.task.write_only {
        // 核心报出进度之前按停下时知道的
        let recorded = amount.duration.max(row.recorded_before_writing);
        (
            tr!("准备写出", "準備輸出", "Preparing to save"),
            super::stopped::time(recorded),
            tr!(
                "不联网，写出已录的内容",
                "不聯網，輸出已錄的內容",
                "Saving recording offline"
            )
            .to_owned(),
            0.,
        )
    } else if stage == Stage::Preparing || amount.total == 0 {
        (
            tr!("下载中", "下載中", "Downloading"),
            Big::none(),
            tr!("拉取播放列表", "拉取播放清單", "Fetching playlist").to_owned(),
            0.,
        )
    } else {
        let line = tr_format!(
            "{} / {} 片 · {}",
            "{} / {} 片 · {}",
            "Segments · {} / {} · {}",
            amount.done,
            amount.total,
            format::bytes(amount.bytes)
        );
        (
            tr!("下载中", "下載中", "Downloading"),
            Big::percent(amount.fraction()),
            line,
            amount.fraction(),
        )
    };
    let segments = stats::count(
        tr!("分片", "分片", "Segment"),
        amount.done,
        (amount.total > 0).then_some(amount.total),
    );
    let stats = if written.is_some() {
        vec![
            stats::bytes(tr!("已下载", "已下載", "Downloaded"), amount.bytes),
            segments,
            stats::saved_to(row, around),
        ]
    } else if amount.total > 0 {
        vec![
            stats::download_speed(row, around.now),
            stats::left_time(
                row.rate
                    .remaining(around.now, amount.total.saturating_sub(amount.done)),
            ),
            segments,
            stats::saved_to(row, around),
        ]
    } else {
        vec![stats::saved_to(row, around)]
    };
    Scene {
        stats,
        ..Scene::new(
            Readout {
                state: state.into(),
                tone: tone(),
                big,
                line,
            },
            Mode::Downloading {
                progress: fraction,
                speed,
            },
            steps::running(
                row,
                steps::sequence(
                    &[steps::stages(row)[0], last],
                    usize::from(written.is_some()),
                ),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::{FileCount, Progress, SegmentCounts, Stage, Writing};
    use solen_app::Status;

    use super::*;
    use crate::stage::testing::around;
    use crate::tasks::sample::row;

    /// 写出时盘里按写了的文件数（向下取整，没写完不写 100%），步骤条走到写出。
    #[test]
    fn writing_shows_the_written_share() {
        let mut writing = row(Status::Running, false, Some(10));
        writing.progress = Some(Progress {
            stage: Stage::Writing,
            segments: SegmentCounts {
                done: 10,
                total: 10,
                ..SegmentCounts::default()
            },
            writing: Some(Writing {
                merged: Some(FileCount {
                    done: 159,
                    total: 160,
                }),
                hls: None,
            }),
            ..Progress::default()
        });
        let scene = scene(&writing, &around());
        assert_eq!(scene.readout.state.as_ref(), "写出 MP4");
        assert!(matches!(
            &scene.readout.big,
            Big::Figure { number, .. } if number == "99"
        ));
        assert_eq!(scene.readout.line, "已写 159 / 160 个文件 · 不联网");
        let now = scene
            .steps
            .iter()
            .find(|(_, step)| *step == crate::widgets::Step::Now)
            .map(|(text, _)| text.to_string());
        assert_eq!(now.as_deref(), Some("写出 MP4"));
    }
}
