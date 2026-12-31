//! 任务：用户新建的一次下载或录制，及其在存储里的状态。

use std::num::NonZeroU64;
use std::path::PathBuf;

use hs_m3u8_core::hls::Preference;
use hs_m3u8_core::{MergedFile, OutputOptions, Proxy, Target, Url, remux::Container};

use crate::Failure;
use crate::browser::BrowserKind;
use crate::checksum::Checksums;
use crate::preference::StoredPreference;

/// 点播时间段裁切（从播放列表开头算起，`end` 不含终点；`None` 表示裁切至结尾）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClipRange {
    pub start: std::time::Duration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<std::time::Duration>,
}

impl ClipRange {
    /// 按毫秒构造并校验时间段（终点须严格晚于起点）。
    pub fn from_millis(start_ms: u64, end_ms: Option<u64>) -> Result<Self, crate::Error> {
        let clip = Self {
            start: std::time::Duration::from_millis(start_ms),
            end: end_ms.map(std::time::Duration::from_millis),
        };
        if clip.is_empty() {
            return Err(crate::Error::InvalidInput(
                "裁切终点必须晚于起点".to_owned(),
            ));
        }
        Ok(clip)
    }

    pub fn is_empty(self) -> bool {
        self.end.is_some_and(|end| end <= self.start)
    }

    pub fn start_ms(self) -> u64 {
        u64::try_from(self.start.as_millis()).unwrap_or(u64::MAX)
    }

    pub fn end_ms(self) -> Option<u64> {
        self.end
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

impl From<ClipRange> for hs_m3u8_core::Clip {
    fn from(range: ClipRange) -> Self {
        Self {
            start: range.start,
            end: range.end,
        }
    }
}

impl From<hs_m3u8_core::Clip> for ClipRange {
    fn from(clip: hs_m3u8_core::Clip) -> Self {
        Self {
            start: clip.start,
            end: clip.end,
        }
    }
}

/// HLS / DASH 直播录制的起点模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LiveStartMode {
    /// 从当前实时最新时刻开始（对应 `LiveStart::FromEnd(Duration::ZERO)`）
    #[default]
    LiveEdge,
    /// 从服务端当前可用滑窗最早起点开始（对应 `LiveStart::WindowStart`）
    WindowStart,
    /// 从当前末尾回看指定秒数开始（对应 `LiveStart::FromEnd(Duration::from_secs(secs))`）
    FromEnd { secs: u64 },
}

/// HLS / DASH 直播滑窗回看与定时收尾选项。
///
/// 「只下当前滑窗」采用 `LiveStartMode::WindowStart` + `max_duration_secs: Some(window_secs)` 建模并持久化，
/// 应用意外退出或重启后恢复时，`hs-m3u8-core` 会计入已录分片声明时长并继续录完剩余时长而非误停。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct LiveRecordOptions {
    #[serde(default)]
    pub start: LiveStartMode,
    /// 可选最大录制时长（秒，须 > 0）；None 表示不限时直至直播结束或手动停止。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
}

impl LiveRecordOptions {
    /// 构造「只下当前滑窗」策略：`WindowStart + max_duration`。
    pub fn current_window(window_duration: std::time::Duration) -> Self {
        let secs = window_duration.as_secs().max(1);
        Self {
            start: LiveStartMode::WindowStart,
            max_duration_secs: Some(secs),
        }
    }

    pub fn validate(&self) -> Result<(), crate::Error> {
        if let LiveStartMode::FromEnd { secs } = self.start
            && secs == 0
        {
            return Err(crate::Error::InvalidInput(
                "回看时长必须大于 0 秒".to_owned(),
            ));
        }
        if self.max_duration_secs == Some(0) {
            return Err(crate::Error::InvalidInput(
                "最大录制时长必须大于 0 秒".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn max_duration(&self) -> Option<std::time::Duration> {
        self.max_duration_secs.map(std::time::Duration::from_secs)
    }

    pub fn is_default(&self) -> bool {
        self.start == LiveStartMode::LiveEdge && self.max_duration_secs.is_none()
    }

    /// 转换为 `hs-m3u8-core` 的 [`hs_m3u8_core::LiveOptions`]。
    pub fn to_core_options(&self) -> hs_m3u8_core::LiveOptions {
        let start = match self.start {
            LiveStartMode::LiveEdge => hs_m3u8_core::LiveStart::FromEnd(std::time::Duration::ZERO),
            LiveStartMode::WindowStart => hs_m3u8_core::LiveStart::WindowStart,
            LiveStartMode::FromEnd { secs } => {
                hs_m3u8_core::LiveStart::FromEnd(std::time::Duration::from_secs(secs))
            }
        };
        hs_m3u8_core::LiveOptions {
            start,
            max_duration: self.max_duration(),
            ..Default::default()
        }
    }
}

/// HTTP-FLV 直播输出容器格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlvLiveContainer {
    #[default]
    Mp4,
    Matroska,
}

impl FlvLiveContainer {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Matroska => "mkv",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Matroska => "matroska",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "mp4" => Some(Self::Mp4),
            "matroska" | "mkv" => Some(Self::Matroska),
            _ => None,
        }
    }

    pub fn toolbox_container(self) -> solen_toolbox::TargetContainer {
        match self {
            Self::Mp4 => solen_toolbox::TargetContainer::Mp4,
            Self::Matroska => solen_toolbox::TargetContainer::Mkv,
        }
    }
}

/// HTTP-FLV 直播流录制规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlvLiveSpec {
    /// 主输出基础路径（绝对路径，如 `/dir/stream.mp4` 或 `/dir/stream.mkv`）；
    /// 单段完成时直接落于此路径，多段时落于 `stream-part-001.mp4`、`stream-part-002.mp4`…
    pub path: PathBuf,
    pub container: FlvLiveContainer,
    /// 可选最大录制总时长（秒，跨断流与重启累计所有分段时长）。
    pub max_duration_secs: Option<u64>,
}

/// HTTP-FLV 直播已安全封尾落盘的单个分段文件摘要。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FlvLiveSegment {
    /// 1 起始递增分段序号
    pub index: u32,
    /// 已安全封尾固化的分段文件绝对路径
    pub path: PathBuf,
    /// 该分段时长（毫秒）
    pub duration_ms: u64,
    /// 该分段文件大小（字节）
    pub bytes: u64,
    /// 结束该分段的原因编码（如 `"eof"`、`"network"`、`"codec-changed"`、`"timestamp-jump"`、`"stopped"`、`"paused"`、`"duration-reached"`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_reason: Option<String>,
}

