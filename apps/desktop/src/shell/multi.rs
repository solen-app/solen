//! 多选舞台（双栏，稿 Q3）与单栏底部多选操作栏（稿 N1）。

use std::time::{Duration, Instant};

use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, ParentElement as _, Stateful, Styled as _,
    div, point, px,
};
use solen_app::{Action, BatchId, Kind, Situation, Status, TaskId, plan};
use solen_scene::Mode;

use super::skeleton::Layout;
use super::{Popover, Shell};
use crate::stage;
use crate::tasks::{Amount, FileAmount, Row};
use crate::ui::TITLE_HEIGHT;
use crate::widgets::{
    self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind as ButtonKind, Size, Stat,
};
use crate::{format, theme};

/// 多选集合的汇总统计。
pub(super) struct MultiSummary {
    pub ids: Vec<TaskId>,
    pub downloading: usize,
    pub recording: usize,
    pub preparing: usize,
    pub queued: usize,
    pub paused: usize,
    pub failed: usize,
    pub done: usize,
    pub waiting: usize,
    pub pausable: usize,
    pub paused_resumable: usize,
    pub failed_retryable: usize,
    pub limitable: usize,
    pub copyable_links: usize,
    pub redownloadable: usize,
    pub total_size: u64,
    pub unknown: usize,
    pub downloaded: u64,
    pub speed: f64,
    pub remaining: Option<Duration>,
    pub overall_mode: Mode,
}

pub(super) fn loses_progress(row: &Row) -> bool {
    row.task.status == Status::Running && row.task.spec.file().is_some() && !row.resumable()
}

pub(super) enum PendingBulk {
    Tasks {
        action: Action,
        ids: Vec<TaskId>,
    },
    /// 仅列出可能丢失内容的任务。执行时仍由服务一次暂停整个批次，避免队列补位。
    PauseBatch {
        batch_id: BatchId,
        ids: Vec<TaskId>,
    },
}

pub(super) fn row_plan(row: &Row) -> solen_app::Plan {
    plan(
        &row.task,
        Situation {
            recording: row.recording(),
            offered: row.preparation.is_some(),
            logging_in: row.logging_in(),
            pages: true,
            plugin_installable: false,
            site_cookie_extension: false,
            done_target: solen_app::DoneTarget::Auto,
        },
    )
}

/// 只对有实际下载速度和剩余字节数的传输估时。
pub(super) fn row_eta(row: &Row, now: Instant) -> Option<Duration> {
    if row.task.status != Status::Running || row.recording() || row.written_share().is_some() {
        return None;
    }
    let amount = FileAmount::of(row)?;
    let bytes = amount.total?.checked_sub(amount.bytes)?;
    let rate = row.rate.bytes_per_second(now);
    if bytes == 0 || rate <= 0. {
        return None;
    }
    Duration::try_from_secs_f64(bytes as f64 / rate).ok()
}

