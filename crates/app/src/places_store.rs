//! 位置功能区持久化（第 38 版迁移）：`pinned_place`（常用）与 `recent_place`（最近打开，7 天自动清理）。
//!
//! 所有读写函数均接受调用方已开启的事务，事务边界属于服务层。

use rusqlite::{OptionalExtension as _, Transaction, params};

use crate::Error;
use crate::places::{
    NewPinnedPlace, NewRecentPlace, PinnedPlace, PlaceIconKind, PlaceTargetKind, RecentPlace,
};

/// 「最近打开」条目的自动过期时长（7 天）。
pub const RECENT_PLACE_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// 第 38 版迁移：新增位置左栏持久化表 `pinned_place`（常用）与 `recent_place`（最近打开）。
pub(crate) fn migrate_v38(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE pinned_place (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            plugin_id TEXT NOT NULL REFERENCES plugin (id) ON DELETE CASCADE,
            account_id TEXT CHECK (account_id IS NULL OR (account_id != '' AND length(account_id) <= 128)),
            target_kind TEXT NOT NULL CHECK (target_kind IN ('storage', 'generic')),
            root TEXT,
            path_or_target TEXT NOT NULL,
            title TEXT NOT NULL CHECK (title != ''),
            subtitle TEXT,
            icon_kind TEXT NOT NULL DEFAULT 'folder' CHECK (icon_kind IN ('folder', 'chat', 'group', 'topic', 'list', 'repo', 'generic')),
            sort_order INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            CHECK ((target_kind = 'storage' AND root IS NOT NULL AND root != '') OR (target_kind = 'generic' AND root IS NULL)),
            FOREIGN KEY (plugin_id, account_id) REFERENCES plugin_account (plugin, account_id) ON DELETE CASCADE
        ) STRICT;

        CREATE UNIQUE INDEX idx_pinned_place_unique
            ON pinned_place (plugin_id, coalesce(account_id, ''), target_kind, coalesce(root, ''), path_or_target);
        CREATE INDEX idx_pinned_place_order
            ON pinned_place (sort_order, id);

        CREATE TABLE recent_place (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            plugin_id TEXT NOT NULL REFERENCES plugin (id) ON DELETE CASCADE,
            target_kind TEXT NOT NULL CHECK (target_kind IN ('storage', 'generic')),
            root TEXT,
            path_or_target TEXT NOT NULL,
            title TEXT NOT NULL CHECK (title != ''),
            subtitle TEXT,
            icon_kind TEXT NOT NULL DEFAULT 'folder' CHECK (icon_kind IN ('folder', 'chat', 'group', 'topic', 'list', 'repo', 'generic')),
            opened_at INTEGER NOT NULL,
            CHECK ((target_kind = 'storage' AND root IS NOT NULL AND root != '') OR (target_kind = 'generic' AND root IS NULL))
        ) STRICT;

        CREATE UNIQUE INDEX idx_recent_place_unique
            ON recent_place (plugin_id, target_kind, coalesce(root, ''), path_or_target);
        CREATE INDEX idx_recent_place_opened
            ON recent_place (opened_at DESC, id DESC);",
    )?;
    Ok(())
}

