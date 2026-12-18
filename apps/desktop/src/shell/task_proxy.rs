//! 任务详情中的代理选择。自定义地址核对完成前不修改任务。

use gpui_kit::{
    AppContext as _, Context, Div, Entity, InteractiveElement as _, ParentElement as _,
    Styled as _, Subscription, Window, div, px,
};
use hs_m3u8_core::Proxy;
use solen_app::{FailureKind, Status, TaskId};

use super::Shell;
use crate::settings::{ProxyEditor, ProxyEditorEvent};
use crate::tasks::Row;
use crate::widgets::{self, Toward};

pub(super) struct Editor {
    pub id: TaskId,
    fields: Entity<ProxyEditor>,
    _saving: Subscription,
}

impl Shell {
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

    fn edit_task_proxy(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_proxy.take().is_none() {
            let Some(row) = self.tasks.read(cx).row(id) else {
                return;
            };
            let saved = match &row.task.proxy.0 {
                Some(Proxy::Url(url)) => Some(url.clone()),
                _ => None,
            };
            let fields = cx
                .new(|cx| ProxyEditor::new(self.tasks.clone(), false, saved.as_ref(), window, cx));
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
                        this.set_task_proxy(id, Some(Proxy::Url(url.clone())), false, cx);
                    }
                },
            );
            self.task_proxy = Some(Editor {
                id,
                fields,
                _saving: saving,
            });
        }
        cx.notify();
    }

    pub(super) fn task_proxy_section(&self, row: &Row, cx: &Context<Self>) -> Div {
        let id = row.task.id;
        let saved = &row.task.proxy.0;
        let current = saved
            .as_ref()
            .unwrap_or(&self.tasks.read(cx).settings().proxy);
        let label = match current {
            Proxy::Direct => tr!("直连", "直接連線", "Direct").to_owned(),
            Proxy::System => tr!("系统代理", "系統代理", "System proxy").to_owned(),
            Proxy::Url(url) => hs_m3u8_core::bare_url(url),
        };
        let retry = !matches!(current, Proxy::Direct)
            && matches!(&row.task.status, Status::Failed(f) if f.kind == FailureKind::Status(403));
        let chip = |key: &'static str, text: &'static str, value: Option<Proxy>| {
            let start = retry && value == Some(Proxy::Direct);
            widgets::chip(
                key,
                text,
                *saved == value,
                Toward::Left,
                cx.listener(move |this, _, _, cx| {
                    this.set_task_proxy(id, value.clone(), start, cx)
                }),
            )
            .tab_index(0)
            .focus_visible(|style| style.border_color(crate::theme::accent()))
        };
        let custom = widgets::chip(
            "task-custom",
            tr!("指定代理", "指定代理", "Custom"),
            matches!(saved, Some(Proxy::Url(_))),
            Toward::Left,
            cx.listener(move |this, _, window, cx| this.edit_task_proxy(id, window, cx)),
        )
        .tab_index(0)
        .focus_visible(|style| style.border_color(crate::theme::accent()));
        let direct = if retry {
            tr!("直连重试", "直接連線重試", "Retry directly")
        } else {
            tr!("直连", "直接連線", "Direct")
        };
        div()
            .key_context("TaskProxy")
            .tab_group()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(widgets::caption(tr_format!(
                "任务代理 · {label}",
                "任務代理 · {label}",
                "Task proxy · {label}"
            )))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(chip(
                        "task-inherit",
                        tr!("跟随全局", "跟隨全域", "App default"),
                        None,
                    ))
                    .child(chip("task-direct", direct, Some(Proxy::Direct)))
                    .child(chip(
                        "task-system",
                        tr!("系统代理", "系統代理", "System proxy"),
                        Some(Proxy::System),
                    ))
                    .child(custom),
            )
            .children(
                self.task_proxy
                    .as_ref()
                    .filter(|edit| edit.id == id)
                    .map(|edit| edit.fields.clone()),
            )
            .children((!matches!(current, Proxy::Direct)).then(|| {
                widgets::caption(tr!(
                    "直连会向网站显示本机的公网 IP，仅对此任务生效",
                    "直接連線會向網站顯示本機的公用 IP，僅對此任務生效",
                    "Direct access reveals your public IP to the site for this task only."
                ))
            }))
    }
}
