//! 影视与磁力同构多源实例、跨源拆开记忆、追更、搜索历史与隔离收藏持久化（SQLite 第 45 版迁移）。
//!
//! 所有读写函数均接受调用方已开启的事务，事务边界属于服务层。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension as _, Transaction, params};

use crate::Error;
use crate::video::{
    CIRCUIT_COOLDOWN_MS, CIRCUIT_FAILURE_THRESHOLD, FollowedWork, InstanceContractKind,
    IsolatedFavorite, NewIsolatedFavorite, NewPluginInstance, PluginInstance, SearchHistoryItem,
    UpdatePluginInstance, VideoUiPrefs, WorkSourceRef,
};
use solen_plugin::{VideoCatalogFilters, VideoCategory};

/// 最多保留的搜索历史条数。
const MAX_SEARCH_HISTORY_ITEMS: i64 = 100;
/// 复用 `video_merge_split` 表存储已自动播种预置实例记录的隔离键前缀（免新增 SQLite 迁移）。
const SEEDED_PRESET_KEY_PREFIX: &str = "preset_seed:";

/// 第 45 版迁移：新增同构多源实例表、影视拆开记录表、影视追更表、搜索历史表及隔离收藏表。
pub(crate) fn migrate_v45(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE plugin_instance (
            id TEXT PRIMARY KEY CHECK (id != '' AND length(id) <= 128),
            plugin_id TEXT NOT NULL REFERENCES plugin (id) ON DELETE CASCADE,
            contract TEXT NOT NULL CHECK (contract IN ('video', 'torrent')),
            name TEXT NOT NULL CHECK (name != ''),
            fields_json TEXT NOT NULL CHECK (json_valid(fields_json) AND json_type(fields_json) = 'object'),
            enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
            is_adult INTEGER NOT NULL DEFAULT 0 CHECK (is_adult IN (0, 1)),
            sort_order INTEGER NOT NULL DEFAULT 0,
            last_latency_ms INTEGER CHECK (last_latency_ms IS NULL OR last_latency_ms >= 0),
            consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
            circuit_until_ms INTEGER CHECK (circuit_until_ms IS NULL OR circuit_until_ms >= 0),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;

        CREATE INDEX idx_plugin_instance_contract_order
            ON plugin_instance (contract, sort_order, created_at);
        CREATE INDEX idx_plugin_instance_plugin
            ON plugin_instance (plugin_id, contract);

        CREATE TABLE video_merge_split (
            work_ref_key TEXT PRIMARY KEY CHECK (work_ref_key != ''),
            created_at INTEGER NOT NULL
        ) STRICT;

        CREATE TABLE video_follow (
            merge_key TEXT PRIMARY KEY CHECK (merge_key != ''),
            title TEXT NOT NULL CHECK (title != ''),
            year INTEGER,
            kind TEXT NOT NULL CHECK (kind != ''),
            poster TEXT,
            identities_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(identities_json) AND json_type(identities_json) = 'object'),
            sources_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(sources_json) AND json_type(sources_json) = 'array'),
            known_episodes_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(known_episodes_json) AND json_type(known_episodes_json) = 'array'),
            new_episodes_count INTEGER NOT NULL DEFAULT 0 CHECK (new_episodes_count >= 0),
            auto_enqueue INTEGER NOT NULL DEFAULT 0 CHECK (auto_enqueue IN (0, 1)),
            last_checked_at INTEGER,
            created_at INTEGER NOT NULL
        ) STRICT;

        CREATE TABLE search_history_config (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1))
        ) STRICT;

        INSERT INTO search_history_config (singleton, enabled) VALUES (1, 1);

        CREATE TABLE search_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            query TEXT NOT NULL CHECK (query != ''),
            scope TEXT NOT NULL CHECK (scope != ''),
            created_at INTEGER NOT NULL
        ) STRICT;

        CREATE UNIQUE INDEX idx_search_history_unique
            ON search_history (query, scope);
        CREATE INDEX idx_search_history_created
            ON search_history (created_at DESC, id DESC);

        CREATE TABLE isolated_favorite (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            contract TEXT NOT NULL CHECK (contract IN ('video', 'torrent', 'storage', 'generic')),
            plugin_id TEXT NOT NULL CHECK (plugin_id != '') REFERENCES plugin (id) ON DELETE CASCADE,
            instance_id TEXT REFERENCES plugin_instance (id) ON DELETE CASCADE,
            account_id TEXT,
            item_key TEXT NOT NULL CHECK (item_key != ''),
            title TEXT NOT NULL CHECK (title != ''),
            subtitle TEXT,
            payload_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(payload_json)),
            created_at INTEGER NOT NULL
        ) STRICT;

        CREATE UNIQUE INDEX idx_isolated_favorite_scope_unique
            ON isolated_favorite (
                contract,
                plugin_id,
                coalesce(instance_id, ''),
                coalesce(account_id, ''),
                item_key
            );
        CREATE INDEX idx_isolated_favorite_created
            ON isolated_favorite (created_at DESC, id DESC);",
    )?;
    Ok(())
}

/// 第 47 版迁移：持久化片源分类目录缓存与影视区界面偏好（上次选中主片源与 18+ 显隐开关）。
pub(crate) fn migrate_v47(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE video_catalog_cache (
            instance_id TEXT PRIMARY KEY REFERENCES plugin_instance (id) ON DELETE CASCADE,
            categories_json TEXT NOT NULL CHECK (json_valid(categories_json) AND json_type(categories_json) = 'array'),
            filters_json TEXT CHECK (filters_json IS NULL OR (json_valid(filters_json) AND json_type(filters_json) = 'object')),
            updated_at INTEGER NOT NULL CHECK (updated_at >= 0)
        ) STRICT;

        CREATE TABLE video_ui_prefs (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            selected_instance_id TEXT REFERENCES plugin_instance (id) ON DELETE SET NULL,
            show_adult INTEGER NOT NULL DEFAULT 0 CHECK (show_adult IN (0, 1))
        ) STRICT;

        INSERT INTO video_ui_prefs (singleton, selected_instance_id, show_adult) VALUES (1, NULL, 0);",
    )?;
    Ok(())
}

/// 已持久化的单实例分类目录缓存条目。
#[derive(Debug, Clone)]
pub(crate) struct CachedCatalogRow {
    pub categories: Vec<VideoCategory>,
    pub filters: Option<VideoCatalogFilters>,
    pub updated_at: i64,
}

