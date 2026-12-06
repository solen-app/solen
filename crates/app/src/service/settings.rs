//! 读与改设置：各项先都校验过，再在一个事务里写，然后生效。

use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hs_dlx_ytdlp::{Channel, CookieSource};
use hs_m3u8_core::{Proxy, Url};
use rusqlite::Transaction;

use super::{Event, Handle, Shared, lock};
use crate::web::Preference;
use crate::{Error, Seeding, Settings, Theme, store};

/// 要改的一项设置，各项说明见 [`Settings`] 与 [`Handle`] 上改它的方法。
#[derive(Clone)]
pub enum Setting {
    Folder(PathBuf),
    Proxy(Proxy),
    Theme(Theme),
    Seeding(Seeding),
    UploadLimit(Option<NonZeroU32>),
    CheckUpdates(bool),
    TorrentProxy(Option<Url>),
    WebChannel(Channel),
    WebPreference(Preference),
    WebBrowser(Option<CookieSource>),
    ConfirmBeforeStart(bool),
    WebPages(u8),
    ControlEnabled(bool),
    ControlPort(NonZeroU16),
}

impl Setting {
    fn check(&self) -> Result<(), Error> {
        match self {
            Setting::Folder(folder) if !folder.is_absolute() => Err(Error::InvalidInput(format!(
                "保存目录应为绝对路径：{}",
                folder.display()
            ))),
            Setting::Proxy(Proxy::Url(url)) => {
                Proxy::check_url(url).map_err(|error| Error::InvalidInput(error.to_string()))
            }
            Setting::TorrentProxy(Some(url)) => {
                crate::socks::check(url).map_err(Error::InvalidInput)
            }
            Setting::WebPages(pages) if !Settings::WEB_PAGES.contains(pages) => {
                Err(Error::InvalidInput(format!(
                    "内置网页同时开 {} 到 {} 个：{pages}",
                    Settings::WEB_PAGES.start(),
                    Settings::WEB_PAGES.end()
                )))
            }
            _ => Ok(()),
        }
    }

    fn save(&self, tx: &Transaction<'_>) -> Result<(), Error> {
        match self {
            Setting::Folder(folder) => store::set_folder(tx, folder),
            Setting::Proxy(proxy) => store::set_proxy(tx, proxy),
            Setting::Theme(theme) => store::set_theme(tx, *theme),
            Setting::Seeding(seeding) => store::set_seeding(tx, *seeding),
            Setting::UploadLimit(limit) => store::set_upload_limit(tx, *limit),
            Setting::CheckUpdates(check) => store::set_check_updates(tx, *check),
            Setting::TorrentProxy(proxy) => store::set_torrent_proxy(tx, proxy.as_ref()),
            Setting::WebChannel(channel) => store::set_web_channel(tx, *channel),
            Setting::WebPreference(preference) => store::set_web_preference(tx, *preference),
            Setting::WebBrowser(browser) => store::set_web_browser(tx, browser.as_ref()),
            Setting::ConfirmBeforeStart(confirm) => store::set_confirm_before_start(tx, *confirm),
            Setting::WebPages(pages) => store::set_web_pages(tx, *pages),
            Setting::ControlEnabled(enabled) => store::set_control_enabled(tx, *enabled),
            Setting::ControlPort(port) => store::set_control_port(tx, *port),
        }
    }
}

impl Shared {
    fn configure(self: &Arc<Self>, changes: Vec<Setting>) -> Result<(), Error> {
        changes.iter().try_for_each(Setting::check)?;
        {
            let mut store = lock(&self.store);
            self.write_in(&mut store, |tx| {
                changes.iter().try_for_each(|change| change.save(tx))
            })?;
            self.events.send(Event::SettingsChanged);
            for change in &changes {
                if let Setting::WebPages(pages) = change {
                    self.pages.set_limit(usize::from(*pages));
                }
            }
        }
        for change in changes {
            match change {
                Setting::Proxy(_) => self.proxy_changed.notify_one(),
                Setting::Seeding(seeding) => {
                    self.seeding.send_replace(seeding);
                }
                Setting::UploadLimit(limit) => self.bt.set_upload_limit(limit),
                Setting::TorrentProxy(proxy) => {
                    self.bt.set_proxy(proxy);
                    // 重新开始看着（存的与之前相同时也随即再探）：BT 会话已建时随即开始；还没建时等建起时
                    drop(lock(&self.proxy_probe).take());
                    if self.bt.existing().is_some() {
                        self.watch_torrent_proxy();
                    }
                }
                Setting::WebBrowser(browser) => {
                    self.web.set_browser(browser);
                }
                // 用到时读存储里的，或在上面生效了
                Setting::Folder(_)
                | Setting::Theme(_)
                | Setting::CheckUpdates(_)
                | Setting::WebChannel(_)
                | Setting::WebPreference(_)
                | Setting::ConfirmBeforeStart(_)
                | Setting::WebPages(_)
                | Setting::ControlEnabled(_)
                | Setting::ControlPort(_) => {}
            }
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

    /// 记下新建任务默认保存到的目录；不是绝对路径时报 [`Error::InvalidInput`]。
    pub fn set_folder(&self, folder: &Path) -> Result<(), Error> {
        self.configure(vec![Setting::Folder(folder.to_path_buf())])
    }

    /// 记下代理：之后的探测与开始的任务照它，已在运行的任务不变。指定的代理地址用不了（协议不是 http、https、socks4、
    /// socks4a、socks5、socks5h，或没有主机）时报 [`Error::InvalidInput`]。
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

    /// 记下 BT 经的 SOCKS5 代理（None 为直连），BT 会话已建时随即照它连。不是 `socks5://` 或 `socks5h://` 开头、没写
    /// 主机或端口时报 [`Error::InvalidInput`]。
    pub fn set_torrent_proxy(&self, proxy: Option<Url>) -> Result<(), Error> {
        self.configure(vec![Setting::TorrentProxy(proxy)])
    }

    /// 记下网页视频的 yt-dlp 渠道：之后的安装与更新照它。
    pub fn set_web_channel(&self, channel: Channel) -> Result<(), Error> {
        self.configure(vec![Setting::WebChannel(channel)])
    }

    /// 记下网页视频的画质取向：之后的解析照它挑画质选项。
    pub fn set_web_preference(&self, preference: Preference) -> Result<(), Error> {
        self.configure(vec![Setting::WebPreference(preference)])
    }

    /// 记下解析时从哪个浏览器的哪个用户资料读 Cookie（None 为不读）：之后的解析与任务开始、继续照它。用户资料的目录
    /// 不是 UTF-8 时报 [`Error::InvalidInput`]。
    pub fn set_web_browser(&self, browser: Option<CookieSource>) -> Result<(), Error> {
        self.configure(vec![Setting::WebBrowser(browser)])
    }

    /// 记下没有要选的任务开始前要不要先停下确认（见 [`Settings::confirm_before_start`]）：之后开始的准备照它。
    pub fn set_confirm_before_start(&self, confirm: bool) -> Result<(), Error> {
        self.configure(vec![Setting::ConfirmBeforeStart(confirm)])
    }

    /// 记下同时最多开几个内置网页（见 [`Settings::web_pages`]）：调大时排着的随即放行，调小时已开着的不关、等它们
    /// 自己结束。不在 1 到 3 之间时报 [`Error::InvalidInput`]。
    pub fn set_web_pages(&self, pages: u8) -> Result<(), Error> {
        self.configure(vec![Setting::WebPages(pages)])
    }

    /// 记下打开应用时开不开控制协议；开与关由应用做（见 hs-dlx-control）。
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
}