fn validate_target_fields(
    plugin_id: &str,
    target_kind: PlaceTargetKind,
    root: Option<&str>,
    path_or_target: &str,
    title: &str,
) -> Result<(), Error> {
    if plugin_id.trim().is_empty() {
        return Err(Error::InvalidInput("插件编号不能为空".to_owned()));
    }
    if title.trim().is_empty() || title.chars().any(char::is_control) {
        return Err(Error::InvalidInput(
            "位置标题不能为空或包含控制字符".to_owned(),
        ));
    }
    if path_or_target.chars().any(char::is_control) {
        return Err(Error::InvalidInput("位置路径不能包含控制字符".to_owned()));
    }
    match target_kind {
        PlaceTargetKind::Storage => {
            if root.is_none_or(|r| r.trim().is_empty() || r.chars().any(char::is_control)) {
                return Err(Error::InvalidInput(
                    "storage 位置必须提供非空 root".to_owned(),
                ));
            }
        }
        PlaceTargetKind::Generic => {
            if root.is_some() {
                return Err(Error::InvalidInput("generic 位置不得携带 root".to_owned()));
            }
            if path_or_target.trim().is_empty() {
                return Err(Error::InvalidInput(
                    "generic 位置必须提供非空 target".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn read_pinned_row(row: &rusqlite::Row<'_>) -> Result<PinnedPlace, Error> {
    let id: i64 = row.get(0)?;
    let kind_raw: String = row.get(3)?;
    let icon_raw: String = row.get(8)?;
    let target_kind = PlaceTargetKind::parse(&kind_raw)
        .ok_or_else(|| Error::Corrupt(format!("pinned_place {id} 的 target_kind：{kind_raw}")))?;
    let icon_kind = PlaceIconKind::parse(&icon_raw)
        .ok_or_else(|| Error::Corrupt(format!("pinned_place {id} 的 icon_kind：{icon_raw}")))?;
    Ok(PinnedPlace {
        id,
        plugin_id: row.get(1)?,
        account_id: row.get(2)?,
        target_kind,
        root: row.get(4)?,
        path_or_target: row.get(5)?,
        title: row.get(6)?,
        subtitle: row.get(7)?,
        icon_kind,
        sort_order: row.get(9)?,
        created_at: row.get(10)?,
    })
}

fn read_recent_row(row: &rusqlite::Row<'_>) -> Result<RecentPlace, Error> {
    let id: i64 = row.get(0)?;
    let kind_raw: String = row.get(2)?;
    let icon_raw: String = row.get(7)?;
    let target_kind = PlaceTargetKind::parse(&kind_raw)
        .ok_or_else(|| Error::Corrupt(format!("recent_place {id} 的 target_kind：{kind_raw}")))?;
    let icon_kind = PlaceIconKind::parse(&icon_raw)
        .ok_or_else(|| Error::Corrupt(format!("recent_place {id} 的 icon_kind：{icon_raw}")))?;
    Ok(RecentPlace {
        id,
        plugin_id: row.get(1)?,
        target_kind,
        root: row.get(3)?,
        path_or_target: row.get(4)?,
        title: row.get(5)?,
        subtitle: row.get(6)?,
        icon_kind,
        opened_at: row.get(8)?,
    })
}

/// 列出全部「常用」固定位置（按 `sort_order, id` 升序）。
pub(crate) fn list_pinned_places(tx: &Transaction<'_>) -> Result<Vec<PinnedPlace>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id, plugin_id, account_id, target_kind, root, path_or_target, title, subtitle,
                icon_kind, sort_order, created_at
         FROM pinned_place
         ORDER BY sort_order ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| Ok(read_pinned_row(row)))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item??);
    }
    Ok(out)
}

/// 新增或刷新一条「常用」固定位置（同一插件 + 账户 + 目标重复固定时更新展示标题并保持原有排序）。
pub(crate) fn upsert_pinned_place(
    tx: &Transaction<'_>,
    input: &NewPinnedPlace,
    now: i64,
) -> Result<PinnedPlace, Error> {
    validate_target_fields(
        &input.plugin_id,
        input.target_kind,
        input.root.as_deref(),
        &input.path_or_target,
        &input.title,
    )?;
    if let Some(acc) = &input.account_id {
        solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
    }
    let next_order: i64 = tx.query_row(
        "SELECT coalesce(max(sort_order) + 1, 0) FROM pinned_place",
        [],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO pinned_place (
            plugin_id, account_id, target_kind, root, path_or_target, title, subtitle,
            icon_kind, sort_order, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (plugin_id, coalesce(account_id, ''), target_kind, coalesce(root, ''), path_or_target)
         DO UPDATE SET
            title = excluded.title,
            subtitle = excluded.subtitle,
            icon_kind = excluded.icon_kind",
        params![
            input.plugin_id,
            input.account_id,
            input.target_kind.code(),
            input.root,
            input.path_or_target,
            input.title.trim(),
            input.subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            input.icon_kind.code(),
            next_order,
            now,
        ],
    )?;
    tx.query_row(
        "SELECT id, plugin_id, account_id, target_kind, root, path_or_target, title, subtitle,
                icon_kind, sort_order, created_at
         FROM pinned_place
         WHERE plugin_id = ?1
           AND coalesce(account_id, '') = coalesce(?2, '')
           AND target_kind = ?3
           AND coalesce(root, '') = coalesce(?4, '')
           AND path_or_target = ?5",
        params![
            input.plugin_id,
            input.account_id,
            input.target_kind.code(),
            input.root,
            input.path_or_target,
        ],
        |row| Ok(read_pinned_row(row)),
    )?
}

/// 删除指定编号的「常用」固定位置；不存在时返回 `Ok(false)`。
pub(crate) fn delete_pinned_place(tx: &Transaction<'_>, id: i64) -> Result<bool, Error> {
    let changed = tx.execute("DELETE FROM pinned_place WHERE id = ?1", params![id])?;
    Ok(changed > 0)
}

/// 清理超过 7 天的「最近打开」记录，返回被清理的条数。
pub(crate) fn prune_expired_recent_places(tx: &Transaction<'_>, now: i64) -> Result<usize, Error> {
    let cutoff = now.saturating_sub(RECENT_PLACE_TTL_SECS);
    let deleted = tx.execute(
        "DELETE FROM recent_place WHERE opened_at < ?1",
        params![cutoff],
    )?;
    Ok(deleted)
}

/// 清理过期项后按最近打开倒序列出全部「最近打开」记录。
pub(crate) fn list_recent_places(
    tx: &Transaction<'_>,
    now: i64,
) -> Result<Vec<RecentPlace>, Error> {
    prune_expired_recent_places(tx, now)?;
    let mut stmt = tx.prepare(
        "SELECT id, plugin_id, target_kind, root, path_or_target, title, subtitle, icon_kind, opened_at
         FROM recent_place
         ORDER BY opened_at DESC, id DESC",
    )?;
    let rows = stmt.query_map([], |row| Ok(read_recent_row(row)))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item??);
    }
    Ok(out)
}

/// 记录一次非账户「最近打开」：自动清理超过 7 天的旧条目，重复打开同目标自动刷新时间戳与标题。
pub(crate) fn record_recent_place(
    tx: &Transaction<'_>,
    input: &NewRecentPlace,
    now: i64,
) -> Result<RecentPlace, Error> {
    validate_target_fields(
        &input.plugin_id,
        input.target_kind,
        input.root.as_deref(),
        &input.path_or_target,
        &input.title,
    )?;
    prune_expired_recent_places(tx, now)?;
    tx.execute(
        "INSERT INTO recent_place (
            plugin_id, target_kind, root, path_or_target, title, subtitle, icon_kind, opened_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (plugin_id, target_kind, coalesce(root, ''), path_or_target)
         DO UPDATE SET
            title = excluded.title,
            subtitle = excluded.subtitle,
            icon_kind = excluded.icon_kind,
            opened_at = excluded.opened_at",
        params![
            input.plugin_id,
            input.target_kind.code(),
            input.root,
            input.path_or_target,
            input.title.trim(),
            input
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            input.icon_kind.code(),
            now,
        ],
    )?;
    tx.query_row(
        "SELECT id, plugin_id, target_kind, root, path_or_target, title, subtitle, icon_kind, opened_at
         FROM recent_place
         WHERE plugin_id = ?1
           AND target_kind = ?2
           AND coalesce(root, '') = coalesce(?3, '')
           AND path_or_target = ?4",
        params![
            input.plugin_id,
            input.target_kind.code(),
            input.root,
            input.path_or_target,
        ],
        |row| Ok(read_recent_row(row)),
    )?
}

/// 将指定编号的「最近打开」记录一键固定至「常用」。
pub(crate) fn pin_recent_place(
    tx: &Transaction<'_>,
    recent_id: i64,
    now: i64,
) -> Result<PinnedPlace, Error> {
    prune_expired_recent_places(tx, now)?;
    let recent: Option<RecentPlace> = tx
        .query_row(
            "SELECT id, plugin_id, target_kind, root, path_or_target, title, subtitle, icon_kind, opened_at
             FROM recent_place
             WHERE id = ?1",
            params![recent_id],
            |row| Ok(read_recent_row(row)),
        )
        .optional()?
        .transpose()?;
    let Some(recent) = recent else {
        return Err(Error::InvalidInput(format!(
            "最近打开记录 {recent_id} 不存在或已过期"
        )));
    };
    upsert_pinned_place(
        tx,
        &NewPinnedPlace {
            plugin_id: recent.plugin_id,
            account_id: None,
            target_kind: recent.target_kind,
            root: recent.root,
            path_or_target: recent.path_or_target,
            title: recent.title,
            subtitle: recent.subtitle,
            icon_kind: recent.icon_kind,
        },
        now,
    )
}
