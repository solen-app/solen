//! 「浏览」单插件专属页内的原地登录与服务器连接流控制器。
//!
//! 复用 `plugin_ui` 的 `FlowViewInputs` 与 `render_flow_body_and_actions`，
//! 让用户在「浏览」页内直接完成账号登录、设备码授权或 WebDAV/服务器连接，
//! 完成后原地切换至新账号并加载目录或列表，全程无需跳转插件管理覆层。

use std::rc::Rc;
use std::time::Instant;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{Context, Div, FontWeight, ParentElement as _, Styled as _, Task, Window, div, px};
use solen_app::{PluginFlowPhase, PluginFlowSnapshot};

use super::{PlacesEvent, PlacesState};
use crate::plugin_ui::{self, FlowAction, FlowCallbacks, FlowKind, FlowViewInputs};
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size, Toward};

/// 单插件专属页当前挂载的原地 `login` 会话状态。
pub struct InlineLoginState {
    pub plugin_id: String,
    pub flow_id: String,
    pub snapshot: PluginFlowSnapshot,
    pub inputs: Option<FlowViewInputs>,
    /// 是否允许点击「取消」收起表单回到该插件的免登录搜索视图（对必须账号的空存储源隐藏取消或返回总览页）。
    pub dismissible_to_plugin: bool,
    _watcher: Task<()>,
    _qr_ticker: Task<()>,
    _submit_task: Task<()>,
}

impl PlacesState {
    /// 当前是否有活跃的原地登录会话（供键盘 `Esc` 逐层退出判断）。
    pub fn has_inline_login(&self) -> bool {
        self.inline_login.is_some()
    }

    /// 在指定插件的专属浏览页内启动或挂载单飞 `login` 会话。
    pub fn start_inline_login(
        &mut self,
        plugin_id: String,
        dismissible_to_plugin: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inline_login_error = None;
        let rx = match self
            .tasks
            .read(cx)
            .service()
            .open_plugin_login(&plugin_id, true)
        {
            Ok(rx) => rx,
            Err(err) => {
                self.inline_login_error = Some(crate::i18n::error(&err));
                cx.notify();
                return;
            }
        };
        self.bind_inline_login(plugin_id, dismissible_to_plugin, rx, window, cx);
    }

    fn bind_inline_login(
        &mut self,
        plugin_id: String,
        dismissible_to_plugin: bool,
        mut rx: tokio::sync::watch::Receiver<PluginFlowSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev) = &self.inline_login
            && prev.plugin_id != plugin_id
        {
            self.abort_inline_login(None, window, cx);
        } else {
            self.wipe_inline_login_ui_only(window, cx);
        }
        self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
        let login_seq = self.inline_login_seq;
        let initial = rx.borrow_and_update().clone();
        let flow_id = initial.flow_id.clone();
        let mut inputs = None;
        FlowViewInputs::sync(
            &mut inputs,
            Some(&initial),
            window,
            cx,
            Self::submit_inline_login,
        );

