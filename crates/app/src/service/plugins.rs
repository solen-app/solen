//! 插件的状态与排程：`plugin` 表、各插件的进程管理器与状态、已装插件的认领索引、仓库的索引、安装与换版本的后台任务、
//! 自动更新、启用停用卸载、设置项，与重合主机的不变量（几个已启用的插件都按主机认的主机，`site_plugin` 里必有一条指向
//! 其中之一）。装的细节（下包、核对、依赖库、自检、版本目录）在 [`solen_plugin::Home`]，这里不认识任何特定插件。
//!
//! 锁的顺序：先 `store`，再这里的 `registry`，最后 `index_state`；锁里不等异步的事。

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use hs_m3u8_core::{
    CancellationToken, Engine, FileOutputOptions, FileRequest, HttpErrorKind, Proxy, RetryPolicy,
    Source, Timeouts, Url,
};
use solen_plugin::{
    BoxFuture, Bundle, ChannelSelectionError, ClaimDecision, ClaimIndex, ClaimRule, Fetch,
    FetchError, FetchRequest, Home, HostCompat, HostOverlap, HostPattern, Index, InstallError,
    InstallProgress, InstallStage, Isolation, LoadError, LoadedPlugin, OptionItem, Package,
    Permission, PluginClaims, Release, Runner, SettingKind, UpdateCandidate,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::{Event, Handle, PROGRESS_INTERVAL, Shared, lock};
use crate::plugins::{
    Accept, Available, DEFAULT_REPOSITORY, Inspection, InstallFrom, OFFICIAL_PLUGIN_MIRROR_BASE,
    OfferState, PluginInfo, PluginOffer, PluginRepo, PluginSource, PluginState, PluginUrlMatch,
    RepoIndex, RepoPluginMatch, SettingValue, SiteChoice, official_plugin_mirror_url,
    parse_github_repository, validate_repository,
};
use crate::store::{self, PluginRepoRow, PluginRow, RowState, Slot};
use crate::{Error, Settings};

/// 用户最多可额外添加多少个第三方插件仓库。
const MAX_PLUGIN_REPOS: usize = 32;

/// 单次解析或快速查询的最长等待时间：YouTube 首次需拉取播放器并解挑战，慢速代理下约半分钟。
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);
/// 取到的索引多久之内照用（插件页、查认领、装）。
const INDEX_FRESH: Duration = Duration::from_secs(60 * 60);
/// 索引拉取失败后的短时负缓存窗口：非强制调用在此期间直接复用当次失败结果，不反复重连代理。
const INDEX_FAIL_BACKOFF: Duration = Duration::from_secs(45);
/// 新任务辅助推荐查询插件索引的上限耗时，超时即跳过推荐继续识别任务地址。
const SUGGEST_TIMEOUT: Duration = Duration::from_millis(2500);
/// 索引元数据拉取的重试策略（小体积 JSON，避免代理拒绝时按分片下载策略长时间反复重试）。
const INDEX_RETRY: RetryPolicy = RetryPolicy {
    attempts: NonZeroU32::new(2).expect("非零"),
    base_delay: Duration::from_millis(500),
    max_delay: Duration::from_secs(1),
};
/// 索引元数据拉取的超时上限。
const INDEX_TIMEOUTS: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    read_idle: Duration::from_secs(10),
    request: Duration::from_secs(20),
};
/// 索引最多多少字节：认领规则多的插件的索引可达数 MB。
const INDEX_LIMIT: u64 = 16 << 20;
/// GitHub 的接口回应最多多少字节。
const API_LIMIT: u64 = 1 << 20;
/// 插件 README 最多多少字节。
const README_LIMIT: u64 = 512 << 10;
/// 内存里最多缓存多少份按提交取回的插件 README。
const README_CACHE_MAX: usize = 64;
/// 解析失败而换新版重试时，等新版装好最多等多久：下载十几 MB 加离线安装与自检，慢的代理下也在几分钟内。
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// 插件放在哪、从哪取。
#[derive(Debug, Clone)]
pub struct PluginConfig {
    /// 插件目录（见 [`solen_plugin::Home`]），不存在时用到时建
    pub root: PathBuf,
    /// 随应用带的 Python 与 QuickJS-NG；应用不发布的平台为 None（插件装不了）
    pub bundle: Option<Bundle>,
    /// 插件仓库（`<所有者>/<仓库>`），装在存储里记作来源
    pub repository: String,
    /// 默认仓库索引的地址（见 [`Index::url`]）
    pub index: Url,
    /// 可选的第三方仓库索引基地址（仅测试用，设为 `http://127.0.0.1:<port>/` 时，第三方仓库 `owner/repo`
    /// 映射到 `<base>/<owner>/<repo>/index.json`）；生产环境为 None，一律走 GitHub 固定 `index` Release
    pub repo_index_base: Option<Url>,
    /// 默认官方仓库（`solen-app/plugins`）在直连 GitHub 超时、重置或 5xx 时的边缘缓存镜像根地址（以 `/` 结尾）；
    /// 仅用于默认官方仓库的索引与插件包，绝不用于第三方仓库或依赖库
    pub official_mirror: Option<Url>,
    /// 索引元数据拉取的超时上限（默认 10s 连接 / 15s 首包）
    pub index_timeouts: Timeouts,
    /// 插件包下载的超时覆盖（默认 None，遵循核心默认超时）
    pub package_timeouts: Option<Timeouts>,
    /// 从 GitHub 地址装时用的接口与源码包的地址
    pub github: GitHub,
    /// 0.5.x 的组件目录（见 `crate::legacy`）；没有时为 None
    pub legacy: Option<PathBuf>,
    /// 多久查一次已装插件的新版（跟着设置里的「自动检查更新」）；None 为不查
    pub update_every: Option<Duration>,
    /// 当前宿主的插件兼容能力（Solen 版本、协议版本、界面协议与运行时）
    pub host_compat: HostCompat,
}

/// GitHub 的地址，以 `/` 结尾。
#[derive(Debug, Clone)]
pub struct GitHub {
    /// REST 接口的根（查标签的提交）
    pub api: Url,
    /// 源码包的根（`<根>/<所有者>/<仓库>/zip/<提交>`）
    pub archive: Url,
}

impl GitHub {
    pub fn official() -> GitHub {
        GitHub {
            api: Url::parse("https://api.github.com/").expect("写死的地址"),
            archive: Url::parse("https://codeload.github.com/").expect("写死的地址"),
        }
    }
}

impl PluginConfig {
    /// 应用默认的检查间隔。
    pub const UPDATE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
    /// 索引元数据拉取的默认超时上限。
    pub const DEFAULT_INDEX_TIMEOUTS: Timeouts = INDEX_TIMEOUTS;

    /// 插件放在 `root`、从默认仓库与 GitHub 取、每天查一次新版的配置。
    pub fn official(root: PathBuf, bundle: Option<Bundle>) -> PluginConfig {
        PluginConfig {
            root,
            bundle,
            repository: DEFAULT_REPOSITORY.to_owned(),
            index: Index::v2_url(DEFAULT_REPOSITORY).expect("默认仓库的写法合规"),
            repo_index_base: None,
            official_mirror: Some(Url::parse(OFFICIAL_PLUGIN_MIRROR_BASE).expect("固定合法地址")),
            index_timeouts: INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub::official(),
            legacy: None,
            update_every: Some(PluginConfig::UPDATE_EVERY),
            host_compat: HostCompat::current(),
        }
    }

    /// 不启用插件运行时、不联网取索引的配置（供无关模块的测试使用）。
    pub fn without_plugins(root: PathBuf) -> PluginConfig {
        PluginConfig {
            root,
            bundle: None,
            repository: DEFAULT_REPOSITORY.to_owned(),
            index: Url::parse("http://127.0.0.1:9/index-v2.json").expect("写死的地址"),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub {
                api: Url::parse("http://127.0.0.1:9/").expect("写死的地址"),
                archive: Url::parse("http://127.0.0.1:9/").expect("写死的地址"),
            },
            legacy: None,
            update_every: None,
            host_compat: HostCompat::current(),
        }
    }
}

/// 取到的索引与据它认网址用的。
pub(super) struct IndexView {
    pub index: Index,
    /// 各插件（按索引的先后）只含它自己的认领的索引
    suggest: Vec<(String, ClaimIndex)>,
}

impl IndexView {
    fn build(body: &[u8], expected_repo: &str, host: &HostCompat) -> Result<IndexView, Error> {
        let index =
            Index::parse_for_host(body, host).map_err(|error| Error::PluginIndex(error.0))?;
        if !index.repository.eq_ignore_ascii_case(expected_repo) {
            return Err(Error::PluginIndex(format!(
                "索引声明的仓库为 {}，与目标仓库 {expected_repo} 不符",
                index.repository
            )));
        }
        let mut suggest = Vec::with_capacity(index.plugins.len());
        for listing in &index.plugins {
            let Ok(release) = listing.default_release(host) else {
                continue;
            };
            let claims = PluginClaims {
                id: listing.id.clone(),
                rules: release.claims.clone(),
            };
            let built = ClaimIndex::build(&[claims], BTreeMap::new())
                .map_err(|error| Error::PluginIndex(format!("{}：{}", listing.id, error.0)))?;
            suggest.push((listing.id.clone(), built));
        }
        Ok(IndexView { index, suggest })
    }
}

/// 仓库的索引对一个已装的插件都不认的网址怎么说。
pub(super) enum Suggest {
    /// 索引里有插件认领：装它
    Plugin(PluginOffer),
    /// 索引里有插件标它是 DRM 的
    Drm,
    Nobody,
    /// 索引没取到：原因
    Unknown(String),
}

/// 查已装插件的认领的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Claim {
    /// 认领里标为用 DRM 加密的网站：下载不了
    Drm,
    /// 已装的这个插件（编号）认领
    Plugin(String),
    /// 没有已装的插件认领
    Nobody,
    /// 问插件的进程没问成：原因。照没人认领往下走
    Unknown(String),
    /// 问插件的进程时发现它起不来：停下等重装
    Unusable { plugin: String, reason: String },
    /// `site_plugin` 的不变量不成立（程序错误）：以 `Plugin` 失败，写明主机
    Invariant(String),
}

/// 插件此刻进行中的一次安装或换版本任务。
struct ActiveJob {
    id: u64,
    cancel: CancellationToken,
    /// 开始前的状态（取消时回到它）
    before: PluginState,
    /// 任务协程完全退出（不再读写磁盘与内存注册表）时置为 true
    done: watch::Receiver<bool>,
}

/// 一个插件在内存里的样子。
struct Entry {
    /// 存储里的记录；第一次装、还没装上（在装或没装成）时为 None
    row: Option<PluginRow>,
    /// 给人看的名字：清单的，没有清单时为索引里的或编号
    name: String,
    name_i18n: solen_plugin::Translations,
    /// 装着时读出的定义（版本目录里的）；读不出时为 None（状态为坏了）
    plugin: Option<LoadedPlugin>,
    /// 已装版本因不兼容当前宿主而无法加载（例如从更高版本 Solen 退回）：绝不触发更低基线的自动降级更新
    incompatible: bool,
    /// 装好、启用、读得出时的进程管理器；换了版本、设置或停用时换掉（旧进程随最后一个用它的任务结束）
    runner: Option<Arc<Runner>>,
    state: PluginState,
    /// 在装或换版本时：它的任务序号、取消信号与开始前的状态
    job: Option<ActiveJob>,
    /// 渠道上的新版（取到索引时算）
    update: Option<Available>,
}

impl Entry {
    fn installed(&self) -> Option<&Slot> {
        self.row.as_ref().and_then(|row| row.installed.as_ref())
    }

    fn enabled(&self) -> bool {
        self.row.as_ref().is_some_and(|row| row.enabled)
    }
}

/// 各插件、重合主机的记录、认领索引与各仓库的索引缓存。
struct Registry {
    entries: BTreeMap<String, Entry>,
    sites: BTreeMap<String, String>,
    claims: Arc<ClaimIndex>,
    /// 已配置的插件仓库：第一项永远为内置默认仓库，后续按添加顺序排列
    repos: Vec<PluginRepo>,
    /// 各仓库的索引缓存，键为小写仓库名（见 [`repo_key`]）
    indexes: BTreeMap<String, (Instant, Arc<IndexView>)>,
    /// 正在异步清理磁盘目录的已卸载插件：同一编号再次安装或换版本前须等它删完
    removing: BTreeMap<String, watch::Receiver<bool>>,
}

impl Registry {
    /// 已启用、装着、读得出的插件的认领，按装的先后（同一时刻按编号；还没记进存储的排最后）。`replace` 为
    /// `(编号, 认领)` 时那个插件的换成给的（None 为它不参与）；不在里面的插件也加上。
    fn claims_of(&self, replace: Option<(&str, Option<&[ClaimRule]>)>) -> Vec<PluginClaims> {
        let mut listed: Vec<(i64, &str, &[ClaimRule])> = Vec::new();
        for (id, entry) in &self.entries {
            let at = entry.row.as_ref().map_or(i64::MAX, |row| row.installed_at);
            match replace {
                Some((replaced, rules)) if replaced == id => {
                    if let Some(rules) = rules {
                        listed.push((at, id, rules));
                    }
                }
                _ => {
                    if entry.enabled()
                        && let Some(plugin) = &entry.plugin
                    {
                        listed.push((at, id, &plugin.rules));
                    }
                }
            }
        }
        if let Some((id, Some(rules))) = replace
            && !self.entries.contains_key(id)
        {
            listed.push((i64::MAX, id, rules));
        }
        listed.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        listed
            .into_iter()
            .map(|(_, id, rules)| PluginClaims {
                id: id.to_owned(),
                rules: rules.to_vec(),
            })
            .collect()
    }

    /// 照认领 `claims` 定下重合主机的记录：去掉已不再重合与指向不在候选里的插件的；重合而没有有效记录的，用 `chosen` 里
    /// 给的（在候选里时），否则 `favored`（在候选里时），否则候选里装得最早的。返回新的记录与据它建的认领索引；不变量
    /// 仍不成立时为程序错误，报出、什么也不改。
    fn plan_sites(
        &self,
        claims: &[PluginClaims],
        chosen: &BTreeMap<String, String>,
        favored: Option<&str>,
    ) -> Result<(BTreeMap<String, String>, ClaimIndex), Error> {
        let compile = |sites: BTreeMap<String, String>| {
            ClaimIndex::build(claims, sites).map_err(|error| Error::Corrupt(error.0))
        };
        let bare = compile(BTreeMap::new())?;
        let overlaps = bare.overlaps();
        let mut sites: BTreeMap<String, String> = BTreeMap::new();
        for overlap in &overlaps {
            let key = overlap.pattern.as_pattern_str();
            let candidate =
                |id: Option<&String>| id.filter(|id| overlap.plugins.contains(id)).cloned();
            let same_candidates = overlap
                .plugins
                .iter()
                .all(|id| self.claims.covers_pattern(&overlap.pattern, id));
            let pick = candidate(chosen.get(&key))
                .or_else(|| candidate(self.sites.get(&key)))
                .or_else(|| {
                    same_candidates
                        .then(|| candidate(parent_site(&self.sites, &overlap.pattern)))
                        .flatten()
                })
                .or_else(|| {
                    favored
                        .map(str::to_owned)
                        .filter(|id| overlap.plugins.contains(id))
                })
                .or_else(|| candidate(parent_site(&self.sites, &overlap.pattern)))
                .or_else(|| overlap.plugins.first().cloned())
                .expect("重合的主机至少有两个候选");
            sites.insert(key, pick);
        }
        let index = compile(sites.clone())?;
        index.check_invariants().map_err(Error::SitePlugin)?;
        Ok((sites, index))
    }

    /// 照手里已有的各仓库索引重算各插件的 `update`，返回这一项变了的插件编号。
    fn refresh_updates(&mut self, host: &HostCompat) -> Vec<String> {
        let mut changed = Vec::new();
        let ids: Vec<String> = self.entries.keys().cloned().collect();
        for id in ids {
            let update = available(self, &id, host);
            let entry = self.entries.get_mut(&id).expect("刚列出的编号");
            if entry.update != update {
                entry.update = update;
                changed.push(id);
            }
        }
        changed
    }

    /// 查找已配置的仓库（不区分 ASCII 大小写）。
    fn find_repo(&self, repository: &str) -> Option<&PluginRepo> {
        self.repos
            .iter()
            .find(|repo| repo.repository.eq_ignore_ascii_case(repository))
    }

    /// 取得仓库 `repository` 已缓存的索引视图。
    fn cached_index(&self, repository: &str) -> Option<Arc<IndexView>> {
        self.indexes
            .get(&repo_key(repository))
            .map(|(_, view)| view.clone())
    }
}

/// 仓库名的规范化比较键（GitHub 仓库名不区分 ASCII 大小写）。
fn repo_key(repository: &str) -> String {
    repository.to_ascii_lowercase()
}

/// 仓库索引读取策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexPolicy {
    /// 非强制查询：复用新鲜成功缓存与短时负缓存；无缓存时合并为单飞在途拉取。
    Cached,
    /// 用户显式安装/检查详情：复用新鲜成功缓存，但忽略并清除短时负缓存以允许立即重试。
    PreferCached,
    /// 强制刷新：清除该仓库负缓存并跳过成功缓存；若当前同世代已有在途拉取则共享其结果。
    Refresh,
}

/// 单次在途索引拉取的广播结果。
#[derive(Clone)]
enum FlightOutcome {
    Ready(Arc<IndexView>),
    PluginIndex(String),
    InvalidInput(String),
    Corrupt(String),
    /// 因代理变更或仓库被移除而作废，等待方须按最新世代重新决定。
    Superseded,
    Closed,
}

/// 单个仓库正在进行的索引拉取任务。
struct InFlight {
    seq: u64,
    cancel: CancellationToken,
    done: watch::Receiver<Option<FlightOutcome>>,
}

/// 各仓库索引拉取的并发单飞与短时负缓存状态（锁序位于 `registry` 之后）。
struct IndexFetchState {
    /// 代理变更时递增；非当前世代的在途结果绝不写回缓存或负缓存。
    epoch: u64,
    next_seq: u64,
    /// 负缓存：仓库键 -> (失败时刻, 错误说明)。
    failures: BTreeMap<String, (Instant, String)>,
    /// 当前世代各仓库正在飞的拉取任务。
    inflight: BTreeMap<String, InFlight>,
}

impl IndexFetchState {
    fn new() -> Self {
        Self {
            epoch: 0,
            next_seq: 1,
            failures: BTreeMap::new(),
            inflight: BTreeMap::new(),
        }
    }

    /// 读取 `key` 在 `now` 时刻仍有效的负缓存错误说明；已过期的顺手清理。
    fn active_failure(&mut self, key: &str, now: Instant, backoff: Duration) -> Option<String> {
        let expired = match self.failures.get(key) {
            Some((at, _)) => now.saturating_duration_since(*at) >= backoff,
            None => return None,
        };
        if expired {
            self.failures.remove(key);
            return None;
        }
        self.failures.get(key).map(|(_, reason)| reason.clone())
    }

    /// 清除全部仓库的负缓存。
    fn clear_failures(&mut self) {
        self.failures.clear();
    }

    /// 代理配置变更：递增世代号、清空负缓存，并取出全部旧在途任务的取消令牌由调用方取消。
    fn invalidate_on_proxy_change(&mut self) -> Vec<CancellationToken> {
        self.epoch = self.epoch.wrapping_add(1);
        self.failures.clear();
        std::mem::take(&mut self.inflight)
            .into_values()
            .map(|flight| flight.cancel)
            .collect()
    }

