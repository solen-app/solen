//! 批量下载的领域模型、三层去重身份（稳定内容标识、请求身份、所选轨道）、疑似重复核对与命名模板。

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use hs_m3u8_core::Url;
use serde::{Deserialize, Serialize};

use crate::naming::clean_title;
use crate::web::Preference as WebPreference;
use crate::{Kind, Status, Task, TaskId};

/// 存储里的批次编号，新建时由 SQLite 分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatchId(pub i64);

impl std::fmt::Display for BatchId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "批次 {}", self.0)
    }
}

/// 批次内的条目编号，由 SQLite 分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatchItemId(pub i64);

/// 批次所处的生命周期阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchPhase {
    /// 批量预览阶段：尚未生成下载任务，后台限并发探测并允许用户筛选、改偏好与单条覆盖
    Previewing,
    /// 已开始阶段：已勾选条目已按预览顺序转成下载任务，按整批状态归组管理
    Active,
}

/// 批次的来源及展示所需的元信息（预留插件 `browse` 与浏览器扩展批量提交扩展）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchSource {
    /// 来自剪贴板或粘贴栏多行输入
    Paste,
    /// 来自导入的文本文件（如 `links.txt`）
    TextFile { name: String },
    /// 来自选择或拖入的多个种子文件
    Torrents,
    /// 来自插件浏览列表或单链接解析返回的合集条目
    Plugin {
        plugin_id: String,
        source_name: String,
        account_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_browser: Option<crate::BrowserKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_page: Option<String>,
    },
    /// 来自浏览器扩展本页媒体或选区批量提交
    Extension {
        #[serde(default)]
        browser: Option<crate::BrowserKind>,
        page_title: Option<String>,
        page_url: Option<String>,
    },
}

/// 批次级统一下载偏好。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPreferences {
    /// 视频画质短边上限（像素，如 2160、1080、720、480）；None 为不限（批次定稿时自动取最高可用档）
    pub max_height: Option<NonZeroU32>,
    /// 视频与音频取向（画质优先 / 兼容优先）
    pub web_preference: WebPreference,
    /// 只要音频（原音轨无损提取或纯音频流）
    pub audio_only: bool,
    /// 保存根目录（须为绝对路径）
    pub folder: PathBuf,
    /// 是否按设置中的类型规则自动归入分类子目录
    pub auto_categorize: bool,
    /// 批量命名模板（如 `{序号} {标题}`；空串表示沿用各条目自身的标题）
    pub naming_template: String,
}

/// 预览条目的单条覆盖设置；全部为 None 时跟随批次偏好。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchItemOverride {
    /// `None` 跟随批次；`Some(None)` 单独设为不限；`Some(Some(h))` 单独设为指定短边上限
    // 存储中 null 表示继承，正整数表示上限。省略字段表示显式不限，两种空值均可由旧版读取。
    #[serde(
        default = "unlimited_height",
        skip_serializing_if = "is_unlimited_height"
    )]
    pub max_height: Option<Option<NonZeroU32>>,
    /// `None` 跟随批次；`Some(true/false)` 单独开关只要音频
    pub audio_only: Option<bool>,
    /// `None` 跟随批次命名模板；`Some(name)` 单独指定输出文件主名（不含目录）
    pub custom_name: Option<String>,
    /// `None` 跟随批次或已保存规则；`Some(sub)` 单独指定位于批次保存目录下的相对子目录
    #[serde(default)]
    pub subfolder: Option<String>,
}

fn unlimited_height() -> Option<Option<NonZeroU32>> {
    Some(None)
}

fn is_unlimited_height(height: &Option<Option<NonZeroU32>>) -> bool {
    *height == unlimited_height()
}

impl BatchItemOverride {
    /// 没有任何单条覆盖项。
    pub fn is_empty(&self) -> bool {
        self.max_height.is_none()
            && self.audio_only.is_none()
            && self
                .custom_name
                .as_deref()
                .is_none_or(|name| name.trim().is_empty())
            && self
                .subfolder
                .as_deref()
                .is_none_or(|sub| sub.trim().is_empty())
    }

    /// 结合批次偏好计算该条目生效的画质短边上限。
    pub fn effective_max_height(&self, batch: &BatchPreferences) -> Option<NonZeroU32> {
        match self.max_height {
            Some(override_cap) => override_cap,
            None => batch.max_height,
        }
    }

    /// 结合批次偏好计算该条目生效的「只要音频」开关。
    pub fn effective_audio_only(&self, batch: &BatchPreferences) -> bool {
        self.audio_only.unwrap_or(batch.audio_only)
    }
}

/// 预览探测识别出的条目媒体/资源种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchMediaKind {
    /// 尚未完成探测或输入无效
    Unknown,
    /// 直链普通文件
    File,
    /// HLS 播放列表
    Hls,
    /// DASH 播放列表
    Dash,
    /// 插件认领解析的网页视频或插件媒体
    WebVideo,
    /// 需经内置网页检出流的普通网页
    WebPage,
    /// BT 磁力链接或种子文件
    Torrent,
    /// 网盘云离线
    Cloud,
}

impl BatchMediaKind {
    /// 该条目是否受视频画质上限、取向与只要音频偏好影响。
    pub fn uses_video_preferences(self) -> bool {
        matches!(
            self,
            Self::Hls | Self::Dash | Self::WebVideo | Self::WebPage
        )
    }
}

/// 需要用户介入处理的探测分类原因（结构化保留参数供各端三语显示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchAttention {
    /// 网站或插件要求先登录
    LoginRequired {
        plugin_id: Option<String>,
        plugin_name: Option<String>,
    },
    /// 需要安装或修复对应解析插件
    PluginMissing {
        plugin_id: String,
        plugin_name: String,
    },
    /// 直接请求被拒（如 HTTP 401/403），开始后可能需补充请求头或过网页验证
    AuthOrChallenge { status: Option<u16>, detail: String },
    /// 探测时网络超时或暂时故障，仍可勾选放入队列尝试准备
    Transient { detail: String },
}

/// 无法下载的不可恢复原因（默认不勾选且不可勾选）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchUnusable {
    /// 受 DRM 保护
    Drm,
    /// 链接格式不受支持或专用链接损坏
    InvalidLink { detail: String },
    /// 服务器明确返回资源不存在（HTTP 404 / 410）或媒体已下架
    DeadLink { status: Option<u16>, detail: String },
    /// 协议或流特性不受支持
    Unsupported { detail: String },
}

/// 预览条目的探测进展与可用状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BatchProbeState {
    /// 等待探测或正在后台探测
    Probing,
    /// 可直接下载
    Ready,
    /// 需要用户处理（默认勾选，开始下载后进入「等你处理」）
    NeedsAttention { attention: BatchAttention },
    /// 无法下载（默认不勾选且不可勾选）
    Unusable { reason: BatchUnusable },
}

impl BatchProbeState {
    /// 用户是否可以勾选此条目参与下载。
    pub fn checkable(&self) -> bool {
        !matches!(self, Self::Unusable { .. })
    }
}

/// 批内重复合并的依据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergedBasis {
    /// 同一 BT 信息哈希（`info_hash`）
    InfoHash,
    /// 同一插件媒体内容标识 `(extractor, video_id)` 与所选轨道
    MediaId,
    /// 按同源强 `ETag` 合并的历史记录，仅供识别已合并的行
    StrongEtag,
    /// 同一规范化请求（地址、请求头）与所选轨道
    Request,
}

/// 疑似重复的对比依据（默认保留勾选，标明依据供用户核对，不静默合并）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SuspectedBasis {
    /// 与本批前序第 `ordinal` 条（从 1 起）不同源但文件名与精确字节大小完全相同
    SameNameAndSizeInBatch { ordinal: usize },
    /// 与列表中已有任务不同源但文件名与精确字节大小完全相同
    SameNameAndSizeInList { task_id: TaskId },
}

/// 条目相对列表已有任务或同批其他条目的重复归类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchDuplicate {
    /// 无重复
    None,
    /// 列表里已有同一内容/请求与轨道的任务（默认不勾选；`torrent_locked` 为真时底层 BT 会话禁止重复建同哈希任务）
    ExistingTask {
        task_id: TaskId,
        torrent_locked: bool,
    },
    /// 疑似重复（默认勾选，显示对比依据）
    Suspected { basis: SuspectedBasis },
}

/// 参与去重判定的有效轨道范围：同一来源在「下载视频」与「只要音频」（或不同画质上限选出的具体轨道）下具有不同轨道身份。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EffectiveTrack {
    /// 非流媒体/视频（普通直链文件、BT 种子与磁力、云离线）：整份资源
    Whole,
    /// 只要音频
    AudioOnly,
    /// 视频轨道：若已探测出选定格式/变体的稳定键则按 `selected_key` 区分，未探测完时按生效画质上限区分
    Video {
        selected_key: Option<String>,
        max_height: Option<u32>,
    },
}

/// 探测所得的原始稳定内容标识（不含轨道，重算去重时再与当前生效的 [`EffectiveTrack`] 组合）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RawContentId {
    /// BT 40 位小写十六进制 `info_hash`
    Torrent { info_hash: String },
    /// 插件解析出的稳定站点与媒体编号
    Media { extractor: String, video_id: String },
    /// 历史探测记录中的同源强 `ETag`，只在该资源内有效，不能用于跨地址去重
    StrongEtag { origin: String, etag: String },
}

