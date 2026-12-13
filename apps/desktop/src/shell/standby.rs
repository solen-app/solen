//! 待机：没有任务时。没有列表一栏；圆盘在窗口正中（日冕从它边上放出），粘贴栏在它下面居中，再下面是剪贴板提示，
//! 窗口底部一行写新任务存到哪、经哪里走、PikPak 登录了没有。有了第一个任务，圆盘滑到右边，列表出现。

use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, point, px,
};
use hs_m3u8_core::Proxy;
use solen_scene::Mode;

use super::Shell;
use super::column::clipboard_hint;
use crate::stage::{self, Big, Readout};
use crate::{format, theme};

/// 以 900 点高的窗口为准：圆盘的半径、圆心离顶、圆盘到粘贴栏的间距。窗口矮时按高度缩，半径不小于 [`MIN_RADIUS`]。
const BASE_HEIGHT: f32 = 900.;
const RADIUS: f32 = 168.;
const MIN_RADIUS: f32 = 110.;
const CENTER_TOP: f32 = 366.;
const BAR_GAP: f32 = 130.;
/// 粘贴栏的宽；窗口窄时两边各留 [`SIDE`]。
const BAR_WIDTH: f32 = 640.;
const SIDE: f32 = 20.;
/// 底部那一行离窗口底边多远。
const FOOT_BOTTOM: f32 = 22.;

impl Shell {
    pub(super) fn render_standby(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let scale = height / BASE_HEIGHT;
        let radius = (RADIUS * scale).clamp(MIN_RADIUS, RADIUS);
        let center = (width / 2., CENTER_TOP * scale);
        let bar_width = BAR_WIDTH.min(width - 2. * SIDE);
        let tasks = self.tasks.read(cx);
        let network = match self.configured.as_ref().map(|settings| &settings.proxy) {
            Ok(Proxy::System) => tr!("网络跟随系统", "網路跟隨系統", "System proxy").to_owned(),
            Ok(Proxy::Direct) => tr!("网络直连", "網路直接連線", "Direct connection").to_owned(),
            Ok(Proxy::Url(_)) => {
                tr!("网络使用指定代理", "網路使用指定代理", "Custom proxy").to_owned()
            }
            Err(reason) => tr_format!(
                "无法读取网络设置：{reason}",
                "無法讀取網路設定：{reason}",
                "Could not read network settings. {reason}"
            ),
        };
        let pikpak = match &tasks.pikpak().user {
            Some(Ok(_)) => tr!("PikPak 已登录", "PikPak 已登入", "PikPak signed in").to_owned(),
            Some(Err(reason)) => reason.clone(),
            None => tr!("PikPak 未登录", "PikPak 未登入", "PikPak signed out").to_owned(),
        };
        let disc = stage::disc(
            point(px(center.0), px(center.1)),
            radius,
            Mode::Standby,
            stage::readout(
                &Readout {
                    state: tr!("就绪", "就緒", "Ready").into(),
                    tone: theme::accent(),
                    big: Big::Phrase(
                        tr!("粘贴链接开始", "貼上連結開始", "Paste a link").to_owned(),
                    ),
                    line: tr!(
                        "m3u8、有视频的网页、文件、磁力与种子",
                        "m3u8、有影片的網頁、檔案、磁力與種子",
                        "HLS, web video, files, magnets and torrents"
                    )
                    .to_owned(),
                },
                radius,
            ),
            cx,
        );
        let below = div()
            .absolute()
            .left(px((width - bar_width) / 2.))
            .top(px(center.1 + radius + (BAR_GAP * scale).max(32.)))
            .w(px(bar_width))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(self.paste.clone())
            .children(self.clipboard.as_ref().map(|clip| clipboard_hint(clip, cx)));
        let browser_connected = tasks.any_browser_connected();
        let browser_item = div()
            .id("standby-browser-status")
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .hover(|s| s.text_color(theme::ink()))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_browser_settings(window, cx);
            }))
            .child(tr!("浏览器", "瀏覽器", "Browser"))
            .child(if browser_connected {
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(div().size(px(6.)).rounded_full().bg(theme::accent()))
                    .child(div().text_color(theme::ink_2()).child(tr!(
                        "已连接",
                        "已連線",
                        "Connected"
                    )))
            } else {
                div().text_color(theme::ink_3()).child(tr!(
                    "· 未连接",
                    "· 未連線",
                    "· Not connected"
                ))
            });
        let foot = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(FOOT_BOTTOM))
            .flex()
            .justify_center()
            .items_center()
            .gap(px(22.))
            .text_size(px(12.))
            .text_color(theme::ink_3())
            .child({
                let base = format::path(tasks.folder(), self.home.as_deref());
                if tasks.settings().categorize {
                    tr_format!(
                        "保存到 {base} · 按类型",
                        "儲存到 {base} · 依類型",
                        "Save to {base} · By type"
                    )
                } else {
                    tr_format!("保存到 {base}", "儲存到 {base}", "Save to {base}")
                }
            })
            .child(network)
            .child(browser_item)
            .child(pikpak);
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(disc)
            .child(below)
            .child(foot)
    }
}
