//! 首页与新建舞台：无任务时全窗居中；有任务时可在右侧舞台或单栏新建页随时回到这里。
//! 采用垂直中轴「同框双模切换器」（`立即下载` / `● 直播预约`）+ 一体化单行输入栏：
//! - 「立即下载」模式下输入栏内嵌后处理预设与种子文件入口，栏下方保持纯净留白；
//! - 「直播预约」模式下日蚀光冕切换为直播守候态，复用同一输入栏并在下方居中浮现四项紧凑守候参数胶囊。

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, point, px,
};
use hs_m3u8_core::Proxy;
use solen_scene::Mode;

use super::Shell;
use super::column::clipboard_hint;
use super::paste::{HomeMode, InlinePostprocessView};
use super::popovers::LiveResDropdown;
use super::skeleton::{BACK_TOP, Layout};
use crate::settings::Section;
use crate::stage::{self, Big, Readout};
use crate::widgets::{self, Button, Kind, Size};
use crate::{format, theme};

/// 以 900 点高的窗口为准：圆盘的半径、圆心离顶、圆盘到双模胶囊栈的间距。窗口矮时按高度缩，半径不小于 [`MIN_RADIUS`]。
const BASE_HEIGHT: f32 = 900.;
const RADIUS: f32 = 168.;
const MIN_RADIUS: f32 = 110.;
const CENTER_TOP: f32 = 348.;
const DISC_GAP: f32 = 58.;
/// 一体化单行输入栏的标准最大宽；窗口窄时两边各留 [`SIDE`]。
const BAR_WIDTH: f32 = 656.;
const SIDE: f32 = 20.;
/// 底部环境状态行离窗口底边多远。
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
        let max_left = (area_right - bar_width).max(area_left);
        let bar_left = (center.0 - bar_width / 2.).clamp(area_left, max_left);

        let is_live = self.home_mode == HomeMode::LiveReservation;
        let tasks = self.tasks.read(cx);
        let has_items = tasks.has_workspace_items();
        let show_single_back = stage_layout.is_none() && has_items;

        // 同步本帧「立即下载」输入栏内嵌后处理芯片的只读展示状态
        {
            let pp_open = self.popover == Some(super::Popover::StandbyPostprocess);
            let pp_label = super::popovers::inline_binding_short_label(
                &self.new_download_postprocess,
                tasks.pipeline_presets(),
            );
            let pp_explicit = matches!(
                self.new_download_postprocess,
                solen_app::TaskPostprocessBinding::Preset { .. }
                    | solen_app::TaskPostprocessBinding::Steps { .. }
            );
            *self.inline_pp.borrow_mut() = InlinePostprocessView {
                label: pp_label.into(),
                explicit: pp_explicit,
                open: pp_open,
                show_prefix: bar_width >= 560.,
            };
        }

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

        let (disc_mode, disc_readout) = if is_live {
            (
                Mode::Recording {
                    hour: 0.36,
                    rate: 250_000.0,
                },
                Readout {
                    state: tr!("预约守候", "預約守候", "Live watch").into(),
                    tone: theme::live(),
                    big: Big::Phrase(
                        tr!("粘贴直播间地址", "貼上直播間網址", "Paste stream URL").to_owned(),
                    ),
                    line: tr!(
                        "开播前静默检测，开播后自动录制",
                        "開播前靜默檢測，開播後自動錄製",
                        "Checks silently until live, then auto-records"
                    )
                    .to_owned(),
                },
            )
        } else {
            (
                Mode::Standby,
                Readout {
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
            )
        };
        let disc = stage::disc(
            point(px(center.0), px(center.1)),
            radius,
            disc_mode,
            stage::readout(&disc_readout, radius),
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

        // 垂直中轴双模切换胶囊：[ 立即下载 | ● 直播预约 ]
        let mode_capsule = div()
            .id("home-mode-capsule")
            .p(px(3.))
            .rounded_full()
            .border_1()
            .border_color(theme::outline())
            .bg(theme::alpha(theme::moon(), 0.88))
            .flex()
            .items_center()
            .gap(px(2.))
            .child(
                div()
                    .id("home-mode-download")
                    .h(px(28.))
                    .px(px(15.))
                    .rounded_full()
                    .border_1()
                    .border_color(if !is_live {
                        theme::alpha(theme::ink(), 0.16)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .bg(if !is_live {
                        theme::alpha(theme::ink(), 0.10)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .text_size(px(12.5))
                    .font_weight(if !is_live {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if !is_live {
                        theme::ink()
                    } else {
                        theme::ink_2()
                    })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_home_mode(HomeMode::Download, true, window, cx);
                    }))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.set_home_mode(HomeMode::Download, true, window, cx);
                        }
                    }))
                    .child(tr!("立即下载", "立即下載", "Download now")),
            )
            .child(
                div()
                    .id("standby-live-reservation-btn")
                    .h(px(28.))
                    .px(px(15.))
                    .rounded_full()
                    .border_1()
                    .border_color(if is_live {
                        theme::alpha(theme::live(), 0.48)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .bg(if is_live {
                        theme::alpha(theme::live(), 0.18)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| s.text_color(theme::ink()))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(12.5))
                    .font_weight(if is_live {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if is_live {
                        theme::ink()
                    } else {
                        theme::ink_2()
                    })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_home_mode(HomeMode::LiveReservation, true, window, cx);
                    }))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.set_home_mode(HomeMode::LiveReservation, true, window, cx);
                        }
                    }))
                    .child(widgets::dot(theme::live(), 6.))
                    .child(tr!("直播预约", "直播預約", "Live schedule")),
            );

        // 仅在「直播预约」模式下浮现的居中紧凑守候参数条
        let live_params_row = is_live.then(|| {
            let draft = &self.home_live_draft;
            let poll_val = tr_format!(
                "每 {} 秒",
                "每 {} 秒",
                "Every {}s",
                draft.poll_interval_secs
            );
            let seg_val = match draft.segment_minutes {
                Some(mins) => tr_format!("每 {mins} 分钟", "每 {mins} 分鐘", "Every {mins}m"),
                None => tr!("不分段", "不分段", "Continuous").to_owned(),
            };
            let pp_val = super::live_stage::reservation_postprocess_label(
                draft.postprocess_preset_id.as_deref(),
                tasks.pipeline_presets(),
            );
            let win_val = draft.watch_window.short_label().to_owned();

            let make_pill = |id: &'static str,
                             anchor_key: &'static str,
                             prefix: &'static str,
                             val: String,
                             target: LiveResDropdown| {
                let is_open = self.popover == Some(super::Popover::LiveResDropdown(target));
                div()
                    .id(id)
                    .relative()
                    .h(px(32.))
                    .px(px(12.))
                    .rounded_full()
                    .border_1()
                    .border_color(if is_open {
                        theme::alpha(theme::live(), 0.65)
                    } else {
                        theme::alpha(theme::live(), 0.30)
                    })
                    .bg(if is_open {
                        theme::alpha(theme::live(), 0.16)
                    } else {
                        theme::alpha(theme::moon(), 0.86)
                    })
                    .hover(|s| {
                        s.border_color(theme::alpha(theme::live(), 0.55))
                            .bg(theme::alpha(theme::live(), 0.10))
                    })
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.5))
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_popover(super::Popover::LiveResDropdown(target), cx);
                    }))
                    .on_key_down(cx.listener(move |this, event, _, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.toggle_popover(super::Popover::LiveResDropdown(target), cx);
                        }
                    }))
                    .child(div().text_color(theme::ink_2()).child(prefix))
                    .child(
                        div()
                            .max_w(px(140.))
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(val),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(if is_open {
                                theme::live()
                            } else {
                                theme::ink_3()
                            })
                            .child(if is_open { "▴" } else { "▾" }),
                    )
                    .child(widgets::anchor_probe(&self.anchors, anchor_key))
            };

            div()
                .id("home-live-params-row")
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(make_pill(
                    "live-res-poll-trigger",
                    "live-res-poll-trigger",
                    tr!("检测", "檢測", "Check"),
                    poll_val,
                    LiveResDropdown::PollInterval,
                ))
                .child(make_pill(
                    "live-res-seg-trigger",
                    "live-res-seg-trigger",
                    tr!("分段", "分段", "Split"),
                    seg_val,
                    LiveResDropdown::Segment,
                ))
                .child(make_pill(
                    "live-res-pp-trigger",
                    "live-res-pp-trigger",
                    tr!("录完处理", "錄完處理", "Post"),
                    pp_val,
                    LiveResDropdown::Postprocess,
                ))
                .child(make_pill(
                    "live-res-win-trigger",
                    "live-res-win-trigger",
                    tr!("时段", "時段", "Window"),
                    win_val,
                    LiveResDropdown::WatchWindow,
                ))
        });

        let below = div()
            .absolute()
            .left(px(bar_left))
            .top(px(center.1
                + radius
                + (DISC_GAP * scale).clamp(24., DISC_GAP)))
            .w(px(bar_width))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(13.))
            .child(mode_capsule)
            .child(self.paste.clone())
            .children(live_params_row)
            .children(
                self.clipboard
                    .as_ref()
                    .filter(|_| !is_live)
                    .map(|clip| div().w_full().child(clipboard_hint(clip, cx))),
            )
            .when(!is_live && !browse_shortcuts.is_empty(), |col| {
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
        let folder_full: SharedString = tasks.folder().display().to_string().into();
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
            .min_w_0()
            .max_w(px(260.))
            .truncate()
            .cursor_pointer()
            .hover(|s| s.text_color(theme::ink()))
            .tooltip(move |window, cx| {
                let tip = folder_full.clone();
                Tooltip::element(move |_, _| {
                    div()
                        .max_w(px(520.))
                        .text_size(px(12.))
                        .text_color(theme::ink())
                        .child(tip.clone())
                })
                .build(window, cx)
            })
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
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_popover(cx);
                            this.set_home_mode(HomeMode::Download, false, window, cx);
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
