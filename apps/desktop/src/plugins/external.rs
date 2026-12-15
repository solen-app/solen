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
        let repo = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!("例如 owner/repo", "例如 owner/repo", "e.g. owner/repo")
            })
        });
        let tag = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!("例如 v1.0.0", "例如 v1.0.0", "e.g. v1.0.0")
            })
        });
        let path = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "可选，如 plugins/my-plugin（留空为仓库根目录）",
                    "可選，如 plugins/my-plugin（留空為儲存庫根目錄）",
                    "e.g. plugins/my-plugin (blank for repository root)"
                )
            })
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
            (
                "ext-github",
                tr!("GitHub 仓库", "GitHub 儲存庫", "GitHub repository"),
                ExternalMode::GitHub,
            ),
            (
                "ext-local",
                tr!("本地目录", "本地目錄", "Local folder"),
                ExternalMode::Local,
            ),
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
                        .child(widgets::caption(tr!("GitHub 仓库（<所有者>/<仓库>）", "GitHub 儲存庫（<所有者>/<儲存庫>）", "GitHub repository (owner/repo)")))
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
                        .child(widgets::caption(tr!("标签（Tag）", "標籤（Tag）", "Tag")))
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
                        .child(widgets::caption(tr!("插件目录（可选）", "外掛目錄（可選）", "Plugin folder (optional)")))
                        .child(
                            widgets::input_frame()
                                .px(px(8.))
                                .child(Input::new(&external.path).appearance(false)),
                        ),
                )
                .child(widgets::caption(
                    tr!("将下载指定标签的源码包并记录提交哈希；不会自动检查更新。", "將下載指定標籤的原始碼包並記錄提交雜湊值；不會自動檢查更新。", "Solen downloads the source at this tag and records the commit hash. Automatic updates are unavailable."),
                )),
            ExternalMode::Local => {
                let path_text = external.local_dir.as_ref().map_or_else(
                    || tr!("尚未选择目录", "尚未選擇目錄", "No folder selected").to_owned(),
                    |dir| dir.display().to_string(),
                );
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(widgets::caption(tr!("包含 plugin.json 的本地目录", "包含 plugin.json 的本地目錄", "Local folder containing plugin.json")))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(widgets::field(path_text).flex_1())
                            .child(
                                Button::new("ext-pick-dir", tr!("选择目录", "選擇目錄", "Choose folder"), Kind::Secondary)
                                    .size(Size::Small)
                                    .disabled(external.checking)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_external_dir(cx);
                                    })),
                            ),
                    )
                    .child(widgets::caption(
                        tr!("安装时会复制到应用的插件目录中，适合开发和调试插件；不会自动检查更新。", "安裝時會複製到應用程式的外掛目錄中，適合開發和偵錯外掛；不會自動檢查更新。", "Solen copies the folder to its plugin directory. Automatic updates are unavailable."),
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
                    .child(tr!(
                        "从本地目录或 GitHub 安装",
                        "從本地目錄或 GitHub 安裝",
                        "Install from a folder or GitHub"
                    )),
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
                        Button::new("ext-cancel", tr!("取消", "取消", "Cancel"), Kind::Text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(
                            "ext-next",
                            if external.checking {
                                tr!("正在检查插件包…", "正在檢查外掛包…", "Checking package…")
                            } else {
                                tr!("下一步", "下一步", "Next")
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
            prompt: Some(tr!("选择插件目录", "選擇外掛目錄", "Choose plugin folder").into()),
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
                            ext.error = Some(tr_format!(
                                "无法打开目录选择：{error}",
                                "無法開啟目錄選擇：{error}",
                                "Could not open the folder picker. {error}"
                            ));
                        }
                        Err(_) => {
                            ext.error = Some(
                                tr!(
                                    "目录选择没有返回结果",
                                    "目錄選擇沒有回傳結果",
                                    "The folder picker did not respond"
                                )
                                .to_owned(),
                            );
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
                                ext.error = Some(
                                    tr!(
                                        "请填写 GitHub 仓库（<所有者>/<仓库>）",
                                        "請填寫 GitHub 儲存庫（<所有者>/<儲存庫>）",
                                        "Enter a GitHub repository (owner/repo)"
                                    )
                                    .to_owned(),
                                );
                            }
                            cx.notify();
                            return;
                        }
                        if tag.is_empty() {
                            if let Some(Modal::External(ext)) = &mut self.modal {
                                ext.error = Some(
                                    tr!("请填写标签（Tag）", "請填寫標籤（Tag）", "Enter a tag")
                                        .to_owned(),
                                );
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
                                ext.error = Some(
                                    tr!(
                                        "请先选择一个本地插件目录",
                                        "請先選擇一個本地外掛目錄",
                                        "Choose a local plugin folder"
                                    )
                                    .to_owned(),
                                );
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
                Ok(Err(error)) => Err(crate::i18n::error(&error)),
                Err(join) => Err(tr_format!(
                    "检查插件包时出错：{join}",
                    "檢查外掛包時出錯：{join}",
                    "Package check failed. {join}"
                )),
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
