//! 任务的「信号」：比较前后两次进度，得出这期间新发生的、值得告诉人的事。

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Label(&'static str, &'static str, &'static str);
impl Label {
    fn text(&self) -> &'static str {
        tr!(self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    Http(u16),
    Label(Label),
    Rejected(hs_m3u8_core::IntegrityFailure),
}

impl Cause {
    fn text(&self) -> String {
        match self {
            Self::Http(code) => format!("HTTP {code}"),
            Self::Label(label) => label.text().to_owned(),
            Self::Rejected(kind) => {
                let reason = solen_app::format_integrity_failure(kind, crate::i18n::current());
                tr_format!(
                    "校验失败（{reason}）",
                    "驗證失敗（{reason}）",
                    "Verification failed ({reason})"
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    Verify,
    Segments(usize),
    Bytes(u64),
    Cloud(u64),
}

/// 任务记录保留事件和参数，按当前语言显示。外部诊断原文可直接复制。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Started(Option<Box<hs_m3u8_core::VariantInfo>>, Option<usize>),
    CannotMerge(hs_m3u8_core::MergeUnsupported),
    SubtitleInterrupted(usize),
    FlvReconnecting(u32),
    FlvSegmentSealed(usize),
    Gap(usize),
    Missed(usize),
    Expired(usize),
    Saving(usize),
    Connections(usize),
    SingleConnection,
    Throttled(Cause, usize),
    SavingFile,
    Resolving,
    WaitingForAd(String),
    Fetching,
    Video,
    Audio,
    Merging,
    CloudQueued,
    CloudRunning,
    CloudPaused,
    CloudListing,
    CloudFile(usize, usize),
    CloudRemoved(String),
    Verifying(Option<usize>),
    Checking,
    Verified(u64),
    Scarce,
    Available,
    Tracker(String),
    Proxy(String),
    Retry(Label, Cause, Duration, u32),
    Retries(Label, Cause, Duration, usize),
    Failed(solen_app::Failure),
    MediaWarning(solen_app::MediaWarning),
    Raw(String),
    Added(String),
    Download(String),
    Renamed(String),
    DuplicateRenamed(String),
    Queued(u32),
    ChecksumReady {
        algo: solen_app::ChecksumAlgorithm,
        short: String,
    },
    ChecksumMatched(solen_app::ChecksumAlgorithm),
    ChecksumMismatch(solen_app::ChecksumAlgorithm),
    SourceReplaced,
    SourceUnconfirmed(String),
    WeakResumeVerified,
    OpenedDiskAccessSettings,
    DiskAccessRecheckDenied,
    DiskAccessAutoRetried,
    NewSession(u32),
    Seeding,
    SeedSave(String),
    SeedEnded(solen_app::SeedEnd, Option<(u64, u64)>),
    Done,
    Downloaded(u64),
    Written(solen_app::OutputSpec, solen_app::Finished),
    SubtitlesAppended {
        files: usize,
        cues: usize,
    },
    Paused,
    Waiting,
    Install,
    StopRecording,
    Resume {
        kept: Option<Kept>,
        pending: bool,
        failed: bool,
        write_only: bool,
    },
}
impl Message {
    pub fn text(&self) -> String {
        match self {
            Self::Started(variant, total) => {
                let quality = variant
                    .as_ref()
                    .map(|v| format!(" · {}", format::variant(v)))
                    .unwrap_or_default();
                match total {
                    Some(total) => tr_format!(
                        "开始下载{quality} · {total} 片",
                        "開始下載{quality} · {total} 片",
                        "Download started{quality} · Segments {total}"
                    ),
                    None => tr_format!(
                        "开始录制{quality}",
                        "開始錄製{quality}",
                        "Recording started{quality}"
                    ),
                }
            }
            Self::CannotMerge(reason) => {
                let detail = solen_app::format_merge_unsupported(reason, crate::i18n::current());
                tr_format!(
                    "录制继续，当前格式无法合并（{detail}）",
                    "錄製繼續，目前格式無法合併（{detail}）",
                    "Still recording. Cannot merge in this format ({detail})."
                )
            }
            Self::SubtitleInterrupted(n) => tr_format!(
                "轨道 {} 的字幕已中断",
                "軌道 {} 的字幕已中斷",
                "Subtitles interrupted on track {}",
                n
            ),
            Self::FlvReconnecting(attempt) => tr_format!(
                "HTTP-FLV 直播断流，正在第 {} 次重连",
                "HTTP-FLV 直播斷流，正在第 {} 次重連",
                "HTTP-FLV stream dropped, reconnect attempt {}",
                attempt
            ),
            Self::FlvSegmentSealed(count) => tr_format!(
                "已安全封尾保存第 {} 段直播文件",
                "已安全封尾儲存第 {} 段直播檔案",
                "Safely sealed live segment #{}",
                count
            ),
            Self::Gap(n) => tr_format!(
                "{} 片被来源标记为缺失，不下载",
                "{} 片被來源標記為缺失，不下載",
                "Segments marked missing by the source and skipped · {}",
                n
            ),
            Self::Missed(n) => tr_format!(
                "{} 片无法获取，无法补录",
                "{} 片無法獲取，無法補錄",
                "Unrecoverable segments · {}",
                n
            ),
            Self::Expired(n) => tr_format!(
                "{} 片在刷新前已过期，无法补录",
                "{} 片在重新整理前已過期，無法補錄",
                "Segments expired before refresh · {}",
                n
            ),
            Self::Saving(n) => tr_format!(
                "{} 片下载完成，开始写出",
                "{} 片下載完成，開始輸出",
                "Downloaded {} segments. Saving…",
                n
            ),
            Self::Connections(n) => tr_format!(
                "开始下载 · 最多 {} 个连接",
                "開始下載 · 最多 {} 個連接",
                "Using up to {} connections",
                n
            ),
            Self::SingleConnection => tr!(
                "开始下载 · 1 个连接（服务器不支持分段或未提供大小）",
                "開始下載 · 1 個連接（伺服器不支援分段或未提供大小）",
                "Using one connection. No range support or file size."
            )
            .to_owned(),
            Self::Throttled(why, limit) => tr_format!(
                "服务器限制连接数（{}），降到 {} 个",
                "伺服器限制連線數（{}），降到 {} 個",
                "Server limited connections ({}). Reduced to {}.",
                why.text(),
                limit
            ),
            Self::SavingFile => tr!(
                "下载完成，写入文件",
                "下載完成，寫入檔案",
                "Download complete. Saving file…"
            )
            .to_owned(),
            Self::Resolving => tr!("解析网页", "解析網頁", "Resolving page").to_owned(),
            Self::WaitingForAd(at) => tr_format!(
                "网站要求等待片头广告，{at} 开始下载",
                "網站要求等待片頭廣告，{at} 開始下載",
                "Waiting for a pre-roll ad. Download starts at {at}."
            ),
            Self::Fetching => tr!("开始下载", "開始下載", "Start download").to_owned(),
            Self::Video => tr!("下载视频", "下載影片", "Downloading video").to_owned(),
            Self::Audio => tr!("下载音频", "下載音訊", "Downloading audio").to_owned(),
            Self::Merging => tr!(
                "合并视频与音频",
                "合併影片與音訊",
                "Merging video and audio"
            )
            .to_owned(),
            Self::CloudQueued => tr!(
                "PikPak 已接受，正在排队",
                "PikPak 已接受，正在排隊",
                "Queued on PikPak"
            )
            .to_owned(),
            Self::CloudRunning => tr!(
                "PikPak 正在下载，完成后取回本机",
                "PikPak 正在下載，完成後取回本機",
                "Downloading on PikPak before transfer"
            )
            .to_owned(),
            Self::CloudPaused => tr!(
                "离线下载已在 PikPak 中暂停，恢复后继续",
                "離線下載已在 PikPak 中暫停，恢復後繼續",
                "Paused on PikPak. Resume there to continue."
            )
            .to_owned(),
            Self::CloudListing => tr!(
                "PikPak 下载完成，读取文件列表",
                "PikPak 下載完成，讀取檔案清單",
                "PikPak download complete. Listing files…"
            )
            .to_owned(),
            Self::CloudFile(number, count) => tr_format!(
                "取回第 {} / {count} 个文件",
                "取回第 {} / {count} 個檔案",
                "Fetching file {} / {count}",
                number
            ),
            Self::CloudRemoved(file) => tr_format!(
                "{} 已从网盘删除，跳过",
                "{} 已從雲端硬碟刪除，跳過",
                "{} removed from cloud storage. Skipping.",
                file
            ),
            Self::Verifying(index) => match index {
                Some(n) => tr_format!(
                    "按 GCID 校验第 {n} 个文件",
                    "使用 GCID 驗證第 {n} 個檔案",
                    "Verifying GCID for file {n}"
                ),
                None => tr!(
                    "按 GCID 校验文件",
                    "使用 GCID 驗證檔案",
                    "Verifying file GCID"
                )
                .to_owned(),
            },
            Self::Checking => tr!(
                "校验磁盘上已有的文件",
                "驗證磁碟上已有的檔案",
                "Verifying existing files"
            )
            .to_owned(),
            Self::Verified(bytes) => tr_format!(
                "校验完成 · 已有 {}",
                "驗證完成 · 已有 {}",
                "Verified · {} available",
                format::bytes(*bytes)
            ),
            Self::Scarce => tr!(
                "在线节点的内容不完整",
                "線上節點的內容不完整",
                "Peers have only part of the content"
            )
            .to_owned(),
            Self::Available => tr!(
                "在线节点的内容已完整",
                "線上節點的內容已完整",
                "Peers have all the content"
            )
            .to_owned(),
            Self::Tracker(error) => tr_format!(
                "tracker 报错：{error}",
                "tracker 報錯：{error}",
                "Tracker error · {error}"
            ),
            Self::Proxy(problem) => tr_format!(
                "BT 代理：{problem}",
                "BT 代理：{problem}",
                "BT proxy · {problem}"
            ),
            Self::Retry(what, why, delay, retry) => tr_format!(
                "{}，{}后第 {} 次重试",
                "{}，{}後第 {} 次重試",
                "{} · Retry {2} in {1}",
                joined(what.text(), &why.text()),
                seconds(*delay),
                retry
            ),
            Self::Retries(what, why, delay, count) => tr_format!(
                "{} 个{}，{}后重试",
                "{} 個{}，{}後重試",
                "{} × {} · Retrying in {}",
                count,
                joined(what.text(), &why.text()),
                seconds(*delay)
            ),
            Self::Failed(failure) => failure.text(crate::i18n::current()),
            Self::MediaWarning(warning) => warning.text(crate::i18n::current()),
            Self::Raw(detail) => detail.clone(),
            Self::Added(file_name) => tr_format!(
                "新建 · 保存为 {file_name}",
                "新增 · 儲存為 {file_name}",
                "Added · Saving as {file_name}"
            ),
            Self::Download(name) => tr_format!(
                "开始下载 · 保存为 {name}",
                "開始下載 · 儲存為 {name}",
                "Download started · Saving as {name}"
            ),
            Self::Renamed(name) => tr_format!("保存为 {name}", "儲存為 {name}", "Saving as {name}"),
            Self::DuplicateRenamed(name) => tr_format!(
                "已有同名文件，保存为 {name}",
                "已有同名檔案，儲存為 {name}",
                "File existed · saved as {name}"
            ),
            Self::Queued(pos) => tr_format!(
                "排队 · 第 {pos} 位",
                "排隊 · 第 {pos} 位",
                "Queued · #{pos}"
            ),
            Self::ChecksumReady { algo, short } => {
                let name = match algo {
                    solen_app::ChecksumAlgorithm::Sha256 => "SHA-256",
                    solen_app::ChecksumAlgorithm::Sha1 => "SHA-1",
                    solen_app::ChecksumAlgorithm::Md5 => "MD5",
                    solen_app::ChecksumAlgorithm::Gcid => "GCID",
                };
                tr_format!(
                    "{name} 已校验 · {short}",
                    "{name} 已驗證 · {short}",
                    "{name} verified · {short}"
                )
            }
            Self::ChecksumMatched(algo) => {
                let name = match algo {
                    solen_app::ChecksumAlgorithm::Sha256 => "SHA-256",
                    solen_app::ChecksumAlgorithm::Sha1 => "SHA-1",
                    solen_app::ChecksumAlgorithm::Md5 => "MD5",
                    solen_app::ChecksumAlgorithm::Gcid => "GCID",
                };
                tr_format!(
                    "{name} 与期望值一致",
                    "{name} 與期望值一致",
                    "{name} matches expected value"
                )
            }
            Self::ChecksumMismatch(algo) => {
                let name = match algo {
                    solen_app::ChecksumAlgorithm::Sha256 => "SHA-256",
                    solen_app::ChecksumAlgorithm::Sha1 => "SHA-1",
                    solen_app::ChecksumAlgorithm::Md5 => "MD5",
                    solen_app::ChecksumAlgorithm::Gcid => "GCID",
                };
                tr_format!(
                    "{name} 与期望值不一致",
                    "{name} 與期望值不一致",
                    "{name} does not match expected value"
                )
            }
            Self::SourceReplaced => tr!(
                "已换源 · 是同一个文件，接着下",
                "已換源 · 是同一個檔案，接著下",
                "Source replaced · Same file verified, resuming"
            )
            .to_owned(),
            Self::SourceUnconfirmed(reason) => tr_format!(
                "无法确认是同一个文件：{reason}",
                "無法確認是同一個檔案：{reason}",
                "Cannot confirm same file · {reason}"
            ),
            Self::WeakResumeVerified => tr!(
                "上游未提供强校验器，本次续传经抽样核对通过；建议下载完成后核对文件哈希",
                "上游未提供強校驗器，本次續傳經抽樣核對通過；建議下載完成後核對檔案雜湊",
                "No strong validator from server · Resumed after sampled byte check; verify file hash when complete"
            )
            .to_owned(),
            Self::OpenedDiskAccessSettings => tr!(
                "已打开系统设置 · 完全磁盘访问权限",
                "已開啟系統設定 · 完整磁碟存取權",
                "Opened System Settings · Full Disk Access"
            )
            .to_owned(),
            Self::DiskAccessRecheckDenied => tr!(
                "重新检查 · 仍被拒绝",
                "重新檢查 · 仍被拒絕",
                "Rechecked · Still denied"
            )
            .to_owned(),
            Self::DiskAccessAutoRetried => tr!(
                "重新打开后自动重新检查",
                "重新開啟後自動重新檢查",
                "Automatically rechecked after reopening"
            )
            .to_owned(),
            Self::NewSession(session) => tr_format!(
                "与来源衔接中断，开始会话 {session}",
                "與來源銜接中斷，開始工作階段 {session}",
                "Stream interrupted. Starting session {session}"
            ),
            Self::Seeding => tr!("开始做种", "開始做種", "Started seeding").to_owned(),
            Self::SeedSave(reason) => tr_format!(
                "做种进度保存失败：{reason}",
                "做種進度儲存失敗：{reason}",
                "Could not save seeding progress. {reason}"
            ),
            Self::SeedEnded(end, totals) => {
                use solen_app::SeedEnd;
                let text = match end {
                    SeedEnd::Reached => tr!(
                        "已达到做种条件，停止做种",
                        "已達到做種條件，停止做種",
                        "Seeding target reached. Stopped seeding."
                    )
                    .to_owned(),
                    SeedEnd::Stopped => tr!("停止做种", "停止做種", "Stopped seeding").to_owned(),
                    SeedEnd::Incomplete => tr!(
                        "磁盘上的文件不完整，停止做种",
                        "磁碟上的檔案不完整，停止做種",
                        "Files on disk are incomplete. Stopped seeding."
                    )
                    .to_owned(),
                    SeedEnd::Failed(message) => tr_format!(
                        "做种出错：{message}",
                        "做種出錯：{message}",
                        "Seeding failed. {message}"
                    ),
                };
                match totals {
                    Some((uploaded, wanted)) => tr_format!(
                        "{text} · 已上传 {} · 分享率 {}",
                        "{text} · 已上傳 {} · 分享率 {}",
                        "{text} · Uploaded {} · Ratio {}",
                        format::bytes(*uploaded),
                        format::ratio(*uploaded, *wanted)
                    ),
                    None => text,
                }
            }
            Self::Done => tr!("完成", "完成", "Done").to_owned(),
            Self::Downloaded(size) => tr_format!(
                "下载完成 · {}",
                "下載完成 · {}",
                "Download complete · {}",
                format::bytes(*size)
            ),
            Self::Written(output, result) => tr_format!(
                "写出 {}",
                "輸出 {}",
                "Saved {}",
                crate::tasks::hls_summary(output, result)
            ),
            Self::SubtitlesAppended { files, cues } => tr_format!(
                "零视频流量补齐 {files} 条外挂字幕（{cues} 条字幕）",
                "零視訊流量補齊 {files} 條外掛字幕（{cues} 條字幕）",
                "Appended {files} sidecar subtitle(s) with zero video traffic ({cues} cues)"
            ),
            Self::Paused => tr!(
                "已暂停，已下载的内容保留",
                "已暫停，已下載的內容保留",
                "Paused. Downloaded data retained."
            )
            .to_owned(),
            Self::Waiting => tr!("等待处理", "等待處理", "Waiting for input").to_owned(),
            Self::Install => tr!(
                "安装插件并重试",
                "安裝外掛並重試",
                "Install plugin and retry"
            )
            .to_owned(),
            Self::StopRecording => tr!(
                "停止续录，写出已录的内容",
                "停止續錄，輸出已錄的內容",
                "Stopping and saving recording"
            )
            .to_owned(),
            Self::Resume {
                kept,
                pending,
                failed,
                write_only,
            } => {
                let label = if *pending {
                    tr!("重新准备", "重新準備", "Prepare again")
                } else {
                    crate::tasks::resume_label(*failed, *write_only)
                };
                match kept {
                    Some(Kept::Verify) => tr_format!(
                        "{label}：重新校验已下载的文件",
                        "{label}：重新驗證已下載的檔案",
                        "{label} · Verifying downloaded files"
                    ),
                    Some(Kept::Cloud(bytes)) => tr_format!(
                        "{label}：已取回 {}",
                        "{label}：已取回 {}",
                        "{label} · {} fetched",
                        format::bytes(*bytes)
                    ),
                    Some(Kept::Bytes(bytes)) => tr_format!(
                        "{label}：已有 {}",
                        "{label}：已有 {}",
                        "{label} · {} available",
                        format::bytes(*bytes)
                    ),
                    Some(Kept::Segments(count)) => tr_format!(
                        "{label}：已有 {count} 片",
                        "{label}：已有 {count} 片",
                        "{label} · Segments available · {count}"
                    ),
                    None => label.to_owned(),
                }
            }
        }
    }
}

/// 一条带时刻的信号；与上一条相同的不另起一条，只加 `repeat`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    /// 最近一次发生的本地时刻。上次运行留下的错误没有时刻
    pub at: Option<String>,
    pub level: Level,
    pub message: Message,
    /// 连续发生了几次，至少 1
    pub repeat: usize,
}

/// 每个任务最多留多少条，旧的先丢。
pub const KEEP: usize = 50;

/// 记下一条信号：与最后一条的级别和事件都相同时只加次数、更新时刻。
pub fn push(signals: &mut Vec<Signal>, at: Option<String>, level: Level, message: Message) {
    if let Some(last) = signals.last_mut()
        && last.level == level
        && last.message == message
    {
        last.repeat += 1;
        last.at = at;
        return;
    }
    signals.push(Signal {
        at,
        level,
        message,
        repeat: 1,
    });
    if signals.len() > KEEP {
        signals.remove(0);
    }
}

/// 从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事。
pub fn between(before: Option<&Progress>, now: &Progress) -> Vec<(Level, Message)> {
    let mut found = Vec::new();
    let known_total = before.is_some_and(|b| b.segments.total > 0);
    if !known_total && now.segments.total > 0 {
        let text = Message::Started(
            now.selected.as_ref().map(|s| Box::new(s.variant.clone())),
            (now.stage != Stage::Recording).then_some(now.segments.total),
        );
        found.push((Level::Info, text));
    }
    if let Some(reason) = &now.merge_unsupported
        && before.is_none_or(|b| b.merge_unsupported.as_ref() != Some(reason))
    {
        found.push((Level::Warn, Message::CannotMerge(reason.clone())));
    }
    for (index, track) in now.tracks.iter().enumerate() {
        if track.unrecorded_tail
            && !before
                .and_then(|b| b.tracks.get(index))
                .is_some_and(|old| old.unrecorded_tail)
        {
            found.push((Level::Warn, Message::SubtitleInterrupted(index + 1)));
        }
    }
    let gaps_before = before.map_or(0, |b| b.segments.gap);
    if now.segments.gap > gaps_before {
        found.push((Level::Info, Message::Gap(now.segments.gap - gaps_before)));
    }
    found.extend(retries(before.map_or(&[], |b| &b.retrying), &now.retrying));
    // 直播的缺片按本次运行计，新的运行（`before` 为 None）从 0 起；另起会话由钟面的时间线报（它也认得续录时的）
    let failed_before = before.map_or(0, |b| b.segments.failed);
    if now.segments.failed > failed_before {
        found.push((
            Level::Warn,
            Message::Missed(now.segments.failed - failed_before),
        ));
    }
    let expired_before = before.map_or(0, |b| b.segments.expired);
    if now.segments.expired > expired_before {
        found.push((
            Level::Warn,
            Message::Expired(now.segments.expired - expired_before),
        ));
    }
    if now.stage == Stage::Writing && before.is_none_or(|b| b.stage != Stage::Writing) {
        found.push((Level::Info, Message::Saving(now.segments.done)));
    }
    found
}

/// HTTP-FLV 直播从 `before` 到 `now` 之间新发生的事：断流重连与分段安全封尾。
pub fn between_flv_live(
    before: Option<&solen_app::FlvLiveProgress>,
    now: &solen_app::FlvLiveProgress,
) -> Vec<(Level, Message)> {
    let mut found = Vec::new();
    let prev_sealed = before.map_or(0, |b| b.completed_segments);
    if now.completed_segments > prev_sealed {
        found.push((
            Level::Info,
            Message::FlvSegmentSealed(now.completed_segments),
        ));
    }
    let prev_attempts = before.map_or(0, |b| b.reconnect_attempts);
    if now.stage == solen_app::FlvLiveStage::Reconnecting && now.reconnect_attempts > prev_attempts
    {
        found.push((
            Level::Warn,
            Message::FlvReconnecting(now.reconnect_attempts),
        ));
    }
    found
}

/// 文件任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事。
pub fn between_file(before: Option<&FileProgress>, now: &FileProgress) -> Vec<(Level, Message)> {
    let mut found = Vec::new();
    if before.is_none_or(|b| b.limit == 0) && now.limit > 0 {
        let text = if now.limit == 1 {
            Message::SingleConnection
        } else {
            Message::Connections(now.limit)
        };
        found.push((Level::Info, text));
    }
    if let Some(throttled) = &now.throttled
        && before.is_none_or(|b| b.throttled.as_ref() != Some(throttled))
    {
        found.push((
            Level::Warn,
            Message::Throttled(
                failure(&FetchFailure::Http(throttled.failure.clone())),
                throttled.limit,
            ),
        ));
    }
    found.extend(retries(before.map_or(&[], |b| &b.retrying), &now.retrying));
    if now.stage == Stage::Writing && before.is_none_or(|b| b.stage != Stage::Writing) {
        found.push((Level::Info, Message::SavingFile));
    }
    found
}

/// 网页视频任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事：解析网页、等网站允许
/// 开始、开始下第几路、开始合并。
pub fn between_web(before: Option<&WebProgress>, now: &WebProgress) -> Vec<(Level, Message)> {
    let line = match (before, now) {
        (Some(WebProgress::Resolving), WebProgress::Resolving) => None,
        (_, WebProgress::Resolving) => Some(Message::Resolving),
        (Some(WebProgress::Waiting { .. }), WebProgress::Waiting { .. }) => None,
        (_, WebProgress::Waiting { until }) => {
            let at = crate::clock::local(*until, "%H:%M:%S").unwrap_or_default();
            Some(Message::WaitingForAd(at))
        }
        (Some(WebProgress::Fetching { part: was, .. }), WebProgress::Fetching { part, .. })
            if was == part =>
        {
            None
        }
        (_, WebProgress::Fetching { part, parts, .. }) => Some(match (*parts, *part) {
            (1, _) => Message::Fetching,
            (_, 0) => Message::Video,
            _ => Message::Audio,
        }),
        (Some(WebProgress::Merging { .. }), WebProgress::Merging { .. }) => None,
        (_, WebProgress::Merging { .. }) => Some(Message::Merging),
    };
    line.map(|line| (Level::Info, line)).into_iter().collect()
}

/// 云离线任务从 `before`（这次运行里上一次的进度；刚开始时为 None）到 `now` 之间新发生的事：网盘排队、在下、被暂停、
/// 下完；开始下第几个文件（同一个文件里的照 [`between_file`]）；开始校验。
pub fn between_cloud(before: Option<&CloudProgress>, now: &CloudProgress) -> Vec<(Level, Message)> {
    let mut found = Vec::new();
    match now {
        CloudProgress::Remote { phase, .. } => {
            let was = match before {
                Some(CloudProgress::Remote { phase, .. }) => Some(*phase),
                _ => None,
            };
            if was != Some(*phase) {
                let (level, text) = match phase {
                    CloudPhase::Queued => (Level::Info, Message::CloudQueued),
                    CloudPhase::Running => (Level::Info, Message::CloudRunning),
                    CloudPhase::Paused => (Level::Warn, Message::CloudPaused),
                };
                found.push((level, text));
            }
        }
        CloudProgress::Listing => {
            if before != Some(now) {
                found.push((Level::Info, Message::CloudListing));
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
                found.push((Level::Info, Message::CloudFile(index + 1, *count)));
            }
            found.extend(between_file(same, file));
        }
        CloudProgress::Skipped { output, .. } => {
            found.push((
                Level::Warn,
                Message::CloudRemoved(output.display().to_string()),
            ));
        }
        CloudProgress::Verifying { index, count, .. } => {
            let again =
                matches!(before, Some(CloudProgress::Verifying { index: at, .. }) if at == index);
            if !again {
                found.push((
                    Level::Info,
                    Message::Verifying((*count > 1).then_some(index + 1)),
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
) -> Vec<(Level, Message)> {
    let checking = |p: &TorrentProgress| matches!(p.phase, TorrentPhase::Checking { .. });
    let mut found = Vec::new();
    if checking(now) && !before.is_some_and(checking) {
        found.push((Level::Info, Message::Checking));
    }
    if before.is_some_and(checking) && !checking(now) {
        found.push((Level::Info, Message::Verified(now.done)));
    }
    let scarce = |p: &TorrentProgress| p.scarce;
    match (before.is_some_and(scarce), now.scarce) {
        (false, true) => found.push((Level::Warn, Message::Scarce)),
        (true, false) if now.reachable == now.pieces => {
            found.push((Level::Info, Message::Available));
        }
        _ => {}
    }
    if let Some(error) = &now.tracker_error
        && before.is_none_or(|b| b.tracker_error.as_ref() != Some(error))
    {
        found.push((Level::Warn, Message::Tracker(error.clone())));
    }
    if let Some(problem) = &now.proxy_problem
        && before.is_none_or(|b| b.proxy_problem.as_ref() != Some(problem))
    {
        found.push((Level::Warn, Message::Proxy(problem.clone())));
    }
    found
}

/// `now` 里新开始退避的请求（`before` 为上一次进度里的）：按多重集合比较，同一批里完全相同的几条各算一次；同一时刻
/// 因同一原因重试的一批按（请求的是什么、原因）合成一条。
/// 简化：重试里没有是哪个请求，一条退避结束重试、另一条完全相同的同时开始时，后一条不报；要准确得让核心带上请求身份。
fn retries(before: &[Retrying], now: &[Retrying]) -> Vec<(Level, Message)> {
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
    let mut groups: Vec<((Label, Cause), Vec<&Retrying>)> = Vec::new();
    for retry in fresh {
        let key = (purpose(retry.purpose), failure(&retry.failure));
        if let Some((_, list)) = groups.iter_mut().find(|(k, _)| *k == key) {
            list.push(retry);
        } else {
            groups.push((key, vec![retry]));
        }
    }
    groups
        .into_iter()
        .map(|((what, why), retries)| {
            let delay = retries.iter().map(|r| r.delay).min().expect("每组至少一条");
            let text = match retries.as_slice() {
                [one] => Message::Retry(what, why, delay, one.retry),
                many => Message::Retries(what, why, delay, many.len()),
            };
            (Level::Warn, text)
        })
        .collect()
}

fn purpose(purpose: Purpose) -> Label {
    match purpose {
        Purpose::Playlist => Label("播放列表", "播放清單", "Playlist"),
        Purpose::Key => Label("密钥", "金鑰", "Key"),
        Purpose::Init => Label("init 段", "init 段", "Init segment"),
        Purpose::Segment => Label("分片", "分片", "Segment"),
        Purpose::File => Label("文件的一段", "檔案的一段", "File range"),
        Purpose::Call => Label("接口", "介面", "API"),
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
fn failure(failure: &FetchFailure) -> Cause {
    match failure.kind() {
        FetchErrorKind::Http(kind) => match kind {
            HttpErrorKind::Status(code) => Cause::Http(code),
            HttpErrorKind::Timeout => Cause::Label(Label("超时", "超時", "Timeout")),
            HttpErrorKind::Connect(_) => Cause::Label(Label(
                "无法连接服务器",
                "無法連接伺服器",
                "Cannot connect to server",
            )),
            HttpErrorKind::Transport(_) => {
                Cause::Label(Label("传输中断", "傳輸中斷", "Transfer interrupted"))
            }
            HttpErrorKind::Certificate(_) => Cause::Label(Label(
                "证书校验失败",
                "憑證驗證失敗",
                "Certificate check failed",
            )),
            HttpErrorKind::Redirect(_) => {
                Cause::Label(Label("重定向失败", "重定向失敗", "Redirect failed"))
            }
            HttpErrorKind::Proxy(_) => Cause::Label(Label(
                "被代理拒绝",
                "被代理拒絕",
                "Proxy refused connection",
            )),
            HttpErrorKind::RangeIgnored(_) | HttpErrorKind::RangeMismatch(_) => {
                Cause::Label(Label("字节范围不符", "位元組範圍不符", "Range mismatch"))
            }
            HttpErrorKind::InvalidRequest(_) => {
                Cause::Label(Label("请求不合法", "請求不合法", "Invalid request"))
            }
        },
        FetchErrorKind::Incomplete => {
            Cause::Label(Label("内容不完整", "內容不完整", "Incomplete content"))
        }
        FetchErrorKind::Rejected(reason) => Cause::Rejected(reason.clone()),
    }
}
#[cfg(test)]
mod tests {
    use hs_m3u8_core::SegmentCounts;

    use super::*;

    fn rendered(before: Option<&Progress>, now: &Progress) -> Vec<(Level, String)> {
        between(before, now)
            .into_iter()
            .map(|(level, message)| (level, message.text()))
            .collect()
    }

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
            rendered(Some(&preparing), &first),
            [(Level::Info, "开始下载 · 160 片".to_owned())]
        );
        let resumed = progress(Stage::Downloading, 40, 160);
        assert_eq!(rendered(Some(&first), &resumed), []);
    }

    #[test]
    fn gaps_retries_and_writing_are_reported_when_they_appear() {
        let before = progress(Stage::Downloading, 10, 160);
        let mut now = before.clone();
        now.segments.gap = 2;
        now.retrying = vec![retry(1), retry(2), retry(3)];
        assert_eq!(
            rendered(Some(&before), &now),
            [
                (Level::Info, "2 片被来源标记为缺失，不下载".to_owned()),
                (Level::Warn, "3 个分片内容不完整，0.5 秒后重试".to_owned()),
            ]
        );
        // 同一次重试再报一遍不算新的；与已有的完全相同的又来一条，算一条新的
        assert_eq!(rendered(Some(&now), &now), []);
        let mut again = now.clone();
        again.retrying.push(retry(1));
        assert_eq!(
            rendered(Some(&now), &again),
            [(
                Level::Warn,
                "分片内容不完整，0.5 秒后第 1 次重试".to_owned()
            )]
        );

        let mut writing = now.clone();
        writing.stage = Stage::Writing;
        writing.retrying.clear();
        assert_eq!(
            rendered(Some(&now), &writing),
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
        let texts: Vec<String> = rendered(Some(&before), &now)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            texts,
            ["2 片无法获取，无法补录", "45 片在刷新前已过期，无法补录"]
        );
        assert_eq!(rendered(Some(&now), &now), []);
    }

    #[test]
    fn repeated_signals_are_counted_not_listed() {
        let mut signals = Vec::new();
        push(
            &mut signals,
            Some("10:00:00".into()),
            Level::Warn,
            Message::Raw("分片超时".into()),
        );
        push(
            &mut signals,
            Some("10:00:01".into()),
            Level::Warn,
            Message::Raw("分片超时".into()),
        );
        push(
            &mut signals,
            Some("10:00:02".into()),
            Level::Info,
            Message::Raw("开始写出".into()),
        );
        assert_eq!(signals.len(), 2);
        assert_eq!(
            (signals[0].repeat, signals[0].at.as_deref()),
            (2, Some("10:00:01"))
        );
        assert_eq!(signals[1].repeat, 1);
    }

    #[test]
    fn reasons_read_as_one_phrase() {
        assert_eq!(joined("分片", "HTTP 503"), "分片 HTTP 503");
        assert_eq!(joined("密钥", "超时"), "密钥超时");
    }
}
