//! 统一媒体处理工作台（`ToolboxView`）：
//! 占满顶栏以下的全宽工作台覆层，集成「左侧流水线预设与独立后台处理队列 + 右侧多轨时间线与横向模块化组装流水线」。
//!
//! 架构约束：
//! - 所有内置步骤与协议第 3 版插件步骤均通过 `service.postprocess_presets()` 动态聚合的
//!   `PipelineStepCatalogItem` 渲染，主程序代码零特定插件名硬编码；
//! - 源媒体文件全程只读，结果经后台独立队列写入新文件（重名自动编号），绝不抢占网络下载并发名额。

mod pipeline;
mod sidebar;
mod timeline;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gpui_kit::component::input::InputState;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, PathPromptOptions, Subscription, Task, Window,
};
use solen_app::toolbox::{
    ConflictPolicy, MediaProbe, StreamKind, format_timestamp_us, parse_user_timestamp_us,
};
use solen_app::{
    AutoTriggerRule, NewPipelineJobRequest, PROCESSOR_LOSSLESS, PipelineJob, PipelineJobId,
    PipelinePreset, PipelineStep, PipelineStepCatalogItem, SavePipelinePreset, TaskId,
    TranscodeEnvReport, is_pipeline_all_lossless, normalize_step_uids,
};

use crate::tasks::{Tasks, TasksEvent};

/// 媒体处理工作台向主窗口发出的事件。
pub enum ToolboxEvent {
    Dismissed,
    /// 用户点击「前往插件市场扩展…」时请求主窗口切换至插件管理页。
    OpenPlugins,
}

/// 当前展开的真实浮动下拉菜单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenMenu {
    None,
    /// 顶栏「新下载自动应用 ▾」
    AutoTrigger,
    /// 流水线画布「+ 添加步骤 ▾」
    AddStep,
    /// 时间线区「选择/切换媒体文件 ▾」
    SwitchFile,
}

/// 媒体处理工作台主视图状态。
pub struct ToolboxView {
    pub(super) tasks: Entity<Tasks>,
    pub(super) home: Option<PathBuf>,
    /// 所有持久化预设与动态聚合的可用步骤目录
    pub(super) presets: Vec<PipelinePreset>,
    pub(super) catalog: Vec<PipelineStepCatalogItem>,
    /// 当前正在编辑的预设编号（`None` 表示尚未保存的新建预设草稿）
    pub(super) active_preset_id: Option<String>,
    pub(super) preset_name_input: Entity<InputState>,
    pub(super) auto_trigger: AutoTriggerRule,
    pub(super) steps: Vec<PipelineStep>,
    pub(super) selected_step: Option<usize>,
    pub(super) dirty: bool,
    pub(super) next_step_seq: usize,
    /// 为当前选中步骤的字符串参数维护的输入框映射（按参数 `key` 索引）
    pub(super) param_text_inputs: BTreeMap<String, Entity<InputState>>,
    pub(super) param_inputs_step_uid: Option<String>,
    /// 当前载入的本地媒体文件（`None` 时处于纯预设编辑态）
    pub(super) source_path: Option<PathBuf>,
    pub(super) source_task_id: Option<TaskId>,
    pub(super) probing: bool,
    pub(super) probe_error: Option<String>,
    pub(super) probe: Option<MediaProbe>,
    /// 时间线保留勾选的源轨道下标集合与入出点输入框
    pub(super) selected_streams: BTreeSet<usize>,
    pub(super) clip_start_input: Entity<InputState>,
    pub(super) clip_end_input: Entity<InputState>,
    /// 通过时间线按钮挂载的外挂字幕/音轨路径（同步到 `mux-external` 步骤）
    pub(super) external_subtitle_path: Option<PathBuf>,
    pub(super) external_audio_path: Option<PathBuf>,
    /// 自定义输出目录（`None` 时默认与源文件同目录）
    pub(super) output_dir: Option<PathBuf>,
    /// 后台多步流水线作业实时快照
    pub(super) jobs: Vec<PipelineJob>,
    /// 本地 FFmpeg / 硬件编码环境探测摘要（供硬件编码步骤参考）
    pub(super) transcode_env: Option<TranscodeEnvReport>,
    /// 当前打开的浮动下拉菜单
    pub(super) open_menu: OpenMenu,
    /// 浮动下拉触发器坐标测量存储（用于自动上下翻转防裁切）
    pub(super) anchors: crate::widgets::AnchorStore,
    /// 最近一次操作的局部反馈（内容, 是否错误）
    pub(super) feedback: Option<(String, bool)>,
    /// 后台异步探测任务句柄
    probe_task: Option<Task<()>>,
    transcode_probe_task: Option<Task<()>>,
    _name_sub: Subscription,
    _tasks_sub: Subscription,
}

