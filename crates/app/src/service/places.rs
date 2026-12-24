//! 协议第 3 版功能区聚合、位置操作、统一粘贴解析、两阶段游标分批下载与 HTTPS 图片代理服务层。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hs_m3u8_core::{CancellationToken, Url};
use solen_plugin::{
    ContainerRef, GenericItemOpen, GenericPage, Op, PROTOCOL_V3, PluginError, ResolveUrlOutput,
    Runner, StorageListOutput, StorageResolveOutput, StorageRoot,
};
use tokio::task::JoinHandle;

use super::resolve::proxy_url_for;
use super::{Handle, Shared, lock, unix_now};
use crate::batch_rules::validate_relative_subfolder;
use crate::places::{
    BulkDownloadResult, BulkDownloadSource, BulkDownloadSummary, ContainerPreview, NewPinnedPlace,
    NewRecentPlace, PasteClaimCandidate, PasteResolution, PinnedPlace, PlaceAccountListEntry,
    PlaceAccountRow, PlacesSidebar, ProxiedImage, RecentPlace, WorkspaceCapabilities,
};
use crate::places_store;
use crate::plugins::PluginAccountState;
use crate::store::{self, NewPending};
use crate::{Error, Task, TaskId};

/// 阶段一递归遍历允许收集的最大文件条目数（防异常目录树耗尽内存）。
const MAX_BULK_FILES: usize = 5000;
/// 阶段一单源遍历允许翻页的最大总页数（防损坏插件返回死循环游标）。
const MAX_BULK_PAGES: usize = 500;
/// 阶段二确认后每次原子入队的批次大小。
const BULK_ENQUEUE_BATCH_SIZE: usize = 32;

/// 阶段一收集出的单条待下载计划项（确认前纯内存驻留，绝不落库）。
#[derive(Debug, Clone)]
enum PlannedBulkItem {
    StorageFile {
        root: String,
        path: String,
        name: String,
        relative_dir: Option<String>,
        size: Option<u64>,
    },
    GenericDownload {
        title: String,
        url: Url,
        headers: Vec<(String, String)>,
        expected_checksum: Option<String>,
        relative_dir: Option<String>,
        size: Option<u64>,
    },
}

struct PreparedBulkPlan {
    plugin_id: String,
    account_id: Option<String>,
    items: Vec<PlannedBulkItem>,
    cancel: CancellationToken,
}

/// 服务内管理整文件夹 / 筛选结果两阶段游标分批计划的注册表。
pub(super) struct BulkDownloadRegistry {
    seq: AtomicU64,
    /// 正在统计（阶段一）的取消令牌，便于中途取消。
    preparing: Mutex<HashMap<String, CancellationToken>>,
    /// 统计完成、等待确认或正在分批入队（阶段二）的计划。
    plans: Mutex<HashMap<String, Arc<PreparedBulkPlan>>>,
}

impl BulkDownloadRegistry {
    pub(super) fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            preparing: Mutex::new(HashMap::new()),
            plans: Mutex::new(HashMap::new()),
        }
    }

    fn next_id(&self) -> String {
        let id = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("bulk-{id}")
    }

    pub(super) fn cancel(&self, plan_id: &str) -> bool {
        let mut cancelled = false;
        if let Some(tok) = lock(&self.preparing).remove(plan_id) {
            tok.cancel();
            cancelled = true;
        }
        if let Some(plan) = lock(&self.plans).remove(plan_id) {
            plan.cancel.cancel();
            cancelled = true;
        }
        cancelled
    }

    pub(super) fn cancel_all(&self) {
        for (_, tok) in lock(&self.preparing).drain() {
            tok.cancel();
        }
        for (_, plan) in lock(&self.plans).drain() {
            plan.cancel.cancel();
        }
    }
}

impl Handle {
    /// 汇总当前顶层功能区可见性（0 插件时全为 `false`，界面与纯下载器一致）。
    pub fn workspace_capabilities(&self) -> WorkspaceCapabilities {
        self.shared.workspace_capabilities()
    }

    /// 聚合位置左栏三组状态（常用 / 账户［同插件多账户各占一行］ / 最近打开［自动清理超过 7 天］）。
    pub fn places_sidebar(&self) -> Result<PlacesSidebar, Error> {
        self.shared.places_sidebar()
    }

    /// 新增或更新一条「常用」固定位置。
    pub fn pin_place(&self, input: NewPinnedPlace) -> Result<PinnedPlace, Error> {
        self.shared.pin_place(input)
    }

    /// 取消固定指定编号的「常用」位置。
    pub fn unpin_place(&self, id: i64) -> Result<(), Error> {
        self.shared.unpin_place(id)
    }

    /// 记录一次非账户「最近打开」（重复打开刷新时间戳，自动清理超过 7 天条目）。
    pub fn record_recent_place(&self, input: NewRecentPlace) -> Result<RecentPlace, Error> {
        self.shared.record_recent_place(input)
    }

    /// 将指定「最近打开」条目一键固定至「常用」。
    pub fn pin_recent_place(&self, recent_id: i64) -> Result<PinnedPlace, Error> {
        self.shared.pin_recent_place(recent_id)
    }

