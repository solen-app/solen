//! 独立后台有损硬件转码引擎、组件管理与调度模型（零 `unsafe`，不占用下载与直播并发槽位）：
//! - 按需安装带 minisign 签名校验的官方转码组件（支持卸载与版本回退），或绑定本机 FFmpeg；
//! - 自动探测 Apple VideoToolbox / NVIDIA NVENC / Intel QSV / AMD AMF / VAAPI 硬件编码器，失败自动回退软编；
//! - 提供首批四项有损预设：兼容播放（MP4 H.264 + AAC）、节省空间（MP4 HEVC + AAC）、限制目标文件大小（严格计入音轨与容器开销，超限硬拒收）与导出 MP3；
//! - 全程只写同目录临时文件、终验通过后原子发布，永不覆盖原文件，失败/重启可零源流量重试。

pub mod component;
pub mod probe;
pub mod runner;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use solen_toolbox::ConflictPolicy;
use thiserror::Error;

use crate::TaskId;

/// 后台有损转码默认并发数（独立于下载并发名额，避免压榨 CPU/GPU）。
pub const DEFAULT_TRANSCODE_CONCURRENT: u8 = 1;
/// 后台有损转码并发上限。
pub const MAX_TRANSCODE_CONCURRENT: u8 = 2;
/// 后台转码默认最低磁盘余量保护（1 GiB）。
pub const DEFAULT_MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024;
/// 官方转码组件默认清单地址（用户未自定义时指向官方发行源）。
pub const DEFAULT_COMPONENT_MANIFEST_URL: &str =
    "https://solenapp.org/components/ffmpeg-manifest.json";

/// 有损转码作业编号（持久化于 SQLite `transcode_job` 表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TranscodeJobId(pub i64);

/// 转码引擎来源策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TranscodeEngineMode {
    /// 优先使用已安装的官方转码组件，未安装时自动探测本机 PATH 中的 FFmpeg
    #[default]
    Auto,
    /// 仅使用官方按需安装的转码组件
    Component,
    /// 仅使用用户指定的本机 FFmpeg 可执行文件路径
    CustomPath,
}

impl TranscodeEngineMode {
    pub fn code(self) -> &'static str {
        match self {
            TranscodeEngineMode::Auto => "auto",
            TranscodeEngineMode::Component => "component",
            TranscodeEngineMode::CustomPath => "custom-path",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "auto" => Some(TranscodeEngineMode::Auto),
            "component" => Some(TranscodeEngineMode::Component),
            "custom-path" => Some(TranscodeEngineMode::CustomPath),
            _ => None,
        }
    }
}

/// 持久化于独立 `transcode_config` 表的后台转码引擎与调度配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscodeConfig {
    pub engine_mode: TranscodeEngineMode,
    pub custom_ffmpeg_path: Option<PathBuf>,
    pub component_manifest_url: Option<String>,
    /// 后台转码并发上限（1..=2，独立于下载并发名额）
    pub max_concurrent: u8,
    /// 触发转码前目标目录须保留的最低可用磁盘空间（字节）
    pub min_free_bytes: u64,
    /// 是否优先启用硬件编码器（VideoToolbox / NVENC / QSV / AMF / VAAPI）
    pub prefer_hw_accel: bool,
}

impl Default for TranscodeConfig {
    fn default() -> Self {
        Self {
            engine_mode: TranscodeEngineMode::Auto,
            custom_ffmpeg_path: None,
            component_manifest_url: None,
            max_concurrent: DEFAULT_TRANSCODE_CONCURRENT,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            prefer_hw_accel: true,
        }
    }
}

