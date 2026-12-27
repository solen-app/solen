//! 首页与新建舞台：无任务时全窗居中；有任务时可在右侧舞台或单栏新建页随时回到这里，
//! 包含粘贴栏、剪贴板提示、已装插件快捷浏览入口，以及底部四大环境状态。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, point, px,
};
use hs_m3u8_core::Proxy;
use solen_scene::Mode;

use super::Shell;
use super::column::clipboard_hint;
use super::skeleton::{BACK_TOP, Layout};
use crate::settings::Section;
use crate::stage::{self, Big, Readout};
use crate::widgets::{Button, Kind, Size};
use crate::{format, theme};

/// 以 900 点高的窗口为准：圆盘的半径、圆心离顶、圆盘到粘贴栏的间距。窗口矮时按高度缩，半径不小于 [`MIN_RADIUS`]。
const BASE_HEIGHT: f32 = 900.;
const RADIUS: f32 = 168.;
const MIN_RADIUS: f32 = 110.;
const CENTER_TOP: f32 = 348.;
const BAR_GAP: f32 = 104.;
/// 粘贴栏的宽；窗口窄时两边各留 [`SIDE`]。
const BAR_WIDTH: f32 = 640.;
const SIDE: f32 = 20.;
/// 底部那一行离窗口底边多远。
const FOOT_BOTTOM: f32 = 20.;

