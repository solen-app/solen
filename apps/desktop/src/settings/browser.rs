//! 设置 · 浏览器扩展（稿 E2，0.7.0.md 第 5.1 节）：
//! - 上部状态面板：按本机已安装浏览器（Chrome、Edge、Firefox）逐行展示 Native Messaging 注册状态与最近一次扩展连接；
//! - 下部接管规则：自动接管开关、最小大小（默认 2 MB）、接管的文件类型（可恢复默认）、不接管的网站（可增删芯片）；
//! - 底部两行提示：按住 Option / Alt 临时交给浏览器；私密窗口的下载不保存登录信息。

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use solen_app::{
    BrowserKind, BrowserRegistration, BrowserSettings, BrowserStatus, MIN_EXTENSION_VERSION,
    RegistrationIssue, Settings,
};

use super::{SettingsView, row};
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size, Toward};

/// 「浏览器扩展」一组在设置页中的编辑状态。
pub(super) struct BrowserExtensionSettings {
    pub rules: BrowserSettings,
    pub min_size_input: Entity<InputState>,
    pub extensions_input: Entity<InputState>,
    pub editing_extensions: bool,
    pub adding_site: bool,
    pub site_input: Entity<InputState>,
    pub min_size_error: Option<String>,
    pub extensions_error: Option<String>,
    pub site_error: Option<String>,
    pub action_error: Option<String>,
    _min_size_sub: Subscription,
    _ext_sub: Subscription,
    _site_sub: Subscription,
}

impl BrowserExtensionSettings {
    pub fn new(settings: &Settings, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let rules = settings.browser.clone();
        let min_mb = format_min_size_mb(rules.min_size_bytes);
        let min_size_input =
            cx.new(|cx| crate::i18n::input(window, cx, || "2").default_value(min_mb));
        let _min_size_sub = cx.subscribe_in(
            &min_size_input,
            window,
            |this: &mut SettingsView, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.save_browser_min_size(cx);
                }
                InputEvent::Change => {
                    this.browser.min_size_error = None;
                    cx.notify();
                }
                InputEvent::Focus => {}
            },
        );
        let ext_text = rules.extensions.join(" ");
        let extensions_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "空格分隔扩展名，留空表示不限类型",
                    "空格分隔副檔名，留空表示不限類型",
                    "Space-separated extensions (empty for all)"
                )
            })
            .default_value(ext_text)
        });
        let _ext_sub = cx.subscribe_in(
            &extensions_input,
            window,
            |this: &mut SettingsView, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.save_browser_extensions(cx);
                }
                InputEvent::Change => {
                    this.browser.extensions_error = None;
                    cx.notify();
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        let site_input = cx.new(|cx| crate::i18n::input(window, cx, || "docs.google.com"));
        let _site_sub = cx.subscribe_in(
            &site_input,
            window,
            |this: &mut SettingsView, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.commit_add_excluded_site(window, cx);
                }
                InputEvent::Change => {
                    this.browser.site_error = None;
                    cx.notify();
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        BrowserExtensionSettings {
            rules,
            min_size_input,
            extensions_input,
            editing_extensions: false,
            adding_site: false,
            site_input,
            min_size_error: None,
            extensions_error: None,
            site_error: None,
            action_error: None,
            _min_size_sub,
            _ext_sub,
            _site_sub,
        }
    }

    pub fn follow(
        &mut self,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) {
        if self.rules == settings.browser {
            return;
        }
        self.rules = settings.browser.clone();
        let min_mb = format_min_size_mb(self.rules.min_size_bytes);
        self.min_size_input
            .update(cx, |input, cx| input.set_value(min_mb, window, cx));
        let ext_text = self.rules.extensions.join(" ");
        self.extensions_input
            .update(cx, |input, cx| input.set_value(ext_text, window, cx));
        self.min_size_error = None;
        self.extensions_error = None;
        self.site_error = None;
    }
}

