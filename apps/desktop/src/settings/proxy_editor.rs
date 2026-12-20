//! 填代理的一组输入：主机（默认本机）、端口、协议（默认连上去自己认）与可选的用户名、密码。保存时经
//! [`solen_app::Handle::identify_proxy`] 连上去核对，认出了才交出地址（[`ProxyEditorEvent::Identified`]），由所在的
//! 一行存进设置。保存时主机框里是完整的代理地址（`socks5://u:p@host:1080` 之类）时拆进各框、协议照它写的，是
//! `主机:端口` 时拆成两框（IPv6 地址除外）。存着的地址是 HTTP 或 SOCKS5 时协议显示为自动判断，换端口后重新认。

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Task, Window, div, px,
};
use hs_m3u8_core::Url;
use solen_app::{ProxyLogin, ProxyProbeError, ProxyProtocol, ProxyWanted};

use crate::tasks::Tasks;
use crate::widgets::{self, Button, Kind, Toward};

/// 主机框一开始填的：代理软件多在本机。
const LOCAL_HOST: &str = "127.0.0.1";

/// 协议怎么定。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Choice {
    /// 连上去自己认（见 [`ProxyWanted::Any`]）
    Auto,
    Fixed(ProxyProtocol),
    /// 粘贴或存着的地址里写的、不在上面几种里的（https、socks4 等）：照写的存，不核对
    Written(String),
}

/// 交给所在一行的事件。
pub enum ProxyEditorEvent {
    /// 认出了，为存进设置的地址
    Identified(Url),
    /// 改了哪个框或协议（所在一行据此清掉上次没存进的原因）
    Changed,
}

pub(super) fn port_error() -> &'static str {
    tr!(
        "端口应为 1 到 65535 之间的整数",
        "連接埠應為 1 到 65535 之間的整數",
        "Enter a port number from 1 to 65535"
    )
}

enum Problem {
    Probe(ProxyProbeError),
    Address,
    Username,
    Password,
    Check(String),
}

impl Problem {
    fn text(&self) -> String {
        use ProxyProbeError as E;
        let error = match self {
            Self::Address => {
                return tr!("代理地址无效", "代理位址無效", "Invalid proxy address").to_owned();
            }
            Self::Username => {
                return tr!(
                    "此地址不支持用户名",
                    "此位址不支援使用者名稱",
                    "This address does not support a username"
                )
                .to_owned();
            }
            Self::Password => {
                return tr!(
                    "此地址不支持密码",
                    "此位址不支援密碼",
                    "This address does not support a password"
                )
                .to_owned();
            }
            Self::Check(error) => {
                return tr_format!(
                    "检测代理时出错：{error}",
                    "檢測代理時出錯：{error}",
                    "Proxy check failed. {error}"
                );
            }
            Self::Probe(error) => error,
        };
        match error {
            E::EmptyHost => tr!(
                "请填写代理的主机，本机为 127.0.0.1",
                "請輸入代理伺服器主機，本機為 127.0.0.1",
                "Enter the proxy host. Use 127.0.0.1 for this computer."
            )
            .to_owned(),
            E::Port => port_error().to_owned(),
            E::Invalid { at, error } => tr_format!(
                "{at} 不是有效的主机与端口：{error}",
                "{at} 不是有效的主機與連接埠：{error}",
                "Invalid host or port {at}. {error}"
            ),
            E::CredentialsTooLong => tr!(
                "SOCKS5 的用户名与密码各不能超过 255 字节",
                "SOCKS5 的使用者名稱與密碼各不得超過 255 位元組",
                "SOCKS5 usernames and passwords are limited to 255 bytes each."
            )
            .to_owned(),
            E::Unreachable { at, error } => tr_format!(
                "无法连接 {at}（{error}），请检查代理软件是否运行、端口是否正确",
                "無法連線至 {at}（{error}），請確認代理軟體已執行且連接埠正確",
                "Cannot connect to {at} ({error}). Check that the proxy is running and the port is correct."
            ),
            E::Timeout { at, seconds } => tr_format!(
                "{seconds} 秒内无法连接 {at}，请检查主机与端口",
                "{seconds} 秒內無法連線至 {at}，請檢查主機與連接埠",
                "Connection to {at} timed out after {seconds} seconds. Check the host and port."
            ),
            E::Disconnected { at, error } => tr_format!(
                "代理 {at} 认证时断开了：{error}",
                "代理伺服器 {at} 在驗證時中斷連線：{error}",
                "Proxy {at} disconnected during authentication. {error}"
            ),
            E::NoReply(at) => tr_format!(
                "代理 {at} 认证时未响应",
                "代理伺服器 {at} 在驗證時未回應",
                "Proxy {at} did not respond during authentication."
            ),
            E::NotSocks(at) => tr_format!(
                "{at} 不是 SOCKS5 代理",
                "{at} 不是 SOCKS5 代理伺服器",
                "{at} is not a SOCKS5 proxy."
            ),
            E::NotHttp(at) => tr_format!(
                "{at} 不是 HTTP 代理",
                "{at} 不是 HTTP 代理伺服器",
                "{at} is not an HTTP proxy."
            ),
            E::Status { at, code } => tr_format!(
                "{at} 对 CONNECT 返回 HTTP {code}，不是代理",
                "{at} 對 CONNECT 傳回 HTTP {code}，不是代理伺服器",
                "{at} returned HTTP {code} to CONNECT and is not a proxy."
            ),
            E::ConnectTimeout { at, seconds } => tr_format!(
                "{at} {seconds} 秒内未响应 CONNECT，可能不是 HTTP 代理或无法连接外网",
                "{at} {seconds} 秒內未回應 CONNECT，可能不是 HTTP 代理伺服器或無法對外連線",
                "No reply to CONNECT from {at} in {seconds} seconds. This may not be an HTTP proxy or it may be unable to reach the internet."
            ),
            E::LoginNeeded => tr!(
                "此代理需要用户名与密码",
                "此代理伺服器需要使用者名稱與密碼",
                "This proxy requires a username and password."
            )
            .to_owned(),
            E::LoginRefused => tr!(
                "代理的用户名或密码不正确",
                "代理伺服器的使用者名稱或密碼不正確",
                "Incorrect proxy username or password."
            )
            .to_owned(),
            E::HttpOnly => tr!(
                "此端口是 HTTP 代理，请填写 SOCKS5 或混合端口",
                "此連接埠是 HTTP 代理，請輸入 SOCKS5 或混合連接埠",
                "This port uses HTTP. Enter a SOCKS5 or mixed proxy port."
            )
            .to_owned(),
        }
    }
}

