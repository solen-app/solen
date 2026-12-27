//! 后台有损转码配置、转码队列与直播预约的独立 SQLite 持久化层（迁移 v40）。
//!
//! 事务边界完全由服务层持有（本模块只接收已开启的 `&Transaction<'_>`），
//! 不与 `task` / `settings` 表耦合，确保断电重启后能精准恢复或重试后处理步骤而零源流量重下。

use std::path::PathBuf;

use rusqlite::{OptionalExtension as _, Transaction, params};
use solen_toolbox::ConflictPolicy;

use crate::live_reservation::{LiveReservation, LiveReservationId, LiveReservationStatus};
use crate::transcode::{
    HwAccelKind, TranscodeConfig, TranscodeEngineMode, TranscodeJob, TranscodeJobId,
    TranscodeJobStatus, TranscodePreset, unix_now,
};
use crate::{Error, TaskId};

/// 第 43 版：新增独立后台有损转码配置表、转码作业队列表与直播预约表。
pub(crate) fn migrate_v43(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE transcode_config (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            engine_mode TEXT NOT NULL DEFAULT 'auto'
                CHECK (engine_mode IN ('auto', 'component', 'custom-path')),
            custom_ffmpeg_path TEXT,
            component_manifest_url TEXT,
            max_concurrent INTEGER NOT NULL DEFAULT 1
                CHECK (max_concurrent BETWEEN 1 AND 2),
            min_free_bytes INTEGER NOT NULL DEFAULT 1073741824
                CHECK (min_free_bytes >= 0),
            prefer_hw_accel INTEGER NOT NULL DEFAULT 1
                CHECK (prefer_hw_accel IN (0, 1))
        );
        INSERT INTO transcode_config (id) VALUES (1);

        CREATE TABLE transcode_job (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_task_id INTEGER,
            source_path TEXT NOT NULL,
            source_sha256 TEXT,
            preset_json TEXT NOT NULL
                CHECK (json_valid(preset_json)),
            output_dir TEXT,
            output_name TEXT,
            conflict TEXT NOT NULL DEFAULT 'auto-number'
                CHECK (conflict IN ('auto-number', 'fail')),
            prefer_hw_accel INTEGER
                CHECK (prefer_hw_accel IS NULL OR prefer_hw_accel IN (0, 1)),
            final_path TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('queued', 'running', 'done', 'failed', 'cancelled')),
            progress_permille INTEGER NOT NULL DEFAULT 0
                CHECK (progress_permille BETWEEN 0 AND 1000),
            stage TEXT NOT NULL DEFAULT 'queued',
            encoder_used TEXT,
            hw_accel TEXT,
            target_bytes INTEGER,
            output_bytes INTEGER,
            error_kind TEXT,
            error TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            finished_at INTEGER
        );
        CREATE INDEX idx_transcode_job_status_created
            ON transcode_job(status, created_at, id);

        CREATE TABLE live_reservation (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers_json TEXT NOT NULL DEFAULT '[]'
                CHECK (json_valid(headers_json)),
            folder TEXT NOT NULL,
            start_at INTEGER NOT NULL,
            end_at INTEGER,
            segment_minutes INTEGER
                CHECK (segment_minutes IS NULL OR segment_minutes BETWEEN 1 AND 1440),
            poll_interval_secs INTEGER NOT NULL DEFAULT 30
                CHECK (poll_interval_secs BETWEEN 1 AND 3600),
            max_wait_minutes INTEGER NOT NULL DEFAULT 180
                CHECK (max_wait_minutes BETWEEN 1 AND 1440),
            status TEXT NOT NULL
                CHECK (status IN ('waiting', 'polling', 'recording', 'done', 'failed', 'cancelled')),
            active_task_id INTEGER,
            segment_started_at INTEGER,
            recorded_task_ids_json TEXT NOT NULL DEFAULT '[]'
                CHECK (json_valid(recorded_task_ids_json)),
            last_probe_at INTEGER,
            last_error TEXT,
            created_at INTEGER NOT NULL,
            finished_at INTEGER
        );
        CREATE INDEX idx_live_reservation_status_start
            ON live_reservation(status, start_at, id);",
    )?;
    Ok(())
}

