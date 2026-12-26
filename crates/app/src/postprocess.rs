//! 统一组装式媒体后处理流水线领域模型：
//! - 统一抽象内置无损步骤（`builtin:lossless`）、内置硬件转码步骤（`builtin:transcode`）与协议第 3 版插件步骤（`plugin:<id>`）；
//! - 持久化流水线预设（[`PipelinePreset`]）、新下载自动应用规则（[`AutoTriggerRule`]）、任务级后处理绑定（[`TaskPostprocessBinding`]）与独立后台多步流水线作业队列（[`PipelineJob`]）；
//! - 主程序绝不硬编码任何特定插件名，所有插件步骤均通过清单 `provides.postprocess` 声明动态聚合。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use solen_plugin::{PostprocessParamOption, PostprocessParamSpec, Translations};
use solen_toolbox::{ConflictPolicy, MediaProbe, StreamKind};

use crate::{Error, TaskId};

/// 内置无损媒体处理引擎处理器标识。
pub const PROCESSOR_LOSSLESS: &str = "builtin:lossless";
/// 内置硬件加速编码引擎处理器标识。
pub const PROCESSOR_TRANSCODE: &str = "builtin:transcode";
/// 第三方/官方后处理插件处理器标识前缀（后接插件 `id`）。
pub const PROCESSOR_PLUGIN_PREFIX: &str = "plugin:";

/// 单条流水线允许串联的最大步骤数。
pub const MAX_PIPELINE_STEPS: usize = 16;
/// 允许保存的最大流水线预设数。
pub const MAX_PIPELINE_PRESETS: usize = 64;

/// 后台多步流水线作业编号（持久化于 SQLite `pipeline_job` 表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PipelineJobId(pub i64);

fn default_true() -> bool {
    true
}

/// 流水线中的单个处理步骤。
///
/// 线上 JSON 与 JSON-RPC 2.0 控制协议共用同一结构：`{ processor, action, params }`（`uid` 与 `enabled` 可选）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PipelineStep {
    #[serde(default)]
    pub uid: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `"builtin:lossless"`、`"builtin:transcode"` 或 `"plugin:<plugin_id>"`
    pub processor: String,
    /// 内置动作名或插件 `provides.postprocess.actions[].id`
    pub action: String,
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
}

impl PipelineStep {
    /// 若该步骤指向后处理插件，返回对应插件编号。
    pub fn plugin_id(&self) -> Option<&str> {
        self.processor.strip_prefix(PROCESSOR_PLUGIN_PREFIX)
    }

    /// 判断步骤是否为内置无损操作（不发生视频/音频重编码）。
    pub fn is_builtin_lossless(&self) -> bool {
        if self.processor != PROCESSOR_LOSSLESS {
            return false;
        }
        match self.action.as_str() {
            "trim-tracks" | "remux" | "mux-external" | "concat" => true,
            "extract-audio" => {
                // 选择显式转出 mp3 时需要有损音频编码，其余原生格式均无损直出
                !matches!(
                    self.params
                        .get("format")
                        .and_then(serde_json::Value::as_str),
                    Some("mp3")
                )
            }
            _ => false,
        }
    }

