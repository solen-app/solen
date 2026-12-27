//! 任务舞台内的协议 2 原生插件登录面板（稿 `L4`）：采用与「网页要用户操作」一致的紧凑圆盘版式（圆盘缩成标题左侧小点，
//! 下方面板承载宿主来源行、共享原生渲染器、合并等待提示与底部操作栏，最下方保留步骤条）。

use std::time::Instant;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, ParentElement as _, SharedString,
    Styled as _, Task, Window, div, point, px,
};
use solen_app::{AccountOffer, Offer, PluginFlowPhase, PluginFlowSnapshot};
use solen_scene::Mode;

use super::Shell;
use super::skeleton::Layout;
use crate::format;
use crate::plugin_ui::{self, FlowCallbacks, FlowKind, FlowViewInputs};
use crate::stage;
use crate::tasks::Row;
use crate::theme;
use crate::widgets::{self, CONTAINER_RADIUS, Toward};

const PANEL_OUT: f32 = 16.;
const PANEL_RIGHT: f32 = 24.;
const PANEL_TOP: f32 = 136.;
const PANEL_BOTTOM: f32 = 64.;
const DISC_LEFT: f32 = 42.;
const DISC_TOP: f32 = 98.;
const DISC_RADIUS: f32 = 15.;
const HEADING_LEFT: f32 = 76.;
const HEADING_TOP: f32 = 74.;
const SINGLE_DOWN: f32 = 40.;
const STEPS_BOTTOM: f32 = 22.;

/// 主窗口舞台当前挂载的单飞插件 `login` 视图状态。
pub(super) struct StageLoginState {
    pub plugin_id: String,
    pub flow_id: String,
    pub snapshot: PluginFlowSnapshot,
    pub inputs: Option<FlowViewInputs>,
    _watcher: Task<()>,
    _qr_ticker: Task<()>,
    _submit_task: Task<()>,
}

impl Shell {
    /// 若当前选中任务处于 `Offer::AccountRequired` 且该插件已有活跃的单飞 `login` 会话，自动同步挂载到舞台状态。
    pub(super) fn sync_stage_plugin_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.is_some() {
            if let Some(mut prev) = self.stage_login.take()
                && let Some(mut inp) = prev.inputs.take()
            {
                inp.wipe_all(window, cx);
            }
            return;
        }
        let wanted_plugin = {
            let tasks = self.tasks.read(cx);
            self.selected_row(tasks, cx).and_then(|row| {
                if !row.idle() {
                    return None;
                }
                match stage::offer(row) {
                    Some(Offer::AccountRequired(offer)) => {
                        Some((offer.plugin.clone(), &row.task.proxy))
                    }
                    _ => None,
                }
            })
        };
        let Some((plugin_id, route)) = wanted_plugin else {
            if let Some(mut prev) = self.stage_login.take()
                && let Some(mut inp) = prev.inputs.take()
            {
                inp.wipe_all(window, cx);
            }
            return;
        };

        let active_rx = self
            .tasks
            .read(cx)
            .service()
            .active_plugin_login_for(&plugin_id, route);
        let Some(rx) = active_rx else {
            // 若会话刚刚进入 Failed 状态（已从服务单飞表移除），保留在舞台上供用户查看原因或点「重新打开」
            let keep_failed = self.stage_login.as_ref().is_some_and(|st| {
                st.plugin_id == plugin_id
                    && matches!(st.snapshot.phase, PluginFlowPhase::Failed { .. })
            });
            if !keep_failed
                && let Some(mut prev) = self.stage_login.take()
                && let Some(mut inp) = prev.inputs.take()
            {
                inp.wipe_all(window, cx);
            }
            return;
        };

