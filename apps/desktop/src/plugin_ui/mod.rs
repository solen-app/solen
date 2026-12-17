//! 协议第 2 版声明式插件交互界面的共享原生渲染器。
//!
//! 插件详情内（`L2` 登录、`L3` 浏览）与任务舞台内（`L4` `account_required` 就地登录）共用同一套视图状态管理、
//! 本地二维码编码、倒计时刷新与敏感输入即用即擦逻辑。

mod choices;
pub mod qr;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, FontWeight, IntoElement,
    ParentElement as _, SharedString, Styled as _, Subscription, Window, div, px,
};
use solen_app::plugin::{NoteTone, Translations, UiAction, UiBlock, UiField, UiListItem, UiView};
use solen_app::{PluginFlowPhase, PluginFlowSnapshot, PluginSource};

use self::qr::QrMatrix;
use crate::plugins::text as plugin_text;
use crate::theme;
use crate::widgets::{self, Button, Kind, Size, Toward};

/// 交互会话的业务种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    Login,
    Browse,
}

/// 同一动作编号在不同页面可能有不同含义，点击和回车只作用于绑定控件时的页面。
pub struct FlowAction {
    pub flow_id: String,
    pub rev: u32,
    pub id: String,
}

impl FlowAction {
    pub fn new(flow_id: &str, rev: u32, id: &str) -> Self {
        Self {
            flow_id: flow_id.to_owned(),
            rev,
            id: id.to_owned(),
        }
    }

    pub fn matches(&self, flow_id: &str, rev: u32) -> bool {
        self.flow_id == flow_id && self.rev == rev
    }
}

type Avatar = Result<std::sync::Arc<gpui_kit::RenderImage>, solen_app::plugin::ui::AvatarError>;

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
    avatars: HashMap<String, Avatar>,
    visible_avatars: VecDeque<String>,
    media: Option<choices::MediaList>,
}

/// 输入框参与即时筛选时，回车优先筛选。普通表单仍只允许提交首个操作。
fn enter_action<'a>(view: &'a UiView, key: &str) -> Option<&'a str> {
    let uses_input = |action: &UiAction| action.send.iter().any(|input| input == key);
    view.actions
        .iter()
        .find(|action| uses_input(action) && view.is_change_action(&action.id))
        .or_else(|| view.actions.first().filter(|action| uses_input(action)))
        .map(|action| action.id.as_str())
}

