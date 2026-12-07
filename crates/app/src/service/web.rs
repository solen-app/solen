//! 网页视频与解析插件管理：随附 `yt-dlp` 组件的安装、更新与回退（见 [`solen_ytdlp::Components`]），本地目录插件的
//! 载入，多插件声明式认领索引（[`ClaimIndex`]）汇总与查询，以及常驻插件进程池（[`Runner`]）调度。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use hs_m3u8_core::{CancellationToken, Engine, Proxy, Url};
use solen_plugin::{
    ClaimAnswer, ClaimDecision, ClaimIndex, LoadedPlugin, LookupError, Media, PluginClaims,
    PluginError, ResolveOutput, ResolveRequest, Runner, RunnerConfig, RuntimeKind,
};
use solen_ytdlp::{
    Browser, Bundle, Channel, Components, CookieSource, InstallProgress, Installed, Sources, Stage,
    is_newer,
};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use super::{Handle, lock};
use crate::web::{Choice, Freshness, choices};
use crate::{Error, WebSpec};

/// 单次解析或快速查询的最长等待时间：YouTube 首次需拉取播放器并解挑战，慢速代理下约半分钟。
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);

/// 网页视频组件与本地插件配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    /// 组件与插件运行数据目录（不存在时安装或启动时创建）
    pub root: PathBuf,
    /// 随应用带的 Python 与 QuickJS-NG；应用不发布的平台为 None
    pub bundle: Option<Bundle>,
    pub sources: Sources,
    /// 多久自动检查并更新一次 yt-dlp（跳过手动换回时换下的那一版）；None 为不自动检查
    pub update_every: Option<Duration>,
    /// 随附的 `yt-dlp` 插件目录（含 `plugin.json`、`main.py`、`claims.json`）；不启用网页组件的环境可为 None
    pub ytdlp_plugin: Option<PathBuf>,
    /// 额外载入的本地目录插件（按顺序参与 `any_host` 认领）
    pub local_plugins: Vec<PathBuf>,
    /// 供本地目录插件使用的运行时可执行文件路径（组件已装好时自动补充组件中的 Python 与 QuickJS-NG）
    pub local_runtimes: BTreeMap<RuntimeKind, PathBuf>,
}

impl WebConfig {
    /// 应用默认的自动更新间隔：网站改版后 yt-dlp 通常在数天内发版跟进。
    pub const UPDATE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

    /// 构造带随附 `yt-dlp` 插件目录的配置。
    pub fn for_ytdlp(
        root: PathBuf,
        bundle: Option<Bundle>,
        sources: Sources,
        update_every: Option<Duration>,
        ytdlp_plugin: PathBuf,
    ) -> WebConfig {
        WebConfig {
            root,
            bundle,
            sources,
            update_every,
            ytdlp_plugin: Some(ytdlp_plugin),
            local_plugins: Vec::new(),
            local_runtimes: BTreeMap::new(),
        }
    }

    /// 构造不带随附组件与插件的空配置（供与插件无关的测试使用）。
    pub fn without_plugins(root: PathBuf) -> WebConfig {
        WebConfig {
            root,
            bundle: None,
            sources: Sources::official(),
            update_every: None,
            ytdlp_plugin: None,
            local_plugins: Vec::new(),
            local_runtimes: BTreeMap::new(),
        }
    }
}

/// 网页视频的组件现在怎样。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebState {
    /// 这个平台没有组件
    Unavailable,
    /// 还没装
    Missing,
    /// 在装（第一次装、没装成后再装、重装）：这期间不能解析
    Installing(InstallProgress),
    /// 装好了：yt-dlp 的版本
    Ready(String),
    /// 装好了（`version` 照常在用、照常解析），正在换版本（更新或换回）
    Updating {
        version: String,
        progress: InstallProgress,
    },
    /// 装好了（`version` 照常在用），上次更新、换回或重装没成：做的是什么与原因，如「更新失败：…」
    UpdateFailed { version: String, reason: String },
    /// 没装成（可再装，已下的接着用）：原因
    Failed(String),
    /// 装好了而解析进程起不来（文件被杀毒软件隔离或坏了）：原因；要重装
    Broken(String),
}

/// 一个网页地址解析出的单个媒体及其画质选项。
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// 解析出该结果的插件编号
    pub plugin: String,
    pub media: Media,
    /// 见 [`crate::web::choices`]；没有能下的格式时为空
    pub choices: Vec<Choice>,
    /// 解不出挑战（[`Media::incomplete`]）时换新的 yt-dlp 为什么没换成；其余情况为 None
    pub freshness: Option<Freshness>,
}

/// 插件 `resolve` 在服务层的三种成功分支。
#[derive(Debug)]
pub(super) enum PluginResolved {
    Media(Box<Resolved>),
    Redirect(solen_plugin::Redirect),
    Entries(Vec<solen_plugin::Entry>),
}

/// 已就绪的 `yt-dlp` 组件与其运行器。
pub(super) struct YtdlpActive {
    pub installed: Installed,
    pub runner: Arc<Runner>,
}

/// 状态 `state` 下装好了在用的 yt-dlp 版本；没装好（含正在装）时为 None。
fn version_of(state: &WebState) -> Option<String> {
    match state {
        WebState::Ready(version)
        | WebState::UpdateFailed { version, .. }
        | WebState::Updating { version, .. } => Some(version.clone()),
        WebState::Unavailable
        | WebState::Missing
        | WebState::Installing(_)
        | WebState::Failed(_)
        | WebState::Broken(_) => None,
    }
}

/// 按应用的代理配置计算访问 `url` 时传给插件子进程的代理地址（`None` 为直连）。
pub(super) fn proxy_url_for(proxy: &Proxy, url: &Url) -> Result<Option<Url>, PluginError> {
    match proxy {
        Proxy::Direct => Ok(None),
        Proxy::Url(proxy) => Ok(Some(proxy.clone())),
        Proxy::System => match hs_m3u8_core::system_proxy() {
            Ok(Some(system)) => Ok(system.proxy_for(url).cloned()),
            Ok(None) => Ok(None),
            Err(error) => Err(PluginError::Proxy(error.to_string())),
        },
    }
}

