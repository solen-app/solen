//! 「BT」一组：下完后的做种、上传限速、BT 经的代理与网络检测。

use std::num::NonZeroU32;

use gpui_kit::component::input::Input;
use gpui_kit::{Context, Div, FontWeight, ParentElement as _, Styled as _, Window, div, px};
use solen_app::{Seeding, Settings};

use super::{SettingsView, row};
use crate::widgets::{self, Button, Kind, Toward};

/// 做种的几种选择：名字与设置。「分享率 1.0 或 24 小时」为默认（见 [`Seeding::default`]）
fn seeding_choices() -> [(&'static str, &'static str); 3] {
    [
        (
            "seed-off",
            tr!("下载后不做种", "下載後不做種", "Stop after download"),
        ),
        (
            "seed-default",
            tr!(
                "分享率 1.0 或 24 小时",
                "分享率 1.0 或 24 小時",
                "Ratio 1.0 or 24 h"
            ),
        ),
        ("seed-forever", tr!("手动停止", "手動停止", "Stop manually")),
    ]
}

/// 上传限速的几档：名字与字节每秒（None 为不限）。
fn upload_choices() -> [(&'static str, &'static str, Option<u32>); 4] {
    [
        ("upload-none", tr!("不限", "不限", "Unlimited"), None),
        ("upload-512k", "512 KB/s", Some(512 << 10)),
        ("upload-2m", "2 MB/s", Some(2 << 20)),
        ("upload-10m", "10 MB/s", Some(10 << 20)),
    ]
}

impl SettingsView {
    /// 换做种的设置：存进了才选中，在做种的随即照它判停不停。
    fn pick_seeding(&mut self, picked: Seeding, window: &mut Window, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_seeding(picked) {
            Ok(()) => {
                self.seeding = picked;
                self.seeding_error = None;
                let (ratio_text, minutes_text) = match picked {
                    Seeding::Until {
                        ratio_percent,
                        minutes,
                    } => (
                        ratio_percent
                            .map(|p| {
                                format!("{:.2}", f64::from(p.get()) / 100.0)
                                    .trim_end_matches('0')
                                    .trim_end_matches('.')
                                    .to_owned()
                            })
                            .unwrap_or_default(),
                        minutes.map(|m| m.get().to_string()).unwrap_or_default(),
                    ),
                    Seeding::Off => (String::new(), String::new()),
                };
                self.seeding_ratio_input
                    .update(cx, |input, cx| input.set_value(ratio_text, window, cx));
                self.seeding_minutes_input
                    .update(cx, |input, cx| input.set_value(minutes_text, window, cx));
            }
            Err(error) => self.seeding_error = Some(crate::i18n::error(&error)),
        }
        cx.notify();
    }

