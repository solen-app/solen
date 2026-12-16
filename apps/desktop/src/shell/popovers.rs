//! 主窗口的轻量弹出层：全局限速、单任务/批量限速、同时下载数、类型筛选、单栏多选「更多」。
//! 所有弹出层共享窗口级透明遮罩（点外面关闭）与 Esc 最高优先级关闭。

use std::num::NonZeroU64;
use std::time::Instant;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    px,
};
use solen_app::{Action, Settings, Status, TaskId};

use super::list::KindFilter;
use super::skeleton::Layout;
use super::{COLUMN_LEFT, Popover, Shell};
use crate::settings::{COMMON_LIMITS_MB, SpeedUnit};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

/// 限速弹出层的编辑状态（全局 / 单任务 / 多选共用）。
pub(super) struct SpeedPopoverState {
    pub limited: bool,
    pub unit: SpeedUnit,
    pub input: Entity<InputState>,
    _sub: Subscription,
}

impl Shell {
    pub(super) fn close_popover(&mut self, cx: &mut Context<Self>) {
        self.popover = None;
        self.speed_popover = None;
        cx.notify();
    }

    pub(super) fn toggle_popover(&mut self, target: Popover, cx: &mut Context<Self>) {
        if self.popover == Some(target) {
            self.close_popover(cx);
        } else {
            self.popover = Some(target);
            self.speed_popover = None;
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
            None => ("8".to_owned(), SpeedUnit::Mbps),
        };
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("8");
            state.set_value(initial, window, cx);
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. })
                    && this.speed_popover.as_ref().is_some_and(|s| s.limited)
                {
                    this.apply_speed_popover_input(cx);
                }
            },
        );
        self.popover = Some(kind);
        self.speed_popover = Some(SpeedPopoverState {
            limited: current.is_some(),
            unit,
            input,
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
        let Some(state) = self.speed_popover.as_mut() else {
            return;
        };
        state.limited = limited;
        if !limited {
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
        if limited {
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
            self.apply_speed_limit_target(Some(bps), cx);
        }
    }

    /// 渲染当前打开的弹出层与点击外部关闭的遮罩。
    pub(super) fn render_popover(
        &self,
        column: f32,
        layout: Layout,
        now: Instant,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let popover = self.popover?;
        let card: AnyElement = match popover {
            // 滚动组件会把原元素包在相对定位的容器内，窗口坐标只设置在滚动区外。
            Popover::GlobalSpeed => div()
                .absolute()
                .top(px(TITLE_HEIGHT + 4.))
                .right(px(20.))
                .w(px(376.))
                .child(
                    self.render_speed_card(
                        tr!("全局限速", "全域限速", "Global speed limit"),
                        true,
                        self.tasks.read(cx).settings().download_limit,
                        now,
                        cx,
                    )
                    .w_full()
                    .h_auto()
                    .max_h(px(layout.height - TITLE_HEIGHT - 18.))
                    .overflow_y_scrollbar(),
                )
                .into_any_element(),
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
                    now,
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
                    now,
                    cx,
                )
                .absolute()
                .bottom(px(96.))
                .right(px(layout.margin()))
                .w(px(340.))
                .into_any_element()
            }
            Popover::Concurrency => self
                .render_concurrency_card(cx)
                .absolute()
                .top(px(TITLE_HEIGHT + 116.))
                .left(px((COLUMN_LEFT + column - 280.).max(COLUMN_LEFT)))
                .w(px(280.))
                .into_any_element(),
            Popover::KindFilter => self
                .render_kind_filter_card(cx)
                .absolute()
                .top(px(TITLE_HEIGHT + 92.))
                .left(px((COLUMN_LEFT + column - 168.).max(COLUMN_LEFT)))
                .w(px(168.))
                .into_any_element(),
            Popover::MultiMore => self
                .render_multi_more_card(cx)
                .absolute()
                .bottom(px(80.))
                .right(px(16.))
                .w(px(184.))
                .into_any_element(),
        };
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
                        .on_click(cx.listener(|this, _, _, cx| this.close_popover(cx))),
                )
                .child(card)
                .into_any_element(),
        )
    }

    fn render_speed_card(
        &self,
        title: &'static str,
        global: bool,
        current: Option<NonZeroU64>,
        now: Instant,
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
            let activity = self.tasks.read(cx).activity(now);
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
            .when(global, |card| card.child(self.queue_controls(cx)))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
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
            .when(limited, |card| {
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
                        )),
                )
                .child(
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
            .children(live_note.map(|(text, warn)| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(div().h(px(1.)).bg(theme::rule()))
                    .child(widgets::note(text, warn))
            }))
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

    fn queue_controls(&self, cx: &Context<Self>) -> gpui_kit::Div {
        let tasks = self.tasks.read(cx);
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
        let confirm = tasks.settings().confirm_before_start;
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
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(widgets::caption(tr!("新建任务", "新建任務", "New tasks")))
                    .child(mode(
                        true,
                        "queue-confirm",
                        tr!("先确认", "先確認", "Ask first"),
                    ))
                    .child(mode(
                        false,
                        "queue-quick",
                        tr!("直接开始", "直接開始", "Start now"),
                    )),
            )
            .child(self.concurrency_controls(cx))
            .when(!pause.is_empty() || !resume.is_empty(), |col| {
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .when(!pause.is_empty(), |d| {
                            d.child(
                                Button::new(
                                    "queue-pause",
                                    tr_format!(
                                        "暂停下载 · {}",
                                        "暫停下載 · {}",
                                        "Pause downloads · {}",
                                        pause.len()
                                    ),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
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
                                        "Resume downloads · {}",
                                        resume.len()
                                    ),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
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
            .child(div().h(px(1.)).bg(theme::rule()))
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
            .child(div().h(px(1.)).bg(theme::rule()))
            .child(
                Button::new(
                    "row-density",
                    if self.list.read(cx).compact() {
                        tr!("标准行距", "標準行距", "Roomy rows")
                    } else {
                        tr!("紧凑行距", "緊湊行距", "Compact rows")
                    },
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.list.update(cx, |list, cx| list.toggle_compact(cx));
                    this.close_popover(cx);
                })),
            )
    }

    fn render_multi_more_card(&self, cx: &Context<Self>) -> gpui_kit::Stateful<gpui_kit::Div> {
        let summary = self.multi_summary(Instant::now(), cx);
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
}