/// 将浏览器选择编码为 `yt-dlp` 插件清单 `settings["browser"]` 的字符串格式。
fn browser_setting_value(browser: Option<&CookieSource>) -> String {
    match browser {
        None => String::new(),
        Some(source) => match &source.profile {
            Some(dir) => format!("{}:{}", source.browser.code(), dir.to_string_lossy()),
            None => source.browser.code().to_owned(),
        },
    }
}

/// 渠道上有没有该换上的 yt-dlp。
enum Newer {
    /// 在用的不比最新的旧
    None,
    /// 最新的是换回时换下的（见 [`solen_ytdlp::Installed::skipped`]）
    Skipped(String),
    Version(String),
}

/// 解不出挑战时换新的 yt-dlp 的结果（见 `Shared::bring_web_current`）。
struct Retry {
    active: Option<Arc<YtdlpActive>>,
    unsolved: Freshness,
}

/// 解不出挑战时等 yt-dlp 换好最多等多久：下载约 11 MB 加 pip 安装与自检，慢的代理下也在几分钟内。
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

struct LocalPluginEntry {
    loaded: LoadedPlugin,
    runner: Arc<Runner>,
}

pub(super) struct Web {
    root: PathBuf,
    /// 本平台没有组件时为 None
    components: Option<Components>,
    ytdlp_manifest: Option<LoadedPlugin>,
    local_plugins: Vec<LocalPluginEntry>,
    state: watch::Sender<WebState>,
    /// 装好了才有；换了版本或改了浏览器设置时换掉（旧进程随最后一个引用释放而结束）
    pub(super) ytdlp: Mutex<Option<Arc<YtdlpActive>>>,
    /// 当前设置中的浏览器 Cookie 来源（构建 `yt-dlp` 运行器时写入 `settings["browser"]`）
    browser: Mutex<Option<CookieSource>>,
    /// 存储中读取的 `site_plugin` 分配（主机模式 -> 插件编号）
    site_plugins: Mutex<BTreeMap<String, String>>,
    /// 已启用且已装好插件的声明式认领汇总索引
    claims: Mutex<Arc<ClaimIndex>>,
    /// 在安装：取消它的信号。与 `state` 的进出 [`WebState::Installing`]、[`WebState::Updating`] 一起在它的锁里改
    installing: Mutex<Option<CancellationToken>>,
    /// 后台最近一次查新版没成的原因（见 [`keep_web_current`]）；查成了、换上了（[`Web::settle`] 到 Ready）、还没查过时为 None
    auto_check: watch::Sender<Option<String>>,
    /// 这次运行里在本机装不上的版本与原因
    failed_update: Mutex<Option<(String, String)>>,
    /// 在装的期间在用的解析进程被判坏了：原因
    broke: Mutex<Option<String>>,
}

impl Web {
    /// 照 `config` 载入插件清单并初始化组件与认领索引。
    pub(super) fn new(
        config: WebConfig,
        engine: Engine,
        browser: Option<CookieSource>,
        site_plugins: BTreeMap<String, String>,
    ) -> Result<Web, Error> {
        let ytdlp_manifest = match &config.ytdlp_plugin {
            Some(dir) => Some(
                LoadedPlugin::load(dir)
                    .map_err(|err| Error::InvalidInput(format!("载入 yt-dlp 插件失败：{err}")))?,
            ),
            None => None,
        };
        let components = match (config.bundle, &config.ytdlp_plugin) {
            (Some(bundle), Some(plugin_dir)) => Some(Components::new(
                config.root.clone(),
                bundle,
                config.sources,
                engine,
                plugin_dir.clone(),
            )),
            _ => None,
        };
        if let Some(components) = &components {
            components.recover();
        }
        let unpack = components.as_ref().is_some_and(|components| {
            matches!(components.installed(), Ok(None)) && components.bundled_missing()
        });
        let (state, active) = match components.as_ref().map(Components::installed) {
            None => (WebState::Unavailable, None),
            Some(Ok(None)) if unpack => (
                WebState::Installing(InstallProgress {
                    stage: Stage::Python,
                    bytes: 0,
                    total: None,
                }),
                None,
            ),
            Some(Ok(None)) => (WebState::Missing, None),
            Some(Ok(Some(installed))) => {
                let version = installed.version.clone();
                let manifest = ytdlp_manifest
                    .as_ref()
                    .expect("有 Components 时已载入 ytdlp_manifest")
                    .clone();
                let active = Arc::new(build_ytdlp_active(
                    &config.root,
                    manifest,
                    installed,
                    browser.as_ref(),
                ));
                (WebState::Ready(version), Some(active))
            }
            Some(Err(error)) => (WebState::Failed(error.to_string()), None),
        };

        let mut base_runtimes = config.local_runtimes;
        if let Some(act) = &active {
            base_runtimes
                .entry(RuntimeKind::Python)
                .or_insert_with(|| act.installed.python.clone());
            base_runtimes
                .entry(RuntimeKind::QuickJs)
                .or_insert_with(|| act.installed.quickjs.clone());
        }

        let mut local_plugins = Vec::with_capacity(config.local_plugins.len());
        for dir in &config.local_plugins {
            let loaded = LoadedPlugin::load(dir).map_err(|err| {
                Error::InvalidInput(format!("载入插件 {} 失败：{err}", dir.display()))
            })?;
            let id = loaded.manifest.id.clone();
            let runner = Arc::new(Runner::new(RunnerConfig {
                plugin: loaded.clone(),
                runtimes: base_runtimes.clone(),
                site_dir: None,
                data_dir: config.root.join("plugin-data").join(&id),
                cache_dir: config.root.join("cache").join(&id),
                sdk_dir: config.root.join("sdk"),
                settings: BTreeMap::new(),
                timeout: EXTRACT_TIMEOUT,
            }));
            local_plugins.push(LocalPluginEntry { loaded, runner });
        }

        let claims = build_claim_index(
            &local_plugins,
            ytdlp_manifest.as_ref().filter(|_| active.is_some()),
            &site_plugins,
        )?;

        Ok(Web {
            root: config.root,
            components,
            ytdlp_manifest,
            local_plugins,
            state: watch::Sender::new(state),
            ytdlp: Mutex::new(active),
            browser: Mutex::new(browser),
            site_plugins: Mutex::new(site_plugins),
            claims: Mutex::new(Arc::new(claims)),
            installing: Mutex::new(unpack.then(CancellationToken::new)),
            auto_check: watch::Sender::new(None),
            failed_update: Mutex::new(None),
            broke: Mutex::new(None),
        })
    }

