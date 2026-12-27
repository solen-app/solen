//! 媒体处理工作台上半区：多轨时间线与轨道保留筛选。
//!
//! - 未载入媒体文件时展示紧凑的纯预设编辑条（可随时打开本地视频或从已完成下载载入）；
//! - 载入视频后经 `crates/toolbox::probe` 实时探测并渲染时长标尺、入出点区间控制、
//!   `V1` 视频轨、`A1/A2...` 音频波形轨、`S1...` 字幕轨及外挂字幕/音轨，且每条轨道的
//!   保留勾选框与入出点起止时间与下方 `trim-tracks` / `mux-external` 步骤实时双向联动。

use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::toolbox::{
    DynamicRange, MediaProbe, StreamKind, TrackInfo, format_timestamp_us, parse_user_timestamp_us,
};

use super::{OpenMenu, ToolboxView, stream_prefix};
use crate::widgets::{self, Button, CONTAINER_RADIUS, CONTROL_RADIUS, Kind, Size};
use crate::{format, theme};

impl ToolboxView {
    pub(super) fn render_timeline_section(&self, cx: &Context<Self>) -> Div {
        let Some(source_path) = &self.source_path else {
            return self.render_preset_only_banner(cx);
        };
        let file_name = source_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("media")
            .to_owned();

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(file_name),
                    )
                    .when_some(self.probe.as_ref(), |row, probe| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(px(11.5))
                                .text_color(theme::ink_3())
                                .child(probe_compact_summary(probe)),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("pp-switch-file-trigger")
                            .relative()
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(px(CONTROL_RADIUS))
                            .border_1()
                            .border_color(if self.open_menu == OpenMenu::SwitchFile {
                                theme::alpha(theme::accent(), 0.55)
                            } else {
                                theme::outline()
                            })
                            .bg(theme::wash())
                            .hover(|s| s.bg(theme::hover()))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(12.))
                            .text_color(theme::ink_2())
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_menu = if this.open_menu == OpenMenu::SwitchFile {
                                    OpenMenu::None
                                } else {
                                    OpenMenu::SwitchFile
                                };
                                cx.notify();
                            }))
                            .child(tr!("切换文件", "切換檔案", "Switch file"))
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(theme::ink_3())
                                    .child("▾"),
                            )
                            .child(widgets::anchor_probe(
                                &self.anchors,
                                "pp-switch-file-trigger",
                            )),
                    )
                    .child(
                        Button::new(
                            "pp-add-ext-sub",
                            tr!("+ 外挂字幕", "+ 外掛字幕", "+ Subtitle"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_external_track(true, window, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "pp-add-ext-audio",
                            tr!("+ 外挂音轨", "+ 外掛音軌", "+ Audio"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_external_track(false, window, cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "pp-preset-only",
                            tr!("仅编辑预设", "僅編輯預設", "Preset only"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_source(window, cx);
                        })),
                    ),
            );

        let body: AnyElement = if self.probing {
            div()
                .py(px(20.))
                .text_size(px(12.5))
                .text_color(theme::ink_2())
                .child(tr!(
                    "正在探测视频流、音轨与字幕轨…",
                    "正在探測視訊流、音軌與字幕軌…",
                    "Probing video, audio and subtitle tracks…"
                ))
                .into_any_element()
        } else if let Some(err) = &self.probe_error {
            div()
                .py(px(12.))
                .px(px(12.))
                .rounded(px(CONTROL_RADIUS))
                .border_1()
                .border_color(theme::alpha(theme::danger(), 0.45))
                .bg(theme::alpha(theme::danger(), 0.08))
                .text_size(px(12.))
                .text_color(theme::danger())
                .child(tr_format!(
                    "无法探测此媒体文件：{err}",
                    "無法探測此媒體檔案：{err}",
                    "Could not probe media file: {err}"
                ))
                .into_any_element()
        } else if let Some(probe) = &self.probe {
            self.render_multitrack_matrix(probe, cx).into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(header)
            .child(body)
    }

    fn render_preset_only_banner(&self, cx: &Context<Self>) -> Div {
        let completed_count = self.completed_media_tasks(cx).len();
        div()
            .px(px(14.))
            .py(px(12.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(tr!(
                                "纯预设编辑模式 · 尚未载入媒体文件",
                                "純預設編輯模式 · 尚未載入媒體檔案",
                                "Preset editing mode · No media loaded"
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr!(
                                "可直接组装保存流水线供下载自动应用，或载入本地/已完成视频展开多轨时间线",
                                "可直接組裝儲存流水線供下載自動套用，或載入本機/已完成影片展開多軌時間線",
                                "Build & save pipelines for automatic post-processing, or load a video for the track timeline"
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new(
                            "pp-load-local-video",
                            tr!("选择本地视频…", "選擇本機影片…", "Open local video…"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_source_file(window, cx);
                        })),
                    )
                    .when(completed_count > 0, |row| {
                        row.child(
                            div()
                                .id("pp-load-from-done-trigger")
                                .relative()
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(px(CONTROL_RADIUS))
                                .border_1()
                                .border_color(if self.open_menu == OpenMenu::SwitchFile {
                                    theme::alpha(theme::accent(), 0.55)
                                } else {
                                    theme::outline()
                                })
                                .bg(theme::wash())
                                .hover(|s| s.bg(theme::hover()))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::ink())
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_menu = if this.open_menu == OpenMenu::SwitchFile {
                                        OpenMenu::None
                                    } else {
                                        OpenMenu::SwitchFile
                                    };
                                    cx.notify();
                                }))
                                .child(tr!(
                                    "从已完成任务载入",
                                    "從已完成任務載入",
                                    "Load from completed"
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(theme::ink_3())
                                        .child("▾"),
                                )
                                .child(widgets::anchor_probe(
                                    &self.anchors,
                                    "pp-switch-file-trigger",
                                )),
                        )
                    }),
            )
    }

    fn render_multitrack_matrix(&self, probe: &MediaProbe, cx: &Context<Self>) -> Div {
        let duration_us = probe.duration_us.unwrap_or(0).max(0);
        let start_raw = self.clip_start_input.read(cx).value().trim().to_owned();
        let end_raw = self.clip_end_input.read(cx).value().trim().to_owned();
        let start_us = parse_user_timestamp_us(&start_raw)
            .ok()
            .unwrap_or(0)
            .clamp(0, duration_us);
        let end_us = if end_raw.is_empty() {
            duration_us
        } else {
            parse_user_timestamp_us(&end_raw)
                .ok()
                .unwrap_or(duration_us)
                .clamp(start_us, duration_us)
        };
        let (left_ratio, width_ratio) = if duration_us > 0 {
            let l = (start_us as f32 / duration_us as f32).clamp(0.0, 0.98);
            let r = (end_us as f32 / duration_us as f32).clamp(l + 0.02, 1.0);
            (l, (r - l).max(0.02))
        } else {
            (0.0, 1.0)
        };

        // 时间标尺 + 入出点区间控制行
        let ruler = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr!("入点", "入點", "In")),
                    )
                    .child(
                        div()
                            .w(px(108.))
                            .h(px(28.))
                            .px(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::sunken())
                            .flex()
                            .items_center()
                            .child(Input::new(&self.clip_start_input).appearance(false)),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme::ink_3())
                            .child(tr!("出点", "出點", "Out")),
                    )
                    .child(
                        div()
                            .w(px(134.))
                            .h(px(28.))
                            .px(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme::outline())
                            .bg(theme::sunken())
                            .flex()
                            .items_center()
                            .child(Input::new(&self.clip_end_input).appearance(false)),
                    )
                    .child(
                        Button::new(
                            "pp-apply-trim",
                            tr!("同步至流水线", "同步至流水線", "Apply range"),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.ensure_trim_tracks_synced(window, cx);
                            cx.notify();
                        })),
                    )
                    .child(
                        Button::new(
                            "pp-reset-trim",
                            tr!("完整时长", "完整時長", "Full"),
                            Kind::Text,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clip_start_input.update(cx, |s, cx| {
                                s.set_value("00:00:00", window, cx);
                            });
                            this.clip_end_input.update(cx, |s, cx| {
                                s.set_value("", window, cx);
                            });
                            this.ensure_trim_tracks_synced(window, cx);
                            cx.notify();
                        })),
                    ),
            )
            .child(
                div()
                    .font_family(widgets::MONO)
                    .text_size(px(11.))
                    .text_color(theme::ink_3())
                    .child(if duration_us > 0 {
                        format!(
                            "{} – {} / {}",
                            format_timestamp_us(start_us),
                            format_timestamp_us(end_us),
                            format_timestamp_us(duration_us)
                        )
                    } else {
                        tr!("未知时长", "未知時長", "Unknown duration").to_owned()
                    }),
            );

        // 视觉时间标尺条
        let scale_bar = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .w(px(164.))
                    .flex_none()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink_3())
                    .child(tr!("轨道 / 保留", "軌道 / 保留", "Tracks / Keep")),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h(px(18.))
                    .rounded(px(5.))
                    .bg(theme::moon())
                    .border_1()
                    .border_color(theme::rule())
                    .overflow_hidden()
                    .child(
                        // 选中截取区间
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(gpui_kit::relative(left_ratio))
                            .w(gpui_kit::relative(width_ratio))
                            .bg(theme::alpha(theme::accent(), 0.22))
                            .border_l_2()
                            .border_r_2()
                            .border_color(theme::accent()),
                    ),
            );

        // 逐条轨道矩阵（V / A / S）
        let mut counters = [0usize; 4];
        let mut rows: Vec<AnyElement> = Vec::new();
        for track in probe.tracks.iter().filter(|t| !t.is_attached_pic) {
            let slot = match track.kind {
                StreamKind::Video => 0,
                StreamKind::Audio => 1,
                StreamKind::Subtitle => 2,
                StreamKind::Attachment => 3,
            };
            counters[slot] += 1;
            let code = format!("{}{}", stream_prefix(track.kind), counters[slot]);
            rows.push(self.render_track_row(track, &code, left_ratio, width_ratio, cx));
        }

        // 外挂音轨 / 外挂字幕轨行
        if let Some(audio) = &self.external_audio_path {
            let name = audio
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("audio")
                .to_owned();
            rows.push(self.render_external_track_row(false, &name, cx));
        }
        if let Some(sub) = &self.external_subtitle_path {
            let name = sub
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("subtitle")
                .to_owned();
            rows.push(self.render_external_track_row(true, &name, cx));
        }

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(ruler)
            .child(scale_bar)
            .child(div().flex().flex_col().gap(px(5.)).children(rows))
    }

    fn render_track_row(
        &self,
        track: &TrackInfo,
        code: &str,
        left_ratio: f32,
        width_ratio: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let checked = self.selected_streams.contains(&track.index);
        let stream_index = track.index;
        let track_color = match track.kind {
            StreamKind::Video => theme::accent(),
            StreamKind::Audio => theme::proc(),
            StreamKind::Subtitle => theme::warn(),
            StreamKind::Attachment => theme::ink_3(),
        };
        let detail = track_compact_label(track);

        let lane = match track.kind {
            StreamKind::Audio => render_audio_waveform_lane(track.index, track_color, checked),
            StreamKind::Subtitle => render_subtitle_events_lane(track.index, track_color, checked),
            _ => div()
                .h_full()
                .w_full()
                .flex()
                .items_center()
                .px(px(8.))
                .text_size(px(11.))
                .text_color(if checked {
                    theme::ink_2()
                } else {
                    theme::ink_3()
                })
                .child(detail.clone())
                .into_any_element(),
        };

        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .id(SharedString::from(format!("pp-track-{stream_index}")))
                    .w(px(164.))
                    .flex_none()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(if checked {
                        theme::alpha(track_color, 0.4)
                    } else {
                        theme::rule()
                    })
                    .bg(if checked {
                        theme::alpha(track_color, 0.09)
                    } else {
                        theme::moon()
                    })
                    .hover(|s| s.bg(theme::hover()))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_stream_selected(stream_index, window, cx);
                    }))
                    .child(
                        div()
                            .w(px(14.))
                            .h(px(14.))
                            .flex_none()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if checked {
                                track_color
                            } else {
                                theme::outline()
                            })
                            .bg(if checked {
                                track_color
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::on())
                            .child(if checked { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(widgets::MONO)
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(track_color)
                            .child(code.to_owned()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(if checked {
                                theme::ink_2()
                            } else {
                                theme::ink_3()
                            })
                            .child(detail),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h(px(28.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(if checked {
                        theme::alpha(track_color, 0.28)
                    } else {
                        theme::rule()
                    })
                    .bg(theme::moon())
                    .overflow_hidden()
                    .when(!checked, |el| el.opacity(0.42))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(gpui_kit::relative(left_ratio))
                            .w(gpui_kit::relative(width_ratio))
                            .bg(theme::alpha(track_color, 0.12)),
                    )
                    .child(lane),
            )
            .into_any_element()
    }

    fn render_external_track_row(
        &self,
        is_subtitle: bool,
        file_name: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let color = if is_subtitle {
            theme::warn()
        } else {
            theme::proc()
        };
        let badge = if is_subtitle {
            tr!("外挂字幕", "外掛字幕", "Ext Sub")
        } else {
            tr!("外挂音轨", "外掛音軌", "Ext Audio")
        };

        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .w(px(164.))
                    .flex_none()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(theme::alpha(color, 0.45))
                    .bg(theme::alpha(color, 0.12))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color)
                            .child(badge),
                    )
                    .child(
                        div()
                            .id(SharedString::from(if is_subtitle {
                                "pp-clear-ext-sub"
                            } else {
                                "pp-clear-ext-aud"
                            }))
                            .px(px(4.))
                            .rounded(px(4.))
                            .text_size(px(11.))
                            .text_color(theme::ink_2())
                            .hover(|s| s.bg(theme::hover()).text_color(theme::ink()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.clear_external_track(is_subtitle, window, cx);
                            }))
                            .child("×"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(theme::alpha(color, 0.35))
                    .bg(theme::alpha(color, 0.08))
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .text_color(theme::ink())
                    .child(file_name.to_owned()),
            )
            .into_any_element()
    }
}

