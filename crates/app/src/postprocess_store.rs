//! 统一组装式媒体后处理流水线的 SQLite 持久化层（迁移 v44）。
//!
//! 事务边界完全由服务层持有（本模块只接收已开启的 `&Transaction<'_>`），
//! 包含 `pipeline_preset`、`pipeline_job`、`task_postprocess` 表以及 `live_reservation.postprocess_preset_id` 列。

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension as _, Transaction, params};
use solen_toolbox::ConflictPolicy;

use crate::postprocess::{
    AutoTriggerRule, PipelineJob, PipelineJobId, PipelineJobStatus, PipelinePreset, PipelineStep,
    TaskPostprocessBinding, default_builtin_presets,
};
use crate::transcode::unix_now;
use crate::{Error, TaskId};

/// 第 44 版：新增统一流水线预设表、多步流水线作业队列表、任务后处理绑定表及直播预约后处理预设列。
pub(crate) fn migrate_v44(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE pipeline_preset (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            builtin INTEGER NOT NULL DEFAULT 0 CHECK (builtin IN (0, 1)),
            auto_trigger_json TEXT NOT NULL CHECK (json_valid(auto_trigger_json)),
            steps_json TEXT NOT NULL CHECK (json_valid(steps_json) AND json_type(steps_json) = 'array'),
            sort_order INTEGER NOT NULL DEFAULT 100,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE pipeline_job (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_task_id INTEGER,
            source_path TEXT NOT NULL,
            source_sha256 TEXT,
            preset_id TEXT,
            preset_name TEXT NOT NULL,
            steps_json TEXT NOT NULL CHECK (json_valid(steps_json) AND json_type(steps_json) = 'array'),
            all_lossless INTEGER NOT NULL DEFAULT 0 CHECK (all_lossless IN (0, 1)),
            output_dir TEXT,
            conflict TEXT NOT NULL DEFAULT 'auto-number' CHECK (conflict IN ('auto-number', 'fail')),
            status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'done', 'failed', 'cancelled')),
            current_step_index INTEGER NOT NULL DEFAULT 0,
            total_steps INTEGER NOT NULL DEFAULT 1,
            current_step_label TEXT NOT NULL DEFAULT '',
            progress_permille INTEGER NOT NULL DEFAULT 0 CHECK (progress_permille BETWEEN 0 AND 1000),
            output_path TEXT,
            output_bytes INTEGER,
            warnings_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(warnings_json)),
            error_kind TEXT,
            error TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            finished_at INTEGER
        );
        CREATE INDEX idx_pipeline_job_status_created
            ON pipeline_job(status, created_at, id);
        CREATE INDEX idx_pipeline_job_source_task
            ON pipeline_job(source_task_id, id);

        CREATE TABLE task_postprocess (
            task_id INTEGER PRIMARY KEY,
            binding_json TEXT NOT NULL CHECK (json_valid(binding_json))
        );

        ALTER TABLE live_reservation ADD COLUMN postprocess_preset_id TEXT;",
    )?;

    let now = unix_now();
    for preset in default_builtin_presets(now) {
        upsert_preset(tx, &preset)?;
    }
    Ok(())
}

// --- 流水线预设 ---

pub(crate) fn list_presets(tx: &Transaction<'_>) -> Result<Vec<PipelinePreset>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, name, builtin, auto_trigger_json, steps_json, sort_order, updated_at
         FROM pipeline_preset
         ORDER BY sort_order ASC, updated_at DESC, id ASC",
    )?;
    let rows = stmt.query_map([], map_preset)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn get_preset(tx: &Transaction<'_>, id: &str) -> Result<Option<PipelinePreset>, Error> {
    tx.query_row(
        "SELECT id, name, builtin, auto_trigger_json, steps_json, sort_order, updated_at
         FROM pipeline_preset WHERE id = ?1",
        params![id],
        map_preset,
    )
    .optional()
    .map_err(Error::from)
}

