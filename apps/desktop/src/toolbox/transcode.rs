//! 后台有损硬件转码队列与直播预约视图（复用工具箱覆层，遵循单一光源与三语规范）。

use std::path::PathBuf;

use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use solen_app::{
    HwAccelKind, LiveReservation, LiveReservationId, LiveReservationStatus, NewLiveReservation,
    NewTranscodeRequest, TargetVideoCodec, TranscodeEngineMode, TranscodeJob, TranscodeJobId,
    TranscodeJobStatus, TranscodePreset,
};

use super::ToolboxView;
use crate::widgets::{self, Button, CONTAINER_RADIUS, Kind, Size, Toward};
use crate::{format, theme};

/// 有损转码预设选择草稿（对应 4 项首批有损预设）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodePresetChoice {
    CompatibleMp4,
    CompactHevc,
    TargetSize,
    ExportMp3,
}

impl ToolboxView {
    /// 刷新后台转码环境探测（官方组件、本机 PATH、自定义 FFmpeg 与硬件编码器）。
    pub(super) fn refresh_transcode_env(&mut self, cx: &mut Context<Self>) {
        self.transcode_probing = true;
        let service = self.tasks.read(cx).service().clone();
        self.transcode_probe_task = Some(cx.spawn(async move |this, cx| {
            let res = service.transcode_probe_env().await;
            let _ = this.update(cx, |this, cx| {
                this.transcode_probing = false;
                if let Ok(Ok(env)) = res {
                    this.transcode_env = Some(env);
                }
                cx.notify();
            });
        }));
    }

    /// 切换是否优先硬件加速编码器并立即持久化。
    pub(super) fn toggle_transcode_hw_accel(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        let Ok(mut cfg) = service.transcode_config() else {
            return;
        };
        cfg.prefer_hw_accel = !cfg.prefer_hw_accel;
        match service.set_transcode_config(cfg) {
            Ok(_) => self.refresh_transcode_env(cx),
            Err(err) => self.feedback = Some((crate::i18n::error(&err), true)),
        }
        cx.notify();
    }

    /// 切换后台转码并发上限（1 ↔ 2）。
    pub(super) fn toggle_transcode_concurrent(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        let Ok(mut cfg) = service.transcode_config() else {
            return;
        };
        cfg.max_concurrent = if cfg.max_concurrent == 1 { 2 } else { 1 };
        match service.set_transcode_config(cfg) {
            Ok(_) => self.refresh_transcode_env(cx),
            Err(err) => self.feedback = Some((crate::i18n::error(&err), true)),
        }
        cx.notify();
    }