    fn make_active(&self, installed: Installed) -> Arc<YtdlpActive> {
        let manifest = self
            .ytdlp_manifest
            .as_ref()
            .expect("安装组件时已有 ytdlp_manifest")
            .clone();
        let browser = lock(&self.browser).clone();
        Arc::new(build_ytdlp_active(
            &self.root,
            manifest,
            installed,
            browser.as_ref(),
        ))
    }

    /// 将已装好的 `yt-dlp` 换为当前在用的版本，并重建声明式认领索引。
    fn activate_ytdlp(&self, installed: Installed) -> Arc<YtdlpActive> {
        let active = self.make_active(installed);
        *lock(&self.ytdlp) = Some(active.clone());
        self.refresh_claims();
        active
    }

    /// 按当前已装插件与 `site_plugins` 重建认领索引（清单在启动时已通过正则编译校验）。
    pub(super) fn refresh_claims(&self) {
        let has_ytdlp = lock(&self.ytdlp).is_some();
        let site_plugins = lock(&self.site_plugins).clone();
        if let Ok(index) = build_claim_index(
            &self.local_plugins,
            self.ytdlp_manifest.as_ref().filter(|_| has_ytdlp),
            &site_plugins,
        ) {
            *lock(&self.claims) = Arc::new(index);
        }
    }

    /// 更新重合主机的插件分配并重建认领索引。
    pub(super) fn set_site_plugin(&self, host: String, plugin: String) {
        lock(&self.site_plugins).insert(host, plugin);
        self.refresh_claims();
    }

    /// 更新浏览器 Cookie 设置：若 `yt-dlp` 已在运行，更换为带新设置项的 `Runner`，新请求即按新设置握手。
    pub(super) fn set_browser(&self, browser: Option<CookieSource>) {
        *lock(&self.browser) = browser.clone();
        let current_installed = lock(&self.ytdlp)
            .as_ref()
            .map(|active| active.installed.clone());
        if let (Some(installed), Some(manifest)) = (current_installed, self.ytdlp_manifest.clone())
        {
            let next = Arc::new(build_ytdlp_active(
                &self.root,
                manifest,
                installed,
                browser.as_ref(),
            ));
            *lock(&self.ytdlp) = Some(next);
        }
    }

    /// 同步取当前认领索引快照。
    pub(super) fn claim_index(&self) -> Arc<ClaimIndex> {
        lock(&self.claims).clone()
    }

    /// 查找指定编号的插件运行器。
    pub(super) fn runner_for(&self, plugin_id: &str) -> Option<Arc<Runner>> {
        if plugin_id == WebSpec::YT_DLP {
            return lock(&self.ytdlp)
                .as_ref()
                .map(|active| active.runner.clone());
        }
        self.local_plugins
            .iter()
            .find(|entry| entry.loaded.manifest.id == plugin_id)
            .map(|entry| entry.runner.clone())
    }

    /// 装好了在用的 yt-dlp 版本；没装好（含正在装）时为 None。
    fn version(&self) -> Option<String> {
        version_of(&self.state.borrow())
    }

    /// `active` 的解析进程起不来（组件文件缺失或自检失败）：它还是在用的那个时不再拿它解析，状态记为坏了并同步更新认领索引。
    /// 锁的次序：先安装的锁，再 `ytdlp` 锁。
    pub(super) fn broken(&self, active: &Arc<YtdlpActive>, reason: String) {
        let changed = {
            let installing = lock(&self.installing);
            let mut current = lock(&self.ytdlp);
            if current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, active))
            {
                *current = None;
                if installing.is_some() {
                    *lock(&self.broke) = Some(reason);
                } else {
                    self.state.send_replace(WebState::Broken(reason));
                }
                true
            } else {
                false
            }
        };
        if changed {
            self.refresh_claims();
        }
    }

    /// 开始安装、更新或换回。
    fn begin(
        &self,
        closed: &AtomicBool,
        first: impl FnOnce(&WebState) -> Result<WebState, Error>,
    ) -> Result<(CancellationToken, WebState), Error> {
        let mut installing = lock(&self.installing);
        if closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if installing.is_some() {
            return Err(Error::WebInstalling);
        }
        let before = self.state.borrow().clone();
        let first = first(&before)?;
        let cancel = CancellationToken::new();
        *installing = Some(cancel.clone());
        self.state.send_replace(first);
        Ok((cancel, before))
    }

    /// 安装、更新或换回做完：状态换成 `next`、放开安装的锁。
    fn settle(&self, next: WebState) {
        let mut installing = lock(&self.installing);
        let broke = lock(&self.broke).take();
        let next = match broke {
            Some(reason) if lock(&self.ytdlp).is_none() => WebState::Broken(reason),
            _ => next,
        };
        if matches!(next, WebState::Ready(_)) {
            *lock(&self.failed_update) = None;
            self.auto_check.send_replace(None);
        }
        self.state.send_replace(next);
        *installing = None;
    }

    /// 组件的状态，随安装进度与结果变。
    pub(super) fn state(&self) -> watch::Receiver<WebState> {
        self.state.subscribe()
    }

    /// 删掉不再用的组件（见 [`Components::sweep`]）。
    pub(super) async fn sweep(&self) {
        if let Some(components) = &self.components {
            components.sweep().await;
        }
    }

    /// 取消在做的安装（退出时）。
    pub(super) fn cancel_install(&self) {
        if let Some(cancel) = lock(&self.installing).as_ref() {
            cancel.cancel();
        }
    }
}

