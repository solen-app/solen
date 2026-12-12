//! 操作一行左边的信号：最近的两条，新的在上；要留意与失败级别的用警告色、可复制。

use gpui_kit::Div;

use crate::signals::Level;
use crate::tasks::Row;
use crate::widgets::{self, Line};

/// 舞台上显示几条信号。
const SHOWN: usize = 2;

pub fn record(row: &Row) -> Div {
    widgets::record(
        "stage-signal",
        row.signals.iter().rev().take(SHOWN).map(|signal| Line {
            at: signal
                .at
                .clone()
                .unwrap_or_else(|| tr!("上次", "上次", "Previous").to_owned())
                .into(),
            text: signal.message.text().into(),
            repeat: signal.repeat,
            warn: signal.level != Level::Info,
        }),
    )
}
