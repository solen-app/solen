//! 协议第 3 版功能区聚合、位置操作、统一粘贴解析、两阶段游标分批下载与 HTTPS 图片代理服务层。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hs_m3u8_core::{CancellationToken, Url};
use solen_plugin::{
    ClaimAnswer, ContainerRef, GenericItemOpen, GenericPage, Op, PROTOCOL_V3, PluginError,
    ResolveUrlOutput, Runner, StorageListOutput, StorageResolveOutput, StorageRoot,
};
use tokio::task::JoinHandle;

use super::resolve::proxy_url_for;
use super::{Handle, Shared, lock, unix_now};
use crate::batch_rules::validate_relative_subfolder;
use crate::places::{
    BulkDownloadResult, BulkDownloadSource, BulkDownloadSummary, ContainerPreview, NewPinnedPlace,
    NewRecentPlace, PasteClaimCandidate, PasteResolution, PinnedPlace, PlaceAccountListEntry,
    PlaceAccountRow, PlaceDownloadItem, PlacesSidebar, ProxiedImage, RecentPlace,
    WorkspaceCapabilities,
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
/// 未确认批量下载计划的内存保留上限时长（30 分钟），超时自动回收防泄漏。
const BULK_PLAN_TTL: Duration = Duration::from_secs(30 * 60);
/// 同时保留在内存中的未确认批量下载计划上限个数。
const MAX_PENDING_BULK_PLANS: usize = 16;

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

enum BulkPlanSlot {
    /// 阶段一统计进行中。
    Preparing { cancel: CancellationToken },
    /// 阶段一完成，等待用户确认（最多保留 [`BULK_PLAN_TTL`]）。
    Ready {
        plan: Arc<PreparedBulkPlan>,
        created_at: Instant,
    },
    /// 阶段二确认并正在分批入队（原子独占，防止同一 `plan_id` 并发双确认）。
    Confirming { cancel: CancellationToken },
}

/// 服务内管理整文件夹 / 筛选结果两阶段游标分批计划的注册表（单把锁驱动原子状态机）。
pub(super) struct BulkDownloadRegistry {
    seq: AtomicU64,
    slots: Mutex<HashMap<String, BulkPlanSlot>>,
}

impl BulkDownloadRegistry {
    pub(super) fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn next_id(&self) -> String {
        let id = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("bulk-{id}")
    }

    /// 清理超过 TTL 或超出上限的旧 `Ready` 计划。
    fn prune_stale_locked(slots: &mut HashMap<String, BulkPlanSlot>) {
        let now = Instant::now();
        slots.retain(|_, slot| match slot {
            BulkPlanSlot::Ready { created_at, .. } => {
                now.saturating_duration_since(*created_at) < BULK_PLAN_TTL
            }
            BulkPlanSlot::Preparing { .. } | BulkPlanSlot::Confirming { .. } => true,
        });
        let ready_keys: Vec<(Instant, String)> = slots
            .iter()
            .filter_map(|(k, v)| match v {
                BulkPlanSlot::Ready { created_at, .. } => Some((*created_at, k.clone())),
                _ => None,
            })
            .collect();
        if ready_keys.len() > MAX_PENDING_BULK_PLANS {
            let mut sorted = ready_keys;
            sorted.sort_by_key(|(ts, _)| *ts);
            let excess = sorted.len().saturating_sub(MAX_PENDING_BULK_PLANS);
            for (_, key) in sorted.into_iter().take(excess) {
                slots.remove(&key);
            }
        }
    }

    fn start_preparing(&self) -> (String, CancellationToken) {
        let plan_id = self.next_id();
        let cancel = CancellationToken::new();
        let mut slots = lock(&self.slots);
        Self::prune_stale_locked(&mut slots);
        slots.insert(
            plan_id.clone(),
            BulkPlanSlot::Preparing {
                cancel: cancel.clone(),
            },
        );
        (plan_id, cancel)
    }

    /// 阶段一完成时原子校验仍处于未取消的 `Preparing` 状态后切换为 `Ready`；若途中已被取消则丢弃并返回 `false`。
    fn finish_preparing(&self, plan_id: &str, plan: Arc<PreparedBulkPlan>) -> bool {
        let mut slots = lock(&self.slots);
        let still_active = matches!(
            slots.get(plan_id),
            Some(BulkPlanSlot::Preparing { cancel }) if !cancel.is_cancelled()
        );
        if !still_active {
            slots.remove(plan_id);
            return false;
        }
        slots.insert(
            plan_id.to_owned(),
            BulkPlanSlot::Ready {
                plan,
                created_at: Instant::now(),
            },
        );
        Self::prune_stale_locked(&mut slots);
        true
    }

    fn abandon_preparing(&self, plan_id: &str) {
        let mut slots = lock(&self.slots);
        if matches!(slots.get(plan_id), Some(BulkPlanSlot::Preparing { .. })) {
            slots.remove(plan_id);
        }
    }

    /// 阶段二确认入口：原子将 `Ready` 切换为 `Confirming`，阻断并发双确认重入。
    fn claim_for_confirm(&self, plan_id: &str) -> Result<Arc<PreparedBulkPlan>, Error> {
        let mut slots = lock(&self.slots);
        Self::prune_stale_locked(&mut slots);
        match slots.remove(plan_id) {
            Some(BulkPlanSlot::Ready { plan, .. }) => {
                if plan.cancel.is_cancelled() {
                    return Err(Error::InvalidInput(format!(
                        "批量下载计划 {plan_id} 已取消"
                    )));
                }
                slots.insert(
                    plan_id.to_owned(),
                    BulkPlanSlot::Confirming {
                        cancel: plan.cancel.clone(),
                    },
                );
                Ok(plan)
            }
            Some(slot @ BulkPlanSlot::Confirming { .. }) => {
                slots.insert(plan_id.to_owned(), slot);
                Err(Error::InvalidInput(format!(
                    "批量下载计划 {plan_id} 正在执行中，请勿重复确认"
                )))
            }
            Some(slot @ BulkPlanSlot::Preparing { .. }) => {
                slots.insert(plan_id.to_owned(), slot);
                Err(Error::InvalidInput(format!(
                    "批量下载计划 {plan_id} 仍在统计中，尚未就绪"
                )))
            }
            None => Err(Error::InvalidInput(format!(
                "批量下载计划 {plan_id} 不存在或已过期"
            ))),
        }
    }

    fn release_confirming(&self, plan_id: &str) {
        let mut slots = lock(&self.slots);
        if matches!(slots.get(plan_id), Some(BulkPlanSlot::Confirming { .. })) {
            slots.remove(plan_id);
        }
    }

    pub(super) fn cancel(&self, plan_id: &str) -> bool {
        let mut slots = lock(&self.slots);
        let Some(slot) = slots.remove(plan_id) else {
            return false;
        };
        match slot {
            BulkPlanSlot::Preparing { cancel } | BulkPlanSlot::Confirming { cancel } => {
                cancel.cancel();
            }
            BulkPlanSlot::Ready { plan, .. } => {
                plan.cancel.cancel();
            }
        }
        true
    }

    pub(super) fn cancel_all(&self) {
        let mut slots = lock(&self.slots);
        for (_, slot) in slots.drain() {
            match slot {
                BulkPlanSlot::Preparing { cancel } | BulkPlanSlot::Confirming { cancel } => {
                    cancel.cancel();
                }
                BulkPlanSlot::Ready { plan, .. } => {
                    plan.cancel.cancel();
                }
            }
        }
    }
}

/// RAII 守卫：保证阶段一无论报错、`abort()` 还是 panic 均清理未转正的 `Preparing` 槽位。
struct PreparingSlotGuard {
    shared: Arc<Shared>,
    plan_id: String,
}

impl Drop for PreparingSlotGuard {
    fn drop(&mut self) {
        self.shared.bulk_downloads.abandon_preparing(&self.plan_id);
    }
}

/// RAII 守卫：保证阶段二无论成功、取消、报错或 panic 均移除 `Confirming` 槽位。
struct ConfirmSlotGuard {
    shared: Arc<Shared>,
    plan_id: String,
}

impl Drop for ConfirmSlotGuard {
    fn drop(&mut self) {
        self.shared.bulk_downloads.release_confirming(&self.plan_id);
    }
}

pub(super) fn sanitize_browser_cookies(
    cookies: Vec<solen_plugin::Cookie>,
) -> Vec<solen_plugin::Cookie> {
    cookies
        .into_iter()
        .filter(|c| {
            !c.name.is_empty()
                && c.name.len() <= 256
                && c.value.len() <= 8192
                && !c.name.chars().any(char::is_control)
                && !c.value.chars().any(char::is_control)
                && !c.domain.is_empty()
                && c.domain.len() <= 256
        })
        .take(128)
        .collect()
}

fn plugin_primary_web_url(hosts: &[solen_plugin::HostPattern]) -> Option<hs_m3u8_core::Url> {
    let mut exact_primary = None;
    let mut exact_fallback = None;
    let mut sub_fallback = None;
    for pat in hosts {
        match pat {
            solen_plugin::HostPattern::Exact(h) => {
                if crate::local_cookies::is_known_public_suffix(h) {
                    continue;
                }
                if !h.starts_with("api.") && exact_primary.is_none() {
                    exact_primary = Some(h.as_str());
                } else if exact_fallback.is_none() {
                    exact_fallback = Some(h.as_str());
                }
            }
            solen_plugin::HostPattern::Subdomains(h) => {
                if crate::local_cookies::is_registrable_host(h) && sub_fallback.is_none() {
                    sub_fallback = Some(h.as_str());
                }
            }
        }
    }
    let chosen = exact_primary.or(exact_fallback).or(sub_fallback)?;
    hs_m3u8_core::Url::parse(&format!("https://{chosen}/")).ok()
}

impl Handle {
    /// 探测本机已安装且支持受控只读 Cookie 读取的浏览器资料列表。
    pub fn list_local_browser_profiles(&self) -> Vec<crate::LocalBrowserProfile> {
        crate::local_cookies::discover_local_browsers()
    }

    /// 经已连接的 Solen 浏览器扩展为指定插件静默同步对应网站的普通窗口登录态（纯内存，绝不落盘）。
    pub fn request_plugin_extension_cookies(&self, plugin_id: &str) -> Result<String, Error> {
        if !self.shared.has_site_cookie_extension() {
            return Err(Error::InvalidInput(
                "未连接支持站点登录授权的浏览器扩展（需 v0.8.0 及以上）".to_owned(),
            ));
        }
        let Some(plugin) = self.plugins().into_iter().find(|p| p.id == plugin_id) else {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未启用或不存在"
            )));
        };
        if plugin.hosts.is_empty() {
            return Err(Error::InvalidInput(
                "该插件未声明网站域名，无法从浏览器同步登录态".to_owned(),
            ));
        }
        let url = plugin_primary_web_url(&plugin.hosts).ok_or_else(|| {
            Error::InvalidInput("该插件声明的网站域名无效，无法同步浏览器登录态".to_owned())
        })?;
        let site = crate::browser::cookie_auth_site_label(&url)
            .ok_or_else(|| Error::InvalidInput("仅支持为 HTTP(S) 网站获取登录信息".to_owned()))?;
        let seq = self
            .shared
            .cookie_query_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let request_id = format!("solen-plugin-cookie-{seq}");
        let query = crate::ExtensionCookieQuery {
            request_id: request_id.clone(),
            task_id: TaskId(0),
            site: site.clone(),
            url,
            source_url: None,
        };
        {
            let mut pending = lock(&self.shared.pending_cookie_queries);
            pending.retain(|_, entry| {
                !matches!(&entry.target, super::CookieQueryTarget::Plugin { plugin_id: existing, .. } if existing == plugin_id)
            });
            while pending.len() >= super::MAX_PENDING_COOKIE_QUERIES {
                let Some(oldest_key) = pending.keys().next().cloned() else {
                    break;
                };
                pending.remove(&oldest_key);
            }
            let expected_pollers = self.shared.live_cookie_poller_count();
            pending.insert(
                request_id.clone(),
                super::PendingCookieQuery {
                    query,
                    target: super::CookieQueryTarget::Plugin {
                        plugin_id: plugin_id.to_owned(),
                        hosts: plugin.hosts,
                    },
                    dispatched_at: None,
                    dispatched_pollers: std::collections::HashSet::new(),
                    expected_pollers,
                    responded_empty_pollers: std::collections::HashSet::new(),
                    anonymous_empty_replies: 0,
                },
            );
        }
        self.shared.cookie_query_notify.notify_waiters();
        self.shared
            .events
            .send(super::Event::PluginExtensionCookieState {
                plugin_id: plugin_id.to_owned(),
                state: crate::ExtensionCookieState::Requested {
                    request_id,
                    site: site.clone(),
                },
            });
        self.shared.events.send(super::Event::BrowserChanged);
        Ok(site)
    }

    /// 由宿主进程受控只读读取指定本机浏览器的站点 Cookie（严格按插件声明的 `hosts` 过滤），注入该插件纯内存会话。
    ///
    /// 返回 `(来源展示名, 导入条数)`。全程保持插件自身沙箱隔离不被降级，绝不将 Cookie 写入应用数据库。
    pub fn import_plugin_local_browser_cookies(
        &self,
        plugin_id: &str,
        profile_id: &str,
    ) -> JoinHandle<Result<(String, usize), Error>> {
        let shared = self.shared.clone();
        let plugin_id = plugin_id.to_owned();
        let profile_id = profile_id.to_owned();
        let plugin = self.plugins().into_iter().find(|p| p.id == plugin_id);
        let prepared_runner = self.shared.plugins.runner(&plugin_id).map(|runner| {
            let generation = runner.begin_browser_cookie_import();
            (runner, generation)
        });
        self.runtime().spawn(async move {
            let Some(plugin) = plugin else {
                return Err(Error::InvalidInput(format!(
                    "插件 {plugin_id} 未启用或不存在"
                )));
            };
            if plugin.hosts.is_empty() {
                return Err(Error::InvalidInput(
                    "该插件未声明网站域名，不支持从浏览器读取 Cookie".to_owned(),
                ));
            }
            let hosts = plugin.hosts;
            let Some((runner, generation)) = prepared_runner else {
                return Err(Error::InvalidInput(format!(
                    "插件 {plugin_id} 未启用或不存在"
                )));
            };
            let (label, raw_cookies) = tokio::task::spawn_blocking(move || {
                let profiles = crate::local_cookies::discover_local_browsers();
                let Some(profile) = profiles.into_iter().find(|p| p.id == profile_id) else {
                    return Err(Error::InvalidInput(
                        "未找到所选浏览器资料，请刷新列表后重试".to_owned(),
                    ));
                };
                let label = profile.label.clone();
                let cookies = crate::local_cookies::read_cookies_for_hosts(&profile, &hosts)?;
                Ok::<_, Error>((label, cookies))
            })
            .await
            .map_err(|err| Error::InvalidInput(format!("读取浏览器登录态任务中断：{err}")))??;

            let clean = sanitize_browser_cookies(raw_cookies);
            if clean.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "未在 {label} 中找到该网站的登录 Cookie，请先在浏览器中登录该网站后再试"
                )));
            }
            let count = clean.len();
            if !runner.commit_browser_cookie_import(generation, clean, Some(label.clone()), None) {
                return Err(Error::InvalidInput("已取消本次浏览器登录态导入".to_owned()));
            }
            shared.plugin_changed(&plugin_id);
            Ok((label, count))
        })
    }

    /// 写入纯内存站点 Cookie（仅对该插件有效，绝不写入数据库）。
    pub fn set_plugin_browser_cookies(
        &self,
        plugin_id: &str,
        cookies: Vec<solen_plugin::Cookie>,
    ) -> Result<usize, Error> {
        let Some(runner) = self.shared.plugins.runner(plugin_id) else {
            return Err(Error::InvalidInput(format!(
                "插件 {plugin_id} 未启用或不存在"
            )));
        };
        let clean = sanitize_browser_cookies(cookies);
        let count = clean.len();
        runner.set_browser_cookies(clean);
        self.shared.plugin_changed(plugin_id);
        Ok(count)
    }

    /// 立即清除指定插件持有的纯内存浏览器 Cookie。
    pub fn clear_plugin_browser_cookies(&self, plugin_id: &str) {
        if let Some(runner) = self.shared.plugins.runner(plugin_id) {
            runner.clear_browser_cookies();
            self.shared.plugin_changed(plugin_id);
        }
    }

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
        self.inspect_paste_excluding(text, preferred_plugin, HashSet::new())
    }

    /// 统一 URL / 粘贴解析入口，并在启动任何插件 `claim`/`resolve_url` 之前彻底跳过 `excluded_plugins`
    /// （供本机 MCP 等需要隔离 `adult` 插件的通道使用，防止触发被隔离插件进程）。
    pub fn inspect_paste_excluding(
        &self,
        text: &str,
        preferred_plugin: Option<String>,
        excluded_plugins: HashSet<String>,
    ) -> JoinHandle<Result<PasteResolution, Error>> {
        let shared = self.shared.clone();
        let text = text.to_owned();
        self.runtime().spawn(async move {
            shared
                .inspect_paste_with_exclusions(
                    &text,
                    preferred_plugin.as_deref(),
                    &excluded_plugins,
                )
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
        query: solen_plugin::GenericListQuery,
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
                    &query,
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

    /// 通过宿主受控代理加载契约图片：
    /// - `https://` 走无用户凭据、SSRF 防护的远端代理与内存/磁盘缓存；
    /// - `cache://` 严格限定在指定 `plugin_id`（及多账号隔离时的 `account_id`）自身 `cache/` 沙箱目录内；
    /// - `icon://manifest` 读取已校验的插件清单光栅图标。
    pub fn fetch_contract_image(
        &self,
        plugin_id: Option<String>,
        account_id: Option<String>,
        url: &str,
    ) -> JoinHandle<Result<ProxiedImage, Error>> {
        let shared = self.shared.clone();
        let url = url.to_owned();
        self.runtime().spawn(async move {
            shared
                .fetch_contract_image(plugin_id.as_deref(), account_id.as_deref(), &url)
                .await
        })
    }

    /// 将位置、通用页或粘贴解析选定的一条或多条契约下载项安全原子入队：
    /// - `StorageFile` 先调用 `storage.resolve`，返回的私有请求头全部驻留纯内存 `ephemeral_headers`（绝不明文落盘）；
    /// - `Direct` 拆分敏感请求头入 `ephemeral_headers`，并写入 `expected_checksum` 与建议文件名；
    /// - 仅当最终下载地址仍由同一插件认领时才继承绑定该插件账号，严禁跨插件透传账号上下文。
    ///
    /// 返回新建任务的编号列表（供单文件直下可撤销提示一键回滚）。
    pub fn enqueue_place_items(
        &self,
        plugin_id: Option<String>,
        account_id: Option<String>,
        items: Vec<PlaceDownloadItem>,
        folder: Option<PathBuf>,
        auto_categorize: bool,
    ) -> JoinHandle<Result<Vec<TaskId>, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            shared
                .enqueue_place_items(
                    plugin_id.as_deref(),
                    account_id.as_deref(),
                    items,
                    folder,
                    auto_categorize,
                )
                .await
        })
    }

    /// 按用户在粘贴浮层选定的方式直接创建常规下载任务：
    /// - `preferred_plugin` 为 `None` 时强制跳过一切插件认领，直接按普通链接下载；
    /// - `preferred_plugin` 为 `Some(id)` 时在核验该插件确实认领此 URL 后直交该插件解析（解决多插件重叠认领切换）。
    pub fn add_url_with_paste_choice(
        &self,
        raw_url: &str,
        folder: &std::path::Path,
        auto_categorize: bool,
        preferred_plugin: Option<String>,
        created_at: i64,
    ) -> JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        let raw_url = raw_url.trim().to_owned();
        let folder = folder.to_path_buf();
        self.runtime().spawn(async move {
            let url = hs_m3u8_core::Url::parse(&raw_url)
                .map_err(|e| Error::InvalidInput(format!("无效的网址：{e}")))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(Error::InvalidInput("仅支持 http 或 https 网址".to_owned()));
            }
            let intake = crate::Intake {
                url,
                headers: Vec::new(),
                post_body: None,
                folder,
            };
            shared
                .add_with_paste_choice(intake, created_at, auto_categorize, preferred_plugin)
                .await
        })
    }
}