fn build_ytdlp_active(
    root: &std::path::Path,
    plugin: LoadedPlugin,
    installed: Installed,
    browser: Option<&CookieSource>,
) -> YtdlpActive {
    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, installed.python.clone());
    runtimes.insert(RuntimeKind::QuickJs, installed.quickjs.clone());
    let mut settings = BTreeMap::new();
    settings.insert(
        "browser".to_owned(),
        serde_json::Value::String(browser_setting_value(browser)),
    );
    let runner = Arc::new(Runner::new(RunnerConfig {
        plugin,
        runtimes,
        site_dir: Some(installed.site.clone()),
        data_dir: root.join("plugin-data").join(WebSpec::YT_DLP),
        cache_dir: root.join("cache"),
        sdk_dir: root.join("sdk"),
        settings,
        timeout: EXTRACT_TIMEOUT,
    }));
    YtdlpActive { installed, runner }
}

fn build_claim_index(
    local_plugins: &[LocalPluginEntry],
    ytdlp: Option<&LoadedPlugin>,
    site_plugins: &BTreeMap<String, String>,
) -> Result<ClaimIndex, Error> {
    let mut claims = Vec::with_capacity(local_plugins.len() + usize::from(ytdlp.is_some()));
    if let Some(ytdlp) = ytdlp {
        claims.push(PluginClaims {
            id: ytdlp.manifest.id.clone(),
            rules: ytdlp.rules.clone(),
        });
    }
    for entry in local_plugins {
        claims.push(PluginClaims {
            id: entry.loaded.manifest.id.clone(),
            rules: entry.loaded.rules.clone(),
        });
    }
    ClaimIndex::build(&claims, site_plugins.clone())
        .map_err(|err| Error::InvalidInput(format!("编译认领规则失败：{err}")))
}

/// 查认领的结论：一个 http(s) 网址交给谁。准备流程只依赖这几种。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Claim {
    /// 认领里标为用 DRM 加密的网站：下载不了
    Drm,
    /// 已装的这个插件（编号）认领：交给它解析
    Plugin(String),
    /// 没有插件认领：自己取这个地址
    Nobody,
    /// 没查成：组件尚未安装时为 None；询问 `ask` 规则出错时为原因。照没人认领往下走
    Unknown(Option<String>),
    /// `site_plugin` 不变量违反：直接以 `FailureKind::Plugin` 失败并写明重合主机
    Broken(String),
}

impl super::Shared {
    /// 启动时：随带的 Python 与 QuickJS-NG 要解出来时在后台解。
    pub(super) fn unpack_bundled_on_start(self: &Arc<Self>) {
        let Some(cancel) = lock(&self.web.installing).clone() else {
            return;
        };
        let shared = self.clone();
        self.tracker.spawn(async move {
            let web = &shared.web;
            let components = web.components.as_ref().expect("要解出来即有组件");
            let next = match components.unpack_bundled(&cancel).await {
                Ok(installed) => {
                    let version = installed.version.clone();
                    web.activate_ytdlp(installed);
                    WebState::Ready(version)
                }
                Err(solen_ytdlp::Error::Cancelled) => WebState::Missing,
                Err(error) => WebState::Failed(error.to_string()),
            };
            web.settle(next);
        });
    }

    /// 见 [`Handle::update_web`]，经 `proxy`。
    pub(super) fn start_web_update(
        self: &Arc<Self>,
        version: String,
        proxy: Proxy,
    ) -> Result<(), Error> {
        let web = &self.web;
        let (cancel, before) = web.begin(&self.closed, |state| {
            Ok(WebState::Updating {
                version: version_of(state).ok_or(Error::WebNotReady)?,
                progress: InstallProgress {
                    stage: Stage::Preparing,
                    bytes: 0,
                    total: None,
                },
            })
        })?;
        let current = version_of(&before).expect("begin 核对过装好了");
        let updating = {
            let current = current.clone();
            move |progress| WebState::Updating {
                version: current.clone(),
                progress,
            }
        };
        let shared = self.clone();
        let _entered = self.runtime.enter();
        self.tracker.spawn(async move {
            let web = &shared.web;
            let components = web.components.as_ref().expect("装好了即有组件");
            let state = web.state.clone();
            let updated = components
                .update(
                    &proxy,
                    &version,
                    &|progress| {
                        state.send_replace(updating(progress));
                    },
                    &cancel,
                )
                .await;
            let next = match updated {
                Ok(installed) => {
                    let version = installed.version.clone();
                    web.activate_ytdlp(installed);
                    WebState::Ready(version)
                }
                Err(solen_ytdlp::Error::Cancelled) => before,
                Err(error) => {
                    if error.version_unusable() {
                        *lock(&web.failed_update) = Some((version, error.to_string()));
                    }
                    WebState::UpdateFailed {
                        version: current.clone(),
                        reason: format!("更新失败：{error}"),
                    }
                }
            };
            web.settle(next);
        });
        Ok(())
    }

