//! 任务的「信号」：比较前后两次进度，得出这期间新发生的、值得告诉人的事。

use std::collections::BTreeMap;
use std::time::Duration;

use hs_m3u8_core::{
    FetchErrorKind, FetchFailure, FileProgress, HttpErrorKind, Progress, Purpose, Retrying, Stage,
};
use solen_app::{CloudPhase, CloudProgress, TorrentPhase, TorrentProgress, WebProgress};

use crate::format;

/// 一条信号的级别：要留意与失败级别的在时间线上用警告色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    /// 重试等自己会恢复的问题
    Warn,
    /// 任务因此停下
    Error,
}

/// 一条带时刻的信号；与上一条相同的不另起一条，只加 `repeat`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    /// 最近一次发生的本地时刻
    pub at: String,
    pub level: Level,
    pub text: String,
    /// 连续发生了几次，至少 1
    pub repeat: usize,
}

/// 每个任务最多留多少条，旧的先丢。
pub const KEEP: usize = 50;

/// 记下一条信号：与最后一条的级别和文字都相同时只加次数、更新时刻。
pub fn push(signals: &mut Vec<Signal>, at: String, level: Level, text: String) {
    if let Some(last) = signals.last_mut()
        && last.level == level
        && last.text == text
    {
        last.repeat += 1;
        last.at = at;
        return;
    }
    signals.push(Signal {
        at,
        level,
        text,
        repeat: 1,
    });
    if signals.len() > KEEP {
        signals.remove(0);
    }
}

/// 从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事。
pub fn between(before: Option<&Progress>, now: &Progress) -> Vec<(Level, String)> {
    let mut found = Vec::new();
    let known_total = before.is_some_and(|b| b.segments.total > 0);
    if !known_total && now.segments.total > 0 {
        let quality = now
            .selected
            .as_ref()
            .map(|s| format!(" · {}", format::variant(&s.variant)))
            .unwrap_or_default();
        let text = match now.stage {
            Stage::Recording => tr_format!(
                "开始录制{quality}",
                "開始錄製{quality}",
                "Recording started{quality}"
            ),
            _ => tr_format!(
                "开始下载{quality} · {} 片",
                "開始下載{quality} · {} 片",
                "Download started{quality} · Segments {}",
                now.segments.total
            ),
        };
        found.push((Level::Info, text));
    }
    if let Some(reason) = &now.merge_unsupported
        && before.is_none_or(|b| b.merge_unsupported.as_ref() != Some(reason))
    {
        found.push((
            Level::Warn,
            tr_format!(
                "录制继续，当前格式无法合并（{reason}）",
                "錄製繼續，目前格式無法合併（{reason}）",
                "Still recording. Cannot merge in this format ({reason})."
            ),
        ));
    }
    for (index, track) in now.tracks.iter().enumerate() {
        if track.unrecorded_tail
            && !before
                .and_then(|b| b.tracks.get(index))
                .is_some_and(|old| old.unrecorded_tail)
        {
            found.push((
                Level::Warn,
                tr_format!(
                    "轨道 {} 的字幕已中断",
                    "軌道 {} 的字幕已中斷",
                    "Subtitles interrupted on track {}",
                    index + 1
                ),
            ));
        }
    }
    let gaps_before = before.map_or(0, |b| b.segments.gap);
    if now.segments.gap > gaps_before {
        found.push((
            Level::Info,
            tr_format!(
                "{} 片被来源标记为缺失，不下载",
                "{} 片被來源標記為缺失，不下載",
                "Segments marked missing by the source and skipped · {}",
                now.segments.gap - gaps_before
            ),
        ));
    }
    found.extend(retries(before.map_or(&[], |b| &b.retrying), &now.retrying));
    // 直播的缺片按本次运行计，新的运行（`before` 为 None）从 0 起；另起会话由钟面的时间线报（它也认得续录时的）
    let failed_before = before.map_or(0, |b| b.segments.failed);
    if now.segments.failed > failed_before {
        found.push((
            Level::Warn,
            tr_format!(
                "{} 片无法获取，无法补录",
                "{} 片無法獲取，無法補錄",
                "Unrecoverable segments · {}",
                now.segments.failed - failed_before
            ),
        ));
    }
    let expired_before = before.map_or(0, |b| b.segments.expired);
    if now.segments.expired > expired_before {
        found.push((
            Level::Warn,
            tr_format!(
                "{} 片在刷新前已过期，无法补录",
                "{} 片在重新整理前已過期，無法補錄",
                "Segments expired before refresh · {}",
                now.segments.expired - expired_before
            ),
        ));
    }
    if now.stage == Stage::Writing && before.is_none_or(|b| b.stage != Stage::Writing) {
        found.push((
            Level::Info,
            tr_format!(
                "{} 片下载完成，开始写出",
                "{} 片下載完成，開始輸出",
                "Downloaded {} segments. Saving…",
                now.segments.done
            ),
        ));
    }
    found
}