impl TranscodeConfig {
    pub fn check(&self) -> Result<(), TranscodeError> {
        if !(1..=MAX_TRANSCODE_CONCURRENT).contains(&self.max_concurrent) {
            return Err(TranscodeError::InvalidInput(format!(
                "后台转码并发数须在 1–{MAX_TRANSCODE_CONCURRENT} 之间"
            )));
        }
        if let Some(path) = &self.custom_ffmpeg_path
            && !path.is_absolute()
        {
            return Err(TranscodeError::InvalidInput(
                "自定义 FFmpeg 路径必须为绝对路径".to_owned(),
            ));
        }
        if let Some(url) = &self.component_manifest_url {
            let trimmed = url.trim();
            if !trimmed.is_empty()
                && !trimmed.starts_with("https://")
                && !trimmed.starts_with("http://")
            {
                return Err(TranscodeError::InvalidInput(
                    "组件清单地址必须以 http:// 或 https:// 开头".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// 硬件加速编码后端类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HwAccelKind {
    VideoToolbox,
    Nvenc,
    Qsv,
    Amf,
    Vaapi,
    Software,
}

impl HwAccelKind {
    pub fn is_hardware(self) -> bool {
        !matches!(self, HwAccelKind::Software)
    }

    pub fn label(self) -> &'static str {
        match self {
            HwAccelKind::VideoToolbox => "Apple VideoToolbox",
            HwAccelKind::Nvenc => "NVIDIA NVENC",
            HwAccelKind::Qsv => "Intel QSV",
            HwAccelKind::Amf => "AMD AMF",
            HwAccelKind::Vaapi => "Linux VAAPI",
            HwAccelKind::Software => "CPU 软件编码",
        }
    }
}

/// 单个可用编码器描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderChoice {
    pub name: String,
    pub accel: HwAccelKind,
}

/// FFmpeg 可执行文件来源分类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FfmpegSource {
    OfficialComponent { version: String },
    CustomPath,
    SystemPath,
}

/// 探测到的 FFmpeg 二进制能力快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegCapabilities {
    pub path: PathBuf,
    pub source: FfmpegSource,
    pub version: String,
    pub h264_encoders: Vec<EncoderChoice>,
    pub hevc_encoders: Vec<EncoderChoice>,
    pub aac_encoders: Vec<String>,
    pub mp3_encoders: Vec<String>,
    pub preferred_h264: Option<EncoderChoice>,
    pub preferred_hevc: Option<EncoderChoice>,
}

/// 官方转码组件在本地数据目录的持久化状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentState {
    pub installed_version: String,
    pub previous_version: Option<String>,
    pub binary_path: PathBuf,
    pub sha256: String,
    pub installed_at: i64,
    pub source_url: Option<String>,
}

/// 转码环境探测总览（供界面设置与控制协议一次性展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscodeEnvReport {
    pub config: TranscodeConfig,
    pub component: Option<ComponentState>,
    pub active_ffmpeg: Option<FfmpegCapabilities>,
    pub system_ffmpeg: Option<FfmpegCapabilities>,
    pub custom_ffmpeg: Option<FfmpegCapabilities>,
    pub probe_error: Option<String>,
}

/// 限大小压缩模式可选的视频编码器系列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetVideoCodec {
    #[default]
    H264,
    Hevc,
}

/// 首批四项有损后处理预设。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum TranscodePreset {
    /// 兼容播放：MP4（`+faststart`），H.264 `yuv420p` + AAC 192 kbps，保留多音轨与兼容软字幕
    CompatibleMp4,
    /// 节省空间：MP4（`hvc1` + `+faststart`），HEVC + AAC 128 kbps，保留多音轨与兼容软字幕
    CompactHevc,
    /// 限制目标文件大小：严格计入音轨与容器封装开销，超限严禁标为成功
    #[serde(rename_all = "camelCase")]
    TargetSize {
        max_bytes: u64,
        #[serde(default)]
        codec: TargetVideoCodec,
    },
    /// 导出 MP3 音频：默认 192 kbps，可指定音轨下标（默认首条音轨）
    #[serde(rename_all = "camelCase")]
    ExportMp3 {
        #[serde(default = "default_mp3_bitrate_kbps")]
        bitrate_kbps: u16,
        #[serde(default)]
        audio_stream_index: Option<usize>,
    },
}

fn default_mp3_bitrate_kbps() -> u16 {
    192
}

/// 限大小模式允许的最大目标体积上限（1 TiB，远小于 `i64::MAX`，杜绝 SQLite 与码率乘法溢出）。
pub const MAX_TARGET_SIZE_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