    /// 静态校验处理器格式、内置动作名及参数边界。
    pub fn validate_static(&self) -> Result<(), Error> {
        let proc = self.processor.trim();
        let action = self.action.trim();
        if proc.is_empty() || action.is_empty() {
            return Err(Error::InvalidInput(
                "流水线步骤的 processor 与 action 不能为空".to_owned(),
            ));
        }
        match proc {
            PROCESSOR_LOSSLESS => match action {
                "trim-tracks" | "remux" | "mux-external" | "extract-audio" | "concat" => Ok(()),
                other => Err(Error::InvalidInput(format!(
                    "不支持的内置无损处理动作：{other}"
                ))),
            },
            PROCESSOR_TRANSCODE => match action {
                "hw-encode" | "compatible-mp4" | "compact-hevc" | "target-size" | "export-mp3" => {
                    Ok(())
                }
                other => Err(Error::InvalidInput(format!(
                    "不支持的内置硬件转码动作：{other}"
                ))),
            },
            other => {
                let Some(plugin_id) = other.strip_prefix(PROCESSOR_PLUGIN_PREFIX) else {
                    return Err(Error::InvalidInput(format!(
                        "未知流水线处理器：{other}（须为 builtin:lossless、builtin:transcode 或 plugin:<id>）"
                    )));
                };
                if plugin_id.is_empty()
                    || plugin_id.len() > 64
                    || !plugin_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(Error::InvalidInput(format!(
                        "流水线插件处理器编号不合法：{plugin_id:?}"
                    )));
                }
                if action.len() > 64
                    || !action
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(Error::InvalidInput(format!(
                        "插件后处理动作编号不合法：{action:?}"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// 新下载完成后的自动触发条件。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum AutoTriggerRule {
    /// 不自动触发（仅手动指定或拖入文件执行）
    #[default]
    Manual,
    /// 下载 WebM / AV1 / VP9 视频完成后自动执行
    WebmAv1,
    /// 所有下载完成的视频自动执行
    AllVideo,
    /// 按下载分类条件自动执行
    ByCategory { category: String },
}

impl AutoTriggerRule {
    pub fn is_auto(&self) -> bool {
        !matches!(self, AutoTriggerRule::Manual)
    }

    pub fn validate(&self) -> Result<(), Error> {
        if let AutoTriggerRule::ByCategory { category } = self {
            let trimmed = category.trim();
            if trimmed.is_empty() || trimmed.len() > 48 || trimmed.chars().any(char::is_control) {
                return Err(Error::InvalidInput(
                    "按分类自动触发时 category 不能为空且不能超过 48 字节".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// 判断已完成的本地成品文件是否命中当前自动触发规则。
    pub fn matches_completed_media(
        &self,
        path: &Path,
        probe: Option<&MediaProbe>,
        category: Option<&str>,
    ) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let has_video_stream = probe.is_some_and(|p| {
            p.tracks
                .iter()
                .any(|t| t.kind == StreamKind::Video && !t.is_attached_pic)
        });
        let is_video_ext = matches!(
            ext.as_str(),
            "mp4" | "mkv" | "webm" | "mov" | "m4v" | "flv" | "ts" | "m2ts" | "avi"
        );
        match self {
            AutoTriggerRule::Manual => false,
            AutoTriggerRule::WebmAv1 => {
                if ext == "webm" {
                    return true;
                }
                probe.is_some_and(|p| {
                    p.container.to_ascii_lowercase().contains("webm")
                        || p.tracks.iter().any(|t| {
                            t.kind == StreamKind::Video
                                && !t.is_attached_pic
                                && matches!(
                                    t.codec.to_ascii_lowercase().as_str(),
                                    "av1" | "vp9" | "vp8"
                                )
                        })
                })
            }
            AutoTriggerRule::AllVideo => has_video_stream || is_video_ext,
            AutoTriggerRule::ByCategory { category: target } => {
                let target_norm = target.trim().to_ascii_lowercase();
                if let Some(actual) = category
                    && actual.trim().eq_ignore_ascii_case(&target_norm)
                {
                    return true;
                }
                match target_norm.as_str() {
                    "video" => has_video_stream || is_video_ext,
                    "audio" | "music" => {
                        let is_audio_ext = matches!(
                            ext.as_str(),
                            "m4a" | "mp3" | "opus" | "flac" | "ogg" | "aac" | "wav" | "mka"
                        );
                        is_audio_ext
                            || probe.is_some_and(|p| {
                                p.tracks.iter().any(|t| t.kind == StreamKind::Audio)
                                    && !has_video_stream
                            })
                    }
                    _ => false,
                }
            }
        }
    }
}

/// 持久化的统一组装式流水线预设（同时服务于工作台预设管理、下载自动触发、新建下载菜单与已完成视频一键套用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PipelinePreset {
    pub id: String,
    pub name: String,
    pub builtin: bool,
    pub auto_trigger: AutoTriggerRule,
    pub steps: Vec<PipelineStep>,
    pub sort_order: i32,
    pub updated_at: i64,
}

/// 新建或修改流水线预设的请求参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavePipelinePreset {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub auto_trigger: AutoTriggerRule,
    pub steps: Vec<PipelineStep>,
}

impl SavePipelinePreset {
    pub fn validate(&self) -> Result<(), Error> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 80 || name.chars().any(char::is_control) {
            return Err(Error::InvalidInput(
                "预设名称不能为空、不能含控制字符且不超过 80 字节".to_owned(),
            ));
        }
        if let Some(id) = &self.id {
            validate_preset_id(id)?;
        }
        self.auto_trigger.validate()?;
        validate_pipeline_steps(&self.steps)?;
        Ok(())
    }
}

/// 任务级下载后处理绑定策略。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum TaskPostprocessBinding {
    /// 按已启用的自动触发预设自动匹配（默认）
    #[default]
    Auto,
    /// 不执行任何后处理（仅下载原文件）
    None,
    /// 下载完成后按指定预设 ID 执行
    #[serde(rename_all = "camelCase")]
    Preset { preset_id: String },
    /// 下载完成后按显式步骤链执行
    Steps { steps: Vec<PipelineStep> },
}

impl TaskPostprocessBinding {
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            TaskPostprocessBinding::Auto | TaskPostprocessBinding::None => Ok(()),
            TaskPostprocessBinding::Preset { preset_id } => validate_preset_id(preset_id),
            TaskPostprocessBinding::Steps { steps } => validate_pipeline_steps(steps),
        }
    }
}

/// 步骤目录分组（内置无损处理 / GPU 硬件编码 / 已安装后处理插件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineStepGroup {
    Lossless,
    Transcode,
    Plugin,
}

/// 动态聚合的可用流水线步骤描述（用于界面 `+ 添加步骤 ▾` 与 JSON-RPC `postprocess.presets`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineStepCatalogItem {
    pub processor: String,
    pub action: String,
    pub group: PipelineStepGroup,
    pub title: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub title_i18n: Translations,
    pub description: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub description_i18n: Translations,
    pub badge: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub badge_i18n: Translations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    pub lossless: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ext: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<PostprocessParamSpec>,
}

impl PipelineStepCatalogItem {
    /// 按声明的参数默认值实例化一条可加入流水线的步骤。
    pub fn instantiate(&self, uid: String) -> PipelineStep {
        let params = self
            .params
            .iter()
            .map(|p| (p.key().to_owned(), p.default_json()))
            .collect();
        PipelineStep {
            uid,
            enabled: true,
            processor: self.processor.clone(),
            action: self.action.clone(),
            params,
        }
    }
}

/// 预设列表与可用步骤目录的组合视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostprocessCatalogReport {
    pub presets: Vec<PipelinePreset>,
    pub catalog: Vec<PipelineStepCatalogItem>,
}