/// 直播单条字幕轨尾部未录到明细（源自 `LiveReport::unrecorded_tails`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LiveTailGap {
    pub session: u32,
    pub track: usize,
    /// 大致中断时刻（相对输出开头的毫秒数）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
    /// 原因分类（`"ended"` / `"failed"` / `"broken"`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// 输出要哪几种。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Mp4,
    Matroska,
    Hls,
    Both,
}

/// 选了字幕轨时的交付方式（合并文件为 MP4 / MKV 时生效；纯本地 HLS 自动写入 WebVTT 字幕轨）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleDelivery {
    /// 软嵌入输出容器（MKV 为 SubRip，MP4 为 mov_text）
    #[default]
    Embed,
    /// 外挂 `.srt` 字幕文件（WebVTT / TTML 按画面时间轴对齐转为 `.srt`）
    SidecarSrt,
    /// 同时软嵌入容器并另存外挂 `.srt`
    Both,
}

impl SubtitleDelivery {
    pub(crate) fn code(self) -> &'static str {
        match self {
            SubtitleDelivery::Embed => "embed",
            SubtitleDelivery::SidecarSrt => "srt",
            SubtitleDelivery::Both => "both",
        }
    }

    pub(crate) fn parse(code: &str) -> Option<Self> {
        Some(match code {
            "embed" => SubtitleDelivery::Embed,
            "srt" => SubtitleDelivery::SidecarSrt,
            "both" => SubtitleDelivery::Both,
            _ => return None,
        })
    }
}

/// 任务存储里的编号，新建时由 SQLite 分配。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct TaskId(pub i64);

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "任务 {}", self.0)
    }
}

/// 照它把任务定下：是哪种任务、怎么下、存到哪；输出路径由服务按它取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    pub url: Url,
    /// 额外的请求头
    pub headers: Vec<(String, String)>,
    /// 输出放在哪个目录，须是绝对路径
    pub folder: PathBuf,
    /// 来源网页地址（网页找流、插件重定向等保留原网页）
    pub source_page: Option<Url>,
    /// 来源浏览器（从浏览器扩展交接的任务记录对应浏览器，如 Chrome / Edge / Firefox）
    pub source_browser: Option<BrowserKind>,
    /// 是否允许覆盖磁盘上已有的同名输出（用户在重名询问中选择覆盖时为 true）
    pub overwrite: bool,
    /// 是否强制按自动编号避开重名（用户在重名询问中选择另存为时为 true）
    pub auto_number: bool,
    /// 重名时是否强制弹出重名询问舞台（已完成且原成品仍在磁盘的重新下载，无视全局自动编号设置）
    pub ask_duplicate: bool,
    /// 用户在确认或重名询问中指定的文件名或主名
    pub custom_name: Option<String>,
    /// 网页视频任务定稿时固化绑定的插件账号 ID
    pub plugin_account: Option<String>,
    pub kind: DraftKind,
}

/// 定下的是哪种任务，及这种任务特有的选择。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DraftKind {
    /// HLS / DASH 的点播或直播
    Hls {
        /// 视频所在网页的标题，任务的标题与主名照它取（见 [`crate::task_title`]）；None 时由地址得出
        title: Option<String>,
        /// 选轨偏好；按下标选的存不了（主播放列表变了下标就不是同一条），报 [`crate::Error::InvalidInput`]
        preference: Preference,
        output: OutputKind,
        /// 来源是直播时录制；点播时不起作用
        live: bool,
        /// 只要音频（原音轨无损提取为 `.m4a` 或 `.mka`）；不能与本地 HLS 输出同用
        audio_only: bool,
        /// 选了字幕时的交付方式（内封 / 外挂 `.srt` / 两者）
        subtitles: SubtitleDelivery,
        /// 点播时间段裁切（从开头算起，直播禁用）
        clip: Option<ClipRange>,
        /// 直播滑窗回看与定时收尾选项（点播为默认值）
        live_options: LiveRecordOptions,
    },
    /// HTTP-FLV 实时直播流
    FlvLive {
        title: Option<String>,
        container: FlvLiveContainer,
        max_duration_secs: Option<u64>,
    },
    /// 单个文件
    File {
        /// 文件名，服务器给的（Content-Disposition）或由重定向之后的地址得出（见 [`crate::file_name`]），服务再整理一遍；
        /// None 时由 [`Draft::url`] 得出
        name: Option<String>,
        expected: Expected,
        /// 每个请求最多取多少字节；None 时不限（见 [`FileSpec::chunk_size`]）
        chunk_size: Option<NonZeroU64>,
    },
    /// BT：[`Draft::url`] 为磁力链接或种子文件的 `file:` 地址，没有请求头
    Torrent {
        /// 种子的续传数据：种子文件转成的或磁力链接取到的
        resume: Vec<u8>,
        /// 要下的文件（[`crate::TorrentFile::index`]），至少一个
        wanted: Vec<i32>,
    },
    /// 云离线：[`Draft::url`] 为磁力 / eD2k / 种子地址，交由实现了 `provides.cloud` 的插件离线并取回
    Cloud {
        provider: CloudProvider,
        plugin: Option<String>,
        user: String,
    },
    /// 网页视频（插件解析）：[`Draft::url`] 为网页地址，请求头只能有 Cookie（解析与下载时带上）
    Web(Box<WebDraft>),
}

/// 网页视频任务选中的单条字幕轨标识（持久化于任务库，续传/重解析时按 `(language, auto)` 匹配最新字幕直链）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WebSubtitleSpec {
    /// 字幕语言标签（如 `zh-Hans`、`zh-Hant`、`en`、`ja`）。
    pub language: String,
    /// 可选的人类可读语言名（如 `English`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 是否为站点自动生成字幕。
    #[serde(default)]
    pub auto: bool,
}

/// 网页视频任务的定稿内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WebDraft {
    /// 解析它的插件的编号
    pub plugin: String,
    /// 解析出的标题：任务的标题与输出的主名照它取
    pub title: String,
    /// 来源站点标识与视频编号（见 [`solen_plugin::Media`]）
    pub extractor: String,
    pub video_id: String,
    /// 选中的画质（[`crate::web::Choice`] 里的）：视频与另配的音频的格式、合并后的容器与扩展名
    pub video: Option<solen_plugin::FormatKey>,
    pub audio: Option<solen_plugin::FormatKey>,
    pub container: crate::web::Container,
    pub ext: String,
    /// 选中的文本字幕轨（空表示不下载字幕）
    pub subtitles: Vec<WebSubtitleSpec>,
    /// 选中字幕时的交付方式（内封 / 外挂 `.srt` / 两者）
    pub subtitle_delivery: SubtitleDelivery,
}