impl Shared {
    /// 仅核对本地已启用插件的 DRM 拒绝规则与认领命中（返回值 `(hit_drm, hit_claim)`，不发起远程仓库索引网络请求）。
    pub(super) async fn check_installed_drm_or_claim(
        self: &Arc<Self>,
        url: &hs_m3u8_core::Url,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> (bool, bool) {
        if !matches!(url.scheme(), "http" | "https") {
            return (false, false);
        }
        let claims = self.plugins.claims();
        let scan = claims.inspect_candidates_sync(url);
        if scan.host_drm_plugin.is_some() {
            return (true, false);
        }
        let empty_excluded = HashSet::new();
        let (host_matched, host_drm) = self
            .evaluate_paste_candidates(
                url,
                &scan.host_matches,
                scan.host_drm_plugin,
                &empty_excluded,
                cancel,
            )
            .await;
        if host_drm.is_some() {
            return (true, false);
        }
        if !host_matched.is_empty() {
            return (false, true);
        }
        let (any_matched, any_drm) = self
            .evaluate_paste_candidates(
                url,
                &scan.any_host_matches,
                scan.any_host_drm_plugin,
                &empty_excluded,
                cancel,
            )
            .await;
        if any_drm.is_some() {
            return (true, false);
        }
        (false, !any_matched.is_empty())
    }

    /// 核对指定 `url` 是否命中任何已启用插件或仓库索引的 DRM 拒绝规则（主机级 DRM 绝对优先，不被其他同域或 `any_host` 插件掩盖）。
    pub(super) async fn is_url_drm_refused(
        self: &Arc<Self>,
        url: &hs_m3u8_core::Url,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        let (drm, claimed) = self.check_installed_drm_or_claim(url, cancel).await;
        if drm {
            return true;
        }
        if !claimed && self.plugins.available() {
            return matches!(
                self.suggest(url, cancel).await,
                super::plugins::Suggest::Drm
            );
        }
        false
    }

    pub(super) async fn plugin_claims_url_for_paste(
        self: &Arc<Self>,
        plugin_id: &str,
        url: &hs_m3u8_core::Url,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let claims = self.plugins.claims();
        let scan = claims.inspect_candidates_sync(url);
        if scan.host_drm_plugin.is_some() {
            return false;
        }
        let empty_excluded = HashSet::new();
        let (host_matched, host_drm) = self
            .evaluate_paste_candidates(
                url,
                &scan.host_matches,
                scan.host_drm_plugin,
                &empty_excluded,
                cancel,
            )
            .await;
        if host_drm.is_some() {
            return false;
        }
        if host_matched.iter().any(|id| id == plugin_id) {
            return true;
        }
        if !host_matched.is_empty() {
            return false;
        }
        if scan.any_host_drm_plugin.is_some() {
            return false;
        }
        let (any_matched, any_drm) = self
            .evaluate_paste_candidates(
                url,
                &scan.any_host_matches,
                scan.any_host_drm_plugin,
                &empty_excluded,
                cancel,
            )
            .await;
        if any_drm.is_some() {
            return false;
        }
        any_matched.iter().any(|id| id == plugin_id)
    }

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
            show_section_switcher: true,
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
    pub(super) fn active_default_account_for(
        &self,
        plugin_id: &str,
    ) -> Result<Option<String>, Error> {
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
        query: &solen_plugin::GenericListQuery,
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
                query,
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
    pub(super) async fn inspect_paste_with_exclusions(
        self: &Arc<Self>,
        raw_text: &str,
        preferred_plugin: Option<&str>,
        excluded_plugins: &HashSet<String>,
    ) -> Result<PasteResolution, Error> {
        let trimmed = raw_text.trim();
        let url = Url::parse(trimmed)
            .map_err(|err| Error::InvalidInput(format!("请输入合法的网址：{err}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Ok(PasteResolution::PlainUrl {
                url: url.to_string(),
            });
        }
        if let Some(chosen) = preferred_plugin
            && excluded_plugins.contains(chosen)
        {
            return Err(Error::InvalidInput(format!(
                "插件 {chosen} 已被当前通道隔离"
            )));
        }

        let claims = self.plugins.claims();
        let scan = claims.inspect_candidates_sync(&url);
        let cancel = CancellationToken::new();

        // 分层评估：主机级规则（含 DRM 与 ask: true 异步确认）严格优先于 any_host 规则；任何同层 DRM 拒绝不被其他插件掩盖
        let host_drm_init = scan
            .host_drm_plugin
            .filter(|pid| !excluded_plugins.contains(pid));
        let (host_matched, host_drm) = self
            .evaluate_paste_candidates(
                &url,
                &scan.host_matches,
                host_drm_init,
                excluded_plugins,
                &cancel,
            )
            .await;
        if let Some(drm_plugin) = host_drm {
            return Ok(PasteResolution::Drm {
                url: url.to_string(),
                plugin_id: drm_plugin,
            });
        }

        let any_drm_init = scan
            .any_host_drm_plugin
            .filter(|pid| !excluded_plugins.contains(pid));
        let (any_matched, any_drm) = if host_matched.is_empty() {
            self.evaluate_paste_candidates(
                &url,
                &scan.any_host_matches,
                any_drm_init,
                excluded_plugins,
                &cancel,
            )
            .await
        } else {
            (Vec::new(), None)
        };
        if let Some(drm_plugin) = any_drm {
            return Ok(PasteResolution::Drm {
                url: url.to_string(),
                plugin_id: drm_plugin,
            });
        }

        let matched_ids = if !host_matched.is_empty() {
            host_matched
        } else {
            any_matched
        };

        if matched_ids.is_empty() && preferred_plugin.is_none() {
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
            if preferred_plugin.is_some() {
                return Err(Error::InvalidInput(format!(
                    "插件 {target_plugin_id} 当前不可用"
                )));
            }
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
            Err(PluginError::Unsupported(_)) if preferred_plugin.is_none() => {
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
                let (effective_account, preview) = self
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
                    account_id: effective_account,
                    container,
                    preview: Box::new(preview),
                })
            }
        }
    }

