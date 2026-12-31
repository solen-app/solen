//! 协议第 3 版 `provides.video` 与 `provides.torrent` 同构多源实例管理、
//! 并发超时与熔断调度、跨源影视合并/自动切线/追更、磁力 `infohash` 去重双入口、
//! 跨源流式聚合搜索、搜索历史与隔离收藏服务层。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hs_m3u8_core::Url;
use solen_plugin::{
    Op, PROTOCOL_V3, PluginError, Runner, TorrentFileEntry, TorrentSearchQuery,
    ValidateInstanceOutput, VideoBrowseQuery, VideoCategory, VideoLine,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::resolve::proxy_url_for;
use super::{Event, Handle, Shared, unix_now};
use crate::places::PlaceDownloadItem;
use crate::video::{
    BatchImportFormat, BatchImportItemStatus, BatchImportPreview, BatchImportPreviewItem,
    CrossSourceSearchChunk, DEFAULT_INSTANCE_TIMEOUT_MS, FollowUpdateItem, FollowedWork,
    InstanceCatalogMeta, InstanceContractKind, IsolatedFavorite, MergedTorrentItem,
    MergedVideoWork, MergedWorkDetail, NewIsolatedFavorite, NewPluginInstance, PluginInstance,
    ResolvedEpisodePlayable, SearchHistoryItem, SourceQueryState, SourceQueryStatus,
    TorrentFilesResult, TorrentSearchAggregate, TorrentSourceHit, UpdatePluginInstance,
    VIDEO_CATALOG_CACHE_TTL_SECS, VideoBrowseResult, VideoSearchPageResult, VideoSourceLineGroup,
    VideoUiPrefs, WorkSourceRef, build_clean_magnet_uri, merge_torrent_hits, merge_video_works,
    normalize_instance_url, parse_batch_import_input, video_source_key,
};
use crate::{Error, TaskId, video_store};

static INSTANCE_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn next_instance_id(contract: InstanceContractKind) -> String {
    let seq = INSTANCE_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let now_ms = unix_now_ms();
    let prefix = match contract {
        InstanceContractKind::Video => "vid",
        InstanceContractKind::Torrent => "tor",
    };
    format!("{prefix}-{now_ms}-{seq}")
}

fn plugin_err_to_app(err: PluginError) -> Error {
    Error::InvalidInput(err.to_string())
}

fn sanitize_timeout_reason(err: &PluginError, timeout_ms: u64) -> SourceQueryState {
    match err {
        PluginError::TimedOut(_) => SourceQueryState::TimedOut { timeout_ms },
        other => SourceQueryState::Failed {
            message: other.to_string(),
        },
    }
}

/// 区分远端节点真实故障与本地取消/本地槽位排队拥塞/同进程连带复位：
/// 仅远端节点自身错误或超时计入熔断连续失败计数，绝不因本地取消、排队或连带重启误熔断健康实例。
fn should_record_instance_failure(err: &PluginError) -> bool {
    match err {
        PluginError::Cancelled | PluginError::Replacing | PluginError::CollateralReset(_) => false,
        PluginError::Other(msg) if msg == solen_plugin::LOCAL_SLOT_BUSY_REASON => false,
        _ => true,
    }
}

#[derive(Clone, Copy)]
struct InstanceAccessPolicy {
    now_ms: i64,
    allow_adult: bool,
    allow_half_open: bool,
}

struct CrossSourceSearchRequest {
    query: String,
    include_video: bool,
    include_torrent: bool,
    include_adult: bool,
    only_instance_id: Option<String>,
}

/// 解析目标来源（有显式实例或无实例直连的插件源）。
#[derive(Clone)]
struct ResolvedTarget {
    plugin_id: String,
    instance: Option<PluginInstance>,
    source_name: String,
    contract: InstanceContractKind,
    runner: Arc<Runner>,
    proxy: Option<Url>,
}

impl Handle {
    // -----------------------------------------------------------------------
    // 同构多源实例管理（video 与 torrent 100% 共用）
    // -----------------------------------------------------------------------

    /// 列出已保存的同构多源实例（`contract` 为 `None` 时返回 `video` + `torrent` 全部）。
    pub fn list_plugin_instances(
        &self,
        contract: Option<InstanceContractKind>,
    ) -> Result<Vec<PluginInstance>, Error> {
        self.shared
            .write(|tx| video_store::list_instances(tx, contract))
    }

    /// 手动添加单条同构多源实例。
    pub fn add_plugin_instance(&self, input: NewPluginInstance) -> Result<PluginInstance, Error> {
        let runner = self
            .shared
            .ensure_contract_plugin(&input.plugin_id, input.contract)?;
        let spec = Shared::instances_spec_for(&runner, input.contract);
        crate::video::validate_instance_fields_against_spec(&input.fields, spec.as_ref())
            .map_err(Error::InvalidInput)?;
        if input.name.trim().is_empty() || input.name.chars().any(char::is_control) {
            return Err(Error::InvalidInput(
                "实例名称不能为空且不可包含控制字符".to_owned(),
            ));
        }
        let id = next_instance_id(input.contract);
        let now = unix_now();
        let inst = self
            .shared
            .write(|tx| video_store::insert_instance(tx, &id, &input, now))?;
        self.shared.invalidate_video_catalog_cache();
        self.shared.events.send(Event::VideoStateChanged);
        Ok(inst)
    }

    /// 更新指定实例的名称、字段、启停或成人标记（同步校验字段契约并清除该实例的持久化分类缓存）。
    pub fn update_plugin_instance(
        &self,
        input: UpdatePluginInstance,
    ) -> Result<PluginInstance, Error> {
        if let Some(ref new_fields) = input.fields {
            let existing = self
                .shared
                .write(|tx| video_store::get_instance(tx, &input.id))?
                .ok_or_else(|| Error::InvalidInput(format!("实例 {} 不存在", input.id)))?;
            if let Ok(runner) = self
                .shared
                .ensure_contract_plugin(&existing.plugin_id, existing.contract)
            {
                let spec = Shared::instances_spec_for(&runner, existing.contract);
                crate::video::validate_instance_fields_against_spec(new_fields, spec.as_ref())
                    .map_err(Error::InvalidInput)?;
            }
        }
        let now = unix_now();
        let inst = self
            .shared
            .write(|tx| video_store::update_instance(tx, &input, now))?;
        self.shared.invalidate_video_catalog_cache();
        self.shared.events.send(Event::VideoStateChanged);
        Ok(inst)
    }

    /// 删除指定多源实例。
    pub fn delete_plugin_instance(&self, id: &str) -> Result<bool, Error> {
        let deleted = self
            .shared
            .write(|tx| video_store::delete_instance(tx, id))?;
        if deleted {
            self.shared.invalidate_video_catalog_cache();
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(deleted)
    }

    /// 重置指定实例的熔断冷却与连续失败计数。
    pub fn reset_plugin_instance_circuit(&self, id: &str) -> Result<bool, Error> {
        let now = unix_now();
        let changed = self
            .shared
            .write(|tx| video_store::reset_instance_circuit(tx, id, now))?;
        if changed {
            self.shared.invalidate_video_catalog_cache();
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(changed)
    }

    /// 并发探活指定契约（或全部）已启用实例，刷新毫秒延迟与熔断状态。
    pub fn probe_plugin_instances(
        &self,
        contract: Option<InstanceContractKind>,
    ) -> JoinHandle<Result<Vec<SourceQueryStatus>, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.probe_plugin_instances(contract).await })
    }

    /// 批量导入阶段一：解析粘贴的多行/JSON 文本，按规范化主 URL 去重并并发调用 `validate_instance` 探活测速。
    pub fn preview_batch_import_instances(
        &self,
        plugin_id: &str,
        contract: InstanceContractKind,
        raw_text: &str,
        format: BatchImportFormat,
    ) -> JoinHandle<Result<BatchImportPreview, Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        let raw_text = raw_text.to_owned();
        self.runtime().spawn(async move {
            shared
                .preview_batch_import_instances(&plugin_id, contract, &raw_text, format)
                .await
        })
    }

    /// 批量导入阶段二：在 SQLite 写事务内重新去重与校验字段，仅将有效且未重复的 `Ok` 条目落库。
    pub fn commit_batch_import_instances(
        &self,
        preview: BatchImportPreview,
    ) -> Result<Vec<PluginInstance>, Error> {
        let Some(contract) = preview.contract else {
            return Err(Error::InvalidInput("批量导入预览缺少契约类型".to_owned()));
        };
        let runner = self
            .shared
            .ensure_contract_plugin(&preview.plugin_id, contract)?;
        let spec = Shared::instances_spec_for(&runner, contract);
        let now = unix_now();
        let inserted = self.shared.write(|tx| {
            let mut known_urls: BTreeSet<String> = video_store::list_instances(tx, Some(contract))?
                .into_iter()
                .filter(|inst| inst.plugin_id == preview.plugin_id)
                .filter_map(|inst| inst.primary_url().and_then(|u| normalize_instance_url(&u)))
                .collect();
            let mut out = Vec::new();
            for item in &preview.items {
                if let BatchImportItemStatus::Ok { name, latency_ms } = &item.status {
                    let clean_name = name.trim();
                    if clean_name.is_empty() || clean_name.chars().any(char::is_control) {
                        continue;
                    }
                    if crate::video::validate_instance_fields_against_spec(
                        &item.fields,
                        spec.as_ref(),
                    )
                    .is_err()
                    {
                        continue;
                    }
                    if let Some(norm) = item.normalized_url.clone().or_else(|| {
                        crate::video::extract_primary_url_from_fields(&item.fields)
                            .and_then(|u| normalize_instance_url(&u))
                    }) && !known_urls.insert(norm)
                    {
                        continue;
                    }
                    let id = next_instance_id(contract);
                    let inst = video_store::insert_instance(
                        tx,
                        &id,
                        &NewPluginInstance {
                            plugin_id: preview.plugin_id.clone(),
                            contract,
                            name: clean_name.to_owned(),
                            fields: item.fields.clone(),
                            enabled: true,
                            is_adult: item.is_adult,
                        },
                        now,
                    )?;
                    video_store::record_instance_success(tx, &inst.id, *latency_ms, now)?;
                    let reloaded = video_store::get_instance(tx, &inst.id)?.unwrap_or(inst);
                    out.push(reloaded);
                }
            }
            Ok(out)
        })?;
        if !inserted.is_empty() {
            self.shared.invalidate_video_catalog_cache();
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(inserted)
    }

    // -----------------------------------------------------------------------
    // 影视聚合浏览、详情、自动切源、拆开合并与追更
    // -----------------------------------------------------------------------

    /// 读取持久化的影视功能区界面偏好（上次选中主片源与 18+ 内容显隐开关）。
    pub fn get_video_ui_prefs(&self) -> Result<VideoUiPrefs, Error> {
        self.shared.write(video_store::get_video_ui_prefs)
    }

    /// 更新并持久化影视功能区界面偏好。
    pub fn set_video_ui_prefs(
        &self,
        selected_instance_id: Option<String>,
        show_adult: bool,
    ) -> Result<(), Error> {
        self.shared.write(|tx| {
            video_store::set_video_ui_prefs(tx, selected_instance_id.as_deref(), show_adult)
        })
    }

    /// 同步读取 SQLite 中已持久化的各片源分类目录元数据（毫秒级，不发任何网络请求）。
    pub fn cached_video_catalog_metas(
        &self,
        include_adult: bool,
    ) -> Result<Vec<InstanceCatalogMeta>, Error> {
        self.shared.cached_video_catalog_metas(include_adult)
    }

    /// 仅针对单个片源实例按需拉取并持久化其原生分类目录（不向其余未选中片源发请求）。
    pub fn refresh_video_catalog_meta_for_instance(
        &self,
        instance_id: String,
        force_refresh: bool,
    ) -> JoinHandle<Result<Option<InstanceCatalogMeta>, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            shared
                .refresh_video_catalog_meta_for_instance(&instance_id, force_refresh)
                .await
        })
    }

    /// 跨健康非成人影视源拉取分类列表（去重兼容接口）。
    pub fn video_categories(&self) -> JoinHandle<Result<Vec<VideoCategory>, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.video_categories().await })
    }

    /// 按 `(plugin_id, instance_id)` 独立拉取并缓存每个健康非成人影视源的原生分类树与筛选器能力。
    pub fn video_catalog_metas(
        &self,
        force_refresh: bool,
    ) -> JoinHandle<Result<Vec<InstanceCatalogMeta>, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.video_catalog_metas(force_refresh).await })
    }

    /// 跨健康非成人影视源并发聚合浏览（兼容默认调用；支持多源续页游标返回）。
    pub fn video_browse(
        &self,
        query: VideoBrowseQuery,
        only_instance_id: Option<String>,
    ) -> JoinHandle<Result<VideoBrowseResult, Error>> {
        self.video_browse_fanout(query, BTreeMap::new(), BTreeMap::new(), only_instance_id)
    }

    /// 按实例精准扇出分类 ID 与分页游标的跨源并发浏览（默认隐藏成人源）。
    pub fn video_browse_fanout(
        &self,
        query: VideoBrowseQuery,
        per_source_categories: BTreeMap<String, String>,
        per_source_cursors: BTreeMap<String, String>,
        only_instance_id: Option<String>,
    ) -> JoinHandle<Result<VideoBrowseResult, Error>> {
        self.video_browse_fanout_with_options(
            query,
            per_source_categories,
            per_source_cursors,
            only_instance_id,
            false,
        )
    }

    /// 按实例精准扇出分类 ID、分页游标与 `include_adult` 开关的影视浏览（单片源切入自动支持半开恢复）。
    pub fn video_browse_fanout_with_options(
        &self,
        query: VideoBrowseQuery,
        per_source_categories: BTreeMap<String, String>,
        per_source_cursors: BTreeMap<String, String>,
        only_instance_id: Option<String>,
        include_adult: bool,
    ) -> JoinHandle<Result<VideoBrowseResult, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            shared
                .video_browse_fanout(
                    query,
                    per_source_categories,
                    per_source_cursors,
                    only_instance_id.as_deref(),
                    include_adult,
                )
                .await
        })
    }

    /// 影视页内即时搜索（支持全源或单片源及多源分页续页）。
    pub fn video_search_page(
        &self,
        query: String,
        per_source_cursors: BTreeMap<String, String>,
        only_instance_id: Option<String>,
    ) -> JoinHandle<Result<VideoSearchPageResult, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            shared
                .video_search_page(&query, per_source_cursors, only_instance_id.as_deref())
                .await
        })
    }

    /// 跨已对齐来源并发聚合影视作品完整详情与多线路分集。
    pub fn video_work_detail(
        &self,
        work: MergedVideoWork,
    ) -> JoinHandle<Result<MergedWorkDetail, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.video_work_detail(work).await })
    }

    /// 解析影视分集并支持按「同实例其他线路 → 其他已合并实例同一集」自动故障切换。
    pub fn video_resolve_with_failover(
        &self,
        detail: MergedWorkDetail,
        preferred_instance_id: String,
        preferred_line_id: String,
        episode_id: String,
        episode_name: String,
    ) -> JoinHandle<Result<ResolvedEpisodePlayable, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            shared
                .video_resolve_with_failover(
                    &detail,
                    &preferred_instance_id,
                    &preferred_line_id,
                    &episode_id,
                    &episode_name,
                )
                .await
        })
    }

    /// 将影视分集安全隔离入队（支持自动切线，绝不透传其他插件账号/Cookie/Token）。
    pub fn enqueue_video_episode(
        &self,
        detail: MergedWorkDetail,
        preferred_instance_id: String,
        preferred_line_id: String,
        episode_id: String,
        episode_name: String,
        folder: Option<PathBuf>,
    ) -> JoinHandle<Result<(TaskId, ResolvedEpisodePlayable), Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let resolved = shared
                .video_resolve_with_failover(
                    &detail,
                    &preferred_instance_id,
                    &preferred_line_id,
                    &episode_id,
                    &episode_name,
                )
                .await?;
            let title = format!("{} - {}", detail.work.title, resolved.episode_name);
            // 严格跨源隔离：剥离任何私有凭据头（Cookie / Authorization / API Key 等），仅保留必要防盗链头
            let safe_headers = crate::video::sanitize_video_resolve_headers(&resolved.headers);
            let item = PlaceDownloadItem::Direct {
                title: Some(title),
                url: resolved.url.clone(),
                headers: safe_headers,
                expected_checksum: None,
            };
            // 严格跨源隔离：plugin_id = None, account_id = None，单次 resolve 敏感头自动落纯内存
            let ids = shared
                .enqueue_place_items(None, None, vec![item], folder, true)
                .await?;
            let task_id = ids
                .into_iter()
                .next()
                .ok_or_else(|| Error::InvalidInput("未能创建分集下载任务".to_owned()))?;
            Ok((task_id, resolved))
        })
    }

    /// 读取已持久化的手动拆开合并键集合（供 `⌘K` 与海报墙共用）。
    pub fn list_video_merge_splits(&self) -> Result<BTreeSet<String>, Error> {
        self.shared.write(video_store::list_merge_splits)
    }

    /// 持久化手动拆开某部合并作品中的指定来源（或多个来源）。
    pub fn split_merged_video_work(&self, sources: &[WorkSourceRef]) -> Result<(), Error> {
        let now = unix_now();
        self.shared.write(|tx| {
            for src in sources {
                video_store::add_merge_split(tx, &src.split_key(), now)?;
            }
            Ok(())
        })?;
        self.shared.events.send(Event::VideoStateChanged);
        Ok(())
    }

    /// 恢复某来源参与自动合并。
    pub fn unsplit_merged_video_work(&self, source: &WorkSourceRef) -> Result<bool, Error> {
        let removed = self
            .shared
            .write(|tx| video_store::remove_merge_split(tx, &source.split_key()))?;
        if removed {
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(removed)
    }

    /// 列出全部「★ 追更」作品。
    pub fn list_followed_works(&self) -> Result<Vec<FollowedWork>, Error> {
        self.shared.write(video_store::list_followed_works)
    }

    /// 切换作品的「★ 追更」状态，返回切换后是否处于追更中。
    pub fn toggle_follow_work(
        &self,
        work: &MergedVideoWork,
        known_episodes: Vec<String>,
        auto_enqueue: bool,
    ) -> Result<bool, Error> {
        let now = unix_now();
        let following = self.shared.write(|tx| {
            let existing = video_store::list_followed_keys(tx)?;
            if existing.contains(&work.merge_key) {
                video_store::delete_followed_work(tx, &work.merge_key)?;
                Ok(false)
            } else {
                video_store::upsert_followed_work(
                    tx,
                    &FollowedWork {
                        merge_key: work.merge_key.clone(),
                        title: work.title.clone(),
                        year: work.year,
                        kind: work.kind.clone(),
                        poster: work.poster.clone(),
                        identities: work.identities.clone(),
                        sources: work.sources.clone(),
                        known_episodes,
                        new_episodes_count: 0,
                        auto_enqueue,
                        last_checked_at: Some(now),
                        created_at: now,
                    },
                )?;
                Ok(true)
            }
        })?;
        self.shared.events.send(Event::VideoStateChanged);
        Ok(following)
    }

    /// 将指定追更作品的新集提醒计数清零（用户打开详情页查看后调用）。
    pub fn mark_followed_work_seen(&self, merge_key: &str) -> Result<bool, Error> {
        let changed = self
            .shared
            .write(|tx| video_store::mark_followed_work_seen(tx, merge_key))?;
        if changed {
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(changed)
    }

    /// 巡检全部追更作品的最新剧集，增量比对新集并可选自动入队。
    pub fn check_followed_works_updates(
        &self,
        folder: Option<PathBuf>,
    ) -> JoinHandle<Result<Vec<FollowUpdateItem>, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.check_followed_works_updates(folder).await })
    }

    // -----------------------------------------------------------------------
    // 磁力搜索、infohash 去重、文件列表与双入口联动
    // -----------------------------------------------------------------------

    /// 跨所有健康非成人磁力源并发搜索并按 `infohash` 去重合并。
    pub fn torrent_search_aggregate(
        &self,
        query: TorrentSearchQuery,
    ) -> JoinHandle<Result<TorrentSearchAggregate, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.torrent_search_aggregate(query).await })
    }

    /// 影视作品详情页自动关联检索高清磁力源（优先 IMDb ID，否则片名 + 年份，`infohash` 去重）。
    pub fn torrent_search_for_work(
        &self,
        work: MergedVideoWork,
    ) -> JoinHandle<Result<TorrentSearchAggregate, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            let q = if let Some(imdb) = work
                .identities
                .imdb
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                imdb.to_owned()
            } else if let Some(year) = work.year {
                format!("{} {year}", work.title.trim())
            } else {
                work.title.trim().to_owned()
            };
            shared
                .torrent_search_aggregate(TorrentSearchQuery {
                    q,
                    category: None,
                    sort: Some("seeders".to_owned()),
                    cursor: None,
                })
                .await
        })
    }

    /// 查询磁力种子的文件清单（遍历命中该种子的支持 `files` 能力的源）。
    pub fn torrent_source_files(
        &self,
        item: MergedTorrentItem,
    ) -> JoinHandle<Result<TorrentFilesResult, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.torrent_source_files(item).await })
    }

    /// 将去重后的磁力条目以严格隔离的标准磁力 URI 加入本地 BT 队列（零私有凭据透传）。
    pub fn enqueue_merged_torrent(
        &self,
        item: MergedTorrentItem,
        folder: Option<PathBuf>,
        sequential_for_stream: bool,
    ) -> JoinHandle<Result<TaskId, Error>> {
        let handle = self.clone();
        self.runtime().spawn(async move {
            let norm_hash = solen_plugin::normalize_infohash(&item.infohash)
                .ok_or_else(|| Error::InvalidInput("磁力 infohash 格式无效".to_owned()))?;
            let magnet = build_clean_magnet_uri(&norm_hash, &item.name);
            let url = Url::parse(&magnet)
                .map_err(|err| Error::InvalidInput(format!("构造磁力链接失败：{err}")))?;
            let base_folder = match folder {
                Some(f) if f.is_absolute() => f,
                Some(f) => return Err(Error::RelativeFolder(f)),
                None => handle
                    .shared
                    .settings()?
                    .folder
                    .ok_or_else(|| Error::InvalidInput("未配置默认保存目录".to_owned()))?,
            };
            let now = unix_now();
            let intake = crate::Intake {
                url,
                headers: Vec::new(),
                post_body: None,
                folder: base_folder,
            };
            let task = handle.shared.add(intake, now).await?;
            let task_id = task.id;
            if sequential_for_stream {
                let _ = handle.set_torrent_options(task_id, Some(true), Some(true));
            }
            Ok(task_id)
        })
    }

    // -----------------------------------------------------------------------
    // `⌘K` 跨源并发流式聚合搜索（影视 + 磁力）
    // -----------------------------------------------------------------------

    /// 启动跨源流式并发搜索（`18+` 过滤与持久化影视界面偏好 `video_ui_prefs.show_adult` 严格对齐）。
    pub fn start_cross_source_search(
        &self,
        query: String,
        include_video: bool,
        include_torrent: bool,
    ) -> (
        mpsc::UnboundedReceiver<CrossSourceSearchChunk>,
        CancellationToken,
    ) {
        let show_adult = self
            .shared
            .write(video_store::get_video_ui_prefs)
            .map(|p| p.show_adult)
            .unwrap_or(false);
        self.start_cross_source_search_scoped(
            query,
            include_video,
            include_torrent,
            show_adult,
            None,
        )
    }

    /// 启动带 `include_adult` 与可选单片源限定范围的跨源流式并发搜索（随到随显，取消旧词立停）。
    pub fn start_cross_source_search_scoped(
        &self,
        query: String,
        include_video: bool,
        include_torrent: bool,
        include_adult: bool,
        only_instance_id: Option<String>,
    ) -> (
        mpsc::UnboundedReceiver<CrossSourceSearchChunk>,
        CancellationToken,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let shared = self.shared.clone();
        let cancel_bg = cancel.clone();
        let request = CrossSourceSearchRequest {
            query,
            include_video,
            include_torrent,
            include_adult,
            only_instance_id,
        };
        self.runtime().spawn(async move {
            shared.run_cross_source_search(request, tx, cancel_bg).await;
        });
        (rx, cancel)
    }

    // -----------------------------------------------------------------------
    // 搜索历史与按来源/实例/账号严格隔离的收藏
    // -----------------------------------------------------------------------

    pub fn search_history_enabled(&self) -> Result<bool, Error> {
        self.shared.write(video_store::search_history_enabled)
    }

    pub fn set_search_history_enabled(&self, enabled: bool) -> Result<(), Error> {
        self.shared
            .write(|tx| video_store::set_search_history_enabled(tx, enabled))?;
        self.shared.events.send(Event::VideoStateChanged);
        Ok(())
    }

    pub fn list_search_history(&self, limit: usize) -> Result<Vec<SearchHistoryItem>, Error> {
        self.shared
            .write(|tx| video_store::list_search_history(tx, limit))
    }

    pub fn record_search_history(
        &self,
        query: &str,
        scope: &str,
    ) -> Result<Option<SearchHistoryItem>, Error> {
        let now = unix_now();
        let item = self
            .shared
            .write(|tx| video_store::record_search_history(tx, query, scope, now))?;
        if item.is_some() {
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(item)
    }

    pub fn delete_search_history_item(&self, id: i64) -> Result<bool, Error> {
        let deleted = self
            .shared
            .write(|tx| video_store::delete_search_history_item(tx, id))?;
        if deleted {
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(deleted)
    }

    pub fn clear_search_history(&self) -> Result<usize, Error> {
        let cleared = self.shared.write(video_store::clear_search_history)?;
        if cleared > 0 {
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(cleared)
    }

    pub fn list_isolated_favorites(
        &self,
        contract: Option<&str>,
        plugin_id: Option<&str>,
        instance_id: Option<&str>,
        account_id: Option<&str>,
    ) -> Result<Vec<IsolatedFavorite>, Error> {
        self.shared.write(|tx| {
            video_store::list_isolated_favorites(tx, contract, plugin_id, instance_id, account_id)
        })
    }

    pub fn toggle_isolated_favorite(
        &self,
        input: NewIsolatedFavorite,
    ) -> Result<Option<IsolatedFavorite>, Error> {
        let now = unix_now();
        let res = self
            .shared
            .write(|tx| video_store::toggle_isolated_favorite(tx, &input, now))?;
        self.shared.events.send(Event::VideoStateChanged);
        Ok(res)
    }

    pub fn delete_isolated_favorite(&self, id: i64) -> Result<bool, Error> {
        let deleted = self
            .shared
            .write(|tx| video_store::delete_isolated_favorite(tx, id))?;
        if deleted {
            self.shared.events.send(Event::VideoStateChanged);
        }
        Ok(deleted)
    }
}

impl Shared {
    fn ensure_contract_plugin(
        &self,
        plugin_id: &str,
        contract: InstanceContractKind,
    ) -> Result<Arc<Runner>, Error> {
        let Some(runner) = self.plugins.runner(plugin_id) else {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未安装、未启用或不可用"
            )));
        };
        let manifest = &runner.plugin().manifest;
        if manifest.protocol < PROTOCOL_V3 {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 为协议第 {} 版，不支持多源契约",
                manifest.protocol
            )));
        }
        let ok = match contract {
            InstanceContractKind::Video => manifest
                .provides
                .as_ref()
                .is_some_and(|p| p.video.is_some()),
            InstanceContractKind::Torrent => manifest
                .provides
                .as_ref()
                .is_some_and(|p| p.torrent.is_some()),
        };
        if !ok {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未声明 {} 契约",
                contract.as_str()
            )));
        }
        Ok(runner)
    }

    fn instances_spec_for(
        runner: &Runner,
        contract: InstanceContractKind,
    ) -> Option<solen_plugin::InstancesSpec> {
        let provides = runner.plugin().manifest.provides.as_ref()?;
        match contract {
            InstanceContractKind::Video => provides.video.as_ref()?.instances.clone(),
            InstanceContractKind::Torrent => provides.torrent.as_ref()?.instances.clone(),
        }
    }

    /// 严格解析并校验某来源当前是否允许被调用：
    /// 若实例已删除、已停用、未开启成人模式时的成人源，或所属多源插件缺失实例配置，一律拒绝（绝不回退为 `payload = None`）。
    fn resolve_usable_instance(
        runner: &Runner,
        instances_map: &BTreeMap<String, PluginInstance>,
        plugin_id: &str,
        instance_id: Option<&str>,
        contract: InstanceContractKind,
        policy: InstanceAccessPolicy,
    ) -> Result<Option<PluginInstance>, String> {
        let requires_instance = Self::instances_spec_for(runner, contract).is_some();
        let clean_id = instance_id.map(str::trim).filter(|s| !s.is_empty());
        match clean_id {
            Some(id) => {
                let Some(inst) = instances_map.get(id) else {
                    return Err("对应实例已被删除，已自动跳过".to_owned());
                };
                if inst.plugin_id != plugin_id || inst.contract != contract {
                    return Err("实例与所属插件或契约不匹配".to_owned());
                }
                if !inst.enabled {
                    return Err("该实例已停用".to_owned());
                }
                if inst.is_adult && !policy.allow_adult {
                    return Err("成人实例默认不参与自动请求".to_owned());
                }
                if inst.is_circuit_open(policy.now_ms) && !policy.allow_half_open {
                    return Err("该节点处于熔断冷却期，已自动跳过".to_owned());
                }
                Ok(Some(inst.clone()))
            }
            None => {
                if requires_instance {
                    Err("多源插件调用缺少有效实例标识".to_owned())
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn proxy_for_video_plugin(&self, plugin_id: &str) -> Result<Option<Url>, Error> {
        let proxy = self.settings()?.proxy;
        let probe = self.plugins.probe_url_for_proxy(plugin_id);
        proxy_url_for(&proxy, &probe).map_err(plugin_err_to_app)
    }

    /// 收集指定契约类型的活跃目标：
    /// - `include_adult`: 是否包含标记为 `is_adult` 的实例；
    /// - 当显式指定 `only_instance_id` 时，允许对冷却中节点执行半开探测恢复（成功后自动清零熔断）。
    fn collect_active_targets(
        &self,
        contract: InstanceContractKind,
        require_op: Op,
        only_instance_id: Option<&str>,
        include_adult: bool,
    ) -> Result<(Vec<ResolvedTarget>, Vec<SourceQueryStatus>), Error> {
        let now_ms = unix_now_ms();
        let all_instances = self.write(|tx| video_store::list_instances(tx, Some(contract)))?;
        let mut by_plugin: BTreeMap<String, Vec<PluginInstance>> = BTreeMap::new();
        for inst in all_instances {
            by_plugin
                .entry(inst.plugin_id.clone())
                .or_default()
                .push(inst);
        }

        let mut targets = Vec::new();
        let mut skipped_statuses = Vec::new();
        let single_half_open = only_instance_id.is_some();

        for info in self.plugins_list() {
            if !info.enabled || matches!(info.state, crate::PluginState::Broken(_)) {
                continue;
            }
            let Some(provides) = &info.provides else {
                continue;
            };
            let has_instances_spec = match contract {
                InstanceContractKind::Video => {
                    let Some(v) = &provides.video else { continue };
                    v.instances.is_some()
                }
                InstanceContractKind::Torrent => {
                    let Some(t) = &provides.torrent else { continue };
                    t.instances.is_some()
                }
            };
            let Some(runner) = self.plugins.runner(&info.id) else {
                continue;
            };
            if !runner.plugin().manifest.ops.contains(&require_op) {
                continue;
            }
            let proxy = self.proxy_for_video_plugin(&info.id)?;

            if has_instances_spec {
                let list = by_plugin.remove(&info.id).unwrap_or_default();
                for inst in list {
                    if !inst.enabled || (inst.is_adult && !include_adult) {
                        continue;
                    }
                    if let Some(only_id) = only_instance_id
                        && inst.id != only_id
                    {
                        continue;
                    }
                    if inst.is_circuit_open(now_ms) && !single_half_open {
                        skipped_statuses.push(SourceQueryStatus {
                            plugin_id: info.id.clone(),
                            instance_id: Some(inst.id.clone()),
                            source_name: inst.name.clone(),
                            contract,
                            state: SourceQueryState::CircuitOpen {
                                until_ms: inst.circuit_until_ms.unwrap_or(now_ms),
                            },
                        });
                        continue;
                    }
                    targets.push(ResolvedTarget {
                        plugin_id: info.id.clone(),
                        source_name: inst.name.clone(),
                        instance: Some(inst),
                        contract,
                        runner: Arc::clone(&runner),
                        proxy: proxy.clone(),
                    });
                }
            } else if only_instance_id.is_none() {
                targets.push(ResolvedTarget {
                    plugin_id: info.id.clone(),
                    instance: None,
                    source_name: info.name.clone(),
                    contract,
                    runner,
                    proxy,
                });
            }
        }

        Ok((targets, skipped_statuses))
    }

    async fn probe_plugin_instances(
        self: &Arc<Self>,
        contract: Option<InstanceContractKind>,
    ) -> Result<Vec<SourceQueryStatus>, Error> {
        let instances = self.write(|tx| video_store::list_instances(tx, contract))?;
        let active: Vec<PluginInstance> = instances.into_iter().filter(|i| i.enabled).collect();
        if active.is_empty() {
            return Ok(Vec::new());
        }
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;

        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();
        let mut set = tokio::task::JoinSet::new();

        for inst in active {
            let shared = Arc::clone(self);
            let cancel = cancel.clone();
            set.spawn(async move {
                let Ok(runner) = shared.ensure_contract_plugin(&inst.plugin_id, inst.contract)
                else {
                    return SourceQueryStatus {
                        plugin_id: inst.plugin_id,
                        instance_id: Some(inst.id),
                        source_name: inst.name,
                        contract: inst.contract,
                        state: SourceQueryState::Failed {
                            message: "所属插件未启用或不可用".to_owned(),
                        },
                    };
                };
                let proxy = match shared.proxy_for_video_plugin(&inst.plugin_id) {
                    Ok(p) => p,
                    Err(err) => {
                        return SourceQueryStatus {
                            plugin_id: inst.plugin_id,
                            instance_id: Some(inst.id),
                            source_name: inst.name,
                            contract: inst.contract,
                            state: SourceQueryState::Failed {
                                message: format!("代理配置无效：{err}"),
                            },
                        };
                    }
                };
                let started = Instant::now();
                let res = match inst.contract {
                    InstanceContractKind::Video => {
                        runner
                            .video_validate_instance(
                                &inst.fields,
                                proxy.as_ref(),
                                Some(timeout),
                                &cancel,
                            )
                            .await
                    }
                    InstanceContractKind::Torrent => {
                        runner
                            .torrent_validate_instance(
                                &inst.fields,
                                proxy.as_ref(),
                                Some(timeout),
                                &cancel,
                            )
                            .await
                    }
                };
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let now_secs = unix_now();
                let now_ms = unix_now_ms();
                match res {
                    Ok(ValidateInstanceOutput::Ok { .. }) => {
                        let _ = shared.write(|tx| {
                            video_store::record_instance_success(tx, &inst.id, elapsed, now_secs)
                        });
                        SourceQueryStatus {
                            plugin_id: inst.plugin_id,
                            instance_id: Some(inst.id),
                            source_name: inst.name,
                            contract: inst.contract,
                            state: SourceQueryState::Ok {
                                latency_ms: elapsed,
                                count: 1,
                            },
                        }
                    }
                    Ok(ValidateInstanceOutput::Failed { reason }) => {
                        let _ = shared.write(|tx| {
                            video_store::record_instance_failure(tx, &inst.id, now_ms, now_secs)?;
                            Ok(())
                        });
                        SourceQueryStatus {
                            plugin_id: inst.plugin_id,
                            instance_id: Some(inst.id),
                            source_name: inst.name,
                            contract: inst.contract,
                            state: SourceQueryState::Failed { message: reason },
                        }
                    }
                    Err(err) => {
                        if should_record_instance_failure(&err) {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_failure(
                                    tx, &inst.id, now_ms, now_secs,
                                )?;
                                Ok(())
                            });
                        }
                        SourceQueryStatus {
                            plugin_id: inst.plugin_id,
                            instance_id: Some(inst.id),
                            source_name: inst.name,
                            contract: inst.contract,
                            state: sanitize_timeout_reason(&err, DEFAULT_INSTANCE_TIMEOUT_MS),
                        }
                    }
                }
            });
        }

        let mut statuses = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(st) = joined {
                statuses.push(st);
            }
        }
        self.events.send(Event::VideoStateChanged);
        Ok(statuses)
    }

    async fn preview_batch_import_instances(
        self: &Arc<Self>,
        plugin_id: &str,
        contract: InstanceContractKind,
        raw_text: &str,
        format: BatchImportFormat,
    ) -> Result<BatchImportPreview, Error> {
        let runner = self.ensure_contract_plugin(plugin_id, contract)?;
        let spec = match contract {
            InstanceContractKind::Video => runner
                .plugin()
                .manifest
                .provides
                .as_ref()
                .and_then(|p| p.video.as_ref())
                .and_then(|v| v.instances.as_ref())
                .cloned(),
            InstanceContractKind::Torrent => runner
                .plugin()
                .manifest
                .provides
                .as_ref()
                .and_then(|p| p.torrent.as_ref())
                .and_then(|t| t.instances.as_ref())
                .cloned(),
        };
        let candidates = parse_batch_import_input(raw_text, format, spec.as_ref())
            .map_err(Error::InvalidInput)?;

        // 读取已存实例按规范化主 URL 去重
        let existing_instances =
            self.write(|tx| video_store::list_instances(tx, Some(contract)))?;
        let mut known_urls: BTreeMap<String, String> = BTreeMap::new();
        for inst in &existing_instances {
            if inst.plugin_id == plugin_id
                && let Some(u) = inst.primary_url().and_then(|s| normalize_instance_url(&s))
            {
                known_urls.insert(u, inst.name.clone());
            }
        }

        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let proxy = self.proxy_for_video_plugin(plugin_id)?;
        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();

        let mut results: Vec<Option<BatchImportPreviewItem>> = vec![None; candidates.len()];
        let mut to_probe = Vec::new();
        let mut seen_in_batch: BTreeMap<String, String> = BTreeMap::new();

        for (slot_idx, cand) in candidates.into_iter().enumerate() {
            if let Err(reason) =
                crate::video::validate_instance_fields_against_spec(&cand.fields, spec.as_ref())
            {
                let safe_raw = cand
                    .normalized_url
                    .as_deref()
                    .map(crate::video::sanitize_url_for_display)
                    .unwrap_or_else(|| {
                        let redacted =
                            crate::video::redact_instance_fields(&cand.fields, spec.as_ref());
                        serde_json::to_string(&redacted).unwrap_or_else(|_| "<invalid>".to_owned())
                    });
                results[slot_idx] = Some(BatchImportPreviewItem {
                    index: cand.index,
                    raw_input: safe_raw,
                    normalized_url: cand.normalized_url,
                    fields: cand.fields,
                    is_adult: cand.is_adult,
                    status: BatchImportItemStatus::Failed { reason },
                });
                continue;
            }
            if let Some(norm) = &cand.normalized_url {
                if let Some(existing_name) = known_urls
                    .get(norm)
                    .or_else(|| seen_in_batch.get(norm))
                    .cloned()
                {
                    results[slot_idx] = Some(BatchImportPreviewItem {
                        index: cand.index,
                        raw_input: crate::video::sanitize_url_for_display(&cand.raw_input),
                        normalized_url: cand.normalized_url,
                        fields: cand.fields,
                        is_adult: cand.is_adult,
                        status: BatchImportItemStatus::Duplicate { existing_name },
                    });
                    continue;
                }
                let batch_label = cand.explicit_name.clone().unwrap_or_else(|| {
                    crate::video::default_display_name_from_url(&cand.raw_input)
                });
                seen_in_batch.insert(norm.clone(), batch_label);
            }
            to_probe.push((slot_idx, cand));
        }

        let mut set = tokio::task::JoinSet::new();
        for (slot_idx, cand) in to_probe {
            let runner = Arc::clone(&runner);
            let proxy = proxy.clone();
            let cancel = cancel.clone();
            set.spawn(async move {
                let started = Instant::now();
                let res = match contract {
                    InstanceContractKind::Video => {
                        runner
                            .video_validate_instance(
                                &cand.fields,
                                proxy.as_ref(),
                                Some(timeout),
                                &cancel,
                            )
                            .await
                    }
                    InstanceContractKind::Torrent => {
                        runner
                            .torrent_validate_instance(
                                &cand.fields,
                                proxy.as_ref(),
                                Some(timeout),
                                &cancel,
                            )
                            .await
                    }
                };
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let status = match res {
                    Ok(ValidateInstanceOutput::Ok { name }) => {
                        let resolved_name = cand.explicit_name.unwrap_or(name);
                        BatchImportItemStatus::Ok {
                            name: resolved_name,
                            latency_ms: elapsed,
                        }
                    }
                    Ok(ValidateInstanceOutput::Failed { reason }) => {
                        BatchImportItemStatus::Failed { reason }
                    }
                    Err(PluginError::TimedOut(_)) => BatchImportItemStatus::Failed {
                        reason: format!("探活超时（>{DEFAULT_INSTANCE_TIMEOUT_MS}ms）"),
                    },
                    Err(err) => BatchImportItemStatus::Failed {
                        reason: err.to_string(),
                    },
                };
                let safe_raw = cand
                    .normalized_url
                    .as_deref()
                    .map(crate::video::sanitize_url_for_display)
                    .unwrap_or_else(|| crate::video::sanitize_url_for_display(&cand.raw_input));
                (
                    slot_idx,
                    BatchImportPreviewItem {
                        index: cand.index,
                        raw_input: safe_raw,
                        normalized_url: cand.normalized_url,
                        fields: cand.fields,
                        is_adult: cand.is_adult,
                        status,
                    },
                )
            });
        }

        while let Some(joined) = set.join_next().await {
            if let Ok((slot_idx, item)) = joined {
                results[slot_idx] = Some(item);
            }
        }

        let items: Vec<BatchImportPreviewItem> = results.into_iter().flatten().collect();
        let ok_count = items
            .iter()
            .filter(|i| matches!(i.status, BatchImportItemStatus::Ok { .. }))
            .count();
        let duplicate_count = items
            .iter()
            .filter(|i| matches!(i.status, BatchImportItemStatus::Duplicate { .. }))
            .count();
        let failed_count = items
            .iter()
            .filter(|i| matches!(i.status, BatchImportItemStatus::Failed { .. }))
            .count();

        Ok(BatchImportPreview {
            plugin_id: plugin_id.to_owned(),
            contract: Some(contract),
            items,
            ok_count,
            duplicate_count,
            failed_count,
        })
    }

    pub(super) fn invalidate_video_catalog_cache(&self) {
        if let Ok(mut guard) = self.video_catalog_cache.lock() {
            guard.0 = guard.0.wrapping_add(1);
            guard.1.clear();
        }
    }

    fn cached_video_catalog_metas(
        &self,
        include_adult: bool,
    ) -> Result<Vec<InstanceCatalogMeta>, Error> {
        let (instances, db_cache) = self.write(|tx| {
            Ok((
                video_store::list_instances(tx, Some(InstanceContractKind::Video))?,
                video_store::list_catalog_cache(tx)?,
            ))
        })?;
        let mut out = Vec::new();
        for inst in instances {
            if !inst.enabled || (inst.is_adult && !include_adult) {
                continue;
            }
            if let Some(row) = db_cache.get(&inst.id) {
                let meta = InstanceCatalogMeta {
                    plugin_id: inst.plugin_id.clone(),
                    instance_id: Some(inst.id.clone()),
                    source_name: inst.name.clone(),
                    categories: row.categories.clone(),
                    filters: row.filters.clone(),
                };
                if let Ok(mut guard) = self.video_catalog_cache.lock() {
                    guard.1.insert(meta.source_key(), meta.clone());
                }
                out.push(meta);
            }
        }
        Ok(out)
    }

    async fn refresh_video_catalog_meta_for_instance(
        self: &Arc<Self>,
        instance_id: &str,
        force_refresh: bool,
    ) -> Result<Option<InstanceCatalogMeta>, Error> {
        let now_secs = unix_now();
        let (inst_opt, db_row, show_adult) = self.write(|tx| {
            let prefs = video_store::get_video_ui_prefs(tx)?;
            let inst = video_store::get_instance(tx, instance_id)?;
            let row = if inst.is_some() {
                video_store::list_catalog_cache(tx)?.remove(instance_id)
            } else {
                None
            };
            Ok((inst, row, prefs.show_adult))
        })?;
        let Some(inst) = inst_opt else {
            return Ok(None);
        };
        if inst.contract != InstanceContractKind::Video
            || !inst.enabled
            || (inst.is_adult && !show_adult)
        {
            return Ok(None);
        }
        if !force_refresh
            && let Some(row) = &db_row
            && now_secs.saturating_sub(row.updated_at) <= VIDEO_CATALOG_CACHE_TTL_SECS
        {
            let meta = InstanceCatalogMeta {
                plugin_id: inst.plugin_id.clone(),
                instance_id: Some(inst.id.clone()),
                source_name: inst.name.clone(),
                categories: row.categories.clone(),
                filters: row.filters.clone(),
            };
            if let Ok(mut guard) = self.video_catalog_cache.lock() {
                guard.1.insert(meta.source_key(), meta.clone());
            }
            return Ok(Some(meta));
        }

        let runner = self.ensure_contract_plugin(&inst.plugin_id, InstanceContractKind::Video)?;
        if !runner.plugin().manifest.ops.contains(&Op::VideoCategories) {
            return Ok(None);
        }
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let epoch_before = self.video_catalog_cache.lock().map_or(0, |guard| guard.0);
        let proxy = self.proxy_for_video_plugin(&inst.plugin_id)?;
        let payload = inst.to_call_payload();
        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();
        let started = Instant::now();
        match runner
            .video_categories(Some(&payload), proxy.as_ref(), Some(timeout), &cancel)
            .await
        {
            Ok(output) => {
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let updated_at = unix_now();
                let epoch_unchanged = self
                    .video_catalog_cache
                    .lock()
                    .is_ok_and(|guard| guard.0 == epoch_before);
                if epoch_unchanged {
                    let _ = self.write(|tx| {
                        video_store::record_instance_success(tx, &inst.id, elapsed, updated_at)?;
                        video_store::upsert_catalog_cache(
                            tx,
                            &inst.id,
                            &output.categories,
                            output.filters.as_ref(),
                            updated_at,
                        )
                    });
                }
                let meta = InstanceCatalogMeta {
                    plugin_id: inst.plugin_id.clone(),
                    instance_id: Some(inst.id.clone()),
                    source_name: inst.name.clone(),
                    categories: output.categories,
                    filters: output.filters,
                };
                if let Ok(mut guard) = self.video_catalog_cache.lock()
                    && guard.0 == epoch_before
                {
                    guard.1.insert(meta.source_key(), meta.clone());
                }
                Ok(Some(meta))
            }
            Err(err) => {
                if should_record_instance_failure(&err) {
                    let _ = self.write(|tx| {
                        video_store::record_instance_failure(
                            tx,
                            &inst.id,
                            unix_now_ms(),
                            unix_now(),
                        )?;
                        Ok(())
                    });
                }
                Err(plugin_err_to_app(err))
            }
        }
    }

    async fn video_catalog_metas(
        self: &Arc<Self>,
        force_refresh: bool,
    ) -> Result<Vec<InstanceCatalogMeta>, Error> {
        let (targets, _) = self.collect_active_targets(
            InstanceContractKind::Video,
            Op::VideoCategories,
            None,
            false,
        )?;
        if targets.is_empty() {
            return Ok(Vec::new());
        }

        let now_secs = unix_now();
        let db_cache = if !force_refresh {
            self.write(video_store::list_catalog_cache)?
        } else {
            BTreeMap::new()
        };

        let mut cached_map = BTreeMap::new();
        let start_epoch = if let Ok(mut guard) = self.video_catalog_cache.lock() {
            if !force_refresh {
                for target in &targets {
                    let key = video_source_key(
                        &target.plugin_id,
                        target.instance.as_ref().map(|i| i.id.as_str()),
                    );
                    if let Some(meta) = guard.1.get(&key) {
                        cached_map.insert(key, meta.clone());
                    } else if let Some(inst) = &target.instance
                        && let Some(row) = db_cache.get(&inst.id)
                        && now_secs.saturating_sub(row.updated_at) <= VIDEO_CATALOG_CACHE_TTL_SECS
                    {
                        let meta = InstanceCatalogMeta {
                            plugin_id: target.plugin_id.clone(),
                            instance_id: Some(inst.id.clone()),
                            source_name: target.source_name.clone(),
                            categories: row.categories.clone(),
                            filters: row.filters.clone(),
                        };
                        guard.1.insert(key.clone(), meta.clone());
                        cached_map.insert(key, meta);
                    }
                }
            }
            guard.0
        } else {
            0
        };

        let missing: Vec<ResolvedTarget> = targets
            .iter()
            .filter(|t| {
                let key =
                    video_source_key(&t.plugin_id, t.instance.as_ref().map(|i| i.id.as_str()));
                !cached_map.contains_key(&key)
            })
            .cloned()
            .collect();

        if !missing.is_empty() {
            self.plugins
                .ensure_runtimes()
                .await
                .map_err(plugin_err_to_app)?;
            let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
            let cancel = CancellationToken::new();
            let mut set = tokio::task::JoinSet::new();
            for target in missing {
                let cancel = cancel.clone();
                set.spawn(async move {
                    let payload = target
                        .instance
                        .as_ref()
                        .map(PluginInstance::to_call_payload);
                    let res = target
                        .runner
                        .video_categories(
                            payload.as_ref(),
                            target.proxy.as_ref(),
                            Some(timeout),
                            &cancel,
                        )
                        .await;
                    (target, res)
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((target, Ok(output))) = joined {
                    let inst_id = target.instance.as_ref().map(|i| i.id.clone());
                    let key = video_source_key(&target.plugin_id, inst_id.as_deref());
                    if let Some(id) = inst_id.as_deref() {
                        let _ = self.write(|tx| {
                            video_store::upsert_catalog_cache(
                                tx,
                                id,
                                &output.categories,
                                output.filters.as_ref(),
                                unix_now(),
                            )
                        });
                    }
                    let meta = InstanceCatalogMeta {
                        plugin_id: target.plugin_id,
                        instance_id: inst_id,
                        source_name: target.source_name,
                        categories: output.categories,
                        filters: output.filters,
                    };
                    if let Ok(mut guard) = self.video_catalog_cache.lock()
                        && guard.0 == start_epoch
                    {
                        guard.1.insert(key.clone(), meta.clone());
                    }
                    cached_map.insert(key, meta);
                }
            }
        }

        let mut ordered = Vec::new();
        for target in targets {
            let key = video_source_key(
                &target.plugin_id,
                target.instance.as_ref().map(|i| i.id.as_str()),
            );
            if let Some(meta) = cached_map.remove(&key) {
                ordered.push(meta);
            }
        }
        Ok(ordered)
    }

    async fn video_categories(self: &Arc<Self>) -> Result<Vec<VideoCategory>, Error> {
        let metas = self.video_catalog_metas(false).await?;
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for meta in metas {
            for cat in meta.categories {
                if seen.insert(cat.id.clone()) {
                    out.push(cat);
                }
            }
        }
        Ok(out)
    }

    async fn video_browse_fanout(
        self: &Arc<Self>,
        query: VideoBrowseQuery,
        per_source_categories: BTreeMap<String, String>,
        per_source_cursors: BTreeMap<String, String>,
        only_instance_id: Option<&str>,
        include_adult: bool,
    ) -> Result<VideoBrowseResult, Error> {
        let (targets, mut statuses) = self.collect_active_targets(
            InstanceContractKind::Video,
            Op::VideoBrowse,
            only_instance_id,
            include_adult,
        )?;
        if targets.is_empty() {
            return Ok(VideoBrowseResult {
                works: Vec::new(),
                statuses,
                next_cursors: BTreeMap::new(),
                has_more: false,
            });
        }

        let is_paginating = !per_source_cursors.is_empty();
        let use_cat_map = !per_source_categories.is_empty();
        let filtered_targets: Vec<(ResolvedTarget, VideoBrowseQuery)> = targets
            .into_iter()
            .filter_map(|target| {
                let src_key = video_source_key(
                    &target.plugin_id,
                    target.instance.as_ref().map(|i| i.id.as_str()),
                );
                let mut q = query.clone();
                if use_cat_map {
                    let mapped_cat = per_source_categories.get(&src_key)?;
                    q.category = Some(mapped_cat.clone());
                }
                if is_paginating {
                    let cursor = per_source_cursors.get(&src_key)?;
                    q.cursor = Some(cursor.clone());
                }
                Some((target, q))
            })
            .collect();

        if filtered_targets.is_empty() {
            return Ok(VideoBrowseResult {
                works: Vec::new(),
                statuses,
                next_cursors: BTreeMap::new(),
                has_more: false,
            });
        }

        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;

        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();
        let mut set = tokio::task::JoinSet::new();

        for (target, q) in filtered_targets {
            let shared = Arc::clone(self);
            let cancel = cancel.clone();
            set.spawn(async move {
                let payload = target
                    .instance
                    .as_ref()
                    .map(PluginInstance::to_call_payload);
                let src_key = video_source_key(
                    &target.plugin_id,
                    target.instance.as_ref().map(|i| i.id.as_str()),
                );
                let started = Instant::now();
                let res = target
                    .runner
                    .video_browse(
                        payload.as_ref(),
                        &q,
                        target.proxy.as_ref(),
                        Some(timeout),
                        &cancel,
                    )
                    .await;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let now_secs = unix_now();
                let now_ms = unix_now_ms();
                let inst_id = target
                    .instance
                    .as_ref()
                    .map(|i| i.id.clone())
                    .unwrap_or_default();
                match res {
                    Ok(page) => {
                        if let Some(inst) = &target.instance {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_success(
                                    tx, &inst.id, elapsed, now_secs,
                                )
                            });
                        }
                        let count = page.works.len();
                        // 过滤停滞游标（与本次请求 cursor 相同）避免末页死循环
                        let next_cursor = page.next.filter(|c| {
                            let t = c.trim();
                            !t.is_empty() && q.cursor.as_deref() != Some(t)
                        });
                        let works: Vec<(WorkSourceRef, solen_plugin::VideoWork)> = page
                            .works
                            .into_iter()
                            .map(|w| {
                                let src = WorkSourceRef {
                                    plugin_id: target.plugin_id.clone(),
                                    instance_id: inst_id.clone(),
                                    instance_name: target.source_name.clone(),
                                    work_id: w.id.clone(),
                                    latency_ms: i64::try_from(elapsed).ok(),
                                    circuit_open: false,
                                };
                                (src, w)
                            })
                            .collect();
                        (
                            SourceQueryStatus {
                                plugin_id: target.plugin_id,
                                instance_id: target.instance.map(|i| i.id),
                                source_name: target.source_name,
                                contract: InstanceContractKind::Video,
                                state: SourceQueryState::Ok {
                                    latency_ms: elapsed,
                                    count,
                                },
                            },
                            works,
                            next_cursor.map(|c| (src_key, c)),
                        )
                    }
                    Err(err) => {
                        if let Some(inst) = &target.instance
                            && should_record_instance_failure(&err)
                        {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_failure(
                                    tx, &inst.id, now_ms, now_secs,
                                )?;
                                Ok(())
                            });
                        }
                        // 续页模式下若该源临时超时/网络失败，保留原游标以允许用户重试，防止分页断链
                        let retry_cursor = q.cursor.clone().map(|c| (src_key, c));
                        (
                            SourceQueryStatus {
                                plugin_id: target.plugin_id,
                                instance_id: target.instance.map(|i| i.id),
                                source_name: target.source_name,
                                contract: InstanceContractKind::Video,
                                state: sanitize_timeout_reason(&err, DEFAULT_INSTANCE_TIMEOUT_MS),
                            },
                            Vec::new(),
                            retry_cursor,
                        )
                    }
                }
            });
        }

        let mut all_entries = Vec::new();
        let mut next_cursors = BTreeMap::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((st, entries, next_pair)) = joined {
                statuses.push(st);
                all_entries.extend(entries);
                if let Some((k, c)) = next_pair {
                    next_cursors.insert(k, c);
                }
            }
        }

        let (split_keys, followed_keys) = self.write(|tx| {
            Ok((
                video_store::list_merge_splits(tx)?,
                video_store::list_followed_keys(tx)?,
            ))
        })?;
        let works = merge_video_works(all_entries, &split_keys, &followed_keys);
        let has_more = !next_cursors.is_empty();
        Ok(VideoBrowseResult {
            works,
            statuses,
            next_cursors,
            has_more,
        })
    }

    async fn video_search_page(
        self: &Arc<Self>,
        query: &str,
        per_source_cursors: BTreeMap<String, String>,
        only_instance_id: Option<&str>,
    ) -> Result<VideoSearchPageResult, Error> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(VideoSearchPageResult::default());
        }
        let (targets, mut statuses) = self.collect_active_targets(
            InstanceContractKind::Video,
            Op::VideoSearch,
            only_instance_id,
            false,
        )?;
        if targets.is_empty() {
            return Ok(VideoSearchPageResult {
                works: Vec::new(),
                statuses,
                next_cursors: BTreeMap::new(),
                has_more: false,
            });
        }
        let is_paginating = !per_source_cursors.is_empty();
        let filtered_targets: Vec<(ResolvedTarget, Option<String>)> = targets
            .into_iter()
            .filter_map(|target| {
                let src_key = video_source_key(
                    &target.plugin_id,
                    target.instance.as_ref().map(|i| i.id.as_str()),
                );
                if is_paginating {
                    let cursor = per_source_cursors.get(&src_key)?.clone();
                    Some((target, Some(cursor)))
                } else {
                    Some((target, None))
                }
            })
            .collect();
        if filtered_targets.is_empty() {
            return Ok(VideoSearchPageResult {
                works: Vec::new(),
                statuses,
                next_cursors: BTreeMap::new(),
                has_more: false,
            });
        }
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;

        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();
        let mut set = tokio::task::JoinSet::new();

        for (target, cursor) in filtered_targets {
            let shared = Arc::clone(self);
            let q = trimmed.to_owned();
            let cancel = cancel.clone();
            set.spawn(async move {
                let payload = target
                    .instance
                    .as_ref()
                    .map(PluginInstance::to_call_payload);
                let src_key = video_source_key(
                    &target.plugin_id,
                    target.instance.as_ref().map(|i| i.id.as_str()),
                );
                let started = Instant::now();
                let res = target
                    .runner
                    .video_search(
                        payload.as_ref(),
                        &q,
                        cursor.as_deref(),
                        target.proxy.as_ref(),
                        Some(timeout),
                        &cancel,
                    )
                    .await;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let now_secs = unix_now();
                let now_ms = unix_now_ms();
                let inst_id = target
                    .instance
                    .as_ref()
                    .map(|i| i.id.clone())
                    .unwrap_or_default();
                match res {
                    Ok(page) => {
                        if let Some(inst) = &target.instance {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_success(
                                    tx, &inst.id, elapsed, now_secs,
                                )
                            });
                        }
                        let count = page.works.len();
                        let next_cursor = page.next.filter(|c| {
                            let t = c.trim();
                            !t.is_empty() && cursor.as_deref() != Some(t)
                        });
                        let works: Vec<(WorkSourceRef, solen_plugin::VideoWork)> = page
                            .works
                            .into_iter()
                            .map(|w| {
                                let src = WorkSourceRef {
                                    plugin_id: target.plugin_id.clone(),
                                    instance_id: inst_id.clone(),
                                    instance_name: target.source_name.clone(),
                                    work_id: w.id.clone(),
                                    latency_ms: i64::try_from(elapsed).ok(),
                                    circuit_open: false,
                                };
                                (src, w)
                            })
                            .collect();
                        (
                            SourceQueryStatus {
                                plugin_id: target.plugin_id,
                                instance_id: target.instance.map(|i| i.id),
                                source_name: target.source_name,
                                contract: InstanceContractKind::Video,
                                state: SourceQueryState::Ok {
                                    latency_ms: elapsed,
                                    count,
                                },
                            },
                            works,
                            next_cursor.map(|c| (src_key, c)),
                        )
                    }
                    Err(err) => {
                        if let Some(inst) = &target.instance
                            && should_record_instance_failure(&err)
                        {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_failure(
                                    tx, &inst.id, now_ms, now_secs,
                                )?;
                                Ok(())
                            });
                        }
                        let retry_cursor = cursor.clone().map(|c| (src_key, c));
                        (
                            SourceQueryStatus {
                                plugin_id: target.plugin_id,
                                instance_id: target.instance.map(|i| i.id),
                                source_name: target.source_name,
                                contract: InstanceContractKind::Video,
                                state: sanitize_timeout_reason(&err, DEFAULT_INSTANCE_TIMEOUT_MS),
                            },
                            Vec::new(),
                            retry_cursor,
                        )
                    }
                }
            });
        }

        let mut all_entries = Vec::new();
        let mut next_cursors = BTreeMap::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((st, entries, next_pair)) = joined {
                statuses.push(st);
                all_entries.extend(entries);
                if let Some((k, c)) = next_pair {
                    next_cursors.insert(k, c);
                }
            }
        }
        let (split_keys, followed_keys) = self.write(|tx| {
            Ok((
                video_store::list_merge_splits(tx)?,
                video_store::list_followed_keys(tx)?,
            ))
        })?;
        let works = merge_video_works(all_entries, &split_keys, &followed_keys);
        let has_more = !next_cursors.is_empty();
        Ok(VideoSearchPageResult {
            works,
            statuses,
            next_cursors,
            has_more,
        })
    }

    async fn video_work_detail(
        self: &Arc<Self>,
        mut work: MergedVideoWork,
    ) -> Result<MergedWorkDetail, Error> {
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();
        let now_ms = unix_now_ms();
        let (instances_map, allow_adult) = self.write(|tx| {
            let list = video_store::list_instances(tx, Some(InstanceContractKind::Video))?;
            let prefs = video_store::get_video_ui_prefs(tx)?;
            Ok((
                list.into_iter()
                    .map(|i| (i.id.clone(), i))
                    .collect::<BTreeMap<_, _>>(),
                prefs.show_adult,
            ))
        })?;
        let single_source_detail = work.sources.len() == 1;

        let mut set = tokio::task::JoinSet::new();
        for (idx, mut src) in work.sources.clone().into_iter().enumerate() {
            let shared = Arc::clone(self);
            let instances_snapshot = instances_map.clone();
            let cancel = cancel.clone();
            set.spawn(async move {
                let Ok(runner) =
                    shared.ensure_contract_plugin(&src.plugin_id, InstanceContractKind::Video)
                else {
                    return (
                        idx,
                        None,
                        VideoSourceLineGroup {
                            source: src,
                            lines: Vec::new(),
                            error: Some("所属插件未启用或不可用".to_owned()),
                        },
                    );
                };
                let inst_opt = match Shared::resolve_usable_instance(
                    &runner,
                    &instances_snapshot,
                    &src.plugin_id,
                    Some(&src.instance_id),
                    InstanceContractKind::Video,
                    InstanceAccessPolicy {
                        now_ms,
                        allow_adult,
                        allow_half_open: single_source_detail,
                    },
                ) {
                    Ok(v) => v,
                    Err(reason) => {
                        if reason.contains("熔断") {
                            src.circuit_open = true;
                        }
                        return (
                            idx,
                            None,
                            VideoSourceLineGroup {
                                source: src,
                                lines: Vec::new(),
                                error: Some(reason),
                            },
                        );
                    }
                };
                let proxy = match shared.proxy_for_video_plugin(&src.plugin_id) {
                    Ok(p) => p,
                    Err(err) => {
                        return (
                            idx,
                            None,
                            VideoSourceLineGroup {
                                source: src,
                                lines: Vec::new(),
                                error: Some(format!("代理配置无效：{err}")),
                            },
                        );
                    }
                };
                let payload = inst_opt.as_ref().map(PluginInstance::to_call_payload);
                let started = Instant::now();
                let res = runner
                    .video_detail(
                        payload.as_ref(),
                        &src.work_id,
                        proxy.as_ref(),
                        Some(timeout),
                        &cancel,
                    )
                    .await;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let now_secs = unix_now();
                let now_ms_end = unix_now_ms();
                match res {
                    Ok(detail) => {
                        if let Some(inst) = &inst_opt {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_success(
                                    tx, &inst.id, elapsed, now_secs,
                                )
                            });
                        }
                        src.latency_ms = i64::try_from(elapsed).ok();
                        src.circuit_open = false;
                        (
                            idx,
                            Some(detail.work),
                            VideoSourceLineGroup {
                                source: src,
                                lines: detail.lines,
                                error: None,
                            },
                        )
                    }
                    Err(err) => {
                        if let Some(inst) = &inst_opt
                            && should_record_instance_failure(&err)
                        {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_failure(
                                    tx, &inst.id, now_ms_end, now_secs,
                                )?;
                                Ok(())
                            });
                        }
                        (
                            idx,
                            None,
                            VideoSourceLineGroup {
                                source: src,
                                lines: Vec::new(),
                                error: Some(err.to_string()),
                            },
                        )
                    }
                }
            });
        }

        let mut ordered: Vec<Option<(Option<solen_plugin::VideoWork>, VideoSourceLineGroup)>> =
            vec![None; work.sources.len()];
        while let Some(joined) = set.join_next().await {
            if let Ok((idx, enriched_work, group)) = joined {
                ordered[idx] = Some((enriched_work, group));
            }
        }
        let mut source_groups: Vec<VideoSourceLineGroup> = Vec::with_capacity(work.sources.len());
        for (enriched_work, group) in ordered.into_iter().flatten() {
            if let Some(ew) = enriched_work {
                if let Some(ew_sum) = ew.summary.filter(|s| !s.trim().is_empty()) {
                    let replace_summary = match work.summary.as_deref() {
                        None => true,
                        Some(cur) => {
                            let cur_trunc = cur.ends_with("...") || cur.ends_with('…');
                            let new_trunc = ew_sum.ends_with("...") || ew_sum.ends_with('…');
                            (cur_trunc && !new_trunc)
                                || ew_sum.chars().count() > cur.chars().count() + 12
                        }
                    };
                    if replace_summary {
                        work.summary = Some(ew_sum);
                    }
                }
                if work.poster.is_none() && ew.poster.is_some() {
                    work.poster = ew.poster;
                }
                if work.region.is_none() && ew.region.is_some() {
                    work.region = ew.region;
                }
                if work.rating.is_none() && ew.rating.is_some() {
                    work.rating = ew.rating;
                }
                if let Some(ids) = ew.identities {
                    if work.identities.tmdb.is_none() {
                        work.identities.tmdb = ids.tmdb;
                    }
                    if work.identities.douban.is_none() {
                        work.identities.douban = ids.douban;
                    }
                    if work.identities.imdb.is_none() {
                        work.identities.imdb = ids.imdb;
                    }
                }
            }
            source_groups.push(group);
        }
        Ok(MergedWorkDetail {
            work,
            source_groups,
        })
    }

    /// 按「首选线路 → 同实例其他线路 → 其他已合并实例同一集」顺序自动无缝切源解析分集。
    async fn video_resolve_with_failover(
        self: &Arc<Self>,
        detail: &MergedWorkDetail,
        preferred_instance_id: &str,
        preferred_line_id: &str,
        episode_id: &str,
        episode_name: &str,
    ) -> Result<ResolvedEpisodePlayable, Error> {
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;

        let (instances_map, allow_adult) = self.write(|tx| {
            let list = video_store::list_instances(tx, Some(InstanceContractKind::Video))?;
            let prefs = video_store::get_video_ui_prefs(tx)?;
            Ok((
                list.into_iter()
                    .map(|i| (i.id.clone(), i))
                    .collect::<BTreeMap<_, _>>(),
                prefs.show_adult,
            ))
        })?;

        // 构造候选尝试序列：1) 首选实例首选线路；2) 同实例其他线路同集名；3) 其他实例同集名
        struct Candidate<'a> {
            group: &'a VideoSourceLineGroup,
            line: &'a VideoLine,
            ep_id: String,
            ep_name: String,
        }
        let mut plan: Vec<Candidate<'_>> = Vec::new();
        let target_norm = normalize_ep_match(episode_name);

        // 1. 首选实例首选线路（按 (plugin_id, instance_id) 配对排除，防止无实例插件 instance_id == "" 误伤其他无实例插件）
        let mut preferred_pair: Option<(&str, &str)> = None;
        if let Some(pref_group) = detail
            .source_groups
            .iter()
            .find(|g| g.source.instance_id == preferred_instance_id)
        {
            preferred_pair = Some((
                pref_group.source.plugin_id.as_str(),
                pref_group.source.instance_id.as_str(),
            ));
            if let Some(pref_line) = pref_group.lines.iter().find(|l| l.id == preferred_line_id) {
                plan.push(Candidate {
                    group: pref_group,
                    line: pref_line,
                    ep_id: episode_id.to_owned(),
                    ep_name: episode_name.to_owned(),
                });
            }
            // 2. 同实例其他线路匹配同一集
            for line in &pref_group.lines {
                if line.id == preferred_line_id {
                    continue;
                }
                if let Some(ep) = line
                    .episodes
                    .iter()
                    .find(|e| e.id == episode_id || normalize_ep_match(&e.name) == target_norm)
                {
                    plan.push(Candidate {
                        group: pref_group,
                        line,
                        ep_id: ep.id.clone(),
                        ep_name: ep.name.clone(),
                    });
                }
            }
        }

        // 3. 其他已合并实例按延迟排序匹配同一集
        for group in &detail.source_groups {
            let is_preferred = preferred_pair.is_some_and(|(pid, iid)| {
                group.source.plugin_id == pid && group.source.instance_id == iid
            });
            if is_preferred || group.source.circuit_open {
                continue;
            }
            for line in &group.lines {
                if let Some(ep) = line
                    .episodes
                    .iter()
                    .find(|e| normalize_ep_match(&e.name) == target_norm)
                {
                    plan.push(Candidate {
                        group,
                        line,
                        ep_id: ep.id.clone(),
                        ep_name: ep.name.clone(),
                    });
                }
            }
        }

        if plan.is_empty() {
            return Err(Error::InvalidInput("未找到可解析的分集线路".to_owned()));
        }

        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS * 2);
        let cancel = CancellationToken::new();
        let mut first_failure: Option<String> = None;
        let mut last_error = String::new();

        for (attempt_idx, cand) in plan.into_iter().enumerate() {
            let runner = match self
                .ensure_contract_plugin(&cand.group.source.plugin_id, InstanceContractKind::Video)
            {
                Ok(r) => r,
                Err(e) => {
                    last_error = e.to_string();
                    if attempt_idx == 0 {
                        first_failure = Some(format!(
                            "{} / {}",
                            cand.group.source.instance_name, cand.line.name
                        ));
                    }
                    continue;
                }
            };
            let inst_opt = match Shared::resolve_usable_instance(
                &runner,
                &instances_map,
                &cand.group.source.plugin_id,
                Some(&cand.group.source.instance_id),
                InstanceContractKind::Video,
                InstanceAccessPolicy {
                    now_ms: unix_now_ms(),
                    allow_adult,
                    allow_half_open: attempt_idx == 0,
                },
            ) {
                Ok(v) => v,
                Err(reason) => {
                    last_error = reason;
                    if attempt_idx == 0 {
                        first_failure = Some(format!(
                            "{} / {}",
                            cand.group.source.instance_name, cand.line.name
                        ));
                    }
                    continue;
                }
            };
            let proxy = match self.proxy_for_video_plugin(&cand.group.source.plugin_id) {
                Ok(p) => p,
                Err(err) => {
                    last_error = format!("代理配置无效：{err}");
                    if attempt_idx == 0 {
                        first_failure = Some(format!(
                            "{} / {}",
                            cand.group.source.instance_name, cand.line.name
                        ));
                    }
                    continue;
                }
            };
            let payload = inst_opt.as_ref().map(PluginInstance::to_call_payload);
            let started = Instant::now();
            match runner
                .video_resolve(
                    payload.as_ref(),
                    &cand.ep_id,
                    proxy.as_ref(),
                    Some(timeout),
                    &cancel,
                )
                .await
            {
                Ok(out) => {
                    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                    if let Some(inst) = &inst_opt {
                        let _ = self.write(|tx| {
                            video_store::record_instance_success(tx, &inst.id, elapsed, unix_now())
                        });
                    }
                    return Ok(ResolvedEpisodePlayable {
                        url: out.url,
                        headers: out.headers.into_iter().collect(),
                        kind: out.kind,
                        plugin_id: cand.group.source.plugin_id.clone(),
                        instance_id: cand.group.source.instance_id.clone(),
                        instance_name: cand.group.source.instance_name.clone(),
                        line_id: cand.line.id.clone(),
                        line_name: cand.line.name.clone(),
                        episode_id: cand.ep_id,
                        episode_name: cand.ep_name,
                        switched_from: first_failure,
                    });
                }
                Err(err) => {
                    if let Some(inst) = &inst_opt
                        && should_record_instance_failure(&err)
                    {
                        let _ = self.write(|tx| {
                            video_store::record_instance_failure(
                                tx,
                                &inst.id,
                                unix_now_ms(),
                                unix_now(),
                            )?;
                            Ok(())
                        });
                    }
                    last_error = err.to_string();
                    if attempt_idx == 0 {
                        first_failure = Some(format!(
                            "{} / {}",
                            cand.group.source.instance_name, cand.line.name
                        ));
                    }
                }
            }
        }

        Err(Error::InvalidInput(format!(
            "全部可用线路均解析失败：{last_error}"
        )))
    }

    pub(super) async fn check_followed_works_updates(
        self: &Arc<Self>,
        folder: Option<PathBuf>,
    ) -> Result<Vec<FollowUpdateItem>, Error> {
        let _guard = self.follow_check_gate.lock().await;
        let followed = self.write(video_store::list_followed_works)?;
        if followed.is_empty() {
            return Ok(Vec::new());
        }
        let mut updates = Vec::new();
        for mut fw in followed {
            if self.closed.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let synthetic_work = MergedVideoWork {
                merge_key: fw.merge_key.clone(),
                title: fw.title.clone(),
                year: fw.year,
                kind: fw.kind.clone(),
                region: None,
                language: None,
                poster: fw.poster.clone(),
                summary: None,
                episodes_total: None,
                rating: None,
                update_badge: None,
                identities: fw.identities.clone(),
                is_fuzzy_match: false,
                is_split: false,
                is_following: true,
                sources: fw.sources.clone(),
            };
            let Ok(detail) = self.video_work_detail(synthetic_work).await else {
                continue;
            };
            let mut seen_norm: BTreeSet<String> = fw
                .known_episodes
                .iter()
                .map(|s| normalize_ep_match(s))
                .filter(|s| !s.is_empty())
                .collect();
            let mut candidate_new_eps: Vec<(String, String, String, String)> = Vec::new();

            for group in &detail.source_groups {
                if let Some(first_line) = group.lines.first() {
                    for ep in &first_line.episodes {
                        let clean = ep.name.trim().to_owned();
                        let norm = normalize_ep_match(&clean);
                        if !clean.is_empty() && !norm.is_empty() && seen_norm.insert(norm) {
                            candidate_new_eps.push((
                                group.source.instance_id.clone(),
                                first_line.id.clone(),
                                ep.id.clone(),
                                clean,
                            ));
                        }
                    }
                }
            }

            let mut enqueued_count = 0usize;
            let mut recorded_new_eps: Vec<(String, String)> = Vec::new();
            let mut all_names: Vec<String> = fw.known_episodes.clone();
            if fw.auto_enqueue {
                for (inst_id, line_id, ep_id, ep_name) in candidate_new_eps {
                    // 仅当解析与入队均成功时才记入 known_episodes，防止临时网络波动或磁盘未就绪导致静默永久漏集
                    if let Ok(resolved) = self
                        .video_resolve_with_failover(&detail, &inst_id, &line_id, &ep_id, &ep_name)
                        .await
                    {
                        let safe_headers =
                            crate::video::sanitize_video_resolve_headers(&resolved.headers);
                        let item = PlaceDownloadItem::Direct {
                            title: Some(format!("{} - {}", fw.title, resolved.episode_name)),
                            url: resolved.url,
                            headers: safe_headers,
                            expected_checksum: None,
                        };
                        if self
                            .enqueue_place_items(None, None, vec![item], folder.clone(), true)
                            .await
                            .is_ok()
                        {
                            enqueued_count += 1;
                            all_names.push(ep_name.clone());
                            recorded_new_eps.push((ep_id, ep_name));
                        }
                    }
                }
            } else {
                for (_, _, ep_id, ep_name) in candidate_new_eps {
                    all_names.push(ep_name.clone());
                    recorded_new_eps.push((ep_id, ep_name));
                }
            }

            let added_count = u32::try_from(recorded_new_eps.len()).unwrap_or(u32::MAX);
            fw.known_episodes = all_names;
            fw.new_episodes_count = fw.new_episodes_count.saturating_add(added_count);
            fw.last_checked_at = Some(unix_now());
            // 写回前核对该作品仍处于追更表（防止巡检中途用户取消追更却被末尾写回意外复活）
            let saved = self
                .write(|tx| {
                    if video_store::list_followed_keys(tx)?.contains(&fw.merge_key) {
                        video_store::upsert_followed_work(tx, &fw)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })
                .unwrap_or(false);
            if saved && !recorded_new_eps.is_empty() {
                updates.push(FollowUpdateItem {
                    merge_key: fw.merge_key,
                    title: fw.title,
                    new_episodes: recorded_new_eps,
                    enqueued_count,
                });
            }
        }
        self.events.send(Event::VideoStateChanged);
        Ok(updates)
    }

    async fn torrent_search_aggregate(
        self: &Arc<Self>,
        query: TorrentSearchQuery,
    ) -> Result<TorrentSearchAggregate, Error> {
        let (targets, mut statuses) = self.collect_active_targets(
            InstanceContractKind::Torrent,
            Op::TorrentSearch,
            None,
            false,
        )?;
        if targets.is_empty() {
            return Ok(TorrentSearchAggregate {
                torrents: Vec::new(),
                statuses,
            });
        }
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();
        let mut set = tokio::task::JoinSet::new();

        for target in targets {
            let shared = Arc::clone(self);
            let query = query.clone();
            let cancel = cancel.clone();
            set.spawn(async move {
                let payload = target
                    .instance
                    .as_ref()
                    .map(PluginInstance::to_call_payload);
                let started = Instant::now();
                let res = target
                    .runner
                    .torrent_search(
                        payload.as_ref(),
                        &query,
                        target.proxy.as_ref(),
                        Some(timeout),
                        &cancel,
                    )
                    .await;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let now_secs = unix_now();
                let now_ms = unix_now_ms();
                match res {
                    Ok(out) => {
                        if let Some(inst) = &target.instance {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_success(
                                    tx, &inst.id, elapsed, now_secs,
                                )
                            });
                        }
                        let count = out.torrents.len();
                        let inst_id = target.instance.as_ref().map(|i| i.id.clone());
                        let entries: Vec<(TorrentSourceHit, solen_plugin::TorrentSearchItem)> = out
                            .torrents
                            .into_iter()
                            .map(|item| {
                                let hit = TorrentSourceHit {
                                    plugin_id: target.plugin_id.clone(),
                                    instance_id: inst_id.clone(),
                                    instance_name: target.source_name.clone(),
                                    latency_ms: i64::try_from(elapsed).ok(),
                                    seeders: item.seeders,
                                    leechers: item.leechers,
                                };
                                (hit, item)
                            })
                            .collect();
                        (
                            SourceQueryStatus {
                                plugin_id: target.plugin_id,
                                instance_id: inst_id,
                                source_name: target.source_name,
                                contract: InstanceContractKind::Torrent,
                                state: SourceQueryState::Ok {
                                    latency_ms: elapsed,
                                    count,
                                },
                            },
                            entries,
                        )
                    }
                    Err(err) => {
                        if let Some(inst) = &target.instance
                            && should_record_instance_failure(&err)
                        {
                            let _ = shared.write(|tx| {
                                video_store::record_instance_failure(
                                    tx, &inst.id, now_ms, now_secs,
                                )?;
                                Ok(())
                            });
                        }
                        (
                            SourceQueryStatus {
                                plugin_id: target.plugin_id,
                                instance_id: target.instance.map(|i| i.id),
                                source_name: target.source_name,
                                contract: InstanceContractKind::Torrent,
                                state: sanitize_timeout_reason(&err, DEFAULT_INSTANCE_TIMEOUT_MS),
                            },
                            Vec::new(),
                        )
                    }
                }
            });
        }

        let mut all_entries = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((st, entries)) = joined {
                statuses.push(st);
                all_entries.extend(entries);
            }
        }
        let torrents = merge_torrent_hits(all_entries);
        Ok(TorrentSearchAggregate { torrents, statuses })
    }

    async fn torrent_source_files(
        self: &Arc<Self>,
        item: MergedTorrentItem,
    ) -> Result<TorrentFilesResult, Error> {
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let instances_map: BTreeMap<String, PluginInstance> = self
            .write(|tx| video_store::list_instances(tx, Some(InstanceContractKind::Torrent)))?
            .into_iter()
            .map(|i| (i.id.clone(), i))
            .collect();
        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let cancel = CancellationToken::new();

        let now_ms = unix_now_ms();
        for hit in &item.hit_sources {
            let Ok(runner) =
                self.ensure_contract_plugin(&hit.plugin_id, InstanceContractKind::Torrent)
            else {
                continue;
            };
            if !runner.plugin().manifest.ops.contains(&Op::TorrentFiles) {
                continue;
            }
            let Ok(inst_opt) = Shared::resolve_usable_instance(
                &runner,
                &instances_map,
                &hit.plugin_id,
                hit.instance_id.as_deref(),
                InstanceContractKind::Torrent,
                InstanceAccessPolicy {
                    now_ms,
                    allow_adult: false,
                    allow_half_open: false,
                },
            ) else {
                continue;
            };
            let payload = inst_opt.as_ref().map(PluginInstance::to_call_payload);
            let proxy = self.proxy_for_video_plugin(&hit.plugin_id)?;
            if let Ok(files) = runner
                .torrent_files(
                    payload.as_ref(),
                    &item.infohash,
                    proxy.as_ref(),
                    Some(timeout),
                    &cancel,
                )
                .await
            {
                return Ok(TorrentFilesResult {
                    infohash: item.infohash,
                    files: files.into_iter().collect::<Vec<TorrentFileEntry>>(),
                });
            }
        }
        Ok(TorrentFilesResult {
            infohash: item.infohash,
            files: Vec::new(),
        })
    }

    async fn run_cross_source_search(
        self: &Arc<Self>,
        req: CrossSourceSearchRequest,
        tx: mpsc::UnboundedSender<CrossSourceSearchChunk>,
        cancel: CancellationToken,
    ) {
        let trimmed = req.query.trim().to_owned();
        if trimmed.is_empty() {
            let _ = tx.send(CrossSourceSearchChunk::Done);
            return;
        }
        let mut targets = Vec::new();
        let mut video_total = 0usize;
        let mut torrent_total = 0usize;
        let mut pre_video_skipped = Vec::new();
        let mut pre_torrent_skipped = Vec::new();
        if req.include_video
            && let Ok((v_targets, v_skipped)) = self.collect_active_targets(
                InstanceContractKind::Video,
                Op::VideoSearch,
                req.only_instance_id.as_deref(),
                req.include_adult,
            )
        {
            video_total = v_targets.len() + v_skipped.len();
            pre_video_skipped = v_skipped;
            targets.extend(v_targets);
        }
        if req.include_torrent
            && let Ok((t_targets, t_skipped)) = self.collect_active_targets(
                InstanceContractKind::Torrent,
                Op::TorrentSearch,
                None,
                req.include_adult,
            )
        {
            torrent_total = t_targets.len() + t_skipped.len();
            pre_torrent_skipped = t_skipped;
            targets.extend(t_targets);
        }
        let _ = tx.send(CrossSourceSearchChunk::Started {
            video_sources: video_total,
            torrent_sources: torrent_total,
        });
        for st in pre_video_skipped {
            let _ = tx.send(CrossSourceSearchChunk::VideoHits {
                status: st,
                works: Vec::new(),
            });
        }
        for st in pre_torrent_skipped {
            let _ = tx.send(CrossSourceSearchChunk::TorrentHits {
                status: st,
                items: Vec::new(),
            });
        }
        if targets.is_empty() {
            let _ = tx.send(CrossSourceSearchChunk::Done);
            return;
        }
        if self.plugins.ensure_runtimes().await.is_err() {
            let _ = tx.send(CrossSourceSearchChunk::Done);
            return;
        }

        let timeout = Duration::from_millis(DEFAULT_INSTANCE_TIMEOUT_MS);
        let mut set = tokio::task::JoinSet::new();

        for target in targets {
            let shared = Arc::clone(self);
            let q = trimmed.clone();
            let tx_item = tx.clone();
            let cancel_item = cancel.clone();
            set.spawn(async move {
                if cancel_item.is_cancelled() {
                    return;
                }
                let payload = target
                    .instance
                    .as_ref()
                    .map(PluginInstance::to_call_payload);
                let started = Instant::now();
                match target.contract {
                    InstanceContractKind::Video => {
                        let res = target
                            .runner
                            .video_search(
                                payload.as_ref(),
                                &q,
                                None,
                                target.proxy.as_ref(),
                                Some(timeout),
                                &cancel_item,
                            )
                            .await;
                        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                        let now_secs = unix_now();
                        let now_ms = unix_now_ms();
                        let inst_id = target
                            .instance
                            .as_ref()
                            .map(|i| i.id.clone())
                            .unwrap_or_default();
                        match res {
                            Ok(page) => {
                                if let Some(inst) = &target.instance {
                                    let _ = shared.write(|db_tx| {
                                        video_store::record_instance_success(
                                            db_tx, &inst.id, elapsed, now_secs,
                                        )
                                    });
                                }
                                let count = page.works.len();
                                let works = page
                                    .works
                                    .into_iter()
                                    .map(|w| {
                                        let src = WorkSourceRef {
                                            plugin_id: target.plugin_id.clone(),
                                            instance_id: inst_id.clone(),
                                            instance_name: target.source_name.clone(),
                                            work_id: w.id.clone(),
                                            latency_ms: i64::try_from(elapsed).ok(),
                                            circuit_open: false,
                                        };
                                        (src, w)
                                    })
                                    .collect();
                                let _ = tx_item.send(CrossSourceSearchChunk::VideoHits {
                                    status: SourceQueryStatus {
                                        plugin_id: target.plugin_id,
                                        instance_id: target.instance.map(|i| i.id),
                                        source_name: target.source_name,
                                        contract: InstanceContractKind::Video,
                                        state: SourceQueryState::Ok {
                                            latency_ms: elapsed,
                                            count,
                                        },
                                    },
                                    works,
                                });
                            }
                            Err(err) => {
                                if matches!(err, PluginError::Cancelled)
                                    || cancel_item.is_cancelled()
                                {
                                    return;
                                }
                                if let Some(inst) = &target.instance
                                    && should_record_instance_failure(&err)
                                {
                                    let _ = shared.write(|db_tx| {
                                        video_store::record_instance_failure(
                                            db_tx, &inst.id, now_ms, now_secs,
                                        )?;
                                        Ok(())
                                    });
                                }
                                let _ = tx_item.send(CrossSourceSearchChunk::VideoHits {
                                    status: SourceQueryStatus {
                                        plugin_id: target.plugin_id,
                                        instance_id: target.instance.map(|i| i.id),
                                        source_name: target.source_name,
                                        contract: InstanceContractKind::Video,
                                        state: sanitize_timeout_reason(
                                            &err,
                                            DEFAULT_INSTANCE_TIMEOUT_MS,
                                        ),
                                    },
                                    works: Vec::new(),
                                });
                            }
                        }
                    }
                    InstanceContractKind::Torrent => {
                        let res = target
                            .runner
                            .torrent_search(
                                payload.as_ref(),
                                &TorrentSearchQuery {
                                    q,
                                    category: None,
                                    sort: Some("seeders".to_owned()),
                                    cursor: None,
                                },
                                target.proxy.as_ref(),
                                Some(timeout),
                                &cancel_item,
                            )
                            .await;
                        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                        let now_secs = unix_now();
                        let now_ms = unix_now_ms();
                        let inst_id = target.instance.as_ref().map(|i| i.id.clone());
                        match res {
                            Ok(out) => {
                                if let Some(inst) = &target.instance {
                                    let _ = shared.write(|db_tx| {
                                        video_store::record_instance_success(
                                            db_tx, &inst.id, elapsed, now_secs,
                                        )
                                    });
                                }
                                let count = out.torrents.len();
                                let items = out
                                    .torrents
                                    .into_iter()
                                    .map(|item| {
                                        let hit = TorrentSourceHit {
                                            plugin_id: target.plugin_id.clone(),
                                            instance_id: inst_id.clone(),
                                            instance_name: target.source_name.clone(),
                                            latency_ms: i64::try_from(elapsed).ok(),
                                            seeders: item.seeders,
                                            leechers: item.leechers,
                                        };
                                        (hit, item)
                                    })
                                    .collect();
                                let _ = tx_item.send(CrossSourceSearchChunk::TorrentHits {
                                    status: SourceQueryStatus {
                                        plugin_id: target.plugin_id,
                                        instance_id: inst_id,
                                        source_name: target.source_name,
                                        contract: InstanceContractKind::Torrent,
                                        state: SourceQueryState::Ok {
                                            latency_ms: elapsed,
                                            count,
                                        },
                                    },
                                    items,
                                });
                            }
                            Err(err) => {
                                if matches!(err, PluginError::Cancelled)
                                    || cancel_item.is_cancelled()
                                {
                                    return;
                                }
                                if let Some(inst) = &target.instance
                                    && should_record_instance_failure(&err)
                                {
                                    let _ = shared.write(|db_tx| {
                                        video_store::record_instance_failure(
                                            db_tx, &inst.id, now_ms, now_secs,
                                        )?;
                                        Ok(())
                                    });
                                }
                                let _ = tx_item.send(CrossSourceSearchChunk::TorrentHits {
                                    status: SourceQueryStatus {
                                        plugin_id: target.plugin_id,
                                        instance_id: inst_id,
                                        source_name: target.source_name,
                                        contract: InstanceContractKind::Torrent,
                                        state: sanitize_timeout_reason(
                                            &err,
                                            DEFAULT_INSTANCE_TIMEOUT_MS,
                                        ),
                                    },
                                    items: Vec::new(),
                                });
                            }
                        }
                    }
                }
            });
        }

        while set.join_next().await.is_some() {}
        let _ = tx.send(CrossSourceSearchChunk::Done);
    }
}

fn normalize_ep_match(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
