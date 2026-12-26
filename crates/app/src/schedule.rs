//! 计划调度与完成后安全电源动作：
//! - 分时段并发上限与全局限速计划（[`DownloadSchedule`]），支持跨日窗口（如 23:00–07:00）
//! - 「全部必选任务完成后睡眠或关机」的安全门禁（[`AfterQueueAction`]、[`evaluate_after_queue_gate`]）

use std::collections::HashSet;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::{Error, Settings, Status, Task};

/// 分时段规则数量上限。
pub const MAX_SCHEDULE_RULES: usize = 32;
/// 全部完成后执行睡眠或关机前的默认可取消倒计时（秒）。
pub const DEFAULT_POWER_COUNTDOWN_SECS: u32 = 60;

/// 某时段内的全局限速覆盖策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScheduleLimit {
    /// 沿用常规全局限速设置
    #[default]
    Inherit,
    /// 本时段解除限速（全速下载）
    Unlimited,
    /// 本时段覆盖为指定限速（字节每秒）
    Bytes(NonZeroU64),
}

impl Serialize for ScheduleLimit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ScheduleLimit::Inherit => serializer.serialize_str("inherit"),
            ScheduleLimit::Unlimited => serializer.serialize_str("unlimited"),
            ScheduleLimit::Bytes(bps) => serializer.serialize_u64(bps.get()),
        }
    }
}

impl<'de> Deserialize<'de> for ScheduleLimit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = ScheduleLimit;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"inherit\"、\"unlimited\" 或正整数（字节每秒）")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v {
                    "inherit" => Ok(ScheduleLimit::Inherit),
                    "unlimited" => Ok(ScheduleLimit::Unlimited),
                    _ => Err(E::custom(format!("未知的时段限速取值：{v}"))),
                }
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                let nz = NonZeroU64::new(v)
                    .ok_or_else(|| E::custom("时段限速必须大于 0（解除限速请用 \"unlimited\"）"))?;
                if i64::try_from(nz.get()).is_err() {
                    return Err(E::custom("时段限速超出允许范围"));
                }
                Ok(ScheduleLimit::Bytes(nz))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if v <= 0 {
                    return Err(E::custom(
                        "时段限速必须大于 0（解除限速请用 \"unlimited\"）",
                    ));
                }
                Ok(ScheduleLimit::Bytes(
                    NonZeroU64::new(v as u64).expect("正数非零"),
                ))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// 单条分时段并发与限速规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRule {
    /// 规则唯一标识（1–64 字节 ASCII 字母、数字、`-` 或 `_`）
    pub id: String,
    /// 展示名称（如「夜间全速」「白天办公限速」）
    pub name: String,
    /// 是否启用本条规则
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 生效星期位掩码：bit 0 = 周一 .. bit 6 = 周日，取值 `1..=127`（127 表示每天）
    pub days_mask: u8,
    /// 开始时刻：自 00:00 起的分钟数（`0..1440`）
    pub start_minute: u16,
    /// 结束时刻：自 00:00 起的分钟数（`0..1440`，不含该分钟；大于 `start_minute` 为当日区间，小于 `start_minute` 为跨午夜区间）
    pub end_minute: u16,
    /// 本时段覆盖的最大并发任务数；`None` 表示沿用常规并发设置
    #[serde(default)]
    pub max_concurrent: Option<u8>,
    /// 本时段覆盖的全局限速策略
    #[serde(default)]
    pub download_limit: ScheduleLimit,
}

fn default_true() -> bool {
    true
}