    /// 对静态候选列表过滤 `ask: true` 动态认领确认，返回 `(有效认领插件列表, 首个 DRM 拒绝插件)`。
    async fn evaluate_paste_candidates(
        &self,
        url: &Url,
        candidates: &[solen_plugin::ClaimCandidateMatch],
        initial_drm: Option<String>,
        excluded_plugins: &HashSet<String>,
        cancel: &CancellationToken,
    ) -> (Vec<String>, Option<String>) {
        let mut matched = Vec::new();
        let mut drm = initial_drm;
        for cand in candidates {
            if excluded_plugins.contains(&cand.plugin_id) {
                continue;
            }
            if !cand.needs_ask {
                matched.push(cand.plugin_id.clone());
                continue;
            }
            let Some(runner) = self.plugins.runner(&cand.plugin_id) else {
                continue;
            };
            if self.plugins.ensure_runtimes().await.is_err() {
                continue;
            }
            match runner.claim(url, cancel).await {
                Ok(ClaimAnswer::Claim) => matched.push(cand.plugin_id.clone()),
                Ok(ClaimAnswer::Drm) => {
                    if drm.is_none() {
                        drm = Some(cand.plugin_id.clone());
                    }
                }
                Ok(ClaimAnswer::None) | Err(_) => {}
            }
        }
        (matched, drm)
    }

