//! 舞台操作一行里的按钮：写什么、点了做什么。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, px,
};
use hs_dlx_app::{Action, Answer, Status, TaskId};

use super::Shell;
use crate::stage::{Act, Rank};
use crate::tasks::{Amount, Row, folder, main_output, resume_label};
use crate::widgets::{Button, CONTAINER_RADIUS, Kind, Size};
use crate::{format, theme};

/// 在文件管理器里显示输出，各平台的叫法。
const REVEAL: &str = if cfg!(target_os = "macos") {
    "在访达中显示"
} else if cfg!(target_os = "windows") {
    "在资源管理器中显示"
} else {
    "在文件夹中显示"
};

impl Shell {
    /// 操作一行里的一个按钮。
    pub(super) fn act(&self, row: &Row, act: Act, cx: &Context<Self>) -> AnyElement {
        let id = row.task.id;
        let button = match &act {
            Act::Do(action, rank) => {
                return self.action(row, *action, *rank, cx).into_any_element();
            }
            Act::More(actions) => return self.more(row, actions.clone(), cx),
            Act::Offload => Button::new("offload", "交给 PikPak 云离线", Kind::Secondary),
            Act::Start {
                label,
                detail,
                ready,
            } => Button::new("start", label.clone(), Kind::Primary)
                .size(Size::Large)
                .when_some(detail.clone(), |button, detail| button.detail(detail))
                .disabled(!ready),
            Act::SkipInstall => Button::new("skip-install", "不安装", Kind::Secondary),
            Act::OpenPage => Button::new("open-page", "打开网页", Kind::Text),
            Act::ShowPage => Button::new("show-page", "打开网页", Kind::Primary).size(Size::Large),
            Act::SkipLogin => Button::new("skip-login", "不登录", Kind::Text),
        };
        button
            .on_click(cx.listener(move |this, _, window, cx| this.run(id, act.clone(), window, cx)))
            .into_any_element()
    }

    /// 做任务 `id` 舞台上的一个操作：点了按钮，或按了键（见 keys）。
    pub(super) fn run(
        &mut self,
        id: TaskId,
        act: Act,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match act {
            Act::Do(action, _) => self.perform(id, action, window, cx),
            Act::More(_) => {
                self.more = if self.more == Some(id) {
                    None
                } else {
                    Some(id)
                }
            }
            Act::Offload => self.tasks.update(cx, |tasks, cx| tasks.offload(id, cx)),
            Act::Start { .. } => self.start_chosen(id, cx),
            Act::SkipInstall => self.tasks.update(cx, |tasks, cx| {
                // 没成时原因已提示
                let _chosen = tasks.choose(id, Answer::SkipInstall, cx);
            }),
            Act::OpenPage => self.tasks.update(cx, |tasks, cx| {
                // 没成时原因已提示
                let _chosen = tasks.choose(id, Answer::OpenPage, cx);
            }),
            Act::ShowPage => self.folded = None,
            Act::SkipLogin => self.tasks.update(cx, |tasks, cx| {
                // 没成时原因已提示
                let _chosen = tasks.choose(id, Answer::SkipLogin, cx);
            }),
        }
        cx.notify();
    }

