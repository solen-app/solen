//! 下载中 · 文件：盘里写百分比与已下 / 总量（服务器没给出大小时只写已下）；读数为速度、剩余、连接数与保存到；
//! 最后把下好的内容装成输出文件（不联网）。

use hs_dlx_scene::Mode;
use hs_m3u8_core::Stage;

use super::{Around, Big, Readout, Scene, running_acts, stats, steps, tone};
use crate::format;
use crate::tasks::{FileAmount, Row};
use crate::widgets::Stat;

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let progress = row.file_progress.as_ref();
    let writing = progress.is_some_and(|p| p.stage == Stage::Writing);
    let amount = FileAmount::of(row).filter(|_| progress.is_some_and(|p| p.limit > 0));
    let fraction = amount.as_ref().and_then(FileAmount::fraction);
    let speed = row.rate.bytes_per_second(around.now);
    let (state, big, line) = match (&amount, writing) {
        (_, true) => ("装成文件", Big::percent(1.), "不联网".to_owned()),
        (None, false) => ("下载中", Big::none(), "连接服务器".to_owned()),
        (Some(amount), false) => {
            let resume = if row.resumable() {
                ""
            } else {
                " · 中断后要从头下"
            };
            match amount.total {
                Some(total) => (
                    "下载中",
                    Big::percent(fraction.unwrap_or(0.)),
                    format!(
                        "{} / {}{resume}",
                        format::bytes(amount.bytes),
                        format::bytes(total)
                    ),
                ),
                None => (
                    "下载中",
                    Big::bytes(amount.bytes),
                    format!("服务器没给出大小{resume}"),
                ),
            }
        }
    };
    let stats = match (progress, &amount, writing) {
        (Some(progress), Some(amount), false) => vec![
            stats::download_speed(row, around.now),
            stats::left_bytes(
                row,
                around.now,
                amount.total.map(|total| total.saturating_sub(amount.bytes)),
            ),
            Stat::new("连接", progress.connections.to_string())
                .unit(format!("/ {}", progress.limit)),
            stats::saved_to(row, around),
        ],
        _ => vec![stats::saved_to(row, around)],
    };
    Scene {
        readout: Readout {
            state: state.into(),
            tone: tone(),
            big,
            line,
        },
        mode: Mode::Downloading {
            progress: if writing { 1. } else { fraction.unwrap_or(0.) },
            speed,
        },
        steps: steps::running(
            row,
            steps::sequence(&["下载", "装成文件"], usize::from(writing)),
        ),
        stats,
        notes: Vec::new(),
        diagnose: false,
        disc: super::DiscAt::STAGE,
        choosing: None,
        acts: running_acts(),
    }
}