/// 新建任务时给定的内容，续传与续录照它重建请求；之后只有请求头可在任务停着时改（[`crate::Handle::set_headers`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    /// 列表里显示的名字：HLS 为输出的主名，文件为文件名，BT 为内容的根名，云离线为网盘给的名字（定下根之后为根名），
    /// 网页视频为输出的主名
    pub title: String,
    pub url: Url,
    /// 额外的请求头，原样存储（含凭据时同样明文，存储文件只有本人可读写）
    pub headers: Vec<(String, String)>,
    /// 来源网页地址（从网页找流、插件解析或重定向而来时保留原网页）
    pub source_page: Option<Url>,
    /// 来源浏览器（从浏览器扩展交接的任务记录对应浏览器）
    pub source_browser: Option<BrowserKind>,
    pub kind: Kind,
}

/// 任务的种类及这种任务特有的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// 还没定下是哪种任务：只有来源与保存目录，磁盘上没有它的东西
    Pending(PendingSpec),
    Hls(HlsSpec),
    FlvLive(FlvLiveSpec),
    File(FileSpec),
    Torrent(TorrentSpec),
    Cloud(CloudSpec),
    Web(WebSpec),
}

/// 还没定下的任务的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSpec {
    /// 保存目录（绝对路径）：建任务时给的；定下时没另选保存目录的任务存到这里
    pub folder: PathBuf,
    /// 按设置「按类型分目录」自动归入子目录；用户显式指定特定保存目录时为 false
    pub auto_categorize: bool,
    /// 来源是磁力链接或本机 `.torrent` 文件时的信息哈希（40 位小写十六进制），供批量预览在任务尚未定稿前查重锁定
    pub torrent_info_hash: Option<String>,
}

/// HLS / DASH 任务特有的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSpec {
    pub preference: StoredPreference,
    pub output: OutputSpec,
    /// 来源是直播时录制；点播时不起作用
    pub live: bool,
    /// 只要音频（原音轨无损提取为 `.m4a` 或 `.mka`），续传时须给核心相同的值
    pub audio_only: bool,
    /// 选了字幕时的交付方式（内封 / 外挂 `.srt` / 两者）
    pub subtitles: SubtitleDelivery,
    /// 点播时间段裁切（从开头算起，续传须给核心相同的值；直播总为 None）
    pub clip: Option<ClipRange>,
    /// 直播滑窗回看起点与定时收尾选项（点播总为默认值）
    pub live_options: LiveRecordOptions,
}

/// 文件任务特有的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSpec {
    /// 输出：以文件名结尾的绝对路径
    pub path: PathBuf,
    /// 新建前认出地址时服务器报的，第一次下载按它核对是不是同一个文件
    pub expected: Expected,
    /// 每个请求最多取多少字节：对整段请求限速的站点（解析器给出）；None 时不限
    pub chunk_size: Option<NonZeroU64>,
}

/// BT 任务特有的内容；种子的续传数据另存（不随任务读出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentSpec {
    /// 种子的编号：信息哈希的十六进制，40 个小写字母与数字
    pub info_hash: String,
    /// 内容的根：保存目录下种子的文件（单文件的）或目录（多文件的），以文件名结尾的绝对路径；种子里的文件下到它的
    /// 所在目录
    pub root: PathBuf,
    /// 顺序下载开关（按分片序号顺序拉取，便于边下边播）
    pub sequential: bool,
    /// 视频首尾块（moov/header）优先开关
    pub prioritize_first_last: bool,
}

/// 云离线任务特有的内容；各文件的进度另存（见 [`CloudFile`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudSpec {
    pub provider: CloudProvider,
    /// 绑定的 `provides.cloud` 插件编号（历史内置 PikPak 迁出前的旧任务为 `None`，新任务或重新绑定后的任务为 `Some(plugin_id)`）。
    pub plugin: Option<String>,
    /// 建任务时登录的账号的用户编号：网盘上的离线任务与文件只在这个账号下，换了账号要换回来才能继续
    pub user: String,
    /// 网盘上离线任务的编号；提交成了才有（新建时在本机先记下任务，开始运行后才提交）
    pub job: Option<String>,
    /// 提交中：发出提交前网盘上已有的同一链接的离线任务编号；没在提交（还没开始提交或已拿到编号）时为 None。提交结果
    /// 不明时下次按它找之后新建的那个，不重复提交
    pub before: Option<Vec<String>>,
    /// 保存目录（绝对路径），内容的根放在这里
    pub folder: PathBuf,
    /// 内容的根：保存目录下的文件（网盘下到的是单个文件）或目录（文件夹），以文件名结尾的绝对路径。网盘下完、列出
    /// 文件时定下，之前为 None；定下时任务目录（[`Task::work_dir`]）随之定下
    pub root: Option<PathBuf>,
}

/// 网页视频任务特有的内容：每次开始与继续都重新解析网页，按格式编号找到这次的地址（地址会过期、与出口 IP 绑定）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSpec {
    /// 解析器的名字，如 `Youtube`
    pub extractor: String,
    /// 视频在这个网站上的编号
    pub video_id: String,
    /// 视频的格式（重新解析后按它认出同一个）；只要音频时为 None
    pub video: Option<solen_plugin::FormatKey>,
    /// 另配的音频（或只要音频时那一路）的格式；视频自带音频时为 None。`video` 与 `audio` 至少有一个
    pub audio: Option<solen_plugin::FormatKey>,
    pub container: crate::web::Container,
    /// 输出：以文件名结尾的绝对路径
    pub path: PathBuf,
    /// 解析它的插件的编号，重新解析时找同一个
    pub plugin: String,
    /// 选中的文本字幕轨（空表示不下载字幕）
    pub subtitles: Vec<WebSubtitleSpec>,
    /// 选中字幕时的交付方式（内封 / 外挂 `.srt` / 两者）
    pub subtitle_delivery: SubtitleDelivery,
}

impl WebSpec {
    /// 以 @ 开头的来源标识不属于插件编号的取值域。
    pub(crate) const PAGE_TRACKS: &'static str = "@page";
    pub fn page_tracks(&self) -> bool {
        self.plugin == Self::PAGE_TRACKS
    }
}

/// 提供云离线的来源类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudProvider {
    /// 历史内置 PikPak 迁出前的旧任务记录（不再内置执行，需绑定 `provides.cloud` 插件继续）。
    PikPak,
    /// 通用 `provides.cloud` 插件云离线任务。
    Plugin,
}