/// 探测产出的元数据快照（持久化在 `batch_item` 中，偏好变化与重启恢复时直接复用）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchProbeMeta {
    /// 探测出的标题或文件名；为 None 时回退用地址推导名
    pub title: Option<String>,
    /// 建议扩展名（不含前导点，如 `mp4`、`m4a`、`iso`）
    pub extension: Option<String>,
    /// 预估或精确字节大小
    pub size: Option<u64>,
    /// `size` 是否为服务器/种子给出的精确字节数（用于「同名同大小」疑似重复判断）
    pub exact_size: bool,
    /// 点播媒体时长（秒）
    pub duration_secs: Option<u64>,
    /// 选定或最高视频档位的分辨率 `(宽, 高)`
    pub resolution: Option<(u32, u32)>,
    /// 是否为直播流
    pub live: bool,
    /// 原始稳定内容标识
    pub content_id: Option<RawContentId>,
    /// 探测出选定视频格式的稳定键（供同媒体不同画质档位区分）
    pub selected_video_key: Option<String>,
    /// 媒体是否提供视频轨（用于批次是否显示视频/音频偏好组）
    pub has_video: bool,
    /// 插件或上游附带的期望文件校验值（`sha256:<hex>` 或 `md5:<hex>`）
    #[serde(default)]
    pub expected_checksum: Option<String>,
}

/// 批次内的一条项目（批内确定重复已在导入或探测发现时合并进代表项的 `merged_lines`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchItem {
    pub id: BatchItemId,
    pub batch_id: BatchId,
    /// 批内从 0 起的稳定顺序（开始下载时按此顺序分配连续 `queue_pos` 与 `{序号}`）
    pub ordinal: usize,
    /// 代表项的输入。粘贴或导入时解析失败的行仅保留位置。
    pub raw_text: String,
    /// 被合并进本行的全部原始输入行（含首项自身；长度 >= 2 表示发生过批内合并，显示 `×N 已合并`）
    pub merged_lines: Vec<String>,
    /// 发生批内合并时的合并依据
    pub merged_basis: Option<MergedBasis>,
    /// 解析出的请求地址；语法无效的无法下载项为 None
    pub url: Option<Url>,
    /// 解析出的附加请求头（如单行 cURL 带来的请求头）
    pub headers: Vec<(String, String)>,
    /// 用户当前的勾选状态
    pub checked: bool,
    /// 用户是否手动改过该行的勾选状态（手动改过后，后续探测变更为「列表已有」时不强行覆盖用户的显式决定；变为无法下载除外）
    pub user_toggled: bool,
    pub media_kind: BatchMediaKind,
    pub probe_state: BatchProbeState,
    pub meta: BatchProbeMeta,
    pub duplicate: BatchDuplicate,
    pub overrides: BatchItemOverride,
    /// 点击「开始下载」后为该条目创建的下载任务编号；未勾选或尚未开始时为 None
    pub task_id: Option<TaskId>,
}

impl BatchItem {
    /// 展示用的主名称：优先取单条自定义名，其次探测标题，再次 URL 推导标题，最后取原始输入文本。
    pub fn display_title(&self) -> String {
        if let Some(custom) = self
            .overrides
            .custom_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(clean_title)
            .filter(|s| !s.is_empty())
        {
            return custom;
        }
        if let Some(title) = self
            .meta
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return title.to_owned();
        }
        if let Some(url) = &self.url {
            return fallback_url_title(url);
        }
        let trimmed = self.raw_text.trim();
        if trimmed.chars().count() > 64 {
            let head: String = trimmed.chars().take(64).collect();
            format!("{head}…")
        } else {
            trimmed.to_owned()
        }
    }

    /// 仅允许补填用户粘贴或从文件导入时无法解析的行，不能替换插件和浏览器提供的地址。
    pub fn can_correct_link(&self, source: &BatchSource) -> bool {
        matches!(
            source,
            BatchSource::Paste | BatchSource::TextFile { .. } | BatchSource::Torrents
        ) && self.url.is_none()
            && matches!(
                self.probe_state,
                BatchProbeState::Unusable {
                    reason: BatchUnusable::InvalidLink { .. }
                }
            )
    }

    /// 该行此刻是否允许勾选（无法下载项及底层锁定的已存在 BT 种子不可勾选）。
    pub fn can_check(&self) -> bool {
        if !self.probe_state.checkable() {
            return false;
        }
        !matches!(
            self.duplicate,
            BatchDuplicate::ExistingTask {
                torrent_locked: true,
                ..
            }
        )
    }

    /// 被合并进本行的额外重复条数（`merged_lines.len() - 1`）。
    pub fn merged_duplicates(&self) -> usize {
        self.merged_lines.len().saturating_sub(1)
    }

    /// 计算该条目在给定批次偏好下生效的轨道身份。
    pub fn effective_track(&self, prefs: &BatchPreferences) -> EffectiveTrack {
        let uses_video = self.media_kind.uses_video_preferences()
            || (self.media_kind == BatchMediaKind::Unknown
                && self
                    .url
                    .as_ref()
                    .is_some_and(|u| matches!(u.scheme(), "http" | "https")));
        if !uses_video {
            return EffectiveTrack::Whole;
        }
        if self.overrides.effective_audio_only(prefs) {
            EffectiveTrack::AudioOnly
        } else if let Some(key) = &self.meta.selected_video_key {
            // 已探测出具体选轨标识时，仅按具体轨道键精确比较，避免因来源上限配置写法不同导致误判或漏判
            EffectiveTrack::Video {
                selected_key: Some(key.clone()),
                max_height: None,
            }
        } else {
            let cap = self
                .overrides
                .effective_max_height(prefs)
                .map(NonZeroU32::get);
            EffectiveTrack::Video {
                selected_key: None,
                max_height: cap,
            }
        }
    }
}

/// 一个完整的批次快照（含头部信息、偏好与按 `ordinal` 排列的条目）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub id: BatchId,
    pub title: String,
    pub source: BatchSource,
    pub phase: BatchPhase,
    pub preferences: BatchPreferences,
    /// 记录当前批次在预览期被用户显式修改过的偏好字段（用于「本批次选择 > 已保存规则」优先级判定）
    pub explicit_prefs: crate::BatchPreferenceMask,
    /// 批次级连接方式（从单任务转入批量预览时继承单任务 `proxy`，空则跟随应用全局代理）
    pub proxy: crate::TaskProxy,
    /// 导入时的原始总条数（含已被合并进 `merged_lines` 的批内重复行）
    pub original_count: usize,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub items: Vec<BatchItem>,
}

impl Batch {
    /// 批次是否应当在预览界面展示视频与音频相关的偏好组（画质上限、取向、只要音频）：
    /// 只要存在已知的视频/网页流条目，或仍有尚未确定类型的 HTTP(S) 探测中条目即显示；全部确定为纯文件/BT 时隐藏。
    pub fn shows_video_preferences(&self) -> bool {
        self.items.iter().any(|item| {
            item.meta.has_video
                || item.media_kind.uses_video_preferences()
                || (item.media_kind == BatchMediaKind::Unknown
                    && matches!(item.probe_state, BatchProbeState::Probing)
                    && item
                        .url
                        .as_ref()
                        .is_some_and(|u| matches!(u.scheme(), "http" | "https")))
        })
    }

    /// 已被合并的批内重复总条数。
    pub fn merged_duplicate_count(&self) -> usize {
        self.items.iter().map(BatchItem::merged_duplicates).sum()
    }
}

/// 创建预览批次时的服务层通用入参（同时支撑粘贴、导入文本/种子，以及后续 9b 扩展与 10b 插件浏览列表）。
#[derive(Debug, Clone)]
pub struct BatchDraft {
    /// 自定义批次标题；为 None 时按来源与 `created_at` 自动生成
    pub title: Option<String>,
    pub source: BatchSource,
    pub entries: Vec<BatchEntryInput>,
    pub folder: PathBuf,
    pub auto_categorize: bool,
    /// 是否来自私密/无痕窗口：为真时敏感请求头（Cookie / Authorization 等）仅驻留内存，严禁写入 SQLite、事件或日志
    pub incognito: bool,
    /// 批次级连接方式（默认为跟随全局设置；单任务转入批量预览时继承原单任务代理）
    pub proxy: crate::TaskProxy,
    pub created_at: i64,
}

/// 创建批次时的单条输入。
#[derive(Debug, Clone)]
pub struct BatchEntryInput {
    pub raw_text: String,
    pub parsed: Result<BatchParsedInput, BatchUnusable>,
}

/// 已通过语法校验的单条输入及其可选预填元数据。
#[derive(Debug, Clone)]
pub struct BatchParsedInput {
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub prefilled_title: Option<String>,
    pub prefilled_size: Option<u64>,
    pub prefilled_exact_size: bool,
    pub prefilled_duration: Option<Duration>,
    /// 预填的视频分辨率 `(宽, 高)`
    pub prefilled_resolution: Option<(u32, u32)>,
    /// 预填的稳定媒体标识 `(extractor, video_id)`
    pub prefilled_media: Option<(String, String)>,
    pub prefilled_kind: Option<BatchMediaKind>,
    /// 预填的期望文件校验值（规范化为 `sha256:<hex>` 或 `md5:<hex>`）
    pub prefilled_expected_checksum: Option<String>,
}

impl BatchParsedInput {
    /// 由仅含 URL 与请求头的常规粘贴/导入项构造。
    pub fn plain(url: Url, headers: Vec<(String, String)>) -> Self {
        let prefilled_kind = match url.scheme() {
            "magnet" | "file" => Some(BatchMediaKind::Torrent),
            _ => None,
        };
        Self {
            url,
            headers,
            prefilled_title: None,
            prefilled_size: None,
            prefilled_exact_size: false,
            prefilled_duration: None,
            prefilled_resolution: None,
            prefilled_media: None,
            prefilled_kind,
            prefilled_expected_checksum: None,
        }
    }
}