    /// 经设置里的代理查设置里的渠道上最新的 yt-dlp，与在用的比，另给在用的版本。
    async fn newer_web(&self) -> Result<(Newer, String), String> {
        let installed = lock(&self.web.ytdlp)
            .as_ref()
            .map(|active| active.installed.clone())
            .ok_or_else(|| Error::WebNotReady.to_string())?;
        let settings = self.settings().map_err(|error| error.to_string())?;
        let components = self.web.components.as_ref().expect("装好了即有组件");
        let latest = components
            .latest(
                &settings.proxy,
                settings.web_channel,
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let newer = is_newer(&latest, &installed.version).ok_or_else(|| {
            format!(
                "认不出版本号：渠道上最新的是 {latest}，在用的是 {}",
                installed.version
            )
        })?;
        let found = if !newer {
            Newer::None
        } else if installed.skipped.as_deref() == Some(latest.as_str()) {
            Newer::Skipped(latest)
        } else {
            Newer::Version(latest)
        };
        Ok((found, installed.version))
    }

    /// 等在做的安装、更新或换回做完，最多 [`SETTLE_TIMEOUT`]。
    async fn web_settled(&self) -> Result<WebState, String> {
        let mut state = self.web.state.subscribe();
        tokio::time::timeout(
            SETTLE_TIMEOUT,
            state.wait_for(|state| {
                !matches!(state, WebState::Installing(_) | WebState::Updating { .. })
            }),
        )
        .await
        .map_err(|_| format!("等 yt-dlp 装好超过 {} 分钟", SETTLE_TIMEOUT.as_secs() / 60))
        .map(|settled| settled.expect("持有 Shared 时状态的发送端还在").clone())
    }

    /// 解不出挑战时把 yt-dlp 换成渠道上最新的。
    async fn bring_web_current(self: &Arc<Self>, using: &Arc<YtdlpActive>) -> Retry {
        let swapped = |shared: &Self| {
            lock(&shared.web.ytdlp)
                .clone()
                .filter(|current| !Arc::ptr_eq(current, using))
        };
        let retry = |shared: &Self, unsolved| Retry {
            active: swapped(shared),
            unsolved,
        };
        if let Err(why) = self.web_settled().await {
            return retry(self, Freshness::Unknown(why));
        }
        let (newer, current) = match self.newer_web().await {
            Ok(found) => found,
            Err(why) => return retry(self, Freshness::Unknown(format!("检查更新失败：{why}"))),
        };
        let version = match newer {
            Newer::None => return retry(self, Freshness::Latest(Channel::of(&current))),
            Newer::Skipped(version) => return retry(self, Freshness::Skipped(version)),
            Newer::Version(version) => version,
        };
        let failed = lock(&self.web.failed_update)
            .clone()
            .filter(|(failed, _)| *failed == version);
        if let Some((_, reason)) = failed {
            return retry(
                self,
                Freshness::Unknown(format!("{version} 无法在本机安装：{reason}")),
            );
        }
        let started = self
            .settings()
            .and_then(|settings| self.start_web_update(version.clone(), settings.proxy));
        match started {
            Ok(()) | Err(Error::WebInstalling) => {}
            Err(error) => return retry(self, Freshness::Unknown(error.to_string())),
        }
        let why = match self.web_settled().await {
            Err(why) => why,
            Ok(settled) => match lock(&self.web.ytdlp).clone() {
                Some(current) if current.installed.version == version => {
                    return Retry {
                        active: Some(current),
                        unsolved: Freshness::Latest(Channel::of(&version)),
                    };
                }
                _ => match settled {
                    WebState::UpdateFailed { reason, .. } | WebState::Broken(reason) => reason,
                    _ => format!("未能更换为 {version}"),
                },
            },
        };
        retry(self, Freshness::Unknown(why))
    }
}

impl super::Shared {
    /// 见 [`Handle::install_web`]。
    pub(super) fn install_web(self: &Arc<Self>) -> Result<(), Error> {
        let web = &self.web;
        if web.components.is_none() {
            return Err(Error::WebUnavailable);
        }
        let settings = self.settings()?;
        let (proxy, channel) = (settings.proxy, settings.web_channel);
        let repairing =
            |state: &WebState| !matches!(state, WebState::Missing | WebState::Failed(_));
        let begun = web.begin(&self.closed, |state| {
            if repairing(state)
                && lock(&self.running)
                    .values()
                    .any(|running| matches!(running.control, super::Control::Web(_)))
            {
                return Err(Error::WebInUse);
            }
            Ok(WebState::Installing(InstallProgress {
                stage: Stage::Preparing,
                bytes: 0,
                total: None,
            }))
        });
        let (cancel, before) = match begun {
            Ok(begun) => begun,
            Err(Error::WebInstalling) => return Ok(()),
            Err(error) => return Err(error),
        };
        let repair = repairing(&before);
        let shared = self.clone();
        let _entered = self.runtime.enter();
        self.tracker.spawn(async move {
            let web = &shared.web;
            let components = web.components.as_ref().expect("上面核对过有组件");
            let state = web.state.clone();
            let report = |progress| {
                state.send_replace(WebState::Installing(progress));
            };
            let installed = if repair {
                let old = lock(&web.ytdlp).take();
                web.refresh_claims();
                if let Some(old) = old {
                    state.send_replace(WebState::Installing(InstallProgress {
                        stage: Stage::Waiting,
                        bytes: 0,
                        total: None,
                    }));
                    let waited = tokio::select! {
                        biased;
                        () = cancel.cancelled() => false,
                        () = old.runner.wait_idle() => true,
                    };
                    if !waited {
                        *lock(&web.ytdlp) = Some(old);
                        web.refresh_claims();
                        web.settle(before);
                        return;
                    }
                    old.runner.stop_workers().await;
                }
                let repaired = components.repair(&proxy, channel, &report, &cancel).await;
                if let Err(error) = &repaired {
                    let kept = match components.installed() {
                        Ok(Some(installed)) if !matches!(before, WebState::Broken(_)) => {
                            Some(installed)
                        }
                        Ok(_) | Err(_) => None,
                    };
                    let cancelled = matches!(error, solen_ytdlp::Error::Cancelled);
                    let next = match (kept, &before) {
                        (Some(installed), _) => {
                            let version = installed.version.clone();
                            web.activate_ytdlp(installed);
                            if cancelled {
                                before
                            } else {
                                WebState::UpdateFailed {
                                    version,
                                    reason: format!("重新安装失败：{error}"),
                                }
                            }
                        }
                        (None, _) if cancelled => before,
                        (None, WebState::Broken(_)) => {
                            WebState::Broken(format!("重新安装失败：{error}"))
                        }
                        (None, _) => WebState::Failed(error.to_string()),
                    };
                    web.settle(next);
                    return;
                }
                repaired
            } else {
                components.install(&proxy, channel, &report, &cancel).await
            };
            let next = match installed {
                Ok(installed) => {
                    let version = installed.version.clone();
                    web.activate_ytdlp(installed);
                    WebState::Ready(version)
                }
                Err(solen_ytdlp::Error::Cancelled) => before,
                Err(error) => WebState::Failed(error.to_string()),
            };
            web.settle(next);
        });
        Ok(())
    }