/// 读取 SQLite 中全部已持久化的片源分类目录缓存（毫秒级直读，无网络等待）。
pub(crate) fn list_catalog_cache(
    tx: &Transaction<'_>,
) -> Result<BTreeMap<String, CachedCatalogRow>, Error> {
    let mut stmt = tx.prepare(
        "SELECT instance_id, categories_json, filters_json, updated_at FROM video_catalog_cache",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = BTreeMap::new();
    for r in rows {
        let (inst_id, cats_raw, flt_raw, updated_at) = r?;
        let Ok(categories) = serde_json::from_str::<Vec<VideoCategory>>(&cats_raw) else {
            continue;
        };
        let filters = flt_raw.and_then(|s| serde_json::from_str::<VideoCatalogFilters>(&s).ok());
        out.insert(
            inst_id,
            CachedCatalogRow {
                categories,
                filters,
                updated_at,
            },
        );
    }
    Ok(out)
}

/// 写入或刷新单个影视实例的持久化分类目录缓存。
pub(crate) fn upsert_catalog_cache(
    tx: &Transaction<'_>,
    instance_id: &str,
    categories: &[VideoCategory],
    filters: Option<&VideoCatalogFilters>,
    updated_at: i64,
) -> Result<(), Error> {
    if get_instance(tx, instance_id)?.is_none() {
        return Ok(());
    }
    let cats_json = serde_json::to_string(categories)
        .map_err(|err| Error::InvalidInput(format!("分类目录缓存序列化失败：{err}")))?;
    let flt_json = filters
        .filter(|f| !f.is_empty())
        .map(|f| {
            serde_json::to_string(f)
                .map_err(|err| Error::InvalidInput(format!("筛选器缓存序列化失败：{err}")))
        })
        .transpose()?;
    tx.execute(
        "INSERT INTO video_catalog_cache (instance_id, categories_json, filters_json, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (instance_id) DO UPDATE SET
            categories_json = excluded.categories_json,
            filters_json = excluded.filters_json,
            updated_at = excluded.updated_at",
        params![instance_id, cats_json, flt_json, updated_at],
    )?;
    Ok(())
}

/// 删除单个影视实例的持久化分类目录缓存（更新实例字段或停用时调用，避免旧站分类残留）。
pub(crate) fn delete_catalog_cache(tx: &Transaction<'_>, instance_id: &str) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM video_catalog_cache WHERE instance_id = ?1",
        params![instance_id],
    )?;
    Ok(())
}

/// 将指定追更作品的新集提醒计数清零（用户打开详情查阅后调用）。
pub(crate) fn mark_followed_work_seen(
    tx: &Transaction<'_>,
    merge_key: &str,
) -> Result<bool, Error> {
    let changed = tx.execute(
        "UPDATE video_follow SET new_episodes_count = 0 WHERE merge_key = ?1 AND new_episodes_count > 0",
        params![merge_key],
    )?;
    Ok(changed > 0)
}

/// 读取持久化的影视功能区界面偏好（上次选中主片源与 18+ 显隐开关）。
pub(crate) fn get_video_ui_prefs(tx: &Transaction<'_>) -> Result<VideoUiPrefs, Error> {
    let row: Option<(Option<String>, i64)> = tx
        .query_row(
            "SELECT selected_instance_id, show_adult FROM video_ui_prefs WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((selected_instance_id, show_adult)) => VideoUiPrefs {
            selected_instance_id,
            show_adult: show_adult != 0,
        },
        None => VideoUiPrefs::default(),
    })
}

/// 持久化更新影视功能区界面偏好（若传入的实例编号已不存在则自动落为 `NULL`）。
pub(crate) fn set_video_ui_prefs(
    tx: &Transaction<'_>,
    selected_instance_id: Option<&str>,
    show_adult: bool,
) -> Result<(), Error> {
    let valid_inst = match selected_instance_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) if get_instance(tx, id)?.is_some() => Some(id),
        _ => None,
    };
    tx.execute(
        "INSERT INTO video_ui_prefs (singleton, selected_instance_id, show_adult)
         VALUES (1, ?1, ?2)
         ON CONFLICT (singleton) DO UPDATE SET
            selected_instance_id = excluded.selected_instance_id,
            show_adult = excluded.show_adult",
        params![valid_inst, i64::from(show_adult)],
    )?;
    Ok(())
}

