//! 离线无损工具箱界面绘制：遵循 Solen 日蚀 / 血月双主题单一光源与材质规范。

use std::path::Path;

use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use solen_app::toolbox::{
    AudioExportFormat, CompatLevel, DynamicRange, MediaProbe, StreamKind, TargetContainer,
    TrackInfo, format_timestamp_us,
};
use solen_app::{ToolboxJob, ToolboxJobKind, ToolboxJobStatus};

use super::{ClipConcatSubmode, ToolboxEvent, ToolboxMode, ToolboxView};
use crate::shell::single_column;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

const SIDE: f32 = 20.;
const NAV_WIDTH: f32 = 264.;
const NAV_GAP: f32 = 28.;
const MAX_WORK_WIDTH: f32 = 820.;

impl Render for ToolboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let single = single_column(window);
        let nav = self.render_nav(single, cx);
        let body = self.render_workspace(single, cx);

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .px(px(SIDE))
            .pt(px(12.))
            .pb(px(18.))
            .gap(px(14.))
            .child(self.render_header(cx))
            .child(if single {
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(nav)
                    .child(body)
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .gap(px(NAV_GAP))
                    .child(nav)
                    .child(body)
                    .into_any_element()
            })
    }
}

impl ToolboxView {
    fn render_header(&self, cx: &Context<Self>) -> Div {
        let running = self.running_jobs_count();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .pb(px(10.))
            .border_b_1()
            .border_color(theme::rule())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr!("无损工具箱", "無損工具箱", "Lossless Toolbox")),
                    )
                    .child(
                        div()
                            .px(px(9.))
                            .py(px(3.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(theme::rule())
                            .bg(theme::wash())
                            .text_size(px(11.5))
                            .text_color(theme::ink_2())
                            .child(tr!(
                                "100% 离线 · 零重编码 · 永不覆盖原文件",
                                "100% 離線 · 零重編碼 · 永不覆蓋原檔案",
                                "100% offline · Stream copy · Never overwrites source"
                            )),
                    )
                    .when(running > 0, |row| {
                        row.child(
                            div()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(7.))
                                .bg(theme::alpha(theme::accent(), 0.14))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::accent())
                                .child(tr_format!(
                                    "{running} 个处理中",
                                    "{running} 個處理中",
                                    "{running} running"
                                )),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new(
                            "toolbox-choose-file",
                            tr!("选择媒体文件…", "選擇媒體檔案…", "Choose media file…"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_source_file(cx))),
                    )
                    .child(
                        Button::new("toolbox-close", tr!("关闭", "關閉", "Close"), Kind::Text)
                            .size(Size::Small)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ToolboxEvent::Dismissed))),
                    ),
            )
    }

    fn render_nav(&self, single: bool, cx: &Context<Self>) -> Div {
        let modes = [
            (
                ToolboxMode::Remux,
                "tb-mode-remux",
                tr!("无损转封装", "無損轉封裝", "Lossless Remux"),
                tr!("MKV ↔ MP4 / MOV", "MKV ↔ MP4 / MOV", "MKV ↔ MP4 / MOV"),
            ),
            (
                ToolboxMode::ExtractAudio,
                "tb-mode-extract",
                tr!("提取原音轨", "提取原音軌", "Extract Audio"),
                tr!(
                    "导出 .m4a / .opus / .flac / .mp3",
                    "匯出 .m4a / .opus / .flac / .mp3",
                    "Export .m4a / .opus / .flac / .mp3"
                ),
            ),
            (
                ToolboxMode::MuxExternal,
                "tb-mode-mux",
                tr!("混流字幕与音轨", "混流字幕與音軌", "Mux Subtitles & Audio"),
                tr!(
                    "添加 .srt / .vtt / .ass 与外挂音轨",
                    "新增 .srt / .vtt / .ass 與外掛音軌",
                    "Add .srt / .vtt / .ass & audio tracks"
                ),
            ),
            (
                ToolboxMode::ClipConcat,
                "tb-mode-clip",
                tr!(
                    "关键帧截取与拼接",
                    "關鍵幀截取與拼接",
                    "Keyframe Clip & Concat"
                ),
                tr!(
                    "按关键帧无损裁切或无缝拼接",
                    "按關鍵幀無損裁切或無縫拼接",
                    "Lossless keyframe trim or concat"
                ),
            ),
            (
                ToolboxMode::Transcode,
                "tb-mode-transcode",
                tr!(
                    "有损硬件转码队列",
                    "有損硬體轉碼佇列",
                    "Lossy Transcode Queue"
                ),
                tr!(
                    "兼容 MP4 / HEVC / 限大小 / MP3",
                    "相容 MP4 / HEVC / 限大小 / MP3",
                    "MP4 / HEVC / Target Size / MP3"
                ),
            ),
            (
                ToolboxMode::LiveReservation,
                "tb-mode-live-res",
                tr!("直播预约录制", "直播預約錄製", "Live Reservations"),
                tr!(
                    "等待开播 · 自动开录 · 定时收尾",
                    "等待開播 · 自動開錄 · 定時收尾",
                    "Wait · Auto-record · Timed split/stop"
                ),
            ),
        ];

        let mode_items: Vec<AnyElement> = modes
            .into_iter()
            .map(|(mode, id, title, subtitle)| {
                let on = self.mode == mode;
                let item = div()
                    .id(id)
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .key_context(widgets::CONTROL_CONTEXT)
                    .tab_index(0)
                    .focus_visible(widgets::focus_ring_style)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = mode;
                        this.feedback = None;
                        this.refresh_compatibility(cx);
                        cx.notify();
                    }))
                    .on_key_down(cx.listener(move |this, event, _, cx| {
                        if widgets::is_keyboard_activate(event) {
                            cx.stop_propagation();
                            this.mode = mode;
                            this.feedback = None;
                            this.refresh_compatibility(cx);
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(if on {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if on { theme::ink() } else { theme::ink_2() })
                            .child(title),
                    )
                    .when(!single, |el| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(subtitle),
                        )
                    });
                if on {
                    widgets::lit(item, Toward::Right, theme::accent()).into_any_element()
                } else {
                    item.hover(|s| s.bg(theme::wash()).text_color(theme::ink()))
                        .into_any_element()
                }
            })
            .collect();

        if single {
            return div().flex().flex_wrap().gap(px(6.)).children(mode_items);
        }

        div()
            .w(px(NAV_WIDTH))
            .flex_none()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(div().flex().flex_col().gap(px(6.)).children(mode_items))
            .child(self.render_source_summary_card())
            .child(self.render_jobs_panel(false, cx))
    }

    fn render_source_summary_card(&self) -> Div {
        let card = div()
            .p(px(12.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(6.));
        let Some(probe) = &self.probe else {
            return card
                .child(widgets::caption(tr!("当前文件", "目前檔案", "Source file")))
                .child(div().text_size(px(12.5)).text_color(theme::ink_3()).child(
                    if self.probing {
                        tr!("正在离线探测…", "正在離線探測…", "Probing offline…")
                    } else {
                        tr!(
                            "尚未选择本地媒体文件",
                            "尚未選擇本機媒體檔案",
                            "No local media file selected"
                        )
                    },
                ));
        };
        let file_name = probe
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format::path(&probe.path, self.home.as_deref()));
        let dur = probe
            .duration_us
            .map(format_timestamp_us)
            .unwrap_or_else(|| "—".to_owned());
        let size = format::bytes(probe.file_size);
        let meta_line = tr_format!(
            "{} · {} · {}",
            "{} · {} · {}",
            "{} · {} · {}",
            probe.container.to_uppercase(),
            dur,
            size
        );
        let extra_line = tr_format!(
            "{} 条轨道 · {} 章节 · {} 封面",
            "{} 條軌道 · {} 章節 · {} 封面",
            "{} tracks · {} chapters · {} covers",
            probe.tracks.len(),
            probe.chapters.len(),
            probe.covers.len()
        );
        card.child(widgets::caption(tr!("当前文件", "目前檔案", "Source file")))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .truncate()
                    .child(file_name),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::ink_2())
                    .child(meta_line),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::ink_3())
                    .child(extra_line),
            )
    }

    fn render_jobs_panel(&self, compact_flow: bool, cx: &Context<Self>) -> Div {
        let has_finished = self.jobs.iter().any(ToolboxJob::is_terminal);
        div()
            .when(!compact_flow, |el| el.flex_1().min_h_0())
            .p(px(12.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(widgets::caption(tr!(
                        "离线作业",
                        "離線作業",
                        "Offline jobs"
                    )))
                    .when(has_finished, |row| {
                        row.child(
                            Button::new(
                                "toolbox-clear-jobs",
                                tr!("清空已完成", "清空已完成", "Clear done"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| this.clear_finished_jobs(cx))),
                        )
                    }),
            )
            .child(if self.jobs.is_empty() {
                div()
                    .text_size(px(12.))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "暂无离线处理记录",
                        "暫無離線處理紀錄",
                        "No offline jobs yet"
                    ))
                    .into_any_element()
            } else if compact_flow {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(self.jobs.iter().map(|job| self.render_job_row(job, cx)))
                    .into_any_element()
            } else {
                div()
                    .id("toolbox-jobs-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(self.jobs.iter().map(|job| self.render_job_row(job, cx)))
                    .into_any_element()
            })
    }

    fn render_job_row(&self, job: &ToolboxJob, cx: &Context<Self>) -> Div {
        let kind_label = match job.kind {
            ToolboxJobKind::Remux => tr!("转封装", "轉封裝", "Remux"),
            ToolboxJobKind::ExtractAudio => tr!("提取音轨", "提取音軌", "Extract"),
            ToolboxJobKind::MuxExternal => tr!("混流", "混流", "Mux"),
            ToolboxJobKind::Clip => tr!("关键帧截取", "關鍵幀截取", "Clip"),
            ToolboxJobKind::Concat => tr!("拼接", "拼接", "Concat"),
        };
        let status_color = match job.status {
            ToolboxJobStatus::Running => theme::accent(),
            ToolboxJobStatus::Done => theme::ink_2(),
            ToolboxJobStatus::Failed => theme::danger(),
            ToolboxJobStatus::Cancelled => theme::warn(),
        };
        let status_text = match job.status {
            ToolboxJobStatus::Running => format!("{}%", job.progress_done.min(100)),
            ToolboxJobStatus::Done => tr!("已完成", "已完成", "Done").to_owned(),
            ToolboxJobStatus::Failed => tr!("失败", "失敗", "Failed").to_owned(),
            ToolboxJobStatus::Cancelled => tr!("已取消", "已取消", "Canceled").to_owned(),
        };
        let title = job
            .outputs
            .first()
            .unwrap_or(&job.input)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let job_id = job.id;
        let first_output = job.outputs.first().cloned();

        div()
            .p(px(9.))
            .rounded(px(10.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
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
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .truncate()
                            .child(format!("{kind_label} · {title}")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.5))
                            .text_color(status_color)
                            .child(status_text),
                    ),
            )
            .when(job.status == ToolboxJobStatus::Running, |card| {
                let ratio = (job.progress_done.min(100) as f32) / 100.0;
                card.child(
                    div()
                        .h(px(4.))
                        .rounded(px(2.))
                        .bg(theme::rule())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui_kit::relative(ratio))
                                .bg(theme::accent()),
                        ),
                )
                .child(
                    div().flex().justify_end().child(
                        Button::new(
                            SharedString::from(format!("tb-cancel-{}", job_id.0)),
                            tr!("取消", "取消", "Cancel"),
                            Kind::Warn,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| this.cancel_job(job_id, cx))),
                    ),
                )
            })
            .when(job.status == ToolboxJobStatus::Done, |card| {
                let summary = tr_format!(
                    "{} · {} 条已核验流",
                    "{} · {} 條已核驗流",
                    "{} · {} verified streams",
                    format::bytes(job.total_bytes),
                    job.verified_streams
                );
                card.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(summary),
                )
                .when_some(first_output, |c, out_path| {
                    c.child(
                        div().flex().justify_end().child(
                            Button::new(
                                SharedString::from(format!("tb-reveal-{}", job_id.0)),
                                reveal_label(),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.reveal_output(&out_path, cx);
                                },
                            )),
                        ),
                    )
                })
            })
            .when_some(job.error.clone(), |card, err| {
                card.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::danger())
                        .child(err),
                )
            })
    }

    fn render_workspace(&self, single: bool, cx: &Context<Self>) -> AnyElement {
        let mut inner = div()
            .w_full()
            .max_w(px(MAX_WORK_WIDTH))
            .flex()
            .flex_col()
            .gap(px(16.));

        if single {
            inner = inner.child(self.render_source_summary_card());
        }

        if let Some(err) = &self.probe_error {
            inner = inner.child(
                div()
                    .p(px(12.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme::alpha(theme::danger(), 0.45))
                    .bg(theme::alpha(theme::danger(), 0.08))
                    .text_size(px(13.))
                    .text_color(theme::danger())
                    .child(err.clone()),
            );
        }

        if self.mode == ToolboxMode::Transcode {
            inner = inner.child(self.render_transcode_workspace(cx));
        } else if self.mode == ToolboxMode::LiveReservation {
            inner = inner.child(self.render_live_reservation_workspace(cx));
        } else if self.probe.is_none()
            && !(self.mode == ToolboxMode::ClipConcat
                && self.clip_submode == ClipConcatSubmode::Concat)
        {
            inner = inner.child(self.render_empty_state(cx));
        } else {
            if let Some(probe) = &self.probe
                && !(self.mode == ToolboxMode::ClipConcat
                    && self.clip_submode == ClipConcatSubmode::Concat)
            {
                inner = inner.child(self.render_tracks_section(probe, cx));
            }
            inner = inner.child(match self.mode {
                ToolboxMode::Remux => self.render_remux_controls(cx),
                ToolboxMode::ExtractAudio => self.render_extract_controls(cx),
                ToolboxMode::MuxExternal => self.render_mux_controls(cx),
                ToolboxMode::ClipConcat => self.render_clip_concat_controls(cx),
                ToolboxMode::Transcode | ToolboxMode::LiveReservation => div(),
            });
            inner = inner.child(self.render_compat_banner(cx));
            inner = inner.child(self.render_output_and_execute(cx));
        }

        if let Some((msg, is_err)) = &self.feedback {
            inner = inner.child(
                div()
                    .p(px(10.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if *is_err {
                        theme::alpha(theme::danger(), 0.45)
                    } else {
                        theme::alpha(theme::accent(), 0.35)
                    })
                    .bg(if *is_err {
                        theme::alpha(theme::danger(), 0.08)
                    } else {
                        theme::alpha(theme::accent(), 0.08)
                    })
                    .text_size(px(12.5))
                    .text_color(if *is_err {
                        theme::danger()
                    } else {
                        theme::ink()
                    })
                    .child(msg.clone()),
            );
        }

        if single {
            inner = inner.child(self.render_jobs_panel(true, cx));
        }

        div()
            .id("toolbox-workspace-scroll")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scrollbar()
            .pr(px(6.))
            .child(inner)
            .into_any_element()
    }

    fn render_empty_state(&self, cx: &Context<Self>) -> Div {
        div()
            .p(px(28.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .items_start()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(tr!(
                        "选择本地音视频文件开始无损处理",
                        "選擇本機音影片檔案開始無損處理",
                        "Select a local media file for lossless processing"
                    )),
            )
            .child(div().text_size(px(13.)).text_color(theme::ink_2()).child(tr!(
                "支持 .mp4 / .mkv / .mov / .ts / .m4a / .webm / .flv 等常见容器。离线探测所有视频、多路音频、软字幕、章节与封面，全程零重编码、零网络流量、永不覆盖原文件。",
                "支援 .mp4 / .mkv / .mov / .ts / .m4a / .webm / .flv 等常見容器。離線探測所有視訊、多路音訊、軟字幕、章節與封面，全程零重編碼、零網路流量、永不覆蓋原檔案。",
                "Supports .mp4, .mkv, .mov, .ts, .m4a, .webm, .flv and more. Probes tracks, chapters and cover art offline with pure stream copy and zero risk to original files."
            )))
            .child(
                Button::new(
                    "toolbox-empty-choose",
                    tr!("选择本地媒体文件…", "選擇本機媒體檔案…", "Choose local media file…"),
                    Kind::Primary,
                )
                .on_click(cx.listener(|this, _, _, cx| this.pick_source_file(cx))),
            )
    }

    fn render_tracks_section(&self, probe: &MediaProbe, cx: &Context<Self>) -> Div {
        let is_extract = self.mode == ToolboxMode::ExtractAudio;
        let rows: Vec<AnyElement> = probe
            .tracks
            .iter()
            .filter(|t| !is_extract || t.kind == StreamKind::Audio)
            .map(|track| {
                self.render_track_row(track, is_extract, cx)
                    .into_any_element()
            })
            .collect();

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(widgets::caption(if is_extract {
                        tr!(
                            "选择要无损提取的音轨",
                            "選擇要無損提取的音軌",
                            "Audio tracks to extract"
                        )
                    } else {
                        tr!(
                            "轨道明细与标签（勾选保留，点击切换语言与默认轨）",
                            "軌道明細與標籤（勾選保留，點擊切換語言與預設軌）",
                            "Streams & labels (toggle inclusion, language and default flag)"
                        )
                    }))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr_format!("共 {} 条", "共 {} 條", "{} total", rows.len())),
                    ),
            )
            .child(if rows.is_empty() {
                div()
                    .text_size(px(12.5))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "当前文件中没有匹配的轨道",
                        "目前檔案中沒有符合的軌道",
                        "No matching tracks in this file"
                    ))
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(rows)
                    .into_any_element()
            })
    }

    fn render_track_row(&self, track: &TrackInfo, is_extract: bool, cx: &Context<Self>) -> Div {
        let idx = track.index;
        let edit = self.track_edits.get(&idx);
        let checked = if is_extract {
            self.extract_streams.contains(&idx)
        } else {
            edit.is_none_or(|e| e.selected)
        };
        let kind_badge = match track.kind {
            StreamKind::Video => tr!("视频", "視訊", "Video"),
            StreamKind::Audio => tr!("音频", "音訊", "Audio"),
            StreamKind::Subtitle => tr!("字幕", "字幕", "Subtitle"),
            StreamKind::Attachment => tr!("附件", "附件", "Attachment"),
        };
        let spec = format_track_spec(track);
        let lang_label = edit
            .and_then(|e| e.language.as_deref())
            .or(track.language.as_deref())
            .unwrap_or("und")
            .to_owned();
        let is_default = edit.map_or(track.is_default, |e| e.default);

        let row = div()
            .p(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(if checked {
                theme::outline()
            } else {
                theme::rule()
            })
            .bg(if checked {
                theme::alpha(theme::ink(), 0.04)
            } else {
                theme::sunken()
            })
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .id(SharedString::from(format!("tb-track-toggle-{idx}")))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_extract {
                            this.toggle_extract_stream(idx, cx);
                        } else {
                            this.toggle_track_selected(idx, cx);
                        }
                    }))
                    .child(
                        div()
                            .size(px(16.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if checked {
                                theme::accent()
                            } else {
                                theme::outline()
                            })
                            .bg(if checked {
                                theme::accent()
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::on())
                            .child(if checked { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .bg(theme::wash())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink_2())
                            .child(format!("#{idx} {kind_badge}")),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(if checked {
                                        theme::ink()
                                    } else {
                                        theme::ink_3()
                                    })
                                    .truncate()
                                    .child(spec),
                            )
                            .when_some(track.title.clone(), |col, title| {
                                col.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::ink_3())
                                        .truncate()
                                        .child(title),
                                )
                            }),
                    ),
            );

        if is_extract {
            let ext_hint = track
                .recommended_audio_ext
                .as_deref()
                .map(|e| format!(".{e}"))
                .unwrap_or_else(|| ".mka".to_owned());
            row.child(
                div()
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(6.))
                    .bg(theme::alpha(theme::accent(), 0.12))
                    .text_size(px(11.5))
                    .text_color(theme::accent())
                    .child(tr_format!(
                        "原生 {ext_hint}",
                        "原生 {ext_hint}",
                        "Native {ext_hint}"
                    )),
            )
        } else {
            row.child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(widgets::chip(
                        SharedString::from(format!("tb-lang-{idx}")),
                        lang_label,
                        false,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.cycle_track_language(idx, cx);
                        }),
                    ))
                    .child(widgets::chip(
                        SharedString::from(format!("tb-def-{idx}")),
                        tr!("默认", "預設", "Default"),
                        is_default,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.toggle_track_default(idx, cx);
                        }),
                    )),
            )
        }
    }

    fn render_container_picker(&self, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(widgets::caption(tr!(
                "目标容器",
                "目標容器",
                "Target container"
            )))
            .children(
                [
                    (TargetContainer::Mkv, "tb-cnt-mkv", "MKV (Matroska)"),
                    (TargetContainer::Mp4, "tb-cnt-mp4", "MP4"),
                    (TargetContainer::Mov, "tb-cnt-mov", "MOV (QuickTime)"),
                ]
                .into_iter()
                .map(|(cnt, id, label)| {
                    widgets::chip(
                        id,
                        label,
                        self.target_container == cnt,
                        Toward::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.set_target_container(cnt, cx);
                        }),
                    )
                }),
            )
    }

    fn render_remux_controls(&self, cx: &Context<Self>) -> Div {
        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.render_container_picker(cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(widgets::caption(tr!("保留内容", "保留內容", "Preserve")))
                    .child(widgets::chip(
                        "tb-keep-chapters",
                        tr!("章节", "章節", "Chapters"),
                        self.preserve_chapters,
                        Toward::Right,
                        cx.listener(|this, _, _, cx| {
                            this.preserve_chapters = !this.preserve_chapters;
                            cx.notify();
                        }),
                    ))
                    .child(widgets::chip(
                        "tb-keep-cover",
                        tr!("封面图片", "封面圖片", "Cover art"),
                        self.preserve_cover,
                        Toward::Right,
                        cx.listener(|this, _, _, cx| {
                            this.preserve_cover = !this.preserve_cover;
                            cx.notify();
                        }),
                    ))
                    .child(widgets::chip(
                        "tb-keep-meta",
                        tr!("全局元数据", "全域中繼資料", "Metadata"),
                        self.preserve_metadata,
                        Toward::Right,
                        cx.listener(|this, _, _, cx| {
                            this.preserve_metadata = !this.preserve_metadata;
                            cx.notify();
                        }),
                    )),
            )
    }

    fn render_extract_controls(&self, cx: &Context<Self>) -> Div {
        let formats = [
            (
                AudioExportFormat::Auto,
                "tb-afmt-auto",
                tr!("自动匹配原编码", "自動符合原編碼", "Auto native"),
            ),
            (AudioExportFormat::M4a, "tb-afmt-m4a", ".m4a"),
            (AudioExportFormat::Opus, "tb-afmt-opus", ".opus"),
            (AudioExportFormat::Flac, "tb-afmt-flac", ".flac"),
            (AudioExportFormat::Mp3, "tb-afmt-mp3", ".mp3"),
            (AudioExportFormat::Ac3, "tb-afmt-ac3", ".ac3"),
            (AudioExportFormat::Eac3, "tb-afmt-eac3", ".eac3"),
            (AudioExportFormat::Mka, "tb-afmt-mka", ".mka"),
        ];
        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(widgets::caption(tr!(
                "音频输出格式（默认按音轨原编码自动匹配，零重编码）",
                "音訊輸出格式（預設按音軌原編碼自動符合，零重編碼）",
                "Audio export container (auto matches codec with pure stream copy)"
            )))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .children(formats.into_iter().map(|(fmt, id, label)| {
                        widgets::chip(
                            id,
                            label,
                            self.audio_format == fmt,
                            Toward::Right,
                            cx.listener(move |this, _, _, cx| {
                                this.audio_format = fmt;
                                cx.notify();
                            }),
                        )
                    })),
            )
    }

    fn render_mux_controls(&self, cx: &Context<Self>) -> Div {
        let sub_rows: Vec<AnyElement> = self
            .external_subtitles
            .iter()
            .enumerate()
            .map(|(i, sub)| {
                let name = sub
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let lang = sub.language.clone().unwrap_or_else(|| "und".to_owned());
                div()
                    .p(px(9.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::sunken())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(12.5))
                            .text_color(theme::ink())
                            .truncate()
                            .child(format!("SUB · {name}")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(widgets::chip(
                                SharedString::from(format!("tb-esub-lang-{i}")),
                                lang,
                                false,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    this.cycle_ext_sub_language(i, cx);
                                }),
                            ))
                            .child(widgets::chip(
                                SharedString::from(format!("tb-esub-def-{i}")),
                                tr!("默认", "預設", "Default"),
                                sub.default,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(s) = this.external_subtitles.get_mut(i) {
                                        s.default = !s.default;
                                        cx.notify();
                                    }
                                }),
                            ))
                            .child(
                                Button::new(
                                    SharedString::from(format!("tb-esub-rm-{i}")),
                                    tr!("移除", "移除", "Remove"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if i < this.external_subtitles.len() {
                                            this.external_subtitles.remove(i);
                                            this.refresh_compatibility(cx);
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        let audio_rows: Vec<AnyElement> = self
            .external_audios
            .iter()
            .enumerate()
            .map(|(i, aud)| {
                let name = aud
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let lang = aud.language.clone().unwrap_or_else(|| "und".to_owned());
                div()
                    .p(px(9.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme::rule())
                    .bg(theme::sunken())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(12.5))
                            .text_color(theme::ink())
                            .truncate()
                            .child(format!("AUD · {name}")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(widgets::chip(
                                SharedString::from(format!("tb-eaud-lang-{i}")),
                                lang,
                                false,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    this.cycle_ext_audio_language(i, cx);
                                }),
                            ))
                            .child(widgets::chip(
                                SharedString::from(format!("tb-eaud-def-{i}")),
                                tr!("默认", "預設", "Default"),
                                aud.default,
                                Toward::Right,
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(a) = this.external_audios.get_mut(i) {
                                        a.default = !a.default;
                                        cx.notify();
                                    }
                                }),
                            ))
                            .child(
                                Button::new(
                                    SharedString::from(format!("tb-eaud-rm-{i}")),
                                    tr!("移除", "移除", "Remove"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if i < this.external_audios.len() {
                                            this.external_audios.remove(i);
                                            this.refresh_compatibility(cx);
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.render_container_picker(cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        Button::new(
                            "tb-add-ext-sub",
                            tr!(
                                "+ 添加外挂字幕（.srt / .vtt / .ass）",
                                "+ 新增外掛字幕（.srt / .vtt / .ass）",
                                "+ Add subtitle (.srt / .vtt / .ass)"
                            ),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_external_subtitle(cx))),
                    )
                    .child(
                        Button::new(
                            "tb-add-ext-audio",
                            tr!("+ 添加外挂音轨", "+ 新增外掛音軌", "+ Add audio track"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_external_audio(cx))),
                    ),
            )
            .when(!sub_rows.is_empty(), |col| {
                col.child(div().flex().flex_col().gap(px(6.)).children(sub_rows))
            })
            .when(!audio_rows.is_empty(), |col| {
                col.child(div().flex().flex_col().gap(px(6.)).children(audio_rows))
            })
    }

    fn render_clip_concat_controls(&self, cx: &Context<Self>) -> Div {
        let switcher = div()
            .flex()
            .gap(px(8.))
            .child(widgets::chip(
                "tb-sub-clip",
                tr!("按关键帧无损截取", "按關鍵幀無損截取", "Keyframe clip"),
                self.clip_submode == ClipConcatSubmode::Clip,
                Toward::Right,
                cx.listener(|this, _, _, cx| {
                    this.clip_submode = ClipConcatSubmode::Clip;
                    this.refresh_compatibility(cx);
                    cx.notify();
                }),
            ))
            .child(widgets::chip(
                "tb-sub-concat",
                tr!(
                    "同规格片段无损拼接",
                    "同規格片段無損拼接",
                    "Lossless concat"
                ),
                self.clip_submode == ClipConcatSubmode::Concat,
                Toward::Right,
                cx.listener(|this, _, _, cx| {
                    this.clip_submode = ClipConcatSubmode::Concat;
                    this.refresh_compatibility(cx);
                    cx.notify();
                }),
            ));

        let mut panel = div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(switcher)
            .child(self.render_container_picker(cx));

        match self.clip_submode {
            ClipConcatSubmode::Clip => {
                let align_text = if self.keyframe_probing {
                    Some(
                        tr!(
                            "正在离线扫描关键帧…",
                            "正在離線掃描關鍵幀…",
                            "Scanning keyframes offline…"
                        )
                        .to_owned(),
                    )
                } else {
                    self.keyframe_align.as_ref().map(|a| {
                        tr_format!(
                            "已对齐至最近关键帧：{}（请求起点 {}）",
                            "已對齊至最近關鍵幀：{}（請求起點 {}）",
                            "Aligned to nearest keyframe: {} (requested {})",
                            format_timestamp_us(a.aligned_us),
                            format_timestamp_us(a.requested_us)
                        )
                    })
                };
                panel = panel
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .w(px(170.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(widgets::caption(tr!(
                                        "起点（HH:MM:SS）",
                                        "起點（HH:MM:SS）",
                                        "Start (HH:MM:SS)"
                                    )))
                                    .child(
                                        widgets::input_frame()
                                            .h(px(34.))
                                            .px(px(8.))
                                            .flex()
                                            .items_center()
                                            .child(
                                                Input::new(&self.clip_start_input)
                                                    .appearance(false),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(170.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(widgets::caption(tr!(
                                        "终点（HH:MM:SS）",
                                        "終點（HH:MM:SS）",
                                        "End (HH:MM:SS)"
                                    )))
                                    .child(
                                        widgets::input_frame()
                                            .h(px(34.))
                                            .px(px(8.))
                                            .flex()
                                            .items_center()
                                            .child(
                                                Input::new(&self.clip_end_input).appearance(false),
                                            ),
                                    ),
                            )
                            .child(
                                div().pt(px(16.)).child(
                                    Button::new(
                                        "tb-probe-kf",
                                        tr!("探测对齐关键帧", "探測對齊關鍵幀", "Align keyframe"),
                                        Kind::Secondary,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.probe_clip_keyframe(cx);
                                        },
                                    )),
                                ),
                            ),
                    )
                    .when_some(align_text, |col, text| {
                        col.child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::accent())
                                .child(text),
                        )
                    });
            }
            ClipConcatSubmode::Concat => {
                let seg_rows: Vec<AnyElement> =
                    self.concat_inputs
                        .iter()
                        .enumerate()
                        .map(|(i, path)| {
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| format::path(path, self.home.as_deref()));
                            let total = self.concat_inputs.len();
                            div()
                                .p(px(8.))
                                .rounded(px(9.))
                                .border_1()
                                .border_color(theme::rule())
                                .bg(theme::sunken())
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(px(12.5))
                                        .text_color(theme::ink())
                                        .truncate()
                                        .child(format!("{}. {name}", i + 1)),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .when(i > 0, |r| {
                                            r.child(
                                                Button::new(
                                                    SharedString::from(format!("tb-seg-up-{i}")),
                                                    "↑",
                                                    Kind::Text,
                                                )
                                                .size(Size::Small)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if i > 0 && i < this.concat_inputs.len() {
                                                        this.concat_inputs.swap(i, i - 1);
                                                        cx.notify();
                                                    }
                                                })),
                                            )
                                        })
                                        .when(i + 1 < total, |r| {
                                            r.child(
                                                Button::new(
                                                    SharedString::from(format!("tb-seg-dn-{i}")),
                                                    "↓",
                                                    Kind::Text,
                                                )
                                                .size(Size::Small)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if i + 1 < this.concat_inputs.len() {
                                                        this.concat_inputs.swap(i, i + 1);
                                                        cx.notify();
                                                    }
                                                })),
                                            )
                                        })
                                        .child(
                                            Button::new(
                                                SharedString::from(format!("tb-seg-rm-{i}")),
                                                tr!("移除", "移除", "Remove"),
                                                Kind::Text,
                                            )
                                            .size(Size::Small)
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    if i < this.concat_inputs.len() {
                                                        this.concat_inputs.remove(i);
                                                        cx.notify();
                                                    }
                                                }),
                                            ),
                                        ),
                                )
                                .into_any_element()
                        })
                        .collect();

                panel = panel
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Button::new(
                                    "tb-add-concat-seg",
                                    tr!("+ 添加分段文件…", "+ 新增分段檔案…", "+ Add segments…"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.pick_concat_segments(cx);
                                    },
                                )),
                            )
                            .child(widgets::chip(
                                "tb-concat-chapters",
                                tr!(
                                    "按分段生成章节",
                                    "按分段產生章節",
                                    "Generate segment chapters"
                                ),
                                self.concat_chapters,
                                Toward::Right,
                                cx.listener(|this, _, _, cx| {
                                    this.concat_chapters = !this.concat_chapters;
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(div().flex().flex_col().gap(px(6.)).children(seg_rows));
            }
        }
        panel
    }

    fn render_compat_banner(&self, cx: &Context<Self>) -> Div {
        let is_concat =
            self.mode == ToolboxMode::ClipConcat && self.clip_submode == ClipConcatSubmode::Concat;
        if self.mode == ToolboxMode::ExtractAudio || is_concat {
            return div();
        }
        if let Some(err) = &self.compat_error {
            return div()
                .p(px(12.))
                .rounded(px(12.))
                .border_1()
                .border_color(theme::alpha(theme::danger(), 0.45))
                .bg(theme::alpha(theme::danger(), 0.08))
                .text_size(px(12.5))
                .text_color(theme::danger())
                .child(err.clone());
        }
        let Some(report) = &self.compat else {
            return div();
        };
        if report.issues.is_empty() {
            return div()
                .px(px(12.))
                .py(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(theme::rule())
                .bg(theme::wash())
                .text_size(px(12.))
                .text_color(theme::ink_2())
                .child(tr!(
                    "兼容性预检通过：全部所选轨道均可直接无损复制",
                    "相容性預檢通過：全部所選軌道皆可直接無損複製",
                    "Compatibility check passed: all selected tracks support direct stream copy"
                ));
        }

        let has_error = !report.compatible;
        let tone = if has_error {
            theme::danger()
        } else {
            theme::warn()
        };
        let mut banner = div()
            .p(px(12.))
            .rounded(px(12.))
            .border_1()
            .border_color(theme::alpha(tone, 0.45))
            .bg(theme::alpha(tone, 0.08))
            .flex()
            .flex_col()
            .gap(px(6.));
        for issue in &report.issues {
            let color = match issue.level {
                CompatLevel::Error => theme::danger(),
                CompatLevel::Warning => theme::warn(),
            };
            banner = banner.child(
                div()
                    .text_size(px(12.5))
                    .text_color(color)
                    .child(format!("• {}：{}", issue.stream_label, issue.message)),
            );
        }
        if let Some(suggested) = report
            .recommended_container
            .or_else(|| report.issues.iter().find_map(|i| i.suggestion))
            && suggested != self.target_container
        {
            banner = banner.child(
                div().pt(px(2.)).child(
                    Button::new(
                        "tb-switch-suggested-container",
                        tr_format!(
                            "切换为推荐容器 {}",
                            "切換為推薦容器 {}",
                            "Switch to {}",
                            suggested.extension().to_uppercase()
                        ),
                        Kind::Secondary,
                    )
                    .size(Size::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_target_container(suggested, cx);
                    })),
                ),
            );
        }
        banner
    }

    fn render_output_and_execute(&self, cx: &Context<Self>) -> Div {
        let preview = self
            .preview_output_path()
            .map(|p| format::path(&p, self.home.as_deref()))
            .unwrap_or_else(|| "—".to_owned());
        let is_concat =
            self.mode == ToolboxMode::ClipConcat && self.clip_submode == ClipConcatSubmode::Concat;
        let blocked = self.mode != ToolboxMode::ExtractAudio
            && !is_concat
            && (self.compat_error.is_some() || self.compat.as_ref().is_some_and(|c| !c.compatible));

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(widgets::caption(tr!(
                                "输出另存路径（重名自动编号，绝不覆盖原文件）",
                                "輸出另存路徑（重名自動編號，絕不覆蓋原檔案）",
                                "Output path (auto-numbered on conflict, never overwrites source)"
                            )))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme::ink())
                                    .truncate()
                                    .child(preview),
                            ),
                    )
                    .child(
                        Button::new(
                            "tb-pick-outdir",
                            tr!("更改目录…", "變更目錄…", "Change folder…"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_output_dir(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(div().text_size(px(12.)).text_color(theme::ink_3()).child(tr!(
                        "先写入 .solen-tmp-* 临时文件并核验完整性，校验通过后才落盘。",
                        "先寫入 .solen-tmp-* 暫存檔案並核驗完整性，驗證通過後才落盤。",
                        "Writes to .solen-tmp-* and verifies stream integrity before publishing."
                    )))
                    .child(
                        Button::new(
                            "tb-start-run",
                            tr!("开始无损处理", "開始無損處理", "Run lossless job"),
                            Kind::Primary,
                        )
                        .disabled(blocked || (!is_concat && self.probing))
                        .on_click(cx.listener(|this, _, _, cx| this.start_operation(cx))),
                    ),
            )
    }
}

fn format_track_spec(track: &TrackInfo) -> String {
    let mut parts = vec![track.codec.to_uppercase()];
    match track.kind {
        StreamKind::Video => {
            if let (Some(w), Some(h)) = (track.width, track.height) {
                parts.push(format!("{w}×{h}"));
            }
            if let Some(fps_m) = track.frame_rate_milli {
                parts.push(format!("{:.2} fps", f64::from(fps_m) / 1000.0));
            }
            if let Some(dr) = track.dynamic_range {
                match dr {
                    DynamicRange::Hdr10 => parts.push("HDR10".to_owned()),
                    DynamicRange::Hlg => parts.push("HLG".to_owned()),
                    DynamicRange::HdrOther => parts.push("HDR".to_owned()),
                    DynamicRange::Sdr => {}
                }
            }
        }
        StreamKind::Audio => {
            if let Some(sr) = track.sample_rate {
                parts.push(format!("{} kHz", f64::from(sr) / 1000.0));
            }
            if let Some(ch) = track.channels {
                parts.push(tr_format!("{ch} 声道", "{ch} 聲道", "{ch} ch"));
            }
        }
        StreamKind::Subtitle | StreamKind::Attachment => {}
    }
    if let Some(br) = track.bitrate
        && br > 0
    {
        parts.push(format!("{} kbps", br / 1000));
    }
    parts.join(" · ")
}

fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("在访达中显示", "在 Finder 中顯示", "Show in Finder")
    } else if cfg!(target_os = "windows") {
        tr!("在资源管理器中显示", "在檔案總管中顯示", "Show in Explorer")
    } else {
        tr!("在文件夹中显示", "在資料夾中顯示", "Show in folder")
    }
}

/// 判断给定路径是否为无损工具箱支持的本地音视频文件（用于完成态「更多 → 无损工具箱…」入口判定）。
pub fn is_toolbox_media_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "m4v"
            | "mkv"
            | "mov"
            | "ts"
            | "m2ts"
            | "m4a"
            | "mka"
            | "webm"
            | "flv"
            | "aac"
            | "mp3"
            | "ac3"
            | "eac3"
    )
}