    /// 保存自定义做种分享率上限与做种时长上限（任一达标即自动停种，留空表示不限该项）。
    fn save_custom_seeding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ratio_raw = self.seeding_ratio_input.read(cx).value().trim().to_owned();
        let minutes_raw = self
            .seeding_minutes_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let ratio_percent = if ratio_raw.is_empty() {
            None
        } else {
            let parsed = ratio_raw
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1000.0);
            let Some(value) = parsed else {
                self.seeding_error = Some(
                    tr!(
                        "分享率应为大于 0 的数字（如 1.0 或 2.5）",
                        "分享率應為大於 0 的數字（如 1.0 或 2.5）",
                        "Ratio must be a positive number (e.g. 1.0 or 2.5)"
                    )
                    .to_owned(),
                );
                cx.notify();
                return;
            };
            let pct = (value * 100.0).round() as u32;
            NonZeroU32::new(pct.max(1))
        };
        let minutes = if minutes_raw.is_empty() {
            None
        } else {
            let Some(m) = minutes_raw.parse::<u32>().ok().and_then(NonZeroU32::new) else {
                self.seeding_error = Some(
                    tr!(
                        "做种时长应为大于 0 的整数分钟数",
                        "做種時長應為大於 0 的整數分鐘數",
                        "Seeding duration must be a positive integer in minutes"
                    )
                    .to_owned(),
                );
                cx.notify();
                return;
            };
            Some(m)
        };
        self.pick_seeding(
            Seeding::Until {
                ratio_percent,
                minutes,
            },
            window,
            cx,
        );
    }

    /// 换上传限速：存进了才选中。
    fn pick_upload(&mut self, picked: Option<NonZeroU32>, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_upload_limit(picked) {
            Ok(()) => {
                self.upload_limit = picked;
                self.upload_limit_error = None;
            }
            Err(error) => self.upload_limit_error = Some(crate::i18n::error(&error)),
        }
        cx.notify();
    }

    /// 做种与上传限速两行；存着的不是这里的几种选择之一时都不选中。
    pub(super) fn render_seeding(&self, cx: &mut Context<Self>) -> [Div; 2] {
        let choices = [
            Seeding::Off,
            Seeding::default(),
            Seeding::Until {
                ratio_percent: None,
                minutes: None,
            },
        ];
        let seeding = seeding_choices()
            .into_iter()
            .zip(choices)
            .map(|((id, label), value)| {
                widgets::chip(
                    id,
                    label,
                    self.seeding == value,
                    Toward::Right,
                    cx.listener(move |this, _, window, cx| this.pick_seeding(value, window, cx)),
                )
            });
        let upload = upload_choices().into_iter().map(|(id, label, limit)| {
            let value = limit.and_then(NonZeroU32::new);
            widgets::chip(
                id,
                label,
                self.upload_limit == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| this.pick_upload(value, cx)),
            )
        });
        [
            row(
                tr!("做种", "做種", "Seed"),
                Some(tr!(
                    "BT 任务下载完成后继续上传；更改对做种中的任务立即生效；退出应用时停止，下次打开后继续",
                    "BT 任務下載完成後繼續上傳；更改對做種中的任務立即生效；結束應用程式時停止，下次開啟後繼續",
                    "Keep uploading after a BT download. Changes apply immediately. Seeding resumes when you reopen Solen."
                )),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(div().flex().flex_wrap().gap(px(8.)).children(seeding))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(widgets::caption(tr!(
                                "分享率上限",
                                "分享率上限",
                                "Max ratio"
                            )))
                            .child(
                                widgets::input_frame()
                                    .px(px(6.))
                                    .w(px(76.))
                                    .child(Input::new(&self.seeding_ratio_input).appearance(false)),
                            )
                            .child(widgets::caption(tr!(
                                "做种时长（分钟）",
                                "做種時長（分鐘）",
                                "Max duration (min)"
                            )))
                            .child(
                                widgets::input_frame().px(px(6.)).w(px(86.)).child(
                                    Input::new(&self.seeding_minutes_input).appearance(false),
                                ),
                            )
                            .child(
                                Button::new(
                                    "save-custom-seeding",
                                    tr!("保存", "儲存", "Save"),
                                    Kind::Secondary,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.save_custom_seeding(window, cx);
                                    },
                                )),
                            ),
                    )
                    .children(self.seeding_error.clone().map(widgets::error_text)),
            ),
            row(
                tr!("上传限速", "上傳限速", "Upload limit"),
                Some(tr!(
                    "BT 所有任务合计",
                    "BT 所有任務合計",
                    "Shared by all BT tasks"
                )),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().flex().flex_wrap().gap(px(8.)).children(upload))
                    .children(self.upload_limit_error.clone().map(widgets::error_text)),
            ),
        ]
    }

    /// 保存用户输入的 BT 监听端口（1024–65535），对运行中会话即时生效；端口冲突或越界时明确报错。
    pub(super) fn save_torrent_port(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.torrent_port_input.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            self.randomize_torrent_port(window, cx);
            return;
        }
        let Ok(port) = raw.parse::<u16>() else {
            self.torrent_port_error = Some(
                tr!(
                    "请输入 1024 到 65535 之间的端口",
                    "請輸入 1024 到 65535 之間的連接埠",
                    "Enter a port between 1024 and 65535"
                )
                .to_owned(),
            );
            cx.notify();
            return;
        };
        if !Settings::TORRENT_PORT.contains(&port) {
            self.torrent_port_error =
                Some(crate::i18n::error(&solen_app::Error::TorrentPort(port)));
            cx.notify();
            return;
        }
        match self.tasks.read(cx).service().set_torrent_port(Some(port)) {
            Ok(()) => {
                self.torrent_port = Some(port);
                self.torrent_port_error = None;
                self.torrent_port_input.update(cx, |input, cx| {
                    input.set_value(port.to_string(), window, cx)
                });
                self.network_report = None;
                self.network_check = None;
            }
            Err(error) => {
                self.torrent_port_error = Some(crate::i18n::error(&error));
            }
        }
        cx.notify();
    }

    /// 重新随机挑选一个 1024–65535 空闲端口并立即保存生效。
    fn randomize_torrent_port(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service();
        match service.set_torrent_port(None) {
            Ok(()) => {
                let updated = service.settings().ok().and_then(|s| s.torrent_port);
                self.torrent_port = updated;
                self.torrent_port_error = None;
                let text = updated.map(|p| p.to_string()).unwrap_or_default();
                self.torrent_port_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                self.network_report = None;
                self.network_check = None;
            }
            Err(error) => {
                self.torrent_port_error = Some(crate::i18n::error(&error));
            }
        }
        cx.notify();
    }

    /// 保存自定义 DHT 引导节点（留空恢复内置多组节点）。
    pub(super) fn save_dht_bootstrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.dht_nodes_input.read(cx).value().to_string();
        let parsed = match solen_app::parse_dht_bootstrap_text(&raw) {
            Ok(nodes) => nodes,
            Err(why) => {
                self.dht_nodes_error = Some(crate::i18n::dht_bootstrap_error(&why));
                cx.notify();
                return;
            }
        };
        match self
            .tasks
            .read(cx)
            .service()
            .set_dht_bootstrap_nodes(parsed.clone())
        {
            Ok(()) => {
                self.dht_bootstrap_nodes = parsed;
                self.dht_nodes_error = None;
                let text = self.dht_bootstrap_nodes.join(", ");
                self.dht_nodes_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
            }
            Err(error) => {
                self.dht_nodes_error = Some(crate::i18n::error(&error));
            }
        }
        cx.notify();
    }

    /// 恢复内置默认 DHT 引导节点。
    fn reset_dht_bootstrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self
            .tasks
            .read(cx)
            .service()
            .set_dht_bootstrap_nodes(Vec::new())
        {
            Ok(()) => {
                self.dht_bootstrap_nodes.clear();
                self.dht_nodes_error = None;
                self.dht_nodes_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            }
            Err(error) => {
                self.dht_nodes_error = Some(crate::i18n::error(&error));
            }
        }
        cx.notify();
    }

    /// BT 监听端口一行。
    pub(super) fn render_torrent_port(&self, cx: &mut Context<Self>) -> Div {
        let (live_port, live_error) = self.tasks.read(cx).service().bt_listen_status();
        let status = if self.torrent_proxy.is_some() {
            widgets::caption(tr!(
                "当前使用 BT 代理，不监听外部连入端口；切回直连后使用此处端口",
                "目前使用 BT 代理，不監聽外部連入連接埠；切回直接連線後使用此處連接埠",
                "Listening is disabled while a BT proxy is active. This port is used on direct connections."
            ))
        } else if let Some(err) = live_error {
            widgets::error_text(tr_format!(
                "监听失败：{err}",
                "監聽失敗：{err}",
                "Listen failed · {err}"
            ))
        } else if let Some(port) = live_port {
            widgets::caption(tr_format!(
                "当前正在监听端口 {port}",
                "目前正在監聽連接埠 {port}",
                "Currently listening on port {port}"
            ))
        } else if let Some(port) = self.torrent_port {
            widgets::caption(tr_format!(
                "启动 BT 后将监听端口 {port}",
                "啟動 BT 後將監聽連接埠 {port}",
                "Will listen on port {port} when BT starts"
            ))
        } else {
            widgets::caption(tr!(
                "首次启动 BT 时将自动随机分配端口并沿用",
                "首次啟動 BT 時將自動隨機分配連接埠並沿用",
                "A random port will be picked and remembered on first BT use"
            ))
        };
        row(
            tr!("监听端口", "監聽連接埠", "Listening port"),
            Some(tr!(
                "范围 1024–65535，修改立即生效；若外部节点无法连入，请在路由器开启 UPnP 或手动映射 TCP / UDP（运营商级 NAT / CGNAT 下映射无效）",
                "範圍 1024–65535，修改立即生效；若外部節點無法連入，請在路由器開啟 UPnP 或手動對應 TCP / UDP（電信業者級 NAT / CGNAT 下對應無效）",
                "Range 1024–65535, applied immediately. Enable UPnP or forward TCP / UDP on your router for incoming peers (ineffective behind CGNAT)."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            widgets::input_frame()
                                .px(px(6.))
                                .w(px(116.))
                                .child(Input::new(&self.torrent_port_input).appearance(false)),
                        )
                        .child(
                            Button::new(
                                "save-torrent-port",
                                tr!("保存", "儲存", "Save"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.save_torrent_port(window, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "random-torrent-port",
                                tr!("随机端口", "隨機連接埠", "Random port"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.randomize_torrent_port(window, cx);
                                },
                            )),
                        ),
                )
                .child(status)
                .children(self.torrent_port_error.clone().map(widgets::error_text)),
        )
    }

    /// DHT 引导节点一行。
    pub(super) fn render_dht_bootstrap(&self, cx: &mut Context<Self>) -> Div {
        let defaults = solen_app::default_dht_bootstrap_nodes().join(", ");
        let has_custom = !self.dht_bootstrap_nodes.is_empty();
        row(
            tr!("DHT 引导节点", "DHT 引導節點", "DHT bootstrap nodes"),
            Some(tr!(
                "冷启动加入 DHT 网络所用的多组引导节点，修改在下次启动 DHT 或检测网络时生效；DHT 状态会定期保存以加快下次启动",
                "冷啟動加入 DHT 網路所用的多組引導節點，修改在下次啟動 DHT 或檢測網路時生效；DHT 狀態會定期儲存以加快下次啟動",
                "Bootstrap nodes used for DHT cold start. Changes take effect on next DHT start or network check. DHT state is persisted periodically."
            )),
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    widgets::input_frame()
                        .w_full()
                        .child(Input::new(&self.dht_nodes_input).appearance(false)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "save-dht-nodes",
                                tr!("保存", "儲存", "Save"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.save_dht_bootstrap(window, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "reset-dht-nodes",
                                tr!("恢复默认", "恢復預設", "Reset to default"),
                                Kind::Secondary,
                            )
                            .disabled(!has_custom)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.reset_dht_bootstrap(window, cx);
                                },
                            )),
                        ),
                )
                .child(widgets::caption(tr_format!(
                    "内置默认：{defaults}",
                    "內建預設：{defaults}",
                    "Built-in default · {defaults}"
                )))
                .children(self.dht_nodes_error.clone().map(widgets::error_text)),
        )
    }

    /// 改 BT 代理：`via` 为经代理（填了端口时核对后存），否则改回直连；存进了才换。
    fn pick_torrent_proxy(&mut self, via: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.torrent_proxy_error = None;
        if via {
            self.torrent_proxy_picked = true;
            if self.torrent_address.read(cx).has_port(cx) {
                self.torrent_address
                    .update(cx, |editor, cx| editor.save(window, cx));
            }
        } else {
            // 在做的核对回来时不再存
            self.torrent_address
                .update(cx, |editor, cx| editor.cancel(cx));
            match self.tasks.read(cx).service().set_torrent_proxy(None) {
                Ok(()) => {
                    self.torrent_proxy = None;
                    self.torrent_proxy_picked = false;
                    // 检测结果（与在做的检测）是按旧的设置量的
                    self.network_report = None;
                    self.network_check = None;
                }
                Err(error) => self.torrent_proxy_error = Some(crate::i18n::error(&error)),
            }
        }
        cx.notify();
    }

    /// 存核对过的 BT 代理地址 `url`。
    pub(super) fn save_torrent_proxy(&mut self, url: hs_m3u8_core::Url, cx: &mut Context<Self>) {
        let saved = self
            .tasks
            .read(cx)
            .service()
            .set_torrent_proxy(Some(url.clone()))
            .map_err(|error| crate::i18n::error(&error));
        match saved {
            Ok(()) => {
                self.torrent_proxy = Some(url);
                self.torrent_proxy_picked = true;
                self.torrent_proxy_error = None;
                // 检测结果（与在做的检测）是按旧的设置量的
                self.network_report = None;
                self.network_check = None;
            }
            Err(reason) => self.torrent_proxy_error = Some(reason),
        }
        cx.notify();
    }

    /// 开始网络检测；在做时什么也不做。
    fn check_network(&mut self, cx: &mut Context<Self>) {
        if self.network_check.is_some() {
            return;
        }
        let handle = self.tasks.read(cx).service().check_network();
        self.network_check = Some(cx.spawn(async move |this, cx| {
            let result = match handle.await {
                Ok(result) => result.map_err(|error| crate::i18n::error(&error)),
                Err(error) => Err(tr_format!(
                    "检测时出错：{error}",
                    "檢測時出錯：{error}",
                    "Network check failed. {error}"
                )),
            };
            // 关了时不再需要结果
            let _closed = this.update(cx, |this, cx| {
                this.network_report = Some(result);
                this.network_check = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 网络检测一行。
    pub(super) fn render_network_check(&self, cx: &mut Context<Self>) -> Div {
        let running = self.network_check.is_some();
        let mut content = div().flex().flex_col().gap(px(12.)).child(
            div().flex().items_center().gap(px(12.)).child(
                Button::new(
                    "check-network",
                    if running {
                        tr!("正在检测…", "正在檢測…", "Checking…")
                    } else {
                        tr!("检测网络", "檢測網路", "Test connection")
                    },
                    Kind::Secondary,
                )
                .on_click(cx.listener(|this, _, _, cx| this.check_network(cx))),
            ),
        );
        match &self.network_report {
            Some(Ok(report)) => {
                content = content
                    .children(report.checks.iter().map(|check| {
                        widgets::check_line(check.level, check.text.get(crate::i18n::current()))
                    }))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(report.verdict.get(crate::i18n::current()).to_owned()),
                    );
            }
            Some(Err(reason)) => content = content.child(widgets::error_text(reason.clone())),
            None => {}
        }
        row(
            tr!("网络检测", "網路檢測", "Network check"),
            Some(tr!(
                "约 10 秒；使用过 BT 后才能检测端口映射与连入",
                "約 10 秒；使用過 BT 後才能檢測連接埠映射與連入",
                "Takes about 10 seconds. Port mapping and incoming connections can only be tested after using BT."
            )),
            content,
        )
    }

    /// BT 代理一行。
    pub(super) fn render_torrent_proxy(&self, cx: &mut Context<Self>) -> Div {
        let picked = self.torrent_proxy_picked;
        let edited = self.torrent_address.read(cx).edited();
        let unsaved = match &self.torrent_proxy {
            None if picked => Some(
                tr!(
                    "保存前仍为直连",
                    "儲存前仍為直接連線",
                    "Using a direct connection until saved"
                )
                .to_owned(),
            ),
            Some(url) if edited => Some(tr_format!(
                "更改尚未保存，仍使用 {}",
                "更改尚未儲存，仍使用 {}",
                "Unsaved changes. Still using {}",
                hs_m3u8_core::bare_url(url)
            )),
            _ => None,
        };
        let chips = div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .child(widgets::chip(
                "torrent-direct",
                tr!("直连", "直接連線", "Direct"),
                !picked,
                Toward::Right,
                cx.listener(|this, _, window, cx| this.pick_torrent_proxy(false, window, cx)),
            ))
            .child(widgets::chip(
                "torrent-socks",
                tr!("SOCKS5 代理", "SOCKS5 代理", "SOCKS5 proxy"),
                picked,
                Toward::Right,
                cx.listener(|this, _, window, cx| this.pick_torrent_proxy(true, window, cx)),
            ));
        let input = picked.then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(self.torrent_address.clone())
                .child(widgets::caption(tr!(
                    "主机为 IPv4 地址或主机名；DHT 需要代理支持 UDP（UDP ASSOCIATE）",
                    "主機為 IPv4 位址或主機名；DHT 需要代理支援 UDP（UDP ASSOCIATE）",
                    "Enter an IPv4 address or hostname. DHT requires UDP ASSOCIATE support."
                )))
                .children(unsaved.map(widgets::caption))
        });
        row(
            tr!("BT 代理", "BT 代理", "BT proxy"),
            Some(tr!("用于节点、tracker 与 DHT，与「下载」中的代理相互独立", "用於節點、tracker 與 DHT，與「下載」中的代理相互獨立", "Applies to peers, trackers and DHT independently of your download proxy.")),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(chips)
                .children(input)
                .children(self.torrent_proxy_error.clone().map(widgets::error_text))
                .child(widgets::caption(
                    tr!("许多代理服务禁止 BT，可能限速或封号；使用代理时外部节点无法连入；更改只对新建立的连接生效", "許多代理服務禁止 BT，可能限速或封號；使用代理時外部節點無法連入；更改只對新建立的連接生效", "Many providers restrict BT and may throttle or suspend accounts. A proxy prevents incoming connections. Changes affect new connections only."),
                )),
        )
    }
}