impl ScheduleRule {
    /// 校验规则字段合法性。
    pub fn check(&self) -> Result<(), Error> {
        let id = self.id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(Error::InvalidInput(format!(
                "调度规则标识不合法（仅允许 1–64 位字母、数字、-、_）：{}",
                self.id
            )));
        }
        let name = self.name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err(Error::InvalidInput("调度规则名称需为 1–64 字节".to_owned()));
        }
        if self.days_mask == 0 || self.days_mask > 0b0111_1111 {
            return Err(Error::InvalidInput(
                "调度规则须至少选择一天（daysMask 应在 1..=127）".to_owned(),
            ));
        }
        if self.start_minute >= 1440 || self.end_minute >= 1440 {
            return Err(Error::InvalidInput(
                "调度规则起止时刻须在 00:00–23:59（0..1440）之间".to_owned(),
            ));
        }
        if self.start_minute == self.end_minute {
            return Err(Error::InvalidInput(
                "调度规则的开始与结束时刻不能相同".to_owned(),
            ));
        }
        if let Some(count) = self.max_concurrent
            && !Settings::MAX_CONCURRENT.contains(&count)
        {
            return Err(Error::MaxConcurrent(count));
        }
        if let ScheduleLimit::Bytes(bps) = self.download_limit
            && i64::try_from(bps.get()).is_err()
        {
            return Err(Error::InvalidInput("调度规则限速值超出允许范围".to_owned()));
        }
        Ok(())
    }

    /// 判断本地 `(weekday_0_mon, minute_of_day)` 是否落在本条规则的时间窗口内。
    ///
    /// - `weekday_0_mon`：`0` 为周一，…，`6` 为周日。
    /// - 跨午夜规则（`start_minute > end_minute`，如 `23:00` → `07:00`）：
    ///   - `minute_of_day >= start_minute` 属于当日开启的窗口，按当日 `weekday_0_mon` 匹配；
    ///   - `minute_of_day < end_minute` 属于前一日跨过午夜延续的窗口，按 `(weekday_0_mon + 6) % 7` 匹配。
    pub fn matches(&self, weekday_0_mon: u8, minute_of_day: u16) -> bool {
        if !self.enabled || weekday_0_mon >= 7 || minute_of_day >= 1440 {
            return false;
        }
        if self.start_minute < self.end_minute {
            let day_bit = 1u8 << weekday_0_mon;
            (self.days_mask & day_bit) != 0
                && minute_of_day >= self.start_minute
                && minute_of_day < self.end_minute
        } else if self.start_minute > self.end_minute {
            if minute_of_day >= self.start_minute {
                let day_bit = 1u8 << weekday_0_mon;
                (self.days_mask & day_bit) != 0
            } else if minute_of_day < self.end_minute {
                let prev_day = (weekday_0_mon + 6) % 7;
                let prev_bit = 1u8 << prev_day;
                (self.days_mask & prev_bit) != 0
            } else {
                false
            }
        } else {
            false
        }
    }
}

/// 全局分时段并发与限速调度计划。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSchedule {
    /// 是否启用分时段计划（关闭时始终按基准设置运行，但保留已编辑的规则）
    #[serde(default)]
    pub enabled: bool,
    /// 按优先顺序排列的规则列表；同时命中多条时采用第一条
    #[serde(default)]
    pub rules: Vec<ScheduleRule>,
}

impl DownloadSchedule {
    /// 内置示例预设：夜间全速（23:00–07:00 不限速、并发 5）+ 白天办公限速（09:00–18:00 限速 5 MB/s、并发 2）。
    pub fn default_preset() -> Self {
        Self {
            enabled: false,
            rules: vec![
                ScheduleRule {
                    id: "night-full".to_owned(),
                    name: "夜间全速".to_owned(),
                    enabled: true,
                    days_mask: 0b0111_1111,
                    start_minute: 23 * 60,
                    end_minute: 7 * 60,
                    max_concurrent: Some(5),
                    download_limit: ScheduleLimit::Unlimited,
                },
                ScheduleRule {
                    id: "daytime-quiet".to_owned(),
                    name: "白天限速".to_owned(),
                    enabled: true,
                    days_mask: 0b0011_1111 & 0b0001_1111, // 周一至周五
                    start_minute: 9 * 60,
                    end_minute: 18 * 60,
                    max_concurrent: Some(2),
                    download_limit: ScheduleLimit::Bytes(
                        NonZeroU64::new(5 * 1024 * 1024).expect("5 MiB/s > 0"),
                    ),
                },
            ],
        }
    }

    /// 校验并规范化整个调度计划。
    pub fn check(&self) -> Result<(), Error> {
        if self.rules.len() > MAX_SCHEDULE_RULES {
            return Err(Error::InvalidInput(format!(
                "分时段调度规则最多保留 {MAX_SCHEDULE_RULES} 条"
            )));
        }
        let mut seen = HashSet::with_capacity(self.rules.len());
        for rule in &self.rules {
            rule.check()?;
            if !seen.insert(rule.id.as_str()) {
                return Err(Error::InvalidInput(format!(
                    "调度规则标识重复：{}",
                    rule.id
                )));
            }
        }
        Ok(())
    }