/// 已开始批次的子任务在 `prepare` 定稿时读取的生效规则（由 `batch` 偏好叠加 `batch_item` 单条覆盖与批内序号得出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTaskRule {
    pub batch_id: BatchId,
    /// 在本次开始下载的已勾选序列中的 1-based 序号与总勾选数（供 `{序号}` 零填充计算）
    pub sequence_index: usize,
    pub sequence_total: usize,
    pub max_height: Option<NonZeroU32>,
    pub web_preference: WebPreference,
    pub audio_only: bool,
    pub folder: PathBuf,
    pub auto_categorize: bool,
    pub naming_template: String,
    pub custom_name: Option<String>,
}

impl BatchTaskRule {
    /// 对定稿基础标题 `base_title`（不含扩展名）应用单条自定义名或批次命名模板。
    pub fn format_title(&self, base_title: &str, url: &Url) -> String {
        if let Some(custom) = self
            .custom_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let cleaned = clean_title(custom);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
        let host = url.host_str().unwrap_or_default();
        apply_naming_template(
            &self.naming_template,
            self.sequence_index,
            self.sequence_total,
            base_title,
            host,
        )
    }
}

/// 展开批次命名模板：
/// - 模板为空白时原样返回清理后的 `title`；
/// - 支持 `{序号}` / `{index}`（按 `total` 位数零填充，最少 2 位；100 条为 3 位 `001`）、`{标题}` / `{title}`、`{主机}` / `{host}`；
/// - 展开后做跨平台文件名非法字符清理，结果为空时回退为 `title`。
pub fn apply_naming_template(
    template: &str,
    index_1_based: usize,
    total: usize,
    title: &str,
    host: &str,
) -> String {
    let base = clean_title(title);
    let fallback = if base.is_empty() {
        "download".to_owned()
    } else {
        base.clone()
    };
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return fallback;
    }
    let width = total.max(index_1_based).max(1).to_string().len().max(2);
    let seq = format!("{:0width$}", index_1_based.max(1), width = width);
    let expanded = expand_naming_tokens(trimmed, &seq, &fallback, host);
    let cleaned = clean_title(&expanded);
    if cleaned.is_empty() {
        fallback
    } else {
        cleaned
    }
}

/// 单遍扫描解析 `{...}` 命名占位符，同时兼容简中、繁中与英文写法，避免链式 `.replace` 将原标题中的字面量花括号二次替换。
fn expand_naming_tokens(template: &str, seq: &str, title: &str, host: &str) -> String {
    let mut out = String::with_capacity(template.len() + title.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let token = after_open[..close].trim();
        if token == "序号" || token == "序號" || token.eq_ignore_ascii_case("index") {
            out.push_str(seq);
        } else if token == "标题" || token == "標題" || token.eq_ignore_ascii_case("title") {
            out.push_str(title);
        } else if token == "来源"
            || token == "來源"
            || token.eq_ignore_ascii_case("source")
            || token == "主机"
            || token == "主機"
            || token.eq_ignore_ascii_case("host")
        {
            out.push_str(host);
        } else {
            out.push('{');
            out.push_str(&after_open[..close]);
            out.push('}');
        }
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    out
}

/// 预览批次在当前偏好下的第一条已勾选项最终输出文件名（含扩展名，供偏好区实时显示如 `001 Aerial-Mountains-1080p.mp4`）。
pub fn preview_first_file_name(batch: &Batch) -> Option<String> {
    let checked_count = batch.items.iter().filter(|i| i.checked).count();
    let first = batch.items.iter().find(|i| i.checked)?;
    let audio_only = first.overrides.effective_audio_only(&batch.preferences);
    let custom_cleaned = first
        .overrides
        .custom_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(clean_title)
        .filter(|s| !s.is_empty());
    let raw_title = if let Some(custom) = custom_cleaned {
        custom
    } else {
        let base = first.display_title();
        let host = first
            .url
            .as_ref()
            .and_then(Url::host_str)
            .unwrap_or_default();
        // 若基础名本身带了常见文件扩展名（如直链文件 `sample.tar.zst`），先把主名拆出来套模板再拼回扩展名
        let (stem, inline_ext) = split_known_ext(&base, first.media_kind);
        let formatted = apply_naming_template(
            &batch.preferences.naming_template,
            1,
            checked_count.max(1),
            stem,
            host,
        );
        if let Some(ext) = inline_ext {
            return Some(format!("{formatted}.{ext}"));
        }
        formatted
    };
    let ext = if audio_only && first.media_kind.uses_video_preferences() {
        Some("m4a")
    } else if let Some(ext) = first.meta.extension.as_deref().filter(|e| !e.is_empty()) {
        Some(ext)
    } else {
        match first.media_kind {
            BatchMediaKind::Hls | BatchMediaKind::Dash | BatchMediaKind::WebVideo => Some("mp4"),
            _ => None,
        }
    };
    Some(match ext {
        Some(ext) if !has_ascii_ext_ignore_case(&raw_title, ext) => format!("{raw_title}.{ext}"),
        _ => raw_title,
    })
}

fn has_ascii_ext_ignore_case(name: &str, ext: &str) -> bool {
    let suffix = format!(".{ext}");
    name.len() > suffix.len()
        && name.is_char_boundary(name.len() - suffix.len())
        && name[name.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
}

fn split_known_ext(name: &str, kind: BatchMediaKind) -> (&str, Option<&str>) {
    if kind != BatchMediaKind::File {
        return (name, None);
    }
    for compound in ["tar.zst", "tar.gz", "tar.xz", "tar.bz2"] {
        let dot = format!(".{compound}");
        if name.len() > dot.len()
            && name.is_char_boundary(name.len() - dot.len())
            && name[name.len() - dot.len()..].eq_ignore_ascii_case(&dot)
        {
            return (
                &name[..name.len() - dot.len()],
                Some(&name[name.len() - compound.len()..]),
            );
        }
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 8
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return (stem, Some(ext));
    }
    (name, None)
}

/// 使用下载时的磁力链接解析器，返回 40 位小写十六进制种子编号（优先 v1，否则为 v2 的前 20 字节）。
pub fn magnet_info_hash(url: &Url) -> Option<String> {
    if url.scheme() != "magnet" {
        return None;
    }
    solen_torrent::magnet_id(url.as_str())
        .ok()
        .map(|id| id.to_string())
}

/// 将后序同哈希磁力链接中的 Tracker（`tr`）与缺失的显示名（`dn`）合并进代表项 URL，不重复追加已有 `tr`。
fn merge_magnet_query_params(dst: &mut Url, src: &Url) {
    let mut pairs: Vec<(String, String)> = dst
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut has_dn = pairs.iter().any(|(k, _)| k.eq_ignore_ascii_case("dn"));
    let mut changed = false;
    for (k, v) in src.query_pairs() {
        if k.eq_ignore_ascii_case("tr") && !v.trim().is_empty() {
            let exists = pairs
                .iter()
                .any(|(ek, ev)| ek.eq_ignore_ascii_case("tr") && ev == v.as_ref());
            if !exists {
                pairs.push(("tr".to_owned(), v.into_owned()));
                changed = true;
            }
        } else if k.eq_ignore_ascii_case("dn") && !has_dn && !v.trim().is_empty() {
            pairs.push(("dn".to_owned(), v.into_owned()));
            has_dn = true;
            changed = true;
        }
    }
    if changed {
        dst.query_pairs_mut().clear().extend_pairs(pairs);
    }
}

/// 提取 URL 的完整源标识（`scheme://host[:port]`，小写），供跨源疑似重复与同源判定统一使用。
fn url_origin_key(url: &Url) -> String {
    let scheme = url.scheme().to_ascii_lowercase();
    let Some(host) = url.host_str() else {
        return scheme;
    };
    let host = host.to_ascii_lowercase();
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

/// 提取 HTTP/HTTPS URL 的标准源标识（`scheme://host[:port]`，省略默认 80/443 端口），非 HTTP(S) 或缺主机时返回 `None`。
pub fn http_origin_key(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str()?;
    Some(url_origin_key(url))
}

/// 按给定源标识 `origin` 提取强 `ETag`（严格排除 `W/` 或 `w/` 弱校验器及空串）。
pub fn strong_origin_etag_for_origin(origin: &str, etag: Option<&str>) -> Option<RawContentId> {
    if origin.is_empty() {
        return None;
    }
    let raw = etag?.trim();
    if raw
        .as_bytes()
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"w/"))
    {
        return None;
    }
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw)
        .trim();
    if unquoted.is_empty() {
        return None;
    }
    Some(RawContentId::StrongEtag {
        origin: origin.to_owned(),
        etag: unquoted.to_owned(),
    })
}

/// 提取带颁发源的强 `ETag`，不同资源可使用相同的验证器。
/// - 严格限定 HTTP/HTTPS 的 `(scheme, host, port)` 同源组合；
/// - 严格排除 `W/` 或 `w/` 弱校验器及空串。
pub fn strong_origin_etag(url: &Url, etag: Option<&str>) -> Option<RawContentId> {
    let origin = http_origin_key(url)?;
    strong_origin_etag_for_origin(&origin, etag)
}