    /// 统一 URL / 粘贴解析入口（供 `⌘K` 浮层与下载页输入框/拖拽/剪贴板共用）。
    ///
    /// - 多插件同时认领且未指定 `preferred_plugin` 时返回全部候选插件 + 普通链接兜底；
    /// - 命中声明 `claims.resolve_url` 的协议 3 插件时，单文件返回 `DirectDownload`，容器引用返回 `OpenContainer`（附第一层预览数据），绝不误建假视频任务。
    pub fn inspect_paste(
        &self,
        text: &str,
        preferred_plugin: Option<String>,
    ) -> JoinHandle<Result<PasteResolution, Error>> {
        let shared = self.shared.clone();
        let text = text.to_owned();
        self.runtime().spawn(async move {
            shared
                .inspect_paste(&text, preferred_plugin.as_deref())
                .await
        })
    }

    /// 调用插件协议 3 `storage.roots`。
    pub fn storage_roots(
        &self,
        plugin_id: &str,
        account_id: Option<String>,
    ) -> JoinHandle<Result<Vec<StorageRoot>, Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        self.runtime().spawn(async move {
            shared
                .storage_roots(&plugin_id, account_id.as_deref())
                .await
        })
    }

    /// 调用插件协议 3 `storage.list`。
    pub fn storage_list(
        &self,
        plugin_id: &str,
        account_id: Option<String>,
        root: String,
        path: String,
        cursor: Option<String>,
    ) -> JoinHandle<Result<StorageListOutput, Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        self.runtime().spawn(async move {
            shared
                .storage_list(
                    &plugin_id,
                    account_id.as_deref(),
                    &root,
                    &path,
                    cursor.as_deref(),
                )
                .await
        })
    }

    /// 调用插件协议 3 `storage.resolve`。
    pub fn storage_resolve(
        &self,
        plugin_id: &str,
        account_id: Option<String>,
        root: String,
        path: String,
    ) -> JoinHandle<Result<StorageResolveOutput, Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        self.runtime().spawn(async move {
            shared
                .storage_resolve(&plugin_id, account_id.as_deref(), &root, &path)
                .await
        })
    }

    /// 调用插件协议 3 `generic.list`。
    pub fn generic_list(
        &self,
        plugin_id: &str,
        account_id: Option<String>,
        target: String,
        cursor: Option<String>,
    ) -> JoinHandle<Result<GenericPage, Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        self.runtime().spawn(async move {
            shared
                .generic_list(
                    &plugin_id,
                    account_id.as_deref(),
                    &target,
                    cursor.as_deref(),
                )
                .await
        })
    }

    /// 调用插件协议 3 `generic.search`。
    pub fn generic_search(
        &self,
        plugin_id: &str,
        account_id: Option<String>,
        q: String,
        filters: BTreeMap<String, serde_json::Value>,
        cursor: Option<String>,
    ) -> JoinHandle<Result<GenericPage, Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        self.runtime().spawn(async move {
            shared
                .generic_search(
                    &plugin_id,
                    account_id.as_deref(),
                    &q,
                    &filters,
                    cursor.as_deref(),
                )
                .await
        })
    }

    /// 整文件夹 / 筛选结果下载阶段一：按游标分批统计并产出「共 N 个文件 · 约 X GB」确认摘要（绝不提前建任务）。
    pub fn prepare_bulk_download(
        &self,
        source: BulkDownloadSource,
    ) -> JoinHandle<Result<BulkDownloadSummary, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.prepare_bulk_download(source).await })
    }

    /// 整文件夹 / 筛选结果下载阶段二：用户确认后按批保留子目录层级原子入队，中途取消绝不残留半批任务。
    pub fn confirm_bulk_download(
        &self,
        plan_id: &str,
        folder: Option<PathBuf>,
    ) -> JoinHandle<Result<BulkDownloadResult, Error>> {
        let shared = self.shared.clone();
        let plan_id = plan_id.to_owned();
        self.runtime()
            .spawn(async move { shared.confirm_bulk_download(&plan_id, folder).await })
    }

    /// 取消统计中或待确认/入队中的整文件夹下载计划。
    pub fn cancel_bulk_download(&self, plan_id: &str) -> bool {
        self.shared.bulk_downloads.cancel(plan_id)
    }

    /// 通过宿主受控代理加载契约 HTTPS 图片（仅允许 `https://`、无用户凭据、SSRF 防护、内存与磁盘缓存）。
    pub fn fetch_contract_image(&self, url: &str) -> JoinHandle<Result<ProxiedImage, Error>> {
        let shared = self.shared.clone();
        let url = url.to_owned();
        self.runtime()
            .spawn(async move { shared.fetch_contract_image(&url).await })
    }
}

impl Shared {
    pub(super) fn workspace_capabilities(&self) -> WorkspaceCapabilities {
        let plugins = self.plugins_list();
        let mut has_video = false;
        let mut has_places = false;
        let mut has_search = false;
        for info in plugins {
            if !info.enabled || matches!(info.state, crate::PluginState::Broken(_)) {
                continue;
            }
            let Some(provides) = &info.provides else {
                continue;
            };
            if provides.contributes_video() {
                has_video = true;
            }
            if provides.contributes_places() {
                has_places = true;
            }
            if provides
                .generic
                .as_ref()
                .is_some_and(|g| g.search.is_some())
                || provides.video.as_ref().is_some_and(|v| v.search)
                || provides.torrent.is_some()
            {
                has_search = true;
            }
        }
        WorkspaceCapabilities {
            has_video,
            has_places,
            has_search,
            show_section_switcher: has_video || has_places,
        }
    }