    /// 在指定的本地星期与分钟下，计算当前生效的并发上限、全局限速与命中规则。
    pub fn effective_at(
        &self,
        weekday_0_mon: u8,
        minute_of_day: u16,
        base_concurrent: u8,
        base_limit: Option<NonZeroU64>,
    ) -> EffectiveLimits {
        if !self.enabled {
            return EffectiveLimits {
                max_concurrent: base_concurrent,
                download_limit: base_limit,
                active_rule_id: None,
                active_rule_name: None,
            };
        }
        if let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.matches(weekday_0_mon, minute_of_day))
        {
            let max_concurrent = rule.max_concurrent.unwrap_or(base_concurrent);
            let download_limit = match rule.download_limit {
                ScheduleLimit::Inherit => base_limit,
                ScheduleLimit::Unlimited => None,
                ScheduleLimit::Bytes(bps) => Some(bps),
            };
            return EffectiveLimits {
                max_concurrent,
                download_limit,
                active_rule_id: Some(rule.id.clone()),
                active_rule_name: Some(rule.name.clone()),
            };
        }
        EffectiveLimits {
            max_concurrent: base_concurrent,
            download_limit: base_limit,
            active_rule_id: None,
            active_rule_name: None,
        }
    }

    /// 按当前系统本地时钟计算生效并发上限与全局限速。
    pub fn effective_now(
        &self,
        base_concurrent: u8,
        base_limit: Option<NonZeroU64>,
    ) -> EffectiveLimits {
        let now = jiff::ZonedDateTime::now();
        let weekday_0_mon = now.weekday().to_monday_zero_offset() as u8;
        let minute_of_day = u16::from(now.hour() as u8) * 60 + u16::from(now.minute() as u8);
        self.effective_at(weekday_0_mon, minute_of_day, base_concurrent, base_limit)
    }
}

/// 当前时刻实际生效的全局并发与限速快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveLimits {
    pub max_concurrent: u8,
    pub download_limit: Option<NonZeroU64>,
    pub active_rule_id: Option<String>,
    pub active_rule_name: Option<String>,
}

/// 全部必选任务完成后的系统动作（会话级内存状态，重启不持久化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AfterQueueAction {
    #[default]
    None,
    Sleep,
    Shutdown,
}

/// 阻止自动睡眠/关机执行的具体原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AfterQueueBlockReason {
    FailedTasks { count: usize },
    WaitingTasks { count: usize },
    ActiveLiveRecordings { count: usize },
    ActivePostProcessing { count: usize },
}

/// 全部完成后自动睡眠/关机的门禁判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterQueueGate {
    /// 尚未启用，或仍有下载/准备/排队/定时任务未结束，继续等待
    Pending,
    /// 活跃任务已清空，但存在失败项、待人工确认项、直播录制或必选后处理，**严禁执行**
    Blocked(Vec<AfterQueueBlockReason>),
    /// 全部必选任务已完成且无任何阻止条件，可以进入可取消倒计时
    Ready,
}

/// 当前「全部完成后动作」的实时状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AfterQueueState {
    pub action: AfterQueueAction,
    /// 已进入倒计时时的剩余秒数（`Some(1..=60)`），随时可取消
    pub countdown_secs: Option<u32>,
    /// 最近一次因存在失败/待确认/直播/后处理而被拦截的原因列表
    pub blocked_reasons: Vec<AfterQueueBlockReason>,
}