/// 规范化请求身份键（去掉 URL `#fragment`；磁力链接按 `btih` 归一；请求头按小写名排序），并附带所选轨道身份。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestIdentity {
    url_key: String,
    headers: Vec<(String, String)>,
    track: EffectiveTrack,
}

pub fn request_identity(
    url: &Url,
    headers: &[(String, String)],
    track: EffectiveTrack,
) -> RequestIdentity {
    let url_key = if let Some(hash) = magnet_info_hash(url) {
        format!("magnet:btih:{hash}")
    } else {
        let mut clean = url.clone();
        clean.set_fragment(None);
        clean.into()
    };
    let mut norm_headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    norm_headers.sort();
    RequestIdentity {
        url_key,
        headers: norm_headers,
        track,
    }
}

/// 组合原始稳定内容标识与当前生效轨道，得出确定去重键。
/// BT `info_hash` 对整个种子唯一，轨道恒为 `Whole`。插件媒体绑定所选轨道。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContentIdentity {
    pub raw: RawContentId,
    pub track: EffectiveTrack,
}

pub fn content_identity(
    raw: &RawContentId,
    track: &EffectiveTrack,
) -> Option<(ContentIdentity, MergedBasis)> {
    let (track, basis) = match raw {
        RawContentId::Torrent { .. } => (EffectiveTrack::Whole, MergedBasis::InfoHash),
        RawContentId::Media { .. } => (track.clone(), MergedBasis::MediaId),
        RawContentId::StrongEtag { .. } => return None,
    };
    Some((
        ContentIdentity {
            raw: raw.clone(),
            track,
        },
        basis,
    ))
}

