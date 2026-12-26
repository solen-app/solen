//! 直播预约录制领域模型：支持预约等待开播、定时轮询检测上线、自动开录与定时分段/到点无人值守收尾。

use std::path::PathBuf;

use hs_m3u8_core::Url;
use serde::{Deserialize, Serialize};

use crate::{Error, TaskId};

/// 默认开播轮询间隔（秒）。
pub const DEFAULT_LIVE_POLL_INTERVAL_SECS: u32 = 30;
/// 默认等待开播超时时长（分钟）。
pub const DEFAULT_LIVE_MAX_WAIT_MINUTES: u32 = 180;
/// 最多允许保留的活跃直播预约条数。
pub const MAX_ACTIVE_LIVE_RESERVATIONS: usize = 64;

/// 直播预约编号（持久化于 SQLite `live_reservation` 表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LiveReservationId(pub i64);

/// 直播预约状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LiveReservationStatus {
    /// 尚未到达预约开始时间，静默等待墙钟触发
    Waiting,
    /// 已到预约时间，正在按间隔轻量探测直播间是否开播（不占下载槽位）
    Polling,
    /// 已检测到开播并正在录制（由关联 `active_task_id` 执行）
    Recording,
    /// 已按计划到达结束时间并完成收尾
    Done,
    /// 超过最长等待时间未开播，或建单/探活出现不可恢复错误
    Failed,
    /// 用户主动取消预约
    Cancelled,
}

impl LiveReservationStatus {
    pub fn code(self) -> &'static str {
        match self {
            LiveReservationStatus::Waiting => "waiting",
            LiveReservationStatus::Polling => "polling",
            LiveReservationStatus::Recording => "recording",
            LiveReservationStatus::Done => "done",
            LiveReservationStatus::Failed => "failed",
            LiveReservationStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "waiting" => Some(LiveReservationStatus::Waiting),
            "polling" => Some(LiveReservationStatus::Polling),
            "recording" => Some(LiveReservationStatus::Recording),
            "done" => Some(LiveReservationStatus::Done),
            "failed" => Some(LiveReservationStatus::Failed),
            "cancelled" => Some(LiveReservationStatus::Cancelled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            LiveReservationStatus::Waiting
                | LiveReservationStatus::Polling
                | LiveReservationStatus::Recording
        )
    }
}

/// 新建直播预约请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewLiveReservation {
    /// 预约标题（留空时从 URL 推导）
    #[serde(default)]
    pub title: String,
    /// 直播流地址（HTTP/HTTPS HLS/DASH 地址）
    pub url: String,
    /// 额外请求头（仅允许非空头名；不落明文日志）
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// 成品保存目录（绝对路径；None 时使用应用默认保存目录）
    #[serde(default)]
    pub folder: Option<PathBuf>,
    /// 预约开始监测/开录的 Unix 秒时间戳（可早于等于当前时间表示立即开始监测）
    pub start_at: i64,
    /// 定时停止收尾的 Unix 秒时间戳（可选；必须晚于 `start_at`）
    #[serde(default)]
    pub end_at: Option<i64>,
    /// 定时分段保存时长（分钟，可选；如 60 分钟自动优雅保存本段并无缝续开下一段）
    #[serde(default)]
    pub segment_minutes: Option<u32>,
    /// 等待开播轮询间隔（秒，默认 30 秒，最低 1 秒、最高 3600 秒）
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u32,
    /// 等待开播最长持续时间（分钟，默认 180 分钟，1..=1440）
    #[serde(default = "default_max_wait_minutes")]
    pub max_wait_minutes: u32,
    /// 可选：录制分段完成后自动执行的后处理预设 ID（`"none"` 表示不做后处理，None 表示按自动规则匹配）
    #[serde(default)]
    pub postprocess_preset_id: Option<String>,
}

fn default_poll_interval_secs() -> u32 {
    DEFAULT_LIVE_POLL_INTERVAL_SECS
}

fn default_max_wait_minutes() -> u32 {
    DEFAULT_LIVE_MAX_WAIT_MINUTES
}

impl NewLiveReservation {
    pub fn validate(&self) -> Result<Url, Error> {
        let parsed = Url::parse(self.url.trim())
            .map_err(|e| Error::InvalidInput(format!("直播预约地址无效：{e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::InvalidInput(
                "直播预约地址须以 http:// 或 https:// 开头".to_owned(),
            ));
        }
        for (name, value) in &self.headers {
            hs_m3u8_core::check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        if let Some(folder) = &self.folder
            && !folder.is_absolute()
        {
            return Err(Error::InvalidInput(
                "直播预约保存目录必须为绝对路径".to_owned(),
            ));
        }
        if self.start_at <= 0 {
            return Err(Error::InvalidInput("直播预约开始时间无效".to_owned()));
        }
        if let Some(end_at) = self.end_at
            && end_at <= self.start_at
        {
            return Err(Error::InvalidInput(
                "直播预约结束时间必须晚于开始时间".to_owned(),
            ));
        }
        if let Some(seg) = self.segment_minutes
            && !(1..=1440).contains(&seg)
        {
            return Err(Error::InvalidInput(
                "定时分段时长须在 1–1440 分钟之间".to_owned(),
            ));
        }
        if !(1..=3600).contains(&self.poll_interval_secs) {
            return Err(Error::InvalidInput(
                "开播轮询间隔须在 1–3600 秒之间".to_owned(),
            ));
        }
        if !(1..=1440).contains(&self.max_wait_minutes) {
            return Err(Error::InvalidInput(
                "最长等待开播时间须在 1–1440 分钟之间".to_owned(),
            ));
        }
        Ok(parsed)
    }
}

/// 持久化直播预约快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveReservation {
    pub id: LiveReservationId,
    pub title: String,
    pub url: String,
    pub folder: PathBuf,
    pub start_at: i64,
    pub end_at: Option<i64>,
    pub segment_minutes: Option<u32>,
    pub poll_interval_secs: u32,
    pub max_wait_minutes: u32,
    pub status: LiveReservationStatus,
    pub active_task_id: Option<TaskId>,
    pub segment_started_at: Option<i64>,
    pub recorded_task_ids: Vec<TaskId>,
    pub last_probe_at: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    #[serde(default)]
    pub postprocess_preset_id: Option<String>,
}
