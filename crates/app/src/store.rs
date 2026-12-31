//! 任务存储：一个 SQLite 文件。表结构的版本记在 `PRAGMA user_version`，打开时按版本迁移；读写函数接受调用方
//! 开好的事务，事务边界由服务层定。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use hs_m3u8_core::{Proxy, Url};

use crate::browser::{BrowserKind, BrowserSettings};
use crate::category::CategoryRules;
use crate::checksum::{ChecksumMode, Checksums};
use crate::plugins::{PluginAccountInfo, PluginAccountState, PluginSource};
use crate::preference::StoredPreference;
use crate::torrent::{Resume, SessionState};
use crate::web::Container;
use crate::{
    AccountWait, Ask, CloudFile, CloudProvider, CloudSpec, DuplicatePolicy, Error, Expected,
    Failure, FailureKind, FileSpec, Finished, HlsSpec, Kind, OutputSpec, PendingSpec, Seeding,
    Settings, Status, StreamPlayerMode, Task, TaskId, TaskSpec, Theme, TorrentSpec, UpdateMode,
    WebSpec, naming,
};
#[cfg(test)]
use solen_cloud::pikpak::Account;
use solen_plugin::{FormatKey, Permission, Track};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};

/// 一次迁移：在给定的事务里把表结构升一个版本。
type Migration = fn(&Transaction<'_>) -> Result<(), Error>;

/// 各版本的迁移：第 i 项把版本 i 升到 i + 1。已发布的迁移不再改动，新的表结构只追加一项。
const MIGRATIONS: [Migration; 48] = [
    create_task_table,
    rebuild_with_work_dir_and_result,
    create_settings_table,
    rebuild_with_kinds,
    add_theme,
    rebuild_with_ranges,
    rebuild_with_torrents,
    rebuild_with_seeding,
    add_check_updates,
    add_torrent_proxy,
    rebuild_with_cloud,
    rebuild_with_web,
    rebuild_with_pending,
    localize_tasks_and_settings,
    rebuild_with_queue_and_files,
    add_audio_only_and_max_height,
    add_dht_bootstrap_nodes,
    add_browser_extension_support,
    crate::batch_store::migrate_v19,
    rebuild_with_plugin_accounts,
    add_clipboard_monitor,
    add_recording_log,
    add_segment_bytes,
    add_browser_videos,
    add_task_proxy,
    add_video_reselection,
    add_private_headers,
    add_page_tracks,
    add_hls_mkv_subtitles_and_media_summary,
    crate::batch_store::migrate_v30,
    add_system_notifications,
    add_download_schedule_and_task_scheduled_at,
    add_aria2_rpc_settings,
    add_torrent_sequential_and_first_last,
    add_stream_player_mode,
    add_update_mode,
    crate::batch_store::migrate_v37,
    crate::places_store::migrate_v38,
    add_hls_clip,
    add_live_dvr_and_flv_live,
    add_required_track_languages,
    add_web_subtitles,
    crate::transcode_store::migrate_v43,
    crate::postprocess_store::migrate_v44,
    crate::video_store::migrate_v45,
    migrate_v46_cloud_and_mcp,
    crate::video_store::migrate_v47,
    migrate_v48_mcp_grants_and_lan,
];

/// 第 48 版：新增 MCP 局域网下载开关（`mcp_allow_lan`）、私有存储与账号显式授权白名单（`mcp_storage_grants`），
/// 并将 `mcp_idempotency` 升级为仅存归一化 URL 的 SHA-256 摘要且关联 `task(id) ON DELETE CASCADE`。
fn migrate_v48_mcp_grants_and_lan(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN mcp_allow_lan INTEGER NOT NULL DEFAULT 0
             CHECK (mcp_allow_lan IN (0, 1));
         ALTER TABLE settings ADD COLUMN mcp_storage_grants TEXT NOT NULL DEFAULT '[]'
             CHECK (json_valid(mcp_storage_grants) AND json_type(mcp_storage_grants) = 'array');

         DROP TABLE IF EXISTS mcp_idempotency;
         CREATE TABLE mcp_idempotency (
             key TEXT PRIMARY KEY CHECK (length(key) >= 1 AND length(key) <= 128),
             url_sha256 TEXT NOT NULL CHECK (length(url_sha256) = 64 AND url_sha256 NOT GLOB '*[^0-9a-f]*'),
             task_id INTEGER NOT NULL REFERENCES task(id) ON DELETE CASCADE,
             created_at INTEGER NOT NULL
         ) STRICT;",
    )?;
    Ok(())
}

/// 第 46 版：开放通用云离线协议（`provides.cloud`）任务列与多算法文件摘要、以及默认关闭的分权本机 MCP 设置与幂等表。
fn migrate_v46_cloud_and_mcp(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v46 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('pending', 'hls', 'file', 'torrent', 'cloud', 'web')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            source_page TEXT,
            source_browser TEXT CHECK (source_browser IS NULL OR source_browser IN ('chrome', 'edge', 'firefox')),
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            audio_only INTEGER NOT NULL DEFAULT 0 CHECK (audio_only IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_etag_origin TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            cloud_provider TEXT CHECK (cloud_provider IN ('pikpak', 'plugin')),
            cloud_plugin TEXT CHECK (cloud_plugin IS NULL OR (kind = 'cloud' AND cloud_plugin != '')),
            cloud_user TEXT CHECK (cloud_user != ''),
            cloud_job TEXT CHECK (cloud_job != ''),
            cloud_before TEXT CHECK (cloud_before IS NULL OR cloud_job IS NULL),
            cloud_folder TEXT,
            cloud_root TEXT,
            web_extractor TEXT CHECK (web_extractor != ''),
            web_video_id TEXT CHECK (web_video_id != ''),
            web_video TEXT CHECK (web_video != ''),
            web_audio TEXT CHECK (web_audio != ''),
            web_container TEXT CHECK (web_container IN ('mp4', 'matroska', 'original')),
            web_path TEXT,
            web_plugin TEXT CHECK (web_plugin != ''),
            folder TEXT,
            auto_categorize INTEGER NOT NULL DEFAULT 1 CHECK (auto_categorize IN (0, 1)),
            ask TEXT CHECK (ask IN ('quality', 'files', 'stream', 'confirm', 'page-challenge', 'page-login',
                                    'page-play', 'components', 'duplicate', 'account-required')),
            pending_torrent BLOB,
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('preparing', 'waiting', 'running', 'queued', 'paused', 'failed',
                                                   'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'cloud-login', 'cloud-quota', 'cloud-failed', 'cloud-api',
                                    'integrity', 'web-login', 'web-geo', 'web-extract', 'web-gone',
                                    'web-changed', 'web-denied', 'web-blocked', 'web-cookies',
                                    'web-cookies-denied', 'plugin', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            cookie_reason TEXT CHECK (cookie_reason IS NULL OR (failure IS 'web-cookies' AND json_valid(cookie_reason))),
            created_at INTEGER NOT NULL,
            finished_at INTEGER,
            active_ms INTEGER NOT NULL DEFAULT 0 CHECK (active_ms >= 0),
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            queue_pos INTEGER NOT NULL DEFAULT 0,
            speed_limit INTEGER CHECK (speed_limit > 0),
            overwrite INTEGER NOT NULL DEFAULT 0 CHECK (overwrite IN (0, 1)),
            renamed_from TEXT CHECK (renamed_from != ''),
            sha256 TEXT CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
            md5 TEXT CHECK (length(md5) = 32 AND md5 NOT GLOB '*[^0-9a-f]*'),
            expected_checksum TEXT CHECK (expected_checksum != ''),
            batch_id INTEGER,
            plugin_account TEXT CHECK (plugin_account != '' AND length(plugin_account) <= 128),
            account_wait TEXT CHECK (account_wait IS NULL OR (json_valid(account_wait) AND json_type(account_wait) = 'object')),
            web_saved_bytes INTEGER NOT NULL DEFAULT 0 CHECK (web_saved_bytes >= 0),
            recording TEXT CHECK (
                recording IS NULL OR (kind = 'hls' AND live = 1 AND json_valid(recording) AND json_type(recording) = 'object')
            ),
            segment_bytes INTEGER NOT NULL DEFAULT 0 CHECK (
                segment_bytes = 0 OR (segment_bytes = 1 AND kind = 'hls' AND bytes IS NOT NULL)
            ),
            browser_videos TEXT CHECK (
                browser_videos IS NULL OR (kind = 'pending' AND source_browser IS NOT NULL
                AND json_valid(browser_videos) AND json_type(browser_videos) = 'array')
            ),
            proxy TEXT CHECK (
                proxy IS NULL OR proxy IN ('system','direct') OR proxy GLOB 'url:?*'
            ),
            reselect_video INTEGER NOT NULL DEFAULT 0 CHECK (reselect_video IN (0, 1)),
            private_headers INTEGER NOT NULL DEFAULT 0 CHECK (private_headers IN (0, 1)),
            page_tracks TEXT CHECK (
                page_tracks IS NULL OR (kind='web' AND private_headers=0 AND json_valid(page_tracks) AND json_array_length(page_tracks)=2)
            ),
            video_copy INTEGER NOT NULL DEFAULT 0 CHECK (video_copy IN (0,1)),
            hls_container TEXT NOT NULL DEFAULT 'mp4' CHECK (hls_container IN ('mp4', 'matroska')),
            hls_subtitles TEXT NOT NULL DEFAULT 'embed' CHECK (hls_subtitles IN ('embed', 'srt', 'both')),
            media_summary TEXT CHECK (media_summary IS NULL OR (json_valid(media_summary) AND json_type(media_summary) = 'object')),
            scheduled_at INTEGER CHECK (scheduled_at IS NULL OR scheduled_at > 0),
            torrent_sequential INTEGER NOT NULL DEFAULT 0 CHECK (torrent_sequential IN (0, 1)),
            torrent_first_last INTEGER NOT NULL DEFAULT 0 CHECK (torrent_first_last IN (0, 1)),
            hls_clip_start_ms INTEGER CHECK (hls_clip_start_ms IS NULL OR (kind = 'hls' AND live = 0 AND hls_clip_start_ms >= 0)),
            hls_clip_end_ms INTEGER CHECK (hls_clip_end_ms IS NULL OR (hls_clip_start_ms IS NOT NULL AND hls_clip_end_ms > hls_clip_start_ms)),
            failure_detail TEXT CHECK (failure_detail IS NULL OR (json_valid(failure_detail) AND json_type(failure_detail) = 'object')),
            live_options TEXT CHECK (live_options IS NULL OR (kind = 'hls' AND live = 1 AND json_valid(live_options) AND json_type(live_options) = 'object')),
            flv_live INTEGER NOT NULL DEFAULT 0 CHECK (flv_live IN (0, 1) AND (flv_live = 0 OR (kind = 'hls' AND live = 1))),
            flv_segments TEXT CHECK (flv_segments IS NULL OR (flv_live = 1 AND json_valid(flv_segments) AND json_type(flv_segments) = 'array')),
            web_subtitles TEXT CHECK (web_subtitles IS NULL OR (kind = 'web' AND json_valid(web_subtitles) AND json_type(web_subtitles) = 'array')),
            web_subtitle_delivery TEXT CHECK (web_subtitle_delivery IS NULL OR (kind = 'web' AND web_subtitle_delivery IN ('embed', 'srt', 'both'))),
            CHECK (status != 'preparing' OR kind = 'pending'),
            CHECK (status != 'waiting' OR kind = 'pending' OR (kind = 'web' AND ask = 'account-required')),
            CHECK (status NOT IN ('running', 'queued', 'done') OR kind != 'pending'),
            CHECK ((status = 'waiting') = (ask IS NOT NULL)),
            CHECK ((ask IS 'account-required') = (account_wait IS NOT NULL)),
            CHECK (kind IN ('pending', 'web', 'cloud') OR plugin_account IS NULL),
            CHECK (kind = 'web' OR web_saved_bytes = 0),
            CHECK ((kind = 'pending') = (folder IS NOT NULL)),
            CHECK (kind != 'pending' OR work_dir IS NULL),
            CHECK (pending_torrent IS NULL OR (kind = 'pending' AND torrent_info_hash IS NOT NULL)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_etag_origin IS NULL AND file_last_modified IS NULL
                                     AND file_content_type IS NULL AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_root IS NOT NULL AND torrent_resume IS NOT NULL
                                         AND torrent_trusted IS NOT NULL AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_root IS NULL AND torrent_resume IS NULL AND torrent_trusted IS NULL
                                        AND torrent_seeding IS NULL)),
            CHECK (kind != 'torrent' OR torrent_info_hash IS NOT NULL),
            CHECK (kind IN ('torrent', 'pending') OR torrent_info_hash IS NULL),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]')),
            CHECK ((kind = 'cloud') = (cloud_provider IS NOT NULL AND cloud_user IS NOT NULL
                                       AND cloud_folder IS NOT NULL)),
            CHECK (kind = 'cloud' OR (cloud_provider IS NULL AND cloud_plugin IS NULL AND cloud_user IS NULL AND cloud_job IS NULL
                                      AND cloud_before IS NULL AND cloud_folder IS NULL AND cloud_root IS NULL)),
            CHECK (kind != 'cloud' OR (headers = '[]' AND (cloud_root IS NULL) = (work_dir IS NULL)
                                       AND (cloud_root IS NULL OR cloud_job IS NOT NULL))),
            CHECK ((kind = 'web') = (web_extractor IS NOT NULL AND web_video_id IS NOT NULL
                                     AND web_container IS NOT NULL AND web_path IS NOT NULL
                                     AND web_plugin IS NOT NULL)),
            CHECK (kind = 'web' OR (web_extractor IS NULL AND web_video_id IS NULL AND web_video IS NULL
                                    AND web_audio IS NULL AND web_container IS NULL AND web_path IS NULL
                                    AND web_plugin IS NULL)),
            CHECK (kind != 'web' OR ((web_video IS NOT NULL OR web_audio IS NOT NULL) AND work_dir IS NOT NULL))
        ) STRICT;
        INSERT INTO task_v46 (
            id, kind, title, url, headers, source_page, source_browser, preference, output_kind, mp4_path, hls_path,
            live, audio_only, file_path, file_length, file_accepts_ranges, file_etag, file_etag_origin,
            file_last_modified, file_content_type, chunk_size, torrent_info_hash, torrent_root,
            torrent_resume, torrent_trusted, torrent_seeding, cloud_provider, cloud_plugin, cloud_user, cloud_job,
            cloud_before, cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
            web_container, web_path, web_plugin, folder, auto_categorize, ask, pending_torrent,
            work_dir, status, error, failure, cookie_reason, created_at, finished_at, active_ms,
            total, duration_ms, bytes, width, height, write_only, queue_pos, speed_limit, overwrite,
            renamed_from, sha256, md5, expected_checksum, batch_id, plugin_account, account_wait,
            web_saved_bytes, recording, segment_bytes, browser_videos, proxy, reselect_video,
            private_headers, page_tracks, video_copy, hls_container, hls_subtitles, media_summary,
            scheduled_at, torrent_sequential, torrent_first_last, hls_clip_start_ms, hls_clip_end_ms,
            failure_detail, live_options, flv_live, flv_segments, web_subtitles, web_subtitle_delivery
        )
        SELECT
            id, kind, title, url, headers, source_page, source_browser, preference, output_kind, mp4_path, hls_path,
            live, audio_only, file_path, file_length, file_accepts_ranges, file_etag, file_etag_origin,
            file_last_modified, file_content_type, chunk_size, torrent_info_hash, torrent_root,
            torrent_resume, torrent_trusted, torrent_seeding, cloud_provider, NULL, cloud_user, cloud_job,
            cloud_before, cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
            web_container, web_path, web_plugin, folder, auto_categorize, ask, pending_torrent,
            work_dir, status, error, failure, cookie_reason, created_at, finished_at, active_ms,
            total, duration_ms, bytes, width, height, write_only, queue_pos, speed_limit, overwrite,
            renamed_from, sha256, md5, expected_checksum, batch_id, plugin_account, account_wait,
            web_saved_bytes, recording, segment_bytes, browser_videos, proxy, reselect_video,
            private_headers, page_tracks, video_copy, hls_container, hls_subtitles, media_summary,
            scheduled_at, torrent_sequential, torrent_first_last, hls_clip_start_ms, hls_clip_end_ms,
            failure_detail, live_options, flv_live, flv_segments, web_subtitles, web_subtitle_delivery
        FROM task;
        DROP TABLE task;
        ALTER TABLE task_v46 RENAME TO task;
        CREATE INDEX idx_task_batch ON task(batch_id) WHERE batch_id IS NOT NULL;

        CREATE TABLE cloud_file_v46 (
            task_id INTEGER NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 0),
            file_id TEXT NOT NULL CHECK (file_id != ''),
            path TEXT NOT NULL,
            size INTEGER NOT NULL CHECK (size >= 0),
            checksum_algo TEXT NOT NULL DEFAULT 'gcid' CHECK (checksum_algo IN ('gcid', 'sha256', 'sha1', 'md5', 'none')),
            gcid TEXT NOT NULL CHECK (
                (checksum_algo = 'none' AND gcid = '')
                OR (checksum_algo IN ('gcid', 'sha1') AND length(gcid) = 40 AND gcid NOT GLOB '*[^0-9a-f]*')
                OR (checksum_algo = 'sha256' AND length(gcid) = 64 AND gcid NOT GLOB '*[^0-9a-f]*')
                OR (checksum_algo = 'md5' AND length(gcid) = 32 AND gcid NOT GLOB '*[^0-9a-f]*')
            ),
            fetched INTEGER NOT NULL DEFAULT 0 CHECK (fetched IN (0, 1)),
            done INTEGER NOT NULL DEFAULT 0 CHECK (done IN (0, 1)),
            skipped INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
            CHECK (done = 0 OR fetched = 1),
            CHECK (skipped = 0 OR fetched = 0),
            PRIMARY KEY (task_id, seq),
            UNIQUE (task_id, path)
        ) STRICT;
        INSERT INTO cloud_file_v46 (task_id, seq, file_id, path, size, checksum_algo, gcid, fetched, done, skipped)
            SELECT task_id, seq, file_id, path, size, 'gcid', gcid, fetched, done, skipped FROM cloud_file;
        DROP TABLE cloud_file;
        ALTER TABLE cloud_file_v46 RENAME TO cloud_file;

        ALTER TABLE settings ADD COLUMN mcp_enabled INTEGER NOT NULL DEFAULT 0
            CHECK (mcp_enabled IN (0, 1));
        ALTER TABLE settings ADD COLUMN mcp_port INTEGER
            CHECK (mcp_port IS NULL OR (mcp_port >= 1024 AND mcp_port <= 65535));
        ALTER TABLE settings ADD COLUMN mcp_token TEXT
            CHECK (mcp_token IS NULL OR length(mcp_token) >= 8);
        ALTER TABLE settings ADD COLUMN mcp_allow_query INTEGER NOT NULL DEFAULT 0
            CHECK (mcp_allow_query IN (0, 1));
        ALTER TABLE settings ADD COLUMN mcp_allow_search INTEGER NOT NULL DEFAULT 0
            CHECK (mcp_allow_search IN (0, 1));
        ALTER TABLE settings ADD COLUMN mcp_allow_create INTEGER NOT NULL DEFAULT 0
            CHECK (mcp_allow_create IN (0, 1));

        CREATE TABLE mcp_idempotency (
            key TEXT PRIMARY KEY CHECK (length(key) >= 1 AND length(key) <= 128),
            normalized_url TEXT NOT NULL CHECK (normalized_url != ''),
            task_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        ) STRICT;",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 42 版：网页视频任务新增已选字幕轨 JSON 数组列（`web_subtitles`）与字幕交付方式列（`web_subtitle_delivery`）。
fn add_web_subtitles(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN web_subtitles TEXT
             CHECK (web_subtitles IS NULL OR (kind = 'web' AND json_valid(web_subtitles) AND json_type(web_subtitles) = 'array'));
         ALTER TABLE task ADD COLUMN web_subtitle_delivery TEXT
             CHECK (web_subtitle_delivery IS NULL OR (kind = 'web' AND web_subtitle_delivery IN ('embed', 'srt', 'both')));",
    )?;
    Ok(())
}

/// 第 41 版：设置新增必选音轨语言与必选字幕语言 JSON 数组列（`required_audio_languages`、`required_subtitle_languages`）。
fn add_required_track_languages(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN required_audio_languages TEXT NOT NULL DEFAULT '[]'
             CHECK (json_valid(required_audio_languages) AND json_type(required_audio_languages) = 'array');
         ALTER TABLE settings ADD COLUMN required_subtitle_languages TEXT NOT NULL DEFAULT '[]'
             CHECK (json_valid(required_subtitle_languages) AND json_type(required_subtitle_languages) = 'array');",
    )?;
    Ok(())
}

/// 第 40 版：支持 HLS / DASH 直播滑窗回看与定时收尾选项（`live_options`），以及 HTTP-FLV 原生直播流与分段记录（`flv_live`、`flv_segments`）。
fn add_live_dvr_and_flv_live(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN live_options TEXT
             CHECK (live_options IS NULL OR (kind = 'hls' AND live = 1 AND json_valid(live_options) AND json_type(live_options) = 'object'));
         ALTER TABLE task ADD COLUMN flv_live INTEGER NOT NULL DEFAULT 0
             CHECK (flv_live IN (0, 1) AND (flv_live = 0 OR (kind = 'hls' AND live = 1)));
         ALTER TABLE task ADD COLUMN flv_segments TEXT
             CHECK (flv_segments IS NULL OR (flv_live = 1 AND json_valid(flv_segments) AND json_type(flv_segments) = 'array'));",
    )?;
    Ok(())
}

/// 第 39 版：支持点播 HLS / DASH 关键帧时间段裁切（`hls_clip_start_ms`、`hls_clip_end_ms`）与结构化三语失败详情（`failure_detail`）。
fn add_hls_clip(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN hls_clip_start_ms INTEGER
             CHECK (hls_clip_start_ms IS NULL OR (kind = 'hls' AND live = 0 AND hls_clip_start_ms >= 0));
         ALTER TABLE task ADD COLUMN hls_clip_end_ms INTEGER
             CHECK (hls_clip_end_ms IS NULL OR (hls_clip_start_ms IS NOT NULL AND hls_clip_end_ms > hls_clip_start_ms));
         ALTER TABLE task ADD COLUMN failure_detail TEXT
             CHECK (failure_detail IS NULL OR (json_valid(failure_detail) AND json_type(failure_detail) = 'object'));",
    )?;
    Ok(())
}

/// 第 36 版：设置新增三档更新策略列 `update_mode`（`auto-prepare` / `notify-only` / `manual`），并按原有 `check_updates` 回填迁移。
fn add_update_mode(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN update_mode TEXT NOT NULL DEFAULT 'auto-prepare'
            CHECK (update_mode IN ('auto-prepare', 'notify-only', 'manual'));
         UPDATE settings SET update_mode = CASE WHEN check_updates = 0 THEN 'manual' ELSE 'auto-prepare' END;",
    )?;
    Ok(())
}

/// 第 35 版：设置新增边下边播播放器偏好（`builtin` / `external`，默认 `builtin`）。
fn add_stream_player_mode(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN stream_player TEXT NOT NULL DEFAULT 'builtin'
            CHECK (stream_player IN ('builtin', 'external'));",
    )?;
    Ok(())
}

/// 第 34 版：BT 任务新增顺序下载与首尾块优先开关列。
fn add_torrent_sequential_and_first_last(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN torrent_sequential INTEGER NOT NULL DEFAULT 0
            CHECK (torrent_sequential IN (0, 1));
         ALTER TABLE task ADD COLUMN torrent_first_last INTEGER NOT NULL DEFAULT 0
            CHECK (torrent_first_last IN (0, 1));",
    )?;
    Ok(())
}

/// 第 33 版：设置新增本机 aria2 JSON-RPC 2.0 兼容层开关、监听端口与鉴权密钥。
fn add_aria2_rpc_settings(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN aria2_enabled INTEGER NOT NULL DEFAULT 0
            CHECK (aria2_enabled IN (0, 1));
         ALTER TABLE settings ADD COLUMN aria2_port INTEGER
            CHECK (aria2_port IS NULL OR aria2_port BETWEEN 1 AND 65535);
         ALTER TABLE settings ADD COLUMN aria2_token TEXT
            CHECK (aria2_token IS NULL OR length(aria2_token) >= 8);",
    )?;
    Ok(())
}

/// 第 32 版：设置新增分时段并发与限速计划 JSON，任务表新增定时开始时刻（Unix 秒）。
fn add_download_schedule_and_task_scheduled_at(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN schedule TEXT
            CHECK (schedule IS NULL OR (json_valid(schedule) AND json_type(schedule) = 'object'));
         ALTER TABLE task ADD COLUMN scheduled_at INTEGER
            CHECK (scheduled_at IS NULL OR scheduled_at > 0);",
    )?;
    Ok(())
}

/// 第 31 版：设置新增后台系统原生通知开关（默认开启 1）。
fn add_system_notifications(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN system_notifications INTEGER NOT NULL DEFAULT 1
            CHECK (system_notifications IN (0, 1));",
    )?;
    Ok(())
}

/// 第 29 版：支持 HLS / DASH 输出 MKV 容器、单条基础字幕交付方式与完成详情页媒体轨道明细（含关联外挂字幕路径）。
fn add_hls_mkv_subtitles_and_media_summary(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN hls_container TEXT NOT NULL DEFAULT 'mp4'
             CHECK (hls_container IN ('mp4', 'matroska'));
         ALTER TABLE task ADD COLUMN hls_subtitles TEXT NOT NULL DEFAULT 'embed'
             CHECK (hls_subtitles IN ('embed', 'srt', 'both'));
         ALTER TABLE task ADD COLUMN media_summary TEXT
             CHECK (media_summary IS NULL OR (json_valid(media_summary) AND json_type(media_summary) = 'object'));",
    )?;
    Ok(())
}

/// 第 28 版：只有已选定的分轨需要在续传时重用。私密任务的分轨仅在内存中。
fn add_page_tracks(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch("ALTER TABLE task ADD COLUMN page_tracks TEXT CHECK (
        page_tracks IS NULL OR (kind='web' AND private_headers=0 AND json_valid(page_tracks) AND json_array_length(page_tracks)=2)
    );
    ALTER TABLE task ADD COLUMN video_copy INTEGER NOT NULL DEFAULT 0 CHECK (video_copy IN (0,1));")?;
    Ok(())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PageTrack {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub length: Option<u64>,
    pub accepts_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub(crate) fn clear_page_tracks(tx: &Transaction<'_>, id: TaskId) -> Result<(), Error> {
    tx.execute(
        "UPDATE task SET page_tracks=NULL WHERE id=?1 AND page_tracks IS NOT NULL",
        [id.0],
    )?;
    Ok(())
}
pub(crate) fn set_page_tracks(
    tx: &Transaction<'_>,
    id: TaskId,
    tracks: &[PageTrack; 2],
) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET page_tracks=?2 WHERE id=?1",
        params![id.0, to_json(tracks)],
    )? != 1
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}
pub(crate) fn page_tracks(
    tx: &Transaction<'_>,
    id: TaskId,
) -> Result<Option<[PageTrack; 2]>, Error> {
    let data: Option<String> =
        tx.query_row("SELECT page_tracks FROM task WHERE id=?1", [id.0], |row| {
            row.get(0)
        })?;
    data.map(|data| {
        serde_json::from_str(&data).map_err(|_| Error::Corrupt("音视频分轨信息无效".into()))
    })
    .transpose()
}

/// 第 27 版：待选视频在定稿后不再保留，私密任务的请求头限制仍须跨重启生效。
fn add_private_headers(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN private_headers INTEGER NOT NULL DEFAULT 0 CHECK (private_headers IN (0, 1));
         UPDATE task SET private_headers = 1 WHERE browser_videos = '[]';",
    )?;
    Ok(())
}

pub(crate) fn mark_private(tx: &Transaction<'_>, id: TaskId) -> Result<(), Error> {
    if tx.execute("UPDATE task SET private_headers = 1 WHERE id = ?1", [id.0])? != 1 {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 第 26 版：补充来源或等待授权时退出，仍需回到选片。网页探测结果不落盘。
fn add_video_reselection(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN reselect_video INTEGER NOT NULL DEFAULT 0 CHECK (reselect_video IN (0, 1));
         UPDATE task SET reselect_video = 1 WHERE ask = 'stream';",
    )?;
    Ok(())
}

/// 补充插件的账号授权不能代替原任务选片。启动时恢复选片入口与私密请求头的存储约束。
pub(crate) fn restore_video_selection(tx: &Transaction<'_>) -> Result<Vec<TaskId>, Error> {
    tx.execute(
        "UPDATE task SET ask = 'stream', account_wait = NULL, plugin_account = NULL
         WHERE kind = 'pending' AND ask = 'account-required'
         AND (reselect_video = 1 OR browser_videos IS NOT NULL)",
        [],
    )?;
    let mut private = tx.prepare(
        "SELECT id FROM task WHERE private_headers = 1 AND status NOT IN ('done', 'discard-unfinished')",
    )?;
    Ok(private
        .query_map([], |row| row.get(0).map(TaskId))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn reselect_page(tx: &Transaction<'_>, id: TaskId) -> Result<bool, Error> {
    Ok(tx.query_row(
        "SELECT reselect_video AND browser_videos IS NULL FROM task WHERE id = ?1",
        [id.0],
        |row| row.get(0),
    )?)
}

/// 第 25 版：NULL 时任务每次开始都读取应用代理。保留升级用户的应用设置。
fn add_task_proxy(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN proxy TEXT CHECK (
            proxy IS NULL OR proxy IN ('system','direct') OR proxy GLOB 'url:?*'
         );",
    )?;
    Ok(())
}

pub(crate) fn set_task_proxy(
    tx: &Transaction<'_>,
    id: TaskId,
    proxy: Option<&Proxy>,
) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET proxy = ?2 WHERE id = ?1",
        params![id.0, proxy.map(proxy_code)],
    )? != 1
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 第 24 版：普通窗口在选片结束前保留勾选的输入，私密窗口只存空数组。NULL 表示普通任务。
fn add_browser_videos(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN browser_videos TEXT CHECK (
            browser_videos IS NULL OR (kind = 'pending' AND source_browser IS NOT NULL
            AND json_valid(browser_videos) AND json_type(browser_videos) = 'array')
         );",
    )?;
    Ok(())
}

/// 第 23 版：已有 HLS 结果按分片总量标记，保留原始字节数，不据此推算合并文件的大小。
fn add_segment_bytes(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN segment_bytes INTEGER NOT NULL DEFAULT 0 CHECK (
            segment_bytes = 0 OR (segment_bytes = 1 AND kind = 'hls' AND bytes IS NOT NULL)
         );
         UPDATE task SET segment_bytes = 1 WHERE kind = 'hls' AND bytes IS NOT NULL;",
    )?;
    Ok(())
}

/// 第 22 版：录制记录随任务保存。未录制或没有历史记录的任务为 NULL。
fn add_recording_log(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE task ADD COLUMN recording TEXT CHECK (
            recording IS NULL OR (kind = 'hls' AND live = 1 AND json_valid(recording) AND json_type(recording) = 'object')
        );",
    )?;
    Ok(())
}

/// 第 21 版：设置新增剪贴板监听显式开关（默认关闭 0）。
fn add_clipboard_monitor(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN clipboard_monitor INTEGER NOT NULL DEFAULT 0
            CHECK (clipboard_monitor IN (0, 1));",
    )?;
    Ok(())
}

/// 第 18 版：设置新增浏览器扩展接管规则（JSON 对象或 NULL 表示默认规则），任务新增来源浏览器标记。
fn add_browser_extension_support(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN browser_settings TEXT
            CHECK (browser_settings IS NULL OR (json_valid(browser_settings) AND json_type(browser_settings) = 'object'));
         ALTER TABLE task ADD COLUMN source_browser TEXT
            CHECK (source_browser IS NULL OR source_browser IN ('chrome', 'edge', 'firefox'));",
    )?;
    Ok(())
}

/// 第 20 版：插件账号元数据表 `plugin_account`（单默认账号部分唯一索引），以及 `task` 表的插件账号固化绑定列
/// `plugin_account`（无外键级联置空/删除）、跨重启持久化的 `account_required` 等待目标 `account_wait`（放行已定稿
/// `kind = 'web'` 任务进入 `ask = 'account-required'` 等待态）和网页任务低频落盘进度 `web_saved_bytes`；
/// 重建 `task` 表时完整保留第 18/19 版新增的 `source_browser`、`batch_id`、`file_etag_origin` 并显式重建 `idx_task_batch`。
fn rebuild_with_plugin_accounts(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE plugin_account (
            plugin TEXT NOT NULL REFERENCES plugin (id) ON DELETE CASCADE,
            account_id TEXT NOT NULL CHECK (account_id != '' AND length(account_id) <= 128),
            name TEXT NOT NULL CHECK (name != ''),
            handle TEXT CHECK (handle != ''),
            detail TEXT CHECK (detail != ''),
            detail_i18n TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_i18n) AND json_type(detail_i18n) = 'object'),
            is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
            state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'expired')),
            logged_in_at INTEGER NOT NULL,
            PRIMARY KEY (plugin, account_id)
        ) STRICT;
        CREATE UNIQUE INDEX plugin_account_one_default
            ON plugin_account (plugin) WHERE is_default = 1;
        CREATE TABLE task_v20 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('pending', 'hls', 'file', 'torrent', 'cloud', 'web')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            source_page TEXT,
            source_browser TEXT CHECK (source_browser IS NULL OR source_browser IN ('chrome', 'edge', 'firefox')),
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            audio_only INTEGER NOT NULL DEFAULT 0 CHECK (audio_only IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_etag_origin TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            cloud_provider TEXT CHECK (cloud_provider IN ('pikpak')),
            cloud_user TEXT CHECK (cloud_user != ''),
            cloud_job TEXT CHECK (cloud_job != ''),
            cloud_before TEXT CHECK (cloud_before IS NULL OR cloud_job IS NULL),
            cloud_folder TEXT,
            cloud_root TEXT,
            web_extractor TEXT CHECK (web_extractor != ''),
            web_video_id TEXT CHECK (web_video_id != ''),
            web_video TEXT CHECK (web_video != ''),
            web_audio TEXT CHECK (web_audio != ''),
            web_container TEXT CHECK (web_container IN ('mp4', 'matroska', 'original')),
            web_path TEXT,
            web_plugin TEXT CHECK (web_plugin != ''),
            folder TEXT,
            auto_categorize INTEGER NOT NULL DEFAULT 1 CHECK (auto_categorize IN (0, 1)),
            ask TEXT CHECK (ask IN ('quality', 'files', 'stream', 'confirm', 'page-challenge', 'page-login',
                                    'page-play', 'components', 'duplicate', 'account-required')),
            pending_torrent BLOB,
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('preparing', 'waiting', 'running', 'queued', 'paused', 'failed',
                                                   'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'cloud-login', 'cloud-quota', 'cloud-failed', 'cloud-api',
                                    'integrity', 'web-login', 'web-geo', 'web-extract', 'web-gone',
                                    'web-changed', 'web-denied', 'web-blocked', 'web-cookies',
                                    'web-cookies-denied', 'plugin', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            cookie_reason TEXT CHECK (cookie_reason IS NULL OR (failure IS 'web-cookies' AND json_valid(cookie_reason))),
            created_at INTEGER NOT NULL,
            finished_at INTEGER,
            active_ms INTEGER NOT NULL DEFAULT 0 CHECK (active_ms >= 0),
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            queue_pos INTEGER NOT NULL DEFAULT 0,
            speed_limit INTEGER CHECK (speed_limit > 0),
            overwrite INTEGER NOT NULL DEFAULT 0 CHECK (overwrite IN (0, 1)),
            renamed_from TEXT CHECK (renamed_from != ''),
            sha256 TEXT CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
            md5 TEXT CHECK (length(md5) = 32 AND md5 NOT GLOB '*[^0-9a-f]*'),
            expected_checksum TEXT CHECK (expected_checksum != ''),
            batch_id INTEGER,
            plugin_account TEXT CHECK (plugin_account != '' AND length(plugin_account) <= 128),
            account_wait TEXT CHECK (account_wait IS NULL OR (json_valid(account_wait) AND json_type(account_wait) = 'object')),
            web_saved_bytes INTEGER NOT NULL DEFAULT 0 CHECK (web_saved_bytes >= 0),
            CHECK (status != 'preparing' OR kind = 'pending'),
            CHECK (status != 'waiting' OR kind = 'pending' OR (kind = 'web' AND ask = 'account-required')),
            CHECK (status NOT IN ('running', 'queued', 'done') OR kind != 'pending'),
            CHECK ((status = 'waiting') = (ask IS NOT NULL)),
            CHECK ((ask IS 'account-required') = (account_wait IS NOT NULL)),
            CHECK (kind IN ('pending', 'web') OR plugin_account IS NULL),
            CHECK (kind = 'web' OR web_saved_bytes = 0),
            CHECK ((kind = 'pending') = (folder IS NOT NULL)),
            CHECK (kind != 'pending' OR work_dir IS NULL),
            CHECK (pending_torrent IS NULL OR (kind = 'pending' AND torrent_info_hash IS NOT NULL)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_etag_origin IS NULL AND file_last_modified IS NULL
                                     AND file_content_type IS NULL AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_root IS NOT NULL AND torrent_resume IS NOT NULL
                                         AND torrent_trusted IS NOT NULL AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_root IS NULL AND torrent_resume IS NULL AND torrent_trusted IS NULL
                                        AND torrent_seeding IS NULL)),
            CHECK (kind != 'torrent' OR torrent_info_hash IS NOT NULL),
            CHECK (kind IN ('torrent', 'pending') OR torrent_info_hash IS NULL),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]')),
            CHECK ((kind = 'cloud') = (cloud_provider IS NOT NULL AND cloud_user IS NOT NULL
                                       AND cloud_folder IS NOT NULL)),
            CHECK (kind = 'cloud' OR (cloud_provider IS NULL AND cloud_user IS NULL AND cloud_job IS NULL
                                      AND cloud_before IS NULL AND cloud_folder IS NULL AND cloud_root IS NULL)),
            CHECK (kind != 'cloud' OR (headers = '[]' AND (cloud_root IS NULL) = (work_dir IS NULL)
                                       AND (cloud_root IS NULL OR cloud_job IS NOT NULL))),
            CHECK ((kind = 'web') = (web_extractor IS NOT NULL AND web_video_id IS NOT NULL
                                     AND web_container IS NOT NULL AND web_path IS NOT NULL
                                     AND web_plugin IS NOT NULL)),
            CHECK (kind = 'web' OR (web_extractor IS NULL AND web_video_id IS NULL AND web_video IS NULL
                                    AND web_audio IS NULL AND web_container IS NULL AND web_path IS NULL
                                    AND web_plugin IS NULL)),
            CHECK (kind != 'web' OR ((web_video IS NOT NULL OR web_audio IS NOT NULL) AND work_dir IS NOT NULL))
        ) STRICT;
        INSERT INTO task_v20 (id, kind, title, url, headers, source_page, source_browser, preference, output_kind, mp4_path, hls_path,
                              live, audio_only, file_path, file_length, file_accepts_ranges, file_etag, file_etag_origin,
                              file_last_modified, file_content_type, chunk_size, torrent_info_hash, torrent_root,
                              torrent_resume, torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job,
                              cloud_before, cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
                              web_container, web_path, web_plugin, folder, auto_categorize, ask, pending_torrent,
                              work_dir, status, error, failure, cookie_reason, created_at, finished_at, active_ms,
                              total, duration_ms, bytes, width, height, write_only, queue_pos, speed_limit, overwrite,
                              renamed_from, sha256, md5, expected_checksum, batch_id)
            SELECT id, kind, title, url, headers, source_page, source_browser, preference, output_kind, mp4_path, hls_path,
                   live, audio_only, file_path, file_length, file_accepts_ranges, file_etag, file_etag_origin,
                   file_last_modified, file_content_type, chunk_size, torrent_info_hash, torrent_root,
                   torrent_resume, torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job,
                   cloud_before, cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
                   web_container, web_path, web_plugin, folder, auto_categorize, ask, pending_torrent,
                   work_dir, status, error, failure, cookie_reason, created_at, finished_at, active_ms,
                   total, duration_ms, bytes, width, height, write_only, queue_pos, speed_limit, overwrite,
                   renamed_from, sha256, md5, expected_checksum, batch_id
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v20 RENAME TO task;
        CREATE INDEX idx_task_batch ON task(batch_id) WHERE batch_id IS NOT NULL;",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 16 版：新增画质短边上限（NULL 不限）与 HLS / DASH 任务只要音频标记（旧任务默认 0）。
fn add_audio_only_and_max_height(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN max_height INTEGER CHECK (max_height IS NULL OR max_height > 0);
         ALTER TABLE task ADD COLUMN audio_only INTEGER NOT NULL DEFAULT 0 CHECK (audio_only IN (0, 1));",
    )?;
    Ok(())
}

/// 第 17 版：设置新增自定义 DHT 引导节点列表（JSON 数组或 NULL 表示使用内置默认节点）。
fn add_dht_bootstrap_nodes(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN dht_bootstrap_nodes TEXT
            CHECK (dht_bootstrap_nodes IS NULL OR (json_valid(dht_bootstrap_nodes) AND json_type(dht_bootstrap_nodes) = 'array'));",
    )?;
    Ok(())
}

/// 队列序号相邻两项之间的默认步长，便于插空重排。
const QUEUE_STEP: i64 = 1024;

/// 第 15 版：队列、限速、按类型分目录、重名策略、完成后校验与来源页。
/// 重建 `task` 表以扩展 `status`（新增 `queued`）和 `ask`（新增 `duplicate`）的 CHECK 约束，
/// 并追加队列顺位、单任务限速、覆盖标记、重名原名、来源页、哈希与分目录标记列；
/// 同时为 `settings` 表追加同时下载上限、全局下载限速、分目录配置、重名策略与校验模式。
fn rebuild_with_queue_and_files(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v15 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('pending', 'hls', 'file', 'torrent', 'cloud', 'web')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            source_page TEXT,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            cloud_provider TEXT CHECK (cloud_provider IN ('pikpak')),
            cloud_user TEXT CHECK (cloud_user != ''),
            cloud_job TEXT CHECK (cloud_job != ''),
            cloud_before TEXT CHECK (cloud_before IS NULL OR cloud_job IS NULL),
            cloud_folder TEXT,
            cloud_root TEXT,
            web_extractor TEXT CHECK (web_extractor != ''),
            web_video_id TEXT CHECK (web_video_id != ''),
            web_video TEXT CHECK (web_video != ''),
            web_audio TEXT CHECK (web_audio != ''),
            web_container TEXT CHECK (web_container IN ('mp4', 'matroska', 'original')),
            web_path TEXT,
            web_plugin TEXT CHECK (web_plugin != ''),
            folder TEXT,
            auto_categorize INTEGER NOT NULL DEFAULT 1 CHECK (auto_categorize IN (0, 1)),
            ask TEXT CHECK (ask IN ('quality', 'files', 'stream', 'confirm', 'page-challenge', 'page-login',
                                    'page-play', 'components', 'duplicate')),
            pending_torrent BLOB,
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('preparing', 'waiting', 'running', 'queued', 'paused', 'failed',
                                                   'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'cloud-login', 'cloud-quota', 'cloud-failed', 'cloud-api',
                                    'integrity', 'web-login', 'web-geo', 'web-extract', 'web-gone',
                                    'web-changed', 'web-denied', 'web-blocked', 'web-cookies',
                                    'web-cookies-denied', 'plugin', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            cookie_reason TEXT CHECK (cookie_reason IS NULL OR (failure IS 'web-cookies' AND json_valid(cookie_reason))),
            created_at INTEGER NOT NULL,
            finished_at INTEGER,
            active_ms INTEGER NOT NULL DEFAULT 0 CHECK (active_ms >= 0),
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            queue_pos INTEGER NOT NULL DEFAULT 0,
            speed_limit INTEGER CHECK (speed_limit > 0),
            overwrite INTEGER NOT NULL DEFAULT 0 CHECK (overwrite IN (0, 1)),
            renamed_from TEXT CHECK (renamed_from != ''),
            sha256 TEXT CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
            md5 TEXT CHECK (length(md5) = 32 AND md5 NOT GLOB '*[^0-9a-f]*'),
            expected_checksum TEXT CHECK (expected_checksum != ''),
            CHECK (status NOT IN ('preparing', 'waiting') OR kind = 'pending'),
            CHECK (status NOT IN ('running', 'queued', 'done') OR kind != 'pending'),
            CHECK ((status = 'waiting') = (ask IS NOT NULL)),
            CHECK ((kind = 'pending') = (folder IS NOT NULL)),
            CHECK (kind != 'pending' OR work_dir IS NULL),
            CHECK (pending_torrent IS NULL OR (kind = 'pending' AND torrent_info_hash IS NOT NULL)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_root IS NOT NULL AND torrent_resume IS NOT NULL
                                         AND torrent_trusted IS NOT NULL AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_root IS NULL AND torrent_resume IS NULL AND torrent_trusted IS NULL
                                        AND torrent_seeding IS NULL)),
            CHECK (kind != 'torrent' OR torrent_info_hash IS NOT NULL),
            CHECK (kind IN ('torrent', 'pending') OR torrent_info_hash IS NULL),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]')),
            CHECK ((kind = 'cloud') = (cloud_provider IS NOT NULL AND cloud_user IS NOT NULL
                                       AND cloud_folder IS NOT NULL)),
            CHECK (kind = 'cloud' OR (cloud_provider IS NULL AND cloud_user IS NULL AND cloud_job IS NULL
                                      AND cloud_before IS NULL AND cloud_folder IS NULL AND cloud_root IS NULL)),
            CHECK (kind != 'cloud' OR (headers = '[]' AND (cloud_root IS NULL) = (work_dir IS NULL)
                                       AND (cloud_root IS NULL OR cloud_job IS NOT NULL))),
            CHECK ((kind = 'web') = (web_extractor IS NOT NULL AND web_video_id IS NOT NULL
                                     AND web_container IS NOT NULL AND web_path IS NOT NULL
                                     AND web_plugin IS NOT NULL)),
            CHECK (kind = 'web' OR (web_extractor IS NULL AND web_video_id IS NULL AND web_video IS NULL
                                    AND web_audio IS NULL AND web_container IS NULL AND web_path IS NULL
                                    AND web_plugin IS NULL)),
            CHECK (kind != 'web' OR ((web_video IS NOT NULL OR web_audio IS NOT NULL) AND work_dir IS NOT NULL))
        ) STRICT;
        INSERT INTO task_v15 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                              file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                              file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                              torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job, cloud_before,
                              cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
                              web_container, web_path, web_plugin, folder, ask, pending_torrent, work_dir, status,
                              error, failure, cookie_reason, created_at, finished_at, active_ms, total, duration_ms,
                              bytes, width, height, write_only, queue_pos)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                   file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                   file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                   torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job, cloud_before,
                   cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
                   web_container, web_path, web_plugin, folder, ask, pending_torrent, work_dir, status,
                   error, failure, cookie_reason, created_at, finished_at, active_ms, total, duration_ms,
                   bytes, width, height, write_only, id * 1024
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v15 RENAME TO task;
        ALTER TABLE settings ADD COLUMN max_concurrent INTEGER NOT NULL DEFAULT 3 CHECK (max_concurrent BETWEEN 1 AND 10);
        ALTER TABLE settings ADD COLUMN download_limit INTEGER CHECK (download_limit > 0);
        ALTER TABLE settings ADD COLUMN categorize INTEGER NOT NULL DEFAULT 0 CHECK (categorize IN (0, 1));
        ALTER TABLE settings ADD COLUMN categories TEXT NOT NULL DEFAULT '{}'
            CHECK (json_valid(categories) AND json_type(categories) = 'object');
        ALTER TABLE settings ADD COLUMN on_duplicate TEXT NOT NULL DEFAULT 'auto-number'
            CHECK (on_duplicate IN ('auto-number', 'ask'));
        ALTER TABLE settings ADD COLUMN checksum TEXT NOT NULL DEFAULT 'sha256'
            CHECK (checksum IN ('sha256', 'sha256-md5', 'off'));",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 14 版。NULL 跟随系统，不把当前机器的语言写入用户偏好。
fn localize_tasks_and_settings(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN language TEXT CHECK (language IN ('zh-Hans', 'zh-Hant', 'en'));
         ALTER TABLE task ADD COLUMN cookie_reason TEXT
            CHECK (cookie_reason IS NULL OR (failure IS 'web-cookies' AND json_valid(cookie_reason)));",
    )?;
    // MKV 已替代 MP4 时，旧输出的封装失败不能阻止继续合并。任务目录仍指向原有分轨。
    let mut switched = tx.prepare(
        "SELECT id, web_path FROM task WHERE kind = 'web' AND web_container = 'matroska'
         AND status = 'failed' AND failure = 'mp4-unsupported'",
    )?;
    let paths = switched
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, path) in paths {
        let title = Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::Corrupt(format!("任务 {id} 的输出路径缺少文件名")))?;
        tx.execute("UPDATE task SET title = ?2, status = 'paused', error = NULL, failure = NULL WHERE id = ?1", params![id,title])?;
    }
    Ok(())
}

pub fn set_language(tx: &Transaction<'_>, language: Option<crate::Language>) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET language = ?1 WHERE id = 1",
        [language.map(crate::Language::tag)],
    )?;
    Ok(())
}

fn create_task_table(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE task (
            id INTEGER PRIMARY KEY,
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            preference TEXT NOT NULL,
            headers TEXT NOT NULL,
            output_kind TEXT NOT NULL CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER NOT NULL CHECK (live IN (0, 1)),
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done')),
            error TEXT,
            created_at INTEGER NOT NULL
        ) STRICT;",
    )?;
    Ok(())
}

/// 第 2 版，重建表：
/// - 编号不再重用（AUTOINCREMENT）：界面按编号认领异步回来的结果，删掉的任务的编号给了新任务就会认错。
/// - 任务目录单列（绝对路径；NULL 时任务没有自己的任务目录）。第 1 版的行按第 1 版的规则补算：没完成的取与输出同级的
///   `<主名>.hsdl`，已完成的为 NULL（任务目录已在完成时删掉）。补算出的任务目录相同（按 [`v2_path_key`] 比较）的一组
///   里，编号最小的留着它，其余的改为失败、任务目录为 NULL：放弃它们会删掉留着的那个已下的内容。
/// - 失败的种类（[`crate::FailureKind`] 在存储里的写法，CHECK 列出全部写法），只在失败时有；第 1 版失败的行记为
///   其余。
/// - 点播的总片数，与完成时写出的结果（时长、字节数、视频的宽高）。
/// - 继续时只写出已录的（[`Task::write_only`]），第 1 版的行为否。
fn rebuild_with_work_dir_and_result(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE task_v2 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            preference TEXT NOT NULL,
            headers TEXT NOT NULL,
            output_kind TEXT NOT NULL CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            work_dir TEXT,
            live INTEGER NOT NULL CHECK (live IN (0, 1)),
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'malformed',
                                    'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported', 'unrecoverable',
                                    'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1))
        ) STRICT;
        INSERT INTO task_v2 (id, title, url, preference, headers, output_kind, mp4_path, hls_path, live, status,
                             error, failure, created_at)
            SELECT id, title, url, preference, headers, output_kind, mp4_path, hls_path, live, status, error,
                   CASE WHEN status = 'failed' THEN 'other' END, created_at
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v2 RENAME TO task;",
    )?;
    /// 第 1 版的一行里迁移要用的列。
    struct V1Row {
        id: i64,
        title: String,
        status: String,
        kind: String,
        mp4: Option<String>,
        hls: Option<String>,
    }
    let rows: Vec<V1Row> = tx
        .prepare("SELECT id, title, status, output_kind, mp4_path, hls_path FROM task ORDER BY id")?
        .query_map([], |row| {
            Ok(V1Row {
                id: row.get(0)?,
                title: row.get(1)?,
                status: row.get(2)?,
                kind: row.get(3)?,
                mp4: row.get(4)?,
                hls: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    // 任务目录的比较键 → 留着它的任务的标题
    let mut owners: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for row in rows {
        let work_dir = match (row.kind.as_str(), row.mp4, row.hls) {
            ("mp4" | "both", Some(mp4), _) => v1_work_dir(&mp4, true),
            ("hls", None, Some(hls)) => v1_work_dir(&hls, false),
            _ => None,
        }
        .ok_or_else(|| Error::Corrupt(format!("任务 {} 的输出", row.id)))?;
        if row.status == "done" {
            continue;
        }
        match owners.entry(v2_path_key(&work_dir)) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(row.title);
                tx.execute(
                    "UPDATE task SET work_dir = ?2 WHERE id = ?1",
                    params![row.id, work_dir],
                )?;
            }
            std::collections::hash_map::Entry::Occupied(owner) => {
                tx.execute(
                    "UPDATE task SET status = 'failed', error = ?2, failure = 'other' WHERE id = ?1",
                    params![
                        row.id,
                        format!(
                            "与「{}」共用任务目录 {work_dir}，放弃这个任务会删掉那个任务已下的内容；只能从列表移除",
                            owner.get()
                        )
                    ],
                )?;
            }
        }
    }
    Ok(())
}

/// 第 3 版：设置（[`crate::Settings`]）只有一行，编号固定为 1；保存目录为 NULL 时没设过，代理的写法见
/// [`proxy_code`]。
fn create_settings_table(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            folder TEXT,
            proxy TEXT NOT NULL DEFAULT 'system' CHECK (proxy IN ('system', 'direct') OR proxy GLOB 'url:?*')
        ) STRICT;
        INSERT INTO settings (id) VALUES (1);",
    )?;
    Ok(())
}

/// 第 4 版，重建表，任务分种类（`kind`）：
/// - `hls`：选轨偏好、输出（种类与 MP4、本地 HLS 的路径）、是否录直播必有，总片数与只写出已录只用于它。
/// - `file`：单个文件，输出路径必有；认出地址时服务器报的总字节数、ETag、Last-Modified、Content-Type（第一次下载按它们
///   核对，都可无），与每个请求最多取的字节数（可无）只用于它。
///
/// 第 3 版的行都是 `hls`。失败种类的写法不变。删掉旧表会连同删掉它的编号计数，新表的计数接着旧表的，编号照样不重用。
fn rebuild_with_kinds(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v4 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('hls', 'file')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'malformed',
                                    'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported', 'unrecoverable',
                                    'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (kind = 'file' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL)),
            CHECK (kind = 'file' OR (file_length IS NULL AND file_etag IS NULL AND file_last_modified IS NULL
                                     AND file_content_type IS NULL AND chunk_size IS NULL))
        ) STRICT;
        INSERT INTO task_v4 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, work_dir,
                             status, error, failure, created_at, total, duration_ms, bytes, width, height, write_only)
            SELECT id, 'hls', title, url, headers, preference, output_kind, mp4_path, hls_path, live, work_dir, status,
                   error, failure, created_at, total, duration_ms, bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v4 RENAME TO task;",
    )?;
    keep_task_counter(tx, counter)
}

/// 任务表的编号计数（AUTOINCREMENT 记在 sqlite_sequence 里）；还没分配过编号时为 None。重建任务表前读出，重建后由
/// [`keep_task_counter`] 接上：删掉旧表会连同删掉它的计数。
fn task_counter(tx: &Transaction<'_>) -> Result<Option<i64>, Error> {
    Ok(tx
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'task'",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

/// 重建后的任务表的编号计数接着重建前的 `counter`（[`task_counter`]）。
fn keep_task_counter(tx: &Transaction<'_>, counter: Option<i64>) -> Result<(), Error> {
    if let Some(counter) = counter {
        let kept = tx.execute(
            "UPDATE sqlite_sequence SET seq = max(seq, ?1) WHERE name = 'task'",
            params![counter],
        )?;
        if kept == 0 {
            tx.execute(
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('task', ?1)",
                params![counter],
            )?;
        }
    }
    Ok(())
}

/// 第 6 版，重建任务表：
/// - 文件任务加 `file_accepts_ranges`（认出地址时服务器支持范围请求，第一次下载按它决定带不带 If-Range 核对），只用于
///   文件任务且必有。第 5 版没有文件任务（服务拒绝新建）；有的话照下面只拷了两种任务共有的列，文件的各列都补不出，
///   迁移按约束失败、存储留在第 5 版。
/// - 失败的种类加 `not-expected`（[`crate::FailureKind::NotExpected`]）。
fn rebuild_with_ranges(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v6 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('hls', 'file')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (kind = 'file' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL))
        ) STRICT;
        INSERT INTO task_v6 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, work_dir,
                             status, error, failure, created_at, total, duration_ms, bytes, width, height, write_only)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, work_dir, status,
                   error, failure, created_at, total, duration_ms, bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v6 RENAME TO task;",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 7 版：
/// - 重建任务表，加种类 `torrent`（BT）：种子的编号（信息哈希的十六进制，40 个小写字母与数字，不同任务不重复）、内容的
///   根（绝对路径）、续传数据（libtorrent 的格式，含种子信息）、续传数据记的已有块是否可信（见
///   [`crate::torrent::Resume::trusted`]）四列必有且只用于它；BT 任务没有任务目录与请求头（`[]`）。HLS 与文件的约束
///   不变。
/// - 设置加 BT 会话的监听端口（1 到 65535，没监听过为 NULL）与 DHT 状态（libtorrent 的格式，没存过为 NULL）。
fn rebuild_with_torrents(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v7 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('hls', 'file', 'torrent')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_info_hash IS NOT NULL AND torrent_root IS NOT NULL
                                         AND torrent_resume IS NOT NULL AND torrent_trusted IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_info_hash IS NULL AND torrent_root IS NULL AND torrent_resume IS NULL
                                        AND torrent_trusted IS NULL)),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]'))
        ) STRICT;
        INSERT INTO task_v7 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, file_path,
                             file_length, file_accepts_ranges, file_etag, file_last_modified, file_content_type,
                             chunk_size, work_dir, status, error, failure, created_at, total, duration_ms, bytes, width,
                             height, write_only)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, file_path,
                   file_length, file_accepts_ranges, file_etag, file_last_modified, file_content_type, chunk_size,
                   work_dir, status, error, failure, created_at, total, duration_ms, bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v7 RENAME TO task;
        ALTER TABLE settings ADD COLUMN torrent_port INTEGER CHECK (torrent_port BETWEEN 1 AND 65535);
        ALTER TABLE settings ADD COLUMN torrent_dht BLOB;",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 8 版：
/// - 重建任务表，BT 任务加做种标记（只用于它且必有）：1 为在做种、或下次打开要接着做，只在已完成时；第 7 版的 BT 任务都
///   为 0（那时下完即停）。其余约束不变。
/// - 设置加做种与上传限速（见 [`crate::Seeding`]）：下完做不做种、到哪个分享率（百分数）或累计做种多少分钟停（NULL 为
///   不按它停），与整个 BT 会话的上传限速（字节每秒，NULL 为不限）。没设过为做种、分享率 1.0 或 24 小时先到为准、不限速。
fn rebuild_with_seeding(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v8 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('hls', 'file', 'torrent')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_info_hash IS NOT NULL AND torrent_root IS NOT NULL
                                         AND torrent_resume IS NOT NULL AND torrent_trusted IS NOT NULL
                                         AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_info_hash IS NULL AND torrent_root IS NULL AND torrent_resume IS NULL
                                        AND torrent_trusted IS NULL AND torrent_seeding IS NULL)),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]'))
        ) STRICT;
        INSERT INTO task_v8 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, file_path,
                             file_length, file_accepts_ranges, file_etag, file_last_modified, file_content_type,
                             chunk_size, torrent_info_hash, torrent_root, torrent_resume, torrent_trusted, torrent_seeding,
                             work_dir, status, error, failure, created_at, total, duration_ms, bytes, width, height,
                             write_only)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, file_path,
                   file_length, file_accepts_ranges, file_etag, file_last_modified, file_content_type, chunk_size,
                   torrent_info_hash, torrent_root, torrent_resume, torrent_trusted,
                   CASE WHEN kind = 'torrent' THEN 0 END,
                   work_dir, status, error, failure, created_at, total, duration_ms, bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v8 RENAME TO task;
        ALTER TABLE settings ADD COLUMN seed INTEGER NOT NULL DEFAULT 1 CHECK (seed IN (0, 1));
        ALTER TABLE settings ADD COLUMN seed_ratio_percent INTEGER DEFAULT 100 CHECK (seed_ratio_percent > 0);
        ALTER TABLE settings ADD COLUMN seed_minutes INTEGER DEFAULT 1440 CHECK (seed_minutes > 0);
        ALTER TABLE settings ADD COLUMN upload_limit INTEGER CHECK (upload_limit > 0);",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 9 版：设置加「自动检查更新」（1 为启动时与之后每天查一次有没有新版本），没设过为查。
fn add_check_updates(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN check_updates INTEGER NOT NULL DEFAULT 1 CHECK (check_updates IN (0, 1));",
    )?;
    Ok(())
}

/// 第 10 版：设置加 BT 经的 SOCKS5 代理（见 [`crate::Settings::torrent_proxy`]，`socks5://` 或 `socks5h://` 开头的地址），
/// NULL 为直连；没设过为直连。
fn add_torrent_proxy(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch("ALTER TABLE settings ADD COLUMN torrent_proxy TEXT;")?;
    Ok(())
}

/// 第 11 版：
/// - 重建任务表，加云离线任务（种类 `cloud`，见 [`crate::CloudSpec`]）：网盘（`cloud_provider`）、建任务的账号
///   （`cloud_user`）与保存目录（`cloud_folder`）必有；网盘上离线任务的编号（`cloud_job`）提交成了才有；内容的根
///   （`cloud_root`）与任务目录一起在列出文件时定下，那时一定已提交；提交发出前记下提交前网盘上已有的同链接任务
///   （`cloud_before`，JSON 字符串数组），拿到编号即清掉；没有请求头。失败的种类加 `cloud-login`、
///   `cloud-quota`、`cloud-failed`、`cloud-api`、`integrity`。其余约束不变。
/// - 云离线任务的文件（`cloud_file`，见 [`crate::CloudFile`]）：按任务与序号（列出时的次序，从 0 起），路径不重复；
///   下完（`done`）的一定已取回到输出位置（`fetched`）。不用外键：迁移在事务里跑，关不了外键检查，之后重建任务表时
///   DROP TABLE 会连带删掉这里的行；删任务时由 [`delete_with_batch_cleanup_with`] 一起删。
/// - 网盘账号（`cloud_account`，见 [`solen_cloud::pikpak::Account`]）：每个网盘至多一个。
fn rebuild_with_cloud(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v11 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('hls', 'file', 'torrent', 'cloud')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            cloud_provider TEXT CHECK (cloud_provider IN ('pikpak')),
            cloud_user TEXT CHECK (cloud_user != ''),
            cloud_job TEXT CHECK (cloud_job != ''),
            cloud_before TEXT CHECK (cloud_before IS NULL OR cloud_job IS NULL),
            cloud_folder TEXT,
            cloud_root TEXT,
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'cloud-login', 'cloud-quota', 'cloud-failed', 'cloud-api',
                                    'integrity', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_info_hash IS NOT NULL AND torrent_root IS NOT NULL
                                         AND torrent_resume IS NOT NULL AND torrent_trusted IS NOT NULL
                                         AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_info_hash IS NULL AND torrent_root IS NULL AND torrent_resume IS NULL
                                        AND torrent_trusted IS NULL AND torrent_seeding IS NULL)),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]')),
            CHECK ((kind = 'cloud') = (cloud_provider IS NOT NULL AND cloud_user IS NOT NULL
                                       AND cloud_folder IS NOT NULL)),
            CHECK (kind = 'cloud' OR (cloud_provider IS NULL AND cloud_user IS NULL AND cloud_job IS NULL
                                      AND cloud_before IS NULL AND cloud_folder IS NULL AND cloud_root IS NULL)),
            CHECK (kind != 'cloud' OR (headers = '[]' AND (cloud_root IS NULL) = (work_dir IS NULL)
                                       AND (cloud_root IS NULL OR cloud_job IS NOT NULL)))
        ) STRICT;
        INSERT INTO task_v11 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                              file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                              file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                              torrent_trusted, torrent_seeding, work_dir, status, error, failure, created_at, total,
                              duration_ms, bytes, width, height, write_only)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, file_path,
                   file_length, file_accepts_ranges, file_etag, file_last_modified, file_content_type, chunk_size,
                   torrent_info_hash, torrent_root, torrent_resume, torrent_trusted, torrent_seeding, work_dir, status,
                   error, failure, created_at, total, duration_ms, bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v11 RENAME TO task;
        CREATE TABLE cloud_file (
            task_id INTEGER NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 0),
            file_id TEXT NOT NULL CHECK (file_id != ''),
            path TEXT NOT NULL,
            size INTEGER NOT NULL CHECK (size >= 0),
            gcid TEXT NOT NULL CHECK (length(gcid) = 40 AND gcid NOT GLOB '*[^0-9a-f]*'),
            fetched INTEGER NOT NULL DEFAULT 0 CHECK (fetched IN (0, 1)),
            done INTEGER NOT NULL DEFAULT 0 CHECK (done IN (0, 1)),
            skipped INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
            CHECK (done = 0 OR fetched = 1),
            CHECK (skipped = 0 OR fetched = 0),
            PRIMARY KEY (task_id, seq),
            UNIQUE (task_id, path)
        ) STRICT;
        CREATE TABLE cloud_account (
            provider TEXT PRIMARY KEY CHECK (provider IN ('pikpak')),
            user_id TEXT NOT NULL CHECK (user_id != ''),
            device_id TEXT NOT NULL CHECK (device_id != ''),
            refresh_token TEXT NOT NULL CHECK (refresh_token != ''),
            access_token TEXT NOT NULL CHECK (access_token != ''),
            access_expires_at INTEGER NOT NULL
        ) STRICT;",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 12 版：网页视频任务（`kind` 为 `web`，yt-dlp 解析）。重建任务表（SQLite 改不了 CHECK）：
/// - 网页视频的各列：解析器（`web_extractor`）、视频编号（`web_video_id`）、视频与另配的音频的格式（`web_video`、
///   `web_audio`，至少一个；认出格式用的各项，写法见 `StoredFormat`）、合并后的容器（`web_container`：`mp4`、`matroska`，只有一路不合并时为 `original`）、输出
///   （`web_path`）；有任务目录（各路各一个核心的任务目录在里面）。只属于网页视频的列在别的任务为 NULL。请求头只放
///   Cookie（解析与下载时带上）。
/// - 失败的种类加 `web-login`、`web-geo`、`web-extract`、`web-gone`、`web-changed`、`web-denied`、`web-blocked`、
///   `web-cookies`、`web-components`。其余约束不变，已有的行原样搬过来。
/// - 设置加网页视频的 yt-dlp 渠道（`web_channel`：`stable`、`nightly`）、画质取向（`web_preference`：`compatible`、
///   `quality`）与读 Cookie 的浏览器（`web_browser`：yt-dlp 的浏览器名，NULL 为不读）及它的用户资料
///   （`web_browser_profile`：目录的绝对路径，浏览器没有用户资料之分时为 NULL），没设过为稳定版、兼容优先、不读。
fn rebuild_with_web(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v12 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('hls', 'file', 'torrent', 'cloud', 'web')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            cloud_provider TEXT CHECK (cloud_provider IN ('pikpak')),
            cloud_user TEXT CHECK (cloud_user != ''),
            cloud_job TEXT CHECK (cloud_job != ''),
            cloud_before TEXT CHECK (cloud_before IS NULL OR cloud_job IS NULL),
            cloud_folder TEXT,
            cloud_root TEXT,
            web_extractor TEXT CHECK (web_extractor != ''),
            web_video_id TEXT CHECK (web_video_id != ''),
            web_video TEXT CHECK (web_video != ''),
            web_audio TEXT CHECK (web_audio != ''),
            web_container TEXT CHECK (web_container IN ('mp4', 'matroska', 'original')),
            web_path TEXT,
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('running', 'paused', 'failed', 'done', 'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'cloud-login', 'cloud-quota', 'cloud-failed', 'cloud-api',
                                    'integrity', 'web-login', 'web-geo', 'web-extract', 'web-gone',
                                    'web-changed', 'web-denied', 'web-blocked', 'web-cookies', 'web-components',
                                    'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_info_hash IS NOT NULL AND torrent_root IS NOT NULL
                                         AND torrent_resume IS NOT NULL AND torrent_trusted IS NOT NULL
                                         AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_info_hash IS NULL AND torrent_root IS NULL AND torrent_resume IS NULL
                                        AND torrent_trusted IS NULL AND torrent_seeding IS NULL)),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]')),
            CHECK ((kind = 'cloud') = (cloud_provider IS NOT NULL AND cloud_user IS NOT NULL
                                       AND cloud_folder IS NOT NULL)),
            CHECK (kind = 'cloud' OR (cloud_provider IS NULL AND cloud_user IS NULL AND cloud_job IS NULL
                                      AND cloud_before IS NULL AND cloud_folder IS NULL AND cloud_root IS NULL)),
            CHECK (kind != 'cloud' OR (headers = '[]' AND (cloud_root IS NULL) = (work_dir IS NULL)
                                       AND (cloud_root IS NULL OR cloud_job IS NOT NULL))),
            CHECK ((kind = 'web') = (web_extractor IS NOT NULL AND web_video_id IS NOT NULL
                                     AND web_container IS NOT NULL AND web_path IS NOT NULL)),
            CHECK (kind = 'web' OR (web_extractor IS NULL AND web_video_id IS NULL AND web_video IS NULL
                                    AND web_audio IS NULL AND web_container IS NULL AND web_path IS NULL)),
            CHECK (kind != 'web' OR ((web_video IS NOT NULL OR web_audio IS NOT NULL) AND work_dir IS NOT NULL))
        ) STRICT;
        INSERT INTO task_v12 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                              file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                              file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                              torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job, cloud_before,
                              cloud_folder, cloud_root, work_dir, status, error, failure, created_at, total,
                              duration_ms, bytes, width, height, write_only)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                              file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                              file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                              torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job, cloud_before,
                              cloud_folder, cloud_root, work_dir, status, error, failure, created_at, total,
                              duration_ms, bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v12 RENAME TO task;
        ALTER TABLE settings ADD COLUMN web_channel TEXT NOT NULL DEFAULT 'stable'
            CHECK (web_channel IN ('stable', 'nightly'));
        ALTER TABLE settings ADD COLUMN web_preference TEXT NOT NULL DEFAULT 'compatible'
            CHECK (web_preference IN ('compatible', 'quality'));
        ALTER TABLE settings ADD COLUMN web_browser TEXT
            CHECK (web_browser IN ('chrome', 'edge', 'firefox', 'safari', 'brave', 'chromium', 'opera', 'vivaldi',
                                   'whale'));
        ALTER TABLE settings ADD COLUMN web_browser_profile TEXT
            CHECK (web_browser_profile IS NULL OR (web_browser_profile != '' AND web_browser IS NOT NULL));",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 13 版：一条链接从粘贴起就是一个任务，定下是哪种任务之前种类为 `pending`。重建任务表（SQLite 改不了 CHECK）：
/// - 种类加 `pending`（见 [`crate::Kind::Pending`]）：保存目录（`folder`）必有且只用于它，没有任务目录，各种类特有的列
///   都为 NULL；来源是磁力链接或种子文件时记下种子的编号（`torrent_info_hash`，与 BT 任务的同一列、同一个唯一约束：
///   一个种子至多在一个任务里）与已到手的续传数据（`pending_torrent`：种子文件转成的，或磁力链接取到的）。BT 任务的
///   其余四列仍只用于 BT 任务。
/// - 状态加 `preparing`、`waiting`，只用于 `pending`；`running`、`done` 不用于 `pending`。`waiting` 时在等什么
///   （`ask`，[`crate::Ask`] 在存储里的写法）必有，别的状态为 NULL。
/// - 完成的时刻（`finished_at`，Unix 秒）与处于运行中的累计毫秒数（`active_ms`）：已有的行为 NULL 与 0。
/// - 网页视频任务加解析它的插件的编号（`web_plugin`，必有且只用于它）：已有的行为 `yt-dlp`。
/// - 失败的种类加 `plugin` 与 `web-cookies-denied`（读浏览器的登录信息时系统不让读），去掉 `web-components`（解析组件
///   并进插件，已有的改写为 `plugin`）。其余约束不变，已有的行原样搬过来。
/// - 设置加：开始前先停下确认（`confirm_before_start`，没设过为否）、同时开着的内置网页数（`web_pages`，1 到 3，没设
///   过为 2）、控制协议开没开（`control_enabled`，没设过为否）与它的端口（`control_port`）、令牌（`control_token`，
///   64 个小写十六进制数字），后两项没设过为 NULL。
/// - 装了的插件（`plugin`，各列见 [`PluginRow`]）与按网站记下的用哪个插件（`site_plugin`：主机模式 → 插件编号）。
/// - 0.5.x 的旧数据（应用里唯一提到 yt-dlp 之处）：设置去掉网页视频的 yt-dlp 渠道与读 Cookie 的浏览器两项，带进
///   `plugin` 表里一条 `legacy` 状态的 `yt-dlp`（默认仓库，渠道照旧，已同意过的 `browser-cookies` 与 `any-host`
///   两项权限照带，浏览器写成它的设置项 `browser` 的值 `<浏览器>[:<用户资料的目录>]`）。0.5.x 装没装过 yt-dlp 要看
///   它的组件目录，迁移看不到：服务启动时照组件目录把它改为待安装或删掉（见 `crate::legacy`）。
fn rebuild_with_pending(tx: &Transaction<'_>) -> Result<(), Error> {
    let counter = task_counter(tx)?;
    tx.execute_batch(
        "CREATE TABLE task_v13 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK (kind IN ('pending', 'hls', 'file', 'torrent', 'cloud', 'web')),
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT CHECK (output_kind IN ('mp4', 'hls', 'both')),
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER CHECK (live IN (0, 1)),
            file_path TEXT,
            file_length INTEGER CHECK (file_length >= 0),
            file_accepts_ranges INTEGER CHECK (file_accepts_ranges IN (0, 1)),
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER CHECK (chunk_size > 0),
            torrent_info_hash TEXT UNIQUE CHECK (length(torrent_info_hash) = 40
                                                 AND torrent_info_hash NOT GLOB '*[^0-9a-f]*'),
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER CHECK (torrent_trusted IN (0, 1)),
            torrent_seeding INTEGER CHECK (torrent_seeding IN (0, 1)),
            cloud_provider TEXT CHECK (cloud_provider IN ('pikpak')),
            cloud_user TEXT CHECK (cloud_user != ''),
            cloud_job TEXT CHECK (cloud_job != ''),
            cloud_before TEXT CHECK (cloud_before IS NULL OR cloud_job IS NULL),
            cloud_folder TEXT,
            cloud_root TEXT,
            web_extractor TEXT CHECK (web_extractor != ''),
            web_video_id TEXT CHECK (web_video_id != ''),
            web_video TEXT CHECK (web_video != ''),
            web_audio TEXT CHECK (web_audio != ''),
            web_container TEXT CHECK (web_container IN ('mp4', 'matroska', 'original')),
            web_path TEXT,
            web_plugin TEXT CHECK (web_plugin != ''),
            folder TEXT,
            ask TEXT CHECK (ask IN ('quality', 'files', 'stream', 'confirm', 'page-challenge', 'page-login',
                                    'page-play', 'components')),
            pending_torrent BLOB,
            work_dir TEXT,
            status TEXT NOT NULL CHECK (status IN ('preparing', 'waiting', 'running', 'paused', 'failed', 'done',
                                                   'discard-unfinished')),
            error TEXT,
            failure TEXT CHECK (
                (status = 'failed') = (failure IS NOT NULL)
                AND (failure IS NULL
                     OR failure IN ('network', 'certificate', 'disk', 'output-taken', 'source-changed', 'not-expected',
                                    'malformed', 'stalled', 'nothing-to-write', 'mp4-unsupported', 'unsupported',
                                    'unrecoverable', 'cloud-login', 'cloud-quota', 'cloud-failed', 'cloud-api',
                                    'integrity', 'web-login', 'web-geo', 'web-extract', 'web-gone',
                                    'web-changed', 'web-denied', 'web-blocked', 'web-cookies',
                                    'web-cookies-denied', 'plugin', 'other')
                     OR failure GLOB 'status:[0-9][0-9][0-9]')
            ),
            created_at INTEGER NOT NULL,
            finished_at INTEGER,
            active_ms INTEGER NOT NULL DEFAULT 0 CHECK (active_ms >= 0),
            total INTEGER CHECK (total >= 0),
            duration_ms INTEGER CHECK (duration_ms >= 0),
            bytes INTEGER CHECK (bytes >= 0),
            width INTEGER CHECK (width > 0),
            height INTEGER CHECK (height > 0),
            write_only INTEGER NOT NULL DEFAULT 0 CHECK (write_only IN (0, 1)),
            CHECK (status NOT IN ('preparing', 'waiting') OR kind = 'pending'),
            CHECK (status NOT IN ('running', 'done') OR kind != 'pending'),
            CHECK ((status = 'waiting') = (ask IS NOT NULL)),
            CHECK ((kind = 'pending') = (folder IS NOT NULL)),
            CHECK (kind != 'pending' OR work_dir IS NULL),
            CHECK (pending_torrent IS NULL OR (kind = 'pending' AND torrent_info_hash IS NOT NULL)),
            CHECK (kind != 'hls' OR (preference IS NOT NULL AND output_kind IS NOT NULL AND live IS NOT NULL)),
            CHECK (kind = 'hls' OR (preference IS NULL AND output_kind IS NULL AND live IS NULL AND mp4_path IS NULL
                                    AND hls_path IS NULL AND total IS NULL AND write_only = 0)),
            CHECK ((kind = 'file') = (file_path IS NOT NULL AND file_accepts_ranges IS NOT NULL)),
            CHECK (kind = 'file' OR (file_path IS NULL AND file_accepts_ranges IS NULL AND file_length IS NULL
                                     AND file_etag IS NULL AND file_last_modified IS NULL AND file_content_type IS NULL
                                     AND chunk_size IS NULL)),
            CHECK ((kind = 'torrent') = (torrent_root IS NOT NULL AND torrent_resume IS NOT NULL
                                         AND torrent_trusted IS NOT NULL AND torrent_seeding IS NOT NULL)),
            CHECK (kind = 'torrent' OR (torrent_root IS NULL AND torrent_resume IS NULL AND torrent_trusted IS NULL
                                        AND torrent_seeding IS NULL)),
            CHECK (kind != 'torrent' OR torrent_info_hash IS NOT NULL),
            CHECK (kind IN ('torrent', 'pending') OR torrent_info_hash IS NULL),
            CHECK (torrent_seeding IS NOT 1 OR status = 'done'),
            CHECK (kind != 'torrent' OR (work_dir IS NULL AND headers = '[]')),
            CHECK ((kind = 'cloud') = (cloud_provider IS NOT NULL AND cloud_user IS NOT NULL
                                       AND cloud_folder IS NOT NULL)),
            CHECK (kind = 'cloud' OR (cloud_provider IS NULL AND cloud_user IS NULL AND cloud_job IS NULL
                                      AND cloud_before IS NULL AND cloud_folder IS NULL AND cloud_root IS NULL)),
            CHECK (kind != 'cloud' OR (headers = '[]' AND (cloud_root IS NULL) = (work_dir IS NULL)
                                       AND (cloud_root IS NULL OR cloud_job IS NOT NULL))),
            CHECK ((kind = 'web') = (web_extractor IS NOT NULL AND web_video_id IS NOT NULL
                                     AND web_container IS NOT NULL AND web_path IS NOT NULL
                                     AND web_plugin IS NOT NULL)),
            CHECK (kind = 'web' OR (web_extractor IS NULL AND web_video_id IS NULL AND web_video IS NULL
                                    AND web_audio IS NULL AND web_container IS NULL AND web_path IS NULL
                                    AND web_plugin IS NULL)),
            CHECK (kind != 'web' OR ((web_video IS NOT NULL OR web_audio IS NOT NULL) AND work_dir IS NOT NULL))
        ) STRICT;
        INSERT INTO task_v13 (id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                              file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                              file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                              torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job, cloud_before,
                              cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
                              web_container, web_path, web_plugin, work_dir, status, error, failure, created_at,
                              total, duration_ms, bytes, width, height, write_only)
            SELECT id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live,
                   file_path, file_length, file_accepts_ranges, file_etag, file_last_modified,
                   file_content_type, chunk_size, torrent_info_hash, torrent_root, torrent_resume,
                   torrent_trusted, torrent_seeding, cloud_provider, cloud_user, cloud_job, cloud_before,
                   cloud_folder, cloud_root, web_extractor, web_video_id, web_video, web_audio,
                   web_container, web_path, CASE WHEN kind = 'web' THEN 'yt-dlp' END, work_dir, status, error,
                   CASE failure WHEN 'web-components' THEN 'plugin' ELSE failure END, created_at, total, duration_ms,
                   bytes, width, height, write_only
            FROM task;
        DROP TABLE task;
        ALTER TABLE task_v13 RENAME TO task;
        ALTER TABLE settings ADD COLUMN confirm_before_start INTEGER NOT NULL DEFAULT 0
            CHECK (confirm_before_start IN (0, 1));
        ALTER TABLE settings ADD COLUMN web_pages INTEGER NOT NULL DEFAULT 2 CHECK (web_pages BETWEEN 1 AND 3);
        ALTER TABLE settings ADD COLUMN control_enabled INTEGER NOT NULL DEFAULT 0
            CHECK (control_enabled IN (0, 1));
        ALTER TABLE settings ADD COLUMN control_port INTEGER CHECK (control_port BETWEEN 1 AND 65535);
        ALTER TABLE settings ADD COLUMN control_token TEXT
            CHECK (length(control_token) = 64 AND control_token NOT GLOB '*[^0-9a-f]*');
        CREATE TABLE plugin (
            id TEXT PRIMARY KEY CHECK (id != ''),
            state TEXT NOT NULL CHECK (state IN ('legacy', 'pending', 'installed')),
            source TEXT NOT NULL CHECK (source IN ('repo', 'github', 'local')),
            repository TEXT CHECK (repository != ''),
            channel TEXT CHECK (channel != ''),
            tag TEXT CHECK (tag != ''),
            path TEXT,
            version TEXT CHECK (version != ''),
            commit_hash TEXT CHECK (commit_hash != ''),
            slot TEXT CHECK (slot != ''),
            previous_version TEXT CHECK (previous_version != ''),
            previous_slot TEXT CHECK (previous_slot != ''),
            skipped TEXT CHECK (skipped != ''),
            enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
            auto_update INTEGER NOT NULL DEFAULT 1 CHECK (auto_update IN (0, 1)),
            permissions TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(permissions) AND json_type(permissions) = 'array'),
            settings TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(settings) AND json_type(settings) = 'object'),
            installed_at INTEGER NOT NULL,
            CHECK ((state = 'installed') = (version IS NOT NULL AND slot IS NOT NULL)),
            CHECK ((previous_version IS NULL) = (previous_slot IS NULL)),
            CHECK (state = 'installed' OR previous_slot IS NULL),
            CHECK ((source IN ('repo', 'github')) = (repository IS NOT NULL)),
            CHECK ((source = 'repo') = (channel IS NOT NULL)),
            CHECK ((source = 'github') = (tag IS NOT NULL)),
            CHECK ((source IN ('github', 'local')) = (path IS NOT NULL)),
            CHECK (source != 'local' OR path != ''),
            CHECK (state != 'legacy' OR source = 'repo')
        ) STRICT;
        CREATE TABLE site_plugin (
            host TEXT PRIMARY KEY CHECK (host != ''),
            plugin TEXT NOT NULL REFERENCES plugin (id) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE plugin_repo (
            repository TEXT PRIMARY KEY CHECK (repository != ''),
            added_at INTEGER NOT NULL
        ) STRICT;
        INSERT INTO plugin (id, state, source, repository, channel, permissions, settings, installed_at)
            SELECT 'yt-dlp', 'legacy', 'repo', 'solen-app/plugins', web_channel,
                   json_array('browser-cookies', 'any-host'),
                   CASE WHEN web_browser IS NULL THEN '{}'
                        ELSE json_object('browser', web_browser || COALESCE(':' || web_browser_profile, '')) END,
                   unixepoch()
            FROM settings WHERE id = 1;
        ALTER TABLE settings DROP COLUMN web_browser_profile;
        ALTER TABLE settings DROP COLUMN web_browser;
        ALTER TABLE settings DROP COLUMN web_channel;",
    )?;
    keep_task_counter(tx, counter)
}

/// 第 2 版迁移比较路径用的键：转小写再做 NFC，与写这一版时的 [`naming::path_key`] 相同；那边之后改规则不影响这次
/// 迁移的结果。
fn v2_path_key(path: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(&path.to_lowercase())
        .into_owned()
}

/// 第 1 版任务目录的位置：输出 `path`（绝对路径）同级的 `<主名>.hsdl`，MP4 的主名去掉扩展名、本地 HLS 的为目录名；
/// 路径不以文件名结尾时为 None。只给第 2 版的迁移用，与当前的规则无关。
fn v1_work_dir(path: &str, strip_extension: bool) -> Option<String> {
    let path = Path::new(path);
    let name = if strip_extension {
        path.file_stem()?
    } else {
        path.file_name()?
    };
    let mut dir = name.to_os_string();
    dir.push(".hsdl");
    path.parent()?.join(dir).into_os_string().into_string().ok()
}

/// 存储被别的连接占着时等多久再报错：有单实例锁，占着它的只会是外部工具（如 sqlite3 命令行），而写存储常在界面线程上。
const BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// 持有排他文件锁的句柄；析构时显式解锁，避免并发子进程在短暂继承文件描述的窗口内滞留锁导致紧邻重开报占用。
struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// 打开的任务存储。
pub struct Store {
    conn: Connection,
    /// 文件存储的路径；内存里的存储为 None
    path: Option<PathBuf>,
    /// 文件存储旁的锁文件，持有期间别的进程打不开同一份存储；内存里的存储为 None。
    /// 须声明在 `conn` 之后，确保先关闭 SQLite 连接再显式释放文件锁。
    _lock: Option<LockFile>,
}

/// 跨版本写迁移前在同目录最多滚动保留多少个旧结构版本备份（`tasks.sqlite.bak-v<旧版>`）。
const MAX_MIGRATION_BACKUPS: usize = 2;

/// 构造 `db_path` 对应旧结构版本 `version` 的备份路径（`<文件名>.bak-v<version>`）。
fn backup_file_path(db_path: &Path, version: usize) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push(format!(".bak-v{version}"));
    PathBuf::from(name)
}

/// 扫描 `db_path` 同目录下所有符合 `<文件名>.bak-v<正整数>` 的迁移备份，按版本号降序返回。
fn list_migration_backups(db_path: &Path) -> Vec<(usize, PathBuf)> {
    let Some(dir) = db_path.parent().filter(|d| !d.as_os_str().is_empty()) else {
        return Vec::new();
    };
    let Some(base) = db_path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{base}.bak-v");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(usize, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok().is_some_and(|ft| ft.is_file()) {
                return None;
            }
            let name = entry.file_name();
            let text = name.to_str()?;
            let rest = text.strip_prefix(&prefix)?;
            if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let ver = rest.parse::<usize>().ok().filter(|&v| v > 0)?;
            Some((ver, entry.path()))
        })
        .collect();
    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found
}

/// 在开启任何写迁移事务之前，使用 SQLite 原生 `VACUUM INTO` 将当前库原子备份到 `<db_path>.bak-v<version>`。
/// 备份文件收紧为仅当前用户可读写并 `sync_all` 后再原子落位；任何失败均清理半成品 `.tmp` 并中止迁移。
fn backup_before_migration(
    conn: &Connection,
    db_path: &Path,
    version: usize,
) -> Result<PathBuf, Error> {
    let bak_path = backup_file_path(db_path, version);
    let mut tmp_name = bak_path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);
    if tmp_path.exists() {
        std::fs::remove_file(&tmp_path).map_err(io(crate::IoAction::Delete, &tmp_path))?;
    }
    let tmp_str = tmp_path.to_str().ok_or_else(|| {
        Error::InvalidInput(format!("备份路径不是有效 UTF-8：{}", tmp_path.display()))
    })?;
    let write_res: Result<(), Error> = (|| {
        conn.execute("VACUUM INTO ?1", [tmp_str])?;
        restrict_to_owner(&tmp_path)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp_path)
            .and_then(|f| f.sync_all())
            .map_err(io(crate::IoAction::Create, &tmp_path))?;
        std::fs::rename(&tmp_path, &bak_path).map_err(io(crate::IoAction::Create, &bak_path))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(bak_path)
}

/// 迁移提交成功后，滚动清理超出 `keep` 个槽位的更旧 `.bak-v*` 备份文件。
fn prune_old_backups(db_path: &Path, keep: usize) {
    for (_, old_path) in list_migration_backups(db_path).into_iter().skip(keep) {
        let _ = std::fs::remove_file(old_path);
    }
}

impl Store {
    /// 打开（不存在时新建）`path` 处的存储并迁移到当前版本；所在目录不存在时创建。Unix 上文件只有本人可读写：
    /// 里面明文存着请求头。版本比本应用认识的新时报 [`Error::NewerSchema`]（用新版本的应用打开过）。同一份存储同时只能
    /// 被一个进程打开：先对同目录的 `<文件名>.lock` 加排他锁，已被别的进程锁着时报 [`Error::InUse`]；锁随存储释放，
    /// 进程退出时由系统释放。
    pub fn open(path: &Path) -> Result<Store, Error> {
        Self::open_with_desktop_defaults(path, false)
    }

    /// 与 [`Store::open`] 相同，首次建库时初始化桌面端默认策略：无歧义任务默认直接开始（`confirm_before_start = false`）、
    /// 默认画质上限 `1080p`（单正片多档位视频唯一命中上限自动开下，全超限时回退最低档）以及重名询问（`DuplicatePolicy::Ask`）。
    /// 已保存的旧库设置保持不变。
    pub fn open_for_desktop(path: &Path) -> Result<Store, Error> {
        Self::open_with_desktop_defaults(path, true)
    }

    fn open_with_desktop_defaults(path: &Path, desktop_defaults: bool) -> Result<Store, Error> {
        let parent_dir = path.parent().filter(|d| !d.as_os_str().is_empty());
        if let Some(dir) = parent_dir {
            std::fs::create_dir_all(dir).map_err(io(crate::IoAction::Create, dir))?;
        }
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = File::create(&lock_path).map_err(io(crate::IoAction::Create, &lock_path))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::InUse(path.to_path_buf())),
            Err(TryLockError::Error(cause)) => {
                return Err(io(crate::IoAction::Lock, &lock_path)(cause));
            }
        }
        let lock = LockFile(lock);
        // 仅在取得跨进程单实例排他锁之后再收紧数据根目录与锁文件 DACL，避免副实例转交链接前无锁并发改写运行中目录树。
        if let Some(dir) = parent_dir {
            restrict_to_owner(dir)?;
        }
        restrict_to_owner(&lock_path)?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // 请求头里有明文的 Cookie、Authorization：删掉或换下来的内容随即覆盖，不留在空闲页里
        conn.pragma_update(None, "secure_delete", true)?;
        restrict_to_owner(path)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let mut store = Store {
            conn,
            path: Some(path.to_path_buf()),
            _lock: Some(lock),
        };
        store.migrate(desktop_defaults)?;
        Ok(store)
    }

    /// 文件存储的路径；内存里的存储为 None。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 内存里的存储，用于测试。
    pub fn in_memory() -> Result<Store, Error> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let mut store = Store {
            conn,
            path: None,
            _lock: None,
        };
        store.migrate(false)?;
        Ok(store)
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        Ok(self.conn.transaction()?)
    }

    fn migrate(&mut self, desktop_defaults: bool) -> Result<(), Error> {
        self.migrate_with(&MIGRATIONS, desktop_defaults)
    }

    fn migrate_with(
        &mut self,
        migrations: &[Migration],
        desktop_defaults: bool,
    ) -> Result<(), Error> {
        let raw_version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        let version = usize::try_from(raw_version)
            .map_err(|_| Error::Corrupt(format!("表结构版本 {raw_version} 不是非负数")))?;
        if version > migrations.len() {
            let restore_backup = self.path.as_deref().and_then(|db_path| {
                list_migration_backups(db_path)
                    .into_iter()
                    .find(|(v, _)| *v <= migrations.len())
                    .map(|(_, path)| path)
            });
            return Err(Error::NewerSchema {
                found: version,
                supported: migrations.len(),
                path: self.path.clone(),
                restore_backup,
            });
        }
        let upgrading_existing = version > 0 && version < migrations.len();
        if upgrading_existing && let Some(db_path) = self.path.as_deref() {
            backup_before_migration(&self.conn, db_path, version)?;
        }
        let tx = self.conn.transaction()?;
        let tx_version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if tx_version != raw_version {
            return Err(Error::Corrupt(format!(
                "表结构版本在迁移前发生变化：{raw_version} -> {tx_version}"
            )));
        }
        for migration in &migrations[version..] {
            migration(&tx)?;
        }
        if version == 0 {
            let initial_proxy = if desktop_defaults {
                Proxy::System
            } else {
                Settings::default().proxy
            };
            set_proxy(&tx, &initial_proxy)?;
        }
        if version == 0 && desktop_defaults {
            set_max_height(&tx, std::num::NonZeroU32::new(1080))?;
            set_on_duplicate(&tx, crate::DuplicatePolicy::Ask)?;
        }
        tx.pragma_update(None, "user_version", schema_version(migrations.len()))?;
        tx.commit()?;
        if upgrading_existing && let Some(db_path) = self.path.as_deref() {
            prune_old_backups(db_path, MAX_MIGRATION_BACKUPS);
        }
        Ok(())
    }
}

/// 读出一个任务的各列，顺序与 [`Row::read`] 一致。
const COLUMNS: &str = "id, kind, title, url, headers, preference, output_kind, mp4_path, hls_path, live, file_path, \
                       file_length, file_etag, file_last_modified, file_content_type, chunk_size, work_dir, status, \
                       error, failure, created_at, total, duration_ms, bytes, width, height, write_only, \
                       file_accepts_ranges, torrent_info_hash, torrent_root, torrent_seeding, cloud_provider, \
                       cloud_job, cloud_folder, cloud_root, cloud_user, cloud_before, web_extractor, web_video_id, \
                       web_video, web_audio, web_container, web_path, folder, ask, finished_at, active_ms, \
                       web_plugin, cookie_reason, source_page, auto_categorize, queue_pos, speed_limit, overwrite, \
                       renamed_from, sha256, md5, expected_checksum, audio_only, source_browser, batch_id, file_etag_origin, \
                       plugin_account, account_wait, web_saved_bytes, recording, segment_bytes, proxy,
                       hls_container, hls_subtitles, media_summary, scheduled_at, torrent_sequential, torrent_first_last, \
                       hls_clip_start_ms, hls_clip_end_ms, failure_detail, live_options, flv_live, flv_segments, \
                       web_subtitles, web_subtitle_delivery, cloud_plugin";

/// 种子 `info_hash`（信息哈希的十六进制，小写）所在的任务：BT 任务，或来源是它、还没定下的任务；没有时为 None。
pub fn task_with_torrent(tx: &Transaction<'_>, info_hash: &str) -> Result<Option<TaskId>, Error> {
    Ok(tx
        .query_row(
            "SELECT id FROM task WHERE torrent_info_hash = ?1",
            [info_hash],
            |row| row.get(0),
        )
        .optional()?
        .map(TaskId))
}

/// `plugin` 表的一行：一个装上的、等着装的或 0.5.x 带过来待定的插件。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PluginRow {
    pub id: String,
    pub state: RowState,
    pub source: PluginSource,
    /// 在用的版本与它的版本目录（见 [`solen_plugin::Home::slot_dir`]）：只在装好了时有
    pub installed: Option<Slot>,
    /// 留着的上一版：只在装好了时可能有
    pub previous: Option<Slot>,
    /// 在用的那一版出自哪个提交（仓库与 GitHub 的）
    pub commit: Option<String>,
    /// 换回上一版时换下的版本：自动更新不再装它
    pub skipped: Option<String>,
    pub enabled: bool,
    pub auto_update: bool,
    /// 已授予的权限
    pub permissions: Vec<Permission>,
    /// 设置项的值（JSON 对象）
    pub settings: BTreeMap<String, serde_json::Value>,
    /// 装（或记下待装）的时刻，Unix 秒：任意主机的认领与重合主机的默认选择按它排先后
    pub installed_at: i64,
}

/// 一个装好的版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub version: String,
    /// 版本目录的名字
    pub dir: String,
}

/// 插件在表里的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowState {
    /// 0.5.x 带过来的、还不知道装没装过（见 `crate::legacy`）
    Legacy,
    /// 等着从仓库装
    Pending,
    /// 装好了
    Installed,
}

/// 读出 `plugin` 表的各行，按装的先后（同一时刻按编号）。
pub(crate) fn plugins(tx: &Transaction<'_>) -> Result<Vec<PluginRow>, Error> {
    let mut statement = tx.prepare(
        "SELECT id, state, source, repository, channel, tag, path, version, commit_hash, slot, previous_version,
                previous_slot, skipped, enabled, auto_update, permissions, settings, installed_at
         FROM plugin ORDER BY installed_at, id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ),
            (
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, bool>(13)?,
                row.get::<_, bool>(14)?,
                row.get::<_, String>(15)?,
                row.get::<_, String>(16)?,
                row.get::<_, i64>(17)?,
            ),
        ))
    })?;
    let mut read = Vec::new();
    for row in rows {
        let (
            (id, state, source, repository, channel, tag, path),
            (
                version,
                commit,
                slot,
                previous_version,
                previous_slot,
                skipped,
                enabled,
                auto_update,
                permissions,
                settings,
                at,
            ),
        ) = row?;
        let corrupt = |what: &str| Error::Corrupt(format!("插件 {id} 的{what}"));
        let state = match state.as_str() {
            "legacy" => RowState::Legacy,
            "pending" => RowState::Pending,
            "installed" => RowState::Installed,
            _ => return Err(corrupt("状态")),
        };
        let source = match (source.as_str(), repository, channel, tag, path) {
            ("repo", Some(repository), Some(channel), None, None) => PluginSource::Repo {
                repository,
                channel,
            },
            ("github", Some(repository), None, Some(tag), Some(path)) => PluginSource::GitHub {
                repository,
                tag,
                path,
            },
            ("local", None, None, None, Some(dir)) => PluginSource::Local {
                dir: PathBuf::from(dir),
            },
            _ => return Err(corrupt("来源")),
        };
        let slot_of = |version: Option<String>, dir: Option<String>| match (version, dir) {
            (Some(version), Some(dir)) => Ok(Some(Slot { version, dir })),
            (None, None) => Ok(None),
            _ => Err(corrupt("版本")),
        };
        let permissions: Vec<Permission> =
            serde_json::from_str(&permissions).map_err(|_| corrupt("权限"))?;
        let settings: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&settings).map_err(|_| corrupt("设置项"))?;
        read.push(PluginRow {
            installed: slot_of(version, slot)?,
            previous: slot_of(previous_version, previous_slot)?,
            id,
            state,
            source,
            commit,
            skipped,
            enabled,
            auto_update,
            permissions,
            settings,
            installed_at: at,
        });
    }
    Ok(read)
}

/// 写进（没有时插入、有时整行换掉）插件 `row`；表上的 CHECK 核对状态、来源与版本各列的搭配。本地目录不是 UTF-8
/// 时报 [`Error::InvalidInput`]。
pub(crate) fn put_plugin(tx: &Transaction<'_>, row: &PluginRow) -> Result<(), Error> {
    let state = match row.state {
        RowState::Legacy => "legacy",
        RowState::Pending => "pending",
        RowState::Installed => "installed",
    };
    let (source, repository, channel, tag, path) = match &row.source {
        PluginSource::Repo {
            repository,
            channel,
        } => (
            "repo",
            Some(repository.as_str()),
            Some(channel.as_str()),
            None,
            None,
        ),
        PluginSource::GitHub {
            repository,
            tag,
            path,
        } => (
            "github",
            Some(repository.as_str()),
            None,
            Some(tag.as_str()),
            Some(path.clone()),
        ),
        PluginSource::Local { dir } => ("local", None, None, None, Some(utf8(dir)?)),
    };
    let permissions = serde_json::to_string(&row.permissions).expect("JSON 值总能写成文字");
    let settings = serde_json::to_string(&row.settings).expect("JSON 值总能写成文字");
    tx.execute(
        "INSERT INTO plugin (id, state, source, repository, channel, tag, path, version, commit_hash, slot,
                             previous_version, previous_slot, skipped, enabled, auto_update, permissions, settings,
                             installed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT (id) DO UPDATE SET state = excluded.state, source = excluded.source,
             repository = excluded.repository, channel = excluded.channel, tag = excluded.tag, path = excluded.path,
             version = excluded.version, commit_hash = excluded.commit_hash, slot = excluded.slot,
             previous_version = excluded.previous_version, previous_slot = excluded.previous_slot,
             skipped = excluded.skipped, enabled = excluded.enabled, auto_update = excluded.auto_update,
             permissions = excluded.permissions, settings = excluded.settings, installed_at = excluded.installed_at",
        params![
            row.id,
            state,
            source,
            repository,
            channel,
            tag,
            path,
            row.installed.as_ref().map(|slot| &slot.version),
            row.commit,
            row.installed.as_ref().map(|slot| &slot.dir),
            row.previous.as_ref().map(|slot| &slot.version),
            row.previous.as_ref().map(|slot| &slot.dir),
            row.skipped,
            row.enabled,
            row.auto_update,
            permissions,
            settings,
            row.installed_at,
        ],
    )?;
    Ok(())
}

/// 删掉插件 `id` 的记录（指向它的 `site_plugin`、`plugin_instance`、`isolated_favorite` 级联删除，并同步清理追更与拆开记忆）。
pub(crate) fn delete_plugin(tx: &Transaction<'_>, id: &str) -> Result<(), Error> {
    crate::video_store::cleanup_plugin_video_data(tx, id)?;
    tx.execute("DELETE FROM plugin WHERE id = ?1", [id])?;
    Ok(())
}

/// 读出 `site_plugin` 表：重合的主机（主机模式的写法）用哪个插件。
pub(crate) fn site_plugins(tx: &Transaction<'_>) -> Result<BTreeMap<String, String>, Error> {
    let mut stmt = tx.prepare("SELECT host, plugin FROM site_plugin")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (host, plugin) = row?;
        out.insert(host, plugin);
    }
    Ok(out)
}

/// 把 `site_plugin` 表整个换成 `sites`；指向表里没有的插件时违反外键。
pub(crate) fn set_site_plugins(
    tx: &Transaction<'_>,
    sites: &BTreeMap<String, String>,
) -> Result<(), Error> {
    tx.execute("DELETE FROM site_plugin", [])?;
    let mut insert = tx.prepare("INSERT INTO site_plugin (host, plugin) VALUES (?1, ?2)")?;
    for (host, plugin) in sites {
        insert.execute(params![host, plugin])?;
    }
    Ok(())
}

/// `plugin_repo` 表的一行：用户额外添加的第三方插件仓库。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginRepoRow {
    pub repository: String,
    pub added_at: i64,
}

/// 读出用户额外添加的插件仓库，按添加先后（同一时刻按名称）。
pub(crate) fn plugin_repos(tx: &Transaction<'_>) -> Result<Vec<PluginRepoRow>, Error> {
    let mut stmt =
        tx.prepare("SELECT repository, added_at FROM plugin_repo ORDER BY added_at, repository")?;
    let rows = stmt.query_map([], |row| {
        Ok(PluginRepoRow {
            repository: row.get(0)?,
            added_at: row.get(1)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 添加一个第三方插件仓库（按主键查重）。
pub(crate) fn add_plugin_repo(
    tx: &Transaction<'_>,
    repository: &str,
    added_at: i64,
) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO plugin_repo (repository, added_at) VALUES (?1, ?2)",
        params![repository, added_at],
    )?;
    Ok(())
}

/// 移除一个第三方插件仓库（按不区分 ASCII 大小写匹配）；删掉了返回 `true`。
pub(crate) fn remove_plugin_repo(tx: &Transaction<'_>, repository: &str) -> Result<bool, Error> {
    let deleted = tx.execute(
        "DELETE FROM plugin_repo WHERE lower(repository) = lower(?1)",
        [repository],
    )?;
    Ok(deleted > 0)
}

struct RawPluginAccountRow {
    account_id: String,
    name: String,
    handle: Option<String>,
    detail: Option<String>,
    detail_i18n: String,
    is_default: bool,
    state: String,
    logged_in_at: i64,
}

fn read_plugin_account_row(
    plugin_col: &str,
    raw: RawPluginAccountRow,
) -> Result<PluginAccountInfo, Error> {
    let corrupt = |what: &str| Error::Corrupt(format!("插件 {plugin_col} 账号的{what}"));
    solen_plugin::validate_account_id(&raw.account_id).map_err(|_| corrupt("编号"))?;
    let state = PluginAccountState::parse(&raw.state).ok_or_else(|| corrupt("状态"))?;
    let detail_i18n: solen_plugin::Translations =
        serde_json::from_str(&raw.detail_i18n).map_err(|_| corrupt("多语言说明"))?;
    Ok(PluginAccountInfo {
        account_id: raw.account_id,
        name: raw.name,
        handle: raw.handle,
        detail: raw.detail,
        detail_i18n,
        is_default: raw.is_default,
        state,
        logged_in_at: raw.logged_in_at,
    })
}

/// 读取插件 `plugin` 的已登录账号列表（默认账号在前，其次按登录时刻从新到旧）。
pub(crate) fn plugin_accounts(
    tx: &Transaction<'_>,
    plugin: &str,
) -> Result<Vec<PluginAccountInfo>, Error> {
    let mut stmt = tx.prepare(
        "SELECT account_id, name, handle, detail, detail_i18n, is_default, state, logged_in_at
         FROM plugin_account
         WHERE plugin = ?1
         ORDER BY is_default DESC, logged_in_at DESC, account_id ASC",
    )?;
    let rows = stmt.query_map([plugin], |row| {
        Ok(RawPluginAccountRow {
            account_id: row.get(0)?,
            name: row.get(1)?,
            handle: row.get(2)?,
            detail: row.get(3)?,
            detail_i18n: row.get(4)?,
            is_default: row.get(5)?,
            state: row.get(6)?,
            logged_in_at: row.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(read_plugin_account_row(plugin, row?)?);
    }
    Ok(out)
}

/// 读取全部插件的已登录账号列表，按插件编号分组。
pub(crate) fn all_plugin_accounts(
    tx: &Transaction<'_>,
) -> Result<BTreeMap<String, Vec<PluginAccountInfo>>, Error> {
    let mut stmt = tx.prepare(
        "SELECT plugin, account_id, name, handle, detail, detail_i18n, is_default, state, logged_in_at
         FROM plugin_account
         ORDER BY plugin ASC, is_default DESC, logged_in_at DESC, account_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            RawPluginAccountRow {
                account_id: row.get(1)?,
                name: row.get(2)?,
                handle: row.get(3)?,
                detail: row.get(4)?,
                detail_i18n: row.get(5)?,
                is_default: row.get(6)?,
                state: row.get(7)?,
                logged_in_at: row.get(8)?,
            },
        ))
    })?;
    let mut out: BTreeMap<String, Vec<PluginAccountInfo>> = BTreeMap::new();
    for row in rows {
        let (plugin, raw) = row?;
        let info = read_plugin_account_row(&plugin, raw)?;
        out.entry(plugin).or_default().push(info);
    }
    Ok(out)
}

pub(crate) fn default_active_plugin_account(
    tx: &Transaction<'_>,
    plugin: &str,
) -> Result<Option<String>, Error> {
    Ok(tx
        .query_row(
            "SELECT account_id FROM plugin_account
             WHERE plugin = ?1 AND is_default = 1 AND state = 'active'",
            [plugin],
            |row| row.get(0),
        )
        .optional()?)
}

/// 写入或更新登录成功的插件账号元数据，并按发起入口（`from_plugin_detail`）维护单默认账号不变量；返回本次账号是否成为默认账号。
pub(crate) fn upsert_plugin_account(
    tx: &Transaction<'_>,
    plugin: &str,
    meta: &solen_plugin::AccountMeta,
    from_plugin_detail: bool,
    logged_in_at: i64,
) -> Result<bool, Error> {
    solen_plugin::validate_account_id(&meta.id).map_err(Error::InvalidInput)?;
    let current_default: Option<(String, String)> = tx
        .query_row(
            "SELECT account_id, state FROM plugin_account WHERE plugin = ?1 AND is_default = 1",
            [plugin],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let make_default = match current_default {
        None => true,
        Some((ref def_id, _)) if def_id == &meta.id => true,
        Some(_) if from_plugin_detail => true,
        Some((_, ref def_state)) => def_state != "active",
    };
    if make_default {
        tx.execute(
            "UPDATE plugin_account SET is_default = 0
             WHERE plugin = ?1 AND is_default = 1 AND account_id != ?2",
            params![plugin, meta.id],
        )?;
    }
    let detail_i18n = to_json(&meta.detail_i18n);
    tx.execute(
        "INSERT INTO plugin_account (plugin, account_id, name, handle, detail, detail_i18n, is_default, state, logged_in_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8)
         ON CONFLICT (plugin, account_id) DO UPDATE SET
             name = excluded.name,
             handle = excluded.handle,
             detail = excluded.detail,
             detail_i18n = excluded.detail_i18n,
             is_default = excluded.is_default,
             state = 'active',
             logged_in_at = excluded.logged_in_at",
        params![
            plugin,
            meta.id,
            meta.name,
            meta.handle,
            meta.detail,
            detail_i18n,
            make_default,
            logged_in_at,
        ],
    )?;
    Ok(make_default)
}

/// 将已登录账号 `(plugin, account_id)` 切换为默认账号。
pub(crate) fn set_default_plugin_account(
    tx: &Transaction<'_>,
    plugin: &str,
    account_id: &str,
) -> Result<(), Error> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM plugin_account WHERE plugin = ?1 AND account_id = ?2",
            params![plugin, account_id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(Error::InvalidInput(format!(
            "插件 {plugin} 没有已登录账号 {account_id}"
        )));
    }
    tx.execute(
        "UPDATE plugin_account SET is_default = 0 WHERE plugin = ?1 AND is_default = 1",
        [plugin],
    )?;
    tx.execute(
        "UPDATE plugin_account SET is_default = 1 WHERE plugin = ?1 AND account_id = ?2",
        params![plugin, account_id],
    )?;
    Ok(())
}

/// 将已登录账号 `(plugin, account_id)` 标记为 `expired`；实际发生了状态变化时返回 `true`。
pub(crate) fn mark_plugin_account_expired(
    tx: &Transaction<'_>,
    plugin: &str,
    account_id: &str,
) -> Result<bool, Error> {
    let changed = tx.execute(
        "UPDATE plugin_account SET state = 'expired'
         WHERE plugin = ?1 AND account_id = ?2 AND state != 'expired'",
        params![plugin, account_id],
    )?;
    Ok(changed > 0)
}

/// 删除已退登的 `(plugin, account_id)` 元数据行、在剩余账号中顺位提升新默认账号，并将绑定该账号的未完成任务的
/// `web_saved_bytes` 更新为宿主私有 `verified/` 中保留的已核验轨字节数（其余清零），返回进度发生变更的任务。
pub(crate) fn logout_plugin_account(
    tx: &Transaction<'_>,
    plugin: &str,
    account_id: &str,
    verified_bytes: &HashMap<TaskId, u64>,
) -> Result<Vec<Task>, Error> {
    let was_default: Option<bool> = tx
        .query_row(
            "SELECT is_default FROM plugin_account WHERE plugin = ?1 AND account_id = ?2",
            params![plugin, account_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(was_default) = was_default else {
        return Err(Error::InvalidInput(format!(
            "插件 {plugin} 没有已登录账号 {account_id}"
        )));
    };
    tx.execute(
        "DELETE FROM plugin_account WHERE plugin = ?1 AND account_id = ?2",
        params![plugin, account_id],
    )?;
    if was_default {
        let next_default: Option<String> = tx
            .query_row(
                "SELECT account_id FROM plugin_account
                 WHERE plugin = ?1
                 ORDER BY CASE WHEN state = 'active' THEN 0 ELSE 1 END,
                          logged_in_at DESC,
                          account_id ASC
                 LIMIT 1",
                [plugin],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(next_id) = next_default {
            tx.execute(
                "UPDATE plugin_account SET is_default = 1 WHERE plugin = ?1 AND account_id = ?2",
                params![plugin, next_id],
            )?;
        }
    }
    let affected_ids: Vec<TaskId> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM task
             WHERE kind = 'web' AND web_plugin = ?1 AND plugin_account = ?2
               AND status NOT IN ('done', 'discard-unfinished')",
        )?;
        let rows = stmt.query_map(params![plugin, account_id], |row| row.get(0).map(TaskId))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut updated_tasks = Vec::new();
    for tid in affected_ids {
        let keep = i64::try_from(verified_bytes.get(&tid).copied().unwrap_or(0))
            .expect("已核验字节数远小于 i64::MAX");
        let changed = tx.execute(
            "UPDATE task SET web_saved_bytes = ?2 WHERE id = ?1 AND web_saved_bytes != ?2",
            params![tid.0, keep],
        )?;
        if changed > 0
            && let Some(task) = get(tx, tid)?
        {
            updated_tasks.push(task);
        }
    }
    Ok(updated_tasks)
}

/// 任务在表里各种类特有的列与任务目录的值（种类为 [`Columns::kind`]，只属于别的种类的列为 None：表上的 CHECK 按
/// 种类核对），由 [`settle_with`] 写进表。
struct Columns<'a> {
    kind: &'static str,
    preference: Option<String>,
    output_kind: Option<&'static str>,
    mp4: Option<String>,
    hls: Option<String>,
    live: Option<bool>,
    audio_only: bool,
    hls_container: &'static str,
    hls_subtitles: &'static str,
    hls_clip_start_ms: Option<i64>,
    hls_clip_end_ms: Option<i64>,
    live_options: Option<String>,
    flv_live: bool,
    file_path: Option<String>,
    file_length: Option<i64>,
    file_accepts_ranges: Option<bool>,
    file_etag: Option<&'a str>,
    file_etag_origin: Option<&'a str>,
    file_last_modified: Option<&'a str>,
    file_content_type: Option<&'a str>,
    chunk_size: Option<i64>,
    info_hash: Option<&'a str>,
    torrent_root: Option<String>,
    /// 新的续传数据还没有已有的块，可信
    torrent_trusted: Option<bool>,
    /// 还在下，不做种
    torrent_seeding: Option<bool>,
    cloud_provider: Option<&'static str>,
    cloud_plugin: Option<&'a str>,
    cloud_user: Option<&'a str>,
    cloud_job: Option<&'a str>,
    cloud_before: Option<String>,
    cloud_folder: Option<String>,
    cloud_root: Option<String>,
    web_extractor: Option<&'a str>,
    web_video_id: Option<&'a str>,
    web_video: Option<String>,
    web_audio: Option<String>,
    web_container: Option<&'static str>,
    web_path: Option<String>,
    web_plugin: Option<&'a str>,
    web_subtitles: Option<String>,
    web_subtitle_delivery: Option<&'static str>,
    work_dir: Option<String>,
}

impl<'a> Columns<'a> {
    /// 定下了的任务 `spec`、任务目录 `work_dir` 的各列。路径不是 UTF-8、不是（以文件名结尾的）绝对路径，网页视频没选
    /// 视频也没选音频、没有任务目录或没有插件编号，文件大小超出范围时报 [`Error::InvalidInput`]。
    fn of(spec: &'a TaskSpec, work_dir: Option<&Path>) -> Result<Columns<'a>, Error> {
        if let Some(dir) = work_dir
            && !dir.is_absolute()
        {
            return Err(Error::InvalidInput(format!(
                "任务目录不是绝对路径：{}",
                dir.display()
            )));
        }
        let mut columns = Columns {
            kind: kind_code(&spec.kind),
            preference: None,
            output_kind: None,
            mp4: None,
            hls: None,
            live: None,
            audio_only: false,
            hls_container: "mp4",
            hls_subtitles: "embed",
            hls_clip_start_ms: None,
            hls_clip_end_ms: None,
            live_options: None,
            flv_live: false,
            file_path: None,
            file_length: None,
            file_accepts_ranges: None,
            file_etag: None,
            file_etag_origin: None,
            file_last_modified: None,
            file_content_type: None,
            chunk_size: None,
            info_hash: None,
            torrent_root: None,
            torrent_trusted: None,
            torrent_seeding: None,
            cloud_provider: None,
            cloud_plugin: None,
            cloud_user: None,
            cloud_job: None,
            cloud_before: None,
            cloud_folder: None,
            cloud_root: None,
            web_extractor: None,
            web_video_id: None,
            web_video: None,
            web_audio: None,
            web_container: None,
            web_path: None,
            web_plugin: None,
            web_subtitles: None,
            web_subtitle_delivery: None,
            work_dir: work_dir.map(utf8).transpose()?,
        };
        match &spec.kind {
            Kind::Pending(_) => unreachable!("还没定下的任务由 insert_pending 建，不经这里"),
            Kind::Hls(hls) => {
                if hls.audio_only
                    && !matches!(hls.output, OutputSpec::Mp4(_) | OutputSpec::Matroska(_))
                {
                    return Err(Error::InvalidInput("仅音频任务不能输出本地 HLS".to_owned()));
                }
                let cols = output_columns(&hls.output)?;
                columns.preference = Some(to_json(&hls.preference));
                columns.output_kind = Some(cols.kind);
                columns.mp4 = cols.mp4;
                columns.hls = cols.hls;
                columns.live = Some(hls.live);
                columns.audio_only = hls.audio_only;
                columns.hls_container = cols.container;
                columns.hls_subtitles = hls.subtitles.code();
                if let Some(clip) = hls.clip {
                    if hls.live {
                        return Err(Error::InvalidInput("直播任务不支持时间段裁切".to_owned()));
                    }
                    if clip.is_empty() {
                        return Err(Error::InvalidInput("裁切终点必须晚于起点".to_owned()));
                    }
                    columns.hls_clip_start_ms = Some(
                        i64::try_from(clip.start_ms())
                            .map_err(|_| Error::InvalidInput("裁切起点超出范围".to_owned()))?,
                    );
                    columns.hls_clip_end_ms = clip
                        .end_ms()
                        .map(|ms| {
                            i64::try_from(ms)
                                .map_err(|_| Error::InvalidInput("裁切终点超出范围".to_owned()))
                        })
                        .transpose()?;
                }
                if hls.live {
                    hls.live_options.validate()?;
                    if !hls.live_options.is_default() {
                        columns.live_options = Some(to_json(&hls.live_options));
                    }
                } else if !hls.live_options.is_default() {
                    return Err(Error::InvalidInput("点播任务不支持直播录制选项".to_owned()));
                }
            }
            Kind::FlvLive(flv) => {
                if flv.max_duration_secs == Some(0) {
                    return Err(Error::InvalidInput("最大录制时长必须大于 0 秒".to_owned()));
                }
                columns.preference = Some(to_json(
                    &StoredPreference::try_from(&hs_m3u8_core::hls::Preference::default())
                        .expect("默认偏好总是可存"),
                ));
                columns.output_kind = Some("mp4");
                columns.mp4 = Some(named_utf8(&flv.path)?);
                columns.live = Some(true);
                columns.hls_container = flv.container.code();
                columns.flv_live = true;
                let live_opts = crate::LiveRecordOptions {
                    start: crate::LiveStartMode::LiveEdge,
                    max_duration_secs: flv.max_duration_secs,
                };
                if !live_opts.is_default() {
                    columns.live_options = Some(to_json(&live_opts));
                }
            }
            Kind::File(file) => {
                columns.file_path = Some(named_utf8(&file.path)?);
                // 服务器报的，可能大得离谱
                columns.file_length = file
                    .expected
                    .length
                    .map(|length| {
                        i64::try_from(length).map_err(|_| {
                            Error::InvalidInput(format!("服务器报的文件大小 {length} 字节超出范围"))
                        })
                    })
                    .transpose()?;
                columns.file_accepts_ranges = Some(file.expected.accepts_ranges);
                columns.file_etag = file.expected.etag.as_deref();
                columns.file_etag_origin = file.expected.etag_origin.as_deref();
                columns.file_last_modified = file.expected.last_modified.as_deref();
                columns.file_content_type = file.expected.content_type.as_deref();
                columns.chunk_size = stored_chunk_size(file.chunk_size)?;
            }
            Kind::Torrent(torrent) => {
                columns.info_hash = Some(torrent.info_hash.as_str());
                columns.torrent_root = Some(named_utf8(&torrent.root)?);
                columns.torrent_trusted = Some(true);
                columns.torrent_seeding = Some(false);
            }
            Kind::Cloud(cloud) => {
                if !cloud.folder.is_absolute() {
                    return Err(Error::InvalidInput(format!(
                        "保存目录不是绝对路径：{}",
                        cloud.folder.display()
                    )));
                }
                columns.cloud_provider = Some(provider_code(cloud.provider));
                columns.cloud_plugin = cloud.plugin.as_deref();
                columns.cloud_user = Some(cloud.user.as_str());
                columns.cloud_job = cloud.job.as_deref();
                columns.cloud_before = cloud.before.as_ref().map(to_json);
                columns.cloud_folder = Some(utf8(&cloud.folder)?);
                columns.cloud_root = cloud.root.as_deref().map(named_utf8).transpose()?;
            }
            Kind::Web(web) => {
                if web.video.is_none() && web.audio.is_none() {
                    return Err(Error::InvalidInput("网页视频没选视频也没选音频".to_owned()));
                }
                if work_dir.is_none() {
                    return Err(Error::InvalidInput("网页视频要有任务目录".to_owned()));
                }
                if web.plugin.is_empty() {
                    return Err(Error::InvalidInput("网页视频没有插件的编号".to_owned()));
                }
                let format = |key: &Option<FormatKey>| {
                    key.as_ref().map(|key| to_json(&StoredFormat::from(key)))
                };
                columns.web_extractor = Some(web.extractor.as_str());
                columns.web_video_id = Some(web.video_id.as_str());
                columns.web_video = format(&web.video);
                columns.web_audio = format(&web.audio);
                columns.web_container = Some(container_code(web.container));
                columns.web_path = Some(named_utf8(&web.path)?);
                columns.web_plugin = Some(web.plugin.as_str());
                columns.web_subtitles =
                    (!web.subtitles.is_empty()).then(|| to_json(&web.subtitles));
                columns.web_subtitle_delivery = Some(web.subtitle_delivery.code());
            }
        }
        Ok(columns)
    }

    /// 占用的路径：输出与任务目录。
    fn paths(&self) -> impl Iterator<Item = &String> {
        [
            &self.mp4,
            &self.hls,
            &self.file_path,
            &self.torrent_root,
            &self.cloud_root,
            &self.web_path,
            &self.work_dir,
        ]
        .into_iter()
        .flatten()
    }

    /// 占用的路径都不在 `taken`（别的任务占用的路径的比较键）里；有在的时报 [`Error::PathTaken`]。
    fn free(&self, taken: &HashSet<String>) -> Result<(), Error> {
        match self
            .paths()
            .find(|path| taken.contains(&naming::path_key(path)))
        {
            Some(path) => Err(Error::PathTaken(path.into())),
            None => Ok(()),
        }
    }
}

/// 要建的还没定下的任务（[`insert_pending`]）。
pub struct NewPending<'a> {
    pub title: &'a str,
    pub url: &'a Url,
    pub headers: &'a [(String, String)],
    /// 保存目录，绝对路径
    pub folder: &'a Path,
    /// 是否按设置「按类型分目录」自动归入子目录
    pub auto_categorize: bool,
    /// 可选来源网页地址
    pub source_page: Option<&'a Url>,
    /// 可选来源浏览器（从浏览器扩展交接时记录）
    pub source_browser: Option<BrowserKind>,
    /// 来源是磁力链接或种子文件时：种子的编号（信息哈希的十六进制，小写），与已到手的续传数据（种子文件转成的；
    /// 磁力链接还没取到时为 None）
    pub torrent: Option<(&'a str, Option<&'a [u8]>)>,
    /// `browse` 同插件地址预绑定的插件账号编号（其余入口为 None）
    pub plugin_account: Option<&'a str>,
}

/// 新建还没定下的任务，状态为准备中；返回分配的编号。保存目录不是绝对路径或不是 UTF-8 时报
/// [`Error::InvalidInput`]，种子已在别的任务里时报 [`Error::TorrentTaken`]。
pub fn insert_pending(
    tx: &Transaction<'_>,
    pending: &NewPending<'_>,
    created_at: i64,
) -> Result<TaskId, Error> {
    insert_pending_with_batch(tx, pending, None, created_at)
}

/// 新建归属于可选批次 `batch_id` 的待确定任务，状态为准备中，并按调用顺序分配递增 `queue_pos`。
pub fn insert_pending_with_batch(
    tx: &Transaction<'_>,
    pending: &NewPending<'_>,
    batch_id: Option<crate::BatchId>,
    created_at: i64,
) -> Result<TaskId, Error> {
    if !pending.folder.is_absolute() {
        return Err(Error::InvalidInput(format!(
            "保存目录不是绝对路径：{}",
            pending.folder.display()
        )));
    }
    if let Some(acc) = pending.plugin_account {
        solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
    }
    let (info_hash, resume) = pending.torrent.unzip();
    if let Some(info_hash) = info_hash
        && let Some(existing) = task_with_torrent(tx, info_hash)?
    {
        return Err(Error::TorrentTaken(existing));
    }
    let next_pos: i64 = tx.query_row(
        "SELECT COALESCE(MAX(queue_pos), 0) + ?1 FROM task",
        [QUEUE_STEP],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO task (kind, title, url, headers, source_page, source_browser, folder, auto_categorize, torrent_info_hash,
                           pending_torrent, plugin_account, status, created_at, queue_pos, batch_id)
         VALUES ('pending', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'preparing', ?11, ?12, ?13)",
        params![
            pending.title,
            pending.url.as_str(),
            to_json(&pending.headers),
            pending.source_page.map(Url::as_str),
            pending.source_browser.map(BrowserKind::code),
            utf8(pending.folder)?,
            pending.auto_categorize,
            info_hash,
            resume.flatten(),
            pending.plugin_account,
            created_at,
            next_pos,
            batch_id.map(|b| b.0),
        ],
    )?;
    Ok(TaskId(tx.last_insert_rowid()))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredVideo {
    url: String,
    headers: Vec<(String, String)>,
    label: Option<String>,
    frame_id: Option<u64>,
}

pub(crate) fn set_browser_videos(
    tx: &Transaction<'_>,
    id: TaskId,
    videos: &[crate::BrowserVideo],
) -> Result<(), Error> {
    let items = videos
        .iter()
        .map(|video| StoredVideo {
            url: video.url.to_string(),
            headers: video.headers.clone(),
            label: video.label.clone(),
            frame_id: video.frame_id,
        })
        .collect::<Vec<_>>();
    if tx.execute(
        "UPDATE task SET browser_videos = ?2 WHERE id = ?1",
        params![id.0, to_json(&items)],
    )? != 1
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

pub(crate) fn browser_videos(
    tx: &Transaction<'_>,
    id: TaskId,
) -> Result<Option<Vec<crate::BrowserVideo>>, Error> {
    let json: Option<String> = tx.query_row(
        "SELECT browser_videos FROM task WHERE id = ?1",
        [id.0],
        |row| row.get(0),
    )?;
    json.map(|value| {
        let items: Vec<StoredVideo> = serde_json::from_str(&value)
            .map_err(|error| Error::Corrupt(format!("浏览器选片记录无效：{error}")))?;
        items
            .into_iter()
            .map(|item| {
                Ok(crate::BrowserVideo {
                    url: Url::parse(&item.url)
                        .map_err(|error| Error::Corrupt(format!("浏览器视频地址无效：{error}")))?,
                    headers: item.headers,
                    label: item.label,
                    frame_id: item.frame_id,
                })
            })
            .collect()
    })
    .transpose()
}

/// 定下任务时的附加选项。
#[derive(Default)]
pub struct SettleOptions<'a> {
    /// 定下后进入排队（`Status::Queued`）而非直接运行
    pub queued: bool,
    /// 用户在重名询问中选择了覆盖已有磁盘输出（仅允许覆盖已完成旧任务或磁盘已有文件，不允许冲突未完成任务）
    pub overwrite: bool,
    /// 自动编号避开重名时的原始名称
    pub renamed_from: Option<&'a str>,
    /// 网页视频任务定稿时固化写入的插件账号编号（非网页视频任务自动置 NULL）
    pub plugin_account: Option<&'a str>,
}

/// 把还没定下的任务 `id` 定下为 `spec`（默认直接运行，不覆盖）。
#[cfg(test)]
pub fn settle(
    tx: &Transaction<'_>,
    id: TaskId,
    spec: &TaskSpec,
    work_dir: Option<&Path>,
    resume: Option<&[u8]>,
) -> Result<(), Error> {
    settle_with(tx, id, spec, work_dir, resume, SettleOptions::default())
}

/// 把还没定下的任务 `id` 定下为 `spec`，支持排队、覆盖与记录重名原名。
pub fn settle_with(
    tx: &Transaction<'_>,
    id: TaskId,
    spec: &TaskSpec,
    work_dir: Option<&Path>,
    resume: Option<&[u8]>,
    options: SettleOptions<'_>,
) -> Result<(), Error> {
    let columns = Columns::of(spec, work_dir)?;
    if let Some(info_hash) = columns.info_hash
        && let Some(existing) = task_with_torrent(tx, info_hash)?
        && existing != id
    {
        return Err(Error::TorrentTaken(existing));
    }
    let taken = if options.overwrite {
        taken_active_except(tx, Some(id))?
    } else {
        taken_except(tx, Some(id))?
    };
    columns.free(&taken)?;
    let status = if options.queued { "queued" } else { "running" };
    // 保留 insert_pending 已分配的排队位置，保证按添加顺序排队及准备中暂停再继续回到原位；
    // 仅当原位置为空或 <= 0 时才分配新的队尾位置
    let fallback_pos: i64 = tx.query_row(
        "SELECT COALESCE(MAX(queue_pos), 0) + ?1 FROM task WHERE id != ?2",
        params![QUEUE_STEP, id.0],
        |row| row.get(0),
    )?;
    let plugin_account = match &spec.kind {
        Kind::Web(_) | Kind::Cloud(_) => {
            if let Some(acc) = options.plugin_account {
                solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
            }
            options.plugin_account
        }
        _ => None,
    };
    let settled = tx.execute(
        "UPDATE task SET kind = ?2, title = ?3, url = ?4, headers = ?5, source_page = COALESCE(?6, source_page),
                         preference = ?7, output_kind = ?8,
                         mp4_path = ?9, hls_path = ?10, live = ?11, file_path = ?12, file_length = ?13,
                         file_etag = ?14, file_last_modified = ?15, file_content_type = ?16, chunk_size = ?17,
                         work_dir = ?18, file_accepts_ranges = ?19, torrent_info_hash = ?20, torrent_root = ?21,
                         torrent_resume = ?22, torrent_trusted = ?23, torrent_seeding = ?24, cloud_provider = ?25,
                         cloud_job = ?26, cloud_folder = ?27, cloud_root = ?28, cloud_user = ?29,
                         cloud_before = ?30, web_extractor = ?31, web_video_id = ?32, web_video = ?33,
                         web_audio = ?34, web_container = ?35, web_path = ?36, web_plugin = ?37,
                         status = ?38, error = NULL, failure = NULL, failure_detail = NULL, cookie_reason = NULL, folder = NULL, ask = NULL,
                         account_wait = NULL, pending_torrent = NULL,
                         queue_pos = CASE WHEN queue_pos > 0 THEN queue_pos ELSE ?39 END,
                         overwrite = ?40, renamed_from = ?41, audio_only = ?42,
                         source_browser = COALESCE(?43, source_browser), file_etag_origin = ?44,
                         plugin_account = ?45, browser_videos = NULL, reselect_video = 0,
                         hls_container = ?46, hls_subtitles = ?47,
                         hls_clip_start_ms = ?48, hls_clip_end_ms = ?49,
                         live_options = ?50, flv_live = ?51, flv_segments = NULL,
                         web_subtitles = ?52, web_subtitle_delivery = ?53, cloud_plugin = ?54
         WHERE id = ?1 AND kind = 'pending'",
        params![
            id.0,
            columns.kind,
            spec.title,
            spec.url.as_str(),
            to_json(&spec.headers),
            spec.source_page.as_ref().map(Url::as_str),
            columns.preference,
            columns.output_kind,
            columns.mp4,
            columns.hls,
            columns.live,
            columns.file_path,
            columns.file_length,
            columns.file_etag,
            columns.file_last_modified,
            columns.file_content_type,
            columns.chunk_size,
            columns.work_dir,
            columns.file_accepts_ranges,
            columns.info_hash,
            columns.torrent_root,
            resume,
            columns.torrent_trusted,
            columns.torrent_seeding,
            columns.cloud_provider,
            columns.cloud_job,
            columns.cloud_folder,
            columns.cloud_root,
            columns.cloud_user,
            columns.cloud_before,
            columns.web_extractor,
            columns.web_video_id,
            columns.web_video,
            columns.web_audio,
            columns.web_container,
            columns.web_path,
            columns.web_plugin,
            status,
            fallback_pos,
            options.overwrite,
            options.renamed_from,
            columns.audio_only,
            spec.source_browser.map(BrowserKind::code),
            columns.file_etag_origin,
            plugin_account,
            columns.hls_container,
            columns.hls_subtitles,
            columns.hls_clip_start_ms,
            columns.hls_clip_end_ms,
            columns.live_options,
            columns.flv_live,
            columns.web_subtitles,
            columns.web_subtitle_delivery,
            columns.cloud_plugin,
        ],
    )?;
    if settled == 0 {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 换掉还没定下的任务的标题（准备中知道了更好的名字）；没有这个还没定下的任务时报 [`Error::NotFound`]。
pub fn set_pending_title(tx: &Transaction<'_>, id: TaskId, title: &str) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET title = ?2 WHERE id = ?1 AND kind = 'pending'",
        params![id.0, title],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 还没定下的任务存着的种子续传数据（种子文件转成的，或磁力链接取到的）；还没有时为 None。没有这个还没定下的任务时
/// 报 [`Error::NotFound`]。
pub fn pending_torrent(tx: &Transaction<'_>, id: TaskId) -> Result<Option<Vec<u8>>, Error> {
    tx.query_row(
        "SELECT pending_torrent FROM task WHERE id = ?1 AND kind = 'pending'",
        [id.0],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::NotFound(id))
}

/// 记下还没定下的磁力任务取到的种子续传数据；没有这个来源是种子的、还没定下的任务时报 [`Error::NotFound`]。
pub fn set_pending_torrent(tx: &Transaction<'_>, id: TaskId, resume: &[u8]) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET pending_torrent = ?2
         WHERE id = ?1 AND kind = 'pending' AND torrent_info_hash IS NOT NULL",
        params![id.0, resume],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下还没定下的任务从它的 http(s) 地址取回的种子：编号 `info_hash`（信息哈希的十六进制，小写）与续传数据
/// `resume`。种子已在别的任务里时报 [`Error::TorrentTaken`]，没有这个还没定下的任务时报 [`Error::NotFound`]。
pub fn set_fetched_torrent(
    tx: &Transaction<'_>,
    id: TaskId,
    info_hash: &str,
    resume: &[u8],
) -> Result<(), Error> {
    if let Some(existing) = task_with_torrent(tx, info_hash)?
        && existing != id
    {
        return Err(Error::TorrentTaken(existing));
    }
    if tx.execute(
        "UPDATE task SET torrent_info_hash = ?2, pending_torrent = ?3 WHERE id = ?1 AND kind = 'pending'",
        params![id.0, info_hash, resume],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下还没定下的任务由插件重定向到了磁力链接 `url`（信息哈希 `info_hash`，小写十六进制）：清空请求头并记下
/// `torrent_info_hash`。种子已在别的任务里时报 [`Error::TorrentTaken`]。
pub fn set_redirected_magnet(
    tx: &Transaction<'_>,
    id: TaskId,
    url: &Url,
    info_hash: &str,
) -> Result<(), Error> {
    if let Some(existing) = task_with_torrent(tx, info_hash)?
        && existing != id
    {
        return Err(Error::TorrentTaken(existing));
    }
    if tx.execute(
        "UPDATE task SET source_page = COALESCE(source_page, CASE WHEN url LIKE 'http://%' OR url LIKE 'https://%' THEN url END),
                         url = ?2, headers = '[]', torrent_info_hash = ?3, pending_torrent = NULL, plugin_account = NULL
         WHERE id = ?1 AND kind = 'pending'",
        params![id.0, url.as_str(), info_hash],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下还没定下的任务由插件重定向到了 http(s) 地址 `url`（合并后的请求头 `headers`）：清除之前取回的种子。没有这个
/// 还没定下的任务时报 [`Error::NotFound`]。
pub fn set_redirected_url(
    tx: &Transaction<'_>,
    id: TaskId,
    url: &Url,
    headers: &[(String, String)],
) -> Result<(), Error> {
    let encoded = serde_json::to_string(headers).expect("字符串对列表总能写成 JSON");
    if tx.execute(
        "UPDATE task SET source_page = COALESCE(source_page, CASE WHEN url LIKE 'http://%' OR url LIKE 'https://%' THEN url END),
                         url = ?2, headers = ?3, torrent_info_hash = NULL, pending_torrent = NULL, plugin_account = NULL
         WHERE id = ?1 AND kind = 'pending'",
        params![id.0, url.as_str(), encoded],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 去掉还没定下的任务从它的地址取回的种子（[`set_fetched_torrent`] 记下的）：它要重新取这个地址，那时照取到的再记。
/// 没有这个还没定下的任务时什么也不做。
pub fn drop_fetched_torrent(tx: &Transaction<'_>, id: TaskId) -> Result<(), Error> {
    tx.execute(
        "UPDATE task SET torrent_info_hash = NULL, pending_torrent = NULL WHERE id = ?1 AND kind = 'pending'",
        [id.0],
    )?;
    Ok(())
}

/// 任务停下时记下这次运行了多久（`ran`，累加进 [`Task::active`]）与完成的时刻（`finished_at`，Unix 秒；None 时不改
/// 存储里的）；没有这个任务时报 [`Error::NotFound`]。
pub fn add_run(
    tx: &Transaction<'_>,
    id: TaskId,
    ran: Duration,
    finished_at: Option<i64>,
) -> Result<(), Error> {
    let millis = i64::try_from(ran.as_millis()).expect("运行时长的毫秒数远小于 i64 的上限");
    if tx.execute(
        "UPDATE task SET active_ms = active_ms + ?2, finished_at = COALESCE(?3, finished_at) WHERE id = ?1",
        params![id.0, millis, finished_at],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 全部任务，按新建先后。
pub fn list(tx: &Transaction<'_>) -> Result<Vec<Task>, Error> {
    let mut statement = tx.prepare(&format!("SELECT {COLUMNS} FROM task ORDER BY id"))?;
    let rows = statement.query_map([], Row::read)?;
    rows.map(|row| row?.into_task()).collect()
}

/// 一个任务；没有时为 None。
pub fn get(tx: &Transaction<'_>, id: TaskId) -> Result<Option<Task>, Error> {
    tx.query_row(
        &format!("SELECT {COLUMNS} FROM task WHERE id = ?1"),
        [id.0],
        Row::read,
    )
    .optional()?
    .map(Row::into_task)
    .transpose()
}

/// 已有任务占用的路径的比较键（[`naming::path_key`]）：各任务的 MP4、本地 HLS 目录、文件、BT 与云离线内容的根与任务
/// 目录。新建任务选主名时避开它们。
pub fn taken_paths(tx: &Transaction<'_>) -> Result<HashSet<String>, Error> {
    taken_except(tx, None)
}

/// 除任务 `except` 之外的任务占用的路径的比较键；`except` 为 None 时为全部任务的。
pub(crate) fn taken_except(
    tx: &Transaction<'_>,
    except: Option<TaskId>,
) -> Result<HashSet<String>, Error> {
    let mut statement = tx.prepare(
        "SELECT mp4_path, hls_path, file_path, torrent_root, cloud_root, web_path, work_dir FROM task
         WHERE ?1 IS NULL OR id != ?1",
    )?;
    let rows = statement.query_map([except.map(|id| id.0)], |row| {
        Ok([
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
        ])
    })?;
    let mut taken = HashSet::new();
    for row in rows {
        taken.extend(
            row?.into_iter()
                .flatten()
                .map(|path| naming::path_key(&path)),
        );
    }
    Ok(taken)
}

/// 未完成任务（含所有任务目录）占用的路径的比较键：重名询问中选择覆盖时，只允许覆盖磁盘文件或已完成旧任务留下的文件，
/// 不允许覆盖其他未完成任务的输出或任务目录。
pub fn taken_active_paths(tx: &Transaction<'_>) -> Result<HashSet<String>, Error> {
    taken_active_except(tx, None)
}

fn taken_active_except(
    tx: &Transaction<'_>,
    except: Option<TaskId>,
) -> Result<HashSet<String>, Error> {
    let mut statement = tx.prepare(
        "SELECT mp4_path, hls_path, file_path, torrent_root, cloud_root, web_path, work_dir
         FROM task
         WHERE (status != 'done' OR torrent_seeding = 1) AND (?1 IS NULL OR id != ?1)",
    )?;
    let rows = statement.query_map([except.map(|id| id.0)], |row| {
        Ok([
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
        ])
    })?;
    let mut taken = HashSet::new();
    for row in rows {
        taken.extend(
            row?.into_iter()
                .flatten()
                .map(|path| naming::path_key(&path)),
        );
    }
    Ok(taken)
}

/// 换掉 HLS 任务的输出；新的输出路径与别的任务的输出或任务目录相同时报 [`Error::PathTaken`]，没有这个 HLS 任务时报
/// [`Error::NotFound`]。任务目录不变。
pub fn set_output(tx: &Transaction<'_>, id: TaskId, output: &OutputSpec) -> Result<(), Error> {
    let cols = output_columns(output)?;
    let others = taken_except(tx, Some(id))?;
    for path in [cols.mp4.as_deref(), cols.hls.as_deref()]
        .into_iter()
        .flatten()
    {
        if others.contains(&naming::path_key(path)) {
            return Err(Error::PathTaken(path.into()));
        }
    }
    if tx.execute(
        "UPDATE task SET output_kind = ?2, mp4_path = ?3, hls_path = ?4, hls_container = ?5 WHERE id = ?1 AND kind = 'hls'",
        params![id.0, cols.kind, cols.mp4, cols.hls, cols.container],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 更改网页视频的容器和输出，返回同步写入的标题（文件名）。新路径与其他任务的输出或任务目录相同时报 [`Error::PathTaken`]，没有这个
/// 网页视频任务时报 [`Error::NotFound`]。任务目录不变。
pub fn set_web_output(
    tx: &Transaction<'_>,
    id: TaskId,
    container: Container,
    path: &Path,
) -> Result<String, Error> {
    let path_text = named_utf8(path)?;
    let title = path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("named_utf8 已核对路径以 UTF-8 文件名结尾");
    if taken_except(tx, Some(id))?.contains(&naming::path_key(&path_text)) {
        return Err(Error::PathTaken(path.into()));
    }
    if tx.execute(
        "UPDATE task SET web_container = ?2, web_path = ?3, title = ?4 WHERE id = ?1 AND kind = 'web'",
        params![id.0, container_code(container), path_text, title],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(title.to_owned())
}

/// 换掉任务的请求头；没有这个任务时报 [`Error::NotFound`]。
pub fn set_headers(
    tx: &Transaction<'_>,
    id: TaskId,
    headers: &[(String, String)],
) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET headers = ?2 WHERE id = ?1",
        params![id.0, to_json(&headers)],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

fn stored_chunk_size(value: Option<NonZeroU64>) -> Result<Option<i64>, Error> {
    value
        .map(|n| i64::try_from(n.get()).map_err(|_| Error::InvalidInput("分段大小超出范围".into())))
        .transpose()
}

/// 换掉文件任务的下载地址、请求头、分段上限与期望文件元数据；没有这个文件任务时报 [`Error::NotFound`]。
pub fn replace_file_source(
    tx: &Transaction<'_>,
    id: TaskId,
    url: &Url,
    headers: &[(String, String)],
    expected: &Expected,
    chunk_size: Option<NonZeroU64>,
) -> Result<(), Error> {
    let length = expected
        .length
        .map(|len| i64::try_from(len).map_err(|_| Error::InvalidInput("文件长度超出范围".into())))
        .transpose()?;
    if tx.execute(
        "UPDATE task
         SET url = ?2,
             headers = ?3,
             file_length = ?4,
             file_accepts_ranges = ?5,
             file_etag = ?6,
             file_last_modified = ?7,
             file_content_type = ?8,
             file_etag_origin = ?9,
             chunk_size = ?10
         WHERE id = ?1 AND kind = 'file'",
        params![
            id.0,
            url.as_str(),
            to_json(&headers),
            length,
            expected.accepts_ranges,
            expected.etag,
            expected.last_modified,
            expected.content_type,
            expected.etag_origin,
            stored_chunk_size(chunk_size)?,
        ],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 换掉流媒体或网页视频任务的下载地址与请求头；没有这个任务时报 [`Error::NotFound`]。
pub fn replace_media_source(
    tx: &Transaction<'_>,
    id: TaskId,
    url: &Url,
    headers: &[(String, String)],
) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET url = ?2, headers = ?3 WHERE id = ?1 AND kind IN ('hls', 'web')",
        params![id.0, url.as_str(), to_json(&headers)],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 换掉 HLS 任务的下载地址、请求头，并在提供 `preference` 时同步更新选轨偏好（仅在尚未落盘分片时更新）。
pub fn replace_hls_source_and_preference(
    tx: &Transaction<'_>,
    id: TaskId,
    url: &Url,
    headers: &[(String, String)],
    preference: Option<&StoredPreference>,
) -> Result<(), Error> {
    let changed = match preference {
        Some(pref) => tx.execute(
            "UPDATE task SET url = ?2, headers = ?3, preference = ?4 WHERE id = ?1 AND kind = 'hls'",
            params![id.0, url.as_str(), to_json(&headers), to_json(&pref)],
        )?,
        None => tx.execute(
            "UPDATE task SET url = ?2, headers = ?3 WHERE id = ?1 AND kind = 'hls'",
            params![id.0, url.as_str(), to_json(&headers)],
        )?,
    };
    if changed == 0 {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下 HLS 点播的总片数；没有这个 HLS 任务时报 [`Error::NotFound`]。
pub fn set_total(tx: &Transaction<'_>, id: TaskId, total: usize) -> Result<(), Error> {
    let total = i64::try_from(total).expect("分片数远小于 i64 的上限");
    if tx.execute(
        "UPDATE task SET total = ?2 WHERE id = ?1 AND kind = 'hls'",
        params![id.0, total],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

pub(crate) fn set_recording(
    tx: &Transaction<'_>,
    id: TaskId,
    recording: &crate::RecordingLog,
) -> Result<(), Error> {
    let data =
        serde_json::to_string(recording).expect("录制记录只含时长、分片数、会话编号和重连标志");
    if tx.execute(
        "UPDATE task SET recording = ?2 WHERE id = ?1",
        params![id.0, data],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 持久化 HTTP-FLV 直播任务已安全封尾落盘的分段清单。
pub(crate) fn set_flv_segments(
    tx: &Transaction<'_>,
    id: TaskId,
    segments: &[crate::FlvLiveSegment],
) -> Result<(), Error> {
    let data = if segments.is_empty() {
        None
    } else {
        Some(to_json(segments))
    };
    if tx.execute(
        "UPDATE task SET flv_segments = ?2 WHERE id = ?1 AND flv_live = 1",
        params![id.0, data],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 更新已完成任务的 `media_summary` 与可选成品字节数（用于零流量追加/补齐字幕后原位同步元数据）。
pub fn update_media_summary(
    tx: &Transaction<'_>,
    id: TaskId,
    media: &crate::MediaSummary,
    bytes: Option<u64>,
) -> Result<(), Error> {
    let encoded = to_json(media);
    let updated = match bytes {
        Some(bytes) => {
            let bytes = i64::try_from(bytes).expect("字节数远小于 i64 的上限");
            tx.execute(
                "UPDATE task SET media_summary = ?2, bytes = ?3 WHERE id = ?1 AND status = 'done'",
                params![id.0, encoded, bytes],
            )?
        }
        None => tx.execute(
            "UPDATE task SET media_summary = ?2 WHERE id = ?1 AND status = 'done'",
            params![id.0, encoded],
        )?,
    };
    if updated == 0 {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下完成时写出的结果；没有这个任务时报 [`Error::NotFound`]。
pub fn set_result(tx: &Transaction<'_>, id: TaskId, result: &Finished) -> Result<(), Error> {
    let millis = result
        .duration
        .map(|d| i64::try_from(d.as_millis()).expect("时长的毫秒数远小于 i64 的上限"));
    let bytes = i64::try_from(result.bytes).expect("字节数远小于 i64 的上限");
    let (width, height) = result.resolution.unzip();
    let media = result.media.as_ref().map(to_json);
    if tx.execute(
        "UPDATE task SET duration_ms = ?2, bytes = ?3, width = ?4, height = ?5, segment_bytes = ?6, media_summary = ?7 WHERE id = ?1",
        params![id.0, millis, bytes, width, height, result.segment_bytes, media],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下继续时是否只写出已录的（见 [`Task::write_only`]）；没有这个任务时报 [`Error::NotFound`]。文件任务只能记为
/// false（表上有 CHECK）。
pub fn set_write_only(tx: &Transaction<'_>, id: TaskId, write_only: bool) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET write_only = ?2 WHERE id = ?1",
        params![id.0, write_only],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 改状态；没有这个任务时报 [`Error::NotFound`]。状态与种类对不上（见 [`Status`]）的由表上的 CHECK 拦下。
pub fn set_status(tx: &Transaction<'_>, id: TaskId, status: &Status) -> Result<(), Error> {
    set_status_with_wait(tx, id, status, None)
}

/// 改状态并同步维护 `account_wait` 列（进入 `Ask::AccountRequired` 时必填 `account_wait`，离开时自动清为 `NULL`）。
pub(crate) fn set_status_with_wait(
    tx: &Transaction<'_>,
    id: TaskId,
    status: &Status,
    account_wait: Option<&AccountWait>,
) -> Result<(), Error> {
    let (name, error, failure, ask) = match status {
        Status::Preparing => ("preparing", None, None, None),
        Status::Waiting(ask) => ("waiting", None, None, Some(ask.code())),
        Status::Running => ("running", None, None, None),
        Status::Queued => ("queued", None, None, None),
        Status::Paused => ("paused", None, None, None),
        Status::Failed(failure) => (
            "failed",
            Some(failure.message.as_str()),
            Some(failure.kind.code()),
            None,
        ),
        Status::Done => ("done", None, None, None),
        Status::DiscardUnfinished => ("discard-unfinished", None, None, None),
    };
    let cookie_reason = match status {
        Status::Failed(Failure {
            kind: FailureKind::WebCookies(Some(reason)),
            ..
        }) => Some(to_json(reason)),
        _ => None,
    };
    let failure_detail = match status {
        Status::Failed(Failure {
            detail: Some(detail),
            ..
        }) => Some(to_json(detail)),
        _ => None,
    };
    let wait_json = match status {
        Status::Waiting(Ask::AccountRequired) => account_wait.map(to_json),
        _ => None,
    };
    let changed = tx.execute(
        "UPDATE task SET status = ?2, error = ?3, failure = ?4, ask = ?5, cookie_reason = ?6, account_wait = ?7,
            failure_detail = ?8,
            reselect_video = CASE WHEN ?5 = 'stream' THEN 1 ELSE reselect_video END WHERE id = ?1",
        params![
            id.0,
            name,
            error,
            failure,
            ask,
            cookie_reason,
            wait_json,
            failure_detail
        ],
    )?;
    if changed == 0 {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 更新未定稿或网页视频任务绑定的插件账号编号。
pub(crate) fn set_task_plugin_account(
    tx: &Transaction<'_>,
    id: TaskId,
    account_id: Option<&str>,
) -> Result<(), Error> {
    if let Some(acc) = account_id {
        solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
    }
    if tx.execute(
        "UPDATE task SET plugin_account = ?2 WHERE id = ?1 AND kind IN ('pending', 'web')",
        params![id.0, account_id],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 低频更新网页视频任务已持久化的下载字节数。
pub(crate) fn set_web_saved_bytes(
    tx: &Transaction<'_>,
    id: TaskId,
    bytes: u64,
) -> Result<(), Error> {
    let val = i64::try_from(bytes)
        .map_err(|_| Error::InvalidInput(format!("网页暂存字节数 {bytes} 超出允许范围")))?;
    if tx.execute(
        "UPDATE task SET web_saved_bytes = ?2 WHERE id = ?1 AND kind = 'web'",
        params![id.0, val],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记录落盘阶段因自动编号避开新出现重名文件而保留的原名。
pub(crate) fn set_renamed_from(
    tx: &Transaction<'_>,
    id: TaskId,
    renamed_from: Option<&str>,
) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET renamed_from = ?2 WHERE id = ?1",
        params![id.0, renamed_from],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 把还标着运行中、准备中的任务改为暂停：应用上次退出时没来得及改；返回改了几个。其中 BT 任务的续传数据改为
/// 不可信：运行中下了的块没记进去，而存的续传数据可能比磁盘上的多（写盘与改文件在它之后）。
pub fn pause_interrupted(tx: &Transaction<'_>) -> Result<usize, Error> {
    tx.execute(
        "UPDATE task SET torrent_trusted = 0 WHERE status = 'running' AND kind = 'torrent'",
        [],
    )?;
    Ok(tx.execute(
        "UPDATE task SET status = 'paused' WHERE status IN ('running', 'preparing', 'queued')",
        [],
    )?)
}

/// 当前处于排队中的任务编号，按启动顺序（`queue_pos ASC, id ASC`）。
pub fn queued_ids(tx: &Transaction<'_>) -> Result<Vec<TaskId>, Error> {
    let mut statement =
        tx.prepare("SELECT id FROM task WHERE status = 'queued' ORDER BY queue_pos ASC, id ASC")?;
    let ids = statement
        .query_map([], |row| row.get(0).map(TaskId))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// 将 `ids` 移到队列最前（保持 `ids` 之间的相对顺序），仅重排未完成且非放弃未完成任务，避免改动历史已完成记录。
/// 传入不存在或已完成/放弃未完成的任务编号时明确报错；返回实际被更新过的任务列表。
pub fn move_to_front(tx: &Transaction<'_>, ids: &[TaskId]) -> Result<Vec<Task>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let all = active_queue_order(tx)?;
    let active_set: HashSet<TaskId> = all.iter().copied().collect();
    let mut ordered = Vec::with_capacity(all.len());
    let mut seen = HashSet::new();
    for &id in ids {
        if !active_set.contains(&id) {
            return if get(tx, id)?.is_some() {
                Err(Error::InvalidInput(
                    "已完成或放弃未完成的任务不能调整排队顺序".to_owned(),
                ))
            } else {
                Err(Error::NotFound(id))
            };
        }
        if seen.insert(id) {
            ordered.push(id);
        }
    }
    for id in all {
        if !seen.contains(&id) {
            ordered.push(id);
        }
    }
    apply_queue_order(tx, &ordered)
}

/// 将任务 `id` 移动到任务 `before` 之前（`None` 表示排到末尾），保持其余未完成任务的相对顺序。
pub fn move_in_queue(
    tx: &Transaction<'_>,
    id: TaskId,
    before: Option<TaskId>,
) -> Result<Vec<Task>, Error> {
    let mut ordered = active_queue_order(tx)?;
    let Some(from) = ordered.iter().position(|&item| item == id) else {
        return if get(tx, id)?.is_some() {
            Err(Error::InvalidInput(
                "已完成或放弃未完成的任务不能调整排队顺序".to_owned(),
            ))
        } else {
            Err(Error::NotFound(id))
        };
    };
    if before == Some(id) {
        return Ok(Vec::new());
    }
    ordered.remove(from);
    match before {
        Some(target) => {
            let Some(pos) = ordered.iter().position(|&item| item == target) else {
                return if get(tx, target)?.is_some() {
                    Err(Error::InvalidInput("目标任务不在可排队范围内".to_owned()))
                } else {
                    Err(Error::NotFound(target))
                };
            };
            ordered.insert(pos, id);
        }
        None => ordered.push(id),
    }
    apply_queue_order(tx, &ordered)
}

fn active_queue_order(tx: &Transaction<'_>) -> Result<Vec<TaskId>, Error> {
    let mut statement = tx.prepare(
        "SELECT id FROM task
         WHERE status NOT IN ('done', 'discard-unfinished')
         ORDER BY queue_pos ASC, id ASC",
    )?;
    let ids = statement
        .query_map([], |row| row.get(0).map(TaskId))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

fn apply_queue_order(tx: &Transaction<'_>, ordered: &[TaskId]) -> Result<Vec<Task>, Error> {
    let mut changed = Vec::new();
    for (index, &id) in ordered.iter().enumerate() {
        let pos = (index as i64 + 1) * QUEUE_STEP;
        let updated = tx.execute(
            "UPDATE task SET queue_pos = ?2 WHERE id = ?1 AND queue_pos != ?2",
            params![id.0, pos],
        )?;
        if updated > 0
            && let Some(task) = get(tx, id)?
        {
            changed.push(task);
        }
    }
    Ok(changed)
}

/// 记下单任务下载限速（字节每秒；None 为不限）。超过 `i64::MAX` 时拒绝写入。
pub fn set_task_speed_limit(
    tx: &Transaction<'_>,
    id: TaskId,
    limit: Option<NonZeroU64>,
) -> Result<(), Error> {
    let value = match limit {
        Some(v) => Some(i64::try_from(v.get()).map_err(|_| {
            Error::InvalidInput(format!("限速值超出允许范围（最大 {} 字节/秒）", i64::MAX))
        })?),
        None => None,
    };
    if tx.execute(
        "UPDATE task SET speed_limit = ?2 WHERE id = ?1",
        params![id.0, value],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下完成后算出的单文件哈希值。
pub fn set_checksums(tx: &Transaction<'_>, id: TaskId, checksums: &Checksums) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET sha256 = ?2, md5 = ?3 WHERE id = ?1",
        params![id.0, checksums.sha256.as_deref(), checksums.md5.as_deref()],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下或清除任务的期望文件哈希值（供二级续传复核与完成后哈希终验使用）。
pub fn set_expected_checksum(
    tx: &Transaction<'_>,
    id: TaskId,
    expected: Option<&str>,
) -> Result<Task, Error> {
    if tx.execute(
        "UPDATE task SET expected_checksum = ?2 WHERE id = ?1",
        params![id.0, expected],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(get(tx, id)?.expect("刚更新的任务仍在"))
}

/// 停下等用户、等的是 `ask` 的任务，按新建先后。
pub fn waiting_for(tx: &Transaction<'_>, ask: crate::Ask) -> Result<Vec<TaskId>, Error> {
    let mut statement =
        tx.prepare("SELECT id FROM task WHERE status = 'waiting' AND ask = ?1 ORDER BY id")?;
    let ids = statement
        .query_map([ask.code()], |row| row.get(0).map(TaskId))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// BT 任务的续传数据；没有这个 BT 任务时报 [`Error::NotFound`]。
pub fn torrent_resume(tx: &Transaction<'_>, id: TaskId) -> Result<Resume, Error> {
    tx.query_row(
        "SELECT torrent_resume, torrent_trusted FROM task WHERE id = ?1 AND kind = 'torrent'",
        [id.0],
        |row| {
            Ok(Resume {
                data: row.get(0)?,
                trusted: row.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound(id))
}

/// 换掉 BT 任务的续传数据；没有这个 BT 任务时报 [`Error::NotFound`]。
pub fn set_torrent_resume(tx: &Transaction<'_>, id: TaskId, resume: &Resume) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET torrent_resume = ?2, torrent_trusted = ?3 WHERE id = ?1 AND kind = 'torrent'",
        params![id.0, resume.data, resume.trusted],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 更新 BT 任务的顺序下载与首尾块优先开关并返回更新后的任务；没有这个 BT 任务时报 [`Error::NotFound`]。
pub fn set_torrent_options(
    tx: &Transaction<'_>,
    id: TaskId,
    sequential: Option<bool>,
    prioritize_first_last: Option<bool>,
) -> Result<Task, Error> {
    let changed = tx.execute(
        "UPDATE task
         SET torrent_sequential = COALESCE(?2, torrent_sequential),
             torrent_first_last = COALESCE(?3, torrent_first_last)
         WHERE id = ?1 AND kind = 'torrent'",
        params![id.0, sequential, prioritize_first_last],
    )?;
    if changed == 0 {
        return Err(Error::NotFound(id));
    }
    get(tx, id)?.ok_or(Error::NotFound(id))
}

/// 已完成的非做种 BT 任务新增了未下完的文件时，更新续传数据并将状态切回 `Paused`（清除完成时刻与成品结果），供用户继续补下。
pub fn reopen_done_torrent(
    tx: &Transaction<'_>,
    id: TaskId,
    resume: &Resume,
) -> Result<Task, Error> {
    let changed = tx.execute(
        "UPDATE task
         SET torrent_resume = ?2, torrent_trusted = ?3, status = 'paused',
             finished_at = NULL, duration_ms = NULL, bytes = NULL, width = NULL, height = NULL
         WHERE id = ?1 AND kind = 'torrent' AND status = 'done' AND torrent_seeding = 0",
        params![id.0, resume.data, resume.trusted],
    )?;
    if changed == 0 {
        return Err(Error::NotFound(id));
    }
    get(tx, id)?.ok_or(Error::NotFound(id))
}

/// 上次关闭时存下的 BT 会话状态；没存过的为空（端口为 None、DHT 状态为空）。
pub fn torrent_session(tx: &Transaction<'_>) -> Result<SessionState, Error> {
    let (port, dht): (Option<u16>, Option<Vec<u8>>) = tx.query_row(
        "SELECT torrent_port, torrent_dht FROM settings WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let dht = dht.unwrap_or_default();
    let dht_populated = !dht.is_empty();
    Ok(SessionState {
        port: port.filter(|port| Settings::TORRENT_PORT.contains(port)),
        dht,
        dht_populated,
    })
}

/// 记下关闭时的 BT 会话状态；没有端口（[`SessionState::port`] 为 None）时存着的端口照旧；
/// 若本次 DHT 路由表无有效节点（`dht_populated == false`），仅在存储里尚无旧 DHT 数据时写入，绝不覆盖已有的非空 DHT 缓存。
pub fn set_torrent_session(tx: &Transaction<'_>, state: &SessionState) -> Result<(), Error> {
    let dht = (!state.dht.is_empty()).then_some(state.dht.as_slice());
    if state.dht_populated {
        tx.execute(
            "UPDATE settings SET torrent_port = COALESCE(?1, torrent_port), torrent_dht = COALESCE(?2, torrent_dht) WHERE id = 1",
            params![state.port, dht],
        )?;
    } else {
        tx.execute(
            "UPDATE settings SET torrent_port = COALESCE(?1, torrent_port), \
             torrent_dht = CASE WHEN torrent_dht IS NULL OR length(torrent_dht) = 0 THEN ?2 ELSE torrent_dht END \
             WHERE id = 1",
            params![state.port, dht],
        )?;
    }
    Ok(())
}

/// 仅持久化 BT 的 DHT 状态（定期落盘时调用，不改动已保存的监听端口）。
pub fn set_torrent_dht(tx: &Transaction<'_>, dht: &[u8]) -> Result<(), Error> {
    tx.execute("UPDATE settings SET torrent_dht = ?1 WHERE id = 1", [dht])?;
    Ok(())
}

/// 仅在数据库尚未记录端口（NULL）时持久化首次随机分配的监听端口。
pub fn set_torrent_port_if_unset(tx: &Transaction<'_>, port: u16) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET torrent_port = COALESCE(torrent_port, ?1) WHERE id = 1",
        params![port],
    )?;
    Ok(())
}

/// 删除任务后需要同步发出的批次增删改事件载荷。
pub(crate) struct TaskDeleteBatchEffects {
    pub removed_batch: Option<crate::BatchId>,
    pub changed_batches: Vec<crate::Batch>,
}

/// 删除任务（云离线任务连同它的文件），同时解除批次关联；没有时报 [`Error::NotFound`]。
#[cfg(test)]
pub fn delete(tx: &Transaction<'_>, id: TaskId) -> Result<(), Error> {
    let _ = delete_with_batch_cleanup(tx, id, &std::collections::HashSet::new())?;
    Ok(())
}

/// 删除任务并同步清理批次条目关联：若所属已开始批次变为空壳则删除并返回 `removed_batch`，若仍存活或有预览批次引用该任务则一并更新并返回 `changed_batches`。
#[cfg(test)]
pub(crate) fn delete_with_batch_cleanup(
    tx: &Transaction<'_>,
    id: TaskId,
    discarding: &std::collections::HashSet<TaskId>,
) -> Result<TaskDeleteBatchEffects, Error> {
    let empty_items = std::collections::HashMap::new();
    let empty_tasks = std::collections::HashMap::new();
    delete_with_batch_cleanup_with(tx, id, discarding, &empty_items, &empty_tasks, |_| {
        std::collections::HashMap::new()
    })
}

/// 带仅内存私密头与条目级插件账号作用域的删任务批次联动清理。
pub(crate) fn delete_with_batch_cleanup_with(
    tx: &Transaction<'_>,
    id: TaskId,
    discarding: &std::collections::HashSet<TaskId>,
    ephemeral_item_headers: &std::collections::HashMap<crate::BatchItemId, Vec<(String, String)>>,
    ephemeral_task_headers: &std::collections::HashMap<TaskId, Vec<(String, String)>>,
    scope_for: impl Fn(&crate::Batch) -> std::collections::HashMap<crate::BatchItemId, Option<String>>,
) -> Result<TaskDeleteBatchEffects, Error> {
    let parent_batch = crate::batch_store::detach_task_from_batch_items(tx, id)?;
    tx.execute("DELETE FROM cloud_file WHERE task_id = ?1", [id.0])?;
    crate::postprocess_store::delete_task_binding(tx, id)?;
    if tx.execute("DELETE FROM task WHERE id = ?1", [id.0])? == 0 {
        return Err(Error::NotFound(id));
    }
    let unlink = crate::batch_store::finalize_batch_after_task_delete(tx, parent_batch)?;
    let mut removed_batch = None;
    let mut changed_batches = Vec::new();
    match unlink {
        crate::batch_store::TaskUnlinkOutcome::None => {}
        crate::batch_store::TaskUnlinkOutcome::BatchEmptied(bid) => {
            removed_batch = Some(bid);
        }
        crate::batch_store::TaskUnlinkOutcome::BatchUpdated(bid) => {
            if let Some(updated_batch) = crate::batch_store::get_batch(tx, bid)? {
                changed_batches.push(updated_batch);
            }
        }
    }
    let remaining_tasks = list(tx)?;
    let reconciled_previews = crate::batch_store::reconcile_previews_referencing_task(
        tx,
        id,
        &remaining_tasks,
        discarding,
        ephemeral_item_headers,
        ephemeral_task_headers,
        scope_for,
    )?;
    changed_batches.extend(reconciled_previews);
    Ok(TaskDeleteBatchEffects {
        removed_batch,
        changed_batches,
    })
}

/// 定下云离线任务的内容的根 `root`、任务目录 `work_dir`（都是以文件名结尾的绝对路径）与要下的文件 `files`（次序即
/// 序号），标题改为根名。根或任务目录与别的任务占用的相同时报 [`Error::PathTaken`]；`files` 为空、路径重复、GCID 不是
/// 40 位小写十六进制时报 [`Error::InvalidInput`]；没有这个云离线任务、或它已定下了根时报 [`Error::NotFound`]。
pub fn set_cloud_root(
    tx: &Transaction<'_>,
    id: TaskId,
    root: &Path,
    work_dir: &Path,
    files: &[CloudFile],
) -> Result<(), Error> {
    let (root_text, work_dir_text) = (named_utf8(root)?, named_utf8(work_dir)?);
    if files.is_empty() {
        return Err(Error::InvalidInput(format!("{id}没有要下的文件")));
    }
    let others = taken_except(tx, Some(id))?;
    for path in [&root_text, &work_dir_text] {
        if others.contains(&naming::path_key(path)) {
            return Err(Error::PathTaken(path.into()));
        }
    }
    let title = root
        .file_name()
        .expect("上面已核对以文件名结尾")
        .to_string_lossy()
        .into_owned();
    if tx.execute(
        "UPDATE task SET cloud_root = ?2, work_dir = ?3, title = ?4
         WHERE id = ?1 AND kind = 'cloud' AND cloud_root IS NULL",
        params![id.0, root_text, work_dir_text, title],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    for (seq, file) in files.iter().enumerate() {
        let size = i64::try_from(file.size).map_err(|_| {
            Error::InvalidInput(format!("网盘报的文件大小 {} 字节超出范围", file.size))
        })?;
        let algo_code = file
            .checksum_algo
            .map_or("none", crate::checksum::ChecksumAlgorithm::code);
        let inserted = tx.execute(
            "INSERT INTO cloud_file (task_id, seq, file_id, path, size, checksum_algo, gcid, fetched, done)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id.0,
                i64::try_from(seq).expect("文件数远小于 i64 的上限"),
                file.id,
                file.path,
                size,
                algo_code,
                file.gcid,
                file.fetched,
                file.done
            ],
        );
        match inserted {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                return Err(Error::InvalidInput(format!(
                    "{id}的文件不合要求（路径重复、GCID 不对或没取回就记为下完）：{}",
                    file.path
                )));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// 云离线任务的文件，按序号；还没定下根的为空。路径不是相对内容的根、以 `/` 分隔的文件名时（有空段、`.`、`..`、
/// 反斜杠、冒号）报 [`Error::Corrupt`]：本应用写入的都合要求，拼出的路径不会越出内容的根。
pub fn cloud_files(tx: &Transaction<'_>, id: TaskId) -> Result<Vec<CloudFile>, Error> {
    let mut statement = tx.prepare(
        "SELECT file_id, path, size, checksum_algo, gcid, fetched, done, skipped FROM cloud_file WHERE task_id = ?1
         ORDER BY seq",
    )?;
    let rows = statement.query_map([id.0], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, bool>(5)?,
            row.get::<_, bool>(6)?,
            row.get::<_, bool>(7)?,
        ))
    })?;
    rows.map(|row| {
        let (file_id, path, size, algo_raw, gcid, fetched, done, skipped) = row?;
        // 反斜杠与冒号在 Windows 上会换掉路径的根（`C:x`、`\\x`）
        let safe = path.is_empty()
            || path
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', ':']));
        if !safe {
            return Err(Error::Corrupt(format!("{id}的文件路径 {path:?}")));
        }
        let checksum_algo = match algo_raw.as_str() {
            "none" => None,
            other => Some(
                crate::checksum::ChecksumAlgorithm::parse(other)
                    .ok_or_else(|| Error::Corrupt(format!("{id}的校验算法 {other:?}")))?,
            ),
        };
        Ok(CloudFile {
            id: file_id,
            path,
            size: u64::try_from(size).map_err(|_| Error::Corrupt(format!("{id}的文件大小")))?,
            checksum_algo,
            gcid,
            fetched,
            done,
            skipped,
        })
    })
    .collect()
}

/// 将云离线任务显式绑定至指定 `provides.cloud` 插件与可选账号（用于历史内置 PikPak 遗留任务平滑迁移续传，绝不自动移交旧凭据）。
pub fn bind_cloud_plugin(
    tx: &Transaction<'_>,
    id: TaskId,
    plugin_id: &str,
    account_id: Option<&str>,
) -> Result<(), Error> {
    if plugin_id.trim().is_empty() {
        return Err(Error::InvalidInput("云离线插件编号不能为空".to_owned()));
    }
    if let Some(acc) = account_id {
        solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
    }
    if tx.execute(
        "UPDATE task SET cloud_provider = 'plugin', cloud_plugin = ?2, plugin_account = ?3
         WHERE id = ?1 AND kind = 'cloud'",
        params![id.0, plugin_id, account_id],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 检查旧 `cloud_account` 表中是否仍存有未清除的历史 PikPak 凭据（仅返回布尔值，绝不自动读取或移交令牌）。
pub fn has_legacy_pikpak_account(tx: &Transaction<'_>) -> Result<bool, Error> {
    let exists: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM cloud_account WHERE provider = 'pikpak')",
        [],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

/// 应用户主动请求彻底清除旧 `cloud_account` 表中历史遗留的 PikPak 凭据。
pub fn clear_legacy_pikpak_account(tx: &Transaction<'_>) -> Result<bool, Error> {
    let deleted = tx.execute("DELETE FROM cloud_account WHERE provider = 'pikpak'", [])?;
    Ok(deleted > 0)
}

/// 同步清理同一数据库目录下所有升级备份文件（`tasks.sqlite.bak-v*`）中残留的旧 `cloud_account` 明文令牌。
pub fn scrub_legacy_pikpak_in_migration_backups(db_path: &Path) -> bool {
    let mut scrubbed_any = false;
    for (_, bak_path) in list_migration_backups(db_path) {
        let Ok(conn) = Connection::open(&bak_path) else {
            continue;
        };
        let _ = conn.pragma_update(None, "secure_delete", true);
        let has_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'cloud_account')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .unwrap_or(false);
        if !has_table {
            continue;
        }
        if let Ok(deleted) = conn.execute("DELETE FROM cloud_account WHERE provider = 'pikpak'", [])
            && deleted > 0
        {
            let _ = conn.execute_batch("VACUUM;");
            scrubbed_any = true;
        }
    }
    scrubbed_any
}

/// 记下云离线任务提交到网盘后网盘给的离线任务编号 `job`（不能为空），清掉提交中的标记；没有这个还没提交过的云离线
/// 任务时报 [`Error::NotFound`]。
pub fn set_cloud_job(tx: &Transaction<'_>, id: TaskId, job: &str) -> Result<(), Error> {
    if job.is_empty() {
        return Err(Error::InvalidInput("网盘给的离线任务编号是空的".to_owned()));
    }
    if tx.execute(
        "UPDATE task SET cloud_job = ?2, cloud_before = NULL
         WHERE id = ?1 AND kind = 'cloud' AND cloud_job IS NULL",
        params![id.0, job],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下云离线任务正要提交：`before` 为提交前网盘上已有的同一链接的离线任务编号，提交结果不明（发出后断开、退出）时
/// 下次按它找这之后新建的那个。没有这个还没提交过的云离线任务时报 [`Error::NotFound`]。
#[cfg(test)]
pub fn set_cloud_before(tx: &Transaction<'_>, id: TaskId, before: &[String]) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET cloud_before = ?2 WHERE id = ?1 AND kind = 'cloud' AND cloud_job IS NULL",
        params![id.0, to_json(&before)],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 网盘上的离线任务不在了（用户在网页或 App 里删了）：清掉记着的编号，继续时重新提交。只用于还没列出文件的；没有
/// 这样的云离线任务时报 [`Error::NotFound`]。
pub fn clear_cloud_job(tx: &Transaction<'_>, id: TaskId) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET cloud_job = NULL, cloud_before = NULL
         WHERE id = ?1 AND kind = 'cloud' AND cloud_root IS NULL",
        [id.0],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下云离线任务第 `seq` 个文件取回到输出位置没有（核心装上了输出、还没校验）；没有这个文件时报
/// [`Error::NotFound`]。记为没取回时一并记为没下完。
pub fn set_cloud_file_fetched(
    tx: &Transaction<'_>,
    id: TaskId,
    seq: usize,
    fetched: bool,
) -> Result<(), Error> {
    let seq = i64::try_from(seq).expect("文件数远小于 i64 的上限");
    if tx.execute(
        "UPDATE cloud_file SET fetched = ?3, done = done AND ?3 WHERE task_id = ?1 AND seq = ?2",
        params![id.0, seq, fetched],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下云离线任务第 `seq` 个文件下完（校验过）没有；没有这个文件时报 [`Error::NotFound`]，还没取回的记为下完违反
/// 表的约束。
pub fn set_cloud_file_done(
    tx: &Transaction<'_>,
    id: TaskId,
    seq: usize,
    done: bool,
) -> Result<(), Error> {
    let seq = i64::try_from(seq).expect("文件数远小于 i64 的上限");
    if tx.execute(
        "UPDATE cloud_file SET done = ?3 WHERE task_id = ?1 AND seq = ?2",
        params![id.0, seq, done],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下云离线任务第 `seq` 个文件跳过（定下根之后用户在网盘上删了它），一并记为没取回、没下完：调用方已确认输出
/// 位置上没有它。没有这个文件时报 [`Error::NotFound`]。
pub fn set_cloud_file_skipped(tx: &Transaction<'_>, id: TaskId, seq: usize) -> Result<(), Error> {
    let seq = i64::try_from(seq).expect("文件数远小于 i64 的上限");
    if tx.execute(
        "UPDATE cloud_file SET skipped = 1, fetched = 0, done = 0 WHERE task_id = ?1 AND seq = ?2",
        params![id.0, seq],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 登录了的 PikPak 账号；没登录时为 None。
#[cfg(test)]
pub fn pikpak_account(tx: &Transaction<'_>) -> Result<Option<Account>, Error> {
    Ok(tx
        .query_row(
            "SELECT user_id, device_id, refresh_token, access_token, access_expires_at
             FROM cloud_account WHERE provider = 'pikpak'",
            [],
            |row| {
                Ok(Account {
                    user_id: row.get(0)?,
                    device_id: row.get(1)?,
                    refresh_token: row.get(2)?,
                    access_token: row.get(3)?,
                    access_expires_at: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// 记下 PikPak 账号（替换已有的）；None 为退出登录。
#[cfg(test)]
pub fn set_pikpak_account(tx: &Transaction<'_>, account: Option<&Account>) -> Result<(), Error> {
    match account {
        Some(account) => tx.execute(
            "INSERT OR REPLACE INTO cloud_account
                 (provider, user_id, device_id, refresh_token, access_token, access_expires_at)
             VALUES ('pikpak', ?1, ?2, ?3, ?4, ?5)",
            params![
                account.user_id,
                account.device_id,
                account.refresh_token,
                account.access_token,
                account.access_expires_at
            ],
        )?,
        None => tx.execute("DELETE FROM cloud_account WHERE provider = 'pikpak'", [])?,
    };
    Ok(())
}

/// 表里的一行，原样读出、未校验。
struct Row {
    id: i64,
    kind: String,
    title: String,
    url: String,
    headers: String,
    preference: Option<String>,
    output_kind: Option<String>,
    mp4_path: Option<String>,
    hls_path: Option<String>,
    live: Option<bool>,
    file_path: Option<String>,
    file_length: Option<i64>,
    file_etag: Option<String>,
    file_last_modified: Option<String>,
    file_content_type: Option<String>,
    chunk_size: Option<i64>,
    work_dir: Option<String>,
    status: String,
    error: Option<String>,
    failure: Option<String>,
    created_at: i64,
    total: Option<i64>,
    duration_ms: Option<i64>,
    bytes: Option<i64>,
    width: Option<u32>,
    height: Option<u32>,
    write_only: bool,
    file_accepts_ranges: Option<bool>,
    torrent_info_hash: Option<String>,
    torrent_root: Option<String>,
    torrent_seeding: Option<bool>,
    cloud_provider: Option<String>,
    cloud_job: Option<String>,
    cloud_folder: Option<String>,
    cloud_root: Option<String>,
    cloud_user: Option<String>,
    cloud_before: Option<String>,
    web_extractor: Option<String>,
    web_video_id: Option<String>,
    web_video: Option<String>,
    web_audio: Option<String>,
    web_container: Option<String>,
    web_path: Option<String>,
    folder: Option<String>,
    ask: Option<String>,
    finished_at: Option<i64>,
    active_ms: i64,
    web_plugin: Option<String>,
    cookie_reason: Option<String>,
    source_page: Option<String>,
    auto_categorize: bool,
    queue_pos: i64,
    speed_limit: Option<i64>,
    overwrite: bool,
    renamed_from: Option<String>,
    sha256: Option<String>,
    md5: Option<String>,
    expected_checksum: Option<String>,
    audio_only: bool,
    source_browser: Option<String>,
    batch_id: Option<i64>,
    file_etag_origin: Option<String>,
    plugin_account: Option<String>,
    account_wait: Option<String>,
    web_saved_bytes: i64,
    recording: Option<String>,
    segment_bytes: bool,
    proxy: Option<String>,
    hls_container: String,
    hls_subtitles: String,
    media_summary: Option<String>,
    scheduled_at: Option<i64>,
    torrent_sequential: bool,
    torrent_first_last: bool,
    hls_clip_start_ms: Option<i64>,
    hls_clip_end_ms: Option<i64>,
    failure_detail: Option<String>,
    live_options: Option<String>,
    flv_live: bool,
    flv_segments: Option<String>,
    web_subtitles: Option<String>,
    web_subtitle_delivery: Option<String>,
    cloud_plugin: Option<String>,
}

impl Row {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
        Ok(Row {
            id: row.get(0)?,
            kind: row.get(1)?,
            title: row.get(2)?,
            url: row.get(3)?,
            headers: row.get(4)?,
            preference: row.get(5)?,
            output_kind: row.get(6)?,
            mp4_path: row.get(7)?,
            hls_path: row.get(8)?,
            live: row.get(9)?,
            file_path: row.get(10)?,
            file_length: row.get(11)?,
            file_etag: row.get(12)?,
            file_last_modified: row.get(13)?,
            file_content_type: row.get(14)?,
            chunk_size: row.get(15)?,
            work_dir: row.get(16)?,
            status: row.get(17)?,
            error: row.get(18)?,
            failure: row.get(19)?,
            created_at: row.get(20)?,
            total: row.get(21)?,
            duration_ms: row.get(22)?,
            bytes: row.get(23)?,
            width: row.get(24)?,
            height: row.get(25)?,
            write_only: row.get(26)?,
            file_accepts_ranges: row.get(27)?,
            torrent_info_hash: row.get(28)?,
            torrent_root: row.get(29)?,
            torrent_seeding: row.get(30)?,
            cloud_provider: row.get(31)?,
            cloud_job: row.get(32)?,
            cloud_folder: row.get(33)?,
            cloud_root: row.get(34)?,
            cloud_user: row.get(35)?,
            cloud_before: row.get(36)?,
            web_extractor: row.get(37)?,
            web_video_id: row.get(38)?,
            web_video: row.get(39)?,
            web_audio: row.get(40)?,
            web_container: row.get(41)?,
            web_path: row.get(42)?,
            folder: row.get(43)?,
            ask: row.get(44)?,
            finished_at: row.get(45)?,
            active_ms: row.get(46)?,
            web_plugin: row.get(47)?,
            cookie_reason: row.get(48)?,
            source_page: row.get(49)?,
            auto_categorize: row.get(50)?,
            queue_pos: row.get(51)?,
            speed_limit: row.get(52)?,
            overwrite: row.get(53)?,
            renamed_from: row.get(54)?,
            sha256: row.get(55)?,
            md5: row.get(56)?,
            expected_checksum: row.get(57)?,
            audio_only: row.get(58)?,
            source_browser: row.get(59)?,
            batch_id: row.get(60)?,
            file_etag_origin: row.get(61)?,
            plugin_account: row.get(62)?,
            account_wait: row.get(63)?,
            web_saved_bytes: row.get(64)?,
            recording: row.get(65)?,
            segment_bytes: row.get(66)?,
            proxy: row.get(67)?,
            hls_container: row.get(68)?,
            hls_subtitles: row.get(69)?,
            media_summary: row.get(70)?,
            scheduled_at: row.get(71)?,
            torrent_sequential: row.get(72)?,
            torrent_first_last: row.get(73)?,
            hls_clip_start_ms: row.get(74)?,
            hls_clip_end_ms: row.get(75)?,
            failure_detail: row.get(76)?,
            live_options: row.get(77)?,
            flv_live: row.get(78)?,
            flv_segments: row.get(79)?,
            web_subtitles: row.get(80)?,
            web_subtitle_delivery: row.get(81)?,
            cloud_plugin: row.get(82)?,
        })
    }

    fn into_task(self) -> Result<Task, Error> {
        let id = TaskId(self.id);
        let corrupt = |what: &str| Error::Corrupt(format!("任务 {} 的{what}", self.id));
        let url = self.url.parse().map_err(|_| corrupt("地址"))?;
        let headers: Vec<(String, String)> =
            serde_json::from_str(&self.headers).map_err(|_| corrupt("请求头"))?;
        let cloud = match (
            self.cloud_provider,
            self.cloud_user,
            self.cloud_job,
            self.cloud_folder,
            self.cloud_root,
        ) {
            (None, None, None, None, None) => None,
            (Some(provider), Some(user), job, Some(folder), root)
                if job.is_some() || root.is_none() =>
            {
                let folder = PathBuf::from(folder);
                let root = root.map(PathBuf::from);
                if !folder.is_absolute()
                    || root.as_deref().is_some_and(|root| !named_absolute(root))
                {
                    return Err(corrupt("云离线的保存目录或内容的根"));
                }
                let before = self
                    .cloud_before
                    .map(|text| serde_json::from_str::<Vec<String>>(&text))
                    .transpose()
                    .map_err(|_| corrupt("提交前已有的离线任务"))?;
                Some(CloudSpec {
                    provider: parse_provider(&provider).ok_or_else(|| corrupt("网盘"))?,
                    plugin: self.cloud_plugin,
                    user,
                    job,
                    before,
                    folder,
                    root,
                })
            }
            _ => return Err(corrupt("云离线的各列")),
        };
        let web = match (
            self.web_extractor,
            self.web_video_id,
            self.web_container,
            self.web_path,
            self.web_plugin,
        ) {
            (None, None, None, None, None)
                if self.web_video.is_none() && self.web_audio.is_none() =>
            {
                None
            }
            (Some(extractor), Some(video_id), Some(container), Some(path), Some(plugin))
                if self.web_video.is_some() || self.web_audio.is_some() =>
            {
                let path = PathBuf::from(path);
                if !named_absolute(&path) {
                    return Err(corrupt("网页视频的输出"));
                }
                let format = |text: Option<String>| {
                    text.map(|text| {
                        serde_json::from_str::<StoredFormat>(&text)
                            .map(FormatKey::from)
                            .map_err(|_| corrupt("网页视频的格式"))
                    })
                    .transpose()
                };
                let subtitles: Vec<crate::WebSubtitleSpec> = self
                    .web_subtitles
                    .map(|text| {
                        serde_json::from_str(&text).map_err(|_| corrupt("网页视频的字幕选择"))
                    })
                    .transpose()?
                    .unwrap_or_default();
                let subtitle_delivery = self
                    .web_subtitle_delivery
                    .as_deref()
                    .map(|code| {
                        crate::SubtitleDelivery::parse(code)
                            .ok_or_else(|| corrupt("网页视频的字幕交付方式"))
                    })
                    .transpose()?
                    .unwrap_or_default();
                Some(WebSpec {
                    extractor,
                    video_id,
                    video: format(self.web_video)?,
                    audio: format(self.web_audio)?,
                    container: parse_container(&container).ok_or_else(|| corrupt("容器"))?,
                    path,
                    plugin,
                    subtitles,
                    subtitle_delivery,
                })
            }
            _ => return Err(corrupt("网页视频的各列")),
        };
        let pending = match (self.kind.as_str(), self.folder.map(PathBuf::from)) {
            ("pending", Some(folder)) if folder.is_absolute() => Some(PendingSpec {
                folder,
                auto_categorize: self.auto_categorize,
                torrent_info_hash: None,
            }),
            ("pending", _) => return Err(corrupt("保存目录")),
            (_, None) => None,
            (_, Some(_)) => return Err(corrupt("保存目录")),
        };
        if self.kind != "hls" && self.audio_only {
            return Err(corrupt("仅音频标记"));
        }
        let kind = match (
            self.kind.as_str(),
            self.preference,
            self.output_kind,
            self.live,
            self.file_path,
            self.file_accepts_ranges,
            self.torrent_info_hash,
            self.torrent_root,
        ) {
            ("hls", Some(preference), Some(output_kind), Some(live), None, None, None, None)
                if cloud.is_none() && web.is_none() =>
            {
                let preference: StoredPreference =
                    serde_json::from_str(&preference).map_err(|_| corrupt("选轨偏好"))?;
                let output = output_spec(
                    &output_kind,
                    &self.hls_container,
                    self.mp4_path,
                    self.hls_path,
                )
                .ok_or_else(|| corrupt("输出"))?;
                if self.audio_only
                    && !matches!(output, OutputSpec::Mp4(_) | OutputSpec::Matroska(_))
                {
                    return Err(corrupt("仅音频输出"));
                }
                let subtitles = crate::SubtitleDelivery::parse(&self.hls_subtitles)
                    .ok_or_else(|| corrupt("字幕输出方式"))?;
                let clip = match (self.hls_clip_start_ms, self.hls_clip_end_ms) {
                    (None, None) => None,
                    (Some(start), end) if !live => {
                        let start = u64::try_from(start).map_err(|_| corrupt("裁切起点"))?;
                        let end = end
                            .map(|ms| u64::try_from(ms).map_err(|_| corrupt("裁切终点")))
                            .transpose()?;
                        Some(
                            crate::ClipRange::from_millis(start, end)
                                .map_err(|_| corrupt("裁切区间"))?,
                        )
                    }
                    _ => return Err(corrupt("裁切区间")),
                };
                let live_options = match self.live_options {
                    Some(ref text) if live => {
                        let parsed: crate::LiveRecordOptions =
                            serde_json::from_str(text).map_err(|_| corrupt("直播录制选项"))?;
                        parsed.validate().map_err(|_| corrupt("直播录制选项"))?;
                        parsed
                    }
                    None => crate::LiveRecordOptions::default(),
                    Some(_) => return Err(corrupt("直播录制选项")),
                };
                if self.flv_live {
                    if !live {
                        return Err(corrupt("HTTP-FLV 直播标志"));
                    }
                    let path = match output {
                        OutputSpec::Mp4(path) | OutputSpec::Matroska(path) => path,
                        _ => return Err(corrupt("HTTP-FLV 输出路径")),
                    };
                    let container = crate::FlvLiveContainer::parse(&self.hls_container)
                        .ok_or_else(|| corrupt("HTTP-FLV 容器"))?;
                    Kind::FlvLive(crate::FlvLiveSpec {
                        path,
                        container,
                        max_duration_secs: live_options.max_duration_secs,
                    })
                } else {
                    Kind::Hls(HlsSpec {
                        preference,
                        output,
                        live,
                        audio_only: self.audio_only,
                        subtitles,
                        clip,
                        live_options,
                    })
                }
            }
            ("file", None, None, None, Some(path), Some(accepts_ranges), None, None)
                if cloud.is_none() && web.is_none() =>
            {
                let path = PathBuf::from(path);
                if !named_absolute(&path) {
                    return Err(corrupt("输出"));
                }
                let length = self
                    .file_length
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| corrupt("文件的字节数"))?;
                let chunk_size = self
                    .chunk_size
                    .map(|size| u64::try_from(size).ok().and_then(std::num::NonZeroU64::new))
                    .map(|size| size.ok_or_else(|| corrupt("每个请求的字节数")))
                    .transpose()?;
                Kind::File(FileSpec {
                    path,
                    expected: Expected {
                        length,
                        accepts_ranges,
                        etag: self.file_etag,
                        etag_origin: self.file_etag_origin,
                        last_modified: self.file_last_modified,
                        content_type: self.file_content_type,
                    },
                    chunk_size,
                })
            }
            ("torrent", None, None, None, None, None, Some(info_hash), Some(root))
                if cloud.is_none() && web.is_none() =>
            {
                let root = PathBuf::from(root);
                if !named_absolute(&root) {
                    return Err(corrupt("内容的根"));
                }
                Kind::Torrent(TorrentSpec {
                    info_hash,
                    root,
                    sequential: self.torrent_sequential,
                    prioritize_first_last: self.torrent_first_last,
                })
            }
            ("cloud", None, None, None, None, None, None, None) if web.is_none() => {
                Kind::Cloud(cloud.ok_or_else(|| corrupt("云离线的各列"))?)
            }
            ("web", None, None, None, None, None, None, None) if cloud.is_none() => {
                Kind::Web(web.ok_or_else(|| corrupt("网页视频的各列"))?)
            }
            // 来源是种子时带着种子的编号（供新建任务与批量预览查重）
            ("pending", None, None, None, None, None, info_hash, None)
                if cloud.is_none() && web.is_none() =>
            {
                let mut spec = pending.ok_or_else(|| corrupt("保存目录"))?;
                spec.torrent_info_hash = info_hash;
                Kind::Pending(spec)
            }
            _ => return Err(corrupt("种类")),
        };
        let settled = !matches!(kind, Kind::Pending(_));
        let work_dir = match self.work_dir.map(PathBuf::from) {
            Some(dir) if !named_absolute(&dir) => return Err(corrupt("任务目录")),
            dir => dir,
        };
        let total = self
            .total
            .map(usize::try_from)
            .transpose()
            .map_err(|_| corrupt("总片数"))?;
        let media = self
            .media_summary
            .map(|text| serde_json::from_str::<crate::MediaSummary>(&text).map(Box::new))
            .transpose()
            .map_err(|_| corrupt("成品轨道明细"))?;
        let result = match (self.bytes, self.width, self.height) {
            (None, None, None) if self.duration_ms.is_none() => None,
            (Some(bytes), width, height) if width.is_some() == height.is_some() => Some(Finished {
                duration: self
                    .duration_ms
                    .map(|ms| u64::try_from(ms).map(Duration::from_millis))
                    .transpose()
                    .map_err(|_| corrupt("时长"))?,
                bytes: u64::try_from(bytes).map_err(|_| corrupt("字节数"))?,
                segment_bytes: self.segment_bytes,
                resolution: width.zip(height),
                media,
            }),
            _ => return Err(corrupt("写出的结果")),
        };
        let status = match (self.status.as_str(), self.error, self.failure, self.ask) {
            ("preparing", None, None, None) if !settled => Status::Preparing,
            ("waiting", None, None, Some(ask)) => {
                let parsed = Ask::parse(&ask).ok_or_else(|| corrupt("在等什么"))?;
                let allowed =
                    !settled || (parsed == Ask::AccountRequired && matches!(kind, Kind::Web(_)));
                if !allowed {
                    return Err(corrupt("状态"));
                }
                Status::Waiting(parsed)
            }
            ("running", None, None, None) if settled => Status::Running,
            ("queued", None, None, None) if settled => Status::Queued,
            ("paused", None, None, None) => Status::Paused,
            ("failed", Some(message), Some(code), None) => Status::Failed(Failure {
                kind: match FailureKind::parse(&code).ok_or_else(|| corrupt("失败的种类"))? {
                    FailureKind::WebCookies(_) => FailureKind::WebCookies(
                        self.cookie_reason
                            .as_deref()
                            .map(serde_json::from_str)
                            .transpose()
                            .map_err(|_| corrupt("Cookie 读取失败的原因"))?,
                    ),
                    other => other,
                },
                message,
                detail: self
                    .failure_detail
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|_| corrupt("失败详情"))?,
            }),
            ("done", None, None, None) if settled => Status::Done,
            ("discard-unfinished", None, None, None) => Status::DiscardUnfinished,
            _ => return Err(corrupt("状态")),
        };
        let active = u64::try_from(self.active_ms)
            .map(Duration::from_millis)
            .map_err(|_| corrupt("运行时长"))?;
        let source_page = self
            .source_page
            .map(|text| Url::parse(&text).map_err(|_| corrupt("来源网页地址")))
            .transpose()?;
        let speed_limit = self
            .speed_limit
            .map(|v| {
                u64::try_from(v)
                    .ok()
                    .and_then(NonZeroU64::new)
                    .ok_or_else(|| corrupt("单任务限速"))
            })
            .transpose()?;
        let source_browser = self
            .source_browser
            .as_deref()
            .map(|code| BrowserKind::parse(code).ok_or_else(|| corrupt("来源浏览器")))
            .transpose()?;
        let account_wait: Option<AccountWait> = self
            .account_wait
            .map(|text| serde_json::from_str(&text).map_err(|_| corrupt("账号等待信息")))
            .transpose()?;
        if (status == Status::Waiting(Ask::AccountRequired)) != account_wait.is_some() {
            return Err(corrupt("账号等待信息"));
        }
        if let Some(ref acc) = self.plugin_account {
            solen_plugin::validate_account_id(acc).map_err(|_| corrupt("插件账号编号"))?;
            if !matches!(kind, Kind::Pending(_) | Kind::Web(_)) {
                return Err(corrupt("插件账号列"));
            }
        }
        let web_saved_bytes =
            u64::try_from(self.web_saved_bytes).map_err(|_| corrupt("网页暂存进度"))?;
        if !matches!(kind, Kind::Web(_)) && web_saved_bytes != 0 {
            return Err(corrupt("网页暂存进度"));
        }
        let recording = if let Some(text) = self.recording {
            let log: crate::RecordingLog =
                serde_json::from_str(&text).map_err(|_| corrupt("录制记录"))?;
            if !log.valid()
                || !(matches!(&kind, Kind::Hls(hls) if hls.live)
                    || matches!(&kind, Kind::FlvLive(_)))
            {
                return Err(corrupt("录制记录"));
            }
            log
        } else {
            crate::RecordingLog::default()
        };
        let flv_segments = if let Some(text) = self.flv_segments {
            if !matches!(&kind, Kind::FlvLive(_)) {
                return Err(corrupt("HTTP-FLV 分段记录"));
            }
            serde_json::from_str(&text).map_err(|_| corrupt("HTTP-FLV 分段记录"))?
        } else {
            Vec::new()
        };
        Ok(Task {
            id,
            spec: TaskSpec {
                title: self.title,
                url,
                headers,
                source_page,
                source_browser,
                kind,
            },
            status,
            work_dir,
            created_at: self.created_at,
            total,
            result,
            write_only: self.write_only,
            seeding: self.torrent_seeding.unwrap_or(false),
            finished_at: self.finished_at,
            active,
            queue_pos: self.queue_pos,
            proxy: crate::TaskProxy(self.proxy.as_deref().map(parse_proxy).transpose()?),
            speed_limit,
            overwrite: self.overwrite,
            renamed_from: self.renamed_from,
            checksums: Checksums {
                sha256: self.sha256,
                md5: self.md5,
            },
            expected_checksum: self.expected_checksum,
            batch_id: self.batch_id.map(crate::BatchId),
            plugin_account: self.plugin_account,
            account_wait,
            web_saved_bytes,
            recording,
            flv_segments,
            scheduled_at: self.scheduled_at,
        })
    }
}

/// 表里的输出列读回成输出；种类与路径对不上、或路径不是以文件名结尾的绝对路径时为 None。
fn output_spec(
    kind: &str,
    container: &str,
    mp4: Option<String>,
    hls: Option<String>,
) -> Option<OutputSpec> {
    let output = match (kind, container, mp4, hls) {
        ("mp4", "matroska", Some(mkv), None) => OutputSpec::Matroska(mkv.into()),
        ("mp4", "mp4", Some(mp4), None) => OutputSpec::Mp4(mp4.into()),
        ("hls", _, None, Some(hls)) => OutputSpec::Hls(hls.into()),
        ("both", _, Some(mp4), Some(hls)) => OutputSpec::Both {
            mp4: mp4.into(),
            hls: hls.into(),
        },
        _ => return None,
    };
    let valid = match &output {
        OutputSpec::Mp4(path) | OutputSpec::Matroska(path) | OutputSpec::Hls(path) => {
            named_absolute(path)
        }
        OutputSpec::Both { mp4, hls } => named_absolute(mp4) && named_absolute(hls),
    };
    valid.then_some(output)
}

/// 是以文件名结尾的绝对路径（不以 `..` 或根结尾）。
fn named_absolute(path: &Path) -> bool {
    path.is_absolute() && path.file_name().is_some()
}

/// 种类在表里的写法（表上有 CHECK）。
fn kind_code(kind: &Kind) -> &'static str {
    match kind {
        Kind::Pending(_) => "pending",
        Kind::Hls(_) | Kind::FlvLive(_) => "hls",
        Kind::File(_) => "file",
        Kind::Torrent(_) => "torrent",
        Kind::Cloud(_) => "cloud",
        Kind::Web(_) => "web",
    }
}

/// 网页视频合并后的容器在表里的写法（表上有 CHECK）。
fn container_code(container: Container) -> &'static str {
    match container {
        Container::Mp4 => "mp4",
        Container::Matroska => "matroska",
        Container::Original => "original",
    }
}

/// [`container_code`] 的反过来；认不出时为 None。
fn parse_container(code: &str) -> Option<Container> {
    match code {
        "mp4" => Some(Container::Mp4),
        "matroska" => Some(Container::Matroska),
        "original" => Some(Container::Original),
        _ => None,
    }
}

/// 网盘在表里的写法（表上有 CHECK）。
fn provider_code(provider: CloudProvider) -> &'static str {
    match provider {
        CloudProvider::PikPak => "pikpak",
        CloudProvider::Plugin => "plugin",
    }
}

/// [`provider_code`] 的反过来；认不出时为 None。
fn parse_provider(code: &str) -> Option<CloudProvider> {
    match code {
        "pikpak" => Some(CloudProvider::PikPak),
        "plugin" => Some(CloudProvider::Plugin),
        _ => None,
    }
}

/// 输出路径在表里的写法：须是以文件名结尾的绝对路径（读回时同样核对），且是 UTF-8。
fn named_utf8(path: &Path) -> Result<String, Error> {
    if !named_absolute(path) {
        return Err(Error::InvalidInput(format!(
            "输出不是以文件名结尾的绝对路径：{}",
            path.display()
        )));
    }
    utf8(path)
}

/// 第 5 版：设置加外观主题，写法见 [`theme_code`]，没设过为日蚀。
fn add_theme(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "ALTER TABLE settings ADD COLUMN
            theme TEXT NOT NULL DEFAULT 'eclipse' CHECK (theme IN ('eclipse', 'blood-moon'));",
    )?;
    Ok(())
}

/// 路径在表里的写法：须是 UTF-8（核心对输出路径的要求相同）。
fn utf8(path: &Path) -> Result<String, Error> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidInput(format!("路径不是 UTF-8：{}", path.display())))
}

/// 读出设置；保存目录不是绝对路径、代理（含 BT 的）或主题认不出、做种的数不是正数时报 [`Error::Corrupt`]。
pub fn settings(tx: &Transaction<'_>) -> Result<Settings, Error> {
    struct Row {
        folder: Option<String>,
        proxy: String,
        theme: String,
        seed: bool,
        ratio: Option<u32>,
        minutes: Option<u32>,
        upload: Option<u32>,
        check_updates: bool,
        torrent_proxy: Option<String>,
        torrent_port: Option<u16>,
        dht_bootstrap_nodes: Option<String>,
        web_preference: String,
        confirm_before_start: bool,
        web_pages: u8,
        control_enabled: bool,
        control_port: Option<u16>,
        language: Option<String>,
        max_concurrent: u8,
        download_limit: Option<i64>,
        categorize: bool,
        categories: String,
        on_duplicate: String,
        checksum: String,
        max_height: Option<u32>,
        browser_settings: Option<String>,
        clipboard_monitor: bool,
        system_notifications: bool,
        schedule: Option<String>,
        aria2_enabled: bool,
        aria2_port: Option<u16>,
        stream_player: String,
        update_mode: String,
        required_audio_languages: String,
        required_subtitle_languages: String,
        mcp_enabled: bool,
        mcp_port: Option<u16>,
        mcp_allow_query: bool,
        mcp_allow_search: bool,
        mcp_allow_create: bool,
        mcp_allow_lan: bool,
        mcp_storage_grants: String,
    }
    let row = tx.query_row(
        "SELECT folder, proxy, theme, seed, seed_ratio_percent, seed_minutes, upload_limit, check_updates,
                torrent_proxy, torrent_port, dht_bootstrap_nodes, web_preference, confirm_before_start,
                web_pages, control_enabled, control_port, language, max_concurrent, download_limit,
                categorize, categories, on_duplicate, checksum, max_height, browser_settings,
                clipboard_monitor, system_notifications, schedule, aria2_enabled, aria2_port, stream_player,
                update_mode, required_audio_languages, required_subtitle_languages,
                mcp_enabled, mcp_port, mcp_allow_query, mcp_allow_search, mcp_allow_create,
                mcp_allow_lan, mcp_storage_grants
         FROM settings WHERE id = 1",
        [],
        |row| {
            Ok(Row {
                folder: row.get(0)?,
                proxy: row.get(1)?,
                theme: row.get(2)?,
                seed: row.get(3)?,
                ratio: row.get(4)?,
                minutes: row.get(5)?,
                upload: row.get(6)?,
                check_updates: row.get(7)?,
                torrent_proxy: row.get(8)?,
                torrent_port: row.get(9)?,
                dht_bootstrap_nodes: row.get(10)?,
                web_preference: row.get(11)?,
                confirm_before_start: row.get(12)?,
                web_pages: row.get(13)?,
                control_enabled: row.get(14)?,
                control_port: row.get(15)?,
                language: row.get(16)?,
                max_concurrent: row.get(17)?,
                download_limit: row.get(18)?,
                categorize: row.get(19)?,
                categories: row.get(20)?,
                on_duplicate: row.get(21)?,
                checksum: row.get(22)?,
                max_height: row.get(23)?,
                browser_settings: row.get(24)?,
                clipboard_monitor: row.get(25)?,
                system_notifications: row.get(26)?,
                schedule: row.get(27)?,
                aria2_enabled: row.get(28)?,
                aria2_port: row.get(29)?,
                stream_player: row.get(30)?,
                update_mode: row.get(31)?,
                required_audio_languages: row.get(32)?,
                required_subtitle_languages: row.get(33)?,
                mcp_enabled: row.get(34)?,
                mcp_port: row.get(35)?,
                mcp_allow_query: row.get(36)?,
                mcp_allow_search: row.get(37)?,
                mcp_allow_create: row.get(38)?,
                mcp_allow_lan: row.get(39)?,
                mcp_storage_grants: row.get(40)?,
            })
        },
    )?;
    let Row {
        folder,
        proxy,
        theme,
        seed,
        ratio,
        minutes,
        upload,
        check_updates: _legacy_check_updates,
        torrent_proxy,
        torrent_port,
        dht_bootstrap_nodes,
        web_preference,
        confirm_before_start,
        web_pages,
        control_enabled,
        control_port,
        language,
        max_concurrent,
        download_limit,
        categorize,
        categories,
        on_duplicate,
        checksum,
        max_height,
        browser_settings,
        clipboard_monitor,
        system_notifications,
        schedule,
        aria2_enabled,
        aria2_port,
        stream_player,
        update_mode,
        required_audio_languages,
        required_subtitle_languages,
        mcp_enabled,
        mcp_port,
        mcp_allow_query,
        mcp_allow_search,
        mcp_allow_create,
        mcp_allow_lan,
        mcp_storage_grants,
    } = row;
    let mcp_storage_grants = {
        let parsed: Vec<String> = serde_json::from_str(&mcp_storage_grants)
            .map_err(|_| Error::Corrupt("设置里的 MCP 存储授权列表".to_owned()))?;
        crate::settings::normalize_mcp_storage_grants(&parsed)
            .map_err(|_| Error::Corrupt("设置里的 MCP 存储授权列表".to_owned()))?
    };
    let parse_lang_list = |raw: &str, what: &str| -> Result<Vec<String>, Error> {
        let parsed: Vec<String> =
            serde_json::from_str(raw).map_err(|_| Error::Corrupt(format!("设置里的{what}")))?;
        crate::settings::normalize_track_languages(&parsed)
            .map_err(|_| Error::Corrupt(format!("设置里的{what}")))
    };
    let required_audio_languages = parse_lang_list(&required_audio_languages, "必选音轨语言")?;
    let required_subtitle_languages =
        parse_lang_list(&required_subtitle_languages, "必选字幕语言")?;
    let update_mode = UpdateMode::parse(&update_mode)
        .ok_or_else(|| Error::Corrupt("设置里的更新策略".to_owned()))?;
    let check_updates = update_mode.checks_automatically();
    let torrent_port = torrent_port.filter(|port| Settings::TORRENT_PORT.contains(port));
    let dht_bootstrap_nodes = match dht_bootstrap_nodes {
        None => Vec::new(),
        Some(text) => {
            let parsed: Vec<String> = serde_json::from_str(&text)
                .map_err(|_| Error::Corrupt("设置里的 DHT 引导节点".to_owned()))?;
            crate::settings::normalize_dht_bootstrap_nodes(&parsed)
                .map_err(|_| Error::Corrupt("设置里的 DHT 引导节点".to_owned()))?
        }
    };
    let control_port = match control_port {
        Some(port) => NonZeroU16::new(port)
            .ok_or_else(|| Error::Corrupt("设置里控制协议的端口".to_owned()))?,
        None => Settings::CONTROL_PORT,
    };
    let aria2_port = match aria2_port {
        Some(port) => NonZeroU16::new(port)
            .ok_or_else(|| Error::Corrupt("设置里 aria2 RPC 的端口".to_owned()))?,
        None => Settings::ARIA2_PORT,
    };
    let mcp_port = match mcp_port {
        Some(port) => NonZeroU16::new(port)
            .ok_or_else(|| Error::Corrupt("设置里 MCP Server 的端口".to_owned()))?,
        None => Settings::MCP_PORT,
    };
    let torrent_proxy = torrent_proxy
        .map(|text| {
            Url::parse(&text)
                .ok()
                .filter(|url| crate::socks::check(url).is_ok())
                .ok_or_else(|| Error::Corrupt("设置里的 BT 代理".to_owned()))
        })
        .transpose()?;
    let positive = |value: Option<u32>, what: &str| {
        value
            .map(|value| {
                NonZeroU32::new(value).ok_or_else(|| Error::Corrupt(format!("设置里的{what}")))
            })
            .transpose()
    };
    let seeding = if seed {
        Seeding::Until {
            ratio_percent: positive(ratio, "做种分享率")?,
            minutes: positive(minutes, "做种时长")?,
        }
    } else {
        Seeding::Off
    };
    let upload_limit = positive(upload, "上传限速")?;
    let max_height = positive(max_height, "画质上限")?;
    let folder = folder
        .map(PathBuf::from)
        .map(|folder| {
            folder
                .is_absolute()
                .then_some(folder)
                .ok_or_else(|| Error::Corrupt("设置里的保存目录".to_owned()))
        })
        .transpose()?;
    Ok(Settings {
        folder,
        proxy: parse_proxy(&proxy)?,
        theme: parse_theme(&theme)?,
        language: language
            .as_deref()
            .map(|tag| {
                crate::Language::from_tag(tag)
                    .ok_or_else(|| Error::Corrupt("设置里的界面语言".into()))
            })
            .transpose()?,
        seeding,
        upload_limit,
        check_updates,
        update_mode,
        torrent_proxy,
        torrent_port,
        dht_bootstrap_nodes,
        web_preference: match web_preference.as_str() {
            "compatible" => crate::web::Preference::Compatible,
            "quality" => crate::web::Preference::Quality,
            _ => return Err(Error::Corrupt("设置里的画质取向".to_owned())),
        },
        max_height,
        confirm_before_start,
        web_pages,
        control_enabled,
        control_port,
        aria2_enabled,
        aria2_port,
        mcp_enabled,
        mcp_port,
        mcp_allow_query,
        mcp_allow_search,
        mcp_allow_create,
        mcp_allow_lan,
        mcp_storage_grants,
        max_concurrent,
        download_limit: download_limit
            .map(|v| {
                u64::try_from(v)
                    .ok()
                    .and_then(NonZeroU64::new)
                    .ok_or_else(|| Error::Corrupt("设置里的全局下载限速".to_owned()))
            })
            .transpose()?,
        categorize,
        categories: CategoryRules::from_json(&categories)?,
        on_duplicate: DuplicatePolicy::parse(&on_duplicate)
            .ok_or_else(|| Error::Corrupt("设置里的重名策略".to_owned()))?,
        checksum: ChecksumMode::parse(&checksum)
            .ok_or_else(|| Error::Corrupt("设置里的完成后校验".to_owned()))?,
        clipboard_monitor,
        system_notifications,
        browser: match browser_settings {
            None => BrowserSettings::default(),
            Some(text) => serde_json::from_str::<BrowserSettings>(&text)
                .map_err(|_| Error::Corrupt("设置里的浏览器扩展规则".to_owned()))?
                .normalized()
                .map_err(|_| Error::Corrupt("设置里的浏览器扩展规则".to_owned()))?,
        },
        schedule: match schedule {
            None => crate::DownloadSchedule::default(),
            Some(text) => {
                let parsed: crate::DownloadSchedule = serde_json::from_str(&text)
                    .map_err(|_| Error::Corrupt("设置里的分时段调度计划".to_owned()))?;
                parsed
                    .check()
                    .map_err(|_| Error::Corrupt("设置里的分时段调度计划".to_owned()))?;
                parsed
            }
        },
        stream_player: StreamPlayerMode::parse(&stream_player)
            .ok_or_else(|| Error::Corrupt("设置里的边下边播播放器".to_owned()))?,
        required_audio_languages,
        required_subtitle_languages,
    })
}

/// 记下同时下载任务数上限（1 到 10，表上有 CHECK）。
pub fn set_max_concurrent(tx: &Transaction<'_>, count: u8) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET max_concurrent = ?1 WHERE id = 1",
        params![count],
    )?;
    Ok(())
}

/// 记下全局下载限速（字节每秒；None 为不限）。超过 `i64::MAX` 时拒绝写入。
pub fn set_download_limit(tx: &Transaction<'_>, limit: Option<NonZeroU64>) -> Result<(), Error> {
    let value = match limit {
        Some(v) => Some(i64::try_from(v.get()).map_err(|_| {
            Error::InvalidInput(format!("限速值超出允许范围（最大 {} 字节/秒）", i64::MAX))
        })?),
        None => None,
    };
    tx.execute(
        "UPDATE settings SET download_limit = ?1 WHERE id = 1",
        params![value],
    )?;
    Ok(())
}

/// 记下是否启用按类型分目录。
pub fn set_categorize(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET categorize = ?1 WHERE id = 1",
        params![enabled],
    )?;
    Ok(())
}

/// 记下按类型分目录规则。
pub fn set_categories(tx: &Transaction<'_>, rules: &CategoryRules) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET categories = ?1 WHERE id = 1",
        [rules.to_json()],
    )?;
    Ok(())
}

/// 记下重名文件处理策略。
pub fn set_on_duplicate(tx: &Transaction<'_>, policy: DuplicatePolicy) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET on_duplicate = ?1 WHERE id = 1",
        [policy.code()],
    )?;
    Ok(())
}

/// 记下完成后校验模式。
pub fn set_checksum(tx: &Transaction<'_>, mode: ChecksumMode) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET checksum = ?1 WHERE id = 1",
        [mode.code()],
    )?;
    Ok(())
}

/// 记下是否监听系统剪贴板。
pub fn set_clipboard_monitor(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET clipboard_monitor = ?1 WHERE id = 1",
        params![enabled],
    )?;
    Ok(())
}

/// 记下是否启用后台系统原生通知。
pub fn set_system_notifications(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET system_notifications = ?1 WHERE id = 1",
        params![enabled],
    )?;
    Ok(())
}

/// 记下分时段并发与全局限速调度计划。
pub fn set_schedule(tx: &Transaction<'_>, schedule: &crate::DownloadSchedule) -> Result<(), Error> {
    let encoded = serde_json::to_string(schedule)
        .map_err(|error| Error::InvalidInput(format!("序列化分时段调度计划失败：{error}")))?;
    tx.execute(
        "UPDATE settings SET schedule = ?1 WHERE id = 1",
        params![encoded],
    )?;
    Ok(())
}

/// 记下边下边播使用的播放器偏好。
pub fn set_stream_player(tx: &Transaction<'_>, mode: StreamPlayerMode) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET stream_player = ?1 WHERE id = 1",
        [mode.code()],
    )?;
    Ok(())
}

/// 记下点播必选音轨语言列表（已规范化）。
pub fn set_required_audio_languages(tx: &Transaction<'_>, langs: &[String]) -> Result<(), Error> {
    let encoded = serde_json::to_string(langs)
        .map_err(|e| Error::InvalidInput(format!("序列化必选音轨语言失败：{e}")))?;
    tx.execute(
        "UPDATE settings SET required_audio_languages = ?1 WHERE id = 1",
        params![encoded],
    )?;
    Ok(())
}

/// 记下点播必选字幕语言列表（已规范化）。
pub fn set_required_subtitle_languages(
    tx: &Transaction<'_>,
    langs: &[String],
) -> Result<(), Error> {
    let encoded = serde_json::to_string(langs)
        .map_err(|e| Error::InvalidInput(format!("序列化必选字幕语言失败：{e}")))?;
    tx.execute(
        "UPDATE settings SET required_subtitle_languages = ?1 WHERE id = 1",
        params![encoded],
    )?;
    Ok(())
}

/// 设置或清除单个任务的定时开始时刻（Unix 秒）。
pub fn set_task_scheduled_at(
    tx: &Transaction<'_>,
    id: TaskId,
    scheduled_at: Option<i64>,
) -> Result<bool, Error> {
    if let Some(ts) = scheduled_at
        && ts <= 0
    {
        return Err(Error::InvalidInput("定时开始时刻必须大于 0".to_owned()));
    }
    let affected = tx.execute(
        "UPDATE task SET scheduled_at = ?2 WHERE id = ?1",
        params![id.0, scheduled_at],
    )?;
    Ok(affected > 0)
}

/// 查出已到达或超过预约时刻（`scheduled_at <= now_unix_secs`）且仍处于暂停/排队状态的任务编号。
pub fn due_scheduled_task_ids(
    tx: &Transaction<'_>,
    now_unix_secs: i64,
) -> Result<Vec<TaskId>, Error> {
    let mut stmt = tx.prepare(
        "SELECT id FROM task
         WHERE status IN ('paused', 'queued')
           AND scheduled_at IS NOT NULL
           AND scheduled_at <= ?1
         ORDER BY scheduled_at ASC, id ASC",
    )?;
    let ids = stmt
        .query_map(params![now_unix_secs], |row| Ok(TaskId(row.get(0)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// 记下打开应用时开不开控制协议。
pub fn set_control_enabled(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET control_enabled = ?1 WHERE id = 1",
        params![enabled],
    )?;
    Ok(())
}

/// 记下控制协议的端口。
pub fn set_control_port(tx: &Transaction<'_>, port: NonZeroU16) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET control_port = ?1 WHERE id = 1",
        params![port.get()],
    )?;
    Ok(())
}

/// 控制协议的令牌；还没生成过时为 None。
pub fn control_token(tx: &Transaction<'_>) -> Result<Option<String>, Error> {
    Ok(tx.query_row(
        "SELECT control_token FROM settings WHERE id = 1",
        [],
        |row| row.get(0),
    )?)
}

/// 记下控制协议的令牌（64 个小写十六进制数字，表上有 CHECK）。
pub fn set_control_token(tx: &Transaction<'_>, token: &str) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET control_token = ?1 WHERE id = 1",
        params![token],
    )?;
    Ok(())
}

/// 记下是否开启本机 aria2 JSON-RPC 2.0 兼容层。
pub fn set_aria2_enabled(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET aria2_enabled = ?1 WHERE id = 1",
        params![enabled],
    )?;
    Ok(())
}

/// 记下本机 aria2 JSON-RPC 2.0 监听端口。
pub fn set_aria2_port(tx: &Transaction<'_>, port: NonZeroU16) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET aria2_port = ?1 WHERE id = 1",
        params![port.get()],
    )?;
    Ok(())
}

/// 本机 aria2 JSON-RPC 2.0 鉴权密钥；还没生成过时为 None。
pub fn aria2_token(tx: &Transaction<'_>) -> Result<Option<String>, Error> {
    Ok(
        tx.query_row("SELECT aria2_token FROM settings WHERE id = 1", [], |row| {
            row.get(0)
        })?,
    )
}

/// 记下本机 aria2 JSON-RPC 2.0 鉴权密钥（至少 8 字节）。
pub fn set_aria2_token(tx: &Transaction<'_>, token: &str) -> Result<(), Error> {
    if token.len() < 8 {
        return Err(Error::InvalidInput(
            "aria2 RPC 密钥长度至少为 8 个字符".to_owned(),
        ));
    }
    tx.execute(
        "UPDATE settings SET aria2_token = ?1 WHERE id = 1",
        params![token],
    )?;
    Ok(())
}

/// 记下是否开启本机分权 MCP Server。
pub fn set_mcp_enabled(tx: &Transaction<'_>, enabled: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET mcp_enabled = ?1 WHERE id = 1",
        params![enabled],
    )?;
    Ok(())
}

/// 记下本机分权 MCP Server 监听端口（1024–65535）。
pub fn set_mcp_port(tx: &Transaction<'_>, port: NonZeroU16) -> Result<(), Error> {
    if port.get() < 1024 {
        return Err(Error::InvalidInput(
            "MCP Server 端口须在 1024 到 65535 之间".to_owned(),
        ));
    }
    tx.execute(
        "UPDATE settings SET mcp_port = ?1 WHERE id = 1",
        params![port.get()],
    )?;
    Ok(())
}

/// 记下 MCP 查询分权开关。
pub fn set_mcp_allow_query(tx: &Transaction<'_>, allow: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET mcp_allow_query = ?1 WHERE id = 1",
        params![allow],
    )?;
    Ok(())
}

/// 记下 MCP 搜索与浏览分权开关。
pub fn set_mcp_allow_search(tx: &Transaction<'_>, allow: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET mcp_allow_search = ?1 WHERE id = 1",
        params![allow],
    )?;
    Ok(())
}

/// 记下 MCP 创建下载任务分权开关。
pub fn set_mcp_allow_create(tx: &Transaction<'_>, allow: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET mcp_allow_create = ?1 WHERE id = 1",
        params![allow],
    )?;
    Ok(())
}

/// 记下 MCP 是否允许下载私有局域网地址（默认关闭）。
pub fn set_mcp_allow_lan(tx: &Transaction<'_>, allow: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET mcp_allow_lan = ?1 WHERE id = 1",
        params![allow],
    )?;
    Ok(())
}

/// 记下 MCP 显式授权访问的私有存储/账号白名单。
pub fn set_mcp_storage_grants(tx: &Transaction<'_>, grants: &[String]) -> Result<(), Error> {
    let normalized =
        crate::settings::normalize_mcp_storage_grants(grants).map_err(Error::InvalidInput)?;
    let encoded =
        serde_json::to_string(&normalized).map_err(|e| Error::InvalidInput(e.to_string()))?;
    tx.execute(
        "UPDATE settings SET mcp_storage_grants = ?1 WHERE id = 1",
        params![encoded],
    )?;
    Ok(())
}

/// 读取本机分权 MCP Server 独立高熵 Bearer 令牌；尚未生成时为 None。
pub fn mcp_token(tx: &Transaction<'_>) -> Result<Option<String>, Error> {
    Ok(
        tx.query_row("SELECT mcp_token FROM settings WHERE id = 1", [], |row| {
            row.get(0)
        })?,
    )
}

/// 记下本机分权 MCP Server 独立高熵 Bearer 令牌（至少 8 字节）。
pub fn set_mcp_token(tx: &Transaction<'_>, token: &str) -> Result<(), Error> {
    if token.len() < 8 {
        return Err(Error::InvalidInput(
            "MCP 令牌长度至少为 8 个字符".to_owned(),
        ));
    }
    tx.execute(
        "UPDATE settings SET mcp_token = ?1 WHERE id = 1",
        params![token],
    )?;
    Ok(())
}

/// 查询 MCP 幂等键是否已对应记录（返回关联任务 ID、归一化 URL 的 SHA-256 摘要，以及任务是否仍在 `task` 表中）。
pub fn mcp_idempotency_lookup(
    tx: &Transaction<'_>,
    key: &str,
) -> Result<Option<(TaskId, String, bool)>, Error> {
    let found: Option<(i64, String, Option<i64>)> = tx
        .query_row(
            "SELECT m.task_id, m.url_sha256, t.id
             FROM mcp_idempotency m
             LEFT JOIN task t ON t.id = m.task_id
             WHERE m.key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(
        found
            .map(|(task_id, url_sha256, present)| (TaskId(task_id), url_sha256, present.is_some())),
    )
}

/// 写入或刷新 MCP 幂等键映射（仅存储归一化 URL 的 64 位小写 SHA-256 摘要，绝不落库明文带参链接）。
pub fn mcp_idempotency_record(
    tx: &Transaction<'_>,
    key: &str,
    url_sha256: &str,
    task_id: TaskId,
    created_at: i64,
) -> Result<(), Error> {
    tx.execute(
        "INSERT OR REPLACE INTO mcp_idempotency (key, url_sha256, task_id, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![key, url_sha256, task_id.0, created_at],
    )?;
    Ok(())
}

/// 更新单文件任务的实际输出路径、标题与自动编号原名（如 POST 下载响应 `Content-Disposition` 确定最终文件名后）。
pub fn update_file_output(
    tx: &Transaction<'_>,
    id: TaskId,
    title: &str,
    path: &Path,
    renamed_from: Option<&str>,
) -> Result<(), Error> {
    let path_str = path
        .to_str()
        .ok_or_else(|| Error::InvalidInput("文件路径包含无效 UTF-8 字符".to_owned()))?;
    tx.execute(
        "UPDATE task SET title = ?2, file_path = ?3, renamed_from = ?4 WHERE id = ?1 AND kind = 'file'",
        params![id.0, title, path_str, renamed_from],
    )?;
    Ok(())
}

/// 记下同时最多开几个内置网页（1 到 3，表上有 CHECK）。
pub fn set_web_pages(tx: &Transaction<'_>, pages: u8) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET web_pages = ?1 WHERE id = 1",
        params![pages],
    )?;
    Ok(())
}

/// 记下没有要选的任务开始前要不要先停下确认。
pub fn set_confirm_before_start(tx: &Transaction<'_>, confirm: bool) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET confirm_before_start = ?1 WHERE id = 1",
        params![confirm],
    )?;
    Ok(())
}

/// 记下画质短边上限（像素，None 为不限）。
pub fn set_max_height(tx: &Transaction<'_>, max_height: Option<NonZeroU32>) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET max_height = ?1 WHERE id = 1",
        params![max_height.map(NonZeroU32::get)],
    )?;
    Ok(())
}

/// 记下网页视频的画质取向。
pub fn set_web_preference(
    tx: &Transaction<'_>,
    preference: crate::web::Preference,
) -> Result<(), Error> {
    let code = match preference {
        crate::web::Preference::Compatible => "compatible",
        crate::web::Preference::Quality => "quality",
    };
    tx.execute(
        "UPDATE settings SET web_preference = ?1 WHERE id = 1",
        [code],
    )?;
    Ok(())
}

/// 记下 BT 经的 SOCKS5 代理（None 为直连）；调用方已校验（见 [`crate::socks::check`]）。
pub fn set_torrent_proxy(tx: &Transaction<'_>, proxy: Option<&Url>) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET torrent_proxy = ?1 WHERE id = 1",
        params![proxy.map(Url::as_str)],
    )?;
    Ok(())
}

/// 记下 BT 监听端口（1024–65535；None 表示清除固定端口，待建会话时随机挑选）。
pub fn set_torrent_port(tx: &Transaction<'_>, port: Option<u16>) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET torrent_port = ?1 WHERE id = 1",
        params![port],
    )?;
    Ok(())
}

/// 记下自定义 DHT 引导节点列表（为空时存 NULL，表示使用内置默认节点）。
pub fn set_dht_bootstrap_nodes(tx: &Transaction<'_>, nodes: &[String]) -> Result<(), Error> {
    let value = if nodes.is_empty() {
        None
    } else {
        Some(serde_json::to_string(nodes).expect("字符串数组序列化不会失败"))
    };
    tx.execute(
        "UPDATE settings SET dht_bootstrap_nodes = ?1 WHERE id = 1",
        params![value],
    )?;
    Ok(())
}

/// 记下浏览器扩展的接管规则。
pub fn set_browser_settings(tx: &Transaction<'_>, browser: &BrowserSettings) -> Result<(), Error> {
    let normalized = browser.normalized()?;
    let encoded = serde_json::to_string(&normalized).expect("浏览器设置序列化不会失败");
    tx.execute(
        "UPDATE settings SET browser_settings = ?1 WHERE id = 1",
        params![encoded],
    )?;
    Ok(())
}

/// 记下要不要自动检查更新（同步维护 `update_mode`：关闭写为 `manual`，开启时仅在原为 `manual` 时升为 `auto-prepare`）。
pub fn set_check_updates(tx: &Transaction<'_>, check: bool) -> Result<(), Error> {
    if check {
        tx.execute(
            "UPDATE settings
             SET check_updates = 1,
                 update_mode = CASE WHEN update_mode = 'manual' THEN 'auto-prepare' ELSE update_mode END
             WHERE id = 1",
            [],
        )?;
    } else {
        tx.execute(
            "UPDATE settings SET check_updates = 0, update_mode = 'manual' WHERE id = 1",
            [],
        )?;
    }
    Ok(())
}

/// 记下应用更新三档策略（同步维护 `check_updates` 列以兼容旧版读取）。
pub fn set_update_mode(tx: &Transaction<'_>, mode: UpdateMode) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET update_mode = ?1, check_updates = ?2 WHERE id = 1",
        params![mode.code(), mode.checks_automatically()],
    )?;
    Ok(())
}

/// 记下做种的设置。
pub fn set_seeding(tx: &Transaction<'_>, seeding: Seeding) -> Result<(), Error> {
    let (seed, ratio, minutes) = match seeding {
        Seeding::Off => (false, None, None),
        Seeding::Until {
            ratio_percent,
            minutes,
        } => (
            true,
            ratio_percent.map(NonZeroU32::get),
            minutes.map(NonZeroU32::get),
        ),
    };
    // 不做种时分享率与时长照旧留着，改回做种时还是原来的
    if seed {
        tx.execute(
            "UPDATE settings SET seed = 1, seed_ratio_percent = ?1, seed_minutes = ?2 WHERE id = 1",
            params![ratio, minutes],
        )?;
    } else {
        tx.execute("UPDATE settings SET seed = 0 WHERE id = 1", [])?;
    }
    Ok(())
}

/// 记下 BT 的上传限速（字节每秒；None 为不限）。
pub fn set_upload_limit(tx: &Transaction<'_>, limit: Option<NonZeroU32>) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET upload_limit = ?1 WHERE id = 1",
        params![limit.map(NonZeroU32::get)],
    )?;
    Ok(())
}

/// 记下 BT 任务做不做种（[`Task::seeding`]）；没有这个 BT 任务时报 [`Error::NotFound`]，任务没完成时由表上的 CHECK
/// 拦下。
pub fn set_seeding_task(tx: &Transaction<'_>, id: TaskId, seeding: bool) -> Result<(), Error> {
    if tx.execute(
        "UPDATE task SET torrent_seeding = ?2 WHERE id = ?1 AND kind = 'torrent'",
        params![id.0, seeding],
    )? == 0
    {
        return Err(Error::NotFound(id));
    }
    Ok(())
}

/// 记下新建任务默认保存到的目录 `folder`（绝对路径，调用方已核对）；不是 UTF-8 时报 [`Error::InvalidInput`]。
pub fn set_folder(tx: &Transaction<'_>, folder: &Path) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET folder = ?1 WHERE id = 1",
        params![utf8(folder)?],
    )?;
    Ok(())
}

/// 记下代理（调用方已核对能用）。
pub fn set_proxy(tx: &Transaction<'_>, proxy: &Proxy) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET proxy = ?1 WHERE id = 1",
        params![proxy_code(proxy)],
    )?;
    Ok(())
}

/// 记下外观主题。
pub fn set_theme(tx: &Transaction<'_>, theme: Theme) -> Result<(), Error> {
    tx.execute(
        "UPDATE settings SET theme = ?1 WHERE id = 1",
        params![theme_code(theme)],
    )?;
    Ok(())
}

/// 主题在存储里的写法：`eclipse`、`blood-moon`。存储格式的一部分，表上有 CHECK。
fn theme_code(theme: Theme) -> &'static str {
    match theme {
        Theme::Eclipse => "eclipse",
        Theme::BloodMoon => "blood-moon",
    }
}

/// 读回 [`theme_code`] 的写法；认不出时报 [`Error::Corrupt`]。
fn parse_theme(code: &str) -> Result<Theme, Error> {
    match code {
        "eclipse" => Ok(Theme::Eclipse),
        "blood-moon" => Ok(Theme::BloodMoon),
        _ => Err(Error::Corrupt("设置里的外观主题".to_owned())),
    }
}

/// 代理在存储里的写法：`system`、`direct`，或 `url:<代理地址>`（明文，可带口令，与请求头一样只有本人可读写）。
/// 存储格式的一部分，表上有 CHECK。
pub(crate) fn proxy_code(proxy: &Proxy) -> String {
    match proxy {
        Proxy::System => "system".to_owned(),
        Proxy::Direct => "direct".to_owned(),
        Proxy::Url(url) => format!("url:{url}"),
    }
}

/// 读回 [`proxy_code`] 的写法；认不出时报 [`Error::Corrupt`]。
pub(crate) fn parse_proxy(code: &str) -> Result<Proxy, Error> {
    match code {
        "system" => Ok(Proxy::System),
        "direct" => Ok(Proxy::Direct),
        _ => code
            .strip_prefix("url:")
            .and_then(|url| Url::parse(url).ok())
            .map(Proxy::Url)
            .ok_or_else(|| Error::Corrupt("设置里的代理".to_owned())),
    }
}

struct OutputColumns {
    kind: &'static str,
    mp4: Option<String>,
    hls: Option<String>,
    container: &'static str,
}

/// 输出在表里的四列：种类、合并文件路径、本地 HLS 目录路径与容器。
fn output_columns(output: &OutputSpec) -> Result<OutputColumns, Error> {
    Ok(match output {
        OutputSpec::Mp4(mp4) => OutputColumns {
            kind: "mp4",
            mp4: Some(utf8(mp4)?),
            hls: None,
            container: "mp4",
        },
        OutputSpec::Matroska(mkv) => OutputColumns {
            kind: "mp4",
            mp4: Some(utf8(mkv)?),
            hls: None,
            container: "matroska",
        },
        OutputSpec::Hls(hls) => OutputColumns {
            kind: "hls",
            mp4: None,
            hls: Some(utf8(hls)?),
            container: "mp4",
        },
        OutputSpec::Both { mp4, hls } => OutputColumns {
            kind: "both",
            mp4: Some(utf8(mp4)?),
            hls: Some(utf8(hls)?),
            container: "mp4",
        },
    })
}

/// 表结构版本在 `user_version` 里的写法。
fn schema_version(version: usize) -> i64 {
    i64::try_from(version).expect("迁移的项数远小于 i64 的上限")
}

/// 网页视频一路的格式在 `web_video`、`web_audio` 列里的写法（JSON）：认出它用的各项（见 [`FormatKey`]）。
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredFormat {
    id: String,
    ext: Option<String>,
    video: StoredTrack,
    audio: StoredTrack,
    height: Option<u32>,
    language: Option<String>,
    /// 确切的字节数
    size: Option<u64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredTrack {
    Absent,
    Unknown,
    Codec(String),
}

impl From<&FormatKey> for StoredFormat {
    fn from(key: &FormatKey) -> StoredFormat {
        let track = |track: &Track| match track {
            Track::Absent => StoredTrack::Absent,
            Track::Unknown => StoredTrack::Unknown,
            Track::Codec(codec) => StoredTrack::Codec(codec.clone()),
        };
        StoredFormat {
            id: key.id.clone(),
            ext: key.ext.clone(),
            video: track(&key.video),
            audio: track(&key.audio),
            height: key.height,
            language: key.language.clone(),
            size: key.size,
        }
    }
}

impl From<StoredFormat> for FormatKey {
    fn from(stored: StoredFormat) -> FormatKey {
        let track = |track: StoredTrack| match track {
            StoredTrack::Absent => Track::Absent,
            StoredTrack::Unknown => Track::Unknown,
            StoredTrack::Codec(codec) => Track::Codec(codec),
        };
        FormatKey {
            id: stored.id,
            ext: stored.ext,
            video: track(stored.video),
            audio: track(stored.audio),
            height: stored.height,
            language: stored.language,
            size: stored.size,
        }
    }
}

fn to_json(value: &(impl serde::Serialize + ?Sized)) -> String {
    serde_json::to_string(value).expect("只含字符串、整数、数组与枚举，序列化不会失败")
}

fn io(action: crate::IoAction, path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.to_path_buf();
    move |cause| Error::Io {
        action,
        path,
        cause,
    }
}

/// 存储文件只有本人可读写（Unix 设 `0600`，Windows 在支持持久 ACL 的卷上设为仅当前用户、SYSTEM 与管理员可访问的受保护 DACL，防止便携 `data/` 目录继承盘符 `BUILTIN\Users` 权限泄露给插件沙盒或同机其他用户）。
fn restrict_to_owner(path: &Path) -> Result<(), Error> {
    solen_plugin::restrict_path_to_current_user(path)
        .map_err(io(crate::IoAction::SetPermissions, path))
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::hls::Preference;

    use super::*;

    #[test]
    fn proxies_read_back_as_written() {
        for proxy in [
            Proxy::System,
            Proxy::Direct,
            Proxy::Url(Url::parse("socks5h://user:pass@127.0.0.1:1080").unwrap()),
        ] {
            assert!(parse_proxy(&proxy_code(&proxy)).unwrap() == proxy);
        }
        assert!(matches!(parse_proxy("pac:x"), Err(Error::Corrupt(_))));
    }

    /// 测试用的绝对路径 `/m/<name>`；Windows 上没有盘符的不算绝对路径，为 `C:\m\<name>`。只用作存储里的值，不访问
    /// 文件系统。
    fn m(name: &str) -> PathBuf {
        let root = if cfg!(windows) { r"C:\m" } else { "/m" };
        Path::new(root).join(name)
    }

    /// [`m`] 在表里的写法。
    fn text(name: &str) -> String {
        utf8(&m(name)).unwrap()
    }

    /// 建一个没定下的任务并定下为 `spec`；定不下时什么也不留。
    fn insert(
        tx: &Transaction<'_>,
        spec: &TaskSpec,
        work_dir: Option<&Path>,
        resume: Option<&[u8]>,
        created_at: i64,
    ) -> Result<TaskId, Error> {
        let pending = NewPending {
            title: &spec.title,
            url: &spec.url,
            headers: &spec.headers,
            folder: &m(""),
            auto_categorize: false,
            source_page: spec.source_page.as_ref(),
            source_browser: spec.source_browser,
            torrent: None,
            plugin_account: None,
        };
        let id = insert_pending(tx, &pending, created_at)?;
        let settled = settle(tx, id, spec, work_dir, resume);
        if settled.is_err() {
            tx.execute("DELETE FROM task WHERE id = ?1", [id.0])?;
        }
        settled.map(|()| id)
    }

    fn spec(output: OutputSpec) -> TaskSpec {
        TaskSpec {
            title: "主题演讲".into(),
            url: "https://media.example.com/keynote/master.m3u8?token=1"
                .parse()
                .unwrap(),
            headers: vec![("Referer".into(), "https://example.com/".into())],
            source_page: None,
            source_browser: None,
            kind: Kind::Hls(HlsSpec {
                preference: StoredPreference::try_from(&Preference::default()).unwrap(),
                output,
                subtitles: crate::SubtitleDelivery::default(),
                live: true,
                audio_only: false,
                clip: None,
                live_options: crate::LiveRecordOptions::default(),
            }),
        }
    }

    fn file_spec(path: PathBuf) -> TaskSpec {
        TaskSpec {
            title: "数据.zip".into(),
            url: "https://files.example.com/d/1".parse().unwrap(),
            headers: Vec::new(),
            source_page: None,
            source_browser: None,
            kind: Kind::File(FileSpec {
                path,
                expected: Expected {
                    length: Some(1 << 40),
                    accepts_ranges: true,
                    etag: Some("\"v1\"".into()),
                    etag_origin: None,
                    last_modified: None,
                    content_type: Some("application/zip".into()),
                },
                chunk_size: std::num::NonZeroU64::new(10 << 20),
            }),
        }
    }

    /// 文件任务读回写入的内容；它的输出与任务目录同样算占用。
    #[test]
    fn file_tasks_round_trip() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let mut spec = file_spec(m("数据.zip"));
        if let Kind::File(ref mut f) = spec.kind {
            f.expected.etag_origin = Some("https://cdn.example.com".into());
        }
        let id = insert(&tx, &spec, Some(&m("数据.hsdl")), None, 1).unwrap();
        let task = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            (task.spec, task.total, task.write_only),
            (spec, None, false)
        );
        let taken = taken_paths(&tx).unwrap();
        for name in ["数据.zip", "数据.hsdl"] {
            assert!(taken.contains(&naming::path_key(&text(name))), "{name}");
        }
        assert!(matches!(
            insert(&tx, &file_spec(m("数据.ZIP")), Some(&m("x.hsdl")), None, 2),
            Err(Error::PathTaken(_))
        ));
        // 只属于 HLS 的不记到文件任务上
        assert!(matches!(set_total(&tx, id, 3), Err(Error::NotFound(_))));
        assert!(set_write_only(&tx, id, true).is_err());
        let output = OutputSpec::Mp4(m("y.mp4"));
        assert!(matches!(
            set_output(&tx, id, &output),
            Err(Error::NotFound(_))
        ));
    }

    /// 种类与各列对不上的行由表拦下；对得上的两行能插入（说明拦下的正是多出或缺少的那一列）。
    #[test]
    fn kinds_and_columns_must_agree() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        // 种类、选轨偏好、输出种类、是否录直播、文件路径、是否支持范围请求
        let hls = "'hls', '{}', 'mp4', 0, NULL, NULL";
        let file = "'file', NULL, NULL, NULL, '/m/a', 1";
        let insert = |kind_columns: &str, extra_columns: &str, extra_values: &str| {
            tx.execute(
                &format!(
                    "INSERT INTO task (kind, preference, output_kind, live, file_path, file_accepts_ranges, title,
                                       url, headers, status, created_at{extra_columns})
                     VALUES ({kind_columns}, 'x', 'https://a/b', '[]', 'paused', 1{extra_values})"
                ),
                [],
            )
        };
        insert(hls, "", "").unwrap();
        insert(file, "", "").unwrap();
        for (kind_columns, extra_columns, extra_values) in [
            // HLS 缺选轨偏好；文件缺路径、缺是否支持范围请求
            ("'hls', NULL, 'mp4', 0, NULL, NULL", "", ""),
            ("'file', NULL, NULL, NULL, NULL, 1", "", ""),
            ("'file', NULL, NULL, NULL, '/m/a', NULL", "", ""),
            // 文件带了 HLS 的列
            ("'file', NULL, NULL, 0, '/m/a', 1", "", ""),
            (file, ", total", ", 3"),
            // HLS 带了文件的列
            ("'hls', '{}', 'mp4', 0, '/m/a', NULL", "", ""),
            ("'hls', '{}', 'mp4', 0, NULL, 0", "", ""),
            (hls, ", chunk_size", ", 1"),
            (hls, ", file_etag", ", 'e'"),
        ] {
            assert!(
                insert(kind_columns, extra_columns, extra_values).is_err(),
                "{kind_columns}{extra_columns}"
            );
        }
    }

    /// 第 3 版的存储升上来时编号计数照旧：删掉的最大编号不再分配。
    #[test]
    fn rebuilding_for_kinds_keeps_the_id_counter() {
        let dir = scratch("v3-counter");
        let path = dir.join("tasks.sqlite");
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..3] {
                migration(&tx).unwrap();
            }
            for title in ["甲", "乙"] {
                tx.execute(
                    "INSERT INTO task (title, url, preference, headers, output_kind, mp4_path, live, status, created_at)
                     VALUES (?1, 'https://a/b.m3u8', '{}', '[]', 'mp4', ?2, 0, 'paused', 1)",
                    params![title, text(&format!("{title}.mp4"))],
                )
                .unwrap();
            }
            tx.execute("DELETE FROM task WHERE title = '乙'", [])
                .unwrap();
            tx.pragma_update(None, "user_version", 3).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let next = add(&tx, OutputSpec::Mp4(m("丙.mp4")), 2).unwrap();
        assert_eq!(next.0, 3);
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 第 6 版的 HLS 与文件任务升到第 7 版后原样读回，编号计数照旧。
    #[test]
    fn rebuilding_for_torrents_keeps_rows_and_the_id_counter() {
        let dir = scratch("v6-rows");
        let path = dir.join("tasks.sqlite");
        let (hls, file) = (spec(OutputSpec::Mp4(m("甲.mp4"))), file_spec(m("数据.zip")));
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..6] {
                migration(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, preference, output_kind, mp4_path, live, work_dir,
                                   status, failure, error, created_at, total)
                 VALUES ('hls', ?1, ?2, ?3, ?4, 'mp4', ?5, 1, ?6, 'failed', 'status:403', 'HTTP 403', 7, 12)",
                params![
                    hls.title,
                    hls.url.as_str(),
                    to_json(&hls.headers),
                    to_json(&hls.hls().unwrap().preference),
                    text("甲.mp4"),
                    text("甲.hsdl"),
                ],
            )
            .unwrap();
            let expected = &file.file().unwrap().expected;
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, file_path, file_length, file_accepts_ranges, file_etag,
                                   file_content_type, chunk_size, work_dir, status, created_at, bytes)
                 VALUES ('file', ?1, ?2, '[]', ?3, ?4, 1, ?5, ?6, ?7, ?8, 'done', 8, 5)",
                params![
                    file.title,
                    file.url.as_str(),
                    text("数据.zip"),
                    i64::try_from(expected.length.unwrap()).unwrap(),
                    expected.etag,
                    expected.content_type,
                    10 << 20,
                    text("数据.zip.hsdl"),
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, file_path, file_accepts_ranges, status, created_at)
                 VALUES ('file', 'x', 'https://a/x', '[]', ?1, 0, 'paused', 9)",
                params![text("x")],
            )
            .unwrap();
            tx.execute("DELETE FROM task WHERE title = 'x'", [])
                .unwrap();
            tx.pragma_update(None, "user_version", 6).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!((&tasks[0].spec, tasks[0].total), (&hls, Some(12)));
        assert_eq!(
            tasks[0].status,
            Status::Failed(Failure {
                kind: FailureKind::Status(403),
                message: "HTTP 403".into(),
                detail: None,
            })
        );
        assert_eq!(
            (&tasks[1].spec, tasks[1].result.as_ref().map(|r| r.bytes)),
            (&file, Some(5))
        );
        assert_eq!(
            tasks[1].work_dir.as_deref(),
            Some(m("数据.zip.hsdl").as_path())
        );
        let next = add(&tx, OutputSpec::Mp4(m("乙.mp4")), 10).unwrap();
        assert_eq!(next.0, 4);
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 第 7 版的 BT 任务升到第 8 版后原样读回，续传数据照旧，不做种；设置补上默认的做种。
    #[test]
    fn rebuilding_for_seeding_keeps_torrent_rows() {
        let dir = scratch("v7-rows");
        let path = dir.join("tasks.sqlite");
        let hash = "0123456789abcdef0123456789abcdef01234567";
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..7] {
                migration(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, torrent_info_hash, torrent_root, torrent_resume,
                                   torrent_trusted, status, created_at, bytes)
                 VALUES ('torrent', '专辑', 'magnet:?xt=urn:btih:x', '[]', ?1, ?2, x'0102', 0, 'done', 3, 9)",
                params![hash, text("专辑")],
            )
            .unwrap();
            tx.pragma_update(None, "user_version", 7).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let task = &list(&tx).unwrap()[0];
        assert_eq!(
            (&task.spec.title, task.status.clone(), task.seeding),
            (&"专辑".to_owned(), Status::Done, false)
        );
        assert_eq!(
            task.spec.torrent().unwrap(),
            &TorrentSpec {
                info_hash: hash.into(),
                root: m("专辑"),
                sequential: false,
                prioritize_first_last: false,
            }
        );
        assert_eq!(
            torrent_resume(&tx, task.id).unwrap(),
            Resume {
                data: vec![1, 2],
                trusted: false
            }
        );
        assert_eq!(settings(&tx).unwrap().seeding, Seeding::default());
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 新建任务，任务目录取核心的默认位置。
    fn add(tx: &Transaction<'_>, output: OutputSpec, created_at: i64) -> Result<TaskId, Error> {
        let work_dir = output.options().resolved_work_dir().unwrap();
        insert(tx, &spec(output), Some(&work_dir), None, created_at)
    }

    #[test]
    fn tasks_round_trip_and_change_status() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let a = add(&tx, OutputSpec::Mp4(m("a.mp4")), 100).unwrap();
        let both = OutputSpec::Both {
            mp4: m("b.mp4"),
            hls: m("b"),
        };
        let b = add(&tx, both, 200).unwrap();
        let forbidden = Failure {
            kind: FailureKind::Status(403),
            message: "HTTP 状态 403".into(),
            detail: None,
        };
        set_status(&tx, a, &Status::Failed(forbidden.clone())).unwrap();
        set_status(&tx, b, &Status::Done).unwrap();
        tx.commit().unwrap();

        let tx = store.transaction().unwrap();
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].spec, spec(OutputSpec::Mp4(m("a.mp4"))));
        assert_eq!(tasks[0].work_dir.as_deref(), Some(m("a.hsdl").as_path()));
        assert_eq!(tasks[0].status, Status::Failed(forbidden));
        assert_eq!(tasks[1].status, Status::Done);
        assert_eq!(get(&tx, b).unwrap().unwrap().created_at, 200);
        delete(&tx, a).unwrap();
        assert!(matches!(delete(&tx, a), Err(Error::NotFound(_))));
        assert!(matches!(
            set_status(&tx, a, &Status::Done),
            Err(Error::NotFound(_))
        ));
        assert_eq!(get(&tx, a).unwrap(), None);
    }

    /// 每一种失败都写得进存储、读得回来（存储里的 CHECK 列着全部写法）。
    #[test]
    fn every_failure_kind_is_stored() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let id = add(&tx, OutputSpec::Mp4(m("a.mp4")), 1).unwrap();
        for kind in crate::failure::every() {
            let failed = Status::Failed(Failure {
                kind,
                message: "x".into(),
                detail: None,
            });
            set_status(&tx, id, &failed).unwrap();
            assert_eq!(get(&tx, id).unwrap().unwrap().status, failed);
        }
    }

    #[test]
    fn interrupted_tasks_become_paused() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let running = add(&tx, OutputSpec::Hls(m("c")), 1).unwrap();
        let done = add(&tx, OutputSpec::Hls(m("d")), 2).unwrap();
        set_status(&tx, done, &Status::Done).unwrap();
        assert_eq!(pause_interrupted(&tx).unwrap(), 1);
        assert_eq!(get(&tx, running).unwrap().unwrap().status, Status::Paused);
        assert_eq!(get(&tx, done).unwrap().unwrap().status, Status::Done);
    }

    fn torrent_spec(info_hash: &str, root: PathBuf) -> TaskSpec {
        TaskSpec {
            title: "专辑".into(),
            url: format!("magnet:?xt=urn:btih:{info_hash}").parse().unwrap(),
            headers: Vec::new(),
            source_page: None,
            source_browser: None,
            kind: Kind::Torrent(TorrentSpec {
                info_hash: info_hash.into(),
                root,
                sequential: false,
                prioritize_first_last: false,
            }),
        }
    }

    /// BT 任务读回写入的内容，续传数据另读另写；内容的根算占用，同一个种子不能有两个任务；异常退出时还在运行的，续传
    /// 数据改为不可信。
    #[test]
    fn torrent_tasks_round_trip() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let spec = torrent_spec(hash, m("专辑"));
        let id = insert(&tx, &spec, None, Some(b"resume"), 1).unwrap();
        let task = get(&tx, id).unwrap().unwrap();
        assert_eq!((task.spec, task.work_dir), (spec, None));
        assert_eq!(
            torrent_resume(&tx, id).unwrap(),
            Resume {
                data: b"resume".to_vec(),
                trusted: true
            }
        );
        assert!(
            taken_paths(&tx)
                .unwrap()
                .contains(&naming::path_key(&text("专辑")))
        );
        assert!(matches!(
            insert(&tx, &torrent_spec(hash, m("别处")), None, Some(b"r"), 2),
            Err(Error::TorrentTaken(at)) if at == id
        ));
        let other = "1123456789abcdef0123456789abcdef01234567";
        assert!(matches!(
            insert(&tx, &torrent_spec(other, m("专辑")), None, Some(b"r"), 2),
            Err(Error::PathTaken(_))
        ));
        let paused = Resume {
            data: b"paused".to_vec(),
            trusted: true,
        };
        set_torrent_resume(&tx, id, &paused).unwrap();
        assert_eq!(torrent_resume(&tx, id).unwrap(), paused);
        assert_eq!(pause_interrupted(&tx).unwrap(), 1);
        assert_eq!(get(&tx, id).unwrap().unwrap().status, Status::Paused);
        assert!(!torrent_resume(&tx, id).unwrap().trusted);
        // 别的任务没有续传数据
        let hls = add(&tx, OutputSpec::Mp4(m("a.mp4")), 3).unwrap();
        assert!(matches!(torrent_resume(&tx, hls), Err(Error::NotFound(_))));
        assert!(matches!(
            set_torrent_resume(&tx, hls, &paused),
            Err(Error::NotFound(_))
        ));
    }

    /// BT 的四列必有且只用于它；它没有任务目录与请求头；编号是 40 个小写十六进制数字。
    #[test]
    fn torrent_columns_must_agree() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let hash = "'0123456789abcdef0123456789abcdef01234567'";
        let insert = |kind: &str, columns: &str, values: &str| {
            tx.execute(
                &format!(
                    "INSERT INTO task (kind, title, url, headers, status, created_at{columns})
                     VALUES ('{kind}', 'x', 'magnet:?', '[]', 'paused', 1{values})"
                ),
                [],
            )
        };
        let all =
            ", torrent_info_hash, torrent_root, torrent_resume, torrent_trusted, torrent_seeding";
        insert("torrent", all, &format!(", {hash}, '/m/a', x'00', 1, 0")).unwrap();
        tx.execute("DELETE FROM task", []).unwrap();
        for (kind, columns, values) in [
            ("torrent", all, ", '0123', '/m/a', x'00', 1, 0".to_owned()),
            // 没完成的不做种（插入的状态为暂停）
            ("torrent", all, format!(", {hash}, '/m/a', x'00', 1, 1")),
            (
                "torrent",
                all,
                ", '0123456789ABCDEF0123456789ABCDEF01234567', '/m/a', x'00', 1, 0".to_owned(),
            ),
            (
                "torrent",
                ", torrent_info_hash, torrent_root, torrent_trusted, torrent_seeding",
                format!(", {hash}, '/m/a', 1, 0"),
            ),
            (
                "torrent",
                &format!("{all}, work_dir"),
                format!(", {hash}, '/m/a', x'00', 1, 0, '/m/a.hsdl'"),
            ),
            (
                "hls",
                ", preference, output_kind, live, torrent_root",
                ", '{}', 'mp4', 0, '/m/a'".to_owned(),
            ),
        ] {
            assert!(insert(kind, columns, &values).is_err(), "{kind}{columns}");
        }
    }

    fn cloud_spec(job: Option<&str>, root: Option<PathBuf>) -> TaskSpec {
        TaskSpec {
            title: "Show".into(),
            url: "magnet:?xt=urn:btih:x".parse().unwrap(),
            headers: Vec::new(),
            source_page: None,
            source_browser: None,
            kind: Kind::Cloud(CloudSpec {
                provider: CloudProvider::PikPak,
                plugin: None,
                user: "user-1".into(),
                job: job.map(str::to_owned),
                before: None,
                folder: m(""),
                root,
            }),
        }
    }

    fn cloud_file(id: &str, path: &str) -> CloudFile {
        CloudFile {
            id: id.into(),
            path: path.into(),
            size: 7,
            checksum_algo: Some(crate::checksum::ChecksumAlgorithm::Gcid),
            gcid: "6805ed701e6ea96597858628f8999a955d441d9d".into(),
            fetched: false,
            done: false,
            skipped: false,
        }
    }

    /// 云离线任务新建时还没提交、没有根与任务目录；提交了记下编号（只记一次），列出文件时根与任务目录一起定下（标题
    /// 换成根名）、占用路径；各文件先记取回再记下完，记为没取回时一并没下完，跳过与取回互斥；删任务连同文件。
    #[test]
    fn cloud_tasks_round_trip() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let id = insert(&tx, &cloud_spec(None, None), None, None, 1).unwrap();
        let task = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            (task.spec.clone(), task.work_dir),
            (cloud_spec(None, None), None)
        );
        assert!(cloud_files(&tx, id).unwrap().is_empty());
        let files = [cloud_file("VA", "a.bin"), cloud_file("VB", "Sub/b.bin")];
        // 没提交就定不了根
        assert!(set_cloud_root(&tx, id, &m("节目"), &m("节目.hsdl"), &files).is_err());
        // 提交中的标记读得回；拿到编号即清掉
        set_cloud_before(&tx, id, &["VOld".to_owned()]).unwrap();
        let before = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            before.spec.cloud().unwrap().before.as_deref(),
            Some(&["VOld".to_owned()][..])
        );
        set_cloud_job(&tx, id, "VGone").unwrap();
        assert_eq!(
            get(&tx, id).unwrap().unwrap().spec.cloud().unwrap().before,
            None
        );
        assert!(matches!(
            set_cloud_before(&tx, id, &[]),
            Err(Error::NotFound(_))
        ));
        // 网盘上的不在了：清掉编号，重新提交
        clear_cloud_job(&tx, id).unwrap();
        set_cloud_job(&tx, id, "VTask1").unwrap();
        assert!(matches!(
            set_cloud_job(&tx, id, "VTask2"),
            Err(Error::NotFound(_))
        ));
        // 没有文件、路径被占都不收
        assert!(matches!(
            set_cloud_root(&tx, id, &m("节目"), &m("节目.hsdl"), &[]),
            Err(Error::InvalidInput(_))
        ));
        let other = add(&tx, OutputSpec::Mp4(m("节目")), 2).unwrap();
        assert!(matches!(
            set_cloud_root(&tx, id, &m("节目"), &m("节目.hsdl"), &files),
            Err(Error::PathTaken(_))
        ));
        delete(&tx, other).unwrap();
        set_cloud_root(&tx, id, &m("节目"), &m("节目.hsdl"), &files).unwrap();
        let task = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            task.spec,
            TaskSpec {
                title: "节目".into(),
                ..cloud_spec(Some("VTask1"), Some(m("节目")))
            }
        );
        assert_eq!(task.work_dir, Some(m("节目.hsdl")));
        assert!(
            taken_paths(&tx)
                .unwrap()
                .contains(&naming::path_key(&text("节目")))
        );
        // 只能定一次；定了根之后不再清编号
        assert!(matches!(
            set_cloud_root(&tx, id, &m("别处"), &m("别处.hsdl"), &files),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(clear_cloud_job(&tx, id), Err(Error::NotFound(_))));
        // 没取回的不能记为下完
        assert!(set_cloud_file_done(&tx, id, 1, true).is_err());
        set_cloud_file_fetched(&tx, id, 1, true).unwrap();
        set_cloud_file_done(&tx, id, 1, true).unwrap();
        let stored = cloud_files(&tx, id).unwrap();
        assert_eq!(stored[0], files[0]);
        assert_eq!(
            stored[1],
            CloudFile {
                fetched: true,
                done: true,
                ..files[1].clone()
            }
        );
        set_cloud_file_fetched(&tx, id, 1, false).unwrap();
        assert_eq!(cloud_files(&tx, id).unwrap()[1], files[1]);
        // 记了取回、输出却不在的也能跳过，一并记为没取回；跳过了的不能再记为取回
        set_cloud_file_fetched(&tx, id, 1, true).unwrap();
        set_cloud_file_skipped(&tx, id, 1).unwrap();
        assert!(set_cloud_file_fetched(&tx, id, 1, true).is_err());
        assert_eq!(
            cloud_files(&tx, id).unwrap()[1],
            CloudFile {
                skipped: true,
                ..files[1].clone()
            }
        );
        assert!(matches!(
            set_cloud_file_fetched(&tx, id, 2, true),
            Err(Error::NotFound(_))
        ));
        delete(&tx, id).unwrap();
        let left: i64 = tx
            .query_row("SELECT count(*) FROM cloud_file", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn cloud_files_must_be_distinct_and_hashed() {
        let mut store = Store::in_memory().unwrap();
        let id = {
            let tx = store.transaction().unwrap();
            let id = insert(&tx, &cloud_spec(Some("VTask1"), None), None, None, 1).unwrap();
            tx.commit().unwrap();
            id
        };
        let upper = CloudFile {
            gcid: "6805ED701E6EA96597858628F8999A955D441D9D".into(),
            ..cloud_file("VB", "b.bin")
        };
        for files in [
            [cloud_file("VA", "a.bin"), cloud_file("VB", "a.bin")],
            [cloud_file("VA", "a.bin"), upper],
        ] {
            // 出错时调用方不提交，事务回滚（同服务里的写法）
            let tx = store.transaction().unwrap();
            assert!(matches!(
                set_cloud_root(&tx, id, &m("节目"), &m("节目.hsdl"), &files),
                Err(Error::InvalidInput(_))
            ));
        }
    }

    /// 存储里的文件路径被改坏（越出内容的根、空段）时读不回来。
    #[test]
    fn cloud_file_paths_that_escape_the_root_are_refused() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let id = insert(&tx, &cloud_spec(Some("VTask1"), None), None, None, 1).unwrap();
        set_cloud_root(
            &tx,
            id,
            &m("节目"),
            &m("节目.hsdl"),
            &[cloud_file("VA", "a/b")],
        )
        .unwrap();
        for bad in ["../x", "a//b", "/x", "a/..", ".", "a\\b", "C:x", "a/C:x"] {
            tx.execute("UPDATE cloud_file SET path = ?1", [bad])
                .unwrap();
            assert!(
                matches!(cloud_files(&tx, id), Err(Error::Corrupt(_))),
                "{bad}"
            );
        }
    }

    /// 云离线的网盘、账号与保存目录必有且只用于它；离线任务编号可空，有根时必有；根与任务目录一起有；没有请求头。
    #[test]
    fn cloud_columns_must_agree() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let insert = |kind: &str, columns: &str, values: &str| {
            tx.execute(
                &format!(
                    "INSERT INTO task (kind, title, url, headers, status, created_at{columns})
                     VALUES ('{kind}', 'x', 'magnet:?', '[]', 'paused', 1{values})"
                ),
                [],
            )
        };
        let all = ", cloud_provider, cloud_user, cloud_folder";
        insert("cloud", all, ", 'pikpak', 'u', '/m'").unwrap();
        insert(
            "cloud",
            &format!("{all}, cloud_job, cloud_root, work_dir"),
            ", 'pikpak', 'u', '/m', 'VTask2', '/m/a', '/m/a.hsdl'",
        )
        .unwrap();
        tx.execute("DELETE FROM task", []).unwrap();
        for (kind, columns, values) in [
            (
                "cloud",
                ", cloud_provider, cloud_folder",
                ", 'pikpak', '/m'".to_owned(),
            ),
            ("cloud", all, ", 'baidu', 'u', '/m'".to_owned()),
            ("cloud", all, ", 'pikpak', '', '/m'".to_owned()),
            (
                "cloud",
                &format!("{all}, cloud_job"),
                ", 'pikpak', 'u', '/m', ''".to_owned(),
            ),
            // 有根却没提交
            (
                "cloud",
                &format!("{all}, cloud_root, work_dir"),
                ", 'pikpak', 'u', '/m', '/m/a', '/m/a.hsdl'".to_owned(),
            ),
            (
                "cloud",
                &format!("{all}, cloud_job, cloud_root"),
                ", 'pikpak', 'u', '/m', 'V', '/m/a'".to_owned(),
            ),
            (
                "cloud",
                &format!("{all}, work_dir"),
                ", 'pikpak', 'u', '/m', '/m/a.hsdl'".to_owned(),
            ),
            (
                "hls",
                ", preference, output_kind, live, cloud_user",
                ", '{}', 'mp4', 0, 'u'".to_owned(),
            ),
        ] {
            assert!(
                insert(kind, columns, &values).is_err(),
                "{kind}{columns}{values}"
            );
        }
        let headers = tx.execute(
            "INSERT INTO task (kind, title, url, headers, status, created_at, cloud_provider, cloud_user, cloud_folder)
             VALUES ('cloud', 'x', 'magnet:?', '[[\"a\",\"b\"]]', 'paused', 1, 'pikpak', 'u', '/m')",
            [],
        );
        assert!(headers.is_err());
    }

    fn web_spec(video: Option<&str>, audio: Option<&str>) -> TaskSpec {
        TaskSpec {
            title: "节目.mp4".into(),
            url: "https://www.youtube.com/watch?v=x".parse().unwrap(),
            headers: vec![("Cookie".into(), "SID=a".into())],
            source_page: None,
            source_browser: None,
            kind: Kind::Web(WebSpec {
                extractor: "Youtube".into(),
                video_id: "x".into(),
                video: video.map(|id| FormatKey {
                    id: id.to_owned(),
                    ext: Some("mp4".into()),
                    video: Track::Codec("avc1.640028".into()),
                    audio: Track::Absent,
                    height: Some(1080),
                    language: None,
                    size: Some(123),
                }),
                audio: audio.map(|id| FormatKey {
                    id: id.to_owned(),
                    ext: Some("m4a".into()),
                    video: Track::Absent,
                    audio: Track::Codec("mp4a.40.2".into()),
                    height: None,
                    language: Some("ja".into()),
                    size: None,
                }),
                container: Container::Mp4,
                path: m("节目.mp4"),
                plugin: "yt-dlp".into(),
                subtitles: Vec::new(),
                subtitle_delivery: crate::SubtitleDelivery::Embed,
            }),
        }
    }

    #[test]
    fn upgrading_resumes_only_web_tasks_switched_away_from_failed_mp4() {
        let path = scratch("v13-web").join("tasks.sqlite");
        let mut conn = Connection::open(&path).unwrap();
        let tx = conn.transaction().unwrap();
        for migration in &MIGRATIONS[..13] {
            migration(&tx).unwrap();
        }
        let spec = web_spec(Some("137"), None);
        let format = to_json(&StoredFormat::from(
            spec.web().unwrap().video.as_ref().unwrap(),
        ));
        for (container, output, work) in [
            ("matroska", "改.mkv", "改.mp4.hsdl"),
            ("mp4", "原.mp4", "原.mp4.hsdl"),
        ] {
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, web_extractor, web_video_id, web_video, web_container,
                 web_path, web_plugin, work_dir, status, error, failure, created_at)
                 VALUES ('web', '节目.mp4', 'https://example.test/', '[]', 'example', 'x', ?1, ?2, ?3,
                         'example', ?4, 'failed', 'codec', 'mp4-unsupported', 1)",
                 params![format, container, text(output), text(work)],
            ).unwrap();
        }
        tx.pragma_update(None, "user_version", 13).unwrap();
        tx.commit().unwrap();
        drop(conn);
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let switched = get(&tx, TaskId(1)).unwrap().unwrap();
        assert_eq!(switched.status, Status::Paused);
        assert_eq!(switched.spec.title, "改.mkv");
        assert_eq!(switched.work_dir, Some(m("改.mp4.hsdl")));
        assert!(matches!(
            get(&tx, TaskId(2)).unwrap().unwrap().status,
            Status::Failed(Failure {
                kind: FailureKind::Mp4Unsupported,
                ..
            })
        ));
    }

    /// 网页视频任务写进去读得回；视频与音频都没选、没有任务目录的写不进；输出占着路径。
    #[test]
    fn web_tasks_round_trip() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let id = insert(
            &tx,
            &web_spec(Some("137"), Some("140")),
            Some(&m("节目.mp4.hsdl")),
            None,
            1,
        )
        .unwrap();
        let task = get(&tx, id).unwrap().unwrap();
        assert_eq!(task.spec, web_spec(Some("137"), Some("140")));
        assert_eq!(task.work_dir, Some(m("节目.mp4.hsdl")));
        assert!(
            taken_paths(&tx)
                .unwrap()
                .contains(&naming::path_key(&text("节目.mp4")))
        );
        assert!(matches!(
            insert(&tx, &web_spec(None, None), Some(&m("别的.hsdl")), None, 2),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            insert(&tx, &web_spec(Some("18"), None), None, None, 2),
            Err(Error::InvalidInput(_))
        ));
        // 每种网页视频的失败都写得进、读得回
        for kind in [
            FailureKind::WebLogin,
            FailureKind::WebGeo,
            FailureKind::WebExtract,
            FailureKind::WebGone,
            FailureKind::WebChanged,
            FailureKind::WebDenied,
            FailureKind::WebBlocked,
            FailureKind::WebCookies(None),
            FailureKind::WebCookies(Some(solen_plugin::CookieReason::Locked)),
            FailureKind::WebCookiesDenied,
            FailureKind::Plugin,
        ] {
            let failure = Failure {
                kind,
                message: "m".into(),
                detail: None,
            };
            set_status(&tx, id, &Status::Failed(failure.clone())).unwrap();
            assert_eq!(
                get(&tx, id).unwrap().unwrap().status,
                Status::Failed(failure)
            );
        }
    }

    /// 第 11 版的存储（含云离线任务与文件、网盘账号）升到第 12 版：行原样搬过来，编号接着数。
    #[test]
    fn rebuilding_for_web_keeps_rows_and_the_id_counter() {
        let dir = scratch("v11-rows");
        let path = dir.join("tasks.sqlite");
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..11] {
                migration(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, cloud_provider, cloud_user, cloud_job, cloud_folder,
                                   status, created_at)
                 VALUES ('cloud', '节目', 'magnet:?xt=urn:btih:x', '[]', 'pikpak', 'u', 'VTask', ?1, 'paused', 3)",
                params![text("")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, cloud_provider, cloud_user, cloud_folder, status,
                                   created_at)
                 VALUES ('cloud', '删了', 'magnet:?xt=urn:btih:y', '[]', 'pikpak', 'u', ?1, 'paused', 4)",
                params![text("")],
            )
            .unwrap();
            tx.execute("DELETE FROM task WHERE title = '删了'", [])
                .unwrap();
            tx.pragma_update(None, "user_version", 11).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].spec.cloud().unwrap().job.as_deref(), Some("VTask"));
        let id = insert(
            &tx,
            &web_spec(Some("18"), None),
            Some(&m("节目.mp4.hsdl")),
            None,
            5,
        )
        .unwrap();
        assert_eq!(id, TaskId(3));
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rebuilding_for_cloud_keeps_rows_and_the_id_counter() {
        let dir = scratch("v10-rows");
        let path = dir.join("tasks.sqlite");
        let hash = "0123456789abcdef0123456789abcdef01234567";
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..10] {
                migration(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, torrent_info_hash, torrent_root, torrent_resume,
                                   torrent_trusted, torrent_seeding, status, created_at, bytes)
                 VALUES ('torrent', '专辑', 'magnet:?xt=urn:btih:x', '[]', ?1, ?2, x'0102', 1, 1, 'done', 3, 9)",
                params![hash, text("专辑")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, torrent_info_hash, torrent_root, torrent_resume,
                                   torrent_trusted, torrent_seeding, status, created_at)
                 VALUES ('torrent', '删了', 'magnet:?xt=urn:btih:y', '[]', ?1, ?2, x'00', 1, 0, 'paused', 4)",
                params!["1123456789abcdef0123456789abcdef01234567", text("删了")],
            )
            .unwrap();
            tx.execute("DELETE FROM task WHERE title = '删了'", [])
                .unwrap();
            tx.pragma_update(None, "user_version", 10).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            (
                &tasks[0].spec.title,
                tasks[0].status.clone(),
                tasks[0].seeding
            ),
            (&"专辑".to_owned(), Status::Done, true)
        );
        assert_eq!(pikpak_account(&tx).unwrap(), None);
        // 删掉的任务的编号不再用
        let id = insert(&tx, &cloud_spec(None, None), None, None, 5).unwrap();
        assert_eq!(id, TaskId(3));
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_pikpak_account_round_trips() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        assert_eq!(pikpak_account(&tx).unwrap(), None);
        let account = Account {
            user_id: "user-1".into(),
            device_id: "0123456789abcdef0123456789abcdef".into(),
            refresh_token: "r1".into(),
            access_token: "a1".into(),
            access_expires_at: 1_794_819_746,
        };
        set_pikpak_account(&tx, Some(&account)).unwrap();
        let renewed = Account {
            refresh_token: "r2".into(),
            access_token: "a2".into(),
            ..account
        };
        set_pikpak_account(&tx, Some(&renewed)).unwrap();
        assert_eq!(pikpak_account(&tx).unwrap(), Some(renewed));
        set_pikpak_account(&tx, None).unwrap();
        assert_eq!(pikpak_account(&tx).unwrap(), None);
    }

    /// 删掉编号最大的任务后，新任务也不拿它的编号。
    #[test]
    fn ids_are_not_reused() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let first = add(&tx, OutputSpec::Mp4(m("a.mp4")), 1).unwrap();
        delete(&tx, first).unwrap();
        let second = add(&tx, OutputSpec::Mp4(m("b.mp4")), 2).unwrap();
        assert!(second.0 > first.0, "{first:?} {second:?}");
    }

    /// 改过的存储里读不回的行报 [`Error::Corrupt`]：选轨偏好不是 JSON、输出是相对路径。
    #[test]
    fn rows_that_cannot_be_read_back_are_reported() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let preference = to_json(&StoredPreference::try_from(&Preference::default()).unwrap());
        for (preference, mp4) in [
            ("{}", text("x.mp4")),
            (preference.as_str(), "m/x.mp4".into()),
        ] {
            tx.execute(
                "INSERT INTO task (kind, title, url, preference, headers, output_kind, mp4_path, live, status,
                                   created_at)
                 VALUES ('hls', 'x', 'https://a/b.m3u8', ?1, '[]', 'mp4', ?2, 0, 'done', 1)",
                params![preference, mp4],
            )
            .unwrap();
            assert!(matches!(list(&tx), Err(Error::Corrupt(_))));
            tx.execute("DELETE FROM task", []).unwrap();
        }
    }

    /// 测试用的空目录，名字带进程号。
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("solen-app-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn desktop_confirmation_is_initialized_only_once() {
        let dir = scratch("desktop-confirm");
        let path = dir.join("tasks.sqlite");
        {
            let mut store = Store::open_for_desktop(&path).unwrap();
            let tx = store.transaction().unwrap();
            let initial = settings(&tx).unwrap();
            assert!(matches!(initial.proxy, Proxy::System));
            assert!(!initial.confirm_before_start);
            assert_eq!(initial.max_height, std::num::NonZeroU32::new(1080));
            assert_eq!(initial.on_duplicate, crate::DuplicatePolicy::Ask);
            set_confirm_before_start(&tx, true).unwrap();
            set_max_height(&tx, None).unwrap();
            set_on_duplicate(&tx, crate::DuplicatePolicy::AutoNumber).unwrap();
            tx.commit().unwrap();
        }
        {
            let mut store = Store::open_for_desktop(&path).unwrap();
            let tx = store.transaction().unwrap();
            let reopened = settings(&tx).unwrap();
            assert!(reopened.confirm_before_start);
            assert_eq!(reopened.max_height, None);
            assert_eq!(reopened.on_duplicate, crate::DuplicatePolicy::AutoNumber);
        }
        let library = dir.join("library.sqlite");
        drop(Store::open(&library).unwrap());
        {
            let mut store = Store::open_for_desktop(&library).unwrap();
            let tx = store.transaction().unwrap();
            let existing = settings(&tx).unwrap();
            assert!(!existing.confirm_before_start);
            assert_eq!(existing.max_height, None);
            assert_eq!(existing.on_duplicate, crate::DuplicatePolicy::AutoNumber);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_store_from_a_newer_version_is_refused() {
        let dir = scratch("newer");
        let path = dir.join("tasks.sqlite");
        drop(Store::open(&path).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", schema_version(MIGRATIONS.len() + 1))
            .unwrap();
        let Err(err) = Store::open(&path) else {
            panic!("预期更高版本库被拒绝");
        };
        assert!(
            matches!(
                err,
                Error::NewerSchema {
                    found,
                    supported,
                    restore_backup: None,
                    ..
                } if found == MIGRATIONS.len() + 1 && supported == MIGRATIONS.len()
            ),
            "{err:?}"
        );
        // 若同目录存在兼容的迁移前备份，错误中应附带准确备份路径与恢复指引
        let compat_bak = backup_file_path(&path, MIGRATIONS.len());
        std::fs::write(&compat_bak, b"dummy").unwrap();
        let Err(err_with_bak) = Store::open(&path) else {
            panic!("预期更高版本库被拒绝");
        };
        assert!(
            matches!(
                &err_with_bak,
                Error::NewerSchema {
                    restore_backup: Some(bak),
                    ..
                } if bak == &compat_bak
            ),
            "{err_with_bak:?}"
        );
        assert!(err_with_bak.to_string().contains("tasks.sqlite.bak-v"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cross_version_migration_creates_owner_only_backup_and_rolls_latest_two() {
        let dir = scratch("migration-backup-roll");
        let path = dir.join("tasks.sqlite");
        // 用户手工命名的备份文件不应被滚动清理误删
        let manual_bak = dir.join("tasks.sqlite.bak-manual");
        std::fs::write(&manual_bak, b"keep-me").unwrap();

        // 先建立 v1 旧库并写入一条任务
        version_1(&path, &[("老视频", "paused", "/tmp/old.mp4")]);

        // 分段升级：v1 -> v5（生成 bak-v1）
        {
            let mut store = Store {
                conn: Connection::open(&path).unwrap(),
                path: Some(path.clone()),
                _lock: None,
            };
            store.migrate_with(&MIGRATIONS[..5], false).unwrap();
        }
        let bak_v1 = backup_file_path(&path, 1);
        assert!(bak_v1.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&bak_v1).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // 验证 bak-v1 是完整的 v1 SQLite 快照且保留原任务数据
        {
            let bak_conn = Connection::open(&bak_v1).unwrap();
            let ver: i64 = bak_conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(ver, 1);
            let title: String = bak_conn
                .query_row("SELECT title FROM task LIMIT 1", [], |row| row.get(0))
                .unwrap();
            assert_eq!(title, "老视频");
        }

        // 继续升级：v5 -> v10（生成 bak-v5，保留 bak-v1 和 bak-v5）
        {
            let mut store = Store {
                conn: Connection::open(&path).unwrap(),
                path: Some(path.clone()),
                _lock: None,
            };
            store.migrate_with(&MIGRATIONS[..10], false).unwrap();
        }
        let bak_v5 = backup_file_path(&path, 5);
        assert!(bak_v1.is_file());
        assert!(bak_v5.is_file());

        // 再升级到当前最新版本（生成 bak-v10，自动淘汰最老的 bak-v1，仅保留 bak-v5 与 bak-v10）
        drop(Store::open(&path).unwrap());
        let bak_v10 = backup_file_path(&path, 10);
        assert!(!bak_v1.exists(), "应只保留最近 2 个旧版本备份");
        assert!(bak_v5.is_file());
        assert!(bak_v10.is_file());
        assert!(manual_bak.is_file(), "非自动命名备份不得被误删");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_migration_rolls_back_and_preserves_backup_and_older_slots() {
        let dir = scratch("migration-backup-fail");
        let path = dir.join("tasks.sqlite");
        version_1(&path, &[("回滚测试", "paused", "/tmp/rb.mp4")]);

        // 预先准备两份旧版占位备份（如模拟已满 2 个槽位，本次失败绝不提前淘汰旧槽位）
        let older_a = backup_file_path(&path, 2);
        let older_b = backup_file_path(&path, 3);
        std::fs::write(&older_a, b"a").unwrap();
        std::fs::write(&older_b, b"b").unwrap();

        fn failing_step(_tx: &Transaction<'_>) -> Result<(), Error> {
            Err(Error::Corrupt("模拟迁移失败".to_owned()))
        }
        let mut migrations: Vec<Migration> = MIGRATIONS[..2].to_vec();
        migrations.push(failing_step);

        {
            let mut store = Store {
                conn: Connection::open(&path).unwrap(),
                path: Some(path.clone()),
                _lock: None,
            };
            let err = store.migrate_with(&migrations, false).unwrap_err();
            assert!(matches!(err, Error::Corrupt(_)));
        }
        // 原库 user_version 仍为 1（事务已完整回滚），新备份 bak-v1 与原有备份均完好
        let conn = Connection::open(&path).unwrap();
        let ver: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(ver, 1);
        drop(conn);
        assert!(backup_file_path(&path, 1).is_file());
        assert!(older_a.is_file());
        assert!(older_b.is_file());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 第 1 版的存储：建表、插入 `rows`（标题、状态、MP4 路径），版本记为 1。
    fn version_1(path: &Path, rows: &[(&str, &str, &str)]) {
        let mut conn = Connection::open(path).unwrap();
        let tx = conn.transaction().unwrap();
        create_task_table(&tx).unwrap();
        for (title, status, mp4) in rows {
            tx.execute(
                "INSERT INTO task (title, url, preference, headers, output_kind, mp4_path, live, status, error, created_at)
                 VALUES (?1, 'https://a/b.m3u8', ?2, '[]', 'mp4', ?3, 0, ?4, ?5, 1)",
                params![
                    title,
                    to_json(&StoredPreference::try_from(&Preference::default()).unwrap()),
                    mp4,
                    status,
                    (*status == "failed").then_some("403")
                ],
            )
            .unwrap();
        }
        tx.pragma_update(None, "user_version", 1).unwrap();
        tx.commit().unwrap();
    }

    /// 第 1 版的存储升到当前版本：没完成的任务补上按输出算出的任务目录（之后新建的任务避开它），已完成的没有；已完成的
    /// 与没完成的同名不算冲突。没完成的两个任务的任务目录只差大小写时，编号小的留着它，另一个改为失败、没有任务目录。
    /// 迁移后的编号接着原有的最大编号分配，也不重用。
    #[test]
    fn version_1_rows_get_their_work_dir() {
        let dir = scratch("migrate");
        let path = dir.join("tasks.sqlite");
        version_1(
            &path,
            &[
                ("甲", "paused", &text("a.mp4")),
                ("乙", "done", &text("A.mp4")),
                ("丙", "failed", &text("A.mp4")),
                ("丁", "running", &text("d.mp4")),
            ],
        );
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let taken = taken_paths(&tx).unwrap();
        assert!(
            taken.contains(&naming::path_key(&text("a.hsdl"))),
            "{taken:?}"
        );
        let tasks = list(&tx).unwrap();
        let work_dirs: Vec<Option<&Path>> =
            tasks.iter().map(|task| task.work_dir.as_deref()).collect();
        assert_eq!(
            work_dirs,
            [
                Some(m("a.hsdl").as_path()),
                None,
                None,
                Some(m("d.hsdl").as_path())
            ]
        );
        assert_eq!(tasks[1].status, Status::Done);
        assert!(
            matches!(&tasks[2].status, Status::Failed(f) if f.message.contains("「甲」")),
            "{:?}",
            tasks[2].status
        );
        assert_eq!((tasks[0].total, &tasks[1].result), (None, &None));
        let last = tasks[3].id;
        delete(&tx, last).unwrap();
        let next = add(&tx, OutputSpec::Mp4(m("e.mp4")), 2).unwrap();
        assert_eq!(next.0, last.0 + 1);
        // 旧版的默认系统代理随库保留。
        assert!(
            settings(&tx).unwrap()
                == Settings {
                    proxy: Proxy::System,
                    ..Settings::default()
                }
        );
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 设置读回写入的值；不是本应用写的代理写法由表拦下。
    #[test]
    fn settings_round_trip() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        assert!(settings(&tx).unwrap() == Settings::default());
        set_folder(&tx, &m("影片")).unwrap();
        let proxy = Proxy::Url(hs_m3u8_core::Url::parse("http://127.0.0.1:7890").unwrap());
        set_proxy(&tx, &proxy).unwrap();
        set_language(&tx, Some(crate::Language::Hant)).unwrap();
        assert_eq!(settings(&tx).unwrap().language, Some(crate::Language::Hant));
        assert!(
            tx.execute("UPDATE settings SET language = 'zh' WHERE id = 1", [])
                .is_err()
        );
        set_language(&tx, None).unwrap();
        assert_eq!(settings(&tx).unwrap().language, None);
        set_theme(&tx, Theme::BloodMoon).unwrap();
        let read = settings(&tx).unwrap();
        assert_eq!(read.folder.as_deref(), Some(m("影片").as_path()));
        assert!(read.proxy == proxy);
        assert_eq!(read.theme, Theme::BloodMoon);
        assert!(
            tx.execute("UPDATE settings SET proxy = 'pac' WHERE id = 1", [])
                .is_err()
        );
        assert!(
            tx.execute("UPDATE settings SET theme = 'aurora' WHERE id = 1", [])
                .is_err()
        );
        let empty = torrent_session(&tx).unwrap();
        assert_eq!((empty.port, empty.dht.is_empty()), (None, true));
        set_torrent_session(
            &tx,
            &SessionState {
                port: Some(51413),
                dht: b"dht".to_vec(),
                dht_populated: true,
            },
        )
        .unwrap();
        let saved = torrent_session(&tx).unwrap();
        assert_eq!((saved.port, saved.dht), (Some(51413), b"dht".to_vec()));
        // 经代理关闭时没有端口：存着的照旧
        set_torrent_session(
            &tx,
            &SessionState {
                port: None,
                dht: b"later".to_vec(),
                dht_populated: true,
            },
        )
        .unwrap();
        let kept = torrent_session(&tx).unwrap();
        assert_eq!((kept.port, kept.dht), (Some(51413), b"later".to_vec()));
        // 0 节点关闭时即使 bencode 字典非空（dht_populated == false），也不覆盖已有的非空 DHT 缓存
        set_torrent_session(
            &tx,
            &SessionState {
                port: None,
                dht: b"empty-routing-table".to_vec(),
                dht_populated: false,
            },
        )
        .unwrap();
        let preserved = torrent_session(&tx).unwrap();
        assert_eq!(
            (preserved.port, preserved.dht),
            (Some(51413), b"later".to_vec())
        );
        // BT 代理：存进去读得回；存储里认不出的报为损坏，不带出原文（可能有密码）
        let socks = Url::parse("socks5://me:secret@127.0.0.1:1080").unwrap();
        set_torrent_proxy(&tx, Some(&socks)).unwrap();
        assert_eq!(settings(&tx).unwrap().torrent_proxy, Some(socks));
        tx.execute(
            "UPDATE settings SET torrent_proxy = 'http://me:secret@127.0.0.1:1' WHERE id = 1",
            [],
        )
        .unwrap();
        let Err(corrupt) = settings(&tx) else {
            panic!("认不出的 BT 代理当作正常读出");
        };
        let corrupt = corrupt.to_string();
        assert!(
            corrupt.contains("BT 代理") && !corrupt.contains("secret"),
            "{corrupt}"
        );
        set_torrent_proxy(&tx, None).unwrap();
        assert_eq!(settings(&tx).unwrap().torrent_proxy, None);
        // 做种：改成不做种再改回时分享率与时长照旧；只按时长
        assert_eq!(read.seeding, Seeding::default());
        set_seeding(&tx, Seeding::Off).unwrap();
        assert_eq!(settings(&tx).unwrap().seeding, Seeding::Off);
        tx.execute("UPDATE settings SET seed = 1 WHERE id = 1", [])
            .unwrap();
        assert_eq!(settings(&tx).unwrap().seeding, Seeding::default());
        let minutes_only = Seeding::Until {
            ratio_percent: None,
            minutes: NonZeroU32::new(90),
        };
        set_seeding(&tx, minutes_only).unwrap();
        assert_eq!(settings(&tx).unwrap().seeding, minutes_only);
        set_upload_limit(&tx, NonZeroU32::new(1 << 20)).unwrap();
        assert_eq!(
            settings(&tx).unwrap().upload_limit,
            NonZeroU32::new(1 << 20)
        );
        assert!(
            tx.execute("UPDATE settings SET upload_limit = 0 WHERE id = 1", [])
                .is_err()
        );
    }

    /// 同一份存储同时只能被一个进程（这里是同一进程里的第二个连接）打开；先打开的释放后才能再开。
    #[test]
    fn a_store_is_opened_by_one_app_at_a_time() {
        let dir = scratch("in-use");
        let path = dir.join("tasks.sqlite");
        let first = Store::open(&path).unwrap();
        assert!(matches!(Store::open(&path), Err(Error::InUse(_))));
        drop(first);
        Store::open(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 即使存在共享同一内核文件描述的复制句柄（模拟 Unix 并发 fork 子进程在 exec 前的短暂窗口），释放存储仍显式解锁，
    /// 紧邻重新打开不会误报占用。
    #[cfg(unix)]
    #[test]
    fn dropping_store_explicitly_unlocks_shared_file_description() {
        let dir = scratch("explicit-unlock");
        let path = dir.join("tasks.sqlite");
        let first = Store::open(&path).unwrap();
        let inherited = first
            ._lock
            .as_ref()
            .expect("文件存储必带锁文件")
            .0
            .try_clone()
            .unwrap();
        assert!(matches!(Store::open(&path), Err(Error::InUse(_))));
        drop(first);
        let reopened = Store::open(&path).unwrap();
        drop(reopened);
        drop(inherited);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 任务目录与已有任务相同的拒收：MP4 `a.mp4` 与本地 HLS `A` 的任务目录都是 `a.hsdl`（只差大小写）。记下总片数后
    /// 读得回。
    #[test]
    fn work_dirs_are_unique_and_totals_are_kept() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let a = add(&tx, OutputSpec::Mp4(m("a.mp4")), 1).unwrap();
        assert!(matches!(
            add(&tx, OutputSpec::Hls(m("A")), 2),
            Err(Error::PathTaken(path)) if path == m("A.hsdl")
        ));
        set_total(&tx, a, 664).unwrap();
        assert_eq!(get(&tx, a).unwrap().unwrap().total, Some(664));
        assert!(matches!(
            set_total(&tx, TaskId(99), 1),
            Err(Error::NotFound(_))
        ));
    }

    /// 表 `table` 的列名，按建表的顺序。
    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// 表 `table` 各行里 `columns` 各列的值，按 `order` 排。
    fn dump(
        conn: &Connection,
        table: &str,
        columns: &[String],
        order: &str,
    ) -> Vec<Vec<rusqlite::types::Value>> {
        conn.prepare(&format!(
            "SELECT {} FROM {table} ORDER BY {order}",
            columns.join(", ")
        ))
        .unwrap()
        .query_map([], |row| (0..columns.len()).map(|at| row.get(at)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    /// 第 12 版的存储（每种任务、每种状态都有，另有云离线的文件、网盘账号与改过的设置）升到第 13 版：原有各列的值
    /// 逐列不变，新列为没有（网页视频任务的插件为 yt-dlp），每一行都读得回，编号接着数。
    #[test]
    fn rebuilding_for_pending_keeps_every_row_column_by_column() {
        let dir = scratch("v12-rows");
        let path = dir.join("tasks.sqlite");
        let preference = to_json(&StoredPreference::try_from(&Preference::default()).unwrap());
        let format = to_json(&StoredFormat::from(
            web_spec(Some("137"), None)
                .web()
                .unwrap()
                .video
                .as_ref()
                .unwrap(),
        ));
        let hash = |digit: char| format!("{digit}123456789abcdef0123456789abcdef01234567");
        let (before, tables) = {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..12] {
                migration(&tx).unwrap();
            }
            for (title, status, extra_columns, extra_values) in [
                ("暂停", "paused", ", total", ", 12".to_owned()),
                ("运行", "running", "", String::new()),
                (
                    "失败",
                    "failed",
                    ", error, failure",
                    ", 'HTTP 403', 'status:403'".to_owned(),
                ),
                (
                    "完成",
                    "done",
                    ", duration_ms, bytes, width, height",
                    ", 60000, 5, 1920, 1080".to_owned(),
                ),
                (
                    "没放弃完",
                    "discard-unfinished",
                    ", write_only",
                    ", 1".to_owned(),
                ),
            ] {
                tx.execute(
                    &format!(
                        "INSERT INTO task (kind, title, url, headers, preference, output_kind, mp4_path, live,
                                           work_dir, status, created_at{extra_columns})
                         VALUES ('hls', ?1, 'https://a.example/v.m3u8', '[[\"Referer\",\"https://a.example/\"]]', ?2,
                                 'mp4', ?3, 1, ?4, ?5, 7{extra_values})"
                    ),
                    params![
                        title,
                        preference,
                        text(&format!("{title}.mp4")),
                        text(&format!("{title}.hsdl")),
                        status
                    ],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, file_path, file_length, file_accepts_ranges, file_etag,
                                   file_last_modified, file_content_type, chunk_size, work_dir, status, error, failure,
                                   created_at)
                 VALUES ('file', '数据.zip', 'https://a.example/d', '[]', ?1, 9, 1, '\"v1\"', 'Mon', 'application/zip',
                         1048576, ?2, 'failed', '变了', 'not-expected', 8)",
                params![text("数据.zip"), text("数据.zip.hsdl")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, torrent_info_hash, torrent_root, torrent_resume,
                                   torrent_trusted, torrent_seeding, status, created_at, bytes)
                 VALUES ('torrent', '专辑', 'magnet:?xt=urn:btih:x', '[]', ?1, ?2, x'0102', 1, 1, 'done', 9, 3)",
                params![hash('0'), text("专辑")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, torrent_info_hash, torrent_root, torrent_resume,
                                   torrent_trusted, torrent_seeding, status, created_at)
                 VALUES ('torrent', '另一张', 'magnet:?xt=urn:btih:y', '[]', ?1, ?2, x'03', 0, 0, 'paused', 10)",
                params![hash('1'), text("另一张")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, cloud_provider, cloud_user, cloud_before, cloud_folder,
                                   status, created_at)
                 VALUES ('cloud', '提交中', 'magnet:?xt=urn:btih:z', '[]', 'pikpak', 'u', '[\"VOld\"]', ?1, 'running',
                         11)",
                params![text("")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, cloud_provider, cloud_user, cloud_job, cloud_folder,
                                   cloud_root, work_dir, status, created_at)
                 VALUES ('cloud', '节目', 'magnet:?xt=urn:btih:w', '[]', 'pikpak', 'u', 'VTask', ?1, ?2, ?3, 'paused',
                         12)",
                params![text(""), text("节目"), text("节目.hsdl")],
            )
            .unwrap();
            let cloud = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO cloud_file (task_id, seq, file_id, path, size, gcid, fetched, done)
                 VALUES (?1, 0, 'VA', 'a.bin', 7, '6805ed701e6ea96597858628f8999a955d441d9d', 1, 1)",
                [cloud],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, web_extractor, web_video_id, web_video, web_container,
                                   web_path, work_dir, status, created_at)
                 VALUES ('web', '视频.mp4', 'https://www.youtube.com/watch?v=x', '[[\"Cookie\",\"SID=a\"]]', 'Youtube',
                         'x', ?1, 'mp4', ?2, ?3, 'paused', 13)",
                params![format, text("视频.mp4"), text("视频.mp4.hsdl")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, web_extractor, web_video_id, web_video, web_container,
                                   web_path, work_dir, status, error, failure, created_at)
                 VALUES ('web', '组件坏了.mp4', 'https://www.youtube.com/watch?v=y', '[]', 'Youtube',
                         'y', ?1, 'mp4', ?2, ?3, 'failed', '未安装', 'web-components', 14)",
                params![format, text("组件坏了.mp4"), text("组件坏了.mp4.hsdl")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, file_path, file_accepts_ranges, status, created_at)
                 VALUES ('file', '删了', 'https://a.example/x', '[]', ?1, 0, 'paused', 15)",
                params![text("删了")],
            )
            .unwrap();
            tx.execute("DELETE FROM task WHERE title = '删了'", [])
                .unwrap();
            tx.execute(
                "INSERT INTO cloud_account (provider, user_id, device_id, refresh_token, access_token,
                                            access_expires_at)
                 VALUES ('pikpak', 'u', 'd', 'r', 'a', 5)",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE settings SET folder = ?1, proxy = 'direct', theme = 'blood-moon', seed = 0, upload_limit = 9,
                                     check_updates = 0, torrent_port = 51413, web_channel = 'nightly',
                                     web_preference = 'quality', web_browser = 'chrome', web_browser_profile = '/p'",
                params![text("影片")],
            )
            .unwrap();
            tx.pragma_update(None, "user_version", 12).unwrap();
            tx.commit().unwrap();
            let tables: Vec<(&str, Vec<String>, &str)> = [
                ("task", "id"),
                ("settings", "id"),
                ("cloud_file", "task_id, seq"),
                ("cloud_account", "provider"),
            ]
            .into_iter()
            .map(|(table, order)| {
                let cols = columns(&conn, table)
                    .into_iter()
                    .filter(|col| {
                        !(table == "settings"
                            && matches!(
                                col.as_str(),
                                "web_channel" | "web_browser" | "web_browser_profile"
                            ))
                            && !(table == "task" && col == "failure")
                    })
                    .collect();
                (table, cols, order)
            })
            .collect();
            let before: Vec<_> = tables
                .iter()
                .map(|(table, columns, order)| dump(&conn, table, columns, order))
                .collect();
            assert_eq!(before[0].len(), 12);
            (before, tables)
        };

        let mut store = Store::open(&path).unwrap();
        for ((table, columns, order), before) in tables.iter().zip(&before) {
            assert_eq!(&dump(&store.conn, table, columns, order), before, "{table}");
        }
        // 新加的列
        let added = dump(
            &store.conn,
            "task",
            &[
                "kind",
                "web_plugin",
                "folder",
                "ask",
                "pending_torrent",
                "finished_at",
                "active_ms",
            ]
            .map(str::to_owned),
            "id",
        );
        use rusqlite::types::Value::{Integer, Null, Text};
        for row in added {
            let plugin = if row[0] == Text("web".to_owned()) {
                Text("yt-dlp".to_owned())
            } else {
                Null
            };
            assert_eq!(row[1..], [plugin, Null, Null, Null, Null, Integer(0)]);
        }
        let tx = store.transaction().unwrap();
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 12);
        assert_eq!(
            tasks
                .iter()
                .find(|task| task.spec.title == "组件坏了.mp4")
                .unwrap()
                .status,
            Status::Failed(Failure {
                kind: FailureKind::Plugin,
                message: "未安装".into(),
                detail: None,
            })
        );
        assert_eq!(
            tasks
                .iter()
                .map(|task| (task.finished_at, task.active))
                .collect::<HashSet<_>>(),
            HashSet::from([(None, Duration::ZERO)])
        );
        let read = settings(&tx).unwrap();
        assert!(read.proxy == Proxy::Direct && !read.confirm_before_start);
        assert_eq!(
            (read.theme, read.seeding, read.check_updates),
            (Theme::BloodMoon, Seeding::Off, false)
        );
        let defaults: (i64, i64, Option<i64>, Option<String>) = tx
            .query_row(
                "SELECT web_pages, control_enabled, control_port, control_token FROM settings",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(defaults, (2, 0, None, None));
        let migrated_plugins = plugins(&tx).unwrap();
        assert_eq!(migrated_plugins.len(), 1);
        assert_eq!(migrated_plugins[0].id, "yt-dlp");
        assert_eq!(migrated_plugins[0].state, RowState::Legacy);
        assert_eq!(
            migrated_plugins[0].source,
            PluginSource::Repo {
                repository: "solen-app/plugins".into(),
                channel: "nightly".into(),
            }
        );
        assert_eq!(
            migrated_plugins[0].permissions,
            vec![
                solen_plugin::Permission::BrowserCookies,
                solen_plugin::Permission::AnyHost
            ]
        );
        assert_eq!(
            migrated_plugins[0].settings.get("browser"),
            Some(&serde_json::json!("chrome:/p"))
        );
        assert!(site_plugins(&tx).unwrap().is_empty());
        // 删掉的任务的编号不再用
        let id = insert_pending(&tx, &pending(&m(""), None), 16).unwrap();
        assert_eq!(id, TaskId(14));
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 要建的还没定下的任务：存到 `folder`；`torrent` 为种子的编号与已到手的续传数据。
    fn pending<'a>(
        folder: &'a Path,
        torrent: Option<(&'a str, Option<&'a [u8]>)>,
    ) -> NewPending<'a> {
        static URL: std::sync::LazyLock<Url> =
            std::sync::LazyLock::new(|| Url::parse("https://a.example/watch?v=1").unwrap());
        static HEADERS: [(String, String); 0] = [];
        NewPending {
            title: "watch",
            url: &URL,
            headers: &HEADERS,
            folder,
            auto_categorize: true,
            source_page: None,
            source_browser: None,
            torrent,
            plugin_account: None,
        }
    }

    /// 还没定下的任务写进去读得回：只有来源与保存目录，状态为准备中；每种「在等什么」都写得进、读得回；标题可换。定下
    /// 时种类、各列与状态一起换，保存目录与在等的清掉，只能定一次；定下的输出照样查占用。
    #[test]
    fn pending_tasks_round_trip_and_settle_once() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        assert!(matches!(
            insert_pending(&tx, &pending(Path::new("m"), None), 1),
            Err(Error::InvalidInput(_))
        ));
        let id = insert_pending(&tx, &pending(&m(""), None), 1).unwrap();
        let task = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            task.spec,
            TaskSpec {
                title: "watch".into(),
                url: "https://a.example/watch?v=1".parse().unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::Pending(PendingSpec {
                    folder: m(""),
                    auto_categorize: true,
                    torrent_info_hash: None,
                }),
            }
        );
        assert_eq!(
            (task.status, task.work_dir, task.finished_at, task.active),
            (Status::Preparing, None, None, Duration::ZERO)
        );
        assert!(taken_paths(&tx).unwrap().is_empty());
        for ask in Ask::EVERY {
            if ask == Ask::AccountRequired {
                assert!(set_status(&tx, id, &Status::Waiting(ask)).is_err());
                let wait = AccountWait {
                    plugin: "alpha".into(),
                    reason: solen_plugin::AccountReason::Missing,
                    target: crate::AccountWaitTarget::AnyAccount,
                    message: "请登录".into(),
                    prompt: None,
                };
                set_status_with_wait(&tx, id, &Status::Waiting(ask), Some(&wait)).unwrap();
                let loaded = get(&tx, id).unwrap().unwrap();
                assert_eq!(loaded.status, Status::Waiting(ask));
                assert_eq!(loaded.account_wait, Some(wait));
            } else {
                set_status(&tx, id, &Status::Waiting(ask)).unwrap();
                let loaded = get(&tx, id).unwrap().unwrap();
                assert_eq!(loaded.status, Status::Waiting(ask));
                assert_eq!(loaded.account_wait, None);
            }
            assert_eq!(waiting_for(&tx, ask).unwrap(), [id]);
        }
        set_status(&tx, id, &Status::Paused).unwrap();
        assert!(waiting_for(&tx, Ask::Quality).unwrap().is_empty());
        // 没定下的不会是运行中或已完成
        for settled_only in [Status::Running, Status::Done] {
            assert!(set_status(&tx, id, &settled_only).is_err());
        }
        set_pending_title(&tx, id, "更好的名字").unwrap();
        assert_eq!(get(&tx, id).unwrap().unwrap().spec.title, "更好的名字");
        assert!(matches!(pending_torrent(&tx, id), Ok(None)));
        // 不是种子来源的存不了续传数据
        assert!(matches!(
            set_pending_torrent(&tx, id, b"r"),
            Err(Error::NotFound(_))
        ));

        let other = add(&tx, OutputSpec::Mp4(m("数据.zip")), 2).unwrap();
        let spec = file_spec(m("数据.zip"));
        assert!(matches!(
            settle(&tx, id, &spec, Some(&m("数据.zip.hsdl")), None),
            Err(Error::PathTaken(_))
        ));
        delete(&tx, other).unwrap();
        settle(&tx, id, &spec, Some(&m("数据.zip.hsdl")), None).unwrap();
        let settled = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            (settled.spec, settled.status, settled.work_dir),
            (spec.clone(), Status::Running, Some(m("数据.zip.hsdl")))
        );
        assert!(matches!(
            settle(&tx, id, &spec, Some(&m("数据.zip.hsdl")), None),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            set_pending_title(&tx, id, "x"),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(pending_torrent(&tx, id), Err(Error::NotFound(_))));
        // 定下了的不会是准备中、等用户
        for unsettled_only in [Status::Preparing, Status::Waiting(Ask::Confirm)] {
            assert!(set_status(&tx, id, &unsettled_only).is_err());
        }
        // 运行时长累加，完成的时刻记一次
        add_run(&tx, id, Duration::from_millis(1500), None).unwrap();
        add_run(&tx, id, Duration::from_millis(500), Some(99)).unwrap();
        let ran = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            (ran.active, ran.finished_at),
            (Duration::from_secs(2), Some(99))
        );
        set_confirm_before_start(&tx, true).unwrap();
        assert!(settings(&tx).unwrap().confirm_before_start);
        assert_eq!(settings(&tx).unwrap().web_pages, 2);
        set_web_pages(&tx, 3).unwrap();
        assert_eq!(settings(&tx).unwrap().web_pages, 3);
        assert!(set_web_pages(&tx, 4).is_err());
    }

    /// 来源是种子的还没定下的任务占着种子的编号：同一个种子不能再建（不论定没定下），续传数据到手后存下；定下为 BT
    /// 任务时编号留着、续传数据换到 BT 的列，定下为云离线任务时编号让出来。退出时准备中的改为暂停，等用户的照旧。
    #[test]
    fn pending_torrents_hold_their_info_hash_until_handed_over() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let folder = m("");
        let magnet = insert_pending(&tx, &pending(&folder, Some((hash, None))), 1).unwrap();
        assert_eq!(task_with_torrent(&tx, hash).unwrap(), Some(magnet));
        assert!(matches!(
            insert_pending(&tx, &pending(&folder, Some((hash, None))), 2),
            Err(Error::TorrentTaken(at)) if at == magnet
        ));
        assert!(matches!(
            insert(&tx, &torrent_spec(hash, m("别处")), None, Some(b"r"), 2),
            Err(Error::TorrentTaken(at)) if at == magnet
        ));
        assert_eq!(pending_torrent(&tx, magnet).unwrap(), None);
        set_pending_torrent(&tx, magnet, b"metadata").unwrap();
        assert_eq!(
            pending_torrent(&tx, magnet).unwrap().as_deref(),
            Some(&b"metadata"[..])
        );
        set_status(&tx, magnet, &Status::Waiting(Ask::Files)).unwrap();
        // 种子文件来的：续传数据建任务时就有
        let other = "1123456789abcdef0123456789abcdef01234567";
        let file = insert_pending(&tx, &pending(&folder, Some((other, Some(b"file")))), 3).unwrap();
        assert_eq!(
            pending_torrent(&tx, file).unwrap().as_deref(),
            Some(&b"file"[..])
        );
        assert_eq!(pause_interrupted(&tx).unwrap(), 1);
        assert_eq!(get(&tx, file).unwrap().unwrap().status, Status::Paused);
        assert_eq!(
            get(&tx, magnet).unwrap().unwrap().status,
            Status::Waiting(Ask::Files)
        );

        // 定下为别人占着的种子：不行；定下为自己的：编号留着
        assert!(matches!(
            settle(&tx, file, &torrent_spec(hash, m("专辑")), None, Some(b"placed")),
            Err(Error::TorrentTaken(at)) if at == magnet
        ));
        settle(
            &tx,
            magnet,
            &torrent_spec(hash, m("专辑")),
            None,
            Some(b"placed"),
        )
        .unwrap();
        assert_eq!(task_with_torrent(&tx, hash).unwrap(), Some(magnet));
        assert_eq!(
            torrent_resume(&tx, magnet).unwrap(),
            Resume {
                data: b"placed".to_vec(),
                trusted: true
            }
        );
        let leftover: Option<Vec<u8>> = tx
            .query_row(
                "SELECT pending_torrent FROM task WHERE id = ?1",
                [magnet.0],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leftover, None);
        settle(&tx, file, &cloud_spec(None, None), None, None).unwrap();
        assert_eq!(task_with_torrent(&tx, other).unwrap(), None);
        assert!(matches!(
            get(&tx, file).unwrap().unwrap().spec.kind,
            Kind::Cloud(_)
        ));
    }

    /// 第 13 版加的约束逐条用违反它的写入测：状态与种类、在等什么、保存目录、任务目录、没定下时的种子续传数据、
    /// 种子的编号、网页视频的插件、运行时长。合乎约束的各写法都写得进（说明拦下的正是违反的那一处）。
    #[test]
    fn pending_columns_must_agree() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        let hash = "'0123456789abcdef0123456789abcdef01234567'";
        let insert = |kind: &str, status: &str, columns: &str, values: &str| {
            tx.execute(
                &format!(
                    "INSERT INTO task (kind, title, url, headers, status, created_at{columns})
                     VALUES ('{kind}', 'x', 'https://a/b', '[]', '{status}', 1{values})"
                ),
                [],
            )
        };
        let hls = ", preference, output_kind, live";
        let hls_values = ", '{}', 'mp4', 0";
        let web = ", web_extractor, web_video_id, web_video, web_container, web_path, work_dir";
        let web_values = ", 'Youtube', 'x', '{}', 'mp4', '/m/v.mp4', '/m/v.mp4.hsdl'";
        for (kind, status, columns, values) in [
            (
                "pending",
                "preparing",
                ", folder".to_owned(),
                ", '/m'".to_owned(),
            ),
            (
                "pending",
                "waiting",
                ", folder, ask".to_owned(),
                ", '/m', 'page-login'".to_owned(),
            ),
            (
                "pending",
                "paused",
                ", folder".to_owned(),
                ", '/m'".to_owned(),
            ),
            (
                "pending",
                "failed",
                ", folder, error, failure".to_owned(),
                ", '/m', 'x', 'plugin'".to_owned(),
            ),
            (
                "pending",
                "paused",
                ", folder, torrent_info_hash, pending_torrent".to_owned(),
                format!(", '/m', {hash}, x'00'"),
            ),
            (
                "web",
                "paused",
                format!("{web}, web_plugin, active_ms, finished_at"),
                format!("{web_values}, 'yt-dlp', 5, NULL"),
            ),
        ] {
            insert(kind, status, &columns, &values)
                .unwrap_or_else(|error| panic!("{kind} {status}{columns}：{error}"));
        }
        tx.execute("DELETE FROM task", []).unwrap();
        for (kind, status, columns, values) in [
            // 准备中、等用户只用于还没定下的
            ("hls", "preparing", hls.to_owned(), hls_values.to_owned()),
            (
                "hls",
                "waiting",
                format!("{hls}, ask"),
                format!("{hls_values}, 'quality'"),
            ),
            // 还没定下的不会是运行中、已完成
            (
                "pending",
                "running",
                ", folder".to_owned(),
                ", '/m'".to_owned(),
            ),
            (
                "pending",
                "done",
                ", folder".to_owned(),
                ", '/m'".to_owned(),
            ),
            // 等用户时一定写着在等什么，别的状态不写；写法要是认得的
            (
                "pending",
                "waiting",
                ", folder".to_owned(),
                ", '/m'".to_owned(),
            ),
            (
                "pending",
                "paused",
                ", folder, ask".to_owned(),
                ", '/m', 'quality'".to_owned(),
            ),
            (
                "pending",
                "waiting",
                ", folder, ask".to_owned(),
                ", '/m', 'captcha'".to_owned(),
            ),
            // 保存目录必有且只用于还没定下的
            ("pending", "paused", String::new(), String::new()),
            (
                "hls",
                "paused",
                format!("{hls}, folder"),
                format!("{hls_values}, '/m'"),
            ),
            // 还没定下的没有任务目录
            (
                "pending",
                "paused",
                ", folder, work_dir".to_owned(),
                ", '/m', '/m/a.hsdl'".to_owned(),
            ),
            // 种子的续传数据只在来源是种子的还没定下的任务上
            (
                "pending",
                "paused",
                ", folder, pending_torrent".to_owned(),
                ", '/m', x'00'".to_owned(),
            ),
            (
                "hls",
                "paused",
                format!("{hls}, pending_torrent"),
                format!("{hls_values}, x'00'"),
            ),
            // 种子的编号只用于 BT 任务与还没定下的
            (
                "hls",
                "paused",
                format!("{hls}, torrent_info_hash"),
                format!("{hls_values}, {hash}"),
            ),
            // 还没定下的不带 BT 任务的其余各列
            (
                "pending",
                "paused",
                ", folder, torrent_info_hash, torrent_root".to_owned(),
                format!(", '/m', {hash}, '/m/a'"),
            ),
            // 网页视频的插件必有且只用于它
            ("web", "paused", web.to_owned(), web_values.to_owned()),
            (
                "web",
                "paused",
                format!("{web}, web_plugin"),
                format!("{web_values}, ''"),
            ),
            (
                "hls",
                "paused",
                format!("{hls}, web_plugin"),
                format!("{hls_values}, 'yt-dlp'"),
            ),
            // 运行时长不为负
            (
                "hls",
                "paused",
                format!("{hls}, active_ms"),
                format!("{hls_values}, -1"),
            ),
        ] {
            assert!(
                insert(kind, status, &columns, &values).is_err(),
                "{kind} {status}{columns}{values}"
            );
        }
        // 一个种子至多在一个任务里
        let held = ", folder, torrent_info_hash";
        insert("pending", "paused", held, &format!(", '/m', {hash}")).unwrap();
        assert!(insert("pending", "paused", held, &format!(", '/m', {hash}")).is_err());
        // 设置：内置网页数 1 到 3，控制协议的令牌为 64 个小写十六进制数字
        for bad in [
            "web_pages = 0",
            "web_pages = 4",
            "confirm_before_start = 2",
            "control_port = 0",
            "control_token = 'abc'",
        ] {
            assert!(
                tx.execute(&format!("UPDATE settings SET {bad} WHERE id = 1"), [])
                    .is_err(),
                "{bad}"
            );
        }
        tx.execute(
            &format!(
                "UPDATE settings SET web_pages = 3, control_enabled = 1, control_port = 8765, control_token = '{}'",
                "0f".repeat(32)
            ),
            [],
        )
        .unwrap();
    }

    #[test]
    fn plugin_and_site_plugin_tables_round_trip_and_enforce_checks() {
        let mut store = Store::in_memory().unwrap();
        let tx = store.transaction().unwrap();
        // 新建的内存库在迁移后含一条 legacy 记录，清掉测通用的读写
        delete_plugin(&tx, "yt-dlp").unwrap();
        assert!(plugins(&tx).unwrap().is_empty());

        let repo_row = PluginRow {
            id: "alpha".into(),
            state: RowState::Installed,
            source: PluginSource::Repo {
                repository: "solen-app/plugins".into(),
                channel: "stable".into(),
            },
            installed: Some(Slot {
                version: "1.2.0".into(),
                dir: "v1.2.0-1".into(),
            }),
            previous: Some(Slot {
                version: "1.1.0".into(),
                dir: "v1.1.0-0".into(),
            }),
            commit: Some("a".repeat(40)),
            skipped: Some("1.3.0".into()),
            enabled: true,
            auto_update: true,
            permissions: vec![Permission::AnyHost],
            settings: BTreeMap::from([("api_key".into(), serde_json::json!("secret"))]),
            installed_at: 10,
        };
        put_plugin(&tx, &repo_row).unwrap();
        let local_row = PluginRow {
            id: "beta".into(),
            state: RowState::Installed,
            source: PluginSource::Local {
                dir: m("plugins/beta"),
            },
            installed: Some(Slot {
                version: "0.1.0".into(),
                dir: "v0.1.0-2".into(),
            }),
            previous: None,
            commit: None,
            skipped: None,
            enabled: false,
            auto_update: false,
            permissions: Vec::new(),
            settings: BTreeMap::new(),
            installed_at: 20,
        };
        put_plugin(&tx, &local_row).unwrap();
        assert_eq!(plugins(&tx).unwrap(), vec![repo_row, local_row]);

        let sites = BTreeMap::from([
            ("example.com".to_owned(), "alpha".to_owned()),
            ("*.example.org".to_owned(), "beta".to_owned()),
        ]);
        set_site_plugins(&tx, &sites).unwrap();
        assert_eq!(site_plugins(&tx).unwrap(), sites);
        tx.commit().unwrap();

        // 指向不存在插件的外键被拦下（失败事务不提交、回滚）
        {
            let bad_tx = store.transaction().unwrap();
            assert!(
                set_site_plugins(
                    &bad_tx,
                    &BTreeMap::from([("bad.example".to_owned(), "missing".to_owned())])
                )
                .is_err()
            );
        }

        // 删插件时级联删除指向它的 site_plugin
        let tx = store.transaction().unwrap();
        delete_plugin(&tx, "alpha").unwrap();
        assert_eq!(
            site_plugins(&tx).unwrap(),
            BTreeMap::from([("*.example.org".to_owned(), "beta".to_owned())])
        );

        // 状态与版本槽位、来源与字段不自洽的写入被 CHECK 拦下
        for bad_sql in [
            "INSERT INTO plugin (id, state, source, repository, channel, installed_at) VALUES ('p1', 'installed', 'repo', 'a/b', 'stable', 1)",
            "INSERT INTO plugin (id, state, source, repository, channel, version, slot, installed_at) VALUES ('p2', 'pending', 'repo', 'a/b', 'stable', '1.0', 's', 1)",
            "INSERT INTO plugin (id, state, source, path, installed_at) VALUES ('p3', 'pending', 'repo', '/x', 1)",
            "INSERT INTO plugin (id, state, source, repository, installed_at) VALUES ('p4', 'pending', 'github', 'a/b', 1)",
            "INSERT INTO plugin (id, state, source, path, installed_at) VALUES ('p5', 'legacy', 'local', '/x', 1)",
        ] {
            assert!(tx.execute(bad_sql, []).is_err(), "{bad_sql}");
        }
    }

    /// 第 14 版升到第 15 版后原有任务保留且 `audio_only = false`、`max_height = None`；
    /// 新字段往返一致，非法值被 CHECK 或读取校验拒绝。
    #[test]
    fn v14_upgrades_with_audio_only_and_max_height_defaults_and_checks() {
        let dir = scratch("v14-upgrade");
        let path = dir.join("tasks.sqlite");
        let existing_hls = spec(OutputSpec::Mp4(m("旧任务.mp4")));
        let existing_file = file_spec(m("旧文件.zip"));
        {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..14] {
                migration(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, preference, output_kind, mp4_path, live, work_dir,
                                   status, created_at)
                 VALUES ('hls', ?1, ?2, ?3, ?4, 'mp4', ?5, 1, ?6, 'paused', 10)",
                params![
                    existing_hls.title,
                    existing_hls.url.as_str(),
                    to_json(&existing_hls.headers),
                    to_json(&existing_hls.hls().unwrap().preference),
                    text("旧任务.mp4"),
                    text("旧任务.hsdl"),
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, file_path, file_accepts_ranges, status, created_at)
                 VALUES ('file', ?1, ?2, '[]', ?3, 1, 'paused', 11)",
                params![
                    existing_file.title,
                    existing_file.url.as_str(),
                    text("旧文件.zip"),
                ],
            )
            .unwrap();
            tx.pragma_update(None, "user_version", 14).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        assert_eq!(settings(&tx).unwrap().max_height, None);
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].spec, existing_hls);
        assert!(!tasks[0].spec.hls().unwrap().audio_only);
        assert_eq!(tasks[1].spec.title, existing_file.title);

        let limit = std::num::NonZeroU32::new(720);
        set_max_height(&tx, limit).unwrap();
        assert_eq!(settings(&tx).unwrap().max_height, limit);
        set_max_height(&tx, None).unwrap();
        assert_eq!(settings(&tx).unwrap().max_height, None);
        assert!(
            tx.execute("UPDATE settings SET max_height = 0", [])
                .is_err()
        );

        let mut audio_spec = spec(OutputSpec::Mp4(m("原音轨.m4a")));
        if let Kind::Hls(hls) = &mut audio_spec.kind {
            hls.audio_only = true;
            hls.live = false;
        }
        let audio_id = insert(&tx, &audio_spec, Some(&m("原音轨.hsdl")), None, 12).unwrap();
        let loaded = get(&tx, audio_id).unwrap().unwrap();
        assert_eq!(loaded.spec, audio_spec);
        assert!(loaded.spec.hls().unwrap().audio_only);

        // 非 HLS 任务或非 MP4 输出带 audio_only = 1 时由读取校验拦截
        tx.execute(
            "UPDATE task SET audio_only = 1 WHERE id = ?1",
            params![tasks[1].id.0],
        )
        .unwrap();
        assert!(matches!(get(&tx, tasks[1].id), Err(Error::Corrupt(_))));
        tx.execute(
            "UPDATE task SET audio_only = 0 WHERE id = ?1",
            params![tasks[1].id.0],
        )
        .unwrap();
        tx.execute(
            "UPDATE task SET output_kind = 'hls', mp4_path = NULL, hls_path = ?1 WHERE id = ?2",
            params![text("原音轨"), audio_id.0],
        )
        .unwrap();
        assert!(matches!(get(&tx, audio_id), Err(Error::Corrupt(_))));
        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 第 16 版升到第 17 版保留全部任务与编号计数；验证 `plugin_account` 单默认账号不变量、退登保留 `task.plugin_account`
    /// 与清零未核验 `web_saved_bytes`、已定稿 `Kind::Web` 进入 `Ask::AccountRequired` 以及卸载级联删除。
    #[test]
    fn v16_upgrades_to_v17_and_enforces_plugin_account_invariants() {
        let dir = scratch("v16-upgrade");
        let path = dir.join("tasks.sqlite");
        {
            let mut conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = conn.transaction().unwrap();
            for migration in &MIGRATIONS[..19] {
                migration(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, source_browser, batch_id, web_extractor, web_video_id,
                                   web_video, web_container, web_path, web_plugin, work_dir, status, created_at, queue_pos)
                 VALUES ('web', '演示.mp4', 'https://example.test/v/1', '[]', 'chrome', 42, 'Ex', 'v1',
                         '{\"id\":\"1\",\"ext\":\"mp4\",\"video\":\"unknown\",\"audio\":\"unknown\",\"height\":720,\"language\":null,\"size\":1024}',
                         'original', ?1, 'tg-demo', ?2, 'paused', 20, 1024)",
                params![text("演示.mp4"), text("演示.mp4.hsdl")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, file_path, file_accepts_ranges, file_etag, file_etag_origin,
                                   work_dir, status, created_at, queue_pos)
                 VALUES ('file', 'f.bin', 'https://cdn.example.test/f.bin', '[]', ?1, 1, '\"strong-1\"',
                         'https://cdn.example.test', ?2, 'paused', 21, 2048)",
                params![text("f.bin"), text("f.bin.hsdl")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, folder, status, created_at, queue_pos)
                 VALUES ('pending', 'x', 'https://example.test/x', '[]', ?1, 'paused', 22, 3072)",
                params![text("")],
            )
            .unwrap();
            tx.execute("DELETE FROM task WHERE title = 'x'", [])
                .unwrap();
            tx.pragma_update(None, "user_version", 19).unwrap();
            tx.commit().unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let has_batch_idx: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_task_batch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            has_batch_idx, 1,
            "重建 task_v20 后必须保留 idx_task_batch 索引"
        );
        let tasks = list(&tx).unwrap();
        assert_eq!(tasks.len(), 2);
        let web_id = tasks[0].id;
        assert_eq!(tasks[0].spec.source_browser, Some(BrowserKind::Chrome));
        assert_eq!(tasks[0].batch_id, Some(crate::BatchId(42)));
        assert_eq!(tasks[0].plugin_account, None);
        assert_eq!(tasks[0].account_wait, None);
        assert_eq!(tasks[0].web_saved_bytes, 0);
        assert_eq!(
            tasks[1]
                .spec
                .file()
                .unwrap()
                .expected
                .etag_origin
                .as_deref(),
            Some("https://cdn.example.test")
        );
        // 编号计数器保留（id=3 已删，新任务应分配 4）
        let next_id = insert_pending(&tx, &pending(&m(""), None), 23).unwrap();
        assert_eq!(next_id.0, 4);

        put_plugin(
            &tx,
            &PluginRow {
                id: "tg-demo".into(),
                state: RowState::Installed,
                source: PluginSource::Local {
                    dir: m("plugins/tg-demo"),
                },
                installed: Some(Slot {
                    version: "1.0.0".into(),
                    dir: "v1.0.0-1".into(),
                }),
                previous: None,
                commit: None,
                skipped: None,
                enabled: true,
                auto_update: false,
                permissions: Vec::new(),
                settings: BTreeMap::new(),
                installed_at: 30,
            },
        )
        .unwrap();

        let acc1 = solen_plugin::AccountMeta {
            id: "10001".into(),
            name: "甲号".into(),
            handle: Some("@alpha".into()),
            detail: Some("配额 10 GB".into()),
            detail_i18n: Default::default(),
        };
        let acc2 = solen_plugin::AccountMeta {
            id: "10002".into(),
            name: "乙号".into(),
            handle: None,
            detail: None,
            detail_i18n: Default::default(),
        };
        // 首次登录从任务舞台发起也自动设为默认账号
        assert!(upsert_plugin_account(&tx, "tg-demo", &acc1, false, 100).unwrap());
        assert_eq!(
            default_active_plugin_account(&tx, "tg-demo").unwrap(),
            Some("10001".to_owned())
        );
        // 原默认账号 active 时，从任务舞台登录另一账号不改变默认账号
        assert!(!upsert_plugin_account(&tx, "tg-demo", &acc2, false, 110).unwrap());
        assert_eq!(
            default_active_plugin_account(&tx, "tg-demo").unwrap(),
            Some("10001".to_owned())
        );
        // 从插件详情登录则切换默认账号
        let acc3 = solen_plugin::AccountMeta {
            id: "10003".into(),
            name: "丙号".into(),
            handle: Some("@gamma".into()),
            detail: None,
            detail_i18n: Default::default(),
        };
        assert!(upsert_plugin_account(&tx, "tg-demo", &acc3, true, 120).unwrap());
        assert_eq!(
            default_active_plugin_account(&tx, "tg-demo").unwrap(),
            Some("10003".to_owned())
        );
        // 部分唯一索引禁止同一插件同时存在两行 is_default = 1
        assert!(
            tx.execute(
                "UPDATE plugin_account SET is_default = 1 WHERE plugin = 'tg-demo' AND account_id = '10001'",
                [],
            )
            .is_err()
        );

        // 绑定账号到已定稿 Web 任务，写入进度并转入 Waiting(Ask::AccountRequired)
        set_task_plugin_account(&tx, web_id, Some("10003")).unwrap();
        set_web_saved_bytes(&tx, web_id, 524_288).unwrap();
        let wait = AccountWait {
            plugin: "tg-demo".into(),
            reason: solen_plugin::AccountReason::Expired,
            target: crate::AccountWaitTarget::Specific("10003".into()),
            message: "会话已过期".into(),
            prompt: None,
        };
        set_status_with_wait(
            &tx,
            web_id,
            &Status::Waiting(Ask::AccountRequired),
            Some(&wait),
        )
        .unwrap();
        mark_plugin_account_expired(&tx, "tg-demo", "10003").unwrap();
        assert_eq!(default_active_plugin_account(&tx, "tg-demo").unwrap(), None);

        // 退登 10003：删除 plugin_account 行、顺位提升 active 且最新的 10002 为默认账号、清零 web_saved_bytes，
        // 但 task.plugin_account 仍保留 "10003" 供重新登录核对！
        let changed = logout_plugin_account(&tx, "tg-demo", "10003", &HashMap::new()).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].id, web_id);
        assert_eq!(changed[0].web_saved_bytes, 0);
        assert_eq!(changed[0].plugin_account.as_deref(), Some("10003"));
        assert_eq!(
            default_active_plugin_account(&tx, "tg-demo").unwrap(),
            Some("10002".to_owned())
        );

        // 卸载插件级联删除其全部 plugin_account
        delete_plugin(&tx, "tg-demo").unwrap();
        assert!(plugin_accounts(&tx, "tg-demo").unwrap().is_empty());

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn v23_marks_only_existing_hls_results_as_segment_bytes_until_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let (media, file, unfinished) = {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..21] {
                migration(&tx).unwrap();
            }
            // 直接写第 21 版能表示的记录，保持迁移输入与当前任务写入格式独立。
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, created_at, preference, output_kind, mp4_path, live, work_dir, status, bytes)
                 VALUES ('hls', 'a', 'https://example.com/a', '[]', 1, ?1, 'mp4', ?2, 0, ?3, 'done', 4096),
                        ('hls', 'c', 'https://example.com/c', '[]', 3, ?1, 'mp4', ?4, 0, ?5, 'running', NULL)",
                params![r#"{"variant":"best","audio":"default"}"#,text("a.mp4"), text("a.hsdl"), text("c.mp4"), text("c.hsdl")],
            ).unwrap();
            let media = TaskId(1);
            let unfinished = TaskId(2);
            tx.execute(
                "INSERT INTO task (kind, title, url, headers, created_at, file_path, file_accepts_ranges, work_dir, status, bytes)
                 VALUES ('file', 'b', 'https://example.com/b', '[]', 2, ?1, 1, ?2, 'done', 4096)",
                params![text("b.zip"),text("b.hsdl")],
            ).unwrap();
            let file = TaskId(3);
            tx.pragma_update(None, "user_version", 21).unwrap();
            tx.commit().unwrap();
            (media, file, unfinished)
        };
        {
            let mut store = Store::open(&path).unwrap();
            let tx = store.transaction().unwrap();
            let result = get(&tx, media).unwrap().unwrap().result.unwrap();
            assert_eq!(result.bytes, 4096);
            assert!(result.segment_bytes);
            assert_eq!(
                get(&tx, file).unwrap().unwrap().result,
                Some(Finished::files(4096))
            );
            assert!(get(&tx, unfinished).unwrap().unwrap().result.is_none());
            set_result(&tx, media, &Finished::files(3520)).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let result = get(&tx, media).unwrap().unwrap().result.unwrap();
        assert_eq!(result.bytes, 3520);
        assert!(!result.segment_bytes);
    }

    #[test]
    fn v21_migrates_v20_with_clipboard_monitor_default_false_and_replaces_sources() {
        let dir = scratch("v21");
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..20] {
                migration(&tx).unwrap();
            }
            tx.pragma_update(None, "user_version", 20).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        assert!(!settings(&tx).unwrap().clipboard_monitor);
        set_clipboard_monitor(&tx, true).unwrap();
        assert!(settings(&tx).unwrap().clipboard_monitor);
        set_clipboard_monitor(&tx, false).unwrap();
        assert!(!settings(&tx).unwrap().clipboard_monitor);
        assert!(
            tx.execute("UPDATE settings SET clipboard_monitor = 2", [])
                .is_err()
        );

        let file_task = TaskSpec {
            title: "pack.zip".to_owned(),
            url: Url::parse("https://cdn1.example/pack.zip?sig=old").unwrap(),
            headers: vec![("Referer".to_owned(), "https://example/dl".to_owned())],
            source_page: Some(Url::parse("https://example/dl").unwrap()),
            source_browser: None,
            kind: Kind::File(FileSpec {
                path: m("pack.zip"),
                expected: Expected {
                    length: Some(1024),
                    accepts_ranges: true,
                    etag: Some("\"v1\"".to_owned()),
                    etag_origin: Some("https://cdn1.example".to_owned()),
                    last_modified: None,
                    content_type: Some("application/zip".to_owned()),
                },
                chunk_size: None,
            }),
        };
        let fid = insert(&tx, &file_task, Some(&m("pack.zip.hsdl")), None, 100).unwrap();
        let new_url = Url::parse("https://cdn2.example/pack.zip?sig=new").unwrap();
        let new_headers = vec![("Cookie".to_owned(), "sid=fresh".to_owned())];
        let new_expected = Expected {
            length: Some(1024),
            accepts_ranges: true,
            etag: Some("\"v1\"".to_owned()),
            etag_origin: Some("https://cdn2.example".to_owned()),
            last_modified: Some("Wed, 01 Apr 2026 00:00:00 GMT".to_owned()),
            content_type: Some("application/zip".to_owned()),
        };
        let chunk = NonZeroU64::new(512);
        replace_file_source(&tx, fid, &new_url, &new_headers, &new_expected, chunk).unwrap();
        let loaded_file = get(&tx, fid).unwrap().unwrap();
        assert_eq!(loaded_file.spec.url, new_url);
        assert_eq!(loaded_file.spec.file().unwrap().chunk_size, chunk);
        assert_eq!(loaded_file.spec.headers, new_headers);
        assert_eq!(loaded_file.spec.file().unwrap().expected, new_expected);

        let hls_task = spec(OutputSpec::Mp4(m("stream.mp4")));
        let hid = insert(&tx, &hls_task, Some(&m("stream.hsdl")), None, 101).unwrap();
        let new_hls_url = Url::parse("https://cdn2.example/master.m3u8?sig=new").unwrap();
        replace_media_source(&tx, hid, &new_hls_url, &new_headers).unwrap();
        let loaded_hls = get(&tx, hid).unwrap().unwrap();
        assert_eq!(loaded_hls.spec.url, new_hls_url);
        assert_eq!(loaded_hls.spec.headers, new_headers);

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn v29_migrates_v28_and_persists_mkv_subtitles_and_media_summary() {
        let dir = scratch("v29");
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..28] {
                migration(&tx).unwrap();
            }
            tx.pragma_update(None, "user_version", 28).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let tx = store.transaction().unwrap();
        let mut mkv_task = spec(OutputSpec::Matroska(m("movie.mkv")));
        if let Kind::Hls(hls) = &mut mkv_task.kind {
            hls.subtitles = crate::SubtitleDelivery::Both;
            hls.live = false;
        }
        let id = insert(&tx, &mkv_task, Some(&m("movie.hsdl")), None, 200).unwrap();
        let loaded = get(&tx, id).unwrap().unwrap();
        let hls = loaded.spec.hls().unwrap();
        assert_eq!(hls.output, OutputSpec::Matroska(m("movie.mkv")));
        assert_eq!(hls.subtitles, crate::SubtitleDelivery::Both);

        let summary = crate::MediaSummary {
            container: Some("MKV".to_owned()),
            video: crate::TrackOutcome::Present {
                codec: "h264".to_owned(),
                width: Some(1920),
                height: Some(1080),
                sample_rate: None,
                channels: None,
                language: None,
            },
            audio: crate::TrackOutcome::Present {
                codec: "aac".to_owned(),
                width: None,
                height: None,
                sample_rate: Some(48000),
                channels: Some(2),
                language: Some("zh".to_owned()),
            },
            subtitle: crate::SubtitleOutcome::Produced {
                embedded_codec: Some("subrip".to_owned()),
                sidecar_format: Some("srt".to_owned()),
                language: Some("zh".to_owned()),
                cues: Some(12),
            },
            unpreserved: vec![crate::UnpreservedItem::DiscardedCues { count: 1 }],
            live_tails: Vec::new(),
            live_segments: Vec::new(),
            sidecar_files: vec![m("movie.zh.srt")],
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
            clip: None,
        };
        let finished = Finished {
            duration: Some(Duration::from_secs(60)),
            bytes: 123_456,
            segment_bytes: false,
            resolution: Some((1920, 1080)),
            media: Some(Box::new(summary.clone())),
        };
        set_result(&tx, id, &finished).unwrap();
        set_status(&tx, id, &Status::Done).unwrap();
        let after = get(&tx, id).unwrap().unwrap();
        assert_eq!(after.result.unwrap().media.as_deref(), Some(&summary));

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_v36_backfills_update_mode_and_creates_v35_backup() {
        let dir = std::env::temp_dir().join(format!("solen-v36-mig-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..35] {
                migration(&tx).unwrap();
            }
            tx.execute("UPDATE settings SET check_updates = 0 WHERE id = 1", [])
                .unwrap();
            tx.pragma_update(None, "user_version", 35).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 35).is_file(),
            "升级至 v36 前应自动生成 v35 备份"
        );
        let tx = store.transaction().unwrap();
        let read = settings(&tx).unwrap();
        assert_eq!(read.update_mode, UpdateMode::Manual);
        assert!(!read.check_updates);

        set_update_mode(&tx, UpdateMode::NotifyOnly).unwrap();
        let read = settings(&tx).unwrap();
        assert_eq!(read.update_mode, UpdateMode::NotifyOnly);
        assert!(read.check_updates);

        set_check_updates(&tx, true).unwrap();
        let read = settings(&tx).unwrap();
        assert_eq!(read.update_mode, UpdateMode::NotifyOnly);

        set_check_updates(&tx, false).unwrap();
        let read = settings(&tx).unwrap();
        assert_eq!(read.update_mode, UpdateMode::Manual);
        assert!(!read.check_updates);

        set_check_updates(&tx, true).unwrap();
        let read = settings(&tx).unwrap();
        assert_eq!(read.update_mode, UpdateMode::AutoPrepare);
        assert!(read.check_updates);

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_v37_adds_batch_proxy_and_creates_v36_backup() {
        let dir = std::env::temp_dir().join(format!("solen-v37-mig-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.sqlite");
        let legacy_folder = dir.join("downloads").to_string_lossy().into_owned();
        {
            let mut raw = Connection::open(&path).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..36] {
                migration(&tx).unwrap();
            }
            // 旧版 BatchSource::Plugin JSON（不含 source_browser / source_page 字段）
            tx.execute(
                "INSERT INTO batch (
                    title, source, phase, max_height, web_preference, audio_only,
                    folder, auto_categorize, naming_template, original_count, created_at, started_at, explicit_prefs
                 ) VALUES (
                    '旧插件批次',
                    '{\"kind\":\"plugin\",\"plugin_id\":\"hub\",\"source_name\":\"Hub\",\"account_id\":\"u1\"}',
                    'previewing', NULL, 'compatible', 0, ?1, 1, '', 1, 100, NULL, '{}'
                 )",
                params![legacy_folder],
            )
            .unwrap();
            tx.pragma_update(None, "user_version", 36).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 36).is_file(),
            "升级至 v37 前应自动生成 v36 备份"
        );
        let tx = store.transaction().unwrap();
        let batches = crate::batch_store::list_batches(&tx).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].proxy, crate::TaskProxy(None));
        assert_eq!(
            batches[0].source,
            crate::BatchSource::Plugin {
                plugin_id: "hub".to_owned(),
                source_name: "Hub".to_owned(),
                account_id: Some("u1".to_owned()),
                source_browser: None,
                source_page: None,
            }
        );

        let custom_proxy = crate::TaskProxy(Some(Proxy::Url(
            Url::parse("http://user:pass@127.0.0.1:8899").unwrap(),
        )));
        let mut new_batch = crate::Batch {
            id: crate::BatchId(0),
            title: "带代理插件批次".to_owned(),
            source: crate::BatchSource::Plugin {
                plugin_id: "hub".to_owned(),
                source_name: "Hub".to_owned(),
                account_id: Some("u1".to_owned()),
                source_browser: Some(crate::BrowserKind::Chrome),
                source_page: Some("https://hub.test/repo".to_owned()),
            },
            phase: crate::BatchPhase::Previewing,
            preferences: batches[0].preferences.clone(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: custom_proxy.clone(),
            original_count: 0,
            created_at: 200,
            started_at: None,
            items: Vec::new(),
        };
        let bid = crate::batch_store::insert_batch(&tx, &mut new_batch).unwrap();
        let loaded = crate::batch_store::get_batch(&tx, bid).unwrap().unwrap();
        assert_eq!(loaded.proxy, custom_proxy);
        assert_eq!(loaded.source, new_batch.source);

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn v37_to_v38_migration_creates_backup_persists_places_and_prunes_recent_after_7_days() {
        let dir = std::env::temp_dir().join(format!("solen-v37-to-v38-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.sqlite");

        {
            let mut conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            let tx = conn.transaction().unwrap();
            for step in &MIGRATIONS[..37] {
                step(&tx).unwrap();
            }
            tx.execute(
                "INSERT INTO plugin (id, state, source, path, version, slot, enabled, auto_update, permissions, settings, installed_at)
                 VALUES ('drive-p', 'installed', 'local', '/tmp/p', '1.0.0', 'v1', 1, 0, '[]', '{}', 100)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO plugin_account (plugin, account_id, name, is_default, state, logged_in_at)
                 VALUES ('drive-p', 'acct-a', 'A', 1, 'active', 100),
                        ('drive-p', 'acct-b', 'B', 0, 'active', 101)",
                [],
            )
            .unwrap();
            tx.pragma_update(None, "user_version", 37).unwrap();
            tx.commit().unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 37).is_file(),
            "升级至 v38 前应自动生成 tasks.sqlite.bak-v37 备份"
        );

        let tx = store.transaction().unwrap();
        // 跨账户固定同一路径互不覆盖
        let p_a = crate::places_store::upsert_pinned_place(
            &tx,
            &crate::NewPinnedPlace {
                plugin_id: "drive-p".to_owned(),
                account_id: Some("acct-a".to_owned()),
                target_kind: crate::PlaceTargetKind::Storage,
                root: Some("root1".to_owned()),
                path_or_target: "/films".to_owned(),
                title: "A 的影片".to_owned(),
                subtitle: Some("账户 A".to_owned()),
                icon_kind: crate::PlaceIconKind::Folder,
            },
            1_000,
        )
        .unwrap();
        let p_b = crate::places_store::upsert_pinned_place(
            &tx,
            &crate::NewPinnedPlace {
                plugin_id: "drive-p".to_owned(),
                account_id: Some("acct-b".to_owned()),
                target_kind: crate::PlaceTargetKind::Storage,
                root: Some("root1".to_owned()),
                path_or_target: "/films".to_owned(),
                title: "B 的影片".to_owned(),
                subtitle: None,
                icon_kind: crate::PlaceIconKind::Folder,
            },
            1_001,
        )
        .unwrap();
        assert_ne!(p_a.id, p_b.id);
        assert_eq!(
            crate::places_store::list_pinned_places(&tx).unwrap().len(),
            2
        );

        // 最近打开：重复打开刷新时间戳，超过 7 天自动清理，支持一键固定至常用
        let r_old = crate::places_store::record_recent_place(
            &tx,
            &crate::NewRecentPlace {
                plugin_id: "drive-p".to_owned(),
                target_kind: crate::PlaceTargetKind::Generic,
                root: None,
                path_or_target: "org/old-repo".to_owned(),
                title: "旧仓库".to_owned(),
                subtitle: None,
                icon_kind: crate::PlaceIconKind::Repo,
            },
            1_000,
        )
        .unwrap();
        let now_after_8_days = 1_000 + crate::RECENT_PLACE_TTL_SECS + 3600;
        let r_fresh = crate::places_store::record_recent_place(
            &tx,
            &crate::NewRecentPlace {
                plugin_id: "drive-p".to_owned(),
                target_kind: crate::PlaceTargetKind::Generic,
                root: None,
                path_or_target: "org/new-repo".to_owned(),
                title: "新仓库".to_owned(),
                subtitle: None,
                icon_kind: crate::PlaceIconKind::Repo,
            },
            now_after_8_days,
        )
        .unwrap();
        let recent_list = crate::places_store::list_recent_places(&tx, now_after_8_days).unwrap();
        assert_eq!(recent_list.len(), 1, "超过 7 天的最近打开记录应自动清理");
        assert_eq!(recent_list[0].id, r_fresh.id);
        assert_ne!(recent_list[0].id, r_old.id);

        // 重复打开刷新时间戳与标题
        let r_refreshed = crate::places_store::record_recent_place(
            &tx,
            &crate::NewRecentPlace {
                plugin_id: "drive-p".to_owned(),
                target_kind: crate::PlaceTargetKind::Generic,
                root: None,
                path_or_target: "org/new-repo".to_owned(),
                title: "新仓库（已刷新）".to_owned(),
                subtitle: None,
                icon_kind: crate::PlaceIconKind::Repo,
            },
            now_after_8_days + 60,
        )
        .unwrap();
        assert_eq!(r_refreshed.id, r_fresh.id);
        assert_eq!(r_refreshed.title, "新仓库（已刷新）");
        assert_eq!(r_refreshed.opened_at, now_after_8_days + 60);

        // 一键固定最近打开至常用（公开位置 account_id IS NULL，受外键 MATCH SIMPLE 放行）
        let promoted =
            crate::places_store::pin_recent_place(&tx, r_refreshed.id, now_after_8_days + 120)
                .unwrap();
        assert_eq!(promoted.path_or_target, "org/new-repo");
        assert_eq!(
            crate::places_store::list_pinned_places(&tx).unwrap().len(),
            3
        );

        // 退出登录 acct-a 时，外键级联自动清除 acct-a 专属固定位置，保留 acct-b 与公开固定位置
        tx.execute(
            "DELETE FROM plugin_account WHERE plugin = 'drive-p' AND account_id = 'acct-a'",
            [],
        )
        .unwrap();
        let after_logout = crate::places_store::list_pinned_places(&tx).unwrap();
        assert_eq!(after_logout.len(), 2);
        assert!(
            after_logout
                .iter()
                .all(|p| p.account_id.as_deref() != Some("acct-a"))
        );

        // 卸载插件（删除 plugin 行）外键级联清理全部剩余 pinned_place 与 recent_place
        tx.execute("DELETE FROM plugin WHERE id = 'drive-p'", [])
            .unwrap();
        assert!(
            crate::places_store::list_pinned_places(&tx)
                .unwrap()
                .is_empty()
        );
        assert!(
            crate::places_store::list_recent_places(&tx, now_after_8_days + 120)
                .unwrap()
                .is_empty()
        );

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_v39_adds_hls_clip_and_failure_detail_with_v38_backup() {
        let dir = scratch("v39");
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..38] {
                migration(&tx).unwrap();
            }
            tx.pragma_update(None, "user_version", 38).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 38).is_file(),
            "升级至 v39 前应自动生成 v38 备份"
        );
        let tx = store.transaction().unwrap();

        let mut clipped = spec(OutputSpec::Mp4(m("clip.mp4")));
        if let Kind::Hls(hls) = &mut clipped.kind {
            hls.live = false;
            hls.clip = Some(crate::ClipRange {
                start: Duration::from_millis(3_000),
                end: Some(Duration::from_millis(7_000)),
            });
        }
        let id = insert(&tx, &clipped, Some(&m("clip.hsdl")), None, 300).unwrap();
        let loaded = get(&tx, id).unwrap().unwrap();
        assert_eq!(
            loaded.spec.hls().unwrap().clip,
            Some(crate::ClipRange {
                start: Duration::from_millis(3_000),
                end: Some(Duration::from_millis(7_000)),
            })
        );

        let failure = crate::Failure::with_detail(
            crate::FailureKind::Status(404),
            crate::FailureDetail::Http {
                url: "https://cdn.example/video.m3u8".to_owned(),
                http: crate::HttpFailureDetail::Status { code: 404 },
            },
        );
        set_status(&tx, id, &Status::Failed(failure.clone())).unwrap();
        let failed = get(&tx, id).unwrap().unwrap();
        let Status::Failed(restored) = failed.status else {
            panic!("应恢复为失败状态");
        };
        assert_eq!(restored.detail, failure.detail);
        assert!(restored.text(crate::Language::English).contains("HTTP 404"));
        assert!(
            restored
                .text(crate::Language::Hant)
                .contains("HTTP 狀態 404")
        );

        // 直播不允许设置裁切区间，end 必须严格大于 start
        let mut live_clip = spec(OutputSpec::Mp4(m("live.mp4")));
        if let Kind::Hls(hls) = &mut live_clip.kind {
            hls.live = true;
            hls.clip = Some(crate::ClipRange {
                start: Duration::from_secs(1),
                end: Some(Duration::from_secs(5)),
            });
        }
        assert!(insert(&tx, &live_clip, Some(&m("live.hsdl")), None, 301).is_err());

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_v40_adds_live_options_and_flv_live_with_v39_backup() {
        let dir = scratch("v40");
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..39] {
                migration(&tx).unwrap();
            }
            tx.pragma_update(None, "user_version", 39).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 39).is_file(),
            "升级至 v40 前应自动生成 v39 备份"
        );
        let tx = store.transaction().unwrap();

        // 1. HLS 直播「只下当前滑窗」采用 WindowStart + max_duration 持久化往返
        let mut dvr = spec(OutputSpec::Mp4(m("dvr-live.mp4")));
        if let Kind::Hls(hls) = &mut dvr.kind {
            hls.live = true;
            hls.live_options = crate::LiveRecordOptions::current_window(Duration::from_secs(900));
        }
        let dvr_id = insert(&tx, &dvr, Some(&m("dvr-live.hsdl")), None, 400).unwrap();
        let dvr_loaded = get(&tx, dvr_id).unwrap().unwrap();
        assert_eq!(
            dvr_loaded.spec.hls().unwrap().live_options,
            crate::LiveRecordOptions {
                start: crate::LiveStartMode::WindowStart,
                max_duration_secs: Some(900),
            }
        );

        // 2. HTTP-FLV 直播规格与分段清单持久化往返
        let flv_spec = TaskSpec {
            title: "直播间".into(),
            url: "https://live.example.com/room/1.flv".parse().unwrap(),
            headers: vec![("Referer".into(), "https://live.example.com/".into())],
            source_page: Some("https://live.example.com/room/1".parse().unwrap()),
            source_browser: None,
            kind: Kind::FlvLive(crate::FlvLiveSpec {
                path: m("直播间.mkv"),
                container: crate::FlvLiveContainer::Matroska,
                max_duration_secs: Some(3600),
            }),
        };
        let flv_id = insert(&tx, &flv_spec, Some(&m("直播间.hsdl")), None, 401).unwrap();
        let segs = vec![
            crate::FlvLiveSegment {
                index: 1,
                path: m("直播间-part-001.mkv"),
                duration_ms: 120_000,
                bytes: 5_000_000,
                split_reason: Some("network".into()),
            },
            crate::FlvLiveSegment {
                index: 2,
                path: m("直播间-part-002.mkv"),
                duration_ms: 95_000,
                bytes: 4_100_000,
                split_reason: Some("stopped".into()),
            },
        ];
        set_flv_segments(&tx, flv_id, &segs).unwrap();
        let flv_loaded = get(&tx, flv_id).unwrap().unwrap();
        assert!(flv_loaded.spec.is_live());
        assert_eq!(flv_loaded.spec, flv_spec);
        assert_eq!(flv_loaded.flv_segments, segs);

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_v41_adds_required_track_languages_with_v40_backup() {
        let dir = scratch("v41");
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..40] {
                migration(&tx).unwrap();
            }
            tx.pragma_update(None, "user_version", 40).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 40).is_file(),
            "升级至 v41 前应自动生成 v40 备份"
        );
        let tx = store.transaction().unwrap();
        let initial = settings(&tx).unwrap();
        assert!(initial.required_audio_languages.is_empty());
        assert!(initial.required_subtitle_languages.is_empty());

        let audio_langs = vec!["zh".to_owned(), "ja".to_owned()];
        let sub_langs = vec!["zh-Hans".to_owned(), "en".to_owned()];
        set_required_audio_languages(&tx, &audio_langs).unwrap();
        set_required_subtitle_languages(&tx, &sub_langs).unwrap();
        let loaded = settings(&tx).unwrap();
        assert_eq!(loaded.required_audio_languages, audio_langs);
        assert_eq!(loaded.required_subtitle_languages, sub_langs);

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_v42_adds_web_subtitles_with_v41_backup() {
        let dir = scratch("v42");
        let path = dir.join("tasks.sqlite");
        {
            let mut raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "foreign_keys", true).unwrap();
            let tx = raw.transaction().unwrap();
            for migration in &MIGRATIONS[..41] {
                migration(&tx).unwrap();
            }
            tx.pragma_update(None, "user_version", 41).unwrap();
            tx.commit().unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        assert!(
            backup_file_path(&path, 41).is_file(),
            "升级至 v42 前应自动生成 v41 备份"
        );
        let tx = store.transaction().unwrap();
        let pending = NewPending {
            title: "sub-web",
            url: &"https://www.youtube.com/watch?v=B1r1grQiLdk"
                .parse()
                .unwrap(),
            headers: &[],
            folder: &m("out"),
            auto_categorize: false,
            source_page: None,
            source_browser: None,
            torrent: None,
            plugin_account: None,
        };
        let id = insert_pending(&tx, &pending, 500).unwrap();
        let mut spec = web_spec(Some("137"), Some("140"));
        if let Kind::Web(web) = &mut spec.kind {
            web.subtitles = vec![
                crate::WebSubtitleSpec {
                    language: "en".to_owned(),
                    name: Some("English".to_owned()),
                    auto: false,
                },
                crate::WebSubtitleSpec {
                    language: "es".to_owned(),
                    name: Some("Spanish".to_owned()),
                    auto: false,
                },
            ];
            web.subtitle_delivery = crate::SubtitleDelivery::Both;
        }
        settle(&tx, id, &spec, Some(&m("节目.mp4.hsdl")), None).unwrap();
        let loaded = get(&tx, id).unwrap().unwrap();
        let web = loaded.spec.web().unwrap();
        assert_eq!(web.subtitles.len(), 2);
        assert_eq!(web.subtitles[0].language, "en");
        assert_eq!(web.subtitles[1].language, "es");
        assert_eq!(web.subtitle_delivery, crate::SubtitleDelivery::Both);

        // 非 web 任务写入 web_subtitles 须被 CHECK 约束拒绝
        let bad = tx.execute(
            "INSERT INTO task (kind, title, url, headers, file_path, file_accepts_ranges, work_dir, status, created_at, web_subtitles)
             VALUES ('file', 'a.bin', 'https://a.example/a.bin', '[]', '/m/a.bin', 1, '/m/a.bin.hsdl', 'paused', 501, '[]')",
            [],
        );
        assert!(bad.is_err());

        drop(tx);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
