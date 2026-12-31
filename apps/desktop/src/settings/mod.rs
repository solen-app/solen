//! 设置：占满顶栏以下；左边是分组（窗口窄时在上面），右边只列当前一组的各行。改了即存进任务存储（见
//! [`solen_app::Settings`]），存进了界面才换。

mod about;
mod appearance;
mod browser;
mod control;
mod files;
mod flow;
mod general;
mod proxy_editor;
mod queue;
mod torrent;

pub use self::queue::{COMMON_LIMITS_MB, SpeedUnit};

use std::num::NonZeroU32;
use std::path::PathBuf;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, ClickEvent, Context, Div, ElementId, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use hs_m3u8_core::Proxy;
use solen_app::{Seeding, Settings};

pub(crate) use self::proxy_editor::{ProxyEditor, ProxyEditorEvent};
use crate::route::Route;
use crate::tasks::{Tasks, TasksEvent};
use crate::theme;
use crate::updates::Updates;
use crate::widgets::{self, Button, Kind, Size, Toward};

/// 设置各行的最大宽度。
const MAX_WIDTH: f32 = 720.;
/// 每行左边名字一栏的宽。
const LABEL_WIDTH: f32 = 200.;
/// 每行右边的内容最窄多少：放不下时移到名字下面。
const CONTENT_MIN: f32 = 300.;
/// 左边分组一栏的宽，与右边内容的间距；离窗口两边多远。
const NAV_WIDTH: f32 = 228.;
const NAV_GAP: f32 = 56.;
const SIDE: f32 = 20.;

/// 设置的一组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// 保存到、代理、分目录、重名、校验、粘贴之后怎么走
    Download,
    /// 同时下载数、全局限速、内置网页数
    Queue,
    /// 做种、上传限速、BT 代理、网络检测
    Torrent,
    /// 浏览器扩展连接状态、Native Messaging 注册与接管规则
    Browser,
    /// 云离线的网盘账号
    Cloud,
    Appearance,
    /// 控制协议的开关、端口与令牌
    Control,
    /// 更新、版本与第三方声明
    About,
}

impl Section {
    const ALL: [Section; 7] = [
        Section::Download,
        Section::Queue,
        Section::Torrent,
        Section::Browser,
        Section::Appearance,
        Section::Control,
        Section::About,
    ];

    fn label(self) -> &'static str {
        match self {
            Section::Download => tr!("下载", "下載", "Download"),
            Section::Queue => tr!("队列与速度", "佇列與速度", "Queue & speed"),
            Section::Torrent => "BT",
            Section::Browser => tr!("浏览器扩展", "瀏覽器擴充功能", "Browser extension"),
            Section::Cloud => tr!("网盘", "雲端硬碟", "Cloud"),
            Section::Appearance => tr!("外观", "外觀", "Appearance"),
            Section::Control => tr!("外部控制", "外部控制", "External control"),
            Section::About => tr!("更新与关于", "更新與關於", "Updates and about"),
        }
    }

    fn id(self) -> &'static str {
        match self {
            Section::Download => "settings-download",
            Section::Queue => "settings-queue",
            Section::Torrent => "settings-torrent",
            Section::Browser => "settings-browser",
            Section::Cloud => "settings-cloud",
            Section::Appearance => "settings-appearance",
            Section::Control => "settings-control",
            Section::About => "settings-about",
        }
    }
}

/// 发给外面的事件。
pub enum SettingsEvent {
    Dismissed,
}

/// 代理的三种方式；选中「指定代理」后要填了地址、保存才生效。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    System,
    Direct,
    Custom,
}

