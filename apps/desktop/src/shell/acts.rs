//! 舞台操作一行里的按钮：写什么、点了做什么。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Window, div, px,
};
use hs_dlx_app::{Action, Answer, Status};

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
        match act {
            Act::Do(action, rank) => self.action(row, action, rank, cx).into_any_element(),
            Act::More(actions) => self.more(row, actions, cx),
            Act::Offload => Button::new("offload", "交给 PikPak 云离线", Kind::Secondary)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tasks.update(cx, |tasks, cx| tasks.offload(id, cx));
                }))
                .into_any_element(),
            Act::Start {
                label,
                detail,
                ready,
            } => Button::new("start", label, Kind::Primary)
                .size(Size::Large)
                .when_some(detail, |button, detail| button.detail(detail))
                .disabled(!ready)
                .on_click(cx.listener(move |this, _, _, cx| this.start_chosen(id, cx)))
                .into_any_element(),
            Act::OpenPage => Button::new("open-page", "打开网页", Kind::Text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tasks.update(cx, |tasks, cx| {
                        // 没成时原因已提示
                        let _chosen = tasks.choose(id, Answer::OpenPage, cx);
                    });
                }))
                .into_any_element(),
            Act::ShowPage => Button::new("show-page", "打开网页", Kind::Primary)
                .size(Size::Large)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.folded = None;
                    cx.notify();
                }))
                .into_any_element(),
        }
    }

    /// 「更多」，点开时其余操作列在它上方。
    fn more(&self, row: &Row, actions: Vec<Action>, cx: &Context<Self>) -> AnyElement {
        let id = row.task.id;
        let open = self.more == Some(id);
        div()
            .relative()
            .child(
                Button::new("more", "更多", Kind::Text).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.more = if open { None } else { Some(id) };
                        cx.notify();
                    },
                )),
            )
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
        // 没定下的任务没有本机数据，一次即删；别的要再点一次确认
        let confirm = row.task.spec.pending().is_none();
        let confirming = confirm && self.confirm_discard == Some(id);
        let (key, label) = match action {
            Action::PasteCurl => ("paste-curl", "粘贴 curl 并重试"),
            Action::EditHeaders if row.task.spec.headers.is_empty() => ("headers", "加请求头"),
            Action::EditHeaders => ("headers", "改请求头"),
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
            Action::LocalTorrent => ("local-torrent", "改用本机 BT"),
            Action::Pause => ("pause", "暂停"),
            Action::Stop => {
                detail = recorded();
                ("stop", "停止并写出")
            }
            Action::Discard if confirming => {
                kind = Kind::Warn;
                ("discard", "再点一次：删除已下的内容")
            }
            Action::Discard if row.task.status == Status::DiscardUnfinished => {
                ("discard", "再放弃一次")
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
        let link = row.task.spec.url.to_string();
        let saved = folder(&row.task.spec);
        let output = main_output(&row.task.spec).map(std::path::Path::to_path_buf);
        let shown = row
            .present
            .as_ref()
            .and_then(|present| present.shown.clone())
            .or_else(|| output.clone());
        let on_click = move |this: &mut Self,
                             _: &ClickEvent,
                             window: &mut Window,
                             cx: &mut Context<Self>| {
            this.more = None;
            match action {
                Action::PasteCurl => this.paste_curl(id, window, cx),
                Action::EditHeaders => this.edit_headers(id, window, cx),
                Action::WriteRecorded => this.write_recorded(id, cx),
                Action::SwitchToHls => this.switch_to_hls(id, cx),
                Action::SwitchToMatroska => this.switch_to_matroska(id, cx),
                Action::Resume => this.resume(id, cx),
                Action::OpenFolder => cx.open_with_system(&saved),
                Action::LogIn => this.log_in_pikpak(window, cx),
                Action::LocalTorrent => this.submit(link.clone(), window, cx),
                Action::Pause => this.tasks.read(cx).pause(id),
                Action::Stop => this.tasks.read(cx).stop(id),
                Action::Discard => this.discard(id, confirming || !confirm, cx),
                Action::Forget => this.tasks.update(cx, |tasks, cx| tasks.forget(id, cx)),
                Action::Seed => this.tasks.update(cx, |tasks, cx| tasks.seed(id, cx)),
                Action::StopSeeding => this
                    .tasks
                    .update(cx, |tasks, cx| tasks.stop_seeding(id, cx)),
                Action::Play => open(output.as_deref(), cx, |path, cx| cx.open_with_system(path)),
                Action::Reveal => open(shown.as_deref(), cx, |path, cx| cx.reveal_path(path)),
            }
            cx.notify();
        };
        button.on_click(cx.listener(on_click))
    }
}

/// 对完成的任务的输出做 `act`。
fn open(
    path: Option<&std::path::Path>,
    cx: &mut App,
    act: impl FnOnce(&std::path::Path, &mut App),
) {
    act(path.expect("完成的任务都有输出"), cx);
}
