//! 网页要用户操作时的舞台：标题一行（左边是缩成小点的圆盘）、地址栏与网页、最下面的步骤条（单栏时没有）。原生网页盖住它所在区域里
//! 的一切 GPUI 内容，所以同时最多一个在屏幕上：选中的任务停在网页上、用户没收起、没有别的盖着舞台时
//! 的那一个。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Div, FontWeight, InteractiveElement as _, ParentElement as _, Styled as _, div,
    point, px,
};
use solen_app::{Answer, TaskId};
use solen_scene::Mode;

use super::Shell;
use super::skeleton::Layout;
use crate::pages::{Blocked, Tab};
use crate::stage::{self, Heading};
use crate::tasks::{Quit, Row};
use crate::theme;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size};

/// 双栏时网页比舞台的内容往左多出多少；网页离窗口右边多远，上边与下边各到哪（窗口坐标；单栏时
/// 下边与右边一样宽）。
const WEB_OUT: f32 = 16.;
const WEB_RIGHT: f32 = 20.;
const WEB_TOP: f32 = 136.;
const WEB_BOTTOM: f32 = 60.;
/// 小圆盘的圆心离网页左边、离窗口顶多远，与它的半径。
const DISC_LEFT: f32 = 42.;
const DISC_TOP: f32 = 98.;
const DISC_RADIUS: f32 = 15.;
/// 标题一行离网页左边、离窗口顶多远。
const HEADING_LEFT: f32 = 76.;
const HEADING_TOP: f32 = 74.;
/// 单栏时标题一行与网页往下让出返回列表的一行。
const SINGLE_DOWN: f32 = 40.;
/// 步骤条离窗口底多远。
const STEPS_BOTTOM: f32 = 22.;
/// 地址栏的高；后退、刷新按钮的边长。
const BAR: f32 = 38.;
const NAV: f32 = 28.;

impl Shell {
    /// 占着舞台的网页是哪个任务的：选中的任务停在网页上、它的网页开着、用户没收起这一个网页实例。
    pub(super) fn web_page(&self, cx: &App) -> Option<(TaskId, Heading)> {
        let row = self.selected_row(self.tasks.read(cx), cx)?;
        let id = row.task.id;
        if !row.idle() {
            return None;
        }
        let heading = stage::heading(row, stage::offer(row)?)?;
        let tab = self.pages.read(cx).of(id)?;
        if self.folded == Some((id, tab.id(), row.since)) {
            return None;
        }
        Some((id, heading))
    }

    /// 原生网页会遮挡弹出层与确认框，弹层关闭后再显示同一个网页。单栏下提示也会覆盖网页。
    pub(super) fn place_page(
        &self,
        page: Option<TaskId>,
        single: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let tasks = self.tasks.read(cx);
        let covered = match tasks.quit() {
            Quit::Asking { .. } => true,
            Quit::Waiting => single,
            Quit::Staying | Quit::Leaving => single && !tasks.notices().is_empty(),
        };
        let page = page.filter(|_| {
            !self.in_tray
                && !covered
                && self.popover.is_none()
                && self.more.is_none()
                && self.play_menu.is_none()
                && self.media_process_menu.is_none()
                && self.confirm_bulk.is_none()
                && !self.places.read(cx).is_cmdk_open()
                && !self.places.read(cx).has_bulk_modal()
        });
        self.pages
            .update(cx, |pages, cx| pages.put_on_screen(page, cx));
        page.is_some()
    }

