//! 离线无损工具箱的核心数据结构：探测结果、轨道描述、兼容性预检、操作请求与执行报告。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// 目标容器格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetContainer {
    Mkv,
    Mp4,
    Mov,
}

impl TargetContainer {
    /// 对应文件扩展名（不含点）。
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
        }
    }

    /// FFmpeg 封装器名称。
    pub fn ffmpeg_muxer(self) -> &'static str {
        match self {
            Self::Mkv => "matroska",
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
        }
    }

    /// 是否属于 ISO BMFF / QuickTime 家族（MP4 / MOV）。
    pub fn is_isobmff(self) -> bool {
        matches!(self, Self::Mp4 | Self::Mov)
    }
}

/// 音轨无损导出时的目标格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioExportFormat {
    /// 按音轨原始编码自动选择原生容器（AAC→m4a、Opus→opus、FLAC→flac、MP3→mp3、AC-3→ac3、E-AC-3→eac3、其余→mka）
    Auto,
    M4a,
    Opus,
    Flac,
    Mp3,
    Ac3,
    Eac3,
    Mka,
}

impl AudioExportFormat {
    /// 文件扩展名（`Auto` 须先经编码解析）。
    pub fn extension(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::M4a => Some("m4a"),
            Self::Opus => Some("opus"),
            Self::Flac => Some("flac"),
            Self::Mp3 => Some("mp3"),
            Self::Ac3 => Some("ac3"),
            Self::Eac3 => Some("eac3"),
            Self::Mka => Some("mka"),
        }
    }
}

/// 媒体流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Attachment,
}

/// 视频色彩动态范围标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DynamicRange {
    Sdr,
    Hdr10,
    Hlg,
    HdrOther,
}

/// 单条媒体流的离线探测信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    /// 源文件中的流下标（从 0 开始）
    pub index: usize,
    pub kind: StreamKind,
    /// FFmpeg 编码规范名（如 `h264`、`hevc`、`aac`、`opus`、`subrip`、`ass`、`mov_text`）
    pub codec: String,
    /// FFmpeg 编码 ID（内部用于精确兼容判定）
    pub codec_id: u32,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_attached_pic: bool,
    pub bitrate: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// 帧率（千分之一帧每秒，例如 23.976 fps 为 23976）
    pub frame_rate_milli: Option<u32>,
    pub pixel_format: Option<String>,
    pub dynamic_range: Option<DynamicRange>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    /// 若为音轨，推荐的无损导出扩展名（如 `m4a`、`opus`、`flac`、`mp3`、`ac3`、`mka`）
    pub recommended_audio_ext: Option<String>,
}

/// 章节元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterInfo {
    pub id: i64,
    /// 起点（微秒）
    pub start_us: i64,
    /// 终点（微秒）
    pub end_us: i64,
    pub title: Option<String>,
}

/// 封面图片元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverInfo {
    pub stream_index: usize,
    pub codec: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// 完整本地媒体文件离线探测结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProbe {
    pub path: PathBuf,
    pub file_size: u64,
    /// 识别出的容器短名（如 `mp4`、`matroska`、`mpegts`、`flv`、`aac`）
    pub container: String,
    pub container_long: String,
    /// 总时长（微秒）；未知时为 None
    pub duration_us: Option<i64>,
    pub bitrate: Option<u64>,
    pub tracks: Vec<TrackInfo>,
    pub chapters: Vec<ChapterInfo>,
    pub covers: Vec<CoverInfo>,
    pub metadata: BTreeMap<String, String>,
}

/// 关键帧对齐探测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyframeAlign {
    /// 用户请求的起点（微秒）
    pub requested_us: i64,
    /// 实际对齐到的不晚于目标起点的关键帧时刻（微秒）
    pub aligned_us: i64,
    /// 源文件是否包含视频流（无视频流时按音频包对齐）
    pub has_video: bool,
    /// 总时长（微秒）
    pub duration_us: Option<i64>,
}

/// 轨道覆盖设置（重封装或混流时自定义勾选与元数据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackSelection {
    /// 源文件中的流下标
    pub stream_index: usize,
    /// 覆盖语言（BCP 47，如 `zho`/`eng`/`jpn`）；None 表示保留原语言
    #[serde(default)]
    pub language: Option<String>,
    /// 覆盖标题；None 表示保留原标题
    #[serde(default)]
    pub title: Option<String>,
    /// 覆盖默认轨标志；None 表示保留原标志
    #[serde(default)]
    pub default: Option<bool>,
    /// 覆盖强制轨标志；None 表示保留原标志
    #[serde(default)]
    pub forced: Option<bool>,
}

/// 外挂音轨输入。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalAudioInput {
    pub path: PathBuf,
    /// 外挂文件中的音轨下标；None 时取第一条音轨
    #[serde(default)]
    pub stream_index: Option<usize>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub default: bool,
}

/// 外挂软字幕输入（`.srt` / `.vtt` / `.ass`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSubtitleInput {
    pub path: PathBuf,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub forced: bool,
}

