//! 批次与预览条目的 SQLite 持久化读写（第 19 版迁移起）。所有函数接受调用方已开启的事务。

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use hs_m3u8_core::Url;
use rusqlite::{OptionalExtension as _, Transaction, params};

use crate::batch::{
    Batch, BatchDuplicate, BatchId, BatchItem, BatchItemId, BatchItemOverride, BatchMediaKind,
    BatchPhase, BatchPreferences, BatchProbeMeta, BatchProbeState, BatchSource, BatchTaskRule,
    MergedBasis,
};
use crate::batch_rules::{BatchPreferenceMask, BatchRule, BatchRuleId};
use crate::web::Preference as WebPreference;
use crate::{Error, Task, TaskId};

/// 第 19 版迁移：新增 `batch` 与 `batch_item` 表，并在 `task` 表增加 `batch_id` 与 `file_etag_origin` 列。
pub(crate) fn migrate_v19(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE batch (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL CHECK (title != ''),
            source TEXT NOT NULL CHECK (json_valid(source) AND json_type(source) = 'object'),
            phase TEXT NOT NULL CHECK (phase IN ('previewing', 'active')),
            max_height INTEGER CHECK (max_height IS NULL OR max_height > 0),
            web_preference TEXT NOT NULL CHECK (web_preference IN ('compatible', 'quality')),
            audio_only INTEGER NOT NULL DEFAULT 0 CHECK (audio_only IN (0, 1)),
            folder TEXT NOT NULL CHECK (folder != ''),
            auto_categorize INTEGER NOT NULL DEFAULT 1 CHECK (auto_categorize IN (0, 1)),
            naming_template TEXT NOT NULL DEFAULT '',
            original_count INTEGER NOT NULL CHECK (original_count >= 0),
            created_at INTEGER NOT NULL,
            started_at INTEGER CHECK ((phase = 'active') = (started_at IS NOT NULL))
        ) STRICT;

        CREATE TABLE batch_item (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            batch_id INTEGER NOT NULL REFERENCES batch(id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            raw_text TEXT NOT NULL,
            merged_lines TEXT NOT NULL CHECK (json_valid(merged_lines) AND json_type(merged_lines) = 'array'),
            merged_basis TEXT CHECK (merged_basis IS NULL OR merged_basis IN ('info_hash', 'media_id', 'strong_etag', 'request')),
            url TEXT,
            headers TEXT NOT NULL CHECK (json_valid(headers) AND json_type(headers) = 'array'),
            checked INTEGER NOT NULL CHECK (checked IN (0, 1)),
            user_toggled INTEGER NOT NULL DEFAULT 0 CHECK (user_toggled IN (0, 1)),
            media_kind TEXT NOT NULL CHECK (media_kind IN ('unknown', 'file', 'hls', 'dash', 'web_video', 'web_page', 'torrent', 'cloud')),
            probe_state TEXT NOT NULL CHECK (json_valid(probe_state) AND json_type(probe_state) = 'object'),
            meta TEXT NOT NULL CHECK (json_valid(meta) AND json_type(meta) = 'object'),
            duplicate TEXT NOT NULL CHECK (json_valid(duplicate) AND json_type(duplicate) = 'object'),
            overrides TEXT NOT NULL CHECK (json_valid(overrides) AND json_type(overrides) = 'object'),
            -- 跨 `task` 表不加 SQLite 外键：迁移在事务内运行无法关闭外键检查，避免阻塞后续迁移重建 `task` 表（同 `cloud_file`）
            task_id INTEGER,
            sequence_index INTEGER CHECK (sequence_index IS NULL OR sequence_index > 0),
            sequence_total INTEGER CHECK (sequence_total IS NULL OR sequence_total > 0)
        ) STRICT;

        CREATE INDEX idx_batch_item_batch ON batch_item(batch_id, ordinal);
        CREATE INDEX idx_batch_item_task ON batch_item(task_id) WHERE task_id IS NOT NULL;

        ALTER TABLE task ADD COLUMN batch_id INTEGER;
        CREATE INDEX idx_task_batch ON task(batch_id) WHERE batch_id IS NOT NULL;
        ALTER TABLE task ADD COLUMN file_etag_origin TEXT;",
    )?;
    Ok(())
}

/// 第 30 版迁移：新增 `batch_rule` 持久化规则表，并为 `batch` 增加 `explicit_prefs`、为 `batch_item` 增加 `effective_rule` 快照列。
pub(crate) fn migrate_v30(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE batch_rule (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL CHECK (name != ''),
            host TEXT,
            media_kind TEXT CHECK (media_kind IS NULL OR media_kind IN ('unknown', 'file', 'hls', 'dash', 'web_video', 'web_page', 'torrent', 'cloud')),
            extension TEXT,
            max_height_set INTEGER NOT NULL DEFAULT 0 CHECK (max_height_set IN (0, 1)),
            max_height INTEGER CHECK (max_height IS NULL OR max_height > 0),
            web_preference TEXT CHECK (web_preference IS NULL OR web_preference IN ('compatible', 'quality')),
            audio_only INTEGER CHECK (audio_only IS NULL OR audio_only IN (0, 1)),
            subfolder TEXT,
            auto_categorize INTEGER CHECK (auto_categorize IS NULL OR auto_categorize IN (0, 1)),
            naming_template TEXT,
            CHECK (host IS NOT NULL OR media_kind IS NOT NULL OR extension IS NOT NULL)
        ) STRICT;

        ALTER TABLE batch ADD COLUMN explicit_prefs TEXT NOT NULL DEFAULT '{}'
            CHECK (json_valid(explicit_prefs) AND json_type(explicit_prefs) = 'object');

        ALTER TABLE batch_item ADD COLUMN effective_rule TEXT
            CHECK (effective_rule IS NULL OR (json_valid(effective_rule) AND json_type(effective_rule) = 'object'));",
    )?;
    Ok(())
}

