//! 「插件仓库」管理面板（设计文档 7.7）：列出默认官方仓库与已添加的第三方仓库，支持添加新仓库（含明确的风险确认，
//! 写明插件由该仓库维护者审阅并发布）及二次确认移除第三方仓库。

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, FontWeight, ParentElement as _, SharedString,
    Styled as _, Subscription, Task, Window, div, px,
};
use solen_app::parse_github_repository;

use super::{IndexState, Modal, PluginsView};
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};

pub(super) struct ReposModal {
    pub input: Entity<InputState>,
    /// 已通过格式校验、等待用户二次确认的待添加仓库名（`<所有者>/<仓库>`）
    pub pending_confirm: Option<String>,
    /// 等待二次点击确认移除的第三方仓库名
    pub confirm_remove: Option<String>,
    pub adding: bool,
    pub error: Option<String>,
    _sub: Subscription,
    _task: Task<()>,
}

impl ReposModal {
    pub fn new(window: &mut Window, cx: &mut Context<PluginsView>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("例如 owner/repo 或 https://github.com/owner/repo")
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut PluginsView, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if let Some(Modal::Repos(modal)) = &mut this.modal {
                        modal.pending_confirm = None;
                        modal.error = None;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => {
                    this.advance_add_repo(window, cx);
                }
                _ => {}
            },
        );
        ReposModal {
            input,
            pending_confirm: None,
            confirm_remove: None,
            adding: false,
            error: None,
            _sub: sub,
            _task: Task::ready(()),
        }
    }
}