    /// 打开文件选择器绑定自定义本机 FFmpeg 可执行文件路径。
    pub(super) fn pick_custom_ffmpeg(&mut self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(
                tr!(
                    "选择本机 FFmpeg 可执行文件",
                    "選擇本機 FFmpeg 執行檔",
                    "Choose local FFmpeg executable"
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let service = this.tasks.read(cx).service().clone();
                if let Ok(mut cfg) = service.transcode_config() {
                    cfg.engine_mode = TranscodeEngineMode::CustomPath;
                    cfg.custom_ffmpeg_path = Some(path);
                    match service.set_transcode_config(cfg) {
                        Ok(_) => {
                            this.feedback = Some((
                                tr!(
                                    "已绑定本机 FFmpeg 路径，正在探测硬件编码器…",
                                    "已綁定本機 FFmpeg 路徑，正在偵測硬體編碼器…",
                                    "Local FFmpeg path bound, probing hardware encoders…"
                                )
                                .to_owned(),
                                false,
                            ));
                            this.refresh_transcode_env(cx);
                        }
                        Err(err) => {
                            this.feedback = Some((crate::i18n::error(&err), true));
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 恢复自动探测模式（官方组件优先，其次系统 PATH）。
    pub(super) fn reset_transcode_engine_auto(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        if let Ok(mut cfg) = service.transcode_config() {
            cfg.engine_mode = TranscodeEngineMode::Auto;
            if let Err(err) = service.set_transcode_config(cfg) {
                self.feedback = Some((crate::i18n::error(&err), true));
            } else {
                self.refresh_transcode_env(cx);
            }
            cx.notify();
        }
    }

    /// 提交当前源文件至独立后台有损转码队列。
    pub(super) fn submit_transcode_job(&mut self, cx: &mut Context<Self>) {
        let Some(source_path) = self.source_path.clone() else {
            self.feedback = Some((
                tr!(
                    "请先选择一个本地媒体文件",
                    "請先選擇一個本機媒體檔案",
                    "Choose a local media file first"
                )
                .to_owned(),
                true,
            ));
            cx.notify();
            return;
        };

        let preset = match self.transcode_preset {
            TranscodePresetChoice::CompatibleMp4 => TranscodePreset::CompatibleMp4,
            TranscodePresetChoice::CompactHevc => TranscodePreset::CompactHevc,
            TranscodePresetChoice::TargetSize => {
                let raw = self.target_size_mb_input.read(cx).value().to_string();
                let Ok(mb) = raw.trim().parse::<f64>() else {
                    self.feedback = Some((
                        tr!(
                            "请输入有效的目标体积（单位 MB，例如 15 或 25.5）",
                            "請輸入有效的目標體積（單位 MB，例如 15 或 25.5）",
                            "Enter a valid target size in MB (e.g. 15 or 25.5)"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                };
                if !mb.is_finite() || mb < 0.2 || mb > 1_048_576.0 {
                    self.feedback = Some((
                        tr!(
                            "目标体积上限需在 0.2 MB 至 1 TB 之间",
                            "目標體積上限須在 0.2 MB 至 1 TB 之間",
                            "Target size must be between 0.2 MB and 1 TB"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                }
                let max_bytes = (mb * 1024.0 * 1024.0).floor() as u64;
                TranscodePreset::TargetSize {
                    max_bytes,
                    codec: self.target_size_codec,
                }
            }
            TranscodePresetChoice::ExportMp3 => TranscodePreset::ExportMp3 {
                bitrate_kbps: self.mp3_bitrate_kbps,
                audio_stream_index: None,
            },
        };

        let service = self.tasks.read(cx).service().clone();
        let req = NewTranscodeRequest {
            source_task_id: None,
            source_path,
            preset,
            output_dir: self.output_dir.clone(),
            output_name: None,
            conflict: self.conflict,
            prefer_hw_accel: None,
        };
        match service.transcode_enqueue(req) {
            Ok(_) => {
                if let Ok(list) = service.transcode_list() {
                    self.transcode_jobs = list;
                }
                self.feedback = Some((
                    tr!(
                        "已加入独立后台转码队列（不占用下载与直播名额，原文件保持不变）",
                        "已加入獨立背景轉碼佇列（不佔用下載與直播名額，原檔案保持不變）",
                        "Queued in background transcode queue (download slots unaffected, source untouched)"
                    )
                    .to_owned(),
                    false,
                ));
            }
            Err(err) => {
                self.feedback = Some((crate::i18n::error(&err), true));
            }
        }
        cx.notify();
    }

    pub(super) fn retry_transcode_job(&mut self, id: TranscodeJobId, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        match service.transcode_retry(id) {
            Ok(_) => {
                if let Ok(list) = service.transcode_list() {
                    self.transcode_jobs = list;
                }
                self.feedback = Some((
                    tr!(
                        "已重新入队（仅重跑转码步骤，不重新下载源文件）",
                        "已重新入佇列（僅重跑轉碼步驟，不重新下載來源檔）",
                        "Re-queued transcode step only (0 bytes re-downloaded)"
                    )
                    .to_owned(),
                    false,
                ));
            }
            Err(err) => self.feedback = Some((crate::i18n::error(&err), true)),
        }
        cx.notify();
    }

    pub(super) fn cancel_transcode_job(&mut self, id: TranscodeJobId, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        if let Err(err) = service.transcode_cancel(id) {
            self.feedback = Some((crate::i18n::error(&err), true));
        }
        if let Ok(list) = service.transcode_list() {
            self.transcode_jobs = list;
        }
        cx.notify();
    }

    pub(super) fn clear_finished_transcode_jobs(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        if let Err(err) = service.transcode_clear_finished() {
            self.feedback = Some((crate::i18n::error(&err), true));
        }
        if let Ok(list) = service.transcode_list() {
            self.transcode_jobs = list;
        }
        cx.notify();
    }

    // --- 直播预约交互 ---

    pub(super) fn submit_live_reservation(&mut self, cx: &mut Context<Self>) {
        let url = self.live_url_input.read(cx).value().to_string();
        let title = self.live_title_input.read(cx).value().to_string();
        let delay_raw = self.live_delay_mins_input.read(cx).value().to_string();
        let duration_raw = self.live_duration_mins_input.read(cx).value().to_string();
        let segment_raw = self.live_segment_mins_input.read(cx).value().to_string();

        let delay_mins: i64 = if delay_raw.trim().is_empty() {
            0
        } else {
            match delay_raw.trim().parse::<i64>() {
                Ok(v) if (0..=10_080).contains(&v) => v,
                _ => {
                    self.feedback = Some((
                        tr!(
                            "延迟开始分钟数需为 0–10080 的整数",
                            "延遲開始分鐘數須為 0–10080 的整數",
                            "Delay minutes must be an integer between 0 and 10080"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                }
            }
        };
        let duration_mins: Option<i64> = if duration_raw.trim().is_empty() {
            None
        } else {
            match duration_raw.trim().parse::<i64>() {
                Ok(v) if (1..=1440).contains(&v) => Some(v),
                _ => {
                    self.feedback = Some((
                        tr!(
                            "定时收尾时长需为 1–1440 分钟的整数（留空表示手动停止）",
                            "定時收尾時長須為 1–1440 分鐘的整數（留空表示手動停止）",
                            "Stop duration must be 1–1440 minutes (leave empty for manual stop)"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                }
            }
        };
        let segment_minutes: Option<u32> = if segment_raw.trim().is_empty() {
            None
        } else {
            match segment_raw.trim().parse::<u32>() {
                Ok(v) if (1..=1440).contains(&v) => Some(v),
                _ => {
                    self.feedback = Some((
                        tr!(
                            "定时分段时长需为 1–1440 分钟的整数",
                            "定時分段時長須為 1–1440 分鐘的整數",
                            "Segment length must be 1–1440 minutes"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                }
            }
        };

        let now = jiff::Timestamp::now().as_second();
        let start_at = now.saturating_add(delay_mins * 60);
        let end_at = duration_mins.map(|d| start_at.saturating_add(d * 60));
        let folder = self.output_dir.clone().or_else(|| {
            self.tasks
                .read(cx)
                .service()
                .settings()
                .ok()
                .and_then(|s| s.folder)
                .or_else(dirs::download_dir)
        });

        let req = NewLiveReservation {
            title,
            url,
            headers: Vec::new(),
            folder,
            start_at,
            end_at,
            segment_minutes,
            poll_interval_secs: solen_app::DEFAULT_LIVE_POLL_INTERVAL_SECS,
            max_wait_minutes: solen_app::DEFAULT_LIVE_MAX_WAIT_MINUTES,
        };
        let service = self.tasks.read(cx).service().clone();
        match service.live_reservation_create(req) {
            Ok(_) => {
                if let Ok(list) = service.live_reservation_list() {
                    self.live_reservations = list;
                }
                self.feedback = Some((
                    tr!(
                        "已创建直播预约，到点将自动监测开播并按计划收尾",
                        "已建立直播預約，到點將自動偵測開播並按計畫收尾",
                        "Live reservation created; will auto-detect broadcast and finish on schedule"
                    )
                    .to_owned(),
                    false,
                ));
            }
            Err(err) => self.feedback = Some((crate::i18n::error(&err), true)),
        }
        cx.notify();
    }

    pub(super) fn cancel_live_reservation(
        &mut self,
        id: LiveReservationId,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service().clone();
        if let Err(err) = service.live_reservation_cancel(id) {
            self.feedback = Some((crate::i18n::error(&err), true));
        }
        if let Ok(list) = service.live_reservation_list() {
            self.live_reservations = list;
        }
        cx.notify();
    }

    pub(super) fn remove_live_reservation(
        &mut self,
        id: LiveReservationId,
        cx: &mut Context<Self>,
    ) {
        let service = self.tasks.read(cx).service().clone();
        if let Err(err) = service.live_reservation_remove(id) {
            self.feedback = Some((crate::i18n::error(&err), true));
        }
        if let Ok(list) = service.live_reservation_list() {
            self.live_reservations = list;
        }
        cx.notify();
    }

    // --- 视图渲染：有损硬件转码队列 ---

    pub(super) fn render_transcode_workspace(&self, cx: &Context<Self>) -> Div {
        let mut root = div().flex().flex_col().gap(px(14.));
        root = root.child(self.render_transcode_engine_card(cx));
        root = root.child(self.render_transcode_presets_card(cx));
        root = root.child(self.render_transcode_queue_card(cx));
        root
    }

    fn render_transcode_engine_card(&self, cx: &Context<Self>) -> Div {
        let env = self.transcode_env.as_ref();
        let cfg = env.map(|e| &e.config);
        let prefer_hw = cfg.is_none_or(|c| c.prefer_hw_accel);
        let max_conc = cfg.map_or(1, |c| c.max_concurrent);

        let status_text = if self.transcode_probing {
            tr!("正在探测转码引擎…", "正在偵測轉碼引擎…", "Probing FFmpeg…").to_owned()
        } else if let Some(active) = env.and_then(|e| e.active_ffmpeg.as_ref()) {
            let accel = match active
                .preferred_h264
                .as_ref()
                .map_or(HwAccelKind::Software, |e| e.accel)
            {
                HwAccelKind::Software => {
                    tr!("CPU 软件编码", "CPU 軟體編碼", "CPU Software").to_owned()
                }
                other => other.label().to_owned(),
            };
            format!("FFmpeg {} · {accel}", active.version)
        } else {
            tr!(
                "未检测到可用 FFmpeg（请绑定本机 FFmpeg 或安装官方转码组件）",
                "未偵測到可用 FFmpeg（請綁定本機 FFmpeg 或安裝官方轉碼元件）",
                "No FFmpeg detected (bind local FFmpeg or install official component)"
            )
            .to_owned()
        };

        let is_custom_mode = cfg.is_some_and(|c| c.engine_mode != TranscodeEngineMode::Auto);

        let is_ready = env.and_then(|e| e.active_ffmpeg.as_ref()).is_some();

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::ink())
                                    .child(tr!(
                                        "独立后台有损转码引擎",
                                        "獨立背景有損轉碼引擎",
                                        "Background Lossy Transcode Engine"
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(if is_ready {
                                        theme::accent()
                                    } else {
                                        theme::danger()
                                    })
                                    .child(status_text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new(
                                    "tc-pick-ffmpeg",
                                    tr!("指定 FFmpeg…", "指定 FFmpeg…", "Set FFmpeg…"),
                                    Kind::Secondary,
                                )
                                .size(Size::Small)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.pick_custom_ffmpeg(cx)),
                                ),
                            )
                            .when(is_custom_mode, |row| {
                                row.child(
                                    Button::new(
                                        "tc-reset-auto",
                                        tr!("恢复自动", "恢復自動", "Auto"),
                                        Kind::Text,
                                    )
                                    .size(Size::Small)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.reset_transcode_engine_auto(cx);
                                        },
                                    )),
                                )
                            })
                            .child(
                                Button::new(
                                    "tc-reprobe",
                                    tr!("重新探测", "重新偵測", "Re-probe"),
                                    Kind::Text,
                                )
                                .size(Size::Small)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.refresh_transcode_env(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new(
                            "tc-toggle-hw",
                            if prefer_hw {
                                tr!(
                                    "硬件加速：优先启用",
                                    "硬體加速：優先啟用",
                                    "Hardware accel: Preferred"
                                )
                            } else {
                                tr!(
                                    "硬件加速：仅软件编码",
                                    "硬體加速：僅軟體編碼",
                                    "Hardware accel: Software only"
                                )
                            },
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_transcode_hw_accel(cx))),
                    )
                    .child(
                        Button::new(
                            "tc-toggle-conc",
                            tr_format!(
                                "后台并发：{max_conc}",
                                "背景並發：{max_conc}",
                                "Queue slots: {max_conc}"
                            ),
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(
                            cx.listener(|this, _, _, cx| this.toggle_transcode_concurrent(cx)),
                        ),
                    ),
            )
    }

    fn render_transcode_presets_card(&self, cx: &Context<Self>) -> Div {
        let presets = [
            (
                TranscodePresetChoice::CompatibleMp4,
                "tc-preset-compat",
                tr!("兼容播放", "相容播放", "Compatible MP4"),
                tr!(
                    "MP4 · H.264 + AAC 192k · 全设备兼容",
                    "MP4 · H.264 + AAC 192k · 全裝置相容",
                    "MP4 · H.264 + AAC 192k · Universal"
                ),
            ),
            (
                TranscodePresetChoice::CompactHevc,
                "tc-preset-hevc",
                tr!("节省空间", "節省空間", "Compact HEVC"),
                tr!(
                    "MP4 · HEVC (hvc1) + AAC 128k · 更小体积",
                    "MP4 · HEVC (hvc1) + AAC 128k · 更小體積",
                    "MP4 · HEVC (hvc1) + AAC 128k · Smaller"
                ),
            ),
            (
                TranscodePresetChoice::TargetSize,
                "tc-preset-size",
                tr!("限制目标大小", "限制目標大小", "Target File Size"),
                tr!(
                    "计入音轨与封装开销，超限不标成功",
                    "計入音軌與封裝開銷，超限不標成功",
                    "Accounts for audio & mux overhead; rejects oversize"
                ),
            ),
            (
                TranscodePresetChoice::ExportMp3,
                "tc-preset-mp3",
                tr!("导出 MP3", "匯出 MP3", "Export MP3"),
                tr!(
                    "高兼容 MP3 音频 · 保留元数据",
                    "高相容 MP3 音訊 · 保留中繼資料",
                    "MP3 audio · Preserves metadata"
                ),
            ),
        ];

        let mut grid = div().flex().flex_wrap().gap(px(8.));
        for (choice, id, title, desc) in presets {
            let on = self.transcode_preset == choice;
            let card = div()
                .id(id)
                .w(px(182.))
                .p(px(10.))
                .rounded(px(10.))
                .border_1()
                .border_color(if on { theme::accent() } else { theme::rule() })
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap(px(3.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.transcode_preset = choice;
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::ink())
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::ink_3())
                        .child(desc),
                );
            grid = grid.child(if on {
                widgets::lit(card, Toward::Right, theme::accent())
            } else {
                card.bg(theme::wash())
            });
        }

        let mut extra = div().flex().items_center().gap(px(10.));
        match self.transcode_preset {
            TranscodePresetChoice::TargetSize => {
                extra = extra
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme::ink_2())
                            .child(tr!("上限 (MB)", "上限 (MB)", "Limit (MB)")),
                    )
                    .child(
                        div()
                            .w(px(110.))
                            .child(Input::new(&self.target_size_mb_input)),
                    )
                    .child(
                        Button::new(
                            "tc-size-codec",
                            match self.target_size_codec {
                                TargetVideoCodec::H264 => "H.264",
                                TargetVideoCodec::Hevc => "HEVC",
                            },
                            Kind::Secondary,
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.target_size_codec = match this.target_size_codec {
                                TargetVideoCodec::H264 => TargetVideoCodec::Hevc,
                                TargetVideoCodec::Hevc => TargetVideoCodec::H264,
                            };
                            cx.notify();
                        })),
                    );
            }
            TranscodePresetChoice::ExportMp3 => {
                extra = extra.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::ink_2())
                        .child(tr!("码率：", "位元率：", "Bitrate:")),
                );
                for kbps in [128u16, 192, 256, 320] {
                    let active = self.mp3_bitrate_kbps == kbps;
                    extra = extra.child(
                        Button::new(
                            format!("tc-mp3-{kbps}"),
                            format!("{kbps} kbps"),
                            if active {
                                Kind::Primary
                            } else {
                                Kind::Secondary
                            },
                        )
                        .size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.mp3_bitrate_kbps = kbps;
                            cx.notify();
                        })),
                    );
                }
            }
            _ => {}
        }

        let src_label = self
            .source_path
            .as_deref()
            .map(|p| format::path(p, self.home.as_deref()))
            .unwrap_or_else(|| {
                tr!(
                    "尚未选择源文件（点击右上角「选择媒体文件…」）",
                    "尚未選擇來源檔（點擊右上角「選擇媒體檔案…」）",
                    "No source file selected (click “Choose media file…”)"
                )
                .to_owned()
            });

        div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::ink_2())
                    .child(src_label),
            )
            .child(grid)
            .child(extra)
            .child(
                div().flex().items_center().justify_end().child(
                    Button::new(
                        "tc-submit",
                        tr!(
                            "加入后台转码队列",
                            "加入背景轉碼佇列",
                            "Add to Transcode Queue"
                        ),
                        Kind::Primary,
                    )
                    .size(Size::Regular)
                    .on_click(cx.listener(|this, _, _, cx| this.submit_transcode_job(cx))),
                ),
            )
    }

    fn render_transcode_queue_card(&self, cx: &Context<Self>) -> Div {
        let has_finished = self.transcode_jobs.iter().any(|j| j.status.is_terminal());
        let mut box_div = div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::ink())
                            .child(tr_format!(
                                "后台转码队列（{}）",
                                "背景轉碼佇列（{}）",
                                "Transcode Queue ({})",
                                self.transcode_jobs.len()
                            )),
                    )
                    .when(has_finished, |row| {
                        row.child(
                            Button::new(
                                "tc-clear-done",
                                tr!("清除已结束", "清除已結束", "Clear finished"),
                                Kind::Text,
                            )
                            .size(Size::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_finished_transcode_jobs(cx);
                            })),
                        )
                    }),
            );

        if self.transcode_jobs.is_empty() {
            box_div = box_div.child(div().text_size(px(12.5)).text_color(theme::ink_3()).child(
                tr!(
                    "暂无后台转码任务",
                    "尚無背景轉碼任務",
                    "No background transcode jobs yet"
                ),
            ));
            return box_div;
        }

        for job in &self.transcode_jobs {
            box_div = box_div.child(self.render_transcode_job_row(job, cx));
        }
        box_div
    }

