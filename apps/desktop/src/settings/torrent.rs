//! 「BT」一组：下完后的做种、上传限速、BT 经的代理与网络检测。

use std::num::NonZeroU32;

use gpui_kit::{Context, Div, FontWeight, ParentElement as _, Styled as _, Window, div, px};
use hs_dlx_app::Seeding;

use super::{SettingsView, row};
use crate::widgets::{self, Button, Kind, Toward};

/// 做种的几种选择：名字与设置。「分享率 1.0 或 24 小时」为默认（见 [`Seeding::default`]）
const SEEDING_CHOICES: [(&str, &str); 3] = [
    ("seed-off", "下载后不做种"),
    ("seed-default", "分享率 1.0 或 24 小时"),
    ("seed-forever", "手动停止"),
];

/// 上传限速的几档：名字与字节每秒（None 为不限）。
const UPLOAD_CHOICES: [(&str, &str, Option<u32>); 4] = [
    ("upload-none", "不限", None),
    ("upload-512k", "512 KB/s", Some(512 << 10)),
    ("upload-2m", "2 MB/s", Some(2 << 20)),
    ("upload-10m", "10 MB/s", Some(10 << 20)),
];

impl SettingsView {
    /// 换做种的设置：存进了才选中，在做种的随即照它判停不停。
    fn pick_seeding(&mut self, picked: Seeding, cx: &mut Context<Self>) {
        match self.tasks.read(cx).service().set_seeding(picked) {
            Ok(()) => {
                self.seeding = picked;
                self.seeding_error = None;
            }
            Err(error) => self.seeding_error = Some(error.to_string()),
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
            Err(error) => self.seeding_error = Some(error.to_string()),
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
        let seeding = SEEDING_CHOICES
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
        let upload = UPLOAD_CHOICES.into_iter().map(|(id, label, limit)| {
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
                "做种",
                Some(
                    "BT 任务下载完成后继续上传；更改对做种中的任务立即生效；退出应用时停止，下次打开后继续",
                ),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(div().flex().flex_wrap().gap(px(8.)).children(seeding))
                    .children(self.seeding_error.clone().map(widgets::error_text)),
            ),
            row(
                "上传限速",
                Some("BT 所有任务合计"),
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
                Err(error) => self.torrent_proxy_error = Some(error.to_string()),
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
            .map_err(|error| error.to_string());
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
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(error) => Err(format!("检测时出错：{error}")),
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
                        "正在检测…"
                    } else {
                        "检测网络"
                    },
                    Kind::Secondary,
                )
                .on_click(cx.listener(|this, _, _, cx| this.check_network(cx))),
            ),
        );
        match &self.network_report {
            Some(Ok(report)) => {
                content = content
                    .children(
                        report
                            .checks
                            .iter()
                            .map(|check| widgets::check_line(check.level, &check.text)),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(report.verdict.clone()),
                    );
            }
            Some(Err(reason)) => content = content.child(widgets::error_text(reason.clone())),
            None => {}
        }
        row(
            "网络检测",
            Some("约 10 秒；使用过 BT 后才能检测端口映射与连入"),
            content,
        )
    }

    /// BT 代理一行。
    pub(super) fn render_torrent_proxy(&self, cx: &mut Context<Self>) -> Div {
        let picked = self.torrent_proxy_picked;
        let edited = self.torrent_address.read(cx).edited();
        let unsaved = match &self.torrent_proxy {
            None if picked => Some("保存前仍为直连".to_owned()),
            Some(url) if edited => Some(format!(
                "更改尚未保存，仍使用 {}",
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
                "直连",
                !picked,
                Toward::Right,
                cx.listener(|this, _, window, cx| this.pick_torrent_proxy(false, window, cx)),
            ))
            .child(widgets::chip(
                "torrent-socks",
                "SOCKS5 代理",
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
                .child(widgets::caption(
                    "主机为 IPv4 地址或主机名；DHT 需要代理支持 UDP（UDP ASSOCIATE）",
                ))
                .children(unsaved.map(widgets::caption))
        });
        row(
            "BT 代理",
            Some("用于节点、tracker 与 DHT，与「下载」中的代理相互独立"),
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(chips)
                .children(input)
                .children(self.torrent_proxy_error.clone().map(widgets::error_text))
                .child(widgets::caption(
                    "许多代理服务禁止 BT，可能限速或封号；使用代理时外部节点无法连入；更改只对新建立的连接生效",
                )),
        )
    }
}
