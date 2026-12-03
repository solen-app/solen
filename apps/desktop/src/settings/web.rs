//! 「网页视频」一组：yt-dlp 的组件（安装、版本与更新）、更新走的渠道、从哪个浏览器读登录信息。

use gpui_kit::{Context, Div, ParentElement as _, Styled as _, Task, div, px};
use hs_dlx_app::WebState;
use hs_dlx_app::ytdlp::{Browser, Channel, CookieSource, InstallProgress, Profile};
use std::path::PathBuf;

use super::{SettingsView, row};
use crate::disk_access;
use crate::format;
use crate::theme;
use crate::widgets::{self, Button, Kind, Toward};

/// 网页视频一组的状态。
pub(super) struct WebSettings {
    /// 组件此刻的状态，随服务里的变
    pub state: WebState,
    pub channel: Channel,
    /// 存着的：解析时从这个浏览器的这个用户资料读 Cookie；None 为不读
    pub browser: Option<CookieSource>,
    /// 点选着的浏览器：存着的，或点了、有多个用户资料、还没选资料的；None 为不读
    pub shown: Option<Browser>,
    /// 点选着的浏览器的用户资料：打开设置页与点浏览器时在后台查，还没查完时为 None
    pub listing: Option<Listing>,
    /// 在后台查 `listing`：释放即取消（又点了别的浏览器时换掉）
    pub listing_task: Option<Task<()>>,
    /// 这台机器上有的浏览器（打开设置页时找）
    pub browsers: Vec<Browser>,
    /// 查到的：有新版时为它，已是最新为 None；没查过时整个为 None，没查成为原因
    pub latest: Option<Result<Option<String>, String>>,
    /// 在查新版：释放即取消
    pub checking: Option<Task<()>>,
    /// 可换回的上一个 yt-dlp 版本：组件的状态变了时重新取
    pub previous: Option<String>,
    /// 最近一次操作没成的原因
    pub error: Option<String>,
    /// 后台最近一次查新版没成的原因（见 [`hs_dlx_app::Handle::web_auto_check`]）
    pub auto_check: Option<String>,
}

