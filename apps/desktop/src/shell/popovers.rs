//! 主窗口的轻量弹出层：全局限速、单任务/批量限速、同时下载数、类型筛选、单栏多选「更多」。
//! 所有弹出层共享窗口级透明遮罩（点外面关闭）与 Esc 最高优先级关闭。

use std::num::NonZeroU64;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    linear_color_stop, linear_gradient, px, relative,
};
use solen_app::{
    Action, AfterQueueAction, DownloadSchedule, LiveReservationId, LiveReservationStatus,
    NewLiveReservation, PipelinePreset, Settings, Status, TaskId, TaskPostprocessBinding,
};

use super::list::KindFilter;
use super::skeleton::Layout;
use super::{COLUMN_LEFT, Popover, Shell};
use crate::settings::{COMMON_LIMITS_MB, SpeedUnit};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

/// 直播预约配置浮层内打开的二级浮动下拉菜单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LiveResDropdown {
    PollInterval,
    Segment,
    Postprocess,
}

/// 直播预约弹出层的表单输入状态（开播检测间隔、自动分段与录完后处理均采用真实浮动下拉菜单）。
pub(super) struct LiveReservationForm {
    pub url_input: Entity<InputState>,
    pub title_input: Entity<InputState>,
    pub delay_mins_input: Entity<InputState>,
    pub duration_mins_input: Entity<InputState>,
    pub poll_interval_secs: u32,
    pub segment_minutes: Option<u32>,
    /// 录完自动执行的后处理流水线预设 ID（`None` 为按自动规则，`Some("none")` 为不做后处理，`Some(id)` 为指定预设）
    pub postprocess_preset_id: Option<String>,
    pub feedback: Option<(String, bool)>,
}

/// 将任务后处理绑定格式化为紧凑展示文案（用于新建下载页与进行中舞台）。
pub(super) fn binding_short_label(
    binding: &TaskPostprocessBinding,
    presets: &[PipelinePreset],
) -> String {
    match binding {
        TaskPostprocessBinding::Auto => {
            let auto_count = presets.iter().filter(|p| p.auto_trigger.is_auto()).count();
            if auto_count > 0 {
                tr_format!(
                    "按自动规则 ({auto_count})",
                    "按自動規則 ({auto_count})",
                    "Auto rules ({auto_count})"
                )
            } else {
                tr!("按自动规则", "按自動規則", "Auto rules").to_owned()
            }
        }
        TaskPostprocessBinding::None => {
            tr!("不做后处理", "不做後處理", "No post-processing").to_owned()
        }
        TaskPostprocessBinding::Preset { preset_id } => presets
            .iter()
            .find(|p| p.id == *preset_id)
            .map(crate::toolbox::display_preset_name)
            .unwrap_or_else(|| preset_id.clone()),
        TaskPostprocessBinding::Steps { steps } => tr_format!(
            "自定义流水线 ({} 步)",
            "自訂流水線 ({} 步)",
            "Custom pipeline ({} steps)",
            steps.len()
        ),
    }
}

/// 限速弹出层的编辑状态（全局 / 单任务 / 多选共用）。
pub(super) struct SpeedPopoverState {
    pub limited: bool,
    pub unit: SpeedUnit,
    pub input: Entity<InputState>,
    /// 是否展开精确数值输入框（默认折叠，点击右上角限速值展开）
    pub exact_open: bool,
    /// 是否展开低频自动化区（分时段计划、完成后睡眠/关机、新建确认策略）
    pub advanced_open: bool,
    _sub: Subscription,
}

impl Shell {
    pub(super) fn close_popover(&mut self, cx: &mut Context<Self>) {
        self.popover = None;
        self.live_res_dropdown = None;
        self.speed_popover = None;
        cx.notify();
    }

    pub(super) fn toggle_popover(&mut self, target: Popover, cx: &mut Context<Self>) {
        if self.popover == Some(target) {
            self.close_popover(cx);
        } else {
            self.popover = Some(target);
            self.live_res_dropdown = None;
            self.speed_popover = None;
            this_clear_stage_menus(self);
            cx.notify();
        }
    }

