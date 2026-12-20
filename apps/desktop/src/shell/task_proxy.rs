//! 任务详情中的代理选择：内容区仅在任务显式覆盖了全局代理时显示紧凑单行状态；
//! 更改入口通过底部「更多」或单行「更改」打开下半部盖层面板（与请求头面板同构）。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, InteractiveElement as _, ParentElement as _,
    Styled as _, Subscription, Window, div, px,
};
use hs_m3u8_core::Proxy;
use solen_app::{FailureKind, Status, TaskId};

use super::Shell;
use super::skeleton::{BOTTOM, Layout, SINGLE_TITLE_BOTTOM};
use crate::settings::{ProxyEditor, ProxyEditorEvent};
use crate::tasks::Row;
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size, Toward};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftChoice {
    Inherit,
    Direct,
    System,
    Custom,
}

impl DraftChoice {
    fn from_saved(saved: Option<&Proxy>) -> Self {
        match saved {
            None => Self::Inherit,
            Some(Proxy::Direct) => Self::Direct,
            Some(Proxy::System) => Self::System,
            Some(Proxy::Url(_)) => Self::Custom,
        }
    }
}

pub(super) struct Editor {
    pub id: TaskId,
    choice: DraftChoice,
    fields: Entity<ProxyEditor>,
    _saving: Subscription,
    _observing: Subscription,
}

fn proxy_summary(proxy: &Proxy) -> String {
    match proxy {
        Proxy::Direct => tr!("直连", "直接連線", "Direct").to_owned(),
        Proxy::System => tr!("系统代理", "系統代理", "System proxy").to_owned(),
        Proxy::Url(url) => hs_m3u8_core::bare_url(url),
    }
}

fn should_retry_after_proxy(row: &Row) -> bool {
    matches!(&row.task.status, Status::Failed(f) if matches!(f.kind, FailureKind::Status(403) | FailureKind::Network))
}

impl Shell {
    pub(super) fn retry_direct_proxy(&mut self, id: TaskId, cx: &mut Context<Self>) {
        self.set_task_proxy(id, Some(Proxy::Direct), true, cx);
    }

    fn set_task_proxy(
        &mut self,
        id: TaskId,
        proxy: Option<Proxy>,
        retry: bool,
        cx: &mut Context<Self>,
    ) {
        if !self
            .tasks
            .read(cx)
            .row(id)
            .is_some_and(|row| row.idle() && row.task.can_set_proxy())
        {
            return;
        }
        match self.tasks.read(cx).service().set_task_proxy(id, proxy) {
            Ok(_) => {
                self.task_proxy = None;
                self.sync_clipboard_baseline_if_enabled(cx);
                if retry {
                    self.resume(id, cx);
                }
            }
            Err(error) => self.tell(crate::i18n::error(&error), cx),
        }
        cx.notify();
    }

    pub(super) fn open_task_proxy_panel(
        &mut self,
        id: TaskId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.more = None;
        self.editing_headers = None;
        if self.task_proxy.as_ref().is_some_and(|e| e.id == id) {
            self.task_proxy = None;
            self.sync_clipboard_baseline_if_enabled(cx);
            cx.notify();
            return;
        }
        let Some(row) = self.tasks.read(cx).row(id) else {
            return;
        };
        if !row.idle() || !row.task.can_set_proxy() {
            return;
        }
        let multiplex = self
            .tasks
            .read(cx)
            .service()
            .task_uses_multiplex_plugin(&row.task);
        let choice = if multiplex {
            DraftChoice::Inherit
        } else {
            DraftChoice::from_saved(row.task.proxy.0.as_ref())
        };
        let saved = match &row.task.proxy.0 {
            Some(Proxy::Url(url)) => Some(url.clone()),
            _ => None,
        };
        let fields = cx.new(|cx| {
            ProxyEditor::new(self.tasks.clone(), false, saved.as_ref(), window, cx)
                .without_save_button()
        });
        let saving = cx.subscribe(
            &fields,
            move |this, editor, event: &ProxyEditorEvent, cx| {
                if let ProxyEditorEvent::Identified(url) = event
                    && this.selected(cx) == Some(id)
                    && this
                        .task_proxy
                        .as_ref()
                        .is_some_and(|active| active.fields == editor)
                {
                    let retry = this
                        .tasks
                        .read(cx)
                        .row(id)
                        .is_some_and(should_retry_after_proxy);
                    this.set_task_proxy(id, Some(Proxy::Url(url.clone())), retry, cx);
                }
            },
        );
        let observing = cx.observe(&fields, |_, _, cx| cx.notify());
        self.task_proxy = Some(Editor {
            id,
            choice,
            fields,
            _saving: saving,
            _observing: observing,
        });
        cx.notify();
    }

    fn save_task_proxy_panel(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.task_proxy.as_ref().filter(|e| e.id == id) else {
            return;
        };
        let choice = editor.choice;
        let fields = editor.fields.clone();
        let (multiplex, retry) = {
            let tasks = self.tasks.read(cx);
            let Some(row) = tasks.row(id) else {
                return;
            };
            (
                tasks.service().task_uses_multiplex_plugin(&row.task),
                should_retry_after_proxy(row),
            )
        };
        if multiplex {
            self.set_task_proxy(id, None, retry, cx);
            return;
        }
        match choice {
            DraftChoice::Inherit => self.set_task_proxy(id, None, retry, cx),
            DraftChoice::Direct => self.set_task_proxy(id, Some(Proxy::Direct), retry, cx),
            DraftChoice::System => self.set_task_proxy(id, Some(Proxy::System), retry, cx),
            DraftChoice::Custom => {
                if !fields.read(cx).is_identifying() {
                    fields.update(cx, |editor, cx| editor.save(window, cx));
                }
            }
        }
    }