impl SettingsView {
    /// 看着组件的状态，变了即重画。
    pub(super) fn watch_web(
        cx: &mut Context<Self>,
        mut states: tokio::sync::watch::Receiver<WebState>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                let open = this.update(cx, |this, cx| {
                    this.web.state = state;
                    this.web.previous = this.tasks.read(cx).service().web_previous();
                    // 换了版本，查到的不再作数
                    this.web.latest = None;
                    cx.notify();
                });
                if open.is_err() {
                    return;
                }
            }
        })
    }

    /// 看着后台查新的 yt-dlp 的结果，变了即重画。
    pub(super) fn watch_web_auto_check(
        cx: &mut Context<Self>,
        mut checks: tokio::sync::watch::Receiver<Option<String>>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while checks.changed().await.is_ok() {
                let check = checks.borrow_and_update().clone();
                let open = this.update(cx, |this, cx| {
                    this.web.auto_check = check;
                    cx.notify();
                });
                if open.is_err() {
                    return;
                }
            }
        })
    }

    fn install_web(&mut self, cx: &mut Context<Self>) {
        self.web.error = self
            .tasks
            .read(cx)
            .service()
            .install_web()
            .err()
            .map(|error| error.to_string());
        cx.notify();
    }

    fn check_web(&mut self, cx: &mut Context<Self>) {
        let handle = match self.tasks.read(cx).service().check_web_update() {
            Ok(handle) => handle,
            Err(error) => {
                self.web.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.web.error = None;
        self.web.checking = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            // 关了时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                this.web.checking = None;
                this.web.latest = Some(match result {
                    Ok(Ok(latest)) => Ok(latest),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(join) => Err(format!("检查时出错：{join}")),
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn update_web(&mut self, version: String, cx: &mut Context<Self>) {
        self.web.error = self
            .tasks
            .read(cx)
            .service()
            .update_web(version)
            .err()
            .map(|error| error.to_string());
        cx.notify();
    }

    fn rollback_web(&mut self, cx: &mut Context<Self>) {
        self.web.error = self
            .tasks
            .read(cx)
            .service()
            .rollback_web()
            .err()
            .map(|error| error.to_string());
        cx.notify();
    }

    fn pick_channel(&mut self, channel: Channel, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_web_channel(channel) {
            Ok(()) => {
                self.web.channel = channel;
                self.web.latest = None;
                self.web.error = None;
            }
            Err(error) => self.web.error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// 组件一行：没装时安装，在装时为在下哪一样与进度，装好了为版本与查新版、更新。
    pub(super) fn render_web_components(&self, cx: &mut Context<Self>) -> Div {
        let line = div().flex().items_center().gap(px(8.));
        let state = match &self.web.state {
            WebState::Unavailable => {
                line.child(widgets::field("此平台不支持解析网页视频").flex_1())
            }
            WebState::Missing | WebState::Failed(_) => {
                line.child(widgets::field("未安装").flex_1()).child(
                    Button::new("web-install", "安装", Kind::Secondary)
                        .on_click(cx.listener(|this, _, _, cx| this.install_web(cx))),
                )
            }
            WebState::Installing(progress) => {
                installing(line, format::web_install(progress), progress, cx)
            }
            // 在用的照常能解析：只显示在换到哪一步，取消即照旧用它
            WebState::Updating { version, progress } => installing(
                line,
                format!(
                    "yt-dlp {version} · 正在更换版本：{}",
                    format::web_install(progress)
                ),
                progress,
                cx,
            ),
            WebState::Broken(_) => line.child(widgets::field("无法运行").flex_1()).child(
                Button::new("web-install", "重新安装", Kind::Secondary)
                    .on_click(cx.listener(|this, _, _, cx| this.install_web(cx))),
            ),
            WebState::Ready(version) | WebState::UpdateFailed { version, .. } => {
                let line = line.child(widgets::field(format!("yt-dlp {version}")).flex_1());
                match (&self.web.latest, &self.web.checking) {
                    (_, Some(_)) => line.child(widgets::caption("正在检查…")),
                    (Some(Ok(Some(latest))), None) => {
                        let latest = latest.clone();
                        line.child(
                            Button::new("web-update", format!("更新到 {latest}"), Kind::Secondary)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update_web(latest.clone(), cx)
                                })),
                        )
                    }
                    (Some(Ok(None)), None) => line.child(widgets::caption("已是最新")),
                    (None | Some(Err(_)), None) => line.child(
                        Button::new("web-check", "检查更新", Kind::Text)
                            .on_click(cx.listener(|this, _, _, cx| this.check_web(cx))),
                    ),
                }
                // 新版出了问题时换回更新前的
                .children(self.web.previous.clone().map(|previous| {
                    Button::new("web-rollback", format!("恢复到 {previous}"), Kind::Text)
                        .on_click(cx.listener(|this, _, _, cx| this.rollback_web(cx)))
                }))
                // 文件坏了而进程还起得来时解析报错，没有别的办法认出：由用户重装
                .child(
                    Button::new("web-reinstall", "重新安装", Kind::Text)
                        .on_click(cx.listener(|this, _, _, cx| this.install_web(cx))),
                )
            }
        };
        let failed = match (&self.web.state, &self.web.latest) {
            (WebState::Failed(reason), _) => Some(format!("上次安装失败：{reason}")),
            (WebState::Broken(reason), _) => Some(format!("组件无法运行，需要重新安装：{reason}")),
            (WebState::UpdateFailed { reason, .. }, _) => Some(format!("上次{reason}")),
            (_, Some(Err(reason))) => Some(format!("检查失败：{reason}")),
            _ => None,
        };
        let auto_check = self
            .web
            .auto_check
            .as_ref()
            .map(|reason| format!("自动检查更新失败：{reason}"));
        row(
            "组件",
            Some("yt-dlp 约 11 MB，安装后自动更新；恢复到上一版后，不再自动安装被替换的版本"),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(state)
                .children(failed.map(widgets::error_text))
                .children(auto_check.map(widgets::error_text))
                .children(self.web.error.clone().map(widgets::error_text)),
        )
    }

    /// 渠道一行：稳定版与每日构建。
    pub(super) fn render_web_channel(&self, cx: &mut Context<Self>) -> Div {
        let chip =
            |id: &'static str, label: &'static str, value: Channel, cx: &mut Context<Self>| {
                widgets::chip(
                    id,
                    label,
                    self.web.channel == value,
                    Toward::Right,
                    cx.listener(move |this, _, _, cx| this.pick_channel(value, cx)),
                )
            };
        row(
            "更新渠道",
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(chip("web-stable", "稳定版", Channel::Stable, cx))
                        .child(chip("web-nightly", "每日构建", Channel::Nightly, cx)),
                )
                .child(widgets::caption(
                    "稳定版约每月更新一次，网站改版后的修复先进入每日构建；切换渠道不会降级",
                )),
        )
    }

    /// 点了一个浏览器（None 为不读，随即存下）：查完它的用户资料后，没有用户资料之分或只有一个资料的存下；有多个的
    /// 等选了资料再存（见 [`SettingsView::pick_profile`]），已存着它的照旧；读不了它的数据或列不出资料的不存。
    fn pick_browser(&mut self, browser: Option<Browser>, cx: &mut Context<Self>) {
        self.web.shown = browser;
        self.web.listing = None;
        self.web.listing_task = browser.map(|browser| Self::list_profiles(browser, true, cx));
        if browser.is_none() {
            self.save_browser(None, cx);
        }
        cx.notify();
    }

    /// 在后台查 `browser` 的用户资料，查完放进 [`WebSettings::listing`]；`save` 时没有或只有一个资料的随即存下。
    pub(super) fn list_profiles(browser: Browser, save: bool, cx: &mut Context<Self>) -> Task<()> {
        let listing = cx
            .background_executor()
            .spawn(async move { Listing::of(browser) });
        cx.spawn(async move |this, cx| {
            let listing = listing.await;
            // 设置页关了时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                if save
                    && let Listing::Profiles(profiles) = &listing
                    && profiles.len() <= 1
                {
                    let profile = profiles.first().map(|profile| profile.dir.clone());
                    this.save_browser(Some(CookieSource { browser, profile }), cx);
                }
                this.web.listing = Some(listing);
                cx.notify();
            });
        })
    }

    /// 选了点选着的浏览器的用户资料 `dir`：存下。
    fn pick_profile(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if let Some(browser) = self.web.shown {
            self.save_browser(
                Some(CookieSource {
                    browser,
                    profile: Some(dir),
                }),
                cx,
            );
        }
        cx.notify();
    }

    fn save_browser(&mut self, source: Option<CookieSource>, cx: &mut Context<Self>) {
        match self
            .tasks
            .read(cx)
            .service()
            .set_web_browser(source.clone())
        {
            Ok(()) => {
                self.web.browser = source;
                self.web.error = None;
                self.tasks
                    .update(cx, |tasks, cx| tasks.check_cookie_access(cx));
            }
            Err(error) => self.web.error = Some(error.to_string()),
        }
    }

    /// 登录信息一行：不读，或这台机器上有的浏览器之一（存着的不在其中时也列出）。
    pub(super) fn render_web_browser(&self, cx: &mut Context<Self>) -> Div {
        let mut choices: Vec<Option<Browser>> = vec![None];
        choices.extend(self.web.browsers.iter().copied().map(Some));
        if let Some(saved) = self.web.browser.as_ref().map(|source| source.browser)
            && !self.web.browsers.contains(&saved)
        {
            choices.push(Some(saved));
        }
        let chips = choices.into_iter().map(|choice| {
            let (id, label) = match choice {
                None => ("web-browser-none".to_owned(), "不使用"),
                Some(browser) => (format!("web-browser-{}", browser.code()), browser.label()),
            };
            widgets::chip(
                id,
                label,
                self.web.shown == choice,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.pick_browser(choice, cx)),
            )
        });
        let platform = if cfg!(target_os = "macos") {
            "读取 Chrome、Edge 等时，需要在系统的钥匙串提示中选择「允许」；Safari 需要在「系统设置 → 隐私与安全性 → 完全磁盘访问权限」中打开 hs-dlx"
        } else if cfg!(windows) {
            "Chrome、Edge、Brave 的 Cookie 由浏览器加密，无法读取，未列出"
        } else {
            "读取 Chrome 等的 Cookie 时，系统密钥环（GNOME 密钥环或 KWallet）需要已解锁"
        };
        row(
            "登录信息",
            Some("解析时读取所选浏览器的 Cookie；用账号下载 YouTube 可能导致账号被暂时或永久封禁"),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                .children(self.render_listing(cx))
                .child(widgets::caption(platform)),
        )
    }

    /// 点选着的浏览器的用户资料：读不了它的数据时是怎么开权限（开了、重开后要回来再点它），列不出时是原因；有多个、
    /// 或存着的资料已不在时逐个列出供选，还没选时写明选了才生效与现在生效的是哪个。没有或只有一个（且是存着的）时没有
    /// 这一块。
    fn render_listing(&self, cx: &mut Context<Self>) -> Option<Div> {
        let browser = self.web.shown?;
        let profiles = match self.web.listing.as_ref()? {
            Listing::Denied => {
                return Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(disk_access::card(browser))
                        .child(widgets::caption(format!(
                            "重新打开应用后再选择 {}（当前{}）",
                            browser.label(),
                            self.in_effect()
                        ))),
                );
            }
            Listing::Failed(reason) => return Some(widgets::error_text(reason.clone())),
            Listing::Profiles(profiles) => profiles,
        };
        let saved = self
            .web
            .browser
            .as_ref()
            .filter(|source| source.browser == browser)
            .and_then(|source| source.profile.as_ref());
        let gone = saved.filter(|dir| !profiles.iter().any(|profile| &profile.dir == *dir));
        if profiles.len() <= 1 && gone.is_none() {
            return None;
        }
        let chips = profiles.iter().enumerate().map(|(index, profile)| {
            let label = match &profile.account {
                Some(account) => format!("{} · {account}", profile.name),
                None => profile.name.clone(),
            };
            let dir = profile.dir.clone();
            widgets::chip(
                format!("web-profile-{index}"),
                label,
                saved == Some(&profile.dir),
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.pick_profile(dir.clone(), cx)),
            )
        });
        let hint = match (gone, saved) {
            (Some(dir), _) => Some(format!(
                "所选的用户资料 {} 已不存在，请重新选择",
                dir.display()
            )),
            (None, Some(_)) => None,
            (None, None) => Some(format!(
                "{} 有多个用户资料，请选择已登录目标网站的一个（当前{}）",
                browser.label(),
                self.in_effect()
            )),
        };
        let hint = hint.map(widgets::caption);
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .children(hint)
                .child(div().flex().flex_wrap().gap(px(8.)).children(chips)),
        )
    }

    /// 现在生效的读法，接在「当前」后面：不使用，或使用哪个浏览器的哪个用户资料。
    fn in_effect(&self) -> String {
        match &self.web.browser {
            None => "不使用".to_owned(),
            Some(CookieSource {
                browser,
                profile: None,
            }) => format!("使用 {}", browser.label()),
            Some(CookieSource {
                browser,
                profile: Some(dir),
            }) => format!(
                "使用 {} 的 {}",
                browser.label(),
                dir.file_name().map_or_else(
                    || dir.display().to_string(),
                    |name| name.to_string_lossy().into_owned()
                )
            ),
        }
    }
}