pub(crate) fn load_config(tx: &Transaction<'_>) -> Result<TranscodeConfig, Error> {
    let row = tx
        .query_row(
            "SELECT engine_mode, custom_ffmpeg_path, component_manifest_url, max_concurrent, min_free_bytes, prefer_hw_accel
             FROM transcode_config WHERE id = 1",
            [],
            |row| {
                let mode_str: String = row.get(0)?;
                let custom_path: Option<String> = row.get(1)?;
                let manifest_url: Option<String> = row.get(2)?;
                let max_concurrent: i64 = row.get(3)?;
                let min_free_bytes: i64 = row.get(4)?;
                let prefer_hw: i64 = row.get(5)?;
                Ok((
                    mode_str,
                    custom_path,
                    manifest_url,
                    max_concurrent,
                    min_free_bytes,
                    prefer_hw,
                ))
            },
        )
        .optional()?;
    let Some((mode_str, custom_path, manifest_url, max_concurrent, min_free_bytes, prefer_hw)) =
        row
    else {
        return Ok(TranscodeConfig::default());
    };
    Ok(TranscodeConfig {
        engine_mode: TranscodeEngineMode::parse(&mode_str).unwrap_or_default(),
        custom_ffmpeg_path: custom_path.map(PathBuf::from),
        component_manifest_url: manifest_url,
        max_concurrent: u8::try_from(max_concurrent).unwrap_or(1).clamp(1, 2),
        min_free_bytes: u64::try_from(min_free_bytes).unwrap_or(0),
        prefer_hw_accel: prefer_hw != 0,
    })
}

pub(crate) fn save_config(tx: &Transaction<'_>, config: &TranscodeConfig) -> Result<(), Error> {
    let custom = config
        .custom_ffmpeg_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let manifest = config
        .component_manifest_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let min_free = i64::try_from(config.min_free_bytes).unwrap_or(i64::MAX);
    tx.execute(
        "UPDATE transcode_config
         SET engine_mode = ?1,
             custom_ffmpeg_path = ?2,
             component_manifest_url = ?3,
             max_concurrent = ?4,
             min_free_bytes = ?5,
             prefer_hw_accel = ?6
         WHERE id = 1",
        params![
            config.engine_mode.code(),
            custom,
            manifest,
            i64::from(config.max_concurrent),
            min_free,
            i64::from(config.prefer_hw_accel),
        ],
    )?;
    Ok(())
}

/// 进程重启/断电恢复：把上次异常中止时停留在 `running` 的转码作业标为 `failed`，供用户零源流量一键重试。
pub(crate) fn recover_interrupted_transcode_jobs(
    tx: &Transaction<'_>,
) -> Result<Vec<TranscodeJob>, Error> {
    let now = unix_now();
    tx.execute(
        "UPDATE transcode_job
         SET status = 'failed',
             stage = 'failed',
             error_kind = 'interrupted',
             error = '上次转码因应用退出或断电中断，原文件完好无损，可直接重试且不重新下载源文件',
             finished_at = ?1
         WHERE status = 'running'",
        params![now],
    )?;
    list_transcode_jobs(tx)
}

/// 进程重启/断电恢复：把上次异常中止时停留在 `recording` 的直播预约按是否已到 `end_at` 恢复为 `done` 或 `polling`，
/// 避免主任务库将旧运行任务恢复为 `Paused` 后被误判为用户手动暂停而永久取消。
pub(crate) fn recover_interrupted_live_reservations(tx: &Transaction<'_>) -> Result<usize, Error> {
    let now = unix_now();
    let done_n = tx.execute(
        "UPDATE live_reservation
         SET status = 'done',
             active_task_id = NULL,
             segment_started_at = NULL,
             last_error = NULL,
             finished_at = ?1
         WHERE status = 'recording' AND end_at IS NOT NULL AND end_at <= ?1",
        params![now],
    )?;
    let poll_n = tx.execute(
        "UPDATE live_reservation
         SET status = 'polling',
             start_at = MAX(start_at, ?1),
             active_task_id = NULL,
             segment_started_at = NULL,
             last_error = NULL
         WHERE status = 'recording' AND (end_at IS NULL OR end_at > ?1)",
        params![now],
    )?;
    Ok(done_n + poll_n)
}