/// 后台多步流水线作业状态（独立于下载任务状态机）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineJobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl PipelineJobStatus {
    pub fn code(self) -> &'static str {
        match self {
            PipelineJobStatus::Queued => "queued",
            PipelineJobStatus::Running => "running",
            PipelineJobStatus::Done => "done",
            PipelineJobStatus::Failed => "failed",
            PipelineJobStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "queued" => Some(PipelineJobStatus::Queued),
            "running" => Some(PipelineJobStatus::Running),
            "done" => Some(PipelineJobStatus::Done),
            "failed" => Some(PipelineJobStatus::Failed),
            "cancelled" => Some(PipelineJobStatus::Cancelled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, PipelineJobStatus::Queued | PipelineJobStatus::Running)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// 提交多步流水线后处理作业的请求参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewPipelineJobRequest {
    #[serde(default)]
    pub source_task_id: Option<TaskId>,
    #[serde(default)]
    pub source_path: Option<PathBuf>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub preset_name: Option<String>,
    #[serde(default)]
    pub steps: Option<Vec<PipelineStep>>,
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub conflict: ConflictPolicy,
}

/// 持久化的后台多步流水线作业快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineJob {
    pub id: PipelineJobId,
    pub source_task_id: Option<TaskId>,
    pub source_path: PathBuf,
    pub source_sha256: Option<String>,
    pub preset_id: Option<String>,
    pub preset_name: String,
    pub steps: Vec<PipelineStep>,
    pub all_lossless: bool,
    pub output_dir: Option<PathBuf>,
    pub conflict: ConflictPolicy,
    pub status: PipelineJobStatus,
    pub current_step_index: usize,
    pub total_steps: usize,
    pub current_step_label: String,
    /// 总体进度千分比 `0..=1000`
    pub progress_permille: u16,
    pub output_path: Option<PathBuf>,
    pub output_bytes: Option<u64>,
    pub warnings: Vec<String>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

