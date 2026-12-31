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
    /// 本机分权 MCP Server 设置
    mcp_port: Entity<InputState>,
    mcp_shown: bool,
    mcp_allow_query: bool,
    mcp_allow_search: bool,
    mcp_allow_create: bool,
    mcp_allow_lan: bool,
    mcp_storage_grants: Vec<String>,
    /// 缓存是否仍存在未清除的历史内置 PikPak 凭据（避免每帧在 render 中开启 SQLite 事务）
    has_legacy_pikpak: bool,
    /// 哪一行最近一次没做成与原因
    error: Option<(Line, ControlError)>,
    _subscriptions: [Subscription; 3],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Enabled,
    Port,
    Token,
    Aria2,
    Mcp,
    McpPort,
    LegacyPikPak,
}

enum ControlError {
    Port,
    Operation(String),
}

impl ControlSettings {
    pub fn new(
        settings: &Settings,
        has_legacy_pikpak: bool,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Self {
        let control = Control::get(cx);
        let port = cx
            .new(|cx| InputState::new(window, cx).default_value(settings.control_port.to_string()));
        let typed = cx.subscribe(&port, |this: &mut SettingsView, _, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.save_control_port(cx);
            }
        });
        let mcp_port =
            cx.new(|cx| InputState::new(window, cx).default_value(settings.mcp_port.to_string()));
        let mcp_typed = cx.subscribe(&mcp_port, |this: &mut SettingsView, _, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.save_mcp_port(cx);
            }
        });
        ControlSettings {
            _subscriptions: [
                cx.observe(&control, |_, _, cx| cx.notify()),
                typed,
                mcp_typed,
            ],
            control,
            enabled: settings.control_enabled,
            port,
            shown: false,
            mcp_port,
            mcp_shown: false,
            mcp_allow_query: settings.mcp_allow_query,
            mcp_allow_search: settings.mcp_allow_search,
            mcp_allow_create: settings.mcp_allow_create,
            mcp_allow_lan: settings.mcp_allow_lan,
            mcp_storage_grants: settings.mcp_storage_grants.clone(),
            has_legacy_pikpak,
            error: None,
        }
    }

    pub fn follow(
        &mut self,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) {
        self.enabled = settings.control_enabled;
        self.mcp_allow_query = settings.mcp_allow_query;
        self.mcp_allow_search = settings.mcp_allow_search;
        self.mcp_allow_create = settings.mcp_allow_create;
        self.mcp_allow_lan = settings.mcp_allow_lan;
        self.mcp_storage_grants = settings.mcp_storage_grants.clone();
        let port_text = settings.mcp_port.to_string();
        if self.mcp_port.read(cx).value().trim() != port_text {
            self.mcp_port
                .update(cx, |input, cx| input.set_value(port_text, window, cx));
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

    fn save_mcp_port(&mut self, cx: &mut Context<Self>) {
        let Ok(port) = self
            .control
            .mcp_port
            .read(cx)
            .value()
            .trim()
            .parse::<NonZeroU16>()
        else {
            self.control.error = Some((Line::McpPort, ControlError::Port));
            cx.notify();
            return;
        };
        self.change_control(
            Line::McpPort,
            |control, cx| control.set_mcp_port(port, cx),
            cx,
        );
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

        // 默认关闭的分权本机 MCP Server（仅绑定 127.0.0.1 + 独立高熵 Bearer 令牌 + 三级分权开关）
        let mcp_running = self
            .control
            .control
            .read(cx)
            .mcp_running()
            .map(|(p, t)| (p, t.to_owned()));
        let sync_mcp_err = self
            .control
            .control
            .read(cx)
            .last_mcp_error()
            .map(str::to_owned);
        let mcp_on = mcp_running.is_some();
        let mcp_shown = self.control.mcp_shown;
        let allow_query = self.control.mcp_allow_query;
        let allow_search = self.control.mcp_allow_search;
        let allow_create = self.control.mcp_allow_create;
        let allow_lan = self.control.mcp_allow_lan;
        let grants = self.control.mcp_storage_grants.clone();

        // 收集需要显式授权才能供 MCP 访问的私有网盘或已登录插件账号候选
        let grant_candidates: Vec<(String, String)> = if allow_search {
            self.tasks
                .read(cx)
                .service()
                .plugins()
                .into_iter()
                .filter(|p| p.enabled)
                .flat_map(|p| {
                    let pname = crate::i18n::plugin(&p.name, &p.name_i18n).to_owned();
                    if !p.accounts.is_empty() {
                        p.accounts
                            .into_iter()
                            .map(move |acc| {
                                let key = format!("{}:{}", p.id, acc.account_id);
                                let display = Some(acc.name.as_str())
                                    .filter(|s| !s.trim().is_empty())
                                    .or_else(|| {
                                        acc.handle.as_deref().filter(|s| !s.trim().is_empty())
                                    })
                                    .unwrap_or(&acc.account_id);
                                (key, format!("{pname} · {display}"))
                            })
                            .collect::<Vec<_>>()
                    } else {
                        let is_private_storage = p
                            .provides
                            .as_ref()
                            .is_some_and(|prov| prov.storage.is_some())
                            || p.settings.iter().any(|s| {
                                matches!(s.def.kind, solen_app::plugin::SettingKind::Secret)
                            });
                        if is_private_storage {
                            vec![(p.id, pname)]
                        } else {
                            Vec::new()
                        }
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        rows.push(row(
            tr!("本机 MCP Server", "本機 MCP Server", "Local MCP server"),
            Some(tr!(
                "默认关闭；开启后仅监听 127.0.0.1 并要求独立 Bearer 令牌，支持 HTTP POST /mcp 与 solen --mcp-stdio 桥接。删除文件、装卸插件与读写凭据等高危操作始终被拦截",
                "預設關閉；開啟後僅監聽 127.0.0.1 並要求獨立 Bearer 權杖，支援 HTTP POST /mcp 與 solen --mcp-stdio 橋接。刪除檔案、安裝移除外掛與讀寫憑證等高風險操作始終會被攔截",
                "Off by default. Binds 127.0.0.1 with an independent Bearer token for HTTP POST /mcp and solen --mcp-stdio. Destructive, plugin, security, and credential actions are always blocked."
            )),
            column()
                .child(
                    line()
                        .child(widgets::chip(
                            "mcp-off",
                            tr!("关闭", "關閉", "Off"),
                            !mcp_on,
                            Toward::Right,
                            cx.listener(|this, _, _, cx| {
                                this.change_control(
                                    Line::Mcp,
                                    |c, cx| c.set_mcp_enabled(false, cx),
                                    cx,
                                );
                            }),
                        ))
                        .child(widgets::chip(
                            "mcp-on",
                            tr!("开启", "開啟", "On"),
                            mcp_on,
                            Toward::Right,
                            cx.listener(|this, _, _, cx| {
                                this.change_control(
                                    Line::Mcp,
                                    |c, cx| c.set_mcp_enabled(true, cx),
                                    cx,
                                );
                            }),
                        )),
                )
                .child(
                    line()
                        .child(
                            widgets::input_frame()
                                .px(px(6.))
                                .w(px(96.))
                                .child(Input::new(&self.control.mcp_port).appearance(false)),
                        )
                        .child(
                            Button::new(
                                "mcp-port-save",
                                tr!("保存端口", "儲存連接埠", "Save port"),
                                Kind::Secondary,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_mcp_port(cx);
                            })),
                        ),
                )
                .children(self.control_error(Line::McpPort))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(widgets::chip(
                            "mcp-allow-query",
                            tr!(
                                "允许查询任务（脱敏）",
                                "允許查詢任務（脫敏）",
                                "Allow task queries (redacted)"
                            ),
                            allow_query,
                            Toward::Right,
                            cx.listener(move |this, _, _, cx| {
                                let next = !allow_query;
                                this.change_control(
                                    Line::Mcp,
                                    |c, cx| c.set_mcp_allow_query(next, cx),
                                    cx,
                                );
                            }),
                        ))
                        .child(widgets::chip(
                            "mcp-allow-search",
                            tr!(
                                "允许插件搜索与解析（排除成人实例）",
                                "允許外掛搜尋與解析（排除成人實例）",
                                "Allow plugin search/resolve (excludes adult)"
                            ),
                            allow_search,
                            Toward::Right,
                            cx.listener(move |this, _, _, cx| {
                                let next = !allow_search;
                                this.change_control(
                                    Line::Mcp,
                                    |c, cx| c.set_mcp_allow_search(next, cx),
                                    cx,
                                );
                            }),
                        ))
                        .child(widgets::chip(
                            "mcp-allow-create",
                            tr!(
                                "允许创建下载任务（幂等查重）",
                                "允許建立下載任務（冪等查重）",
                                "Allow creating downloads (idempotent)"
                            ),
                            allow_create,
                            Toward::Right,
                            cx.listener(move |this, _, _, cx| {
                                let next = !allow_create;
                                this.change_control(
                                    Line::Mcp,
                                    |c, cx| c.set_mcp_allow_create(next, cx),
                                    cx,
                                );
                            }),
                        ))
                        .children(allow_create.then(|| {
                            widgets::chip(
                                "mcp-allow-lan",
                                tr!(
                                    "允许下载局域网地址",
                                    "允許下載區域網路位址",
                                    "Allow LAN addresses"
                                ),
                                allow_lan,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    let next = !allow_lan;
                                    this.change_control(
                                        Line::Mcp,
                                        |c, cx| c.set_mcp_allow_lan(next, cx),
                                        cx,
                                    );
                                }),
                            )
                        })),
                )
                .children((!grant_candidates.is_empty()).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(crate::theme::ink_2())
                                .child(tr!(
                                    "授权 MCP 访问私有网盘与账号（默认全部禁止）",
                                    "授權 MCP 存取私有雲端硬碟與帳號（預設全部禁止）",
                                    "Authorize MCP access to private storage & accounts (all denied by default)"
                                )),
                        )
                        .child(
                            div().flex().flex_wrap().gap(px(8.)).children(
                                grant_candidates.into_iter().enumerate().map(
                                    |(idx, (grant_key, label))| {
                                        let active = grants.iter().any(|g| g == &grant_key);
                                        widgets::chip(
                                            gpui_kit::SharedString::from(format!(
                                                "mcp-grant-{idx}"
                                            )),
                                            gpui_kit::SharedString::from(label),
                                            active,
                                            Toward::Right,
                                            cx.listener(move |this, _, _, cx| {
                                                let k = grant_key.clone();
                                                this.change_control(
                                                    Line::Mcp,
                                                    |c, cx| c.toggle_mcp_storage_grant(k, cx),
                                                    cx,
                                                );
                                            }),
                                        )
                                    },
                                ),
                            ),
                        )
                }))
                .children(mcp_running.map(|(port, token)| {
                    let display_token = if mcp_shown {
                        token.clone()
                    } else {
                        "•".repeat(24)
                    };
                    column()
                        .child(
                            widgets::field(format!("http://127.0.0.1:{port}/mcp"))
                                .text_size(px(11.)),
                        )
                        .child(widgets::field(display_token).text_size(px(11.)))
                        .child(
                            line()
                                .child(
                                    Button::new(
                                        "mcp-show-token",
                                        if mcp_shown {
                                            tr!("隐藏令牌", "隱藏權杖", "Hide token")
                                        } else {
                                            tr!("显示令牌", "顯示權杖", "Show token")
                                        },
                                        Kind::Secondary,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.control.mcp_shown = !this.control.mcp_shown;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(
                                        "mcp-copy-token",
                                        tr!("复制令牌", "複製權杖", "Copy token"),
                                        Kind::Secondary,
                                    )
                                    .on_click(move |_, _, cx| {
                                        crate::clipboard::write_text(token.clone(), cx);
                                    }),
                                )
                                .child(
                                    Button::new(
                                        "mcp-reset-token",
                                        tr!("轮换令牌", "輪換權杖", "Rotate token"),
                                        Kind::Secondary,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.change_control(
                                            Line::Mcp,
                                            Control::reset_mcp_token,
                                            cx,
                                        );
                                    })),
                                ),
                        )
                }))
                .children(
                    self.control_error(Line::Mcp)
                        .or_else(|| sync_mcp_err.map(widgets::error_text)),
                ),
        ));

        // 历史内置 PikPak 遗留凭据清理（绝不自动移交任何插件；仅当缓存检测到旧表仍有记录时展示一次性清除入口）
        if self.control.has_legacy_pikpak {
            rows.push(row(
                tr!(
                    "历史 PikPak 凭据",
                    "歷史 PikPak 憑證",
                    "Legacy PikPak credentials"
                ),
                Some(tr!(
                    "内置 PikPak 已迁出为独立云离线插件，旧版账号凭据不会自动移交给任何插件，可在此彻底清除",
                    "內建 PikPak 已遷出為獨立雲離線外掛，舊版帳號憑證不會自動移交給任何外掛，可在此徹底清除",
                    "Built-in PikPak has moved to an independent cloud-offload plugin. Legacy tokens are never handed to plugins and can be permanently removed here."
                )),
                column()
                    .child(
                        Button::new(
                            "clear-legacy-pikpak",
                            tr!("彻底清除旧凭据", "徹底清除舊憑證", "Clear legacy credentials"),
                            Kind::Secondary,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            let res = this
                                .tasks
                                .read(cx)
                                .service()
                                .clear_legacy_pikpak_credentials()
                                .map(|_| ())
                                .map_err(|err| crate::i18n::error(&err));
                            if res.is_ok() {
                                this.control.has_legacy_pikpak = false;
                            }
                            this.control.error = res
                                .err()
                                .map(|reason| (Line::LegacyPikPak, ControlError::Operation(reason)));
                            cx.notify();
                        })),
                    )
                    .children(self.control_error(Line::LegacyPikPak)),
            ));
        }
        rows
    }
}