        let watch_flow_id = flow_id.clone();
        let watcher = cx.spawn_in(window, async move |this, cx| {
            while rx.changed().await.is_ok() {
                let next = rx.borrow_and_update().clone();
                let keep = this.update_in(cx, |this, window, cx| {
                    this.on_inline_login_updated(login_seq, &watch_flow_id, next, window, cx)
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
                    let Some(st) = &this.inline_login else {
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

        self.inline_login = Some(InlineLoginState {
            plugin_id,
            flow_id,
            snapshot: initial,
            inputs,
            dismissible_to_plugin,
            _watcher: watcher,
            _qr_ticker: qr_ticker,
            _submit_task: Task::ready(()),
        });
        cx.notify();
    }

    fn on_inline_login_updated(
        &mut self,
        login_seq: u64,
        flow_id: &str,
        next: PluginFlowSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.inline_login_seq != login_seq || !self.browse_visible || self.cmdk.open {
            return false;
        }
        let Some(plugin_id) = self
            .inline_login
            .as_ref()
            .filter(|st| st.flow_id == flow_id)
            .map(|st| st.plugin_id.clone())
        else {
            return false;
        };
        if self.route
            != (super::BrowseRoute::Plugin {
                plugin_id: plugin_id.clone(),
            })
        {
            return false;
        }

        match &next.phase {
            PluginFlowPhase::LoginDone { account, .. } => {
                let new_account_id = account.id.clone();
                self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
                self.wipe_inline_login_ui_only(window, cx);
                self.on_inline_login_succeeded(plugin_id, new_account_id, window, cx);
                false
            }
            PluginFlowPhase::Cancelled { timed_out } => {
                let timed_out = *timed_out;
                let dismissible = self
                    .inline_login
                    .as_ref()
                    .is_some_and(|st| st.dismissible_to_plugin);
                self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
                self.wipe_inline_login_ui_only(window, cx);
                if timed_out {
                    cx.emit(PlacesEvent::Tell(
                        tr!(
                            "插件释放登录会话超时，已重置插件子进程",
                            "外掛釋放登入工作階段逾時，已重設外掛子處理序",
                            "Plugin login cancel timed out. The worker process was reset."
                        )
                        .to_owned(),
                    ));
                }
                if !dismissible && self.plugin_requires_account_for_browse(&plugin_id, cx) {
                    self.return_to_browse_overview(window, cx);
                }
                cx.notify();
                false
            }
            PluginFlowPhase::BrowseDone(_) => false,
            PluginFlowPhase::Opening
            | PluginFlowPhase::Showing { .. }
            | PluginFlowPhase::Failed { .. } => {
                if let Some(st) = self.inline_login.as_mut() {
                    st.snapshot = next;
                    let snap_clone = st.snapshot.clone();
                    let mut slot = st.inputs.take();
                    FlowViewInputs::sync(
                        &mut slot,
                        Some(&snap_clone),
                        window,
                        cx,
                        Self::submit_inline_login,
                    );
                    if let Some(st_after) = self.inline_login.as_mut() {
                        st_after.inputs = slot;
                    }
                }
                cx.notify();
                true
            }
        }
    }

    fn wipe_inline_login_ui_only(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut prev) = self.inline_login.take()
            && let Some(mut inp) = prev.inputs.take()
        {
            inp.wipe_all(window, cx);
        }
    }

    /// 擦除原地登录密码框并释放无任务等待接管的服务端单飞 `login` 会话。
    pub(super) fn abort_inline_login(
        &mut self,
        keep_backend_for_plugin: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
        let Some(mut prev) = self.inline_login.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        if keep_backend_for_plugin != Some(prev.plugin_id.as_str()) {
            drop(
                self.tasks
                    .read(cx)
                    .service()
                    .cancel_plugin_login(&prev.plugin_id, Some(&prev.flow_id)),
            );
        }
    }

    /// 主窗口关闭时的无 `Window` 兜底清理：取消服务端单飞 `login` 会话并作废所有在途序号。
    pub fn release_on_window_close(&mut self, cx: &mut Context<Self>) {
        self.browse_visible = false;
        self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
        self.invalidate_overview_async();
        self.invalidate_plugin_search_async();
        if let Some(prev) = self.inline_login.take() {
            drop(
                self.tasks
                    .read(cx)
                    .service()
                    .cancel_plugin_login(&prev.plugin_id, Some(&prev.flow_id)),
            );
        }
    }

    /// 主动取消并关闭当前原地登录表单。
    pub fn cancel_inline_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
        let Some(mut prev) = self.inline_login.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        let plugin_id = prev.plugin_id;
        let flow_id = prev.flow_id;
        let dismissible = prev.dismissible_to_plugin;
        drop(
            self.tasks
                .read(cx)
                .service()
                .cancel_plugin_login(&plugin_id, Some(&flow_id)),
        );
        if !dismissible && self.plugin_requires_account_for_browse(&plugin_id, cx) {
            self.return_to_browse_overview(window, cx);
        }
        cx.notify();
    }

    pub(super) fn reopen_inline_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut prev) = self.inline_login.take() else {
            return;
        };
        if let Some(mut inp) = prev.inputs.take() {
            inp.wipe_all(window, cx);
        }
        self.inline_login_seq = self.inline_login_seq.wrapping_add(1);
        let reopen_seq = self.inline_login_seq;
        let plugin_id = prev.plugin_id;
        let flow_id = prev.flow_id;
        let dismissible = prev.dismissible_to_plugin;
        let cancel_handle = self
            .tasks
            .read(cx)
            .service()
            .cancel_plugin_login(&plugin_id, Some(&flow_id));
        cx.spawn_in(window, async move |this, cx| {
            let _ = cancel_handle.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                if this.inline_login_seq != reopen_seq
                    || !this.browse_visible
                    || this.cmdk.open
                    || this.route
                        != (super::BrowseRoute::Plugin {
                            plugin_id: plugin_id.clone(),
                        })
                {
                    return;
                }
                this.start_inline_login(plugin_id, dismissible, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn select_inline_login_value(
        &mut self,
        key: String,
        value: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self.inline_login.as_mut()
            && let Some(inp) = st.inputs.as_mut()
        {
            inp.set_value(key, value);
            cx.notify();
        }
    }

    pub(super) fn submit_inline_login(
        &mut self,
        action: &FlowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(st) = self.inline_login.as_mut() else {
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

    /// 在单插件专属页中央渲染内嵌原生登录 / 服务器连接卡片。
    pub(super) fn render_inline_login_card(
        &self,
        current_plugin_id: &str,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let st = self
            .inline_login
            .as_ref()
            .filter(|st| st.plugin_id == current_plugin_id)?;
        let now = Instant::now();
        let snap = &st.snapshot;
        let title_text = match &snap.phase {
            PluginFlowPhase::Showing { view, .. } if !view.title.trim().is_empty() => {
                crate::i18n::plugin(&view.title, &view.title_i18n).to_owned()
            }
            _ => tr!("连接账号", "連接帳號", "Connect account").to_owned(),
        };
        let status_pill = plugin_ui::flow_status_pill(snap, FlowKind::Login, now);
        let dismissible = st.dismissible_to_plugin;

        let (body, actions_row) = plugin_ui::render_flow_body_and_actions(
            snap,
            st.inputs.as_ref(),
            now,
            false,
            None,
            FlowCallbacks {
                media: None,
                toward: Toward::Right,
                on_select_value: Rc::new(|this: &mut Self, key, val, cx| {
                    this.select_inline_login_value(key, val, cx);
                }),
                on_submit_action: Rc::new(|this: &mut Self, act_id, window, cx| {
                    this.submit_inline_login(act_id, window, cx);
                }),
                on_cancel: Rc::new(|this: &mut Self, window, cx| {
                    this.cancel_inline_login(window, cx);
                }),
                on_reopen: Rc::new(|this: &mut Self, window, cx| {
                    this.reopen_inline_login(window, cx);
                }),
                on_sign_in: None,
            },
            cx,
        );

        let inline_err = match &snap.phase {
            PluginFlowPhase::Showing {
                inline_error: Some(err),
                ..
            } => Some(err.clone()),
            _ => None,
        };

        let card = div()
            .w_full()
            .max_w(px(560.))
            .mx_auto()
            .my(px(12.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::outline())
            .bg(theme::alpha(theme::bg(), 0.90))
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(22.))
                    .pt(px(18.))
                    .pb(px(12.))
                    .border_b_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(15.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(title_text),
                            )
                            .child(plugin_ui::render_host_source_line(
                                &snap.plugin_name,
                                &snap.plugin_name_i18n,
                                snap.plugin_version.as_deref(),
                                snap.plugin_source.as_ref(),
                                snap.plugin_commit.as_deref(),
                                true,
                            )),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .when_some(status_pill, |r, pill| {
                                r.child(
                                    div()
                                        .px(px(8.))
                                        .py(px(3.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(theme::rule())
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_2())
                                        .child(pill),
                                )
                            })
                            .child(
                                Button::new(
                                    "inline-login-cancel",
                                    if dismissible {
                                        tr!("收起", "收合", "Close")
                                    } else {
                                        tr!("‹ 返回浏览", "‹ 返回瀏覽", "‹ Back")
                                    },
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.cancel_inline_login(window, cx);
                                    },
                                )),
                            ),
                    ),
            )
            .when_some(inline_err, |c, err| {
                c.child(
                    div()
                        .px(px(22.))
                        .pt(px(12.))
                        .child(widgets::error_text(err)),
                )
            })
            .child(div().px(px(22.)).py(px(18.)).child(body))
            .child(
                div()
                    .px(px(22.))
                    .py(px(14.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .bg(theme::sunken())
                    .rounded_b(px(CONTAINER_RADIUS))
                    .child(actions_row),
            );

        Some(card)
    }
}