    /// 移除仓库 `key`：清空全部负缓存，若该仓库有在途拉取则摘除并返回其取消令牌。
    fn on_repo_removed(&mut self, key: &str) -> Option<CancellationToken> {
        self.failures.clear();
        self.inflight.remove(key).map(|flight| flight.cancel)
    }

    /// 服务关闭：取出全部在途拉取任务的取消令牌。
    fn cancel_all(&mut self) -> Vec<CancellationToken> {
        std::mem::take(&mut self.inflight)
            .into_values()
            .map(|flight| flight.cancel)
            .collect()
    }
}

/// 保证单飞拉取任务无论正常退出、取消还是异常都能清理自身的 `inflight` 槽位。
struct FlightGuard {
    shared: Arc<Shared>,
    key: String,
    seq: u64,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        let mut state = lock(&self.shared.plugins.index_state);
        if state
            .inflight
            .get(&self.key)
            .is_some_and(|flight| flight.seq == self.seq)
        {
            state.inflight.remove(&self.key);
        }
    }
}

/// 插件的状态与排程（见模块说明）。
pub(super) struct Plugins {
    home: Home,
    repository: String,
    index_url: Url,
    repo_index_base: Option<Url>,
    official_mirror: Option<Url>,
    index_timeouts: Timeouts,
    package_timeouts: Option<Timeouts>,
    github: GitHub,
    pub(super) legacy: Option<PathBuf>,
    pub(super) update_every: Option<Duration>,
    registry: Mutex<Registry>,
    /// 安装任务序号（防止已卸载取消的旧任务误改并发重开的新任务）
    job_ids: AtomicU64,
    /// 任何插件的状态或记录变了即加一：等着装好的准备看它
    changes: watch::Sender<u64>,
    /// 各仓库索引的单飞在途表与短时负缓存状态
    index_state: Mutex<IndexFetchState>,
    /// 清扫时独占，装与换版本的整个过程共享：清扫不会删掉在装的
    sweeping: tokio::sync::RwLock<()>,
    /// 按地址缓存已取回的插件 README 原文
    readmes: Mutex<BTreeMap<String, String>>,
}

impl Plugins {
    /// 照存储里的记录 `rows`（已定下 0.5.x 带来的那条）、重合主机的记录 `sites` 与已添加的第三方仓库 `extra_repos` 建：
    /// 读出装着的各插件的定义，建进程管理器与认领索引。读不出的记为坏了。
    pub(super) fn new(
        config: PluginConfig,
        rows: Vec<PluginRow>,
        sites: BTreeMap<String, String>,
        extra_repos: Vec<PluginRepoRow>,
        initial_proxy: &Proxy,
        initial_speed_limit: Option<u64>,
    ) -> Result<Plugins, Error> {
        let home = Home::with_compat(config.root, config.bundle, config.host_compat);
        let mut entries = BTreeMap::new();
        for row in rows {
            let (plugin, state, incompatible) = match (&row.installed, row.state) {
                (Some(slot), RowState::Installed) => match home.load_for_host(&row.id, &slot.dir) {
                    Ok(plugin) => (Some(plugin), PluginState::Ready, false),
                    Err(error) => {
                        let incompat = matches!(error, LoadError::Incompatible(_));
                        (None, PluginState::Broken(error.to_string()), incompat)
                    }
                },
                _ => (None, PluginState::Pending, false),
            };
            let name = plugin
                .as_ref()
                .map_or_else(|| row.id.clone(), |plugin| plugin.manifest.name.clone());
            let runner = match (&plugin, &row.installed) {
                (Some(plugin), Some(slot)) if row.enabled => runner_for(
                    &home,
                    plugin.clone(),
                    &slot.dir,
                    &row.settings,
                    initial_proxy,
                    initial_speed_limit,
                ),
                _ => None,
            };
            entries.insert(
                row.id.clone(),
                Entry {
                    row: Some(row),
                    name,
                    name_i18n: plugin
                        .as_ref()
                        .map(|p| p.manifest.name_i18n.clone())
                        .unwrap_or_default(),
                    plugin,
                    incompatible,
                    runner,
                    state,
                    job: None,
                    update: None,
                },
            );
        }
        let mut repos = vec![PluginRepo {
            repository: config.repository.clone(),
            builtin: true,
            added_at: 0,
        }];
        for row in extra_repos {
            if !repos
                .iter()
                .any(|existing| existing.repository.eq_ignore_ascii_case(&row.repository))
            {
                repos.push(PluginRepo {
                    repository: row.repository,
                    builtin: false,
                    added_at: row.added_at,
                });
            }
        }
        let mut registry = Registry {
            entries,
            sites,
            claims: Arc::new(ClaimIndex::empty()),
            repos,
            indexes: BTreeMap::new(),
            removing: BTreeMap::new(),
        };
        let claims = registry.claims_of(None);
        // 启动时不改存储：记录对不上（之前的版本写的、或读不出的插件不再参与）时照现有的建，粘贴到那些主机时报出
        let index = ClaimIndex::build(&claims, registry.sites.clone())
            .map_err(|error| Error::Corrupt(format!("插件的认领：{}", error.0)))?;
        registry.claims = Arc::new(index);
        Ok(Plugins {
            home,
            repository: config.repository,
            index_url: config.index,
            repo_index_base: config.repo_index_base,
            official_mirror: config.official_mirror,
            index_timeouts: config.index_timeouts,
            package_timeouts: config.package_timeouts,
            github: config.github,
            legacy: config.legacy,
            update_every: config.update_every,
            registry: Mutex::new(registry),
            job_ids: AtomicU64::new(1),
            changes: watch::Sender::new(0),
            index_state: Mutex::new(IndexFetchState::new()),
            sweeping: tokio::sync::RwLock::new(()),
            readmes: Mutex::new(BTreeMap::new()),
        })
    }

    /// 仓库 `repository` 的索引下载地址：优先 `index-v2.json`，HTTP 404 时回退 `index.json`。
    fn index_urls_of(&self, repository: &str) -> Result<(Url, Option<Url>), Error> {
        if repository.eq_ignore_ascii_case(&self.repository) {
            if self.index_url.path().ends_with("/index-v2.json") {
                let fallback = sibling_url(&self.index_url, "index.json")?;
                return Ok((self.index_url.clone(), Some(fallback)));
            }
            if self.index_url.path().ends_with("/index.json") {
                let primary = sibling_url(&self.index_url, "index-v2.json")?;
                return Ok((primary, Some(self.index_url.clone())));
            }
            return Ok((self.index_url.clone(), None));
        }
        if let Some(base) = &self.repo_index_base {
            let v2 = base
                .join(&format!("{repository}/index-v2.json"))
                .map_err(|error| {
                    Error::InvalidInput(format!("仓库 {repository} 地址无效：{error}"))
                })?;
            let v1 = base
                .join(&format!("{repository}/index.json"))
                .map_err(|error| {
                    Error::InvalidInput(format!("仓库 {repository} 地址无效：{error}"))
                })?;
            return Ok((v2, Some(v1)));
        }
        let v2 = Index::v2_url(repository)
            .ok_or_else(|| Error::InvalidInput(format!("GitHub 仓库 {repository:?} 不合法")))?;
        let v1 = Index::url(repository)
            .ok_or_else(|| Error::InvalidInput(format!("GitHub 仓库 {repository:?} 不合法")))?;
        Ok((v2, Some(v1)))
    }

    /// 当前宿主的插件兼容能力。
    pub(super) fn home_root(&self) -> &std::path::Path {
        self.home.root()
    }

    pub(super) fn host_compat(&self) -> &HostCompat {
        self.home.compat()
    }

    /// 插件根目录管理器。
    pub(super) fn home(&self) -> &Home {
        &self.home
    }

    /// 所有当前启用且运行正常的插件 `(plugin_id, Runner)` 列表（供动态控制广播使用）。
    pub(super) fn active_runners(&self) -> Vec<(String, Arc<Runner>)> {
        let registry = lock(&self.registry);
        registry
            .entries
            .iter()
            .filter(|(_, entry)| !matches!(entry.state, PluginState::Broken(_)))
            .filter_map(|(id, entry)| Some((id.clone(), entry.runner.clone()?)))
            .collect()
    }

    /// 插件 `id` 用于系统代理探测的基准网址：取首个非拒绝、非 `any_host` 认领规则中的基准主机，否则回退 `https://example.com/`。
    pub(super) fn probe_url_for_proxy(&self, id: &str) -> Url {
        let registry = lock(&self.registry);
        let rules = registry
            .entries
            .get(id)
            .and_then(|entry| entry.plugin.as_ref())
            .map_or(&[][..], |plugin| plugin.rules.as_slice());
        probe_url_of_rules(rules)
    }

    /// 评估声明了权限 `permissions` 的插件在当前插件数据根目录上的实际隔离方式。
    pub(crate) fn isolation_for(&self, permissions: &[Permission]) -> Isolation {
        Isolation::of_in(permissions, Some(self.home.root()))
    }

    /// 插件 `id` 的展示与安装来源摘要 `(name, name_i18n, version, source, commit)`。
    pub(super) fn source_summary(
        &self,
        id: &str,
    ) -> (
        String,
        solen_plugin::Translations,
        Option<String>,
        Option<PluginSource>,
        Option<String>,
    ) {
        let registry = lock(&self.registry);
        match registry.entries.get(id) {
            Some(entry) => (
                entry.name.clone(),
                entry.name_i18n.clone(),
                entry.installed().map(|s| s.version.clone()),
                entry.row.as_ref().map(|r| r.source.clone()),
                entry.row.as_ref().and_then(|r| r.commit.clone()),
            ),
            None => (id.to_owned(), Default::default(), None, None, None),
        }
    }

    /// 代理设置变更时：递增世代、清空全部索引负缓存并取消旧世代的在途索引拉取。
    pub(super) fn on_proxy_changed(&self) {
        let cancels = lock(&self.index_state).invalidate_on_proxy_change();
        for cancel in cancels {
            cancel.cancel();
        }
    }

    /// 清除全部仓库的索引负缓存（不打断正常在途拉取）。
    fn clear_index_failures(&self) {
        lock(&self.index_state).clear_failures();
    }

    /// 本机是否带了插件运行时。
    pub(super) fn available(&self) -> bool {
        self.home.available()
    }

    /// 确保本版应用的随带运行时已解出（应用升级换了随带运行时 `id` 后首次起插件前调）。
    pub(super) async fn ensure_runtimes(&self) -> Result<(), solen_plugin::PluginError> {
        let _not_sweeping = self.sweeping.read().await;
        self.home
            .ensure_runtimes()
            .await
            .map(|_| ())
            .map_err(|error| solen_plugin::PluginError::Broken(error.to_string()))
    }

    /// 取消所有进行中的插件安装、换版本与索引拉取任务（服务关闭时调）。
    pub(super) fn cancel_all_jobs(&self) {
        {
            let registry = lock(&self.registry);
            for entry in registry.entries.values() {
                if let Some(job) = &entry.job {
                    job.cancel.cancel();
                }
            }
        }
        let cancels = lock(&self.index_state).cancel_all();
        for cancel in cancels {
            cancel.cancel();
        }
    }

    /// 取走全部已装插件的进程管理器（服务关闭停下所有任务后调，以便在运行时里停掉常驻子进程）。
    pub(super) fn take_runners(&self) -> Vec<Arc<Runner>> {
        let mut registry = lock(&self.registry);
        registry
            .entries
            .values_mut()
            .filter_map(|entry| entry.runner.take())
            .collect()
    }

    /// 以 [`crate::FailureKind::Plugin`] 失败的网页视频任务是否可由用户点「安装 / 重新安装〈插件名〉并重试」恢复：本机带了
    /// 运行时，且该插件不是被用户主动停用了。
    pub(super) fn can_install_for_task(&self, id: &str) -> bool {
        if !self.home.available() {
            return false;
        }
        let registry = lock(&self.registry);
        !registry
            .entries
            .get(id)
            .and_then(|entry| entry.row.as_ref())
            .is_some_and(|row| !row.enabled)
    }

    /// 插件 `id` 在网页视频任务启动不了时的具体原因。
    pub(super) fn unavailable_reason(&self, id: &str) -> String {
        if !self.home.available() {
            return "此平台不支持插件".to_owned();
        }
        let registry = lock(&self.registry);
        let Some(entry) = registry.entries.get(id) else {
            return format!("插件 {id} 尚未安装");
        };
        let name = &entry.name;
        if entry.row.as_ref().is_some_and(|row| !row.enabled) {
            return format!("插件 {name} 已停用");
        }
        match &entry.state {
            PluginState::Failed(reason) => format!("插件 {name} 安装失败：{reason}"),
            PluginState::Broken(reason) => format!("插件 {name} 无法运行：{reason}"),
            PluginState::Pending => format!("插件 {name} 尚未安装"),
            PluginState::Installing(_)
            | PluginState::Updating(_)
            | PluginState::Ready
            | PluginState::UpdateFailed(_) => format!("插件 {name} 尚未就绪"),
        }
    }

    /// 已启用插件的认领索引。
    pub(super) fn claims(&self) -> Arc<ClaimIndex> {
        lock(&self.registry).claims.clone()
    }

    /// 同步判定 `url` 在当前已启用认领索引中是否静态归属插件 `plugin_id`（不启动子进程），或在 `plugin_id` 停用时匹配其认领规则。
    pub(super) fn static_plugin_claims_url(&self, plugin_id: &str, url: &Url) -> bool {
        let claims = self.claims();
        if let Ok(solen_plugin::ClaimDecision::Plugin(claimed)) = claims.lookup_sync(url) {
            return claimed == plugin_id;
        }
        self.disabled_plugin_claims_url(plugin_id, url).is_some()
    }

    /// 若插件 `plugin_id` 当前已安装但处于停用状态且其认领规则匹配 `url`，返回其展示名称（用于避免对已停用插件的私有地址发未认证直探）。
    pub(super) fn disabled_plugin_claims_url(&self, plugin_id: &str, url: &Url) -> Option<String> {
        let (rules, name) = {
            let registry = lock(&self.registry);
            let entry = registry.entries.get(plugin_id)?;
            let row = entry.row.as_ref()?;
            if row.enabled {
                return None;
            }
            let plugin = entry.plugin.as_ref()?;
            (plugin.rules.clone(), entry.name.clone())
        };
        let single = ClaimIndex::build(
            &[PluginClaims {
                id: plugin_id.to_owned(),
                rules,
            }],
            BTreeMap::new(),
        )
        .ok()?;
        matches!(
            single.lookup_sync(url),
            Ok(solen_plugin::ClaimDecision::Plugin(claimed)) if claimed == plugin_id
        )
        .then_some(name)
    }

    /// 插件 `id` 能用时的进程管理器：装着、启用、没坏。
    pub(super) fn runner(&self, id: &str) -> Option<Arc<Runner>> {
        let registry = lock(&self.registry);
        let entry = registry.entries.get(id)?;
        if matches!(entry.state, PluginState::Broken(_)) {
            return None;
        }
        entry.runner.clone()
    }

    /// 插件 `id` 声明的包内光栅图标 `(插件包根目录, 相对路径)`。
    pub(super) fn icon_target(&self, id: &str) -> Option<(PathBuf, String)> {
        let registry = lock(&self.registry);
        let entry = registry.entries.get(id)?;
        let loaded = entry.plugin.as_ref()?;
        let rel = loaded.manifest.icon.as_ref()?;
        Some((loaded.dir.clone(), rel.clone()))
    }

    /// 插件 `id` 此刻的状态；没有这个插件时为 None。
    pub(super) fn state(&self, id: &str) -> Option<PluginState> {
        lock(&self.registry)
            .entries
            .get(id)
            .map(|entry| entry.state.clone())
    }

    /// 插件 `id` 给人看的名字；没有这个插件时为编号。
    pub(super) fn name(&self, id: &str) -> (String, solen_plugin::Translations) {
        lock(&self.registry).entries.get(id).map_or_else(
            || (id.to_owned(), Default::default()),
            |entry| (entry.name.clone(), entry.name_i18n.clone()),
        )
    }

    /// 看插件的变化（见 [`Plugins::changes`] 字段）。
    pub(super) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub(super) fn bump(&self) {
        self.changes
            .send_modify(|count| *count = count.wrapping_add(1));
    }
}

fn probe_url_of_rules(rules: &[ClaimRule]) -> Url {
    for rule in rules {
        if rule.refuse.is_some() || rule.any_host {
            continue;
        }
        for host in &rule.hosts {
            let domain = match host {
                HostPattern::Exact(h) | HostPattern::Subdomains(h) => h.as_str(),
            };
            if let Ok(url) = Url::parse(&format!("https://{domain}/")) {
                return url;
            }
        }
    }
    Url::parse("https://example.com/").expect("固定合法地址")
}

pub(super) fn set_proxy_resolver(runner: &Runner, proxy: &Proxy) {
    let proxy = proxy.clone();
    let probe = probe_url_of_rules(&runner.plugin().rules);
    runner.set_proxy_resolver(move |url| {
        super::resolve::proxy_url_for(&proxy, url.unwrap_or(&probe))
    });
}

fn initial_proxy_string(proxy: &Proxy, rules: &[ClaimRule]) -> String {
    let probe = probe_url_of_rules(rules);
    super::resolve::proxy_url_for(proxy, &probe)
        .ok()
        .flatten()
        .map_or_else(String::new, |url| url.to_string())
}

/// 插件 `plugin`（装在版本目录 `slot`）照设置 `settings` 的进程管理器；应用不发布的平台为 None。
fn runner_for(
    home: &Home,
    plugin: LoadedPlugin,
    slot: &str,
    settings: &BTreeMap<String, serde_json::Value>,
    proxy: &Proxy,
    initial_speed_limit: Option<u64>,
) -> Option<Arc<Runner>> {
    home.runner_config(plugin, slot, settings.clone(), EXTRACT_TIMEOUT)
        .map(|mut config| {
            if config.plugin.manifest.effective_session().0 == solen_plugin::SessionMode::Stateless
            {
                config.initial_proxy = initial_proxy_string(proxy, &config.plugin.rules);
            }
            config.initial_speed_limit = initial_speed_limit;
            let runner = Runner::new(config);
            if runner.is_multiplex() {
                set_proxy_resolver(&runner, proxy);
            }
            Arc::new(runner)
        })
}

/// 主源（GitHub Releases）返回传输故障、超时、截断或 403/408/429/5xx 时允许自动回退至官方镜像。
fn should_fallback_to_mirror(error: &hs_m3u8_core::Error) -> bool {
    match error {
        hs_m3u8_core::Error::Cancelled => false,
        hs_m3u8_core::Error::Incomplete { .. } => true,
        hs_m3u8_core::Error::Http { kind, .. } => matches!(
            kind,
            HttpErrorKind::Timeout
                | HttpErrorKind::Connect(_)
                | HttpErrorKind::Transport(_)
                | HttpErrorKind::Status(403 | 408 | 429 | 500..=599)
        ),
        hs_m3u8_core::Error::Segment { cause, .. } => should_fallback_to_mirror(cause),
        _ => false,
    }
}

/// 经核心的文件下载（应用的代理、续传）下载插件包与依赖库。
struct Downloader {
    engine: Engine,
    proxy: Proxy,
    /// 仅默认官方仓库插件包启用：`(主索引基准地址, 镜像根地址)`
    official_mirror: Option<(Url, Url)>,
    timeouts: Option<Timeouts>,
}

