//! 离线无损媒体工具箱的错误类型。

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// 无损工具箱操作失败原因。
#[derive(Debug, Error)]
pub enum ToolboxError {
    /// 输入或目标路径校验失败（非普通文件、含非法片段、目录等）。
    #[error("无效路径（{path}）：{reason}")]
    InvalidPath { path: PathBuf, reason: String },

    /// 输出路径与某个输入文件指向同一物理文件，拒绝覆写原文件。
    #[error("输出路径与输入文件指向同一文件，拒绝覆盖原文件：{path}")]
    OutputIsInput { path: PathBuf },

    /// 输出路径已存在且调用方选择不自动编号，严禁静默覆盖。
    #[error("目标文件已存在且禁止覆盖：{path}")]
    OutputExists { path: PathBuf },

    /// 参数本身不合法（如空选轨、起止时间倒挂、拼接分段不足等）。
    #[error("无效参数：{0}")]
    InvalidInput(String),

    /// 容器与编码组合不兼容（预检即拒绝，避免半途静默丢轨）。
    #[error("容器与轨道编码不兼容：{0}")]
    Incompatible(String),

    /// 不支持的输入文件格式或字幕格式。
    #[error("不支持的媒体格式（{path}）：{reason}")]
    UnsupportedFormat { path: PathBuf, reason: String },

    /// 字幕文件解析失败。
    #[error("字幕文件解析失败（{path}）：{reason}")]
    SubtitleParse { path: PathBuf, reason: String },

    /// 拼接时分段编码参数不一致。
    #[error("第 {segment_index} 个分段参数不一致：{detail}")]
    ConcatMismatch {
        segment_index: usize,
        detail: String,
    },

    /// 操作在完成前被用户取消（临时文件已清理）。
    #[error("操作已取消")]
    Cancelled,

    /// FFmpeg 底层调用返回错误。
    #[error("媒体处理失败（{action}）：{message}")]
    Ffmpeg {
        action: &'static str,
        code: i32,
        message: String,
    },

    /// 输出文件终验未通过（空文件、容器头尾损坏或流数量不匹配）。
    #[error("输出文件校验失败：{0}")]
    VerificationFailed(String),

    /// 本地文件系统 I/O 错误。
    #[error("文件操作失败（{action} {path}）：{source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl ToolboxError {
    pub(crate) fn io(action: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            action,
            path: path.into(),
            source,
        }
    }
}
