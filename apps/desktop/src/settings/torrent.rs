//! 「BT」一组：下完后的做种、上传限速、BT 经的代理与网络检测。

use std::num::NonZeroU32;

use gpui_kit::{Context, Div, FontWeight, ParentElement as _, Styled as _, Window, div, px};
use solen_app::Seeding;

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
    fn pick_seeding(&mut self, picked: Seeding, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_seeding(picked) {
            Ok(()) => {
                self.seeding = picked;
                self.seeding_error = None;
            }
            Err(error) => self.seeding_error = Some(crate::i18n::error(&error)),
        }
        cx.notify();
    }

    /// 换上传限速：存进了才选中。
    fn pick_upload(&mut self, picked: Option<NonZeroU32>, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_upload_limit(picked) {
            Ok(()) => {
                self.upload_limit = picked;
                self.seeding_error = None;
            }
            Err(error) => self.seeding_error = Some(crate::i18n::error(&error)),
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
                    cx.listener(move |this, _, _, cx| this.pick_seeding(value, cx)),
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
                    .children(self.seeding_error.clone().map(widgets::error_text)),
            ),
            row(
                tr!("上传限速", "上傳限速", "Upload limit"),
                Some(tr!(
                    "BT 所有任务合计",
                    "BT 所有任務合計",
                    "Shared by all BT tasks"
                )),
                div().flex().flex_wrap().gap(px(8.)).children(upload),
            ),
        ]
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