/// 第 37 版迁移：为 `batch` 表新增可选 `proxy` 列（与 `task.proxy` 相同约束），用于继承单任务代理至预览探测与子任务。
pub(crate) fn migrate_v37(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE batch ADD COLUMN proxy TEXT CHECK (
            proxy IS NULL OR proxy IN ('system','direct') OR proxy GLOB 'url:?*'
         );",
    )?;
    Ok(())
}

fn utf8_folder(path: &Path) -> Result<&str, Error> {
    if !path.is_absolute() {
        return Err(Error::RelativeFolder(path.to_path_buf()));
    }
    path.to_str()
        .ok_or_else(|| Error::InvalidInput(format!("路径不是有效的 UTF-8：{}", path.display())))
}

fn phase_code(phase: BatchPhase) -> &'static str {
    match phase {
        BatchPhase::Previewing => "previewing",
        BatchPhase::Active => "active",
    }
}

fn parse_phase(code: &str, id: i64) -> Result<BatchPhase, Error> {
    match code {
        "previewing" => Ok(BatchPhase::Previewing),
        "active" => Ok(BatchPhase::Active),
        _ => Err(Error::Corrupt(format!("批次 {id} 的阶段：{code}"))),
    }
}

fn web_pref_code(pref: WebPreference) -> &'static str {
    match pref {
        WebPreference::Compatible => "compatible",
        WebPreference::Quality => "quality",
    }
}

fn parse_web_pref(code: &str, id: i64) -> Result<WebPreference, Error> {
    match code {
        "compatible" => Ok(WebPreference::Compatible),
        "quality" => Ok(WebPreference::Quality),
        _ => Err(Error::Corrupt(format!("批次 {id} 的画质取向：{code}"))),
    }
}

fn media_kind_code(kind: BatchMediaKind) -> &'static str {
    match kind {
        BatchMediaKind::Unknown => "unknown",
        BatchMediaKind::File => "file",
        BatchMediaKind::Hls => "hls",
        BatchMediaKind::Dash => "dash",
        BatchMediaKind::WebVideo => "web_video",
        BatchMediaKind::WebPage => "web_page",
        BatchMediaKind::Torrent => "torrent",
        BatchMediaKind::Cloud => "cloud",
    }
}

fn parse_media_kind(code: &str, id: i64) -> Result<BatchMediaKind, Error> {
    match code {
        "unknown" => Ok(BatchMediaKind::Unknown),
        "file" => Ok(BatchMediaKind::File),
        "hls" => Ok(BatchMediaKind::Hls),
        "dash" => Ok(BatchMediaKind::Dash),
        "web_video" => Ok(BatchMediaKind::WebVideo),
        "web_page" => Ok(BatchMediaKind::WebPage),
        "torrent" => Ok(BatchMediaKind::Torrent),
        "cloud" => Ok(BatchMediaKind::Cloud),
        _ => Err(Error::Corrupt(format!("批次条目 {id} 的媒体类型：{code}"))),
    }
}

fn merged_basis_code(basis: MergedBasis) -> &'static str {
    match basis {
        MergedBasis::InfoHash => "info_hash",
        MergedBasis::MediaId => "media_id",
        MergedBasis::StrongEtag => "strong_etag",
        MergedBasis::Request => "request",
    }
}

fn parse_merged_basis(code: Option<String>, id: i64) -> Result<Option<MergedBasis>, Error> {
    match code.as_deref() {
        None => Ok(None),
        Some("info_hash") => Ok(Some(MergedBasis::InfoHash)),
        Some("media_id") => Ok(Some(MergedBasis::MediaId)),
        Some("strong_etag") => Ok(Some(MergedBasis::StrongEtag)),
        Some("request") => Ok(Some(MergedBasis::Request)),
        Some(other) => Err(Error::Corrupt(format!("批次条目 {id} 的合并依据：{other}"))),
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("批次字段序列化 JSON 不会失败")
}

/// 插入新建的批次及其初始条目，并将数据库分配的 `BatchId` 与各 `BatchItemId` 写回 `batch`。
pub(crate) fn insert_batch(tx: &Transaction<'_>, batch: &mut Batch) -> Result<BatchId, Error> {
    let title = batch.title.trim();
    if title.is_empty() {
        return Err(Error::InvalidInput("批次标题不能为空".to_owned()));
    }
    let folder = utf8_folder(&batch.preferences.folder)?;
    let original_count = i64::try_from(batch.original_count)
        .map_err(|_| Error::InvalidInput("批次原始条数超出范围".to_owned()))?;
    tx.execute(
        "INSERT INTO batch (
            title, source, phase, max_height, web_preference, audio_only,
            folder, auto_categorize, naming_template, original_count, created_at, started_at, explicit_prefs, proxy
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            title,
            to_json(&batch.source),
            phase_code(batch.phase),
            batch.preferences.max_height.map(|h| i64::from(h.get())),
            web_pref_code(batch.preferences.web_preference),
            i64::from(batch.preferences.audio_only),
            folder,
            i64::from(batch.preferences.auto_categorize),
            batch.preferences.naming_template,
            original_count,
            batch.created_at,
            batch.started_at,
            to_json(&batch.explicit_prefs),
            batch.proxy.0.as_ref().map(crate::store::proxy_code),
        ],
    )?;
    let batch_id = BatchId(tx.last_insert_rowid());
    batch.id = batch_id;
    batch.title = title.to_owned();

    let mut stmt = tx.prepare(
        "INSERT INTO batch_item (
            batch_id, ordinal, raw_text, merged_lines, merged_basis, url, headers,
            checked, user_toggled, media_kind, probe_state, meta, duplicate, overrides, task_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )?;
    for item in &mut batch.items {
        item.batch_id = batch_id;
        let ordinal = i64::try_from(item.ordinal)
            .map_err(|_| Error::InvalidInput("批次条目序号超出范围".to_owned()))?;
        stmt.execute(params![
            batch_id.0,
            ordinal,
            item.raw_text,
            to_json(&item.merged_lines),
            item.merged_basis.map(merged_basis_code),
            item.url.as_ref().map(Url::as_str),
            to_json(&item.headers),
            i64::from(item.checked),
            i64::from(item.user_toggled),
            media_kind_code(item.media_kind),
            to_json(&item.probe_state),
            to_json(&item.meta),
            to_json(&item.duplicate),
            to_json(&item.overrides),
            item.task_id.map(|t| t.0),
        ])?;
        item.id = BatchItemId(tx.last_insert_rowid());
    }
    Ok(batch_id)
}