impl Shell {
    pub(super) fn multi_summary(&self, cx: &Context<Self>) -> MultiSummary {
        let ids = self.list.read(cx).multi_selected();
        let tasks = self.tasks.read(cx);
        let now = tasks.rate_at();
        let mut s = MultiSummary {
            ids: ids.clone(),
            downloading: 0,
            recording: 0,
            preparing: 0,
            queued: 0,
            paused: 0,
            failed: 0,
            done: 0,
            waiting: 0,
            pausable: 0,
            paused_resumable: 0,
            failed_retryable: 0,
            limitable: 0,
            copyable_links: 0,
            redownloadable: 0,
            total_size: 0,
            unknown: 0,
            downloaded: 0,
            speed: 0.0,
            remaining: Some(Duration::ZERO),
            overall_mode: Mode::Paused { progress: 0.0 },
        };
        let mut shares = Vec::new();
        for id in &ids {
            let Some(row) = tasks.row(*id) else {
                continue;
            };
            let actions = row_plan(row).actions;
            if !row.task.spec.is_live() && !row.recording() && actions.contains(&Action::Pause) {
                s.pausable += 1;
            }
            match row.task.status {
                Status::Running => {
                    if row.recording() {
                        s.recording += 1;
                    } else {
                        s.downloading += 1;
                    }
                    s.speed += row.rate.bytes_per_second(now);
                    if let Some(sh) = row.progress_share() {
                        shares.push(sh);
                    }
                }
                Status::Preparing => {
                    s.preparing += 1;
                }
                Status::Queued => {
                    s.queued += 1;
                }
                Status::Paused => {
                    s.paused += 1;
                    if actions.contains(&Action::Resume) {
                        s.paused_resumable += 1;
                    }
                }
                Status::Failed(_) => {
                    s.failed += 1;
                    if actions.contains(&Action::Resume) {
                        s.failed_retryable += 1;
                    }
                }
                Status::Waiting(_) | Status::DiscardUnfinished => {
                    s.waiting += 1;
                }
                Status::Done => {
                    s.done += 1;
                }
            }
            if !row.task.spec.is_live()
                && !matches!(row.task.status, Status::Done)
                && row.task.spec.pending().is_none()
            {
                s.limitable += 1;
            }
            if row.task.spec.copyable_download_url().is_some() {
                s.copyable_links += 1;
            }
            if row.idle() && !row.logging_in() && row.task.can_redownload() {
                s.redownloadable += 1;
            }
            if let Some(res) = &row.task.result {
                s.downloaded += res.bytes;
                s.total_size += res.bytes;
                continue;
            }
            let file = FileAmount::of(row);
            let bytes = file
                .as_ref()
                .map(|a| a.bytes)
                .or_else(|| Amount::of(row).map(|a| a.bytes))
                .unwrap_or(0);
            s.downloaded += bytes;
            let Some(total) = file.and_then(|a| a.total) else {
                s.unknown += 1;
                s.remaining = None;
                continue;
            };
            s.total_size += total;
            let eta = row_eta(row, now);
            s.remaining = s.remaining.zip(eta).map(|(a, b)| a.max(b));
        }
        s.remaining = s.remaining.filter(|eta| !eta.is_zero());
        let avg = if !shares.is_empty() {
            shares.iter().sum::<f32>() / shares.len() as f32
        } else if s.total_size > 0 && s.unknown == 0 {
            (s.downloaded as f64 / s.total_size as f64).min(1.0) as f32
        } else {
            0.0
        };
        let active = s.downloading + s.recording + s.preparing;
        s.overall_mode = if active > 0 {
            Mode::Downloading {
                progress: avg,
                speed: s.speed,
            }
        } else if s.queued > 0 {
            Mode::Queued { progress: avg }
        } else if s.failed > 0 || s.waiting > 0 {
            Mode::Failed {
                progress: (avg > 0.0).then_some(avg),
            }
        } else if s.done == ids.len() && !ids.is_empty() {
            Mode::Done
        } else {
            Mode::Paused { progress: avg }
        };
        s
    }