    /// 经声明式认领索引查网址 `url` 的归属（见 [`Claim`]）：仅在命中标有 `ask: true` 的规则时向该插件进程发一次 `claim`
    /// 查询（不联网）。`yt-dlp` 组件未装好且无其他已装插件认领时回 [`Claim::Unknown`]（`None`）。
    pub(super) async fn claim(&self, url: &Url) -> Claim {
        let mut states = self.web.state();
        loop {
            states.borrow_and_update();
            let index = self.web.claim_index();
            let lookup = index
                .lookup(url, |plugin_id, target_url| {
                    let plugin_id = plugin_id.to_owned();
                    let target_url = target_url.clone();
                    async move { self.ask_plugin_claim(&plugin_id, &target_url).await }
                })
                .await;

            match lookup {
                Ok(ClaimDecision::Drm { .. }) => return Claim::Drm,
                Ok(ClaimDecision::Plugin(id)) => return Claim::Plugin(id),
                Ok(ClaimDecision::Nobody) => {
                    let ytdlp_ready = lock(&self.web.ytdlp).is_some();
                    if ytdlp_ready
                        || (self.web.components.is_none() && !self.web.local_plugins.is_empty())
                    {
                        return Claim::Nobody;
                    }
                    return Claim::Unknown(None);
                }
                Err(LookupError::Invariant(violation)) => {
                    return Claim::Broken(violation.to_string());
                }
                Err(LookupError::Ask(PluginError::Replacing)) => {
                    states
                        .changed()
                        .await
                        .expect("持有 Shared 时状态的发送端还在");
                }
                Err(LookupError::Ask(PluginError::Broken(_))) => {
                    return Claim::Unknown(None);
                }
                Err(LookupError::Ask(error)) => {
                    return Claim::Unknown(Some(error.to_string()));
                }
            }
        }
    }

    async fn ask_plugin_claim(
        &self,
        plugin_id: &str,
        url: &Url,
    ) -> Result<ClaimAnswer, PluginError> {
        if plugin_id == WebSpec::YT_DLP {
            let active = lock(&self.web.ytdlp)
                .clone()
                .ok_or(PluginError::Replacing)?;
            return active
                .runner
                .claim(url, &CancellationToken::new())
                .await
                .inspect_err(|err| {
                    if let PluginError::Broken(reason) = err {
                        self.web.broken(&active, reason.clone());
                    }
                });
        }
        let runner = self
            .web
            .runner_for(plugin_id)
            .ok_or_else(|| PluginError::Broken(format!("未找到插件 {plugin_id}")))?;
        runner.claim(url, &CancellationToken::new()).await
    }

