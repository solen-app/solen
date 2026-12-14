//! 协议第 2 版声明式插件交互界面的共享原生渲染器（`ui.version = 1`）。
//!
//! 插件详情内（`L2` 登录、`L3` 浏览）与任务舞台内（`L4` `account_required` 就地登录）共用同一套视图状态管理、
//! 本地二维码编码、倒计时刷新与敏感输入即用即擦逻辑。

pub mod qr;

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use solen_app::plugin::{NoteTone, Translations, UiAction, UiBlock, UiField, UiView};
use solen_app::{PluginFlowPhase, PluginFlowSnapshot, PluginSource};

use self::qr::QrMatrix;
use crate::plugins::text as plugin_text;
use crate::theme;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};

/// 交互会话的业务种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    Login,
    Browse,
}

/// 单个活跃视图版本（`(flow_id, rev)`）在桌面端的本地输入状态。
///
/// 当 `flow_id` 或 `rev` 切换、会话取消或视图卸载时，所有敏感输入框（`otp` / `password`）立即清空。
pub struct FlowViewInputs {
    pub flow_id: String,
    pub rev: u32,
    text_inputs: HashMap<String, (Entity<InputState>, bool)>,
    input_subs: Vec<Subscription>,
    values: BTreeMap<String, serde_json::Value>,
    qr_cache: Option<(String, Result<QrMatrix, &'static str>)>,
}

impl FlowViewInputs {
    /// 按当前快照同步本地控件状态；若 `(flow_id, rev)` 已变化则擦除旧敏感输入并按新 `UiView` 重建。
    pub fn sync<V: 'static>(
        slot: &mut Option<Self>,
        snapshot: Option<&PluginFlowSnapshot>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_enter: impl Fn(&mut V, String, &mut Window, &mut Context<V>) + Clone + 'static,
    ) {
        let Some(snap) = snapshot else {
            if let Some(mut prev) = slot.take() {
                prev.wipe_all(window, cx);
            }
            return;
        };
        let PluginFlowPhase::Showing { view, .. } = &snap.phase else {
            if let Some(mut prev) = slot.take() {
                prev.wipe_all(window, cx);
            }
            return;
        };
        if let Some(existing) = slot.as_ref()
            && existing.flow_id == snap.flow_id
            && existing.rev == view.rev
        {
            return;
        }
        if let Some(mut prev) = slot.take() {
            prev.wipe_all(window, cx);
        }

        let mut text_inputs = HashMap::new();
        let mut input_subs = Vec::new();
        let mut values = BTreeMap::new();
        let mut qr_cache = None;
        let default_action_id = view.actions.first().map(|a| a.id.clone());

        for block in &view.blocks {
            match block {
                UiBlock::Qr { payload, .. } => {
                    if qr_cache.is_none() {
                        qr_cache = Some((payload.clone(), QrMatrix::encode(payload)));
                    }
                }
                UiBlock::List { key, value, .. } => {
                    values.insert(key.clone(), serde_json::Value::String(value.clone()));
                }
                UiBlock::Form { fields } => {
                    for field in fields {
                        match field {
                            UiField::Bool { key, value, .. } => {
                                values.insert(key.clone(), serde_json::Value::Bool(*value));
                            }
                            UiField::Enum { key, value, .. } => {
                                values
                                    .insert(key.clone(), serde_json::Value::String(value.clone()));
                            }
                            UiField::Text {
                                key,
                                placeholder,
                                placeholder_i18n,
                                value,
                                ..
                            } => {
                                let ph_raw = placeholder.clone();
                                let ph_i18n = placeholder_i18n.clone();
                                let compute_ph = move || {
                                    ph_raw
                                        .as_deref()
                                        .map(|p| crate::i18n::plugin(p, &ph_i18n).to_owned())
                                };
                                let init = value.clone();
                                let input = cx.new(|cx| {
                                    let mut st = InputState::new(window, cx).default_value(init);
                                    if let Some(ph) = compute_ph() {
                                        st = st.placeholder(ph);
                                    }
                                    cx.observe_global_in::<crate::i18n::LocaleChanged>(
                                        window,
                                        move |state, window, cx| {
                                            state.set_placeholder(
                                                compute_ph().unwrap_or_default(),
                                                window,
                                                cx,
                                            );
                                        },
                                    )
                                    .detach();
                                    st
                                });
                                if let Some(act_id) = default_action_id.clone() {
                                    let on_enter_cb = on_enter.clone();
                                    let sub = cx.subscribe_in(
                                        &input,
                                        window,
                                        move |this: &mut V, _, ev: &InputEvent, window, cx| {
                                            if matches!(ev, InputEvent::PressEnter { .. }) {
                                                on_enter_cb(this, act_id.clone(), window, cx);
                                            }
                                        },
                                    );
                                    input_subs.push(sub);
                                }
                                text_inputs.insert(key.clone(), (input, false));
                            }
                            UiField::Otp { key, length, .. } => {
                                let ph = "•".repeat(usize::from((*length).clamp(4, 10)));
                                let input =
                                    cx.new(|cx| InputState::new(window, cx).placeholder(ph));
                                if let Some(act_id) = default_action_id.clone() {
                                    let on_enter_cb = on_enter.clone();
                                    let sub = cx.subscribe_in(
                                        &input,
                                        window,
                                        move |this: &mut V, _, ev: &InputEvent, window, cx| {
                                            if matches!(ev, InputEvent::PressEnter { .. }) {
                                                on_enter_cb(this, act_id.clone(), window, cx);
                                            }
                                        },
                                    );
                                    input_subs.push(sub);
                                }
                                text_inputs.insert(key.clone(), (input, true));
                            }
                            UiField::Password {
                                key,
                                placeholder,
                                placeholder_i18n,
                                ..
                            } => {
                                let ph_raw = placeholder.clone();
                                let ph_i18n = placeholder_i18n.clone();
                                let compute_ph = move || {
                                    ph_raw
                                        .as_deref()
                                        .map(|p| crate::i18n::plugin(p, &ph_i18n).to_owned())
                                        .unwrap_or_else(|| {
                                            tr!(
                                                "输入密码或令牌",
                                                "輸入密碼或權杖",
                                                "Enter password"
                                            )
                                            .to_owned()
                                        })
                                };
                                let input = cx.new(|cx| {
                                    let st = InputState::new(window, cx)
                                        .placeholder(compute_ph())
                                        .masked(true);
                                    cx.observe_global_in::<crate::i18n::LocaleChanged>(
                                        window,
                                        move |state, window, cx| {
                                            state.set_placeholder(compute_ph(), window, cx);
                                        },
                                    )
                                    .detach();
                                    st
                                });
                                if let Some(act_id) = default_action_id.clone() {
                                    let on_enter_cb = on_enter.clone();
                                    let sub = cx.subscribe_in(
                                        &input,
                                        window,
                                        move |this: &mut V, _, ev: &InputEvent, window, cx| {
                                            if matches!(ev, InputEvent::PressEnter { .. }) {
                                                on_enter_cb(this, act_id.clone(), window, cx);
                                            }
                                        },
                                    );
                                    input_subs.push(sub);
                                }
                                text_inputs.insert(key.clone(), (input, true));
                            }
                        }
                    }
                }
                UiBlock::Note { .. } => {}
            }
        }

        *slot = Some(Self {
            flow_id: snap.flow_id.clone(),
            rev: view.rev,
            text_inputs,
            input_subs,
            values,
            qr_cache,
        });
    }