fn read_batch_header(row: &rusqlite::Row<'_>) -> Result<Batch, Error> {
    let id: i64 = row.get(0)?;
    let corrupt = |what: &str| Error::Corrupt(format!("批次 {id} 的{what}"));
    let title: String = row.get(1)?;
    let source_json: String = row.get(2)?;
    let source: BatchSource = serde_json::from_str(&source_json).map_err(|_| corrupt("来源"))?;
    let phase_str: String = row.get(3)?;
    let phase = parse_phase(&phase_str, id)?;
    let max_height_raw: Option<i64> = row.get(4)?;
    let max_height = max_height_raw
        .map(|v| u32::try_from(v).ok().and_then(NonZeroU32::new))
        .map(|opt| opt.ok_or_else(|| corrupt("画质上限")))
        .transpose()?;
    let web_pref_str: String = row.get(5)?;
    let web_preference = parse_web_pref(&web_pref_str, id)?;
    let audio_only: bool = row.get(6)?;
    let folder_str: String = row.get(7)?;
    let folder = PathBuf::from(folder_str);
    if !folder.is_absolute() {
        return Err(corrupt("保存目录"));
    }
    let auto_categorize: bool = row.get(8)?;
    let naming_template: String = row.get(9)?;
    let original_count_raw: i64 = row.get(10)?;
    let original_count = usize::try_from(original_count_raw).map_err(|_| corrupt("原始条数"))?;
    let created_at: i64 = row.get(11)?;
    let started_at: Option<i64> = row.get(12)?;
    let explicit_json: String = row.get(13)?;
    let explicit_prefs: BatchPreferenceMask =
        serde_json::from_str(&explicit_json).map_err(|_| corrupt("显式偏好标记"))?;
    let proxy_raw: Option<String> = row.get(14)?;
    let proxy = crate::TaskProxy(
        proxy_raw
            .as_deref()
            .map(crate::store::parse_proxy)
            .transpose()
            .map_err(|_| corrupt("代理"))?,
    );

    Ok(Batch {
        id: BatchId(id),
        title,
        source,
        phase,
        preferences: BatchPreferences {
            max_height,
            web_preference,
            audio_only,
            folder,
            auto_categorize,
            naming_template,
        },
        explicit_prefs,
        proxy,
        original_count,
        created_at,
        started_at,
        items: Vec::new(),
    })
}

fn read_batch_item(row: &rusqlite::Row<'_>) -> Result<BatchItem, Error> {
    let id: i64 = row.get(0)?;
    let corrupt = |what: &str| Error::Corrupt(format!("批次条目 {id} 的{what}"));
    let batch_id: i64 = row.get(1)?;
    let ordinal_raw: i64 = row.get(2)?;
    let ordinal = usize::try_from(ordinal_raw).map_err(|_| corrupt("序号"))?;
    let raw_text: String = row.get(3)?;
    let merged_json: String = row.get(4)?;
    let merged_lines: Vec<String> =
        serde_json::from_str(&merged_json).map_err(|_| corrupt("合并行"))?;
    let merged_basis = parse_merged_basis(row.get(5)?, id)?;
    let url_opt: Option<String> = row.get(6)?;
    let url = url_opt
        .map(|s| Url::parse(&s).map_err(|_| corrupt("地址")))
        .transpose()?;
    let headers_json: String = row.get(7)?;
    let headers: Vec<(String, String)> =
        serde_json::from_str(&headers_json).map_err(|_| corrupt("请求头"))?;
    let checked: bool = row.get(8)?;
    let user_toggled: bool = row.get(9)?;
    let kind_str: String = row.get(10)?;
    let media_kind = parse_media_kind(&kind_str, id)?;
    let state_json: String = row.get(11)?;
    let probe_state: BatchProbeState =
        serde_json::from_str(&state_json).map_err(|_| corrupt("探测状态"))?;
    let meta_json: String = row.get(12)?;
    let meta: BatchProbeMeta =
        serde_json::from_str(&meta_json).map_err(|_| corrupt("探测元数据"))?;
    let dup_json: String = row.get(13)?;
    let duplicate: BatchDuplicate =
        serde_json::from_str(&dup_json).map_err(|_| corrupt("重复信息"))?;
    let overrides_json: String = row.get(14)?;
    let overrides: BatchItemOverride =
        serde_json::from_str(&overrides_json).map_err(|_| corrupt("单条覆盖"))?;
    let task_id: Option<i64> = row.get(15)?;

    Ok(BatchItem {
        id: BatchItemId(id),
        batch_id: BatchId(batch_id),
        ordinal,
        raw_text,
        merged_lines,
        merged_basis,
        url,
        headers,
        checked,
        user_toggled,
        media_kind,
        probe_state,
        meta,
        duplicate,
        overrides,
        task_id: task_id.map(TaskId),
    })
}

