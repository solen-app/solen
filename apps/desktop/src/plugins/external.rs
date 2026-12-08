//! 「从本地目录或 GitHub 安装」面板：输入 GitHub 仓库/标签/目录或选择本机插件目录，先经 `inspect_plugin` 检查
//! 清单与依赖，再转入安装确认面板（P2）。

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, FontWeight, ParentElement as _, PathPromptOptions,
    Styled as _, Subscription, Task, Window, div, px,
};
use solen_app::InstallFrom;

use super::{Modal, PluginsView};
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size, Toward};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExternalMode {
    GitHub,
    Local,
}

pub(super) struct ExternalModal {
    pub mode: ExternalMode,
    pub repo: Entity<InputState>,
    pub tag: Entity<InputState>,
    pub path: Entity<InputState>,
    pub local_dir: Option<PathBuf>,
    pub checking: bool,
    pub error: Option<String>,
    _subs: [Subscription; 3],
    _task: Task<()>,
}

impl ExternalModal {
    pub fn new(window: &mut Window, cx: &mut Context<PluginsView>) -> Self {
        let repo = cx.new(|cx| InputState::new(window, cx).placeholder("例如 owner/repo"));
        let tag = cx.new(|cx| InputState::new(window, cx).placeholder("例如 v1.0.0"));
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("可选，如 plugins/my-plugin（留空为仓库根目录）")
        });
        let sub = |input: &Entity<InputState>, cx: &mut Context<PluginsView>| {
            cx.subscribe_in(
                input,
                window,
                |this: &mut PluginsView, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_external(window, cx);
                    }
                },
            )
        };
        let subs = [sub(&repo, cx), sub(&tag, cx), sub(&path, cx)];
        ExternalModal {
            mode: ExternalMode::GitHub,
            repo,
            tag,
            path,
            local_dir: None,
            checking: false,
            error: None,
            _subs: subs,
            _task: Task::ready(()),
        }
    }
}

impl PluginsView {
    pub(super) fn render_external_panel(
        &self,
        external: &ExternalModal,
        panel_w: f32,
        cx: &Context<Self>,
    ) -> Div {
        let tabs = [
            ("ext-github", "GitHub 仓库", ExternalMode::GitHub),
            ("ext-local", "本地目录", ExternalMode::Local),
        ]
        .map(|(id, label, mode)| {
            widgets::chip(
                id,
                label,
                external.mode == mode,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    if let Some(Modal::External(ext)) = &mut this.modal {
                        ext.mode = mode;
                        ext.error = None;
                        cx.notify();
                    }
                }),
            )
        });

        let form = match external.mode {
            ExternalMode::GitHub => div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(widgets::caption("GitHub 仓库（<所有者>/<仓库>）"))
                        .child(
                            widgets::input_frame()
                                .px(px(8.))
                                .child(Input::new(&external.repo).appearance(false)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(widgets::caption("标签（Tag）"))
                        .child(
                            widgets::input_frame()
                                .px(px(8.))
                                .child(Input::new(&external.tag).appearance(false)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(widgets::caption("插件目录（可选）"))
                        .child(
                            widgets::input_frame()
                                .px(px(8.))
                                .child(Input::new(&external.path).appearance(false)),
                        ),
                )
                .child(widgets::caption(
                    "将下载指定标签的源码包并记录提交哈希；不会自动检查更新。",
                )),
            ExternalMode::Local => {
                let path_text = external.local_dir.as_ref().map_or_else(
                    || "尚未选择目录".to_owned(),
                    |dir| dir.display().to_string(),
                );
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(widgets::caption("包含 plugin.json 的本地目录"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(widgets::field(path_text).flex_1())
                            .child(
                                Button::new("ext-pick-dir", "选择目录", Kind::Secondary)
                                    .size(Size::Small)
                                    .disabled(external.checking)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_external_dir(cx);
                                    })),
                            ),
                    )
                    .child(widgets::caption(
                        "安装时会复制到应用的插件目录中，适合开发和调试插件；不会自动检查更新。",
                    ))
            }
        };

        div()
            .w(px(panel_w))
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
                    .text_size(px(19.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("从本地目录或 GitHub 安装"),
            )
            .child(div().flex().gap(px(8.)).children(tabs))
            .child(form)
            .when_some(external.error.clone(), |panel, msg| {
                panel.child(widgets::error_text(msg))
            })
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(theme::rule())
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        Button::new("ext-cancel", "取消", Kind::Text).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "ext-next",
                            if external.checking {
                                "正在检查插件包…"
                            } else {
                                "下一步"
                            },
                            Kind::Primary,
                        )
                        .disabled(external.checking)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_external(window, cx);
                        })),
                    ),
            )
    }

    fn pick_external_dir(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择插件目录".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picked.await;
            let _closed = this.update(cx, |this, cx| {
                if let Some(Modal::External(ext)) = &mut this.modal {
                    match result {
                        Ok(Ok(Some(mut paths))) if !paths.is_empty() => {
                            ext.local_dir = Some(paths.swap_remove(0));
                            ext.error = None;
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => {
                            ext.error = Some(format!("无法打开目录选择：{error}"));
                        }
                        Err(_) => {
                            ext.error = Some("目录选择没有返回结果".to_owned());
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn submit_external(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from = match &self.modal {
            Some(Modal::External(ext)) => {
                if ext.checking {
                    return;
                }
                match ext.mode {
                    ExternalMode::GitHub => {
                        let repository = ext.repo.read(cx).value().trim().to_owned();
                        let tag = ext.tag.read(cx).value().trim().to_owned();
                        let path = ext
                            .path
                            .read(cx)
                            .value()
                            .trim()
                            .trim_matches('/')
                            .to_owned();
                        if repository.is_empty() {
                            if let Some(Modal::External(ext)) = &mut self.modal {
                                ext.error =
                                    Some("请填写 GitHub 仓库（<所有者>/<仓库>）".to_owned());
                            }
                            cx.notify();
                            return;
                        }
                        if tag.is_empty() {
                            if let Some(Modal::External(ext)) = &mut self.modal {
                                ext.error = Some("请填写标签（Tag）".to_owned());
                            }
                            cx.notify();
                            return;
                        }
                        InstallFrom::GitHub {
                            repository,
                            tag,
                            path,
                        }
                    }
                    ExternalMode::Local => match &ext.local_dir {
                        Some(dir) => InstallFrom::Local(dir.clone()),
                        None => {
                            if let Some(Modal::External(ext)) = &mut self.modal {
                                ext.error = Some("请先选择一个本地插件目录".to_owned());
                            }
                            cx.notify();
                            return;
                        }
                    },
                }
            }
            _ => return,
        };

        let handle = self.tasks.read(cx).service().inspect_plugin(from.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = match handle.await {
                Ok(Ok(inspection)) => Ok(inspection),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(format!("检查插件包时出错：{join}")),
            };
            let _closed = this.update_in(cx, |this, window, cx| match result {
                Ok(inspection) => {
                    this.open_install_confirm(from, inspection, window, cx);
                }
                Err(reason) => {
                    if let Some(Modal::External(ext)) = &mut this.modal {
                        ext.checking = false;
                        ext.error = Some(reason);
                    }
                    cx.notify();
                }
            });
        });

        if let Some(Modal::External(ext)) = &mut self.modal {
            ext.checking = true;
            ext.error = None;
            ext._task = task;
        }
        cx.notify();
    }
}
