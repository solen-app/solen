//! 三端后台系统原生通知：仅在主窗口退居后台或关闭时，对「整批/长时任务完成」「需人工登录或确认」「磁盘不足或失败」
//! 三类关键节点克制提醒，点击支持回传目标以聚焦对应任务或批次舞台。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use solen_app::{Batch, BatchId, BatchPhase, FailureKind, Status, Task, TaskId};
use tokio::sync::mpsc;

/// 单条独立任务被视为「长时任务」的最短运行耗时（秒）。
const LONG_TASK_DURATION: Duration = Duration::from_secs(30);
/// 单条独立任务被视为「大体积任务」的字节阈值（50 MB）。
const LARGE_TASK_BYTES: u64 = 50_000_000;

/// 点击系统通知后应聚焦的目标舞台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationTarget {
    Task(TaskId),
    Batch(BatchId),
}

/// 克制提醒的三类关键事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    /// 整批任务全部完成
    BatchDone,
    /// 长时或大体积单任务完成
    LongTaskDone,
    /// 任务需要人工登录、选轨或确认
    NeedsAttention,
    /// 磁盘空间不足或任务失败
    Failure { disk_full: bool },
}

/// 待派发的一条系统原生通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeNotice {
    pub kind: NotificationKind,
    pub target: NotificationTarget,
    pub title: String,
    pub body: String,
    pub critical: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskBucket {
    Active,
    Waiting,
    Done,
    Failed(FailureKind),
    Other,
}

impl TaskBucket {
    fn of(status: &Status) -> Self {
        match status {
            Status::Preparing | Status::Running | Status::Queued => Self::Active,
            Status::Waiting(_) => Self::Waiting,
            Status::Done => Self::Done,
            Status::Failed(f) => Self::Failed(f.kind),
            Status::Paused | Status::DiscardUnfinished => Self::Other,
        }
    }
}

/// 跟踪任务与批次的状态跃迁，决定在后台时应当发送哪些克制通知。
pub struct NotificationTracker {
    seeded: bool,
    seen_tasks: HashMap<TaskId, TaskBucket>,
    active_since: HashMap<TaskId, Instant>,
    notified_batches: HashSet<BatchId>,
}

impl NotificationTracker {
    pub fn new() -> Self {
        Self {
            seeded: false,
            seen_tasks: HashMap::new(),
            active_since: HashMap::new(),
            notified_batches: HashSet::new(),
        }
    }

