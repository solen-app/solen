//! 排队中的任务（稿 Q2）：等待下载名额；圆盘照暂停但更暗、不动，盘内写第几位与原因。

use solen_app::Kind;
use solen_scene::Mode;

use super::{Around, Big, Readout, Scene, stats, steps};
use crate::tasks::{Amount, FileAmount, Row};
use crate::widgets::{Stat, Step};
use crate::{format, theme};

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let rank = around.queue_rank.unwrap_or(1);
    let ahead = rank.saturating_sub(1);
    let max = around.max_concurrent;
    let progress = queued_share(row);
    let size_stat = estimated_size(row)
        .map(|bytes| stats::bytes(tr!("预计大小", "預計大小", "Size"), bytes))
        .unwrap_or_else(|| Stat::new(tr!("预计大小", "預計大小", "Size"), "—"));
    let speed_stat = Stat::new(tr!("速度", "速度", "Speed"), "—").speed_limit(row.task.speed_limit);
    let source_stat = Stat::text(
        tr!("来源", "來源", "Source"),
        format::source(&row.task.spec.url),
    );
    let saved_stat = stats::saved_to(row, around);
    let mut stages = vec![(tr!("排队", "排隊", "Queued"), Step::Now)];
    for stage in steps::stages(row) {
        stages.push((stage, Step::Waiting));
    }
    if around.checksum_enabled && !matches!(row.task.spec.kind, Kind::Torrent(_)) {
        stages.push((tr!("校验", "驗證", "Verify"), Step::Waiting));
    }
    Scene {
        stats: vec![size_stat, speed_stat, source_stat, saved_stat],
        ..Scene::new(
            Readout {
                state: tr!("排队中", "排隊中", "Queued").into(),
                tone: theme::ink_2(),
                big: Big::Phrase(tr_format!("第 {rank} 位", "第 {rank} 位", "#{rank}")),
                line: tr_format!(
                    "同时下载 {max} 个 · 前面 {ahead} 个",
                    "同時下載 {max} 個 · 前面 {ahead} 個",
                    "Concurrent limit {max} · {ahead} ahead"
                ),
            },
            Mode::Queued { progress },
            steps::running(row, stages),
        )
    }
}

fn queued_share(row: &Row) -> f32 {
    if let Some(amount) = Amount::of(row) {
        return amount.fraction();
    }
    FileAmount::of(row)
        .and_then(|amount| amount.fraction())
        .unwrap_or(0.)
}

fn estimated_size(row: &Row) -> Option<u64> {
    if let Some(amount) = FileAmount::of(row) {
        return amount.total.or((amount.bytes > 0).then_some(amount.bytes));
    }
    if let Some(file) = row.task.spec.file() {
        return file.expected.length;
    }
    Amount::of(row)
        .filter(|amount| amount.bytes > 0)
        .map(|amount| amount.bytes)
}