/// 校验预设编号格式。
pub fn validate_preset_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::InvalidInput(format!("流水线预设编号不合法：{id:?}")));
    }
    Ok(())
}

/// 校验步骤数组非空、数量不超限且每步声明有效。
pub fn validate_pipeline_steps(steps: &[PipelineStep]) -> Result<(), Error> {
    if steps.is_empty() {
        return Err(Error::InvalidInput(
            "流水线至少需要包含 1 个处理步骤".to_owned(),
        ));
    }
    if steps.len() > MAX_PIPELINE_STEPS {
        return Err(Error::InvalidInput(format!(
            "流水线最多允许串联 {MAX_PIPELINE_STEPS} 个步骤"
        )));
    }
    if !steps.iter().any(|s| s.enabled) {
        return Err(Error::InvalidInput(
            "流水线至少需要启用 1 个处理步骤".to_owned(),
        ));
    }
    for step in steps {
        step.validate_static()?;
    }
    Ok(())
}

/// 为缺少或重复 `uid` 的步骤补齐稳定唯一标识。
pub fn normalize_step_uids(steps: &mut [PipelineStep]) {
    let mut used = BTreeSet::new();
    let mut seq = 1usize;
    for step in steps {
        let candidate = step.uid.trim().to_owned();
        if !candidate.is_empty() && used.insert(candidate.clone()) {
            step.uid = candidate;
            continue;
        }
        loop {
            let next = format!("step-{seq}");
            seq += 1;
            if used.insert(next.clone()) {
                step.uid = next;
                break;
            }
        }
    }
}

/// 判断给定流水线的所有已启用步骤是否均为无损操作（满足时界面标注「全程零重编码」）。
pub fn is_pipeline_all_lossless(
    steps: &[PipelineStep],
    catalog: &[PipelineStepCatalogItem],
) -> bool {
    let mut any_enabled = false;
    for step in steps.iter().filter(|s| s.enabled) {
        any_enabled = true;
        if step.processor == PROCESSOR_LOSSLESS {
            if !step.is_builtin_lossless() {
                return false;
            }
            continue;
        }
        if step.processor == PROCESSOR_TRANSCODE {
            return false;
        }
        let Some(item) = catalog
            .iter()
            .find(|c| c.processor == step.processor && c.action == step.action)
        else {
            return false;
        };
        if !item.lossless {
            return false;
        }
    }
    any_enabled
}

fn i18n(zh_hant: &str, en: &str) -> Translations {
    let mut map = BTreeMap::new();
    map.insert("zh-Hant".to_owned(), zh_hant.to_owned());
    map.insert("en".to_owned(), en.to_owned());
    Translations::try_from(map).expect("内置三语文本合法")
}

fn opt(value: &str, label: &str, zh_hant: &str, en: &str) -> PostprocessParamOption {
    PostprocessParamOption {
        value: value.to_owned(),
        label: label.to_owned(),
        label_i18n: i18n(zh_hant, en),
    }
}

