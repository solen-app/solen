//! 离线无损工具箱视图（`ToolboxView`）：
//! 占满顶栏以下的覆层（与设置页、插件页同级），支持从已完成音视频任务一键带入或选择任意本地媒体文件，
//! 离线探测轨道并执行无损转封装、提取原音轨、混流外挂音轨与软字幕、关键帧截取与同规格拼接。

mod render;
mod transcode;

pub use self::render::is_toolbox_media_file;
pub use self::transcode::TranscodePresetChoice;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use gpui_kit::component::input::InputState;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, PathPromptOptions, Subscription, Task, Window,
};
use solen_app::toolbox::{
    AudioExportFormat, CancelToken, ClipRange, CompatibilityReport, ConcatRequest, ConflictPolicy,
    ExternalAudioInput, ExternalSubtitleInput, ExtractAudioRequest, KeyframeAlign, MediaProbe,
    RemuxRequest, StreamKind, SubtitleCompatPolicy, TargetContainer, ToolboxRequest,
    TrackSelection, default_output_path, parse_user_timestamp_us,
};
use solen_app::{
    LiveReservation, TargetVideoCodec, ToolboxJob, ToolboxJobId, ToolboxJobStatus,
    TranscodeEnvReport, TranscodeJob,
};

use crate::tasks::{Tasks, TasksEvent};

/// 无损工具箱向主窗口发出的事件。
pub enum ToolboxEvent {
    Dismissed,
}

/// 左侧工作模式（4 项离线无损模式 + 独立后台有损硬件转码队列 + 直播预约）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolboxMode {
    Remux,
    ExtractAudio,
    MuxExternal,
    ClipConcat,
    Transcode,
    LiveReservation,
}

/// 截取 / 拼接模式的子页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipConcatSubmode {
    Clip,
    Concat,
}

/// 用户对单条源轨道的勾选与元数据覆写状态。
#[derive(Debug, Clone)]
pub(super) struct TrackEdit {
    pub stream_index: usize,
    pub selected: bool,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
}

/// 外挂音轨编辑项。
#[derive(Debug, Clone)]
pub(super) struct ExternalAudioDraft {
    pub path: PathBuf,
    pub language: Option<String>,
    pub title: String,
    pub default: bool,
}

/// 外挂软字幕编辑项。
#[derive(Debug, Clone)]
pub(super) struct ExternalSubtitleDraft {
    pub path: PathBuf,
    pub language: Option<String>,
    pub title: String,
    pub default: bool,
}