pub(crate) fn upsert_preset(tx: &Transaction<'_>, preset: &PipelinePreset) -> Result<(), Error> {
    let trigger_json = serde_json::to_string(&preset.auto_trigger)
        .map_err(|e| Error::InvalidInput(format!("序列化自动触发规则失败：{e}")))?;
    let steps_json = serde_json::to_string(&preset.steps)
        .map_err(|e| Error::InvalidInput(format!("序列化流水线步骤失败：{e}")))?;
    tx.execute(
        "INSERT INTO pipeline_preset (id, name, builtin, auto_trigger_json, steps_json, sort_order, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            auto_trigger_json = excluded.auto_trigger_json,
            steps_json = excluded.steps_json,
            sort_order = excluded.sort_order,
            updated_at = excluded.updated_at",
        params![
            preset.id,
            preset.name,
            i64::from(preset.builtin),
            trigger_json,
            steps_json,
            i64::from(preset.sort_order),
            preset.updated_at,
        ],
    )?;
    Ok(())
}

pub(crate) fn delete_preset(tx: &Transaction<'_>, id: &str) -> Result<bool, Error> {
    let n = tx.execute("DELETE FROM pipeline_preset WHERE id = ?1", params![id])?;
    Ok(n > 0)
}

pub(crate) fn count_presets(tx: &Transaction<'_>) -> Result<usize, Error> {
    let count: i64 = tx.query_row("SELECT COUNT(1) FROM pipeline_preset", [], |r| r.get(0))?;
    Ok(usize::try_from(count).unwrap_or(0))
}

// --- 任务级后处理绑定 ---

pub(crate) fn set_task_binding(
    tx: &Transaction<'_>,
    task_id: TaskId,
    binding: &TaskPostprocessBinding,
) -> Result<(), Error> {
    if matches!(binding, TaskPostprocessBinding::Auto) {
        tx.execute(
            "DELETE FROM task_postprocess WHERE task_id = ?1",
            params![task_id.0],
        )?;
        return Ok(());
    }
    let json = serde_json::to_string(binding)
        .map_err(|e| Error::InvalidInput(format!("序列化任务后处理绑定失败：{e}")))?;
    tx.execute(
        "INSERT INTO task_postprocess (task_id, binding_json)
         VALUES (?1, ?2)
         ON CONFLICT(task_id) DO UPDATE SET binding_json = excluded.binding_json",
        params![task_id.0, json],
    )?;
    Ok(())
}

pub(crate) fn get_task_binding(
    tx: &Transaction<'_>,
    task_id: TaskId,
) -> Result<TaskPostprocessBinding, Error> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT binding_json FROM task_postprocess WHERE task_id = ?1",
            params![task_id.0],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(TaskPostprocessBinding::Auto);
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

pub(crate) fn delete_task_binding(tx: &Transaction<'_>, task_id: TaskId) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM task_postprocess WHERE task_id = ?1",
        params![task_id.0],
    )?;
    Ok(())
}

pub(crate) fn list_task_bindings(
    tx: &Transaction<'_>,
) -> Result<std::collections::HashMap<TaskId, TaskPostprocessBinding>, Error> {
    let mut stmt = tx.prepare("SELECT task_id, binding_json FROM task_postprocess")?;
    let rows = stmt.query_map([], |row| {
        let id: i64 = row.get(0)?;
        let raw: String = row.get(1)?;
        Ok((TaskId(id), raw))
    })?;
    let mut out = std::collections::HashMap::new();
    for r in rows {
        let (id, raw) = r?;
        let binding: TaskPostprocessBinding = serde_json::from_str(&raw).unwrap_or_default();
        if !matches!(binding, TaskPostprocessBinding::Auto) {
            out.insert(id, binding);
        }
    }
    Ok(out)
}

// --- 多步流水线作业队列 ---

pub(crate) struct NewPipelineJobRow<'a> {
    pub source_task_id: Option<TaskId>,
    pub source_path: &'a Path,
    pub source_sha256: Option<&'a str>,
    pub preset_id: Option<&'a str>,
    pub preset_name: &'a str,
    pub steps: &'a [PipelineStep],
    pub all_lossless: bool,
    pub output_dir: Option<&'a Path>,
    pub conflict: ConflictPolicy,
}