impl Shell {
    /// 渲染新建 / 就绪首页：`stage_layout` 为 `Some(layout)` 时在双栏右侧舞台内居中，为 `None` 时占满窗口居中。
    pub(super) fn render_home_stage(
        &self,
        stage_layout: Option<Layout>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let scale = height / BASE_HEIGHT;
        let (area_left, area_right, center, radius) = match stage_layout {
            Some(layout) => (
                layout.left,
                layout.right,
                layout.center,
                layout.radius.min(156.),
            ),
            None => {
                let radius = (RADIUS * scale).clamp(MIN_RADIUS, RADIUS);
                (
                    SIDE,
                    width - SIDE,
                    (
                        width / 2.,
                        (CENTER_TOP * scale).max(BACK_TOP + 48. + radius),
                    ),
                    radius,
                )
            }
        };
        let area_width = (area_right - area_left).max(240.);
        let bar_width = BAR_WIDTH.min(area_width);
        let bar_left = area_left + (area_width - bar_width) / 2.;
        let tasks = self.tasks.read(cx);
        let has_items = tasks.has_workspace_items();
        let show_single_back = stage_layout.is_none() && has_items;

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

        let browse_shortcuts: Vec<AnyElement> = tasks
            .service()
            .plugins()
            .into_iter()
            .filter(|info| info.enabled && info.provides.is_none() && !info.ui_entries.is_empty())
            .flat_map(|info| {
                let plugin_id = info.id.clone();
                let plugin_name = crate::i18n::plugin(&info.name, &info.name_i18n).to_owned();
                let multi_entries = info.ui_entries.len() > 1;
                info.ui_entries.into_iter().map(move |entry| {
                    let pid = plugin_id.clone();
                    let ekey = entry.key.clone();
                    let entry_label =
                        crate::i18n::plugin(&entry.label, &entry.label_i18n).to_owned();
                    let button_text = if multi_entries {
                        format!("{plugin_name} · {entry_label}")
                    } else {
                        plugin_name.clone()
                    };
                    Button::new(
                        gpui_kit::SharedString::from(format!("home-browse-{pid}-{ekey}")),
                        button_text,
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_plugin_browse(
                            pid.clone(),
                            ekey.clone(),
                            entry_label.clone(),
                            window,
                            cx,
                        );
                    }))
                    .into_any_element()
                })
            })
            .collect();

        let pp_open = self.popover == Some(super::Popover::StandbyPostprocess);
        let pp_label = super::popovers::binding_short_label(
            &self.new_download_postprocess,
            tasks.pipeline_presets(),
        );
        let pp_explicit = matches!(
            self.new_download_postprocess,
            solen_app::TaskPostprocessBinding::Preset { .. }
                | solen_app::TaskPostprocessBinding::Steps { .. }
        );
        let live_open = self.popover == Some(super::Popover::LiveReservation);
        let active_live_count = tasks.active_live_reservation_count();

        let postprocess_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .id("standby-postprocess-trigger")
                    .relative()
                    .h(px(30.))
                    .px(px(11.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if pp_open || pp_explicit {
                        theme::alpha(theme::accent(), 0.52)
                    } else {
                        theme::rule()
                    })
                    .bg(if pp_open || pp_explicit {
                        theme::alpha(theme::accent(), 0.12)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_popover(super::Popover::StandbyPostprocess, cx);
                    }))
                    .child(div().text_color(theme::ink_3()).child(tr!(
                        "下载后处理：",
                        "下載後處理：",
                        "Post-process:"
                    )))
                    .child(
                        div()
                            .text_color(if pp_explicit {
                                theme::accent()
                            } else {
                                theme::ink()
                            })
                            .child(pp_label),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme::ink_3())
                            .child(if pp_open { "▴" } else { "▾" }),
                    )
                    .child(crate::widgets::anchor_probe(
                        &self.anchors,
                        "standby-postprocess",
                    )),
            )
            .child(
                div()
                    .id("standby-live-reservation-btn")
                    .h(px(30.))
                    .px(px(11.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if live_open || active_live_count > 0 {
                        theme::alpha(theme::live(), 0.5)
                    } else {
                        theme::rule()
                    })
                    .bg(if live_open {
                        theme::alpha(theme::live(), 0.14)
                    } else {
                        theme::wash()
                    })
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(if active_live_count > 0 {
                        theme::ink()
                    } else {
                        theme::ink_2()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_live_reservation_popover(window, cx);
                    }))
                    .when(active_live_count > 0, |btn| {
                        btn.child(crate::widgets::dot(theme::live(), 6.))
                    })
                    .child(if active_live_count > 0 {
                        tr_format!(
                            "直播预约 ({active_live_count})",
                            "直播預約 ({active_live_count})",
                            "Live schedule ({active_live_count})"
                        )
                    } else {
                        tr!("直播预约", "直播預約", "Live schedule").to_owned()
                    }),
            );

        let below = div()
            .absolute()
            .left(px(bar_left))
            .top(px(center.1 + radius + (BAR_GAP * scale).max(28.)))
            .w(px(bar_width))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.paste.clone())
            .child(postprocess_row)
            .children(self.clipboard.as_ref().map(|clip| clipboard_hint(clip, cx)))
            .when(!browse_shortcuts.is_empty(), |col| {
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::ink_3())
                                .child(tr!("从插件浏览", "從外掛瀏覽", "Browse plugins")),
                        )
                        .children(browse_shortcuts),
                )
            });

        let browser_connected = tasks.any_browser_connected();
        let folder_text = {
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
        };
        let folder_item = div()
            .id("standby-folder-status")
            .max_w(px(260.))
            .truncate()
            .cursor_pointer()
            .hover(|s| s.text_color(theme::ink()))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings_at(Section::Download, window, cx);
            }))
            .child(folder_text);
        let network_item = div()
            .id("standby-network-status")
            .cursor_pointer()
            .hover(|s| s.text_color(theme::ink()))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings_at(Section::Download, window, cx);
            }))
            .child(network);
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
        let pikpak_item = div()
            .id("standby-pikpak-status")
            .cursor_pointer()
            .hover(|s| s.text_color(theme::ink()))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings_at(Section::Cloud, window, cx);
            }))
            .child(pikpak);
        let foot = div()
            .absolute()
            .left(px(area_left))
            .right(px(width - area_right))
            .bottom(px(FOOT_BOTTOM))
            .px(px(12.))
            .flex()
            .flex_wrap()
            .justify_center()
            .items_center()
            .gap_x(px(20.))
            .gap_y(px(6.))
            .text_size(px(12.))
            .text_color(theme::ink_3())
            .child(folder_item)
            .child(network_item)
            .child(browser_item)
            .child(pikpak_item);
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .when(show_single_back, |el| {
                el.child(
                    div().absolute().left(px(SIDE)).top(px(BACK_TOP)).child(
                        Button::new(
                            "home-back-to-list",
                            tr!("‹ 任务", "‹ 任務", "‹ Tasks"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.viewing = false;
                            cx.notify();
                        })),
                    ),
                )
            })
            .child(disc)
            .child(below)
            .child(foot)
    }
}
