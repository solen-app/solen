//! 「外部控制」一组：控制协议的开关、端口与令牌（见 [`crate::control`]）。

use std::num::NonZeroU16;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Context, Div, Entity, ParentElement as _, Styled as _, Subscription, Window,
    div, px,
};
use solen_app::Settings;

use super::{SettingsView, row};
use crate::control::Control;
use crate::widgets::{self, Button, Kind, Toward};

pub(super) struct ControlSettings {
    control: Entity<Control>,
    /// 存着的
    pub enabled: bool,
    port: Entity<InputState>,
    /// 令牌明着写出来
    shown: bool,
    /// 哪一行最近一次没做成与原因
    error: Option<(Line, ControlError)>,
    _subscriptions: [Subscription; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Enabled,
    Port,
    Token,
    Aria2,
}

enum ControlError {
    Port,
    Operation(String),
}

impl ControlSettings {
    pub fn new(settings: &Settings, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let control = Control::get(cx);
        let port = cx
            .new(|cx| InputState::new(window, cx).default_value(settings.control_port.to_string()));
        let typed = cx.subscribe(&port, |this: &mut SettingsView, _, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.save_control_port(cx);
            }
        });
        ControlSettings {
            _subscriptions: [cx.observe(&control, |_, _, cx| cx.notify()), typed],
            control,
            enabled: settings.control_enabled,
            port,
            shown: false,
            error: None,
        }
    }
}

impl SettingsView {
    /// 在 `line` 一行做 `act`，没做成的原因写在它下面。
    fn change_control(
        &mut self,
        line: Line,
        act: impl FnOnce(&mut Control, &mut Context<Control>) -> Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        let done = self.control.control.clone().update(cx, act);
        self.control.error = done
            .err()
            .map(|reason| (line, ControlError::Operation(reason)));
        cx.notify();
    }

    fn save_control_port(&mut self, cx: &mut Context<Self>) {
        let Ok(port) = self
            .control
            .port
            .read(cx)
            .value()
            .trim()
            .parse::<NonZeroU16>()
        else {
            self.control.error = Some((Line::Port, ControlError::Port));
            cx.notify();
            return;
        };
        self.change_control(Line::Port, |control, cx| control.set_port(port, cx), cx);
    }

    fn control_error(&self, line: Line) -> Option<Div> {
        let (at, reason) = self.control.error.as_ref()?;
        (*at == line).then(|| {
            widgets::error_text(match reason {
                ControlError::Port => super::proxy_editor::port_error().to_owned(),
                ControlError::Operation(detail) => detail.clone(),
            })
        })
    }