impl Downloader {
    async fn fetch_from(
        &self,
        url: &Url,
        request: &FetchRequest<'_>,
        fast_fail_for_mirror: bool,
    ) -> Result<(), hs_m3u8_core::Error> {
        let mut source = Source::new(url.clone());
        source.http.proxy = self.proxy.clone();
        if let Some(timeouts) = self.timeouts {
            source.http.timeouts = timeouts;
        }
        if fast_fail_for_mirror {
            source.http.retry = RetryPolicy {
                attempts: NonZeroU32::new(1).expect("非零"),
                base_delay: Duration::from_millis(100),
                max_delay: Duration::from_millis(100),
            };
        }
        let mut output = FileOutputOptions::new(request.dest.to_path_buf());
        // 整个名字后加 `.hsdl`：`with_extension` 会截掉版本号里最后一个点之后的部分
        let mut work_dir = request.dest.as_os_str().to_owned();
        work_dir.push(".hsdl");
        output.work_dir = Some(PathBuf::from(work_dir));
        let mut file = FileRequest::new(source, output);
        // GitHub、PyPI 的下载经重定向到每次签名不同的地址：以内容的哈希担保，换了地址也续传
        file.identity = request.sha256.map(|sha256| format!("sha256:{sha256}"));
        let job = self.engine.start_file(file)?;
        let control = job.control();
        let mut watching = control.progress();
        let waiting = job.wait();
        tokio::pin!(waiting);
        let result = loop {
            tokio::select! {
                result = &mut waiting => break result,
                changed = watching.changed() => {
                    if changed.is_ok() {
                        let now = watching.borrow_and_update().clone();
                        (request.progress)(now.bytes, now.total);
                    }
                }
                () = request.cancel.cancelled() => {
                    control.cancel();
                    break waiting.await;
                }
            }
        };
        result.map(|_| ())
    }
}

impl Fetch for Downloader {
    fn fetch<'a>(&'a self, request: FetchRequest<'a>) -> BoxFuture<'a, Result<(), FetchError>> {
        Box::pin(async move {
            let failed = |error: hs_m3u8_core::Error| match error {
                hs_m3u8_core::Error::Cancelled => FetchError::Cancelled,
                error => FetchError::Failed {
                    retryable: error.retryable(),
                    message: error.to_string(),
                },
            };
            let mirror_url =
                self.official_mirror
                    .as_ref()
                    .and_then(|(primary_index, mirror_base)| {
                        official_plugin_mirror_url(request.url, primary_index, mirror_base)
                    });
            match self
                .fetch_from(request.url, &request, mirror_url.is_some())
                .await
            {
                Ok(()) => Ok(()),
                Err(primary_err) => {
                    if !request.cancel.is_cancelled()
                        && should_fallback_to_mirror(&primary_err)
                        && let Some(mirror_url) = mirror_url
                    {
                        return self
                            .fetch_from(&mirror_url, &request, false)
                            .await
                            .map_err(failed);
                    }
                    Err(failed(primary_err))
                }
            }
        })
    }
}

/// 一次装或换版本要做的。
enum Job {
    /// 从 `from` 装（已装的为更新或重装）：清单的权限须在已授权限与 `accept` 的并集里；`again` 为重装：随带的运行时也
    /// 重新解出来
    Install {
        from: InstallFrom,
        accept: Accept,
        again: bool,
    },
    /// 换回留着的上一版
    Rollback,
}

/// 一次安装（或更新、重装）的参数。
struct InstallSpec {
    from: InstallFrom,
    accept: Accept,
    again: bool,
}

/// 装好了、要写进存储的。
struct Installed {
    plugin: LoadedPlugin,
    slot: Slot,
    source: PluginSource,
    commit: Option<String>,
    accept: Accept,
}

impl Shared {
    /// 列出全部装上的、等着装的及本次运行里未记入存储的插件信息。
    pub(super) fn plugins_list(&self) -> Vec<PluginInfo> {
        let mut accounts_map = {
            let mut store = lock(&self.store);
            store
                .transaction()
                .ok()
                .and_then(|tx| store::all_plugin_accounts(&tx).ok())
                .unwrap_or_default()
        };
        let plugins_root = self.plugins.home.root();
        let registry = lock(&self.plugins.registry);
        registry
            .entries
            .iter()
            .map(|(id, entry)| {
                info(
                    id,
                    entry,
                    accounts_map.remove(id).unwrap_or_default(),
                    plugins_root,
                )
            })
            .collect()
    }

    /// 插件 `id` 的记录或状态变了：发 [`Event::Plugin`] 并失效影视目录元数据缓存。
    pub(super) fn plugin_changed(&self, id: &str) {
        self.plugins.bump();
        self.invalidate_video_catalog_cache();
        self.events.send(Event::Plugin { id: id.to_owned() });
    }

    /// 仓库列表发生了增删：发 [`Event::PluginReposChanged`]。
    fn plugin_repos_changed(&self) {
        self.plugins.bump();
        self.invalidate_video_catalog_cache();
        self.events.send(Event::PluginReposChanged);
    }

    /// 单个仓库 `repository`（须已配置）的索引，见 [`Self::plugin_repo_index_with_origin`]。
    pub(super) async fn plugin_repo_index(
        self: &Arc<Self>,
        repository: Option<&str>,
        policy: IndexPolicy,
    ) -> Result<(PluginRepo, Arc<IndexView>), Error> {
        let (repo, view, _) = self
            .plugin_repo_index_with_origin(repository, policy)
            .await?;
        Ok((repo, view))
    }

    /// 单个仓库 `repository`（须已配置）的索引，同时返回本次是否直接命中内存缓存（`from_cache`）：
    /// - [`IndexPolicy::Cached`]：[`INDEX_FRESH`] 内成功缓存照用；[`INDEX_FAIL_BACKOFF`] 内负缓存直接返回失败；
    /// - [`IndexPolicy::PreferCached`]：[`INDEX_FRESH`] 内成功缓存照用，忽略并清除短时负缓存；
    /// - [`IndexPolicy::Refresh`]：清除负缓存、跳过成功缓存；
    /// - 同一仓库并发请求合并为一次单飞在途拉取并共享当次成功或失败结果，不串行重打。
    ///
    /// 取不到时报 [`Error::PluginIndex`]，不拿过期数据充数。
    async fn plugin_repo_index_with_origin(
        self: &Arc<Self>,
        repository: Option<&str>,
        policy: IndexPolicy,
    ) -> Result<(PluginRepo, Arc<IndexView>, bool), Error> {
        for _ in 0..3 {
            let mut started_flight = None;
            let (repo, mut rx) = {
                let registry = lock(&self.plugins.registry);
                let repo = match repository {
                    None => registry.repos[0].clone(),
                    Some(raw) => registry
                        .find_repo(raw)
                        .cloned()
                        .ok_or_else(|| crate::RepositoryError::Missing(raw.to_owned()))?,
                };
                let key = repo_key(&repo.repository);
                if matches!(policy, IndexPolicy::Cached | IndexPolicy::PreferCached)
                    && let Some((at, view)) = registry.indexes.get(&key)
                    && at.elapsed() < INDEX_FRESH
                {
                    return Ok((repo, view.clone(), true));
                }
                if self.closed.load(Ordering::Relaxed) {
                    return Err(Error::Closed);
                }
                let mut state = lock(&self.plugins.index_state);
                match policy {
                    IndexPolicy::Refresh | IndexPolicy::PreferCached => {
                        state.failures.remove(&key);
                    }
                    IndexPolicy::Cached => {
                        if let Some(reason) =
                            state.active_failure(&key, Instant::now(), INDEX_FAIL_BACKOFF)
                        {
                            return Err(Error::PluginIndex(reason));
                        }
                    }
                }
                let rx = if let Some(existing) = state.inflight.get(&key) {
                    existing.done.clone()
                } else {
                    let seq = state.next_seq;
                    state.next_seq = state.next_seq.wrapping_add(1);
                    let epoch = state.epoch;
                    let cancel = CancellationToken::new();
                    let (tx, rx) = watch::channel(None);
                    state.inflight.insert(
                        key.clone(),
                        InFlight {
                            seq,
                            cancel: cancel.clone(),
                            done: rx.clone(),
                        },
                    );
                    started_flight = Some((repo.repository.clone(), key, epoch, seq, cancel, tx));
                    rx
                };
                (repo, rx)
            };
            if let Some((repo_name, key, epoch, seq, cancel, tx)) = started_flight {
                let shared = self.clone();
                self.runtime.spawn(async move {
                    shared
                        .run_index_flight(repo_name, key, epoch, seq, cancel, tx)
                        .await;
                });
            }
            let outcome = loop {
                if let Some(outcome) = rx.borrow_and_update().clone() {
                    break outcome;
                }
                if rx.changed().await.is_err() {
                    break if self.closed.load(Ordering::Relaxed) {
                        FlightOutcome::Closed
                    } else {
                        FlightOutcome::PluginIndex("索引拉取已中断".to_owned())
                    };
                }
            };
            match outcome {
                FlightOutcome::Ready(view) => return Ok((repo, view, false)),
                FlightOutcome::PluginIndex(reason) => return Err(Error::PluginIndex(reason)),
                FlightOutcome::InvalidInput(reason) => return Err(Error::InvalidInput(reason)),
                FlightOutcome::Corrupt(reason) => return Err(Error::Corrupt(reason)),
                FlightOutcome::Closed => return Err(Error::Closed),
                FlightOutcome::Superseded => continue,
            }
        }
        Err(Error::PluginIndex(
            "代理或仓库配置持续变更，索引拉取已中止".to_owned(),
        ))
    }

