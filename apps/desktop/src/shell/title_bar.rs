//! 顶栏：标志与名字，右边是有新版本时的提示、进行中的任务数、总速度与保存目录所在盘的可用空间。

use gpui_kit::component::TitleBar;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, canvas, div, px,
};

use super::Shell;
use crate::places::WorkspaceSection;
use crate::tasks::Tasks;
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, ring};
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
        single: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let activity = tasks.activity();
        let active = activity.running > 0;
        let speed_text = format!("{}/s", format::bytes(activity.speed.max(0.) as u64));
        let limit_badge = tasks.settings().download_limit.map(|bps| {
            let rate = format::speed_limit(bps.get());
            tr_format!("限 {rate}", "限 {rate}", "Cap {rate}")
        });
        let open = matches!(self.popover, Some(super::Popover::GlobalSpeed));
        let in_download_view = self.overlay.is_none() && self.section == WorkspaceSection::Download;
        let caps = self.places.read(cx).capabilities();
        let show_switcher = caps.show_section_switcher;
        let show_cmdk_btn = caps.show_section_switcher || caps.has_search;
        let cmdk_open = self.places.read(cx).is_cmdk_open();

        // 顶栏实时流量胶囊：在非「下载」功能区或打开覆层时点击一键直回「下载」；已在「下载」时切换限速与并发面板
        let download_settings = div()
            .id("global-speed-btn")
            .occlude()
            .flex_none()
            .h(px(30.))
            .px(px(11.))
            .rounded(px(9.))
            .border_1()
            .border_color(if open {
                theme::alpha(theme::accent(), 0.55)
            } else if active || limit_badge.is_some() {
                theme::outline()
            } else {
                theme::rule()
            })
            .bg(if open {
                theme::alpha(theme::accent(), 0.14)
            } else {
                theme::wash()
            })
            .flex()
            .items_center()
            .gap(px(8.))
            .text_size(px(12.5))
            .text_color(theme::ink_2())
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .hover(|s| {
                s.bg(theme::alpha(theme::accent(), 0.12))
                    .border_color(theme::alpha(theme::accent(), 0.45))
                    .text_color(theme::ink())
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if !in_download_view {
                    this.switch_workspace_section(WorkspaceSection::Download, window, cx);
                } else {
                    this.toggle_global_speed_popover(window, cx);
                }
            }))
            .on_key_down(cx.listener(move |this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    if !in_download_view {
                        this.switch_workspace_section(WorkspaceSection::Download, window, cx);
                    } else {
                        this.toggle_global_speed_popover(window, cx);
                    }
                }
            }))
            .when(active && !single, |pill| {
                pill.child(crate::widgets::dot(theme::accent(), 6.))
                    .child(tr_format!(
                        "{} 进行中 ·",
                        "{} 進行中 ·",
                        "{} active ·",
                        activity.running
                    ))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(format!("↓ {speed_text}")),
                    )
            })
            .when(!active || single, |pill| {
                pill.child(tr!("队列与限速", "佇列與限速", "Queue & limits"))
            })
            .when_some(limit_badge.filter(|_| !single), |pill, cap| {
                pill.child(
                    div()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(5.))
                        .bg(theme::alpha(theme::accent(), 0.15))
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::accent())
                        .child(cap),
                )
            })
            .child(
                div()
                    .text_color(if open {
                        theme::accent()
                    } else {
                        theme::ink_3()
                    })
                    .child(if open { "▴" } else { "▾" }),
            );
        let (ready_version, pending_version, restart_after_queue) = {
            let updates = self.updates.read(cx);
            (
                updates.ready_version(),
                updates.pending(),
                updates.restart_after_queue(),
            )
        };
        let update_popover_open = matches!(self.popover, Some(super::Popover::UpdateReady));
        let busy_tasks = tasks.busy();
        let update_chip = if let Some(version) = ready_version {
            let label = if restart_after_queue {
                tr_format!(
                    "队列完成后重启 v{version}",
                    "佇列完成後重新啟動 v{version}",
                    "Restart after queue · v{version}"
                )
            } else if single {
                tr_format!(
                    "重启更新 v{version}",
                    "重新啟動更新 v{version}",
                    "Restart · v{version}"
                )
            } else {
                tr_format!(
                    "新版本 v{version} 已就绪 · 重启更新",
                    "新版本 v{version} 已就緒 · 重新啟動更新",
                    "v{version} ready · Restart to update"
                )
            };
            Some(
                div()
                    .id("update-ready-pill")
                    .occlude()
                    .flex_none()
                    .h(px(30.))
                    .px(px(11.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if update_popover_open || restart_after_queue {
                        theme::alpha(theme::accent(), 0.65)
                    } else {
                        theme::alpha(theme::accent(), 0.42)
                    })
                    .bg(if update_popover_open || restart_after_queue {
                        theme::alpha(theme::accent(), 0.2)
                    } else {
                        theme::alpha(theme::accent(), 0.13)
                    })
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .hover(|s| {
                        s.bg(theme::alpha(theme::accent(), 0.22))
                            .border_color(theme::alpha(theme::accent(), 0.65))
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        let waiting = this.updates.read(cx).restart_after_queue();
                        if busy_tasks == 0 && !waiting {
                            this.updates
                                .update(cx, |updates, cx| updates.apply_ready_and_restart(cx));
                        } else {
                            this.toggle_popover(super::Popover::UpdateReady, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |this, event, _window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            let waiting = this.updates.read(cx).restart_after_queue();
                            if busy_tasks == 0 && !waiting {
                                this.updates
                                    .update(cx, |updates, cx| updates.apply_ready_and_restart(cx));
                            } else {
                                this.toggle_popover(super::Popover::UpdateReady, cx);
                            }
                        }
                    }))
                    .child(crate::widgets::dot(theme::accent(), 6.))
                    .child(label)
                    .into_any_element(),
            )
        } else {
            pending_version.map(|version| {
                div()
                    .id("update-pending")
                    .occlude()
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .text_size(px(13.))
                    .text_color(theme::accent())
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .hover(|s| s.text_color(theme::ink()))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_updates(window, cx);
                    }))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.open_updates(window, cx);
                        }
                    }))
                    .child(tr_format!(
                        "新版本 {version}",
                        "新版本 {version}",
                        "New version {version}"
                    ))
                    .into_any_element()
            })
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
        let modes_pill =
            show_switcher.then(|| self.render_modes_switcher(caps.has_video, caps.has_places, cx));
        let cmdk_button = show_cmdk_btn.then(|| self.cmdk_button(cmdk_open, cx));

        TitleBar::new()
            .relative()
            .h(px(TITLE_HEIGHT))
            // 透明：窗口的背景铺到顶
            .bg(gpui_kit::transparent_black())
            .border_color(gpui_kit::transparent_black())
            .child(
                div()
                    .id("brand-home")
                    .occlude()
                    .flex()
                    .items_center()
                    .gap(px(LOGO_GAP))
                    .ml(px(LOGO_MARGIN))
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .hover(|s| s.bg(theme::wash()))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.switch_workspace_section(WorkspaceSection::Download, window, cx);
                        this.show_home_stage(false, window, cx);
                    }))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.switch_workspace_section(WorkspaceSection::Download, window, cx);
                            this.show_home_stage(false, window, cx);
                        }
                    }))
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
            .when_some(modes_pill.filter(|_| single), |bar, pill| bar.child(pill))
            .when_some(
                (!single)
                    .then(|| {
                        show_switcher.then(|| {
                            self.render_modes_switcher(caps.has_video, caps.has_places, cx)
                        })
                    })
                    .flatten(),
                |bar, pill| {
                    bar.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(pill),
                    )
                },
            )
            .child(
                div()
                    .pr(px(STATUS_MARGIN))
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .children(update_chip)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .text_size(px(12.5))
                            .text_color(theme::ink_3())
                            .child(download_settings)
                            .children(space.map(|(text, warn)| {
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .when(warn, |s| s.text_color(theme::warn()))
                                    .child(text)
                            }))
                            .children(cmdk_button),
                    )
                    .child(div().w(px(1.)).h(px(14.)).bg(theme::rule()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(self.toolbox_button(tasks, cx))
                            .child(self.plugins_button(tasks, cx))
                            .child(self.settings_button(cx)),
                    ),
            )
    }

    /// 顶栏中部功能区分段（`下载 · 影视? · 浏览`，0 个契约插件时完全不渲染）。
    fn render_modes_switcher(
        &self,
        has_video: bool,
        has_places: bool,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let mut items: Vec<(WorkspaceSection, &'static str)> =
            vec![(WorkspaceSection::Download, tr!("下载", "下載", "Downloads"))];
        if has_video {
            items.push((WorkspaceSection::Video, tr!("影视", "影視", "Video")));
        }
        if has_places {
            items.push((WorkspaceSection::Places, tr!("浏览", "瀏覽", "Browse")));
        }
        let active_sec = (self.overlay.is_none()).then_some(self.section);

        let segments: Vec<AnyElement> = items
            .into_iter()
            .map(|(sec, label)| {
                let on = active_sec == Some(sec);
                let seg = div()
                    .id(SharedString::from(format!("mode-tab-{sec:?}")))
                    .h(px(28.))
                    .px(px(15.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .font_weight(if on {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if on { theme::ink() } else { theme::ink_2() })
                    .cursor_pointer()
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_workspace_section(sec, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.switch_workspace_section(sec, window, cx);
                        }
                    }))
                    .child(label);
                let styled = if on {
                    seg.bg(gpui_kit::linear_gradient(
                        180.,
                        gpui_kit::linear_color_stop(theme::alpha(theme::ink(), 0.10), 0.),
                        gpui_kit::linear_color_stop(theme::alpha(theme::ink(), 0.04), 1.),
                    ))
                    .border_b_2()
                    .border_color(theme::alpha(theme::accent(), 0.90))
                } else {
                    seg.border_1()
                        .border_color(gpui_kit::transparent_black())
                        .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                };
                div().child(styled).into_any_element()
            })
            .collect();

        div()
            .id("title-modes-switcher")
            .occlude()
            .p(px(3.))
            .rounded(px(11.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .items_center()
            .gap(px(2.))
            .children(segments)
    }

    /// 顶栏右侧 `⌘K` 搜索与粘贴统一浮层放大镜按钮。
    fn cmdk_button(&self, on: bool, cx: &Context<Self>) -> AnyElement {
        div()
            .id("title-cmdk-btn")
            .occlude()
            .size(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(9.))
            .border_1()
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .map(|btn| {
                if on {
                    btn.border_color(theme::outline())
                        .bg(theme::hover())
                        .text_color(theme::accent())
                } else {
                    btn.border_color(gpui_kit::transparent_black())
                        .text_color(theme::ink_2())
                        .hover(|s| s.border_color(theme::rule()).bg(theme::hover()))
                }
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_cmdk_palette(window, cx);
            }))
            .on_key_down(cx.listener(|this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.toggle_cmdk_palette(window, cx);
                }
            }))
            .child(Icon::new(gpui_kit::assets::IconName::Search).size(px(15.)))
            .into_any_element()
    }

    /// 媒体处理工作台入口按钮：位于插件按钮左侧，有后台流水线作业运行时点亮后处理进度圆点与数量。
    fn toolbox_button(&self, tasks: &Tasks, cx: &Context<Self>) -> impl IntoElement {
        let on = self.toolbox_open();
        let pipeline_running = tasks.active_postprocess_count();
        let legacy_running = tasks
            .service()
            .toolbox_jobs()
            .into_iter()
            .filter(|j| j.status == solen_app::ToolboxJobStatus::Running)
            .count();
        let running = pipeline_running + legacy_running;
        let progress = tasks.active_postprocess_progress();
        let dot_color = if pipeline_running > 0 {
            theme::proc()
        } else {
            theme::accent()
        };
        div()
            .id("toolbox")
            .occlude()
            .h(px(30.))
            .px(px(10.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .rounded(px(9.))
            .border_1()
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
            .map(|button| {
                if on {
                    button
                        .border_color(theme::outline())
                        .bg(theme::hover())
                        .text_color(theme::accent())
                } else {
                    button
                        .border_color(gpui_kit::transparent_black())
                        .text_color(theme::ink_2())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                }
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_toolbox(window, cx)))
            .on_key_down(cx.listener(|this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.toggle_toolbox(window, cx);
                }
            }))
            .when_some(progress, |btn, share| {
                let share = share.clamp(0.08, 1.0);
                btn.child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            ring::arc(bounds, 2.0, 0., 1., theme::outline(), window);
                            ring::arc(bounds, 2.0, 0., share, dot_color, window);
                        },
                    )
                    .size(px(13.)),
                )
            })
            .when(running > 0 && progress.is_none(), |btn| {
                btn.child(crate::widgets::dot(dot_color, 6.))
            })
            .child(tr!("媒体处理", "媒體處理", "Media"))
            .when(running > 0, |btn| {
                btn.child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(dot_color)
                        .child(running.to_string()),
                )
            })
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
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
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
            .on_key_down(cx.listener(|this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.toggle_plugins(window, cx);
                }
            }))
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
            .key_context(widgets::CONTROL_CONTEXT)
            .tab_index(0)
            .focus_visible(widgets::focus_ring_style)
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
            .on_key_down(cx.listener(|this, event, window, cx| {
                if widgets::is_keyboard_activate(event) {
                    cx.stop_propagation();
                    this.toggle_settings(window, cx);
                }
            }))
            .child(Icon::new(IconName::Settings).size(px(17.)))
    }
}