    /// 经插件 `plugin_id` 解析网页地址 `url`（带上请求头 `headers` 里的 Cookie，发往网页所在的可注册域名），
    /// 返回媒体格式选项、重定向目标或播放列表条目。
    pub(super) fn resolving(
        self: &Arc<Self>,
        plugin_id: &str,
        url: Url,
        headers: &[(String, String)],
    ) -> Result<impl Future<Output = Result<PluginResolved, PluginError>> + Send + use<>, Error>
    {
        let cookies: Vec<(String, String)> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .cloned()
            .collect();
        for (name, value) in &cookies {
            hs_m3u8_core::check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        super::web_task::check_headers(&cookies)?;
        let headers = cookies.as_slice();
        let settings = self.settings()?;
        let (proxy, preference) = (settings.proxy, settings.web_preference);
        let request = ResolveRequest {
            cookies: super::web_task::cookies(&url, headers),
            url,
            expected_id: None,
        };
        let plugin = plugin_id.to_owned();

        let target = if plugin == WebSpec::YT_DLP {
            let active = lock(&self.web.ytdlp).clone().ok_or(Error::WebNotReady)?;
            ResolveTarget::YtDlp(active)
        } else {
            let runner = self
                .web
                .runner_for(&plugin)
                .ok_or_else(|| Error::InvalidInput(format!("插件 {plugin} 未安装")))?;
            ResolveTarget::Local(runner)
        };

        let shared = self.clone();
        Ok(async move {
            let proxy_url = proxy_url_for(&proxy, &request.url)?;
            match target {
                ResolveTarget::Local(runner) => {
                    let output = runner
                        .resolve(&request, proxy_url.as_ref(), &CancellationToken::new())
                        .await?;
                    Ok(into_plugin_resolved(plugin, output, preference, None))
                }
                ResolveTarget::YtDlp(active) => {
                    let run_once = |act: Arc<YtdlpActive>| {
                        let (shared, request, proxy_url) =
                            (shared.clone(), request.clone(), proxy_url.clone());
                        async move {
                            act.runner
                                .resolve(&request, proxy_url.as_ref(), &CancellationToken::new())
                                .await
                                .inspect_err(|error| {
                                    if let PluginError::Broken(reason) = error {
                                        shared.web.broken(&act, reason.clone());
                                    }
                                })
                        }
                    };
                    let output = run_once(active.clone()).await?;
                    let ResolveOutput::Media(media) = output else {
                        return Ok(into_plugin_resolved(plugin, output, preference, None));
                    };
                    let found = choices(&media, preference);
                    if !media.incomplete {
                        return Ok(PluginResolved::Media(Box::new(Resolved {
                            plugin,
                            media: *media,
                            choices: found,
                            freshness: None,
                        })));
                    }
                    let retry = shared.bring_web_current(&active).await;
                    if let Some(newer) = retry.active {
                        let next_out = run_once(newer).await?;
                        if let ResolveOutput::Media(next_media) = next_out {
                            let next_found = choices(&next_media, preference);
                            let freshness = next_media.incomplete.then_some(retry.unsolved);
                            return Ok(PluginResolved::Media(Box::new(Resolved {
                                plugin,
                                media: *next_media,
                                choices: next_found,
                                freshness,
                            })));
                        }
                        return Ok(into_plugin_resolved(plugin, next_out, preference, None));
                    }
                    Ok(PluginResolved::Media(Box::new(Resolved {
                        plugin,
                        media: *media,
                        choices: found,
                        freshness: Some(retry.unsolved),
                    })))
                }
            }
        })
    }
}

enum ResolveTarget {
    YtDlp(Arc<YtdlpActive>),
    Local(Arc<Runner>),
}

fn into_plugin_resolved(
    plugin: String,
    output: ResolveOutput,
    preference: crate::web::Preference,
    freshness: Option<Freshness>,
) -> PluginResolved {
    match output {
        ResolveOutput::Media(media) => {
            let found = choices(&media, preference);
            PluginResolved::Media(Box::new(Resolved {
                plugin,
                media: *media,
                choices: found,
                freshness,
            }))
        }
        ResolveOutput::Redirect(redirect) => PluginResolved::Redirect(redirect),
        ResolveOutput::Entries(entries) => PluginResolved::Entries(entries),
    }
}

/// 启动后先查一次，之后每隔 `every` 查一次渠道上的 yt-dlp，有更新的（跳过的除外）就换上。
pub(super) async fn keep_web_current(shared: Weak<super::Shared>, every: Duration) {
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        let mut state = strong.web.state.subscribe();
        let ready = matches!(
            *state.borrow_and_update(),
            WebState::Ready(_) | WebState::UpdateFailed { .. }
        );
        let checked = if ready {
            match strong.newer_web().await {
                Ok((Newer::Version(version), _)) => strong
                    .settings()
                    .and_then(|settings| strong.start_web_update(version, settings.proxy))
                    .map(|()| true)
                    .or_else(|error| match error {
                        Error::WebInstalling => Ok(false),
                        Error::Closed => Err(None),
                        error => Err(Some(error.to_string())),
                    }),
                Ok(_) => Ok(true),
                Err(why) => Err(Some(why)),
            }
        } else {
            Ok(false)
        };
        match checked {
            Err(None) => return,
            Err(Some(why)) => {
                strong.web.auto_check.send_replace(Some(why));
            }
            Ok(true) => {
                strong.web.auto_check.send_replace(None);
            }
            Ok(false) => {
                drop(strong);
                let _changed = state.changed().await;
                continue;
            }
        }
        drop(strong);
        tokio::time::sleep(every).await;
    }
}

impl Handle {
    /// 同步判定网址 `url` 是否被当前已装插件认领且非 DRM（不启动子进程，供桌面端剪贴板监听用）。
    pub fn is_claimed(&self, url: &Url) -> bool {
        self.shared.web.claim_index().is_claimed_sync(url)
    }

    /// 记录重合主机模式 `host`（如 `example.com` 或 `*.example.com`）由插件 `plugin` 处理，并立即刷新认领索引。
    pub fn set_site_plugin(&self, host: &str, plugin: &str) -> Result<(), Error> {
        let pattern = solen_plugin::HostPattern::parse(host)
            .map_err(|err| Error::InvalidInput(err.to_string()))?;
        let normalized = pattern.as_pattern_str();
        self.shared
            .write(|tx| crate::store::set_site_plugin(tx, &normalized, plugin))?;
        self.shared
            .web
            .set_site_plugin(normalized, plugin.to_owned());
        Ok(())
    }

    /// 这台机器上有数据目录、读得了的浏览器（见 [`Browser::installed`]）。
    pub fn web_browsers(&self) -> Vec<Browser> {
        Browser::installed()
    }

    /// 经设置里的代理查设置里的渠道上最新的 yt-dlp。
    pub fn check_web_update(
        &self,
    ) -> Result<AbortOnDropHandle<Result<Option<String>, solen_ytdlp::Error>>, Error> {
        let web = &self.shared.web;
        let current = web.version().ok_or(Error::WebNotReady)?;
        let settings = self.settings()?;
        let shared = self.shared.clone();
        Ok(AbortOnDropHandle::new(self.runtime().spawn(async move {
            let components = shared.web.components.as_ref().expect("装好了即有组件");
            let latest = components
                .latest(
                    &settings.proxy,
                    settings.web_channel,
                    &CancellationToken::new(),
                )
                .await?;
            let newer = is_newer(&latest, &current).ok_or_else(|| {
                solen_ytdlp::Error::Index(format!(
                    "认不出版本号：渠道上最新的是 {latest}，在用的是 {current}"
                ))
            })?;
            Ok(newer.then_some(latest))
        })))
    }

    /// 把 yt-dlp 换成 `version`（经设置里的代理），进度与结果见 [`Handle::web_state`]。
    pub fn update_web(&self, version: String) -> Result<(), Error> {
        let proxy = self.settings()?.proxy;
        self.shared.start_web_update(version, proxy)
    }