/// MP4/MOV 遇到 ASS/SRT 字幕时的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleCompatPolicy {
    /// 自动将 SRT/VTT/ASS 文本软字幕无损转为容器支持的 `mov_text`（保留文本与时间轴）
    #[default]
    ConvertToMovText,
    /// 严格拒绝任何需要字幕格式转换的操作（要求用户切换 MKV）
    StrictReject,
}

/// 目标路径冲突处理策略（永不静默覆盖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictPolicy {
    /// 目标已存在时自动追加编号（如 `video.remux (2).mp4`）
    #[default]
    AutoNumber,
    /// 目标已存在时立即报错，要求调用方另选路径
    Fail,
}

/// 容器兼容性预检条目级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompatLevel {
    /// 存在需用户留意的转换或降级（如 ASS→mov_text 样式简化）
    Warning,
    /// 容器不支持该编码，必须改选容器或取消该轨道
    Error,
}

/// 单条兼容性预检诊断。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatIssue {
    pub level: CompatLevel,
    pub stream_label: String,
    pub codec: String,
    pub code: String,
    pub message: String,
    pub suggestion: Option<TargetContainer>,
}

/// 容器兼容性预检报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatibilityReport {
    pub compatible: bool,
    pub target: TargetContainer,
    pub issues: Vec<CompatIssue>,
    pub recommended_container: Option<TargetContainer>,
}

/// 关键帧时间段裁切范围（微秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipRange {
    pub start_us: i64,
    /// 终点（微秒）；None 表示直到文件结尾
    pub end_us: Option<i64>,
}

/// 操作 1 & 3 & 4（截取）：无损转封装 / 混流外挂音轨与字幕 / 关键帧截取请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemuxRequest {
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub container: TargetContainer,
    /// 要保留的源轨道清单；为空时保留全部非封面音视频与字幕轨道
    #[serde(default)]
    pub tracks: Vec<TrackSelection>,
    #[serde(default)]
    pub external_audios: Vec<ExternalAudioInput>,
    #[serde(default)]
    pub external_subtitles: Vec<ExternalSubtitleInput>,
    #[serde(default)]
    pub clip: Option<ClipRange>,
    #[serde(default = "default_true")]
    pub preserve_chapters: bool,
    #[serde(default = "default_true")]
    pub preserve_cover: bool,
    #[serde(default = "default_true")]
    pub preserve_metadata: bool,
    #[serde(default)]
    pub subtitle_policy: SubtitleCompatPolicy,
    #[serde(default)]
    pub conflict: ConflictPolicy,
}

/// 操作 2：无损提取一条或多条原音轨请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractAudioRequest {
    pub input: PathBuf,
    /// 指定输出目录（多轨导出时必填或默认同源文件目录）
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    /// 仅导出单条音轨时可显式指定目标文件路径
    #[serde(default)]
    pub output_file: Option<PathBuf>,
    /// 要提取的源音轨下标列表（不可为空）
    pub audio_streams: Vec<usize>,
    #[serde(default = "default_audio_format")]
    pub format: AudioExportFormat,
    #[serde(default)]
    pub conflict: ConflictPolicy,
}

/// 操作 4（拼接）：同规格兼容分段无损拼接请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatRequest {
    /// 有序本地媒体分段列表（至少 2 个）
    pub inputs: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub container: TargetContainer,
    /// 是否按分段边界生成章节标记
    #[serde(default = "default_true")]
    pub generate_chapters: bool,
    #[serde(default = "default_true")]
    pub preserve_cover: bool,
    #[serde(default = "default_true")]
    pub preserve_metadata: bool,
    #[serde(default)]
    pub conflict: ConflictPolicy,
}

/// 统一工具箱操作请求枚举。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ToolboxRequest {
    Remux(RemuxRequest),
    ExtractAudio(ExtractAudioRequest),
    Concat(ConcatRequest),
}

/// 离线处理实时进度快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressUpdate {
    /// 已处理字节或估算进度分子
    pub done: u64,
    /// 总量（0 表示不定长）
    pub total: u64,
    /// 当前阶段标识：`probing` / `processing` / `verifying` / `finalizing`
    pub stage: &'static str,
}

/// 执行完成后的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolboxOutput {
    /// 生成的一个或多个输出文件路径（均为不覆盖原文件的新文件）
    pub outputs: Vec<PathBuf>,
    /// 合计写出字节数
    pub total_bytes: u64,
    /// 实际对齐后的截取起点（仅关键帧截取时有值，微秒）
    pub aligned_start_us: Option<i64>,
    /// 保留或生成的章节数
    pub chapters_written: usize,
    /// 保留的封面数
    pub covers_written: usize,
    /// 终验确认的输出流数量
    pub verified_streams: usize,
    /// 处理过程中的非阻断提示（如字幕已转换为 mov_text）
    pub warnings: Vec<String>,
}

/// 线程安全的取消标记。
#[derive(Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

fn default_true() -> bool {
    true
}

fn default_audio_format() -> AudioExportFormat {
    AudioExportFormat::Auto
}