    /// 根据当前任务列表与批次列表更新跟踪状态；仅当 `enabled && in_background` 时产出待发送的通知。
    /// 首次调用仅建立基线，绝不对启动前已存在的历史状态刷屏。
    pub fn poll(
        &mut self,
        tasks: &[&Task],
        batches: &[&Batch],
        enabled: bool,
        in_background: bool,
        now: Instant,
    ) -> Vec<NativeNotice> {
        let mut out = Vec::new();
        let current_ids: HashSet<TaskId> = tasks.iter().map(|t| t.id).collect();
        self.seen_tasks.retain(|id, _| current_ids.contains(id));
        self.active_since.retain(|id, _| current_ids.contains(id));

        if !self.seeded {
            for task in tasks {
                let bucket = TaskBucket::of(&task.status);
                self.seen_tasks.insert(task.id, bucket);
                if bucket == TaskBucket::Active {
                    self.active_since.insert(task.id, now);
                }
            }
            for batch in batches {
                if batch_all_done(batch, tasks) {
                    self.notified_batches.insert(batch.id);
                }
            }
            self.seeded = true;
            return out;
        }

        let mut completed_batches: HashSet<BatchId> = HashSet::new();
        for task in tasks {
            let next = TaskBucket::of(&task.status);
            let prev = self.seen_tasks.insert(task.id, next);
            if next == TaskBucket::Active {
                self.active_since.entry(task.id).or_insert(now);
            }
            if prev == Some(next) {
                continue;
            }
            let started = self.active_since.remove(&task.id);
            if !enabled || !in_background {
                if let Some(bid) = task.batch_id
                    && next == TaskBucket::Done
                    && batch_all_done_by_id(bid, batches, tasks)
                {
                    self.notified_batches.insert(bid);
                }
                continue;
            }
            match next {
                TaskBucket::Waiting => {
                    out.push(NativeNotice {
                        kind: NotificationKind::NeedsAttention,
                        target: NotificationTarget::Task(task.id),
                        title: tr!(
                            "Solen · 需要处理",
                            "Solen · 需要處理",
                            "Solen · Action needed"
                        )
                        .to_owned(),
                        body: tr_format!(
                            "「{}」需要登录或确认后才能继续",
                            "「{}」需要登入或確認後才能繼續",
                            "\"{}\" needs sign-in or confirmation",
                            truncate_title(&task.spec.title)
                        ),
                        critical: false,
                    });
                }
                TaskBucket::Failed(kind) => {
                    let disk_full = kind == FailureKind::Disk;
                    let (title, body) = if disk_full {
                        (
                            tr!(
                                "Solen · 磁盘空间不足",
                                "Solen · 磁碟空間不足",
                                "Solen · Disk space low"
                            )
                            .to_owned(),
                            tr_format!(
                                "「{}」因磁盘空间不足或写入受限已停止",
                                "「{}」因磁碟空間不足或寫入受限已停止",
                                "\"{}\" stopped due to low disk space",
                                truncate_title(&task.spec.title)
                            ),
                        )
                    } else {
                        (
                            tr!(
                                "Solen · 下载失败",
                                "Solen · 下載失敗",
                                "Solen · Download failed"
                            )
                            .to_owned(),
                            tr_format!(
                                "「{}」下载未能完成，请查看详情",
                                "「{}」下載未能完成，請檢視詳情",
                                "\"{}\" did not finish. Open to inspect.",
                                truncate_title(&task.spec.title)
                            ),
                        )
                    };
                    out.push(NativeNotice {
                        kind: NotificationKind::Failure { disk_full },
                        target: NotificationTarget::Task(task.id),
                        title,
                        body,
                        critical: disk_full,
                    });
                }
                TaskBucket::Done => {
                    if let Some(bid) = task.batch_id {
                        completed_batches.insert(bid);
                    } else {
                        let elapsed = started
                            .map(|t| now.saturating_duration_since(t))
                            .unwrap_or_default();
                        let bytes = task.result.as_ref().map_or(0, |r| r.bytes);
                        let is_live = task.spec.hls().is_some_and(|h| h.live);
                        if elapsed >= LONG_TASK_DURATION || bytes >= LARGE_TASK_BYTES || is_live {
                            out.push(NativeNotice {
                                kind: NotificationKind::LongTaskDone,
                                target: NotificationTarget::Task(task.id),
                                title: tr!(
                                    "Solen · 下载完成",
                                    "Solen · 下載完成",
                                    "Solen · Download complete"
                                )
                                .to_owned(),
                                body: truncate_title(&task.spec.title),
                                critical: false,
                            });
                        }
                    }
                }
                TaskBucket::Active | TaskBucket::Other => {}
            }
        }

        let live_batch_ids: HashSet<BatchId> = batches.iter().map(|b| b.id).collect();
        self.notified_batches
            .retain(|id| live_batch_ids.contains(id));

        if enabled && in_background {
            for bid in completed_batches {
                if self.notified_batches.contains(&bid) {
                    continue;
                }
                if let Some(batch) = batches.iter().find(|b| b.id == bid)
                    && batch_all_done(batch, tasks)
                {
                    self.notified_batches.insert(bid);
                    let count = batch.items.iter().filter(|i| i.task_id.is_some()).count();
                    out.push(NativeNotice {
                        kind: NotificationKind::BatchDone,
                        target: NotificationTarget::Batch(bid),
                        title: tr!(
                            "Solen · 批次已完成",
                            "Solen · 批次已完成",
                            "Solen · Batch complete"
                        )
                        .to_owned(),
                        body: tr_format!(
                            "「{}」全部 {count} 项已下载完成",
                            "「{}」全部 {count} 項已下載完成",
                            "\"{}\" finished all {count} items",
                            truncate_title(&batch.title)
                        ),
                        critical: false,
                    });
                }
            }
        }

        out
    }
}

fn batch_all_done_by_id(bid: BatchId, batches: &[&Batch], tasks: &[&Task]) -> bool {
    batches
        .iter()
        .find(|b| b.id == bid)
        .is_some_and(|b| batch_all_done(b, tasks))
}