impl EventEmitter<ToolboxEvent> for ToolboxView {}

impl ToolboxView {
    pub fn new(
        tasks: Entity<Tasks>,
        home: Option<PathBuf>,
        initial_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let preset_name_input = cx.new(|cx| {
            crate::i18n::input(window, cx, || {
                tr!("输入预设名称…", "輸入預設名稱…", "Preset name…")
            })
        });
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

        let svc = tasks.read(cx).service().clone();
        let report = svc.postprocess_catalog().ok();
        let presets = report
            .as_ref()
            .map(|r| r.presets.clone())
            .unwrap_or_default();
        let catalog = report
            .map(|r| r.catalog)
            .unwrap_or_else(solen_app::builtin_step_catalog);
        let jobs = svc.postprocess_list().unwrap_or_default();

        let _name_sub = cx.observe(&preset_name_input, |this: &mut Self, _, cx| {
            let current = this.preset_name_input.read(cx).value().to_string();
            let saved_name = this
                .active_preset_id
                .as_deref()
                .and_then(|id| this.presets.iter().find(|p| p.id == id))
                .map(display_preset_name);
            if saved_name.as_deref().is_some_and(|n| n != current.trim()) {
                this.dirty = true;
            }
            cx.notify();
        });

        let _tasks_sub = cx.subscribe(&tasks, |this: &mut Self, tasks, event: &TasksEvent, cx| {
            let svc = tasks.read(cx).service();
            match event {
                TasksEvent::PostprocessChanged => {
                    if let Ok(list) = svc.postprocess_list() {
                        this.jobs = list;
                    }
                    cx.notify();
                }
                TasksEvent::PostprocessPresetsChanged | TasksEvent::PluginsChanged => {
                    if let Ok(report) = svc.postprocess_catalog() {
                        this.presets = report.presets;
                        this.catalog = report.catalog;
                        // 若当前选中的预设在外部被删，回退到首条预设
                        if let Some(active_id) = this.active_preset_id.clone()
                            && !this.presets.iter().any(|p| p.id == active_id)
                        {
                            this.active_preset_id = None;
                        }
                    }
                    cx.notify();
                }
                TasksEvent::TranscodeConfigChanged => {
                    this.refresh_transcode_env(cx);
                }
                _ => {}
            }
        });

        let mut view = Self {
            tasks,
            home,
            presets,
            catalog,
            active_preset_id: None,
            preset_name_input,
            auto_trigger: AutoTriggerRule::Manual,
            steps: Vec::new(),
            selected_step: None,
            dirty: false,
            next_step_seq: 100,
            param_text_inputs: BTreeMap::new(),
            param_inputs_step_uid: None,
            source_path: None,
            source_task_id: None,
            probing: false,
            probe_error: None,
            probe: None,
            selected_streams: BTreeSet::new(),
            clip_start_input,
            clip_end_input,
            external_subtitle_path: None,
            external_audio_path: None,
            output_dir: None,
            jobs,
            transcode_env: None,
            open_menu: OpenMenu::None,
            anchors: crate::widgets::AnchorStore::new(),
            feedback: None,
            probe_task: None,
            transcode_probe_task: None,
            _name_sub,
            _tasks_sub,
        };

        if let Some(first_id) = view.presets.first().map(|p| p.id.clone()) {
            view.select_preset(&first_id, window, cx);
        } else {
            view.create_new_preset(window, cx);
        }
        view.refresh_transcode_env(cx);
        if let Some(path) = initial_path {
            view.load_source(path, None, window, cx);
        }
        view
    }