/// 返回主程序内置的通用无损与硬件编码步骤目录（不含任何特定插件）。
pub fn builtin_step_catalog() -> Vec<PipelineStepCatalogItem> {
    vec![
        PipelineStepCatalogItem {
            processor: PROCESSOR_LOSSLESS.to_owned(),
            action: "trim-tracks".to_owned(),
            group: PipelineStepGroup::Lossless,
            title: "片段与轨道".to_owned(),
            title_i18n: i18n("片段與軌道", "Trim & Tracks"),
            description: "关键帧对齐无损截取起止区间，并勾选保留的音轨与字幕轨".to_owned(),
            description_i18n: i18n(
                "關鍵影格對齊無損截取起止區間，並勾選保留的音軌與字幕軌",
                "Keyframe-aligned lossless trim and track selection",
            ),
            badge: "无损".to_owned(),
            badge_i18n: i18n("無損", "Lossless"),
            plugin_id: None,
            plugin_name: None,
            lossless: true,
            output_ext: None,
            params: vec![
                PostprocessParamSpec::Select {
                    key: "audio_policy".to_owned(),
                    label: "多音轨保留策略".to_owned(),
                    label_i18n: i18n("多音軌保留策略", "Audio Track Policy"),
                    options: vec![
                        opt(
                            "selected",
                            "保留已勾选音轨",
                            "保留已勾選音軌",
                            "Keep selected tracks",
                        ),
                        opt(
                            "primary",
                            "仅保留默认主音轨",
                            "僅保留預設主音軌",
                            "Primary track only",
                        ),
                    ],
                    default: "selected".to_owned(),
                },
                PostprocessParamSpec::Bool {
                    key: "preserve_chapters".to_owned(),
                    label: "保留章节与封面".to_owned(),
                    label_i18n: i18n("保留章節與封面", "Keep Chapters & Cover"),
                    default: true,
                },
            ],
        },
        PipelineStepCatalogItem {
            processor: PROCESSOR_LOSSLESS.to_owned(),
            action: "remux".to_owned(),
            group: PipelineStepGroup::Lossless,
            title: "无损转封装".to_owned(),
            title_i18n: i18n("無損轉封裝", "Lossless Remux"),
            description: "零重编码直接转换 MKV / MP4 / MOV 容器格式".to_owned(),
            description_i18n: i18n(
                "零重編碼直接轉換 MKV / MP4 / MOV 容器格式",
                "Remux between MKV / MP4 / MOV without re-encoding",
            ),
            badge: "无损".to_owned(),
            badge_i18n: i18n("無損", "Lossless"),
            plugin_id: None,
            plugin_name: None,
            lossless: true,
            output_ext: Some("mkv".to_owned()),
            params: vec![
                PostprocessParamSpec::Select {
                    key: "container".to_owned(),
                    label: "目标封装容器".to_owned(),
                    label_i18n: i18n("目標封裝容器", "Target Container"),
                    options: vec![
                        opt("mkv", "MKV", "MKV", "MKV"),
                        opt("mp4", "MP4", "MP4", "MP4"),
                        opt("mov", "MOV", "MOV", "MOV"),
                    ],
                    default: "mkv".to_owned(),
                },
                PostprocessParamSpec::Bool {
                    key: "preserve_metadata".to_owned(),
                    label: "保留章节、封面与元数据".to_owned(),
                    label_i18n: i18n("保留章節、封面與中繼資料", "Preserve Metadata & Chapters"),
                    default: true,
                },
            ],
        },
        PipelineStepCatalogItem {
            processor: PROCESSOR_LOSSLESS.to_owned(),
            action: "mux-external".to_owned(),
            group: PipelineStepGroup::Lossless,
            title: "混入外挂字幕/音轨".to_owned(),
            title_i18n: i18n("混入外掛字幕/音軌", "Mux External Track"),
            description: "将本地 .srt / .ass 软字幕或外挂音轨无损合并进输出文件".to_owned(),
            description_i18n: i18n(
                "將本機 .srt / .ass 軟字幕或外掛音軌無損合併進輸出檔案",
                "Losslessly mux local .srt/.ass subtitles or audio tracks",
            ),
            badge: "无损".to_owned(),
            badge_i18n: i18n("無損", "Lossless"),
            plugin_id: None,
            plugin_name: None,
            lossless: true,
            output_ext: Some("mkv".to_owned()),
            params: vec![
                PostprocessParamSpec::String {
                    key: "subtitle_path".to_owned(),
                    label: "外挂字幕路径".to_owned(),
                    label_i18n: i18n("外掛字幕路徑", "Subtitle File Path"),
                    default: String::new(),
                    placeholder: Some("选择或输入 .srt / .vtt / .ass 绝对路径".to_owned()),
                    placeholder_i18n: i18n(
                        "選擇或輸入 .srt / .vtt / .ass 絕對路徑",
                        "Absolute path to .srt / .vtt / .ass",
                    ),
                },
                PostprocessParamSpec::String {
                    key: "audio_path".to_owned(),
                    label: "外挂音轨路径".to_owned(),
                    label_i18n: i18n("外掛音軌路徑", "Audio File Path"),
                    default: String::new(),
                    placeholder: Some("可选：外挂音频绝对路径".to_owned()),
                    placeholder_i18n: i18n(
                        "可選：外掛音訊絕對路徑",
                        "Optional external audio path",
                    ),
                },
                PostprocessParamSpec::Select {
                    key: "container".to_owned(),
                    label: "输出容器".to_owned(),
                    label_i18n: i18n("輸出容器", "Container"),
                    options: vec![
                        opt("mkv", "MKV", "MKV", "MKV"),
                        opt("mp4", "MP4", "MP4", "MP4"),
                    ],
                    default: "mkv".to_owned(),
                },
                PostprocessParamSpec::Bool {
                    key: "as_default".to_owned(),
                    label: "设为默认轨道".to_owned(),
                    label_i18n: i18n("設為預設軌道", "Set as Default Track"),
                    default: true,
                },
            ],
        },
        PipelineStepCatalogItem {
            processor: PROCESSOR_LOSSLESS.to_owned(),
            action: "extract-audio".to_owned(),
            group: PipelineStepGroup::Lossless,
            title: "提取纯音频".to_owned(),
            title_i18n: i18n("提取純音訊", "Extract Audio"),
            description: "无损抽离原生音轨 (.m4a / .opus / .flac) 或转出 MP3".to_owned(),
            description_i18n: i18n(
                "無損抽離原生音軌 (.m4a / .opus / .flac) 或轉出 MP3",
                "Extract native audio (.m4a/.opus/.flac) or export MP3",
            ),
            badge: "音频".to_owned(),
            badge_i18n: i18n("音訊", "Audio"),
            plugin_id: None,
            plugin_name: None,
            lossless: true,
            output_ext: Some("m4a".to_owned()),
            params: vec![PostprocessParamSpec::Select {
                key: "format".to_owned(),
                label: "导出音频格式".to_owned(),
                label_i18n: i18n("匯出音訊格式", "Audio Format"),
                options: vec![
                    opt(
                        "auto",
                        "原音轨无损直出",
                        "原音軌無損直出",
                        "Native Lossless",
                    ),
                    opt("m4a", "M4A (AAC)", "M4A (AAC)", "M4A (AAC)"),
                    opt("flac", "FLAC 无损", "FLAC 無損", "FLAC Lossless"),
                    opt("mp3", "MP3 192 kbps", "MP3 192 kbps", "MP3 192 kbps"),
                ],
                default: "auto".to_owned(),
            }],
        },
        PipelineStepCatalogItem {
            processor: PROCESSOR_LOSSLESS.to_owned(),
            action: "concat".to_owned(),
            group: PipelineStepGroup::Lossless,
            title: "同规格无损拼接".to_owned(),
            title_i18n: i18n("同規格無損拼接", "Lossless Concat"),
            description: "将多个同编码规格分段无损拼接为单个视频文件".to_owned(),
            description_i18n: i18n(
                "將多個同編碼規格分段無損拼接為單個視訊檔案",
                "Concatenate matching-spec segments without re-encoding",
            ),
            badge: "无损".to_owned(),
            badge_i18n: i18n("無損", "Lossless"),
            plugin_id: None,
            plugin_name: None,
            lossless: true,
            output_ext: Some("mp4".to_owned()),
            params: vec![
                PostprocessParamSpec::Select {
                    key: "container".to_owned(),
                    label: "拼接输出容器".to_owned(),
                    label_i18n: i18n("拼接輸出容器", "Output Container"),
                    options: vec![
                        opt("mp4", "MP4", "MP4", "MP4"),
                        opt("mkv", "MKV", "MKV", "MKV"),
                    ],
                    default: "mp4".to_owned(),
                },
                PostprocessParamSpec::Bool {
                    key: "generate_chapters".to_owned(),
                    label: "按分段边界生成章节".to_owned(),
                    label_i18n: i18n("按分段邊界產生章節", "Generate Segment Chapters"),
                    default: true,
                },
            ],
        },
        PipelineStepCatalogItem {
            processor: PROCESSOR_TRANSCODE.to_owned(),
            action: "hw-encode".to_owned(),
            group: PipelineStepGroup::Transcode,
            title: "硬件转码压缩".to_owned(),
            title_i18n: i18n("硬體轉碼壓縮", "Hardware Transcode"),
            description: "使用 GPU 硬件编码转换为兼容 H.264 / 省空间 HEVC 或限制目标体积"
                .to_owned(),
            description_i18n: i18n(
                "使用 GPU 硬體編碼轉換為相容 H.264 / 省空間 HEVC 或限制目標體積",
                "GPU-accelerated H.264 / HEVC encoding or target-size compression",
            ),
            badge: "硬件编码".to_owned(),
            badge_i18n: i18n("硬體編碼", "HW Encode"),
            plugin_id: None,
            plugin_name: None,
            lossless: false,
            output_ext: Some("mp4".to_owned()),
            params: vec![
                PostprocessParamSpec::Select {
                    key: "codec".to_owned(),
                    label: "目标视频编码".to_owned(),
                    label_i18n: i18n("目標視訊編碼", "Video Codec"),
                    options: vec![
                        opt(
                            "h264",
                            "兼容 H.264 (MP4)",
                            "相容 H.264 (MP4)",
                            "Compatible H.264",
                        ),
                        opt(
                            "hevc",
                            "省空间 HEVC (H.265)",
                            "省空間 HEVC (H.265)",
                            "Compact HEVC",
                        ),
                    ],
                    default: "h264".to_owned(),
                },
                PostprocessParamSpec::Select {
                    key: "rate_control".to_owned(),
                    label: "画质与体积控制".to_owned(),
                    label_i18n: i18n("畫質與體積控制", "Rate Control"),
                    options: vec![
                        opt("balanced", "均衡画质", "均衡畫質", "Balanced Quality"),
                        opt(
                            "target_size",
                            "限制目标文件大小",
                            "限制目標檔案大小",
                            "Target File Size",
                        ),
                    ],
                    default: "balanced".to_owned(),
                },
                PostprocessParamSpec::Int {
                    key: "target_size_mb".to_owned(),
                    label: "目标上限 (MB)".to_owned(),
                    label_i18n: i18n("目標上限 (MB)", "Target Limit (MB)"),
                    default: 25,
                    min: Some(1),
                    max: Some(102400),
                    step: Some(5),
                },
            ],
        },
    ]
}