/// 云离线任务里的一个文件：网盘下完、列出文件时记下。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudFile {
    /// 网盘上的文件编号
    pub id: String,
    /// 相对内容的根的路径，以 `/` 分隔、各段都是清理过的文件名；内容的根就是这个文件时为空串
    pub path: String,
    /// 字节数
    pub size: u64,
    /// 期望摘要算法（历史 PikPak 旧记录固定为 `Some(ChecksumAlgorithm::Gcid)`，无摘要时为 `None`）。
    pub checksum_algo: Option<crate::checksum::ChecksumAlgorithm>,
    /// 期望摘要的小写十六进制值（与 `checksum_algo` 对应；无摘要时为空串）
    pub gcid: String,
    /// 已取回、核心装到了输出位置（还没校验）：输出位置上的东西是这个任务的，可以校验、不符时删
    pub fetched: bool,
    /// 已校验过；为 true 时 `fetched` 一定为 true
    pub done: bool,
    /// 定下根之后用户在网盘上删了它（或删进回收站），不取回、不算进总量；为 true 时 `fetched` 一定为 false
    pub skipped: bool,
}

/// 新建前认出地址是文件时服务器报的（响应头原样）。总字节数、ETag、Last-Modified、Content-Type 都没有时第一次下载
/// 无从核对。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expected {
    /// 总字节数
    pub length: Option<u64>,
    /// 支持范围请求：第一次下载据此带 If-Range 核对验证器（不支持的服务器一律回整个文件）
    pub accepts_ranges: bool,
    pub etag: Option<String>,
    /// 颁发 `etag` 与响应头的实际落地 HTTP(S) 源（`scheme://host[:port]`，302 跨源跳转时区分于跳转前的入口 URL）；旧记录为 None
    pub etag_origin: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
}

impl TaskSpec {
    /// 输出占用的路径（以文件名结尾的绝对路径）：HLS 为 MP4 与本地 HLS 目录中要的那些（MP4 在前），文件任务为文件，
    /// BT 与定下了根的云离线任务为内容的根，还没定下根的云离线任务与还没定下的任务没有。首项是主要的那个：显示的
    /// 文件名、所在的目录取它。
    pub fn outputs(&self) -> Vec<&std::path::Path> {
        match &self.kind {
            Kind::Pending(_) => Vec::new(),
            Kind::Hls(hls) => match &hls.output {
                OutputSpec::Mp4(path) | OutputSpec::Matroska(path) | OutputSpec::Hls(path) => {
                    vec![path]
                }
                OutputSpec::Both { mp4, hls } => vec![mp4, hls],
            },
            Kind::FlvLive(flv) => vec![&flv.path],
            Kind::File(file) => vec![&file.path],
            Kind::Torrent(torrent) => vec![&torrent.root],
            Kind::Cloud(cloud) => cloud.root.iter().map(PathBuf::as_path).collect(),
            Kind::Web(web) => vec![&web.path],
        }
    }

    /// HLS 任务特有的内容；别的任务为 None。
    pub fn hls(&self) -> Option<&HlsSpec> {
        match &self.kind {
            Kind::Hls(hls) => Some(hls),
            Kind::Pending(_)
            | Kind::FlvLive(_)
            | Kind::File(_)
            | Kind::Torrent(_)
            | Kind::Cloud(_)
            | Kind::Web(_) => None,
        }
    }

    /// HTTP-FLV 直播任务特有的内容；别的任务为 None。
    pub fn flv_live(&self) -> Option<&FlvLiveSpec> {
        match &self.kind {
            Kind::FlvLive(flv) => Some(flv),
            Kind::Pending(_)
            | Kind::Hls(_)
            | Kind::File(_)
            | Kind::Torrent(_)
            | Kind::Cloud(_)
            | Kind::Web(_) => None,
        }
    }

    /// 文件任务特有的内容；别的任务为 None。
    pub fn file(&self) -> Option<&FileSpec> {
        match &self.kind {
            Kind::File(file) => Some(file),
            Kind::Pending(_)
            | Kind::Hls(_)
            | Kind::FlvLive(_)
            | Kind::Torrent(_)
            | Kind::Cloud(_)
            | Kind::Web(_) => None,
        }
    }

    /// BT 任务特有的内容；别的任务为 None。
    pub fn torrent(&self) -> Option<&TorrentSpec> {
        match &self.kind {
            Kind::Torrent(torrent) => Some(torrent),
            Kind::Pending(_)
            | Kind::Hls(_)
            | Kind::FlvLive(_)
            | Kind::File(_)
            | Kind::Cloud(_)
            | Kind::Web(_) => None,
        }
    }

    /// 云离线任务特有的内容；别的任务为 None。
    pub fn cloud(&self) -> Option<&CloudSpec> {
        match &self.kind {
            Kind::Cloud(cloud) => Some(cloud),
            Kind::Pending(_)
            | Kind::Hls(_)
            | Kind::FlvLive(_)
            | Kind::File(_)
            | Kind::Torrent(_)
            | Kind::Web(_) => None,
        }
    }

    /// 还没定下的任务的内容；定下了的为 None。
    pub fn pending(&self) -> Option<&PendingSpec> {
        match &self.kind {
            Kind::Pending(pending) => Some(pending),
            Kind::Hls(_)
            | Kind::FlvLive(_)
            | Kind::File(_)
            | Kind::Torrent(_)
            | Kind::Cloud(_)
            | Kind::Web(_) => None,
        }
    }

    /// 网页视频任务特有的内容；别的任务为 None。
    pub fn web(&self) -> Option<&WebSpec> {
        match &self.kind {
            Kind::Web(web) => Some(web),
            Kind::Pending(_)
            | Kind::Hls(_)
            | Kind::FlvLive(_)
            | Kind::File(_)
            | Kind::Torrent(_)
            | Kind::Cloud(_) => None,
        }
    }

    /// 可用系统浏览器打开的来源网页（仅 `http` / `https`）：优先 [`TaskSpec::source_page`]，网页视频任务未单独记时为 [`TaskSpec::url`]。
    pub fn openable_source_page(&self) -> Option<&Url> {
        let page = self.source_page.as_ref().or(match &self.kind {
            Kind::Web(_) => Some(&self.url),
            _ => None,
        })?;
        matches!(page.scheme(), "http" | "https").then_some(page)
    }