fn batch_all_done(batch: &Batch, tasks: &[&Task]) -> bool {
    if batch.phase != BatchPhase::Active {
        return false;
    }
    let member_ids: Vec<TaskId> = batch.items.iter().filter_map(|i| i.task_id).collect();
    if member_ids.is_empty() {
        return false;
    }
    member_ids.iter().all(|tid| {
        tasks
            .iter()
            .find(|t| t.id == *tid)
            .is_some_and(|t| t.status == Status::Done)
    })
}

fn truncate_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.chars().count() <= 48 {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(48).collect();
        format!("{head}…")
    }
}

/// 在后台线程以平台原生方式发送一条系统通知；若平台支持点击回调，点击后经 `activated` 回传目标。
/// 限制同时存活的通知派发线程上限，避免系统通知进程长期阻塞时无限累积线程。
pub fn dispatch_native(notice: NativeNotice, activated: mpsc::UnboundedSender<NotificationTarget>) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MAX_ACTIVE_NOTIFIERS: usize = 8;
    static ACTIVE_NOTIFIERS: AtomicUsize = AtomicUsize::new(0);

    struct SlotGuard;
    impl Drop for SlotGuard {
        fn drop(&mut self) {
            ACTIVE_NOTIFIERS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    let prev = ACTIVE_NOTIFIERS.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        (n < MAX_ACTIVE_NOTIFIERS).then_some(n + 1)
    });
    if prev.is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("solen-notify".to_owned())
        .spawn(move || {
            let _guard = SlotGuard;
            send_platform_notice(&notice, &activated);
        });
    if spawned.is_err() {
        ACTIVE_NOTIFIERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(target_os = "macos")]