/// 首次锁定转码作业的原文件 SHA-256（仅当原值为 NULL 时写入，后续重试严禁覆写）。
pub(crate) fn lock_transcode_source_sha256(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
    source_sha256: &str,
) -> Result<(), Error> {
    tx.execute(
        "UPDATE transcode_job
         SET source_sha256 = COALESCE(source_sha256, ?2)
         WHERE id = ?1 AND status = 'running'",
        params![id.0, source_sha256],
    )?;
    Ok(())
}

/// 插入新转码作业的数据库行参数。
pub(crate) struct NewTranscodeRow<'a> {
    pub source_task_id: Option<TaskId>,
    pub source_path: &'a std::path::Path,
    pub source_sha256: Option<&'a str>,
    pub preset: &'a TranscodePreset,
    pub output_dir: Option<&'a std::path::Path>,
    pub output_name: Option<&'a str>,
    pub conflict: ConflictPolicy,
    pub prefer_hw_accel: Option<bool>,
}

pub(crate) fn insert_transcode_job(
    tx: &Transaction<'_>,
    row: &NewTranscodeRow<'_>,
) -> Result<TranscodeJob, Error> {
    let preset_json = serde_json::to_string(row.preset)
        .map_err(|e| Error::InvalidInput(format!("序列化转码预设失败：{e}")))?;
    let conflict_code = match row.conflict {
        ConflictPolicy::AutoNumber => "auto-number",
        ConflictPolicy::Fail => "fail",
    };
    let target_bytes = row
        .preset
        .target_bytes()
        .and_then(|v| i64::try_from(v).ok());
    let now = unix_now();
    tx.execute(
        "INSERT INTO transcode_job (
            source_task_id, source_path, source_sha256, preset_json, output_dir, output_name,
            conflict, prefer_hw_accel, status, progress_permille, stage, target_bytes, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', 0, 'queued', ?9, ?10)",
        params![
            row.source_task_id.map(|t| t.0),
            row.source_path.to_string_lossy().as_ref(),
            row.source_sha256,
            preset_json,
            row.output_dir.map(|p| p.to_string_lossy().into_owned()),
            row.output_name,
            conflict_code,
            row.prefer_hw_accel.map(i64::from),
            target_bytes,
            now,
        ],
    )?;
    let id = TranscodeJobId(tx.last_insert_rowid());
    get_transcode_job(tx, id)?.ok_or_else(|| Error::InvalidInput("新建转码作业读取失败".to_owned()))
}

pub(crate) fn get_transcode_job(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
) -> Result<Option<TranscodeJob>, Error> {
    tx.query_row(
        "SELECT id, source_task_id, source_path, source_sha256, preset_json, output_dir, output_name,
                conflict, prefer_hw_accel, final_path, status, progress_permille, stage,
                encoder_used, hw_accel, target_bytes, output_bytes, error_kind, error,
                attempts, created_at, finished_at
         FROM transcode_job WHERE id = ?1",
        params![id.0],
        map_transcode_job,
    )
    .optional()
    .map_err(Error::from)
}