fn read_instance_row(row: &rusqlite::Row<'_>) -> Result<PluginInstance, Error> {
    let id: String = row.get(0)?;
    let contract_raw: String = row.get(2)?;
    let contract = InstanceContractKind::parse(&contract_raw).ok_or_else(|| {
        Error::Corrupt(format!("plugin_instance {id} 的 contract：{contract_raw}"))
    })?;
    let fields_raw: String = row.get(4)?;
    let fields: BTreeMap<String, serde_json::Value> = serde_json::from_str(&fields_raw)
        .map_err(|err| Error::Corrupt(format!("plugin_instance {id} 的 fields_json：{err}")))?;
    let enabled_i: i64 = row.get(5)?;
    let adult_i: i64 = row.get(6)?;
    let failures_i: i64 = row.get(9)?;
    Ok(PluginInstance {
        id,
        plugin_id: row.get(1)?,
        contract,
        name: row.get(3)?,
        fields,
        enabled: enabled_i != 0,
        is_adult: adult_i != 0,
        sort_order: row.get(7)?,
        last_latency_ms: row.get(8)?,
        consecutive_failures: u32::try_from(failures_i).unwrap_or(u32::MAX),
        circuit_until_ms: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

/// 列出所有（或指定契约类型）的同构多源实例，按 `sort_order ASC, created_at ASC` 排序。
pub(crate) fn list_instances(
    tx: &Transaction<'_>,
    contract: Option<InstanceContractKind>,
) -> Result<Vec<PluginInstance>, Error> {
    let mut out = Vec::new();
    match contract {
        Some(kind) => {
            let mut stmt = tx.prepare(
                "SELECT id, plugin_id, contract, name, fields_json, enabled, is_adult,
                        sort_order, last_latency_ms, consecutive_failures, circuit_until_ms,
                        created_at, updated_at
                 FROM plugin_instance
                 WHERE contract = ?1
                 ORDER BY sort_order ASC, created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![kind.as_str()], |row| Ok(read_instance_row(row)))?;
            for r in rows {
                out.push(r??);
            }
        }
        None => {
            let mut stmt = tx.prepare(
                "SELECT id, plugin_id, contract, name, fields_json, enabled, is_adult,
                        sort_order, last_latency_ms, consecutive_failures, circuit_until_ms,
                        created_at, updated_at
                 FROM plugin_instance
                 ORDER BY contract ASC, sort_order ASC, created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| Ok(read_instance_row(row)))?;
            for r in rows {
                out.push(r??);
            }
        }
    }
    Ok(out)
}

/// 按编号查询单条实例。
pub(crate) fn get_instance(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<PluginInstance>, Error> {
    tx.query_row(
        "SELECT id, plugin_id, contract, name, fields_json, enabled, is_adult,
                sort_order, last_latency_ms, consecutive_failures, circuit_until_ms,
                created_at, updated_at
         FROM plugin_instance
         WHERE id = ?1",
        params![id],
        |row| Ok(read_instance_row(row)),
    )
    .optional()?
    .transpose()
}

/// 新增一条同构插件实例。
pub(crate) fn insert_instance(
    tx: &Transaction<'_>,
    id: &str,
    input: &NewPluginInstance,
    now: i64,
) -> Result<PluginInstance, Error> {
    if id.trim().is_empty() || id.len() > 128 {
        return Err(Error::InvalidInput("实例编号不合法".to_owned()));
    }
    let name = input.name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(Error::InvalidInput(
            "实例名称不能为空或包含控制字符".to_owned(),
        ));
    }
    let mut synced_fields = input.fields.clone();
    let effective_adult = crate::video::sync_instance_adult_state(
        Some(input.is_adult),
        input.is_adult,
        &mut synced_fields,
    );
    let fields_json = serde_json::to_string(&synced_fields)
        .map_err(|err| Error::InvalidInput(format!("实例字段序列化失败：{err}")))?;
    let next_order: i64 = tx.query_row(
        "SELECT coalesce(max(sort_order) + 1, 0) FROM plugin_instance WHERE contract = ?1",
        params![input.contract.as_str()],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO plugin_instance (
            id, plugin_id, contract, name, fields_json, enabled, is_adult,
            sort_order, last_latency_ms, consecutive_failures, circuit_until_ms,
            created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 0, NULL, ?9, ?9)",
        params![
            id,
            input.plugin_id,
            input.contract.as_str(),
            name,
            fields_json,
            i64::from(input.enabled),
            i64::from(effective_adult),
            next_order,
            now,
        ],
    )?;
    get_instance(tx, id)?
        .ok_or_else(|| Error::Corrupt(format!("刚写入的 plugin_instance {id} 未能读回")))
}

/// 更新一条同构插件实例的名称、字段、启停或成人标记。
pub(crate) fn update_instance(
    tx: &Transaction<'_>,
    input: &UpdatePluginInstance,
    now: i64,
) -> Result<PluginInstance, Error> {
    let Some(mut cur) = get_instance(tx, &input.id)? else {
        return Err(Error::InvalidInput(format!("实例 {} 不存在", input.id)));
    };
    if let Some(name) = &input.name {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(Error::InvalidInput(
                "实例名称不能为空或包含控制字符".to_owned(),
            ));
        }
        cur.name = trimmed.to_owned();
    }
    let invalidate_catalog =
        input.fields.is_some() || input.is_adult.is_some() || input.enabled == Some(false);
    if let Some(fields) = &input.fields {
        cur.fields = fields.clone();
    }
    if let Some(enabled) = input.enabled {
        cur.enabled = enabled;
    }
    cur.is_adult =
        crate::video::sync_instance_adult_state(input.is_adult, cur.is_adult, &mut cur.fields);
    let fields_json = serde_json::to_string(&cur.fields)
        .map_err(|err| Error::InvalidInput(format!("实例字段序列化失败：{err}")))?;
    tx.execute(
        "UPDATE plugin_instance
         SET name = ?2, fields_json = ?3, enabled = ?4, is_adult = ?5, updated_at = ?6
         WHERE id = ?1",
        params![
            cur.id,
            cur.name,
            fields_json,
            i64::from(cur.enabled),
            i64::from(cur.is_adult),
            now,
        ],
    )?;
    if invalidate_catalog {
        delete_catalog_cache(tx, &cur.id)?;
    }
    get_instance(tx, &cur.id)?
        .ok_or_else(|| Error::Corrupt(format!("更新后的 plugin_instance {} 未能读回", cur.id)))
}

/// 删除指定实例，并在同一事务内清理关联的拆开合并记忆与追更来源引用（隔离收藏由外键级联清理）。
pub(crate) fn delete_instance(tx: &Transaction<'_>, id: &str) -> Result<bool, Error> {
    let existing = get_instance(tx, id)?;
    let changed = tx.execute("DELETE FROM plugin_instance WHERE id = ?1", params![id])?;
    if changed > 0
        && let Some(inst) = existing
    {
        let split_prefix = format!("{}::{}::", inst.plugin_id, inst.id);
        cleanup_splits_with_prefix(tx, &split_prefix)?;
        prune_follow_sources(tx, |src| {
            !(src.plugin_id == inst.plugin_id && src.instance_id == inst.id)
        })?;
    }
    Ok(changed > 0)
}

/// 卸载插件时清理不走表级外键级联的拆开记忆、预置播种标记与追更来源引用（`plugin_instance` 与 `isolated_favorite` 已由外键级联清理）。
pub(crate) fn cleanup_plugin_video_data(
    tx: &Transaction<'_>,
    plugin_id: &str,
) -> Result<(), Error> {
    let split_prefix = format!("{plugin_id}::");
    cleanup_splits_with_prefix(tx, &split_prefix)?;
    cleanup_seeded_presets_for_plugin(tx, plugin_id)?;
    prune_follow_sources(tx, |src| src.plugin_id != plugin_id)?;
    Ok(())
}

fn cleanup_splits_with_prefix(tx: &Transaction<'_>, prefix: &str) -> Result<(), Error> {
    let keys: Vec<String> = list_merge_splits(tx)?
        .into_iter()
        .filter(|k| k.starts_with(prefix))
        .collect();
    for key in keys {
        tx.execute(
            "DELETE FROM video_merge_split WHERE work_ref_key = ?1",
            params![key],
        )?;
    }
    Ok(())
}

fn prune_follow_sources(
    tx: &Transaction<'_>,
    keep: impl Fn(&WorkSourceRef) -> bool,
) -> Result<(), Error> {
    let works = list_followed_works(tx)?;
    for mut fw in works {
        let before = fw.sources.len();
        fw.sources.retain(&keep);
        if fw.sources.len() != before {
            if fw.sources.is_empty() {
                delete_followed_work(tx, &fw.merge_key)?;
            } else {
                upsert_followed_work(tx, &fw)?;
            }
        }
    }
    Ok(())
}

/// 记录某次实例调用成功：刷新延迟并重置连续失败与熔断状态。
pub(crate) fn record_instance_success(
    tx: &Transaction<'_>,
    id: &str,
    latency_ms: u64,
    now: i64,
) -> Result<(), Error> {
    let latency_i64 = i64::try_from(latency_ms).unwrap_or(i64::MAX);
    tx.execute(
        "UPDATE plugin_instance
         SET last_latency_ms = ?2, consecutive_failures = 0, circuit_until_ms = NULL, updated_at = ?3
         WHERE id = ?1",
        params![id, latency_i64, now],
    )?;
    Ok(())
}

/// 记录某次实例调用超时或报错：累加连续失败计数，达到阈值时自动进入熔断冷却。
pub(crate) fn record_instance_failure(
    tx: &Transaction<'_>,
    id: &str,
    now_ms: i64,
    now_secs: i64,
) -> Result<Option<i64>, Error> {
    let Some(cur) = get_instance(tx, id)? else {
        return Ok(None);
    };
    let next_failures = cur.consecutive_failures.saturating_add(1);
    let circuit_until = if next_failures >= CIRCUIT_FAILURE_THRESHOLD {
        Some(now_ms.saturating_add(CIRCUIT_COOLDOWN_MS))
    } else {
        cur.circuit_until_ms
    };
    tx.execute(
        "UPDATE plugin_instance
         SET consecutive_failures = ?2, circuit_until_ms = ?3, updated_at = ?4
         WHERE id = ?1",
        params![id, i64::from(next_failures), circuit_until, now_secs],
    )?;
    Ok(circuit_until)
}

/// 手动重置某实例的熔断冷却与失败计数。
pub(crate) fn reset_instance_circuit(
    tx: &Transaction<'_>,
    id: &str,
    now: i64,
) -> Result<bool, Error> {
    let changed = tx.execute(
        "UPDATE plugin_instance
         SET consecutive_failures = 0, circuit_until_ms = NULL, updated_at = ?2
         WHERE id = ?1",
        params![id, now],
    )?;
    Ok(changed > 0)
}

// ---------------------------------------------------------------------------
// 影视跨源手动拆开记录与预置实例幂等播种记录
// ---------------------------------------------------------------------------

pub(crate) fn seeded_preset_token(
    plugin_id: &str,
    contract: InstanceContractKind,
    preset_id: &str,
) -> String {
    format!("{plugin_id}:{}:{preset_id}", contract.as_str())
}

pub(crate) fn list_seeded_presets(tx: &Transaction<'_>) -> Result<BTreeSet<String>, Error> {
    let mut stmt = tx.prepare("SELECT work_ref_key FROM video_merge_split")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = BTreeSet::new();
    for r in rows {
        let key = r?;
        if let Some(token) = key.strip_prefix(SEEDED_PRESET_KEY_PREFIX) {
            out.insert(token.to_owned());
        }
    }
    Ok(out)
}

pub(crate) fn mark_preset_seeded(
    tx: &Transaction<'_>,
    plugin_id: &str,
    contract: InstanceContractKind,
    preset_id: &str,
    now: i64,
) -> Result<bool, Error> {
    let key = format!(
        "{SEEDED_PRESET_KEY_PREFIX}{}",
        seeded_preset_token(plugin_id, contract, preset_id)
    );
    let changed = tx.execute(
        "INSERT INTO video_merge_split (work_ref_key, created_at)
         VALUES (?1, ?2)
         ON CONFLICT (work_ref_key) DO NOTHING",
        params![key, now],
    )?;
    Ok(changed > 0)
}

fn cleanup_seeded_presets_for_plugin(tx: &Transaction<'_>, plugin_id: &str) -> Result<(), Error> {
    let prefix = format!("{plugin_id}:");
    let tokens: Vec<String> = list_seeded_presets(tx)?
        .into_iter()
        .filter(|t| t.starts_with(&prefix))
        .collect();
    for token in tokens {
        let key = format!("{SEEDED_PRESET_KEY_PREFIX}{token}");
        tx.execute(
            "DELETE FROM video_merge_split WHERE work_ref_key = ?1",
            params![key],
        )?;
    }
    Ok(())
}

fn localized_preset_name(preset: &solen_plugin::InstancePresetSpec, lang_tag: &str) -> String {
    preset
        .name_i18n
        .get(lang_tag)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .unwrap_or_else(|| preset.name.trim())
        .to_owned()
}

fn instance_matches_preset_endpoint(
    inst: &PluginInstance,
    target_fields: &BTreeMap<String, serde_json::Value>,
) -> bool {
    if &inst.fields == target_fields {
        return true;
    }
    let inst_url = inst
        .primary_url()
        .and_then(|u| crate::video::normalize_instance_url(&u));
    let target_url = crate::video::extract_primary_url_from_fields(target_fields)
        .and_then(|u| crate::video::normalize_instance_url(&u));
    inst_url.is_some()
        && inst_url == target_url
        && inst.fields.get("kind") == target_fields.get("kind")
}

/// 幂等自动播种单个插件在指定契约下声明的 `presets`：
/// - 仅对首次出现的新 `preset.id` 插入实例表并记入已播种集合；
/// - 已播种过的预置项绝不重复插入或覆盖用户的停用、改名与删除决定。
pub(crate) fn seed_plugin_presets(
    tx: &Transaction<'_>,
    plugin_id: &str,
    contract: InstanceContractKind,
    spec: &solen_plugin::InstancesSpec,
    lang_tag: &str,
    now: i64,
) -> Result<Vec<PluginInstance>, Error> {
    if spec.presets.is_empty() {
        return Ok(Vec::new());
    }
    let seeded = list_seeded_presets(tx)?;
    let has_unseeded = spec
        .presets
        .iter()
        .any(|p| !seeded.contains(&seeded_preset_token(plugin_id, contract, &p.id)));
    if !has_unseeded {
        return Ok(Vec::new());
    }

    let mut existing: Vec<PluginInstance> = list_instances(tx, Some(contract))?
        .into_iter()
        .filter(|i| i.plugin_id == plugin_id)
        .collect();
    let mut created = Vec::new();

    for preset in &spec.presets {
        let token = seeded_preset_token(plugin_id, contract, &preset.id);
        if seeded.contains(&token) {
            continue;
        }
        mark_preset_seeded(tx, plugin_id, contract, &preset.id, now)?;
        let det_id = crate::video::preset_instance_id(plugin_id, contract, &preset.id);
        let (fields, is_adult) = crate::video::build_preset_instance_fields(spec, preset);
        if existing
            .iter()
            .any(|i| i.id == det_id || instance_matches_preset_endpoint(i, &fields))
        {
            continue;
        }
        let name = localized_preset_name(preset, lang_tag);
        if name.is_empty() {
            continue;
        }
        let inst = insert_instance(
            tx,
            &det_id,
            &NewPluginInstance {
                plugin_id: plugin_id.to_owned(),
                contract,
                name,
                fields,
                enabled: preset.enabled,
                is_adult,
            },
            now,
        )?;
        existing.push(inst.clone());
        created.push(inst);
    }
    Ok(created)
}

/// 显式恢复单个插件在指定契约下声明的全部默认预置实例（补回已删除预置源、恢复默认配置并保留用户自建自定义源）。
pub(crate) fn restore_plugin_presets(
    tx: &Transaction<'_>,
    plugin_id: &str,
    contract: InstanceContractKind,
    spec: &solen_plugin::InstancesSpec,
    lang_tag: &str,
    now: i64,
) -> Result<Vec<PluginInstance>, Error> {
    if spec.presets.is_empty() {
        return Ok(Vec::new());
    }
    let mut existing: Vec<PluginInstance> = list_instances(tx, Some(contract))?
        .into_iter()
        .filter(|i| i.plugin_id == plugin_id)
        .collect();
    let mut restored = Vec::new();

    for preset in &spec.presets {
        mark_preset_seeded(tx, plugin_id, contract, &preset.id, now)?;
        let det_id = crate::video::preset_instance_id(plugin_id, contract, &preset.id);
        let name = localized_preset_name(preset, lang_tag);
        if name.is_empty() {
            continue;
        }
        let (fields, is_adult) = crate::video::build_preset_instance_fields(spec, preset);
        if get_instance(tx, &det_id)?.is_some() {
            let _ = update_instance(
                tx,
                &UpdatePluginInstance {
                    id: det_id.clone(),
                    name: Some(name),
                    fields: Some(fields),
                    enabled: Some(preset.enabled),
                    is_adult: Some(is_adult),
                },
                now,
            )?;
            let _ = reset_instance_circuit(tx, &det_id, now)?;
            if let Some(reloaded) = get_instance(tx, &det_id)? {
                restored.push(reloaded);
            }
        } else if let Some(dup_id) = existing
            .iter()
            .find(|i| instance_matches_preset_endpoint(i, &fields))
            .map(|i| i.id.clone())
        {
            let _ = update_instance(
                tx,
                &UpdatePluginInstance {
                    id: dup_id.clone(),
                    name: None,
                    fields: None,
                    enabled: Some(preset.enabled),
                    is_adult: Some(is_adult),
                },
                now,
            )?;
            let _ = reset_instance_circuit(tx, &dup_id, now)?;
            if let Some(reloaded) = get_instance(tx, &dup_id)? {
                restored.push(reloaded);
            }
        } else {
            let inst = insert_instance(
                tx,
                &det_id,
                &NewPluginInstance {
                    plugin_id: plugin_id.to_owned(),
                    contract,
                    name,
                    fields,
                    enabled: preset.enabled,
                    is_adult,
                },
                now,
            )?;
            existing.push(inst.clone());
            restored.push(inst);
        }
    }
    Ok(restored)
}

pub(crate) fn list_merge_splits(tx: &Transaction<'_>) -> Result<BTreeSet<String>, Error> {
    let mut stmt = tx.prepare("SELECT work_ref_key FROM video_merge_split")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = BTreeSet::new();
    for r in rows {
        let key = r?;
        if !key.starts_with(SEEDED_PRESET_KEY_PREFIX) {
            out.insert(key);
        }
    }
    Ok(out)
}

pub(crate) fn add_merge_split(
    tx: &Transaction<'_>,
    work_ref_key: &str,
    now: i64,
) -> Result<(), Error> {
    if work_ref_key.trim().is_empty() || work_ref_key.starts_with(SEEDED_PRESET_KEY_PREFIX) {
        return Err(Error::InvalidInput("拆分作品键不合法".to_owned()));
    }
    tx.execute(
        "INSERT INTO video_merge_split (work_ref_key, created_at)
         VALUES (?1, ?2)
         ON CONFLICT (work_ref_key) DO NOTHING",
        params![work_ref_key, now],
    )?;
    Ok(())
}

pub(crate) fn remove_merge_split(tx: &Transaction<'_>, work_ref_key: &str) -> Result<bool, Error> {
    let changed = tx.execute(
        "DELETE FROM video_merge_split WHERE work_ref_key = ?1",
        params![work_ref_key],
    )?;
    Ok(changed > 0)
}

// ---------------------------------------------------------------------------
// 影视追更持久化
// ---------------------------------------------------------------------------

fn read_followed_row(row: &rusqlite::Row<'_>) -> Result<FollowedWork, Error> {
    let merge_key: String = row.get(0)?;
    let year_i: Option<i64> = row.get(2)?;
    let ids_raw: String = row.get(5)?;
    let sources_raw: String = row.get(6)?;
    let eps_raw: String = row.get(7)?;
    let new_cnt_i: i64 = row.get(8)?;
    let auto_i: i64 = row.get(9)?;
    let identities = serde_json::from_str(&ids_raw)
        .map_err(|err| Error::Corrupt(format!("video_follow {merge_key} identities：{err}")))?;
    let sources: Vec<WorkSourceRef> = serde_json::from_str(&sources_raw)
        .map_err(|err| Error::Corrupt(format!("video_follow {merge_key} sources：{err}")))?;
    let known_episodes: Vec<String> = serde_json::from_str(&eps_raw)
        .map_err(|err| Error::Corrupt(format!("video_follow {merge_key} episodes：{err}")))?;
    Ok(FollowedWork {
        merge_key,
        title: row.get(1)?,
        year: year_i.and_then(|y| u32::try_from(y).ok()),
        kind: row.get(3)?,
        poster: row.get(4)?,
        identities,
        sources,
        known_episodes,
        new_episodes_count: u32::try_from(new_cnt_i).unwrap_or(0),
        auto_enqueue: auto_i != 0,
        last_checked_at: row.get(10)?,
        created_at: row.get(11)?,
    })
}

pub(crate) fn list_followed_works(tx: &Transaction<'_>) -> Result<Vec<FollowedWork>, Error> {
    let mut stmt = tx.prepare(
        "SELECT merge_key, title, year, kind, poster, identities_json, sources_json,
                known_episodes_json, new_episodes_count, auto_enqueue, last_checked_at, created_at
         FROM video_follow
         ORDER BY new_episodes_count DESC, created_at DESC",
    )?;
    let rows = stmt.query_map([], |row| Ok(read_followed_row(row)))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r??);
    }
    Ok(out)
}