    /// 供主窗口处理 `Esc` 键：若当前展开了下拉菜单则仅收起菜单并返回 `true`，否则返回 `false` 交由主窗口关闭工作台。
    pub fn dismiss_open_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if self.open_menu != OpenMenu::None {
            self.open_menu = OpenMenu::None;
            cx.notify();
            return true;
        }
        false
    }

    /// 从外部（如已完成任务舞台点击「媒体处理」）直接带入一个本地媒体文件并可选切换预设。
    pub fn open_with_file(
        &mut self,
        path: PathBuf,
        source_task_id: Option<TaskId>,
        preset_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pid) = preset_id {
            self.select_preset(pid, window, cx);
        }
        self.load_source(path, source_task_id, window, cx);
    }

    /// 选中并载入一条持久化预设到右侧组装画布。
    pub fn select_preset(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preset) = self.presets.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        let shown_name = display_preset_name(&preset);
        self.active_preset_id = Some(preset.id.clone());
        self.preset_name_input.update(cx, |state, cx| {
            state.set_value(shown_name, window, cx);
        });
        self.auto_trigger = preset.auto_trigger;
        self.steps = preset.steps;
        normalize_step_uids(&mut self.steps);
        self.selected_step = (!self.steps.is_empty()).then_some(0);
        self.dirty = false;
        self.open_menu = OpenMenu::None;
        self.feedback = None;
        self.sync_timeline_from_steps(window, cx);
        self.rebuild_param_inputs(window, cx);
        cx.notify();
    }

    /// 新建一条空白草稿预设（默认放入 1 个「无损转封装」步骤便于直接增删组装）。
    pub fn create_new_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_name = tr!("新建处理预设", "新建處理預設", "New Processing Preset").to_owned();
        self.active_preset_id = None;
        self.preset_name_input.update(cx, |state, cx| {
            state.set_value(default_name, window, cx);
        });
        self.auto_trigger = AutoTriggerRule::Manual;
        let template = self
            .catalog
            .iter()
            .find(|c| c.processor == PROCESSOR_LOSSLESS && c.action == "remux")
            .or_else(|| self.catalog.first())
            .cloned();
        let first_step = template.map(|item| {
            let uid = self.alloc_step_uid();
            item.instantiate(uid)
        });
        self.steps = first_step.into_iter().collect();
        self.selected_step = (!self.steps.is_empty()).then_some(0);
        self.dirty = true;
        self.open_menu = OpenMenu::None;
        self.feedback = None;
        self.sync_timeline_from_steps(window, cx);
        self.rebuild_param_inputs(window, cx);
        cx.notify();
    }

    pub(super) fn alloc_step_uid(&mut self) -> String {
        self.next_step_seq += 1;
        format!("step-{}", self.next_step_seq)
    }

    pub(super) fn catalog_item<'a>(
        &'a self,
        processor: &str,
        action: &str,
    ) -> Option<&'a PipelineStepCatalogItem> {
        self.catalog
            .iter()
            .find(|c| c.processor == processor && c.action == action)
    }

    pub(super) fn is_all_lossless(&self) -> bool {
        is_pipeline_all_lossless(&self.steps, &self.catalog)
    }

    pub(super) fn active_jobs_count(&self) -> usize {
        self.jobs.iter().filter(|j| j.status.is_active()).count()
    }

    /// 将当前画布草稿保存（或更新）到 SQLite 持久化预设库，全应用下拉即时生效。
    pub(super) fn save_current_preset(
        &mut self,
        as_new: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_steps_from_inputs(cx);
        let mut name = self.preset_name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            name = tr!("未命名预设", "未命名預設", "Untitled Preset").to_owned();
        }
        if as_new {
            let suffix = tr!("副本", "副本", "Copy");
            name = format!("{name} ({suffix})");
        }
        let req = SavePipelinePreset {
            id: if as_new {
                None
            } else {
                self.active_preset_id.clone()
            },
            name,
            auto_trigger: self.auto_trigger.clone(),
            steps: self.steps.clone(),
        };
        let service = self.tasks.read(cx).service().clone();
        match service.postprocess_save_preset(req) {
            Ok(saved) => {
                if let Ok(report) = service.postprocess_catalog() {
                    self.presets = report.presets;
                    self.catalog = report.catalog;
                }
                self.active_preset_id = Some(saved.id.clone());
                self.preset_name_input.update(cx, |state, cx| {
                    state.set_value(saved.name.clone(), window, cx);
                });
                self.dirty = false;
                self.feedback = Some((
                    tr_format!(
                        "已保存预设「{}」",
                        "已儲存預設「{}」",
                        "Saved preset \"{}\"",
                        saved.name
                    ),
                    false,
                ));
            }
            Err(err) => {
                self.feedback = Some((crate::i18n::error(&err), true));
            }
        }
        cx.notify();
    }

    /// 删除指定自定义预设。
    pub(super) fn delete_preset(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        match service.postprocess_delete_preset(id) {
            Ok(true) => {
                if let Ok(report) = service.postprocess_catalog() {
                    self.presets = report.presets;
                    self.catalog = report.catalog;
                }
                if self.active_preset_id.as_deref() == Some(id) {
                    if let Some(first_id) = self.presets.first().map(|p| p.id.clone()) {
                        self.select_preset(&first_id, window, cx);
                    } else {
                        self.create_new_preset(window, cx);
                    }
                }
                self.feedback = Some((
                    tr!("已删除预设", "已刪除預設", "Preset deleted").to_owned(),
                    false,
                ));
            }
            Ok(false) => {}
            Err(err) => {
                self.feedback = Some((crate::i18n::error(&err), true));
            }
        }
        cx.notify();
    }

    /// 退出文件载入，回到纯预设编辑态。
    pub(super) fn clear_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.probe_task = None;
        self.source_path = None;
        self.source_task_id = None;
        self.probing = false;
        self.probe_error = None;
        self.probe = None;
        self.selected_streams.clear();
        self.clip_start_input.update(cx, |state, cx| {
            state.set_value("00:00:00", window, cx);
        });
        self.clip_end_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.open_menu = OpenMenu::None;
        cx.notify();
    }

    /// 弹出系统文件选择器载入本地媒体文件。
    pub(super) fn pick_source_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = OpenMenu::None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(
                tr!(
                    "选择要处理的本地媒体文件",
                    "選擇要處理的本機媒體檔案",
                    "Select a local media file"
                )
                .into(),
            ),
        });
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.pop() else {
                return;
            };
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.load_source(path, None, window, cx);
                });
            });
        })
        .detach();
    }

    /// 载入指定路径的本地媒体文件并异步调用 `solen_toolbox::probe` 探测多轨信息。
    pub(super) fn load_source(
        &mut self,
        path: PathBuf,
        source_task_id: Option<TaskId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.source_path = Some(path.clone());
        self.source_task_id = source_task_id;
        self.probing = true;
        self.probe_error = None;
        self.probe = None;
        self.selected_streams.clear();
        self.open_menu = OpenMenu::None;
        self.feedback = None;
        self.clip_start_input.update(cx, |state, cx| {
            state.set_value("00:00:00", window, cx);
        });
        self.clip_end_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });

        let service = self.tasks.read(cx).service().clone();
        let handle = service.toolbox_probe(path);
        self.probe_task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            let _ = this.update(cx, |this, cx| {
                this.probing = false;
                match result {
                    Ok(Ok(probe)) => {
                        this.selected_streams = probe
                            .tracks
                            .iter()
                            .filter(|t| !t.is_attached_pic)
                            .map(|t| t.index)
                            .collect();
                        this.probe = Some(probe);
                        this.probe_error = None;
                    }
                    Ok(Err(err)) => {
                        this.probe = None;
                        this.probe_error = Some(err.to_string());
                    }
                    Err(join) => {
                        this.probe = None;
                        this.probe_error = Some(join.to_string());
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 刷新 FFmpeg 与 GPU 硬件加速环境摘要（供硬件编码步骤展示）。
    pub(super) fn refresh_transcode_env(&mut self, cx: &mut Context<Self>) {
        let service = self.tasks.read(cx).service().clone();
        let handle = service.transcode_probe_env();
        self.transcode_probe_task = Some(cx.spawn(async move |this, cx| {
            if let Ok(Ok(report)) = handle.await {
                let _ = this.update(cx, |this, cx| {
                    this.transcode_env = Some(report);
                    cx.notify();
                });
            }
        }));
    }

    /// 弹出系统文件夹选择器设置自定义输出目录。
    pub(super) fn pick_output_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                tr!(
                    "选择成品输出目录",
                    "選擇成品輸出目錄",
                    "Select output folder"
                )
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            if let Some(dir) = paths.pop() {
                let _ = this.update(cx, |this, cx| {
                    this.output_dir = Some(dir);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 弹出系统文件选择器挂载外挂字幕或外挂音轨，并自动同步到 `mux-external` 步骤。
    pub(super) fn pick_external_track(
        &mut self,
        is_subtitle: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = if is_subtitle {
            tr!(
                "选择外挂字幕文件（.srt / .vtt / .ass）",
                "選擇外掛字幕檔案（.srt / .vtt / .ass）",
                "Select external subtitle (.srt / .vtt / .ass)"
            )
        } else {
            tr!(
                "选择外挂音轨文件（.m4a / .mp3 / .flac / .opus）",
                "選擇外掛音軌檔案（.m4a / .mp3 / .flac / .opus）",
                "Select external audio track"
            )
        };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.pop() else {
                return;
            };
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.attach_external_track(is_subtitle, path, window, cx);
                });
            });
        })
        .detach();
    }

    pub(super) fn attach_external_track(
        &mut self,
        is_subtitle: bool,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = if is_subtitle {
            self.external_subtitle_path = Some(path.clone());
            "subtitle_path"
        } else {
            self.external_audio_path = Some(path.clone());
            "audio_path"
        };
        let path_str = path.to_string_lossy().into_owned();
        if let Some(idx) = self
            .steps
            .iter()
            .position(|s| s.processor == PROCESSOR_LOSSLESS && s.action == "mux-external")
        {
            self.steps[idx]
                .params
                .insert(key.to_owned(), serde_json::Value::String(path_str));
            self.selected_step = Some(idx);
        } else if let Some(item) = self
            .catalog_item(PROCESSOR_LOSSLESS, "mux-external")
            .cloned()
        {
            let uid = self.alloc_step_uid();
            let mut step = item.instantiate(uid);
            step.params
                .insert(key.to_owned(), serde_json::Value::String(path_str));
            let insert_at = self
                .steps
                .iter()
                .position(|s| s.processor == PROCESSOR_LOSSLESS && s.action == "trim-tracks")
                .map_or(0, |i| i + 1);
            self.steps.insert(insert_at, step);
            self.selected_step = Some(insert_at);
        }
        self.dirty = true;
        self.rebuild_param_inputs(window, cx);
        cx.notify();
    }

    pub(super) fn clear_external_track(
        &mut self,
        is_subtitle: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = if is_subtitle {
            self.external_subtitle_path = None;
            "subtitle_path"
        } else {
            self.external_audio_path = None;
            "audio_path"
        };
        for step in &mut self.steps {
            if step.processor == PROCESSOR_LOSSLESS && step.action == "mux-external" {
                step.params
                    .insert(key.to_owned(), serde_json::Value::String(String::new()));
            }
        }
        self.dirty = true;
        self.rebuild_param_inputs(window, cx);
        cx.notify();
    }

    /// 切换时间线某条轨道的保留勾选状态，并与 `trim-tracks` 步骤联动。
    pub(super) fn toggle_stream_selected(
        &mut self,
        stream_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_streams.contains(&stream_index) {
            if self.selected_streams.len() <= 1 {
                self.feedback = Some((
                    tr!(
                        "至少需要保留 1 条轨道",
                        "至少需要保留 1 條軌道",
                        "At least one track must remain selected"
                    )
                    .to_owned(),
                    true,
                ));
                cx.notify();
                return;
            }
            self.selected_streams.remove(&stream_index);
        } else {
            self.selected_streams.insert(stream_index);
        }
        self.ensure_trim_tracks_synced(window, cx);
        cx.notify();
    }

    /// 校验并同步时间线入出点与轨道勾选到 `trim-tracks` 步骤（若不含 `trim-tracks` 且存在有效筛选/裁切则自动前置插入）。
    pub(super) fn sync_trim_tracks_into_steps(&mut self, cx: &Context<Self>) -> Result<(), String> {
        let start_raw = self.clip_start_input.read(cx).value().trim().to_owned();
        let end_raw = self.clip_end_input.read(cx).value().trim().to_owned();
        let start_us = if start_raw.is_empty() || start_raw == "00:00:00" || start_raw == "0:00" {
            None
        } else {
            Some(parse_user_timestamp_us(&start_raw).map_err(|_| {
                tr_format!(
                    "入点时间格式无效（{start_raw}），请使用 HH:MM:SS 或 MM:SS",
                    "入點時間格式無效（{start_raw}），請使用 HH:MM:SS 或 MM:SS",
                    "Invalid start timestamp ({start_raw}); use HH:MM:SS or MM:SS"
                )
            })?)
        };
        let end_us = if end_raw.is_empty() {
            None
        } else {
            Some(parse_user_timestamp_us(&end_raw).map_err(|_| {
                tr_format!(
                    "出点时间格式无效（{end_raw}），请使用 HH:MM:SS 或 MM:SS",
                    "出點時間格式無效（{end_raw}），請使用 HH:MM:SS 或 MM:SS",
                    "Invalid end timestamp ({end_raw}); use HH:MM:SS or MM:SS"
                )
            })?)
        };
        if let (Some(s), Some(e)) = (start_us, end_us)
            && e <= s
        {
            return Err(tr!(
                "出点时间必须晚于入点时间",
                "出點時間必須晚於入點時間",
                "End time must be later than start time"
            )
            .to_owned());
        }
        let total_tracks = self.probe.as_ref().map_or(0, |p| {
            p.tracks.iter().filter(|t| !t.is_attached_pic).count()
        });
        let tracks_filtered = total_tracks > 0 && self.selected_streams.len() < total_tracks;

        let idx = match self
            .steps
            .iter()
            .position(|s| s.processor == PROCESSOR_LOSSLESS && s.action == "trim-tracks")
        {
            Some(i) => i,
            None => {
                if !tracks_filtered && start_us.is_none() && end_us.is_none() {
                    return Ok(());
                }
                let Some(item) = self
                    .catalog_item(PROCESSOR_LOSSLESS, "trim-tracks")
                    .cloned()
                else {
                    return Ok(());
                };
                let uid = self.alloc_step_uid();
                self.steps.insert(0, item.instantiate(uid));
                self.selected_step = Some(0);
                // 切换选中步骤后立刻清空旧步骤文本输入框映射，防止跨步骤回写污染
                self.param_text_inputs.clear();
                self.param_inputs_step_uid = None;
                self.dirty = true;
                0
            }
        };

        let step = &mut self.steps[idx];
        match start_us {
            Some(v) => {
                step.params
                    .insert("start_us".to_owned(), serde_json::Value::from(v));
            }
            None => {
                step.params.remove("start_us");
            }
        }
        match end_us {
            Some(v) => {
                step.params
                    .insert("end_us".to_owned(), serde_json::Value::from(v));
            }
            None => {
                step.params.remove("end_us");
            }
        }
        if tracks_filtered {
            let list: Vec<serde_json::Value> = self
                .selected_streams
                .iter()
                .map(|i| serde_json::Value::from(*i as u64))
                .collect();
            step.params
                .insert("tracks".to_owned(), serde_json::Value::Array(list));
        } else {
            step.params.remove("tracks");
        }
        self.dirty = true;
        Ok(())
    }

    /// 将当前时间线入出点与轨道勾选同步写入 `trim-tracks` 步骤参数（同步后重建选中步骤输入框）。
    pub(super) fn ensure_trim_tracks_synced(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.sync_trim_tracks_into_steps(cx) {
            Ok(()) => {
                self.feedback = None;
                self.rebuild_param_inputs(window, cx);
            }
            Err(msg) => {
                self.feedback = Some((msg, true));
            }
        }
    }

    /// 切换预设时将步骤内已有的外挂路径与入出点同步到时间线控件。
    pub(super) fn sync_timeline_from_steps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.external_subtitle_path = None;
        self.external_audio_path = None;
        let mut start_text = "00:00:00".to_owned();
        let mut end_text = String::new();
        for step in &self.steps {
            if step.processor == PROCESSOR_LOSSLESS && step.action == "mux-external" {
                if let Some(sub) = step
                    .params
                    .get("subtitle_path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.external_subtitle_path = Some(PathBuf::from(sub));
                }
                if let Some(aud) = step
                    .params
                    .get("audio_path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.external_audio_path = Some(PathBuf::from(aud));
                }
            }
            if step.processor == PROCESSOR_LOSSLESS && step.action == "trim-tracks" {
                if let Some(us) = step
                    .params
                    .get("start_us")
                    .and_then(serde_json::Value::as_i64)
                {
                    start_text = format_timestamp_us(us);
                }
                if let Some(us) = step
                    .params
                    .get("end_us")
                    .and_then(serde_json::Value::as_i64)
                {
                    end_text = format_timestamp_us(us);
                }
            }
        }
        self.clip_start_input.update(cx, |state, cx| {
            state.set_value(start_text, window, cx);
        });
        self.clip_end_input.update(cx, |state, cx| {
            state.set_value(end_text, window, cx);
        });
    }

    /// 为当前选中步骤的 `String` 参数同步构建输入框实体。
    pub(super) fn rebuild_param_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.selected_step else {
            self.param_text_inputs.clear();
            self.param_inputs_step_uid = None;
            return;
        };
        let Some(step) = self.steps.get(idx).cloned() else {
            self.param_text_inputs.clear();
            self.param_inputs_step_uid = None;
            return;
        };
        let Some(item) = self.catalog_item(&step.processor, &step.action).cloned() else {
            self.param_text_inputs.clear();
            self.param_inputs_step_uid = Some(step.uid);
            return;
        };
        self.param_text_inputs.clear();
        self.param_inputs_step_uid = Some(step.uid.clone());
        for param in &item.params {
            if let solen_app::plugin::PostprocessParamSpec::String {
                key,
                default,
                placeholder,
                placeholder_i18n,
                ..
            } = param
            {
                let initial = step
                    .params
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(default)
                    .to_owned();
                let hint = placeholder
                    .as_deref()
                    .map(|p| crate::i18n::plugin(p, placeholder_i18n).to_owned())
                    .unwrap_or_default();
                let input = cx.new(|cx| {
                    let mut state = InputState::new(window, cx).placeholder(hint);
                    state.set_value(initial, window, cx);
                    state
                });
                self.param_text_inputs.insert(key.clone(), input);
            }
        }
    }

    /// 把当前步骤的字符串输入框内容与时间线入出点回写进 `self.steps`。
    pub(super) fn sync_steps_from_inputs(&mut self, cx: &Context<Self>) {
        if let Some(idx) = self.selected_step
            && let Some(step) = self.steps.get_mut(idx)
            && self.param_inputs_step_uid.as_deref() == Some(step.uid.as_str())
        {
            for (key, input) in &self.param_text_inputs {
                let value = input.read(cx).value().trim().to_owned();
                step.params
                    .insert(key.clone(), serde_json::Value::String(value));
            }
        }
        // 同步入出点输入框到已存在的 trim-tracks 步骤
        if let Some(step) = self
            .steps
            .iter_mut()
            .find(|s| s.processor == PROCESSOR_LOSSLESS && s.action == "trim-tracks")
        {
            let start_raw = self.clip_start_input.read(cx).value().trim().to_owned();
            let end_raw = self.clip_end_input.read(cx).value().trim().to_owned();
            if start_raw.is_empty() || start_raw == "00:00:00" || start_raw == "0:00" {
                step.params.remove("start_us");
            } else if let Ok(us) = parse_user_timestamp_us(&start_raw) {
                step.params
                    .insert("start_us".to_owned(), serde_json::Value::from(us));
            }
            if end_raw.is_empty() {
                step.params.remove("end_us");
            } else if let Ok(us) = parse_user_timestamp_us(&end_raw) {
                step.params
                    .insert("end_us".to_owned(), serde_json::Value::from(us));
            }
        }
    }

    /// 从当前画布提交一次后台多步流水线处理作业（自动将非默认入出点与轨道勾选同步入流水线，非法时间戳报错阻断）。
    pub(super) fn start_processing(&mut self, cx: &mut Context<Self>) {
        self.sync_steps_from_inputs(cx);
        if let Err(msg) = self.sync_trim_tracks_into_steps(cx) {
            self.feedback = Some((msg, true));
            cx.notify();
            return;
        }
        let Some(source_path) = self.source_path.clone() else {
            self.feedback = Some((
                tr!(
                    "请先选择一个本地媒体文件或已完成任务",
                    "請先選擇一個本機媒體檔案或已完成任務",
                    "Choose a local media file or completed task first"
                )
                .to_owned(),
                true,
            ));
            cx.notify();
            return;
        };
        let preset_name = self.preset_name_input.read(cx).value().trim().to_owned();
        let req = NewPipelineJobRequest {
            source_task_id: self.source_task_id,
            source_path: Some(source_path),
            preset_id: self.active_preset_id.clone(),
            preset_name: (!preset_name.is_empty()).then_some(preset_name),
            steps: Some(self.steps.clone()),
            output_dir: self.output_dir.clone(),
            conflict: ConflictPolicy::AutoNumber,
        };
        let res = self
            .tasks
            .update(cx, |tasks, cx| tasks.enqueue_postprocess(req, cx));
        match res {
            Ok(job) => {
                if let Ok(list) = self.tasks.read(cx).service().postprocess_list() {
                    self.jobs = list;
                }
                self.feedback = Some((
                    tr_format!(
                        "已加入处理队列：作业 #{}",
                        "已加入處理佇列：作業 #{}",
                        "Added to processing queue: job #{}",
                        job.id.0
                    ),
                    false,
                ));
            }
            Err(msg) => {
                self.feedback = Some((msg, true));
            }
        }
        cx.notify();
    }

    pub(super) fn cancel_job(&mut self, id: PipelineJobId, cx: &mut Context<Self>) {
        self.tasks
            .update(cx, |tasks, cx| tasks.cancel_postprocess(id, cx));
        if let Ok(list) = self.tasks.read(cx).service().postprocess_list() {
            self.jobs = list;
        }
        cx.notify();
    }

    pub(super) fn retry_job(&mut self, id: PipelineJobId, cx: &mut Context<Self>) {
        self.tasks
            .update(cx, |tasks, cx| tasks.retry_postprocess(id, cx));
        if let Ok(list) = self.tasks.read(cx).service().postprocess_list() {
            self.jobs = list;
        }
        cx.notify();
    }

    pub(super) fn remove_job(&mut self, id: PipelineJobId, cx: &mut Context<Self>) {
        let svc = self.tasks.read(cx).service().clone();
        let _ = svc.postprocess_remove(id);
        self.tasks
            .update(cx, |tasks, cx| tasks.refresh_postprocess_jobs(cx));
        if let Ok(list) = svc.postprocess_list() {
            self.jobs = list;
        }
        cx.notify();
    }

    pub(super) fn clear_finished_jobs(&mut self, cx: &mut Context<Self>) {
        let svc = self.tasks.read(cx).service().clone();
        let _ = svc.postprocess_clear_finished();
        self.tasks
            .update(cx, |tasks, cx| tasks.refresh_postprocess_jobs(cx));
        if let Ok(list) = svc.postprocess_list() {
            self.jobs = list;
        }
        cx.notify();
    }

    /// 列出所有可供快速载入的已完成音视频任务 `(TaskId, 展示名, 输出路径)`（走内存 `Present` 缓存，渲染路径零磁盘 I/O）。
    pub(super) fn completed_media_tasks(
        &self,
        cx: &Context<Self>,
    ) -> Vec<(TaskId, String, PathBuf)> {
        let tasks = self.tasks.read(cx);
        tasks
            .rows()
            .iter()
            .filter(|r| r.task.status == solen_app::Status::Done)
            .filter_map(|r| {
                let path = match &r.present {
                    Some(present) => present
                        .playable_path
                        .as_ref()
                        .or(present.shown.as_ref())
                        .cloned(),
                    None => crate::tasks::main_output(&r.task.spec).map(Path::to_path_buf),
                }?;
                if !is_toolbox_media_file(&path) {
                    return None;
                }
                Some((r.task.id, r.task.spec.title.clone(), path))
            })
            .take(12)
            .collect()
    }
}

