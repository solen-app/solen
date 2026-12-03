//! 「外部控制」一组：控制协议的开关、端口与令牌（见 [`crate::control`]）。

use std::num::NonZeroU16;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Div, Entity, ParentElement as _, Styled as _,
    Subscription, Window, div, px,
};
use hs_dlx_app::Settings;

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
    error: Option<(Line, String)>,
    _subscriptions: [Subscription; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Enabled,
    Port,
    Token,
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
        self.control.error = done.err().map(|reason| (line, reason));
        cx.notify();
    }

    fn save_control_port(&mut self, cx: &mut Context<Self>) {
        let port = self.control.port.read(cx).value().trim().parse();
        self.change_control(
            Line::Port,
            |control, cx| {
                let port: NonZeroU16 =
                    port.map_err(|_| "端口应为 1 到 65535 之间的整数".to_owned())?;
                control.set_port(port, cx)
            },
            cx,
        );
    }

    fn control_error(&self, line: Line) -> Option<Div> {
        let (at, reason) = self.control.error.as_ref()?;
        (*at == line).then(|| widgets::error_text(reason.clone()))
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
        let chips = [("control-off", "关闭", false), ("control-on", "开启", true)].map(
            |(id, label, value)| {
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
            },
        );
        let state = running.as_ref().map(|(port, _)| {
            widgets::caption(if by_argument {
                format!(
                    "本次由启动参数开启，端口 {port}，已连接 {connected} 个程序；更改开关与端口后下次打开应用时生效"
                )
            } else {
                format!("已连接 {connected} 个程序")
            })
        });
        let column = || div().flex().flex_col().gap(px(12.));
        let line = || div().flex().items_center().gap(px(8.));
        let mut rows = vec![
            row(
                "外部控制",
                Some("本机上持有令牌的程序可以添加和管理任务、更改设置"),
                column()
                    .child(div().flex().flex_wrap().gap(px(8.)).children(chips))
                    .children(state)
                    .children(self.control_error(Line::Enabled)),
            ),
            row(
                "端口",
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
                                Button::new("control-port", "保存", Kind::Secondary).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.save_control_port(cx);
                                    }),
                                ),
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
                "令牌",
                Some("重置后已连接的程序会断开"),
                column()
                    // 小一号：64 个字符一行放得下
                    .child(widgets::field(text).text_size(px(11.)))
                    .child(
                        line()
                            .child(
                                Button::new(
                                    "control-show",
                                    if shown { "隐藏" } else { "显示" },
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
                                Button::new("control-copy", "复制", Kind::Secondary).on_click(
                                    move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            token.clone(),
                                        ));
                                    },
                                ),
                            )
                            .child(
                                Button::new("control-reset", "重置", Kind::Secondary).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.change_control(Line::Token, Control::reset_token, cx);
                                    }),
                                ),
                            ),
                    )
                    .children(self.control_error(Line::Token)),
            ));
        } else if let Some(error) = self.control_error(Line::Token) {
            rows.push(row("令牌", None, error));
        }
        rows
    }
}
