//! 读与改设置：各项先都校验过，再在一个事务里写，然后生效。

use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hs_m3u8_core::{Proxy, Url};
use rusqlite::Transaction;

use super::{Event, Handle, Shared, lock};
use crate::web::Preference;
use crate::{
    BrowserSettings, CategoryRules, ChecksumMode, DownloadSchedule, DuplicatePolicy, Error,
    Seeding, Settings, StreamPlayerMode, Theme, UpdateMode, store,
};

/// 要改的一项设置，各项说明见 [`Settings`] 与 [`Handle`] 上改它的方法。
#[derive(Clone)]
pub enum Setting {
    Folder(PathBuf),
    Proxy(Proxy),
    Theme(Theme),
    Language(Option<crate::Language>),
    Seeding(Seeding),
    UploadLimit(Option<NonZeroU32>),
    CheckUpdates(bool),
    UpdateMode(UpdateMode),
    TorrentProxy(Option<Url>),
    TorrentPort(Option<u16>),
    DhtBootstrapNodes(Vec<String>),
    WebPreference(Preference),
    MaxHeight(Option<NonZeroU32>),
    ConfirmBeforeStart(bool),
    WebPages(u8),
    ControlEnabled(bool),
    ControlPort(NonZeroU16),
    Aria2Enabled(bool),
    Aria2Port(NonZeroU16),
    McpEnabled(bool),
    McpPort(NonZeroU16),
    McpAllowQuery(bool),
    McpAllowSearch(bool),
    McpAllowCreate(bool),
    McpAllowLan(bool),
    McpStorageGrants(Vec<String>),
    MaxConcurrent(u8),
    DownloadLimit(Option<NonZeroU64>),
    Categorize(bool),
    Categories(CategoryRules),
    OnDuplicate(DuplicatePolicy),
    Checksum(ChecksumMode),
    ClipboardMonitor(bool),
    SystemNotifications(bool),
    Browser(BrowserSettings),
    Schedule(DownloadSchedule),
    StreamPlayer(StreamPlayerMode),
    RequiredAudioLanguages(Vec<String>),
    RequiredSubtitleLanguages(Vec<String>),
}