    /// 导出可分享给他人或粘贴复用的下载链接：
    /// - 本机 `.torrent` 文件任务（`file://`）：已知 `info_hash` 时转为标准磁力链接（附规范编码的 `dn`），未知时返回 `None`；
    /// - 其他地址：若含内嵌认证信息（`username` / `password`）则剥离后再返回，避免粘贴分享时泄露凭据。
    pub fn copyable_download_url(&self) -> Option<String> {
        if self.url.scheme() == "file" {
            let info_hash = match &self.kind {
                Kind::Torrent(t) => Some(t.info_hash.as_str()),
                Kind::Pending(p) => p.torrent_info_hash.as_deref(),
                _ => None,
            }?;
            return magnet_fallback_url(info_hash, &self.title);
        }
        Some(strip_url_userinfo(&self.url))
    }

    /// 导出可分享的来源网页链接：仅当存在可打开来源页且剥离凭据、归一化后与导出的下载链接不同时返回。
    pub fn copyable_source_page_url(&self) -> Option<String> {
        let page = strip_url_userinfo(self.openable_source_page()?);
        if self.copyable_download_url().as_deref() == Some(page.as_str()) {
            return None;
        }
        Some(page)
    }

    /// 此任务是否是直播录制（不含点播；覆盖 HLS / DASH 直播与 HTTP-FLV 直播）。
    pub fn is_live(&self) -> bool {
        self.hls().is_some_and(|hls| hls.live) || self.flv_live().is_some()
    }
}

/// RFC 3986 非保留字符以外的全部字节均做百分号编码，用于磁力链接 `dn` 参数。
const MAGNET_DN_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// 按 `info_hash` 与可选标题构造标准磁力链接（供复制链接与本地 `.torrent` 缺失回退重下共享）。
pub(crate) fn magnet_fallback_url(info_hash: &str, title: &str) -> Option<String> {
    let info_hash = info_hash.trim();
    if info_hash.is_empty() {
        return None;
    }
    let title = title.trim();
    if title.is_empty() {
        return Some(format!("magnet:?xt=urn:btih:{info_hash}"));
    }
    let encoded = percent_encoding::utf8_percent_encode(title, MAGNET_DN_ENCODE_SET);
    Some(format!("magnet:?xt=urn:btih:{info_hash}&dn={encoded}"))
}

pub(crate) fn strip_url_userinfo(url: &Url) -> String {
    if url.username().is_empty() && url.password().is_none() {
        return url.as_str().to_owned();
    }
    let mut sanitized = url.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.into()
}

/// 输出：路径都是以文件名结尾的绝对路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputSpec {
    Mp4(PathBuf),
    Matroska(PathBuf),
    Hls(PathBuf),
    Both { mp4: PathBuf, hls: PathBuf },
}

impl OutputSpec {
    /// 核心的输出选项，任务目录取核心的默认位置（与输出同级的 `<主名>.hsdl`）。新建任务时由此定下任务目录，记在
    /// [`Task::work_dir`]，之后照它指定。
    pub fn options(&self) -> OutputOptions {
        let file = |path, container| MergedFile { path, container };
        OutputOptions::new(match self.clone() {
            OutputSpec::Mp4(path) => Target::File(file(path, Container::Mp4)),
            OutputSpec::Matroska(path) => Target::File(file(path, Container::Matroska)),
            OutputSpec::Hls(path) => Target::Hls(path),
            OutputSpec::Both { mp4, hls } => Target::Both {
                file: file(mp4, Container::Mp4),
                hls,
            },
        })
    }
}

/// 任务在存储里的状态。运行中的细节（进度、阶段、准备到哪一步）不存，见 [`crate::Event`]。
///
/// [`Status::Preparing`]、[`Status::Waiting`] 的任务一定还没定下（[`Kind::Pending`]），[`Status::Running`]、
/// [`Status::Done`] 的一定定下了，[`Status::Paused`]、[`Status::Failed`] 两种都有。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// 准备中：服务在认地址、解析、取种子信息，定下是哪种任务后接着下载
    Preparing,
    /// 准备到要用户决定的一步，停下等：在等什么。可选项只在内存里（[`crate::Handle::stage`]），重开应用后要
    /// [`crate::Handle::resume`] 重新准备才有
    Waiting(Ask),
    /// 在下载或录制
    Running,
    /// 排队中：已定下，等待同时下载名额
    Queued,
    /// 用户暂停；任务目录保留，继续时续传（还没定下的从头准备）。应用异常退出时还在运行、准备或排队中的，重开后也是这个状态
    Paused,
    /// 以错误结束；任务目录保留。还没定下的继续时从头准备
    Failed(Failure),
    /// 已写出输出
    Done,
    /// 放弃了而没做完（中途出错、超时或应用退出）：任务目录可能已删了一部分，不能继续，只能再放弃
    DiscardUnfinished,
}

/// 准备中的任务停下来等用户做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// 选画质：HLS 的变体与音轨，或网页视频的一档
    Quality,
    /// 选种子里要下的文件
    Files,
    /// 网页里找到几条流，选一条
    Stream,
    /// 没有要选的，开始前确认保存目录与输出（设置里开了「开始前先停下确认」）
    Confirm,
    /// 要用户在网页里动手
    Page(PageAsk),
    /// 认这个网址的插件没装或坏了，等用户同意安装（见 [`crate::PluginOffer`]）
    Components,
    /// 目标位置已有同名文件（设置「重名时 = 询问」），等用户选择另存为、覆盖或改名
    Duplicate,
    /// 插件返回 `account_required`，等待原生登录对应插件账号后核对恢复
    AccountRequired,
}

/// 要用户在网页里做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageAsk {
    /// 过人机验证
    Challenge,
    /// 登录这个网站
    Login,
    /// 点播放：网页打开后没找到流
    Play,
}