pub(crate) fn list_followed_keys(tx: &Transaction<'_>) -> Result<BTreeSet<String>, Error> {
    let mut stmt = tx.prepare("SELECT merge_key FROM video_follow")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = BTreeSet::new();
    for r in rows {
        out.insert(r?);
    }
    Ok(out)
}

pub(crate) fn upsert_followed_work(tx: &Transaction<'_>, work: &FollowedWork) -> Result<(), Error> {
    let ids_json = serde_json::to_string(&work.identities)
        .map_err(|err| Error::InvalidInput(format!("追更标识序列化失败：{err}")))?;
    let sources_json = serde_json::to_string(&work.sources)
        .map_err(|err| Error::InvalidInput(format!("追更来源序列化失败：{err}")))?;
    let eps_json = serde_json::to_string(&work.known_episodes)
        .map_err(|err| Error::InvalidInput(format!("追更分集序列化失败：{err}")))?;
    tx.execute(
        "INSERT INTO video_follow (
            merge_key, title, year, kind, poster, identities_json, sources_json,
            known_episodes_json, new_episodes_count, auto_enqueue, last_checked_at, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (merge_key) DO UPDATE SET
            title = excluded.title,
            year = excluded.year,
            kind = excluded.kind,
            poster = excluded.poster,
            identities_json = excluded.identities_json,
            sources_json = excluded.sources_json,
            known_episodes_json = excluded.known_episodes_json,
            new_episodes_count = excluded.new_episodes_count,
            auto_enqueue = excluded.auto_enqueue,
            last_checked_at = excluded.last_checked_at",
        params![
            work.merge_key,
            work.title,
            work.year.map(i64::from),
            work.kind,
            work.poster,
            ids_json,
            sources_json,
            eps_json,
            i64::from(work.new_episodes_count),
            i64::from(work.auto_enqueue),
            work.last_checked_at,
            work.created_at,
        ],
    )?;
    Ok(())
}