    fn render_transcode_job_row(&self, job: &TranscodeJob, cx: &Context<Self>) -> Div {
        let id = job.id;
        let name = job
            .source_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.source_path.display().to_string());
        let pct = job.progress_permille / 10;
        let status_label = match job.status {
            TranscodeJobStatus::Queued => tr!("排队中", "排隊中", "Queued").to_owned(),
            TranscodeJobStatus::Running => {
                tr_format!("转码中 {pct}%", "轉碼中 {pct}%", "Encoding {pct}%")
            }
            TranscodeJobStatus::Done => tr!("已完成", "已完成", "Done").to_owned(),
            TranscodeJobStatus::Failed => tr!("失败", "失敗", "Failed").to_owned(),
            TranscodeJobStatus::Cancelled => tr!("已取消", "已取消", "Cancelled").to_owned(),
        };
        let meta = match (&job.encoder_used, job.output_bytes) {
            (Some(enc), Some(bytes)) => format!("{enc} · {}", format::bytes(bytes)),
            (Some(enc), None) => enc.clone(),
            _ => String::new(),
        };

        let mut actions = div().flex().items_center().gap(px(6.));
        if job.status.is_active() {
            actions = actions.child(
                Button::new(
                    format!("tc-cancel-{}", id.0),
                    tr!("取消", "取消", "Cancel"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| this.cancel_transcode_job(id, cx))),
            );
        }
        if matches!(
            job.status,
            TranscodeJobStatus::Failed | TranscodeJobStatus::Cancelled
        ) {
            actions = actions.child(
                Button::new(
                    format!("tc-retry-{}", id.0),
                    tr!("重试", "重試", "Retry"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| this.retry_transcode_job(id, cx))),
            );
        }
        if let Some(out) = &job.final_path {
            let out_path: PathBuf = out.clone();
            actions = actions.child(
                Button::new(
                    format!("tc-reveal-{}", id.0),
                    tr!("显示文件", "顯示檔案", "Reveal"),
                    Kind::Text,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| this.reveal_output(&out_path, cx))),
            );
        }

        div()
            .p(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(format!("#{} {name}", id.0)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(if job.status == TranscodeJobStatus::Failed {
                                        theme::danger()
                                    } else {
                                        theme::accent()
                                    })
                                    .child(status_label),
                            )
                            .child(actions),
                    ),
            )
            .when(!meta.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::ink_3())
                        .child(meta),
                )
            })
            .when_some(job.error.clone(), |el, err| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .child(err),
                )
            })
    }

    // --- 视图渲染：直播预约 ---

    pub(super) fn render_live_reservation_workspace(&self, cx: &Context<Self>) -> Div {
        let form = div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(tr!(
                        "新建直播预约录制",
                        "新建直播預約錄製",
                        "Schedule Live Broadcast Recording"
                    )),
            )
            .child(Input::new(&self.live_url_input))
            .child(Input::new(&self.live_title_input))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(170.))
                            .child(Input::new(&self.live_delay_mins_input)),
                    )
                    .child(
                        div()
                            .w(px(190.))
                            .child(Input::new(&self.live_duration_mins_input)),
                    )
                    .child(
                        div()
                            .w(px(190.))
                            .child(Input::new(&self.live_segment_mins_input)),
                    ),
            )
            .child(
                div().flex().items_center().justify_end().child(
                    Button::new(
                        "lr-create",
                        tr!("添加直播预约", "新增直播預約", "Create Reservation"),
                        Kind::Primary,
                    )
                    .size(Size::Regular)
                    .on_click(cx.listener(|this, _, _, cx| this.submit_live_reservation(cx))),
                ),
            );

        let mut list_card = div()
            .p(px(14.))
            .rounded(px(CONTAINER_RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::sunken())
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::ink())
                    .child(tr_format!(
                        "直播预约列表（{}）",
                        "直播預約列表（{}）",
                        "Live Reservations ({})",
                        self.live_reservations.len()
                    )),
            );

        if self.live_reservations.is_empty() {
            list_card = list_card.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::ink_3())
                    .child(tr!(
                        "暂无直播预约（支持等待开播、自动开录与定时分段收尾）",
                        "尚無直播預約（支援等待開播、自動開錄與定時分段收尾）",
                        "No live reservations yet (auto-detect, record, and timed split/stop)"
                    )),
            );
        } else {
            for res in &self.live_reservations {
                list_card = list_card.child(self.render_live_reservation_row(res, cx));
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(form)
            .child(list_card)
    }

    fn render_live_reservation_row(&self, res: &LiveReservation, cx: &Context<Self>) -> Div {
        let id = res.id;
        let status_label = match res.status {
            LiveReservationStatus::Waiting => tr!("等待预约时间", "等待預約時間", "Waiting"),
            LiveReservationStatus::Polling => tr!("监测开播中", "偵測開播中", "Polling"),
            LiveReservationStatus::Recording => tr!("录制中", "錄製中", "Recording"),
            LiveReservationStatus::Done => tr!("已收尾", "已收尾", "Finished"),
            LiveReservationStatus::Failed => tr!("失败", "失敗", "Failed"),
            LiveReservationStatus::Cancelled => tr!("已取消", "已取消", "Cancelled"),
        };
        let detail = tr_format!(
            "已录 {} 段 · {}",
            "已錄 {} 段 · {}",
            "{} segment(s) · {}",
            res.recorded_task_ids.len(),
            res.url
        );

        let mut actions = div().flex().items_center().gap(px(6.));
        if res.status.is_active() {
            actions = actions.child(
                Button::new(
                    format!("lr-cancel-{}", id.0),
                    tr!("取消预约", "取消預約", "Cancel"),
                    Kind::Secondary,
                )
                .size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| this.cancel_live_reservation(id, cx))),
            );
        }
        actions = actions.child(
            Button::new(
                format!("lr-remove-{}", id.0),
                tr!("移除", "移除", "Remove"),
                Kind::Text,
            )
            .size(Size::Small)
            .on_click(cx.listener(move |this, _, _, cx| this.remove_live_reservation(id, cx))),
        );

        div()
            .p(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::wash())
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::ink())
                            .child(format!("#{} {}", id.0, res.title)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::accent())
                                    .child(status_label),
                            )
                            .child(actions),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::ink_3())
                    .child(detail),
            )
            .when_some(res.last_error.clone(), |el, err| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .child(err),
                )
            })
    }
}