impl Ask {
    /// 在存储与控制协议里的写法（表上的 CHECK 列着全部写法）。
    pub fn code(self) -> &'static str {
        match self {
            Ask::Quality => "quality",
            Ask::Files => "files",
            Ask::Stream => "stream",
            Ask::Confirm => "confirm",
            Ask::Page(PageAsk::Challenge) => "page-challenge",
            Ask::Page(PageAsk::Login) => "page-login",
            Ask::Page(PageAsk::Play) => "page-play",
            Ask::Components => "components",
            Ask::Duplicate => "duplicate",
            Ask::AccountRequired => "account-required",
        }
    }

    /// [`Ask::code`] 的反过来；认不出时为 None。
    pub(crate) fn parse(code: &str) -> Option<Ask> {
        Some(match code {
            "quality" => Ask::Quality,
            "files" => Ask::Files,
            "stream" => Ask::Stream,
            "confirm" => Ask::Confirm,
            "page-challenge" => Ask::Page(PageAsk::Challenge),
            "page-login" => Ask::Page(PageAsk::Login),
            "page-play" => Ask::Page(PageAsk::Play),
            "components" => Ask::Components,
            "duplicate" => Ask::Duplicate,
            "account-required" => Ask::AccountRequired,
            _ => return None,
        })
    }

    /// 全部取值：存储的测试逐个写入读回。
    #[cfg(test)]
    pub(crate) const EVERY: [Ask; 10] = [
        Ask::Quality,
        Ask::Files,
        Ask::Stream,
        Ask::Confirm,
        Ask::Page(PageAsk::Challenge),
        Ask::Page(PageAsk::Login),
        Ask::Page(PageAsk::Play),
        Ask::Components,
        Ask::Duplicate,
        Ask::AccountRequired,
    ];
}

/// 因 `account_required` 暂停的任务等待哪种插件账号授权。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum AccountWaitTarget {
    /// 尚未登录任何账号，任意新登录的有效账号均可尝试恢复。
    AnyAccount,
    /// 已绑定特定账号（会话过期或已退出登录），仅当重新登录同一 `account_id` 时恢复。
    Specific(String),
    /// 列表中的账号均无目标资源访问权限（`forbidden`），需登录不在列表中的其他账号。
    OtherAccount(Vec<String>),
}

impl AccountWaitTarget {
    /// 判断新登录的 `account_id` 是否满足该等待目标。
    pub fn matches(&self, account_id: &str) -> bool {
        match self {
            AccountWaitTarget::AnyAccount => true,
            AccountWaitTarget::Specific(expected) => expected == account_id,
            AccountWaitTarget::OtherAccount(rejected) => {
                !rejected.iter().any(|item| item == account_id)
            }
        }
    }
}

/// 宿主侧合成的账号等待兜底提示种类（按生效语言渲染简/繁/英文案，避免硬编码单语种穿透）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AccountWaitPrompt {
    /// 匿名访问需要登录任意插件账号。
    SignInRequired,
    /// 当前已登录账号均无权访问（`Forbidden`），需要登录其他有权账号。
    OtherAuthorizedAccountRequired,
    /// 任务绑定的原账号已退出登录，需要重新登录该原账号。
    BoundAccountLoggedOut,
}

impl AccountWaitPrompt {
    pub const fn text(self, lang: crate::Language) -> &'static str {
        match (self, lang) {
            (Self::SignInRequired, crate::Language::Hans) => "此内容需要登录插件账号后才能访问",
            (Self::SignInRequired, crate::Language::Hant) => "此內容需要登入外掛帳號後才能存取",
            (Self::SignInRequired, crate::Language::English) => {
                "Sign in to a plugin account to access this content."
            }
            (Self::OtherAuthorizedAccountRequired, crate::Language::Hans) => {
                "当前已登录账号无权访问此内容，请登录其他有权访问的账号"
            }
            (Self::OtherAuthorizedAccountRequired, crate::Language::Hant) => {
                "目前已登入帳號無權存取此內容，請登入其他有權存取的帳號"
            }
            (Self::OtherAuthorizedAccountRequired, crate::Language::English) => {
                "Signed-in accounts cannot access this content. Sign in with another authorized account."
            }
            (Self::BoundAccountLoggedOut, crate::Language::Hans) => {
                "原绑定账号已退出登录，请重新登录该账号后继续"
            }
            (Self::BoundAccountLoggedOut, crate::Language::Hant) => {
                "原綁定帳號已登出，請重新登入該帳號後繼續"
            }
            (Self::BoundAccountLoggedOut, crate::Language::English) => {
                "The bound account was signed out. Sign in to that account again to continue."
            }
        }
    }
}

/// 因 `account_required` 暂停任务的跨重启持久化等待上下文。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccountWait {
    pub plugin: String,
    pub reason: solen_plugin::AccountReason,
    pub target: AccountWaitTarget,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<AccountWaitPrompt>,
}

/// None 表示跟随应用设置。代理地址可能带有密码，不参与调试输出。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TaskProxy(pub Option<Proxy>);

impl std::fmt::Debug for TaskProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            None => "Inherit",
            Some(Proxy::Direct) => "Direct",
            Some(Proxy::System) => "System",
            Some(Proxy::Url(_)) => "Custom",
        })
    }
}

impl TaskProxy {
    pub fn effective(&self, global: Proxy) -> Proxy {
        self.0.clone().unwrap_or(global)
    }
}

impl Task {
    /// 只有共用一组 HTTP 请求头的任务可直接编辑。分轨各自的凭据不能跨来源复用。
    pub fn can_edit_headers(&self) -> bool {
        self.spec.torrent().is_none()
            && self.spec.cloud().is_none()
            && !self.spec.web().is_some_and(crate::WebSpec::page_tracks)
            && !crate::intake::torrent_source(&self.spec.url)
    }

    /// 连接方式在下一次准备或传输开始时生效。BT 使用独立会话。
    pub fn can_set_proxy(&self) -> bool {
        matches!(
            self.status,
            Status::Paused
                | Status::Failed(_)
                | Status::Queued
                | Status::Waiting(Ask::Stream | Ask::Quality | Ask::Confirm)
        ) && matches!(self.spec.url.scheme(), "http" | "https")
            && self
                .spec
                .pending()
                .is_none_or(|p| p.torrent_info_hash.is_none())
            && !matches!(self.spec.kind, Kind::Torrent(_) | Kind::Cloud(_))
            && (self.spec.pending().is_some() || self.work_dir.is_some())
    }