/// 按当前全部任务状态与后处理占用数，判定是否允许进入「全部完成后睡眠/关机」倒计时。
///
/// 不变量：
/// - 若存在任何 `Running`（非直播）、`Preparing`、`Queued`、带有 `scheduled_at` 的任务，或进行中的必选后处理/校验（`active_post_processing > 0`），
///   返回 [`AfterQueueGate::Pending`]（等待其完成，绝不进入倒计时，也不误取消动作）；
/// - 若存在任何正在录制的直播任务、`Failed` 任务、`DiscardUnfinished` 异常未清理任务或 `Waiting(_)` 待人工处理任务，
///   一律返回 [`AfterQueueGate::Blocked`]，**严禁触发自动睡眠或关机**；
/// - 仅当 `completed_any` 为 `true`（本轮武装期间确实有必选任务真正到达 `Status::Done`）且上述全部清空时，返回 [`AfterQueueGate::Ready`]。
pub fn evaluate_after_queue_gate(
    action: AfterQueueAction,
    completed_any: bool,
    had_failure_or_wait: bool,
    tasks: &[Task],
    active_post_processing: usize,
    checksum_failures: usize,
) -> AfterQueueGate {
    if action == AfterQueueAction::None
        || (!completed_any && !had_failure_or_wait && checksum_failures == 0)
    {
        return AfterQueueGate::Pending;
    }

    let mut active_non_live = 0usize;
    let mut active_live = 0usize;
    let mut failed = 0usize;
    let mut waiting = 0usize;

    for task in tasks {
        match &task.status {
            Status::Running => {
                if task.spec.is_live() {
                    active_live += 1;
                } else {
                    active_non_live += 1;
                }
            }
            Status::Preparing | Status::Queued => {
                active_non_live += 1;
            }
            Status::Paused if task.scheduled_at.is_some() => {
                active_non_live += 1;
            }
            Status::Failed(_) | Status::DiscardUnfinished => {
                failed += 1;
            }
            Status::Waiting(_) => {
                waiting += 1;
            }
            Status::Paused | Status::Done => {}
        }
    }

    if active_non_live > 0 || active_post_processing > 0 {
        return AfterQueueGate::Pending;
    }

    let mut reasons = Vec::new();
    if active_live > 0 {
        reasons.push(AfterQueueBlockReason::ActiveLiveRecordings { count: active_live });
    }
    if failed + checksum_failures > 0 {
        reasons.push(AfterQueueBlockReason::FailedTasks {
            count: failed + checksum_failures,
        });
    }
    if waiting > 0 {
        reasons.push(AfterQueueBlockReason::WaitingTasks { count: waiting });
    }

    if !reasons.is_empty() {
        return AfterQueueGate::Blocked(reasons);
    }

    if !completed_any {
        return AfterQueueGate::Pending;
    }

    AfterQueueGate::Ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ask, Failure, FailureKind, FileSpec, Kind, OutputSpec, TaskId, TaskSpec};
    use hs_m3u8_core::Url;
    use std::path::PathBuf;

    fn dummy_task(id: i64, status: Status, live: bool, scheduled_at: Option<i64>) -> Task {
        let kind = if live {
            Kind::Hls(crate::HlsSpec {
                preference: crate::StoredPreference::try_from(
                    &hs_m3u8_core::hls::Preference::default(),
                )
                .unwrap(),
                output: OutputSpec::Mp4(PathBuf::from("/tmp/live.mp4")),
                live: true,
                audio_only: false,
                subtitles: crate::SubtitleDelivery::Embed,
                clip: None,
                live_options: crate::LiveRecordOptions::default(),
            })
        } else {
            Kind::File(FileSpec {
                path: PathBuf::from(format!("/tmp/file-{id}.bin")),
                expected: crate::Expected::default(),
                chunk_size: None,
            })
        };
        Task {
            id: TaskId(id),
            spec: TaskSpec {
                title: format!("task-{id}"),
                url: Url::parse("https://example.com/a.bin").unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind,
            },
            work_dir: None,
            status,
            created_at: 1_700_000_000,
            total: None,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: std::time::Duration::ZERO,
            queue_pos: id,
            proxy: crate::TaskProxy::default(),
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            web_saved_bytes: 0,
            recording: crate::RecordingLog::default(),
            flv_segments: Vec::new(),
            scheduled_at,
        }
    }

    #[test]
    fn cross_midnight_schedule_matches_correctly_across_weekdays() {
        // 周五（bit 4）23:00 到 次日 07:00 全速、并发 6
        let schedule = DownloadSchedule {
            enabled: true,
            rules: vec![ScheduleRule {
                id: "fri-night".to_owned(),
                name: "周五夜间".to_owned(),
                enabled: true,
                days_mask: 1 << 4,
                start_minute: 23 * 60,
                end_minute: 7 * 60,
                max_concurrent: Some(6),
                download_limit: ScheduleLimit::Unlimited,
            }],
        };
        schedule.check().unwrap();
        let base_limit = NonZeroU64::new(2_000_000);

        // 周五 22:59 不命中
        let before = schedule.effective_at(4, 22 * 60 + 59, 3, base_limit);
        assert_eq!(before.max_concurrent, 3);
        assert_eq!(before.download_limit, base_limit);
        assert_eq!(before.active_rule_id, None);

        // 周五 23:00 命中
        let start = schedule.effective_at(4, 23 * 60, 3, base_limit);
        assert_eq!(start.max_concurrent, 6);
        assert_eq!(start.download_limit, None);
        assert_eq!(start.active_rule_id.as_deref(), Some("fri-night"));

        // 周六 03:30 属于周五跨日延续，命中
        let after_midnight = schedule.effective_at(5, 3 * 60 + 30, 3, base_limit);
        assert_eq!(after_midnight.max_concurrent, 6);
        assert_eq!(after_midnight.download_limit, None);

        // 周六 07:00 不含结束边界，不命中
        let at_end = schedule.effective_at(5, 7 * 60, 3, base_limit);
        assert_eq!(at_end.max_concurrent, 3);
        assert_eq!(at_end.download_limit, base_limit);

        // 周日 03:30（周六未勾选），不命中
        let sun_morning = schedule.effective_at(6, 3 * 60 + 30, 3, base_limit);
        assert_eq!(sun_morning.max_concurrent, 3);
    }

    #[test]
    fn schedule_rule_validation_rejects_empty_range_and_duplicates() {
        let mut rule = ScheduleRule {
            id: "r1".to_owned(),
            name: "test".to_owned(),
            enabled: true,
            days_mask: 1,
            start_minute: 600,
            end_minute: 600,
            max_concurrent: None,
            download_limit: ScheduleLimit::Inherit,
        };
        assert!(rule.check().is_err());

        rule.end_minute = 700;
        rule.days_mask = 0;
        assert!(rule.check().is_err());

        rule.days_mask = 1;
        let dup = DownloadSchedule {
            enabled: true,
            rules: vec![rule.clone(), rule],
        };
        assert!(dup.check().is_err());
    }

    #[test]
    fn after_queue_gate_blocks_failed_waiting_live_and_post_processing() {
        let done = dummy_task(1, Status::Done, false, None);
        let failed = dummy_task(
            2,
            Status::Failed(Failure {
                kind: FailureKind::Network,
                message: "timeout".to_owned(),
                detail: None,
            }),
            false,
            None,
        );
        let waiting = dummy_task(3, Status::Waiting(Ask::Confirm), false, None);
        let live = dummy_task(4, Status::Running, true, None);
        let scheduled = dummy_task(5, Status::Paused, false, Some(2_000_000_000));

        // 存在定时任务仍在等待：Pending
        assert_eq!(
            evaluate_after_queue_gate(
                AfterQueueAction::Shutdown,
                true,
                false,
                &[done.clone(), scheduled],
                0,
                0,
            ),
            AfterQueueGate::Pending
        );

        // 存在进行中校验/后处理：Pending（等待完成，不取消动作）
        assert_eq!(
            evaluate_after_queue_gate(
                AfterQueueAction::Shutdown,
                true,
                false,
                std::slice::from_ref(&done),
                1,
                0,
            ),
            AfterQueueGate::Pending
        );

        // 校验失败时即使任务表状态为 Done 也必须拦截取消自动关机
        assert_eq!(
            evaluate_after_queue_gate(
                AfterQueueAction::Shutdown,
                true,
                true,
                std::slice::from_ref(&done),
                0,
                1,
            ),
            AfterQueueGate::Blocked(vec![AfterQueueBlockReason::FailedTasks { count: 1 }])
        );

        // 仅有手动暂停任务且无任何完成记录：Pending（绝不误关机）
        let paused = dummy_task(6, Status::Paused, false, None);
        assert_eq!(
            evaluate_after_queue_gate(AfterQueueAction::Shutdown, false, false, &[paused], 0, 0),
            AfterQueueGate::Pending
        );

        // 存在失败 + DiscardUnfinished + 待确认 + 直播：严禁关机，全部列出原因
        let unfinished = dummy_task(7, Status::DiscardUnfinished, false, None);
        let gate = evaluate_after_queue_gate(
            AfterQueueAction::Shutdown,
            true,
            true,
            &[done.clone(), failed, unfinished, waiting, live],
            0,
            0,
        );
        assert_eq!(
            gate,
            AfterQueueGate::Blocked(vec![
                AfterQueueBlockReason::ActiveLiveRecordings { count: 1 },
                AfterQueueBlockReason::FailedTasks { count: 2 },
                AfterQueueBlockReason::WaitingTasks { count: 1 },
            ])
        );

        // 仅剩已完成任务且无后处理：允许进入倒计时
        assert_eq!(
            evaluate_after_queue_gate(AfterQueueAction::Sleep, true, false, &[done], 0, 0),
            AfterQueueGate::Ready
        );
    }
}