impl Setting {
    pub(super) fn check(&self) -> Result<(), Error> {
        match self {
            Setting::Folder(folder) if !folder.is_absolute() => {
                Err(Error::RelativeFolder(folder.clone()))
            }
            Setting::Proxy(Proxy::Url(url)) => {
                Proxy::check_url(url).map_err(|error| Error::InvalidInput(error.to_string()))
            }
            Setting::TorrentProxy(Some(url)) => {
                crate::socks::check(url).map_err(Error::InvalidInput)
            }
            Setting::TorrentPort(Some(port)) if !Settings::TORRENT_PORT.contains(port) => {
                Err(Error::TorrentPort(*port))
            }
            Setting::DhtBootstrapNodes(nodes) => {
                crate::settings::normalize_dht_bootstrap_nodes(nodes)?;
                Ok(())
            }
            Setting::WebPages(pages) if !Settings::WEB_PAGES.contains(pages) => {
                Err(Error::WebPages(*pages))
            }
            Setting::MaxConcurrent(count) if !Settings::MAX_CONCURRENT.contains(count) => {
                Err(Error::MaxConcurrent(*count))
            }
            Setting::Categories(rules) => rules.check(),
            Setting::Browser(browser) => {
                browser.normalized()?;
                Ok(())
            }
            Setting::Schedule(schedule) => schedule.check(),
            Setting::RequiredAudioLanguages(langs) | Setting::RequiredSubtitleLanguages(langs) => {
                crate::settings::normalize_track_languages(langs)?;
                Ok(())
            }
            Setting::McpStorageGrants(grants) => {
                crate::settings::normalize_mcp_storage_grants(grants)
                    .map_err(Error::InvalidInput)?;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn save(&self, tx: &Transaction<'_>) -> Result<(), Error> {
        match self {
            Setting::Folder(folder) => store::set_folder(tx, folder),
            Setting::Proxy(proxy) => store::set_proxy(tx, proxy),
            Setting::Language(language) => store::set_language(tx, *language),
            Setting::Theme(theme) => store::set_theme(tx, *theme),
            Setting::Seeding(seeding) => store::set_seeding(tx, *seeding),
            Setting::UploadLimit(limit) => store::set_upload_limit(tx, *limit),
            Setting::CheckUpdates(check) => store::set_check_updates(tx, *check),
            Setting::UpdateMode(mode) => store::set_update_mode(tx, *mode),
            Setting::TorrentProxy(proxy) => store::set_torrent_proxy(tx, proxy.as_ref()),
            Setting::TorrentPort(port) => store::set_torrent_port(tx, *port),
            Setting::DhtBootstrapNodes(nodes) => {
                let normalized = crate::settings::normalize_dht_bootstrap_nodes(nodes)?;
                store::set_dht_bootstrap_nodes(tx, &normalized)
            }
            Setting::WebPreference(preference) => store::set_web_preference(tx, *preference),
            Setting::MaxHeight(max_height) => store::set_max_height(tx, *max_height),
            Setting::ConfirmBeforeStart(confirm) => store::set_confirm_before_start(tx, *confirm),
            Setting::WebPages(pages) => store::set_web_pages(tx, *pages),
            Setting::ControlEnabled(enabled) => store::set_control_enabled(tx, *enabled),
            Setting::ControlPort(port) => store::set_control_port(tx, *port),
            Setting::Aria2Enabled(enabled) => store::set_aria2_enabled(tx, *enabled),
            Setting::Aria2Port(port) => store::set_aria2_port(tx, *port),
            Setting::McpEnabled(enabled) => store::set_mcp_enabled(tx, *enabled),
            Setting::McpPort(port) => store::set_mcp_port(tx, *port),
            Setting::McpAllowQuery(allow) => store::set_mcp_allow_query(tx, *allow),
            Setting::McpAllowSearch(allow) => store::set_mcp_allow_search(tx, *allow),
            Setting::McpAllowCreate(allow) => store::set_mcp_allow_create(tx, *allow),
            Setting::McpAllowLan(allow) => store::set_mcp_allow_lan(tx, *allow),
            Setting::McpStorageGrants(grants) => store::set_mcp_storage_grants(tx, grants),
            Setting::MaxConcurrent(count) => store::set_max_concurrent(tx, *count),
            Setting::DownloadLimit(limit) => store::set_download_limit(tx, *limit),
            Setting::Categorize(enabled) => store::set_categorize(tx, *enabled),
            Setting::Categories(rules) => store::set_categories(tx, rules),
            Setting::OnDuplicate(policy) => store::set_on_duplicate(tx, *policy),
            Setting::Checksum(mode) => store::set_checksum(tx, *mode),
            Setting::ClipboardMonitor(enabled) => store::set_clipboard_monitor(tx, *enabled),
            Setting::SystemNotifications(enabled) => store::set_system_notifications(tx, *enabled),
            Setting::Browser(browser) => store::set_browser_settings(tx, browser),
            Setting::Schedule(schedule) => store::set_schedule(tx, schedule),
            Setting::StreamPlayer(mode) => store::set_stream_player(tx, *mode),
            Setting::RequiredAudioLanguages(langs) => {
                let normalized = crate::settings::normalize_track_languages(langs)?;
                store::set_required_audio_languages(tx, &normalized)
            }
            Setting::RequiredSubtitleLanguages(langs) => {
                let normalized = crate::settings::normalize_track_languages(langs)?;
                store::set_required_subtitle_languages(tx, &normalized)
            }
        }
    }
}

impl Shared {
    fn configure(self: &Arc<Self>, mut changes: Vec<Setting>) -> Result<(), Error> {
        changes.iter().try_for_each(Setting::check)?;
        let mut using_proxy = self.bt.proxy_url().is_some();
        for change in &changes {
            if let Setting::TorrentProxy(proxy) = change {
                using_proxy = proxy.is_some();
            }
        }
        // 修改监听端口前预检端口占用（直连模式）：占用时直接报错，不落库也不影响运行中会话；传入 None 时立即挑新随机端口落库
        for change in &mut changes {
            match change {
                Setting::TorrentPort(Some(port)) => {
                    self.bt.check_listen_port_change(*port, using_proxy)?;
                }
                Setting::TorrentPort(slot @ None) => {
                    *slot = Some(crate::torrent::pick_random_port());
                }
                Setting::DhtBootstrapNodes(nodes) => {
                    *nodes = crate::settings::normalize_dht_bootstrap_nodes(nodes)?;
                }
                _ => {}
            }
        }
        let mut drain_queue = false;
        let mut update_speed = false;
        let mut proxy_runners = Vec::new();
        {
            let mut store = lock(&self.store);
            let new_proxy = changes.iter().rev().find_map(|change| match change {
                Setting::Proxy(proxy) => Some(proxy),
                _ => None,
            });
            let changed = self.write_in(&mut store, |tx| {
                let changed = if let Some(proxy) = new_proxy {
                    store::settings(tx)?.proxy != *proxy
                } else {
                    false
                };
                changes.iter().try_for_each(|change| change.save(tx))?;
                Ok(changed)
            })?;
            // 与存储提交和新 Runner 注册串行。系统代理解析、子进程通信都在锁外进行。
            if let Some(proxy) = new_proxy {
                if changed {
                    self.cancel_inherited_logins();
                }
                for (_, runner) in self.plugins.active_runners() {
                    if runner.is_multiplex() {
                        super::plugins::set_proxy_resolver(&runner, proxy);
                        proxy_runners.push(runner);
                    }
                }
            }
            self.events.send(Event::SettingsChanged);
            for change in &changes {
                match change {
                    Setting::WebPages(pages) => self.pages.set_limit(usize::from(*pages)),
                    Setting::MaxConcurrent(_) => {
                        drain_queue = true;
                        self.schedule_wake.notify_one();
                    }
                    Setting::DownloadLimit(_) => {
                        update_speed = true;
                        self.schedule_wake.notify_one();
                    }
                    Setting::Schedule(_) => {
                        drain_queue = true;
                        update_speed = true;
                        self.schedule_wake.notify_one();
                    }
                    _ => {}
                }
            }
        }
        for runner in proxy_runners {
            self.runtime
                .spawn(async move { runner.refresh_proxy().await });
        }
        for change in changes {
            match change {
                Setting::Proxy(_) => {
                    self.proxy_changed.notify_one();
                    self.plugins.on_proxy_changed();
                }
                Setting::Seeding(seeding) => {
                    self.seeding.send_replace(seeding);
                }
                Setting::Language(language) => {
                    self.language.send_replace(language);
                }
                Setting::UploadLimit(limit) => self.bt.set_upload_limit(limit),
                Setting::TorrentProxy(proxy) => {
                    self.bt.set_proxy(proxy);
                    // 公共 tracker 拉取失败时也可回退经 BT 代理重试
                    self.proxy_changed.notify_one();
                    // 重新开始看着（存的与之前相同时也随即再探）：BT 会话已建时随即开始；还没建时等建起时
                    drop(lock(&self.proxy_probe).take());
                    if self.bt.existing().is_some() {
                        self.watch_torrent_proxy();
                    }
                }
                Setting::TorrentPort(port) => {
                    self.bt.set_listen_port(port);
                }
                Setting::DhtBootstrapNodes(nodes) => {
                    self.bt.set_dht_bootstrap(nodes);
                    // 自定义引导节点改变后，正在监控代理的探测任务换用新列表
                    if self.bt.existing().is_some() && self.bt.proxy_url().is_some() {
                        drop(lock(&self.proxy_probe).take());
                        self.watch_torrent_proxy();
                    }
                }
                // 用到时读存储里的，或在上面生效了
                Setting::Folder(_)
                | Setting::Theme(_)
                | Setting::CheckUpdates(_)
                | Setting::UpdateMode(_)
                | Setting::WebPreference(_)
                | Setting::MaxHeight(_)
                | Setting::ConfirmBeforeStart(_)
                | Setting::WebPages(_)
                | Setting::ControlEnabled(_)
                | Setting::ControlPort(_)
                | Setting::Aria2Enabled(_)
                | Setting::Aria2Port(_)
                | Setting::McpEnabled(_)
                | Setting::McpPort(_)
                | Setting::McpAllowQuery(_)
                | Setting::McpAllowSearch(_)
                | Setting::McpAllowCreate(_)
                | Setting::McpAllowLan(_)
                | Setting::McpStorageGrants(_)
                | Setting::MaxConcurrent(_)
                | Setting::DownloadLimit(_)
                | Setting::Categorize(_)
                | Setting::Categories(_)
                | Setting::OnDuplicate(_)
                | Setting::Checksum(_)
                | Setting::ClipboardMonitor(_)
                | Setting::SystemNotifications(_)
                | Setting::Browser(_)
                | Setting::Schedule(_)
                | Setting::StreamPlayer(_)
                | Setting::RequiredAudioLanguages(_)
                | Setting::RequiredSubtitleLanguages(_) => {}
            }
        }
        if drain_queue {
            self.drain_queue();
        }
        if update_speed {
            self.speed.notify();
        }
        Ok(())
    }
}

impl Handle {
    /// 设置。
    pub fn settings(&self) -> Result<Settings, Error> {
        self.shared.settings()
    }

    /// 一起改几项设置：有一项不合要求或写不进时都不改，报那一项的错（见下面改各项的方法）。
    pub fn configure(&self, changes: Vec<Setting>) -> Result<(), Error> {
        let _entered = self.runtime().enter();
        self.shared.configure(changes)
    }

    /// 记下新建任务默认保存到的目录；不是绝对路径时报 [`Error::RelativeFolder`]。
    pub fn set_folder(&self, folder: &Path) -> Result<(), Error> {
        self.configure(vec![Setting::Folder(folder.to_path_buf())])
    }

    /// 常驻多路复用插件实时更新代理，其他任务在下次启动时使用新设置。
    /// 代理地址缺少主机或协议不是 http、https、socks4、socks4a、socks5、socks5h 时报 [`Error::InvalidInput`]。
    pub fn set_proxy(&self, proxy: &Proxy) -> Result<(), Error> {
        self.configure(vec![Setting::Proxy(proxy.clone())])
    }

    /// 记下外观主题。
    pub fn set_theme(&self, theme: Theme) -> Result<(), Error> {
        self.configure(vec![Setting::Theme(theme)])
    }

    /// 记下做种的设置；在做种的随即照它判停不停。
    pub fn set_seeding(&self, seeding: Seeding) -> Result<(), Error> {
        self.configure(vec![Setting::Seeding(seeding)])
    }

    /// 记下 BT 的上传限速（字节每秒；None 为不限），BT 会话已建时随即照它限。
    pub fn set_upload_limit(&self, limit: Option<NonZeroU32>) -> Result<(), Error> {
        self.configure(vec![Setting::UploadLimit(limit)])
    }

    /// 记下要不要自动检查更新。
    pub fn set_check_updates(&self, check: bool) -> Result<(), Error> {
        self.configure(vec![Setting::CheckUpdates(check)])
    }

    /// 记下三档应用更新策略（自动预下载更新 / 仅提示不自动下载 / 不自动检查）。
    pub fn set_update_mode(&self, mode: UpdateMode) -> Result<(), Error> {
        self.configure(vec![Setting::UpdateMode(mode)])
    }

    /// 记下 BT 经的 SOCKS5 代理（None 为直连），BT 会话已建时随即照它连。不是 `socks5://` 或 `socks5h://` 开头、没写
    /// 主机或端口时报 [`Error::InvalidInput`]。
    pub fn set_torrent_proxy(&self, proxy: Option<Url>) -> Result<(), Error> {
        self.configure(vec![Setting::TorrentProxy(proxy)])
    }

    /// 记下 BT 监听端口（1024–65535；None 表示随机挑选一个空闲端口），对运行中会话即时生效；端口被本机其他程序占用时
    /// 报 [`Error::TorrentPortInUse`]。
    pub fn set_torrent_port(&self, port: Option<u16>) -> Result<(), Error> {
        self.configure(vec![Setting::TorrentPort(port)])
    }

    /// 记下自定义 DHT 引导节点（为空时恢复内置多组引导节点）。
    pub fn set_dht_bootstrap_nodes(&self, nodes: Vec<String>) -> Result<(), Error> {
        self.configure(vec![Setting::DhtBootstrapNodes(nodes)])
    }

    /// 记下画质取向：之后的直链流媒体探测与网页视频解析照它排序与选择。
    pub fn set_web_preference(&self, preference: Preference) -> Result<(), Error> {
        self.configure(vec![Setting::WebPreference(preference)])
    }

    /// 记下画质短边上限（像素，None 为不限）：所有标明分辨率的候选均高于上限时自动回退选最低档。
    pub fn set_max_height(&self, max_height: Option<NonZeroU32>) -> Result<(), Error> {
        self.configure(vec![Setting::MaxHeight(max_height)])
    }

    /// 记下没有要选的任务开始前要不要先停下确认（见 [`Settings::confirm_before_start`]）：之后开始的准备照它。
    pub fn set_confirm_before_start(&self, confirm: bool) -> Result<(), Error> {
        self.configure(vec![Setting::ConfirmBeforeStart(confirm)])
    }

    /// 记下同时最多开几个内置网页（见 [`Settings::web_pages`]）：调大时排着的随即放行，调小时已开着的不关、等它们
    /// 自己结束。不在 1 到 3 之间时报 [`Error::WebPages`]。
    pub fn set_web_pages(&self, pages: u8) -> Result<(), Error> {
        self.configure(vec![Setting::WebPages(pages)])
    }

    /// 记下打开应用时开不开控制协议；开与关由应用做（见 solen-control）。
    pub fn set_control_enabled(&self, enabled: bool) -> Result<(), Error> {
        self.configure(vec![Setting::ControlEnabled(enabled)])
    }

    /// 记下控制协议的端口。
    pub fn set_control_port(&self, port: NonZeroU16) -> Result<(), Error> {
        self.configure(vec![Setting::ControlPort(port)])
    }

    /// 控制协议的令牌；还没生成过时为 None。
    pub fn control_token(&self) -> Result<Option<String>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        store::control_token(&tx)
    }

    /// 记下控制协议的令牌：32 个随机字节的十六进制（小写）。
    pub fn set_control_token(&self, token: &str) -> Result<(), Error> {
        self.shared.write(|tx| store::set_control_token(tx, token))
    }

    /// 开关本机 aria2 JSON-RPC 2.0 兼容层。
    pub fn set_aria2_enabled(&self, enabled: bool) -> Result<(), Error> {
        self.configure(vec![Setting::Aria2Enabled(enabled)])
    }

    /// 设置本机 aria2 JSON-RPC 2.0 监听端口。
    pub fn set_aria2_port(&self, port: NonZeroU16) -> Result<(), Error> {
        self.configure(vec![Setting::Aria2Port(port)])
    }

    /// 读取本机 aria2 JSON-RPC 2.0 鉴权密钥；尚未生成时为 None。
    pub fn aria2_token(&self) -> Result<Option<String>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        store::aria2_token(&tx)
    }

    /// 记下本机 aria2 JSON-RPC 2.0 鉴权密钥（至少 8 字节）。
    pub fn set_aria2_token(&self, token: &str) -> Result<(), Error> {
        self.shared.write(|tx| store::set_aria2_token(tx, token))
    }

    /// 开关本机分权 MCP Server（默认关闭）。
    pub fn set_mcp_enabled(&self, enabled: bool) -> Result<(), Error> {
        self.configure(vec![Setting::McpEnabled(enabled)])
    }

    /// 设置本机分权 MCP Server 监听端口（1024–65535）。
    pub fn set_mcp_port(&self, port: NonZeroU16) -> Result<(), Error> {
        self.configure(vec![Setting::McpPort(port)])
    }

    /// 开关 MCP 分权：查询任务列表、单任务进度与汇总状态（默认关闭）。
    pub fn set_mcp_allow_query(&self, allow: bool) -> Result<(), Error> {
        self.configure(vec![Setting::McpAllowQuery(allow)])
    }

    /// 开关 MCP 分权：调用已启用插件执行搜索、列表、详情与解析（默认关闭）。
    pub fn set_mcp_allow_search(&self, allow: bool) -> Result<(), Error> {
        self.configure(vec![Setting::McpAllowSearch(allow)])
    }

    /// 开关 MCP 分权：创建下载任务（默认关闭）。
    pub fn set_mcp_allow_create(&self, allow: bool) -> Result<(), Error> {
        self.configure(vec![Setting::McpAllowCreate(allow)])
    }

    /// 开关 MCP 创建下载时是否允许访问私有局域网地址（默认关闭；回环与云元数据始终禁止）。
    pub fn set_mcp_allow_lan(&self, allow: bool) -> Result<(), Error> {
        self.configure(vec![Setting::McpAllowLan(allow)])
    }

    /// 更新 MCP 显式授权可访问的私有存储/账号白名单（默认空，仅由桌面端界面用户主动点击确认）。
    pub fn set_mcp_storage_grants(&self, grants: Vec<String>) -> Result<(), Error> {
        self.configure(vec![Setting::McpStorageGrants(grants)])
    }

    /// 读取本机 MCP Server 独立高熵 Bearer 令牌；尚未生成时为 None。
    pub fn mcp_token(&self) -> Result<Option<String>, Error> {
        let mut store = lock(&self.shared.store);
        let tx = store.transaction()?;
        store::mcp_token(&tx)
    }

    /// 记下本机 MCP Server 独立高熵 Bearer 令牌（至少 8 字节；绝不复用主控制协议令牌）。
    pub fn set_mcp_token(&self, token: &str) -> Result<(), Error> {
        self.shared.write(|tx| store::set_mcp_token(tx, token))
    }

    /// 记下同时下载任务数上限（1 到 10）：调大时排队的任务随即按顺序启动，调小时已在下载的不受影响。
    pub fn set_max_concurrent(&self, count: u8) -> Result<(), Error> {
        self.configure(vec![Setting::MaxConcurrent(count)])
    }

    /// 记下全局下载限速（字节每秒；None 为不限），即时生效。
    pub fn set_download_limit(&self, limit: Option<NonZeroU64>) -> Result<(), Error> {
        self.configure(vec![Setting::DownloadLimit(limit)])
    }

    /// 记下是否启用按类型分目录。
    pub fn set_categorize(&self, enabled: bool) -> Result<(), Error> {
        self.configure(vec![Setting::Categorize(enabled)])
    }

    /// 记下按类型分目录规则。
    pub fn set_categories(&self, rules: CategoryRules) -> Result<(), Error> {
        self.configure(vec![Setting::Categories(rules)])
    }

    /// 记下重名文件处理策略。
    pub fn set_on_duplicate(&self, policy: DuplicatePolicy) -> Result<(), Error> {
        self.configure(vec![Setting::OnDuplicate(policy)])
    }

    /// 记下完成后校验模式。
    pub fn set_checksum(&self, mode: ChecksumMode) -> Result<(), Error> {
        self.configure(vec![Setting::Checksum(mode)])
    }

    /// 记下是否启用剪贴板监听。
    pub fn set_clipboard_monitor(&self, enabled: bool) -> Result<(), Error> {
        self.configure(vec![Setting::ClipboardMonitor(enabled)])
    }

    /// 开关后台系统原生通知。
    pub fn set_system_notifications(&self, enabled: bool) -> Result<(), Error> {
        self.configure(vec![Setting::SystemNotifications(enabled)])
    }

    /// 记下浏览器扩展接管规则。
    pub fn set_browser_settings(&self, browser: BrowserSettings) -> Result<(), Error> {
        self.configure(vec![Setting::Browser(browser)])
    }

    /// 记下分时段并发与全局限速计划。
    pub fn set_schedule(&self, schedule: DownloadSchedule) -> Result<(), Error> {
        self.configure(vec![Setting::Schedule(schedule)])
    }

    /// 记下边下边播使用的播放器模式（内置或本机外部播放器）。
    pub fn set_stream_player(&self, mode: StreamPlayerMode) -> Result<(), Error> {
        self.configure(vec![Setting::StreamPlayer(mode)])
    }

    /// 记下点播必选音轨语言列表（为空时不预设必选音轨语言）。
    pub fn set_required_audio_languages(&self, languages: Vec<String>) -> Result<(), Error> {
        self.configure(vec![Setting::RequiredAudioLanguages(languages)])
    }

    /// 记下点播必选字幕语言列表（为空时不预设必选字幕语言）。
    pub fn set_required_subtitle_languages(&self, languages: Vec<String>) -> Result<(), Error> {
        self.configure(vec![Setting::RequiredSubtitleLanguages(languages)])
    }
}