    /// 修改非文本型的选择值（`bool` / `enum` / `list`）。
    pub fn set_value(&mut self, key: String, value: serde_json::Value) {
        self.values.insert(key, value);
    }

    /// 收集指定 `action.send` 所需的输入键值，并在同一同步帧内立即清空涉及的敏感输入框（`otp` / `password`）。
    pub fn collect_for_action(
        &mut self,
        view: &UiView,
        action_id: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> BTreeMap<String, serde_json::Value> {
        let mut out = BTreeMap::new();
        let Some(action) = view.actions.iter().find(|a| a.id == action_id) else {
            return out;
        };
        for key in &action.send {
            if let Some((input, is_secret)) = self.text_inputs.get(key).cloned() {
                let raw = input.read(cx).value().to_string();
                if is_secret {
                    input.update(cx, |st, cx| st.set_value("", window, cx));
                }
                out.insert(key.clone(), serde_json::Value::String(raw));
            } else if let Some(val) = self.values.get(key) {
                out.insert(key.clone(), val.clone());
            }
        }
        out
    }

    /// 立即擦除全部敏感输入框与缓存值。
    pub fn wipe_all(&mut self, window: &mut Window, cx: &mut App) {
        for (input, is_secret) in self.text_inputs.values() {
            if *is_secret {
                input.update(cx, |st, cx| st.set_value("", window, cx));
            }
        }
        self.values.clear();
        self.qr_cache = None;
        self.input_subs.clear();
    }
}

/// 宿主统一生成的插件来源与保密说明行（严格位于插件声明式内容容器之外）。
pub fn render_host_source_line(
    name: &str,
    name_i18n: &Translations,
    version: Option<&str>,
    source: Option<&PluginSource>,
    commit: Option<&str>,
    is_login: bool,
) -> Div {
    let display_name = crate::i18n::plugin(name, name_i18n);
    let title_part = match version {
        Some(ver) => format!("{display_name} {ver}"),
        None => display_name.to_owned(),
    };
    let mut tail = Vec::new();
    if let Some(src) = source {
        let src_label = plugin_text::source_label(src);
        tail.push(tr_format!(
            "来自 {src_label}",
            "來自 {src_label}",
            "from {src_label}"
        ));
    }
    if let Some(c) = commit.filter(|s| !s.is_empty()) {
        let short = plugin_text::short_commit(c);
        tail.push(tr_format!("提交 {short}", "提交 {short}", "commit {short}"));
    }
    if is_login {
        tail.push(
            tr!(
                "你输入的内容只发送给此插件",
                "你輸入的內容只傳送給此外掛",
                "Your input is sent only to this plugin"
            )
            .to_owned(),
        );
    }
    let tail_str = if tail.is_empty() {
        String::new()
    } else {
        format!(" · {}", tail.join(" · "))
    };

    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .gap(px(8.))
        .child(div().pt(px(6.)).child(widgets::dot(
            if is_login {
                theme::warn()
            } else {
                theme::accent()
            },
            6.,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(theme::ink_3())
                .child(format!("{title_part}{tail_str}")),
        )
}

/// 顶栏右侧的状态胶囊文案。
pub fn flow_status_pill(snap: &PluginFlowSnapshot, kind: FlowKind, now: Instant) -> Option<String> {
    match &snap.phase {
        PluginFlowPhase::Opening => Some(tr!("正在连接…", "正在連接…", "Connecting…").to_owned()),
        PluginFlowPhase::Showing {
            view,
            busy_action,
            qr_expires_at,
            qr_expired,
            ..
        } => {
            if busy_action.is_some() {
                return Some(tr!("正在提交…", "正在提交…", "Submitting…").to_owned());
            }
            let has_qr = view.blocks.iter().any(|b| matches!(b, UiBlock::Qr { .. }));
            if has_qr {
                let expired = *qr_expired
                    || qr_expires_at.is_some_and(|dl| dl.saturating_duration_since(now).is_zero());
                return Some(if expired {
                    tr!("二维码已过期", "行動條碼已過期", "QR code expired").to_owned()
                } else {
                    tr!("等待扫码", "等待掃碼", "Scan QR code").to_owned()
                });
            }
            if kind == FlowKind::Browse
                && let Some(acc) = &snap.account_label
            {
                return Some(acc.clone());
            }
            if view.rev > 1 {
                Some(tr_format!("第 {} 步", "第 {} 步", "Step {}", view.rev))
            } else {
                None
            }
        }
        PluginFlowPhase::Failed {
            timed_out,
            account_required,
            ..
        } => Some(if *account_required {
            tr!("需要登录", "需要登入", "Sign-in required").to_owned()
        } else if *timed_out {
            tr!("操作超时", "操作逾時", "Timed out").to_owned()
        } else {
            tr!("需要重试", "需要重試", "Retry needed").to_owned()
        }),
        PluginFlowPhase::LoginDone { .. } | PluginFlowPhase::BrowseDone(_) => {
            Some(tr!("已完成", "已完成", "Done").to_owned())
        }
        PluginFlowPhase::Cancelled { .. } => None,
    }
}

pub type SelectValueFn<V> = std::rc::Rc<dyn Fn(&mut V, String, serde_json::Value, &mut Context<V>)>;
pub type SubmitActionFn<V> = std::rc::Rc<dyn Fn(&mut V, String, &mut Window, &mut Context<V>)>;
pub type FlowControlFn<V> = std::rc::Rc<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

/// 渲染插件交互流的回调集合，支持在 `PluginsView` 与 `Shell` 两种实体上下文中零拷贝复用。
pub struct FlowCallbacks<V: 'static> {
    pub toward: Toward,
    pub on_select_value: SelectValueFn<V>,
    pub on_submit_action: SubmitActionFn<V>,
    pub on_cancel: FlowControlFn<V>,
    pub on_reopen: FlowControlFn<V>,
    /// 详情 `browse` 遇到 `account_required` 失败时主按钮切换为「去登录」并调用此回调。
    pub on_sign_in: Option<FlowControlFn<V>>,
}

/// 渲染插件会话的主体内容区（不含外层框与宿主来源行）及底部行动栏：`L2`、`L3`、`L4` 完全共用。
/// `show_view_title` 为真时（如 `L4` 任务舞台面板内）在块列表上方渲染 `view.title`。
pub fn render_flow_body_and_actions<V: 'static>(
    snap: &PluginFlowSnapshot,
    inputs: Option<&FlowViewInputs>,
    now: Instant,
    show_view_title: bool,
    extra_footer_note: Option<String>,
    callbacks: FlowCallbacks<V>,
    cx: &Context<V>,
) -> (Div, Div) {
    let FlowCallbacks {
        toward,
        on_select_value: on_select_rc,
        on_submit_action: on_submit_rc,
        on_cancel: on_cancel_rc,
        on_reopen: on_reopen_rc,
        on_sign_in: on_sign_in_opt,
    } = callbacks;

    match &snap.phase {
        PluginFlowPhase::Opening => {
            let body = div()
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .text_size(px(13.))
                .text_color(theme::ink_2())
                .child(tr!(
                    "正在打开插件界面…",
                    "正在開啟外掛介面…",
                    "Opening plugin view…"
                ));
            let cancel_cb = on_cancel_rc.clone();
            let actions = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    Button::new(
                        "flow-cancel-opening",
                        tr!("取消", "取消", "Cancel"),
                        Kind::Text,
                    )
                    .on_click(cx.listener(
                        move |this, _: &ClickEvent, window, cx| {
                            cancel_cb(this, window, cx);
                        },
                    )),
                );
            (body, actions)
        }
        PluginFlowPhase::Failed {
            message,
            timed_out,
            account_required,
        } => {
            let title = if *timed_out {
                tr!(
                    "插件响应超时，本次会话已关闭",
                    "外掛回應逾時，本次工作階段已關閉",
                    "The plugin timed out and this session was closed"
                )
            } else if *account_required {
                tr!(
                    "需要登录账号后才能继续",
                    "需要登入帳號後才能繼續",
                    "Sign in required to continue"
                )
            } else {
                tr!(
                    "无法完成本次操作",
                    "無法完成本次操作",
                    "Could not complete this step"
                )
            };
            let body = div()
                .py(px(8.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::warn())
                        .child(title),
                )
                .child(widgets::note(message.clone(), true));
            let cancel_cb = on_cancel_rc.clone();
            let close_label = if show_view_title {
                tr!("关闭", "關閉", "Close")
            } else {
                tr!("返回详情", "返回詳情", "Back to details")
            };
            let primary_btn = if *account_required && let Some(sign_in_cb) = on_sign_in_opt {
                Button::new(
                    "flow-go-sign-in",
                    tr!("去登录", "前往登入", "Sign in"),
                    Kind::Primary,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    sign_in_cb(this, window, cx);
                }))
            } else {
                let reopen_cb = on_reopen_rc.clone();
                Button::new(
                    "flow-retry-open",
                    tr!("重新打开", "重新開啟", "Reopen"),
                    Kind::Primary,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    reopen_cb(this, window, cx);
                }))
            };
            let actions = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    Button::new("flow-close-failed", close_label, Kind::Text).on_click(
                        cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cancel_cb(this, window, cx);
                        }),
                    ),
                )
                .child(primary_btn);
            (body, actions)
        }
        PluginFlowPhase::Showing {
            view,
            busy_action,
            qr_expires_at,
            qr_expired,
            inline_error,
        } => {
            let busy = busy_action.is_some();
            let remaining_secs = qr_expires_at
                .map(|dl| dl.saturating_duration_since(now).as_secs())
                .unwrap_or(0);
            let is_qr_expired = *qr_expired || (qr_expires_at.is_some() && remaining_secs == 0);

            let mut block_els: Vec<AnyElement> = Vec::with_capacity(view.blocks.len() + 3);
            if show_view_title {
                let localized_title = crate::i18n::plugin(&view.title, &view.title_i18n).to_owned();
                block_els.push(
                    div()
                        .text_size(px(18.))
                        .line_height(px(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(localized_title)
                        .into_any_element(),
                );
            }
            for (b_idx, block) in view.blocks.iter().enumerate() {
                match block {
                    UiBlock::Note {
                        text,
                        text_i18n,
                        tone,
                    } => {
                        let localized = crate::i18n::plugin(text, text_i18n).to_owned();
                        let el = match tone {
                            NoteTone::Error => div()
                                .pl(px(12.))
                                .border_l_2()
                                .border_color(theme::warn())
                                .text_size(px(13.))
                                .line_height(px(20.))
                                .text_color(theme::warn())
                                .child(localized),
                            NoteTone::Normal => div()
                                .pl(px(12.))
                                .border_l_2()
                                .border_color(theme::outline())
                                .text_size(px(13.5))
                                .line_height(px(21.))
                                .text_color(theme::ink_2())
                                .child(localized),
                        };
                        block_els.push(el.into_any_element());
                    }
                    UiBlock::Qr {
                        payload,
                        poll_ms,
                        caption,
                        caption_i18n,
                        ..
                    } => {
                        if is_qr_expired {
                            let reopen_cb = on_reopen_rc.clone();
                            block_els.push(
                                div()
                                    .p(px(16.))
                                    .rounded(px(widgets::CONTAINER_RADIUS))
                                    .bg(theme::wash())
                                    .border_1()
                                    .border_color(theme::alpha(theme::warn(), 0.4))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(16.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.))
                                            .child(
                                                div()
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme::warn())
                                                    .child(tr!(
                                                        "二维码已过期",
                                                        "行動條碼已過期",
                                                        "QR code expired"
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(theme::ink_3())
                                                    .child(tr!(
                                                        "已停止自动轮询，请重新获取新二维码。",
                                                        "已停止自動輪詢，請重新獲取新行動條碼。",
                                                        "Polling stopped. Request a new QR code to continue."
                                                    )),
                                            ),
                                    )
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("qr-refresh-{b_idx}")),
                                            tr!("重新获取", "重新獲取", "Get new code"),
                                            Kind::Warn,
                                        )
                                        .size(Size::Small)
                                        .on_click(cx.listener(
                                            move |this, _: &ClickEvent, window, cx| {
                                                reopen_cb(this, window, cx);
                                            },
                                        )),
                                    )
                                    .into_any_element(),
                            );
                        } else {
                            let matrix_res = inputs
                                .and_then(|inp| inp.qr_cache.as_ref())
                                .filter(|(cached, _)| cached == payload)
                                .map(|(_, res)| res.clone())
                                .unwrap_or_else(|| QrMatrix::encode(payload));
                            let qr_visual: AnyElement = match matrix_res {
                                Ok(matrix) => qr::render_qr_box(&matrix, 176.).into_any_element(),
                                Err(err) => widgets::error_text(err.to_owned()).into_any_element(),
                            };
                            let cap_text = caption
                                .as_deref()
                                .map(|c| crate::i18n::plugin(c, caption_i18n).to_owned())
                                .unwrap_or_else(|| {
                                    tr!(
                                        "使用手机或桌面客户端扫描二维码确认授权。",
                                        "使用手機或桌面用戶端掃描行動條碼確認授權。",
                                        "Scan this QR code in your app to authorize."
                                    )
                                    .to_owned()
                                });
                            let poll_secs = (*poll_ms).max(1000).div_ceil(1000);
                            let timing_line = tr_format!(
                                "{remaining_secs} 秒后过期 · 每 {poll_secs} 秒查询一次",
                                "{remaining_secs} 秒後過期 · 每 {poll_secs} 秒查詢一次",
                                "Expires in {remaining_secs} s · Polls every {poll_secs} s"
                            );
                            block_els.push(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(22.))
                                    .child(qr_visual)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(180.))
                                            .flex()
                                            .flex_col()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .line_height(px(20.))
                                                    .text_color(theme::ink_2())
                                                    .child(cap_text),
                                            )
                                            .child(
                                                widgets::mono(div())
                                                    .text_size(px(12.))
                                                    .text_color(theme::ink_3())
                                                    .child(timing_line),
                                            ),
                                    )
                                    .into_any_element(),
                            );
                        }
                    }
                    UiBlock::List {
                        key,
                        label,
                        label_i18n,
                        items,
                        value,
                    } => {
                        let current = inputs
                            .and_then(|inp| inp.values.get(key))
                            .and_then(|v| v.as_str())
                            .unwrap_or(value.as_str());
                        let list_label = crate::i18n::plugin(label, label_i18n).to_owned();
                        let rows: Vec<AnyElement> = items
                            .iter()
                            .enumerate()
                            .map(|(idx, item)| {
                                let selected = current == item.id;
                                let item_title =
                                    crate::i18n::plugin(&item.title, &item.title_i18n).to_owned();
                                let item_detail = item
                                    .detail
                                    .as_deref()
                                    .map(|d| crate::i18n::plugin(d, &item.detail_i18n).to_owned());
                                let k = key.clone();
                                let picked_id = item.id.clone();
                                let select_cb = on_select_rc.clone();

                                let dot = div()
                                    .w(px(14.))
                                    .h(px(14.))
                                    .rounded_full()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .border_1()
                                    .border_color(if selected {
                                        theme::accent()
                                    } else {
                                        theme::outline()
                                    })
                                    .when(selected, |d| {
                                        d.child(
                                            div()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .rounded_full()
                                                .bg(theme::accent()),
                                        )
                                    });

                                let row = div()
                                    .id(SharedString::from(format!(
                                        "flow-list-{}-{b_idx}-{idx}",
                                        snap.flow_id
                                    )))
                                    .w_full()
                                    .px(px(14.))
                                    .py(px(10.))
                                    .rounded(px(CONTROL_RADIUS))
                                    .flex()
                                    .items_center()
                                    .gap(px(12.))
                                    .child(dot)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme::ink())
                                                    .truncate()
                                                    .child(item_title),
                                            )
                                            .when_some(item_detail, |col, det| {
                                                col.child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .text_color(theme::ink_2())
                                                        .truncate()
                                                        .child(det),
                                                )
                                            }),
                                    );
                                let styled = if selected {
                                    widgets::lit(row, toward, theme::accent())
                                } else {
                                    row.border_1()
                                        .border_color(gpui_kit::transparent_black())
                                        .hover(|s| s.bg(theme::wash()))
                                };
                                if busy {
                                    styled.opacity(0.6).into_any_element()
                                } else {
                                    styled
                                        .cursor_pointer()
                                        .on_click(cx.listener(
                                            move |this, _: &ClickEvent, _, cx| {
                                                select_cb(
                                                    this,
                                                    k.clone(),
                                                    serde_json::Value::String(picked_id.clone()),
                                                    cx,
                                                );
                                            },
                                        ))
                                        .into_any_element()
                                }
                            })
                            .collect();

                        block_els.push(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .child(widgets::caption(list_label))
                                .child(div().flex().flex_col().gap(px(4.)).children(rows))
                                .into_any_element(),
                        );
                    }
                    UiBlock::Form { fields } => {
                        let mut field_els: Vec<AnyElement> = Vec::with_capacity(fields.len());
                        for (f_idx, field) in fields.iter().enumerate() {
                            match field {
                                UiField::Text {
                                    key,
                                    label,
                                    label_i18n,
                                    ..
                                }
                                | UiField::Password {
                                    key,
                                    label,
                                    label_i18n,
                                    ..
                                } => {
                                    let lbl = crate::i18n::plugin(label, label_i18n).to_owned();
                                    let frame = if let Some((input, _)) =
                                        inputs.and_then(|inp| inp.text_inputs.get(key))
                                    {
                                        widgets::input_frame()
                                            .w_full()
                                            .px(px(10.))
                                            .child(Input::new(input).appearance(false))
                                    } else {
                                        widgets::input_frame().w_full()
                                    };
                                    field_els.push(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .child(widgets::caption(lbl))
                                            .child(frame)
                                            .into_any_element(),
                                    );
                                }
                                UiField::Otp {
                                    key,
                                    label,
                                    label_i18n,
                                    ..
                                } => {
                                    let lbl = crate::i18n::plugin(label, label_i18n).to_owned();
                                    let frame = if let Some((input, _)) =
                                        inputs.and_then(|inp| inp.text_inputs.get(key))
                                    {
                                        widgets::mono(widgets::input_frame())
                                            .w_full()
                                            .max_w(px(240.))
                                            .px(px(10.))
                                            .child(Input::new(input).appearance(false))
                                    } else {
                                        widgets::mono(widgets::input_frame())
                                            .w_full()
                                            .max_w(px(240.))
                                    };
                                    field_els.push(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .child(widgets::caption(lbl))
                                            .child(frame)
                                            .into_any_element(),
                                    );
                                }
                                UiField::Bool {
                                    key,
                                    label,
                                    label_i18n,
                                    value,
                                    ..
                                } => {
                                    let current = inputs
                                        .and_then(|inp| inp.values.get(key))
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(*value);
                                    let lbl = crate::i18n::plugin(label, label_i18n).to_owned();
                                    let k_on = key.clone();
                                    let k_off = key.clone();
                                    let cb_on = on_select_rc.clone();
                                    let cb_off = on_select_rc.clone();
                                    field_els.push(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .child(widgets::caption(lbl))
                                            .child(
                                                div()
                                                    .flex()
                                                    .gap(px(8.))
                                                    .child(widgets::chip(
                                                        SharedString::from(format!(
                                                            "flow-bool-on-{b_idx}-{f_idx}"
                                                        )),
                                                        tr!("开启", "開啟", "On"),
                                                        current,
                                                        toward,
                                                        cx.listener(move |this, _, _, cx| {
                                                            if !busy {
                                                                cb_on(
                                                                    this,
                                                                    k_on.clone(),
                                                                    serde_json::Value::Bool(true),
                                                                    cx,
                                                                );
                                                            }
                                                        }),
                                                    ))
                                                    .child(widgets::chip(
                                                        SharedString::from(format!(
                                                            "flow-bool-off-{b_idx}-{f_idx}"
                                                        )),
                                                        tr!("关闭", "關閉", "Off"),
                                                        !current,
                                                        toward,
                                                        cx.listener(move |this, _, _, cx| {
                                                            if !busy {
                                                                cb_off(
                                                                    this,
                                                                    k_off.clone(),
                                                                    serde_json::Value::Bool(false),
                                                                    cx,
                                                                );
                                                            }
                                                        }),
                                                    )),
                                            )
                                            .into_any_element(),
                                    );
                                }
                                UiField::Enum {
                                    key,
                                    label,
                                    label_i18n,
                                    options,
                                    value,
                                    ..
                                } => {
                                    let current = inputs
                                        .and_then(|inp| inp.values.get(key))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(value.as_str());
                                    let lbl = crate::i18n::plugin(label, label_i18n).to_owned();
                                    let chips: Vec<AnyElement> = options
                                        .iter()
                                        .enumerate()
                                        .map(|(o_idx, opt)| {
                                            let opt_label =
                                                crate::i18n::plugin(&opt.label, &opt.label_i18n)
                                                    .to_owned();
                                            let k = key.clone();
                                            let val = opt.value.clone();
                                            let cb = on_select_rc.clone();
                                            widgets::chip(
                                                SharedString::from(format!(
                                                    "flow-enum-{b_idx}-{f_idx}-{o_idx}"
                                                )),
                                                opt_label,
                                                current == opt.value,
                                                toward,
                                                cx.listener(move |this, _, _, cx| {
                                                    if !busy {
                                                        cb(
                                                            this,
                                                            k.clone(),
                                                            serde_json::Value::String(val.clone()),
                                                            cx,
                                                        );
                                                    }
                                                }),
                                            )
                                            .into_any_element()
                                        })
                                        .collect();
                                    field_els.push(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .child(widgets::caption(lbl))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .gap(px(6.))
                                                    .children(chips),
                                            )
                                            .into_any_element(),
                                    );
                                }
                            }
                        }
                        block_els.push(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(14.))
                                .children(field_els)
                                .into_any_element(),
                        );
                    }
                }
            }

            if let Some(err) = inline_error {
                block_els.push(widgets::error_text(err.clone()).into_any_element());
            }
            if let Some(extra) = extra_footer_note {
                block_els.push(
                    div()
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(theme::ink_3())
                        .child(extra)
                        .into_any_element(),
                );
            }

            let body = div()
                .w_full()
                .max_w(px(560.))
                .flex()
                .flex_col()
                .gap(px(16.))
                .children(block_els);

            let cancel_cb = on_cancel_rc.clone();
            let action_buttons: Vec<AnyElement> =
                render_view_actions(&view.actions, busy_action.as_deref(), on_submit_rc, cx);

            let actions = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    Button::new("flow-cancel", tr!("取消", "取消", "Cancel"), Kind::Text).on_click(
                        cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cancel_cb(this, window, cx);
                        }),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .children(action_buttons),
                );
            (body, actions)
        }
        PluginFlowPhase::LoginDone { .. }
        | PluginFlowPhase::BrowseDone(_)
        | PluginFlowPhase::Cancelled { .. } => (div(), div()),
    }
}

