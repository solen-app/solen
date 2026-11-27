//! 下载中 · 网页视频：先重新解析（取新的直链），网站要求时等到它允许的时刻；再一路一路地下（视频与音频分开时各一
//! 路），最后合并（不联网）。盘里按各路字节的合计；读数为速度、剩余、在下哪一路与保存到。

use hs_dlx_app::WebProgress;
use hs_dlx_scene::Mode;

use super::{Around, Big, Readout, Scene, running_acts, stats, steps, tone};
use crate::format;
use crate::tasks::{FileAmount, Row};
use crate::widgets::Stat;

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let progress = row.web_progress.as_ref();
    let amount = FileAmount::of(row);
    let fraction = amount.as_ref().and_then(FileAmount::fraction);
    let speed = row.rate.bytes_per_second(around.now);
    let parts = match progress {
        Some(WebProgress::Fetching { parts, .. }) => *parts,
        _ => 0,
    };
    // 各路分开时视频一路在先、音频在后（见服务的网页视频任务）
    let lanes: &[&'static str] = if parts > 1 {
        &["解析网页", "下视频", "下音频", "合并"]
    } else {
        &["解析网页", "下载", "合并"]
    };
    let at = match progress {
        None | Some(WebProgress::Resolving | WebProgress::Waiting { .. }) => 0,
        Some(WebProgress::Fetching { part, .. }) => 1 + part,
        Some(WebProgress::Merging { .. }) => lanes.len() - 1,
    };
    let bytes = |amount: &FileAmount| match amount.total {
        Some(total) => format!("{} / {}", format::bytes(amount.bytes), format::bytes(total)),
        None => format::bytes(amount.bytes),
    };
    let (state, big, line) = match (progress, &amount) {
        (None | Some(WebProgress::Resolving), _) => {
            ("下载中", Big::none(), "重新解析网页，取下载地址".to_owned())
        }
        (Some(WebProgress::Waiting { until }), _) => {
            let at = crate::clock::local(*until, "%H:%M:%S").unwrap_or_default();
            (
                "下载中",
                Big::none(),
                format!("网站要求等到 {at} 才能开始下"),
            )
        }
        (Some(WebProgress::Merging { .. }), Some(amount)) => (
            "合并中",
            Big::percent(fraction.unwrap_or(0.)),
            format!("不联网 · {}", bytes(amount)),
        ),
        (Some(WebProgress::Fetching { .. }), Some(amount)) => (
            "下载中",
            fraction.map_or_else(|| Big::bytes(amount.bytes), Big::percent),
            bytes(amount),
        ),
        (Some(WebProgress::Fetching { .. } | WebProgress::Merging { .. }), None) => {
            unreachable!("在运行的网页视频任务下载与合并时总能算出字节数")
        }
    };
    let stats = match (progress, &amount) {
        (Some(WebProgress::Fetching { part, parts, .. }), Some(amount)) => vec![
            stats::download_speed(row, around.now),
            stats::left_bytes(
                row,
                around.now,
                amount.total.map(|total| total.saturating_sub(amount.bytes)),
            ),
            Stat::new("在下", lanes[1 + part]).unit(format!("第 {} / {parts} 路", part + 1)),
            stats::saved_to(row, around),
        ],
        (Some(WebProgress::Merging { .. }), Some(amount)) => {
            vec![
                stats::bytes("已写", amount.bytes),
                stats::saved_to(row, around),
            ]
        }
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
            progress: fraction.unwrap_or(0.),
            speed,
        },
        steps: web_steps(row, lanes, at),
        stats,
        notes: Vec::new(),
        diagnose: false,
        disc: super::DiscAt::STAGE,
        choosing: None,
        acts: running_acts(),
    }
}

/// 步骤条：准备时走过的，加上下载的各步（第 `at` 步正在走）；走过的里已有解析网页时去掉那一项，解析只写在下载的
/// 各步里（开始下载时会重新解析）。
fn web_steps(row: &Row, lanes: &[&'static str], at: usize) -> Vec<steps::Item> {
    let mut items = steps::running(row, steps::sequence(lanes, at));
    let walked = items.len() - lanes.len();
    if let Some(index) = items[..walked]
        .iter()
        .position(|(text, _)| text.as_ref() == lanes[0])
    {
        items.remove(index);
    }
    items
}