/// 提取磁力链接中显式携带的 `dn` 清理后标题；未携带有效 `dn` 时返回 `None`。
pub fn magnet_explicit_dn(url: &Url) -> Option<String> {
    if url.scheme() != "magnet" {
        return None;
    }
    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("dn") {
            let cleaned = clean_title(&v);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

/// 从 URL 推导尚未探测完时的临时展示标题。
pub fn fallback_url_title(url: &Url) -> String {
    if url.scheme() == "magnet" {
        if let Some(dn) = magnet_explicit_dn(url) {
            return dn;
        }
        if let Some(hash) = magnet_info_hash(url) {
            return hash[..12.min(hash.len())].to_owned();
        }
        return "magnet".to_owned();
    }
    if let Some(seg) = url
        .path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
    {
        let decoded = percent_encoding::percent_decode_str(seg).decode_utf8_lossy();
        let cleaned = clean_title(&decoded);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    url.host_str().unwrap_or("download").to_owned()
}

/// 用于「同名同精确大小」疑似重复比对的规范化文件名键（小写清理名 + 精确字节数 > 0）。
fn name_and_exact_size_key(
    title: &str,
    ext: Option<&str>,
    size: Option<u64>,
    exact: bool,
) -> Option<(String, u64)> {
    let bytes = size.filter(|&b| exact && b > 0)?;
    let mut name = clean_title(title).to_lowercase();
    if name.is_empty() {
        return None;
    }
    if let Some(ext) = ext.filter(|e| !e.is_empty()) {
        let suffix = format!(".{}", ext.to_ascii_lowercase());
        if !name.ends_with(&suffix) {
            name.push_str(&suffix);
        }
    }
    Some((name, bytes))
}

type UrlModeKey = (String, Vec<(String, String)>, bool);

type ScopedTask = (TaskId, Option<String>);
type ScopedContentTask = (TaskId, bool, Option<String>);

/// 从现有列表任务提取其参与去重匹配的身份摘要。
struct ExistingTaskIndex {
    /// `ContentIdentity` -> `Vec<(TaskId, is_torrent_locked, plugin_account)>`
    by_content: HashMap<ContentIdentity, Vec<ScopedContentTask>>,
    /// 原始 BT `info_hash` -> `(TaskId, is_torrent_locked)`
    by_torrent: HashMap<String, (TaskId, bool)>,
    /// `(extractor, video_id, audio_only)` -> `Vec<(TaskId, plugin_account)>`（覆盖列表里已定下的网页视频，未指定特定格式覆盖时匹配同类视频/音频轨）
    by_media_mode: HashMap<(String, String, bool), Vec<ScopedTask>>,
    /// `RequestIdentity` -> `Vec<(TaskId, plugin_account)>`
    by_request: HashMap<RequestIdentity, Vec<ScopedTask>>,
    /// 不带具体 `selected_key` 的 URL+请求头+是否仅音频 -> `Vec<(TaskId, plugin_account)>`（用于匹配列表里已从 Pending 定下为 File/Hls/Web 的任务）
    by_url_and_mode: HashMap<UrlModeKey, Vec<ScopedTask>>,
    /// `(lowercase_filename, exact_bytes)` -> `(TaskId, origin_host)`
    by_name_size: HashMap<(String, u64), (TaskId, String)>,
}

fn match_account_scoped(
    candidates: &[(TaskId, Option<String>)],
    scope: Option<Option<&str>>,
) -> Option<TaskId> {
    match scope {
        None => candidates.first().map(|(tid, _)| *tid),
        Some(expected) => candidates
            .iter()
            .find(|(_, acc)| acc.as_deref() == expected)
            .map(|(tid, _)| *tid),
    }
}

fn match_content_scoped(
    candidates: &[(TaskId, bool, Option<String>)],
    raw: &RawContentId,
    scope: Option<Option<&str>>,
) -> Option<(TaskId, bool)> {
    match (raw, scope) {
        (RawContentId::Media { .. }, Some(expected)) => candidates
            .iter()
            .find(|(_, _, acc)| acc.as_deref() == expected)
            .map(|&(tid, locked, _)| (tid, locked)),
        _ => candidates.first().map(|&(tid, locked, _)| (tid, locked)),
    }
}

impl ExistingTaskIndex {
    fn build(
        tasks: &[Task],
        discarding: &std::collections::HashSet<TaskId>,
        ephemeral_task_headers: &HashMap<TaskId, Vec<(String, String)>>,
    ) -> Self {
        let mut idx = Self {
            by_content: HashMap::new(),
            by_torrent: HashMap::new(),
            by_media_mode: HashMap::new(),
            by_request: HashMap::new(),
            by_url_and_mode: HashMap::new(),
            by_name_size: HashMap::new(),
        };
        for task in tasks {
            if discarding.contains(&task.id) || task.status == Status::DiscardUnfinished {
                continue;
            }
            let origin_key =
                url_origin_key(task.spec.source_page.as_ref().unwrap_or(&task.spec.url));
            let task_acc = task.plugin_account.clone();

            // 1. BT 哈希索引
            if let Some(torrent) = task.spec.torrent() {
                let hash = torrent.info_hash.to_ascii_lowercase();
                idx.by_torrent
                    .entry(hash.clone())
                    .or_insert((task.id, true));
                idx.by_content
                    .entry(ContentIdentity {
                        raw: RawContentId::Torrent { info_hash: hash },
                        track: EffectiveTrack::Whole,
                    })
                    .or_default()
                    .push((task.id, true, None));
            } else if let Some(hash) = task
                .spec
                .pending()
                .and_then(|p| p.torrent_info_hash.as_deref())
                .map(str::to_ascii_lowercase)
                .or_else(|| magnet_info_hash(&task.spec.url))
            {
                let locked = task.spec.pending().is_some();
                idx.by_torrent
                    .entry(hash.clone())
                    .or_insert((task.id, locked));
                idx.by_content
                    .entry(ContentIdentity {
                        raw: RawContentId::Torrent { info_hash: hash },
                        track: EffectiveTrack::Whole,
                    })
                    .or_default()
                    .push((task.id, locked, None));
            }

            // 2. 轨道模式判断
            let is_audio_only = match &task.spec.kind {
                Kind::Web(web) => web.video.is_none(),
                Kind::Hls(hls) => hls.audio_only,
                _ => false,
            };

            // 3. 插件网页视频稳定标识 `(extractor, video_id)`
            if let Kind::Web(web) = &task.spec.kind
                && !web.video_id.is_empty()
            {
                idx.by_media_mode
                    .entry((web.extractor.clone(), web.video_id.clone(), is_audio_only))
                    .or_default()
                    .push((task.id, task_acc.clone()));
                let selected_key = web.video.as_ref().map(|k| k.id.clone());
                let track = if is_audio_only {
                    EffectiveTrack::AudioOnly
                } else {
                    EffectiveTrack::Video {
                        selected_key,
                        max_height: None,
                    }
                };
                idx.by_content
                    .entry(ContentIdentity {
                        raw: RawContentId::Media {
                            extractor: web.extractor.clone(),
                            video_id: web.video_id.clone(),
                        },
                        track,
                    })
                    .or_default()
                    .push((task.id, false, task_acc.clone()));
            }

            // 4. 直链文件同名同大小（优先按颁发响应头的实际落地源 etag_origin 对齐跨源 302 跳转）
            if let Kind::File(file) = &task.spec.kind {
                let effective_origin = file
                    .expected
                    .etag_origin
                    .clone()
                    .unwrap_or_else(|| origin_key.clone());
                let exact_bytes = task
                    .result
                    .as_ref()
                    .map(|r| r.bytes)
                    .or(file.expected.length);
                if let Some(file_name) = file.path.file_name().and_then(|n| n.to_str())
                    && let Some(ns) = name_and_exact_size_key(file_name, None, exact_bytes, true)
                {
                    idx.by_name_size
                        .entry(ns)
                        .or_insert((task.id, effective_origin));
                }
            } else if let Some(res) = &task.result
                && res.bytes > 0
                && let Some(out) = task.spec.outputs().first()
                && let Some(file_name) = out.file_name().and_then(|n| n.to_str())
                && let Some(ns) = name_and_exact_size_key(file_name, None, Some(res.bytes), true)
            {
                idx.by_name_size
                    .entry(ns)
                    .or_insert((task.id, origin_key.clone()));
            }

            // 5. 请求 URL（含 `source_page`）与请求头身份
            let task_track = match &task.spec.kind {
                Kind::File(_) | Kind::Torrent(_) | Kind::Cloud(_) | Kind::FlvLive(_) => {
                    EffectiveTrack::Whole
                }
                Kind::Hls(_) | Kind::Web(_) | Kind::Pending(_) if is_audio_only => {
                    EffectiveTrack::AudioOnly
                }
                Kind::Hls(hls) => EffectiveTrack::Video {
                    selected_key: Some(hls.preference.variant_track_key()),
                    max_height: None,
                },
                Kind::Web(web) => EffectiveTrack::Video {
                    selected_key: web.video.as_ref().map(|k| k.id.clone()),
                    max_height: None,
                },
                Kind::Pending(_) => EffectiveTrack::Video {
                    selected_key: None,
                    max_height: None,
                },
            };
            // 无具体视频选轨键的 URL+请求头兜底仅用于普通文件、尚未定稿的 Pending 任务或只要音频模式，
            // 避免把已定稿的 480p 视频任务误判为 1080p 批次条目的重复项
            let allow_mode_fallback =
                is_audio_only || matches!(task.spec.kind, Kind::Pending(_) | Kind::File(_));
            let effective_task_headers = match ephemeral_task_headers.get(&task.id) {
                Some(secret) => crate::browser::merge_ephemeral_headers(&task.spec.headers, secret),
                None => task.spec.headers.clone(),
            };
            for candidate_url in [Some(&task.spec.url), task.spec.source_page.as_ref()]
                .into_iter()
                .flatten()
            {
                let req_whole =
                    request_identity(candidate_url, &effective_task_headers, task_track.clone());
                if allow_mode_fallback {
                    idx.by_url_and_mode
                        .entry((
                            req_whole.url_key.clone(),
                            req_whole.headers.clone(),
                            is_audio_only,
                        ))
                        .or_default()
                        .push((task.id, task_acc.clone()));
                }
                idx.by_request
                    .entry(req_whole)
                    .or_default()
                    .push((task.id, task_acc.clone()));
            }
        }
        idx
    }
}

/// 预览批次去重重算的返回值：含需从存储删除的重复条目 ID，以及所有批内合并映射（供迁移仅内存无痕敏感头）。
#[derive(Debug, Default)]
pub struct ReconcileOutcome {
    /// 已持久化且被合并删除的条目 ID（`id > 0`）
    pub removed_ids: Vec<BatchItemId>,
    /// 所有批内合并的 `(被合并条目 ID, 代表条目 ID)`（含 `create_batch` 内部哨兵 ID）
    pub merged_into: Vec<(BatchItemId, BatchItemId)>,
}

/// 对预览批次 `batch` 执行完整的批内确定重复合并、列表已有匹配与疑似重复重算。
/// - 批内确定重复（相同 `ContentIdentity` 或相同 `RequestIdentity`，且两者均无各自独立的单条覆盖冲突）：后出现的行合并进前序代表行的 `merged_lines` 并返回被合并删除的 `BatchItemId` 列表；
/// - 列表已有：匹配 `tasks` 中非自身的已有任务，未手动改过勾选状态的自动取消勾选；
/// - 疑似重复：未命中确定重复，但不同源却拥有相同的规范化文件名与精确字节大小，保持勾选并标注依据。
pub fn reconcile_preview_batch(
    batch: &mut Batch,
    tasks: &[Task],
    discarding: &std::collections::HashSet<TaskId>,
) -> Vec<BatchItemId> {
    let empty_items = HashMap::new();
    let empty_tasks = HashMap::new();
    let empty_scopes = HashMap::new();
    reconcile_preview_batch_with_ephemeral(
        batch,
        tasks,
        discarding,
        &empty_items,
        &empty_tasks,
        &empty_scopes,
    )
    .removed_ids
}

/// 带仅内存私密敏感头与条目级插件账号作用域的预览批次去重重算：
/// - 敏感头仅在内存用于区分不同登录凭据的 `RequestIdentity`，绝不写回 `BatchItem.headers`；
/// - `item_account_scopes` 仅收录归来源插件认领的条目及其预期账号（`Some(acc)` 或 `None` 匿名），外链与非插件条目不入表，避免误跳过其他插件的「列表已有」任务，同时保证同插件不同账号（含匿名 vs 绑定）与探测前后媒体去重严格对称；
/// - 返回的 `merged_into` 供调用方将后序被合并条目的内存敏感头迁移给代表条目后再清理。
pub fn reconcile_preview_batch_with_ephemeral(
    batch: &mut Batch,
    tasks: &[Task],
    discarding: &std::collections::HashSet<TaskId>,
    ephemeral_item_headers: &HashMap<BatchItemId, Vec<(String, String)>>,
    ephemeral_task_headers: &HashMap<TaskId, Vec<(String, String)>>,
    item_account_scopes: &HashMap<BatchItemId, Option<String>>,
) -> ReconcileOutcome {
    if batch.phase != BatchPhase::Previewing {
        return ReconcileOutcome::default();
    }
    let existing = ExistingTaskIndex::build(tasks, discarding, ephemeral_task_headers);

    let mut kept: Vec<BatchItem> = Vec::with_capacity(batch.items.len());
    let mut removed_ids: Vec<BatchItemId> = Vec::new();
    let mut merged_into: Vec<(BatchItemId, BatchItemId)> = Vec::new();
    let mut seen_content: HashMap<ContentIdentity, usize> = HashMap::new();
    let mut seen_request: HashMap<RequestIdentity, usize> = HashMap::new();

    for mut item in std::mem::take(&mut batch.items) {
        if !item.probe_state.checkable() || item.url.is_none() {
            item.checked = false;
            item.duplicate = BatchDuplicate::None;
            kept.push(item);
            continue;
        }
        let track = item.effective_track(&batch.preferences);
        let c_id = item
            .meta
            .content_id
            .as_ref()
            .and_then(|raw| content_identity(raw, &track));
        let r_id = item.url.as_ref().map(|url| {
            let effective = match ephemeral_item_headers.get(&item.id) {
                Some(secret) => crate::browser::merge_ephemeral_headers(&item.headers, secret),
                None => item.headers.clone(),
            };
            request_identity(url, &effective, track.clone())
        });

        // 仅在待合并项没有自定义单独文件名时与前序同身份项合并
        let can_merge = item.overrides.custom_name.is_none();
        let matched_rep = if can_merge {
            if let Some((cid, basis)) = &c_id
                && let Some(&rep_idx) = seen_content.get(cid)
            {
                Some((rep_idx, *basis))
            } else if let Some(rid) = &r_id
                && let Some(&rep_idx) = seen_request.get(rid)
            {
                let basis = if item.url.as_ref().and_then(magnet_info_hash).is_some() {
                    MergedBasis::InfoHash
                } else {
                    MergedBasis::Request
                };
                Some((rep_idx, basis))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((rep_idx, basis)) = matched_rep {
            let rep = &mut kept[rep_idx];
            if item.checked && !rep.checked && !(rep.user_toggled && !item.user_toggled) {
                rep.checked = true;
                if item.user_toggled {
                    rep.user_toggled = true;
                }
            }
            let upgrade_magnet_to_torrent_file =
                rep.url.as_ref().is_some_and(|u| u.scheme() == "magnet")
                    && item.url.as_ref().is_some_and(|u| u.scheme() == "file");
            if upgrade_magnet_to_torrent_file {
                // 先磁力后本机 `.torrent` 合并：升级为本机 `.torrent` 的 file: 地址并继承精确大小，不把磁力 `&tr=` 混入以保护 `priv=1` 私有种子
                rep.url = item.url.take();
                if item.meta.size.is_some() {
                    rep.meta.size = item.meta.size;
                    rep.meta.exact_size = item.meta.exact_size;
                }
            } else if let (Some(dst_url), Some(src_url)) = (rep.url.as_mut(), item.url.as_ref())
                && dst_url.scheme() == "magnet"
                && src_url.scheme() == "magnet"
            {
                merge_magnet_query_params(dst_url, src_url);
            }
            let rep_title_is_bare_hash = rep.meta.title.as_deref().is_some_and(|t| {
                (t.len() == 12 || t.len() == 40) && t.bytes().all(|b| b.is_ascii_hexdigit())
            });
            if (rep.meta.title.is_none() || rep_title_is_bare_hash) && item.meta.title.is_some() {
                rep.meta.title = item.meta.title.take();
            }
            if (rep.meta.size.is_none() || (!rep.meta.exact_size && item.meta.exact_size))
                && item.meta.size.is_some()
            {
                rep.meta.size = item.meta.size;
                rep.meta.exact_size = item.meta.exact_size;
            }
            if rep.meta.duration_secs.is_none() && item.meta.duration_secs.is_some() {
                rep.meta.duration_secs = item.meta.duration_secs;
            }
            for line in item.merged_lines {
                rep.merged_lines.push(line);
            }
            if rep.merged_basis.is_none() {
                rep.merged_basis = Some(basis);
            }
            if item.id.0 != 0 && rep.id.0 != 0 {
                merged_into.push((item.id, rep.id));
            }
            if item.id.0 > 0 {
                removed_ids.push(item.id);
            }
            continue;
        }

        let idx = kept.len();
        if let Some((cid, _)) = c_id {
            seen_content.insert(cid, idx);
        }
        if let Some(rid) = r_id {
            seen_request.insert(rid, idx);
        }
        kept.push(item);
    }

    // 批内合并后，同步把被合并条目的内存敏感头视作代表条目的有效敏感头（供下方「列表已有」比对，绝不落盘）
    let mut effective_item_secrets: HashMap<BatchItemId, Vec<(String, String)>> = HashMap::new();
    for &(removed_id, rep_id) in &merged_into {
        if !ephemeral_item_headers.contains_key(&rep_id)
            && !effective_item_secrets.contains_key(&rep_id)
            && let Some(secret) = ephemeral_item_headers.get(&removed_id)
        {
            effective_item_secrets.insert(rep_id, secret.clone());
        }
    }

    // 重新编号 ordinal，并判定列表已有与疑似重复
    let mut batch_name_size: HashMap<(String, u64), (usize, String)> = HashMap::new();
    for (ordinal, item) in kept.iter_mut().enumerate() {
        item.ordinal = ordinal;
        if !item.probe_state.checkable() {
            item.checked = false;
            item.duplicate = BatchDuplicate::None;
            continue;
        }
        let track = item.effective_track(&batch.preferences);
        let is_audio_only = matches!(track, EffectiveTrack::AudioOnly);
        let c_id = item
            .meta
            .content_id
            .as_ref()
            .and_then(|raw| content_identity(raw, &track));
        let r_id = item.url.as_ref().map(|url| {
            let secret = ephemeral_item_headers
                .get(&item.id)
                .or_else(|| effective_item_secrets.get(&item.id));
            let effective = match secret {
                Some(sec) => crate::browser::merge_ephemeral_headers(&item.headers, sec),
                None => item.headers.clone(),
            };
            request_identity(url, &effective, track.clone())
        });

        // 1. 检查是否已在列表中（同插件条目按条目级认证作用域精确匹配，外链不限定账号以免漏判其他插件已有任务）
        let account_scope = item_account_scopes.get(&item.id).map(|opt| opt.as_deref());
        let effective_cap = item.overrides.effective_max_height(&batch.preferences);
        let mut found_existing: Option<(TaskId, bool)> = None;
        if let Some((cid, _)) = &c_id {
            if let Some(candidates) = existing.by_content.get(cid)
                && let Some(hit) = match_content_scoped(candidates, &cid.raw, account_scope)
            {
                found_existing = Some(hit);
            } else if let RawContentId::Media {
                extractor,
                video_id,
            } = &cid.raw
                && (is_audio_only
                    || (item.meta.selected_video_key.is_none() && effective_cap.is_none()))
                && let Some(candidates) = existing.by_media_mode.get(&(
                    extractor.clone(),
                    video_id.clone(),
                    is_audio_only,
                ))
                && let Some(tid) = match_account_scoped(candidates, account_scope)
            {
                found_existing = Some((tid, false));
            }
        }
        if found_existing.is_none()
            && let Some(url) = &item.url
            && let Some(hash) = magnet_info_hash(url)
            && let Some(&hit) = existing.by_torrent.get(&hash)
        {
            found_existing = Some(hit);
        }
        if found_existing.is_none()
            && let Some(rid) = &r_id
        {
            if let Some(candidates) = existing.by_request.get(rid)
                && let Some(tid) = match_account_scoped(candidates, account_scope)
            {
                found_existing = Some((tid, false));
            } else if (is_audio_only
                || (item.meta.selected_video_key.is_none() && effective_cap.is_none()))
                && let Some(candidates) = existing.by_url_and_mode.get(&(
                    rid.url_key.clone(),
                    rid.headers.clone(),
                    is_audio_only,
                ))
                && let Some(tid) = match_account_scoped(candidates, account_scope)
            {
                found_existing = Some((tid, false));
            }
        }

        if let Some((task_id, torrent_locked)) = found_existing {
            let was_existing = matches!(item.duplicate, BatchDuplicate::ExistingTask { .. });
            item.duplicate = BatchDuplicate::ExistingTask {
                task_id,
                torrent_locked,
            };
            if torrent_locked || (!was_existing && !item.user_toggled) {
                item.checked = false;
            }
            continue;
        }

        // 之前曾标为列表已有、因改轨道（如改为只要音频）不再重复时，若用户未曾手动干预则恢复默认勾选
        if matches!(item.duplicate, BatchDuplicate::ExistingTask { .. }) && !item.user_toggled {
            item.checked = true;
        }

        // 2. 检查跨源同名同精确大小的疑似重复
        let item_origin = item.url.as_ref().map(url_origin_key).unwrap_or_default();
        let ns_key = item.meta.title.as_deref().and_then(|title| {
            name_and_exact_size_key(
                title,
                item.meta.extension.as_deref(),
                item.meta.size,
                item.meta.exact_size,
            )
        });

        let mut suspected: Option<SuspectedBasis> = None;
        if let Some(ns) = ns_key {
            if let Some(&(tid, ref prev_origin)) = existing.by_name_size.get(&ns)
                && *prev_origin != item_origin
            {
                suspected = Some(SuspectedBasis::SameNameAndSizeInList { task_id: tid });
            } else if let Some(&(prev_ord, ref prev_origin)) = batch_name_size.get(&ns)
                && *prev_origin != item_origin
            {
                suspected = Some(SuspectedBasis::SameNameAndSizeInBatch {
                    ordinal: prev_ord + 1,
                });
            }
            batch_name_size.entry(ns).or_insert((ordinal, item_origin));
        }

        item.duplicate = match suspected {
            Some(basis) => BatchDuplicate::Suspected { basis },
            None => BatchDuplicate::None,
        };
    }

    batch.items = kept;
    ReconcileOutcome {
        removed_ids,
        merged_into,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use super::*;
    use crate::{Expected, FileSpec, Finished, TaskSpec, TorrentSpec, WebSpec};

    fn sample_prefs() -> BatchPreferences {
        BatchPreferences {
            max_height: NonZeroU32::new(1080),
            web_preference: WebPreference::Quality,
            audio_only: false,
            folder: PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" }),
            auto_categorize: true,
            naming_template: "{序号} {标题}".to_owned(),
        }
    }

    fn make_item(id: i64, ordinal: usize, raw: &str) -> BatchItem {
        let url = Url::parse(raw).ok();
        let content_id = url
            .as_ref()
            .and_then(magnet_info_hash)
            .map(|info_hash| RawContentId::Torrent { info_hash });
        let media_kind = if content_id.is_some() {
            BatchMediaKind::Torrent
        } else {
            BatchMediaKind::Unknown
        };
        BatchItem {
            id: BatchItemId(id),
            batch_id: BatchId(1),
            ordinal,
            raw_text: raw.to_owned(),
            merged_lines: vec![raw.to_owned()],
            merged_basis: None,
            url,
            headers: Vec::new(),
            checked: true,
            user_toggled: false,
            media_kind,
            probe_state: BatchProbeState::Ready,
            meta: BatchProbeMeta {
                content_id,
                ..BatchProbeMeta::default()
            },
            duplicate: BatchDuplicate::None,
            overrides: BatchItemOverride::default(),
            task_id: None,
        }
    }

    #[test]
    fn strong_origin_etag_rejects_weak_and_distinguishes_origins() {
        let a1 = Url::parse("https://cdn-a.example.test/a.iso?sig=1").unwrap();
        let a2 = Url::parse("https://cdn-a.example.test:443/a.iso?sig=2").unwrap();
        let b = Url::parse("https://cdn-b.example.test/a.iso").unwrap();
        let p = Url::parse("https://cdn-a.example.test:8443/a.iso").unwrap();

        assert_eq!(strong_origin_etag(&a1, Some(r#"W/"abc123""#)), None);
        assert_eq!(strong_origin_etag(&a1, Some(r#"w/"abc123""#)), None);
        assert_eq!(strong_origin_etag(&a1, Some(r#""""#)), None);

        let id_a1 = strong_origin_etag(&a1, Some(r#""9f2c81aa""#)).unwrap();
        let id_a2 = strong_origin_etag(&a2, Some(r#""9f2c81aa""#)).unwrap();
        let id_b = strong_origin_etag(&b, Some(r#""9f2c81aa""#)).unwrap();
        let id_p = strong_origin_etag(&p, Some(r#""9f2c81aa""#)).unwrap();

        assert_eq!(id_a1, id_a2);
        assert_eq!(content_identity(&id_a1, &EffectiveTrack::Whole), None);
        assert_ne!(id_a1, id_b, "跨主机相同 ETag 绝不判为同一内容身份");
        assert_ne!(id_a1, id_p, "不同端口不属于同源");
    }

    #[test]
    fn magnet_hex_and_base32_share_same_info_hash_and_merge_in_batch() {
        // 20 bytes of 0x00 -> hex 40 zeros, base32 32 'A's
        let hex_magnet = format!("magnet:?xt=urn:btih:{}&dn=first&tr=udp://a", "0".repeat(40));
        let b32_magnet = format!("magnet:?dn=second&xt=urn:btih:{}", "A".repeat(32));
        assert_eq!(
            magnet_info_hash(&Url::parse(&hex_magnet).unwrap()),
            Some("0".repeat(40))
        );
        assert_eq!(
            magnet_info_hash(&Url::parse(&b32_magnet).unwrap()),
            Some("0".repeat(40))
        );

        let mut batch = Batch {
            id: BatchId(1),
            title: "测试批次".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: sample_prefs(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 2,
            created_at: 1,
            started_at: None,
            items: vec![make_item(10, 0, &hex_magnet), make_item(11, 1, &b32_magnet)],
        };
        let removed = reconcile_preview_batch(&mut batch, &[], &HashSet::new());
        assert_eq!(removed, vec![BatchItemId(11)]);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].merged_lines.len(), 2);
        assert_eq!(batch.items[0].merged_basis, Some(MergedBasis::InfoHash));
        assert_eq!(batch.merged_duplicate_count(), 1);
    }

    #[test]
    fn track_selection_separates_audio_only_from_existing_video_task_and_flags_suspected() {
        let existing_web = Task {
            id: TaskId(7),
            spec: TaskSpec {
                title: "Keynote-2026-1080p".to_owned(),
                url: Url::parse("https://video.example.test/watch?v=abc").unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::Web(WebSpec {
                    extractor: "example".to_owned(),
                    video_id: "abc".to_owned(),
                    video: Some(solen_plugin::FormatKey {
                        id: "137".to_owned(),
                        ext: Some("mp4".to_owned()),
                        video: solen_plugin::Track::Codec("avc1".to_owned()),
                        audio: solen_plugin::Track::Absent,
                        height: Some(1080),
                        language: None,
                        size: None,
                    }),
                    audio: None,
                    container: crate::web::Container::Mp4,
                    path: PathBuf::from("/dl/Keynote-2026-1080p.mp4"),
                    plugin: "example".to_owned(),
                    subtitles: Vec::new(),
                    subtitle_delivery: crate::SubtitleDelivery::Embed,
                }),
            },
            status: Status::Done,
            work_dir: None,
            created_at: 1,
            total: None,
            result: Some(Finished {
                duration: Some(Duration::from_secs(120)),
                bytes: 220_700_000,
                segment_bytes: false,
                resolution: Some((1920, 1080)),
                media: None,
            }),
            write_only: false,
            seeding: false,
            finished_at: Some(2),
            active: Duration::ZERO,
            queue_pos: 1,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        };
        let existing_file = Task {
            id: TaskId(8),
            spec: TaskSpec {
                title: "dataset.tar.zst".to_owned(),
                url: Url::parse("https://mirror-a.example.test/dataset.tar.zst").unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::File(FileSpec {
                    path: PathBuf::from("/dl/dataset.tar.zst"),
                    expected: Expected {
                        length: Some(9_600_000_000),
                        accepts_ranges: true,
                        etag: Some(r#""etag-a""#.to_owned()),
                        etag_origin: None,
                        last_modified: None,
                        content_type: None,
                    },
                    chunk_size: None,
                }),
            },
            status: Status::Running,
            work_dir: Some(PathBuf::from("/dl/dataset.tar.zst.hsdl")),
            created_at: 1,
            total: None,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: Duration::ZERO,
            queue_pos: 2,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        };
        let existing_bt = Task {
            id: TaskId(9),
            spec: TaskSpec {
                title: "bunny".to_owned(),
                url: Url::parse(&format!("magnet:?xt=urn:btih:{}", "f".repeat(40))).unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::Torrent(TorrentSpec {
                    info_hash: "f".repeat(40),
                    root: PathBuf::from("/dl/bunny.mp4"),
                    sequential: false,
                    prioritize_first_last: false,
                }),
            },
            status: Status::Running,
            work_dir: None,
            created_at: 1,
            total: None,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: Duration::ZERO,
            queue_pos: 3,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        };

        // 1. 同一 (extractor, video_id) 不同短链，同一 1080p 视频格式 "137" -> 命中列表已有，默认取消勾选
        let mut web_item = make_item(1, 0, "https://short.example.test/v/abc");
        web_item.media_kind = BatchMediaKind::WebVideo;
        web_item.meta.title = Some("Keynote-2026-1080p".to_owned());
        web_item.meta.selected_video_key = Some("137".to_owned());
        web_item.meta.content_id = Some(RawContentId::Media {
            extractor: "example".to_owned(),
            video_id: "abc".to_owned(),
        });

        // 2. 不同镜像站的同名同精确大小直链文件 -> 疑似重复，保持默认勾选
        let mut mirror_item =
            make_item(2, 1, "https://mirror-b.example.test/files/dataset.tar.zst");
        mirror_item.media_kind = BatchMediaKind::File;
        mirror_item.meta.title = Some("dataset.tar.zst".to_owned());
        mirror_item.meta.size = Some(9_600_000_000);
        mirror_item.meta.exact_size = true;

        // 3. 列表已有活跃 BT 种子 -> 命中列表已有且锁定不可勾
        let bt_item = make_item(
            3,
            2,
            &format!("magnet:?xt=urn:btih:{}&dn=bunny", "f".repeat(40)),
        );

        let mut batch = Batch {
            id: BatchId(1),
            title: "去重测试".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: sample_prefs(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 3,
            created_at: 1,
            started_at: None,
            items: vec![web_item, mirror_item, bt_item],
        };
        let tasks = [existing_web, existing_file, existing_bt];
        reconcile_preview_batch(&mut batch, &tasks, &HashSet::new());

        assert_eq!(
            batch.items[0].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: TaskId(7),
                torrent_locked: false,
            }
        );
        assert!(!batch.items[0].checked, "列表已有默认不勾选");

        assert_eq!(
            batch.items[1].duplicate,
            BatchDuplicate::Suspected {
                basis: SuspectedBasis::SameNameAndSizeInList { task_id: TaskId(8) }
            }
        );
        assert!(batch.items[1].checked, "疑似重复保持默认勾选供核对");

        assert_eq!(
            batch.items[2].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: TaskId(9),
                torrent_locked: true,
            }
        );
        assert!(!batch.items[2].can_check());

        // 将第 0 条单条覆盖改为「只要音频」：轨道不同，不再是列表已有，自动恢复勾选
        batch.items[0].overrides.audio_only = Some(true);
        reconcile_preview_batch(&mut batch, &tasks, &HashSet::new());
        assert_eq!(batch.items[0].duplicate, BatchDuplicate::None);
        assert!(batch.items[0].checked);
    }

    #[test]
    fn naming_template_pads_index_by_batch_magnitude() {
        assert_eq!(
            apply_naming_template(
                "{序号} {标题}",
                1,
                100,
                "Aerial-Mountains-1080p",
                "cdn.test"
            ),
            "001 Aerial-Mountains-1080p"
        );
        assert_eq!(
            apply_naming_template("{index}-{title}", 7, 12, "第一集", "v.test"),
            "07-第一集"
        );
        assert_eq!(
            apply_naming_template("{序号} [{来源}] {标题}", 3, 10, "讲座", "edu.test"),
            "03 [edu.test] 讲座"
        );
        assert_eq!(
            apply_naming_template("{序號} [{來源}] {標題}", 3, 10, "講座", "edu.test"),
            "03 [edu.test] 講座"
        );
        // 单遍扫描：原标题中自带 `{host}` 或 `{来源}` 字面量时绝不得被二次替换为站点域名
        assert_eq!(
            apply_naming_template("{序号} {标题}", 1, 5, "Lesson {host} {来源}", "evil.test"),
            "01 Lesson {host} {来源}"
        );
        assert_eq!(apply_naming_template("", 1, 100, "原名", "v.test"), "原名");

        // preview_first_file_name 在单条 custom_name 清洗为空（如 "..."）时自动回退批量命名模板，绝不拼出 ".mp4"
        let mut item = make_item(1, 0, "https://vod.example.test/lesson.m3u8");
        item.media_kind = BatchMediaKind::Hls;
        item.meta.title = Some("Intro".to_owned());
        item.overrides.custom_name = Some("...".to_owned());
        let batch = Batch {
            id: BatchId(9),
            title: "预览名回退".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: sample_prefs(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 1,
            created_at: 1,
            started_at: None,
            items: vec![item],
        };
        assert_eq!(
            preview_first_file_name(&batch).as_deref(),
            Some("01 Intro.mp4")
        );
    }

    #[test]
    fn non_ascii_magnet_and_etag_never_panic_and_delayed_merge_keeps_trackers_and_checked() {
        // 多字节 UTF-8 落在字节切片边界时不得 panic
        let bad_xt = Url::parse("magnet:?xt=a测测测").unwrap();
        assert_eq!(magnet_info_hash(&bad_xt), None);
        let bad_btih = Url::parse("magnet:?xt=urn:btih:测测测测测测测测测测").unwrap();
        assert_eq!(magnet_info_hash(&bad_btih), None);

        let http_url = Url::parse("https://cdn.example.test/pkg.tar").unwrap();
        assert_eq!(
            strong_origin_etag(&http_url, Some("中文")),
            Some(RawContentId::StrongEtag {
                origin: "https://cdn.example.test".to_owned(),
                etag: "中文".to_owned(),
            })
        );
        assert_eq!(strong_origin_etag(&http_url, Some("W/\"中文\"")), None);

        // 延迟合并：首项被取消勾选且标题为 12 位哈希前缀、无 tr/dn，后项勾选且携带 tr 与 dn，合并后应保留勾选与 tracker/真实标题
        let hash = "d".repeat(40);
        let mut first = make_item(1, 0, &format!("magnet:?xt=urn:btih:{hash}"));
        first.checked = false;
        first.meta.title = Some(hash[..12].to_owned());
        first.meta.content_id = Some(RawContentId::Torrent {
            info_hash: hash.clone(),
        });

        let mut second = make_item(
            2,
            1,
            &format!(
                "magnet:?xt=urn:btih:{hash}&dn=Ubuntu-ISO&tr=https%3A%2F%2Ftr.example.test%2Fannounce"
            ),
        );
        second.checked = true;
        second.user_toggled = true;
        second.meta.title = Some("Ubuntu-ISO".to_owned());
        second.meta.content_id = Some(RawContentId::Torrent { info_hash: hash });

        let mut batch = Batch {
            id: BatchId(2),
            title: "磁力延迟合并".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: sample_prefs(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 2,
            created_at: 1,
            started_at: None,
            items: vec![first, second],
        };
        let removed = reconcile_preview_batch(&mut batch, &[], &HashSet::new());
        assert_eq!(removed, vec![BatchItemId(2)]);
        assert_eq!(batch.items.len(), 1);
        assert!(batch.items[0].checked, "被合并项为勾选时代表项须保持勾选");
        assert_eq!(batch.items[0].meta.title.as_deref(), Some("Ubuntu-ISO"));
        let merged_url = batch.items[0].url.as_ref().unwrap().as_str();
        assert!(
            merged_url.contains("tr=https%3A%2F%2Ftr.example.test%2Fannounce"),
            "合并后应保留后序磁力链接的 tracker: {merged_url}"
        );
    }

    #[test]
    fn existing_hls_task_only_matches_same_selected_variant() {
        let hls_url = Url::parse("https://vod.example.test/show/master.m3u8").unwrap();
        let pref_720: crate::preference::StoredPreference =
            serde_json::from_value(serde_json::json!({
                "variant": {
                    "stable": {
                        "id": "720p",
                        "audio_group": null,
                        "occurrence": 0
                    }
                },
                "audio": "default"
            }))
            .unwrap();
        let existing_hls = Task {
            id: TaskId(21),
            spec: TaskSpec {
                title: "Show".to_owned(),
                url: hls_url.clone(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::Hls(crate::HlsSpec {
                    preference: pref_720.clone(),
                    output: crate::OutputSpec::Mp4(PathBuf::from("/dl/Show.mp4")),
                    subtitles: crate::SubtitleDelivery::default(),
                    live: false,
                    audio_only: false,
                    clip: None,
                    live_options: crate::LiveRecordOptions::default(),
                }),
            },
            status: Status::Done,
            work_dir: None,
            created_at: 1,
            finished_at: Some(2),
            active: Duration::from_secs(1),
            result: None,
            total: None,
            write_only: false,
            seeding: false,
            queue_pos: 1,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        };

        let mut item = make_item(1, 0, hls_url.as_str());
        item.media_kind = BatchMediaKind::Hls;
        item.meta.has_video = true;
        item.meta.selected_video_key = Some("uri:https://vod.example.test/show/1080.m3u8".into());

        let mut batch = Batch {
            id: BatchId(3),
            title: "HLS 选轨去重".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: sample_prefs(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 1,
            created_at: 1,
            started_at: None,
            items: vec![item],
        };
        let tasks = [existing_hls];
        reconcile_preview_batch(&mut batch, &tasks, &HashSet::new());
        assert_eq!(
            batch.items[0].duplicate,
            BatchDuplicate::None,
            "已有 720p 任务不得把 1080p 预览条目误判为列表已有"
        );
        assert!(batch.items[0].checked);

        // 切换选轨到同 720p 变体时，精确命中列表已有
        batch.items[0].meta.selected_video_key = Some(pref_720.variant_track_key());
        reconcile_preview_batch(&mut batch, &tasks, &HashSet::new());
        assert_eq!(
            batch.items[0].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: TaskId(21),
                torrent_locked: false,
            }
        );
        assert!(!batch.items[0].checked);
    }

    #[test]
    fn plugin_batch_reconcile_distinguishes_bound_accounts_and_preserves_merged_metadata() {
        let url = Url::parse("https://hub.example.test/private/export").unwrap();
        let existing_acc1 = Task {
            id: TaskId(31),
            spec: TaskSpec {
                title: "Export".to_owned(),
                url: url.clone(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: Kind::Pending(crate::PendingSpec {
                    folder: PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" }),
                    auto_categorize: true,
                    torrent_info_hash: None,
                }),
            },
            status: Status::Done,
            work_dir: None,
            created_at: 1,
            finished_at: Some(2),
            active: Duration::from_secs(1),
            result: None,
            total: None,
            write_only: false,
            seeding: false,
            queue_pos: 1,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: Some("acc-1".to_owned()),
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        };

        let mut first = make_item(1, 0, url.as_str());
        first.meta.size = Some(1000);
        first.meta.exact_size = false;
        first.meta.duration_secs = None;
        let mut dup = make_item(2, 1, url.as_str());
        dup.meta.size = Some(4096);
        dup.meta.exact_size = true;
        dup.meta.duration_secs = Some(841);

        let mut prefs = sample_prefs();
        prefs.max_height = None;
        let mut batch_other_acc = Batch {
            id: BatchId(10),
            title: "插件浏览".to_owned(),
            source: BatchSource::Plugin {
                plugin_id: "hub".to_owned(),
                source_name: "Hub".to_owned(),
                account_id: Some("acc-2".to_owned()),
                source_browser: None,
                source_page: None,
            },
            phase: BatchPhase::Previewing,
            preferences: prefs,
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 2,
            created_at: 10,
            started_at: None,
            items: vec![first, dup],
        };
        let empty_eph_items = HashMap::new();
        let empty_eph_tasks = HashMap::new();
        let mut scopes_acc2: HashMap<BatchItemId, Option<String>> = HashMap::new();
        scopes_acc2.insert(BatchItemId(1), Some("acc-2".to_owned()));
        scopes_acc2.insert(BatchItemId(2), Some("acc-2".to_owned()));
        let outcome = reconcile_preview_batch_with_ephemeral(
            &mut batch_other_acc,
            std::slice::from_ref(&existing_acc1),
            &HashSet::new(),
            &empty_eph_items,
            &empty_eph_tasks,
            &scopes_acc2,
        );
        assert_eq!(outcome.removed_ids, vec![BatchItemId(2)]);
        assert_eq!(batch_other_acc.items.len(), 1);
        assert_eq!(batch_other_acc.items[0].merged_lines.len(), 2);
        assert_eq!(batch_other_acc.items[0].meta.size, Some(4096));
        assert!(batch_other_acc.items[0].meta.exact_size);
        assert_eq!(batch_other_acc.items[0].meta.duration_secs, Some(841));
        assert_eq!(
            batch_other_acc.items[0].duplicate,
            BatchDuplicate::None,
            "不同插件账号的同 URL 不应误判为列表已有"
        );
        assert!(batch_other_acc.items[0].checked);

        // 匿名作用域 (None) 相对已绑定 acc-1 任务亦不误判为列表已有（对称性）
        let scopes_anon = HashMap::from([(BatchItemId(1), None)]);
        reconcile_preview_batch_with_ephemeral(
            &mut batch_other_acc,
            std::slice::from_ref(&existing_acc1),
            &HashSet::new(),
            &empty_eph_items,
            &empty_eph_tasks,
            &scopes_anon,
        );
        assert_eq!(
            batch_other_acc.items[0].duplicate,
            BatchDuplicate::None,
            "匿名同插件条目不应与已绑定账号任务误判为列表已有"
        );

        // 同一账号 acc-1 则精准命中列表已有并默认取消勾选
        let scopes_acc1 = HashMap::from([(BatchItemId(1), Some("acc-1".to_owned()))]);
        batch_other_acc.source = BatchSource::Plugin {
            plugin_id: "hub".to_owned(),
            source_name: "Hub".to_owned(),
            account_id: Some("acc-1".to_owned()),
            source_browser: None,
            source_page: None,
        };
        reconcile_preview_batch_with_ephemeral(
            &mut batch_other_acc,
            std::slice::from_ref(&existing_acc1),
            &HashSet::new(),
            &empty_eph_items,
            &empty_eph_tasks,
            &scopes_acc1,
        );
        assert_eq!(
            batch_other_acc.items[0].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: TaskId(31),
                torrent_locked: false,
            }
        );
        assert!(!batch_other_acc.items[0].checked);

        // 不在作用域表中的外链条目（如归另一插件 B 的 URL）照常命中列表已有任务，不被批次级账号误跳过
        let mut ext_batch = Batch {
            id: BatchId(11),
            title: "插件含外链".to_owned(),
            source: BatchSource::Plugin {
                plugin_id: "plugin-a".to_owned(),
                source_name: "Plugin A".to_owned(),
                account_id: Some("acc-a".to_owned()),
                source_browser: None,
                source_page: None,
            },
            phase: BatchPhase::Previewing,
            preferences: batch_other_acc.preferences.clone(),
            explicit_prefs: crate::BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 1,
            created_at: 11,
            started_at: None,
            items: vec![make_item(9, 0, url.as_str())],
        };
        let empty_scopes = HashMap::new();
        reconcile_preview_batch_with_ephemeral(
            &mut ext_batch,
            std::slice::from_ref(&existing_acc1),
            &HashSet::new(),
            &empty_eph_items,
            &empty_eph_tasks,
            &empty_scopes,
        );
        assert_eq!(
            ext_batch.items[0].duplicate,
            BatchDuplicate::ExistingTask {
                task_id: TaskId(31),
                torrent_locked: false,
            },
            "外链条目不得因批次属于其他插件账号而漏判列表已有"
        );
    }
}