    pub(super) fn render_control(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let control = self.control.control.read(cx);
        let running = control
            .running()
            .map(|(port, token)| (port, token.to_owned()));
        let (by_argument, connected) = (control.by_argument(), control.connected());
        let on = if by_argument {
            self.control.enabled
        } else {
            running.is_some()
        };
        let chips = [
            ("control-off", tr!("关闭", "關閉", "Off"), false),
            ("control-on", tr!("开启", "開啟", "On"), true),
        ]
        .map(|(id, label, value)| {
            widgets::chip(
                id,
                label,
                on == value,
                Toward::Right,
                cx.listener(move |this, _, _, cx| {
                    this.change_control(
                        Line::Enabled,
                        |control, cx| control.set_enabled(value, cx),
                        cx,
                    );
                }),
            )
        });
        let state = running.as_ref().map(|(port, _)| {
            widgets::caption(if by_argument {
                tr_format!("本次由启动参数开启，端口 {port}，已连接 {connected} 个程序；更改开关与端口后下次打开应用时生效", "本次由啟動參數開啟，連接埠 {port}，已連接 {connected} 個程式；更改開關與連接埠後下次開啟應用程式時生效", "Started from the command line on port {port}. Connected clients · {connected}. Changes take effect next launch."
                )
            } else {
                tr_format!("已连接 {connected} 个程序", "已連接 {connected} 個程式", "Connected clients · {connected}")
            })
        });
        let column = || div().flex().flex_col().gap(px(12.));
        let line = || div().flex().items_center().gap(px(8.));
        let mut rows = vec![
            row(
                tr!("外部控制", "外部控制", "External control"),
                Some(tr!(
                    "本机上持有令牌的程序可以添加和管理任务、更改设置",
                    "本機上持有權杖的程式可以新增和管理任務、更改設定",
                    "Local programs with the token can manage tasks and change settings."
                )),
                column()
                    .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                    .children(state)
                    .children(self.control_error(Line::Enabled)),
            ),
            row(
                tr!("端口", "連接埠", "Port"),
                None,
                column()
                    .child(
                        line()
                            .child(
                                widgets::input_frame()
                                    .px(px(6.))
                                    .w(px(96.))
                                    .child(Input::new(&self.control.port).appearance(false)),
                            )
                            .child(
                                Button::new(
                                    "control-port",
                                    tr!("保存", "儲存", "Save"),
                                    Kind::Secondary,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.save_control_port(cx);
                                    },
                                )),
                            ),
                    )
                    .children(self.control_error(Line::Port)),
            ),
        ];
        if let Some((_, token)) = running {
            let shown = self.control.shown;
            let text = if shown {
                token.clone()
            } else {
                "•".repeat(24)
            };
            rows.push(row(
                tr!("令牌", "權杖", "Token"),
                Some(tr!(
                    "重置后已连接的程序会断开",
                    "重設後已連接的程式會斷開",
                    "Resetting disconnects all clients."
                )),
                column()
                    // 小一号：64 个字符一行放得下
                    .child(widgets::field(text).text_size(px(11.)))
                    .child(
                        line()
                            .child(
                                Button::new(
                                    "control-show",
                                    if shown {
                                        tr!("隐藏", "隱藏", "Hide")
                                    } else {
                                        tr!("显示", "顯示", "Show")
                                    },
                                    Kind::Secondary,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.control.shown = !this.control.shown;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "control-copy",
                                    tr!("复制", "複製", "Copy"),
                                    Kind::Secondary,
                                )
                                .on_click(move |_, _, cx| {
                                    crate::clipboard::write_text(token.clone(), cx);
                                }),
                            )
                            .child(
                                Button::new(
                                    "control-reset",
                                    tr!("重置", "重設", "Reset"),
                                    Kind::Secondary,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.change_control(Line::Token, Control::reset_token, cx);
                                    },
                                )),
                            ),
                    )
                    .children(self.control_error(Line::Token)),
            ));
        } else if let Some(error) = self.control_error(Line::Token) {
            rows.push(row(tr!("令牌", "權杖", "Token"), None, error));
        }

        // 本机 aria2 JSON-RPC 2.0 兼容层（默认关闭，仅绑 127.0.0.1 + 强制 token 鉴权）
        let aria2_running = self
            .control
            .control
            .read(cx)
            .aria2_running()
            .map(|(p, t)| (p, t.to_owned()));
        let aria2_on = aria2_running.is_some();
        rows.push(row(
            tr!("aria2 RPC 兼容层", "aria2 RPC 相容層", "aria2 JSON-RPC"),
            Some(tr!(
                "默认关闭；开启后仅监听 127.0.0.1 并强制要求 token:<密钥> 鉴权，兼容第三方浏览器脚本与前端",
                "預設關閉；開啟後僅監聽 127.0.0.1 並強制要求 token:<金鑰> 驗證，相容第三方瀏覽器腳本與前端",
                "Off by default. Binds 127.0.0.1 only with mandatory token:<secret> auth for third-party aria2 clients."
            )),
            column()
                .child(
                    line()
                        .child(widgets::chip(
                            "aria2-off",
                            tr!("关闭", "關閉", "Off"),
                            !aria2_on,
                            Toward::Right,
                            cx.listener(|this, _, _, cx| {
                                this.change_control(
                                    Line::Aria2,
                                    |c, cx| c.set_aria2_enabled(false, cx),
                                    cx,
                                );
                            }),
                        ))
                        .child(widgets::chip(
                            "aria2-on",
                            tr!("开启", "開啟", "On"),
                            aria2_on,
                            Toward::Right,
                            cx.listener(|this, _, _, cx| {
                                this.change_control(
                                    Line::Aria2,
                                    |c, cx| c.set_aria2_enabled(true, cx),
                                    cx,
                                );
                            }),
                        )),
                )
                .children(aria2_running.map(|(port, secret)| {
                    column()
                        .child(
                            widgets::field(format!("http://127.0.0.1:{port}/jsonrpc"))
                                .text_size(px(11.)),
                        )
                        .child(
                            line()
                                .child(
                                    Button::new(
                                        "aria2-copy-secret",
                                        tr!("复制密钥", "複製金鑰", "Copy secret"),
                                        Kind::Secondary,
                                    )
                                    .on_click(move |_, _, cx| {
                                        crate::clipboard::write_text(secret.clone(), cx);
                                    }),
                                )
                                .child(
                                    Button::new(
                                        "aria2-reset-secret",
                                        tr!("重置密钥", "重設金鑰", "Reset secret"),
                                        Kind::Secondary,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.change_control(
                                            Line::Aria2,
                                            Control::reset_aria2_token,
                                            cx,
                                        );
                                    })),
                                ),
                        )
                }))
                .children(self.control_error(Line::Aria2)),
        ));
        rows
    }
}