impl TranscodePreset {
    pub fn default_extension(&self) -> &'static str {
        match self {
            TranscodePreset::ExportMp3 { .. } => "mp3",
            TranscodePreset::CompatibleMp4
            | TranscodePreset::CompactHevc
            | TranscodePreset::TargetSize { .. } => "mp4",
        }
    }

    pub fn default_suffix(&self) -> &'static str {
        match self {
            TranscodePreset::CompatibleMp4 => "compatible",
            TranscodePreset::CompactHevc => "hevc",
            TranscodePreset::TargetSize { .. } => "compact",
            TranscodePreset::ExportMp3 { .. } => "audio",
        }
    }

    pub fn target_bytes(&self) -> Option<u64> {
        match self {
            TranscodePreset::TargetSize { max_bytes, .. } => Some(*max_bytes),
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<(), TranscodeError> {
        match self {
            TranscodePreset::CompatibleMp4 | TranscodePreset::CompactHevc => Ok(()),
            TranscodePreset::TargetSize { max_bytes, .. } => {
                if *max_bytes < 128 * 1024 {
                    return Err(TranscodeError::InvalidInput(
                        "目标文件大小上限至少需 128 KiB".to_owned(),
                    ));
                }
                if *max_bytes > MAX_TARGET_SIZE_BYTES {
                    return Err(TranscodeError::InvalidInput(
                        "目标文件大小上限不能超过 1 TiB".to_owned(),
                    ));
                }
                Ok(())
            }
            TranscodePreset::ExportMp3 { bitrate_kbps, .. } => {
                if !matches!(*bitrate_kbps, 64 | 96 | 128 | 160 | 192 | 256 | 320) {
                    return Err(TranscodeError::InvalidInput(
                        "MP3 码率须为 64 / 96 / 128 / 160 / 192 / 256 / 320 kbps 之一".to_owned(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// 有损转码作业状态（独立于下载任务状态机）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TranscodeJobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TranscodeJobStatus {
    pub fn code(self) -> &'static str {
        match self {
            TranscodeJobStatus::Queued => "queued",
            TranscodeJobStatus::Running => "running",
            TranscodeJobStatus::Done => "done",
            TranscodeJobStatus::Failed => "failed",
            TranscodeJobStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "queued" => Some(TranscodeJobStatus::Queued),
            "running" => Some(TranscodeJobStatus::Running),
            "done" => Some(TranscodeJobStatus::Done),
            "failed" => Some(TranscodeJobStatus::Failed),
            "cancelled" => Some(TranscodeJobStatus::Cancelled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            TranscodeJobStatus::Queued | TranscodeJobStatus::Running
        )
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// 提交有损转码作业的请求参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewTranscodeRequest {
    #[serde(default)]
    pub source_task_id: Option<TaskId>,
    pub source_path: PathBuf,
    pub preset: TranscodePreset,
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub output_name: Option<String>,
    #[serde(default)]
    pub conflict: ConflictPolicy,
    /// 单次作业是否覆盖全局硬件加速偏好；None 时遵循 `TranscodeConfig::prefer_hw_accel`
    #[serde(default)]
    pub prefer_hw_accel: Option<bool>,
}

/// 单条有损转码作业持久化快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscodeJob {
    pub id: TranscodeJobId,
    pub source_task_id: Option<TaskId>,
    pub source_path: PathBuf,
    pub source_sha256: Option<String>,
    pub preset: TranscodePreset,
    pub output_dir: Option<PathBuf>,
    pub output_name: Option<String>,
    pub conflict: ConflictPolicy,
    pub prefer_hw_accel: Option<bool>,
    pub final_path: Option<PathBuf>,
    pub status: TranscodeJobStatus,
    /// 千分比进度 `0..=1000`
    pub progress_permille: u16,
    pub stage: String,
    pub encoder_used: Option<String>,
    pub hw_accel: Option<HwAccelKind>,
    pub target_bytes: Option<u64>,
    pub output_bytes: Option<u64>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

/// 有损转码与组件管理结构化错误。
#[derive(Debug, Error)]
pub enum TranscodeError {
    #[error("未找到可用的转码组件或本机 FFmpeg，请先安装官方转码组件或在设置中指定 FFmpeg 路径")]
    ComponentMissing,
    #[error("参数不合法：{0}")]
    InvalidInput(String),
    #[error(
        "目标体积上限过小（上限 {target_bytes} 字节，最少需 {min_required_bytes} 字节以容纳音轨与封装开销）"
    )]
    TargetSizeImpossible {
        target_bytes: u64,
        min_required_bytes: u64,
    },
    #[error(
        "转码输出体积超出目标上限（实际 {actual_bytes} 字节 > 上限 {target_bytes} 字节），已删除超限临时文件"
    )]
    TargetSizeExceeded {
        target_bytes: u64,
        actual_bytes: u64,
    },
    #[error("目标磁盘可用空间不足（可用 {available_bytes} 字节，至少需要 {required_bytes} 字节）")]
    InsufficientDiskSpace {
        available_bytes: u64,
        required_bytes: u64,
    },
    #[error("原文件在重试前已发生变化或不存在，已中止转码以保护一致性：{path}")]
    SourceModified { path: PathBuf },
    #[error("组件签名或校验失败：{0}")]
    ComponentVerify(String),
    #[error("组件操作失败：{0}")]
    Component(String),
    #[error("FFmpeg 执行失败：{0}")]
    EncoderFailed(String),
    #[error("已取消转码")]
    Cancelled,
    #[error("底层媒体处理失败：{0}")]
    Toolbox(#[from] solen_toolbox::ToolboxError),
    #[error("{action}失败（{path}）：{cause}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        cause: std::io::Error,
    },
}

impl TranscodeError {
    pub fn kind_code(&self) -> &'static str {
        match self {
            TranscodeError::ComponentMissing => "component-missing",
            TranscodeError::InvalidInput(_) => "invalid-input",
            TranscodeError::TargetSizeImpossible { .. } => "target-size-impossible",
            TranscodeError::TargetSizeExceeded { .. } => "target-size-exceeded",
            TranscodeError::InsufficientDiskSpace { .. } => "insufficient-disk-space",
            TranscodeError::SourceModified { .. } => "source-modified",
            TranscodeError::ComponentVerify(_) => "component-verify",
            TranscodeError::Component(_) => "component",
            TranscodeError::EncoderFailed(_) => "encoder-failed",
            TranscodeError::Cancelled => "cancelled",
            TranscodeError::Toolbox(_) => "toolbox",
            TranscodeError::Io { .. } => "io",
        }
    }
}

pub(crate) fn unix_now() -> i64 {
    jiff::Timestamp::now().as_second()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_preset_status_and_error_contracts() {
        for mode in [
            TranscodeEngineMode::Auto,
            TranscodeEngineMode::Component,
            TranscodeEngineMode::CustomPath,
        ] {
            assert_eq!(TranscodeEngineMode::parse(mode.code()), Some(mode));
        }
        assert_eq!(TranscodeEngineMode::parse("invalid"), None);

        let mut cfg = TranscodeConfig::default();
        cfg.check().unwrap();
        cfg.max_concurrent = 0;
        assert!(cfg.check().is_err());
        cfg.max_concurrent = 3;
        assert!(cfg.check().is_err());
        cfg.max_concurrent = 2;
        cfg.custom_ffmpeg_path = Some(PathBuf::from("relative/ffmpeg"));
        assert!(cfg.check().is_err());
        cfg.custom_ffmpeg_path = None;
        cfg.component_manifest_url = Some("ftp://bad".to_owned());
        assert!(cfg.check().is_err());

        for kind in [
            HwAccelKind::VideoToolbox,
            HwAccelKind::Nvenc,
            HwAccelKind::Qsv,
            HwAccelKind::Amf,
            HwAccelKind::Vaapi,
            HwAccelKind::Software,
        ] {
            assert!(!kind.label().is_empty());
            assert_eq!(kind.is_hardware(), kind != HwAccelKind::Software);
        }

        assert!(TranscodePreset::CompatibleMp4.validate().is_ok());
        assert!(TranscodePreset::CompactHevc.validate().is_ok());
        assert_eq!(TranscodePreset::CompactHevc.default_suffix(), "hevc");
        assert_eq!(
            TranscodePreset::ExportMp3 {
                bitrate_kbps: 192,
                audio_stream_index: None
            }
            .default_extension(),
            "mp3"
        );
        assert!(
            TranscodePreset::ExportMp3 {
                bitrate_kbps: 111,
                audio_stream_index: None
            }
            .validate()
            .is_err()
        );
        assert!(
            TranscodePreset::TargetSize {
                max_bytes: 1024,
                codec: TargetVideoCodec::H264
            }
            .validate()
            .is_err()
        );

        for st in [
            TranscodeJobStatus::Queued,
            TranscodeJobStatus::Running,
            TranscodeJobStatus::Done,
            TranscodeJobStatus::Failed,
            TranscodeJobStatus::Cancelled,
        ] {
            assert_eq!(TranscodeJobStatus::parse(st.code()), Some(st));
            assert_eq!(st.is_active(), !st.is_terminal());
        }
        assert_eq!(TranscodeJobStatus::parse("other"), None);
        assert_eq!(
            TranscodeError::ComponentMissing.kind_code(),
            "component-missing"
        );
        assert_eq!(TranscodeError::Cancelled.kind_code(), "cancelled");
    }
}