/// 文件任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事。
pub fn between_file(before: Option<&FileProgress>, now: &FileProgress) -> Vec<(Level, String)> {
    let mut found = Vec::new();
    if before.is_none_or(|b| b.limit == 0) && now.limit > 0 {
        let text = if now.limit == 1 {
            tr!(
                "开始下载 · 1 个连接（服务器不支持分段或未提供大小）",
                "開始下載 · 1 個連接（伺服器不支援分段或未提供大小）",
                "Using one connection. No range support or file size."
            )
            .to_owned()
        } else {
            tr_format!(
                "开始下载 · 最多 {} 个连接",
                "開始下載 · 最多 {} 個連接",
                "Using up to {} connections",
                now.limit
            )
        };
        found.push((Level::Info, text));
    }
    if let Some(throttled) = &now.throttled
        && before.is_none_or(|b| b.throttled.as_ref() != Some(throttled))
    {
        found.push((
            Level::Warn,
            tr_format!(
                "服务器限制连接数（{}），降到 {} 个",
                "伺服器限制連線數（{}），降到 {} 個",
                "Server limited connections ({}). Reduced to {}.",
                failure(&FetchFailure::Http(throttled.failure.clone())),
                throttled.limit
            ),
        ));
    }
    found.extend(retries(before.map_or(&[], |b| &b.retrying), &now.retrying));
    if now.stage == Stage::Writing && before.is_none_or(|b| b.stage != Stage::Writing) {
        found.push((
            Level::Info,
            tr!(
                "下载完成，写入文件",
                "下載完成，寫入檔案",
                "Download complete. Saving file…"
            )
            .to_owned(),
        ));
    }
    found
}

/// 网页视频任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事：解析网页、等网站允许
/// 开始、开始下第几路、开始合并。
pub fn between_web(before: Option<&WebProgress>, now: &WebProgress) -> Vec<(Level, String)> {
    let line = match (before, now) {
        (Some(WebProgress::Resolving), WebProgress::Resolving) => None,
        (_, WebProgress::Resolving) => {
            Some(tr!("解析网页", "解析網頁", "Resolving page").to_owned())
        }
        (Some(WebProgress::Waiting { .. }), WebProgress::Waiting { .. }) => None,
        (_, WebProgress::Waiting { until }) => {
            let at = crate::clock::local(*until, "%H:%M:%S").unwrap_or_default();
            Some(tr_format!(
                "网站要求等待片头广告，{at} 开始下载",
                "網站要求等待片頭廣告，{at} 開始下載",
                "Waiting for a pre-roll ad. Download starts at {at}."
            ))
        }
        (Some(WebProgress::Fetching { part: was, .. }), WebProgress::Fetching { part, .. })
            if was == part =>
        {
            None
        }
        (_, WebProgress::Fetching { part, parts, .. }) => Some(match (*parts, *part) {
            (1, _) => tr!("开始下载", "開始下載", "Start download").to_owned(),
            (_, 0) => tr!("下载视频", "下載影片", "Downloading video").to_owned(),
            _ => tr!("下载音频", "下載音訊", "Downloading audio").to_owned(),
        }),
        (Some(WebProgress::Merging { .. }), WebProgress::Merging { .. }) => None,
        (_, WebProgress::Merging { .. }) => Some(
            tr!(
                "合并视频与音频",
                "合併影片與音訊",
                "Merging video and audio"
            )
            .to_owned(),
        ),
    };
    line.map(|line| (Level::Info, line)).into_iter().collect()
}