    pub(super) fn places_sidebar(&self) -> Result<PlacesSidebar, Error> {
        let now = unix_now();
        let (pinned, recent) = self.write(|tx| {
            let pinned = places_store::list_pinned_places(tx)?;
            let recent = places_store::list_recent_places(tx, now)?;
            Ok((pinned, recent))
        })?;
        let plugins = self.plugins_list();
        let mut accounts = Vec::new();
        for info in plugins {
            if !info.enabled || matches!(info.state, crate::PluginState::Broken(_)) {
                continue;
            }
            let Some(provides) = &info.provides else {
                continue;
            };
            let has_storage = provides.storage.is_some();
            let generic_lists: Vec<PlaceAccountListEntry> = provides
                .generic
                .as_ref()
                .map(|g| {
                    g.lists
                        .iter()
                        .map(|entry| PlaceAccountListEntry {
                            id: entry.id.clone(),
                            title: entry.title.clone(),
                            title_i18n: entry.title_i18n.clone(),
                            requires_account: entry.requires_account,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !has_storage && generic_lists.is_empty() {
                continue;
            }
            let requires_accounts = provides.storage.as_ref().is_some_and(|s| s.accounts)
                || generic_lists.iter().any(|l| l.requires_account);

            if !info.accounts.is_empty() {
                // 同一插件多个已登录账号各占一行
                for acc in &info.accounts {
                    accounts.push(PlaceAccountRow {
                        plugin_id: info.id.clone(),
                        plugin_name: info.name.clone(),
                        plugin_name_i18n: info.name_i18n.clone(),
                        account_id: Some(acc.account_id.clone()),
                        account_name: Some(acc.name.clone()),
                        account_handle: acc.handle.clone(),
                        account_state: Some(acc.state),
                        has_storage,
                        generic_lists: generic_lists.clone(),
                    });
                }
            } else if !requires_accounts || generic_lists.iter().any(|l| !l.requires_account) {
                // 公开免登录源（或包含免登录通用列表的源）在账户区占一行
                let visible_lists: Vec<PlaceAccountListEntry> = generic_lists
                    .into_iter()
                    .filter(|l| !l.requires_account)
                    .collect();
                accounts.push(PlaceAccountRow {
                    plugin_id: info.id.clone(),
                    plugin_name: info.name.clone(),
                    plugin_name_i18n: info.name_i18n.clone(),
                    account_id: None,
                    account_name: None,
                    account_handle: None,
                    account_state: None,
                    has_storage: provides.storage.as_ref().is_some_and(|s| !s.accounts),
                    generic_lists: visible_lists,
                });
            }
        }
        Ok(PlacesSidebar {
            pinned,
            accounts,
            recent,
        })
    }

    pub(super) fn pin_place(&self, input: NewPinnedPlace) -> Result<PinnedPlace, Error> {
        let now = unix_now();
        self.write(|tx| {
            if let Some(acc) = &input.account_id {
                let accounts = store::plugin_accounts(tx, &input.plugin_id)?;
                if !accounts.iter().any(|a| a.account_id == *acc) {
                    return Err(Error::InvalidInput(format!(
                        "账号 {acc} 不属于插件 {}",
                        input.plugin_id
                    )));
                }
            }
            places_store::upsert_pinned_place(tx, &input, now)
        })
    }

    pub(super) fn unpin_place(&self, id: i64) -> Result<(), Error> {
        self.write(|tx| {
            let deleted = places_store::delete_pinned_place(tx, id)?;
            if !deleted {
                return Err(Error::InvalidInput(format!("固定位置 {id} 不存在")));
            }
            Ok(())
        })
    }

    pub(super) fn record_recent_place(&self, input: NewRecentPlace) -> Result<RecentPlace, Error> {
        let now = unix_now();
        self.write(|tx| places_store::record_recent_place(tx, &input, now))
    }

    pub(super) fn pin_recent_place(&self, recent_id: i64) -> Result<PinnedPlace, Error> {
        let now = unix_now();
        self.write(|tx| places_store::pin_recent_place(tx, recent_id, now))
    }

    /// 严格校验并返回 `(Runner, validated_account_id)`：保证协议 >= 3、插件启用未损坏，且 `account_id` 严格归属该插件（绝不跨插件串用）。
    fn resolve_contract_runner(
        &self,
        plugin_id: &str,
        requested_account: Option<&str>,
    ) -> Result<(Arc<Runner>, Option<String>), Error> {
        let Some(runner) = self.plugins.runner(plugin_id) else {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未安装、未启用或不可用"
            )));
        };
        if runner.plugin().manifest.protocol < PROTOCOL_V3 {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 为协议第 {} 版，不支持协议第 3 版契约",
                runner.plugin().manifest.protocol
            )));
        }
        let account_id = match requested_account {
            Some(acc) => {
                solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
                if lock(&self.logging_out_accounts)
                    .contains(&(plugin_id.to_owned(), acc.to_owned()))
                {
                    return Err(Error::InvalidInput(format!(
                        "插件 {plugin_id} 的账号 {acc} 正在退出登录"
                    )));
                }
                let owns = self.write(|tx| {
                    Ok(store::plugin_accounts(tx, plugin_id)?
                        .into_iter()
                        .any(|a| a.account_id == acc))
                })?;
                if !owns {
                    return Err(Error::InvalidInput(format!(
                        "账号 {acc} 不属于插件 {plugin_id}"
                    )));
                }
                Some(acc.to_owned())
            }
            None => None,
        };
        Ok((runner, account_id))
    }

    /// 解析某插件当前默认有效账号（仅取该插件自己的 `active` 默认账号，绝不跨插件读取）。
    fn active_default_account_for(&self, plugin_id: &str) -> Result<Option<String>, Error> {
        self.write(|tx| {
            let accounts = store::plugin_accounts(tx, plugin_id)?;
            Ok(accounts
                .into_iter()
                .find(|a| a.is_default && a.state == PluginAccountState::Active)
                .map(|a| a.account_id))
        })
    }

    fn proxy_for_plugin(&self, plugin_id: &str) -> Result<Option<Url>, Error> {
        let proxy = self.settings()?.proxy;
        let probe = self.plugins.probe_url_for_proxy(plugin_id);
        proxy_url_for(&proxy, &probe).map_err(plugin_err_to_app)
    }

    pub(super) async fn storage_roots(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: Option<&str>,
    ) -> Result<Vec<StorageRoot>, Error> {
        let (runner, validated_acc) = self.resolve_contract_runner(plugin_id, account_id)?;
        let proxy_url = self.proxy_for_plugin(plugin_id)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let cancel = CancellationToken::new();
        runner
            .storage_roots(validated_acc.as_deref(), proxy_url.as_ref(), &cancel)
            .await
            .map_err(plugin_err_to_app)
    }

    pub(super) async fn storage_list(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: Option<&str>,
        root: &str,
        path: &str,
        cursor: Option<&str>,
    ) -> Result<StorageListOutput, Error> {
        let (runner, validated_acc) = self.resolve_contract_runner(plugin_id, account_id)?;
        let proxy_url = self.proxy_for_plugin(plugin_id)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let cancel = CancellationToken::new();
        runner
            .storage_list(
                validated_acc.as_deref(),
                root,
                path,
                cursor,
                proxy_url.as_ref(),
                &cancel,
            )
            .await
            .map_err(plugin_err_to_app)
    }

    pub(super) async fn storage_resolve(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: Option<&str>,
        root: &str,
        path: &str,
    ) -> Result<StorageResolveOutput, Error> {
        let (runner, validated_acc) = self.resolve_contract_runner(plugin_id, account_id)?;
        let proxy_url = self.proxy_for_plugin(plugin_id)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let cancel = CancellationToken::new();
        runner
            .storage_resolve(
                validated_acc.as_deref(),
                root,
                path,
                proxy_url.as_ref(),
                &cancel,
            )
            .await
            .map_err(plugin_err_to_app)
    }

    pub(super) async fn generic_list(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: Option<&str>,
        target: &str,
        cursor: Option<&str>,
    ) -> Result<GenericPage, Error> {
        let (runner, validated_acc) = self.resolve_contract_runner(plugin_id, account_id)?;
        let proxy_url = self.proxy_for_plugin(plugin_id)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let cancel = CancellationToken::new();
        runner
            .generic_list(
                validated_acc.as_deref(),
                target,
                cursor,
                proxy_url.as_ref(),
                &cancel,
            )
            .await
            .map_err(plugin_err_to_app)
    }

    pub(super) async fn generic_search(
        self: &Arc<Self>,
        plugin_id: &str,
        account_id: Option<&str>,
        q: &str,
        filters: &BTreeMap<String, serde_json::Value>,
        cursor: Option<&str>,
    ) -> Result<GenericPage, Error> {
        let (runner, validated_acc) = self.resolve_contract_runner(plugin_id, account_id)?;
        let proxy_url = self.proxy_for_plugin(plugin_id)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let cancel = CancellationToken::new();
        runner
            .generic_search(
                validated_acc.as_deref(),
                q,
                filters,
                cursor,
                proxy_url.as_ref(),
                &cancel,
            )
            .await
            .map_err(plugin_err_to_app)
    }

    /// 统一 URL 粘贴解析（供 `⌘K` 与下载页共用）：收集全部认领候选插件、执行协议 3 `claims.resolve_url` 并预加载容器首层数据。
    pub(super) async fn inspect_paste(
        self: &Arc<Self>,
        raw_text: &str,
        preferred_plugin: Option<&str>,
    ) -> Result<PasteResolution, Error> {
        let trimmed = raw_text.trim();
        let url = Url::parse(trimmed)
            .map_err(|err| Error::InvalidInput(format!("请输入合法的网址：{err}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Ok(PasteResolution::PlainUrl {
                url: url.to_string(),
            });
        }

        let claims = self.plugins.claims();
        let (matched_ids, is_drm) = claims.matching_plugins_sync(&url);
        if matched_ids.is_empty() && is_drm {
            return Ok(PasteResolution::Drm {
                url: url.to_string(),
                plugin_id: String::new(),
            });
        }
        if matched_ids.is_empty() {
            return Ok(PasteResolution::PlainUrl {
                url: url.to_string(),
            });
        }

        let target_plugin_id = if let Some(chosen) = preferred_plugin {
            if !matched_ids.iter().any(|id| id == chosen) {
                return Err(Error::InvalidInput(format!(
                    "插件 {chosen} 未认领网址 {}",
                    url.as_str()
                )));
            }
            chosen.to_owned()
        } else if matched_ids.len() >= 2 {
            // 多插件同时认领：返回全部候选插件行（不因 site_plugin 裁剪），外加普通链接兜底
            let all_info = self.plugins_list();
            let candidates = matched_ids
                .iter()
                .map(|pid| {
                    if let Some(info) = all_info.iter().find(|p| p.id == *pid) {
                        PasteClaimCandidate {
                            plugin_id: info.id.clone(),
                            plugin_name: info.name.clone(),
                            plugin_name_i18n: info.name_i18n.clone(),
                            protocol: info.protocol,
                            has_provides: info.provides.is_some(),
                        }
                    } else {
                        PasteClaimCandidate {
                            plugin_id: pid.clone(),
                            plugin_name: pid.clone(),
                            plugin_name_i18n: Default::default(),
                            protocol: 1,
                            has_provides: false,
                        }
                    }
                })
                .collect();
            return Ok(PasteResolution::Ambiguous {
                url: url.to_string(),
                candidates,
                allow_plain_download: true,
            });
        } else {
            matched_ids[0].clone()
        };

        let Some(runner) = self.plugins.runner(&target_plugin_id) else {
            return Ok(PasteResolution::PlainUrl {
                url: url.to_string(),
            });
        };
        let manifest = &runner.plugin().manifest;
        if manifest.protocol < PROTOCOL_V3 || !manifest.ops.contains(&Op::ClaimsResolveUrl) {
            return Ok(PasteResolution::LegacyPlugin {
                url: url.to_string(),
                plugin_id: target_plugin_id,
            });
        }

        let account_id = self.active_default_account_for(&target_plugin_id)?;
        let proxy = self.settings()?.proxy;
        let proxy_url = proxy_url_for(&proxy, &url).map_err(plugin_err_to_app)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;
        let cancel = CancellationToken::new();

        let output = match runner
            .resolve_url(&url, account_id.as_deref(), proxy_url.as_ref(), &cancel)
            .await
        {
            Ok(out) => out,
            Err(PluginError::Unsupported(_)) => {
                return Ok(PasteResolution::PlainUrl {
                    url: url.to_string(),
                });
            }
            Err(err) => return Err(plugin_err_to_app(err)),
        };

        match output {
            ResolveUrlOutput::Download(mut items) => {
                if items.len() == 1 {
                    let item = items.remove(0);
                    Ok(PasteResolution::DirectDownload {
                        url: url.to_string(),
                        plugin_id: target_plugin_id,
                        account_id,
                        item,
                    })
                } else {
                    Ok(PasteResolution::DownloadBatch {
                        url: url.to_string(),
                        plugin_id: target_plugin_id,
                        account_id,
                        items,
                    })
                }
            }
            ResolveUrlOutput::Open(container) => {
                let preview = self
                    .load_container_first_layer(
                        &runner,
                        &target_plugin_id,
                        account_id.as_deref(),
                        &container,
                        proxy_url.as_ref(),
                        &cancel,
                    )
                    .await;
                Ok(PasteResolution::OpenContainer {
                    url: url.to_string(),
                    plugin_id: target_plugin_id,
                    account_id,
                    container,
                    preview: Box::new(preview),
                })
            }
        }
    }

    async fn load_container_first_layer(
        &self,
        runner: &Arc<Runner>,
        plugin_id: &str,
        default_account: Option<&str>,
        container: &ContainerRef,
        proxy_url: Option<&Url>,
        cancel: &CancellationToken,
    ) -> ContainerPreview {
        match container {
            ContainerRef::Video(v) => ContainerPreview::Video(v.clone()),
            ContainerRef::Storage(s) => {
                let effective_account = match s.account.as_deref() {
                    Some(req_acc) => match self.resolve_contract_runner(plugin_id, Some(req_acc)) {
                        Ok((_, acc)) => acc,
                        Err(err) => {
                            return ContainerPreview::Error {
                                message: err.to_string(),
                                account_required: false,
                            };
                        }
                    },
                    None => default_account.map(str::to_owned),
                };
                match runner
                    .storage_list(
                        effective_account.as_deref(),
                        &s.root,
                        &s.path,
                        None,
                        proxy_url,
                        cancel,
                    )
                    .await
                {
                    Ok(page) => ContainerPreview::Storage(page),
                    Err(PluginError::AccountRequired { message, .. }) => ContainerPreview::Error {
                        message,
                        account_required: true,
                    },
                    Err(err) => ContainerPreview::Error {
                        message: err.to_string(),
                        account_required: false,
                    },
                }
            }
            ContainerRef::Generic(g) => {
                let effective_account = match g.account.as_deref() {
                    Some(req_acc) => match self.resolve_contract_runner(plugin_id, Some(req_acc)) {
                        Ok((_, acc)) => acc,
                        Err(err) => {
                            return ContainerPreview::Error {
                                message: err.to_string(),
                                account_required: false,
                            };
                        }
                    },
                    None => default_account.map(str::to_owned),
                };
                match runner
                    .generic_list(
                        effective_account.as_deref(),
                        &g.target,
                        None,
                        proxy_url,
                        cancel,
                    )
                    .await
                {
                    Ok(page) => ContainerPreview::Generic(Box::new(page)),
                    Err(PluginError::AccountRequired { message, .. }) => ContainerPreview::Error {
                        message,
                        account_required: true,
                    },
                    Err(err) => ContainerPreview::Error {
                        message: err.to_string(),
                        account_required: false,
                    },
                }
            }
        }
    }

    /// 整文件夹 / 筛选结果下载阶段一：游标遍历统计（实时可取消、确认前零写库）。
    pub(super) async fn prepare_bulk_download(
        self: &Arc<Self>,
        source: BulkDownloadSource,
    ) -> Result<BulkDownloadSummary, Error> {
        let plan_id = self.bulk_downloads.next_id();
        let cancel = CancellationToken::new();
        lock(&self.bulk_downloads.preparing).insert(plan_id.clone(), cancel.clone());

        let result = self
            .prepare_bulk_download_inner(&plan_id, source, &cancel)
            .await;
        lock(&self.bulk_downloads.preparing).remove(&plan_id);
        result
    }

    async fn prepare_bulk_download_inner(
        self: &Arc<Self>,
        plan_id: &str,
        source: BulkDownloadSource,
        cancel: &CancellationToken,
    ) -> Result<BulkDownloadSummary, Error> {
        let (plugin_id, account_id, source_title, items, truncated) = match source {
            BulkDownloadSource::StorageFolder {
                plugin_id,
                account_id,
                root,
                path,
            } => {
                let (runner, validated_acc) =
                    self.resolve_contract_runner(&plugin_id, account_id.as_deref())?;
                let proxy_url = self.proxy_for_plugin(&plugin_id)?;
                self.plugins
                    .ensure_runtimes()
                    .await
                    .map_err(plugin_err_to_app)?;

                let mut collected = Vec::new();
                let mut queue: VecDeque<(String, Option<String>)> = VecDeque::new();
                let mut visited_dirs: BTreeSet<String> = BTreeSet::new();
                queue.push_back((path.clone(), None));
                visited_dirs.insert(path.clone());
                let mut pages_fetched = 0usize;
                let mut truncated = false;

                'walk: while let Some((dir_path, rel_prefix)) = queue.pop_front() {
                    let mut cursor: Option<String> = None;
                    let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
                    loop {
                        if cancel.is_cancelled() {
                            return Err(Error::InvalidInput("已取消统计".to_owned()));
                        }
                        if pages_fetched >= MAX_BULK_PAGES || collected.len() >= MAX_BULK_FILES {
                            truncated = true;
                            break 'walk;
                        }
                        pages_fetched += 1;
                        let page = runner
                            .storage_list(
                                validated_acc.as_deref(),
                                &root,
                                &dir_path,
                                cursor.as_deref(),
                                proxy_url.as_ref(),
                                cancel,
                            )
                            .await
                            .map_err(plugin_err_to_app)?;
                        for entry in page.entries {
                            if entry.dir {
                                let safe_seg = sanitize_rel_segment(&entry.name);
                                if let Some(seg) = safe_seg
                                    && visited_dirs.insert(entry.path.clone())
                                {
                                    let child_rel = match &rel_prefix {
                                        Some(parent) => format!("{parent}/{seg}"),
                                        None => seg,
                                    };
                                    queue.push_back((entry.path, Some(child_rel)));
                                }
                            } else {
                                if collected.len() >= MAX_BULK_FILES {
                                    truncated = true;
                                    break 'walk;
                                }
                                collected.push(PlannedBulkItem::StorageFile {
                                    root: root.clone(),
                                    path: entry.path,
                                    name: entry.name,
                                    relative_dir: rel_prefix.clone(),
                                    size: entry.size,
                                });
                            }
                        }
                        match page.next {
                            Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                            _ => break,
                        }
                    }
                }
                let title = if path.trim_matches('/').is_empty() {
                    root
                } else {
                    path
                };
                (plugin_id, validated_acc, title, collected, truncated)
            }
            BulkDownloadSource::GenericTarget {
                plugin_id,
                account_id,
                target,
            } => {
                let (runner, validated_acc) =
                    self.resolve_contract_runner(&plugin_id, account_id.as_deref())?;
                let proxy_url = self.proxy_for_plugin(&plugin_id)?;
                self.plugins
                    .ensure_runtimes()
                    .await
                    .map_err(plugin_err_to_app)?;

                let (title, collected, truncated) = collect_generic_pages(
                    |cursor| {
                        let runner = runner.clone();
                        let acc = validated_acc.clone();
                        let target = target.clone();
                        let proxy = proxy_url.clone();
                        let cancel = cancel.clone();
                        async move {
                            runner
                                .generic_list(
                                    acc.as_deref(),
                                    &target,
                                    cursor.as_deref(),
                                    proxy.as_ref(),
                                    &cancel,
                                )
                                .await
                        }
                    },
                    &target,
                    cancel,
                )
                .await?;
                (plugin_id, validated_acc, title, collected, truncated)
            }
            BulkDownloadSource::GenericSearch {
                plugin_id,
                account_id,
                q,
                filters,
            } => {
                let (runner, validated_acc) =
                    self.resolve_contract_runner(&plugin_id, account_id.as_deref())?;
                let proxy_url = self.proxy_for_plugin(&plugin_id)?;
                self.plugins
                    .ensure_runtimes()
                    .await
                    .map_err(plugin_err_to_app)?;

                let (title, collected, truncated) = collect_generic_pages(
                    |cursor| {
                        let runner = runner.clone();
                        let acc = validated_acc.clone();
                        let q = q.clone();
                        let filters = filters.clone();
                        let proxy = proxy_url.clone();
                        let cancel = cancel.clone();
                        async move {
                            runner
                                .generic_search(
                                    acc.as_deref(),
                                    &q,
                                    &filters,
                                    cursor.as_deref(),
                                    proxy.as_ref(),
                                    &cancel,
                                )
                                .await
                        }
                    },
                    &q,
                    cancel,
                )
                .await?;
                (plugin_id, validated_acc, title, collected, truncated)
            }
        };

        if cancel.is_cancelled() {
            return Err(Error::InvalidInput("已取消统计".to_owned()));
        }

        let mut total_bytes = 0u64;
        let mut has_unknown_sizes = false;
        for item in &items {
            let size = match item {
                PlannedBulkItem::StorageFile { size, .. }
                | PlannedBulkItem::GenericDownload { size, .. } => *size,
            };
            match size {
                Some(b) => total_bytes = total_bytes.saturating_add(b),
                None => has_unknown_sizes = true,
            }
        }
        let summary = BulkDownloadSummary {
            plan_id: plan_id.to_owned(),
            source_title,
            file_count: items.len(),
            total_bytes,
            has_unknown_sizes,
            truncated_by_limit: truncated,
        };
        let plan = Arc::new(PreparedBulkPlan {
            plugin_id,
            account_id,
            items,
            cancel: CancellationToken::new(),
        });
        lock(&self.bulk_downloads.plans).insert(plan_id.to_owned(), plan);
        Ok(summary)
    }

    /// 整文件夹 / 筛选结果下载阶段二：用户确认后分批解析并按批原子入队，中途取消不残留未确认半批任务。
    pub(super) async fn confirm_bulk_download(
        self: &Arc<Self>,
        plan_id: &str,
        folder: Option<PathBuf>,
    ) -> Result<BulkDownloadResult, Error> {
        let Some(plan) = lock(&self.bulk_downloads.plans).get(plan_id).cloned() else {
            return Err(Error::InvalidInput(format!(
                "批量下载计划 {plan_id} 不存在或已取消"
            )));
        };
        let base_folder = match folder {
            Some(f) if f.is_absolute() => f,
            Some(f) => return Err(Error::RelativeFolder(f)),
            None => self
                .settings()?
                .folder
                .ok_or_else(|| Error::InvalidInput("未配置默认保存目录".to_owned()))?,
        };
        let (runner, validated_acc) =
            self.resolve_contract_runner(&plan.plugin_id, plan.account_id.as_deref())?;
        let proxy_url = self.proxy_for_plugin(&plan.plugin_id)?;
        self.plugins
            .ensure_runtimes()
            .await
            .map_err(plugin_err_to_app)?;

        let mut all_task_ids = Vec::new();
        let mut was_cancelled = false;

        for chunk in plan.items.chunks(BULK_ENQUEUE_BATCH_SIZE) {
            if plan.cancel.is_cancelled() {
                was_cancelled = true;
                break;
            }
            // 先在锁外解析完当前整批的下载地址与目标子目录；若中途取消则整批丢弃不落库
            struct ResolvedChunkItem {
                title: String,
                url: Url,
                headers: Vec<(String, String)>,
                private_headers: bool,
                folder: PathBuf,
                expected_checksum: Option<String>,
            }
            let mut prepared_batch: Vec<ResolvedChunkItem> = Vec::with_capacity(chunk.len());
            for item in chunk {
                if plan.cancel.is_cancelled() {
                    was_cancelled = true;
                    break;
                }
                match item {
                    PlannedBulkItem::StorageFile {
                        root,
                        path,
                        name,
                        relative_dir,
                        ..
                    } => {
                        let resolved = match runner
                            .storage_resolve(
                                validated_acc.as_deref(),
                                root,
                                path,
                                proxy_url.as_ref(),
                                &plan.cancel,
                            )
                            .await
                        {
                            Ok(r) => r,
                            Err(PluginError::Cancelled) => {
                                was_cancelled = true;
                                break;
                            }
                            Err(err) => return Err(plugin_err_to_app(err)),
                        };
                        let url = Url::parse(&resolved.url).map_err(|err| {
                            Error::InvalidInput(format!("storage.resolve 返回非法地址：{err}"))
                        })?;
                        let target_folder =
                            join_safe_subfolder(&base_folder, relative_dir.as_deref())?;
                        let has_sensitive = resolved.headers.iter().any(|(k, _)| {
                            k.eq_ignore_ascii_case("authorization")
                                || k.eq_ignore_ascii_case("cookie")
                        });
                        prepared_batch.push(ResolvedChunkItem {
                            title: name.clone(),
                            url,
                            headers: resolved.headers,
                            private_headers: has_sensitive,
                            folder: target_folder,
                            expected_checksum: None,
                        });
                    }
                    PlannedBulkItem::GenericDownload {
                        title,
                        url,
                        headers,
                        expected_checksum,
                        relative_dir,
                        ..
                    } => {
                        let target_folder =
                            join_safe_subfolder(&base_folder, relative_dir.as_deref())?;
                        let has_sensitive = headers.iter().any(|(k, _)| {
                            k.eq_ignore_ascii_case("authorization")
                                || k.eq_ignore_ascii_case("cookie")
                        });
                        prepared_batch.push(ResolvedChunkItem {
                            title: title.clone(),
                            url: url.clone(),
                            headers: headers.clone(),
                            private_headers: has_sensitive,
                            folder: target_folder,
                            expected_checksum: expected_checksum.clone(),
                        });
                    }
                }
            }
            if was_cancelled || plan.cancel.is_cancelled() {
                was_cancelled = true;
                break;
            }
            if prepared_batch.is_empty() {
                continue;
            }

            // 原子落库当前整批：在 store 锁内再次检查取消信号，确保中途取消零半批残留
            let now = unix_now();
            let created_tasks: Vec<Task> = {
                let mut store = lock(&self.store);
                if self.closed.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(Error::Closed);
                }
                if plan.cancel.is_cancelled() {
                    was_cancelled = true;
                    break;
                }
                let tx = store.transaction()?;
                let applied = self.apply_unsaved(&tx)?;
                let mut batch_tasks = Vec::with_capacity(prepared_batch.len());
                let mut secrets: Vec<(TaskId, Vec<(String, String)>)> = Vec::new();
                for entry in &prepared_batch {
                    let stored_headers: &[(String, String)] = if entry.private_headers {
                        &[]
                    } else {
                        &entry.headers
                    };
                    let tid = store::insert_pending_with_batch(
                        &tx,
                        &NewPending {
                            title: &entry.title,
                            url: &entry.url,
                            headers: stored_headers,
                            folder: &entry.folder,
                            auto_categorize: false,
                            source_page: None,
                            source_browser: None,
                            torrent: None,
                            plugin_account: None,
                        },
                        None,
                        now,
                    )?;
                    if entry.private_headers {
                        store::mark_private(&tx, tid)?;
                        secrets.push((tid, entry.headers.clone()));
                    }
                    if let Some(sum) = &entry.expected_checksum {
                        store::set_expected_checksum(&tx, tid, Some(sum))?;
                    }
                    let task = store::get(&tx, tid)?.expect("刚插入的任务一定存在");
                    batch_tasks.push(task);
                }
                self.commit(tx, applied)?;
                if !secrets.is_empty() {
                    let mut eph = lock(&self.ephemeral_headers);
                    for (tid, hdrs) in secrets {
                        eph.insert(tid, hdrs);
                    }
                }
                for task in &batch_tasks {
                    self.launch_prepared_task_in_lock(task.clone());
                }
                batch_tasks
            };
            all_task_ids.extend(created_tasks.into_iter().map(|t| t.id));
        }

        lock(&self.bulk_downloads.plans).remove(plan_id);
        Ok(BulkDownloadResult {
            plan_id: plan_id.to_owned(),
            enqueued_count: all_task_ids.len(),
            task_ids: all_task_ids,
            cancelled: was_cancelled,
        })
    }

    pub(super) async fn fetch_contract_image(
        self: &Arc<Self>,
        url: &str,
    ) -> Result<ProxiedImage, Error> {
        let proxy = self.settings()?.proxy;
        self.image_proxy.fetch(url, &proxy).await
    }
}