pub(crate) fn insert_job(
    tx: &Transaction<'_>,
    row: &NewPipelineJobRow<'_>,
) -> Result<PipelineJob, Error> {
    let steps_json = serde_json::to_string(row.steps)
        .map_err(|e| Error::InvalidInput(format!("序列化流水线作业步骤失败：{e}")))?;
    let conflict_code = match row.conflict {
        ConflictPolicy::AutoNumber => "auto-number",
        ConflictPolicy::Fail => "fail",
    };
    let total_steps = row.steps.iter().filter(|s| s.enabled).count().max(1);
    let now = unix_now();
    tx.execute(
        "INSERT INTO pipeline_job (
            source_task_id, source_path, source_sha256, preset_id, preset_name, steps_json,
            all_lossless, output_dir, conflict, status, current_step_index, total_steps,
            current_step_label, progress_permille, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', 0, ?10, 'queued', 0, ?11)",
        params![
            row.source_task_id.map(|t| t.0),
            row.source_path.to_string_lossy().as_ref(),
            row.source_sha256,
            row.preset_id,
            row.preset_name,
            steps_json,
            i64::from(row.all_lossless),
            row.output_dir.map(|p| p.to_string_lossy().into_owned()),
            conflict_code,
            total_steps as i64,
            now,
        ],
    )?;
    let id = PipelineJobId(tx.last_insert_rowid());
    get_job(tx, id)?.ok_or_else(|| Error::InvalidInput("新建流水线作业读取失败".to_owned()))
}

pub(crate) fn get_job(
    tx: &Transaction<'_>,
    id: PipelineJobId,
) -> Result<Option<PipelineJob>, Error> {
    tx.query_row(
        "SELECT id, source_task_id, source_path, source_sha256, preset_id, preset_name,
                steps_json, all_lossless, output_dir, conflict, status, current_step_index,
                total_steps, current_step_label, progress_permille, output_path, output_bytes,
                warnings_json, error_kind, error, attempts, created_at, finished_at
         FROM pipeline_job WHERE id = ?1",
        params![id.0],
        map_job,
    )
    .optional()
    .map_err(Error::from)
}