    /// 仅当任务显式覆盖了全局代理时，在舞台内容区展示紧凑单行状态。
    pub(super) fn task_proxy_badge(&self, row: &Row, cx: &Context<Self>) -> Div {
        let id = row.task.id;
        let label = row
            .task
            .proxy
            .0
            .as_ref()
            .map(proxy_summary)
            .unwrap_or_default();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(widgets::caption(tr_format!(
                "任务代理 · {label}",
                "任務代理 · {label}",
                "Task proxy · {label}"
            )))
            .child(
                Button::new(
                    "change-task-proxy",
                    tr!("更改", "更改", "Change"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_task_proxy_panel(id, window, cx)
                })),
            )
    }

    /// 与请求头面板同构的下半部盖层面板。
    pub(super) fn task_proxy_panel(
        &self,
        row: &Row,
        layout: Layout,
        below_top: f32,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::Stateful<Div>> {
        let id = row.task.id;
        let editor = self.task_proxy.as_ref().filter(|e| e.id == id)?;
        let global = &self.tasks.read(cx).settings().proxy;
        let effective_preview = match editor.choice {
            DraftChoice::Inherit => global,
            DraftChoice::Direct => &Proxy::Direct,
            DraftChoice::System => &Proxy::System,
            DraftChoice::Custom => row.task.proxy.0.as_ref().unwrap_or(global),
        };
        let multiplex = self
            .tasks
            .read(cx)
            .service()
            .task_uses_multiplex_plugin(&row.task);
        let identifying = editor.choice == DraftChoice::Custom
            && !multiplex
            && editor.fields.read(cx).is_identifying();
        let save_text = if identifying {
            tr!("正在检测…", "正在檢測…", "Checking…")
        } else if should_retry_after_proxy(row) {
            tr!("保存并重试", "儲存並重試", "Save & retry")
        } else {
            tr!("保存", "儲存", "Save")
        };
        let chip = |key: &'static str, text: &'static str, choice: DraftChoice| {
            widgets::chip(
                key,
                text,
                editor.choice == choice,
                Toward::Left,
                cx.listener(move |this, _, _, cx| {
                    if let Some(active) = this.task_proxy.as_mut().filter(|e| e.id == id)
                        && active.choice != choice
                    {
                        active.choice = choice;
                        if choice != DraftChoice::Custom {
                            active.fields.update(cx, |fields, cx| fields.cancel(cx));
                        }
                        cx.notify();
                    }
                }),
            )
            .tab_index(0)
            .focus_visible(|style| style.border_color(theme::accent()))
        };
        Some(
            div()
                .id("proxy-panel")
                .key_context("TaskProxy")
                .tab_group()
                .occlude()
                .absolute()
                .left(px(layout.left))
                .right(px(layout.margin()))
                .top(px(if layout.single {
                    SINGLE_TITLE_BOTTOM
                } else {
                    below_top
                }))
                .bottom(px(BOTTOM))
                .p(px(20.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .rounded(px(CONTAINER_RADIUS))
                .bg(theme::bg())
                .border_1()
                .border_color(theme::outline())
                .child(widgets::caption(tr!("任务代理", "任務代理", "Task proxy")))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(8.))
                                .child(chip(
                                    "task-inherit",
                                    tr!("跟随全局", "跟隨全域", "App default"),
                                    DraftChoice::Inherit,
                                ))
                                .when(!multiplex, |row_div| {
                                    row_div
                                        .child(chip(
                                            "task-direct",
                                            tr!("直连", "直接連線", "Direct"),
                                            DraftChoice::Direct,
                                        ))
                                        .child(chip(
                                            "task-system",
                                            tr!("系统代理", "系統代理", "System proxy"),
                                            DraftChoice::System,
                                        ))
                                        .child(chip(
                                            "task-custom",
                                            tr!("指定代理", "指定代理", "Custom"),
                                            DraftChoice::Custom,
                                        ))
                                }),
                        )
                        .when(editor.choice == DraftChoice::Custom && !multiplex, |col| {
                            col.child(editor.fields.clone())
                        })
                        .when(multiplex, |col| {
                            col.child(widgets::caption(tr!(
                                "该插件共享连接，仅支持跟随全局代理",
                                "該外掛共享連線，僅支援跟隨全域代理",
                                "This plugin shares a connection and only supports the app default proxy."
                            )))
                        })
                        .when(
                            !multiplex
                                && (editor.choice == DraftChoice::Direct
                                    || !matches!(effective_preview, Proxy::Direct)),
                            |col| {
                                col.child(widgets::caption(tr!(
                                    "直连会向网站显示本机的公网 IP，仅对此任务生效",
                                    "直接連線會向網站顯示本機的公用 IP，僅對此任務生效",
                                    "Direct access reveals your public IP to the site for this task only."
                                )))
                            },
                        ),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(10.))
                        .child(
                            Button::new(
                                "proxy-cancel",
                                tr!("取消", "取消", "Cancel"),
                                Kind::Text,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.task_proxy = None;
                                this.sync_clipboard_baseline_if_enabled(cx);
                                cx.notify();
                            })),
                        )
                        .child(
                            Button::new("proxy-save", save_text, Kind::Primary)
                                .disabled(identifying)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.save_task_proxy_panel(id, window, cx)
                                })),
                        ),
                ),
        )
    }
}
