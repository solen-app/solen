//! 媒体处理工作台左侧 `248px` 导航栏：
//! 上半部为持久化「流水线预设」列表（含新建、自动触发标记、步骤摘要与删除自定义预设）；
//! 下半部为独立于网络下载名额的实时「处理队列」（含步骤进度、停止、零流量重试与在文件管理器中显示成品）。

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::{PipelineJob, PipelineJobStatus, PipelinePreset};

use super::{ToolboxView, auto_trigger_short_badge, reveal_label};
use crate::theme;
use crate::widgets::{self, Button, CONTROL_RADIUS, Kind, Size, Toward};

pub(super) const SIDEBAR_WIDTH: f32 = 248.;

impl ToolboxView {
    pub(super) fn render_sidebar(&self, single: bool, cx: &Context<Self>) -> Div {
        let mut root = div().flex().flex_col().min_h_0().overflow_hidden();
        if single {
            root = root
                .w_full()
                .max_h(px(280.))
                .pb(px(10.))
                .border_b_1()
                .border_color(theme::rule());
        } else {
            root = root
                .w(px(SIDEBAR_WIDTH))
                .flex_none()
                .h_full()
                .pr(px(14.))
                .border_r_1()
                .border_color(theme::rule());
        }

        root.child(self.render_presets_section(cx))
            .child(self.render_queue_section(cx))
    }