/// 即时筛选值仅用于本次请求。在新视图到达前，选中项和列表始终来自同一版视图。
fn take_choice(
    view: &UiView,
    values: &mut BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<serde_json::Value> {
    let current = values.get_mut(key)?;
    for block in &view.blocks {
        let UiBlock::Form { fields } = block else {
            continue;
        };
        for field in fields {
            if let UiField::Enum {
                key: name,
                value,
                on_change: Some(_),
                ..
            } = field
                && name == key
            {
                return Some(std::mem::replace(current, value.clone().into()));
            }
        }
    }
    Some(current.clone())
}

impl FlowViewInputs {
    /// 按当前快照同步本地控件状态；若 `(flow_id, rev)` 已变化则擦除旧敏感输入并按新 `UiView` 重建。
    pub fn sync<V: 'static>(
        slot: &mut Option<Self>,
        snapshot: Option<&PluginFlowSnapshot>,
        window: &mut Window,
        cx: &mut Context<V>,
        on_enter: impl Fn(&mut V, &FlowAction, &mut Window, &mut Context<V>) + Clone + 'static,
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
        if let Some(existing) = slot.as_mut()
            && existing.flow_id == snap.flow_id
            && existing.rev == view.rev
        {
            existing.sync_lists(view, None);
            return;
        }
        let mut previous = slot.take();
        let mut text_inputs = HashMap::new();
        let mut input_subs = Vec::new();
        let mut values = BTreeMap::new();
        let mut qr_cache = None;
        for block in &view.blocks {
            match block {
                UiBlock::Navigation { .. } => {}
                UiBlock::MultiList { key, value, .. } => {
                    values.insert(key.clone(), serde_json::json!(value));
                }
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
                                text_inputs.insert(key.clone(), (input, false));
                            }
                            UiField::Otp { key, length, .. } => {
                                let ph = "•".repeat(usize::from((*length).clamp(4, 10)));
                                let input =
                                    cx.new(|cx| InputState::new(window, cx).placeholder(ph));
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
                                text_inputs.insert(key.clone(), (input, true));
                            }
                        }
                    }
                }
                UiBlock::Note { .. } => {}
            }
        }

        for (key, (input, _)) in &text_inputs {
            let Some(action) = enter_action(view, key) else {
                continue;
            };
            let action = FlowAction::new(&snap.flow_id, view.rev, action);
            let on_enter = on_enter.clone();
            input_subs.push(cx.subscribe_in(
                input,
                window,
                move |this: &mut V, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        on_enter(this, &action, window, cx);
                    }
                },
            ));
        }

        let mut next = Self {
            flow_id: snap.flow_id.clone(),
            rev: view.rev,
            text_inputs,
            input_subs,
            values,
            qr_cache,
            avatars: HashMap::new(),
            visible_avatars: VecDeque::new(),
            media: None,
        };
        next.sync_lists(
            view,
            previous
                .as_mut()
                .filter(|prev| prev.flow_id == snap.flow_id),
        );
        if let Some(mut prev) = previous {
            prev.wipe_all(window, cx);
        }
        *slot = Some(next);
    }

    /// 同一版视图可追加条目和更新头像，初始勾选只在建立视图时读取一次。
    fn sync_lists(&mut self, view: &UiView, mut previous: Option<&mut Self>) {
        for block in &view.blocks {
            let pinned = match block {
                UiBlock::Navigation {
                    items,
                    value: Some(id),
                    ..
                } => {
                    let selected = items
                        .iter()
                        .find(|item| item.id == *id)
                        .expect("导航选中项已校验");
                    std::slice::from_ref(selected)
                }
                UiBlock::List { items, .. }
                | UiBlock::MultiList {
                    items, more: None, ..
                } => items.as_slice(),
                UiBlock::MultiList {
                    items,
                    more: Some(more),
                    ..
                } => {
                    if let Some(list) = &mut self.media {
                        list.append(items.len(), *more);
                    } else {
                        self.media = Some(choices::MediaList::new(items.len(), *more));
                    }
                    continue;
                }
                _ => continue,
            };
            for item in pinned {
                let Some(data) = &item.avatar_jpeg else {
                    continue;
                };
                // 标题也会显示选中项，不能随列表滚动淘汰。
                self.visible_avatars.retain(|avatar| avatar != data);
                if !self.avatars.contains_key(data) {
                    let image = previous
                        .as_mut()
                        .and_then(|prev| prev.avatars.remove(data))
                        .unwrap_or_else(|| Self::decode_avatar(item));
                    self.avatars.insert(data.clone(), image);
                }
            }
        }
    }

    fn decode_avatar(item: &UiListItem) -> Avatar {
        let mut pixels = item.avatar_rgba()?.expect("存在头像数据");
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Ok(std::sync::Arc::new(gpui_kit::RenderImage::new([
            image::Frame::new(pixels),
        ])))
    }

    /// 固定容量只约束虚拟列表，选中导航项和普通列表的头像随视图释放。
    pub(crate) fn prepare_visible_avatar(&mut self, item: &UiListItem, window: &mut Window) {
        let Some(data) = &item.avatar_jpeg else {
            return;
        };
        if self.avatars.contains_key(data) {
            return;
        }
        // 每张最大 256 × 256 RGBA，共用的 128 张缓存最多占用 32 MiB 像素数据。
        if self.visible_avatars.len() == 128 {
            let first = self.visible_avatars.pop_front().expect("头像缓存已满");
            if let Ok(image) = self.avatars.remove(&first).expect("队列与缓存同步增删") {
                window.drop_image(image).expect("释放已离开视口的头像");
            }
        }
        self.avatars.insert(data.clone(), Self::decode_avatar(item));
        self.visible_avatars.push_back(data.clone());
    }

    /// 修改非文本型的选择值（`bool` / `enum` / `list`）。
    pub fn set_value(&mut self, key: String, value: serde_json::Value) {
        if let Some(serde_json::Value::Array(ids)) = self.values.get_mut(&key)
            && value.is_string()
        {
            if let Some(index) = ids.iter().position(|id| id == &value) {
                ids.remove(index);
            } else if ids.len() < solen_app::plugin::ui::MAX_MULTI_SELECTION {
                ids.push(value);
            }
        } else {
            self.values.insert(key, value);
        }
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
        for block in &view.blocks {
            if let UiBlock::Navigation { key, action, .. } = block
                && action == action_id
            {
                if let Some(id) = self.values.remove(key) {
                    out.insert(key.clone(), id);
                }
                return out;
            }
        }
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
            } else if let Some(val) = take_choice(view, &mut self.values, key) {
                out.insert(key.clone(), val);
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
        for (_, avatar) in self.avatars.drain() {
            let Ok(image) = avatar else { continue };
            window
                .drop_image(image)
                .expect("从当前窗口的图集中移除已释放的头像");
        }
        self.visible_avatars.clear();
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
            if let Some(action) = busy_action {
                return Some(
                    if !view.is_change_action(action)
                        && view.actions.iter().any(|a| &a.id == action)
                    {
                        tr!("正在提交…", "正在提交…", "Submitting…")
                    } else {
                        tr!("正在加载…", "正在載入…", "Loading…")
                    }
                    .to_owned(),
                );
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
            // rev 是视图版本，刷新和翻页也会增加，不能据此推断操作步骤。
            match kind {
                FlowKind::Browse => snap.account_label.clone(),
                FlowKind::Login => None,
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
pub type SubmitActionFn<V> = std::rc::Rc<dyn Fn(&mut V, &FlowAction, &mut Window, &mut Context<V>)>;
pub type FlowControlFn<V> = std::rc::Rc<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

/// 列表只在绘制可见行时借用当前视图。追加请求由会话、版本、列表键及已完成批次数定位。
pub struct MediaCallbacks<V: 'static> {
    pub current: fn(&mut V) -> Option<(&PluginFlowSnapshot, &mut FlowViewInputs)>,
    pub more: fn(&mut V, &str, u32, &str, usize, &mut Context<V>),
}

/// 渲染插件交互流的回调集合，支持在 `PluginsView` 与 `Shell` 两种实体上下文中零拷贝复用。
pub struct FlowCallbacks<V: 'static> {
    pub toward: Toward,
    pub media: Option<MediaCallbacks<V>>,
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
        media,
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
            // 详情页的返回按钮固定在顶栏。任务内登录面板由底栏提供关闭操作。
            let actions = div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(10.))
                .when(show_view_title, |row| {
                    row.justify_between().child(
                        Button::new(
                            "flow-close-failed",
                            tr!("关闭", "關閉", "Close"),
                            Kind::Text,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, window, cx| {
                                cancel_cb(this, window, cx);
                            },
                        )),
                    )
                })
                .child(primary_btn);
            (body, actions)
        }
        PluginFlowPhase::Showing {
            view,
            busy_action,
            qr_expires_at,
            qr_expired,
            inline_error,
            ..
        } => {
            let browsing = matches!(view.blocks.first(), Some(UiBlock::Navigation { .. }));
            let continuous = matches!(
                view.blocks.last(),
                Some(UiBlock::MultiList { more: Some(_), .. })
            );
            let compact_form = browsing || continuous;
            let mut media_list = None;
            // 列表和枚举事件可能来自上一版视图，须在变更本地选择前核对。
            let on_select_rc: SelectValueFn<V> = if let Some(callbacks) = &media {
                let current = callbacks.current;
                let flow_id = snap.flow_id.clone();
                let rev = view.rev;
                std::rc::Rc::new(move |this, key, value, cx| {
                    if let Some((snap, _)) = current(this)
                        && snap.flow_id == flow_id
                        && matches!(&snap.phase, PluginFlowPhase::Showing {
                            view, busy_action: None, ..
                        } if view.rev == rev)
                    {
                        on_select_rc(this, key, value, cx);
                    }
                })
            } else {
                on_select_rc
            };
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
                    // 导航由浏览页在内容区之外绘制。
                    UiBlock::Navigation { .. } => {}
                    UiBlock::List { .. } | UiBlock::MultiList { .. } => {
                        let choices = choices::Choices {
                            inputs,
                            busy,
                            toward,
                            select: &on_select_rc,
                        };
                        if matches!(block, UiBlock::MultiList { more: Some(_), .. }) {
                            media_list = Some(choices.render_media(
                                block,
                                media.as_ref().expect("浏览页面支持连续列表"),
                                cx,
                            ));
                        } else {
                            block_els.push(choices.render(block, cx).into_any_element());
                        }
                    }
                    UiBlock::Form { fields } => {
                        let mut field_els: Vec<AnyElement> = Vec::with_capacity(fields.len());
                        let field_row = |label: String| {
                            let row = div().flex().gap(px(6.));
                            if compact_form {
                                row.items_center().child(
                                    widgets::caption(label)
                                        .w(px(if continuous { 66. } else { 90. }))
                                        .flex_none(),
                                )
                            } else {
                                row.flex_col().child(widgets::caption(label))
                            }
                        };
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
                                        field_row(lbl)
                                            .child(
                                                frame.when(compact_form, |d| d.flex_1().min_w_0()),
                                            )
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
                                    on_change,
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
                                            let selected = current == opt.value;
                                            let submit = on_submit_rc.clone();
                                            let change = on_change.as_ref().map(|action| {
                                                FlowAction::new(&snap.flow_id, view.rev, action)
                                            });
                                            widgets::chip(
                                                SharedString::from(format!(
                                                    "flow-enum-{b_idx}-{f_idx}-{o_idx}"
                                                )),
                                                opt_label,
                                                selected,
                                                toward,
                                                cx.listener(move |this, _, window, cx| {
                                                    if busy || selected {
                                                        return;
                                                    }
                                                    cb(
                                                        this,
                                                        k.clone(),
                                                        serde_json::Value::String(val.clone()),
                                                        cx,
                                                    );
                                                    if let Some(action) = &change {
                                                        submit(this, action, window, cx);
                                                    }
                                                }),
                                            )
                                            .when(continuous, |chip| {
                                                chip.px(px(8.)).max_w_full().truncate()
                                            })
                                            .into_any_element()
                                        })
                                        .collect();
                                    field_els.push(
                                        field_row(lbl)
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .when(compact_form, |d| d.flex_1().min_w_0())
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
                                .gap(px(if compact_form { 8. } else { 14. }))
                                .children(field_els)
                                .into_any_element(),
                        );
                    }
                }
            }

            if !browsing && let Some(err) = inline_error {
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

            let has_list = view.blocks.iter().any(|block| {
                matches!(
                    block,
                    UiBlock::List { .. } | UiBlock::MultiList { .. } | UiBlock::Navigation { .. }
                )
            });
            let mut body = div()
                .w_full()
                .when(!has_list, |body| body.max_w(px(560.)))
                .flex()
                .flex_col()
                .gap(px(if compact_form { 10. } else { 16. }));
            if let Some(list) = media_list {
                body = body.flex_1().min_h_0().min_w_0();
                if !block_els.is_empty() {
                    // 滚动容器默认占满父级，筛选栏按内容高度排列，换行时最多占一半。
                    let controls = div()
                        .flex_none()
                        .h_auto()
                        .min_h_0()
                        .max_h(gpui_kit::relative(0.5))
                        .child(div().flex().flex_col().gap(px(10.)).children(block_els))
                        .overflow_y_scrollbar()
                        .id(SharedString::from(format!(
                            "flow-filters-{}-{}",
                            snap.flow_id, view.rev
                        )));
                    body = body.child(controls);
                }
                body = body.child(list);
            } else {
                body = body.children(block_els);
            }

            let cancel_cb = on_cancel_rc.clone();
            let action_buttons: Vec<AnyElement> = render_view_actions(
                &snap.flow_id,
                view,
                inputs,
                busy_action.as_deref(),
                on_submit_rc,
                cx,
            );

            let actions = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .when(!browsing, |row| {
                    row.child(
                        Button::new("flow-cancel", tr!("取消", "取消", "Cancel"), Kind::Text)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cancel_cb(this, window, cx);
                            })),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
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
    flow_id: &str,
    view: &UiView,
    inputs: Option<&FlowViewInputs>,
    busy_action: Option<&str>,
    on_submit: SubmitActionFn<V>,
    cx: &Context<V>,
) -> Vec<AnyElement> {
    // 仅在存在唯一的多选提交操作时强调该按钮。按钮顺序不影响回车绑定。
    let mut ordered: Vec<_> = view
        .actions
        .iter()
        .filter(|action| !view.is_change_action(&action.id))
        .map(|action| {
            let mut count = None;
            let mut empty = false;
            for block in &view.blocks {
                if let UiBlock::MultiList { key, .. } = block
                    && action.send.contains(key)
                {
                    let n = inputs
                        .and_then(|i| i.values.get(key)?.as_array())
                        .map_or(0, Vec::len);
                    *count.get_or_insert(0) += n;
                    empty |= n == 0;
                }
            }
            (action, count, empty)
        })
        .collect();
    let mut multi = ordered
        .iter()
        .enumerate()
        .filter(|(_, (_, count, _))| count.is_some());
    let primary = multi
        .next()
        .map(|(index, _)| index)
        .filter(|_| multi.next().is_none())
        .unwrap_or(0);
    if !ordered.is_empty() {
        let action = ordered.remove(primary);
        ordered.push(action);
    }
    let visible = ordered.len();
    ordered
        .into_iter()
        .enumerate()
        .map(|(idx, (act, count, empty))| {
            let is_primary = idx + 1 == visible;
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
            let action = FlowAction::new(flow_id, view.rev, &act.id);
            let submit_cb = on_submit.clone();
            Button::new(
                SharedString::from(format!("flow-act-{flow_id}-{}-{}", view.rev, act.id)),
                label,
                kind,
            )
            .max_w_full()
            .when_some(count, |button, n| button.detail(format!("({n})")))
            .disabled(busy_action.is_some() || empty)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                submit_cb(this, &action, window, cx);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use solen_app::plugin::{Op, UI_PROTOCOL_V2};

    #[test]
    fn enter_only_submits_the_primary_action_for_its_own_fields() {
        let mut view: UiView = serde_json::from_value(json!({
            "rev":1, "title":"搜索", "blocks":[
                {"type":"form","fields":[
                    {"type":"text","key":"keyword","label":"关键词","value":""},
                    {"type":"bool","key":"selection","label":"仅选中项","value":true}
                ]}
            ],
            "actions":[
                {"id":"import","label":"导入","send":["selection"]},
                {"id":"search","label":"搜索","send":["keyword"]}
            ]
        }))
        .unwrap();
        view.validate(Op::Browse, 0).unwrap();
        assert_eq!(enter_action(&view, "keyword"), None);
        view.actions.swap(0, 1);
        assert_eq!(enter_action(&view, "keyword"), Some("search"));
        view.actions[0].send.clear();
        assert_eq!(enter_action(&view, "keyword"), None);
    }

    #[test]
    fn failed_filter_keeps_displayed_kind_and_enter_retries_filter_before_import() {
        let mut view: UiView = serde_json::from_value(json!({
            "rev":1, "title":"媒体",
            "blocks":[
                {"type":"form","fields":[
                    {"type":"text","key":"q","label":"关键词","value":"","required":true},
                    {"type":"enum","key":"kind","label":"类型","value":"all","on_change":"filter",
                     "options":[{"value":"all","label":"全部"},{"value":"video","label":"视频"}]}
                ]},
                {"type":"multi_list","key":"files","label":"文件",
                 "items":[{"id":"a","title":"文件 A"}],"value":["a"]}
            ],
            "actions":[
                {"id":"import","label":"导入","send":["files"]},
                {"id":"filter","label":"筛选","send":["q","kind"]}
            ]
        }))
        .unwrap();
        view.validate_for_ui(Op::Browse, 0, UI_PROTOCOL_V2).unwrap();
        let mut values = BTreeMap::from([
            ("kind".into(), json!("video")),
            ("files".into(), json!(["a"])),
        ]);
        let mut request = BTreeMap::from([
            (
                "kind".into(),
                take_choice(&view, &mut values, "kind").unwrap(),
            ),
            ("q".into(), json!("")),
        ]);
        assert_eq!(request["kind"], "video");
        assert_eq!(
            view.prepare_submission("filter", &request)
                .unwrap_err()
                .field_key
                .as_deref(),
            Some("q")
        );
        assert_eq!(values["kind"], "all");
        assert_eq!(values["files"], json!(["a"]));
        assert_eq!(enter_action(&view, "q"), Some("filter"));
        view.actions[0].send.push("q".into());
        let action = enter_action(&view, "q").unwrap();
        assert_eq!(action, "filter");
        request.insert("q".into(), json!("山谷"));
        request.insert(
            "kind".into(),
            take_choice(&view, &mut values, "kind").unwrap(),
        );
        let retry = view.prepare_submission(action, &request).unwrap();
        assert_eq!(retry["kind"], "all");
    }
}