fn send_platform_notice(
    notice: &NativeNotice,
    _activated: &mpsc::UnboundedSender<NotificationTarget>,
) {
    let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        escape(&notice.body),
        escape(&notice.title)
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "linux")]
fn send_platform_notice(
    notice: &NativeNotice,
    activated: &mpsc::UnboundedSender<NotificationTarget>,
) {
    // 非紧急通知优先使用 libnotify >= 0.8 的 `--action` 支持点击回焦（带超时防止永久阻塞）；
    // 紧急通知或旧版 libnotify 不支持 `--action` 时回退为标准 `notify-send`。
    if !notice.critical {
        let mut cmd = std::process::Command::new("notify-send");
        cmd.args([
            "--app-name=Solen",
            "--expire-time=10000",
            "--action=open=Open",
            "--",
        ]);
        cmd.arg(&notice.title).arg(&notice.body);
        if let Ok(output) = cmd.stdin(std::process::Stdio::null()).output()
            && output.status.success()
        {
            if String::from_utf8_lossy(&output.stdout).trim() == "open" {
                let _ = activated.send(notice.target);
            }
            return;
        }
    }
    let mut fallback = std::process::Command::new("notify-send");
    fallback.args(["--app-name=Solen"]);
    if notice.critical {
        fallback.args(["--urgency=critical"]);
    }
    fallback.arg("--").arg(&notice.title).arg(&notice.body);
    let _ = fallback
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Windows Toast 通知使用的 AppUserModelID（与 `packaging/windows/solen.iss` 快捷方式保持一致）。
#[cfg(any(target_os = "windows", test))]
const WINDOWS_AUMID: &str = "io.github.solen-app.solen";
/// Windows 注册表 `AppUserModelId` 条目展示名（免安装便携版无开始菜单快捷方式时兜底）。
#[cfg(any(target_os = "windows", test))]
const WINDOWS_DISPLAY_NAME: &str = "Solen";

/// 构造 Windows Toast 通知 PowerShell 脚本：幂等注册当前用户 `HKCU\Software\Classes\AppUserModelId`
/// （同时兼容安装版与便携 ZIP 版）并使用统一的 `io.github.solen-app.solen` 发送通知。
#[cfg(any(target_os = "windows", test))]
fn build_windows_toast_script(title: &str, body: &str) -> String {
    let xml_escape = |s: &str| {
        let cleaned: String = s
            .chars()
            .filter(|&c| matches!(c, '\t' | '\n' | '\r') || c >= ' ')
            .collect();
        cleaned
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    };
    let ps_single = |s: &str| s.replace('\'', "''");
    let title = ps_single(&xml_escape(title));
    let body = ps_single(&xml_escape(body));
    format!(
        "$aumid = '{WINDOWS_AUMID}'; \
         $reg = 'HKCU:\\Software\\Classes\\AppUserModelId\\' + $aumid; \
         if (-not (Test-Path $reg)) {{ New-Item -Path $reg -Force > $null }}; \
         Set-ItemProperty -Path $reg -Name 'DisplayName' -Value '{WINDOWS_DISPLAY_NAME}' -Type String; \
         [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         $xml = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]::new(); \
         $xml.LoadXml('<toast><visual><binding template=\"ToastGeneric\"><text>{title}</text><text>{body}</text></binding></visual></toast>'); \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($aumid).Show($toast)"
    )
}

#[cfg(target_os = "windows")]
fn send_platform_notice(
    notice: &NativeNotice,
    _activated: &mpsc::UnboundedSender<NotificationTarget>,
) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script = build_windows_toast_script(&notice.title, &notice.body);
    let _ = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn send_platform_notice(
    _notice: &NativeNotice,
    _activated: &mpsc::UnboundedSender<NotificationTarget>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;
    use solen_app::{
        Ask, BatchItem, BatchItemId, BatchItemOverride, BatchMediaKind, BatchPreferences,
        BatchProbeMeta, BatchProbeState, BatchSource, Failure, Finished, web::Preference,
    };

    fn dummy_task(id: i64, status: Status, bytes: u64, batch_id: Option<BatchId>) -> Task {
        let mut row = crate::tasks::sample::row(status.clone(), false, None);
        row.task.id = TaskId(id);
        row.task.spec.title = format!("task-{id}");
        row.task.batch_id = batch_id;
        row.task.result = (status == Status::Done && bytes > 0).then_some(Finished {
            bytes,
            duration: None,
            resolution: None,
            segment_bytes: false,
            media: None,
        });
        row.task
    }

    #[test]
    fn tracker_notifies_only_key_transitions_when_enabled_and_background() {
        let mut tracker = NotificationTracker::new();
        let t0 = Instant::now();

        // 1. 首次 seed 不对已有历史状态刷屏
        let old_done = dummy_task(1, Status::Done, 100_000_000, None);
        let active_short = dummy_task(2, Status::Running, 0, None);
        let active_long = dummy_task(3, Status::Running, 0, None);
        let active_wait = dummy_task(4, Status::Running, 0, None);
        let active_disk = dummy_task(5, Status::Running, 0, None);
        assert!(
            tracker
                .poll(
                    &[
                        &old_done,
                        &active_short,
                        &active_long,
                        &active_wait,
                        &active_disk
                    ],
                    &[],
                    true,
                    true,
                    t0,
                )
                .is_empty()
        );

        // 2. 前台状态时不发通知
        let short_done = dummy_task(2, Status::Done, 1024, None);
        let long_done = dummy_task(3, Status::Done, 80_000_000, None);
        let wait_now = dummy_task(4, Status::Waiting(Ask::Confirm), 0, None);
        let disk_fail = dummy_task(
            5,
            Status::Failed(Failure {
                kind: FailureKind::Disk,
                message: "disk full".to_owned(),
                detail: None,
            }),
            0,
            None,
        );

        // 在后台触发三类关键节点：短小任务不通知，大体积完成、待确认、磁盘不足全部精确通知
        let notices = tracker.poll(
            &[&old_done, &short_done, &long_done, &wait_now, &disk_fail],
            &[],
            true,
            true,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(notices.len(), 3);
        assert!(notices.iter().any(|n| {
            n.kind == NotificationKind::LongTaskDone
                && n.target == NotificationTarget::Task(TaskId(3))
        }));
        assert!(notices.iter().any(|n| {
            n.kind == NotificationKind::NeedsAttention
                && n.target == NotificationTarget::Task(TaskId(4))
        }));
        assert!(notices.iter().any(|n| {
            n.kind == NotificationKind::Failure { disk_full: true }
                && n.critical
                && n.target == NotificationTarget::Task(TaskId(5))
        }));

        // 3. 同一状态重复 poll 绝不重复刷屏
        assert!(
            tracker
                .poll(
                    &[&old_done, &short_done, &long_done, &wait_now, &disk_fail],
                    &[],
                    true,
                    true,
                    t0 + Duration::from_secs(6),
                )
                .is_empty()
        );
    }

    #[test]
    fn batch_done_emits_single_batch_notification_without_per_item_spam() {
        let mut tracker = NotificationTracker::new();
        let t0 = Instant::now();
        let bid = BatchId(9);
        let mut batch = Batch {
            id: bid,
            title: "合集".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Active,
            preferences: BatchPreferences {
                max_height: None,
                web_preference: Preference::Compatible,
                audio_only: false,
                folder: std::path::PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" }),
                auto_categorize: false,
                naming_template: String::new(),
            },
            explicit_prefs: solen_app::BatchPreferenceMask::default(),
            proxy: solen_app::TaskProxy::default(),
            original_count: 2,
            created_at: 1,
            started_at: Some(2),
            items: vec![
                BatchItem {
                    id: BatchItemId(1),
                    batch_id: bid,
                    ordinal: 0,
                    raw_text: "https://a.test/1".to_owned(),
                    merged_lines: vec!["https://a.test/1".to_owned()],
                    merged_basis: None,
                    url: Some(hs_m3u8_core::Url::parse("https://a.test/1").unwrap()),
                    headers: Vec::new(),
                    checked: true,
                    user_toggled: false,
                    media_kind: BatchMediaKind::File,
                    probe_state: BatchProbeState::Ready,
                    meta: BatchProbeMeta::default(),
                    duplicate: solen_app::BatchDuplicate::None,
                    overrides: BatchItemOverride::default(),
                    task_id: Some(TaskId(10)),
                },
                BatchItem {
                    id: BatchItemId(2),
                    batch_id: bid,
                    ordinal: 1,
                    raw_text: "https://a.test/2".to_owned(),
                    merged_lines: vec!["https://a.test/2".to_owned()],
                    merged_basis: None,
                    url: Some(hs_m3u8_core::Url::parse("https://a.test/2").unwrap()),
                    headers: Vec::new(),
                    checked: true,
                    user_toggled: false,
                    media_kind: BatchMediaKind::File,
                    probe_state: BatchProbeState::Ready,
                    meta: BatchProbeMeta::default(),
                    duplicate: solen_app::BatchDuplicate::None,
                    overrides: BatchItemOverride::default(),
                    task_id: Some(TaskId(11)),
                },
            ],
        };
        let t10 = dummy_task(10, Status::Running, 0, Some(bid));
        let t11 = dummy_task(11, Status::Running, 0, Some(bid));
        assert!(
            tracker
                .poll(&[&t10, &t11], &[&batch], true, true, t0)
                .is_empty()
        );

        // 仅第一条完成：不发通知
        let t10_done = dummy_task(10, Status::Done, 100_000_000, Some(bid));
        assert!(
            tracker
                .poll(
                    &[&t10_done, &t11],
                    &[&batch],
                    true,
                    true,
                    t0 + Duration::from_secs(40)
                )
                .is_empty()
        );

        // 全部完成：仅发 1 条 BatchDone 通知
        let t11_done = dummy_task(11, Status::Done, 100_000_000, Some(bid));
        let notices = tracker.poll(
            &[&t10_done, &t11_done],
            &[&batch],
            true,
            true,
            t0 + Duration::from_secs(50),
        );
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, NotificationKind::BatchDone);
        assert_eq!(notices[0].target, NotificationTarget::Batch(bid));
        batch.phase = BatchPhase::Active;
    }

    #[test]
    fn windows_toast_script_uses_installer_aumid_and_registers_hkcu() {
        let script = build_windows_toast_script("Solen · Done", "a < b & 'c'");
        assert!(script.contains("$aumid = 'io.github.solen-app.solen'"));
        assert!(script.contains(r"HKCU:\Software\Classes\AppUserModelId\"));
        assert!(script.contains("-Name 'DisplayName' -Value 'Solen'"));
        assert!(script.contains("CreateToastNotifier($aumid).Show($toast)"));
        assert!(!script.contains("CreateToastNotifier('Solen')"));
        assert!(script.contains("a &lt; b &amp; &apos;c&apos;"));
    }
}