async fn collect_generic_pages<F, Fut>(
    mut fetch_page: F,
    fallback_title: &str,
    cancel: &CancellationToken,
) -> Result<(String, Vec<PlannedBulkItem>, bool), Error>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<GenericPage, PluginError>>,
{
    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
    let mut pages_fetched = 0usize;
    let mut truncated = false;
    let mut page_title = fallback_title.to_owned();

    loop {
        if cancel.is_cancelled() {
            return Err(Error::InvalidInput("已取消统计".to_owned()));
        }
        if pages_fetched >= MAX_BULK_PAGES || collected.len() >= MAX_BULK_FILES {
            truncated = true;
            break;
        }
        pages_fetched += 1;
        let page = fetch_page(cursor.clone())
            .await
            .map_err(plugin_err_to_app)?;
        if pages_fetched == 1 && !page.title.trim().is_empty() {
            page_title = page.title;
        }
        for section in page.sections {
            for item in section.items {
                if collected.len() >= MAX_BULK_FILES {
                    truncated = true;
                    break;
                }
                if let GenericItemOpen::Download {
                    url: Some(raw_url),
                    headers,
                    expected_checksum,
                } = item.open
                    && let Ok(url) = Url::parse(&raw_url)
                {
                    let size =
                        item.attrs
                            .0
                            .get(&solen_plugin::AttrKey::Size)
                            .and_then(|v| match v {
                                solen_plugin::AttrValue::Int(n) => Some(*n),
                                solen_plugin::AttrValue::Text(_) => None,
                            });
                    collected.push(PlannedBulkItem::GenericDownload {
                        title: item.title,
                        url,
                        headers: headers.into_iter().collect(),
                        expected_checksum,
                        relative_dir: None,
                        size,
                    });
                }
            }
        }
        match page.next_cursor {
            Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
            _ => break,
        }
    }
    Ok((page_title, collected, truncated))
}

fn sanitize_rel_segment(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn join_safe_subfolder(base: &Path, relative_dir: Option<&str>) -> Result<PathBuf, Error> {
    let Some(rel) = relative_dir.filter(|s| !s.is_empty()) else {
        return Ok(base.to_path_buf());
    };
    let clean = validate_relative_subfolder(rel)
        .map_err(|msg| Error::InvalidInput(format!("子目录路径不合法：{msg}")))?;
    let mut out = base.to_path_buf();
    for seg in clean.split('/') {
        if !seg.is_empty() {
            out.push(seg);
        }
    }
    Ok(out)
}

fn plugin_err_to_app(err: PluginError) -> Error {
    match err {
        PluginError::Cancelled => Error::InvalidInput("已取消".to_owned()),
        other => Error::InvalidInput(other.to_string()),
    }
}