pub(crate) fn list_transcode_jobs(tx: &Transaction<'_>) -> Result<Vec<TranscodeJob>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, source_task_id, source_path, source_sha256, preset_json, output_dir, output_name,
                conflict, prefer_hw_accel, final_path, status, progress_permille, stage,
                encoder_used, hw_accel, target_bytes, output_bytes, error_kind, error,
                attempts, created_at, finished_at
         FROM transcode_job
         ORDER BY id DESC
         LIMIT 200",
    )?;
    let rows = stmt.query_map([], map_transcode_job)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn next_queued_transcode_jobs(
    tx: &Transaction<'_>,
    limit: usize,
) -> Result<Vec<TranscodeJob>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, source_task_id, source_path, source_sha256, preset_json, output_dir, output_name,
                conflict, prefer_hw_accel, final_path, status, progress_permille, stage,
                encoder_used, hw_accel, target_bytes, output_bytes, error_kind, error,
                attempts, created_at, finished_at
         FROM transcode_job
         WHERE status = 'queued'
         ORDER BY created_at ASC, id ASC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], map_transcode_job)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn count_active_transcode_jobs(tx: &Transaction<'_>) -> Result<usize, Error> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(1) FROM transcode_job WHERE status IN ('queued', 'running')",
        [],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

pub(crate) fn mark_transcode_running(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
) -> Result<Option<TranscodeJob>, Error> {
    let updated = tx.execute(
        "UPDATE transcode_job
         SET status = 'running',
             stage = 'probing',
             progress_permille = 0,
             error_kind = NULL,
             error = NULL,
             finished_at = NULL,
             attempts = attempts + 1
         WHERE id = ?1 AND status = 'queued'",
        params![id.0],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_transcode_job(tx, id)
}

pub(crate) fn update_transcode_progress(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
    permille: u16,
    stage: &str,
    encoder_used: Option<&str>,
    hw_accel: Option<HwAccelKind>,
) -> Result<Option<TranscodeJob>, Error> {
    let hw_str = hw_accel.map(hw_accel_code);
    tx.execute(
        "UPDATE transcode_job
         SET progress_permille = ?2,
             stage = ?3,
             encoder_used = COALESCE(?4, encoder_used),
             hw_accel = COALESCE(?5, hw_accel)
         WHERE id = ?1 AND status = 'running'",
        params![
            id.0,
            i64::from(permille.min(1000)),
            stage,
            encoder_used,
            hw_str
        ],
    )?;
    get_transcode_job(tx, id)
}

pub(crate) fn mark_transcode_done(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
    final_path: &std::path::Path,
    output_bytes: u64,
    encoder_used: &str,
    hw_accel: HwAccelKind,
    source_sha256: &str,
) -> Result<Option<TranscodeJob>, Error> {
    let now = unix_now();
    let updated = tx.execute(
        "UPDATE transcode_job
         SET status = 'done',
             stage = 'done',
             progress_permille = 1000,
             final_path = ?2,
             output_bytes = ?3,
             encoder_used = ?4,
             hw_accel = ?5,
             source_sha256 = COALESCE(source_sha256, ?6),
             error_kind = NULL,
             error = NULL,
             finished_at = ?7
         WHERE id = ?1 AND status = 'running'",
        params![
            id.0,
            final_path.to_string_lossy().as_ref(),
            i64::try_from(output_bytes).unwrap_or(i64::MAX),
            encoder_used,
            hw_accel_code(hw_accel),
            source_sha256,
            now,
        ],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_transcode_job(tx, id)
}

pub(crate) fn mark_transcode_failed(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
    error_kind: &str,
    error: &str,
    source_sha256: Option<&str>,
) -> Result<Option<TranscodeJob>, Error> {
    let now = unix_now();
    let updated = tx.execute(
        "UPDATE transcode_job
         SET status = 'failed',
             stage = 'failed',
             source_sha256 = COALESCE(source_sha256, ?4),
             error_kind = ?2,
             error = ?3,
             finished_at = ?5
         WHERE id = ?1 AND status = 'running'",
        params![id.0, error_kind, error, source_sha256, now],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_transcode_job(tx, id)
}

pub(crate) fn mark_transcode_cancelled_if_status(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
    expected: TranscodeJobStatus,
) -> Result<Option<TranscodeJob>, Error> {
    let now = unix_now();
    let updated = tx.execute(
        "UPDATE transcode_job
         SET status = 'cancelled',
             stage = 'cancelled',
             error_kind = NULL,
             error = NULL,
             finished_at = ?2
         WHERE id = ?1 AND status = ?3",
        params![id.0, now, expected.code()],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_transcode_job(tx, id)
}

pub(crate) fn requeue_transcode_job(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
) -> Result<Option<TranscodeJob>, Error> {
    let updated = tx.execute(
        "UPDATE transcode_job
         SET status = 'queued',
             stage = 'queued',
             progress_permille = 0,
             error_kind = NULL,
             error = NULL,
             finished_at = NULL
         WHERE id = ?1 AND status IN ('failed', 'cancelled')",
        params![id.0],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_transcode_job(tx, id)
}

pub(crate) fn delete_transcode_job(
    tx: &Transaction<'_>,
    id: TranscodeJobId,
) -> Result<bool, Error> {
    let n = tx.execute(
        "DELETE FROM transcode_job WHERE id = ?1 AND status NOT IN ('queued', 'running')",
        params![id.0],
    )?;
    Ok(n > 0)
}

pub(crate) fn clear_finished_transcode_jobs(tx: &Transaction<'_>) -> Result<usize, Error> {
    let n = tx.execute(
        "DELETE FROM transcode_job WHERE status IN ('done', 'failed', 'cancelled')",
        [],
    )?;
    Ok(n)
}

// --- 直播预约持久化 ---

/// 插入新直播预约的数据库行参数。
pub(crate) struct NewLiveReservationRow<'a> {
    pub title: &'a str,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub folder: &'a std::path::Path,
    pub start_at: i64,
    pub end_at: Option<i64>,
    pub segment_minutes: Option<u32>,
    pub poll_interval_secs: u32,
    pub max_wait_minutes: u32,
    pub postprocess_preset_id: Option<&'a str>,
}

/// 更新直播预约状态的补丁参数。
pub(crate) struct LiveReservationPatch<'a> {
    pub status: LiveReservationStatus,
    pub start_at: Option<i64>,
    pub active_task_id: Option<TaskId>,
    pub segment_started_at: Option<i64>,
    pub recorded_task_ids: &'a [TaskId],
    pub last_probe_at: Option<i64>,
    pub last_error: Option<&'a str>,
    pub finished_at: Option<i64>,
}

pub(crate) fn insert_live_reservation(
    tx: &Transaction<'_>,
    row: &NewLiveReservationRow<'_>,
) -> Result<LiveReservation, Error> {
    let headers_json = serde_json::to_string(row.headers)
        .map_err(|e| Error::InvalidInput(format!("序列化直播预约请求头失败：{e}")))?;
    let now = unix_now();
    let initial_status = if row.start_at <= now {
        LiveReservationStatus::Polling
    } else {
        LiveReservationStatus::Waiting
    };
    tx.execute(
        "INSERT INTO live_reservation (
            title, url, headers_json, folder, start_at, end_at, segment_minutes,
            poll_interval_secs, max_wait_minutes, status, created_at, postprocess_preset_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            row.title,
            row.url,
            headers_json,
            row.folder.to_string_lossy().as_ref(),
            row.start_at,
            row.end_at,
            row.segment_minutes.map(i64::from),
            i64::from(row.poll_interval_secs),
            i64::from(row.max_wait_minutes),
            initial_status.code(),
            now,
            row.postprocess_preset_id,
        ],
    )?;
    let id = LiveReservationId(tx.last_insert_rowid());
    get_live_reservation(tx, id)?
        .ok_or_else(|| Error::InvalidInput("新建直播预约读取失败".to_owned()))
}

pub(crate) fn get_live_reservation(
    tx: &Transaction<'_>,
    id: LiveReservationId,
) -> Result<Option<LiveReservation>, Error> {
    tx.query_row(
        "SELECT id, title, url, folder, start_at, end_at, segment_minutes,
                poll_interval_secs, max_wait_minutes, status, active_task_id,
                segment_started_at, recorded_task_ids_json, last_probe_at, last_error,
                created_at, finished_at, postprocess_preset_id
         FROM live_reservation WHERE id = ?1",
        params![id.0],
        map_live_reservation,
    )
    .optional()
    .map_err(Error::from)
}

pub(crate) fn get_live_reservation_headers(
    tx: &Transaction<'_>,
    id: LiveReservationId,
) -> Result<Vec<(String, String)>, Error> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT headers_json FROM live_reservation WHERE id = ?1",
            params![id.0],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

pub(crate) fn list_live_reservations(tx: &Transaction<'_>) -> Result<Vec<LiveReservation>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, title, url, folder, start_at, end_at, segment_minutes,
                poll_interval_secs, max_wait_minutes, status, active_task_id,
                segment_started_at, recorded_task_ids_json, last_probe_at, last_error,
                created_at, finished_at, postprocess_preset_id
         FROM live_reservation
         ORDER BY id DESC
         LIMIT 200",
    )?;
    let rows = stmt.query_map([], map_live_reservation)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn list_active_live_reservations(
    tx: &Transaction<'_>,
) -> Result<Vec<LiveReservation>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, title, url, folder, start_at, end_at, segment_minutes,
                poll_interval_secs, max_wait_minutes, status, active_task_id,
                segment_started_at, recorded_task_ids_json, last_probe_at, last_error,
                created_at, finished_at, postprocess_preset_id
         FROM live_reservation
         WHERE status IN ('waiting', 'polling', 'recording')
         ORDER BY start_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], map_live_reservation)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn count_active_live_reservations(tx: &Transaction<'_>) -> Result<usize, Error> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(1) FROM live_reservation WHERE status IN ('waiting', 'polling', 'recording')",
        [],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

pub(crate) fn update_live_reservation_state_guarded(
    tx: &Transaction<'_>,
    id: LiveReservationId,
    expected_from: &[LiveReservationStatus],
    patch: &LiveReservationPatch<'_>,
) -> Result<Option<LiveReservation>, Error> {
    if expected_from.is_empty() {
        return Ok(None);
    }
    let ids_raw: Vec<i64> = patch.recorded_task_ids.iter().map(|t| t.0).collect();
    let ids_json = serde_json::to_string(&ids_raw)
        .map_err(|e| Error::InvalidInput(format!("序列化录制分段列表失败：{e}")))?;
    let placeholders: Vec<String> = (0..expected_from.len())
        .map(|i| format!("?{}", i + 10))
        .collect();
    let sql = format!(
        "UPDATE live_reservation
         SET status = ?2,
             active_task_id = ?3,
             segment_started_at = ?4,
             recorded_task_ids_json = ?5,
             last_probe_at = ?6,
             last_error = ?7,
             finished_at = ?8,
             start_at = COALESCE(?9, start_at)
         WHERE id = ?1 AND status IN ({})",
        placeholders.join(", ")
    );
    let mut values: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Integer(id.0),
        rusqlite::types::Value::Text(patch.status.code().to_owned()),
        patch
            .active_task_id
            .map_or(rusqlite::types::Value::Null, |t| {
                rusqlite::types::Value::Integer(t.0)
            }),
        patch.segment_started_at.map_or(
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Integer,
        ),
        rusqlite::types::Value::Text(ids_json),
        patch.last_probe_at.map_or(
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Integer,
        ),
        patch.last_error.map_or(rusqlite::types::Value::Null, |s| {
            rusqlite::types::Value::Text(s.to_owned())
        }),
        patch.finished_at.map_or(
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Integer,
        ),
        patch.start_at.map_or(
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Integer,
        ),
    ];
    for st in expected_from {
        values.push(rusqlite::types::Value::Text(st.code().to_owned()));
    }
    let updated = tx.execute(&sql, rusqlite::params_from_iter(values))?;
    if updated == 0 {
        return Ok(None);
    }
    get_live_reservation(tx, id)
}

pub(crate) fn delete_live_reservation(
    tx: &Transaction<'_>,
    id: LiveReservationId,
) -> Result<bool, Error> {
    let n = tx.execute("DELETE FROM live_reservation WHERE id = ?1", params![id.0])?;
    Ok(n > 0)
}

/// 将处于 `waiting`、`polling` 或 `failed` 的直播预约切换至立即探测状态（`polling`）：
/// - 原为 `failed` 时校验活跃直播预约上限，并重置 `start_at = now`、`finished_at = NULL`；
/// - 原为 `waiting` 且 `start_at > now` 时将 `start_at` 提前至 `now`；
/// - 原为 `polling` 且已临近或超过等待窗口时顺延 `start_at = now`；
/// - 清空 `last_error`，返回更新后的快照及是否发生了持久化字段变化。
pub(crate) fn prepare_live_reservation_probe_now(
    tx: &Transaction<'_>,
    id: LiveReservationId,
    max_active: usize,
) -> Result<(LiveReservation, bool), Error> {
    let now = unix_now();
    let Some(existing) = get_live_reservation(tx, id)? else {
        return Err(Error::InvalidInput(format!("未找到直播预约 #{}", id.0)));
    };
    if existing.end_at.is_some_and(|end| now >= end) {
        return Err(Error::InvalidInput(
            "该直播预约已超过计划结束时间，请重新创建预约".to_owned(),
        ));
    }
    match existing.status {
        LiveReservationStatus::Waiting
        | LiveReservationStatus::Polling
        | LiveReservationStatus::Failed => {}
        LiveReservationStatus::Recording
        | LiveReservationStatus::Done
        | LiveReservationStatus::Cancelled => {
            return Err(Error::InvalidInput(format!(
                "直播预约 #{} 当前状态不支持立即检测",
                id.0
            )));
        }
    }
    if existing.status == LiveReservationStatus::Failed {
        let active_count = count_active_live_reservations(tx)?;
        if active_count >= max_active {
            return Err(Error::InvalidInput(format!(
                "活跃直播预约最多同时保留 {max_active} 条"
            )));
        }
    }
    let new_start_at = match existing.status {
        LiveReservationStatus::Failed => now,
        LiveReservationStatus::Waiting => existing.start_at.min(now),
        LiveReservationStatus::Polling => existing.start_at.max(now),
        LiveReservationStatus::Recording
        | LiveReservationStatus::Done
        | LiveReservationStatus::Cancelled => existing.start_at,
    };
    let updated = tx.execute(
        "UPDATE live_reservation
         SET status = 'polling',
             start_at = ?2,
             last_error = NULL,
             finished_at = NULL
         WHERE id = ?1 AND status IN ('waiting', 'polling', 'failed')",
        params![id.0, new_start_at],
    )?;
    if updated == 0 {
        return Err(Error::InvalidInput(format!(
            "直播预约 #{} 状态已变更，无法立即检测",
            id.0
        )));
    }
    let fresh = get_live_reservation(tx, id)?
        .ok_or_else(|| Error::InvalidInput(format!("未找到直播预约 #{}", id.0)))?;
    let changed = fresh != existing;
    Ok((fresh, changed))
}

fn map_transcode_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<TranscodeJob> {
    let id = TranscodeJobId(row.get(0)?);
    let source_task_id: Option<i64> = row.get(1)?;
    let source_path: String = row.get(2)?;
    let source_sha256: Option<String> = row.get(3)?;
    let preset_json: String = row.get(4)?;
    let preset: TranscodePreset = serde_json::from_str(&preset_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let output_dir: Option<String> = row.get(5)?;
    let output_name: Option<String> = row.get(6)?;
    let conflict_str: String = row.get(7)?;
    let conflict = if conflict_str == "fail" {
        ConflictPolicy::Fail
    } else {
        ConflictPolicy::AutoNumber
    };
    let prefer_hw: Option<i64> = row.get(8)?;
    let final_path: Option<String> = row.get(9)?;
    let status_str: String = row.get(10)?;
    let status = TranscodeJobStatus::parse(&status_str).unwrap_or(TranscodeJobStatus::Failed);
    let progress: i64 = row.get(11)?;
    let stage: String = row.get(12)?;
    let encoder_used: Option<String> = row.get(13)?;
    let hw_str: Option<String> = row.get(14)?;
    let target_bytes: Option<i64> = row.get(15)?;
    let output_bytes: Option<i64> = row.get(16)?;
    let error_kind: Option<String> = row.get(17)?;
    let error: Option<String> = row.get(18)?;
    let attempts: i64 = row.get(19)?;
    let created_at: i64 = row.get(20)?;
    let finished_at: Option<i64> = row.get(21)?;

    Ok(TranscodeJob {
        id,
        source_task_id: source_task_id.map(TaskId),
        source_path: PathBuf::from(source_path),
        source_sha256,
        preset,
        output_dir: output_dir.map(PathBuf::from),
        output_name,
        conflict,
        prefer_hw_accel: prefer_hw.map(|v| v != 0),
        final_path: final_path.map(PathBuf::from),
        status,
        progress_permille: u16::try_from(progress).unwrap_or(0).min(1000),
        stage,
        encoder_used,
        hw_accel: hw_str.as_deref().and_then(parse_hw_accel_code),
        target_bytes: target_bytes.and_then(|v| u64::try_from(v).ok()),
        output_bytes: output_bytes.and_then(|v| u64::try_from(v).ok()),
        error_kind,
        error,
        attempts: u32::try_from(attempts).unwrap_or(0),
        created_at,
        finished_at,
    })
}

fn map_live_reservation(row: &rusqlite::Row<'_>) -> rusqlite::Result<LiveReservation> {
    let id = LiveReservationId(row.get(0)?);
    let title: String = row.get(1)?;
    let url: String = row.get(2)?;
    let folder: String = row.get(3)?;
    let start_at: i64 = row.get(4)?;
    let end_at: Option<i64> = row.get(5)?;
    let segment_minutes: Option<i64> = row.get(6)?;
    let poll_interval_secs: i64 = row.get(7)?;
    let max_wait_minutes: i64 = row.get(8)?;
    let status_str: String = row.get(9)?;
    let active_task_id: Option<i64> = row.get(10)?;
    let segment_started_at: Option<i64> = row.get(11)?;
    let recorded_json: String = row.get(12)?;
    let recorded_raw: Vec<i64> = serde_json::from_str(&recorded_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let last_probe_at: Option<i64> = row.get(13)?;
    let last_error: Option<String> = row.get(14)?;
    let created_at: i64 = row.get(15)?;
    let finished_at: Option<i64> = row.get(16)?;
    let postprocess_preset_id: Option<String> = row.get(17)?;

    Ok(LiveReservation {
        id,
        title,
        url,
        folder: PathBuf::from(folder),
        start_at,
        end_at,
        segment_minutes: segment_minutes.and_then(|v| u32::try_from(v).ok()),
        poll_interval_secs: u32::try_from(poll_interval_secs).unwrap_or(30),
        max_wait_minutes: u32::try_from(max_wait_minutes).unwrap_or(180),
        status: LiveReservationStatus::parse(&status_str).unwrap_or(LiveReservationStatus::Failed),
        active_task_id: active_task_id.map(TaskId),
        segment_started_at,
        recorded_task_ids: recorded_raw.into_iter().map(TaskId).collect(),
        last_probe_at,
        last_error,
        created_at,
        finished_at,
        postprocess_preset_id,
    })
}

fn hw_accel_code(kind: HwAccelKind) -> &'static str {
    match kind {
        HwAccelKind::VideoToolbox => "videotoolbox",
        HwAccelKind::Nvenc => "nvenc",
        HwAccelKind::Qsv => "qsv",
        HwAccelKind::Amf => "amf",
        HwAccelKind::Vaapi => "vaapi",
        HwAccelKind::Software => "software",
    }
}

fn parse_hw_accel_code(code: &str) -> Option<HwAccelKind> {
    match code {
        "videotoolbox" => Some(HwAccelKind::VideoToolbox),
        "nvenc" => Some(HwAccelKind::Nvenc),
        "qsv" => Some(HwAccelKind::Qsv),
        "amf" => Some(HwAccelKind::Amf),
        "vaapi" => Some(HwAccelKind::Vaapi),
        "software" => Some(HwAccelKind::Software),
        _ => None,
    }
}