fn render_view_actions<V: 'static>(
    actions: &[UiAction],
    busy_action: Option<&str>,
    on_submit: SubmitActionFn<V>,
    cx: &Context<V>,
) -> Vec<AnyElement> {
    let total = actions.len();
    // 按界面惯例（次要在左、主操作在最右），`actions[0]` 作为主按钮排在最右，其余次要按钮排在左侧
    let mut ordered: Vec<(usize, &UiAction)> = actions.iter().enumerate().collect();
    if total > 1 {
        let primary = ordered.remove(0);
        ordered.push(primary);
    }
    ordered
        .into_iter()
        .map(|(orig_idx, act)| {
            let is_primary = orig_idx == 0;
            let is_this_busy = busy_action == Some(act.id.as_str());
            let label = if is_this_busy {
                tr_format!(
                    "{}…",
                    "{}…",
                    "{}…",
                    crate::i18n::plugin(&act.label, &act.label_i18n)
                )
            } else {
                crate::i18n::plugin(&act.label, &act.label_i18n).to_owned()
            };
            let kind = if is_primary {
                Kind::Primary
            } else {
                Kind::Secondary
            };
            let act_id = act.id.clone();
            let submit_cb = on_submit.clone();
            Button::new(
                SharedString::from(format!("flow-act-{}", act.id)),
                label,
                kind,
            )
            .disabled(busy_action.is_some())
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                submit_cb(this, act_id.clone(), window, cx);
            }))
            .into_any_element()
        })
        .collect()
}

/// 判断快照当前是否正在展示未过期的二维码（需要每秒刷新倒计时）。
pub fn needs_qr_countdown_tick(snap: &PluginFlowSnapshot, now: Instant) -> bool {
    match &snap.phase {
        PluginFlowPhase::Showing {
            qr_expires_at: Some(dl),
            qr_expired: false,
            ..
        } => !dl.saturating_duration_since(now).is_zero(),
        _ => false,
    }
}

/// 二维码倒计时刷新的固定周期（1 秒）。
pub const QR_TICK_INTERVAL: Duration = Duration::from_secs(1);