const SELECT_BATCH: &str = "SELECT id, title, source, phase, max_height, web_preference, audio_only, \
                            folder, auto_categorize, naming_template, original_count, created_at, started_at, explicit_prefs, proxy \
                            FROM batch";

const SELECT_ITEM: &str = "SELECT id, batch_id, ordinal, raw_text, merged_lines, merged_basis, url, headers, \
                           checked, user_toggled, media_kind, probe_state, meta, duplicate, overrides, task_id \
                           FROM batch_item";

/// 读取单个批次及其全部条目；不存在时为 None。
pub(crate) fn get_batch(tx: &Transaction<'_>, id: BatchId) -> Result<Option<Batch>, Error> {
    let header_row = tx
        .query_row(&format!("{SELECT_BATCH} WHERE id = ?1"), [id.0], |row| {
            Ok(read_batch_header(row))
        })
        .optional()?;
    let Some(header) = header_row else {
        return Ok(None);
    };
    let mut batch = header?;
    let mut stmt = tx.prepare(&format!(
        "{SELECT_ITEM} WHERE batch_id = ?1 ORDER BY ordinal, id"
    ))?;
    let rows = stmt.query_map([id.0], |row| Ok(read_batch_item(row)))?;
    for item in rows {
        batch.items.push(item??);
    }
    Ok(Some(batch))
}

/// 按新建先后读取全部批次及其条目。
pub(crate) fn list_batches(tx: &Transaction<'_>) -> Result<Vec<Batch>, Error> {
    let mut by_id: BTreeMap<i64, Batch> = BTreeMap::new();
    {
        let mut stmt = tx.prepare(&format!("{SELECT_BATCH} ORDER BY id"))?;
        let rows = stmt.query_map([], |row| Ok(read_batch_header(row)))?;
        for batch in rows {
            let batch = batch??;
            by_id.insert(batch.id.0, batch);
        }
    }
    if by_id.is_empty() {
        return Ok(Vec::new());
    }
    {
        let mut stmt = tx.prepare(&format!("{SELECT_ITEM} ORDER BY batch_id, ordinal, id"))?;
        let rows = stmt.query_map([], |row| Ok(read_batch_item(row)))?;
        for item in rows {
            let item = item??;
            if let Some(batch) = by_id.get_mut(&item.batch_id.0) {
                batch.items.push(item);
            }
        }
    }
    Ok(by_id.into_values().collect())
}

/// 修改批次标题；不存在时报 [`Error::BatchNotFound`]。
pub(crate) fn rename_batch(tx: &Transaction<'_>, id: BatchId, title: &str) -> Result<(), Error> {
    let clean = title.trim();
    if clean.is_empty() {
        return Err(Error::InvalidInput("批次标题不能为空".to_owned()));
    }
    if tx.execute(
        "UPDATE batch SET title = ?2 WHERE id = ?1",
        params![id.0, clean],
    )? == 0
    {
        return Err(Error::BatchNotFound(id));
    }
    Ok(())
}

/// 更新预览态批次的统一下载偏好并记录本次显式改动字段；批次已开始时报 [`Error::InvalidInput`]，不存在时报 [`Error::BatchNotFound`]。
pub(crate) fn set_batch_preferences(
    tx: &Transaction<'_>,
    id: BatchId,
    prefs: &BatchPreferences,
) -> Result<(), Error> {
    let folder = utf8_folder(&prefs.folder)?;
    let current = get_batch(tx, id)?.ok_or(Error::BatchNotFound(id))?;
    if current.phase != BatchPhase::Previewing {
        return Err(Error::InvalidInput(format!(
            "{id}已开始下载，不能再改批量预览偏好"
        )));
    }
    let mut explicit = current.explicit_prefs;
    explicit.record_diff(&current.preferences, prefs);
    tx.execute(
        "UPDATE batch SET max_height = ?2, web_preference = ?3, audio_only = ?4,
                          folder = ?5, auto_categorize = ?6, naming_template = ?7,
                          explicit_prefs = ?8
         WHERE id = ?1",
        params![
            id.0,
            prefs.max_height.map(|h| i64::from(h.get())),
            web_pref_code(prefs.web_preference),
            i64::from(prefs.audio_only),
            folder,
            i64::from(prefs.auto_categorize),
            prefs.naming_template,
            to_json(&explicit),
        ],
    )?;
    Ok(())
}

