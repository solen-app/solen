//! 读数里各种任务共用的几格：速度（带最近 60 秒的折线）、剩余、保存到。

use std::time::{Duration, Instant};

use crate::tasks::{Row, folder};
use crate::widgets::Stat;
use crate::{format, stage::Around};

/// 把 [`format::bytes`] 的结果（`1.2 GB`）分成数与单位。
pub fn split(text: String) -> (String, String) {
    match text.split_once(' ') {
        Some((number, unit)) => (number.to_owned(), unit.to_owned()),
        None => (text, String::new()),
    }
}

/// 一格字节数（`已下 1.2` `GB`）。
pub fn bytes(label: &'static str, bytes: u64) -> Stat {
    let (number, unit) = split(format::bytes(bytes));
    Stat::new(label, number).unit(unit)
}

/// 一格速度：`speed` 为字节每秒；`history` 时下面画最近 60 秒的折线。
pub fn speed(label: &'static str, speed: f64, history: Option<Vec<f64>>) -> Stat {
    let (number, unit) = split(format::bytes(speed.max(0.) as u64));
    let stat = Stat::new(label, number).unit(format!("{unit}/s"));
    match history {
        Some(history) => stat.history(history),
        None => stat,
    }
}

/// 下载速度：按这一行最近几秒的进度算，下面是最近 60 秒的折线；非直播任务带上单任务限速入口。
pub fn download_speed(row: &Row, now: Instant) -> Stat {
    let stat = speed(
        tr!("速度", "速度", "Speed"),
        row.rate.bytes_per_second(now),
        Some(row.rate.history(now).to_vec()),
    );
    if row.task.spec.is_live() {
        stat
    } else {
        stat.speed_limit(row.task.speed_limit)
    }
}

/// 剩余：还剩 `left` 字节，按此刻的下载速度估；不知道剩多少或速度为 0 时写「—」。
pub fn left_bytes(row: &Row, now: Instant, left: Option<u64>) -> Stat {
    let speed = row.rate.bytes_per_second(now);
    left_time(
        left.filter(|_| speed > 0.)
            .map(|left| Duration::from_secs_f64(left as f64 / speed)),
    )
}

/// 剩余：`left` 为估出的时长；估不出时写「—」。
pub fn left_time(left: Option<Duration>) -> Stat {
    Stat::new(
        tr!("剩余", "剩餘", "Time left"),
        left.map_or_else(|| "—".to_owned(), format::duration),
    )
}

/// 保存到：输出所在的目录（主目录缩写成 `~`）。
pub fn saved_to(row: &Row, around: &Around<'_>) -> Stat {
    Stat::text(
        tr!("保存到", "儲存到", "Save to"),
        format::path(&folder(&row.task.spec), around.home),
    )
}

/// 已完成的与合计（`354` `/ 480`）；不知道合计时只写已完成的。
pub fn count(label: &'static str, done: usize, total: Option<usize>) -> Stat {
    let stat = Stat::new(label, done.to_string());
    match total {
        Some(total) => stat.unit(format!("/ {total}")),
        None => stat,
    }
}
