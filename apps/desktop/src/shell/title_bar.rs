//! 顶栏：标志与名字，右边是有新版本时的提示、进行中的任务数、总速度与保存目录所在盘的可用空间。

use std::time::Instant;

use gpui_kit::component::TitleBar;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, canvas, div, px,
};

use super::Shell;
use crate::tasks::Tasks;
use crate::ui::TITLE_HEIGHT;
use crate::widgets::ring;
use crate::{format, theme};

/// 标志的小环（画到 [`ring::LOGO_ARC`]）的边长与环宽。
const LOGO: f32 = 18.;
const LOGO_WIDTH: f32 = 2.4;
/// 标志离红绿灯多远、与名字的间距、右边状态离窗口边多远。
const LOGO_MARGIN: f32 = 14.;
const LOGO_GAP: f32 = 9.;
const STATUS_MARGIN: f32 = 20.;
/// 可用空间少于这么多时标成警告色：约 10 Mbps 的视频再下十几分钟就满。
const LOW_SPACE: u64 = 1 << 30;
/// 设置按钮的边长。
const SETTINGS: f32 = 34.;

impl Shell {
    /// `single` 为单栏（窗口窄）：可用空间只在不足时写。
    pub(super) fn render_header(
        &self,
        tasks: &Tasks,
        now: Instant,
        single: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let activity = tasks.activity(now);
        let limit = tasks.settings().download_limit;
        let speed_button = {
            let open = matches!(self.popover, Some(super::Popover::GlobalSpeed));
            let main = if single {
                tr!("队列 ▾", "佇列 ▾", "Queue ▾").to_owned()
            } else if activity.running > 0 {
                tr_format!(
                    "队列 · {} 个进行中 · ↓ {}/s",
                    "佇列 · {} 個進行中 · ↓ {}/s",
                    "Queue · {} active · ↓ {}/s",
                    activity.running,
                    format::bytes(activity.speed as u64)
                )
            } else {
                tr_format!(
                    "队列 · 同时下载 {} 项",
                    "佇列 · 同時下載 {} 項",
                    "Queue · {} concurrent",
                    tasks.settings().max_concurrent
                )
            };
            let cap = limit.filter(|_| !single).map(|bps| {
                tr_format!(
                    "· 限 {}",
                    "· 限 {}",
                    "· Limit {}",
                    format::speed_limit(bps.get())
                )
            });
            div()
                .id("global-speed-btn")
                .occlude()
                .px(px(8.))
                .py(px(4.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .when(open, |el| el.bg(theme::hover()).text_color(theme::ink()))
                .when(!open, |el| {
                    el.hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_global_speed_popover(window, cx);
                }))
                .child(main)
                .children(cap.map(|text| div().text_color(theme::ink_3()).child(text)))
        };
        // 可用空间：不足或读不出时标警告色，只标这一段
        let space = tasks.free_space().map(|free| match free {
            Ok(bytes) => (
                tr_format!("可用 {}", "可用 {}", "{} free", format::bytes(*bytes)),
                *bytes < LOW_SPACE,
            ),
            Err(reason) => (reason.clone(), true),
        });
        let space = space.filter(|(_, warn)| *warn || !single);
        // TitleBar 把放子元素的整条标成拖动区。Windows 上鼠标下的命中列表里有拖动区时，系统把按下当成拖标题栏，点击
        // 到不了元素；能点的元素都要 occlude，把拖动区挡在命中列表外
        TitleBar::new()
            .h(px(TITLE_HEIGHT))
            // 透明：窗口的背景铺到顶
            .bg(gpui_kit::transparent_black())
            .border_color(gpui_kit::transparent_black())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(LOGO_GAP))
                    .ml(px(LOGO_MARGIN))
                    .child(
                        canvas(
                            |_, _, _| {},
                            |bounds, _, window, _| {
                                for (span, color) in
                                    [(1., theme::outline()), (ring::LOGO_ARC, theme::accent())]
                                {
                                    ring::arc(bounds, LOGO_WIDTH, 0., span, color, window);
                                }
                            },
                        )
                        .size(px(LOGO)),
                    )
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::BOLD)
                            .child("Solen"),
                    ),
            )
            .child(
                div()
                    .pr(px(STATUS_MARGIN))
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .children(self.updates.read(cx).pending().map(|version| {
                        div()
                            .id("update-pending")
                            .occlude()
                            .text_size(px(13.))
                            .text_color(theme::accent())
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme::ink()))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_updates(window, cx);
                            }))
                            .child(tr_format!(
                                "新版本 {version}",
                                "新版本 {version}",
                                "New version {version}"
                            ))
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(14.))
                            .text_size(px(13.))
                            .text_color(theme::ink_2())
                            .child(speed_button)
                            .children(space.map(|(text, warn)| {
                                div()
                                    .when(warn, |s| s.text_color(theme::warn()))
                                    .child(text)
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(self.plugins_button(tasks, cx))
                            .child(self.settings_button(cx)),
                    ),
            )
    }

    /// 插件页按钮：位于设置按钮左侧，已装插件有新版本时带个数。
    fn plugins_button(&self, tasks: &Tasks, cx: &Context<Self>) -> impl IntoElement {
        let on = self.plugins_open();
        let updates = tasks.plugin_updates();
        div()
            .id("plugins")
            .occlude()
            .h(px(SETTINGS))
            .min_w(px(SETTINGS))
            .px(px(if updates > 0 { 10. } else { 0. }))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .rounded(px(10.))
            .border_1()
            .cursor_pointer()
            .map(|button| {
                if on {
                    button
                        .border_color(theme::outline())
                        .bg(theme::hover())
                        .text_color(theme::accent())
                } else {
                    button
                        .border_color(gpui_kit::transparent_black())
                        .text_color(theme::ink_3())
                        .hover(|s| s.bg(theme::hover()))
                }
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_plugins(window, cx)))
            .child(Icon::new(gpui_kit::assets::IconName::Blocks).size(px(17.)))
            .when(updates > 0, |button| {
                button.child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::accent())
                        .child(updates.to_string()),
                )
            })
    }

    /// 设置的按钮：齿轮，设置开着时为主色、有底。
    fn settings_button(&self, cx: &Context<Self>) -> impl IntoElement {
        let on = self.settings_open();
        div()
            .id("settings")
            .occlude()
            .size(px(SETTINGS))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .border_1()
            .cursor_pointer()
            .map(|button| {
                if on {
                    button
                        .border_color(theme::outline())
                        .bg(theme::hover())
                        .text_color(theme::accent())
                } else {
                    button
                        .border_color(gpui_kit::transparent_black())
                        .text_color(theme::ink_3())
                        .hover(|s| s.bg(theme::hover()))
                }
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx)))
            .child(Icon::new(IconName::Settings).size(px(17.)))
    }
}