pub(crate) fn delete_followed_work(tx: &Transaction<'_>, merge_key: &str) -> Result<bool, Error> {
    let changed = tx.execute(
        "DELETE FROM video_follow WHERE merge_key = ?1",
        params![merge_key],
    )?;
    Ok(changed > 0)
}

// ---------------------------------------------------------------------------
// 搜索历史（可开关、单条删除、一键清空）
// ---------------------------------------------------------------------------

pub(crate) fn search_history_enabled(tx: &Transaction<'_>) -> Result<bool, Error> {
    let val: Option<i64> = tx
        .query_row(
            "SELECT enabled FROM search_history_config WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val.unwrap_or(1) != 0)
}

pub(crate) fn set_search_history_enabled(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO search_history_config (singleton, enabled) VALUES (1, ?1)
         ON CONFLICT (singleton) DO UPDATE SET enabled = excluded.enabled",
        params![i64::from(enabled)],
    )?;
    Ok(())
}

pub(crate) fn list_search_history(
    tx: &Transaction<'_>,
    limit: usize,
) -> Result<Vec<SearchHistoryItem>, Error> {
    let lim = i64::try_from(limit.clamp(1, 100)).unwrap_or(20);
    let mut stmt = tx.prepare(
        "SELECT id, query, scope, created_at
         FROM search_history
         ORDER BY created_at DESC, id DESC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![lim], |row| {
        Ok(SearchHistoryItem {
            id: row.get(0)?,
            query: row.get(1)?,
            scope: row.get(2)?,
            created_at: row.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(crate) fn record_search_history(
    tx: &Transaction<'_>,
    query: &str,
    scope: &str,
    now: i64,
) -> Result<Option<SearchHistoryItem>, Error> {
    if !search_history_enabled(tx)? {
        return Ok(None);
    }
    let q = query.trim();
    let sc = scope.trim();
    if q.is_empty() || sc.is_empty() || q.len() > 256 || q.chars().any(char::is_control) {
        return Ok(None);
    }
    tx.execute(
        "INSERT INTO search_history (query, scope, created_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (query, scope) DO UPDATE SET created_at = excluded.created_at",
        params![q, sc, now],
    )?;
    // 裁剪超出上限的旧记录
    tx.execute(
        "DELETE FROM search_history
         WHERE id NOT IN (
             SELECT id FROM search_history ORDER BY created_at DESC, id DESC LIMIT ?1
         )",
        params![MAX_SEARCH_HISTORY_ITEMS],
    )?;
    let item = tx.query_row(
        "SELECT id, query, scope, created_at FROM search_history WHERE query = ?1 AND scope = ?2",
        params![q, sc],
        |row| {
            Ok(SearchHistoryItem {
                id: row.get(0)?,
                query: row.get(1)?,
                scope: row.get(2)?,
                created_at: row.get(3)?,
            })
        },
    )?;
    Ok(Some(item))
}

pub(crate) fn delete_search_history_item(tx: &Transaction<'_>, id: i64) -> Result<bool, Error> {
    let changed = tx.execute("DELETE FROM search_history WHERE id = ?1", params![id])?;
    Ok(changed > 0)
}

pub(crate) fn clear_search_history(tx: &Transaction<'_>) -> Result<usize, Error> {
    let deleted = tx.execute("DELETE FROM search_history", [])?;
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// 按来源 / 实例 / 账号严格隔离的收藏（绝不触发下载）
// ---------------------------------------------------------------------------

pub(crate) fn list_isolated_favorites(
    tx: &Transaction<'_>,
    contract: Option<&str>,
    plugin_id: Option<&str>,
    instance_id: Option<&str>,
    account_id: Option<&str>,
) -> Result<Vec<IsolatedFavorite>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, contract, plugin_id, instance_id, account_id, item_key,
                title, subtitle, payload_json, created_at
         FROM isolated_favorite
         WHERE (?1 IS NULL OR contract = ?1)
           AND (?2 IS NULL OR plugin_id = ?2)
           AND (?3 IS NULL OR instance_id = ?3)
           AND (?4 IS NULL OR account_id = ?4)
         ORDER BY created_at DESC, id DESC",
    )?;
    let rows = stmt.query_map(
        params![contract, plugin_id, instance_id, account_id],
        |row| {
            Ok(IsolatedFavorite {
                id: row.get(0)?,
                contract: row.get(1)?,
                plugin_id: row.get(2)?,
                instance_id: row.get(3)?,
                account_id: row.get(4)?,
                item_key: row.get(5)?,
                title: row.get(6)?,
                subtitle: row.get(7)?,
                payload_json: row.get(8)?,
                created_at: row.get(9)?,
            })
        },
    )?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 切换隔离收藏状态：已存在同作用域收藏则删除并返回 `Ok(None)`，否则写入并返回 `Ok(Some(favorite))`。
pub(crate) fn toggle_isolated_favorite(
    tx: &Transaction<'_>,
    input: &NewIsolatedFavorite,
    now: i64,
) -> Result<Option<IsolatedFavorite>, Error> {
    if !matches!(
        input.contract.as_str(),
        "video" | "torrent" | "storage" | "generic"
    ) {
        return Err(Error::InvalidInput(format!(
            "不支持的收藏契约类型：{}",
            input.contract
        )));
    }
    if input.plugin_id.trim().is_empty()
        || input.item_key.trim().is_empty()
        || input.title.trim().is_empty()
    {
        return Err(Error::InvalidInput(
            "收藏的插件编号、条目标识与标题均不能为空".to_owned(),
        ));
    }
    let existing_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM isolated_favorite
             WHERE contract = ?1
               AND plugin_id = ?2
               AND coalesce(instance_id, '') = coalesce(?3, '')
               AND coalesce(account_id, '') = coalesce(?4, '')
               AND item_key = ?5",
            params![
                input.contract,
                input.plugin_id,
                input.instance_id,
                input.account_id,
                input.item_key,
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = existing_id {
        tx.execute("DELETE FROM isolated_favorite WHERE id = ?1", params![id])?;
        return Ok(None);
    }
    let payload = if input.payload_json.trim().is_empty() {
        "{}"
    } else {
        input.payload_json.trim()
    };
    tx.execute(
        "INSERT INTO isolated_favorite (
            contract, plugin_id, instance_id, account_id, item_key,
            title, subtitle, payload_json, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            input.contract,
            input.plugin_id,
            input.instance_id,
            input.account_id,
            input.item_key,
            input.title.trim(),
            input
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            payload,
            now,
        ],
    )?;
    let id = tx.last_insert_rowid();
    let row = tx.query_row(
        "SELECT id, contract, plugin_id, instance_id, account_id, item_key,
                title, subtitle, payload_json, created_at
         FROM isolated_favorite
         WHERE id = ?1",
        params![id],
        |r| {
            Ok(IsolatedFavorite {
                id: r.get(0)?,
                contract: r.get(1)?,
                plugin_id: r.get(2)?,
                instance_id: r.get(3)?,
                account_id: r.get(4)?,
                item_key: r.get(5)?,
                title: r.get(6)?,
                subtitle: r.get(7)?,
                payload_json: r.get(8)?,
                created_at: r.get(9)?,
            })
        },
    )?;
    Ok(Some(row))
}

pub(crate) fn delete_isolated_favorite(tx: &Transaction<'_>, id: i64) -> Result<bool, Error> {
    let changed = tx.execute("DELETE FROM isolated_favorite WHERE id = ?1", params![id])?;
    Ok(changed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use solen_plugin::VideoIdentities;

    fn temp_store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("tasks.sqlite")).unwrap();
        (store, dir)
    }

    fn seed_plugin(tx: &Transaction<'_>, id: &str) {
        tx.execute(
            "INSERT INTO plugin (id, state, source, path, version, slot, enabled, installed_at)
             VALUES (?1, 'installed', 'local', '/tmp/vod', '1.0.0', 's1', 1, 100)",
            params![id],
        )
        .unwrap();
    }

    #[test]
    fn instance_crud_circuit_breaker_and_cascade_work() {
        let (mut store, _dir) = temp_store();
        let tx = store.transaction().unwrap();
        seed_plugin(&tx, "vod-plug");

        let inst = insert_instance(
            &tx,
            "inst-1",
            &NewPluginInstance {
                plugin_id: "vod-plug".to_owned(),
                contract: InstanceContractKind::Video,
                name: "家庭媒体库".to_owned(),
                fields: BTreeMap::from([(
                    "api".to_owned(),
                    serde_json::json!("https://a.example"),
                )]),
                enabled: true,
                is_adult: false,
            },
            1000,
        )
        .unwrap();
        assert_eq!(inst.name, "家庭媒体库");
        assert!(inst.enabled);

        // 连续失败达到 CIRCUIT_FAILURE_THRESHOLD 次才触发熔断冷却
        for attempt in 1..CIRCUIT_FAILURE_THRESHOLD {
            assert!(
                record_instance_failure(&tx, "inst-1", 10_000 + i64::from(attempt), 10)
                    .unwrap()
                    .is_none()
            );
        }
        let until = record_instance_failure(&tx, "inst-1", 11_000, 11).unwrap();
        assert!(until.is_some());
        let reloaded = get_instance(&tx, "inst-1").unwrap().unwrap();
        assert!(reloaded.is_circuit_open(12_000));

        // 分类缓存与影视 UI 偏好持久化及删除级联校验
        upsert_catalog_cache(
            &tx,
            "inst-1",
            &[VideoCategory {
                id: "1".to_owned(),
                label: "电影".to_owned(),
                kind: solen_plugin::VideoCategoryKind::Movie,
                parent_id: None,
                children: Vec::new(),
            }],
            None,
            1234,
        )
        .unwrap();
        assert_eq!(list_catalog_cache(&tx).unwrap().len(), 1);
        set_video_ui_prefs(&tx, Some("inst-1"), true).unwrap();
        let prefs = get_video_ui_prefs(&tx).unwrap();
        assert_eq!(prefs.selected_instance_id.as_deref(), Some("inst-1"));
        assert!(prefs.show_adult);

        // 成功后清零失败与熔断
        record_instance_success(&tx, "inst-1", 42, 12).unwrap();
        let ok_inst = get_instance(&tx, "inst-1").unwrap().unwrap();
        assert_eq!(ok_inst.last_latency_ms, Some(42));
        assert_eq!(ok_inst.consecutive_failures, 0);
        assert!(ok_inst.circuit_until_ms.is_none());

        // 更新并删除
        let updated = update_instance(
            &tx,
            &UpdatePluginInstance {
                id: "inst-1".to_owned(),
                name: Some("专线节点".to_owned()),
                fields: None,
                enabled: Some(false),
                is_adult: Some(true),
            },
            20,
        )
        .unwrap();
        assert_eq!(updated.name, "专线节点");
        assert!(!updated.enabled);
        assert!(updated.is_adult);
        assert!(delete_instance(&tx, "inst-1").unwrap());
        assert!(list_catalog_cache(&tx).unwrap().is_empty());
        assert!(
            get_video_ui_prefs(&tx)
                .unwrap()
                .selected_instance_id
                .is_none()
        );
        tx.commit().unwrap();
    }

    #[test]
    fn follow_search_history_and_isolated_favorites_persist_cleanly() {
        let (mut store, _dir) = temp_store();
        let tx = store.transaction().unwrap();

        // 追更
        let fw = FollowedWork {
            merge_key: "tmdb:284910".to_owned(),
            title: "星际信标".to_owned(),
            year: Some(2026),
            kind: "series".to_owned(),
            poster: None,
            identities: VideoIdentities {
                tmdb: Some("284910".to_owned()),
                douban: None,
                imdb: Some("tt3109482".to_owned()),
            },
            sources: Vec::new(),
            known_episodes: vec!["E01".to_owned()],
            new_episodes_count: 1,
            auto_enqueue: false,
            last_checked_at: Some(500),
            created_at: 400,
        };
        upsert_followed_work(&tx, &fw).unwrap();
        assert_eq!(list_followed_works(&tx).unwrap().len(), 1);
        assert!(mark_followed_work_seen(&tx, "tmdb:284910").unwrap());
        assert_eq!(list_followed_works(&tx).unwrap()[0].new_episodes_count, 0);
        // 再次调用清零因 new_episodes_count 已为 0 返回 false
        assert!(!mark_followed_work_seen(&tx, "tmdb:284910").unwrap());
        assert!(delete_followed_work(&tx, "tmdb:284910").unwrap());

        // 搜索历史开关与清空
        assert!(search_history_enabled(&tx).unwrap());
        let h1 = record_search_history(&tx, "Sintel 4K", "all", 100)
            .unwrap()
            .unwrap();
        assert_eq!(h1.query, "Sintel 4K");
        set_search_history_enabled(&tx, false).unwrap();
        assert!(
            record_search_history(&tx, "关闭时不写入", "all", 101)
                .unwrap()
                .is_none()
        );
        assert_eq!(list_search_history(&tx, 10).unwrap().len(), 1);
        assert_eq!(clear_search_history(&tx).unwrap(), 1);

        // 隔离收藏：同 item_key 不同 instance_id 互相独立，且受 plugin/plugin_instance 外键级联保护
        seed_plugin(&tx, "vod");
        for inst_id in ["i1", "i2"] {
            insert_instance(
                &tx,
                inst_id,
                &NewPluginInstance {
                    plugin_id: "vod".to_owned(),
                    contract: InstanceContractKind::Video,
                    name: format!("节点 {inst_id}"),
                    fields: BTreeMap::from([(
                        "api".to_owned(),
                        serde_json::json!(format!("https://{inst_id}.example.org/api")),
                    )]),
                    enabled: true,
                    is_adult: false,
                },
                150,
            )
            .unwrap();
        }
        let f1 = toggle_isolated_favorite(
            &tx,
            &NewIsolatedFavorite {
                contract: "video".to_owned(),
                plugin_id: "vod".to_owned(),
                instance_id: Some("i1".to_owned()),
                account_id: None,
                item_key: "w1".to_owned(),
                title: "星际信标".to_owned(),
                subtitle: None,
                payload_json: "{}".to_owned(),
            },
            200,
        )
        .unwrap();
        let f2 = toggle_isolated_favorite(
            &tx,
            &NewIsolatedFavorite {
                contract: "video".to_owned(),
                plugin_id: "vod".to_owned(),
                instance_id: Some("i2".to_owned()),
                account_id: None,
                item_key: "w1".to_owned(),
                title: "星际信标".to_owned(),
                subtitle: None,
                payload_json: "{}".to_owned(),
            },
            201,
        )
        .unwrap();
        assert!(f1.is_some() && f2.is_some());
        assert_eq!(
            list_isolated_favorites(&tx, Some("video"), Some("vod"), Some("i1"), None)
                .unwrap()
                .len(),
            1
        );
        // 再次 toggle 同作用域即取消收藏
        assert!(
            toggle_isolated_favorite(
                &tx,
                &NewIsolatedFavorite {
                    contract: "video".to_owned(),
                    plugin_id: "vod".to_owned(),
                    instance_id: Some("i1".to_owned()),
                    account_id: None,
                    item_key: "w1".to_owned(),
                    title: "星际信标".to_owned(),
                    subtitle: None,
                    payload_json: "{}".to_owned(),
                },
                202,
            )
            .unwrap()
            .is_none()
        );

        // 删除实例时级联清理 isolated_favorite、video_merge_split 与裁剪 video_follow
        add_merge_split(&tx, "vod::i2::w1", 210).unwrap();
        upsert_followed_work(
            &tx,
            &FollowedWork {
                merge_key: "tmdb:999".to_owned(),
                title: "级联清理验证".to_owned(),
                year: Some(2026),
                kind: "movie".to_owned(),
                poster: None,
                identities: VideoIdentities::default(),
                sources: vec![WorkSourceRef {
                    plugin_id: "vod".to_owned(),
                    instance_id: "i2".to_owned(),
                    instance_name: "节点 i2".to_owned(),
                    work_id: "w1".to_owned(),
                    latency_ms: Some(12),
                    circuit_open: false,
                }],
                known_episodes: vec!["正片".to_owned()],
                new_episodes_count: 0,
                auto_enqueue: false,
                last_checked_at: Some(210),
                created_at: 210,
            },
        )
        .unwrap();
        assert!(delete_instance(&tx, "i2").unwrap());
        assert!(
            list_isolated_favorites(&tx, Some("video"), Some("vod"), Some("i2"), None)
                .unwrap()
                .is_empty(),
            "删除实例应由外键级联清理该实例收藏"
        );
        assert!(
            !list_merge_splits(&tx).unwrap().contains("vod::i2::w1"),
            "删除实例应清理对应的拆开合并记忆"
        );
        assert!(
            list_followed_works(&tx).unwrap().is_empty(),
            "追更作品的全部来源被删除后应清理空追更记录"
        );

        // 预置实例播种记录与拆开合并记忆严格隔离，删除实例仍保留已播种标记，卸载插件才清理
        assert!(
            mark_preset_seeded(&tx, "mag-hub", InstanceContractKind::Torrent, "knaben", 300)
                .unwrap()
        );
        assert!(
            !mark_preset_seeded(&tx, "mag-hub", InstanceContractKind::Torrent, "knaben", 301)
                .unwrap()
        );
        add_merge_split(&tx, "vod::i1::w9", 302).unwrap();
        assert_eq!(
            list_merge_splits(&tx).unwrap(),
            BTreeSet::from(["vod::i1::w9".to_owned()])
        );
        assert!(
            list_seeded_presets(&tx)
                .unwrap()
                .contains("mag-hub:torrent:knaben")
        );
        cleanup_plugin_video_data(&tx, "mag-hub").unwrap();
        assert!(list_seeded_presets(&tx).unwrap().is_empty());
        assert!(list_merge_splits(&tx).unwrap().contains("vod::i1::w9"));
        tx.commit().unwrap();
    }

    #[test]
    fn preset_seeding_is_idempotent_respects_user_deletion_and_supports_restore() {
        let (mut store, _dir) = temp_store();
        let tx = store.transaction().unwrap();
        seed_plugin(&tx, "magnet-hub");

        let spec: solen_plugin::InstancesSpec = serde_json::from_value(serde_json::json!({
            "fields": [
                { "key": "kind", "type": "text", "label": "Kind" },
                { "key": "api", "type": "text", "label": "API", "required": true },
                { "key": "adult", "type": "bool", "label": "18+" }
            ],
            "presets": [
                {
                    "id": "knaben",
                    "name": "Knaben 综合聚合",
                    "name_i18n": {
                        "zh-Hans": "Knaben 综合聚合",
                        "zh-Hant": "Knaben 綜合聚合",
                        "en": "Knaben"
                    },
                    "enabled": true,
                    "fields": {
                        "kind": "knaben",
                        "api": "https://api.knaben.org/v1"
                    }
                },
                {
                    "id": "sukebei",
                    "name": "Sukebei",
                    "enabled": false,
                    "fields": {
                        "kind": "nyaa",
                        "api": "https://sukebei.nyaa.si",
                        "adult": true
                    }
                }
            ]
        }))
        .unwrap();

        // 1. 首次自动播种：按语言本地化名称，推导 adult 标记与默认启停
        let created = seed_plugin_presets(
            &tx,
            "magnet-hub",
            InstanceContractKind::Torrent,
            &spec,
            "en",
            1000,
        )
        .unwrap();
        assert_eq!(created.len(), 2);
        assert_eq!(created[0].id, "preset:magnet-hub:torrent:knaben");
        assert_eq!(created[0].name, "Knaben");
        assert!(created[0].enabled);
        assert!(!created[0].is_adult);
        assert_eq!(created[1].id, "preset:magnet-hub:torrent:sukebei");
        assert!(!created[1].enabled);
        assert!(created[1].is_adult);

        // 2. 用户改名一个预置源、删除另一个预置源，并手建一个自定义源
        update_instance(
            &tx,
            &UpdatePluginInstance {
                id: "preset:magnet-hub:torrent:knaben".to_owned(),
                name: Some("我的 Knaben".to_owned()),
                fields: None,
                enabled: Some(false),
                is_adult: None,
            },
            1010,
        )
        .unwrap();
        assert!(delete_instance(&tx, "preset:magnet-hub:torrent:sukebei").unwrap());
        insert_instance(
            &tx,
            "custom-1",
            &NewPluginInstance {
                plugin_id: "magnet-hub".to_owned(),
                contract: InstanceContractKind::Torrent,
                name: "自建 Jackett".to_owned(),
                fields: BTreeMap::from([(
                    "api".to_owned(),
                    serde_json::json!("http://127.0.0.1:9117"),
                )]),
                enabled: true,
                is_adult: false,
            },
            1020,
        )
        .unwrap();

        // 3. 再次自动播种：幂等跳过，绝不覆盖用户改名/停用，也绝不复活已删除的预置源
        let reseeded = seed_plugin_presets(
            &tx,
            "magnet-hub",
            InstanceContractKind::Torrent,
            &spec,
            "zh-Hans",
            1030,
        )
        .unwrap();
        assert!(reseeded.is_empty());
        let after_reseed = list_instances(&tx, Some(InstanceContractKind::Torrent)).unwrap();
        assert_eq!(after_reseed.len(), 2); // knaben + custom-1
        let knaben_cur = get_instance(&tx, "preset:magnet-hub:torrent:knaben")
            .unwrap()
            .unwrap();
        assert_eq!(knaben_cur.name, "我的 Knaben");
        assert!(!knaben_cur.enabled);
        assert!(
            get_instance(&tx, "preset:magnet-hub:torrent:sukebei")
                .unwrap()
                .is_none()
        );

        // 4. 用户点击「恢复默认源」：补回已删预置源并恢复默认配置，同时保留用户自建的 custom-1
        let restored = restore_plugin_presets(
            &tx,
            "magnet-hub",
            InstanceContractKind::Torrent,
            &spec,
            "zh-Hans",
            1040,
        )
        .unwrap();
        assert_eq!(restored.len(), 2);
        let all = list_instances(&tx, Some(InstanceContractKind::Torrent)).unwrap();
        assert_eq!(all.len(), 3); // knaben + custom-1 + sukebei
        let knaben_restored = get_instance(&tx, "preset:magnet-hub:torrent:knaben")
            .unwrap()
            .unwrap();
        assert_eq!(knaben_restored.name, "Knaben 综合聚合");
        assert!(knaben_restored.enabled);
        assert!(
            get_instance(&tx, "preset:magnet-hub:torrent:sukebei")
                .unwrap()
                .is_some()
        );
        assert!(get_instance(&tx, "custom-1").unwrap().is_some());
        tx.commit().unwrap();
    }
}