    fn render_presets_section(&self, cx: &Context<Self>) -> Div {
        let items: Vec<AnyElement> = self
            .presets
            .iter()
            .map(|preset| self.render_preset_row(preset, cx))
            .collect();

        div()
            .flex_1()
            .min_h(px(140.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .pb(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink_3())
                            .child(tr!("流水线预设", "流水線預設", "Pipeline Presets")),
                    )
                    .child(
                        Button::new(
                            "pp-new-preset",
                            tr!("+ 新建", "+ 新建", "+ New"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.create_new_preset(window, cx);
                        })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .id("pp-presets-scroll")
                    .child(div().flex().flex_col().gap(px(5.)).children(items)),
            )
    }

    fn render_preset_row(&self, preset: &PipelinePreset, cx: &Context<Self>) -> AnyElement {
        let selected = self.active_preset_id.as_deref() == Some(preset.id.as_str());
        let preset_id = preset.id.clone();
        let delete_id = preset.id.clone();
        let summary = self.preset_steps_summary(preset);
        let auto_badge = auto_trigger_short_badge(&preset.auto_trigger);
        let can_delete = !preset.builtin && self.presets.len() > 1;

        let card = div()
            .id(SharedString::from(format!("pp-preset-{}", preset.id)))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(CONTROL_RADIUS))
            .flex()
            .flex_col()
            .gap(px(3.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_preset(&preset_id, window, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .when(auto_badge.is_some(), |row| {
                                row.child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .flex_none()
                                        .rounded_full()
                                        .bg(theme::accent()),
                                )
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected {
                                        theme::ink()
                                    } else {
                                        theme::ink_2()
                                    })
                                    .child(super::display_preset_name(preset)),
                            ),
                    )
                    .when(selected && can_delete, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("pp-del-{}", preset.id)))
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .hover(|s| {
                                    s.bg(theme::alpha(theme::danger(), 0.14))
                                        .text_color(theme::danger())
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.delete_preset(&delete_id, window, cx);
                                }))
                                .child(tr!("删除", "刪除", "Del")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::ink_3())
                            .child(summary),
                    )
                    .when_some(auto_badge, |row, tag| {
                        row.child(
                            div()
                                .flex_none()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(theme::alpha(theme::accent(), 0.12))
                                .text_size(px(10.))
                                .text_color(theme::accent())
                                .child(tag),
                        )
                    }),
            );

        if selected {
            widgets::lit(card, Toward::Right, theme::accent()).into_any_element()
        } else {
            card.border_1()
                .border_color(gpui_kit::transparent_black())
                .hover(|s| s.bg(theme::wash()))
                .into_any_element()
        }
    }

    fn preset_steps_summary(&self, preset: &PipelinePreset) -> String {
        let enabled: Vec<String> = preset
            .steps
            .iter()
            .filter(|s| s.enabled)
            .map(|s| {
                self.catalog_item(&s.processor, &s.action)
                    .map(|c| crate::i18n::plugin(&c.title, &c.title_i18n).to_owned())
                    .unwrap_or_else(|| s.action.clone())
            })
            .collect();
        if enabled.is_empty() {
            tr!("无启用步骤", "無啟用步驟", "No active steps").to_owned()
        } else {
            enabled.join(" → ")
        }
    }

    fn render_queue_section(&self, cx: &Context<Self>) -> Div {
        let active_count = self.active_jobs_count();
        let has_finished = self.jobs.iter().any(|j| j.status.is_terminal());
        let job_cards: Vec<AnyElement> = self
            .jobs
            .iter()
            .take(24)
            .map(|job| self.render_queue_job(job, cx))
            .collect();

        div()
            .flex_1()
            .min_h(px(150.))
            .pt(px(12.))
            .border_t_1()
            .border_color(theme::rule())
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink_3())
                                    .child(if active_count > 0 {
                                        tr_format!(
                                            "处理队列 ({active_count})",
                                            "處理佇列 ({active_count})",
                                            "Queue ({active_count})"
                                        )
                                    } else {
                                        tr!("处理队列", "處理佇列", "Processing Queue").to_owned()
                                    }),
                            )
                            .child(
                                div()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(theme::wash())
                                    .text_size(px(10.))
                                    .text_color(theme::ink_3())
                                    .child(tr!("独立于下载", "獨立於下載", "Separate")),
                            ),
                    )
                    .when(has_finished, |row| {
                        row.child(
                            div()
                                .id("pp-queue-clear")
                                .px(px(5.))
                                .py(px(2.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_finished_jobs(cx);
                                }))
                                .child(tr!("清空", "清空", "Clear")),
                        )
                    }),
            )
            .child(if job_cards.is_empty() {
                div()
                    .flex_1()
                    .py(px(14.))
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!("暂无处理作业", "暫無處理作業", "No processing jobs"))
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .id("pp-queue-scroll")
                    .child(div().flex().flex_col().gap(px(7.)).children(job_cards))
                    .into_any_element()
            })
    }

    fn render_queue_job(&self, job: &PipelineJob, cx: &Context<Self>) -> AnyElement {
        let file_name = job
            .source_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("media")
            .to_owned();
        let (status_label, status_color) = match job.status {
            PipelineJobStatus::Queued => (tr!("排队中", "排隊中", "Queued"), theme::ink_2()),
            PipelineJobStatus::Running => (tr!("处理中", "處理中", "Running"), theme::proc()),
            PipelineJobStatus::Done => (tr!("已完成", "已完成", "Done"), theme::accent()),
            PipelineJobStatus::Failed => (tr!("失败", "失敗", "Failed"), theme::danger()),
            PipelineJobStatus::Cancelled => (tr!("已停止", "已停止", "Stopped"), theme::warn()),
        };
        let pct = f32::from(job.progress_permille.min(1000)) / 10.0;
        let shown_preset =
            super::display_preset_name_by_id(job.preset_id.as_deref(), &job.preset_name);
        let step_line = match job.status {
            PipelineJobStatus::Running | PipelineJobStatus::Queued => {
                let idx = (job.current_step_index + 1).min(job.total_steps.max(1));
                let step_name = if job.current_step_label.is_empty() {
                    shown_preset.clone()
                } else {
                    job.current_step_label.clone()
                };
                tr_format!(
                    "第 {idx}/{} 步 · {step_name}",
                    "第 {idx}/{} 步 · {step_name}",
                    "Step {idx}/{} · {step_name}",
                    job.total_steps.max(1)
                )
            }
            PipelineJobStatus::Done => job
                .output_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(|n| n.to_owned())
                .unwrap_or(shown_preset),
            PipelineJobStatus::Failed => job
                .error
                .clone()
                .unwrap_or_else(|| tr!("处理失败", "處理失敗", "Processing failed").to_owned()),
            PipelineJobStatus::Cancelled => tr!(
                "已中止 · 原文件完好",
                "已中止 · 原檔案完好",
                "Stopped · Source intact"
            )
            .to_owned(),
        };

        let job_id = job.id;
        let output_for_reveal = job.output_path.clone();

        div()
            .p(px(9.))
            .rounded(px(CONTROL_RADIUS))
            .border_1()
            .border_color(if job.status == PipelineJobStatus::Running {
                theme::alpha(theme::proc(), 0.45)
            } else {
                theme::rule()
            })
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(file_name),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(status_color)
                            .child(status_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(if job.status == PipelineJobStatus::Failed {
                                theme::danger()
                            } else {
                                theme::ink_3()
                            })
                            .child(step_line),
                    )
                    .when(job.status.is_active(), |row| {
                        row.child(
                            div()
                                .flex_none()
                                .font_family(widgets::MONO)
                                .text_size(px(10.5))
                                .text_color(theme::ink_2())
                                .child(format!("{pct:.0}%")),
                        )
                    }),
            )
            .when(job.status.is_active(), |card| {
                let ratio = (f32::from(job.progress_permille.min(1000)) / 1000.0).clamp(0.02, 1.0);
                card.child(
                    div()
                        .h(px(3.))
                        .w_full()
                        .rounded_full()
                        .bg(theme::alpha(theme::ink(), 0.1))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui_kit::relative(ratio))
                                .rounded_full()
                                .bg(if job.all_lossless {
                                    theme::accent()
                                } else {
                                    theme::proc()
                                }),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .when(job.status.is_active(), |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("pp-stop-{}", job_id.0)))
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(theme::outline())
                                .text_size(px(11.))
                                .text_color(theme::ink_2())
                                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cancel_job(job_id, cx);
                                }))
                                .child(tr!("停止", "停止", "Stop")),
                        )
                    })
                    .when(
                        matches!(
                            job.status,
                            PipelineJobStatus::Failed | PipelineJobStatus::Cancelled
                        ),
                        |row| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!("pp-retry-{}", job_id.0)))
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(theme::alpha(theme::warn(), 0.5))
                                    .bg(theme::alpha(theme::warn(), 0.1))
                                    .text_size(px(11.))
                                    .text_color(theme::warn())
                                    .hover(|s| s.bg(theme::alpha(theme::warn(), 0.18)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.retry_job(job_id, cx);
                                    }))
                                    .child(tr!("本地重试", "本機重試", "Retry locally")),
                            )
                        },
                    )
                    .when_some(
                        (job.status == PipelineJobStatus::Done)
                            .then_some(output_for_reveal)
                            .flatten(),
                        |row, path| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!("pp-reveal-{}", job_id.0)))
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(theme::alpha(theme::accent(), 0.45))
                                    .bg(theme::alpha(theme::accent(), 0.1))
                                    .text_size(px(11.))
                                    .text_color(theme::accent())
                                    .hover(|s| s.bg(theme::alpha(theme::accent(), 0.18)))
                                    .cursor_pointer()
                                    .on_click(move |_, _, cx| {
                                        cx.reveal_path(&path);
                                    })
                                    .child(reveal_label()),
                            )
                        },
                    )
                    .when(job.status.is_terminal(), |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("pp-rm-{}", job_id.0)))
                                .px(px(5.))
                                .py(px(2.))
                                .rounded(px(6.))
                                .text_size(px(11.))
                                .text_color(theme::ink_3())
                                .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_job(job_id, cx);
                                }))
                                .child("×"),
                        )
                    }),
            )
            .into_any_element()
    }
}