    /// 换回上一个 yt-dlp 版本（不联网，见 [`Components::rollback`]）。
    pub fn rollback_web(&self) -> Result<(), Error> {
        let web = &self.shared.web;
        let (cancel, before) = web.begin(&self.shared.closed, |state| {
            Ok(WebState::Updating {
                version: version_of(state).ok_or(Error::WebNotReady)?,
                progress: InstallProgress {
                    stage: Stage::Checking,
                    bytes: 0,
                    total: None,
                },
            })
        })?;
        let current = version_of(&before).expect("begin 核对过装好了");
        let shared = self.shared.clone();
        let _entered = self.runtime().enter();
        self.shared.tracker.spawn(async move {
            let web = &shared.web;
            let components = web.components.as_ref().expect("装好了即有组件");
            let next = match components.rollback(&cancel).await {
                Ok(installed) => {
                    let version = installed.version.clone();
                    web.activate_ytdlp(installed);
                    WebState::Ready(version)
                }
                Err(solen_ytdlp::Error::Cancelled) => before,
                Err(error) => WebState::UpdateFailed {
                    version: current,
                    reason: format!("恢复失败：{error}"),
                },
            };
            web.settle(next);
        });
        Ok(())
    }

    /// 可换回的上一个 yt-dlp 版本（见 [`Handle::rollback_web`]）；没装好或没有时为 None。
    pub fn web_previous(&self) -> Option<String> {
        lock(&self.shared.web.ytdlp)
            .as_ref()
            .and_then(|active| active.installed.previous.clone())
    }

    /// 后台最近一次查新的 yt-dlp 没成的原因。
    pub fn web_auto_check(&self) -> watch::Receiver<Option<String>> {
        self.shared.web.auto_check.subscribe()
    }

    /// 网页视频的组件的状态，随安装进度与结果变。
    pub fn web_state(&self) -> watch::Receiver<WebState> {
        self.shared.web.state.subscribe()
    }

    /// 安装网页视频的组件（经设置里的代理），进度与结果见 [`Handle::web_state`]。
    pub fn install_web(&self) -> Result<(), Error> {
        self.shared.install_web()
    }

    /// 取消在做的安装；没在装时什么也不做。
    pub fn cancel_web_install(&self) {
        self.shared.web.cancel_install();
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use super::*;

    /// 没有组件的 [`Web`]，摆上一个在用的 yt-dlp `version`（建 [`Runner`] 不起子进程）。
    fn web_using(version: &str) -> (Web, Arc<YtdlpActive>) {
        let root = std::env::temp_dir().join("solen-web-state");
        let plugin_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/yt-dlp");
        let web = Web::new(
            WebConfig::for_ytdlp(
                root.clone(),
                None,
                Sources::official(),
                None,
                plugin_dir.clone(),
            ),
            Engine::new(NonZeroUsize::new(1).expect("1 不为 0")),
            None,
            BTreeMap::new(),
        )
        .unwrap();
        let active = web.activate_ytdlp(Installed {
            python: root.join("python"),
            quickjs: root.join("qjs"),
            site: root.join("site"),
            version: version.to_owned(),
            previous: None,
            skipped: None,
        });
        web.state.send_replace(WebState::Ready(version.to_owned()));
        (web, active)
    }

    fn updating(state: &WebState) -> Result<WebState, Error> {
        Ok(WebState::Updating {
            version: version_of(state).ok_or(Error::WebNotReady)?,
            progress: InstallProgress {
                stage: Stage::Preparing,
                bytes: 0,
                total: None,
            },
        })
    }

    #[test]
    fn only_one_change_starts_and_none_after_closing() {
        let (web, _) = web_using("1");
        let open = AtomicBool::new(false);
        let (_, before) = web.begin(&open, updating).unwrap();
        assert_eq!(before, WebState::Ready("1".to_owned()));
        assert!(matches!(
            web.begin(&open, updating),
            Err(Error::WebInstalling)
        ));
        web.settle(before);
        let closed = AtomicBool::new(true);
        assert!(matches!(web.begin(&closed, updating), Err(Error::Closed)));
        assert_eq!(*web.state.borrow(), WebState::Ready("1".to_owned()));
    }

    #[test]
    fn a_component_broken_during_an_update_stays_broken_unless_replaced() {
        let open = AtomicBool::new(false);
        for failed in [
            WebState::UpdateFailed {
                version: "1".to_owned(),
                reason: "更新没成".to_owned(),
            },
            WebState::Ready("1".to_owned()),
        ] {
            let (web, active) = web_using("1");
            web.begin(&open, updating).unwrap();
            web.broken(&active, "QuickJS 不在了".to_owned());
            assert!(matches!(*web.state.borrow(), WebState::Updating { .. }));
            web.settle(failed);
            assert_eq!(
                *web.state.borrow(),
                WebState::Broken("QuickJS 不在了".to_owned())
            );
        }
        let (web, active) = web_using("1");
        web.begin(&open, updating).unwrap();
        web.broken(&active, "QuickJS 不在了".to_owned());
        let (_, replaced) = web_using("2");
        *lock(&web.ytdlp) = Some(replaced);
        web.settle(WebState::Ready("2".to_owned()));
        assert_eq!(*web.state.borrow(), WebState::Ready("2".to_owned()));
    }

    #[test]
    fn settling_ready_clears_stale_failures() {
        let open = AtomicBool::new(false);
        let (web, _) = web_using("1");
        web.auto_check.send_replace(Some("连不上 PyPI".to_owned()));
        *lock(&web.failed_update) = Some(("2".to_owned(), "pip 装不上".to_owned()));
        web.begin(&open, updating).unwrap();
        web.settle(WebState::UpdateFailed {
            version: "1".to_owned(),
            reason: "更新没成".to_owned(),
        });
        assert!(web.auto_check.borrow().is_some());
        assert!(lock(&web.failed_update).is_some());
        web.begin(&open, updating).unwrap();
        web.settle(WebState::Ready("3".to_owned()));
        assert_eq!(*web.auto_check.borrow(), None);
        assert_eq!(*lock(&web.failed_update), None);
    }
}
