//! 下载中 · 文件：盘里写百分比与已下 / 总量（服务器没给出大小时只写已下）；读数为速度、剩余、连接数与保存到；
//! 最后把下好的内容装成输出文件（不联网）。

use hs_m3u8_core::Stage;
use solen_scene::Mode;

use super::{Around, Big, Readout, Scene, stats, steps, tone};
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
        (_, true) => (
            tr!("写入文件", "寫入檔案", "Saving file"),
            Big::percent(1.),
            tr!("不联网", "不聯網", "Offline").to_owned(),
        ),
        (None, false) => (
            tr!("下载中", "下載中", "Downloading"),
            Big::none(),
            tr!("连接服务器", "連接伺服器", "Connecting").to_owned(),
        ),
        (Some(amount), false) => {
            let resume = if row.resumable() {
                ""
            } else {
                tr!(" · 不支持续传", " · 不支援續傳", " · Cannot resume")
            };
            match amount.total {
                Some(total) => (
                    tr!("下载中", "下載中", "Downloading"),
                    Big::percent(fraction.unwrap_or(0.)),
                    format!(
                        "{} / {}{resume}",
                        format::bytes(amount.bytes),
                        format::bytes(total)
                    ),
                ),
                None => (
                    tr!("下载中", "下載中", "Downloading"),
                    Big::bytes(amount.bytes),
                    tr_format!(
                        "服务器未提供大小{resume}",
                        "伺服器未提供大小{resume}",
                        "Size unavailable{resume}"
                    ),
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
            Stat::new(
                tr!("连接", "連接", "Connections"),
                progress.connections.to_string(),
            )
            .unit(format!("/ {}", progress.limit)),
            stats::saved_to(row, around),
        ],
        _ => vec![stats::saved_to(row, around)],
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
                progress: if writing { 1. } else { fraction.unwrap_or(0.) },
                speed,
            },
            steps::running(
                row,
                steps::sequence(
                    &[
                        tr!("下载", "下載", "Download"),
                        tr!("写入文件", "寫入檔案", "Saving file"),
                    ],
                    usize::from(writing),
                ),
            ),
        )
    }
}