    async fn load_container_first_layer(
        &self,
        runner: &Arc<Runner>,
        plugin_id: &str,
        default_account: Option<&str>,
        container: &ContainerRef,
        proxy_url: Option<&Url>,
        cancel: &CancellationToken,
    ) -> (Option<String>, ContainerPreview) {
        match container {
            ContainerRef::Video(v) => (
                default_account.map(str::to_owned),
                ContainerPreview::Video(v.clone()),
            ),
            ContainerRef::Storage(s) => {
                let effective_account = match s.account.as_deref() {
                    Some(req_acc) => match self.resolve_contract_runner(plugin_id, Some(req_acc)) {
                        Ok((_, acc)) => acc,
                        Err(err) => {
                            return (
                                None,
                                ContainerPreview::Error {
                                    message: err.to_string(),
                                    account_required: false,
                                },
                            );
                        }
                    },
                    None => default_account.map(str::to_owned),
                };
                let preview = match runner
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
                };
                (effective_account, preview)
            }
            ContainerRef::Generic(g) => {
                let effective_account = match g.account.as_deref() {
                    Some(req_acc) => match self.resolve_contract_runner(plugin_id, Some(req_acc)) {
                        Ok((_, acc)) => acc,
                        Err(err) => {
                            return (
                                None,
                                ContainerPreview::Error {
                                    message: err.to_string(),
                                    account_required: false,
                                },
                            );
                        }
                    },
                    None => default_account.map(str::to_owned),
                };
                let default_query = solen_plugin::GenericListQuery::default();
                let preview = match runner
                    .generic_list(
                        effective_account.as_deref(),
                        &g.target,
                        &default_query,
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
                };
                (effective_account, preview)
            }
        }
    }

    /// 整文件夹 / 筛选结果下载阶段一：游标遍历统计（实时可取消、确认前零写库）。
    pub(super) async fn prepare_bulk_download(
        self: &Arc<Self>,
        source: BulkDownloadSource,
    ) -> Result<BulkDownloadSummary, Error> {
        let (plan_id, cancel) = self.bulk_downloads.start_preparing();
        let _guard = PreparingSlotGuard {
            shared: self.clone(),
            plan_id: plan_id.clone(),
        };
        self.prepare_bulk_download_inner(&plan_id, source, &cancel)
            .await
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
                                if visited_dirs.insert(entry.path.clone()) {
                                    let seg = normalize_rel_segment(&entry.name, &entry.path);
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
                query,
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
                        let query = query.clone();
                        let proxy = proxy_url.clone();
                        let cancel = cancel.clone();
                        async move {
                            runner
                                .generic_list(
                                    acc.as_deref(),
                                    &target,
                                    &query,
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
        if !self.bulk_downloads.finish_preparing(plan_id, plan) {
            return Err(Error::InvalidInput("已取消统计".to_owned()));
        }
        Ok(summary)
    }

    /// 整文件夹 / 筛选结果下载阶段二：用户确认后分批解析并按批原子入队，中途取消不残留未确认半批任务。
    pub(super) async fn confirm_bulk_download(
        self: &Arc<Self>,
        plan_id: &str,
        folder: Option<PathBuf>,
    ) -> Result<BulkDownloadResult, Error> {
        let plan = self.bulk_downloads.claim_for_confirm(plan_id)?;
        let _guard = ConfirmSlotGuard {
            shared: self.clone(),
            plan_id: plan_id.to_owned(),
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
                persistent_headers: Vec<(String, String)>,
                ephemeral_headers: Vec<(String, String)>,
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
                        let validated_headers = filter_valid_option_headers(&resolved.headers)?;
                        // storage.resolve 返回的所有私有请求头一律只存内存 ephemeral_headers，严禁落盘明文
                        prepared_batch.push(ResolvedChunkItem {
                            title: name.clone(),
                            url,
                            persistent_headers: Vec::new(),
                            ephemeral_headers: validated_headers,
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
                        let validated_headers = filter_valid_option_headers(headers)?;
                        let (persistent_headers, ephemeral_headers) =
                            crate::browser::split_sensitive_headers(&validated_headers);
                        prepared_batch.push(ResolvedChunkItem {
                            title: title.clone(),
                            url: url.clone(),
                            persistent_headers,
                            ephemeral_headers,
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
                let mut batch_tasks: Vec<(Task, bool)> = Vec::with_capacity(prepared_batch.len());
                let mut secrets: Vec<(TaskId, Vec<(String, String)>)> = Vec::new();
                let mut account_owners: Vec<(TaskId, String)> = Vec::new();
                for entry in &prepared_batch {
                    let allow_same_plugin = entry.ephemeral_headers.is_empty()
                        || is_same_plugin_virtual_url(Some(&plan.plugin_id), &entry.url);
                    let bound_account = allow_same_plugin
                        .then(|| {
                            self.bound_account_if_claimed_by(
                                &plan.plugin_id,
                                validated_acc.as_deref(),
                                &entry.url,
                            )
                        })
                        .flatten();
                    let tid = store::insert_pending_with_batch(
                        &tx,
                        &NewPending {
                            title: &entry.title,
                            url: &entry.url,
                            headers: &entry.persistent_headers,
                            folder: &entry.folder,
                            auto_categorize: false,
                            source_page: None,
                            source_browser: None,
                            torrent: None,
                            plugin_account: bound_account,
                        },
                        None,
                        now,
                    )?;
                    if bound_account.is_some() {
                        account_owners.push((tid, plan.plugin_id.clone()));
                    }
                    if !entry.ephemeral_headers.is_empty() {
                        store::mark_private(&tx, tid)?;
                        secrets.push((tid, entry.ephemeral_headers.clone()));
                    }
                    if let Some(sum) = &entry.expected_checksum {
                        store::set_expected_checksum(&tx, tid, Some(sum))?;
                    }
                    let task = store::get(&tx, tid)?.expect("刚插入的任务一定存在");
                    batch_tasks.push((task, allow_same_plugin));
                }
                self.commit(tx, applied)?;
                if !secrets.is_empty() {
                    let mut eph = lock(&self.ephemeral_headers);
                    for (tid, hdrs) in secrets {
                        eph.insert(tid, hdrs);
                    }
                }
                if !account_owners.is_empty() {
                    let mut owners = lock(&self.pending_account_owners);
                    for (tid, owner) in account_owners {
                        owners.insert(tid, owner);
                    }
                }
                let mut out_tasks = Vec::with_capacity(batch_tasks.len());
                for (task, allow_same_plugin) in batch_tasks {
                    self.launch_prepared_task_with_entry_in_lock(
                        task.clone(),
                        super::prepare::Entry::ContractResolved {
                            source_plugin: Some(plan.plugin_id.clone()),
                            allow_same_plugin_resolve: allow_same_plugin,
                        },
                    );
                    out_tasks.push(task);
                }
                out_tasks
            };
            all_task_ids.extend(created_tasks.into_iter().map(|t| t.id));
        }

        Ok(BulkDownloadResult {
            plan_id: plan_id.to_owned(),
            enqueued_count: all_task_ids.len(),
            task_ids: all_task_ids,
            cancelled: was_cancelled,
        })
    }

    pub(super) async fn fetch_contract_image(
        self: &Arc<Self>,
        plugin_id: Option<&str>,
        account_id: Option<&str>,
        url: &str,
    ) -> Result<ProxiedImage, Error> {
        if url == solen_plugin::PLUGIN_MANIFEST_ICON_URI {
            let pid = plugin_id.ok_or_else(|| {
                Error::InvalidInput("读取插件图标时必须提供所属插件编号".to_owned())
            })?;
            let (plugin_dir, rel) = self
                .plugins
                .icon_target(pid)
                .ok_or_else(|| Error::InvalidInput(format!("插件 {pid} 未声明图标或未安装")))?;
            return self
                .image_proxy
                .fetch_plugin_manifest_icon(pid, &plugin_dir, &rel)
                .await;
        }
        if url.starts_with(solen_plugin::PLUGIN_CACHE_IMAGE_PREFIX) {
            let pid = plugin_id.ok_or_else(|| {
                Error::InvalidInput("读取插件本地缓存图片时必须提供所属插件编号".to_owned())
            })?;
            if self.plugins.runner(pid).is_none() {
                return Err(Error::InvalidInput(format!("插件 {pid} 未启用或不存在")));
            }
            let base_cache = self.plugins.home().cache_dir(pid);
            let (cache_dir, scope_key) = if let Some(aid) = account_id {
                solen_plugin::validate_account_id(aid).map_err(Error::InvalidInput)?;
                let acct_dir = base_cache
                    .join("accounts")
                    .join(solen_plugin::account_dir_key(aid));
                if tokio::fs::try_exists(&acct_dir).await.unwrap_or(false) {
                    (acct_dir, format!("{pid}\0{aid}"))
                } else {
                    (base_cache, pid.to_owned())
                }
            } else {
                (base_cache, pid.to_owned())
            };
            return self
                .image_proxy
                .fetch_plugin_cache(&scope_key, &cache_dir, url)
                .await;
        }
        let proxy = self.settings()?.proxy;
        self.image_proxy.fetch(url, &proxy).await
    }

    /// 仅当目标 `url` 在认领索引中的唯一首选归属就是当前 `plugin_id` 时，才继承绑定已校验归属该插件的 `validated_acc`。
    fn bound_account_if_claimed_by<'a>(
        &self,
        plugin_id: &str,
        validated_acc: Option<&'a str>,
        url: &Url,
    ) -> Option<&'a str> {
        let acc = validated_acc?;
        let winner_matches = matches!(
            self.plugins.claims().lookup_sync(url),
            Ok(solen_plugin::ClaimDecision::Plugin(ref winner)) if winner == plugin_id
        );
        winner_matches.then_some(acc)
    }

    pub(super) async fn enqueue_place_items(
        self: &Arc<Self>,
        plugin_id: Option<&str>,
        account_id: Option<&str>,
        items: Vec<PlaceDownloadItem>,
        folder: Option<PathBuf>,
        auto_categorize: bool,
    ) -> Result<Vec<TaskId>, Error> {
        if items.is_empty() {
            return Err(Error::InvalidInput("请至少选择一项可下载的内容".to_owned()));
        }
        let base_folder = match folder {
            Some(f) if f.is_absolute() => f,
            Some(f) => return Err(Error::RelativeFolder(f)),
            None => self
                .settings()?
                .folder
                .ok_or_else(|| Error::InvalidInput("未配置默认保存目录".to_owned()))?,
        };

        let needs_storage_runner = items
            .iter()
            .any(|item| matches!(item, PlaceDownloadItem::StorageFile { .. }));
        let storage_ctx = if needs_storage_runner {
            let pid = plugin_id
                .ok_or_else(|| Error::InvalidInput("存储源下载必须指定所属插件编号".to_owned()))?;
            let (runner, validated_acc) = self.resolve_contract_runner(pid, account_id)?;
            let proxy_url = self.proxy_for_plugin(pid)?;
            self.plugins
                .ensure_runtimes()
                .await
                .map_err(plugin_err_to_app)?;
            Some((pid.to_owned(), runner, validated_acc, proxy_url))
        } else if let (Some(pid), Some(acc)) = (plugin_id, account_id) {
            solen_plugin::validate_account_id(acc).map_err(Error::InvalidInput)?;
            let owns = self.write(|tx| {
                Ok(store::plugin_accounts(tx, pid)?
                    .into_iter()
                    .any(|a| a.account_id == acc))
            })?;
            if !owns {
                return Err(Error::InvalidInput(format!("账号 {acc} 不属于插件 {pid}")));
            }
            None
        } else {
            None
        };

        struct ResolvedEnqueue {
            title: String,
            suggested_filename: Option<String>,
            url: Url,
            persistent_headers: Vec<(String, String)>,
            ephemeral_headers: Vec<(String, String)>,
            expected_checksum: Option<String>,
        }

        let cancel = CancellationToken::new();
        let mut resolved_items = Vec::with_capacity(items.len());
        for item in items {
            match item {
                PlaceDownloadItem::StorageFile { root, path, name } => {
                    let (_, runner, validated_acc, proxy_url) =
                        storage_ctx.as_ref().expect("已准备存储运行上下文");
                    let resolved = runner
                        .storage_resolve(
                            validated_acc.as_deref(),
                            &root,
                            &path,
                            proxy_url.as_ref(),
                            &cancel,
                        )
                        .await
                        .map_err(plugin_err_to_app)?;
                    solen_plugin::validate_http_url(&resolved.url, "storage.resolve.url")
                        .map_err(Error::InvalidInput)?;
                    let url = Url::parse(&resolved.url).map_err(|err| {
                        Error::InvalidInput(format!("storage.resolve 返回非法地址：{err}"))
                    })?;
                    let validated_headers = filter_valid_option_headers(&resolved.headers)?;
                    let clean_name = crate::naming::clean_title(name.trim());
                    let title = if clean_name.is_empty() {
                        crate::naming::task_title(&url, None)
                    } else {
                        clean_name.clone()
                    };
                    resolved_items.push(ResolvedEnqueue {
                        title,
                        suggested_filename: (!clean_name.is_empty()).then_some(clean_name),
                        url,
                        persistent_headers: Vec::new(),
                        ephemeral_headers: validated_headers,
                        expected_checksum: None,
                    });
                }
                PlaceDownloadItem::Direct {
                    title,
                    url: raw_url,
                    headers,
                    expected_checksum,
                } => {
                    solen_plugin::validate_http_url(&raw_url, "download.url")
                        .map_err(Error::InvalidInput)?;
                    let url = Url::parse(&raw_url)
                        .map_err(|err| Error::InvalidInput(format!("下载地址无效：{err}")))?;
                    let validated_headers = filter_valid_option_headers(&headers)?;
                    let (persistent_headers, ephemeral_headers) =
                        crate::browser::split_sensitive_headers(&validated_headers);
                    let normalized_checksum = match expected_checksum.as_deref() {
                        Some(raw_sum) if !raw_sum.trim().is_empty() => {
                            let (algo, hex) =
                                crate::checksum::parse_expected(raw_sum).ok_or_else(|| {
                                    Error::InvalidInput("期望校验值格式不合法".to_owned())
                                })?;
                            let prefix = algo.code();
                            Some(format!("{prefix}:{hex}"))
                        }
                        _ => None,
                    };
                    let clean_title = title
                        .as_deref()
                        .map(|t| crate::naming::clean_title(t.trim()))
                        .filter(|t| !t.is_empty());
                    let effective_title = clean_title
                        .clone()
                        .unwrap_or_else(|| crate::naming::task_title(&url, None));
                    resolved_items.push(ResolvedEnqueue {
                        title: effective_title,
                        suggested_filename: clean_title,
                        url,
                        persistent_headers,
                        ephemeral_headers,
                        expected_checksum: normalized_checksum,
                    });
                }
            }
        }

        let now = unix_now();
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let mut created_tasks: Vec<(Task, bool)> = Vec::with_capacity(resolved_items.len());
        let mut secrets: Vec<(TaskId, Vec<(String, String)>)> = Vec::new();
        let mut filenames: Vec<(TaskId, String)> = Vec::new();
        let mut account_owners: Vec<(TaskId, String)> = Vec::new();

        for entry in &resolved_items {
            // StorageFile 已完成 storage.resolve：仅当不含内存敏感头或目标为当前插件专属虚拟地址（<plugin>.solen.invalid）时允许回交同插件二次 resolve/download；
            // 任何携带内存敏感头的真实外部直链一律直连下载引擎，绝不再交给任何插件进程。
            let allow_same_plugin = entry.ephemeral_headers.is_empty()
                || is_same_plugin_virtual_url(plugin_id, &entry.url);
            let bound_account = allow_same_plugin
                .then(|| {
                    plugin_id.and_then(|pid| {
                        self.bound_account_if_claimed_by(pid, account_id, &entry.url)
                    })
                })
                .flatten();
            let tid = store::insert_pending_with_batch(
                &tx,
                &NewPending {
                    title: &entry.title,
                    url: &entry.url,
                    headers: &entry.persistent_headers,
                    folder: &base_folder,
                    auto_categorize,
                    source_page: None,
                    source_browser: None,
                    torrent: None,
                    plugin_account: bound_account,
                },
                None,
                now,
            )?;
            if bound_account.is_some()
                && let Some(pid) = plugin_id
            {
                account_owners.push((tid, pid.to_owned()));
            }
            if !entry.ephemeral_headers.is_empty() {
                store::mark_private(&tx, tid)?;
                secrets.push((tid, entry.ephemeral_headers.clone()));
            }
            if let Some(sum) = &entry.expected_checksum {
                store::set_expected_checksum(&tx, tid, Some(sum))?;
            }
            if let Some(name) = &entry.suggested_filename {
                filenames.push((tid, name.clone()));
            }
            let task = store::get(&tx, tid)?.expect("刚插入的任务一定存在");
            created_tasks.push((task, allow_same_plugin));
        }
        self.commit(tx, applied)?;
        if !secrets.is_empty() {
            let mut eph = lock(&self.ephemeral_headers);
            for (tid, hdrs) in secrets {
                eph.insert(tid, hdrs);
            }
        }
        if !filenames.is_empty() {
            let mut names = lock(&self.ephemeral_filenames);
            for (tid, name) in filenames {
                names.insert(tid, name);
            }
        }
        if !account_owners.is_empty() {
            let mut owners = lock(&self.pending_account_owners);
            for (tid, owner) in account_owners {
                owners.insert(tid, owner);
            }
        }
        let ids: Vec<TaskId> = created_tasks.iter().map(|(t, _)| t.id).collect();
        let src_plugin = plugin_id.map(str::to_owned);
        for (task, allow_same_plugin) in created_tasks {
            self.launch_prepared_task_with_entry_in_lock(
                task,
                super::prepare::Entry::ContractResolved {
                    source_plugin: src_plugin.clone(),
                    allow_same_plugin_resolve: allow_same_plugin,
                },
            );
        }
        Ok(ids)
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

/// 对插件返回的附加 HTTP 请求头执行逐项安全校验，拒绝 `Host`/`Content-Length` 等受禁头。
fn filter_valid_option_headers(
    headers: &[(String, String)],
) -> Result<Vec<(String, String)>, Error> {
    let mut out = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        hs_m3u8_core::check_option_header(name, value).map_err(Error::InvalidInput)?;
        out.push((name.clone(), value.clone()));
    }
    Ok(out)
}

/// 将存储目录段规整为与 [`validate_relative_subfolder`] 完全兼容的安全单段名（保留含 `:` 等常见标题并替换非法字符，绝不静默丢弃子树）。
fn normalize_rel_segment(name: &str, full_path: &str) -> String {
    let replaced = name
        .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_")
        .trim()
        .to_owned();
    let candidate = crate::naming::clean_title(&replaced);
    if !candidate.is_empty() && validate_relative_subfolder(&candidate).is_ok() {
        return candidate;
    }
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(full_path.as_bytes());
    format!(
        "dir-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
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

pub(super) fn is_same_plugin_virtual_url(plugin_id: Option<&str>, url: &Url) -> bool {
    let (Some(pid), Some(host)) = (plugin_id, url.host_str()) else {
        return false;
    };
    host.strip_suffix(".solen.invalid")
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(pid))
}

fn plugin_err_to_app(err: PluginError) -> Error {
    match err {
        PluginError::Cancelled => Error::InvalidInput("已取消".to_owned()),
        other => Error::InvalidInput(other.to_string()),
    }
}