impl SettingsView {
    fn save_browser_rules(
        &mut self,
        rules: BrowserSettings,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let result = self.tasks.update(cx, |tasks, cx| {
            tasks.set_browser_settings(rules.clone(), cx)
        });
        if result.is_ok() {
            self.browser.rules = rules;
        }
        cx.notify();
        result
    }

    fn set_browser_auto_takeover(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut next = self.browser.rules.clone();
        next.auto_takeover = enabled;
        match self.save_browser_rules(next, cx) {
            Ok(()) => self.browser.action_error = None,
            Err(error) => self.browser.action_error = Some(error),
        }
        cx.notify();
    }

    fn save_browser_min_size(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .browser
            .min_size_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let parsed = if raw.is_empty() {
            Ok(0u64)
        } else {
            raw.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 100_000.0)
                .map(|mb| (mb * 1_000_000.0).round() as u64)
                .ok_or_else(|| {
                    tr!(
                        "最小大小请填写不小于 0 的数字（单位 MB）",
                        "最小大小請填寫不小於 0 的數字（單位 MB）",
                        "Enter a number of 0 or greater (in MB)"
                    )
                    .to_owned()
                })
        };
        match parsed {
            Ok(bytes) => {
                if bytes == self.browser.rules.min_size_bytes {
                    self.browser.min_size_error = None;
                    cx.notify();
                    return;
                }
                let mut next = self.browser.rules.clone();
                next.min_size_bytes = bytes;
                match self.save_browser_rules(next, cx) {
                    Ok(()) => self.browser.min_size_error = None,
                    Err(error) => self.browser.min_size_error = Some(error),
                }
                cx.notify();
            }
            Err(reason) => {
                self.browser.min_size_error = Some(reason);
                cx.notify();
            }
        }
    }

    fn save_browser_extensions(&mut self, cx: &mut Context<Self>) {
        let raw = self.browser.extensions_input.read(cx).value().to_string();
        match solen_app::parse_browser_extensions(&raw) {
            Ok(exts) => {
                self.browser.editing_extensions = false;
                if exts == self.browser.rules.extensions {
                    self.browser.extensions_error = None;
                    cx.notify();
                    return;
                }
                let mut next = self.browser.rules.clone();
                next.extensions = exts;
                match self.save_browser_rules(next, cx) {
                    Ok(()) => self.browser.extensions_error = None,
                    Err(error) => self.browser.extensions_error = Some(error),
                }
                cx.notify();
            }
            Err(error) => {
                self.browser.extensions_error = Some(crate::i18n::error(&error));
                cx.notify();
            }
        }
    }

    fn reset_browser_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let defaults = BrowserSettings::default_extensions();
        let text = defaults.join(" ");
        self.browser.editing_extensions = false;
        self.browser
            .extensions_input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        let mut next = self.browser.rules.clone();
        next.extensions = defaults;
        match self.save_browser_rules(next, cx) {
            Ok(()) => self.browser.extensions_error = None,
            Err(error) => self.browser.extensions_error = Some(error),
        }
        cx.notify();
    }

    fn start_edit_browser_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.browser.editing_extensions = true;
        self.browser.extensions_error = None;
        let text = self.browser.rules.extensions.join(" ");
        self.browser.extensions_input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn start_add_excluded_site(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.browser.adding_site = true;
        self.browser.site_error = None;
        self.browser.site_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn commit_add_excluded_site(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.browser.site_input.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            self.browser.adding_site = false;
            self.browser.site_error = None;
            cx.notify();
            return;
        }
        match solen_app::parse_site_host(&raw) {
            Ok(host) => {
                let mut next = self.browser.rules.clone();
                if !next.excluded_sites.contains(&host) {
                    next.excluded_sites.push(host);
                }
                self.browser.adding_site = false;
                self.browser
                    .site_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                match self.save_browser_rules(next, cx) {
                    Ok(()) => self.browser.site_error = None,
                    Err(error) => self.browser.site_error = Some(error),
                }
                cx.notify();
            }
            Err(error) => {
                self.browser.site_error = Some(crate::i18n::error(&error));
                cx.notify();
            }
        }
    }

    fn remove_excluded_site(&mut self, host: String, cx: &mut Context<Self>) {
        let mut next = self.browser.rules.clone();
        next.excluded_sites.retain(|item| item != &host);
        match self.save_browser_rules(next, cx) {
            Ok(()) => self.browser.site_error = None,
            Err(error) => self.browser.site_error = Some(error),
        }
        cx.notify();
    }

    fn reregister_browser(&mut self, browser: BrowserKind, cx: &mut Context<Self>) {
        let result = self
            .tasks
            .update(cx, |tasks, cx| tasks.register_browser_host(browser, cx));
        match result {
            Ok(()) => self.browser.action_error = None,
            Err(reason) => self.browser.action_error = Some(reason),
        }
        cx.notify();
    }

    fn open_extension_store(&mut self, browser: BrowserKind, cx: &mut Context<Self>) {
        cx.open_url(browser.store_url());
    }

    fn open_safari_extension_settings(&mut self, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            match solen_macos::open_safari_extension_preferences() {
                Ok(()) => self.browser.action_error = None,
                Err(reason) => self.browser.action_error = Some(reason),
            }
            cx.notify();
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.open_extension_store(BrowserKind::Safari, cx);
        }
    }

    /// 渲染「浏览器扩展」整页各行（稿 E2）。
    pub(super) fn render_browser(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let statuses = self.tasks.read(cx).browser_statuses().to_vec();
        let status_panel = self.render_browser_status_panel(&statuses, cx);
        let auto_takeover_row = self.render_browser_auto_takeover(cx);
        let min_size_row = self.render_browser_min_size(cx);
        let extensions_row = self.render_browser_extensions_row(cx);
        let excluded_row = self.render_browser_excluded_sites(cx);
        let memory_cookies_row = self.render_browser_memory_cookie_sites(cx);
        let footer = self.render_browser_footer();
        let mut rows = vec![
            status_panel,
            auto_takeover_row,
            min_size_row,
            extensions_row,
            excluded_row,
        ];
        if let Some(cookie_row) = memory_cookies_row {
            rows.push(cookie_row);
        }
        rows.push(footer);
        rows
    }

    fn render_browser_memory_cookie_sites(&self, cx: &mut Context<Self>) -> Option<Div> {
        let sites = self.tasks.read(cx).active_extension_cookie_sites();
        if sites.is_empty() {
            return None;
        }
        let chips: Vec<Div> = sites
            .iter()
            .enumerate()
            .map(|(index, site)| {
                let site_for_remove = site.clone();
                div()
                    .h(px(26.))
                    .pl(px(10.))
                    .pr(px(4.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::alpha(theme::ink(), 0.03))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::ink())
                            .child(site.clone()),
                    )
                    .child(
                        div()
                            .id(("browser-cookie-site-clear", index))
                            .w(px(18.))
                            .h(px(18.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(theme::ink_3())
                            .hover(|style| {
                                style
                                    .bg(theme::alpha(theme::ink(), 0.08))
                                    .text_color(theme::ink())
                            })
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.tasks.update(cx, |tasks, cx| {
                                    tasks.clear_extension_cookies(Some(&site_for_remove), cx);
                                });
                                cx.notify();
                            })),
                    )
            })
            .collect();
        let clear_all = Button::new(
            "browser-clear-all-memory-cookies",
            tr!("全部清除", "全部清除", "Clear all"),
            Kind::Text,
        )
        .size(Size::Small)
        .on_click(cx.listener(|this, _, _, cx| {
            this.tasks
                .update(cx, |tasks, cx| tasks.clear_extension_cookies(None, cx));
            cx.notify();
        }));
        let body = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(div().flex().flex_wrap().gap(px(6.)).children(chips))
            .child(div().flex().justify_start().child(clear_all));
        Some(row(
            tr!(
                "本会话已加载的站点登录",
                "本工作階段已載入的網站登入",
                "Loaded site sign-ins (session)"
            ),
            Some(tr!(
                "仅驻留内存，关闭 Solen 后自动清除；持久化站点授权可在浏览器扩展弹窗中撤销",
                "僅駐留記憶體，關閉 Solen 後自動清除；持久化網站授權可在瀏覽器擴充功能彈窗中撤銷",
                "Kept in memory only and cleared on quit. Revoke remembered site approvals in the browser extension popup."
            )),
            body,
        ))
    }

    fn render_browser_status_panel(
        &self,
        statuses: &[BrowserStatus],
        cx: &mut Context<Self>,
    ) -> Div {
        let rows: Vec<Div> = if statuses.is_empty() {
            vec![
                div()
                    .h(px(52.))
                    .px(px(14.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(div().text_size(px(13.)).text_color(theme::ink_2()).child(
                        if cfg!(target_os = "macos") {
                            tr!(
                                "未检测到已安装的浏览器（支持 Chrome、Edge、Firefox、Safari）",
                                "未偵測到已安裝的瀏覽器（支援 Chrome、Edge、Firefox、Safari）",
                                "No supported browsers detected (Chrome, Edge, Firefox, Safari)"
                            )
                        } else {
                            tr!(
                                "未检测到已安装的浏览器（支持 Chrome、Edge、Firefox）",
                                "未偵測到已安裝的瀏覽器（支援 Chrome、Edge、Firefox）",
                                "No supported browsers detected (Chrome, Edge, Firefox)"
                            )
                        },
                    ))
                    .child(
                        Button::new(
                            "browser-redetect",
                            tr!("重新检测", "重新偵測", "Check again"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tasks
                                .update(cx, |tasks, cx| tasks.refresh_browser_statuses(cx));
                            cx.notify();
                        })),
                    ),
            ]
        } else {
            statuses
                .iter()
                .enumerate()
                .map(|(index, status)| self.render_browser_row(index, status, cx))
                .collect()
        };
        let panel = div()
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::alpha(theme::ink(), 0.02))
            .overflow_hidden()
            .children(rows);
        div()
            .py(px(16.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(panel)
            .children(
                self.browser
                    .action_error
                    .as_ref()
                    .map(|err| widgets::error_text(err.clone())),
            )
    }

    fn render_browser_row(
        &self,
        index: usize,
        status: &BrowserStatus,
        cx: &mut Context<Self>,
    ) -> Div {
        let browser = status.browser;
        let (dot_color, text_color, status_text, action_btn) = if let Some(conn) =
            &status.connection
        {
            if status.version_outdated {
                (
                    theme::warn(),
                    theme::warn(),
                    tr_format!(
                        "扩展版本过旧（{}），需要 {} 以上",
                        "擴充功能版本過舊（{}），需要 {} 以上",
                        "Extension version {} is outdated · {} or newer required",
                        conn.version,
                        MIN_EXTENSION_VERSION
                    ),
                    Some(
                        Button::new(
                            ("browser-install", index),
                            tr!("安装扩展", "安裝擴充功能", "Install extension"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_extension_store(browser, cx);
                        })),
                    ),
                )
            } else {
                let time = format_recent_clock(conn.last_seen);
                let label = if browser == BrowserKind::Safari {
                    tr_format!(
                        "已连接 · 扩展 {} · 右键菜单与网页媒体投递就绪 · 最近 {}",
                        "已連線 · 擴充功能 {} · 右鍵選單與網頁媒體投遞就緒 · 最近 {}",
                        "Connected · Extension {} · Context menus & page media ready · Last seen {}",
                        conn.version,
                        time
                    )
                } else if conn.site_cookies {
                    tr_format!(
                        "已连接 · 扩展 {} · 支持站点登录授权 · 最近 {}",
                        "已連線 · 擴充功能 {} · 支援網站登入授權 · 最近 {}",
                        "Connected · Extension {} · Site sign-in ready · Last seen {}",
                        conn.version,
                        time
                    )
                } else {
                    tr_format!(
                        "已连接 · 扩展 {} · 最近 {}",
                        "已連線 · 擴充功能 {} · 最近 {}",
                        "Connected · Extension {} · Last seen {}",
                        conn.version,
                        time
                    )
                };
                let safari_btn = (browser == BrowserKind::Safari).then(|| {
                    Button::new(
                        ("browser-safari-prefs", index),
                        tr!(
                            "打开 Safari 扩展设置",
                            "開啟 Safari 擴充功能設定",
                            "Safari extension settings"
                        ),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_safari_extension_settings(cx);
                    }))
                });
                (theme::accent(), theme::ink_2(), label, safari_btn)
            }
        } else if browser == BrowserKind::Safari {
            match &status.registration {
                BrowserRegistration::Registered => (
                    theme::ink_3(),
                    theme::ink_2(),
                    tr!(
                        "内置于 Solen.app · 请在「Safari → 设置 → 扩展」中勾选启用 Solen",
                        "內建於 Solen.app · 請在「Safari → 設定 → 擴充功能」中勾選啟用 Solen",
                        "Bundled in Solen.app · Enable Solen in Safari → Settings → Extensions"
                    )
                    .to_owned(),
                    Some(
                        Button::new(
                            ("browser-safari-prefs", index),
                            tr!("打开 Safari 扩展设置", "開啟 Safari 擴充功能設定", "Open Safari settings"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_safari_extension_settings(cx);
                        })),
                    ),
                ),
                BrowserRegistration::NotRegistered(_) => (
                    theme::ink_3(),
                    theme::ink_2(),
                    tr!(
                        "随已打包的 Solen.app 内置提供 · 启动正式安装包后可在「Safari → 设置 → 扩展」中勾选启用",
                        "隨已封裝的 Solen.app 內建提供 · 啟動正式安裝套件後可在「Safari → 設定 → 擴充功能」中勾選啟用",
                        "Bundled inside packaged Solen.app · Launch the installed app and enable Solen in Safari → Settings → Extensions"
                    )
                    .to_owned(),
                    Some(
                        Button::new(
                            ("browser-safari-prefs", index),
                            tr!("打开 Safari 扩展设置", "開啟 Safari 擴充功能設定", "Open Safari settings"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_safari_extension_settings(cx);
                        })),
                    ),
                ),
            }
        } else {
            match &status.registration {
                BrowserRegistration::Registered => (
                    theme::ink_3(),
                    theme::ink_2(),
                    tr!(
                        "已注册，尚未连接 · 安装扩展后，在浏览器打开或刷新任意普通网页即可自动连接",
                        "已註冊，尚未連線 · 安裝擴充功能後，在瀏覽器開啟或重新整理任意一般網頁即可自動連線",
                        "Registered · Not connected yet — Install the extension, then open or refresh any regular webpage to connect"
                    )
                    .to_owned(),
                    Some(
                        Button::new(
                            ("browser-install", index),
                            tr!("安装扩展", "安裝擴充功能", "Install extension"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_extension_store(browser, cx);
                        })),
                    ),
                ),
                BrowserRegistration::NotRegistered(issue) => (
                    theme::warn(),
                    theme::warn(),
                    tr_format!(
                        "未注册 · {}",
                        "未註冊 · {}",
                        "Not registered · {}",
                        registration_issue_text(issue)
                    ),
                    Some(
                        Button::new(
                            ("browser-reregister", index),
                            tr!("重新注册", "重新註冊", "Register again"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.reregister_browser(browser, cx);
                        })),
                    ),
                ),
            }
        };

        let mut line = div()
            .min_h(px(52.))
            .px(px(14.))
            .py(px(10.))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .w(px(90.))
                    .flex_none()
                    .font_weight(FontWeight::MEDIUM)
                    .child(browser.display_name()),
            )
            .child(div().size(px(8.)).flex_none().rounded_full().bg(dot_color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(13.))
                    .text_color(text_color)
                    .child(status_text),
            )
            .children(action_btn);
        if index > 0 {
            line = line.border_t_1().border_color(theme::rule());
        }
        line
    }

    fn render_browser_auto_takeover(&self, cx: &mut Context<Self>) -> Div {
        let on = self.browser.rules.auto_takeover;
        let chips = div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .child(widgets::chip(
                "browser-takeover-on",
                tr!("开启", "開啟", "On"),
                on,
                Toward::Right,
                cx.listener(|this, _, _, cx| this.set_browser_auto_takeover(true, cx)),
            ))
            .child(widgets::chip(
                "browser-takeover-off",
                tr!("关闭", "關閉", "Off"),
                !on,
                Toward::Right,
                cx.listener(|this, _, _, cx| this.set_browser_auto_takeover(false, cx)),
            ));
        row(
            tr!(
                "自动接管浏览器下载",
                "自動接管瀏覽器下載",
                "Automatically take over browser downloads"
            ),
            None,
            chips,
        )
    }

    fn render_browser_min_size(&self, cx: &mut Context<Self>) -> Div {
        let line = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                widgets::input_frame()
                    .px(px(6.))
                    .w(px(90.))
                    .child(Input::new(&self.browser.min_size_input).appearance(false)),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme::ink_2())
                    .child("MB"),
            )
            .child(
                Button::new(
                    "browser-min-size-save",
                    tr!("保存", "儲存", "Save"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.save_browser_min_size(cx))),
            );
        let content = div().flex().flex_col().gap(px(6.)).child(line).children(
            self.browser
                .min_size_error
                .as_ref()
                .map(|err| widgets::error_text(err.clone())),
        );
        row(tr!("最小大小", "最小大小", "Minimum size"), None, content)
    }

    fn render_browser_extensions_row(&self, cx: &mut Context<Self>) -> Div {
        let body = if self.browser.editing_extensions {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    widgets::input_frame()
                        .flex_1()
                        .min_w_0()
                        .px(px(6.))
                        .child(Input::new(&self.browser.extensions_input).appearance(false)),
                )
                .child(
                    Button::new(
                        "browser-ext-save",
                        tr!("保存", "儲存", "Save"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| this.save_browser_extensions(cx))),
                )
                .child(
                    Button::new(
                        "browser-ext-cancel",
                        tr!("取消", "取消", "Cancel"),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.browser.editing_extensions = false;
                        this.browser.extensions_error = None;
                        cx.notify();
                    })),
                )
        } else {
            let tags: Vec<Div> = if self.browser.rules.extensions.is_empty() {
                vec![
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::ink_2())
                        .child(tr!(
                            "不限类型（接管全部达到最小大小的下载）",
                            "不限類型（接管全部達到最小大小的下載）",
                            "All file types (any download meeting the minimum size)"
                        )),
                ]
            } else {
                self.browser
                    .rules
                    .extensions
                    .iter()
                    .map(|ext| {
                        widgets::mono(div())
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::alpha(theme::ink(), 0.03))
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .child(ext.clone())
                    })
                    .collect()
            };
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .p(px(10.))
                        .rounded(px(CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme::rule())
                        .bg(theme::sunken())
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(tags),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "browser-ext-edit",
                                tr!("编辑类型", "編輯類型", "Edit types"),
                                Kind::Secondary,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.start_edit_browser_extensions(window, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "browser-ext-reset",
                                tr!("恢复默认", "恢復預設", "Restore defaults"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.reset_browser_extensions(window, cx);
                                },
                            )),
                        ),
                )
        };
        let content = div().flex().flex_col().gap(px(6.)).child(body).children(
            self.browser
                .extensions_error
                .as_ref()
                .map(|err| widgets::error_text(err.clone())),
        );
        row(
            tr!(
                "接管的文件类型",
                "接管的檔案類型",
                "File types to take over"
            ),
            None,
            content,
        )
    }

    fn render_browser_excluded_sites(&self, cx: &mut Context<Self>) -> Div {
        let chips = self
            .browser
            .rules
            .excluded_sites
            .iter()
            .enumerate()
            .map(|(i, site)| {
                let site_for_remove = site.clone();
                div()
                    .id(("browser-excluded-site", i))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(px(CONTROL_RADIUS))
                    .border_1()
                    .border_color(theme::outline())
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.5))
                    .text_color(theme::ink_2())
                    .cursor_pointer()
                    .hover(|s| s.border_color(theme::warn()).text_color(theme::ink()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_excluded_site(site_for_remove.clone(), cx);
                    }))
                    .child(site.clone())
                    .child(div().text_color(theme::ink_3()).child("×"))
            });

        let add_control = if self.browser.adding_site {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    widgets::input_frame()
                        .px(px(6.))
                        .w(px(200.))
                        .child(Input::new(&self.browser.site_input).appearance(false)),
                )
                .child(
                    Button::new(
                        "browser-site-confirm",
                        tr!("添加", "新增", "Add"),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.commit_add_excluded_site(window, cx);
                    })),
                )
                .child(
                    Button::new(
                        "browser-site-cancel",
                        tr!("取消", "取消", "Cancel"),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.browser.adding_site = false;
                        this.browser.site_error = None;
                        cx.notify();
                    })),
                )
        } else {
            div().child(
                Button::new("browser-site-add", tr!("添加", "新增", "Add"), Kind::Text)
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_add_excluded_site(window, cx);
                    })),
            )
        };

        let content = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .children(chips)
                    .child(add_control),
            )
            .children(
                self.browser
                    .site_error
                    .as_ref()
                    .map(|err| widgets::error_text(err.clone())),
            );
        row(
            tr!("不接管的网站", "不接管的網站", "Excluded sites"),
            None,
            content,
        )
    }

    fn render_browser_footer(&self) -> Div {
        let bypass = if cfg!(target_os = "macos") {
            tr!(
                "按住 Option 点击下载可临时交给浏览器。",
                "按住 Option 點擊下載可暫時交給瀏覽器。",
                "Hold Option while clicking a download to let the browser handle it."
            )
        } else {
            tr!(
                "按住 Alt 点击下载可临时交给浏览器。",
                "按住 Alt 點擊下載可暫時交給瀏覽器。",
                "Hold Alt while clicking a download to let the browser handle it."
            )
        };
        let incognito = tr!(
            "私密窗口的下载不保存登录信息。",
            "私密視窗的下載不會儲存登入資訊。",
            "Downloads from private windows do not save sign-in data."
        );
        let cookie_auth = tr!(
            "普通窗口站点登录信息需在浏览器扩展弹窗中按站点授权，仅驻留内存不落盘，可随时撤销。",
            "一般視窗網站登入資訊需在瀏覽器擴充功能彈窗中按網站授權，僅駐留記憶體不寫入磁碟，可隨時撤銷。",
            "Normal-window site cookies require per-site approval in the browser extension, stay in memory only, and can be revoked anytime."
        );
        div()
            .py(px(16.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .text_size(px(12.))
            .line_height(px(20.))
            .text_color(theme::ink_3())
            .child(bypass)
            .child(incognito)
            .child(cookie_auth)
    }
}

fn format_min_size_mb(bytes: u64) -> String {
    let mb = bytes as f64 / 1_000_000.0;
    if (mb - mb.round()).abs() < 0.001 {
        format!("{:.0}", mb.round())
    } else {
        let s = format!("{mb:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn format_recent_clock(unix_secs: i64) -> String {
    crate::clock::day(unix_secs).unwrap_or_else(|| "—".to_owned())
}

fn registration_issue_text(issue: &RegistrationIssue) -> String {
    match issue {
        RegistrationIssue::MissingManifest => tr!(
            "没有找到 Native Messaging 清单",
            "找不到 Native Messaging 清單",
            "Native Messaging manifest not found"
        )
        .to_owned(),
        RegistrationIssue::PathMismatch => tr!(
            "清单指向的程序路径已变更",
            "清單指向的程式路徑已變更",
            "Manifest points to a different executable path"
        )
        .to_owned(),
        RegistrationIssue::InvalidManifest => tr!(
            "Native Messaging 清单内容无效",
            "Native Messaging 清單內容無效",
            "Native Messaging manifest is invalid"
        )
        .to_owned(),
        RegistrationIssue::Io(detail) => detail.clone(),
    }
}