pub struct ProxyEditor {
    tasks: Entity<Tasks>,
    /// BT 用：只认 SOCKS5，不给选协议
    socks_only: bool,
    /// 嵌入外层已有统一保存按钮的盖层面板时隐藏自身内嵌的保存按钮
    show_save: bool,
    host: Entity<InputState>,
    port: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    choice: Choice,
    /// 显示用户名与密码两框：存着的地址带用户名、代理说要登录、或用户点开了
    login: bool,
    /// 改过、还没存进（见 [`ProxyEditor::identified`]）
    edited: bool,
    /// 在认时有（释放即取消）
    identifying: Option<Task<()>>,
    /// 上次没认出的原因
    error: Option<Problem>,
    _typed: Vec<Subscription>,
}

impl EventEmitter<ProxyEditorEvent> for ProxyEditor {}

impl ProxyEditor {
    /// `saved` 为存着的地址（没有时主机为本机、端口空着）。
    pub fn new(
        tasks: Entity<Tasks>,
        socks_only: bool,
        saved: Option<&Url>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host = cx.new(|cx| InputState::new(window, cx).default_value(LOCAL_HOST));
        let port = cx.new(|cx| crate::i18n::input(window, cx, || tr!("端口", "連接埠", "Port")));
        let username =
            cx.new(|cx| crate::i18n::input(window, cx, || tr!("用户名", "使用者名稱", "Username")));
        let password = cx.new(|cx| {
            crate::i18n::input(window, cx, || tr!("密码", "密碼", "Password")).masked(true)
        });
        let typed = [&host, &port, &username, &password]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(
                    input,
                    window,
                    |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                        InputEvent::PressEnter { .. } => this.save(window, cx),
                        InputEvent::Change => this.changed(cx),
                        InputEvent::Focus | InputEvent::Blur => {}
                    },
                )
            })
            .collect();
        let mut editor = ProxyEditor {
            tasks,
            socks_only,
            show_save: true,
            host,
            port,
            username,
            password,
            choice: Choice::Auto,
            login: false,
            edited: false,
            identifying: None,
            error: None,
            _typed: typed,
        };
        if let Some(url) = saved {
            editor.choice = match written_choice(url) {
                Choice::Fixed(_) => Choice::Auto,
                choice => choice,
            };
            editor.fill(url, window, cx);
        }
        editor
    }

    /// 照 `url` 填各框（协议不动），算作没改过。
    pub fn fill(&mut self, url: &Url, window: &mut Window, cx: &mut Context<Self>) {
        let host = url.host_str().unwrap_or_default();
        // IPv6 地址在地址里带方括号，框里不带
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host)
            .to_owned();
        let port = url
            .port_or_known_default()
            .map(|port| port.to_string())
            .unwrap_or_default();
        let decoded = |text: &str| {
            percent_encoding::percent_decode_str(text)
                .decode_utf8_lossy()
                .into_owned()
        };
        let username = decoded(url.username());
        let password = url.password().map(decoded).unwrap_or_default();
        self.login = !username.is_empty();
        for (input, value) in [
            (&self.host, host),
            (&self.port, port),
            (&self.username, username),
            (&self.password, password),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        self.edited = false;
        self.error = None;
        cx.notify();
    }

    /// 隐藏内嵌保存按钮（由外层盖层面板统一提供取消与保存按钮）。
    pub fn without_save_button(mut self) -> Self {
        self.show_save = false;
        self
    }

    /// 正在联网检测代理地址。
    pub fn is_identifying(&self) -> bool {
        self.identifying.is_some()
    }

    /// 改过、还没保存。
    pub fn edited(&self) -> bool {
        self.edited
    }

    /// 填了端口（选「经代理」时据此决定要不要随即保存）。
    pub fn has_port(&self, cx: &gpui_kit::App) -> bool {
        !self.port.read(cx).value().trim().is_empty()
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.edited = true;
        self.error = None;
        // 改了就不再等上次的结果
        self.identifying = None;
        cx.emit(ProxyEditorEvent::Changed);
        cx.notify();
    }

    /// 不再等在做的核对（所在一行改选了直连、跟随系统时）：它的结果不再交出。
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        self.identifying = None;
        cx.notify();
    }

    /// 主机框里是完整的代理地址时拆进各框、协议照它写的；是 `主机:端口`（不是 IPv6 地址）时拆成两框。认不出的完整
    /// 地址为原因。
    fn split_host(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<(), Problem> {
        let text = self.host.read(cx).value().trim().to_owned();
        if text.contains("://") {
            let url = Url::parse(&text)
                .ok()
                .filter(|url| url.host_str().is_some())
                .ok_or(Problem::Address)?;
            self.choice = written_choice(&url);
            self.fill(&url, window, cx);
            self.edited = true;
            return Ok(());
        }
        if text.parse::<std::net::Ipv6Addr>().is_err()
            && let Some((host, port)) = text.rsplit_once(':')
            && !host.contains(':')
            && port.parse::<u16>().is_ok()
        {
            let (host, port) = (host.to_owned(), port.to_owned());
            self.host
                .update(cx, |input, cx| input.set_value(host, window, cx));
            self.port
                .update(cx, |input, cx| input.set_value(port, window, cx));
        }
        Ok(())
    }

    fn pick(&mut self, choice: Choice, cx: &mut Context<Self>) {
        self.choice = choice;
        self.changed(cx);
    }

    /// 核对各框，连上去认；认出了交出地址。
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(reason) = self.split_host(window, cx) {
            self.error = Some(reason);
            cx.notify();
            return;
        }
        let host = self.host.read(cx).value().trim().to_owned();
        let port = self.port.read(cx).value().trim().to_owned();
        let Ok(port) = port.parse::<std::num::NonZeroU16>() else {
            self.error = Some(Problem::Probe(ProxyProbeError::Port));
            cx.notify();
            return;
        };
        let port = port.get();
        let username = self.username.read(cx).value().to_string();
        let login = (self.login && !username.is_empty()).then(|| ProxyLogin {
            username,
            password: self.password.read(cx).value().to_string(),
        });
        let wanted = match &self.choice {
            _ if self.socks_only => ProxyWanted::Only(ProxyProtocol::Socks5),
            Choice::Auto => ProxyWanted::Any,
            Choice::Fixed(protocol) => ProxyWanted::Only(*protocol),
            Choice::Written(scheme) => {
                match written(scheme, &host, port, login.as_ref()) {
                    Ok(url) => self.identified(url, cx),
                    Err(reason) => self.error = Some(reason),
                }
                cx.notify();
                return;
            }
        };
        let handle = self
            .tasks
            .read(cx)
            .service()
            .identify_proxy(host, port, login, wanted);
        self.error = None;
        self.identifying = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            // 关了时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                this.identifying = None;
                match result {
                    Ok(Ok(url)) => this.identified(url, cx),
                    Ok(Err(error)) => {
                        if error == ProxyProbeError::LoginNeeded {
                            this.login = true;
                        }
                        this.error = Some(Problem::Probe(error));
                    }
                    Err(error) => this.error = Some(Problem::Check(error.to_string())),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 交出认出的地址；所在一行存进了才 [`ProxyEditor::fill`]（算作没改过），没存进时照旧算改过。
    fn identified(&mut self, url: Url, cx: &mut Context<Self>) {
        cx.emit(ProxyEditorEvent::Identified(url));
    }
}

/// 照地址里写的协议定：HTTP、SOCKS5 为手选的那种，别的照写的存。
fn written_choice(url: &Url) -> Choice {
    match url.scheme() {
        "http" => Choice::Fixed(ProxyProtocol::Http),
        "socks5" | "socks5h" => Choice::Fixed(ProxyProtocol::Socks5),
        other => Choice::Written(other.to_owned()),
    }
}

/// 照写的协议拼地址，不核对。
fn written(
    scheme: &str,
    host: &str,
    port: u16,
    login: Option<&ProxyLogin>,
) -> Result<Url, Problem> {
    let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let at = format!("{host}:{port}");
    let mut url = Url::parse(&format!("{scheme}://{at}")).map_err(|error| {
        Problem::Probe(ProxyProbeError::Invalid {
            at,
            error: error.to_string(),
        })
    })?;
    if let Some(login) = login {
        url.set_username(&login.username)
            .map_err(|()| Problem::Username)?;
        url.set_password(Some(&login.password))
            .map_err(|()| Problem::Password)?;
    }
    Ok(url)
}

impl Render for ProxyEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field = |input: &Entity<InputState>| {
            widgets::input_frame()
                .px(px(6.))
                .child(Input::new(input).appearance(false))
        };
        let busy = self.identifying.is_some();
        let address = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(field(&self.host).flex_1())
            .child(field(&self.port).w(px(96.)))
            .when(self.show_save, |line| {
                line.child(
                    Button::new(
                        "save-proxy",
                        if busy {
                            tr!("正在检测…", "正在檢測…", "Checking…")
                        } else {
                            tr!("保存", "儲存", "Save")
                        },
                        Kind::Primary,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.identifying.is_none() {
                            this.save(window, cx);
                        }
                    })),
                )
            });
        let chip = |id: &'static str, label: String, choice: Choice, cx: &mut Context<Self>| {
            let selected = self.choice == choice;
            widgets::chip(
                id,
                label,
                selected,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.pick(choice.clone(), cx)),
            )
        };
        let protocols = (!self.socks_only).then(|| {
            let mut chips = div()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .child(chip(
                    "proxy-auto",
                    tr!("自动判断", "自動判斷", "Auto-detect").to_owned(),
                    Choice::Auto,
                    cx,
                ))
                .child(chip(
                    "proxy-http",
                    "HTTP".to_owned(),
                    Choice::Fixed(ProxyProtocol::Http),
                    cx,
                ))
                .child(chip(
                    "proxy-socks5",
                    "SOCKS5".to_owned(),
                    Choice::Fixed(ProxyProtocol::Socks5),
                    cx,
                ));
            if let Choice::Written(scheme) = &self.choice {
                chips = chips.child(chip(
                    "proxy-written",
                    scheme.clone(),
                    self.choice.clone(),
                    cx,
                ));
            }
            chips
        });
        let login = if self.login {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(field(&self.username).flex_1())
                .child(field(&self.password).flex_1())
        } else {
            div().flex().child(
                Button::new(
                    "proxy-login",
                    tr!(
                        "需要用户名与密码",
                        "需要使用者名稱和密碼",
                        "Use a username and password"
                    ),
                    Kind::Text,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.login = true;
                    cx.notify();
                })),
            )
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(address)
            .children(protocols)
            .child(login)
            .children(
                self.error
                    .as_ref()
                    .map(|reason| widgets::error_text(reason.text())),
            )
    }
}