    /// 返回主输出路径、HTTP-FLV 已固化分段路径与已完成结果中登记的全部外挂字幕路径（用于文件存在性核验与统一管理）。
    pub fn managed_output_paths(&self) -> Vec<&std::path::Path> {
        let mut paths = if self.spec.flv_live().is_some() {
            // HTTP-FLV 的受管文件始终仅来自实际产出的分段路径（单段归并后该路径即为主路径），绝不触碰未写入的 spec.path
            self.flv_segments
                .iter()
                .map(|seg| seg.path.as_path())
                .collect()
        } else {
            self.spec.outputs()
        };
        if let Some(media) = self.result.as_ref().and_then(|r| r.media.as_deref()) {
            for seg in &media.live_segments {
                let p = seg.path.as_path();
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
            paths.extend(media.sidecar_files.iter().map(PathBuf::as_path));
        }
        paths
    }

    /// 已定稿的已完成、失败或已暂停任务支持「重新下载」；待准备与活跃任务不可直接重下。
    pub fn can_redownload(&self) -> bool {
        matches!(
            self.status,
            Status::Done | Status::Failed(_) | Status::Paused
        ) && !matches!(self.spec.kind, Kind::Pending(_))
    }
}

/// 存储里的一个任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: TaskId,
    pub spec: TaskSpec,
    pub status: Status,
    /// 任务目录（绝对路径），定下后不变。还没定下的任务没有。HLS 与文件任务定下时一起定下，为 None 时没有自己的任务目录：旧版本存储里已完成
    /// 的，或与别的任务共用任务目录、迁移时让给了那个任务的（状态为失败），这样的任务不能继续，只能从列表移除。BT 任务
    /// 没有任务目录（内容直接下到保存目录，续传数据存在存储里），总是 None。云离线任务与内容的根
    /// （[`CloudSpec::root`]）一起定下，之前为 None；里面每个文件一个核心的任务目录
    pub work_dir: Option<PathBuf>,
    /// 新建时间，Unix 秒
    pub created_at: i64,
    /// HLS 点播的总片数（各轨合计），第一次运行拿到播放列表后记下，用于任务没在运行时显示进度；直播、文件任务与还没
    /// 拿到时为 None
    pub total: Option<usize>,
    /// 完成时写出的结果；没完成时为 None
    pub result: Option<Finished>,
    /// 最近一次运行是只写出已录的（[`crate::Handle::write_recorded`] 置上，[`crate::Handle::resume`] 清掉）：用户选了
    /// 不再续录；文件任务总是 false
    pub write_only: bool,
    /// BT 任务在做种，或下次打开应用要接着做（只在已完成时）；别的任务总是 false
    pub seeding: bool,
    /// 完成的时刻，Unix 秒；没完成时、与第 13 版之前完成的任务为 None
    pub finished_at: Option<i64>,
    /// 处于 [`Status::Running`] 的累计时长，每次停下时累加（准备中的不算）；第 13 版之前的各次运行不在内
    pub active: std::time::Duration,
    /// 队列顺序键（越小越先开始）；暂停后保留，继续时恢复到原位置
    pub queue_pos: i64,
    pub proxy: TaskProxy,
    /// 单任务下载限速，字节每秒；None 为不限（直播录制不适用）
    pub speed_limit: Option<NonZeroU64>,
    /// 重名询问中用户明确选择了覆盖已有输出
    pub overwrite: bool,
    /// 自动编号避开重名时的原始名称；用于完成页提示「已有同名文件，保存为 …」
    pub renamed_from: Option<String>,
    /// 完成后算出的单文件哈希值
    pub checksums: Checksums,
    /// 来源或元数据给出的期望哈希值（如有，完成页自动比对）
    pub expected_checksum: Option<String>,
    /// 所属的批次编号；单独新建的任务为 None
    pub batch_id: Option<crate::BatchId>,
    /// 固化绑定的插件账号 ID（退登删除账号记录后仍保留原值供 `Specific` 核对）
    pub plugin_account: Option<String>,
    /// 当且仅当状态为 `Status::Waiting(Ask::AccountRequired)` 时持有的等待授权上下文
    pub account_wait: Option<AccountWait>,
    /// 网页视频任务低频持久化的已下载字节数（暂停、失败、`account_required` 或关闭落盘时写入，退登时归零）
    pub web_saved_bytes: u64,
    /// 直播在暂停、失败或完成时保存的录制记录。
    pub recording: crate::RecordingLog,
    /// HTTP-FLV 直播已安全封尾落盘的分段文件清单（跨暂停与重启持久化，续录递增编号绝不覆盖旧段）。
    pub flv_segments: Vec<FlvLiveSegment>,
    /// 定时开始的预约时刻（Unix 秒）；仅暂停或排队任务可设，到点启动或手动开始/放弃后自动清空。
    pub scheduled_at: Option<i64>,
}

/// 单路音视频轨道的实际产出状态（类型化存储，各语言端按生效语言渲染）。
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TrackOutcome {
    /// 未经解复用核实或元数据不可读（如单轨原格式直存、纯本地 HLS）
    #[default]
    Unknown,
    /// 明确不含该类轨道（如仅音频任务无画面，或纯画面流无音轨）
    Absent,
    /// 已由封装报告核实的实际输出轨道参数
    Present {
        codec: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sample_rate: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
}

/// 字幕的实际产出状态。
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SubtitleOutcome {
    #[default]
    None,
    Unknown,
    Produced {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        embedded_codec: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sidecar_format: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cues: Option<usize>,
    },
}

/// 未进入最终成品的轨道或元数据项。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnpreservedItem {
    /// 输入中未合入成品的额外音视频流（来自 `MediaReport::unused`）
    UnusedStream {
        stream_kind: String,
        codec: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// 探测或选择时因格式不支持跳过的字幕轨
    SkippedSubtitle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        reason: String,
    },
    /// 字幕对齐或转封装时因时间损坏/无正文被丢弃的 cue 数
    DiscardedCues { count: u64 },
    /// 直播缺片或字幕轨尾部未录到
    LiveGap {
        missing_segments: usize,
        unrecorded_subtitle_tails: usize,
    },
    /// 点播跳过的异构不可合并片段（如贴片广告）或来源声明的空白缺口
    SkippedSegments { count: usize, unmergeable: bool },
}

/// 裁切输出的实际起止时间（毫秒，源自 `MediaReport::clip`：起点对齐至不晚于目标的最近关键帧）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClipSummary {
    pub start_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
}

/// 完成任务实际产出的媒体轨道明细、未保留项、裁切偏移及关联外挂字幕路径。
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct MediaSummary {
    /// 实际产出的封装格式（如 `MP4`、`MKV`、`M4A`、`MKA`、`HLS` 或原格式扩展名）；无法核实时为 `None`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default)]
    pub video: TrackOutcome,
    #[serde(default)]
    pub audio: TrackOutcome,
    /// 全部实际产出的音频轨道明细（多音轨时列出全部，兼容旧字段 `audio` 保留首轨）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_tracks: Vec<TrackOutcome>,
    #[serde(default)]
    pub subtitle: SubtitleOutcome,
    /// 全部实际产出的字幕轨道明细（多字幕时列出全部，兼容旧字段 `subtitle` 保留首轨）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitle_tracks: Vec<SubtitleOutcome>,
    /// 点播时间段裁切的实际起止（毫秒，源自 `MediaReport::clip`）；未裁切时为 `None`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<ClipSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpreserved: Vec<UnpreservedItem>,
    /// 直播分轨尾部未录到明细（源自 `LiveReport::unrecorded_tails`，含会话、轨号、大致中断时刻与原因）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_tails: Vec<LiveTailGap>,
    /// 直播多段录制产出的分段文件清单（HTTP-FLV 断流重连或编码参数切换切段时填充）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_segments: Vec<FlvLiveSegment>,
    /// 实际写出的关联外挂字幕文件绝对路径（供完成页展示及「连同文件一起删除」精确清理）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidecar_files: Vec<PathBuf>,
}