/// 云离线任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事：网盘排队、在下、被暂停、
/// 下完；开始下第几个文件（同一个文件里的照 [`between_file`]）；开始校验。
pub fn between_cloud(before: Option<&CloudProgress>, now: &CloudProgress) -> Vec<(Level, String)> {
    let mut found = Vec::new();
    match now {
        CloudProgress::Remote { phase, .. } => {
            let was = match before {
                Some(CloudProgress::Remote { phase, .. }) => Some(*phase),
                _ => None,
            };
            if was != Some(*phase) {
                let (level, text) = match phase {
                    CloudPhase::Queued => (
                        Level::Info,
                        tr!(
                            "PikPak 已接受，正在排队",
                            "PikPak 已接受，正在排隊",
                            "Queued on PikPak"
                        ),
                    ),
                    CloudPhase::Running => (
                        Level::Info,
                        tr!(
                            "PikPak 正在下载，完成后取回本机",
                            "PikPak 正在下載，完成後取回本機",
                            "Downloading on PikPak before transfer"
                        ),
                    ),
                    CloudPhase::Paused => (
                        Level::Warn,
                        tr!(
                            "离线下载已在 PikPak 中暂停，恢复后继续",
                            "離線下載已在 PikPak 中暫停，恢復後繼續",
                            "Paused on PikPak. Resume there to continue."
                        ),
                    ),
                };
                found.push((level, text.to_owned()));
            }
        }
        CloudProgress::Listing => {
            if before != Some(now) {
                found.push((
                    Level::Info,
                    tr!(
                        "PikPak 下载完成，读取文件列表",
                        "PikPak 下載完成，讀取檔案清單",
                        "PikPak download complete. Listing files…"
                    )
                    .to_owned(),
                ));
            }
        }
        CloudProgress::Fetching {
            index, count, file, ..
        } => {
            let same = match before {
                Some(CloudProgress::Fetching {
                    index: at,
                    file: was,
                    ..
                }) if at == index => Some(was.as_ref()),
                _ => None,
            };
            if same.is_none() && *count > 1 {
                found.push((
                    Level::Info,
                    tr_format!(
                        "取回第 {} / {count} 个文件",
                        "取回第 {} / {count} 個檔案",
                        "Fetching file {} / {count}",
                        index + 1
                    ),
                ));
            }
            found.extend(between_file(same, file));
        }
        CloudProgress::Skipped { output, .. } => {
            found.push((
                Level::Warn,
                tr_format!(
                    "{} 已从网盘删除，跳过",
                    "{} 已從雲端硬碟刪除，跳過",
                    "{} removed from cloud storage. Skipping.",
                    output.display()
                ),
            ));
        }
        CloudProgress::Verifying { index, count, .. } => {
            let again =
                matches!(before, Some(CloudProgress::Verifying { index: at, .. }) if at == index);
            if !again {
                let which = if *count > 1 {
                    tr_format!("第 {} 个文件", "第 {} 個檔案", "File {}", index + 1)
                } else {
                    tr!("文件", "檔案", "File").to_owned()
                };
                found.push((
                    Level::Info,
                    tr_format!(
                        "按 GCID 校验{which}",
                        "驗證 GCID{which}",
                        "Verifying GCID · {which}"
                    ),
                ));
            }
        }
    }
    found
}

/// BT 任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事：开始与校验完磁盘上已有的
/// 文件；资源不足（[`TorrentProgress::scarce`]）与又凑得齐了；tracker 报了新的错。
pub fn between_torrent(
    before: Option<&TorrentProgress>,
    now: &TorrentProgress,
) -> Vec<(Level, String)> {
    let checking = |p: &TorrentProgress| matches!(p.phase, TorrentPhase::Checking { .. });
    let mut found = Vec::new();
    if checking(now) && !before.is_some_and(checking) {
        found.push((
            Level::Info,
            tr!(
                "校验磁盘上已有的文件",
                "驗證磁碟上已有的檔案",
                "Verifying existing files"
            )
            .to_owned(),
        ));
    }
    if before.is_some_and(checking) && !checking(now) {
        found.push((
            Level::Info,
            tr_format!(
                "校验完成 · 已有 {}",
                "驗證完成 · 已有 {}",
                "Verified · {} available",
                format::bytes(now.done)
            ),
        ));
    }
    let scarce = |p: &TorrentProgress| p.scarce;
    match (before.is_some_and(scarce), now.scarce) {
        (false, true) => found.push((
            Level::Warn,
            tr!(
                "在线节点的内容不完整",
                "線上節點的內容不完整",
                "Peers have only part of the content"
            )
            .to_owned(),
        )),
        (true, false) if now.reachable == now.pieces => {
            found.push((
                Level::Info,
                tr!(
                    "在线节点的内容已完整",
                    "線上節點的內容已完整",
                    "Peers have all the content"
                )
                .to_owned(),
            ));
        }
        _ => {}
    }
    if let Some(error) = &now.tracker_error
        && before.is_none_or(|b| b.tracker_error.as_ref() != Some(error))
    {
        found.push((
            Level::Warn,
            tr_format!(
                "tracker 报错：{error}",
                "tracker 報錯：{error}",
                "Tracker error · {error}"
            ),
        ));
    }
    if let Some(problem) = &now.proxy_problem
        && before.is_none_or(|b| b.proxy_problem.as_ref() != Some(problem))
    {
        found.push((
            Level::Warn,
            tr_format!(
                "BT 代理：{problem}",
                "BT 代理：{problem}",
                "BT proxy · {problem}"
            ),
        ));
    }
    found
}