        let snap = rx.borrow().clone();
        if self
            .stage_login
            .as_ref()
            .is_some_and(|st| st.flow_id == snap.flow_id)
        {
            return;
        }
        self.bind_stage_login(plugin_id, rx, window, cx);
    }

    /// 在任务舞台点击「登录」打开或挂载单飞 `login` 会话（`from_plugin_detail = false`）。
    pub(super) fn open_stage_plugin_login(
        &mut self,
        plugin_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.selected(cx) else { return };
        let rx = match self
            .tasks
            .read(cx)
            .service()
            .open_task_plugin_login(id, &plugin_id)
        {
            Ok(rx) => rx,
            Err(err) => {
                self.tell(crate::i18n::error(&err), cx);
                return;
            }
        };
        self.bind_stage_login(plugin_id, rx, window, cx);
    }

    fn bind_stage_login(
        &mut self,
        plugin_id: String,
        mut rx: tokio::sync::watch::Receiver<PluginFlowSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mut prev) = self.stage_login.take()
            && let Some(mut inp) = prev.inputs.take()
        {
            inp.wipe_all(window, cx);
        }
        let initial = rx.borrow_and_update().clone();
        let flow_id = initial.flow_id.clone();
        let mut inputs = None;
        FlowViewInputs::sync(
            &mut inputs,
            Some(&initial),
            window,
            cx,
            Self::submit_stage_login,
        );
        let watch_flow_id = flow_id.clone();
        let watcher = cx.spawn_in(window, async move |this, cx| {
            while rx.changed().await.is_ok() {
                let next = rx.borrow_and_update().clone();
                let keep = this.update_in(cx, |this, window, cx| {
                    this.on_stage_login_updated(&watch_flow_id, next, window, cx)
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        });
        let qr_flow_id = flow_id.clone();
        let qr_ticker = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(plugin_ui::QR_TICK_INTERVAL)
                    .await;
                let keep = this.update_in(cx, |this, _, cx| {
                    let Some(st) = &this.stage_login else {
                        return false;
                    };
                    if st.flow_id != qr_flow_id {
                        return false;
                    }
                    if plugin_ui::needs_qr_countdown_tick(&st.snapshot, Instant::now()) {
                        cx.notify();
                    }
                    true
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        });
        self.stage_login = Some(StageLoginState {
            plugin_id,
            flow_id,
            snapshot: initial,
            inputs,
            _watcher: watcher,
            _qr_ticker: qr_ticker,
            _submit_task: Task::ready(()),
        });
        cx.notify();
    }

    fn on_stage_login_updated(
        &mut self,
        flow_id: &str,
        next: PluginFlowSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let matches_active = self
            .stage_login
            .as_ref()
            .is_some_and(|st| st.flow_id == flow_id);
        if !matches_active {
            return false;
        }
        match &next.phase {
            PluginFlowPhase::LoginDone { .. } => {
                if let Some(mut prev) = self.stage_login.take()
                    && let Some(mut inp) = prev.inputs.take()
                {
                    inp.wipe_all(window, cx);
                }
                cx.notify();
                false
            }
            PluginFlowPhase::Cancelled { timed_out } => {
                let timed_out = *timed_out;
                if let Some(mut prev) = self.stage_login.take()
                    && let Some(mut inp) = prev.inputs.take()
                {
                    inp.wipe_all(window, cx);
                }
                if timed_out {
                    self.tell(
                        tr!(
                            "插件释放登录会话超时，已重置插件子进程",
                            "外掛釋放登入工作階段逾時，已重設外掛子處理序",
                            "Plugin login cancel timed out. The worker process was reset."
                        )
                        .to_owned(),
                        cx,
                    );
                }
                cx.notify();
                false
            }
            PluginFlowPhase::BrowseDone(_) => false,
            PluginFlowPhase::Opening
            | PluginFlowPhase::Showing { .. }
            | PluginFlowPhase::Failed { .. } => {
                if let Some(st) = self.stage_login.as_mut() {
                    st.snapshot = next;
                    let snap_clone = st.snapshot.clone();
                    let mut slot = st.inputs.take();
                    FlowViewInputs::sync(
                        &mut slot,
                        Some(&snap_clone),
                        window,
                        cx,
                        Self::submit_stage_login,
                    );
                    if let Some(st_after) = self.stage_login.as_mut() {
                        st_after.inputs = slot;
                    }
                }
                cx.notify();
                true
            }
        }
    }

    pub(super) fn select_stage_login_value(
        &mut self,
        key: String,
        value: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self.stage_login.as_mut()
            && let Some(inp) = st.inputs.as_mut()
        {
            inp.set_value(key, value);
            cx.notify();
        }
    }

    pub(super) fn submit_stage_login(
        &mut self,
        action: &plugin_ui::FlowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(st) = self.stage_login.as_mut() else {
            return;
        };
        let PluginFlowPhase::Showing {
            view, busy_action, ..
        } = &st.snapshot.phase
        else {
            return;
        };
        if busy_action.is_some() || !action.matches(&st.snapshot.flow_id, view.rev) {
            return;
        }
        let values = st
            .inputs
            .as_mut()
            .map(|inp| inp.collect_for_action(view, &action.id, window, cx))
            .unwrap_or_default();
        let handle = self.tasks.read(cx).service().submit_plugin_login(
            &st.plugin_id,
            &action.flow_id,
            action.rev,
            &action.id,
            values,
        );
        st._submit_task = cx.spawn(async move |this, cx| {
            let _ = handle.await;
            let _ = this.update(cx, |_, cx| cx.notify());
        });
        cx.notify();
    }

    pub(super) fn cancel_stage_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut prev) = self.stage_login.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        drop(
            self.tasks
                .read(cx)
                .service()
                .cancel_plugin_login(&prev.plugin_id, Some(&prev.flow_id)),
        );
        cx.notify();
    }

    pub(super) fn reopen_stage_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut prev) = self.stage_login.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        let plugin_id = prev.plugin_id;
        let flow_id = prev.flow_id;
        let cancel_handle = self
            .tasks
            .read(cx)
            .service()
            .cancel_plugin_login(&plugin_id, Some(&flow_id));
        cx.spawn_in(window, async move |this, cx| {
            let _ = cancel_handle.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.open_stage_plugin_login(plugin_id, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// 判断当前选中任务是否应当渲染舞台内紧凑登录面板（`L4`）。
    pub(super) fn active_stage_account_offer<'a>(&self, row: &'a Row) -> Option<&'a AccountOffer> {
        if !row.idle() {
            return None;
        }
        let Some(Offer::AccountRequired(offer)) = stage::offer(row) else {
            return None;
        };
        self.stage_login
            .as_ref()
            .filter(|st| st.plugin_id == offer.plugin)
            .map(|_| offer)
    }

    /// 渲染任务舞台内的插件登录面板（稿 `L4`）。
    pub(super) fn render_stage_plugin_login(
        &self,
        row: &Row,
        offer: &AccountOffer,
        layout: Layout,
        now: Instant,
        cx: &Context<Self>,
    ) -> Div {
        let st = self
            .stage_login
            .as_ref()
            .expect("已由 active_stage_account_offer 确认存在");
        let snap = &st.snapshot;
        let id = row.task.id;
        let parent_batch = self.active_parent_batch(id, cx);
        let (left, down, bottom) = if layout.single {
            (layout.left, SINGLE_DOWN, PANEL_RIGHT)
        } else {
            (layout.left - PANEL_OUT, 28., PANEL_BOTTOM)
        };

        let disc = stage::disc(
            point(px(left + DISC_LEFT), px(DISC_TOP + down)),
            DISC_RADIUS,
            Mode::Asking,
            div(),
            cx,
        );

        let plugin_name = crate::i18n::plugin(&offer.name, &offer.name_i18n);
        let stage_title = tr_format!(
            "登录 {plugin_name}",
            "登入 {plugin_name}",
            "Sign in to {plugin_name}"
        );
        let stage_detail = format!(
            "{} · {}",
            row.task.spec.title,
            format::source(&row.task.spec.url)
        );
        let status_pill = plugin_ui::flow_status_pill(snap, FlowKind::Login, now);

        let heading = div()
            .absolute()
            .left(px(left + HEADING_LEFT))
            .right(px(PANEL_RIGHT))
            .top(px(HEADING_TOP + down))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(stage_title),
                    )
                    .child(
                        div()
                            .mt(px(4.))
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .truncate()
                            .child(stage_detail),
                    ),
            )
            .when_some(status_pill, |bar, pill| {
                bar.child(
                    div()
                        .flex_none()
                        .px(px(9.))
                        .py(px(3.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(theme::rule())
                        .text_size(px(12.))
                        .text_color(theme::ink_2())
                        .child(pill),
                )
            });

        let other_waiting = self
            .tasks
            .read(cx)
            .service()
            .count_other_tasks_waiting_for_account(&offer.plugin, &offer.target, Some(id));
        let extra_footer = (other_waiting > 0).then(|| {
            tr_format!(
                "另有 {other_waiting} 个任务等待这个账号，登录后一起继续。",
                "另有 {other_waiting} 個任務等待這個帳號，登入後一起繼續。",
                "{other_waiting} other tasks are waiting for this account and will resume together."
            )
        });

        let (body, actions_row) = plugin_ui::render_flow_body_and_actions(
            snap,
            st.inputs.as_ref(),
            now,
            true,
            extra_footer,
            FlowCallbacks {
                media: None,
                toward: Toward::Left,
                on_select_value: std::rc::Rc::new(|this: &mut Self, key, val, cx| {
                    this.select_stage_login_value(key, val, cx);
                }),
                on_submit_action: std::rc::Rc::new(Self::submit_stage_login),
                on_cancel: std::rc::Rc::new(|this: &mut Self, window, cx| {
                    this.cancel_stage_login(window, cx);
                }),
                on_reopen: std::rc::Rc::new(|this: &mut Self, window, cx| {
                    this.reopen_stage_login(window, cx);
                }),
                on_sign_in: None,
            },
            cx,
        );

        let panel = div()
            .id("stage-plugin-login")
            .absolute()
            .left(px(left))
            .right(px(PANEL_RIGHT))
            .top(px(PANEL_TOP + down))
            .bottom(px(bottom))
            .px(px(28.))
            .py(px(20.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::wash())
            .border_1()
            .border_color(theme::outline())
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .pb(px(14.))
                    .child(plugin_ui::render_host_source_line(
                        &snap.plugin_name,
                        &snap.plugin_name_i18n,
                        snap.plugin_version.as_deref(),
                        snap.plugin_source.as_ref(),
                        snap.plugin_commit.as_deref(),
                        true,
                    )),
            )
            .child(div().flex_none().h(px(1.)).bg(theme::rule()))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .py(px(20.))
                    .child(body)
                    .overflow_y_scrollbar()
                    .id(SharedString::from(format!(
                        "stage-flow-scroll-{}",
                        snap.flow_id
                    ))),
            )
            .child(div().flex_none().h(px(1.)).bg(theme::rule()))
            .child(div().flex_none().pt(px(14.)).child(actions_row));

        let steps_bar = (!layout.single).then(|| {
            let steps = stage::steps_for_account_required(row);
            div()
                .absolute()
                .left(px(layout.left))
                .right(px(PANEL_RIGHT))
                .bottom(px(STEPS_BOTTOM))
                .child(widgets::steps(steps, theme::accent()))
        });

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .children(
                layout
                    .single
                    .then(|| self.back_to_list(id, layout.left, cx)),
            )
            .when(!layout.single, |el| match parent_batch {
                Some((bid, btitle)) => {
                    el.child(self.back_to_batch_button(bid, btitle, left, 56., cx))
                }
                None => el.child(self.back_to_home_button(left, 56., cx)),
            })
            .child(disc)
            .child(heading)
            .child(panel)
            .children(steps_bar)
    }
}