    /// 「更多」，点开时其余操作列在它上方。
    fn more(&self, row: &Row, actions: Vec<Action>, cx: &Context<Self>) -> AnyElement {
        let id = row.task.id;
        let open = self.more == Some(id);
        let toggle = Act::More(actions.clone());
        div()
            .relative()
            .child(Button::new("more", "更多", Kind::Text).on_click(
                cx.listener(move |this, _, window, cx| this.run(id, toggle.clone(), window, cx)),
            ))
            .when(open, |more| {
                more.child(
                    div()
                        .id("more-actions")
                        .occlude()
                        .absolute()
                        .right_0()
                        .bottom(px(44.))
                        .p(px(8.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .rounded(px(CONTAINER_RADIUS))
                        .bg(theme::bg())
                        .border_1()
                        .border_color(theme::outline())
                        .children(
                            actions
                                .into_iter()
                                .map(|action| self.action(row, action, Rank::Minor, cx)),
                        ),
                )
            })
            .into_any_element()
    }

    /// 服务排定的一个操作（[`hs_dlx_app::plan`]）。
    fn action(&self, row: &Row, action: Action, rank: Rank, cx: &Context<Self>) -> Button {
        let id = row.task.id;
        let failed = matches!(row.task.status, Status::Failed(_));
        let recorded = || {
            // 不知道已录多久（任务目录读不出、还没报进度）时不写
            Amount::of(row).map(|amount| format!("已录 {}", format::clock(amount.duration)))
        };
        let mut detail = None;
        let mut kind = match rank {
            Rank::Primary if failed => Kind::Warn,
            Rank::Primary => Kind::Primary,
            Rank::Secondary => Kind::Secondary,
            Rank::Minor => Kind::Text,
        };
        let confirming = needs_confirm(row) && self.confirm_discard == Some(id);
        let (key, label) = match action {
            Action::PasteCurl => ("paste-curl", "粘贴 curl 并重试"),
            Action::EditHeaders if row.task.spec.headers.is_empty() => ("headers", "添加请求头"),
            Action::EditHeaders => ("headers", "修改请求头"),
            Action::WriteRecorded => {
                detail = recorded();
                ("write-recorded", "写出已录的内容")
            }
            Action::SwitchToHls => ("switch-hls", "改存本地 HLS"),
            Action::SwitchToMatroska => ("switch-mkv", "改用 MKV"),
            Action::Resume if matches!(row.task.status, Status::Waiting(_)) => {
                ("resume", "重新检测")
            }
            Action::Resume => ("resume", resume_label(failed, row.task.write_only)),
            Action::OpenFolder => ("open-folder", "打开保存目录"),
            Action::LogIn => ("log-in", "重新登录 PikPak"),
            Action::OpenPage => ("open-login", "在网页中登录"),
            Action::LocalTorrent => ("local-torrent", "改用本机 BT"),
            Action::Pause if row.logging_in() => ("pause", "取消登录"),
            Action::Pause => ("pause", "暂停"),
            Action::Stop => {
                detail = recorded();
                ("stop", "停止并写出")
            }
            Action::Discard if confirming => {
                kind = Kind::Warn;
                ("discard", "再次点击以删除已下载的内容")
            }
            Action::Discard if row.task.status == Status::DiscardUnfinished => {
                ("discard", "再次放弃")
            }
            Action::Discard => ("discard", "放弃任务"),
            Action::Forget => ("forget", "从列表移除"),
            Action::Seed => ("seed", "做种"),
            Action::StopSeeding => ("stop-seeding", "停止做种"),
            Action::Play => ("play", "播放"),
            Action::Reveal => ("reveal", REVEAL),
        };
        let button = Button::new(key, label, kind)
            .when(rank == Rank::Primary, |button| button.size(Size::Large))
            .when_some(detail, |button, detail| button.detail(detail))
            .when(action == Action::Stop, |button| button.fill(theme::live()));
        button
            .on_click(cx.listener(move |this, _, window, cx| this.perform(id, action, window, cx)))
    }

    /// 对任务 `id` 做服务排定的一个操作；它已不在了时什么也不做。
    fn perform(&mut self, id: TaskId, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.more = None;
        cx.notify();
        let Some(row) = self.tasks.read(cx).row(id) else {
            return;
        };
        let spec = &row.task.spec;
        match action {
            Action::PasteCurl => self.paste_curl(id, window, cx),
            Action::EditHeaders => self.edit_headers(id, window, cx),
            Action::WriteRecorded => self.write_recorded(id, cx),
            Action::SwitchToHls => self.switch_to_hls(id, cx),
            Action::SwitchToMatroska => self.switch_to_matroska(id, cx),
            Action::Resume => self.resume(id, cx),
            Action::OpenFolder => cx.open_with_system(&folder(spec)),
            Action::LogIn => self.log_in_pikpak(window, cx),
            Action::OpenPage => self.tasks.update(cx, |tasks, cx| tasks.open_page(id, cx)),
            Action::LocalTorrent => self.submit(spec.url.to_string(), window, cx),
            Action::Pause => self.tasks.read(cx).pause(id),
            Action::Stop => self.tasks.read(cx).stop(id),
            Action::Discard => {
                let confirmed = !needs_confirm(row) || self.confirm_discard == Some(id);
                self.discard(id, confirmed, cx);
            }
            Action::Forget => self.tasks.update(cx, |tasks, cx| tasks.forget(id, cx)),
            Action::Seed => self.tasks.update(cx, |tasks, cx| tasks.seed(id, cx)),
            Action::StopSeeding => self
                .tasks
                .update(cx, |tasks, cx| tasks.stop_seeding(id, cx)),
            Action::Play => {
                let output = main_output(spec).expect("完成的任务都有输出").to_path_buf();
                cx.open_with_system(&output);
            }
            Action::Reveal => {
                let shown = row
                    .present
                    .as_ref()
                    .and_then(|present| present.shown.clone());
                let path = shown.unwrap_or_else(|| {
                    main_output(spec).expect("完成的任务都有输出").to_path_buf()
                });
                cx.reveal_path(&path);
            }
        }
    }
}

/// 放弃任务 `row` 要不要再确认一次：没定下的任务没有本机数据，不用。
fn needs_confirm(row: &Row) -> bool {
    row.task.spec.pending().is_none()
}