/// `now` 里新开始退避的请求（`before` 为上一次进度里的）：按多重集合比较，同一批里完全相同的几条各算一次；同一时刻
/// 因同一原因重试的一批按（请求的是什么、原因）合成一条。
/// 简化：重试里没有是哪个请求，一条退避结束重试、另一条完全相同的同时开始时，后一条不报；要准确得让核心带上请求身份。
fn retries(before: &[Retrying], now: &[Retrying]) -> Vec<(Level, String)> {
    let mut unmatched: Vec<&Retrying> = before.iter().collect();
    let mut fresh = Vec::new();
    for retry in now {
        match unmatched.iter().position(|old| *old == retry) {
            Some(at) => {
                unmatched.swap_remove(at);
            }
            None => fresh.push(retry),
        }
    }
    let mut groups: BTreeMap<(&'static str, String), Vec<&Retrying>> = BTreeMap::new();
    for retry in fresh {
        groups
            .entry((purpose(retry.purpose), failure(&retry.failure)))
            .or_default()
            .push(retry);
    }
    groups
        .into_iter()
        .map(|((what, why), retries)| {
            let delay = retries.iter().map(|r| r.delay).min().expect("每组至少一条");
            let text = match retries.as_slice() {
                [one] => tr_format!(
                    "{}，{}后第 {} 次重试",
                    "{}，{}後第 {} 次重試",
                    "{} · Retry {2} in {1}",
                    joined(what, &why),
                    seconds(delay),
                    one.retry
                ),
                many => tr_format!(
                    "{} 个{}，{}后重试",
                    "{} 個{}，{}後重試",
                    "{} × {} · Retrying in {}",
                    many.len(),
                    joined(what, &why),
                    seconds(delay)
                ),
            };
            (Level::Warn, text)
        })
        .collect()
}

fn purpose(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Playlist => tr!("播放列表", "播放清單", "Playlist"),
        Purpose::Key => tr!("密钥", "金鑰", "Key"),
        Purpose::Init => tr!("init 段", "init 段", "Init segment"),
        Purpose::Segment => tr!("分片", "分片", "Segment"),
        Purpose::File => tr!("文件的一段", "檔案的一段", "File range"),
        Purpose::Call => tr!("接口", "介面", "API"),
    }
}

/// 「请求的是什么」与「原因」连成一句：原因以字母或数字开头时（`HTTP 503`）中间空一格。
fn joined(what: &str, why: &str) -> String {
    if why.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        format!("{what} {why}")
    } else {
        format!("{what}{why}")
    }
}

/// 退避时长：不足 10 秒保留一位小数。
fn seconds(delay: Duration) -> String {
    let secs = delay.as_secs_f64();
    if secs < 10.0 {
        tr_format!("{secs:.1} 秒", "{secs:.1} 秒", "{secs:.1} s")
    } else {
        tr_format!("{secs:.0} 秒", "{secs:.0} 秒", "{secs:.0} s")
    }
}