/// 把预览批次在探测返回、勾选更改、单条覆盖或去重合并后的条目状态写回数据库。
pub(crate) fn save_reconciled_preview(
    tx: &Transaction<'_>,
    batch: &Batch,
    removed_items: &[BatchItemId],
) -> Result<(), Error> {
    for removed in removed_items {
        tx.execute(
            "DELETE FROM batch_item WHERE id = ?1 AND batch_id = ?2",
            params![removed.0, batch.id.0],
        )?;
    }
    let mut stmt = tx.prepare(
        "UPDATE batch_item SET
            ordinal = ?3, merged_lines = ?4, merged_basis = ?5, url = ?6, checked = ?7,
            user_toggled = ?8, media_kind = ?9, probe_state = ?10, meta = ?11,
            duplicate = ?12, overrides = ?13, raw_text = ?14
         WHERE id = ?1 AND batch_id = ?2",
    )?;
    for item in &batch.items {
        let ordinal = i64::try_from(item.ordinal)
            .map_err(|_| Error::InvalidInput("批次条目序号超出范围".to_owned()))?;
        stmt.execute(params![
            item.id.0,
            batch.id.0,
            ordinal,
            to_json(&item.merged_lines),
            item.merged_basis.map(merged_basis_code),
            item.url.as_ref().map(Url::as_str),
            i64::from(item.checked),
            i64::from(item.user_toggled),
            media_kind_code(item.media_kind),
            to_json(&item.probe_state),
            to_json(&item.meta),
            to_json(&item.duplicate),
            to_json(&item.overrides),
            item.raw_text,
        ])?;
    }
    Ok(())
}

/// 将预览批次切换为已开始（`Active`），并记录每个已建任务的关联、`{序号}` 位次与条目级生效规则快照。
pub(crate) fn activate_batch(
    tx: &Transaction<'_>,
    id: BatchId,
    started_at: i64,
    started_items: &[(BatchItemId, TaskId, usize, usize, BatchTaskRule)],
) -> Result<(), Error> {
    if tx.execute(
        "UPDATE batch SET phase = 'active', started_at = ?2 WHERE id = ?1 AND phase = 'previewing'",
        params![id.0, started_at],
    )? == 0
    {
        return Err(Error::BatchNotFound(id));
    }
    let mut stmt = tx.prepare(
        "UPDATE batch_item SET task_id = ?3, sequence_index = ?4, sequence_total = ?5, effective_rule = ?6
         WHERE id = ?1 AND batch_id = ?2",
    )?;
    for (item_id, task_id, seq_idx, seq_total, rule) in started_items {
        let seq_idx = i64::try_from((*seq_idx).max(1))
            .map_err(|_| Error::InvalidInput("序号超出范围".to_owned()))?;
        let seq_total = i64::try_from((*seq_total).max(1))
            .map_err(|_| Error::InvalidInput("总数超出范围".to_owned()))?;
        stmt.execute(params![
            item_id.0,
            id.0,
            task_id.0,
            seq_idx,
            seq_total,
            to_json(rule),
        ])?;
    }
    Ok(())
}

/// 查询批次子任务 `task_id` 在 `prepare` 自动选轨与命名定稿时应遵循的规则；不属于批次的任务返回 None。
pub(crate) fn task_rule(
    tx: &Transaction<'_>,
    task_id: TaskId,
) -> Result<Option<BatchTaskRule>, Error> {
    let row = tx
        .query_row(
            "SELECT b.id, b.max_height, b.web_preference, b.audio_only, b.folder, b.auto_categorize,
                    b.naming_template, bi.overrides, bi.sequence_index, bi.sequence_total, bi.ordinal,
                    bi.effective_rule
             FROM batch_item bi
             JOIN batch b ON b.id = bi.batch_id
             WHERE bi.task_id = ?1",
            [task_id.0],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, bool>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, Option<String>>(11)?,
                ))
            },
        )
        .optional()?;
    let Some((
        batch_id,
        max_height_raw,
        web_pref_str,
        audio_only,
        folder_str,
        auto_categorize,
        naming_template,
        overrides_json,
        seq_idx_raw,
        seq_total_raw,
        ordinal_raw,
        effective_rule_json,
    )) = row
    else {
        return Ok(None);
    };
    let corrupt = |what: &str| Error::Corrupt(format!("任务 {} 的批次{what}", task_id.0));
    if let Some(json) = effective_rule_json {
        let rule: BatchTaskRule =
            serde_json::from_str(&json).map_err(|_| corrupt("条目生效规则"))?;
        if !rule.folder.is_absolute() {
            return Err(corrupt("保存目录"));
        }
        return Ok(Some(rule));
    }
    let batch_max_height = max_height_raw
        .map(|v| u32::try_from(v).ok().and_then(NonZeroU32::new))
        .map(|opt| opt.ok_or_else(|| corrupt("画质上限")))
        .transpose()?;
    let web_preference = parse_web_pref(&web_pref_str, batch_id)?;
    let folder = PathBuf::from(folder_str);
    if !folder.is_absolute() {
        return Err(corrupt("保存目录"));
    }
    let prefs = BatchPreferences {
        max_height: batch_max_height,
        web_preference,
        audio_only,
        folder: folder.clone(),
        auto_categorize,
        naming_template: naming_template.clone(),
    };
    let overrides: BatchItemOverride =
        serde_json::from_str(&overrides_json).map_err(|_| corrupt("单条覆盖"))?;
    let fallback_idx = usize::try_from(ordinal_raw).unwrap_or(0) + 1;
    let sequence_index = seq_idx_raw
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(fallback_idx);
    let sequence_total = seq_total_raw
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(sequence_index);

    Ok(Some(BatchTaskRule {
        batch_id: BatchId(batch_id),
        sequence_index,
        sequence_total,
        max_height: overrides.effective_max_height(&prefs),
        web_preference,
        audio_only: overrides.effective_audio_only(&prefs),
        folder,
        auto_categorize,
        naming_template,
        custom_name: overrides.custom_name,
    }))
}

