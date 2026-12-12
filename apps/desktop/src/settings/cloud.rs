//! 「网盘」一组：云离线用的网盘账号。

use gpui_kit::{Context, Div, ParentElement as _, Styled as _, div, px};

use super::{SettingsView, row};
use crate::tasks::Tasks;
use crate::widgets::{self, Button, Kind};

impl SettingsView {
    /// PikPak 一行：没登录时登录（在系统浏览器里确认），在登录时写确认页上的码，登录了可退出。
    pub(super) fn render_pikpak(&self, cx: &mut Context<Self>) -> Div {
        let tasks = self.tasks.clone();
        let act = move |key: &'static str,
                        label: &'static str,
                        tone: Kind,
                        f: fn(&mut Tasks, &mut Context<Tasks>)| {
            let tasks = tasks.clone();
            Button::new(key, label, tone).on_click(move |_, _, cx| tasks.update(cx, f))
        };
        let pikpak = self.tasks.read(cx).pikpak();
        let line = div().flex().items_center().gap(px(8.));
        let state = match (&pikpak.login, &pikpak.user) {
            (Some(None), _) => line
                .child(
                    widgets::field(tr!(
                        "正在获取登录码…",
                        "正在獲取登入碼…",
                        "Getting sign-in code…"
                    ))
                    .flex_1(),
                )
                .child(act(
                    "pikpak-cancel",
                    tr!("取消", "取消", "Cancel"),
                    Kind::Text,
                    |tasks, cx| tasks.cancel_pikpak_login(cx),
                )),
            (Some(Some(pending)), _) => div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    line.child(
                        widgets::field(tr_format!(
                            "在浏览器中登录并确认 · 验证码 {}",
                            "在瀏覽器中登入並確認 · 驗證碼 {}",
                            "Sign in and confirm in your browser · Code {}",
                            pending.user_code
                        ))
                        .flex_1(),
                    )
                    .child(act(
                        "pikpak-reopen",
                        tr!("重新打开网页", "重新開啟網頁", "Reopen page"),
                        Kind::Secondary,
                        |tasks, cx| tasks.reopen_pikpak_login(cx),
                    ))
                    .child(act(
                        "pikpak-cancel",
                        tr!("取消", "取消", "Cancel"),
                        Kind::Text,
                        |tasks, cx| tasks.cancel_pikpak_login(cx),
                    )),
                )
                .child(widgets::caption(tr!(
                    "页面显示的验证码与此处一致时再确认",
                    "頁面顯示的驗證碼與此處一致時再確認",
                    "Confirm only if the codes match."
                ))),
            (None, Some(Ok(user))) => line
                .child(
                    widgets::field(tr_format!(
                        "已登录 · 用户 {user}",
                        "已登入 · 使用者 {user}",
                        "Signed in · {user}"
                    ))
                    .flex_1(),
                )
                .child(act(
                    "pikpak-logout",
                    tr!("退出登录", "登出", "Sign out"),
                    Kind::Text,
                    |tasks, cx| tasks.logout_pikpak(cx),
                )),
            (None, user) => div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(line.child(act(
                    "pikpak-login",
                    tr!("登录", "登入", "Sign in"),
                    Kind::Secondary,
                    |tasks, cx| tasks.login_pikpak(cx),
                )))
                .children(match user {
                    Some(Err(reason)) => Some(widgets::error_text(reason.clone())),
                    _ => None,
                }),
        };
        row(
            "PikPak",
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(state)
                .children(pikpak.error.clone().map(widgets::error_text))
                .child(widgets::caption(
                    tr!("使用非官方接口，可能违反服务条款，有封号风险；中国大陆网络通常需要代理，使用「下载」中的代理设置", "使用非官方介面，可能違反服務條款，有封號風險；中國大陸網路通常需要代理，使用「下載」中的代理伺服器設定", "This unofficial API may violate the terms of service and put your account at risk. A proxy is usually required in mainland China. Uses your download proxy."),
                )),
        )
    }
}