pub(crate) fn list_jobs(tx: &Transaction<'_>) -> Result<Vec<PipelineJob>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, source_task_id, source_path, source_sha256, preset_id, preset_name,
                steps_json, all_lossless, output_dir, conflict, status, current_step_index,
                total_steps, current_step_label, progress_permille, output_path, output_bytes,
                warnings_json, error_kind, error, attempts, created_at, finished_at
         FROM pipeline_job
         ORDER BY id DESC
         LIMIT 200",
    )?;
    let rows = stmt.query_map([], map_job)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn list_jobs_for_task(
    tx: &Transaction<'_>,
    task_id: TaskId,
) -> Result<Vec<PipelineJob>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, source_task_id, source_path, source_sha256, preset_id, preset_name,
                steps_json, all_lossless, output_dir, conflict, status, current_step_index,
                total_steps, current_step_label, progress_permille, output_path, output_bytes,
                warnings_json, error_kind, error, attempts, created_at, finished_at
         FROM pipeline_job
         WHERE source_task_id = ?1
         ORDER BY id DESC
         LIMIT 32",
    )?;
    let rows = stmt.query_map(params![task_id.0], map_job)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn next_queued_jobs(
    tx: &Transaction<'_>,
    limit: usize,
) -> Result<Vec<PipelineJob>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, source_task_id, source_path, source_sha256, preset_id, preset_name,
                steps_json, all_lossless, output_dir, conflict, status, current_step_index,
                total_steps, current_step_label, progress_permille, output_path, output_bytes,
                warnings_json, error_kind, error, attempts, created_at, finished_at
         FROM pipeline_job
         WHERE status = 'queued'
         ORDER BY created_at ASC, id ASC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], map_job)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn count_active_jobs(tx: &Transaction<'_>) -> Result<usize, Error> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(1) FROM pipeline_job WHERE status IN ('queued', 'running')",
        [],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

pub(crate) fn recover_interrupted_jobs(tx: &Transaction<'_>) -> Result<usize, Error> {
    let now = unix_now();
    let n = tx.execute(
        "UPDATE pipeline_job
         SET status = 'failed',
             current_step_label = 'failed',
             error_kind = 'interrupted',
             error = '上次媒体处理因应用退出或断电中断，原文件完好无损，可直接重试且不重新下载源文件',
             finished_at = ?1
         WHERE status = 'running'",
        params![now],
    )?;
    Ok(n)
}

pub(crate) fn mark_running(
    tx: &Transaction<'_>,
    id: PipelineJobId,
) -> Result<Option<PipelineJob>, Error> {
    let updated = tx.execute(
        "UPDATE pipeline_job
         SET status = 'running',
             current_step_index = 0,
             current_step_label = 'preparing',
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
    get_job(tx, id)
}

pub(crate) fn lock_source_sha256(
    tx: &Transaction<'_>,
    id: PipelineJobId,
    source_sha256: &str,
) -> Result<(), Error> {
    tx.execute(
        "UPDATE pipeline_job
         SET source_sha256 = COALESCE(source_sha256, ?2)
         WHERE id = ?1 AND status = 'running'",
        params![id.0, source_sha256],
    )?;
    Ok(())
}

pub(crate) fn update_progress(
    tx: &Transaction<'_>,
    id: PipelineJobId,
    step_index: usize,
    step_label: &str,
    permille: u16,
) -> Result<Option<PipelineJob>, Error> {
    tx.execute(
        "UPDATE pipeline_job
         SET current_step_index = ?2,
             current_step_label = ?3,
             progress_permille = ?4
         WHERE id = ?1 AND status = 'running'",
        params![
            id.0,
            step_index as i64,
            step_label,
            i64::from(permille.min(1000)),
        ],
    )?;
    get_job(tx, id)
}

pub(crate) fn mark_done(
    tx: &Transaction<'_>,
    id: PipelineJobId,
    output_path: &Path,
    output_bytes: u64,
    warnings: &[String],
    source_sha256: &str,
) -> Result<Option<PipelineJob>, Error> {
    let now = unix_now();
    let warnings_json = serde_json::to_string(warnings).unwrap_or_else(|_| "[]".to_owned());
    let updated = tx.execute(
        "UPDATE pipeline_job
         SET status = 'done',
             current_step_label = 'done',
             progress_permille = 1000,
             output_path = ?2,
             output_bytes = ?3,
             warnings_json = ?4,
             source_sha256 = COALESCE(source_sha256, ?5),
             error_kind = NULL,
             error = NULL,
             finished_at = ?6
         WHERE id = ?1 AND status = 'running'",
        params![
            id.0,
            output_path.to_string_lossy().as_ref(),
            i64::try_from(output_bytes).unwrap_or(i64::MAX),
            warnings_json,
            source_sha256,
            now,
        ],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_job(tx, id)
}

pub(crate) fn mark_failed(
    tx: &Transaction<'_>,
    id: PipelineJobId,
    error_kind: &str,
    error: &str,
) -> Result<Option<PipelineJob>, Error> {
    let now = unix_now();
    let updated = tx.execute(
        "UPDATE pipeline_job
         SET status = 'failed',
             current_step_label = 'failed',
             error_kind = ?2,
             error = ?3,
             finished_at = ?4
         WHERE id = ?1 AND status = 'running'",
        params![id.0, error_kind, error, now],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_job(tx, id)
}

pub(crate) fn mark_cancelled_if_status(
    tx: &Transaction<'_>,
    id: PipelineJobId,
    expected: PipelineJobStatus,
) -> Result<Option<PipelineJob>, Error> {
    let now = unix_now();
    let updated = tx.execute(
        "UPDATE pipeline_job
         SET status = 'cancelled',
             current_step_label = 'cancelled',
             error_kind = NULL,
             error = NULL,
             finished_at = ?2
         WHERE id = ?1 AND status = ?3",
        params![id.0, now, expected.code()],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    get_job(tx, id)
}

pub(crate) fn requeue_job(
    tx: &Transaction<'_>,
    id: PipelineJobId,
) -> Result<Option<PipelineJob>, Error> {
    let updated = tx.execute(
        "UPDATE pipeline_job
         SET status = 'queued',
             current_step_index = 0,
             current_step_label = 'queued',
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
    get_job(tx, id)
}

pub(crate) fn delete_job(tx: &Transaction<'_>, id: PipelineJobId) -> Result<bool, Error> {
    let n = tx.execute(
        "DELETE FROM pipeline_job WHERE id = ?1 AND status NOT IN ('queued', 'running')",
        params![id.0],
    )?;
    Ok(n > 0)
}

pub(crate) fn clear_finished_jobs(tx: &Transaction<'_>) -> Result<usize, Error> {
    let n = tx.execute(
        "DELETE FROM pipeline_job WHERE status IN ('done', 'failed', 'cancelled')",
        [],
    )?;
    Ok(n)
}

fn map_preset(row: &rusqlite::Row<'_>) -> rusqlite::Result<PipelinePreset> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let builtin: i64 = row.get(2)?;
    let trigger_json: String = row.get(3)?;
    let steps_json: String = row.get(4)?;
    let sort_order: i64 = row.get(5)?;
    let updated_at: i64 = row.get(6)?;
    let auto_trigger: AutoTriggerRule = serde_json::from_str(&trigger_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let steps: Vec<PipelineStep> = serde_json::from_str(&steps_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(PipelinePreset {
        id,
        name,
        builtin: builtin != 0,
        auto_trigger,
        steps,
        sort_order: i32::try_from(sort_order).unwrap_or(100),
        updated_at,
    })
}

fn map_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<PipelineJob> {
    let id = PipelineJobId(row.get(0)?);
    let source_task_id: Option<i64> = row.get(1)?;
    let source_path: String = row.get(2)?;
    let source_sha256: Option<String> = row.get(3)?;
    let preset_id: Option<String> = row.get(4)?;
    let preset_name: String = row.get(5)?;
    let steps_json: String = row.get(6)?;
    let all_lossless: i64 = row.get(7)?;
    let output_dir: Option<String> = row.get(8)?;
    let conflict_str: String = row.get(9)?;
    let status_str: String = row.get(10)?;
    let current_step_index: i64 = row.get(11)?;
    let total_steps: i64 = row.get(12)?;
    let current_step_label: String = row.get(13)?;
    let progress_permille: i64 = row.get(14)?;
    let output_path: Option<String> = row.get(15)?;
    let output_bytes: Option<i64> = row.get(16)?;
    let warnings_json: String = row.get(17)?;
    let error_kind: Option<String> = row.get(18)?;
    let error: Option<String> = row.get(19)?;
    let attempts: i64 = row.get(20)?;
    let created_at: i64 = row.get(21)?;
    let finished_at: Option<i64> = row.get(22)?;

    let steps: Vec<PipelineStep> = serde_json::from_str(&steps_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let warnings: Vec<String> = serde_json::from_str(&warnings_json).unwrap_or_default();
    let conflict = if conflict_str == "fail" {
        ConflictPolicy::Fail
    } else {
        ConflictPolicy::AutoNumber
    };
    let status = PipelineJobStatus::parse(&status_str).unwrap_or(PipelineJobStatus::Failed);

    Ok(PipelineJob {
        id,
        source_task_id: source_task_id.map(TaskId),
        source_path: PathBuf::from(source_path),
        source_sha256,
        preset_id,
        preset_name,
        steps,
        all_lossless: all_lossless != 0,
        output_dir: output_dir.map(PathBuf::from),
        conflict,
        status,
        current_step_index: usize::try_from(current_step_index).unwrap_or(0),
        total_steps: usize::try_from(total_steps).unwrap_or(1).max(1),
        current_step_label,
        progress_permille: u16::try_from(progress_permille).unwrap_or(0).min(1000),
        output_path: output_path.map(PathBuf::from),
        output_bytes: output_bytes.and_then(|v| u64::try_from(v).ok()),
        warnings,
        error_kind,
        error,
        attempts: u32::try_from(attempts).unwrap_or(0),
        created_at,
        finished_at,
    })
}