/// 失败原因的简短说法；HTTP 库给的完整错误链太长，放不进信号卡片。
fn failure(failure: &FetchFailure) -> String {
    match failure.kind() {
        FetchErrorKind::Http(kind) => match kind {
            HttpErrorKind::Status(code) => format!("HTTP {code}"),
            HttpErrorKind::Timeout => tr!("超时", "超時", "Timeout").to_owned(),
            HttpErrorKind::Connect(_) => tr!(
                "无法连接服务器",
                "無法連接伺服器",
                "Cannot connect to server"
            )
            .to_owned(),
            HttpErrorKind::Transport(_) => {
                tr!("传输中断", "傳輸中斷", "Transfer interrupted").to_owned()
            }
            HttpErrorKind::Certificate(_) => {
                tr!("证书校验失败", "憑證驗證失敗", "Certificate check failed").to_owned()
            }
            HttpErrorKind::Redirect(_) => {
                tr!("重定向失败", "重定向失敗", "Redirect failed").to_owned()
            }
            HttpErrorKind::Proxy(_) => {
                tr!("被代理拒绝", "被代理拒絕", "Proxy refused connection").to_owned()
            }
            HttpErrorKind::RangeIgnored(_) | HttpErrorKind::RangeMismatch(_) => {
                tr!("字节范围不符", "位元組範圍不符", "Range mismatch").to_owned()
            }
            HttpErrorKind::InvalidRequest(_) => {
                tr!("请求不合法", "請求不合法", "Invalid request").to_owned()
            }
        },
        FetchErrorKind::Incomplete => {
            tr!("内容不完整", "內容不完整", "Incomplete content").to_owned()
        }
        FetchErrorKind::Rejected(reason) => tr_format!(
            "校验失败（{reason}）",
            "驗證失敗（{reason}）",
            "Verification failed ({reason})"
        ),
    }
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::SegmentCounts;

    use super::*;

    fn progress(stage: Stage, done: usize, total: usize) -> Progress {
        Progress {
            stage,
            segments: SegmentCounts {
                done,
                total,
                ..SegmentCounts::default()
            },
            ..Progress::default()
        }
    }

    fn retry(retry: u32) -> Retrying {
        Retrying {
            purpose: Purpose::Segment,
            failure: FetchFailure::Incomplete,
            retry,
            delay: Duration::from_millis(500),
        }
    }

    /// 核心先发出准备阶段（总片数未知），下载开始的那次更新给出总片数；续传前已有的片数之后才计入，不影响这条。
    #[test]
    fn the_start_is_reported_once() {
        let preparing = progress(Stage::Preparing, 0, 0);
        assert_eq!(between(None, &preparing), []);
        let first = progress(Stage::Downloading, 0, 160);
        assert_eq!(
            between(Some(&preparing), &first),
            [(Level::Info, "开始下载 · 160 片".to_owned())]
        );
        let resumed = progress(Stage::Downloading, 40, 160);
        assert_eq!(between(Some(&first), &resumed), []);
    }

    #[test]
    fn gaps_retries_and_writing_are_reported_when_they_appear() {
        let before = progress(Stage::Downloading, 10, 160);
        let mut now = before.clone();
        now.segments.gap = 2;
        now.retrying = vec![retry(1), retry(2), retry(3)];
        assert_eq!(
            between(Some(&before), &now),
            [
                (Level::Info, "2 片被来源标记为缺失，不下载".to_owned()),
                (Level::Warn, "3 个分片内容不完整，0.5 秒后重试".to_owned()),
            ]
        );
        // 同一次重试再报一遍不算新的；与已有的完全相同的又来一条，算一条新的
        assert_eq!(between(Some(&now), &now), []);
        let mut again = now.clone();
        again.retrying.push(retry(1));
        assert_eq!(
            between(Some(&now), &again),
            [(
                Level::Warn,
                "分片内容不完整，0.5 秒后第 1 次重试".to_owned()
            )]
        );

        let mut writing = now.clone();
        writing.stage = Stage::Writing;
        writing.retrying.clear();
        assert_eq!(
            between(Some(&now), &writing),
            [(Level::Info, "10 片下载完成，开始写出".to_owned())]
        );
    }

    /// 直播本次运行新缺的片各报一次；新的运行（之前没有进度）从 0 起算。
    #[test]
    fn misses_are_reported() {
        let before = progress(Stage::Recording, 10, 10);
        let mut now = before.clone();
        now.segments.failed = 2;
        now.segments.expired = 45;
        let texts: Vec<String> = between(Some(&before), &now)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            texts,
            ["2 片无法获取，无法补录", "45 片在刷新前已过期，无法补录"]
        );
        assert_eq!(between(Some(&now), &now), []);
    }

    #[test]
    fn repeated_signals_are_counted_not_listed() {
        let mut signals = Vec::new();
        push(
            &mut signals,
            "10:00:00".into(),
            Level::Warn,
            "分片超时".into(),
        );
        push(
            &mut signals,
            "10:00:01".into(),
            Level::Warn,
            "分片超时".into(),
        );
        push(
            &mut signals,
            "10:00:02".into(),
            Level::Info,
            "开始写出".into(),
        );
        assert_eq!(signals.len(), 2);
        assert_eq!((signals[0].repeat, signals[0].at.as_str()), (2, "10:00:01"));
        assert_eq!(signals[1].repeat, 1);
    }

    #[test]
    fn reasons_read_as_one_phrase() {
        assert_eq!(joined("分片", "HTTP 503"), "分片 HTTP 503");
        assert_eq!(joined("密钥", "超时"), "密钥超时");
    }
}