    /// 双栏多选舞台（稿 Q3）：列表为主的版式。
    pub(super) fn render_multi_stage(
        &self,
        layout: Layout,
        now: Instant,
        cx: &Context<Self>,
    ) -> Div {
        let summary = self.multi_summary(cx);
        let count = summary.ids.len();
        let subtitle = multi_subtitle(&summary);

        let mini_radius = 28.;
        let top_y = TITLE_HEIGHT + 46.;
        let disc_center = point(px(layout.left + mini_radius), px(top_y + mini_radius));
        let disc = stage::disc(disc_center, mini_radius, summary.overall_mode, div(), cx);

        let size_label = if summary.unknown > 0 {
            tr!("已知大小", "已知大小", "Known size")
        } else {
            tr!("合计大小", "合計大小", "Total size")
        };
        let stats_row = widgets::stats(
            vec![
                if summary.total_size > 0 {
                    let (n, u) = stage_split_bytes(summary.total_size);
                    Stat::new(size_label, n).unit(u)
                } else {
                    Stat::new(size_label, "—")
                },
                if summary.downloaded > 0 {
                    let (n, u) = stage_split_bytes(summary.downloaded);
                    Stat::new(tr!("已下", "已下", "Downloaded"), n).unit(u)
                } else {
                    Stat::new(tr!("已下", "已下", "Downloaded"), "—")
                },
                if summary.speed > 0.0 {
                    let (n, u) = stage_split_bytes(summary.speed as u64);
                    Stat::new(tr!("合计速度", "合計速度", "Total speed"), n).unit(format!("{u}/s"))
                } else {
                    Stat::new(tr!("合计速度", "合計速度", "Total speed"), "—")
                },
                Stat::new(
                    tr!("剩余", "剩餘", "Time left"),
                    summary
                        .remaining
                        .map_or_else(|| "—".to_owned(), format::duration),
                ),
            ],
            4,
        );

        let tasks = self.tasks.read(cx);
        let table_rows: Vec<Div> = summary
            .ids
            .iter()
            .filter_map(|id| tasks.row(*id))
            .map(|row| {
                let rank = (row.task.status == Status::Queued)
                    .then(|| tasks.queue_rank(row.task.id).unwrap_or(1));
                multi_table_row(row, rank, now)
            })
            .collect();

        // 左侧不适用提示（列出所有与右侧显示按钮对应的跳过项）
        let mut hints = Vec::new();
        if summary.paused_resumable > 0 && summary.paused_resumable < count {
            hints.push(tr_format!(
                "「继续」对 {} 项不适用",
                "「繼續」對 {} 項不適用",
                "Resume skipped for {} items",
                count - summary.paused_resumable
            ));
        }
        if summary.pausable > 0 && summary.pausable < count {
            hints.push(tr_format!(
                "「暂停」对 {} 项不适用",
                "「暫停」對 {} 項不適用",
                "Pause skipped for {} items",
                count - summary.pausable
            ));
        }
        if summary.failed_retryable > 0 && summary.failed_retryable < count {
            hints.push(tr_format!(
                "「重试失败项」对 {} 项不适用",
                "「重試失敗項」對 {} 項不適用",
                "Retry skipped for {} items",
                count - summary.failed_retryable
            ));
        }
        let hint_text = (!hints.is_empty()).then(|| hints.join(" · "));

        let remove_btn = self.removal_buttons(cx);
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(self.back_to_home_button(layout.left, TITLE_HEIGHT + 12., cx))
            .child(disc)
            .child(
                div()
                    .absolute()
                    .left(px(layout.left))
                    .right(px(layout.margin()))
                    .top(px(top_y))
                    .bottom(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    // 标题行（避开左侧小圆盘）
                    .child(
                        div()
                            .h(px(mini_radius * 2.))
                            .pl(px(mini_radius * 2. + 16.))
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr_format!(
                                        "已选 {count} 个任务",
                                        "已選 {count} 個任務",
                                        "{count} tasks selected"
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme::ink_2())
                                    .child(subtitle),
                            ),
                    )
                    // 读数一行
                    .child(stats_row)
                    // 明细表
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::sunken())
                            .child(
                                div()
                                    .h(px(34.))
                                    .px(px(14.))
                                    .flex()
                                    .items_center()
                                    .gap(px(12.))
                                    .border_b_1()
                                    .border_color(theme::rule())
                                    .text_size(px(11.5))
                                    .text_color(theme::ink_3())
                                    .child(div().w(px(18.)).flex_none())
                                    .child(div().flex_1().child(tr!("名称", "名稱", "Name")))
                                    .child(div().w(px(150.)).child(tr!("状态", "狀態", "Status")))
                                    .child(
                                        div()
                                            .w(px(110.))
                                            .text_right()
                                            .child(tr!("大小", "大小", "Size")),
                                    ),
                            )
                            .child(
                                div()
                                    .id("multi-table")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .children(table_rows),
                            ),
                    )
                    // 分隔线
                    .child(div().flex_none().h(px(1.)).bg(theme::rule()))
                    // 底部操作栏
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(16.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(theme::ink_3())
                                    .children(hint_text),
                            )
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .flex_wrap()
                                    .justify_end()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(remove_btn)
                                    .when(summary.copyable_links > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-copy-links",
                                                tr!(
                                                    "复制下载链接",
                                                    "複製下載連結",
                                                    "Copy download links"
                                                ),
                                                ButtonKind::Text,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.multi_copy_links(cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(summary.redownloadable > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-redownload",
                                                tr!("重新下载", "重新下載", "Redownload"),
                                                ButtonKind::Text,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.multi_redownload(window, cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(summary.limitable > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-limit",
                                                tr!("限速", "限速", "Limit"),
                                                ButtonKind::Text,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.open_multi_speed_popover(window, cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(summary.pausable > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-pause",
                                                tr!("暂停", "暫停", "Pause"),
                                                ButtonKind::Secondary,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.multi_pause(window, cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(summary.paused_resumable > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-resume",
                                                tr!("继续", "繼續", "Resume"),
                                                ButtonKind::Secondary,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.multi_resume(cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(summary.queued > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-front",
                                                tr!("移到最前", "移到最前", "Move to front"),
                                                ButtonKind::Secondary,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.multi_move_to_front(cx);
                                                }),
                                            ),
                                        )
                                    })
                                    .when(summary.failed_retryable > 0, |bar| {
                                        bar.child(
                                            Button::new(
                                                "multi-retry",
                                                tr_format!(
                                                    "重试失败项 · {}",
                                                    "重試失敗項 · {}",
                                                    "Retry failed · {}",
                                                    summary.failed_retryable
                                                ),
                                                ButtonKind::Primary,
                                            )
                                            .size(Size::Large)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.multi_retry_failed(cx);
                                                }),
                                            ),
                                        )
                                    }),
                            ),
                    ),
            )
    }

    /// 窄窗单栏底部多选操作栏（稿 N1，高 56，圆角 16）。
    pub(super) fn render_single_multi_bar(&self, cx: &Context<Self>) -> Stateful<Div> {
        let summary = self.multi_summary(cx);
        let count = summary.ids.len();
        let has_more = summary.queued > 0
            || summary.failed_retryable > 0
            || summary.limitable > 0
            || summary.copyable_links > 0
            || summary.redownloadable > 0;
        div()
            .id("single-multi-bar")
            .occlude()
            .absolute()
            .left(px(16.))
            .right(px(16.))
            .bottom(px(16.))
            .h(px(56.))
            .pl(px(16.))
            .pr(px(10.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(tr_format!(
                        "已选 {count} 个",
                        "已選 {count} 個",
                        "{count} selected"
                    )),
            )
            .when(summary.pausable > 0, |bar| {
                bar.child(
                    Button::new(
                        "s-multi-pause",
                        tr!("暂停", "暫停", "Pause"),
                        ButtonKind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| this.multi_pause(window, cx))),
                )
            })
            .when(summary.paused_resumable > 0, |bar| {
                bar.child(
                    Button::new(
                        "s-multi-resume",
                        tr!("继续", "繼續", "Resume"),
                        ButtonKind::Text,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| this.multi_resume(cx))),
                )
            })
            .child(self.removal_buttons(cx))
            .when(has_more, |bar| {
                bar.child(
                    Button::new(
                        "s-multi-more",
                        tr!("更多 ▾", "更多 ▾", "More ▾"),
                        ButtonKind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_popover(Popover::MultiMore, cx);
                    })),
                )
            })
    }

    fn multi_pause(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        let ids = self.targets(Action::Pause, cx);
        self.pause_group(ids, window, cx);
    }

    pub(super) fn pause_group(
        &mut self,
        mut ids: Vec<TaskId>,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let tasks = self.tasks.read(cx);
        ids.sort_by_key(|id| {
            tasks
                .row(*id)
                .is_none_or(|r| r.task.status != Status::Queued)
        });
        if ids
            .iter()
            .filter_map(|id| tasks.row(*id))
            .any(loses_progress)
        {
            self.confirm_bulk = Some(PendingBulk::Tasks {
                action: Action::Pause,
                ids,
            });
            self.question_focus.focus(window, cx);
        } else {
            for id in ids {
                tasks.pause(id);
            }
        }
        cx.notify();
    }

    fn batch_pause_risks(&self, batch_id: BatchId, cx: &Context<Self>) -> Vec<TaskId> {
        self.tasks
            .read(cx)
            .rows()
            .iter()
            .filter(|row| {
                row.task.batch_id == Some(batch_id)
                    && (loses_progress(row)
                        || (row.task.status == Status::Running && row.recording()))
            })
            .map(|row| row.task.id)
            .collect()
    }

    pub(super) fn request_batch_pause(
        &mut self,
        batch_id: BatchId,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let ids = self.batch_pause_risks(batch_id, cx);
        if ids.is_empty() {
            self.tasks
                .update(cx, |tasks, cx| tasks.pause_batch(batch_id, cx));
        } else {
            self.confirm_bulk = Some(PendingBulk::PauseBatch { batch_id, ids });
            self.question_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn still_valid(&self, request: &PendingBulk, cx: &Context<Self>) -> bool {
        match request {
            PendingBulk::PauseBatch { batch_id, ids } => {
                self.list.read(cx).selected_batch() == Some(*batch_id)
                    && self.batch_pause_risks(*batch_id, cx) == *ids
            }
            PendingBulk::Tasks {
                action: Action::Pause,
                ids,
            } => {
                let tasks = self.tasks.read(cx);
                ids.iter().all(|id| {
                    tasks.row(*id).is_some_and(|row| {
                        row.idle()
                            && row_plan(row).actions.contains(&Action::Pause)
                            && !row.task.spec.is_live()
                            && !row.recording()
                    })
                })
            }
            PendingBulk::Tasks { action, ids } => self.targets(*action, cx) == *ids,
        }
    }

    pub(super) fn multi_resume(&mut self, cx: &mut Context<Self>) {
        let ids = self.list.read(cx).multi_selected();
        self.tasks.update(cx, |tasks, cx| {
            for id in ids {
                if tasks.row(id).is_some_and(|row| {
                    row.task.status == Status::Paused
                        && row_plan(row).actions.contains(&Action::Resume)
                }) {
                    let _ = tasks.resume(id, cx);
                }
            }
        });
        cx.notify();
    }

    pub(super) fn multi_retry_failed(&mut self, cx: &mut Context<Self>) {
        let ids = self.list.read(cx).multi_selected();
        self.tasks.update(cx, |tasks, cx| {
            for id in ids {
                if tasks.row(id).is_some_and(|row| {
                    matches!(row.task.status, Status::Failed(_))
                        && row_plan(row).actions.contains(&Action::Resume)
                }) {
                    let _ = tasks.resume(id, cx);
                }
            }
        });
        cx.notify();
    }

    pub(super) fn multi_copy_links(&mut self, cx: &mut Context<Self>) {
        let ids = self.list.read(cx).multi_selected();
        let links: Vec<String> = {
            let tasks = self.tasks.read(cx);
            ids.into_iter()
                .filter_map(|id| tasks.row(id)?.task.spec.copyable_download_url())
                .collect()
        };
        let count = links.len();
        if count == 0 {
            return;
        }
        crate::clipboard::write_text(links.join("\n"), cx);
        let notice = if count == 1 {
            tr!("已复制下载链接", "已複製下載連結", "Download link copied").to_owned()
        } else {
            tr_format!(
                "已复制 {count} 条下载链接",
                "已複製 {count} 條下載連結",
                "Copied {count} download links"
            )
        };
        self.tell(notice, cx);
        cx.notify();
    }

    pub(super) fn multi_redownload(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.list.read(cx).multi_selected();
        let targets = self
            .tasks
            .update(cx, |tasks, cx| tasks.reserve_redownload(&selected, cx));
        if targets.is_empty() {
            return;
        }
        let tasks_entity = self.tasks.clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut created = Vec::new();
            let mut failed = 0usize;
            let mut first_error: Option<String> = None;
            for (idx, &id) in targets.iter().enumerate() {
                let rx = match this.update(cx, |this, cx| {
                    this.tasks
                        .update(cx, |tasks, cx| tasks.redownload_reserved(id, cx))
                }) {
                    Ok(Ok(rx)) => rx,
                    Ok(Err(err)) => {
                        failed += 1;
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                        continue;
                    }
                    Err(_) => {
                        tasks_entity.update(cx, |tasks, cx| {
                            tasks.release_redownload(&targets[idx..], cx);
                        });
                        return;
                    }
                };
                match rx.await {
                    Ok(Ok(new_id)) => created.push(new_id),
                    Ok(Err(err)) => {
                        failed += 1;
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                    Err(_) => {
                        failed += 1;
                    }
                }
            }
            let _closed = this.update_in(cx, |this, _, cx| {
                let ok = created.len();
                if ok == 1 && failed == 0 {
                    this.return_to_batch = None;
                    this.select(created[0], super::By::Paste, cx);
                    this.tell(
                        tr!("已开始重新下载", "已開始重新下載", "Started redownloading").to_owned(),
                        cx,
                    );
                } else if ok > 0 && failed == 0 {
                    this.tell(
                        tr_format!(
                            "已重新开始下载 {ok} 个任务",
                            "已重新開始下載 {ok} 個任務",
                            "Started redownloading {ok} tasks"
                        ),
                        cx,
                    );
                } else if ok > 0 {
                    this.tell(
                        tr_format!(
                            "已重新开始下载 {ok} 个任务，{failed} 个失败",
                            "已重新開始下載 {ok} 個任務，{failed} 個失敗",
                            "Started redownloading {ok} tasks, {failed} failed"
                        ),
                        cx,
                    );
                } else if let Some(err) = first_error {
                    this.tell(err, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn multi_move_to_front(&mut self, cx: &mut Context<Self>) {
        let ids = self.list.read(cx).multi_selected();
        // 逆序移到最前，保持选中项之间的原有相对顺序
        self.tasks.update(cx, |tasks, cx| {
            for id in ids.into_iter().rev() {
                if tasks
                    .row(id)
                    .is_some_and(|r| r.task.status == Status::Queued)
                {
                    tasks.move_to_front(id, cx);
                }
            }
        });
        cx.notify();
    }

    fn targets(&self, action: Action, cx: &Context<Self>) -> Vec<TaskId> {
        let tasks = self.tasks.read(cx);
        self.list
            .read(cx)
            .multi_selected()
            .into_iter()
            .filter(|id| {
                tasks.row(*id).is_some_and(|row| {
                    row.idle()
                        && (action != Action::Pause
                            || (!row.task.spec.is_live() && !row.recording()))
                        && row_plan(row).actions.contains(&action)
                })
            })
            .collect()
    }

    fn removal_buttons(&self, cx: &Context<Self>) -> Div {
        let mut buttons = div().flex().items_center().gap(px(4.));
        for (action, key) in [
            (Action::Forget, "multi-forget"),
            (Action::DeleteFiles, "multi-delete-files"),
            (Action::Discard, "multi-discard"),
        ] {
            let ids = self.targets(action, cx);
            let n = ids.len();
            if n == 0 {
                continue;
            }
            let label = match action {
                Action::Forget => tr_format!(
                    "移除 {n} 条记录…",
                    "移除 {n} 筆紀錄…",
                    "Remove records ({n})…"
                ),
                Action::DeleteFiles => tr_format!(
                    "连同文件删除 {n} 项…",
                    "連同檔案刪除 {n} 項…",
                    "Delete with files ({n})…"
                ),
                _ => tr_format!("放弃 {n} 项…", "放棄 {n} 項…", "Discard ({n})…"),
            };
            buttons = buttons.child(
                Button::new(key, label, ButtonKind::Text)
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.targets(action, cx) == ids {
                            this.confirm_bulk = Some(PendingBulk::Tasks {
                                action,
                                ids: ids.clone(),
                            });
                            this.question_focus.focus(window, cx);
                        }
                        cx.notify();
                    })),
            );
        }
        buttons
    }

    pub(super) fn bulk_panel(&self, width: f32, height: f32, cx: &Context<Self>) -> Option<Div> {
        let r = self.confirm_bulk.as_ref()?;
        if self.question.is_some() {
            return None;
        }
        let tasks = self.tasks.read(cx);
        let (action, ids) = match r {
            PendingBulk::Tasks { action, ids } => (*action, ids),
            PendingBulk::PauseBatch { ids, .. } => (Action::Pause, ids),
        };
        let discard = action == Action::Discard;
        let delete_files = action == Action::DeleteFiles;
        let unchanged = self.still_valid(r, cx);
        let n = ids.len();
        let pausing = action == Action::Pause;
        let batch = matches!(r, PendingBulk::PauseBatch { .. });
        let title = if batch {
            let live = ids
                .iter()
                .filter_map(|id| tasks.row(*id))
                .any(Row::recording);
            let files = ids
                .iter()
                .filter_map(|id| tasks.row(*id))
                .any(loses_progress);
            match (live, files) {
                (true, true) => tr!(
                    "暂停整批？直播可能缺片，以下文件需要从头下载",
                    "暫停整批？直播可能缺片，以下檔案需要從頭下載",
                    "Pause the entire batch? Recordings may have gaps and these files will restart."
                ),
                (true, false) => tr!(
                    "暂停整批？暂停期间的直播内容可能无法补录",
                    "暫停整批？暫停期間的直播內容可能無法補錄",
                    "Pause the entire batch? Live footage missed during the pause may be lost."
                ),
                (false, true) => tr!(
                    "暂停整批？以下文件不支持续传，将从头下载",
                    "暫停整批？以下檔案不支援續傳，將從頭下載",
                    "Pause the entire batch? These files will restart from the beginning."
                ),
                (false, false) => tr!("暂停整批？", "暫停整批？", "Pause the entire batch?"),
            }
            .to_owned()
        } else if pausing && n == 1 {
            tr!(
                "暂停下载？此文件不支持续传，将从头下载",
                "暫停下載？此檔案不支援續傳，將從頭下載",
                "Pause download? This file will restart from the beginning."
            )
            .to_owned()
        } else if pausing {
            tr_format!(
                "暂停 {n} 个任务？以下文件不支持续传，将从头下载",
                "暫停 {n} 個任務？以下檔案不支援續傳，將從頭下載",
                "Pause {n} tasks? These files will restart from the beginning."
            )
        } else if discard {
            tr_format!(
                "放弃 {n} 个任务并清除已下载内容？",
                "放棄 {n} 個任務並清除已下載內容？",
                "Discard {n} tasks and delete partial downloads?"
            )
        } else if delete_files {
            tr_format!(
                "删除 {n} 条记录及对应本地文件？",
                "刪除 {n} 筆紀錄及對應本地檔案？",
                "Delete {n} records and their local files?"
            )
        } else {
            tr_format!(
                "移除 {n} 条记录并保留文件？",
                "移除 {n} 筆紀錄並保留檔案？",
                "Remove {n} records and keep the files?"
            )
        };
        let rows = ids
            .iter()
            .filter_map(|id| tasks.row(*id))
            .filter(|row| !pausing || batch || loses_progress(row))
            .map(|row| multi_table_row(row, tasks.queue_rank(row.task.id), tasks.rate_at()));
        let action = if pausing {
            tr!("仍然暂停", "仍然暫停", "Pause anyway")
        } else if discard {
            tr!("放弃并删除", "放棄並刪除", "Discard and delete")
        } else if delete_files {
            tr!(
                "删除文件与记录",
                "刪除檔案與紀錄",
                "Delete files and records"
            )
        } else {
            tr!("仅移除记录", "僅移除紀錄", "Remove records")
        };
        let panel = div()
            .w(px(680_f32.min(width - 32.)))
            .max_h(px(height - TITLE_HEIGHT - 24.))
            .p(px(22.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .rounded(px(CONTAINER_RADIUS))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::outline())
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .id("removal-items")
                    .min_h_0()
                    .max_h(px(height * 0.5))
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .when(!unchanged, |d| {
                d.child(widgets::note(
                    tr!(
                        "任务已变化，请重新选择",
                        "任務已變更，請重新選擇",
                        "Tasks changed. Select them again."
                    ),
                    true,
                ))
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        Button::new(
                            "remove-cancel",
                            tr!("取消", "取消", "Cancel"),
                            ButtonKind::Secondary,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_bulk = None;
                            this.focus.focus(window, cx);
                            cx.notify();
                        })),
                    )
                    .when(unchanged, |d| {
                        d.child(
                            Button::new("remove-yes", action, ButtonKind::Warn).on_click(
                                cx.listener(|this, _, window, cx| {
                                    if this.confirm_group(cx) {
                                        this.focus.focus(window, cx);
                                    }
                                }),
                            ),
                        )
                    }),
            );
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(theme::alpha(gpui_kit::black(), 0.62))
                .child(
                    div()
                        .id("remove-panel")
                        .occlude()
                        .absolute()
                        .top(px(TITLE_HEIGHT))
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(panel)
                        .focus_trap("remove-trap", &self.question_focus),
                ),
        )
    }

    fn confirm_group(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(r) = self.confirm_bulk.as_ref() else {
            return false;
        };
        if !self.still_valid(r, cx) {
            cx.notify();
            return false;
        }
        let Some(r) = self.confirm_bulk.take() else {
            return false;
        };
        match r {
            PendingBulk::PauseBatch { batch_id, .. } => {
                self.tasks
                    .update(cx, |tasks, cx| tasks.pause_batch(batch_id, cx));
            }
            PendingBulk::Tasks { action, ids } => {
                self.tasks.update(cx, |tasks, cx| {
                    for id in ids {
                        match action {
                            Action::Forget => tasks.forget(id, cx),
                            Action::DeleteFiles => tasks.delete_files(id, cx),
                            Action::Pause => tasks.pause(id),
                            Action::Discard => tasks.discard(id),
                            _ => unreachable!("批量确认只支持暂停、移除记录、删除文件或放弃任务"),
                        }
                    }
                });
                if action != Action::Pause {
                    self.list.update(cx, |list, cx| list.clear_multi(cx));
                }
            }
        }
        cx.notify();
        true
    }
}

fn multi_subtitle(s: &MultiSummary) -> String {
    let mut parts = Vec::new();
    if s.downloading > 0 {
        parts.push(tr_format!(
            "{} 下载中",
            "{} 下載中",
            "{} downloading",
            s.downloading
        ));
    }
    if s.recording > 0 {
        parts.push(tr_format!(
            "{} 录制中",
            "{} 錄製中",
            "{} recording",
            s.recording
        ));
    }
    if s.preparing > 0 {
        parts.push(tr_format!(
            "{} 准备中",
            "{} 準備中",
            "{} preparing",
            s.preparing
        ));
    }
    if s.queued > 0 {
        parts.push(tr_format!("{} 排队", "{} 排隊", "{} queued", s.queued));
    }
    if s.paused > 0 {
        parts.push(tr_format!("{} 已暂停", "{} 已暫停", "{} paused", s.paused));
    }
    if s.failed > 0 {
        parts.push(tr_format!("{} 失败", "{} 失敗", "{} failed", s.failed));
    }
    if s.waiting > 0 {
        parts.push(tr_format!(
            "{} 待处理",
            "{} 待處理",
            "{} waiting",
            s.waiting
        ));
    }
    if s.done > 0 {
        parts.push(tr_format!("{} 已完成", "{} 已完成", "{} done", s.done));
    }
    if s.unknown > 0 {
        parts.push(tr_format!(
            "{} 项大小未知",
            "{} 項大小未知",
            "{} sizes unknown",
            s.unknown
        ));
    }
    parts.join(" · ")
}

fn multi_table_row(row: &Row, queue_rank: Option<u32>, now: Instant) -> Div {
    let (dot_color, status_text, warn) = match &row.task.status {
        Status::Running => {
            let rate = row.rate.bytes_per_second(now);
            let recording = row.recording();
            (
                if recording {
                    theme::live()
                } else {
                    theme::accent()
                },
                if recording {
                    tr_format!(
                        "录制中 · {}/s",
                        "錄製中 · {}/s",
                        "Recording · {}/s",
                        format::bytes(rate as u64)
                    )
                } else {
                    tr_format!(
                        "下载中 · {}/s",
                        "下載中 · {}/s",
                        "Active · {}/s",
                        format::bytes(rate as u64)
                    )
                },
                false,
            )
        }
        Status::Preparing => (
            theme::accent(),
            tr!("准备中", "準備中", "Preparing").to_owned(),
            false,
        ),
        Status::Queued => (
            theme::outline(),
            tr_format!(
                "排队 · 第 {} 位",
                "排隊 · 第 {} 位",
                "Queued · #{}",
                queue_rank.unwrap_or(1)
            ),
            false,
        ),
        Status::Paused => (
            theme::ink_3(),
            tr!("已暂停", "已暫停", "Paused").to_owned(),
            false,
        ),
        Status::Failed(f) => (
            theme::warn(),
            format::failure(f.kind).reason.to_owned(),
            true,
        ),
        Status::Waiting(_) | Status::DiscardUnfinished => (
            theme::warn(),
            tr!("等你处理", "等你處理", "Needs attention").to_owned(),
            true,
        ),
        Status::Done => (
            theme::alpha(theme::ink(), 0.34),
            tr!("已完成", "已完成", "Completed").to_owned(),
            false,
        ),
    };
    let size_text = if let Some(amount) = FileAmount::of(row) {
        match amount.total {
            Some(total) => format!("{} / {}", format::bytes(amount.bytes), format::bytes(total)),
            None if amount.bytes > 0 => format::bytes(amount.bytes),
            None => "—".to_owned(),
        }
    } else if let Some(res) = &row.task.result {
        format::bytes(res.bytes)
    } else if let Some(amount) = Amount::of(row) {
        format::bytes(amount.bytes)
    } else if let Some(file) = row.task.spec.file()
        && let Some(len) = file.expected.length
    {
        tr_format!("约 {}", "約 {}", "≈ {}", format::bytes(len))
    } else {
        "—".to_owned()
    };
    let kind_label = match &row.task.spec.kind {
        Kind::File(_) => tr!("文件", "檔案", "File"),
        Kind::Hls(_) => "HLS",
        Kind::FlvLive(_) => "HTTP-FLV",
        Kind::Web(_) => tr!("网页视频", "網頁影片", "Web video"),
        Kind::Torrent(_) => "BT",
        Kind::Cloud(_) => tr!("云离线", "雲離線", "Cloud"),
        Kind::Pending(_) => tr!("待确定", "待確定", "Pending"),
    };
    div()
        .h(px(46.))
        .px(px(14.))
        .flex()
        .items_center()
        .gap(px(12.))
        .border_t_1()
        .border_color(theme::rule())
        .child(
            div()
                .w(px(18.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(widgets::dot(dot_color, 8.)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(row.task.spec.title.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .truncate()
                        .child(format!(
                            "{} · {kind_label}",
                            format::task_source(&row.task.spec)
                        )),
                ),
        )
        .child(
            div()
                .w(px(150.))
                .flex_none()
                .truncate()
                .text_size(px(12.))
                .text_color(if warn { theme::warn() } else { theme::ink_2() })
                .child(status_text),
        )
        .child(
            div()
                .w(px(110.))
                .flex_none()
                .text_right()
                .truncate()
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .child(size_text),
        )
}

fn stage_split_bytes(bytes: u64) -> (String, String) {
    let text = format::bytes(bytes);
    match text.split_once(' ') {
        Some((n, u)) => (n.to_owned(), u.to_owned()),
        None => (text, String::new()),
    }
}