/// 按可选内置预设编号将默认预设名称本地化为当前界面语言（用户自定义名原样保留）。
pub fn display_preset_name_by_id(preset_id: Option<&str>, stored_name: &str) -> String {
    if let Some(id) = preset_id {
        match (id, stored_name) {
            ("preset-remux-mkv", "无损转封装 MKV") => {
                return tr!("无损转封装 MKV", "無損轉封裝 MKV", "Lossless Remux MKV").to_owned();
            }
            ("preset-compat-mp4", "转码兼容 MP4 (H.264)") => {
                return tr!(
                    "转码兼容 MP4 (H.264)",
                    "轉碼相容 MP4 (H.264)",
                    "Compatible MP4 (H.264)"
                )
                .to_owned();
            }
            ("preset-extract-audio", "提取纯音频") => {
                return tr!("提取纯音频", "提取純音訊", "Extract Audio").to_owned();
            }
            ("preset-limit-25m", "压缩至 25 MB 内") => {
                return tr!("压缩至 25 MB 内", "壓縮至 25 MB 內", "Compress under 25 MB")
                    .to_owned();
            }
            _ => {}
        }
    }
    stored_name.to_owned()
}

/// 将内置默认预设名称按当前界面语言本地化（若用户已自定义改名则保留用户输入）。
pub fn display_preset_name(preset: &PipelinePreset) -> String {
    if preset.builtin {
        display_preset_name_by_id(Some(preset.id.as_str()), &preset.name)
    } else {
        preset.name.clone()
    }
}