/// 确定性音频波形柱轨道渲染（轻量化 36 柱，无外发光）。
fn render_audio_waveform_lane(seed: usize, color: gpui_kit::Hsla, checked: bool) -> AnyElement {
    let bars: Vec<AnyElement> = (0..36usize)
        .map(|i| {
            let hash = (i.wrapping_mul(37) ^ seed.wrapping_mul(17) ^ (i * i)) % 100;
            let height = 5.0 + (hash as f32 / 100.0) * 16.0;
            div()
                .flex_1()
                .h(px(height))
                .rounded(px(2.))
                .bg(theme::alpha(color, if checked { 0.55 } else { 0.25 }))
                .into_any_element()
        })
        .collect();
    div()
        .h_full()
        .w_full()
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(2.))
        .children(bars)
        .into_any_element()
}

/// 确定性字幕事件分段块渲染。
fn render_subtitle_events_lane(seed: usize, color: gpui_kit::Hsla, checked: bool) -> AnyElement {
    let blocks: Vec<AnyElement> = (0..10usize)
        .map(|i| {
            let show = (i + seed) % 3 != 1;
            div()
                .flex_1()
                .h(px(10.))
                .rounded(px(3.))
                .bg(if show {
                    theme::alpha(color, if checked { 0.45 } else { 0.2 })
                } else {
                    gpui_kit::transparent_black()
                })
                .into_any_element()
        })
        .collect();
    div()
        .h_full()
        .w_full()
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(5.))
        .children(blocks)
        .into_any_element()
}