/// 完成时写出的结果，供之后显示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    /// MP4 / MKV 里视频流的时长，没有合并文件或没有视频流时为第 0 条轨分片的声明时长之和；都没有时与文件任务为 None
    pub duration: Option<std::time::Duration>,
    /// 主输出文件的字节数，BT 和云离线为所下载文件的总量。分片总量见 [`Self::segment_bytes`]。
    pub bytes: u64,
    /// 为真时 [`Self::bytes`] 统计解密后的分片与 init 段，不能用于核对合并文件的大小。
    pub segment_bytes: bool,
    /// 合并文件里视频流的宽与高；没有时与文件任务为 None
    pub resolution: Option<(u32, u32)>,
    /// 实际产出的画质、音轨、字幕、封装格式及未保留项明细（第 29 版之前完成的任务为 None）
    pub media: Option<Box<MediaSummary>>,
}

impl Finished {
    /// 只记录输出文件的总字节数。
    pub(crate) fn files(bytes: u64) -> Self {
        Self {
            duration: None,
            bytes,
            segment_bytes: false,
            resolution: None,
            media: None,
        }
    }
}

impl From<&hs_m3u8_core::FileInfo> for Expected {
    fn from(info: &hs_m3u8_core::FileInfo) -> Self {
        Expected {
            length: info.length,
            accepts_ranges: info.accepts_ranges,
            etag: info.etag.clone(),
            etag_origin: crate::batch::http_origin_key(&info.url),
            last_modified: info.last_modified.clone(),
            content_type: info.content_type.clone(),
        }
    }
}

impl From<&Expected> for hs_m3u8_core::Expected {
    fn from(expected: &Expected) -> Self {
        hs_m3u8_core::Expected {
            length: expected.length,
            accepts_ranges: expected.accepts_ranges,
            etag: expected.etag.clone(),
            last_modified: expected.last_modified.clone(),
            content_type: expected.content_type.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(url: &str, title: &str, kind: Kind) -> TaskSpec {
        TaskSpec {
            title: title.to_owned(),
            url: Url::parse(url).unwrap(),
            headers: Vec::new(),
            source_page: None,
            source_browser: None,
            kind,
        }
    }

    fn pending(info_hash: Option<&str>) -> Kind {
        Kind::Pending(PendingSpec {
            folder: PathBuf::from("/tmp"),
            auto_categorize: false,
            torrent_info_hash: info_hash.map(str::to_owned),
        })
    }

    #[test]
    fn copyable_download_url_strips_userinfo_and_preserves_clean_urls() {
        let with_creds = spec(
            "https://alice:s3cr%40t@cdn.example.com:8443/path/archive.zip?sig=1#frag",
            "archive.zip",
            pending(None),
        );
        assert_eq!(
            with_creds.copyable_download_url().as_deref(),
            Some("https://cdn.example.com:8443/path/archive.zip?sig=1#frag")
        );

        let user_only = spec(
            "http://token@files.example.com/a.bin",
            "a.bin",
            pending(None),
        );
        assert_eq!(
            user_only.copyable_download_url().as_deref(),
            Some("http://files.example.com/a.bin")
        );

        let magnet = spec(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu",
            "Ubuntu",
            pending(Some("0123456789abcdef0123456789abcdef01234567")),
        );
        assert_eq!(
            magnet.copyable_download_url().as_deref(),
            Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu")
        );
    }

    #[test]
    fn copyable_download_url_converts_local_torrent_to_magnet_or_omits_without_hash() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let finalized = spec(
            "file:///tmp/local.torrent",
            "Ubuntu 24.04 & 中文.iso",
            Kind::Torrent(TorrentSpec {
                info_hash: hash.to_owned(),
                root: PathBuf::from("/tmp/Ubuntu 24.04 & 中文.iso"),
                sequential: false,
                prioritize_first_last: false,
            }),
        );
        assert_eq!(
            finalized.copyable_download_url().as_deref(),
            Some(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu%2024.04%20%26%20%E4%B8%AD%E6%96%87.iso"
            )
        );

        let pending_with_hash = spec("file:///tmp/local.torrent", "   ", pending(Some(hash)));
        assert_eq!(
            pending_with_hash.copyable_download_url().as_deref(),
            Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
        );

        let pending_without_hash = spec("file:///tmp/unknown.torrent", "unknown", pending(None));
        assert_eq!(pending_without_hash.copyable_download_url(), None);
    }

    #[test]
    fn copyable_source_page_url_deduplicates_normalized_urls_and_strips_userinfo() {
        let mut hls = spec(
            "https://cdn.example.com/live/index.m3u8",
            "demo",
            pending(None),
        );
        assert_eq!(hls.copyable_source_page_url(), None);

        hls.source_page = Some(Url::parse("https://user:pw@video.example.com/watch?v=1").unwrap());
        assert_eq!(
            hls.copyable_source_page_url().as_deref(),
            Some("https://video.example.com/watch?v=1")
        );

        // 归一化后与下载链接相同时不重复提供来源页链接
        let mut same = spec(
            "https://user:pw@video.example.com:443/watch?v=1",
            "demo",
            pending(None),
        );
        same.source_page = Some(Url::parse("https://VIDEO.EXAMPLE.COM/watch?v=1").unwrap());
        assert_eq!(same.copyable_source_page_url(), None);

        // 网页视频任务未单设 source_page 时 openable_source_page() 即 self.url，因此不重复返回
        let web = spec(
            "https://video.example.com/watch?v=42",
            "demo",
            Kind::Web(WebSpec {
                extractor: "Example".to_owned(),
                video_id: "42".to_owned(),
                video: None,
                audio: None,
                container: crate::web::Container::Mp4,
                path: PathBuf::from("/tmp/demo.mp4"),
                plugin: "demo-plugin".to_owned(),
                subtitles: Vec::new(),
                subtitle_delivery: SubtitleDelivery::Embed,
            }),
        );
        assert_eq!(web.copyable_source_page_url(), None);
    }
}