/// 点选着的浏览器的用户资料查到的样子。
pub(super) enum Listing {
    /// 本进程没有权限读它的数据（见 [`Browser::access`]）
    Denied,
    /// 它的用户资料（见 [`Browser::profiles`]）
    Profiles(Vec<Profile>),
    /// 列不出的原因
    Failed(String),
}

impl Listing {
    /// 现查 `browser`：先看读不读得了它的数据，再列用户资料。要读盘，不在界面线程上调。
    fn of(browser: Browser) -> Listing {
        if browser.access().is_err() {
            return Listing::Denied;
        }
        match browser.profiles() {
            Ok(profiles) => Listing::Profiles(profiles),
            Err(reason) => Listing::Failed(reason),
        }
    }
}

/// 在装或在换版本的一行：步骤、`label` 与「取消」（取消即照原来的）。
fn installing(
    line: Div,
    label: String,
    progress: &InstallProgress,
    cx: &mut Context<SettingsView>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(widgets::steps(
            format::web_install_steps(progress),
            theme::accent(),
        ))
        .child(line.child(widgets::field(label).flex_1()).child(
            Button::new("web-cancel-install", "取消", Kind::Text).on_click(cx.listener(
                |this, _, _, cx| {
                    this.tasks.read(cx).service().cancel_web_install();
                },
            )),
        ))
}