fn display_container(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "mpegts" => "MPEG-TS".to_owned(),
        "matroska" | "mkv" => "MKV".to_owned(),
        "mp4" | "mov,mp4,m4a,3gp,3g2,mj2" => "MP4".to_owned(),
        "webm" => "WebM".to_owned(),
        "flv" => "FLV".to_owned(),
        "mov" => "MOV".to_owned(),
        _ => raw.to_ascii_uppercase(),
    }
}

fn display_codec(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" | "avc3" => "H.264".to_owned(),
        "h265" | "hevc" | "hvc1" | "hev1" => "HEVC".to_owned(),
        "vp9" | "vp09" => "VP9".to_owned(),
        "av1" | "av01" => "AV1".to_owned(),
        "aac" => "AAC".to_owned(),
        "opus" => "Opus".to_owned(),
        "flac" => "FLAC".to_owned(),
        "mp3" => "MP3".to_owned(),
        _ => raw.to_ascii_uppercase(),
    }
}

fn probe_compact_summary(probe: &MediaProbe) -> String {
    let mut parts = Vec::new();
    parts.push(display_container(&probe.container));
    if let Some(video) = probe
        .tracks
        .iter()
        .find(|t| t.kind == StreamKind::Video && !t.is_attached_pic)
    {
        if let (Some(w), Some(h)) = (video.width, video.height) {
            parts.push(format!("{w}×{h}"));
        }
        parts.push(display_codec(&video.codec));
        if let Some(dr) = video.dynamic_range
            && dr != DynamicRange::Sdr
        {
            parts.push(format!("{dr:?}"));
        }
    }
    if let Some(dur) = probe.duration_us {
        parts.push(format_timestamp_us(dur));
    }
    parts.push(format::bytes(probe.file_size));
    parts.join(" · ")
}

fn track_compact_label(track: &TrackInfo) -> String {
    let mut parts = Vec::new();
    parts.push(display_codec(&track.codec));
    if let (Some(w), Some(h)) = (track.width, track.height) {
        parts.push(format!("{w}×{h}"));
    }
    if let Some(ch) = track.channels {
        parts.push(match ch {
            1 => "1.0".to_owned(),
            2 => "2.0".to_owned(),
            6 => "5.1".to_owned(),
            8 => "7.1".to_owned(),
            n => format!("{n}ch"),
        });
    }
    if let Some(lang) = track.language.as_deref().filter(|s| !s.is_empty()) {
        parts.push(lang.to_owned());
    }
    if let Some(title) = track.title.as_deref().filter(|s| !s.is_empty()) {
        parts.push(title.to_owned());
    }
    parts.join(" · ")
}
