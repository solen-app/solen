//! 下载中 · HLS（点播）：盘里写百分比与片数、已下的大小；读数为速度、剩余、分片与保存到；下完写出 MP4 或本地 HLS
//! （不联网），写出时按写了的文件数。

use hs_dlx_scene::Mode;
use hs_m3u8_core::Stage;

use super::{Around, Big, Readout, Scene, stats, steps, tone};
use crate::format;
use crate::tasks::{Amount, Output, Row};

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let amount = Amount::of(row).unwrap_or_default();
    let stage = row.progress.as_ref().map_or(Stage::Preparing, |p| p.stage);
    let speed = row.rate.bytes_per_second(around.now);
    let writing = row.writing();
    let written = row.written_share();
    let last = match writing
        .map(|(output, _)| output)
        .or(row.task.spec.hls().map(|hls| match hls.output {
            hs_dlx_app::OutputSpec::Hls(_) => Output::Hls,
            hs_dlx_app::OutputSpec::Mp4(_) | hs_dlx_app::OutputSpec::Both { .. } => Output::Mp4,
        })) {
        Some(Output::Hls) => "写出本地 HLS",
        Some(Output::Mp4) | None => "写出 MP4",
    };
    let (state, big, line, fraction) = if let Some(written) = written {
        let line = writing.map_or_else(
            || "不联网".to_owned(),
            |(_, count)| format!("已写 {} / {} 个文件 · 不联网", count.done, count.total),
        );
        (last, Big::percent(written), line, written)
    } else if row.task.write_only {
        // 核心报出进度之前按停下时知道的
        let recorded = amount.duration.max(row.recorded_before_writing);
        (
            "准备写出",
            super::stopped::time(recorded),
            "不联网，写出已录的内容".to_owned(),
            0.,
        )
    } else if stage == Stage::Preparing || amount.total == 0 {
        ("下载中", Big::none(), "拉取播放列表".to_owned(), 0.)
    } else {
        let line = format!(
            "{} / {} 片 · {}",
            amount.done,
            amount.total,
            format::bytes(amount.bytes)
        );
        (
            "下载中",
            Big::percent(amount.fraction()),
            line,
            amount.fraction(),
        )
    };
    let segments = stats::count(
        "分片",
        amount.done,
        (amount.total > 0).then_some(amount.total),
    );
    let stats = if written.is_some() {
        vec![
            stats::bytes("已下载", amount.bytes),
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
    use hs_dlx_app::Status;
    use hs_m3u8_core::{FileCount, Progress, SegmentCounts, Stage, Writing};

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
                mp4: Some(FileCount {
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