/// 单条任务从 `task` 表删除时对原属批次产生的影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskUnlinkOutcome {
    /// 该任务不属于任何批次
    None,
    /// 原属的已开始批次已无任何存活子任务，已被自动删除
    BatchEmptied(BatchId),
    /// 原属批次仍有其他子任务存活，已将该任务的 `batch_item.task_id` 置空
    BatchUpdated(BatchId),
}

/// 在单条任务 `task_id` 删除前记录其原属批次并解除 `batch_item.task_id` 关联。
pub(crate) fn detach_task_from_batch_items(
    tx: &Transaction<'_>,
    task_id: TaskId,
) -> Result<Option<BatchId>, Error> {
    let batch_id: Option<i64> = tx
        .query_row(
            "SELECT batch_id FROM task WHERE id = ?1",
            [task_id.0],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    tx.execute(
        "UPDATE batch_item SET task_id = NULL WHERE task_id = ?1",
        [task_id.0],
    )?;
    Ok(batch_id.map(BatchId))
}

/// 在单条任务已从 `task` 表删除后，结算其原属批次 `batch_id`：若已开始批次不再有任何存活子任务则自动清理空批次。
pub(crate) fn finalize_batch_after_task_delete(
    tx: &Transaction<'_>,
    batch_id: Option<BatchId>,
) -> Result<TaskUnlinkOutcome, Error> {
    let Some(bid) = batch_id else {
        return Ok(TaskUnlinkOutcome::None);
    };
    let remaining: i64 = tx.query_row(
        "SELECT COUNT(*) FROM task WHERE batch_id = ?1",
        [bid.0],
        |row| row.get(0),
    )?;
    let phase: Option<String> = tx
        .query_row("SELECT phase FROM batch WHERE id = ?1", [bid.0], |row| {
            row.get(0)
        })
        .optional()?;
    if remaining == 0 && phase.as_deref() == Some("active") {
        tx.execute("DELETE FROM batch_item WHERE batch_id = ?1", [bid.0])?;
        tx.execute("DELETE FROM batch WHERE id = ?1", [bid.0])?;
        return Ok(TaskUnlinkOutcome::BatchEmptied(bid));
    }
    if phase.is_some() {
        return Ok(TaskUnlinkOutcome::BatchUpdated(bid));
    }
    Ok(TaskUnlinkOutcome::None)
}

/// 在任务 `deleted_id` 删除后，对所有引用了该任务（`ExistingTask` 或 `SameNameAndSizeInList`）的预览批次重算去重并落库，返回更新后的预览批次列表。
pub(crate) fn reconcile_previews_referencing_task(
    tx: &Transaction<'_>,
    deleted_id: TaskId,
    remaining_tasks: &[Task],
    discarding: &HashSet<TaskId>,
    ephemeral_item_headers: &std::collections::HashMap<BatchItemId, Vec<(String, String)>>,
    ephemeral_task_headers: &std::collections::HashMap<TaskId, Vec<(String, String)>>,
    scope_for: impl Fn(&Batch) -> std::collections::HashMap<BatchItemId, Option<String>>,
) -> Result<Vec<Batch>, Error> {
    let all = list_batches(tx)?;
    let mut updated = Vec::new();
    for mut batch in all {
        if batch.phase != BatchPhase::Previewing {
            continue;
        }
        let references_deleted = batch.items.iter().any(|item| match &item.duplicate {
            BatchDuplicate::ExistingTask { task_id, .. } => *task_id == deleted_id,
            BatchDuplicate::Suspected {
                basis: crate::batch::SuspectedBasis::SameNameAndSizeInList { task_id },
            } => *task_id == deleted_id,
            _ => false,
        });
        if !references_deleted {
            continue;
        }
        let scopes = scope_for(&batch);
        let outcome = crate::batch::reconcile_preview_batch_with_ephemeral(
            &mut batch,
            remaining_tasks,
            discarding,
            ephemeral_item_headers,
            ephemeral_task_headers,
            &scopes,
        );
        save_reconciled_preview(tx, &batch, &outcome.removed_ids)?;
        updated.push(batch);
    }
    Ok(updated)
}

/// 删除批次记录及条目，并解除所有关联任务的 `batch_id`（同时清零未定稿 `pending` 任务的 `plugin_account` 防孤立绑定）。不存在时报 [`Error::BatchNotFound`]。
pub(crate) fn delete_batch(tx: &Transaction<'_>, id: BatchId) -> Result<(), Error> {
    tx.execute(
        "UPDATE task
         SET batch_id = NULL,
             plugin_account = CASE WHEN kind = 'pending' THEN NULL ELSE plugin_account END
         WHERE batch_id = ?1",
        [id.0],
    )?;
    tx.execute("DELETE FROM batch_item WHERE batch_id = ?1", [id.0])?;
    if tx.execute("DELETE FROM batch WHERE id = ?1", [id.0])? == 0 {
        return Err(Error::BatchNotFound(id));
    }
    Ok(())
}

fn read_batch_rule(row: &rusqlite::Row<'_>) -> Result<BatchRule, Error> {
    let id: i64 = row.get(0)?;
    let corrupt = |what: &str| Error::Corrupt(format!("批量规则 {id} 的{what}"));
    let name: String = row.get(1)?;
    let host: Option<String> = row.get(2)?;
    let kind_str: Option<String> = row.get(3)?;
    let media_kind = kind_str
        .as_deref()
        .map(|k| parse_media_kind(k, id))
        .transpose()?;
    let extension: Option<String> = row.get(4)?;
    let max_height_set: bool = row.get(5)?;
    let max_height_raw: Option<i64> = row.get(6)?;
    let max_height = if max_height_set {
        let cap = max_height_raw
            .map(|v| u32::try_from(v).ok().and_then(NonZeroU32::new))
            .map(|opt| opt.ok_or_else(|| corrupt("画质上限")))
            .transpose()?;
        Some(cap)
    } else {
        None
    };
    let web_pref_str: Option<String> = row.get(7)?;
    let web_preference = web_pref_str
        .as_deref()
        .map(|p| parse_web_pref(p, id))
        .transpose()?;
    let audio_only: Option<bool> = row.get(8)?;
    let subfolder: Option<String> = row.get(9)?;
    let auto_categorize: Option<bool> = row.get(10)?;
    let naming_template: Option<String> = row.get(11)?;
    Ok(BatchRule {
        id: BatchRuleId(id),
        name,
        host,
        media_kind,
        extension,
        max_height,
        web_preference,
        audio_only,
        subfolder,
        auto_categorize,
        naming_template,
    })
}

/// 列出全部已保存的批量规则（按规则编号升序）。
pub(crate) fn list_batch_rules(tx: &Transaction<'_>) -> Result<Vec<BatchRule>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, name, host, media_kind, extension, max_height_set, max_height,
                web_preference, audio_only, subfolder, auto_categorize, naming_template
         FROM batch_rule
         ORDER BY id",
    )?;
    let rows = stmt.query_map([], |row| Ok(read_batch_rule(row)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// 保存批量规则（`id == BatchRuleId(0)` 新建，否则按编号更新）；返回规范化并落库后的规则。
pub(crate) fn save_batch_rule(tx: &Transaction<'_>, rule: BatchRule) -> Result<BatchRule, Error> {
    let mut clean = rule.normalized()?;
    let (max_height_set, max_height_val) = match clean.max_height {
        None => (0i64, None),
        Some(None) => (1i64, None),
        Some(Some(h)) => (1i64, Some(i64::from(h.get()))),
    };
    let kind_code = clean.media_kind.map(media_kind_code);
    let pref_code = clean.web_preference.map(web_pref_code);
    let audio_i64 = clean.audio_only.map(i64::from);
    let cat_i64 = clean.auto_categorize.map(i64::from);
    if clean.id.0 <= 0 {
        tx.execute(
            "INSERT INTO batch_rule (
                name, host, media_kind, extension, max_height_set, max_height,
                web_preference, audio_only, subfolder, auto_categorize, naming_template
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                clean.name,
                clean.host,
                kind_code,
                clean.extension,
                max_height_set,
                max_height_val,
                pref_code,
                audio_i64,
                clean.subfolder,
                cat_i64,
                clean.naming_template,
            ],
        )?;
        clean.id = BatchRuleId(tx.last_insert_rowid());
    } else {
        let updated = tx.execute(
            "UPDATE batch_rule SET
                name = ?2, host = ?3, media_kind = ?4, extension = ?5,
                max_height_set = ?6, max_height = ?7, web_preference = ?8,
                audio_only = ?9, subfolder = ?10, auto_categorize = ?11, naming_template = ?12
             WHERE id = ?1",
            params![
                clean.id.0,
                clean.name,
                clean.host,
                kind_code,
                clean.extension,
                max_height_set,
                max_height_val,
                pref_code,
                audio_i64,
                clean.subfolder,
                cat_i64,
                clean.naming_template,
            ],
        )?;
        if updated == 0 {
            return Err(Error::InvalidInput(format!(
                "批量规则 {} 不存在",
                clean.id.0
            )));
        }
    }
    Ok(clean)
}

/// 删除指定的批量规则；不存在时报 [`Error::InvalidInput`]。
pub(crate) fn delete_batch_rule(tx: &Transaction<'_>, id: BatchRuleId) -> Result<(), Error> {
    if tx.execute("DELETE FROM batch_rule WHERE id = ?1", [id.0])? == 0 {
        return Err(Error::InvalidInput(format!("批量规则 {} 不存在", id.0)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NewPending, Store, insert_pending_with_batch};

    fn folder() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" })
    }

    #[test]
    fn batch_roundtrips_activates_computes_task_rules_and_cleans_up_when_emptied() {
        let dir = std::env::temp_dir().join(format!("solen-batch-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();

        let u1 = Url::parse("https://a.example/v1.m3u8").unwrap();
        let u2 = Url::parse("https://a.example/v2.m3u8").unwrap();
        let mut batch = Batch {
            id: BatchId(0),
            title: "粘贴 · 12-14 10:30".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: BatchPreferences {
                max_height: NonZeroU32::new(1080),
                web_preference: WebPreference::Quality,
                audio_only: false,
                folder: folder(),
                auto_categorize: true,
                naming_template: "{序号} {标题}".to_owned(),
            },
            explicit_prefs: BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 2,
            created_at: 100,
            started_at: None,
            items: vec![
                BatchItem {
                    id: BatchItemId(0),
                    batch_id: BatchId(0),
                    ordinal: 0,
                    raw_text: u1.to_string(),
                    merged_lines: vec![u1.to_string()],
                    merged_basis: None,
                    url: Some(u1.clone()),
                    headers: Vec::new(),
                    checked: true,
                    user_toggled: false,
                    media_kind: BatchMediaKind::Hls,
                    probe_state: BatchProbeState::Ready,
                    meta: BatchProbeMeta {
                        title: Some("第一讲".to_owned()),
                        has_video: true,
                        ..BatchProbeMeta::default()
                    },
                    duplicate: BatchDuplicate::None,
                    overrides: BatchItemOverride::default(),
                    task_id: None,
                },
                BatchItem {
                    id: BatchItemId(0),
                    batch_id: BatchId(0),
                    ordinal: 1,
                    raw_text: u2.to_string(),
                    merged_lines: vec![u2.to_string()],
                    merged_basis: None,
                    url: Some(u2.clone()),
                    headers: Vec::new(),
                    checked: true,
                    user_toggled: false,
                    media_kind: BatchMediaKind::Hls,
                    probe_state: BatchProbeState::Ready,
                    meta: BatchProbeMeta {
                        title: Some("第二讲".to_owned()),
                        has_video: true,
                        ..BatchProbeMeta::default()
                    },
                    duplicate: BatchDuplicate::None,
                    overrides: BatchItemOverride {
                        max_height: Some(NonZeroU32::new(720)),
                        audio_only: Some(true),
                        custom_name: Some("单独音频".to_owned()),
                        subfolder: None,
                    },
                    task_id: None,
                },
            ],
        };

        let tx = store.transaction().unwrap();
        let bid = insert_batch(&tx, &mut batch).unwrap();
        let loaded = get_batch(&tx, bid).unwrap().unwrap();
        assert_eq!(loaded, batch);

        let t1 = insert_pending_with_batch(
            &tx,
            &NewPending {
                title: "01 第一讲",
                url: &u1,
                headers: &[],
                folder: &folder(),
                auto_categorize: true,
                source_page: None,
                source_browser: None,
                torrent: None,
                plugin_account: None,
            },
            Some(bid),
            101,
        )
        .unwrap();
        let t2 = insert_pending_with_batch(
            &tx,
            &NewPending {
                title: "单独音频",
                url: &u2,
                headers: &[],
                folder: &folder(),
                auto_categorize: true,
                source_page: None,
                source_browser: None,
                torrent: None,
                plugin_account: None,
            },
            Some(bid),
            101,
        )
        .unwrap();

        let r1 = BatchTaskRule {
            batch_id: bid,
            sequence_index: 1,
            sequence_total: 2,
            max_height: NonZeroU32::new(1080),
            web_preference: WebPreference::Quality,
            audio_only: false,
            folder: folder(),
            auto_categorize: true,
            naming_template: "{序号} {标题}".to_owned(),
            custom_name: None,
        };
        let r2 = BatchTaskRule {
            batch_id: bid,
            sequence_index: 2,
            sequence_total: 2,
            max_height: NonZeroU32::new(720),
            web_preference: WebPreference::Quality,
            audio_only: true,
            folder: folder(),
            auto_categorize: true,
            naming_template: "{序号} {标题}".to_owned(),
            custom_name: Some("单独音频".to_owned()),
        };
        activate_batch(
            &tx,
            bid,
            102,
            &[
                (batch.items[0].id, t1, 1, 2, r1),
                (batch.items[1].id, t2, 2, 2, r2),
            ],
        )
        .unwrap();

        let rule1 = task_rule(&tx, t1).unwrap().unwrap();
        assert_eq!(rule1.max_height, NonZeroU32::new(1080));
        assert!(!rule1.audio_only);
        assert_eq!(rule1.format_title("解析标题", &u1), "01 解析标题");

        let rule2 = task_rule(&tx, t2).unwrap().unwrap();
        assert_eq!(rule2.max_height, NonZeroU32::new(720));
        assert!(rule2.audio_only);
        assert_eq!(rule2.format_title("解析标题", &u2), "单独音频");

        let tasks = crate::store::list(&tx).unwrap();
        assert_eq!(tasks[0].batch_id, Some(bid));
        assert_eq!(tasks[1].batch_id, Some(bid));
        assert!(tasks[0].queue_pos < tasks[1].queue_pos);

        // 删除其中一个子任务时批次保留并返回更新后的批次；删除最后一个子任务时自动清理空批次
        let eff1 = crate::store::delete_with_batch_cleanup(&tx, t1, &HashSet::new()).unwrap();
        assert_eq!(eff1.removed_batch, None);
        assert_eq!(eff1.changed_batches.len(), 1);
        assert_eq!(eff1.changed_batches[0].id, bid);
        assert!(get_batch(&tx, bid).unwrap().is_some());
        let eff2 = crate::store::delete_with_batch_cleanup(&tx, t2, &HashSet::new()).unwrap();
        assert_eq!(eff2.removed_batch, Some(bid));
        assert!(get_batch(&tx, bid).unwrap().is_none());
        tx.commit().unwrap();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