pub struct ToolboxView {
    pub(super) tasks: Entity<Tasks>,
    pub(super) home: Option<PathBuf>,
    pub(super) mode: ToolboxMode,
    pub(super) clip_submode: ClipConcatSubmode,
    /// 当前加载的主本地媒体文件
    pub(super) source_path: Option<PathBuf>,
    pub(super) probing: bool,
    pub(super) probe_error: Option<String>,
    pub(super) probe: Option<MediaProbe>,
    /// 源轨道勾选与覆盖状态（按流下标）
    pub(super) track_edits: BTreeMap<usize, TrackEdit>,
    /// 提音轨模式勾选的音轨下标集合
    pub(super) extract_streams: BTreeSet<usize>,
    pub(super) audio_format: AudioExportFormat,
    /// 转封装 / 混流 / 截取 / 拼接目标容器
    pub(super) target_container: TargetContainer,
    pub(super) preserve_chapters: bool,
    pub(super) preserve_cover: bool,
    pub(super) preserve_metadata: bool,
    pub(super) subtitle_policy: SubtitleCompatPolicy,
    /// 实时兼容性预检结果与预检失败原因
    pub(super) compat: Option<CompatibilityReport>,
    pub(super) compat_error: Option<String>,
    pub(super) compat_checking: bool,
    /// 外挂音轨与外挂软字幕草稿
    pub(super) external_audios: Vec<ExternalAudioDraft>,
    pub(super) external_subtitles: Vec<ExternalSubtitleDraft>,
    /// 关键帧截取起止时间输入框与离线对齐结果
    pub(super) clip_start_input: Entity<InputState>,
    pub(super) clip_end_input: Entity<InputState>,
    pub(super) keyframe_align: Option<KeyframeAlign>,
    pub(super) keyframe_probing: bool,
    /// 拼接分段列表与自动章节选项
    pub(super) concat_inputs: Vec<PathBuf>,
    pub(super) concat_chapters: bool,
    /// 自定义输出目录（None 时默认输出到源文件所在目录）
    pub(super) output_dir: Option<PathBuf>,
    /// 冲突策略（默认自动编号，永不覆盖原文件）
    pub(super) conflict: ConflictPolicy,
    /// 最近一次发起操作的局部提示或报错
    pub(super) feedback: Option<(String, bool)>,
    /// 会话内离线工具箱作业快照列表
    pub(super) jobs: Vec<ToolboxJob>,
    /// 后台有损转码环境探测结果与状态
    pub(super) transcode_env: Option<TranscodeEnvReport>,
    pub(super) transcode_probing: bool,
    pub(super) transcode_jobs: Vec<TranscodeJob>,
    pub(super) transcode_preset: TranscodePresetChoice,
    pub(super) target_size_mb_input: Entity<InputState>,
    pub(super) target_size_codec: TargetVideoCodec,
    pub(super) mp3_bitrate_kbps: u16,
    /// 直播预约表单输入与持久化列表
    pub(super) live_reservations: Vec<LiveReservation>,
    pub(super) live_url_input: Entity<InputState>,
    pub(super) live_title_input: Entity<InputState>,
    pub(super) live_delay_mins_input: Entity<InputState>,
    pub(super) live_duration_mins_input: Entity<InputState>,
    pub(super) live_segment_mins_input: Entity<InputState>,
    /// 后台异步探测任务句柄（换文件时自动取消旧探测）
    probe_task: Option<Task<()>>,
    compat_task: Option<Task<()>>,
    keyframe_task: Option<Task<()>>,
    transcode_probe_task: Option<Task<()>>,
    keyframe_cancel: Option<CancelToken>,
    _tasks_sub: Subscription,
}

impl EventEmitter<ToolboxEvent> for ToolboxView {}

impl Drop for ToolboxView {
    fn drop(&mut self) {
        if let Some(cancel) = self.keyframe_cancel.take() {
            cancel.cancel();
        }
    }
}