    /// 执行一次仓库索引单飞拉取，在同一次 `(registry, index_state)` 临界区内校验槽位归属、关闭态与世代后回写成功缓存或短时负缓存并广播结果。
    async fn run_index_flight(
        self: Arc<Self>,
        repo_name: String,
        key: String,
        epoch: u64,
        seq: u64,
        cancel: CancellationToken,
        tx: watch::Sender<Option<FlightOutcome>>,
    ) {
        let _guard = FlightGuard {
            shared: self.clone(),
            key: key.clone(),
            seq,
        };
        let fetched = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = self.fetch_and_parse_index(&repo_name) => Some(result),
        };
        let Some(result) = fetched else {
            let outcome = if self.closed.load(Ordering::Relaxed) {
                FlightOutcome::Closed
            } else {
                FlightOutcome::Superseded
            };
            let _ = tx.send(Some(outcome));
            return;
        };
        let (outcome, changed) = {
            let mut registry = lock(&self.plugins.registry);
            let mut state = lock(&self.plugins.index_state);
            let owns_slot = state
                .inflight
                .get(&key)
                .is_some_and(|flight| flight.seq == seq);
            if owns_slot {
                state.inflight.remove(&key);
            }
            let still_current = owns_slot
                && !self.closed.load(Ordering::Relaxed)
                && state.epoch == epoch
                && registry.find_repo(&repo_name).is_some();
            if !still_current {
                let outcome = if self.closed.load(Ordering::Relaxed) {
                    FlightOutcome::Closed
                } else {
                    FlightOutcome::Superseded
                };
                (outcome, Vec::new())
            } else {
                match result {
                    Ok(view) => {
                        registry
                            .indexes
                            .insert(key.clone(), (Instant::now(), view.clone()));
                        state.failures.remove(&key);
                        let changed = registry.refresh_updates(self.plugins.host_compat());
                        (FlightOutcome::Ready(view), changed)
                    }
                    Err(Error::Closed) => (FlightOutcome::Closed, Vec::new()),
                    Err(Error::PluginIndex(reason)) => {
                        state.failures.insert(key, (Instant::now(), reason.clone()));
                        (FlightOutcome::PluginIndex(reason), Vec::new())
                    }
                    Err(Error::InvalidInput(reason)) => {
                        (FlightOutcome::InvalidInput(reason), Vec::new())
                    }
                    Err(Error::Corrupt(reason)) => (FlightOutcome::Corrupt(reason), Vec::new()),
                    Err(error) => (FlightOutcome::PluginIndex(error.to_string()), Vec::new()),
                }
            }
        };
        for id in changed {
            self.plugin_changed(&id);
        }
        let _ = tx.send(Some(outcome));
    }

    /// 联网拉取并解析校验仓库 `repository` 的索引（优先 `index-v2.json`，仅在 HTTP 404 时回退 `index.json`，不写入缓存；
    /// 默认官方仓库在主源超时、重置或 5xx 时自动回退官方边缘缓存镜像）。
    async fn fetch_and_parse_index(
        self: &Arc<Self>,
        repository: &str,
    ) -> Result<Arc<IndexView>, Error> {
        let (primary_url, fallback_url) = self.plugins.index_urls_of(repository)?;
        let proxy = self.settings()?.proxy;
        let timeouts = self.plugins.index_timeouts;
        let mirror_urls = if repository.eq_ignore_ascii_case(DEFAULT_REPOSITORY)
            && self
                .plugins
                .repository
                .eq_ignore_ascii_case(DEFAULT_REPOSITORY)
            && let Some(mirror_base) = &self.plugins.official_mirror
            && let Some(mirror_v2) =
                official_plugin_mirror_url(&primary_url, &self.plugins.index_url, mirror_base)
        {
            let mirror_v1 = fallback_url
                .as_ref()
                .and_then(|u| official_plugin_mirror_url(u, &self.plugins.index_url, mirror_base));
            Some((mirror_v2, mirror_v1))
        } else {
            None
        };
        let fetch_pair = |v2: Url, v1: Option<Url>, retry: RetryPolicy| {
            let engine = self.engine.clone();
            let proxy = proxy.clone();
            async move {
                let mut source = Source::new(v2);
                source.http.proxy = proxy.clone();
                source.http.retry = retry;
                source.http.timeouts = timeouts;
                match engine.fetch(&source, INDEX_LIMIT).await {
                    Ok(fetched) => Ok(fetched),
                    Err(hs_m3u8_core::Error::Http {
                        kind: HttpErrorKind::Status(404),
                        ..
                    }) if v1.is_some() => {
                        let mut fallback = Source::new(v1.expect("已判 Some"));
                        fallback.http.proxy = proxy;
                        fallback.http.retry = retry;
                        fallback.http.timeouts = timeouts;
                        engine.fetch(&fallback, INDEX_LIMIT).await
                    }
                    Err(error) => Err(error),
                }
            }
        };
        let primary_retry = if mirror_urls.is_some() {
            RetryPolicy {
                attempts: std::num::NonZeroU32::MIN,
                ..INDEX_RETRY
            }
        } else {
            INDEX_RETRY
        };
        let fetched = match fetch_pair(primary_url, fallback_url, primary_retry).await {
            Ok(fetched) => fetched,
            Err(primary_err) => {
                if let Some((mirror_v2, mirror_v1)) = mirror_urls
                    && should_fallback_to_mirror(&primary_err)
                {
                    fetch_pair(mirror_v2, mirror_v1, INDEX_RETRY)
                        .await
                        .map_err(|error| Error::PluginIndex(error.to_string()))?
                } else {
                    return Err(Error::PluginIndex(primary_err.to_string()));
                }
            }
        };
        let expected = repository.to_owned();
        let host = self.plugins.host_compat().clone();
        let view = match tokio::task::spawn_blocking(move || {
            IndexView::build(&fetched.body, &expected, &host)
        })
        .await
        {
            Ok(result) => result?,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => return Err(Error::Closed),
        };
        Ok(Arc::new(view))
    }

    /// 并发拉取所有已配置仓库的索引（各自独立缓存与单飞，单个失败不影响其余仓库），返回结果保持仓库顺序。
    pub(super) async fn plugin_indexes(
        self: &Arc<Self>,
        policy: IndexPolicy,
    ) -> Vec<(PluginRepo, Result<Arc<IndexView>, String>)> {
        let repos: Vec<PluginRepo> = lock(&self.plugins.registry).repos.clone();
        let mut handles = Vec::with_capacity(repos.len());
        for repo in repos {
            let shared = self.clone();
            handles.push(tokio::spawn(async move {
                let res = shared
                    .plugin_repo_index(Some(&repo.repository), policy)
                    .await
                    .map(|(_, view)| view)
                    .map_err(|error| error.to_string());
                (repo, res)
            }));
        }
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            match handle.await {
                Ok(item) => out.push(item),
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => break,
            }
        }
        out
    }

    /// 查已装插件的认领（见 [`Claim`]）：只在命中标了 `ask` 的条目时问一次那个插件的进程（不联网）。
    pub(super) async fn claim(&self, url: &Url, cancel: &CancellationToken) -> Claim {
        let index = self.plugins.claims();
        let asked: Mutex<Option<(String, Arc<Runner>)>> = Mutex::new(None);
        let lookup = index
            .lookup(url, |plugin, target| {
                let runner = self.plugins.runner(plugin);
                *lock(&asked) = runner.clone().map(|runner| (plugin.to_owned(), runner));
                let target = target.clone();
                async move {
                    let Some(runner) = runner else {
                        return Err(solen_plugin::PluginError::Replacing);
                    };
                    self.plugins.ensure_runtimes().await?;
                    runner.claim(&target, cancel).await
                }
            })
            .await;
        match lookup {
            Ok(ClaimDecision::Drm { .. }) => Claim::Drm,
            Ok(ClaimDecision::Plugin(id)) => Claim::Plugin(id),
            Ok(ClaimDecision::Nobody) => Claim::Nobody,
            Err(solen_plugin::LookupError::Invariant(violation)) => {
                Claim::Invariant(violation.to_string())
            }
            Err(solen_plugin::LookupError::Ask(solen_plugin::PluginError::Broken(reason))) => {
                let asked = lock(&asked).take();
                match asked {
                    Some((plugin, runner)) => {
                        self.plugin_broken(&plugin, &runner, reason.clone());
                        Claim::Unusable { plugin, reason }
                    }
                    None => Claim::Unknown(reason),
                }
            }
            Err(solen_plugin::LookupError::Ask(error)) => Claim::Unknown(error.to_string()),
        }
    }

    /// 已装的都不认的网址照已配置的各仓库索引（默认仓库优先，其次按添加先后）找该装哪个（见 [`Suggest`]）：
    /// 各仓库索引里的插件（装着、读得出的除外）按顺序找第一个认的；单个仓库取不到不影响其余仓库。
    /// 仅作为辅助推荐，受 [`SUGGEST_TIMEOUT`] 上限约束并响应 `cancel`，超时或取消后不中断底层单飞拉取。
    pub(super) async fn suggest(
        self: &Arc<Self>,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Suggest {
        if cancel.is_cancelled() {
            return Suggest::Unknown("已取消查询插件仓库".to_owned());
        }
        let (repos, skip): (Vec<PluginRepo>, BTreeSet<String>) = {
            let registry = lock(&self.plugins.registry);
            let skip = registry
                .entries
                .iter()
                .filter(|(_, entry)| entry.plugin.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            (registry.repos.clone(), skip)
        };
        if repos.is_empty() {
            return Suggest::Unknown("没有可用的插件仓库".to_owned());
        }
        let mut set = tokio::task::JoinSet::new();
        for (idx, repo) in repos.iter().enumerate() {
            let shared = self.clone();
            let repo_name = repo.repository.clone();
            set.spawn(async move {
                let res = shared
                    .plugin_repo_index(Some(&repo_name), IndexPolicy::Cached)
                    .await
                    .map(|(_, view)| view)
                    .map_err(|error| error.to_string());
                (idx, res)
            });
        }
        let mut results: Vec<Option<Result<Arc<IndexView>, String>>> = vec![None; repos.len()];
        let mut checked_prefix = 0usize;
        let mut any_ok = false;
        let mut first_err: Option<String> = None;
        let mut remaining = repos.len();
        let deadline = tokio::time::sleep(SUGGEST_TIMEOUT);
        tokio::pin!(deadline);
        while remaining > 0 {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Suggest::Unknown("已取消查询插件仓库".to_owned());
                }
                joined = set.join_next() => {
                    let Some(joined) = joined else {
                        break;
                    };
                    remaining -= 1;
                    match joined {
                        Ok((idx, res)) => results[idx] = Some(res),
                        Err(error) if error.is_panic() => {
                            std::panic::resume_unwind(error.into_panic());
                        }
                        Err(_) => {}
                    }
                    while checked_prefix < results.len() {
                        let Some(res) = results[checked_prefix].take() else {
                            break;
                        };
                        match res {
                            Ok(view) => {
                                any_ok = true;
                                if let Some(found) = suggestion(&view, url, &skip) {
                                    return match found {
                                        Found::Drm => Suggest::Drm,
                                        Found::Plugin(id) => Suggest::Plugin(self.listing_offer(
                                            &repos[checked_prefix].repository,
                                            &view,
                                            &id,
                                        )),
                                    };
                                }
                            }
                            Err(reason) => {
                                if first_err.is_none() {
                                    first_err = Some(reason);
                                }
                            }
                        }
                        checked_prefix += 1;
                    }
                }
                () = &mut deadline => break,
            }
        }
        for (idx, slot) in results.into_iter().enumerate().skip(checked_prefix) {
            match slot {
                Some(Ok(view)) => {
                    any_ok = true;
                    if let Some(found) = suggestion(&view, url, &skip) {
                        return match found {
                            Found::Drm => Suggest::Drm,
                            Found::Plugin(id) => Suggest::Plugin(self.listing_offer(
                                &repos[idx].repository,
                                &view,
                                &id,
                            )),
                        };
                    }
                }
                Some(Err(reason)) => {
                    if first_err.is_none() {
                        first_err = Some(reason);
                    }
                }
                None => {
                    if first_err.is_none() {
                        first_err = Some("查询插件仓库超时".to_owned());
                    }
                }
            }
        }
        if any_ok {
            Suggest::Nobody
        } else {
            Suggest::Unknown(first_err.unwrap_or_else(|| "没有可用的插件仓库".to_owned()))
        }
    }

    /// 索引里的插件 `id` 停下等装时的可选项，状态照它此刻的。
    fn listing_offer(&self, repository: &str, view: &IndexView, id: &str) -> PluginOffer {
        let listing = view.index.get(id).expect("找到的插件在索引里");
        let release = listing.default_release(self.plugins.host_compat()).ok();
        let wheels = release
            .and_then(|release| solen_plugin::TARGET.and_then(|target| release.wheels.get(target)))
            .map_or(0, |wheels| wheels.size);
        let state = match self.plugins.state(id) {
            Some(PluginState::Failed(reason)) => OfferState::Failed(reason),
            Some(PluginState::Broken(reason)) => OfferState::Broken(reason),
            _ => OfferState::Missing,
        };
        let (name, name_i18n) = release.map_or_else(
            || (listing.name.clone(), listing.name_i18n.clone()),
            |rel| {
                let (name, i18n) = rel.display_name(listing);
                (name.to_owned(), i18n.clone())
            },
        );
        let permissions = release.map_or_else(
            || listing.permissions.clone(),
            |rel| rel.permissions.clone(),
        );
        let follow = release.map_or_else(|| listing.follow.clone(), |rel| rel.follow.clone());
        PluginOffer {
            id: id.to_owned(),
            name,
            name_i18n,
            version: release.map(|release| release.version.clone()),
            repository: Some(repository.to_owned()),
            isolation: self.plugins.isolation_for(&permissions),
            permissions,
            follow,
            size: release.map(|release| release.size.saturating_add(wheels)),
            state,
        }
    }

    /// 装着而起不来的插件 `id` 停下等重装时的可选项：`reason` 为起不来的原因。
    pub(super) fn broken_offer(&self, id: &str, reason: String) -> PluginOffer {
        let registry = lock(&self.plugins.registry);
        let entry = registry.entries.get(id);
        let manifest = entry
            .and_then(|entry| entry.plugin.as_ref())
            .map(|plugin| &plugin.manifest);
        let permissions = manifest
            .map(|manifest| manifest.permissions.clone())
            .or_else(|| {
                entry
                    .and_then(|entry| entry.row.as_ref())
                    .map(|row| row.permissions.clone())
            })
            .unwrap_or_default();
        PluginOffer {
            id: id.to_owned(),
            name: entry.map_or_else(|| id.to_owned(), |entry| entry.name.clone()),
            name_i18n: entry.map(|e| e.name_i18n.clone()).unwrap_or_default(),
            version: entry
                .and_then(|entry| entry.installed())
                .map(|slot| slot.version.clone()),
            repository: entry.and_then(|entry| match &entry.row.as_ref()?.source {
                PluginSource::Repo { repository, .. } => Some(repository.clone()),
                PluginSource::GitHub { .. } | PluginSource::Local { .. } => None,
            }),
            isolation: self.plugins.isolation_for(&permissions),
            permissions,
            follow: manifest.and_then(|manifest| manifest.follow.clone()),
            size: None,
            state: OfferState::Broken(reason),
        }
    }

    /// 任务里点「安装并继续」或等待后台安装而最终没装成时，更新原有 `offer` 的失败状态。
    pub(super) fn refresh_failed_offer(&self, mut offer: PluginOffer) -> PluginOffer {
        offer.state = match self.plugins.state(&offer.id) {
            Some(PluginState::Broken(reason)) => OfferState::Broken(reason),
            Some(PluginState::Failed(reason) | PluginState::UpdateFailed(reason)) => {
                OfferState::Failed(reason)
            }
            _ => OfferState::Failed(self.plugins.unavailable_reason(&offer.id)),
        };
        offer
    }

    /// 插件 `id` 的进程起不来（`runner` 还是在用的那个时）：记为坏了，不再拿它解析。
    pub(super) fn plugin_broken(&self, id: &str, runner: &Arc<Runner>, reason: String) {
        {
            let mut registry = lock(&self.plugins.registry);
            let Some(entry) = registry.entries.get_mut(id) else {
                return;
            };
            let current = entry
                .runner
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, runner));
            if !current || entry.job.is_some() {
                return;
            }
            entry.state = PluginState::Broken(reason);
        }
        self.plugin_changed(id);
    }

    /// 任务里对尚未安装或上次没装成的仓库插件点「安装并继续」：确认 `permissions`，已在装或已装好的不再重开。
    pub(super) fn start_repo_install(
        self: &Arc<Self>,
        repository: Option<String>,
        id: &str,
        permissions: Vec<Permission>,
    ) -> Result<(), Error> {
        {
            let registry = lock(&self.plugins.registry);
            if registry.entries.get(id).is_some_and(|entry| {
                entry.installed().is_some() && !matches!(entry.state, PluginState::Broken(_))
            }) {
                return Ok(());
            }
        }
        let job = Job::Install {
            from: InstallFrom::Repo {
                repository,
                id: id.to_owned(),
                channel: None,
            },
            accept: Accept {
                permissions,
                sites: BTreeMap::new(),
            },
            again: false,
        };
        match self.start_job(id, job) {
            Ok(()) | Err(Error::PluginBusy(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// 插件 `id` 起不来时任务里的「重装并继续」：从它装的地方重装（随带的运行时也重新解出），确认过 `accept`。在装
    /// 着的不再开始一次。
    pub(super) fn repair_plugin(self: &Arc<Self>, id: &str, accept: Accept) -> Result<(), Error> {
        let from = {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .get(id)
                .and_then(|entry| entry.row.as_ref())
                .map(|row| from_source(id, &row.source))
        };
        let job = Job::Install {
            from: from.unwrap_or_else(|| InstallFrom::Repo {
                repository: None,
                id: id.to_owned(),
                channel: None,
            }),
            accept,
            again: true,
        };
        match self.start_job(id, job) {
            Ok(()) | Err(Error::PluginBusy(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// 已定下的网页视频任务因插件未装或已损坏而点「安装 / 重新安装〈插件名〉并重试」：装好或重装好后返回，供任务紧接着
    /// 解析下载。0.5.x 迁移待装的（表里已有 `Pending` 记录）按迁移信任权限安装；已安装的按原来源与已授权限重装；已卸载的
    /// 从默认仓库安装（若需额外权限则报错要求先确认安装）。
    pub(super) async fn install_for_web_task(
        self: &Arc<Self>,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let (has_installed, source, disabled) = {
            let registry = lock(&self.plugins.registry);
            let entry = registry.entries.get(id);
            let row = entry.and_then(|e| e.row.as_ref());
            (
                entry.and_then(Entry::installed).is_some(),
                row.map(|r| r.source.clone()),
                row.is_some_and(|r| !r.enabled),
            )
        };
        if disabled {
            return Err(self.plugins.unavailable_reason(id));
        }
        let from = source
            .map(|src| from_source(id, &src))
            .unwrap_or_else(|| InstallFrom::Repo {
                repository: None,
                id: id.to_owned(),
                channel: None,
            });
        let job = Job::Install {
            from,
            accept: Accept::default(),
            again: has_installed,
        };
        match self.start_job(id, job) {
            Ok(()) | Err(Error::PluginBusy(_)) => {}
            Err(error) => return Err(error.to_string()),
        }
        let mut changes = self.plugins.changes();
        loop {
            let busy = self.plugins.state(id).is_some_and(|state| state.busy());
            if !busy {
                break;
            }
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                () = cancel.cancelled() => return Err(String::new()),
            }
        }
        if self.plugins.runner(id).is_some() {
            Ok(())
        } else {
            Err(self.plugins.unavailable_reason(id))
        }
    }

    /// 开始插件 `id` 的一次装或换版本（后台跑，进度与结果见它的状态）。已在装或换版本时报 [`Error::PluginBusy`]，换回
    /// 时没有上一版报 [`Error::InvalidInput`]。
    fn start_job(self: &Arc<Self>, id: &str, job: Job) -> Result<(), Error> {
        if !self.plugins.home.available() {
            return Err(Error::PluginUnavailable);
        }
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        let job_id = self.plugins.job_ids.fetch_add(1, Ordering::Relaxed);
        let wait_removed = {
            let mut registry = lock(&self.plugins.registry);
            if let Job::Rollback = job {
                let entry = registry
                    .entries
                    .get(id)
                    .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
                if entry.row.as_ref().is_none_or(|row| row.previous.is_none()) {
                    return Err(Error::InvalidInput(format!("插件 {id} 没有可换回的上一版")));
                }
            }
            let wait_removed = match registry.removing.get(id) {
                Some(rx) if *rx.borrow() => {
                    registry.removing.remove(id);
                    None
                }
                Some(rx) => Some(rx.clone()),
                None => None,
            };
            let entry = registry
                .entries
                .entry(id.to_owned())
                .or_insert_with(|| Entry {
                    row: None,
                    name: id.to_owned(),
                    name_i18n: Default::default(),
                    plugin: None,
                    incompatible: false,
                    runner: None,
                    state: PluginState::Pending,
                    job: None,
                    update: None,
                });
            if entry.job.is_some() {
                return Err(Error::PluginBusy(id.to_owned()));
            }
            let before = entry.state.clone();
            let start = InstallProgress::at(InstallStage::Preparing);
            entry.state = if entry.installed().is_some() {
                PluginState::Updating(start)
            } else {
                PluginState::Installing(start)
            };
            entry.job = Some(ActiveJob {
                id: job_id,
                cancel: cancel.clone(),
                before,
                done: done_rx,
            });
            wait_removed
        };
        self.plugin_changed(id);
        let (shared, id) = (self.clone(), id.to_owned());
        let _entered = self.runtime.enter();
        self.tracker.spawn(async move {
            let _not_sweeping = shared.plugins.sweeping.read().await;
            tokio::select! {
                () = wait_done(wait_removed) => {}
                () = cancel.cancelled() => {}
            }
            let done = if cancel.is_cancelled() {
                Err(InstallError::Cancelled.into())
            } else {
                match job {
                    Job::Install {
                        from,
                        accept,
                        again,
                    } => {
                        let spec = InstallSpec {
                            from,
                            accept,
                            again,
                        };
                        shared.install(&id, job_id, spec, &cancel).await
                    }
                    Job::Rollback => shared.roll_back(&id, job_id, &cancel).await,
                }
            };
            shared.finish_job(&id, job_id, done, &cancel);
            let _ = done_tx.send(true);
        });
        Ok(())
    }

    /// 报一步的进度：状态换成这一步，同一步之内至多每 [`PROGRESS_INTERVAL`] 报一次。
    fn job_progress(
        &self,
        id: &str,
        job_id: u64,
        progress: InstallProgress,
        last: &Mutex<Option<(InstallStage, Instant)>>,
    ) {
        {
            let mut last = lock(last);
            if let Some((stage, at)) = *last
                && stage == progress.stage
                && at.elapsed() < PROGRESS_INTERVAL
            {
                return;
            }
            *last = Some((progress.stage, Instant::now()));
        }
        {
            let mut registry = lock(&self.plugins.registry);
            let Some(entry) = registry.entries.get_mut(id) else {
                return;
            };
            if !entry.job.as_ref().is_some_and(|job| job.id == job_id) {
                return;
            }
            entry.state = match entry.state {
                PluginState::Updating(_) => PluginState::Updating(progress),
                _ => PluginState::Installing(progress),
            };
        }
        self.plugin_changed(id);
    }

    /// 装（或更新、重装）插件 `id`：取包、核对编号与版本与确认过的权限、装依赖库、自检，再写进存储（见
    /// [`Shared::commit_install`]）。
    async fn install(
        self: &Arc<Self>,
        id: &str,
        job_id: u64,
        spec: InstallSpec,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let InstallSpec {
            from,
            accept,
            again,
        } = spec;
        let last = Mutex::new(None);
        let progress = |progress: InstallProgress| self.job_progress(id, job_id, progress, &last);
        let proxy = self.settings()?.proxy;
        let fetch = Downloader {
            engine: self.engine.clone(),
            proxy: proxy.clone(),
            official_mirror: None,
            timeouts: self.plugins.package_timeouts,
        };
        let (staged, source, commit) = match &from {
            InstallFrom::Repo {
                repository,
                id: _,
                channel,
            } => {
                let (mut repo, mut view, from_cache) = tokio::select! {
                    result = self.plugin_repo_index_with_origin(repository.as_deref(), IndexPolicy::PreferCached) => result?,
                    () = cancel.cancelled() => return Err(InstallError::Cancelled.into()),
                };
                let (mut staged, mut resolved_channel, mut commit) = self
                    .stage_repo_release(
                        StageRepoRequest {
                            id,
                            job_id,
                            repo: &repo,
                            view: &view,
                            channel: channel.as_deref(),
                            proxy: &proxy,
                        },
                        &progress,
                        cancel,
                    )
                    .await?;
                let verify_current = |view: &IndexView,
                                      ch: &str,
                                      staged: &solen_plugin::Staged|
                 -> Result<(), Error> {
                    let listing = view
                        .index
                        .get(id)
                        .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
                    let release = select_channel_release(listing, ch, self.plugins.host_compat())?;
                    let skip_v1_non_default_claims =
                        view.index.version == 1 && ch != listing.default_channel;
                    verify_release_matches_staged(
                        listing,
                        release,
                        staged,
                        skip_v1_non_default_claims,
                    )
                };
                if let Err(err) = verify_current(&view, &resolved_channel, &staged) {
                    if from_cache && matches!(err, Error::Install(InstallError::Package(_))) {
                        let old_coords = view.index.get(id).and_then(|listing| {
                            select_channel_release(
                                listing,
                                &resolved_channel,
                                self.plugins.host_compat(),
                            )
                            .ok()
                            .map(|rel| (rel.url.clone(), rel.size, rel.sha256.clone()))
                        });
                        let (refreshed_repo, refreshed_view, _) = tokio::select! {
                            result = self.plugin_repo_index_with_origin(repository.as_deref(), IndexPolicy::Refresh) => result?,
                            () = cancel.cancelled() => return Err(InstallError::Cancelled.into()),
                        };
                        repo = refreshed_repo;
                        view = refreshed_view;
                        let refreshed_listing = view
                            .index
                            .get(id)
                            .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
                        resolved_channel = channel
                            .clone()
                            .or_else(|| self.repo_channel(id, &repo.repository))
                            .unwrap_or_else(|| refreshed_listing.default_channel.clone());
                        let refreshed_release = select_channel_release(
                            refreshed_listing,
                            &resolved_channel,
                            self.plugins.host_compat(),
                        )?;
                        let same_package = old_coords.is_some_and(|(url, size, sha)| {
                            url == refreshed_release.url
                                && size == refreshed_release.size
                                && sha == refreshed_release.sha256
                        });
                        if same_package {
                            commit = refreshed_release.commit.clone();
                            let mut registry = lock(&self.plugins.registry);
                            if let Some(entry) = registry.entries.get_mut(id)
                                && entry.job.as_ref().is_some_and(|job| job.id == job_id)
                                && entry.row.is_none()
                            {
                                let (display_name, display_i18n) =
                                    refreshed_release.display_name(refreshed_listing);
                                entry.name = display_name.to_owned();
                                entry.name_i18n = display_i18n.clone();
                            }
                        } else {
                            let (new_staged, new_channel, new_commit) = self
                                .stage_repo_release(
                                    StageRepoRequest {
                                        id,
                                        job_id,
                                        repo: &repo,
                                        view: &view,
                                        channel: channel.as_deref(),
                                        proxy: &proxy,
                                    },
                                    &progress,
                                    cancel,
                                )
                                .await?;
                            staged = new_staged;
                            resolved_channel = new_channel;
                            commit = new_commit;
                        }
                        verify_current(&view, &resolved_channel, &staged)?;
                    } else {
                        return Err(err);
                    }
                }
                let source = PluginSource::Repo {
                    repository: repo.repository,
                    channel: resolved_channel,
                };
                (staged, source, Some(commit))
            }
            InstallFrom::GitHub {
                repository,
                tag,
                path,
            } => {
                let commit = tokio::select! {
                    result = self.github_commit(repository, tag) => result?,
                    () = cancel.cancelled() => return Err(InstallError::Cancelled.into()),
                };
                let url = self
                    .plugins
                    .github
                    .archive
                    .join(&format!("{repository}/zip/{commit}"))
                    .map_err(|error| Error::InvalidInput(format!("{repository}：{error}")))?;
                let package = Package::Archive { url: &url, path };
                let staged = self
                    .plugins
                    .home
                    .stage(package, &fetch, &progress, cancel)
                    .await?;
                let source = PluginSource::GitHub {
                    repository: repository.clone(),
                    tag: tag.clone(),
                    path: path.clone(),
                };
                (staged, source, Some(commit))
            }
            InstallFrom::Local(dir) => {
                let staged = self
                    .plugins
                    .home
                    .stage(Package::Dir(dir), &fetch, &progress, cancel)
                    .await?;
                (staged, PluginSource::Local { dir: dir.clone() }, None)
            }
        };
        let manifest = &staged.plugin.manifest;
        if manifest.id != id {
            return Err(
                InstallError::Package(format!("包里的插件是 {}，不是 {id}", manifest.id)).into(),
            );
        }
        let granted: BTreeSet<Permission> = {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .get(id)
                .and_then(|entry| entry.row.as_ref())
                .filter(|row| same_install_source(&row.source, &source))
                .map(|row| row.permissions.iter().copied().collect())
                .unwrap_or_default()
        };
        let missing: Vec<Permission> = manifest
            .permissions
            .iter()
            .filter(|permission| {
                !granted.contains(permission) && !accept.permissions.contains(permission)
            })
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(Error::Permissions {
                id: id.to_owned(),
                missing,
            });
        }
        let mut plugin = staged.plugin.clone();
        let version = plugin.manifest.version.clone();
        let dir = self
            .plugins
            .home
            .complete(staged, again, &fetch, &progress, cancel)
            .await?;
        let slot_path = self.plugins.home.slot_dir(id, &dir);
        plugin.dir = slot_path.join("package");
        let committed = if cancel.is_cancelled() {
            Err(InstallError::Cancelled.into())
        } else {
            self.commit_install(
                id,
                job_id,
                Installed {
                    plugin,
                    slot: Slot { version, dir },
                    source,
                    commit,
                    accept,
                },
            )
            .await
        };
        if committed.is_err()
            && let Err(error) = tokio::task::spawn_blocking(move || {
                let _left = std::fs::remove_dir_all(&slot_path);
            })
            .await
            && error.is_panic()
        {
            std::panic::resume_unwind(error.into_panic());
        }
        committed
    }

    /// 按指定索引快照下载并解包仓库插件版本，返回 `(staged, channel, commit)`。
    async fn stage_repo_release(
        &self,
        req: StageRepoRequest<'_>,
        progress: &(dyn Fn(InstallProgress) + Send + Sync),
        cancel: &CancellationToken,
    ) -> Result<(solen_plugin::Staged, String, String), Error> {
        let listing = req
            .view
            .index
            .get(req.id)
            .ok_or_else(|| Error::PluginNotFound(req.id.to_owned()))?;
        let channel = req
            .channel
            .map(str::to_owned)
            .or_else(|| self.repo_channel(req.id, &req.repo.repository))
            .unwrap_or_else(|| listing.default_channel.clone());
        let release = select_channel_release(listing, &channel, self.plugins.host_compat())?;
        {
            let mut registry = lock(&self.plugins.registry);
            if let Some(entry) = registry.entries.get_mut(req.id)
                && entry.job.as_ref().is_some_and(|job| job.id == req.job_id)
                && entry.row.is_none()
            {
                let (display_name, display_i18n) = release.display_name(listing);
                entry.name = display_name.to_owned();
                entry.name_i18n = display_i18n.clone();
            }
        }
        let package = Package::Release {
            url: &release.url,
            size: release.size,
            sha256: &release.sha256,
        };
        let repo_mirror = (req.repo.repository.eq_ignore_ascii_case(DEFAULT_REPOSITORY)
            && self
                .plugins
                .repository
                .eq_ignore_ascii_case(DEFAULT_REPOSITORY))
        .then(|| {
            self.plugins
                .official_mirror
                .as_ref()
                .map(|m| (self.plugins.index_url.clone(), m.clone()))
        })
        .flatten();
        let repo_fetch = Downloader {
            engine: self.engine.clone(),
            proxy: req.proxy.clone(),
            official_mirror: repo_mirror,
            timeouts: self.plugins.package_timeouts,
        };
        let staged = self
            .plugins
            .home
            .stage(package, &repo_fetch, progress, cancel)
            .await?;
        Ok((staged, channel, release.commit.clone()))
    }

    /// 已装的插件 `id` 从同一仓库 `repository` 装时在用的渠道。
    fn repo_channel(&self, id: &str, repository: &str) -> Option<String> {
        let registry = lock(&self.plugins.registry);
        match &registry.entries.get(id)?.row.as_ref()?.source {
            PluginSource::Repo {
                repository: installed_repo,
                channel,
            } if installed_repo.eq_ignore_ascii_case(repository) => Some(channel.clone()),
            _ => None,
        }
    }

    /// GitHub 仓库 `repository` 的标签 `tag` 指向的提交（40 位十六进制）。
    async fn github_commit(&self, repository: &str, tag: &str) -> Result<String, Error> {
        check_repository(repository)?;
        check_tag(tag)?;
        let encoded_tag =
            percent_encoding::utf8_percent_encode(tag, percent_encoding::NON_ALPHANUMERIC);
        let url = self
            .plugins
            .github
            .api
            .join(&format!("repos/{repository}/commits/{encoded_tag}"))
            .map_err(|error| Error::InvalidInput(format!("{repository} {tag}：{error}")))?;
        let mut source = Source::new(url);
        source.http.proxy = self.settings()?.proxy;
        source.http.headers = vec![
            (
                "Accept".to_owned(),
                "application/vnd.github+json".to_owned(),
            ),
            ("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned()),
        ];
        let fetched = self
            .engine
            .fetch(&source, API_LIMIT)
            .await
            .map_err(|error| {
                Error::Install(InstallError::Download {
                    what: format!(" {repository} 的标签 {tag}"),
                    retryable: error.retryable(),
                    message: error.to_string(),
                })
            })?;
        #[derive(serde::Deserialize)]
        struct Commit {
            sha: String,
        }
        let commit: Commit = serde_json::from_slice(&fetched.body).map_err(|error| {
            Error::Install(InstallError::Package(format!(
                "GitHub 回的提交认不出：{error}"
            )))
        })?;
        let hex = commit.sha.len() == 40 && commit.sha.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !hex {
            return Err(
                InstallError::Package(format!("GitHub 回的提交 {:?} 认不出", commit.sha)).into(),
            );
        }
        Ok(commit.sha.to_ascii_lowercase())
    }

    /// 把装好的 `installed` 写进存储：在用的换成它，之前在用的成为上一版（重装同一版时上一版照旧），换成别的版本时
    /// 不再跳过什么；重合主机照确认的与默认的定下。都在一个事务里，不变量不成立时什么也不写。
    async fn commit_install(
        self: &Arc<Self>,
        id: &str,
        job_id: u64,
        installed: Installed,
    ) -> Result<(), Error> {
        let Installed {
            plugin,
            slot,
            source,
            commit,
            accept,
        } = installed;
        let (old_runner, other_changed) = {
            let mut store = lock(&self.store);
            let mut registry = lock(&self.plugins.registry);
            let entry = registry
                .entries
                .get(id)
                .ok_or_else(|| Error::Install(InstallError::Cancelled))?;
            if !entry
                .job
                .as_ref()
                .is_some_and(|job| job.id == job_id && !job.cancel.is_cancelled())
            {
                return Err(InstallError::Cancelled.into());
            }
            let mut row = entry.row.clone().unwrap_or_else(|| PluginRow {
                id: id.to_owned(),
                state: RowState::Installed,
                source: source.clone(),
                installed: None,
                previous: None,
                commit: None,
                skipped: None,
                enabled: true,
                auto_update: true,
                permissions: Vec::new(),
                settings: BTreeMap::new(),
                installed_at: now(),
            });
            match row.installed.take() {
                Some(old) if old.version == slot.version => {}
                Some(old) => {
                    row.previous = Some(old);
                    row.skipped = None;
                }
                None => {}
            }
            row.state = RowState::Installed;
            row.installed = Some(slot.clone());
            row.source = source;
            row.commit = commit;
            row.permissions.clone_from(&plugin.manifest.permissions);
            let chosen = normalize_sites(&accept.sites)?;
            let claims =
                registry.claims_of(Some((id, row.enabled.then_some(plugin.rules.as_slice()))));
            let (sites, index) = registry.plan_sites(&claims, &chosen, Some(id))?;
            let app_settings = self.write_in(&mut store, |tx| {
                store::put_plugin(tx, &row)?;
                store::set_site_plugins(tx, &sites)?;
                store::settings(tx)
            })?;
            let runner = if row.enabled {
                runner_for(
                    &self.plugins.home,
                    plugin.clone(),
                    &slot.dir,
                    &row.settings,
                    &app_settings.proxy,
                    super::effective_limits(&app_settings)
                        .download_limit
                        .map(std::num::NonZeroU64::get),
                )
            } else {
                None
            };
            let entry = registry.entries.get_mut(id).expect("上面取到过");
            entry.name = plugin.manifest.name.clone();
            entry.name_i18n = plugin.manifest.name_i18n.clone();
            entry.plugin = Some(plugin);
            entry.incompatible = false;
            let old_runner = std::mem::replace(&mut entry.runner, runner);
            entry.row = Some(row);
            registry.sites = sites;
            registry.claims = Arc::new(index);
            let changed = registry.refresh_updates(self.plugins.host_compat());
            (old_runner, changed)
        };
        self.retire_replaced_version_runner(id, old_runner).await;
        for other in other_changed {
            if other != id {
                self.plugin_changed(&other);
            }
        }
        Ok(())
    }

    /// 换回插件 `id` 留着的上一版：先起它自检，过了才换；换下的成为上一版、记为跳过的。
    async fn roll_back(
        self: &Arc<Self>,
        id: &str,
        job_id: u64,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let previous = {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .get(id)
                .and_then(|entry| entry.row.as_ref())
                .and_then(|row| row.previous.clone())
                .ok_or_else(|| Error::InvalidInput(format!("插件 {id} 没有可换回的上一版")))?
        };
        self.job_progress(
            id,
            job_id,
            InstallProgress::at(InstallStage::Checking),
            &Mutex::new(None),
        );
        // 在解运行时和启动插件前先核对上一版的兼容性、编号与版本号
        let plugin =
            self.plugins
                .home
                .load_for_host(id, &previous.dir)
                .map_err(|error| match error {
                    solen_plugin::LoadError::Incompatible(reason) => {
                        InstallError::Incompatible(reason)
                    }
                    solen_plugin::LoadError::Manifest(err) => InstallError::Broken(err.0),
                })?;
        if plugin.manifest.id != id {
            return Err(InstallError::Broken(format!(
                "上一版目录里的插件是 {}，不是 {id}",
                plugin.manifest.id
            ))
            .into());
        }
        if plugin.manifest.version != previous.version {
            return Err(InstallError::Broken(format!(
                "上一版目录里的版本是 {}，与记录 {} 不符",
                plugin.manifest.version, previous.version
            ))
            .into());
        }
        self.plugins.home.check(id, &previous.dir, cancel).await?;
        let (old_runner, other_changed) = {
            let mut store = lock(&self.store);
            let mut registry = lock(&self.plugins.registry);
            let entry = registry
                .entries
                .get(id)
                .ok_or_else(|| Error::Install(InstallError::Cancelled))?;
            if !entry
                .job
                .as_ref()
                .is_some_and(|job| job.id == job_id && !job.cancel.is_cancelled())
            {
                return Err(InstallError::Cancelled.into());
            }
            let mut row = entry
                .row
                .clone()
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
            let replaced = row.installed.take();
            row.skipped = replaced.as_ref().map(|slot| slot.version.clone());
            row.previous = replaced;
            row.installed = Some(previous.clone());
            row.permissions.clone_from(&plugin.manifest.permissions);
            let claims =
                registry.claims_of(Some((id, row.enabled.then_some(plugin.rules.as_slice()))));
            let (sites, index) = registry.plan_sites(&claims, &BTreeMap::new(), Some(id))?;
            let app_settings = self.write_in(&mut store, |tx| {
                store::put_plugin(tx, &row)?;
                store::set_site_plugins(tx, &sites)?;
                store::settings(tx)
            })?;
            let runner = if row.enabled {
                runner_for(
                    &self.plugins.home,
                    plugin.clone(),
                    &previous.dir,
                    &row.settings,
                    &app_settings.proxy,
                    super::effective_limits(&app_settings)
                        .download_limit
                        .map(std::num::NonZeroU64::get),
                )
            } else {
                None
            };
            let entry = registry.entries.get_mut(id).expect("上面取到过");
            entry.name = plugin.manifest.name.clone();
            entry.name_i18n = plugin.manifest.name_i18n.clone();
            entry.plugin = Some(plugin);
            entry.incompatible = false;
            let old_runner = std::mem::replace(&mut entry.runner, runner);
            entry.row = Some(row);
            registry.sites = sites;
            registry.claims = Arc::new(index);
            let changed = registry.refresh_updates(self.plugins.host_compat());
            (old_runner, changed)
        };
        self.retire_replaced_version_runner(id, old_runner).await;
        for other in other_changed {
            if other != id {
                self.plugin_changed(&other);
            }
        }
        Ok(())
    }

    /// 一次装或换版本结束：成了的状态已在写存储时改好；取消的回到开始前的状态；没成的记下原因（装着的照常在用）。
    fn finish_job(
        self: &Arc<Self>,
        id: &str,
        job_id: u64,
        done: Result<(), Error>,
        cancel: &CancellationToken,
    ) {
        let succeeded = done.is_ok();
        {
            let mut registry = lock(&self.plugins.registry);
            let Some(entry) = registry.entries.get_mut(id) else {
                return;
            };
            if !entry.job.as_ref().is_some_and(|job| job.id == job_id) {
                return;
            }
            let before = entry.job.take().map(|job| job.before);
            match done {
                Ok(()) => {
                    entry.state = PluginState::Ready;
                }
                Err(_) if cancel.is_cancelled() => {
                    entry.state = before.unwrap_or(PluginState::Pending);
                }
                Err(Error::Install(InstallError::Cancelled)) => {
                    entry.state = before.unwrap_or(PluginState::Pending);
                }
                Err(error) => {
                    entry.state = match (&before, entry.installed()) {
                        (Some(PluginState::Broken(_)), _) => {
                            PluginState::Broken(format!("重新安装失败：{error}"))
                        }
                        (_, Some(_)) => PluginState::UpdateFailed(error.to_string()),
                        (_, None) => PluginState::Failed(error.to_string()),
                    };
                }
            }
            // 第一次装就取消了的：什么也没留下
            if entry.row.is_none() && entry.state == PluginState::Pending {
                registry.entries.remove(id);
            }
        }
        self.plugin_changed(id);
        if succeeded {
            self.refresh_plugin_preview_batches(id, None, false);
        }
    }

    /// 启动时（服务建好之后，在运行时里）：清掉 0.5.x 旧组件目录（刚迁移过时）、确保已有插件所需的随带运行时已解出、
    /// 删掉不再用的版本与缓存（独占，先于任何安装）；从仓库装待安装的（0.5.x 带来的）；之后按配置定期查新版。
    pub(super) async fn plugins_on_start(self: Arc<Self>, clean_legacy: bool) {
        if clean_legacy
            && let Some(legacy_dir) = self.plugins.legacy.clone()
            && let Err(error) = tokio::task::spawn_blocking(move || {
                let _cleaned = std::fs::remove_dir_all(&legacy_dir);
            })
            .await
            && error.is_panic()
        {
            std::panic::resume_unwind(error.into_panic());
        }
        {
            let _alone = self.plugins.sweeping.write().await;
            let (keep, digests, has_installed) = {
                let registry = lock(&self.plugins.registry);
                let mut keep: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                let mut dirs = Vec::new();
                let mut has_installed = false;
                for (id, entry) in &registry.entries {
                    let Some(row) = &entry.row else { continue };
                    has_installed |= row.installed.is_some();
                    let slots = keep.entry(id.clone()).or_default();
                    for slot in [&row.installed, &row.previous].into_iter().flatten() {
                        slots.insert(slot.dir.clone());
                        dirs.push(self.plugins.home.slot_dir(id, &slot.dir));
                    }
                }
                (keep, dirs, has_installed)
            };
            if has_installed && self.plugins.home.available() {
                let _unpacked = self.plugins.home.ensure_runtimes().await;
            }
            let digests = match tokio::task::spawn_blocking(move || {
                digests
                    .iter()
                    .filter_map(|dir| {
                        solen_plugin::Lock::read(&dir.join("package").join(solen_plugin::LOCK_FILE))
                            .ok()
                    })
                    .flat_map(|lock| lock.digests().map(str::to_owned).collect::<Vec<_>>())
                    .collect::<BTreeSet<String>>()
            })
            .await
            {
                Ok(digests) => digests,
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => return,
            };
            let (valid_accounts, active_task_ids) = {
                let mut store = lock(&self.store);
                match store.transaction() {
                    Ok(tx) => {
                        let acc_map = store::all_plugin_accounts(&tx).ok().map(|map| {
                            map.into_iter()
                                .map(|(pid, list)| {
                                    (
                                        pid,
                                        list.into_iter()
                                            .map(|item| item.account_id)
                                            .collect::<BTreeSet<String>>(),
                                    )
                                })
                                .collect::<BTreeMap<String, BTreeSet<String>>>()
                        });
                        let active_ids = store::list(&tx).ok().map(|tasks| {
                            tasks
                                .into_iter()
                                .filter(|t| {
                                    !matches!(
                                        t.status,
                                        crate::Status::Done | crate::Status::DiscardUnfinished
                                    )
                                })
                                .map(|t| t.id.0)
                                .collect::<BTreeSet<i64>>()
                        });
                        (acc_map, active_ids)
                    }
                    Err(_) => (None, None),
                }
            };
            self.plugins
                .home
                .sweep_runtime_state(keep, digests, valid_accounts, active_task_ids)
                .await;
        }
        let pending: Vec<(String, PluginSource)> = {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .iter()
                .filter_map(|(id, entry)| {
                    let row = entry.row.as_ref()?;
                    (row.state == RowState::Pending).then(|| (id.clone(), row.source.clone()))
                })
                .collect()
        };
        for (id, source) in pending {
            let job = Job::Install {
                from: from_source(&id, &source),
                accept: Accept::default(),
                again: false,
            };
            // 不发布的平台、正在关闭：照旧待装
            let _later = self.start_job(&id, job);
        }
        if let Some(every) = self.plugins.update_every {
            keep_current(Arc::downgrade(&self), every).await;
        }
    }

    /// 查一次各已配置仓库里插件的新版（见 [`available`]），自动更新开着、不用确认的随即装上。
    /// 只要有至少一个仓库拉取成功，继续处理其下待更新插件；全部仓库都拉取失败时返回第一个错误。
    async fn check_updates(self: &Arc<Self>, policy: IndexPolicy) -> Result<(), Error> {
        let fetched = self.plugin_indexes(policy).await;
        let any_ok = fetched.iter().any(|(_, result)| result.is_ok());
        if !any_ok {
            let reason = fetched
                .into_iter()
                .find_map(|(_, result)| result.err())
                .unwrap_or_else(|| "没有可用的插件仓库".to_owned());
            return Err(Error::PluginIndex(reason));
        }
        self.start_due_updates(None)
    }

    /// 仅为单个插件 `id` 刷新其来源仓库的索引并检查是否需要自动更新。
    async fn check_updates_for_repo(
        self: &Arc<Self>,
        repository: &str,
        id: &str,
        policy: IndexPolicy,
    ) -> Result<(), Error> {
        self.plugin_repo_index(Some(repository), policy).await?;
        self.start_due_updates(Some(id))
    }

    fn start_due_updates(self: &Arc<Self>, only_id: Option<&str>) -> Result<(), Error> {
        let due: Vec<(String, PluginSource)> = {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .iter()
                .filter_map(|(id, entry)| {
                    if only_id.is_some_and(|target| target != id) {
                        return None;
                    }
                    let row = entry.row.as_ref()?;
                    let ready = entry.job.is_none()
                        && row.auto_update
                        && entry
                            .update
                            .as_ref()
                            .is_some_and(|update| !update.confirm && !update.skipped);
                    ready.then(|| (id.clone(), row.source.clone()))
                })
                .collect()
        };
        for (id, source) in due {
            let job = Job::Install {
                from: from_source(&id, &source),
                accept: Accept::default(),
                again: false,
            };
            match self.start_job(&id, job) {
                Ok(()) | Err(Error::PluginBusy(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// 解析以插件过时的种类失败（`other`、进程异常）或给出了不全的媒体时：插件开着自动更新、渠道上有不用确认的新版时
    /// 装上它并等装完（至多 [`SETTLE_TIMEOUT`]）。返回新版的进程管理器（没换成时为 None）与给用户的说明。
    pub(super) async fn bring_current(
        self: &Arc<Self>,
        id: &str,
        using: &Arc<Runner>,
    ) -> (Option<Arc<Runner>>, crate::web::Freshness) {
        use crate::web::Freshness;
        let auto_repo = {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .get(id)
                .and_then(|entry| entry.row.as_ref())
                .and_then(|row| match &row.source {
                    PluginSource::Repo { repository, .. } if row.auto_update => {
                        Some(repository.clone())
                    }
                    _ => None,
                })
        };
        let Some(repository) = auto_repo else {
            return (None, Freshness::Unknown("插件没有开自动更新".to_owned()));
        };
        if let Err(error) = self
            .check_updates_for_repo(&repository, id, IndexPolicy::Refresh)
            .await
        {
            return (None, Freshness::Unknown(format!("检查更新失败：{error}")));
        }
        let mut changes = self.plugins.changes();
        let settled = tokio::time::timeout(SETTLE_TIMEOUT, async {
            loop {
                let busy = self.plugins.state(id).is_some_and(|state| state.busy());
                if !busy {
                    return;
                }
                if changes.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        if settled.is_err() {
            return (
                None,
                Freshness::Unknown(format!(
                    "等插件更新超过 {} 分钟",
                    SETTLE_TIMEOUT.as_secs() / 60
                )),
            );
        }
        let (runner, state, update, channel) = {
            let registry = lock(&self.plugins.registry);
            let entry = registry.entries.get(id);
            (
                entry.and_then(|entry| entry.runner.clone()),
                entry.map(|entry| entry.state.clone()),
                entry.and_then(|entry| entry.update.clone()),
                entry.and_then(|entry| match &entry.row.as_ref()?.source {
                    PluginSource::Repo { channel, .. } => Some(channel.clone()),
                    PluginSource::GitHub { .. } | PluginSource::Local { .. } => None,
                }),
            )
        };
        let swapped = runner.filter(|runner| !Arc::ptr_eq(runner, using));
        let freshness = match (&swapped, state, update) {
            (_, Some(PluginState::UpdateFailed(reason)), _) => Freshness::Unknown(reason),
            (None, _, Some(update)) if update.skipped => Freshness::Skipped(update.version),
            (None, _, Some(update)) if update.confirm => Freshness::Confirm(update.version),
            _ => Freshness::Latest(channel.unwrap_or_default()),
        };
        (swapped, freshness)
    }

    /// 在运行时里异步停掉换下来的进程管理器的空闲子进程（不打断仍在使用旧运行器的在途任务与活跃回调会话，也不在互斥锁内阻塞）。
    fn retire_runner(&self, runner: Option<Arc<Runner>>) {
        let Some(runner) = runner else {
            return;
        };
        self.runtime.spawn(async move {
            runner.retire_idle_workers().await;
        });
    }

    /// 改插件 `id` 的记录（`change` 改它；改成 None 即删掉）并在同一个事务里照改后的认领定下重合主机的记录（`chosen`
    /// 为用户的选择，`favored` 为默认用的插件，见 [`Registry::plan_sites`]），然后生效：换进程管理器、认领索引。在
    /// `store` 锁与 `registry` 锁里做，返回被换下的旧进程管理器由调用方在锁外收尾。
    fn change_plugins(
        &self,
        id: &str,
        chosen: &BTreeMap<String, String>,
        favored: Option<&str>,
        change: impl FnOnce(&mut Option<PluginRow>) -> Result<(), Error>,
    ) -> Result<Option<Arc<Runner>>, Error> {
        let (old_runner, other_changed) = {
            let mut store = lock(&self.store);
            let mut registry = lock(&self.plugins.registry);
            let entry = registry
                .entries
                .get(id)
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
            let mut row = entry.row.clone();
            change(&mut row)?;
            let effective = match &row {
                Some(row) if row.enabled => {
                    entry.plugin.as_ref().map(|plugin| plugin.rules.as_slice())
                }
                _ => None,
            };
            let claims = registry.claims_of(Some((id, effective)));
            let (sites, index) = registry.plan_sites(&claims, chosen, favored)?;
            let removed = row.is_none();
            let app_settings = self.write_in(&mut store, |tx| {
                match &row {
                    Some(row) => store::put_plugin(tx, row)?,
                    None => store::delete_plugin(tx, id)?,
                }
                store::set_site_plugins(tx, &sites)?;
                store::settings(tx)
            })?;
            let old_runner = if removed {
                if let Some(mut entry) = registry.entries.remove(id) {
                    if let Some(job) = entry.job {
                        job.cancel.cancel();
                    }
                    entry.runner.take()
                } else {
                    None
                }
            } else {
                let home = &self.plugins.home;
                let entry = registry.entries.get_mut(id).expect("上面取到过");
                let row = row.expect("没删的有记录");
                let keep_existing = row.enabled
                    && entry.runner.is_some()
                    && entry.row.as_ref().is_some_and(|prev| {
                        prev.enabled
                            && prev.installed.as_ref().map(|s| &s.dir)
                                == row.installed.as_ref().map(|s| &s.dir)
                            && prev.settings == row.settings
                    });
                let old_runner = if keep_existing {
                    None
                } else {
                    let next_runner = match (&entry.plugin, &row.installed) {
                        (Some(plugin), Some(slot)) if row.enabled => runner_for(
                            home,
                            plugin.clone(),
                            &slot.dir,
                            &row.settings,
                            &app_settings.proxy,
                            super::effective_limits(&app_settings)
                                .download_limit
                                .map(std::num::NonZeroU64::get),
                        ),
                        _ => None,
                    };
                    std::mem::replace(&mut entry.runner, next_runner)
                };
                entry.row = Some(row);
                old_runner
            };
            registry.sites = sites;
            registry.claims = Arc::new(index);
            let changed = registry.refresh_updates(self.plugins.host_compat());
            (old_runner, changed)
        };
        for other in other_changed {
            if other != id {
                self.plugin_changed(&other);
            }
        }
        Ok(old_runner)
    }
}

/// 照来源仓库的已缓存索引算插件 `id` 渠道上的新版：只在当前渠道选更晚发布的兼容版本，不跨渠道、不自动降级。
fn available(registry: &Registry, id: &str, host: &HostCompat) -> Option<Available> {
    let entry = registry.entries.get(id)?;
    if entry.incompatible {
        return None;
    }
    let row = entry.row.as_ref()?;
    let installed = row.installed.as_ref()?;
    let PluginSource::Repo {
        repository,
        channel,
    } = &row.source
    else {
        return None;
    };
    let view = registry.cached_index(repository)?;
    let listing = view.index.get(id)?;
    let UpdateCandidate::Available(release) =
        listing.select_update(channel, &installed.version, host)
    else {
        return None;
    };
    let granted: BTreeSet<Permission> = row.permissions.iter().copied().collect();
    let more = release
        .permissions
        .iter()
        .any(|permission| !granted.contains(permission));
    // 使用选中兼容版本的认领规则判断与已启用插件是否出现新的重合主机
    let overlapping = if row.enabled {
        let claims = registry.claims_of(Some((id, Some(release.claims.as_slice()))));
        match ClaimIndex::build(&claims, registry.sites.clone()) {
            Ok(next) => {
                next.check_invariants().is_err()
                    || next.overlaps().iter().any(|overlap| {
                        overlap.plugins.iter().any(|candidate| candidate == id)
                            && !registry.claims.covers_pattern(&overlap.pattern, id)
                    })
            }
            Err(_) => true,
        }
    } else {
        false
    };
    Some(Available {
        version: release.version.clone(),
        confirm: more || overlapping,
        skipped: row.skipped.as_deref() == Some(release.version.as_str()),
    })
}

/// 索引里认网址 `url` 的第一个插件（`skip` 里的除外）。
enum Found {
    Plugin(String),
    Drm,
}

fn suggestion(view: &IndexView, url: &Url, skip: &BTreeSet<String>) -> Option<Found> {
    for (id, index) in &view.suggest {
        if skip.contains(id) {
            continue;
        }
        match index.lookup_sync(url) {
            Ok(ClaimDecision::Drm { .. }) => return Some(Found::Drm),
            Ok(ClaimDecision::Plugin(id)) => return Some(Found::Plugin(id)),
            Ok(ClaimDecision::Nobody) | Err(_) => {}
        }
    }
    None
}

/// 装过的来源 `source` 再装（更新、重装）时从哪取。
fn from_source(id: &str, source: &PluginSource) -> InstallFrom {
    match source {
        PluginSource::Repo {
            repository,
            channel,
        } => InstallFrom::Repo {
            repository: Some(repository.clone()),
            id: id.to_owned(),
            channel: Some(channel.clone()),
        },
        PluginSource::GitHub {
            repository,
            tag,
            path,
        } => InstallFrom::GitHub {
            repository: repository.clone(),
            tag: tag.clone(),
            path: path.clone(),
        },
        PluginSource::Local { dir } => InstallFrom::Local(dir.clone()),
    }
}

/// 确认过的重合主机的选择，主机模式换成规范的写法；写法不对时报 [`Error::InvalidInput`]。
fn normalize_sites(sites: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, Error> {
    sites
        .iter()
        .map(|(host, plugin)| {
            let pattern = HostPattern::parse(host).map_err(|error| Error::InvalidInput(error.0))?;
            Ok((pattern.as_pattern_str(), plugin.clone()))
        })
        .collect()
}

/// 现在的 Unix 秒。
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// 启动后先查一次，之后每隔 `every` 查一次各插件的新版（设置里关了自动检查更新时不查）。
async fn keep_current(shared: Weak<Shared>, every: Duration) {
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        let check = strong
            .settings()
            .is_ok_and(|settings: Settings| settings.check_updates);
        if check {
            // 取不到索引时等下一次：插件照常用
            let _later = strong.check_updates(IndexPolicy::Cached).await;
        }
        drop(strong);
        tokio::time::sleep(every).await;
    }
}

impl Handle {
    /// 当前宿主的插件兼容能力声明（供界面和控制协议按同一套规则筛选展示兼容版本）。
    pub fn host_compat(&self) -> HostCompat {
        self.shared.plugins.host_compat().clone()
    }

    /// 装上的与等着装的插件，与这次运行里没装成的（还没记进存储）。
    pub fn plugins(&self) -> Vec<PluginInfo> {
        self.shared.plugins_list()
    }

    /// 评估声明了权限 `permissions` 的插件在本服务当前插件目录上的实际运行隔离方式。
    pub fn plugin_isolation(&self, permissions: &[Permission]) -> Isolation {
        self.shared.plugins.isolation_for(permissions)
    }

    /// 此刻已启用插件之间重合的主机与各自选用的插件。
    pub fn plugin_sites(&self) -> Vec<SiteChoice> {
        let registry = lock(&self.shared.plugins.registry);
        registry
            .claims
            .overlaps()
            .into_iter()
            .filter_map(|overlap| {
                let host = overlap.pattern.as_pattern_str();
                let chosen = registry.sites.get(&host)?.clone();
                Some(SiteChoice {
                    host,
                    chosen,
                    plugins: overlap.plugins,
                })
            })
            .collect()
    }

    /// 已配置的全部插件仓库（第一项永远为内置默认官方仓库，其余按添加顺序排列）。
    pub fn plugin_repos(&self) -> Vec<PluginRepo> {
        lock(&self.shared.plugins.registry).repos.clone()
    }

    /// 默认插件仓库的索引：一小时之内取到过的照用（`refresh` 时总是重取）。取不到时报 [`Error::PluginIndex`]。
    pub fn plugin_index(&self, refresh: bool) -> JoinHandle<Result<Index, Error>> {
        self.plugin_repo_index(None, refresh)
    }

    /// 指定已配置插件仓库的索引（`repository` 为 None 时取默认仓库）；一小时之内取到过的照用（`refresh` 时重取）。
    pub fn plugin_repo_index(
        &self,
        repository: Option<String>,
        refresh: bool,
    ) -> JoinHandle<Result<Index, Error>> {
        let shared = self.shared.clone();
        let policy = if refresh {
            IndexPolicy::Refresh
        } else {
            IndexPolicy::Cached
        };
        self.runtime().spawn(async move {
            shared
                .plugin_repo_index(repository.as_deref(), policy)
                .await
                .map(|(_, view)| view.index.clone())
        })
    }

    /// 同步读取内存中仍在有效期的插件仓库索引缓存（不含尚未拉取过的仓库），供界面打开时零白屏展示。
    pub fn cached_plugin_indexes(&self) -> Vec<RepoIndex> {
        let registry = lock(&self.shared.plugins.registry);
        registry
            .repos
            .iter()
            .filter_map(|repo| {
                let key = repo_key(&repo.repository);
                let (at, view) = registry.indexes.get(&key)?;
                if at.elapsed() < INDEX_FRESH {
                    Some(RepoIndex {
                        repo: repo.clone(),
                        result: Ok(view.index.clone()),
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    /// 并发拉取所有已配置插件仓库的索引，单个仓库失败不影响其余仓库。
    pub fn plugin_indexes(&self, refresh: bool) -> JoinHandle<Vec<RepoIndex>> {
        let shared = self.shared.clone();
        let policy = if refresh {
            IndexPolicy::Refresh
        } else {
            IndexPolicy::Cached
        };
        self.runtime().spawn(async move {
            shared
                .plugin_indexes(policy)
                .await
                .into_iter()
                .map(|(repo, res)| RepoIndex {
                    repo,
                    result: res.map(|view| view.index.clone()),
                })
                .collect()
        })
    }

    /// 添加一个第三方插件仓库（支持 `<所有者>/<仓库>` 或 `https://github.com/<所有者>/<仓库>`）：先联网拉取并校验
    /// 它的 `index.json`，校验通过后写入存储并缓存索引，发出 [`Event::PluginReposChanged`]。
    pub fn add_plugin_repo(&self, raw: &str) -> JoinHandle<Result<(PluginRepo, Index), Error>> {
        let shared = self.shared.clone();
        let raw = raw.to_owned();
        self.runtime().spawn(async move {
            let repo_name = parse_github_repository(&raw)?;
            {
                let registry = lock(&shared.plugins.registry);
                if registry.find_repo(&repo_name).is_some() {
                    return Err(crate::RepositoryError::Duplicate(repo_name).into());
                }
                let extra_count = registry.repos.iter().filter(|r| !r.builtin).count();
                if extra_count >= MAX_PLUGIN_REPOS {
                    return Err(crate::RepositoryError::Limit(MAX_PLUGIN_REPOS).into());
                }
            }
            let view = shared.fetch_and_parse_index(&repo_name).await?;
            let added_at = now();
            let entry = PluginRepo {
                repository: repo_name.clone(),
                builtin: false,
                added_at,
            };
            let changed: Vec<String> = {
                let mut store = lock(&shared.store);
                let mut registry = lock(&shared.plugins.registry);
                if registry.find_repo(&repo_name).is_some() {
                    return Err(crate::RepositoryError::Duplicate(repo_name).into());
                }
                let extra_count = registry.repos.iter().filter(|r| !r.builtin).count();
                if extra_count >= MAX_PLUGIN_REPOS {
                    return Err(crate::RepositoryError::Limit(MAX_PLUGIN_REPOS).into());
                }
                shared.write_in(&mut store, |tx| {
                    store::add_plugin_repo(tx, &repo_name, added_at)
                })?;
                registry.repos.push(entry.clone());
                registry
                    .indexes
                    .insert(repo_key(&repo_name), (Instant::now(), view.clone()));
                shared.plugins.clear_index_failures();
                registry.refresh_updates(shared.plugins.host_compat())
            };
            shared.plugin_repos_changed();
            for id in changed {
                shared.plugin_changed(&id);
            }
            Ok((entry, view.index.clone()))
        })
    }

    /// 移除一个已添加的第三方插件仓库（内置默认仓库不可移除）；从该仓库已安装的插件保留在本地照常运行，不再检查更新。
    pub fn remove_plugin_repo(&self, repository: &str) -> Result<(), Error> {
        let repo_name = parse_github_repository(repository)?;
        if repo_name.eq_ignore_ascii_case(&self.shared.plugins.repository) {
            return Err(crate::RepositoryError::Builtin.into());
        }
        let (changed, cancelled_flight): (Vec<String>, Option<CancellationToken>) = {
            let mut store = lock(&self.shared.store);
            let mut registry = lock(&self.shared.plugins.registry);
            if registry.find_repo(&repo_name).is_none() {
                return Err(crate::RepositoryError::Missing(repo_name).into());
            }
            self.shared
                .write_in(&mut store, |tx| store::remove_plugin_repo(tx, &repo_name))?;
            registry
                .repos
                .retain(|r| !r.repository.eq_ignore_ascii_case(&repo_name));
            let key = repo_key(&repo_name);
            registry.indexes.remove(&key);
            let cancelled = lock(&self.shared.plugins.index_state).on_repo_removed(&key);
            (
                registry.refresh_updates(self.shared.plugins.host_compat()),
                cancelled,
            )
        };
        if let Some(cancel) = cancelled_flight {
            cancel.cancel();
        }
        self.shared.plugin_repos_changed();
        for id in changed {
            self.shared.plugin_changed(&id);
        }
        Ok(())
    }

    /// 装插件之前要用户确认的（见 [`Inspection`]）：仓库的照索引；GitHub 与本地目录的要先取来包、读清单（不装
    /// 依赖库、不运行它）。
    pub fn inspect_plugin(&self, from: InstallFrom) -> JoinHandle<Result<Inspection, Error>> {
        let shared = self.shared.clone();
        self.runtime()
            .spawn(async move { shared.inspect(from).await })
    }

    /// 装插件 `id`（已装的为更新或改从别处装），确认过 `accept`；在后台装，进度与结果见它的状态（[`Event::Plugin`]）。
    /// 清单的权限不在确认过的里面时那次安装失败（[`Error::Permissions`]）。在装时报 [`Error::PluginBusy`]，这个平台
    /// 装不了插件时报 [`Error::PluginUnavailable`]。
    pub fn install_plugin(&self, id: &str, from: InstallFrom, accept: Accept) -> Result<(), Error> {
        check_id(id)?;
        check_from(Some(id), &from)?;
        let job = Job::Install {
            from,
            accept,
            again: false,
        };
        self.shared.start_job(id, job)
    }

    /// 从插件 `id` 装的地方再装一次（仓库的为它的渠道上的那一版），确认过 `accept`（只看多出来的权限）。
    pub fn update_plugin(&self, id: &str, accept: Accept) -> Result<(), Error> {
        let from = {
            let registry = lock(&self.shared.plugins.registry);
            registry
                .entries
                .get(id)
                .and_then(|entry| entry.row.as_ref())
                .map(|row| from_source(id, &row.source))
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?
        };
        let job = Job::Install {
            from,
            accept,
            again: false,
        };
        self.shared.start_job(id, job)
    }

    /// 换回插件 `id` 留着的上一版（不联网）；之后自动更新跳过换下的那一版。
    pub fn rollback_plugin(&self, id: &str) -> Result<(), Error> {
        self.shared.start_job(id, Job::Rollback)
    }

    /// 取消插件 `id` 在做的装或换版本；没在做时什么也不做。
    pub fn cancel_plugin_job(&self, id: &str) {
        let registry = lock(&self.shared.plugins.registry);
        if let Some(job) = registry
            .entries
            .get(id)
            .and_then(|entry| entry.job.as_ref())
        {
            job.cancel.cancel();
        }
    }

    /// 停用或启用插件 `id`：停用的不参与认领，用它的网页视频任务继续时失败；启用时新出现的重合主机照 `sites` 定（没
    /// 写的用它）。
    pub fn set_plugin_enabled(
        &self,
        id: &str,
        enabled: bool,
        sites: &BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let chosen = normalize_sites(sites)?;
        let favored = enabled.then_some(id);
        let old_runner = self.shared.change_plugins(id, &chosen, favored, |row| {
            let row = row
                .as_mut()
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
            row.enabled = enabled;
            Ok(())
        })?;
        if !enabled {
            let _ = self
                .shared
                .mark_plugin_preview_batches_for_reprobe(id, None, false);
            let shared = self.shared.clone();
            let plugin_id = id.to_owned();
            let _entered = self.runtime().enter();
            self.shared.tracker.spawn(async move {
                shared.stop_plugin_activity(&plugin_id).await;
                if let Some(runner) = old_runner {
                    runner.stop_workers().await;
                }
                shared.restore_batch_probers();
            });
        } else {
            self.shared.retire_runner(old_runner);
            self.shared.refresh_plugin_preview_batches(id, None, true);
        }
        self.shared.plugin_changed(id);
        Ok(())
    }

    /// 卸载插件 `id`：删掉记录、指向它的重合主机的记录与它的各版本、数据目录；在装的随之取消。
    pub fn uninstall_plugin(&self, id: &str) -> Result<(), Error> {
        let (done_tx, done_rx) = watch::channel(false);
        let (old_runner, cancelled_job, prev_removing, other_changed) = {
            let mut store = lock(&self.shared.store);
            let mut registry = lock(&self.shared.plugins.registry);
            let had_row = registry
                .entries
                .get(id)
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?
                .row
                .is_some();
            let other_changed = if had_row {
                let claims = registry.claims_of(Some((id, None)));
                let (sites, index) = registry.plan_sites(&claims, &BTreeMap::new(), None)?;
                self.shared.write_in(&mut store, |tx| {
                    store::delete_plugin(tx, id)?;
                    store::set_site_plugins(tx, &sites)
                })?;
                registry.sites = sites;
                registry.claims = Arc::new(index);
                true
            } else {
                false
            };
            let mut entry = registry.entries.remove(id).expect("上面取到过");
            let cancelled_job = entry.job.take().map(|job| {
                job.cancel.cancel();
                job.done
            });
            let old_runner = entry.runner.take();
            let other_changed = if other_changed {
                registry.refresh_updates(self.shared.plugins.host_compat())
            } else {
                Vec::new()
            };
            let prev_removing = registry.removing.insert(id.to_owned(), done_rx);
            (old_runner, cancelled_job, prev_removing, other_changed)
        };
        self.shared
            .fail_account_waiting_tasks_for_uninstalled_plugin(id);
        let _ = self
            .shared
            .mark_plugin_preview_batches_for_reprobe(id, None, false);
        for other in other_changed {
            if other != id {
                self.shared.plugin_changed(&other);
            }
        }
        self.shared.plugin_changed(id);
        let (shared, id) = (self.shared.clone(), id.to_owned());
        let _entered = self.runtime().enter();
        self.shared.tracker.spawn(async move {
            let _not_sweeping = shared.plugins.sweeping.read().await;
            wait_done(prev_removing).await;
            wait_done(cancelled_job).await;
            shared.stop_plugin_activity(&id).await;
            if let Some(runner) = old_runner {
                runner.stop_workers().await;
                drop(runner);
            }
            shared.plugins.home.remove(&id).await;
            shared.restore_batch_probers();
            let _ = done_tx.send(true);
        });
        Ok(())
    }

    /// 改插件 `id` 从仓库装的渠道（之后的更新照它，换渠道本身不装）。不是从仓库装的、或索引里它没有这条渠道时报
    /// [`Error::InvalidInput`]（没取到过索引时不核对渠道在不在）。
    pub fn set_plugin_channel(&self, id: &str, channel: &str) -> Result<(), Error> {
        check_identifier(channel, "渠道名")?;
        let known = {
            let registry = lock(&self.shared.plugins.registry);
            let repo =
                registry
                    .entries
                    .get(id)
                    .and_then(|entry| match &entry.row.as_ref()?.source {
                        PluginSource::Repo { repository, .. } => Some(repository.as_str()),
                        _ => None,
                    });
            repo.and_then(|repo| registry.cached_index(repo))
                .and_then(|view| view.index.get(id).map(|l| l.channels.contains_key(channel)))
        };
        if known == Some(false) {
            return Err(Error::InvalidInput(format!("插件 {id} 没有渠道 {channel}")));
        }
        let old_runner = self
            .shared
            .change_plugins(id, &BTreeMap::new(), None, |row| {
                let row = row
                    .as_mut()
                    .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
                match &mut row.source {
                    PluginSource::Repo { channel: now, .. } => {
                        channel.clone_into(now);
                        Ok(())
                    }
                    PluginSource::GitHub { .. } | PluginSource::Local { .. } => Err(
                        Error::InvalidInput(format!("插件 {id} 不是从插件仓库装的，没有渠道")),
                    ),
                }
            })?;
        self.shared.retire_runner(old_runner);
        self.shared.plugin_changed(id);
        Ok(())
    }

    /// 开或关插件 `id` 的自动更新。
    pub fn set_plugin_auto_update(&self, id: &str, auto: bool) -> Result<(), Error> {
        let old_runner = self
            .shared
            .change_plugins(id, &BTreeMap::new(), None, |row| {
                row.as_mut()
                    .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?
                    .auto_update = auto;
                Ok(())
            })?;
        self.shared.retire_runner(old_runner);
        self.shared.plugin_changed(id);
        Ok(())
    }

    /// 改插件 `id` 的设置项 `key`：值的类型照清单（`enum` 须是选项之一，`choice` 的可选项不核对：由插件给，见
    /// [`Handle::plugin_options`]）；之后起的进程带新设置。
    pub fn set_plugin_setting(
        &self,
        id: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), Error> {
        let def = {
            let registry = lock(&self.shared.plugins.registry);
            let entry = registry
                .entries
                .get(id)
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
            entry
                .plugin
                .as_ref()
                .and_then(|plugin| plugin.manifest.settings.iter().find(|def| def.key == key))
                .cloned()
                .ok_or_else(|| Error::InvalidInput(format!("插件 {id} 没有设置项 {key}")))?
        };
        let fits = match (&def.kind, &value) {
            (SettingKind::Bool { .. }, serde_json::Value::Bool(_)) => true,
            (SettingKind::Enum { options, .. }, serde_json::Value::String(text)) => {
                options.iter().any(|option| option.value == *text)
            }
            (
                SettingKind::String { .. } | SettingKind::Secret | SettingKind::Choice { .. },
                serde_json::Value::String(_),
            ) => true,
            _ => false,
        };
        if !fits {
            return Err(Error::InvalidInput(format!(
                "设置项 {key} 的值 {value} 不合类型"
            )));
        }
        let old_runner = self
            .shared
            .change_plugins(id, &BTreeMap::new(), None, |row| {
                row.as_mut()
                    .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?
                    .settings
                    .insert(key.to_owned(), value);
                Ok(())
            })?;
        self.shared.retire_runner(old_runner);
        self.shared.plugin_changed(id);
        Ok(())
    }

    /// 插件 `id` 的 `choice` 设置项 `key` 此刻的可选项（问它的进程，不联网）。
    pub fn plugin_options(
        &self,
        id: &str,
        key: &str,
    ) -> JoinHandle<Result<Vec<OptionItem>, Error>> {
        let runner = self.shared.plugins.runner(id);
        let shared = self.shared.clone();
        let (id, key) = (id.to_owned(), key.to_owned());
        self.runtime().spawn(async move {
            let runner = runner.ok_or_else(|| Error::PluginNotFound(id.clone()))?;
            shared
                .plugins
                .ensure_runtimes()
                .await
                .map_err(|error| Error::InvalidInput(format!("插件 {id}：{error}")))?;
            runner
                .options(&key, &CancellationToken::new())
                .await
                .map_err(|error| Error::InvalidInput(format!("插件 {id}：{error}")))
        })
    }

    /// 记下重合的主机 `host`（主机模式的写法，如 `example.com`、`*.example.com`）用插件 `plugin`：须是此刻重合的、
    /// `plugin` 须是它的候选之一。
    pub fn set_site_plugin(&self, host: &str, plugin: &str) -> Result<(), Error> {
        let pattern = HostPattern::parse(host).map_err(|error| Error::InvalidInput(error.0))?;
        let key = pattern.as_pattern_str();
        let affected_plugins: Vec<String> = {
            let registry = lock(&self.shared.plugins.registry);
            let Some(overlap) = registry.claims.overlaps().into_iter().find(|overlap| {
                overlap.pattern == pattern && overlap.plugins.iter().any(|id| id == plugin)
            }) else {
                return Err(Error::InvalidInput(format!(
                    "{key} 不是插件 {plugin} 与别的插件重合的主机"
                )));
            };
            overlap.plugins
        };
        let chosen = BTreeMap::from([(key, plugin.to_owned())]);
        let old_runner = self
            .shared
            .change_plugins(plugin, &chosen, None, |_| Ok(()))?;
        self.shared.retire_runner(old_runner);
        self.shared.plugin_changed(plugin);
        for pid in affected_plugins {
            self.shared
                .refresh_plugin_preview_batches(&pid, None, false);
        }
        Ok(())
    }

    /// 定下的网页视频任务所需的插件 `id` 此刻是否可由任务侧发起安装或重装（本机带了插件运行时且该插件未被主动停用）。
    pub fn can_install_for_task(&self, id: &str) -> bool {
        self.shared.plugins.can_install_for_task(id)
    }

    /// 任务所关联的插件此刻是否以 `multiplex` 常驻共享进程运行（共享全局代理，不支持单任务指定出口）。
    pub fn task_uses_multiplex_plugin(&self, task: &crate::Task) -> bool {
        let plugins = &self.shared.plugins;
        let registry = lock(&plugins.registry);
        if let Some(web) = task.spec.web() {
            return registry
                .entries
                .get(&web.plugin)
                .and_then(|entry| entry.runner.as_ref())
                .is_some_and(|runner| runner.is_multiplex());
        }
        if task.spec.pending().is_some() {
            if let Ok(ClaimDecision::Plugin(id)) = registry.claims.lookup_sync(&task.spec.url) {
                return registry
                    .entries
                    .get(&id)
                    .and_then(|entry| entry.runner.as_ref())
                    .is_some_and(|runner| runner.is_multiplex());
            }
            let (installed, _) = registry.claims.matching_plugins_sync(&task.spec.url);
            return !installed.is_empty()
                && installed.iter().all(|id| {
                    registry
                        .entries
                        .get(id)
                        .and_then(|entry| entry.runner.as_ref())
                        .is_some_and(|runner| runner.is_multiplex())
                });
        }
        false
    }

    /// 网址 `url` 有插件认领、不是 DRM（不起进程）：已启用的插件的认领，或手里已有的各仓库索引里没装的插件的（不为它去
    /// 取索引）。给剪贴板的提示用。
    pub fn is_claimed(&self, url: &Url) -> bool {
        let plugins = &self.shared.plugins;
        if plugins.claims().is_claimed_sync(url) {
            return true;
        }
        let registry = lock(&plugins.registry);
        let skip: BTreeSet<String> = registry
            .entries
            .iter()
            .filter(|(_, entry)| entry.plugin.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for repo in &registry.repos {
            let Some(view) = registry.cached_index(&repo.repository) else {
                continue;
            };
            match suggestion(&view, url, &skip) {
                Some(Found::Plugin(_)) => return true,
                Some(Found::Drm) => return false,
                None => {}
            }
        }
        false
    }

    /// 列出认领网址 `url` 的已启用插件与各仓库索引插件（不起进程，不触发联网取索引；供插件页按网址搜索用）。
    pub fn match_plugins(&self, url: &Url) -> PluginUrlMatch {
        let plugins = &self.shared.plugins;
        let (installed, mut drm) = plugins.claims().matching_plugins_sync(url);
        let mut repo_ids = Vec::new();
        let mut repo_plugins = Vec::new();
        let registry = lock(&plugins.registry);
        for repo in &registry.repos {
            let Some(view) = registry.cached_index(&repo.repository) else {
                continue;
            };
            for (id, index) in &view.suggest {
                let (hits, hit_drm) = index.matching_plugins_sync(url);
                if hit_drm {
                    drm = true;
                }
                if !hits.is_empty() {
                    repo_plugins.push(RepoPluginMatch {
                        repository: repo.repository.clone(),
                        id: id.clone(),
                    });
                    if !installed.iter().any(|existing| existing == id)
                        && !repo_ids.iter().any(|existing| existing == id)
                    {
                        repo_ids.push(id.clone());
                    }
                }
            }
        }
        PluginUrlMatch {
            installed,
            repo: repo_ids,
            repo_plugins,
            drm,
        }
    }

    /// 启用已停用插件 `id` 时会与当前已启用插件产生的新重合主机；已启用或读不出清单时为空。
    pub fn plugin_enable_overlaps(&self, id: &str) -> Result<Vec<HostOverlap>, Error> {
        let registry = lock(&self.shared.plugins.registry);
        let entry = registry
            .entries
            .get(id)
            .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
        if entry.enabled() {
            return Ok(Vec::new());
        }
        let Some(plugin) = &entry.plugin else {
            return Ok(Vec::new());
        };
        let claims = registry.claims_of(Some((id, Some(plugin.rules.as_slice()))));
        let next = ClaimIndex::build(&claims, registry.sites.clone())
            .map_err(|error| Error::InvalidInput(error.0))?;
        Ok(next
            .overlaps()
            .into_iter()
            .filter(|overlap| overlap.plugins.iter().any(|candidate| candidate == id))
            .collect())
    }

    /// 返回已装插件 `id` 的数据目录路径（若目录尚未创建则自动建出）。
    pub fn plugin_data_dir(&self, id: &str) -> Result<PathBuf, Error> {
        {
            let registry = lock(&self.shared.plugins.registry);
            let entry = registry
                .entries
                .get(id)
                .ok_or_else(|| Error::PluginNotFound(id.to_owned()))?;
            if entry.installed().is_none() {
                return Err(Error::PluginNotFound(id.to_owned()));
            }
        }
        let dir = self.shared.plugins.home.data_dir(id);
        std::fs::create_dir_all(&dir)
            .map_err(|error| Error::InvalidInput(format!("无法创建插件数据目录：{error}")))?;
        Ok(dir)
    }

    /// 读取插件 `id` 的说明（README 原文）：给出 `url`（仓库索引里的 `readme_url`）时经应用代理拉取并缓存；
    /// 未给出时读取已装插件目录里的 `README.md`（不存在返回 `Ok(None)`）。
    pub fn plugin_readme(
        &self,
        id: &str,
        url: Option<Url>,
    ) -> JoinHandle<Result<Option<String>, Error>> {
        let shared = self.shared.clone();
        let id = id.to_owned();
        self.runtime().spawn(async move {
            if let Some(url) = url {
                if !is_readme_url_allowed(&url) {
                    return Err(Error::InvalidInput("说明地址不是 https".to_owned()));
                }
                let key = url.as_str().to_owned();
                if let Some(cached) = lock(&shared.plugins.readmes).get(&key).cloned() {
                    return Ok(Some(cached));
                }
                let mut source = Source::new(url);
                source.http.proxy = shared.settings()?.proxy;
                let fetched = shared
                    .engine
                    .fetch(&source, README_LIMIT)
                    .await
                    .map_err(|error| Error::PluginIndex(error.to_string()))?;
                let text = String::from_utf8(fetched.body)
                    .map_err(|_| Error::PluginIndex("说明文档不是有效的 UTF-8 文本".to_owned()))?;
                let mut cache = lock(&shared.plugins.readmes);
                if cache.len() >= README_CACHE_MAX {
                    cache.clear();
                }
                cache.insert(key, text.clone());
                return Ok(Some(text));
            }
            let path = {
                let registry = lock(&shared.plugins.registry);
                registry
                    .entries
                    .get(&id)
                    .and_then(|entry| entry.plugin.as_ref())
                    .map(|plugin| plugin.dir.join("README.md"))
            };
            let Some(path) = path else {
                return Ok(None);
            };
            tokio::task::spawn_blocking(move || match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() && meta.len() <= README_LIMIT => {
                    std::fs::read_to_string(&path)
                        .map(Some)
                        .map_err(|error| Error::PluginIndex(format!("读取说明文档失败：{error}")))
                }
                Ok(meta) if meta.is_file() => {
                    Err(Error::PluginIndex("说明文档超过大小上限".to_owned()))
                }
                Ok(_) => Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(Error::PluginIndex(format!("读取说明文档失败：{error}"))),
            })
            .await
            .map_err(|_| Error::Closed)?
        })
    }
}

impl Shared {
    /// 见 [`Handle::inspect_plugin`]。
    async fn inspect(self: &Arc<Self>, from: InstallFrom) -> Result<Inspection, Error> {
        check_from(None, &from)?;
        let _not_sweeping = self.plugins.sweeping.read().await;
        let installed_of = |id: &str| {
            let registry = lock(&self.plugins.registry);
            registry
                .entries
                .get(id)
                .and_then(Entry::installed)
                .map(|slot| slot.version.clone())
        };
        let (mut inspection, rules) = match &from {
            InstallFrom::Repo {
                repository,
                id,
                channel,
            } => {
                let installed = installed_of(id);
                let (repo, view) = self
                    .plugin_repo_index(repository.as_deref(), IndexPolicy::PreferCached)
                    .await?;
                let listing = view
                    .index
                    .get(id)
                    .ok_or_else(|| Error::PluginNotFound(id.clone()))?;
                let channel = channel
                    .clone()
                    .or_else(|| self.repo_channel(id, &repo.repository))
                    .unwrap_or_else(|| listing.default_channel.clone());
                let release =
                    select_channel_release(listing, &channel, self.plugins.host_compat())?;
                let (name, name_i18n) = release.display_name(listing);
                let (description, description_i18n) = release.display_description(listing);
                let inspection = Inspection {
                    id: listing.id.clone(),
                    name: name.to_owned(),
                    name_i18n: name_i18n.clone(),
                    version: release.version.clone(),
                    author: release.display_author(listing).map(str::to_owned),
                    description: description.map(str::to_owned),
                    description_i18n: description_i18n.clone(),
                    source: PluginSource::Repo {
                        repository: repo.repository,
                        channel,
                    },
                    commit: Some(release.commit.clone()),
                    ops: release.ops.clone(),
                    provides: release.provides.clone(),
                    permissions: release.permissions.clone(),
                    follow: release.follow.clone(),
                    isolation: self.plugins.isolation_for(&release.permissions),
                    dependencies: solen_plugin::TARGET
                        .and_then(|target| release.wheels.get(target))
                        .map(|wheels| (wheels.count, wheels.size)),
                    overlaps: Vec::new(),
                    installed,
                };
                (inspection, release.claims.clone())
            }
            InstallFrom::GitHub {
                repository,
                tag,
                path,
            } => {
                let commit = self.github_commit(repository, tag).await?;
                let url = self
                    .plugins
                    .github
                    .archive
                    .join(&format!("{repository}/zip/{commit}"))
                    .map_err(|error| Error::InvalidInput(format!("{repository}：{error}")))?;
                let fetch = Downloader {
                    engine: self.engine.clone(),
                    proxy: self.settings()?.proxy,
                    official_mirror: None,
                    timeouts: self.plugins.package_timeouts,
                };
                let package = Package::Archive { url: &url, path };
                let staged = self
                    .plugins
                    .home
                    .stage(package, &fetch, &|_| {}, &CancellationToken::new())
                    .await?;
                let installed = installed_of(&staged.plugin.manifest.id);
                let source = PluginSource::GitHub {
                    repository: repository.clone(),
                    tag: tag.clone(),
                    path: path.clone(),
                };
                (
                    staged_inspection(
                        &staged,
                        source,
                        Some(commit),
                        installed,
                        self.plugins.home.root(),
                    )?,
                    staged.plugin.rules.clone(),
                )
            }
            InstallFrom::Local(dir) => {
                // 复制目录不联网
                let fetch = Downloader {
                    engine: self.engine.clone(),
                    proxy: Proxy::Direct,
                    official_mirror: None,
                    timeouts: None,
                };
                let staged = self
                    .plugins
                    .home
                    .stage(
                        Package::Dir(dir),
                        &fetch,
                        &|_| {},
                        &CancellationToken::new(),
                    )
                    .await?;
                let installed = installed_of(&staged.plugin.manifest.id);
                let source = PluginSource::Local { dir: dir.clone() };
                (
                    staged_inspection(&staged, source, None, installed, self.plugins.home.root())?,
                    staged.plugin.rules.clone(),
                )
            }
        };
        let id = inspection.id.clone();
        let registry = lock(&self.plugins.registry);
        let claims = registry.claims_of(Some((&id, Some(rules.as_slice()))));
        inspection.overlaps = ClaimIndex::build(&claims, registry.sites.clone())
            .map_err(|error| Error::InvalidInput(error.0))?
            .overlaps()
            .into_iter()
            .filter(|overlap| overlap.plugins.iter().any(|candidate| candidate == &id))
            .collect();
        Ok(inspection)
    }
}

/// 解开的包 `staged` 要用户确认的（重合主机另算）。
fn staged_inspection(
    staged: &solen_plugin::Staged,
    source: PluginSource,
    commit: Option<String>,
    installed: Option<String>,
    plugins_root: &Path,
) -> Result<Inspection, Error> {
    let wheels = staged.wheels()?;
    let manifest = &staged.plugin.manifest;
    Ok(Inspection {
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        name_i18n: manifest.name_i18n.clone(),
        version: manifest.version.clone(),
        author: manifest.author.clone(),
        description: manifest.description.clone(),
        description_i18n: manifest.description_i18n.clone(),
        source,
        commit,
        ops: manifest.ops.clone(),
        provides: manifest.provides.clone(),
        permissions: manifest.permissions.clone(),
        follow: manifest.follow.clone(),
        isolation: manifest.isolation_in(Some(plugins_root)),
        dependencies: Some((
            wheels.len() as u64,
            wheels
                .iter()
                .fold(0u64, |acc, wheel| acc.saturating_add(wheel.size)),
        )),
        overlaps: Vec::new(),
        installed,
    })
}

/// 在 `sites` 中查找覆盖 `pattern` 的最近一级父域通配记录（`*.父域`）。
fn parent_site<'a>(
    sites: &'a BTreeMap<String, String>,
    pattern: &HostPattern,
) -> Option<&'a String> {
    let mut rest = match pattern {
        HostPattern::Exact(host) => host.as_str(),
        HostPattern::Subdomains(domain) => domain.as_str(),
    };
    while let Some((_, parent)) = rest.split_once('.') {
        if let Some(plugin) = sites.get(&format!("*.{parent}")) {
            return Some(plugin);
        }
        rest = parent;
    }
    None
}

/// 等待前序任务或目录清理结束（发送端已释放视为结束）。
async fn wait_done(rx: Option<watch::Receiver<bool>>) {
    let Some(mut rx) = rx else {
        return;
    };
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// 插件编号的写法（清单的规则）；不合时报 [`Error::InvalidInput`]。
fn check_id(id: &str) -> Result<(), Error> {
    check_identifier(id, "插件编号")
}

fn check_identifier(value: &str, what: &str) -> Result<(), Error> {
    let mut chars = value.chars();
    let first = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest =
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if first && rest && value.len() <= 64 {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!("{what} {value:?} 不合法")))
    }
}

/// 校验安装来源参数；`expected_id` 给出时核对仓库来源的插件编号与之相同。
fn check_from(expected_id: Option<&str>, from: &InstallFrom) -> Result<(), Error> {
    match from {
        InstallFrom::Repo {
            repository,
            id,
            channel,
        } => {
            if let Some(repository) = repository {
                check_repository(repository)?;
            }
            check_id(id)?;
            if let Some(expected) = expected_id
                && expected != id
            {
                return Err(Error::InvalidInput(format!(
                    "插件编号 {expected:?} 与来源里的 {id:?} 不一致"
                )));
            }
            if let Some(channel) = channel {
                check_identifier(channel, "渠道名")?;
            }
            Ok(())
        }
        InstallFrom::GitHub {
            repository,
            tag,
            path,
        } => {
            check_repository(repository)?;
            check_tag(tag)?;
            if !path.is_empty() {
                solen_plugin::validate_rel_path(path, "插件在仓库里的路径")
                    .map_err(|error| Error::InvalidInput(error.0))?;
            }
            Ok(())
        }
        InstallFrom::Local(dir) => {
            if !dir.is_absolute() {
                return Err(Error::InvalidInput(format!(
                    "插件目录应为绝对路径：{}",
                    dir.display()
                )));
            }
            Ok(())
        }
    }
}

/// 校验 GitHub 仓库地址：`<所有者>/<仓库>` 两段，不含额外斜杠或 `..`。
fn check_repository(repository: &str) -> Result<(), Error> {
    validate_repository(repository)
}

/// 校验 Git 标签名：非空，不含空白、控制字符、`?`、`#`、`\`，按 `/` 分段后每段非空且不为 `.` 或 `..`。
fn check_tag(tag: &str) -> Result<(), Error> {
    let ok = !tag.is_empty()
        && tag.len() <= 128
        && !tag
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '\\'))
        && tag
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!("Git 标签 {tag:?} 不合法")))
    }
}

/// 给界面与控制协议的插件 `id` 的信息。
fn info(
    id: &str,
    entry: &Entry,
    accounts: Vec<crate::plugins::PluginAccountInfo>,
    plugins_root: &Path,
) -> PluginInfo {
    let manifest = entry.plugin.as_ref().map(|plugin| &plugin.manifest);
    let row = entry.row.as_ref();
    let settings = manifest.map_or_else(Vec::new, |manifest| {
        let stored = row.map(|row| &row.settings);
        manifest
            .settings
            .iter()
            .map(|def| {
                let value = stored.and_then(|stored| stored.get(&def.key)).cloned();
                let value = match def.kind {
                    SettingKind::Secret => serde_json::Value::Bool(
                        value
                            .as_ref()
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|text| !text.is_empty()),
                    ),
                    _ => value.unwrap_or_else(|| def.default_json()),
                };
                SettingValue {
                    def: def.clone(),
                    value,
                }
            })
            .collect()
    });
    let mut hosts = Vec::new();
    let mut seen_hosts = BTreeSet::new();
    let mut any_host = false;
    if let Some(plugin) = &entry.plugin {
        for rule in &plugin.rules {
            if rule.refuse.is_some() {
                continue;
            }
            if rule.any_host {
                any_host = true;
            }
            for host in &rule.hosts {
                if seen_hosts.insert(host.clone()) {
                    hosts.push(host.clone());
                }
            }
        }
    }
    PluginInfo {
        id: id.to_owned(),
        protocol: manifest.map_or(1, |m| m.protocol),
        name: entry.name.clone(),
        name_i18n: entry.name_i18n.clone(),
        badge: manifest.and_then(|m| m.badge.clone()),
        has_icon: manifest.is_some_and(|m| m.icon.is_some()),
        has_browser_cookies: entry
            .runner
            .as_ref()
            .is_some_and(|runner| runner.has_browser_cookies()),
        browser_cookie_source: entry
            .runner
            .as_ref()
            .and_then(|runner| runner.browser_cookie_source()),
        browser_cookie_site: entry
            .runner
            .as_ref()
            .and_then(|runner| runner.browser_cookie_site()),
        author: manifest.and_then(|manifest| manifest.author.clone()),
        description: manifest.and_then(|manifest| manifest.description.clone()),
        description_i18n: manifest
            .map(|m| m.description_i18n.clone())
            .unwrap_or_default(),
        version: entry.installed().map(|slot| slot.version.clone()),
        source: row.map(|row| row.source.clone()),
        commit: row.and_then(|row| row.commit.clone()),
        enabled: row.is_some_and(|row| row.enabled),
        auto_update: row.is_some_and(|row| row.auto_update),
        previous: row
            .and_then(|row| row.previous.as_ref())
            .map(|slot| slot.version.clone()),
        state: entry.state.clone(),
        isolation: manifest.map(|m| m.isolation_in(Some(plugins_root))),
        ops: manifest
            .map(|manifest| manifest.ops.clone())
            .unwrap_or_default(),
        permissions: manifest
            .map(|manifest| manifest.permissions.clone())
            .or_else(|| row.map(|row| row.permissions.clone()))
            .unwrap_or_default(),
        follow: manifest.and_then(|manifest| manifest.follow.clone()),
        hosts,
        any_host,
        settings,
        ui_entries: manifest
            .and_then(|m| m.ui.as_ref())
            .map(|ui| ui.entries.clone())
            .unwrap_or_default(),
        provides: manifest.and_then(|m| m.provides.clone()),
        accounts,
        update: entry.update.clone(),
    }
}

/// 判断新旧安装来源是否属于同一发布源：仅同源重装或换渠道时沿用已授权限，跨仓库或跨来源替换同名插件须重新确认权限。
fn same_install_source(prev: &PluginSource, next: &PluginSource) -> bool {
    match (prev, next) {
        (PluginSource::Repo { repository: a, .. }, PluginSource::Repo { repository: b, .. }) => {
            a.eq_ignore_ascii_case(b)
        }
        (
            PluginSource::GitHub {
                repository: a,
                path: pa,
                ..
            },
            PluginSource::GitHub {
                repository: b,
                path: pb,
                ..
            },
        ) => a.eq_ignore_ascii_case(b) && pa == pb,
        (PluginSource::Local { dir: a }, PluginSource::Local { dir: b }) => a == b,
        _ => false,
    }
}

/// 校验插件说明文档地址：仅允许 `https` 或本机回环地址。
fn is_readme_url_allowed(url: &Url) -> bool {
    if url.scheme() == "https" {
        return true;
    }
    if url.scheme() == "http" {
        return matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    }
    false
}

/// 将 URL 路径的最后一段替换为 `filename`（用于 `index-v2.json` 与 `index.json` 互相推导）。
fn sibling_url(url: &Url, filename: &str) -> Result<Url, Error> {
    let mut next = url.clone();
    {
        let mut segments = next
            .path_segments_mut()
            .map_err(|()| Error::InvalidInput(format!("索引地址 {url} 无法解析路径")))?;
        segments.pop_if_empty().pop().push(filename);
    }
    Ok(next)
}

/// 从索引条目 `listing` 的 `channel` 选出兼容 `host` 的最新包；无渠道或无兼容包时返回对应错误。
fn select_channel_release<'a>(
    listing: &'a solen_plugin::Listing,
    channel: &str,
    host: &HostCompat,
) -> Result<&'a Release, Error> {
    listing
        .select_release(channel, host)
        .map_err(|error| match error {
            ChannelSelectionError::MissingChannel => {
                Error::InvalidInput(format!("插件 {} 没有渠道 {channel}", listing.id))
            }
            ChannelSelectionError::Incompatible { reason, .. } => {
                Error::Install(InstallError::Incompatible(reason))
            }
        })
}

/// 仓库插件解包参数。
struct StageRepoRequest<'a> {
    id: &'a str,
    job_id: u64,
    repo: &'a PluginRepo,
    view: &'a IndexView,
    channel: Option<&'a str>,
    proxy: &'a Proxy,
}

/// 核对索引选中的 `release` 与解包后包内 `plugin.json` / `claims` / `requirements.lock.json` 一致，任一声明不符即拒绝安装。
fn verify_release_matches_staged(
    listing: &solen_plugin::Listing,
    release: &Release,
    staged: &solen_plugin::Staged,
    skip_v1_non_default_claims: bool,
) -> Result<(), Error> {
    let manifest = &staged.plugin.manifest;
    if manifest.id != listing.id {
        return Err(InstallError::Package(format!(
            "包里的插件是 {}，与索引里的 {} 不符",
            manifest.id, listing.id
        ))
        .into());
    }
    if manifest.version != release.version {
        return Err(InstallError::Package(format!(
            "包里的版本是 {}，与索引里的 {} 不符",
            manifest.version, release.version
        ))
        .into());
    }
    if manifest.protocol != release.protocol {
        return Err(InstallError::Package(format!(
            "包里的协议版本是 {}，与索引里的 {} 不符",
            manifest.protocol, release.protocol
        ))
        .into());
    }
    if manifest.min_solen_version != release.min_solen_version {
        return Err(InstallError::Package(format!(
            "包里的最低 Solen 版本（{:?}）与索引里的（{:?}）不符",
            manifest.min_solen_version.map(|v| v.to_string()),
            release.min_solen_version.map(|v| v.to_string())
        ))
        .into());
    }
    if manifest.ui_version() != release.ui_version {
        return Err(InstallError::Package(format!(
            "包里的界面协议版本（{:?}）与索引里的（{:?}）不符",
            manifest.ui_version(),
            release.ui_version
        ))
        .into());
    }
    let manifest_ops: BTreeSet<_> = manifest.ops.iter().copied().collect();
    let release_ops: BTreeSet<_> = release.ops.iter().copied().collect();
    if manifest_ops != release_ops {
        return Err(InstallError::Package("包里的 ops 声明与索引不符".to_owned()).into());
    }
    let manifest_runtimes: BTreeSet<_> = manifest.runtimes.iter().copied().collect();
    let release_runtimes: BTreeSet<_> = release.runtimes.iter().copied().collect();
    if manifest_runtimes != release_runtimes {
        return Err(InstallError::Package("包里的 runtimes 声明与索引不符".to_owned()).into());
    }
    let manifest_perms: BTreeSet<_> = manifest.permissions.iter().copied().collect();
    let release_perms: BTreeSet<_> = release.permissions.iter().copied().collect();
    if manifest_perms != release_perms {
        return Err(InstallError::Package("包里的权限声明与索引不符".to_owned()).into());
    }
    if manifest.follow != release.follow {
        return Err(InstallError::Package(format!(
            "包里的 follow（{:?}）与索引里的（{:?}）不符",
            manifest.follow, release.follow
        ))
        .into());
    }
    if !skip_v1_non_default_claims && staged.plugin.rules != release.claims {
        return Err(InstallError::Package("包里的认领规则与索引不符".to_owned()).into());
    }
    if let Some(target) = solen_plugin::TARGET {
        let (expected_count, expected_size) = release
            .wheels
            .get(target)
            .map_or((0u64, 0u64), |w| (w.count, w.size));
        let actual_wheels = staged.wheels()?;
        let actual_count = actual_wheels.len() as u64;
        let actual_size = actual_wheels
            .iter()
            .fold(0u64, |acc, wheel| acc.saturating_add(wheel.size));
        if actual_count != expected_count || actual_size != expected_size {
            return Err(InstallError::Package(format!(
                "包里的依赖库（{actual_count} 个 / {actual_size} 字节）与索引（{expected_count} 个 / {expected_size} 字节）不符"
            ))
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_fetch_state_negative_cache_expires_and_invalidates() {
        let mut state = IndexFetchState::new();
        let t0 = Instant::now();
        let backoff = Duration::from_secs(45);

        state.failures.insert(
            "solen-app/plugins".to_owned(),
            (t0, "代理拒绝连接".to_owned()),
        );
        assert_eq!(
            state
                .active_failure("solen-app/plugins", t0 + Duration::from_secs(10), backoff)
                .as_deref(),
            Some("代理拒绝连接")
        );
        assert_eq!(
            state.active_failure("solen-app/plugins", t0 + backoff, backoff),
            None
        );
        assert!(
            !state.failures.contains_key("solen-app/plugins"),
            "过期负缓存应在读取时自动清理"
        );

        // 代理变更：递增世代、清负缓存并取消旧在途拉取
        state
            .failures
            .insert("solen-app/plugins".to_owned(), (t0, "502".to_owned()));
        let cancel_a = CancellationToken::new();
        let (_tx_a, rx_a) = watch::channel(None);
        state.inflight.insert(
            "solen-app/plugins".to_owned(),
            InFlight {
                seq: 1,
                cancel: cancel_a.clone(),
                done: rx_a,
            },
        );
        let prev_epoch = state.epoch;
        let cancelled = state.invalidate_on_proxy_change();
        assert_eq!(state.epoch, prev_epoch.wrapping_add(1));
        assert!(state.failures.is_empty());
        assert!(state.inflight.is_empty());
        assert_eq!(cancelled.len(), 1);
        for token in cancelled {
            token.cancel();
        }
        assert!(cancel_a.is_cancelled());

        // 移除单个仓库：清负缓存且仅取消被移除仓库的在途拉取
        state
            .failures
            .insert("solen-app/plugins".to_owned(), (t0, "502".to_owned()));
        let cancel_default = CancellationToken::new();
        let (_tx_d, rx_d) = watch::channel(None);
        state.inflight.insert(
            "solen-app/plugins".to_owned(),
            InFlight {
                seq: 2,
                cancel: cancel_default.clone(),
                done: rx_d,
            },
        );
        let cancel_extra = CancellationToken::new();
        let (_tx_e, rx_e) = watch::channel(None);
        state.inflight.insert(
            "third/party".to_owned(),
            InFlight {
                seq: 3,
                cancel: cancel_extra.clone(),
                done: rx_e,
            },
        );
        let removed_cancel = state.on_repo_removed("third/party");
        assert!(state.failures.is_empty());
        assert!(state.inflight.contains_key("solen-app/plugins"));
        assert!(!state.inflight.contains_key("third/party"));
        removed_cancel.expect("应返回被移除仓库的取消令牌").cancel();
        assert!(cancel_extra.is_cancelled());
        assert!(!cancel_default.is_cancelled());

        // 关闭清理：取出剩余全部在途取消令牌
        let remaining = state.cancel_all();
        assert_eq!(remaining.len(), 1);
        assert!(state.inflight.is_empty());
    }
}
