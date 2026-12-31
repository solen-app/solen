//! 列表一栏底部的提示：要用户看到、关掉才消失的；正在退出时最上面一条说明在等什么。浮在列表上，不挤占布局，也不
//! 与右边的舞台（内置网页会盖住它所在区域里的一切）重叠。

use gpui_kit::{Context, IntoElement, ParentElement as _, SharedString, Styled as _, div, px};

use super::{COLUMN_LEFT, Shell};
use crate::settings::Section;
use crate::tasks::{NoticeAction, NoticeContent, Quit, Tasks};
use crate::theme;
use crate::ui::{self, PAD};
use crate::widgets::{self, Button, Kind};

/// 同时显示几条。
const SHOWN: usize = 4;

impl Shell {
    /// `width` 为列表一栏的宽；`standby` 为待命页无任务时抬高底距，避免遮挡底栏状态信息。
    pub(super) fn render_notices(
        &self,
        tasks: &Tasks,
        width: f32,
        standby: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let quitting = (tasks.quit() == Quit::Waiting).then(|| {
            ui::card(theme::outline())
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(tr_format!(
                    "正在退出，等待 {} 个任务停止",
                    "正在結束，等待 {} 個任務停止",
                    "Quitting · Waiting for {} to stop",
                    tasks.busy()
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            Button::new(
                                "quit-now",
                                tr!("立即退出", "立即結束", "Quit now"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tasks.update(cx, |tasks, cx| tasks.leave(cx))
                            })),
                        )
                        .child(
                            Button::new(
                                "stay",
                                tr!("取消退出", "取消結束", "Cancel quit"),
                                Kind::Text,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tasks.update(cx, |tasks, cx| {
                                    tasks.stay();
                                    cx.notify();
                                })
                            })),
                        ),
                )
        });
        // 只显示最近几条；关掉一条露出更早的
        let notices: Vec<_> = tasks
            .notices()
            .iter()
            .rev()
            .take(SHOWN)
            .rev()
            .map(|notice| {
                let id = notice.id;
                let is_toast = matches!(notice.content, NoticeContent::Toast(_));
                let border = match notice.content {
                    NoticeContent::Toast(_) => theme::alpha(theme::accent(), 0.42),
                    NoticeContent::FirstAutoStartFolder(_)
                    | NoticeContent::SoftwareRendering { .. } => theme::outline(),
                    _ => theme::alpha(theme::warn(), 0.35),
                };
                let text = notice.display_text(self.home.as_deref());
                match notice.action {
                    Some(NoticeAction::OpenDownloadSettings) => ui::card(border)
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(SharedString::from(text))
                        .child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(
                                    Button::new(
                                        ("notice-folder", id),
                                        tr!("更改目录", "更改目錄", "Change folder"),
                                        Kind::Secondary,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.dismiss_notice(id, cx);
                                            });
                                            this.open_settings_at(Section::Download, window, cx);
                                        },
                                    )),
                                )
                                .child(
                                    Button::new(
                                        ("dismiss", id),
                                        tr!("知道了", "知道了", "Got it"),
                                        Kind::Text,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.dismiss_notice(id, cx);
                                            });
                                        },
                                    )),
                                ),
                        ),
                    Some(NoticeAction::OpenPlayerSettings) => ui::card(border)
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(SharedString::from(text))
                        .child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(
                                    Button::new(
                                        ("notice-player-settings", id),
                                        tr!("前往下载设置", "前往下載設定", "Download settings"),
                                        Kind::Secondary,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.dismiss_notice(id, cx);
                                            });
                                            this.open_settings_at(Section::Download, window, cx);
                                        },
                                    )),
                                )
                                .child(
                                    Button::new(
                                        ("dismiss", id),
                                        tr!("关闭", "關閉", "Close"),
                                        Kind::Text,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.dismiss_notice(id, cx);
                                            });
                                        },
                                    )),
                                ),
                        ),
                    Some(NoticeAction::OpenWebView2Download) => ui::card(border)
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(SharedString::from(text))
                        .child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(
                                    Button::new(
                                        ("notice-webview2", id),
                                        tr!(
                                            "下载 WebView2 运行时",
                                            "下載 WebView2 執行階段",
                                            "Download WebView2"
                                        ),
                                        Kind::Primary,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.open_url(solen_webview::WEBVIEW2_DOWNLOAD_URL);
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.dismiss_notice(id, cx);
                                            });
                                        },
                                    )),
                                )
                                .child(
                                    Button::new(
                                        ("dismiss", id),
                                        tr!("关闭", "關閉", "Close"),
                                        Kind::Text,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.tasks.update(cx, |tasks, cx| {
                                                tasks.dismiss_notice(id, cx);
                                            });
                                        },
                                    )),
                                ),
                        ),
                    None if is_toast => ui::card(border)
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(widgets::dot(gpui_kit::rgb(0x4AE3A7).into(), 7.))
                        .child(div().flex_1().min_w_0().child(SharedString::from(text)))
                        .child(
                            Button::new(("dismiss", id), tr!("关闭", "關閉", "Close"), Kind::Text)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.tasks
                                        .update(cx, |tasks, cx| tasks.dismiss_notice(id, cx));
                                })),
                        ),
                    None => ui::card(border)
                        .flex()
                        .items_start()
                        .gap(px(12.))
                        .child(div().flex_1().min_w_0().child(SharedString::from(text)))
                        .child(
                            Button::new(("dismiss", id), tr!("关闭", "關閉", "Close"), Kind::Text)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.tasks
                                        .update(cx, |tasks, cx| tasks.dismiss_notice(id, cx));
                                })),
                        ),
                }
            })
            .collect();
        let bottom_offset = if standby { 84. } else { PAD };
        div()
            .absolute()
            .bottom(px(bottom_offset))
            .left(px(COLUMN_LEFT))
            .w(px(width))
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(quitting)
            .children(notices)
    }
}