impl ToolboxView {
    pub fn new(
        tasks: Entity<Tasks>,
        home: Option<PathBuf>,
        initial_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let clip_start_input = cx.new(|cx| {
            let mut state = crate::i18n::input(window, cx, || "00:00:00");
            state.set_value("00:00:00", window, cx);
            state
        });
        let clip_end_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!("留空到结尾", "留空至結尾", "End of file")
            })
        });

        let target_size_mb_input = cx.new(|cx| {
            let mut state = crate::i18n::input(window, cx, || "25");
            state.set_value("25", window, cx);
            state
        });
        let live_url_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "直播流地址（https://…/live.m3u8）",
                    "直播串流網址（https://…/live.m3u8）",
                    "Live stream URL (https://…/live.m3u8)"
                )
            })
        });
        let live_title_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "标题（留空自动识别）",
                    "標題（留空自動識別）",
                    "Title (optional)"
                )
            })
        });
        let live_delay_mins_input = cx.new(|cx| {
            let mut state = crate::i18n::input(window, cx, || {
                tr!(
                    "延迟开始（分钟，0=立即）",
                    "延遲開始（分鐘，0=立即）",
                    "Start delay (min, 0=now)"
                )
            });
            state.set_value("0", window, cx);
            state
        });
        let live_duration_mins_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "定时停止（分钟，可空）",
                    "定時停止（分鐘，可空）",
                    "Stop after (min, optional)"
                )
            })
        });
        let live_segment_mins_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!(
                    "定时分段（分钟，可空）",
                    "定時分段（分鐘，可空）",
                    "Split every (min, optional)"
                )
            })
        });

        let service_init = tasks.read(cx).service().clone();
        let jobs = service_init.toolbox_jobs();
        let transcode_jobs = service_init.transcode_list().unwrap_or_default();
        let live_reservations = service_init.live_reservation_list().unwrap_or_default();
        let _tasks_sub = cx.subscribe(&tasks, |this: &mut Self, tasks, event: &TasksEvent, cx| {
            let svc = tasks.read(cx).service();
            match event {
                TasksEvent::ToolboxChanged => {
                    this.jobs = svc.toolbox_jobs();
                    cx.notify();
                }
                TasksEvent::TranscodeChanged => {
                    if let Ok(list) = svc.transcode_list() {
                        this.transcode_jobs = list;
                    }
                    cx.notify();
                }
                TasksEvent::TranscodeConfigChanged => {
                    this.refresh_transcode_env(cx);
                    cx.notify();
                }
                TasksEvent::LiveReservationChanged => {
                    if let Ok(list) = svc.live_reservation_list() {
                        this.live_reservations = list;
                    }
                    cx.notify();
                }
                _ => {}
            }
        });

        let mut view = Self {
            tasks,
            home,
            mode: ToolboxMode::Remux,
            clip_submode: ClipConcatSubmode::Clip,
            source_path: None,
            probing: false,
            probe_error: None,
            probe: None,
            track_edits: BTreeMap::new(),
            extract_streams: BTreeSet::new(),
            audio_format: AudioExportFormat::Auto,
            target_container: TargetContainer::Mp4,
            preserve_chapters: true,
            preserve_cover: true,
            preserve_metadata: true,
            subtitle_policy: SubtitleCompatPolicy::ConvertToMovText,
            compat: None,
            compat_error: None,
            compat_checking: false,
            external_audios: Vec::new(),
            external_subtitles: Vec::new(),
            clip_start_input,
            clip_end_input,
            keyframe_align: None,
            keyframe_probing: false,
            concat_inputs: Vec::new(),
            concat_chapters: true,
            output_dir: None,
            conflict: ConflictPolicy::AutoNumber,
            feedback: None,
            jobs,
            transcode_env: None,
            transcode_probing: false,
            transcode_jobs,
            transcode_preset: TranscodePresetChoice::CompatibleMp4,
            target_size_mb_input,
            target_size_codec: TargetVideoCodec::H264,
            mp3_bitrate_kbps: 192,
            live_reservations,
            live_url_input,
            live_title_input,
            live_delay_mins_input,
            live_duration_mins_input,
            live_segment_mins_input,
            probe_task: None,
            compat_task: None,
            keyframe_task: None,
            transcode_probe_task: None,
            keyframe_cancel: None,
            _tasks_sub,
        };
        if let Some(path) = initial_path {
            view.load_source(path, cx);
        }
        view.refresh_transcode_env(cx);
        view
    }

    /// 载入本地媒体文件并触发后台离线探测。
    pub fn load_source(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // 切文件时先取消并清理旧文件的预检与关键帧扫描任务
        self.compat_task = None;
        self.compat_checking = false;
        self.compat = None;
        self.compat_error = None;
        if let Some(cancel) = self.keyframe_cancel.take() {
            cancel.cancel();
        }
        self.keyframe_task = None;
        self.keyframe_probing = false;
        self.keyframe_align = None;

        self.source_path = Some(path.clone());
        self.probing = true;
        self.probe_error = None;
        self.probe = None;
        self.feedback = None;
        self.track_edits.clear();
        self.extract_streams.clear();
        if self.concat_inputs.is_empty() {
            self.concat_inputs.push(path.clone());
        } else {
            self.concat_inputs[0] = path.clone();
        }
        let handle = self.tasks.read(cx).service().clone();
        let path_for_probe = path.clone();
        self.probe_task = Some(cx.spawn(async move |this, cx| {
            let join = handle.toolbox_probe(path_for_probe);
            let result = join.await;
            let _ = this.update(cx, |this, cx| {
                this.probing = false;
                match result {
                    Ok(Ok(probe)) => {
                        // 默认目标容器：源文件是 MP4/MOV 时默认建议 MKV，否则默认 MP4
                        let lower = probe.container.to_ascii_lowercase();
                        this.target_container = if lower.contains("mp4") || lower.contains("mov") {
                            TargetContainer::Mkv
                        } else {
                            TargetContainer::Mp4
                        };
                        for track in &probe.tracks {
                            this.track_edits.insert(
                                track.index,
                                TrackEdit {
                                    stream_index: track.index,
                                    selected: true,
                                    language: track.language.clone(),
                                    title: track.title.clone(),
                                    default: track.is_default,
                                },
                            );
                            if track.kind == StreamKind::Audio {
                                this.extract_streams.insert(track.index);
                            }
                        }
                        this.probe = Some(probe);
                        this.refresh_compatibility(cx);
                    }
                    Ok(Err(err)) => {
                        this.probe_error = Some(err.to_string());
                    }
                    Err(_) => {
                        this.probe_error = Some(
                            tr!(
                                "离线探测任务异常中止",
                                "離線探測任務異常中止",
                                "Offline probe aborted unexpectedly"
                            )
                            .to_owned(),
                        );
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn pick_source_file(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(
                tr!(
                    "选择本地媒体文件",
                    "選擇本機媒體檔案",
                    "Choose local media file"
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = picked.await
                && !paths.is_empty()
            {
                let path = paths.swap_remove(0);
                let _ = this.update(cx, |this, cx| this.load_source(path, cx));
            }
        })
        .detach();
    }

    pub(super) fn pick_output_dir(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择输出目录", "選擇輸出目錄", "Choose output folder").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = picked.await
                && !paths.is_empty()
            {
                let dir = paths.swap_remove(0);
                let _ = this.update(cx, |this, cx| {
                    this.output_dir = Some(dir);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn pick_external_subtitle(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(
                tr!(
                    "选择外挂软字幕（.srt / .vtt / .ass）",
                    "選擇外掛軟字幕（.srt / .vtt / .ass）",
                    "Choose subtitle files (.srt / .vtt / .ass)"
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update(cx, |this, cx| {
                    for path in paths {
                        let title = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Subtitle")
                            .to_owned();
                        this.external_subtitles.push(ExternalSubtitleDraft {
                            path,
                            language: Some("zho".to_owned()),
                            title,
                            default: this.external_subtitles.is_empty(),
                        });
                    }
                    this.refresh_compatibility(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn pick_external_audio(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(
                tr!(
                    "选择外挂音轨文件",
                    "選擇外掛音軌檔案",
                    "Choose audio track files"
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update(cx, |this, cx| {
                    for path in paths {
                        let title = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Audio")
                            .to_owned();
                        this.external_audios.push(ExternalAudioDraft {
                            path,
                            language: Some("eng".to_owned()),
                            title,
                            default: false,
                        });
                    }
                    this.refresh_compatibility(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn pick_concat_segments(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(
                tr!(
                    "选择要无损拼接的分段文件",
                    "選擇要無損拼接的分段檔案",
                    "Choose segments to concatenate"
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update(cx, |this, cx| {
                    for p in paths {
                        this.concat_inputs.push(p);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 后台刷新容器与轨道兼容性预检。
    pub(super) fn refresh_compatibility(&mut self, cx: &mut Context<Self>) {
        if self.mode == ToolboxMode::ExtractAudio
            || matches!(
                self.mode,
                ToolboxMode::Transcode | ToolboxMode::LiveReservation
            )
            || (self.mode == ToolboxMode::ClipConcat
                && self.clip_submode == ClipConcatSubmode::Concat)
        {
            self.compat_task = None;
            self.compat = None;
            self.compat_error = None;
            self.compat_checking = false;
            return;
        }
        let Some(req) = self.build_remux_request_preview(cx) else {
            self.compat_task = None;
            self.compat = None;
            self.compat_error = None;
            self.compat_checking = false;
            return;
        };
        self.compat_checking = true;
        self.compat_error = None;
        let handle = self.tasks.read(cx).service().clone();
        self.compat_task = Some(cx.spawn(async move |this, cx| {
            let join = handle.toolbox_check_compatibility(req);
            let res = join.await;
            let _ = this.update(cx, |this, cx| {
                this.compat_checking = false;
                match res {
                    Ok(Ok(report)) => {
                        this.compat = Some(report);
                        this.compat_error = None;
                    }
                    Ok(Err(err)) => {
                        this.compat = None;
                        this.compat_error = Some(err.to_string());
                    }
                    Err(_) => {
                        this.compat = None;
                        this.compat_error = Some(
                            tr!(
                                "兼容性预检任务异常中止",
                                "相容性預檢任務異常中止",
                                "Compatibility check aborted unexpectedly"
                            )
                            .to_owned(),
                        );
                    }
                }
                cx.notify();
            });
        }));
    }

    /// 离线探测当前输入起点对应的最近关键帧时刻。
    pub(super) fn probe_clip_keyframe(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.source_path.clone() else {
            return;
        };
        let raw_start = self.clip_start_input.read(cx).value().to_string();
        let start_us = match parse_user_timestamp_us(&raw_start) {
            Ok(v) => v,
            Err(err) => {
                self.feedback = Some((err.to_string(), true));
                cx.notify();
                return;
            }
        };
        if let Some(prev) = self.keyframe_cancel.take() {
            prev.cancel();
        }
        let cancel = CancelToken::new();
        self.keyframe_cancel = Some(cancel.clone());
        self.feedback = None;
        self.keyframe_probing = true;
        let handle = self.tasks.read(cx).service().clone();
        self.keyframe_task = Some(cx.spawn(async move |this, cx| {
            let res = handle.toolbox_probe_keyframe(path, start_us, cancel).await;
            let _ = this.update(cx, |this, cx| {
                this.keyframe_probing = false;
                match res {
                    Ok(Ok(align)) => this.keyframe_align = Some(align),
                    Ok(Err(err)) => this.feedback = Some((err.to_string(), true)),
                    Err(_) => {}
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn set_target_container(
        &mut self,
        container: TargetContainer,
        cx: &mut Context<Self>,
    ) {
        if self.target_container != container {
            self.target_container = container;
            self.refresh_compatibility(cx);
            cx.notify();
        }
    }

    pub(super) fn toggle_track_selected(&mut self, stream_index: usize, cx: &mut Context<Self>) {
        if let Some(edit) = self.track_edits.get_mut(&stream_index) {
            edit.selected = !edit.selected;
            self.refresh_compatibility(cx);
            cx.notify();
        }
    }

    pub(super) fn toggle_track_default(&mut self, stream_index: usize, cx: &mut Context<Self>) {
        if let Some(edit) = self.track_edits.get_mut(&stream_index) {
            edit.default = !edit.default;
            cx.notify();
        }
    }

    pub(super) fn cycle_track_language(&mut self, stream_index: usize, cx: &mut Context<Self>) {
        const LANGS: [Option<&str>; 5] = [Some("zho"), Some("eng"), Some("jpn"), Some("kor"), None];
        if let Some(edit) = self.track_edits.get_mut(&stream_index) {
            let cur_pos = LANGS
                .iter()
                .position(|l| l.map(str::to_owned) == edit.language)
                .unwrap_or(LANGS.len() - 1);
            edit.language = LANGS[(cur_pos + 1) % LANGS.len()].map(str::to_owned);
            cx.notify();
        }
    }

    pub(super) fn cycle_ext_sub_language(&mut self, idx: usize, cx: &mut Context<Self>) {
        const LANGS: [&str; 4] = ["zho", "eng", "jpn", "kor"];
        if let Some(item) = self.external_subtitles.get_mut(idx) {
            let pos = item
                .language
                .as_deref()
                .and_then(|l| LANGS.iter().position(|x| *x == l))
                .unwrap_or(LANGS.len() - 1);
            item.language = Some(LANGS[(pos + 1) % LANGS.len()].to_owned());
            cx.notify();
        }
    }

    pub(super) fn cycle_ext_audio_language(&mut self, idx: usize, cx: &mut Context<Self>) {
        const LANGS: [&str; 4] = ["zho", "eng", "jpn", "kor"];
        if let Some(item) = self.external_audios.get_mut(idx) {
            let pos = item
                .language
                .as_deref()
                .and_then(|l| LANGS.iter().position(|x| *x == l))
                .unwrap_or(LANGS.len() - 1);
            item.language = Some(LANGS[(pos + 1) % LANGS.len()].to_owned());
            cx.notify();
        }
    }

    pub(super) fn toggle_extract_stream(&mut self, stream_index: usize, cx: &mut Context<Self>) {
        if !self.extract_streams.remove(&stream_index) {
            self.extract_streams.insert(stream_index);
        }
        cx.notify();
    }

    pub(super) fn preview_output_path(&self) -> Option<PathBuf> {
        let input = match self.mode {
            ToolboxMode::ClipConcat if self.clip_submode == ClipConcatSubmode::Concat => {
                self.concat_inputs.first()?
            }
            _ => self.source_path.as_ref()?,
        };
        if self.mode == ToolboxMode::ExtractAudio {
            let first_track = self.probe.as_ref().and_then(|p| {
                self.extract_streams
                    .iter()
                    .next()
                    .and_then(|idx| p.tracks.iter().find(|t| t.index == *idx))
            });
            let ext = match self.audio_format {
                AudioExportFormat::Auto => first_track
                    .and_then(|t| t.recommended_audio_ext.as_deref())
                    .unwrap_or("mka"),
                fmt => fmt.extension().unwrap_or("mka"),
            };
            let suffix = first_track
                .and_then(|t| t.language.as_deref())
                .map(|l| format!("track1.{l}"))
                .unwrap_or_else(|| "track1".to_owned());
            let mut path = default_output_path(input, &suffix, ext).ok()?;
            if let Some(dir) = &self.output_dir
                && let Some(name) = path.file_name()
            {
                path = dir.join(name);
            }
            return Some(path);
        }
        let suffix = match self.mode {
            ToolboxMode::Remux => "remux",
            ToolboxMode::ExtractAudio => "track1",
            ToolboxMode::MuxExternal => "mux",
            ToolboxMode::ClipConcat => match self.clip_submode {
                ClipConcatSubmode::Clip => "clip",
                ClipConcatSubmode::Concat => "concat",
            },
            ToolboxMode::Transcode | ToolboxMode::LiveReservation => return None,
        };
        let ext = self.target_container.extension();
        let mut path = default_output_path(input, suffix, ext).ok()?;
        if let Some(dir) = &self.output_dir
            && let Some(name) = path.file_name()
        {
            path = dir.join(name);
        }
        Some(path)
    }

    fn build_remux_request_preview(&self, cx: &gpui_kit::App) -> Option<RemuxRequest> {
        let input = self.source_path.clone()?;
        let tracks: Vec<TrackSelection> = self
            .track_edits
            .values()
            .filter(|e| e.selected)
            .map(|e| TrackSelection {
                stream_index: e.stream_index,
                language: e.language.clone(),
                title: e.title.clone(),
                default: Some(e.default),
                forced: None,
            })
            .collect();
        let (external_audios, external_subtitles) = if self.mode == ToolboxMode::MuxExternal {
            (
                self.external_audios
                    .iter()
                    .map(|a| ExternalAudioInput {
                        path: a.path.clone(),
                        stream_index: None,
                        language: a.language.clone(),
                        title: (!a.title.trim().is_empty()).then(|| a.title.clone()),
                        default: a.default,
                    })
                    .collect(),
                self.external_subtitles
                    .iter()
                    .map(|s| ExternalSubtitleInput {
                        path: s.path.clone(),
                        language: s.language.clone(),
                        title: (!s.title.trim().is_empty()).then(|| s.title.clone()),
                        default: s.default,
                        forced: false,
                    })
                    .collect(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let clip = if self.mode == ToolboxMode::ClipConcat
            && self.clip_submode == ClipConcatSubmode::Clip
        {
            let s_raw = self.clip_start_input.read(cx).value().to_string();
            let e_raw = self.clip_end_input.read(cx).value().to_string();
            let start_us = parse_user_timestamp_us(&s_raw).ok()?;
            let end_us = if e_raw.trim().is_empty() {
                None
            } else {
                Some(parse_user_timestamp_us(&e_raw).ok()?)
            };
            Some(ClipRange { start_us, end_us })
        } else {
            None
        };
        let output = self.preview_output_path();
        Some(RemuxRequest {
            input,
            output,
            container: self.target_container,
            tracks,
            external_audios,
            external_subtitles,
            clip,
            preserve_chapters: self.preserve_chapters,
            preserve_cover: self.preserve_cover,
            preserve_metadata: self.preserve_metadata,
            subtitle_policy: self.subtitle_policy,
            conflict: self.conflict,
        })
    }

    /// 发起后台离线无损处理。
    pub(super) fn start_operation(&mut self, cx: &mut Context<Self>) {
        self.feedback = None;
        let request = match self.mode {
            ToolboxMode::Remux | ToolboxMode::MuxExternal => {
                let Some(req) = self.build_remux_request_preview(cx) else {
                    self.feedback = Some((
                        tr!(
                            "请先选择本地媒体文件",
                            "請先選擇本機媒體檔案",
                            "Select a media file first"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                };
                if req.tracks.is_empty()
                    && req.external_audios.is_empty()
                    && req.external_subtitles.is_empty()
                {
                    self.feedback = Some((
                        tr!(
                            "请至少勾选一条轨道",
                            "請至少勾選一條軌道",
                            "Select at least one track"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                }
                ToolboxRequest::Remux(req)
            }
            ToolboxMode::ExtractAudio => {
                let Some(input) = self.source_path.clone() else {
                    return;
                };
                let audio_streams: Vec<usize> = self.extract_streams.iter().copied().collect();
                if audio_streams.is_empty() {
                    self.feedback = Some((
                        tr!(
                            "请至少勾选一条音轨进行提取",
                            "請至少勾選一條音軌進行提取",
                            "Select at least one audio track to extract"
                        )
                        .to_owned(),
                        true,
                    ));
                    cx.notify();
                    return;
                }
                ToolboxRequest::ExtractAudio(ExtractAudioRequest {
                    input,
                    output_dir: self.output_dir.clone(),
                    output_file: None,
                    audio_streams,
                    format: self.audio_format,
                    conflict: self.conflict,
                })
            }
            ToolboxMode::ClipConcat => match self.clip_submode {
                ClipConcatSubmode::Clip => {
                    let s_raw = self.clip_start_input.read(cx).value().to_string();
                    let e_raw = self.clip_end_input.read(cx).value().to_string();
                    if let Err(err) = parse_user_timestamp_us(&s_raw) {
                        self.feedback = Some((err.to_string(), true));
                        cx.notify();
                        return;
                    }
                    if !e_raw.trim().is_empty()
                        && let Err(err) = parse_user_timestamp_us(&e_raw)
                    {
                        self.feedback = Some((err.to_string(), true));
                        cx.notify();
                        return;
                    }
                    let Some(req) = self.build_remux_request_preview(cx) else {
                        return;
                    };
                    ToolboxRequest::Remux(req)
                }
                ClipConcatSubmode::Concat => {
                    if self.concat_inputs.len() < 2 {
                        self.feedback = Some((
                            tr!(
                                "无损拼接至少需要 2 个分段文件",
                                "無損拼接至少需要 2 個分段檔案",
                                "Select at least 2 segments to concatenate"
                            )
                            .to_owned(),
                            true,
                        ));
                        cx.notify();
                        return;
                    }
                    ToolboxRequest::Concat(ConcatRequest {
                        inputs: self.concat_inputs.clone(),
                        output: self.preview_output_path(),
                        container: self.target_container,
                        generate_chapters: self.concat_chapters,
                        preserve_cover: self.preserve_cover,
                        preserve_metadata: self.preserve_metadata,
                        conflict: self.conflict,
                    })
                }
            },
            ToolboxMode::Transcode | ToolboxMode::LiveReservation => return,
        };

        let service = self.tasks.read(cx).service().clone();
        match service.toolbox_start(request) {
            Ok(_) => {
                self.jobs = service.toolbox_jobs();
                self.feedback = Some((
                    tr!(
                        "已开始离线无损处理（零重编码，原文件保持不变）",
                        "已開始離線無損處理（零重編碼，原檔案保持不變）",
                        "Lossless offline job started (stream copy, source untouched)"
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

    pub(super) fn cancel_job(&mut self, id: ToolboxJobId, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        let _ = service.toolbox_cancel(id);
        self.jobs = service.toolbox_jobs();
        cx.notify();
    }

    pub(super) fn clear_finished_jobs(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        service.toolbox_clear_finished();
        self.jobs = service.toolbox_jobs();
        cx.notify();
    }

    pub(super) fn reveal_output(&self, path: &std::path::Path, cx: &mut Context<Self>) {
        cx.reveal_path(path);
    }

    pub(super) fn running_jobs_count(&self) -> usize {
        let lossless = self
            .jobs
            .iter()
            .filter(|j| j.status == ToolboxJobStatus::Running)
            .count();
        let transcode = self
            .transcode_jobs
            .iter()
            .filter(|j| j.status.is_active())
            .count();
        lossless + transcode
    }
}