/// 将自动触发规则格式化为三语简短标签。
pub fn auto_trigger_label(rule: &AutoTriggerRule) -> String {
    match rule {
        AutoTriggerRule::Manual => tr!("不自动触发", "不自動觸發", "Manual only").to_owned(),
        AutoTriggerRule::WebmAv1 => tr!(
            "WebM·AV1 视频自动执行",
            "WebM·AV1 影片自動執行",
            "Auto on WebM / AV1 video"
        )
        .to_owned(),
        AutoTriggerRule::AllVideo => {
            tr!("所有视频自动执行", "所有影片自動執行", "Auto on all videos").to_owned()
        }
        AutoTriggerRule::ByCategory { category } => match category.as_str() {
            "audio" => tr!("按分类自动：音频", "按分類自動：音訊", "Auto: Audio").to_owned(),
            "video" => tr!("按分类自动：视频", "按分類自動：影片", "Auto: Video").to_owned(),
            other => tr_format!(
                "按分类自动：{other}",
                "按分類自動：{other}",
                "Auto: {other}"
            ),
        },
    }
}

/// 将自动触发规则格式化为预设列表上的紧凑短签。
pub fn auto_trigger_short_badge(rule: &AutoTriggerRule) -> Option<String> {
    match rule {
        AutoTriggerRule::Manual => None,
        AutoTriggerRule::WebmAv1 => Some("WebM·AV1".to_owned()),
        AutoTriggerRule::AllVideo => Some(tr!("全部视频", "全部影片", "All video").to_owned()),
        AutoTriggerRule::ByCategory { category } => match category.as_str() {
            "audio" => Some(tr!("音频", "音訊", "Audio").to_owned()),
            "video" => Some(tr!("视频", "影片", "Video").to_owned()),
            other => Some(other.to_owned()),
        },
    }
}

/// 跨平台「在文件管理器中显示」文案。
pub(super) fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("在访达中显示", "在 Finder 中顯示", "Show in Finder")
    } else if cfg!(target_os = "windows") {
        tr!("在资源管理器中显示", "在檔案總管中顯示", "Show in Explorer")
    } else {
        tr!("在文件夹中显示", "在資料夾中顯示", "Show in folder")
    }
}

/// 判断给定路径是否为媒体处理工作台支持的本地音视频文件。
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
            | "opus"
            | "flac"
            | "ogg"
            | "wav"
    )
}

/// 轨道分类的简短标签（`V1` / `A1` / `S1`）。
pub(super) fn stream_prefix(kind: StreamKind) -> &'static str {
    match kind {
        StreamKind::Video => "V",
        StreamKind::Audio => "A",
        StreamKind::Subtitle => "S",
        StreamKind::Attachment => "D",
    }
}