/// 返回开箱即用的内置默认预设列表（纯内置通用步骤，不含任何插件特例）。
pub fn default_builtin_presets(now: i64) -> Vec<PipelinePreset> {
    vec![
        PipelinePreset {
            id: "preset-remux-mkv".to_owned(),
            name: "无损转封装 MKV".to_owned(),
            builtin: true,
            auto_trigger: AutoTriggerRule::Manual,
            steps: vec![
                PipelineStep {
                    uid: "step-1".to_owned(),
                    enabled: true,
                    processor: PROCESSOR_LOSSLESS.to_owned(),
                    action: "trim-tracks".to_owned(),
                    params: BTreeMap::from([
                        (
                            "audio_policy".to_owned(),
                            serde_json::Value::String("selected".to_owned()),
                        ),
                        (
                            "preserve_chapters".to_owned(),
                            serde_json::Value::Bool(true),
                        ),
                    ]),
                },
                PipelineStep {
                    uid: "step-2".to_owned(),
                    enabled: true,
                    processor: PROCESSOR_LOSSLESS.to_owned(),
                    action: "remux".to_owned(),
                    params: BTreeMap::from([
                        (
                            "container".to_owned(),
                            serde_json::Value::String("mkv".to_owned()),
                        ),
                        (
                            "preserve_metadata".to_owned(),
                            serde_json::Value::Bool(true),
                        ),
                    ]),
                },
            ],
            sort_order: 10,
            updated_at: now,
        },
        PipelinePreset {
            id: "preset-compat-mp4".to_owned(),
            name: "转码兼容 MP4 (H.264)".to_owned(),
            builtin: true,
            auto_trigger: AutoTriggerRule::Manual,
            steps: vec![PipelineStep {
                uid: "step-1".to_owned(),
                enabled: true,
                processor: PROCESSOR_TRANSCODE.to_owned(),
                action: "hw-encode".to_owned(),
                params: BTreeMap::from([
                    (
                        "codec".to_owned(),
                        serde_json::Value::String("h264".to_owned()),
                    ),
                    (
                        "rate_control".to_owned(),
                        serde_json::Value::String("balanced".to_owned()),
                    ),
                ]),
            }],
            sort_order: 20,
            updated_at: now,
        },
        PipelinePreset {
            id: "preset-extract-audio".to_owned(),
            name: "提取纯音频".to_owned(),
            builtin: true,
            auto_trigger: AutoTriggerRule::Manual,
            steps: vec![PipelineStep {
                uid: "step-1".to_owned(),
                enabled: true,
                processor: PROCESSOR_LOSSLESS.to_owned(),
                action: "extract-audio".to_owned(),
                params: BTreeMap::from([(
                    "format".to_owned(),
                    serde_json::Value::String("auto".to_owned()),
                )]),
            }],
            sort_order: 30,
            updated_at: now,
        },
        PipelinePreset {
            id: "preset-limit-25m".to_owned(),
            name: "压缩至 25 MB 内".to_owned(),
            builtin: true,
            auto_trigger: AutoTriggerRule::Manual,
            steps: vec![PipelineStep {
                uid: "step-1".to_owned(),
                enabled: true,
                processor: PROCESSOR_TRANSCODE.to_owned(),
                action: "hw-encode".to_owned(),
                params: BTreeMap::from([
                    (
                        "codec".to_owned(),
                        serde_json::Value::String("hevc".to_owned()),
                    ),
                    (
                        "rate_control".to_owned(),
                        serde_json::Value::String("target_size".to_owned()),
                    ),
                    ("target_size_mb".to_owned(), serde_json::Value::from(25)),
                ]),
            }],
            sort_order: 40,
            updated_at: now,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_detection_and_auto_trigger_matching() {
        let catalog = builtin_step_catalog();
        let presets = default_builtin_presets(100);
        assert!(is_pipeline_all_lossless(&presets[0].steps, &catalog));
        assert!(!is_pipeline_all_lossless(&presets[1].steps, &catalog));
        assert!(is_pipeline_all_lossless(&presets[2].steps, &catalog));
        assert!(!is_pipeline_all_lossless(&presets[3].steps, &catalog));

        assert!(AutoTriggerRule::WebmAv1.matches_completed_media(
            Path::new("/tmp/a.webm"),
            None,
            None
        ));
        assert!(!AutoTriggerRule::WebmAv1.matches_completed_media(
            Path::new("/tmp/a.mp4"),
            None,
            None
        ));
        assert!(AutoTriggerRule::AllVideo.matches_completed_media(
            Path::new("/tmp/a.mp4"),
            None,
            None
        ));
        assert!(!AutoTriggerRule::AllVideo.matches_completed_media(
            Path::new("/tmp/a.zip"),
            None,
            None
        ));
        assert!(
            AutoTriggerRule::ByCategory {
                category: "audio".to_owned()
            }
            .matches_completed_media(Path::new("/tmp/song.m4a"), None, None)
        );
        assert!(!AutoTriggerRule::Manual.matches_completed_media(
            Path::new("/tmp/a.mp4"),
            None,
            None
        ));
    }

    #[test]
    fn step_validation_rejects_unknown_processors_and_empty_steps() {
        assert!(validate_pipeline_steps(&[]).is_err());
        let bad = PipelineStep {
            uid: "s1".to_owned(),
            enabled: true,
            processor: "unknown:foo".to_owned(),
            action: "run".to_owned(),
            params: BTreeMap::new(),
        };
        assert!(bad.validate_static().is_err());
        let plugin_ok = PipelineStep {
            uid: "s1".to_owned(),
            enabled: true,
            processor: "plugin:custom-filter".to_owned(),
            action: "enhance".to_owned(),
            params: BTreeMap::new(),
        };
        assert!(plugin_ok.validate_static().is_ok());
        assert_eq!(plugin_ok.plugin_id(), Some("custom-filter"));
    }
}