    pub(super) fn toggle_global_speed_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popover == Some(Popover::GlobalSpeed) {
            self.close_popover(cx);
            return;
        }
        let current = self.tasks.read(cx).settings().download_limit;
        self.open_speed_popover(Popover::GlobalSpeed, current, window, cx);
    }

    pub(super) fn open_task_speed_popover(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popover == Some(Popover::TaskSpeed(id)) {
            self.close_popover(cx);
            return;
        }
        let current = self
            .tasks
            .read(cx)
            .row(id)
            .and_then(|row| row.task.speed_limit);
        self.open_speed_popover(Popover::TaskSpeed(id), current, window, cx);
    }

    pub(super) fn open_multi_speed_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.popover == Some(Popover::MultiSpeed) {
            self.close_popover(cx);
            return;
        }
        let ids = self.list.read(cx).multi_selected();
        let current = {
            let tasks = self.tasks.read(cx);
            ids.iter()
                .filter_map(|id| tasks.row(*id))
                .find_map(|row| row.task.speed_limit)
        };
        self.open_speed_popover(Popover::MultiSpeed, current, window, cx);
    }

    fn open_speed_popover(
        &mut self,
        kind: Popover,
        current: Option<NonZeroU64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (initial, unit) = match current {
            Some(bps) => SpeedUnit::split(bps.get()),
            None => (String::new(), SpeedUnit::Mbps),
        };
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("8");
            if !initial.is_empty() {
                state.set_value(initial, window, cx);
            }
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, _, cx| {
                let global = this.popover == Some(Popover::GlobalSpeed);
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. })
                    && (global || this.speed_popover.as_ref().is_some_and(|s| s.limited))
                {
                    this.apply_speed_popover_input(cx);
                }
            },
        );
        let prev_exact = self.speed_popover.as_ref().is_some_and(|s| s.exact_open);
        let prev_adv = self.speed_popover.as_ref().is_some_and(|s| s.advanced_open);
        this_clear_stage_menus(self);
        self.live_res_dropdown = None;
        self.popover = Some(kind);
        self.speed_popover = Some(SpeedPopoverState {
            limited: current.is_some(),
            unit,
            input,
            exact_open: prev_exact,
            advanced_open: prev_adv,
            _sub: sub,
        });
        cx.notify();
    }

    fn apply_speed_limit_target(&mut self, limit: Option<NonZeroU64>, cx: &mut Context<Self>) {
        match self.popover {
            Some(Popover::GlobalSpeed) => {
                if let Err(err) = self
                    .tasks
                    .update(cx, |tasks, cx| tasks.set_download_limit(limit, cx))
                {
                    self.tell(err, cx);
                }
            }
            Some(Popover::TaskSpeed(id)) => {
                self.tasks
                    .update(cx, |tasks, cx| tasks.set_task_speed_limit(id, limit, cx));
            }
            Some(Popover::MultiSpeed) => {
                let ids = self.list.read(cx).multi_selected();
                self.tasks.update(cx, |tasks, cx| {
                    for id in ids {
                        if tasks.row(id).is_some_and(|row| {
                            !row.task.spec.is_live()
                                && !matches!(row.task.status, Status::Done)
                                && row.task.spec.pending().is_none()
                        }) {
                            tasks.set_task_speed_limit(id, limit, cx);
                        }
                    }
                });
            }
            _ => {}
        }
        cx.notify();
    }

    fn set_speed_popover_mode(
        &mut self,
        limited: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let global = self.popover == Some(Popover::GlobalSpeed);
        let Some(state) = self.speed_popover.as_mut() else {
            return;
        };
        state.limited = limited;
        if !limited {
            if global {
                state
                    .input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            }
            self.apply_speed_limit_target(None, cx);
        } else {
            let text = state.input.read(cx).value().to_string();
            let unit = state.unit;
            if let Some(bps) = SpeedUnit::parse(&text, unit) {
                self.apply_speed_limit_target(Some(bps), cx);
            } else {
                state.unit = SpeedUnit::Mbps;
                state
                    .input
                    .update(cx, |input, cx| input.set_value("8".to_owned(), window, cx));
                self.apply_speed_limit_target(NonZeroU64::new(8_000_000), cx);
            }
        }
    }

    fn set_speed_popover_unit(
        &mut self,
        unit: SpeedUnit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.speed_popover.as_mut() else {
            return;
        };
        let old = state.unit;
        if old == unit {
            return;
        }
        let text = state.input.read(cx).value().to_string();
        state.unit = unit;
        let limited = state.limited;
        if let Some(converted) = SpeedUnit::convert(&text, old, unit) {
            state
                .input
                .update(cx, |input, cx| input.set_value(converted, window, cx));
        }
        if limited || self.popover == Some(Popover::GlobalSpeed) {
            self.apply_speed_popover_input(cx);
        }
        cx.notify();
    }

    fn pick_speed_popover_preset(&mut self, mb: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.speed_popover.as_mut() else {
            return;
        };
        state.limited = true;
        state.unit = SpeedUnit::Mbps;
        state
            .input
            .update(cx, |input, cx| input.set_value(mb.to_string(), window, cx));
        self.apply_speed_limit_target(NonZeroU64::new(mb * 1_000_000), cx);
    }

    fn apply_speed_popover_input(&mut self, cx: &mut Context<Self>) {
        let parsed = self
            .speed_popover
            .as_ref()
            .and_then(|state| SpeedUnit::parse(&state.input.read(cx).value(), state.unit));
        if let Some(bps) = parsed {
            if let Some(state) = self.speed_popover.as_mut() {
                state.limited = true;
            }
            self.apply_speed_limit_target(Some(bps), cx);
        }
    }

    fn place_shell_dropdown(
        &self,
        key: &str,
        layout: Layout,
        menu_width: f32,
        est_height: f32,
        align: widgets::DropdownAlign,
        fallback: widgets::DropdownPlacement,
    ) -> widgets::DropdownPlacement {
        if let Some(rect) = self.anchors.get(key) {
            widgets::compute_dropdown_placement(
                rect,
                layout.width,
                layout.height,
                menu_width,
                est_height,
                align,
                TITLE_HEIGHT,
            )
        } else {
            fallback
        }
    }

    /// 渲染挂载在窗口根浮层的舞台底栏操作菜单（`[媒体处理 | ▾]`、`[播放 | ▾]`、`更多`），
    /// 基于触发器真实窗口坐标自动向上翻转展开，彻底杜绝父容器与窗口底边裁切。
    pub(super) fn render_stage_action_menu(
        &self,
        layout: Layout,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let fallback_bottom = 68.0;
        let fallback_left = (layout.right - 280.0).max(16.0);
        let card: AnyElement = if let Some(id) = self.media_process_menu {
            let preset_count = self.tasks.read(cx).pipeline_presets().len();
            let est_h = (preset_count as f32 * 38.0 + 76.0).clamp(160.0, 420.0);
            let placement = self.place_shell_dropdown(
                "stage-media-proc-split",
                layout,
                296.0,
                est_h,
                widgets::DropdownAlign::End,
                widgets::DropdownPlacement {
                    left: fallback_left,
                    top: None,
                    bottom: Some(fallback_bottom),
                    width: 296.0,
                    max_height: (layout.height - TITLE_HEIGHT - 96.0).max(180.0),
                    drop_up: true,
                },
            );
            self.render_media_process_floating_menu(id, placement, cx)?
        } else if let Some((id, is_done, ref externals)) = self.play_menu {
            let est_h = ((externals.len() + 4) as f32 * 38.0 + 24.0).clamp(140.0, 360.0);
            let placement = self.place_shell_dropdown(
                "stage-play-split",
                layout,
                232.0,
                est_h,
                widgets::DropdownAlign::End,
                widgets::DropdownPlacement {
                    left: fallback_left,
                    top: None,
                    bottom: Some(fallback_bottom),
                    width: 232.0,
                    max_height: (layout.height - TITLE_HEIGHT - 96.0).max(180.0),
                    drop_up: true,
                },
            );
            self.render_play_floating_menu(id, is_done, externals.clone(), placement, cx)?
        } else if let Some((id, ref items)) = self.more {
            let est_h = (items.len() as f32 * 36.0 + 24.0).clamp(120.0, 420.0);
            let placement = self.place_shell_dropdown(
                "stage-more-btn",
                layout,
                224.0,
                est_h,
                widgets::DropdownAlign::End,
                widgets::DropdownPlacement {
                    left: fallback_left,
                    top: None,
                    bottom: Some(fallback_bottom),
                    width: 224.0,
                    max_height: (layout.height - TITLE_HEIGHT - 96.0).max(180.0),
                    drop_up: true,
                },
            );
            self.render_more_floating_menu(id, items.clone(), placement, cx)?
        } else {
            return None;
        };

        Some(
            div()
                .id("stage-menu-layer")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .child(
                    div()
                        .id("stage-menu-backdrop")
                        .occlude()
                        .absolute()
                        .size_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this_clear_stage_menus(this);
                            cx.notify();
                        })),
                )
                .child(card)
                .into_any_element(),
        )
    }

    /// 渲染当前打开的弹出层与点击外部关闭的遮罩。
    pub(super) fn render_popover(
        &self,
        column: f32,
        layout: Layout,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let popover = self.popover?;
        let card: AnyElement = match popover {
            // 滚动组件会把原元素包在相对定位的容器内，窗口坐标只设置在滚动区外。
            Popover::GlobalSpeed => {
                let placement = self.place_shell_dropdown(
                    "global-speed-btn",
                    layout,
                    332.0,
                    440.0,
                    widgets::DropdownAlign::End,
                    widgets::DropdownPlacement {
                        left: (layout.width - 332.0 - 14.0).max(12.0),
                        top: Some(TITLE_HEIGHT + 4.0),
                        bottom: None,
                        width: 332.0,
                        max_height: (layout.height - TITLE_HEIGHT - 18.0).max(200.0),
                        drop_up: false,
                    },
                );
                widgets::apply_dropdown_placement(
                    div().child(
                        self.render_speed_card(
                            tr!("全局限速", "全域限速", "Global speed limit"),
                            true,
                            self.tasks.read(cx).settings().download_limit,
                            cx,
                        )
                        .w_full()
                        .h_auto()
                        .max_h(px(placement.max_height))
                        .overflow_y_scrollbar(),
                    ),
                    placement,
                )
                .into_any_element()
            }
            Popover::TaskSpeed(id) => {
                let current = self
                    .tasks
                    .read(cx)
                    .row(id)
                    .and_then(|row| row.task.speed_limit);
                self.render_speed_card(
                    tr!("单任务限速", "單任務限速", "Task speed limit"),
                    false,
                    current,
                    cx,
                )
                .absolute()
                .bottom(px(140.))
                .left(px(layout.left))
                .w(px(340.))
                .into_any_element()
            }
            Popover::MultiSpeed => {
                let current = self.speed_popover.as_ref().and_then(|state| {
                    state
                        .limited
                        .then(|| SpeedUnit::parse(&state.input.read(cx).value(), state.unit))
                        .flatten()
                });
                self.render_speed_card(
                    tr!("批量限速", "批次限速", "Set speed limit"),
                    false,
                    current,
                    cx,
                )
                .absolute()
                .bottom(px(96.))
                .right(px(layout.margin()))
                .w(px(340.))
                .into_any_element()
            }
            Popover::Concurrency => {
                let placement = self.place_shell_dropdown(
                    "queue-concurrent-btn",
                    layout,
                    280.0,
                    168.0,
                    widgets::DropdownAlign::End,
                    widgets::DropdownPlacement {
                        left: (COLUMN_LEFT + column - 280.0).max(COLUMN_LEFT),
                        top: Some(TITLE_HEIGHT + 116.0),
                        bottom: None,
                        width: 280.0,
                        max_height: 240.0,
                        drop_up: false,
                    },
                );
                widgets::apply_dropdown_placement(self.render_concurrency_card(cx), placement)
                    .into_any_element()
            }
            Popover::KindFilter => {
                let placement = self.place_shell_dropdown(
                    "kind-filter-btn",
                    layout,
                    168.0,
                    224.0,
                    widgets::DropdownAlign::End,
                    widgets::DropdownPlacement {
                        left: (COLUMN_LEFT + column - 168.0).max(COLUMN_LEFT),
                        top: Some(TITLE_HEIGHT + 92.0),
                        bottom: None,
                        width: 168.0,
                        max_height: 280.0,
                        drop_up: false,
                    },
                );
                widgets::apply_dropdown_placement(self.render_kind_filter_card(cx), placement)
                    .into_any_element()
            }
            Popover::MultiMore => self
                .render_multi_more_card(cx)
                .absolute()
                .bottom(px(80.))
                .right(px(16.))
                .w(px(184.))
                .into_any_element(),
            Popover::UpdateReady => {
                let placement = self.place_shell_dropdown(
                    "update-ready-pill",
                    layout,
                    320.0,
                    210.0,
                    widgets::DropdownAlign::End,
                    widgets::DropdownPlacement {
                        left: (layout.width - 440.0).max(12.0),
                        top: Some(TITLE_HEIGHT + 4.0),
                        bottom: None,
                        width: 320.0,
                        max_height: 260.0,
                        drop_up: false,
                    },
                );
                widgets::apply_dropdown_placement(self.render_update_ready_card(cx), placement)
                    .into_any_element()
            }
            Popover::StandbyPostprocess => {
                let preset_cnt = self.tasks.read(cx).pipeline_presets().len();
                let est_h = ((preset_cnt + 2) as f32 * 54.0 + 96.0).clamp(220.0, 400.0);
                let placement = self.place_shell_dropdown(
                    "standby-postprocess",
                    layout,
                    360.0,
                    est_h,
                    widgets::DropdownAlign::Start,
                    widgets::DropdownPlacement {
                        left: (layout.left + (layout.right - layout.left - 360.0) / 2.0).max(16.0),
                        top: None,
                        bottom: Some(108.0),
                        width: 360.0,
                        max_height: (layout.height - TITLE_HEIGHT - 140.0).max(220.0),
                        drop_up: true,
                    },
                );
                widgets::apply_dropdown_placement(
                    self.render_postprocess_picker_card(None, cx),
                    placement,
                )
                .into_any_element()
            }
            Popover::TaskPostprocess(id) => {
                let preset_cnt = self.tasks.read(cx).pipeline_presets().len();
                let est_h = ((preset_cnt + 2) as f32 * 54.0 + 96.0).clamp(220.0, 400.0);
                let placement = self.place_shell_dropdown(
                    "task-postprocess",
                    layout,
                    360.0,
                    est_h,
                    widgets::DropdownAlign::End,
                    widgets::DropdownPlacement {
                        left: layout.left.max(16.0),
                        top: None,
                        bottom: Some(136.0),
                        width: 360.0,
                        max_height: (layout.height - TITLE_HEIGHT - 160.0).max(220.0),
                        drop_up: true,
                    },
                );
                widgets::apply_dropdown_placement(
                    self.render_postprocess_picker_card(Some(id), cx),
                    placement,
                )
                .into_any_element()
            }
            Popover::LiveReservation => {
                let area_left = if self.standby(cx) { 20.0 } else { layout.left };
                let area_right = if self.standby(cx) {
                    layout.width - 20.0
                } else {
                    layout.right
                };
                self.render_live_reservation_card(cx)
                    .absolute()
                    .top(px(TITLE_HEIGHT + 28.))
                    .left(px(
                        (area_left + (area_right - area_left - 448.) / 2.).max(16.)
                    ))
                    .w(px(448.))
                    .max_h(px((layout.height - TITLE_HEIGHT - 56.).max(320.)))
                    .into_any_element()
            }
        };
        let nested_live_dropdown = (popover == Popover::LiveReservation)
            .then(|| {
                self.live_res_dropdown
                    .map(|kind| self.render_live_res_dropdown_layer(kind, layout, cx))
            })
            .flatten();
        Some(
            div()
                .id("popover-layer")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .child(
                    div()
                        .id("popover-backdrop")
                        .occlude()
                        .absolute()
                        .size_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.live_res_dropdown.take().is_some() {
                                cx.notify();
                            } else {
                                this.close_popover(cx);
                            }
                        })),
                )
                .child(card)
                .children(nested_live_dropdown)
                .into_any_element(),
        )
    }

    fn render_speed_card(
        &self,
        title: &'static str,
        global: bool,
        current: Option<NonZeroU64>,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let Some(state) = &self.speed_popover else {
            return div().id("speed-card-empty");
        };
        let limited = state.limited;
        let current_mb = current
            .map(NonZeroU64::get)
            .filter(|bps| bps.is_multiple_of(1_000_000))
            .map(|bps| bps / 1_000_000);
        let live_note = if global {
            let activity = self.tasks.read(cx).activity();
            if activity.live_count > 0 {
                let saturated =
                    current.is_some_and(|limit| activity.live_rate >= limit.get() as f64);
                let mbps = format::bitrate((activity.live_rate * 8.0) as u64);
                let text = if saturated {
                    tr_format!(
                        "直播录制不受总限速（{} 个，约 {mbps}，已占满限速）",
                        "直播錄製不受總限速（{} 個，約 {mbps}，已佔滿限速）",
                        "Live recording excluded ({}, ≈ {mbps}, at limit)",
                        activity.live_count
                    )
                } else {
                    tr_format!(
                        "直播录制不受总限速（{} 个，约 {mbps}）",
                        "直播錄製不受總限速（{} 個，約 {mbps}）",
                        "Live recording excluded ({}, ≈ {mbps})",
                        activity.live_count
                    )
                };
                Some((text, saturated))
            } else {
                None
            }
        } else {
            None
        };

        let exact_open = state.exact_open;
        let advanced_open = state.advanced_open;
        let current_readout = match current.map(NonZeroU64::get) {
            Some(bps) => format::speed_limit(bps),
            None => tr!("全速不限", "全速不限", "Unlimited").to_owned(),
        };
        div()
            .id("speed-popover-card")
            .occlude()
            .p(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .flex()
            .flex_col()
            .gap(px(12.))
            .when(global, |card| card.child(self.queue_preset_bar(cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .when(global, |row| {
                        row.child(
                            div()
                                .id("pop-toggle-exact")
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .bg(theme::alpha(theme::accent(), 0.12))
                                .border_1()
                                .border_color(theme::alpha(theme::accent(), 0.36))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::core())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::alpha(theme::accent(), 0.20)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(st) = this.speed_popover.as_mut() {
                                        st.exact_open = !st.exact_open;
                                        cx.notify();
                                    }
                                }))
                                .child(format!(
                                    "{current_readout} {}",
                                    if exact_open { "▴" } else { "✎" }
                                )),
                        )
                    }),
            )
            .when(global, |card| {
                card.child(self.speed_ribbon_slider(current, cx))
            })
            .when(!global, |card| {
                card.child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(widgets::chip(
                            "pop-limit-off",
                            tr!("不限", "不限", "Unlimited"),
                            !limited,
                            Toward::Right,
                            cx.listener(|this, _, window, cx| {
                                this.set_speed_popover_mode(false, window, cx);
                            }),
                        ))
                        .child(widgets::chip(
                            "pop-limit-on",
                            tr!("限速", "限速", "Limit"),
                            limited,
                            Toward::Right,
                            cx.listener(|this, _, window, cx| {
                                this.set_speed_popover_mode(true, window, cx);
                            }),
                        )),
                )
            })
            .when((!global && limited) || (global && exact_open), |card| {
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            widgets::input_frame()
                                .w(px(96.))
                                .child(Input::new(&state.input).appearance(false)),
                        )
                        .child(widgets::chip(
                            "pop-kb",
                            "KB/s",
                            state.unit == SpeedUnit::Kbps,
                            Toward::Right,
                            cx.listener(|this, _, window, cx| {
                                this.set_speed_popover_unit(SpeedUnit::Kbps, window, cx);
                            }),
                        ))
                        .child(widgets::chip(
                            "pop-mb",
                            "MB/s",
                            state.unit == SpeedUnit::Mbps,
                            Toward::Right,
                            cx.listener(|this, _, window, cx| {
                                this.set_speed_popover_unit(SpeedUnit::Mbps, window, cx);
                            }),
                        ))
                        .when(global && limited, |line| {
                            line.child(
                                Button::new(
                                    "pop-clear-limit",
                                    tr!("不限", "不限", "Off"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.set_speed_popover_mode(false, window, cx);
                                    },
                                )),
                            )
                        }),
                )
                .when(!global, |inner| {
                    inner.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .child(tr!("常用", "常用", "Presets")),
                            )
                            .children(COMMON_LIMITS_MB.into_iter().map(|mb| {
                                widgets::chip(
                                    ("pop-preset", mb as usize),
                                    format!("{mb} MB/s"),
                                    current_mb == Some(mb),
                                    Toward::Right,
                                    cx.listener(move |this, _, window, cx| {
                                        this.pick_speed_popover_preset(mb, window, cx);
                                    }),
                                )
                            })),
                    )
                })
            })
            .when(global, |card| card.child(self.concurrency_bar_compact(cx)))
            .children(live_note.map(|(text, warn)| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().h(px(1.)).bg(theme::rule()))
                    .child(widgets::note(text, warn))
            }))
            .when(global, |card| {
                card.child(self.popover_advanced_drawer(advanced_open, cx))
            })
    }

    /// 顶栏「队列与限速」三档单色预设 Segmented（深凹底槽 + 选中顶缘折光 + 参数副文）。
    fn queue_preset_bar(&self, cx: &Context<Self>) -> gpui_kit::Div {
        let settings = self.tasks.read(cx).settings();
        let limit_bps = settings.download_limit.map(NonZeroU64::get);
        let conc = settings.max_concurrent;
        let presets: [(&'static str, &'static str, &'static str, Option<u64>, u8); 3] = [
            (
                "preset-full",
                tr!("全速", "全速", "Full speed"),
                tr!("不限 · 3 并发", "不限 · 3 並行", "Max · 3 slots"),
                None,
                3,
            ),
            (
                "preset-browse",
                tr!("日常浏览", "日常瀏覽", "Browsing"),
                tr!("5M · 2 并发", "5M · 2 並行", "5M · 2 slots"),
                Some(5 * 1_000_000),
                2,
            ),
            (
                "preset-quiet",
                tr!("后台静默", "背景靜默", "Background"),
                tr!("1M · 1 并发", "1M · 1 並行", "1M · 1 slot"),
                Some(1_000_000),
                1,
            ),
        ];
        let active_idx = presets
            .iter()
            .position(|(_, _, _, target_bps, target_conc)| {
                limit_bps == *target_bps && conc == *target_conc
            });
        let mut bar = div()
            .p(px(3.))
            .rounded(px(CONTROL_RADIUS + 1.))
            .bg(theme::sunken())
            .border_1()
            .border_color(theme::rule())
            .flex()
            .items_center()
            .gap(px(2.));
        for (idx, (id, label, sub, target_bps, target_conc)) in presets.into_iter().enumerate() {
            let active = active_idx == Some(idx);
            let show_sep = idx > 0 && !active && active_idx != Some(idx - 1);
            if show_sep {
                bar = bar.child(div().w(px(1.)).h(px(20.)).bg(theme::rule()));
            }
            bar = bar.child(
                div()
                    .id(id)
                    .relative()
                    .overflow_hidden()
                    .flex_1()
                    .py(px(6.))
                    .rounded(px(8.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(1.))
                    .bg(if active {
                        linear_gradient(
                            180.,
                            linear_color_stop(theme::alpha(theme::accent(), 0.24), 0.),
                            linear_color_stop(theme::alpha(theme::deep(), 0.10), 1.),
                        )
                    } else {
                        linear_gradient(
                            180.,
                            linear_color_stop(gpui_kit::transparent_black(), 0.),
                            linear_color_stop(gpui_kit::transparent_black(), 1.),
                        )
                    })
                    .border_1()
                    .border_color(if active {
                        theme::alpha(theme::accent(), 0.65)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(active, |btn| {
                        btn.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .h(px(1.))
                                .bg(theme::alpha(theme::core(), 0.60)),
                        )
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::wash()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let new_limit = target_bps.and_then(NonZeroU64::new);
                        let res_conc = this
                            .tasks
                            .update(cx, |tasks, cx| tasks.set_max_concurrent(target_conc, cx));
                        let res_limit = this
                            .tasks
                            .update(cx, |tasks, cx| tasks.set_download_limit(new_limit, cx));
                        if let Err(err) = res_conc.and(res_limit) {
                            this.tell(err, cx);
                        } else {
                            this.open_speed_popover(Popover::GlobalSpeed, new_limit, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if active { theme::ink() } else { theme::ink_2() })
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(if active {
                                theme::alpha(theme::core(), 0.85)
                            } else {
                                theme::ink_3()
                            })
                            .child(sub),
                    ),
            );
        }
        bar
    }

    /// 36px 立体单色光带限速推子：轨道与下方刻度分离，三层同色受光渐变 + 顶缘折光 + 前沿 32px 柔光晕散 + 2.5px 灼白亮脊。
    fn speed_ribbon_slider(
        &self,
        current: Option<NonZeroU64>,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        const STOPS_MB: [Option<u64>; 7] = [
            Some(1),
            Some(2),
            Some(5),
            Some(10),
            Some(20),
            Some(50),
            None,
        ];
        let active_idx = match current.map(NonZeroU64::get) {
            None => STOPS_MB.len() - 1,
            Some(bps) => {
                let mb = bps / 1_000_000;
                STOPS_MB
                    .iter()
                    .position(|stop| stop.is_some_and(|v| mb <= v))
                    .unwrap_or(STOPS_MB.len() - 2)
            }
        };
        let ratio = (active_idx as f32 + 1.0) / STOPS_MB.len() as f32;
        div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .relative()
                    .h(px(36.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::moon())
                    .border_1()
                    .border_color(theme::outline())
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .bottom_0()
                            .w(relative(ratio))
                            .bg(linear_gradient(
                                90.,
                                linear_color_stop(theme::alpha(theme::deep(), 0.24), 0.),
                                linear_color_stop(theme::alpha(theme::accent(), 0.56), 1.),
                            ))
                            .child(div().absolute().top_0().left_0().size_full().bg(
                                linear_gradient(
                                    180.,
                                    linear_color_stop(theme::alpha(theme::core(), 0.16), 0.),
                                    linear_color_stop(theme::alpha(theme::moon(), 0.28), 1.),
                                ),
                            ))
                            .child(div().absolute().top_0().left_0().right_0().h(px(1.)).bg(
                                linear_gradient(
                                    90.,
                                    linear_color_stop(theme::alpha(theme::accent(), 0.20), 0.),
                                    linear_color_stop(theme::alpha(theme::core(), 0.80), 1.),
                                ),
                            ))
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .right(px(2.5))
                                    .bottom_0()
                                    .w(px(32.))
                                    .bg(linear_gradient(
                                        90.,
                                        linear_color_stop(theme::alpha(theme::accent(), 0.0), 0.),
                                        linear_color_stop(theme::alpha(theme::core(), 0.56), 1.),
                                    )),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .bottom_0()
                                    .w(px(2.5))
                                    .bg(theme::alpha(theme::core(), 0.96)),
                            ),
                    )
                    .child(div().relative().size_full().flex().children(
                        STOPS_MB.into_iter().enumerate().map(|(idx, stop_mb)| {
                            div()
                                .id(("speed-ribbon-track", idx))
                                .flex_1()
                                .h_full()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| match stop_mb {
                                    Some(mb) => this.pick_speed_popover_preset(mb, window, cx),
                                    None => this.set_speed_popover_mode(false, window, cx),
                                }))
                        }),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .children(STOPS_MB.into_iter().enumerate().map(|(idx, stop_mb)| {
                        let label = match stop_mb {
                            Some(mb) => format!("{mb}M"),
                            None => tr!("全速", "全速", "Max").to_owned(),
                        };
                        div()
                            .id(("speed-ribbon-stop", idx))
                            .flex_1()
                            .py(px(1.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(if idx == active_idx {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if idx == active_idx {
                                theme::core()
                            } else {
                                theme::ink_3()
                            })
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme::ink()))
                            .on_click(cx.listener(move |this, _, window, cx| match stop_mb {
                                Some(mb) => this.pick_speed_popover_preset(mb, window, cx),
                                None => this.set_speed_popover_mode(false, window, cx),
                            }))
                            .child(label)
                    })),
            )
    }

    /// 单行紧凑并发光槽：取代两行 10 颗方框，支持逐格点击与 ± 步进。
    fn concurrency_bar_compact(&self, cx: &Context<Self>) -> gpui_kit::Div {
        let current = self.tasks.read(cx).settings().max_concurrent;
        let step_btn = |id: &'static str, label: &'static str, next: u8, disabled: bool| {
            let mut el = div()
                .id(id)
                .size(px(28.))
                .flex_none()
                .rounded(px(7.))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::wash())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(14.))
                .text_color(theme::ink())
                .child(label);
            if disabled {
                el = el.opacity(0.35);
            } else {
                el = el
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Err(err) = this
                            .tasks
                            .update(cx, |tasks, cx| tasks.set_max_concurrent(next, cx))
                        {
                            this.tell(err, cx);
                        }
                    }));
            }
            el
        };
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr!("最多同时下载", "最多同時下載", "Concurrent downloads")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::accent())
                            .child(tr_format!(
                                "{current} 个",
                                "{current} 個",
                                "{current} slots"
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(step_btn(
                        "conc-dec",
                        "−",
                        current.saturating_sub(1).max(1),
                        current <= 1,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .h(px(28.))
                            .p(px(4.))
                            .rounded(px(8.))
                            .bg(theme::sunken())
                            .border_1()
                            .border_color(theme::rule())
                            .flex()
                            .gap(px(4.))
                            .children(Settings::MAX_CONCURRENT.map(|count| {
                                let on = count <= current;
                                div()
                                    .id(("pop-conc-slot", usize::from(count)))
                                    .flex_1()
                                    .h_full()
                                    .rounded(px(4.))
                                    .bg(if on {
                                        linear_gradient(
                                            180.,
                                            linear_color_stop(
                                                theme::alpha(theme::core(), 0.82),
                                                0.,
                                            ),
                                            linear_color_stop(
                                                theme::alpha(theme::accent(), 0.72),
                                                1.,
                                            ),
                                        )
                                    } else {
                                        linear_gradient(
                                            180.,
                                            linear_color_stop(theme::alpha(theme::ink(), 0.08), 0.),
                                            linear_color_stop(theme::alpha(theme::ink(), 0.08), 1.),
                                        )
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) = this.tasks.update(cx, |tasks, cx| {
                                            tasks.set_max_concurrent(count, cx)
                                        }) {
                                            this.tell(err, cx);
                                        }
                                    }))
                            })),
                    )
                    .child(step_btn(
                        "conc-inc",
                        "+",
                        (current + 1).min(10),
                        current >= 10,
                    )),
            )
    }

    /// 浮层底部低频策略摘要与按需展开抽屉（分时段计划、完成后动作、新建确认策略、批量暂停/继续）。
    fn popover_advanced_drawer(&self, open: bool, cx: &Context<Self>) -> gpui_kit::Div {
        let tasks = self.tasks.read(cx);
        let schedule_on = tasks.settings().schedule.enabled;
        let after_action = tasks.after_queue_state().action;
        let countdown = tasks.after_queue_state().countdown_secs;
        let confirm = tasks.settings().confirm_before_start;
        let mut pause = Vec::new();
        let mut resume = Vec::new();
        for row in tasks.rows() {
            if row.recording() || row.task.spec.is_live() || !row.idle() {
                continue;
            }
            let actions = super::multi::row_plan(row).actions;
            if matches!(
                row.task.status,
                Status::Running | Status::Preparing | Status::Queued
            ) && actions.contains(&Action::Pause)
            {
                pause.push(row.task.id);
            } else if row.task.status == Status::Paused && actions.contains(&Action::Resume) {
                resume.push(row.task.id);
            }
        }
        let summary_parts = [
            if schedule_on {
                tr!("分时段开", "分時段開", "Schedule on")
            } else {
                tr!("分时段关", "分時段關", "Schedule off")
            },
            match after_action {
                AfterQueueAction::None => tr!("完成后无动作", "完成後無動作", "No power action"),
                AfterQueueAction::Sleep => tr!("完成后睡眠", "完成後睡眠", "Sleep after"),
                AfterQueueAction::Shutdown => tr!("完成后关机", "完成後關機", "Shutdown after"),
            },
            if confirm {
                tr!("先确认", "先確認", "Always confirm")
            } else {
                tr!("直接开始", "直接開始", "Start now")
            },
        ]
        .join(" · ");

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().h(px(1.)).bg(theme::rule()))
            .when_some(countdown, |col, secs| {
                let verb = match after_action {
                    AfterQueueAction::Sleep => tr!("睡眠", "睡眠", "sleep"),
                    AfterQueueAction::Shutdown => tr!("关机", "關機", "shut down"),
                    AfterQueueAction::None => "",
                };
                col.child(
                    div()
                        .p(px(8.))
                        .rounded(px(CONTROL_RADIUS))
                        .bg(theme::alpha(theme::warn(), 0.12))
                        .border_1()
                        .border_color(theme::alpha(theme::warn(), 0.45))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(div().text_size(px(12.)).text_color(theme::warn()).child(
                            tr_format!(
                                "{secs} 秒后系统将{verb}",
                                "{secs} 秒後系統將{verb}",
                                "System will {verb} in {secs}s"
                            ),
                        ))
                        .child(
                            Button::new(
                                "pop-cancel-power",
                                tr!("立即取消", "立即取消", "Cancel"),
                                Kind::Warn,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tasks.update(cx, |tasks, cx| {
                                    tasks.cancel_after_queue_countdown(cx);
                                });
                            })),
                        ),
                )
            })
            .child(
                div()
                    .id("pop-advanced-toggle")
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::alpha(theme::ink(), 0.025))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::wash()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(st) = this.speed_popover.as_mut() {
                            st.advanced_open = !st.advanced_open;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(theme::ink_2())
                            .child(summary_parts),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(if open {
                                tr!("收起 ▴", "收起 ▴", "Hide ▴")
                            } else {
                                tr!("计划与策略 ▾", "計畫與策略 ▾", "Schedule ▾")
                            }),
                    ),
            )
            .when(open, |drawer| {
                let mode = |active: bool, key: &'static str, label: &'static str| {
                    widgets::chip(
                        key,
                        label,
                        confirm == active,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            if let Err(error) = this
                                .tasks
                                .read(cx)
                                .service()
                                .set_confirm_before_start(active)
                            {
                                this.tell(crate::i18n::error(&error), cx);
                            }
                            cx.notify();
                        }),
                    )
                };
                drawer
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(widgets::caption(tr!("新建任务", "新建任務", "New tasks")))
                            .child(mode(
                                false,
                                "queue-quick",
                                tr!("直接开始", "直接開始", "Start now"),
                            ))
                            .child(mode(
                                true,
                                "queue-confirm",
                                tr!("全部先确认", "全部先確認", "Always confirm"),
                            )),
                    )
                    .child(self.schedule_and_power_section(cx))
            })
            .when(!pause.is_empty() || !resume.is_empty(), |col| {
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .when(!pause.is_empty(), |d| {
                            d.child(
                                Button::new(
                                    "queue-pause",
                                    tr_format!(
                                        "暂停下载 · {}",
                                        "暫停下載 · {}",
                                        "Pause · {}",
                                        pause.len()
                                    ),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .flex_1()
                                .min_w(px(120.))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.close_popover(cx);
                                        let downloads = pause
                                            .iter()
                                            .copied()
                                            .filter(|id| {
                                                this.tasks.read(cx).row(*id).is_some_and(|r| {
                                                    r.idle()
                                                        && !r.recording()
                                                        && !r.task.spec.is_live()
                                                        && super::multi::row_plan(r)
                                                            .actions
                                                            .contains(&Action::Pause)
                                                })
                                            })
                                            .collect();
                                        this.pause_group(downloads, window, cx);
                                    },
                                )),
                            )
                        })
                        .when(!resume.is_empty(), |d| {
                            d.child(
                                Button::new(
                                    "queue-resume",
                                    tr_format!(
                                        "继续下载 · {}",
                                        "繼續下載 · {}",
                                        "Resume · {}",
                                        resume.len()
                                    ),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .flex_1()
                                .min_w(px(120.))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.tasks.update(cx, |tasks, cx| {
                                            for id in &resume {
                                                if tasks.row(*id).is_some_and(|r| {
                                                    r.idle()
                                                        && !r.task.spec.is_live()
                                                        && r.task.status == Status::Paused
                                                        && super::multi::row_plan(r)
                                                            .actions
                                                            .contains(&Action::Resume)
                                                }) {
                                                    tasks.resume(*id, cx);
                                                }
                                            }
                                        });
                                        this.close_popover(cx);
                                    },
                                )),
                            )
                        }),
                )
            })
    }

    /// 分时段并发/限速计划与「全部完成后安全睡眠/关机」区块。
    fn schedule_and_power_section(&self, cx: &Context<Self>) -> gpui_kit::Div {
        let tasks = self.tasks.read(cx);
        let schedule = tasks.settings().schedule.clone();
        let effective = tasks.effective_limits();
        let after_queue = tasks.after_queue_state().clone();
        let live_throttled = tasks.live_throttling_normal();

        let schedule_summary = if !schedule.enabled {
            tr!(
                "关闭（开启后按夜间 23:00–07:00 全速 / 工作日白天 5 MB/s 自动切换）",
                "關閉（開啟後依夜間 23:00–07:00 全速 / 工作日白天 5 MB/s 自動切換）",
                "Off (auto night full speed 23:00–07:00 & weekday 5 MB/s)"
            )
            .to_owned()
        } else if let Some(rule_name) = effective.active_rule_name.as_deref() {
            let lim = effective
                .download_limit
                .map(|v| format::speed_limit(v.get()))
                .unwrap_or_else(|| tr!("不限速", "不限速", "Unlimited").to_owned());
            tr_format!(
                "当前命中「{rule_name}」· 并发 {} · {lim}",
                "目前命中「{rule_name}」· 並行 {} · {lim}",
                "Active: {rule_name} · {} slots · {lim}",
                effective.max_concurrent
            )
        } else {
            tr!(
                "已开启分时段计划（当前处于常规时段）",
                "已開啟分時段計畫（目前處於常規時段）",
                "Schedule active (regular window)"
            )
            .to_owned()
        };

        let power_options = [
            (AfterQueueAction::None, tr!("关闭", "關閉", "Off")),
            (AfterQueueAction::Sleep, tr!("睡眠", "睡眠", "Sleep")),
            (AfterQueueAction::Shutdown, tr!("关机", "關機", "Shutdown")),
        ];

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr!("分时段计划", "分時段計畫", "Time schedule")),
                    )
                    .child(widgets::chip(
                        "pop-schedule-toggle",
                        if schedule.enabled {
                            tr!("已开启", "已開啟", "On")
                        } else {
                            tr!("已关闭", "已關閉", "Off")
                        },
                        schedule.enabled,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            let mut next = this.tasks.read(cx).settings().schedule.clone();
                            if !next.enabled && next.rules.is_empty() {
                                next = DownloadSchedule::default_preset();
                            }
                            next.enabled = !next.enabled;
                            if let Err(err) =
                                this.tasks.update(cx, |tasks, cx| tasks.set_schedule(next, cx))
                            {
                                this.tell(err, cx);
                            }
                        }),
                    )),
            )
            .child(widgets::caption(schedule_summary))
            .when(live_throttled, |sec| {
                sec.child(widgets::note(
                    tr!(
                        "直播码率已超出当前总限速，普通下载已自动降速让出带宽",
                        "直播碼率已超出目前總限速，一般下載已自動降速讓出頻寬",
                        "Live stream exceeds total limit; regular downloads are throttled."
                    ),
                    true,
                ))
            })
            .child(div().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr!(
                                "全部必选任务完成后",
                                "全部必選任務完成後",
                                "After all required tasks"
                            )),
                    )
                    .child(div().flex().gap(px(6.)).children(
                        power_options.into_iter().enumerate().map(|(idx, (act, label))| {
                            widgets::chip(
                                ("pop-after-queue", idx),
                                label,
                                after_queue.action == act,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    this.tasks.update(cx, |tasks, cx| {
                                        tasks.set_after_queue_action(act, cx);
                                    });
                                }),
                            )
                        }),
                    ))
                    .child(widgets::caption(tr!(
                        "仅当前会话生效；存在失败、待处理或进行中的直播/校验时严禁触发，执行前提供 60 秒可取消倒计时",
                        "僅目前工作階段生效；存在失敗、待處理或進行中的直播/校驗時嚴禁觸發，執行前提供 60 秒可取消倒數",
                        "Session-only; blocked if any task failed, waits for input, or live/verify is active, with a 60s cancellable countdown."
                    ))),
            )
    }

    fn render_concurrency_card(&self, cx: &Context<Self>) -> gpui_kit::Stateful<gpui_kit::Div> {
        div()
            .id("concurrency-popover-card")
            .occlude()
            .p(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.concurrency_controls(cx))
    }

    fn render_update_ready_card(&self, cx: &Context<Self>) -> gpui_kit::Stateful<gpui_kit::Div> {
        let (version, restart_after_queue) = {
            let updates = self.updates.read(cx);
            (updates.ready_version(), updates.restart_after_queue())
        };
        let (busy, recording) = {
            let t = self.tasks.read(cx);
            (t.busy(), t.recording())
        };
        let title = match version {
            Some(v) => tr_format!(
                "v{v} 已下载并完成离线验签",
                "v{v} 已下載並完成離線驗簽",
                "v{v} verified offline"
            ),
            None => tr!("新版本已就绪", "新版本已就緒", "Update ready").to_owned(),
        };
        let detail = if busy > 0 {
            if recording {
                tr_format!(
                    "当前有 {busy} 个进行中任务（含直播录制）。可等待全部任务安全完成后自动重启，避免中断录制或写盘。",
                    "目前有 {busy} 個進行中任務（含直播錄製）。可等待全部任務安全完成後自動重新啟動，避免中斷錄製或寫入。",
                    "{busy} active task(s), including live recording. Wait for the queue to finish safely before restarting."
                )
            } else {
                tr_format!(
                    "当前有 {busy} 个进行中或排队任务。可等待队列安全完成后自动重启，或立即暂停任务并重启。",
                    "目前有 {busy} 個進行中或佇列任務。可等待佇列安全完成後自動重新啟動，或立即暫停任務並重新啟動。",
                    "{busy} active or queued task(s). Restart automatically after the queue finishes, or pause and restart now."
                )
            }
        } else {
            tr!(
                "安装包已通过内置公钥 minisign 签名校验，重启即可切换至新版本。",
                "安裝包已通過內建公鑰 minisign 簽章驗證，重新啟動即可切換至新版本。",
                "Verified against the embedded minisign public key. Restart to switch to the new version."
            )
            .to_owned()
        };
        let mut actions = div().flex().flex_col().gap(px(8.));
        if busy > 0 {
            actions = actions
                .child(
                    Button::new(
                        "popover-update-after-queue",
                        if restart_after_queue {
                            tr!(
                                "取消「当前队列完成后自动重启」",
                                "取消「目前佇列完成後自動重新啟動」",
                                "Cancel restart after queue"
                            )
                        } else {
                            tr!(
                                "当前队列完成后自动重启更新",
                                "目前佇列完成後自動重新啟動更新",
                                "Restart automatically after queue"
                            )
                        },
                        if restart_after_queue {
                            Kind::Secondary
                        } else {
                            Kind::Primary
                        },
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.updates.update(cx, |updates, cx| {
                            updates.set_restart_after_queue(!restart_after_queue, cx);
                        });
                        this.popover = None;
                        cx.notify();
                    })),
                )
                .child(
                    Button::new(
                        "popover-update-restart-now",
                        tr!(
                            "立即暂停任务并重启更新",
                            "立即暫停任務並重新啟動更新",
                            "Pause tasks and restart now"
                        ),
                        Kind::Secondary,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.popover = None;
                        this.updates
                            .update(cx, |updates, cx| updates.pause_tasks_and_restart_ready(cx));
                        cx.notify();
                    })),
                );
        } else {
            actions = actions.child(
                Button::new(
                    "popover-update-restart-immediate",
                    tr!("立即重启更新", "立即重新啟動更新", "Restart to update"),
                    Kind::Primary,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.popover = None;
                    this.updates
                        .update(cx, |updates, cx| updates.apply_ready_and_restart(cx));
                    cx.notify();
                })),
            );
        }
        div()
            .id("update-ready-popover-card")
            .occlude()
            .p(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(title),
            )
            .child(widgets::caption(detail))
            .child(actions)
    }

    fn concurrency_controls(&self, cx: &Context<Self>) -> gpui_kit::Div {
        let current = self.tasks.read(cx).settings().max_concurrent;
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr!(
                        "最多同时下载",
                        "最多同時下載",
                        "Maximum concurrent downloads"
                    )),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(5)
                    .gap(px(6.))
                    .children(Settings::MAX_CONCURRENT.map(|count| {
                        widgets::chip(
                            ("pop-conc", usize::from(count)),
                            count.to_string(),
                            current == count,
                            Toward::Right,
                            cx.listener(move |this, _, _, cx| {
                                if let Err(err) = this
                                    .tasks
                                    .update(cx, |tasks, cx| tasks.set_max_concurrent(count, cx))
                                {
                                    this.tell(err, cx);
                                } else if this.popover == Some(Popover::Concurrency) {
                                    this.close_popover(cx);
                                }
                            }),
                        )
                        .px_0()
                        .justify_center()
                    })),
            )
            .child(widgets::caption(tr!(
                "超出的任务按列表顺序排队，改动立即生效",
                "超出的任務依清單順序排隊，更改立即生效",
                "Extra tasks wait in queue order. Applies immediately."
            )))
    }

    fn render_kind_filter_card(&self, cx: &Context<Self>) -> gpui_kit::Stateful<gpui_kit::Div> {
        let current = self.list.read(cx).kind_filter();
        div()
            .id("kind-filter-card")
            .occlude()
            .p(px(8.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(
                KindFilter::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(idx, filter)| {
                        let selected = current == filter;
                        div()
                            .id(("filter-opt", idx))
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(13.))
                            .text_color(if selected {
                                theme::accent()
                            } else {
                                theme::ink_2()
                            })
                            .cursor_pointer()
                            .when(selected, |el| el.bg(theme::wash()))
                            .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.list
                                    .update(cx, |list, cx| list.set_kind_filter(filter, cx));
                                this.close_popover(cx);
                            }))
                            .child(filter.short_label())
                            .when(selected, |el| el.child("✓"))
                    }),
            )
    }

    fn render_multi_more_card(&self, cx: &Context<Self>) -> gpui_kit::Stateful<gpui_kit::Div> {
        let summary = self.multi_summary(cx);
        div()
            .id("multi-more-card")
            .occlude()
            .p(px(8.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .flex()
            .flex_col()
            .gap(px(4.))
            .when(summary.copyable_links > 0, |card| {
                card.child(
                    Button::new(
                        "multi-more-copy-links",
                        tr!("复制下载链接", "複製下載連結", "Copy download links"),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.multi_copy_links(cx);
                        this.close_popover(cx);
                    })),
                )
            })
            .when(summary.redownloadable > 0, |card| {
                card.child(
                    Button::new(
                        "multi-more-redownload",
                        tr!("重新下载", "重新下載", "Redownload"),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.multi_redownload(window, cx);
                        this.close_popover(cx);
                    })),
                )
            })
            .when(summary.queued > 0, |card| {
                card.child(
                    Button::new(
                        "multi-more-front",
                        tr!("移到最前", "移到最前", "Move to front"),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.multi_move_to_front(cx);
                        this.close_popover(cx);
                    })),
                )
            })
            .when(summary.failed_retryable > 0, |card| {
                card.child(
                    Button::new(
                        "multi-more-retry",
                        tr_format!(
                            "重试失败项 · {}",
                            "重試失敗項 · {}",
                            "Retry failed · {}",
                            summary.failed_retryable
                        ),
                        Kind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.multi_retry_failed(cx);
                        this.close_popover(cx);
                    })),
                )
            })
            .when(summary.limitable > 0, |card| {
                card.child(
                    Button::new("multi-more-limit", tr!("限速", "限速", "Limit"), Kind::Text)
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_multi_speed_popover(window, cx);
                        })),
                )
            })
    }

    /// 渲染新建下载页或进行中任务的「下载后处理 ▾」真实浮动下拉菜单。
    fn render_postprocess_picker_card(
        &self,
        task_id: Option<TaskId>,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        let tasks = self.tasks.read(cx);
        let presets = tasks.pipeline_presets().to_vec();
        let current = match task_id {
            Some(id) => tasks.task_postprocess_binding(id),
            None => self.new_download_postprocess.clone(),
        };
        let auto_count = presets.iter().filter(|p| p.auto_trigger.is_auto()).count();

        let apply_binding =
            move |this: &mut Self, binding: TaskPostprocessBinding, cx: &mut Context<Self>| {
                match task_id {
                    Some(id) => {
                        this.tasks.update(cx, |tasks, cx| {
                            tasks.set_task_postprocess_binding(id, binding, cx)
                        });
                    }
                    None => {
                        this.new_download_postprocess = binding;
                    }
                }
                this.close_popover(cx);
            };

        let make_row = |id: String,
                        title: String,
                        subtitle: String,
                        selected: bool,
                        badge: Option<String>,
                        binding: TaskPostprocessBinding| {
            div()
                .id(gpui_kit::SharedString::from(id))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(if selected {
                    theme::alpha(theme::accent(), 0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| s.bg(theme::hover()))
                .flex()
                .flex_col()
                .gap(px(2.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    apply_binding(this, binding.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if selected {
                                    theme::accent()
                                } else {
                                    theme::ink()
                                })
                                .child(title),
                        )
                        .when_some(badge, |r, b| {
                            r.child(
                                div()
                                    .flex_none()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(theme::alpha(theme::accent(), 0.12))
                                    .text_size(px(10.))
                                    .text_color(theme::accent())
                                    .child(b),
                            )
                        })
                        .when(selected, |r| {
                            r.child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.5))
                                    .text_color(theme::accent())
                                    .child("✓"),
                            )
                        }),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(subtitle),
                )
                .into_any_element()
        };

        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(make_row(
            "pp-pick-auto".to_owned(),
            tr!("按自动规则匹配", "按自動規則符合", "Match auto rules").to_owned(),
            if auto_count > 0 {
                tr_format!(
                    "已启用 {auto_count} 条自动触发流水线预设",
                    "已啟用 {auto_count} 條自動觸發流水線預設",
                    "{auto_count} auto-trigger preset(s) active"
                )
            } else {
                tr!(
                    "当前未启用自动规则，仅保留原下载文件",
                    "目前未啟用自動規則，僅保留原下載檔案",
                    "No auto rules active; keeps original download"
                )
                .to_owned()
            },
            matches!(current, TaskPostprocessBinding::Auto),
            None,
            TaskPostprocessBinding::Auto,
        ));
        rows.push(make_row(
            "pp-pick-none".to_owned(),
            tr!("不做后处理", "不做後處理", "No post-processing").to_owned(),
            tr!(
                "仅下载原文件，不进入后台媒体处理队列",
                "僅下載原檔案，不進入背景媒體處理佇列",
                "Download original file only"
            )
            .to_owned(),
            matches!(current, TaskPostprocessBinding::None),
            None,
            TaskPostprocessBinding::None,
        ));

        let preset_rows: Vec<AnyElement> = presets
            .iter()
            .map(|preset| {
                let selected = matches!(
                    &current,
                    TaskPostprocessBinding::Preset { preset_id } if preset_id == &preset.id
                );
                let step_count = preset.steps.iter().filter(|s| s.enabled).count();
                let subtitle = tr_format!(
                    "{step_count} 个处理步骤 · 完成后自动进入独立队列",
                    "{step_count} 個處理步驟 · 完成後自動進入獨立佇列",
                    "{step_count} step(s) · Runs in separate queue when done"
                );
                make_row(
                    format!("pp-pick-preset-{}", preset.id),
                    crate::toolbox::display_preset_name(preset),
                    subtitle,
                    selected,
                    crate::toolbox::auto_trigger_short_badge(&preset.auto_trigger),
                    TaskPostprocessBinding::Preset {
                        preset_id: preset.id.clone(),
                    },
                )
            })
            .collect();

        div()
            .occlude()
            .p(px(10.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::moon())
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .px(px(6.))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "下载完成后自动处理",
                        "下載完成後自動處理",
                        "Post-process on completion"
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .id("pp-picker-scroll")
                    .child(div().flex().flex_col().gap(px(3.)).children(rows).when(
                        !preset_rows.is_empty(),
                        |col| {
                            col.child(div().my(px(4.)).h(px(1.)).w_full().bg(theme::rule()))
                                .children(preset_rows)
                        },
                    )),
            )
            .child(
                div()
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .child(
                        Button::new(
                            "pp-picker-open-workbench",
                            tr!(
                                "打开媒体处理组装预设…",
                                "開啟媒體處理組裝預設…",
                                "Open Media Processing to edit presets…"
                            ),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .w_full()
                        .justify_start()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_popover(cx);
                            this.open_toolbox(None, window, cx);
                        })),
                    ),
            )
    }

    /// 切换打开或关闭直播预约录制浮层（支持真实浮动下拉选择检测间隔、自动分段与录完后处理预设）。
    pub(super) fn toggle_live_reservation_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popover == Some(Popover::LiveReservation) {
            self.close_popover(cx);
            return;
        }
        if self.live_res_form.is_none() {
            let url_input = cx.new(|cx| {
                crate::i18n::input(window, cx, || {
                    tr!(
                        "直播流地址（https://…/live.m3u8）",
                        "直播串流網址（https://…/live.m3u8）",
                        "Live stream URL (https://…/live.m3u8)"
                    )
                })
            });
            let title_input = cx.new(|cx| {
                crate::i18n::input(window, cx, || {
                    tr!(
                        "标题（留空自动识别）",
                        "標題（留空自動識別）",
                        "Title (optional)"
                    )
                })
            });
            let delay_mins_input = cx.new(|cx| {
                let mut state = crate::i18n::input(window, cx, || "0");
                state.set_value("0", window, cx);
                state
            });
            let duration_mins_input = cx.new(|cx| {
                crate::i18n::input(window, cx, || tr!("留空不限", "留空不限", "Optional"))
            });
            self.live_res_form = Some(LiveReservationForm {
                url_input,
                title_input,
                delay_mins_input,
                duration_mins_input,
                poll_interval_secs: 30,
                segment_minutes: None,
                postprocess_preset_id: None,
                feedback: None,
            });
        } else if let Some(form) = self.live_res_form.as_mut() {
            form.feedback = None;
        }
        this_clear_stage_menus(self);
        self.live_res_dropdown = None;
        self.popover = Some(Popover::LiveReservation);
        self.speed_popover = None;
        cx.notify();
    }

    fn submit_live_reservation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.live_res_form.as_ref() else {
            return;
        };
        let url = form.url_input.read(cx).value().trim().to_owned();
        if url.is_empty() {
            if let Some(f) = self.live_res_form.as_mut() {
                f.feedback = Some((
                    tr!(
                        "请填写直播流地址",
                        "請填寫直播串流網址",
                        "Enter a live stream URL"
                    )
                    .to_owned(),
                    true,
                ));
            }
            cx.notify();
            return;
        }
        let title_raw = form.title_input.read(cx).value().trim().to_owned();
        let delay_raw = form.delay_mins_input.read(cx).value().trim().to_owned();
        let duration_raw = form.duration_mins_input.read(cx).value().trim().to_owned();
        let delay_mins: i64 = if delay_raw.is_empty() {
            0
        } else {
            match delay_raw.parse::<i64>() {
                Ok(v) if v >= 0 => v,
                _ => {
                    if let Some(f) = self.live_res_form.as_mut() {
                        f.feedback = Some((
                            tr!(
                                "延迟分钟数须为非负整数",
                                "延遲分鐘數須為非負整數",
                                "Delay must be >= 0"
                            )
                            .to_owned(),
                            true,
                        ));
                    }
                    cx.notify();
                    return;
                }
            }
        };
        let end_at = if duration_raw.is_empty() {
            None
        } else {
            match duration_raw.parse::<i64>() {
                Ok(v) if v > 0 => Some(crate::clock::unix_now() + delay_mins * 60 + v * 60),
                _ => {
                    if let Some(f) = self.live_res_form.as_mut() {
                        f.feedback = Some((
                            tr!(
                                "录制时长须为正整数分钟",
                                "錄製時長須為正整數分鐘",
                                "Duration must be > 0"
                            )
                            .to_owned(),
                            true,
                        ));
                    }
                    cx.notify();
                    return;
                }
            }
        };
        let poll_interval_secs = form.poll_interval_secs;
        let segment_minutes = form.segment_minutes;
        let preset_id = form.postprocess_preset_id.clone();
        let now = crate::clock::unix_now();
        let folder = self.tasks.read(cx).folder().clone();
        let req = NewLiveReservation {
            title: title_raw,
            url,
            headers: Vec::new(),
            folder: Some(folder),
            start_at: now + delay_mins * 60,
            end_at,
            segment_minutes,
            poll_interval_secs,
            max_wait_minutes: 180,
            postprocess_preset_id: preset_id,
        };
        let created = self
            .tasks
            .update(cx, |tasks, cx| tasks.create_live_reservation(req, cx));
        match created {
            Ok(reservation) => {
                if let Some(f) = self.live_res_form.as_mut() {
                    f.url_input.update(cx, |s, cx| s.set_value("", window, cx));
                    f.title_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    f.feedback = None;
                }
                self.close_popover(cx);
                self.reveal_live_reservation(reservation.id, super::list::By::Paste, window, cx);
            }
            Err(err_msg) => {
                if let Some(f) = self.live_res_form.as_mut() {
                    f.feedback = Some((err_msg, true));
                }
                cx.notify();
            }
        }
    }

    fn render_live_reservation_card(
        &self,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let Some(form) = self.live_res_form.as_ref() else {
            return div().id("live-reservation-card-empty");
        };
        let tasks = self.tasks.read(cx);
        let presets = tasks.pipeline_presets().to_vec();
        let list = tasks.live_reservations().to_vec();

        let poll_open = self.live_res_dropdown == Some(LiveResDropdown::PollInterval);
        let seg_open = self.live_res_dropdown == Some(LiveResDropdown::Segment);
        let pp_open = self.live_res_dropdown == Some(LiveResDropdown::Postprocess);

        let poll_label = tr_format!("每 {} 秒", "每 {} 秒", "Every {}s", form.poll_interval_secs);
        let seg_label = match form.segment_minutes {
            Some(mins) => tr_format!("每 {mins} 分钟", "每 {mins} 分鐘", "Every {mins} min"),
            None => tr!("不分段", "不分段", "Continuous").to_owned(),
        };
        let pp_label = super::live_stage::reservation_postprocess_label(
            form.postprocess_preset_id.as_deref(),
            &presets,
        );

        let make_dropdown_trigger = |id: &'static str,
                                     anchor_key: &'static str,
                                     value_text: String,
                                     is_open: bool,
                                     target: LiveResDropdown| {
            div()
                .id(id)
                .relative()
                .h(px(32.))
                .px(px(10.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(if is_open {
                    theme::alpha(theme::accent(), 0.55)
                } else {
                    theme::outline()
                })
                .bg(if is_open {
                    theme::alpha(theme::accent(), 0.12)
                } else {
                    theme::sunken()
                })
                .hover(|s| s.bg(theme::hover()))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .text_size(px(12.5))
                .text_color(theme::ink())
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.live_res_dropdown = if this.live_res_dropdown == Some(target) {
                        None
                    } else {
                        Some(target)
                    };
                    cx.notify();
                }))
                .child(div().min_w_0().truncate().child(value_text))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(10.))
                        .text_color(if is_open {
                            theme::accent()
                        } else {
                            theme::ink_3()
                        })
                        .child(if is_open { "▴" } else { "▾" }),
                )
                .child(widgets::anchor_probe(&self.anchors, anchor_key))
        };

        let item_rows: Vec<AnyElement> = list
            .into_iter()
            .take(8)
            .map(|res| {
                let rid: LiveReservationId = res.id;
                let active = res.status.is_active();
                let is_sentinel = crate::tasks::Tasks::is_sentinel_live_reservation(&res);
                let display_title = super::live_stage::reservation_display_title(&res);
                let preset_tag = res.postprocess_preset_id.as_deref().and_then(|pid| {
                    if pid == "none" {
                        Some(tr!("不做后处理", "不做後處理", "No post-processing").to_owned())
                    } else {
                        presets
                            .iter()
                            .find(|p| p.id == pid)
                            .map(crate::toolbox::display_preset_name)
                    }
                });
                let status_label = match res.status {
                    LiveReservationStatus::Waiting => tr!("等待定时", "等待定時", "Scheduled"),
                    LiveReservationStatus::Polling => tr!("等待开播", "等待開播", "Awaiting live"),
                    LiveReservationStatus::Recording => tr!("录制中", "錄製中", "Recording"),
                    LiveReservationStatus::Done => tr!("已完成", "已完成", "Done"),
                    LiveReservationStatus::Failed => tr!("已停止", "已停止", "Stopped"),
                    LiveReservationStatus::Cancelled => tr!("已取消", "已取消", "Cancelled"),
                };
                div()
                    .id(("live-res-card-item", rid.0 as u64))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::wash())
                    .when(is_sentinel, |row| {
                        row.cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_popover(cx);
                                this.reveal_live_reservation(
                                    rid,
                                    super::list::By::Click,
                                    window,
                                    cx,
                                );
                            }))
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::ink())
                                    .child(display_title),
                            )
                            .child(div().text_size(px(11.)).text_color(theme::ink_3()).child(
                                match preset_tag {
                                    Some(name) => format!("{status_label} · {name}"),
                                    None => status_label.to_owned(),
                                },
                            )),
                    )
                    .child(if active {
                        Button::new(
                            gpui_kit::SharedString::from(format!("live-res-cancel-{}", rid.0)),
                            tr!("取消", "取消", "Cancel"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.tasks.update(cx, |tasks, cx| {
                                tasks.cancel_live_reservation(rid, cx);
                            });
                        }))
                    } else {
                        Button::new(
                            gpui_kit::SharedString::from(format!("live-res-rm-{}", rid.0)),
                            tr!("移除", "移除", "Remove"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.tasks.update(cx, |tasks, cx| {
                                tasks.remove_live_reservation(rid, cx);
                            });
                        }))
                    })
                    .into_any_element()
            })
            .collect();

        div()
            .id("live-reservation-card")
            .occlude()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::moon())
            .flex()
            .flex_col()
            .gap(px(10.))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.live_res_dropdown.take().is_some() {
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr!("直播预约录制", "直播預約錄製", "Live Reservation")),
                    )
                    .child(
                        Button::new("live-res-close", tr!("关闭", "關閉", "Close"), Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| this.close_popover(cx))),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .id("live-res-scroll")
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(9.))
                            .child(
                                widgets::input_frame()
                                    .h(px(34.))
                                    .px(px(10.))
                                    .child(Input::new(&form.url_input).appearance(false)),
                            )
                            .child(
                                widgets::input_frame()
                                    .h(px(34.))
                                    .px(px(10.))
                                    .child(Input::new(&form.title_input).appearance(false)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.))
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(theme::ink_3())
                                                    .child(tr!(
                                                        "开播检测间隔",
                                                        "開播檢測間隔",
                                                        "Check interval"
                                                    )),
                                            )
                                            .child(make_dropdown_trigger(
                                                "live-res-poll-trigger",
                                                "live-res-poll-trigger",
                                                poll_label,
                                                poll_open,
                                                LiveResDropdown::PollInterval,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.))
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(theme::ink_3())
                                                    .child(tr!(
                                                        "自动分段",
                                                        "自動分段",
                                                        "Auto split"
                                                    )),
                                            )
                                            .child(make_dropdown_trigger(
                                                "live-res-seg-trigger",
                                                "live-res-seg-trigger",
                                                seg_label,
                                                seg_open,
                                                LiveResDropdown::Segment,
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.))
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(theme::ink_3())
                                                    .child(tr!(
                                                        "延迟开始(分)",
                                                        "延遲開始(分)",
                                                        "Start delay (min)"
                                                    )),
                                            )
                                            .child(
                                                widgets::input_frame().h(px(32.)).px(px(9.)).child(
                                                    Input::new(&form.delay_mins_input)
                                                        .appearance(false),
                                                ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(3.))
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(theme::ink_3())
                                                    .child(tr!(
                                                        "定时截止(分)",
                                                        "定時截止(分)",
                                                        "Max duration (min)"
                                                    )),
                                            )
                                            .child(
                                                widgets::input_frame().h(px(32.)).px(px(9.)).child(
                                                    Input::new(&form.duration_mins_input)
                                                        .appearance(false),
                                                ),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::ink_2())
                                            .child(tr!(
                                                "录完后处理",
                                                "錄完後處理",
                                                "Post-processing after recording"
                                            )),
                                    )
                                    .child(make_dropdown_trigger(
                                        "live-res-pp-trigger",
                                        "live-res-pp-trigger",
                                        pp_label,
                                        pp_open,
                                        LiveResDropdown::Postprocess,
                                    )),
                            )
                            .when_some(form.feedback.as_ref(), |col, (msg, is_err)| {
                                col.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(if *is_err {
                                            theme::danger()
                                        } else {
                                            theme::accent()
                                        })
                                        .child(msg.clone()),
                                )
                            })
                            .child(
                                Button::new(
                                    "live-res-submit",
                                    tr!("添加直播预约", "新增直播預約", "Add live reservation"),
                                    Kind::Primary,
                                )
                                .size(Size::Small)
                                .fill(theme::live())
                                .w_full()
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.submit_live_reservation(window, cx);
                                    },
                                )),
                            )
                            .when(!item_rows.is_empty(), |col| {
                                col.child(
                                    div()
                                        .pt(px(6.))
                                        .border_t_1()
                                        .border_color(theme::rule())
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.))
                                        .children(item_rows),
                                )
                            }),
                    ),
            )
    }

    /// 渲染直播预约配置卡内的二级真实浮动下拉层（自动上下翻转防裁切，遮罩点击仅关闭二级下拉）。
    fn render_live_res_dropdown_layer(
        &self,
        kind: LiveResDropdown,
        layout: Layout,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(form) = self.live_res_form.as_ref() else {
            return div().into_any_element();
        };
        let presets = self.tasks.read(cx).pipeline_presets().to_vec();
        let fallback_left = (layout.left + (layout.right - layout.left - 320.0) / 2.0).max(16.0);

        let menu_card: AnyElement = match kind {
            LiveResDropdown::PollInterval => {
                let choices: [(u32, &'static str, &'static str); 4] = [
                    (
                        15,
                        tr!("每 15 秒", "每 15 秒", "Every 15s"),
                        tr!(
                            "高频探活，开播抢录更快",
                            "高頻探活，開播搶錄更快",
                            "Fastest detection"
                        ),
                    ),
                    (
                        30,
                        tr!("每 30 秒", "每 30 秒", "Every 30s"),
                        tr!("推荐平衡间隔", "推薦平衡間隔", "Recommended default"),
                    ),
                    (
                        60,
                        tr!("每 60 秒", "每 60 秒", "Every 60s"),
                        tr!("常规轮询频率", "常規輪詢頻率", "Standard polling"),
                    ),
                    (
                        120,
                        tr!("每 120 秒", "每 120 秒", "Every 120s"),
                        tr!("低频省流守候", "低頻省流守候", "Low-frequency watch"),
                    ),
                ];
                let rows: Vec<AnyElement> = choices
                    .into_iter()
                    .map(|(secs, title, sub)| {
                        let selected = form.poll_interval_secs == secs;
                        div()
                            .id(("live-poll-opt", secs as usize))
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .bg(if selected {
                                theme::alpha(theme::accent(), 0.14)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(f) = this.live_res_form.as_mut() {
                                    f.poll_interval_secs = secs;
                                }
                                this.live_res_dropdown = None;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(if selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if selected {
                                                theme::accent()
                                            } else {
                                                theme::ink()
                                            })
                                            .child(title),
                                    )
                                    .when(selected, |r| {
                                        r.child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme::accent())
                                                .child("✓"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(sub),
                            )
                            .into_any_element()
                    })
                    .collect();
                let placement = self.place_shell_dropdown(
                    "live-res-poll-trigger",
                    layout,
                    240.0,
                    216.0,
                    widgets::DropdownAlign::Start,
                    widgets::DropdownPlacement {
                        left: fallback_left,
                        top: Some(TITLE_HEIGHT + 210.0),
                        bottom: None,
                        width: 240.0,
                        max_height: 260.0,
                        drop_up: false,
                    },
                );
                let inner_max_h = (placement.max_height - 14.0).max(120.0);
                widgets::apply_dropdown_placement(
                    div()
                        .id("live-res-poll-menu")
                        .occlude()
                        .p(px(6.))
                        .rounded(px(CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::bg())
                        .shadow_lg()
                        .child(
                            div()
                                .w_full()
                                .max_h(px(inner_max_h))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .children(rows)
                                .overflow_y_scrollbar()
                                .id("live-res-poll-scroll"),
                        ),
                    placement,
                )
                .into_any_element()
            }
            LiveResDropdown::Segment => {
                let choices: [(Option<u32>, &'static str, &'static str); 4] = [
                    (
                        None,
                        tr!("不分段", "不分段", "Continuous"),
                        tr!(
                            "整场直播连续录制为单个文件",
                            "整場直播連續錄製為單個檔案",
                            "Record the entire session into a single file"
                        ),
                    ),
                    (
                        Some(30),
                        tr!("每 30 分钟分段", "每 30 分鐘分段", "Every 30 minutes"),
                        tr!(
                            "到点自动封存并无缝续录下一段",
                            "到點自動封存並無縫續錄下一段",
                            "Auto-roll to a new file every 30 min"
                        ),
                    ),
                    (
                        Some(60),
                        tr!("每 60 分钟分段", "每 60 分鐘分段", "Every 60 minutes"),
                        tr!(
                            "适合长时直播按小时归档",
                            "適合長時直播按小時歸檔",
                            "Ideal for archiving multi-hour streams"
                        ),
                    ),
                    (
                        Some(120),
                        tr!("每 120 分钟分段", "每 120 分鐘分段", "Every 120 minutes"),
                        tr!(
                            "每两小时自动切分一次文件",
                            "每兩小時自動切分一次檔案",
                            "Auto-roll every 2 hours"
                        ),
                    ),
                ];
                let rows: Vec<AnyElement> = choices
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (mins, title, sub))| {
                        let selected = form.segment_minutes == mins;
                        div()
                            .id(("live-seg-opt", idx))
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .bg(if selected {
                                theme::alpha(theme::accent(), 0.14)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(f) = this.live_res_form.as_mut() {
                                    f.segment_minutes = mins;
                                }
                                this.live_res_dropdown = None;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(if selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if selected {
                                                theme::accent()
                                            } else {
                                                theme::ink()
                                            })
                                            .child(title),
                                    )
                                    .when(selected, |r| {
                                        r.child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme::accent())
                                                .child("✓"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::ink_3())
                                    .child(sub),
                            )
                            .into_any_element()
                    })
                    .collect();
                let placement = self.place_shell_dropdown(
                    "live-res-seg-trigger",
                    layout,
                    256.0,
                    224.0,
                    widgets::DropdownAlign::End,
                    widgets::DropdownPlacement {
                        left: fallback_left,
                        top: Some(TITLE_HEIGHT + 210.0),
                        bottom: None,
                        width: 256.0,
                        max_height: 260.0,
                        drop_up: false,
                    },
                );
                let inner_max_h = (placement.max_height - 14.0).max(120.0);
                widgets::apply_dropdown_placement(
                    div()
                        .id("live-res-seg-menu")
                        .occlude()
                        .p(px(6.))
                        .rounded(px(CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::bg())
                        .shadow_lg()
                        .child(
                            div()
                                .w_full()
                                .max_h(px(inner_max_h))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .children(rows)
                                .overflow_y_scrollbar()
                                .id("live-res-seg-scroll"),
                        ),
                    placement,
                )
                .into_any_element()
            }
            LiveResDropdown::Postprocess => {
                let make_pp_opt = |id: String,
                                   title: String,
                                   sub: String,
                                   selected: bool,
                                   val: Option<String>| {
                    div()
                        .id(gpui_kit::SharedString::from(id))
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(8.))
                        .bg(if selected {
                            theme::alpha(theme::accent(), 0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(theme::hover()))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(f) = this.live_res_form.as_mut() {
                                f.postprocess_preset_id = val.clone();
                            }
                            this.live_res_dropdown = None;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if selected {
                                            theme::accent()
                                        } else {
                                            theme::ink()
                                        })
                                        .child(title),
                                )
                                .when(selected, |r| {
                                    r.child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.5))
                                            .text_color(theme::accent())
                                            .child("✓"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .child(sub),
                        )
                        .into_any_element()
                };
                let mut rows: Vec<AnyElement> = Vec::with_capacity(presets.len() + 3);
                rows.push(make_pp_opt(
                    "live-pp-opt-auto".to_owned(),
                    tr!("按自动规则匹配", "按自動規則符合", "Match auto rules").to_owned(),
                    tr!(
                        "录完后按已启用的自动触发预设处理",
                        "錄完後按已啟用的自動觸發預設處理",
                        "Follow enabled auto-trigger presets"
                    )
                    .to_owned(),
                    form.postprocess_preset_id.is_none(),
                    None,
                ));
                rows.push(make_pp_opt(
                    "live-pp-opt-none".to_owned(),
                    tr!("不做后处理", "不做後處理", "No post-processing").to_owned(),
                    tr!(
                        "仅保存原始直播录制文件",
                        "僅儲存原始直播錄製檔案",
                        "Keep raw recorded file only"
                    )
                    .to_owned(),
                    form.postprocess_preset_id.as_deref() == Some("none"),
                    Some("none".to_owned()),
                ));
                if !presets.is_empty() {
                    rows.push(
                        div()
                            .my(px(3.))
                            .h(px(1.))
                            .w_full()
                            .bg(theme::rule())
                            .into_any_element(),
                    );
                }
                for preset in &presets {
                    let pid = preset.id.clone();
                    let selected = form.postprocess_preset_id.as_deref() == Some(pid.as_str());
                    let step_n = preset.steps.iter().filter(|s| s.enabled).count();
                    rows.push(make_pp_opt(
                        format!("live-pp-opt-{pid}"),
                        crate::toolbox::display_preset_name(preset),
                        tr_format!(
                            "{step_n} 个步骤 · 每段封存后自动入队",
                            "{step_n} 個步驟 · 每段封存後自動入佇列",
                            "{step_n} step(s) · Enqueued after each segment"
                        ),
                        selected,
                        Some(pid),
                    ));
                }
                let est_h = ((presets.len() + 2) as f32 * 50.0 + 28.0).clamp(180.0, 360.0);
                let placement = self.place_shell_dropdown(
                    "live-res-pp-trigger",
                    layout,
                    360.0,
                    est_h,
                    widgets::DropdownAlign::Start,
                    widgets::DropdownPlacement {
                        left: fallback_left,
                        top: Some(TITLE_HEIGHT + 310.0),
                        bottom: None,
                        width: 360.0,
                        max_height: 340.0,
                        drop_up: false,
                    },
                );
                let inner_max_h = (placement.max_height - 14.0).max(120.0);
                widgets::apply_dropdown_placement(
                    div()
                        .id("live-res-pp-menu")
                        .occlude()
                        .p(px(6.))
                        .rounded(px(CONTAINER_RADIUS))
                        .border_1()
                        .border_color(theme::outline())
                        .bg(theme::bg())
                        .shadow_lg()
                        .child(
                            div()
                                .w_full()
                                .max_h(px(inner_max_h))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .children(rows)
                                .overflow_y_scrollbar()
                                .id("live-res-pp-scroll"),
                        ),
                    placement,
                )
                .into_any_element()
            }
        };

        div()
            .id("live-res-dd-backdrop")
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_click(cx.listener(|this, _, _, cx| {
                this.live_res_dropdown = None;
                cx.notify();
            }))
            .child(menu_card)
            .into_any_element()
    }
}

fn this_clear_stage_menus(shell: &mut Shell) {
    shell.more = None;
    shell.play_menu = None;
    shell.media_process_menu = None;
}