    /// 任务 `row` 的网页占满舞台；`placed` 为网页摆得上屏幕（见 [`Shell::place_page`]）。返回的一层撑满窗口。
    pub(super) fn render_web_page(
        &self,
        row: &Row,
        heading: Heading,
        placed: bool,
        layout: Layout,
        cx: &Context<Self>,
    ) -> Div {
        let (id, since) = (row.task.id, row.since);
        let parent_batch = self.active_parent_batch(id, cx);
        let (left, down, bottom) = if layout.single {
            (layout.left, SINGLE_DOWN, WEB_RIGHT)
        } else {
            (layout.left - WEB_OUT, 28., WEB_BOTTOM)
        };
        let Heading {
            title,
            detail,
            steps,
            usable,
            login,
            can_continue_login,
        } = heading;
        let answer = |answer: Answer| {
            cx.listener(move |this, _, _, cx| {
                this.tasks.update(cx, |tasks, cx| {
                    // 没成时原因已提示
                    let _chosen = tasks.choose(id, answer.clone(), cx);
                });
            })
        };
        // 登录或换源取址用的网页不给放弃任务：定下的任务放弃即删掉已下载的内容，这里改为不登录/返回
        let leave =
            if (login || usable.is_some()) && self.tasks.read(cx).service().has_video_choices(id) {
                Button::new(
                    "back-to-streams",
                    tr!("返回选片", "返回選片", "Back to videos"),
                    Kind::Text,
                )
                .on_click(answer(Answer::BackToStreams))
            } else if login {
                Button::new(
                    "skip-login",
                    if can_continue_login {
                        tr!("不登录", "不登入", "Skip sign-in")
                    } else {
                        tr!("返回", "返回", "Back")
                    },
                    Kind::Text,
                )
                .on_click(answer(Answer::SkipLogin))
            } else {
                Button::new(
                    "discard",
                    tr!("放弃任务", "放棄任務", "Discard"),
                    Kind::Text,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.discard(id, true, cx)))
            };
        let disc = stage::disc(
            point(px(left + DISC_LEFT), px(DISC_TOP + down)),
            DISC_RADIUS,
            Mode::Asking,
            div(),
            cx,
        );
        let pages = self.pages.read(cx);
        let tab = pages.of(id).expect("占着舞台的网页开着（见 web_page）");
        let tab_id = tab.id();
        let heading = div()
            .absolute()
            .left(px(left + HEADING_LEFT))
            .right(px(WEB_RIGHT))
            .top(px(HEADING_TOP + down))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .mt(px(4.))
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .truncate()
                            .child(detail),
                    ),
            )
            .child(leave)
            .child(
                Button::new(
                    "fold-page",
                    tr!("收起网页", "收起網頁", "Hide page"),
                    Kind::Secondary,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.folded = Some((id, tab_id, since));
                    cx.notify();
                })),
            )
            .children(usable.map(|usable| {
                Button::new(
                    "streams-found",
                    tr!("选择视频流", "選擇影音串流", "Choose stream"),
                    Kind::Primary,
                )
                .detail(tr_format!("{usable} 条", "{usable} 條", "{usable}"))
                .disabled(usable == 0)
                .on_click(answer(Answer::Found))
            }))
            .children(
                (login
                    && can_continue_login
                    && self.tasks.read(cx).has_site_cookie_extension()
                    && !self.tasks.read(cx).service().is_ephemeral_task(id))
                .then(|| {
                    Button::new(
                        "extension-cookies-login",
                        tr!(
                            "从浏览器扩展获取登录",
                            "從瀏覽器擴充功能取得登入",
                            "Sign in via extension"
                        ),
                        Kind::Secondary,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tasks
                            .update(cx, |tasks, cx| tasks.request_extension_cookies(id, cx));
                    }))
                }),
            )
            .children((login && can_continue_login).then(|| {
                Button::new(
                    "logged-in",
                    tr!("已登录，继续", "已登入，繼續", "Signed in, continue"),
                    Kind::Primary,
                )
                .on_click(answer(Answer::LoggedIn))
            }));
        // 原生网页盖住下边的圆角，下边不留圆角
        let web = div()
            .id("web-page")
            .absolute()
            .left(px(left))
            .right(px(WEB_RIGHT))
            .top(px(WEB_TOP + down))
            .bottom(px(bottom))
            .flex()
            .flex_col()
            .rounded_t(px(CONTAINER_RADIUS))
            .overflow_hidden()
            .border_1()
            .border_color(theme::alpha(theme::ink(), 0.14))
            .child(
                self.address_bar(id, tab, cx)
                    .rounded_t(px(CONTAINER_RADIUS - 1.)),
            )
            .children(
                tab.notes(cx)
                    .into_iter()
                    .map(|note| bar().child(widgets::error_text(note).flex_1().min_w_0())),
            )
            .children(
                tab.blocked()
                    .map(|blocked| self.blocked_bar(id, blocked, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .children(placed.then(|| tab.webview().clone())),
            );
        let steps = (!layout.single).then(|| {
            div()
                .absolute()
                .left(px(layout.left))
                .right(px(WEB_RIGHT))
                .bottom(px(STEPS_BOTTOM))
                .child(widgets::steps(steps, theme::accent()))
        });
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .children(
                layout
                    .single
                    .then(|| self.back_to_list(id, layout.left, cx)),
            )
            .when(!layout.single, |el| match parent_batch {
                Some((bid, btitle)) => {
                    el.child(self.back_to_batch_button(bid, btitle, left, 56., cx))
                }
                None => el.child(self.back_to_home_button(left, 56., cx)),
            })
            .child(disc)
            .child(heading)
            .child(web)
            .children(steps)
    }

    /// 后退、刷新与只读的地址。
    fn address_bar(&self, id: TaskId, tab: &Tab, cx: &Context<Self>) -> Div {
        let nav = |name: &'static str, label: &'static str, act: fn(&mut Tab, &App)| {
            Button::new(name, label, Kind::Text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pages.update(cx, |pages, cx| pages.act(id, act, cx))
                }))
                .w(px(NAV))
                .h(px(NAV))
                .px_0()
                .text_size(px(17.))
        };
        bar()
            .child(nav("page-back", "‹", Tab::back))
            .child(nav("page-reload", "↻", Tab::reload))
            .child(
                widgets::mono(div())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(short(tab.address()).to_owned()),
            )
    }

    /// 网页要做而没放行的事。
    fn blocked_bar(&self, id: TaskId, blocked: &Blocked, cx: &Context<Self>) -> Div {
        let (what, url, label) = match blocked {
            Blocked::Popup(url) => (
                tr!("已拦截新窗口", "已攔截新視窗", "Pop-up blocked"),
                url,
                tr!("在此打开", "在此開啟", "Open here"),
            ),
            Blocked::Download(url) => (
                tr!("已拦截下载", "已攔截下載", "Download blocked"),
                url,
                tr!("新建任务", "新建任務", "New task"),
            ),
            Blocked::Magnet(url) => (
                tr!("已拦截磁力链接", "已攔截磁力連結", "Magnet link blocked"),
                url,
                tr!("新建磁力任务", "新建磁力任務", "New magnet task"),
            ),
        };
        let blocked = blocked.clone();
        bar()
            .child(div().flex_none().child(what))
            .child(
                widgets::mono(div())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(short(url.as_str()).to_owned()),
            )
            .child(
                Button::new("blocked", label, Kind::Text)
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pages.update(cx, |pages, cx| {
                            pages.act(id, |tab, cx| tab.take_blocked(cx), cx)
                        });
                        if let Blocked::Download(url) | Blocked::Magnet(url) = &blocked {
                            this.submit(url.to_string(), window, cx);
                        }
                    })),
            )
    }
}

/// 显示用的地址：不写 `https://`；`http://` 照写，用户看得出没有加密。
fn short(address: &str) -> &str {
    address.strip_prefix("https://").unwrap_or(address)
}

/// 网页上面的一条。
fn bar() -> Div {
    div()
        .flex_none()
        .min_h(px(BAR))
        .px(px(14.))
        .py(px(5.))
        .flex()
        .items_center()
        .gap(px(10.))
        .text_size(px(12.))
        .text_color(theme::ink_2())
        .bg(theme::alpha(theme::ink(), 0.06))
        .border_b_1()
        .border_color(theme::alpha(theme::ink(), 0.1))
}
