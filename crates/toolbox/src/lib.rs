//! Solen 离线无损媒体工具箱底层引擎（基于静态链接 FFmpeg 9.1）：
//! - 100% 离线零网络流量、零重编码 stream copy；
//! - 支持本地媒体文件探测（容器/时长/章节/封面/HDR/多轨明细）与容器兼容性预检；
//! - 支持四大无损操作：转封装（MKV ↔ MP4 / MOV）、提取原音轨（`.m4a`/`.opus`/`.flac`/`.mp3`/`.ac3`/`.eac3`/`.mka`）、
//!   混流外挂音轨与软字幕（`.srt`/`.vtt`/`.ass`）、关键帧对齐无损截取与同规格多段无损拼接；
//! - 严格守卫原文件完整性：全程写入 `.solen-tmp-*` 临时文件、支持取消清理、回读终验后原子无覆盖落盘。

pub mod audio_writer;
pub mod compat;
pub mod error;
pub mod ffi;
pub mod flv;
pub mod flv_mux;
pub mod lang;
pub mod ops;
pub mod probe;
pub mod safety;
pub mod subtitles;
pub mod types;

pub use compat::check_remux_compatibility;
pub use error::ToolboxError;
pub use ffi::{MediaVerificationDigest, StreamVerificationDigest, verify_media_digest};
pub use flv_mux::{
    FinishedFlvSegment, FlvLiveSegmentWriter, FlvStreamParser, LiveFlvHeader, LiveFlvTag,
    LiveSplitReason, LiveTagAction,
};
pub use ops::{ProgressCallback, execute, run_concat, run_extract_audio, run_remux};
pub use probe::{probe_keyframe_before, probe_media};
pub use safety::{default_output_path, resolve_output_path, sha256_file};
pub use subtitles::{format_timestamp_us, parse_subtitle_file, parse_user_timestamp_us};
pub use types::{
    AudioExportFormat, CancelToken, ChapterInfo, ClipRange, CompatIssue, CompatLevel,
    CompatibilityReport, ConcatRequest, ConflictPolicy, CoverInfo, DynamicRange,
    ExternalAudioInput, ExternalSubtitleInput, ExtractAudioRequest, KeyframeAlign, MediaProbe,
    ProgressUpdate, RemuxRequest, StreamKind, SubtitleCompatPolicy, TargetContainer, ToolboxOutput,
    ToolboxRequest, TrackInfo, TrackSelection,
};