impl PluginsView {
    /// 打开「插件仓库」管理面板。
    pub(super) fn open_repos_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Repos(Box::new(ReposModal::new(window, cx))));
        self.modal_focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn render_repos_panel(
        &self,
        repos_modal: &ReposModal,
        panel_w: f32,
        cx: &Context<Self>,
    ) -> Div {
        let repo_rows = div()
            .flex_1()
            .min_h_0()
            .max_h(px(220.))
            .pr(px(4.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(self.repos.iter().map(|repo| {
                let status = self.repo_status_text(&repo.repository);
                let repo_name = repo.repository.clone();
                let confirming = repos_modal
                    .confirm_remove
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&repo.repository));

                div()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(CONTROL_RADIUS))
                    .bg(theme::wash())
                    .border_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        widgets::mono(div())
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(13.))
                                            .text_color(theme::ink())
                                            .child(repo.repository.clone()),
                                    )
                                    .when(repo.builtin, |row| {
                                        row.child(
                                            div()
                                                .flex_none()
                                                .text_size(px(11.))
                                                .text_color(theme::ink_3())
                                                .child("官方默认"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(if status.1 {
                                        theme::warn()
                                    } else {
                                        theme::ink_3()
                                    })
                                    .child(status.0),
                            ),
                    )
                    .when(!repo.builtin, |row| {
                        row.child(
                            Button::new(
                                SharedString::from(format!("remove-repo-{repo_name}")),
                                if confirming { "确认移除" } else { "移除" },
                                if confirming { Kind::Warn } else { Kind::Text },
                            )
                            .size(Size::Small)
                            .disabled(repos_modal.adding)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.click_remove_repo(&repo_name, cx);
                                },
                            )),
                        )
                    })
            }))
            .overflow_y_scrollbar()
            .id("repos-modal-list");

        let add_section = div()
            .pt(px(14.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(widgets::caption("添加第三方插件仓库（GitHub）"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        widgets::input_frame()
                            .flex_1()
                            .px(px(8.))
                            .child(Input::new(&repos_modal.input).appearance(false)),
                    )
                    .when(repos_modal.pending_confirm.is_none(), |row| {
                        row.child(
                            Button::new("repo-add-prepare", "添加", Kind::Secondary)
                                .size(Size::Small)
                                .disabled(repos_modal.adding)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.advance_add_repo(window, cx);
                                })),
                        )
                    }),
            )
            .when_some(repos_modal.pending_confirm.clone(), |col, pending| {
                col.child(
                    div()
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(CONTROL_RADIUS))
                        .bg(theme::alpha(theme::warn(), 0.08))
                        .border_1()
                        .border_color(theme::alpha(theme::warn(), 0.35))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(widgets::note(
                            format!(
                                "第三方仓库中的插件由 {pending} 的维护者审阅与发布，Solen 仅按索引拉取并校验清单，不对其中插件的安全性负责。添加后将立即验证其 index.json 索引。"
                            ),
                            true,
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(8.))
                                .child(
                                    Button::new("repo-confirm-back", "取消", Kind::Text)
                                        .size(Size::Small)
                                        .disabled(repos_modal.adding)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(Modal::Repos(modal)) = &mut this.modal {
                                                modal.pending_confirm = None;
                                                modal.error = None;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(
                                        "repo-confirm-add",
                                        if repos_modal.adding {
                                            "正在验证索引…"
                                        } else {
                                            "确认添加"
                                        },
                                        Kind::Primary,
                                    )
                                    .size(Size::Small)
                                    .disabled(repos_modal.adding)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_add_repo(window, cx);
                                    })),
                                ),
                        ),
                )
            })
            .when_some(repos_modal.error.clone(), |col, msg| {
                col.child(widgets::error_text(msg))
            });

        div()
            .w(px(panel_w))
            .max_h(px(620.))
            .p(px(26.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .child(
                div()
                    .flex_none()
                    .text_size(px(19.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("插件仓库"),
            )
            .child(repo_rows)
            .child(add_section)
            .child(
                div()
                    .flex_none()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(
                        Button::new("repos-close", "关闭", Kind::Text)
                            .disabled(repos_modal.adding)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn repo_status_text(&self, repository: &str) -> (String, bool) {
        match &self.index {
            IndexState::Loading => ("正在加载索引…".to_owned(), false),
            IndexState::Ready(list) => {
                match list
                    .iter()
                    .find(|entry| entry.repo.repository.eq_ignore_ascii_case(repository))
                {
                    Some(entry) => match &entry.result {
                        Ok(idx) => (format!("共 {} 个插件", idx.plugins.len()), false),
                        Err(reason) => (format!("索引加载失败：{reason}"), true),
                    },
                    None => ("尚未加载索引".to_owned(), false),
                }
            }
        }
    }

    fn click_remove_repo(&mut self, repository: &str, cx: &mut Context<Self>) {
        let confirmed = match &self.modal {
            Some(Modal::Repos(modal)) => modal
                .confirm_remove
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(repository)),
            _ => false,
        };
        if !confirmed {
            if let Some(Modal::Repos(modal)) = &mut self.modal {
                modal.confirm_remove = Some(repository.to_owned());
                modal.error = None;
            }
            cx.notify();
            return;
        }
        match self.tasks.read(cx).service().remove_plugin_repo(repository) {
            Ok(()) => {
                if let Some(Modal::Repos(modal)) = &mut self.modal {
                    modal.confirm_remove = None;
                    modal.error = None;
                }
                if self
                    .repo_filter
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case(repository))
                {
                    self.repo_filter = None;
                }
                self.repos = self.tasks.read(cx).service().plugin_repos();
                if let IndexState::Ready(list) = &mut self.index {
                    list.retain(|entry| !entry.repo.repository.eq_ignore_ascii_case(repository));
                }
            }
            Err(error) => {
                if let Some(Modal::Repos(modal)) = &mut self.modal {
                    modal.confirm_remove = None;
                    modal.error = Some(error.to_string());
                }
            }
        }
        cx.notify();
    }

    /// 按回车或点「添加」：尚未进入确认态时先校验并展开风险确认，已处于确认态时提交添加。
    fn advance_add_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let already_pending = match &self.modal {
            Some(Modal::Repos(modal)) => {
                if modal.adding {
                    return;
                }
                modal.pending_confirm.is_some()
            }
            _ => return,
        };
        if already_pending {
            self.confirm_add_repo(window, cx);
            return;
        }
        let raw = match &self.modal {
            Some(Modal::Repos(modal)) => modal.input.read(cx).value().to_string(),
            _ => return,
        };
        match parse_github_repository(&raw) {
            Ok(repo) => {
                if self
                    .repos
                    .iter()
                    .any(|existing| existing.repository.eq_ignore_ascii_case(&repo))
                {
                    if let Some(Modal::Repos(modal)) = &mut self.modal {
                        modal.error = Some(format!("插件仓库 {repo} 已在列表中"));
                    }
                } else if let Some(Modal::Repos(modal)) = &mut self.modal {
                    modal.pending_confirm = Some(repo);
                    modal.confirm_remove = None;
                    modal.error = None;
                }
            }
            Err(error) => {
                if let Some(Modal::Repos(modal)) = &mut self.modal {
                    modal.error = Some(error.to_string());
                }
            }
        }
        cx.notify();
    }

    fn confirm_add_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = match &self.modal {
            Some(Modal::Repos(modal)) => {
                if modal.adding {
                    return;
                }
                let Some(repo) = modal.pending_confirm.clone() else {
                    return;
                };
                repo
            }
            _ => return,
        };
        let handle = self.tasks.read(cx).service().add_plugin_repo(&repo);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(pair)) => Ok(pair),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("添加插件仓库时出错：{join}")),
            };
            let _closed = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok((added_repo, index)) => {
                        this.repos = this.tasks.read(cx).service().plugin_repos();
                        match &mut this.index {
                            IndexState::Ready(list) => {
                                list.retain(|entry| {
                                    !entry
                                        .repo
                                        .repository
                                        .eq_ignore_ascii_case(&added_repo.repository)
                                });
                                list.push(solen_app::RepoIndex {
                                    repo: added_repo,
                                    result: Ok(index),
                                });
                            }
                            IndexState::Loading => {}
                        }
                        if let Some(Modal::Repos(modal)) = &mut this.modal {
                            modal.adding = false;
                            modal.pending_confirm = None;
                            modal.error = None;
                            modal.input.update(cx, |input, cx| {
                                input.set_value("", window, cx);
                            });
                        }
                        this.refresh_installed(window, cx);
                    }
                    Err(reason) => {
                        if let Some(Modal::Repos(modal)) = &mut this.modal {
                            modal.adding = false;
                            modal.error = Some(reason);
                        }
                    }
                }
                cx.notify();
            });
        });
        if let Some(Modal::Repos(modal)) = &mut self.modal {
            modal.adding = true;
            modal.error = None;
            modal._task = task;
        }
        cx.notify();
    }
}