pub struct SettingsView {
    /// 保存目录在这里（见 [`Tasks::set_folder`]）
    tasks: Entity<Tasks>,
    home: Option<PathBuf>,
    /// 存着的代理
    proxy: Proxy,
    /// 选中的方式：选了「指定代理」而还没保存地址时与 `proxy` 不同
    mode: Mode,
    address: Entity<ProxyEditor>,
    /// 跟随系统时一般的网址经哪里走；还没读到时为 None
    system: Option<Route>,
    /// 保存目录最近一次没换成的原因
    folder_error: Option<String>,
    /// 代理最近一次没存进去的原因
    proxy_error: Option<String>,
    /// 外观最近一次没存进去的原因
    theme_error: Option<String>,
    language: Option<solen_app::Language>,
    language_error: Option<String>,
    /// 存着的做种设置与上传限速
    seeding: Seeding,
    seeding_ratio_input: Entity<InputState>,
    seeding_minutes_input: Entity<InputState>,
    upload_limit: Option<NonZeroU32>,
    /// 做种设置最近一次没存进去的原因
    seeding_error: Option<String>,
    /// 上传限速最近一次没存进去的原因
    upload_limit_error: Option<String>,
    /// 第三方声明打不开的原因
    notices_error: Option<String>,
    /// 数据目录打不开的原因
    data_dir_error: Option<String>,
    /// 诊断包是否正在后台导出
    diagnostics_busy: bool,
    /// 最近一次导出的诊断包摘要
    diagnostics_exported: Option<solen_app::DiagnosticsReport>,
    /// 最近一次导出诊断包失败的原因
    diagnostics_error: Option<String>,
    updates: Entity<Updates>,
    /// 「自动检查更新」最近一次没存进去的原因
    updates_error: Option<String>,
    _system: Task<()>,
    _typed: Subscription,
    _updates: Subscription,
    /// 任务状态变了（PikPak 登录的进展在那里）即重画
    _tasks: Subscription,
    /// 存着的 BT 代理（None 为直连）与选中的方式：选了经代理而还没存进地址时为 true
    torrent_proxy: Option<hs_m3u8_core::Url>,
    torrent_proxy_picked: bool,
    torrent_address: Entity<ProxyEditor>,
    /// BT 代理最近一次没存进去的原因
    torrent_proxy_error: Option<String>,
    /// 存着的 BT 监听端口（1024–65535，None 为尚未固定）与输入框
    torrent_port: Option<u16>,
    torrent_port_input: Entity<InputState>,
    torrent_port_error: Option<String>,
    _torrent_port_typed: Subscription,
    /// 自定义 DHT 引导节点（为空时用内置默认节点）与输入框
    dht_bootstrap_nodes: Vec<String>,
    dht_nodes_input: Entity<InputState>,
    dht_nodes_error: Option<String>,
    _dht_nodes_typed: Subscription,
    /// 网络检测：在做时有（释放即取消），做完的结果或没做成的原因
    network_check: Option<Task<()>>,
    network_report: Option<Result<solen_app::NetworkReport, String>>,
    _torrent_typed: Subscription,
    /// 正显示的一组
    section: Section,
    files: files::FileSettings,
    queue: queue::QueueSettings,
    browser: browser::BrowserExtensionSettings,
    flow: flow::Flow,
    control: control::ControlSettings,
    /// 设置被别处（控制协议）改了时换上新的
    _configured: Subscription,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl SettingsView {
    /// `settings` 为存着的设置。
    pub fn new(
        tasks: Entity<Tasks>,
        updates: Entity<Updates>,
        home: Option<PathBuf>,
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let watched = cx.observe(&updates, |_, _, cx| cx.notify());
        let tasks_watched = cx.observe(&tasks, |_, _, cx| cx.notify());
        let configured = cx.subscribe_in(
            &tasks,
            window,
            |this: &mut Self, _, event: &TasksEvent, window, cx| {
                if let TasksEvent::Configured(settings) = event {
                    this.follow(settings, window, cx);
                }
            },
        );
        let has_legacy_pikpak = tasks
            .read(cx)
            .service()
            .has_legacy_pikpak_credentials()
            .unwrap_or(false);
        let control = control::ControlSettings::new(&settings, has_legacy_pikpak, window, cx);
        let files = files::FileSettings::new(&settings);
        let queue = queue::QueueSettings::new(&settings, window, cx);
        let browser = browser::BrowserExtensionSettings::new(&settings, window, cx);
        let flow = flow::Flow::new(&settings, window, cx);
        let proxy = settings.proxy;
        let saved = match &proxy {
            Proxy::Url(url) => Some(url),
            Proxy::System | Proxy::Direct => None,
        };
        let address = cx.new(|cx| ProxyEditor::new(tasks.clone(), false, saved, window, cx));
        let torrent_address = cx.new(|cx| {
            ProxyEditor::new(
                tasks.clone(),
                true,
                settings.torrent_proxy.as_ref(),
                window,
                cx,
            )
        });
        let torrent_typed = cx.subscribe_in(
            &torrent_address,
            window,
            |this: &mut Self, editor, event: &ProxyEditorEvent, window, cx| match event {
                ProxyEditorEvent::Identified(url) => {
                    this.save_torrent_proxy(url.clone(), cx);
                    if this.torrent_proxy.as_ref() == Some(url) {
                        editor.update(cx, |editor, cx| editor.fill(url, window, cx));
                    }
                }
                ProxyEditorEvent::Changed => {
                    this.torrent_proxy_error = None;
                    cx.notify();
                }
            },
        );
        let typed = cx.subscribe_in(
            &address,
            window,
            |this: &mut Self, editor, event: &ProxyEditorEvent, window, cx| match event {
                ProxyEditorEvent::Identified(url) => {
                    this.save_custom(url.clone(), cx);
                    if this.proxy == Proxy::Url(url.clone()) {
                        editor.update(cx, |editor, cx| editor.fill(url, window, cx));
                    }
                }
                ProxyEditorEvent::Changed => {
                    this.proxy_error = None;
                    cx.notify();
                }
            },
        );
        // 读系统代理要调操作系统的接口，在后台读
        let reading = cx.background_executor().spawn(async { Route::of_system() });
        let system = cx.spawn(async move |this, cx| {
            let route = reading.await;
            // 关了时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                this.system = Some(route);
                cx.notify();
            });
        });
        let (initial_ratio, initial_minutes) = match settings.seeding {
            Seeding::Until {
                ratio_percent,
                minutes,
            } => (
                ratio_percent
                    .map(|p| format!("{:.2}", f64::from(p.get()) / 100.0))
                    .map(|s| s.trim_end_matches('0').trim_end_matches('.').to_owned())
                    .unwrap_or_default(),
                minutes.map(|m| m.get().to_string()).unwrap_or_default(),
            ),
            Seeding::Off => (String::new(), String::new()),
        };
        let seeding_ratio_input = cx.new(|cx| {
            let state = crate::i18n::input(window, cx, || tr!("如 1.0", "如 1.0", "e.g. 1.0"));
            if initial_ratio.is_empty() {
                state
            } else {
                state.default_value(initial_ratio)
            }
        });
        let seeding_minutes_input = cx.new(|cx| {
            let state = crate::i18n::input(window, cx, || tr!("分钟", "分鐘", "min"));
            if initial_minutes.is_empty() {
                state
            } else {
                state.default_value(initial_minutes)
            }
        });
        let torrent_port = settings.torrent_port;
        let torrent_port_input = cx.new(|cx| {
            let state = crate::i18n::input(window, cx, || "1024–65535");
            match torrent_port {
                Some(port) => state.default_value(port.to_string()),
                None => state,
            }
        });
        let torrent_port_typed = cx.subscribe_in(
            &torrent_port_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.save_torrent_port(window, cx),
                InputEvent::Change => {
                    this.torrent_port_error = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        let dht_bootstrap_nodes = settings.dht_bootstrap_nodes.clone();
        let dht_nodes_input = cx.new(|cx| {
            let state = crate::i18n::input(window, cx, || {
                tr!(
                    "留空使用默认引导节点（逗号分隔 主机:端口）",
                    "留空使用預設引導節點（逗號分隔 主機:連接埠）",
                    "Leave blank for built-in nodes (host:port, comma-separated)"
                )
            });
            if dht_bootstrap_nodes.is_empty() {
                state
            } else {
                state.default_value(dht_bootstrap_nodes.join(", "))
            }
        });
        let dht_nodes_typed = cx.subscribe_in(
            &dht_nodes_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.save_dht_bootstrap(window, cx),
                InputEvent::Change => {
                    this.dht_nodes_error = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        let mode = mode_of(&proxy);
        SettingsView {
            tasks,
            home,
            proxy,
            mode,
            address,
            system: None,
            folder_error: None,
            proxy_error: None,
            theme_error: None,
            language: settings.language,
            language_error: None,
            seeding: settings.seeding,
            seeding_ratio_input,
            seeding_minutes_input,
            upload_limit: settings.upload_limit,
            seeding_error: None,
            upload_limit_error: None,
            notices_error: None,
            data_dir_error: None,
            diagnostics_busy: false,
            diagnostics_exported: None,
            diagnostics_error: None,
            updates,
            updates_error: None,
            _system: system,
            _typed: typed,
            _updates: watched,
            _tasks: tasks_watched,
            torrent_proxy_picked: settings.torrent_proxy.is_some(),
            torrent_proxy: settings.torrent_proxy,
            torrent_address,
            torrent_proxy_error: None,
            torrent_port,
            torrent_port_input,
            torrent_port_error: None,
            _torrent_port_typed: torrent_port_typed,
            dht_bootstrap_nodes,
            dht_nodes_input,
            dht_nodes_error: None,
            _dht_nodes_typed: dht_nodes_typed,
            network_check: None,
            network_report: None,
            _torrent_typed: torrent_typed,
            section: Section::Download,
            files,
            queue,
            browser,
            flow,
            control,
            _configured: configured,
        }
    }

    /// 换上 `settings`。代理与存着的相同时不动：用户可能正在填。
    fn follow(&mut self, settings: &Settings, window: &mut Window, cx: &mut Context<Self>) {
        if self.proxy != settings.proxy {
            self.proxy = settings.proxy.clone();
            self.mode = mode_of(&self.proxy);
            if let Proxy::Url(url) = &self.proxy {
                self.address
                    .update(cx, |editor, cx| editor.fill(url, window, cx));
            }
        }
        if self.torrent_proxy != settings.torrent_proxy {
            self.torrent_proxy = settings.torrent_proxy.clone();
            self.torrent_proxy_picked = self.torrent_proxy.is_some();
            if let Some(url) = &self.torrent_proxy {
                self.torrent_address
                    .update(cx, |editor, cx| editor.fill(url, window, cx));
            }
            // 检测结果（与在做的检测）是按旧的设置量的
            self.network_report = None;
            self.network_check = None;
        }
        if self.torrent_port != settings.torrent_port {
            self.torrent_port = settings.torrent_port;
            let text = self.torrent_port.map(|p| p.to_string()).unwrap_or_default();
            self.torrent_port_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
            self.torrent_port_error = None;
        }
        if self.dht_bootstrap_nodes != settings.dht_bootstrap_nodes {
            self.dht_bootstrap_nodes = settings.dht_bootstrap_nodes.clone();
            let text = self.dht_bootstrap_nodes.join(", ");
            self.dht_nodes_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
            self.dht_nodes_error = None;
        }
        self.language = settings.language;
        self.seeding = settings.seeding;
        self.upload_limit = settings.upload_limit;
        self.files.follow(settings);
        self.queue.follow(settings, window, cx);
        self.browser.follow(settings, window, cx);
        self.flow.follow(settings, window, cx);
        self.control.follow(settings, window, cx);
        cx.notify();
    }

    /// 换到 `section` 这一组（历史 `Section::Cloud` 已迁出为通用云离线插件，回退至「下载」分组）。
    pub fn show(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = if section == Section::Cloud {
            Section::Download
        } else {
            section
        };
        if self.section == Section::Browser {
            self.tasks
                .update(cx, |tasks, cx| tasks.refresh_browser_statuses(cx));
        }
        cx.notify();
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let single = crate::shell::single_column(window);
        let rows: Vec<Div> = match self.section {
            Section::Download => vec![
                self.render_folder(cx),
                self.render_proxy(cx),
                self.render_categorize(cx),
                self.render_on_duplicate(cx),
                self.render_checksum(cx),
                self.render_clipboard_monitor(cx),
                self.render_system_notifications(cx),
                self.render_confirm(cx),
                self.render_preference(cx),
                self.render_max_height(cx),
                self.render_required_audio_languages(cx),
                self.render_required_subtitle_languages(cx),
                self.render_stream_player(cx),
            ],
            Section::Queue => vec![
                self.render_max_concurrent(cx),
                self.render_download_limit(cx),
                self.render_pages(cx),
            ],
            Section::Torrent => {
                let [seeding, upload] = self.render_seeding(cx);
                vec![
                    seeding,
                    upload,
                    self.render_torrent_port(cx),
                    self.render_dht_bootstrap(cx),
                    self.render_torrent_proxy(cx),
                    self.render_network_check(cx),
                ]
            }
            Section::Browser => self.render_browser(cx),
            Section::Cloud => vec![self.render_folder(cx)],
            Section::Appearance => vec![self.render_language(cx), self.render_theme(cx)],
            Section::Control => self.render_control(cx),
            Section::About => vec![
                self.render_updates(cx),
                self.render_data_dir(cx),
                self.render_diagnostics(cx),
                self.render_about(cx),
            ],
        };
        let items = Section::ALL.map(|section| {
            nav_item(
                section.id(),
                section.label(),
                section == self.section,
                cx.listener(move |this, _, _, cx| this.show(section, cx)),
            )
        });
        let nav = if single {
            div()
                .flex_none()
                .flex()
                .flex_wrap()
                .px(px(SIDE))
                .pt(px(12.))
                .children(items)
        } else {
            div()
                .flex_none()
                .w(px(NAV_WIDTH))
                .ml(px(SIDE))
                .pt(px(20.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    title(tr!("设置", "設定", "Settings"))
                        .px(px(14.))
                        .pb(px(18.)),
                )
                .children(items)
        };
        let head = div()
            .flex_none()
            .max_w(px(MAX_WIDTH))
            .flex()
            .items_center()
            .justify_between()
            .pb(px(if single { 14. } else { 20. }))
            .child(title(self.section.label()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new("close-settings", tr!("关闭", "關閉", "Close"), Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Dismissed))),
                    )
                    .child(widgets::kbd("Esc")),
            );
        let page = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .pt(px(if single { 12. } else { 20. }))
            .pl(px(if single { SIDE } else { NAV_GAP }))
            .child(head.mr(px(SIDE)))
            .child(
                // 滚动条在窗口右边的空处；换组即换一个滚动的位置，从顶上看起
                div()
                    .flex_1()
                    .min_h_0()
                    .pr(px(SIDE))
                    .pb(px(48.))
                    .children(rows.into_iter().enumerate().map(|(index, row)| {
                        let styled = row.max_w(px(MAX_WIDTH));
                        if self.section == Section::Browser && index == 0 {
                            styled
                        } else {
                            let styled = styled.border_t_1().border_color(theme::rule());
                            if single { styled.py(px(18.)) } else { styled }
                        }
                    }))
                    .overflow_y_scrollbar()
                    .id(("settings-rows", self.section as usize)),
            );
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .when(single, |settings| settings.flex_col())
            .child(nav)
            .child(page)
    }
}

/// 页面的标题。
fn title(text: &'static str) -> Div {
    div()
        .text_size(px(20.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text)
}

/// 左边的一组：选中的按 [`widgets::lit`] 画（光在右边）、字为正文色。
fn nav_item(
    id: impl Into<ElementId>,
    label: &'static str,
    selected: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> Stateful<Div> {
    let on_click = std::rc::Rc::new(on_click);
    let on_key = std::rc::Rc::clone(&on_click);
    let item = div()
        .id(id)
        .h(px(38.))
        .px(px(14.))
        .flex()
        .items_center()
        .rounded(px(widgets::CONTROL_RADIUS))
        .text_size(px(13.5))
        .cursor_pointer()
        .key_context(widgets::CONTROL_CONTEXT)
        .tab_index(0)
        .focus_visible(widgets::focus_ring_style)
        .on_click(move |event, window, cx| on_click(event, window, cx))
        .on_key_down(move |event, window, cx| {
            if widgets::is_keyboard_activate(event) {
                cx.stop_propagation();
                on_key(&ClickEvent::default(), window, cx);
            }
        })
        .child(label);
    if selected {
        widgets::lit(item, Toward::Right, theme::accent())
            .text_color(theme::ink())
            .font_weight(FontWeight::MEDIUM)
    } else {
        item.border_1()
            .border_color(gpui_kit::transparent_black())
            .text_color(theme::ink_2())
            .hover(|style| style.text_color(theme::ink()))
    }
}

/// 存着 `proxy` 时选中的方式。
fn mode_of(proxy: &Proxy) -> Mode {
    match proxy {
        Proxy::System => Mode::System,
        Proxy::Direct => Mode::Direct,
        Proxy::Url(_) => Mode::Custom,
    }
}

/// 一行：左边是名字与它管什么（`about`），右边是 `content`；窄时 `content` 在名字下面。
fn row(title: &'static str, about: Option<&str>, content: Div) -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap_x(px(32.))
        .gap_y(px(14.))
        .py(px(26.))
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
                .children(about.map(|about| {
                    div()
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(theme::ink_2())
                        .child(about.to_owned())
                })),
        )
        .child(content.flex_1().min_w(px(CONTENT_MIN)))
}
