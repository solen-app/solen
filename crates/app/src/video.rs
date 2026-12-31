//! 影视（`provides.video`）与磁力（`provides.torrent`）同构多源实例、跨源合并、
//! 线路故障切换、追更、`infohash` 去重、搜索历史与隔离收藏的纯领域类型与算法（无 GUI 依赖）。

use std::collections::{BTreeMap, BTreeSet};

use hs_m3u8_core::Url;
use serde::{Deserialize, Serialize};
use solen_plugin::{
    InstanceCallPayload, InstancesSpec, TorrentFileEntry, TorrentSearchItem, UiField,
    VideoCatalogFilters, VideoCategory, VideoCategoryKind, VideoDetail, VideoIdentities, VideoLine,
    VideoResolveKind, VideoSortOption, VideoSubCategory, VideoWork, normalize_infohash,
};

/// 跨源并发请求单实例默认超时时长（毫秒）。
pub const DEFAULT_INSTANCE_TIMEOUT_MS: u64 = 6_000;
/// 连续失败达到此次数后进入短期熔断冷却。
pub const CIRCUIT_FAILURE_THRESHOLD: u32 = 4;
/// 熔断冷却持续时长（毫秒，默认 60 秒）。
pub const CIRCUIT_COOLDOWN_MS: i64 = 60_000;
/// SQLite 持久化片源分类缓存的默认新鲜有效期（秒，6 小时）。
pub const VIDEO_CATALOG_CACHE_TTL_SECS: i64 = 6 * 3600;

/// 影视功能区持久化界面偏好（上次选中的主片源与 18+ 内容显隐开关）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoUiPrefs {
    pub selected_instance_id: Option<String>,
    pub show_adult: bool,
}

/// 同构多源实例所属的契约类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceContractKind {
    Video,
    Torrent,
}

impl InstanceContractKind {
    pub fn as_str(self) -> &'static str {
        match self {
            InstanceContractKind::Video => "video",
            InstanceContractKind::Torrent => "torrent",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "video" => Some(InstanceContractKind::Video),
            "torrent" => Some(InstanceContractKind::Torrent),
            _ => None,
        }
    }
}

/// 一条已持久化的同构插件多源实例（承载 `video` 或 `torrent` 站点实例）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInstance {
    pub id: String,
    pub plugin_id: String,
    pub contract: InstanceContractKind,
    pub name: String,
    pub fields: BTreeMap<String, serde_json::Value>,
    pub enabled: bool,
    pub is_adult: bool,
    pub sort_order: i64,
    pub last_latency_ms: Option<i64>,
    pub consecutive_failures: u32,
    pub circuit_until_ms: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl PluginInstance {
    /// 转换为传给插件 RPC 的标准 `instance: { id, fields }` 载荷。
    pub fn to_call_payload(&self) -> InstanceCallPayload {
        InstanceCallPayload {
            id: self.id.clone(),
            fields: self.fields.clone(),
        }
    }

    /// 该实例在给定毫秒时间戳 `now_ms` 是否处于熔断冷却期。
    pub fn is_circuit_open(&self, now_ms: i64) -> bool {
        self.circuit_until_ms.is_some_and(|until| until > now_ms)
    }

    /// 提取用于去重与展示的主接口 URL（优先 `api` / `url` / `endpoint`，否则取第一个非空字符串字段）。
    pub fn primary_url(&self) -> Option<String> {
        extract_primary_url_from_fields(&self.fields)
    }

    /// 返回脱敏后的主接口展示地址（剥离 userinfo 与 query/fragment 敏感参数）。
    pub fn display_url(&self) -> Option<String> {
        self.primary_url().map(|u| sanitize_url_for_display(&u))
    }
}

/// 新增同构插件实例入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPluginInstance {
    pub plugin_id: String,
    pub contract: InstanceContractKind,
    pub name: String,
    pub fields: BTreeMap<String, serde_json::Value>,
    pub enabled: bool,
    pub is_adult: bool,
}

/// 更新已有同构插件实例入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePluginInstance {
    pub id: String,
    pub name: Option<String>,
    pub fields: Option<BTreeMap<String, serde_json::Value>>,
    pub enabled: Option<bool>,
    pub is_adult: Option<bool>,
}

/// 批量导入文本格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchImportFormat {
    Auto,
    Lines,
    Json,
}

/// 批量导入解析出的单条候选配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBatchCandidate {
    pub index: usize,
    pub raw_input: String,
    pub normalized_url: Option<String>,
    pub fields: BTreeMap<String, serde_json::Value>,
    pub explicit_name: Option<String>,
    pub is_adult: bool,
}

/// 批量导入单条探活预览结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchImportItemStatus {
    /// `validate_instance` 校验通过，带耗时与站点名。
    Ok { name: String, latency_ms: u64 },
    /// 与已存实例或同批前序条目主 URL 重复，跳过不写入。
    Duplicate { existing_name: String },
    /// 校验失败或超时，自动剔除不写入。
    Failed { reason: String },
}

/// 批量导入单条预览记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchImportPreviewItem {
    pub index: usize,
    pub raw_input: String,
    pub normalized_url: Option<String>,
    pub fields: BTreeMap<String, serde_json::Value>,
    pub is_adult: bool,
    pub status: BatchImportItemStatus,
}

/// 批量导入整体预览汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchImportPreview {
    pub plugin_id: String,
    pub contract: Option<InstanceContractKind>,
    pub items: Vec<BatchImportPreviewItem>,
    pub ok_count: usize,
    pub duplicate_count: usize,
    pub failed_count: usize,
}

/// 单源实例在并发查询或探活中的健康状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceQueryState {
    Pending,
    Ok { latency_ms: u64, count: usize },
    TimedOut { timeout_ms: u64 },
    CircuitOpen { until_ms: i64 },
    Failed { message: String },
}

/// 单源实例并发查询观测快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceQueryStatus {
    pub plugin_id: String,
    pub instance_id: Option<String>,
    pub source_name: String,
    pub contract: InstanceContractKind,
    pub state: SourceQueryState,
}

/// 一部合并作品下的单个来源实例引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSourceRef {
    pub plugin_id: String,
    pub instance_id: String,
    pub instance_name: String,
    pub work_id: String,
    pub latency_ms: Option<i64>,
    pub circuit_open: bool,
}

impl WorkSourceRef {
    /// 用于持久化解绑记录的稳定来源作品键。
    pub fn split_key(&self) -> String {
        format!("{}::{}::{}", self.plugin_id, self.instance_id, self.work_id)
    }
}

/// 跨源合并后的影视作品卡片模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedVideoWork {
    /// 稳定合并键：`tmdb:<id>` / `imdb:<id>` / `douban:<id>` / `fuzzy:<norm>:<year>:<kind>` / `split:<plugin>:<inst>:<work>`
    pub merge_key: String,
    pub title: String,
    pub year: Option<u32>,
    pub kind: String,
    pub region: Option<String>,
    pub language: Option<String>,
    pub poster: Option<String>,
    pub summary: Option<String>,
    pub episodes_total: Option<u32>,
    pub rating: Option<String>,
    pub update_badge: Option<String>,
    pub identities: VideoIdentities,
    /// `true` 表示缺少强 ID、仅按「规范化标题 + 年份 + 类型」归组（「可能是同一部」）。
    pub is_fuzzy_match: bool,
    /// 是否已被用户手动拆开展示。
    pub is_split: bool,
    /// 是否已加入「★ 追更」。
    pub is_following: bool,
    /// 所有对齐到该作品的影视实例来源（按延迟由低到高排序）。
    pub sources: Vec<WorkSourceRef>,
}

/// 影视详情页中某一个来源实例的线路集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSourceLineGroup {
    pub source: WorkSourceRef,
    pub lines: Vec<VideoLine>,
    pub error: Option<String>,
}

/// 跨源聚合后的影视作品完整详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedWorkDetail {
    pub work: MergedVideoWork,
    pub source_groups: Vec<VideoSourceLineGroup>,
}

/// 分集解析与自动故障切源成功后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEpisodePlayable {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub kind: VideoResolveKind,
    pub plugin_id: String,
    pub instance_id: String,
    pub instance_name: String,
    pub line_id: String,
    pub line_name: String,
    pub episode_id: String,
    pub episode_name: String,
    /// 若触发了自动切源，记录原失败线路/来源的简要说明。
    pub switched_from: Option<String>,
}

/// 一条已持久化的「★ 追更」影视作品记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowedWork {
    pub merge_key: String,
    pub title: String,
    pub year: Option<u32>,
    pub kind: String,
    pub poster: Option<String>,
    pub identities: VideoIdentities,
    pub sources: Vec<WorkSourceRef>,
    pub known_episodes: Vec<String>,
    pub new_episodes_count: u32,
    pub auto_enqueue: bool,
    pub last_checked_at: Option<i64>,
    pub created_at: i64,
}

/// 追更单部作品增量检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUpdateItem {
    pub merge_key: String,
    pub title: String,
    pub new_episodes: Vec<(String, String)>,
    pub enqueued_count: usize,
}

/// 单个磁力源对某条 `infohash` 的命中记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentSourceHit {
    pub plugin_id: String,
    pub instance_id: Option<String>,
    pub instance_name: String,
    pub latency_ms: Option<i64>,
    pub seeders: u64,
    pub leechers: u64,
}

/// 经 `infohash` 跨源去重合并后的磁力种子条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedTorrentItem {
    pub infohash: String,
    pub magnet_uri: String,
    pub name: String,
    pub size: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub files_count: Option<u64>,
    pub published_at: Option<String>,
    pub category: Option<String>,
    pub hit_sources: Vec<TorrentSourceHit>,
}

/// 构造用于实例级分类映射与多源分页游标的稳定来源键。
pub fn video_source_key(plugin_id: &str, instance_id: Option<&str>) -> String {
    format!("{plugin_id}::{}", instance_id.unwrap_or(""))
}

/// 单个片源实例缓存的目录分类与服务端筛选能力元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceCatalogMeta {
    pub plugin_id: String,
    pub instance_id: Option<String>,
    pub source_name: String,
    pub categories: Vec<VideoCategory>,
    pub filters: Option<VideoCatalogFilters>,
}

impl InstanceCatalogMeta {
    pub fn source_key(&self) -> String {
        video_source_key(&self.plugin_id, self.instance_id.as_deref())
    }
}

/// 归并后的二级子分类节点及其按片源精确映射的真实 `category_id` 表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSubNode {
    pub id: String,
    pub label: String,
    pub source_categories: BTreeMap<String, String>,
}

/// 动态驱动的一级分类节点（单源模式下为原生分类，全源模式下为各源实际存在的语义大类并集）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPrimaryNode {
    pub id: String,
    pub label: String,
    pub kind: Option<VideoCategoryKind>,
    pub source_categories: BTreeMap<String, String>,
    pub children: Vec<CatalogSubNode>,
}

/// 100% 由已启用片源动态生成的影视目录树与筛选能力快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoCatalogTree {
    pub single_source_name: Option<String>,
    pub primaries: Vec<CatalogPrimaryNode>,
    pub filters: Option<VideoCatalogFilters>,
}

/// `video.browse` 跨源并发聚合结果（完整保留各源分页续页游标）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoBrowseResult {
    pub works: Vec<MergedVideoWork>,
    pub statuses: Vec<SourceQueryStatus>,
    pub next_cursors: BTreeMap<String, String>,
    pub has_more: bool,
}

/// 页内即时搜索的分页聚合结果（支持单源/全源并保留多源续页游标）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoSearchPageResult {
    pub works: Vec<MergedVideoWork>,
    pub statuses: Vec<SourceQueryStatus>,
    pub next_cursors: BTreeMap<String, String>,
    pub has_more: bool,
}

/// `torrent.search` 跨源并发去重聚合结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentSearchAggregate {
    pub torrents: Vec<MergedTorrentItem>,
    pub statuses: Vec<SourceQueryStatus>,
}

/// `torrent.files` 返回结构（附带来源插件与实例）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFilesResult {
    pub infohash: String,
    pub files: Vec<TorrentFileEntry>,
}

/// 跨源并发流式聚合搜索的增量事件（每完成一个源即时推送一条）。
#[derive(Debug, Clone)]
pub enum CrossSourceSearchChunk {
    /// 检索启动快照，告知参与本次流式并发的影视源与磁力源总数。
    Started {
        video_sources: usize,
        torrent_sources: usize,
    },
    VideoHits {
        status: SourceQueryStatus,
        works: Vec<(WorkSourceRef, VideoWork)>,
    },
    TorrentHits {
        status: SourceQueryStatus,
        items: Vec<(TorrentSourceHit, TorrentSearchItem)>,
    },
    Done,
}

/// 一条已持久化的搜索历史记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHistoryItem {
    pub id: i64,
    pub query: String,
    pub scope: String,
    pub created_at: i64,
}

/// 一条按来源/实例/账号严格隔离的持久化收藏（仅用于直达与回忆，绝不自动触发下载）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedFavorite {
    pub id: i64,
    pub contract: String,
    pub plugin_id: String,
    pub instance_id: Option<String>,
    pub account_id: Option<String>,
    pub item_key: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub payload_json: String,
    pub created_at: i64,
}

/// 新建或切换隔离收藏的入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIsolatedFavorite {
    pub contract: String,
    pub plugin_id: String,
    pub instance_id: Option<String>,
    pub account_id: Option<String>,
    pub item_key: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub payload_json: String,
}

// ---------------------------------------------------------------------------
// URL 规范化、脱敏与批量导入解析算法
// ---------------------------------------------------------------------------

/// 判断实例字段名是否属于敏感凭据字段（绝不写入日志或未脱敏错误串）。
pub fn is_sensitive_field_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "password", "passwd", "secret", "token", "api_key", "apikey", "cookie", "auth", "key",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// 剥离跨源视频解析返回中的受控逐跳头、Host 伪造头、控制字符与私有凭据头（Cookie / Authorization / API Key），
/// 保留合法防盗链头（Referer / User-Agent / Origin / Accept 等），避免对普通自定义头产生误杀。
pub fn sanitize_video_resolve_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, v)| {
            let name = k.trim();
            if name.is_empty()
                || name.chars().any(char::is_control)
                || v.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
            {
                return false;
            }
            let lower = name.to_ascii_lowercase();
            !matches!(
                lower.as_str(),
                "host"
                    | "connection"
                    | "keep-alive"
                    | "proxy-authenticate"
                    | "proxy-authorization"
                    | "te"
                    | "trailer"
                    | "transfer-encoding"
                    | "upgrade"
                    | "content-length"
                    | "cookie"
                    | "cookie2"
                    | "set-cookie"
                    | "authorization"
                    | "api-key"
                    | "x-api-key"
                    | "x-auth-token"
            )
        })
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

/// 统一从显式 `is_adult` 参数与 `fields` 中的 `adult` / `is_adult` / `nsfw` 字段推导并同步成人标记，消除双写漂移。
pub fn sync_instance_adult_state(
    explicit_is_adult: Option<bool>,
    fallback_is_adult: bool,
    fields: &mut BTreeMap<String, serde_json::Value>,
) -> bool {
    let field_truthy = ["adult", "is_adult", "nsfw"].iter().find_map(|key| {
        fields.get(*key).and_then(|v| match v {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Number(n) => Some(n.as_i64() == Some(1)),
            serde_json::Value::String(s) => Some(matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "adult" | "nsfw" | "18+"
            )),
            _ => None,
        })
    });
    let effective = match explicit_is_adult {
        Some(flag) => flag || (field_truthy.unwrap_or(false) && fallback_is_adult == flag),
        None => field_truthy.unwrap_or(fallback_is_adult),
    };
    if fields.contains_key("adult") {
        fields.insert("adult".to_owned(), serde_json::Value::Bool(effective));
    }
    effective
}

/// 供界面与错误消息展示的安全 URL：剥离 userinfo（账号口令）、query 参数（如 `?apikey=...`）与 fragment。
pub fn sanitize_url_for_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.to_string();
    }
    "<redacted>".to_owned()
}

/// 从 URL 提取不含凭据与查询串的默认显示名（优先 host，回退脱敏地址）。
pub fn default_display_name_from_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(parsed) = Url::parse(trimmed)
        && let Some(host) = parsed.host_str()
        && !host.is_empty()
    {
        return host.to_owned();
    }
    let safe = sanitize_url_for_display(trimmed);
    if safe.is_empty() || safe == "<redacted>" {
        "未命名实例".to_owned()
    } else {
        safe
    }
}

/// 按插件 `InstancesSpec` 校验实例字段：要求至少含 1 个非空值，且全部 `required` 字段非空。
pub fn validate_instance_fields_against_spec(
    fields: &BTreeMap<String, serde_json::Value>,
    spec: Option<&InstancesSpec>,
) -> Result<(), String> {
    let has_any_non_empty = fields.values().any(|v| match v {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.trim().is_empty(),
        _ => true,
    });
    if !has_any_non_empty {
        return Err("实例配置字段不能为空".to_owned());
    }
    if let Some(s) = spec {
        for field in &s.fields {
            let (key, required, label) = match field {
                UiField::Text {
                    key,
                    required,
                    label,
                    ..
                }
                | UiField::Password {
                    key,
                    required,
                    label,
                    ..
                } => (key.as_str(), *required, label.as_str()),
                _ => continue,
            };
            if required {
                let present = fields
                    .get(key)
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| !v.trim().is_empty());
                if !present {
                    return Err(format!("缺少必填字段「{label}」({key})"));
                }
            }
        }
    }
    Ok(())
}

/// 生成供诊断日志使用的脱敏实例字段摘要（仅保留非敏感键，敏感键一律替换为 `<redacted>`）。
pub fn redact_instance_fields(
    fields: &BTreeMap<String, serde_json::Value>,
    spec: Option<&InstancesSpec>,
) -> BTreeMap<String, String> {
    let password_keys: BTreeSet<&str> = spec
        .map(|s| {
            s.fields
                .iter()
                .filter_map(|f| match f {
                    UiField::Password { key, .. } => Some(key.as_str()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    for (k, v) in fields {
        if password_keys.contains(k.as_str()) || is_sensitive_field_key(k) {
            out.insert(k.clone(), "<redacted>".to_owned());
        } else if let Some(s) = v.as_str() {
            if let Ok(mut parsed) = Url::parse(s) {
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    let _ = parsed.set_username("");
                    let _ = parsed.set_password(None);
                }
                if parsed.query().is_some() {
                    parsed.set_query(None);
                }
                out.insert(k.clone(), parsed.to_string());
            } else {
                out.insert(k.clone(), s.chars().take(128).collect());
            }
        } else {
            out.insert(k.clone(), v.to_string());
        }
    }
    out
}

/// 规范化实例主 URL（小写 scheme/host、去默认端口、去尾斜杠与 fragment），用于批量导入去重。
pub fn normalize_instance_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    parsed.set_fragment(None);
    if (parsed.scheme() == "http" && parsed.port() == Some(80))
        || (parsed.scheme() == "https" && parsed.port() == Some(443))
    {
        let _ = parsed.set_port(None);
    }
    let mut text = parsed.to_string();
    while text.ends_with('/') && parsed.query().is_none() {
        let stripped = text.trim_end_matches('/');
        if stripped.ends_with(":/") {
            break;
        }
        text = stripped.to_owned();
    }
    Some(text)
}

/// 从实例 `fields` 中提取用于展示和去重的主接口 URL。
pub fn extract_primary_url_from_fields(
    fields: &BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    for preferred in ["api", "url", "endpoint", "base_url", "host"] {
        if let Some(raw) = fields.get(preferred).and_then(serde_json::Value::as_str)
            && !raw.trim().is_empty()
        {
            return Some(raw.trim().to_owned());
        }
    }
    for (k, v) in fields {
        if is_sensitive_field_key(k) {
            continue;
        }
        if let Some(raw) = v.as_str()
            && (raw.starts_with("http://") || raw.starts_with("https://"))
        {
            return Some(raw.trim().to_owned());
        }
    }
    None
}

/// 返回实例声明中的第一个文本字段键（供 `lines` 多行批量导入自动填入），默认回退 `"api"`。
pub fn primary_text_field_key(spec: Option<&InstancesSpec>) -> String {
    if let Some(spec) = spec {
        for field in &spec.fields {
            if let UiField::Text { key, .. } = field {
                return key.clone();
            }
        }
    }
    "api".to_owned()
}

/// 解析批量导入粘贴内容：支持 `lines`（每行一个地址，可选 `名称|地址` 或纯 URL 填入第一个文本字段）
/// 与 `json` 数组（对象数组或字符串数组）。
pub fn parse_batch_import_input(
    raw: &str,
    format: BatchImportFormat,
    spec: Option<&InstancesSpec>,
) -> Result<Vec<ParsedBatchCandidate>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("粘贴内容不能为空".to_owned());
    }
    let effective_fmt = match format {
        BatchImportFormat::Auto => {
            if trimmed.starts_with('[') {
                BatchImportFormat::Json
            } else {
                BatchImportFormat::Lines
            }
        }
        other => other,
    };
    let primary_key = primary_text_field_key(spec);
    let mut out = Vec::new();

    match effective_fmt {
        BatchImportFormat::Json => {
            let arr: Vec<serde_json::Value> =
                serde_json::from_str(trimmed).map_err(|err| format!("JSON 数组解析失败：{err}"))?;
            if arr.is_empty() {
                return Err("JSON 数组不能为空".to_owned());
            }
            for (idx, item) in arr.into_iter().enumerate() {
                match item {
                    serde_json::Value::String(s) => {
                        let line = s.trim().to_owned();
                        if line.is_empty() {
                            continue;
                        }
                        let mut fields = BTreeMap::new();
                        fields.insert(primary_key.clone(), serde_json::Value::String(line.clone()));
                        let normalized_url = normalize_instance_url(&line);
                        out.push(ParsedBatchCandidate {
                            index: idx,
                            raw_input: line,
                            normalized_url,
                            fields,
                            explicit_name: None,
                            is_adult: false,
                        });
                    }
                    serde_json::Value::Object(map) => {
                        let mut fields: BTreeMap<String, serde_json::Value> =
                            map.into_iter().collect();
                        let explicit_name = fields
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let is_adult = fields
                            .get("adult")
                            .or_else(|| fields.get("is_adult"))
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let primary_raw = extract_primary_url_from_fields(&fields)
                            .or_else(|| {
                                fields
                                    .get(&primary_key)
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned)
                            })
                            .unwrap_or_default();
                        if !fields.contains_key(&primary_key) && !primary_raw.is_empty() {
                            fields.insert(
                                primary_key.clone(),
                                serde_json::Value::String(primary_raw.clone()),
                            );
                        }
                        let normalized_url = normalize_instance_url(&primary_raw);
                        let raw_display = if primary_raw.is_empty() {
                            explicit_name
                                .clone()
                                .unwrap_or_else(|| format!("条目 #{}", idx + 1))
                        } else {
                            primary_raw
                        };
                        out.push(ParsedBatchCandidate {
                            index: idx,
                            raw_input: raw_display,
                            normalized_url,
                            fields,
                            explicit_name,
                            is_adult,
                        });
                    }
                    _ => {
                        return Err(format!("JSON 数组第 {} 项须为对象或网址字符串", idx + 1));
                    }
                }
            }
        }
        BatchImportFormat::Lines | BatchImportFormat::Auto => {
            for (idx, line) in trimmed.lines().enumerate() {
                let s = line.trim();
                if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
                    continue;
                }
                let (explicit_name, url_part) = if let Some((left, right)) = s.split_once('|')
                    && (right.trim().starts_with("http://") || right.trim().starts_with("https://"))
                {
                    let name = left.trim();
                    (
                        (!name.is_empty()).then(|| name.to_owned()),
                        right.trim().to_owned(),
                    )
                } else if !s.starts_with("http://")
                    && !s.starts_with("https://")
                    && let Some(pos) = s.find("https://").or_else(|| s.find("http://"))
                    && s[..pos].ends_with(char::is_whitespace)
                {
                    let name = s[..pos].trim();
                    let url = s[pos..].trim();
                    ((!name.is_empty()).then(|| name.to_owned()), url.to_owned())
                } else {
                    (None, s.to_owned())
                };
                let mut fields = BTreeMap::new();
                fields.insert(
                    primary_key.clone(),
                    serde_json::Value::String(url_part.clone()),
                );
                if let Some(name) = &explicit_name {
                    fields.insert("name".to_owned(), serde_json::Value::String(name.clone()));
                }
                let normalized_url = normalize_instance_url(&url_part);
                out.push(ParsedBatchCandidate {
                    index: idx,
                    raw_input: url_part,
                    normalized_url,
                    fields,
                    explicit_name,
                    is_adult: false,
                });
            }
        }
    }

    if out.is_empty() {
        return Err("未解析出任何有效的导入条目".to_owned());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 影视跨源强/弱身份合并与拆开算法
// ---------------------------------------------------------------------------

/// 规范化作品标题用于弱身份归组（转小写、去除空白与常见标点符号）。
pub fn normalize_work_title(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// 计算单条作品在给定已拆开键集合 `split_keys` 下的合并键及是否属于弱身份归组。
pub fn compute_work_merge_key(
    source: &WorkSourceRef,
    work: &VideoWork,
    split_keys: &BTreeSet<String>,
) -> (String, bool, bool) {
    let sk = source.split_key();
    if split_keys.contains(&sk) {
        return (format!("split:{sk}"), false, true);
    }
    if let Some(ids) = &work.identities {
        if let Some(tmdb) = ids.tmdb.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return (format!("tmdb:{}", tmdb.to_ascii_lowercase()), false, false);
        }
        if let Some(imdb) = ids.imdb.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return (format!("imdb:{}", imdb.to_ascii_lowercase()), false, false);
        }
        if let Some(douban) = ids
            .douban
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (
                format!("douban:{}", douban.to_ascii_lowercase()),
                false,
                false,
            );
        }
    }
    let norm_title = normalize_work_title(&work.title);
    let year_part = work.year.map_or_else(|| "0".to_owned(), |y| y.to_string());
    // 异构采集站对同一部作品常标注不同分类名（如「科幻片」「4K专区」「other」），
    // 弱身份仅按规范化片名与年份归组，保证流式乱序到达时归并结果 100% 确定且无重复卡片。
    (format!("fuzzy:{norm_title}:{year_part}"), true, false)
}

fn is_generic_work_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "" | "other" | "video" | "vod" | "影视" | "影視" | "电影" | "電影" | "剧集" | "劇集"
    )
}

fn coarse_media_bucket(kind: &str, episodes_total: Option<u32>) -> Option<&'static str> {
    if episodes_total.is_some_and(|n| n > 1) {
        return Some("series");
    }
    match kind.trim().to_ascii_lowercase().as_str() {
        "movie" | "film" | "电影" | "電影" => Some("movie"),
        "series" | "tv" | "anime" | "variety" | "剧集" | "劇集" | "电视剧" | "連續劇" | "动漫"
        | "動漫" | "番剧" | "综艺" | "綜藝" => Some("series"),
        _ => None,
    }
}

fn clean_identity_val(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// 将来自多个影视实例的作品按强身份（TMDB/IMDb/豆瓣并查集传递归组，区分电影/剧集编号空间）
/// 或弱身份（规范化名称 + 年份 + 非冲突类型）确定性跨源合并，结果与网络返回先后顺序无关。
pub fn merge_video_works(
    entries: Vec<(WorkSourceRef, VideoWork)>,
    split_keys: &BTreeSet<String>,
    followed_keys: &BTreeSet<String>,
) -> Vec<MergedVideoWork> {
    struct Item {
        source: WorkSourceRef,
        work: VideoWork,
        is_split: bool,
        split_key: String,
        tmdb: Option<String>,
        imdb: Option<String>,
        douban: Option<String>,
        norm_title: String,
        bucket: Option<&'static str>,
    }

    let items: Vec<Item> = entries
        .into_iter()
        .map(|(source, work)| {
            let sk = source.split_key();
            let is_split = split_keys.contains(&sk);
            let (tmdb, imdb, douban) = match &work.identities {
                Some(ids) => (
                    clean_identity_val(ids.tmdb.as_deref()),
                    clean_identity_val(ids.imdb.as_deref()),
                    clean_identity_val(ids.douban.as_deref()),
                ),
                None => (None, None, None),
            };
            let norm_title = normalize_work_title(&work.title);
            let bucket = coarse_media_bucket(&work.kind, work.episodes_total);
            Item {
                source,
                work,
                is_split,
                split_key: sk,
                tmdb,
                imdb,
                douban,
                norm_title,
                bucket,
            }
        })
        .collect();

    let n = items.len();
    let mut parent: Vec<usize> = (0..n).collect();
    let mut cluster_has_strong: Vec<bool> = items
        .iter()
        .map(|it| !it.is_split && (it.tmdb.is_some() || it.imdb.is_some() || it.douban.is_some()))
        .collect();

    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    let buckets_conflict = |a: Option<&str>, b: Option<&str>| {
        matches!(
            (a, b),
            (Some("movie"), Some("series")) | (Some("series"), Some("movie"))
        )
    };
    let ids_conflict = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(va), Some(vb)) => va != vb,
        _ => false,
    };

    // 第一轮：强身份并查集传递合并（电影 #100 与剧集 #100 不误合）
    for i in 0..n {
        if items[i].is_split {
            continue;
        }
        for j in (i + 1)..n {
            if items[j].is_split || buckets_conflict(items[i].bucket, items[j].bucket) {
                continue;
            }
            let same_tmdb = items[i].tmdb.is_some() && items[i].tmdb == items[j].tmdb;
            let same_imdb = items[i].imdb.is_some() && items[i].imdb == items[j].imdb;
            let same_douban = items[i].douban.is_some() && items[i].douban == items[j].douban;
            if same_tmdb || same_imdb || same_douban {
                let ri = find(&mut parent, i);
                let rj = find(&mut parent, j);
                if ri != rj {
                    let root = ri.min(rj);
                    let child = ri.max(rj);
                    parent[child] = root;
                    cluster_has_strong[root] |= cluster_has_strong[child];
                }
            }
        }
    }

    // 第二轮：弱身份合并（规范化片名 + 年份一致，或无歧义唯一年份补齐，无具体类型冲突且同命名空间强身份不冲突）
    let mut dated_years_by_norm: BTreeMap<&str, BTreeSet<u32>> = BTreeMap::new();
    for it in &items {
        if !it.is_split
            && !it.norm_title.is_empty()
            && let Some(y) = it.work.year.filter(|&y| y > 0)
        {
            dated_years_by_norm
                .entry(it.norm_title.as_str())
                .or_default()
                .insert(y);
        }
    }

    let mut fuzzy_joined: Vec<bool> = vec![false; n];
    for i in 0..n {
        if items[i].is_split || items[i].norm_title.is_empty() {
            continue;
        }
        for j in (i + 1)..n {
            if items[j].is_split
                || items[i].norm_title != items[j].norm_title
                || buckets_conflict(items[i].bucket, items[j].bucket)
                || ids_conflict(&items[i].tmdb, &items[j].tmdb)
                || ids_conflict(&items[i].imdb, &items[j].imdb)
                || ids_conflict(&items[i].douban, &items[j].douban)
            {
                continue;
            }
            let yi = items[i].work.year.filter(|&y| y > 0);
            let yj = items[j].work.year.filter(|&y| y > 0);
            let years_compatible = match (yi, yj) {
                (Some(a), Some(b)) => a == b,
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => dated_years_by_norm
                    .get(items[i].norm_title.as_str())
                    .is_some_and(|ys| ys.len() == 1),
            };
            if !years_compatible {
                continue;
            }
            let ri = find(&mut parent, i);
            let rj = find(&mut parent, j);
            if ri != rj {
                let root = ri.min(rj);
                let child = ri.max(rj);
                parent[child] = root;
                if !cluster_has_strong[ri] || !cluster_has_strong[rj] {
                    fuzzy_joined[root] = true;
                }
                cluster_has_strong[root] |= cluster_has_strong[child];
            }
        }
    }

    let mut groups_order: Vec<usize> = Vec::new();
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..n {
        let r = find(&mut parent, idx);
        if !groups.contains_key(&r) {
            groups_order.push(r);
        }
        groups.entry(r).or_default().push(idx);
    }

    let mut used_keys: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(groups_order.len());
    for root in groups_order {
        let member_indices = groups.remove(&root).unwrap_or_default();
        let first = &items[member_indices[0]];
        if first.is_split {
            let merge_key = format!("split:{}", first.split_key);
            let is_following = followed_keys.contains(&merge_key);
            used_keys.insert(merge_key.clone());
            out.push(MergedVideoWork {
                merge_key,
                title: first.work.title.clone(),
                year: first.work.year,
                kind: first.work.kind.clone(),
                region: first.work.region.clone(),
                language: first.work.language.clone(),
                poster: first.work.poster.clone(),
                summary: first.work.summary.clone(),
                episodes_total: first.work.episodes_total,
                rating: first.work.rating.clone(),
                update_badge: first.work.update_badge.clone(),
                identities: first.work.identities.clone().unwrap_or_default(),
                is_fuzzy_match: false,
                is_split: true,
                is_following,
                sources: vec![first.source.clone()],
            });
            continue;
        }

        let best_tmdb = member_indices
            .iter()
            .filter_map(|&idx| items[idx].tmdb.clone())
            .min();
        let best_imdb = member_indices
            .iter()
            .filter_map(|&idx| items[idx].imdb.clone())
            .min();
        let best_douban = member_indices
            .iter()
            .filter_map(|&idx| items[idx].douban.clone())
            .min();
        let best_year = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.year.filter(|&y| y > 0))
            .max();
        let concrete_bucket = member_indices.iter().find_map(|&idx| items[idx].bucket);
        let base_key = if let Some(ref t) = best_tmdb {
            format!("tmdb:{t}")
        } else if let Some(ref im) = best_imdb {
            format!("imdb:{im}")
        } else if let Some(ref db) = best_douban {
            format!("douban:{db}")
        } else {
            let yp = best_year.map_or_else(|| "0".to_owned(), |y| y.to_string());
            format!("fuzzy:{}:{yp}", first.norm_title)
        };
        let merge_key = if used_keys.contains(&base_key) {
            if let Some(b) = concrete_bucket {
                format!("{base_key}:{b}")
            } else {
                format!("{base_key}:{root}")
            }
        } else {
            base_key
        };
        used_keys.insert(merge_key.clone());

        let poster = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.poster.as_deref())
            .max_by(|a, b| {
                let a_https = a.starts_with("https://");
                let b_https = b.starts_with("https://");
                a_https.cmp(&b_https).then_with(|| b.cmp(a))
            })
            .map(str::to_owned);
        let kind = member_indices
            .iter()
            .map(|&idx| items[idx].work.kind.as_str())
            .find(|k| !is_generic_work_kind(k))
            .unwrap_or(first.work.kind.as_str())
            .to_owned();
        let summary = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.summary.as_deref())
            .filter(|s| !s.trim().is_empty())
            .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| b.cmp(a)))
            .map(str::to_owned);
        let region = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.region.as_deref())
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let language = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.language.as_deref())
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let rating = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.rating.as_deref())
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let update_badge = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.update_badge.as_deref())
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let episodes_total = member_indices
            .iter()
            .filter_map(|&idx| items[idx].work.episodes_total)
            .max();

        let mut sources: Vec<WorkSourceRef> = Vec::new();
        for &idx in &member_indices {
            let src = &items[idx].source;
            let dup = sources.iter().any(|s| {
                s.plugin_id == src.plugin_id
                    && s.instance_id == src.instance_id
                    && s.work_id == src.work_id
            });
            if !dup {
                sources.push(src.clone());
            }
        }
        sources.sort_by(|a, b| {
            a.circuit_open
                .cmp(&b.circuit_open)
                .then_with(|| {
                    a.latency_ms
                        .unwrap_or(i64::MAX)
                        .cmp(&b.latency_ms.unwrap_or(i64::MAX))
                })
                .then_with(|| a.instance_name.cmp(&b.instance_name))
                .then_with(|| a.plugin_id.cmp(&b.plugin_id))
                .then_with(|| a.instance_id.cmp(&b.instance_id))
                .then_with(|| a.work_id.cmp(&b.work_id))
        });

        let is_fuzzy_match = sources.len() >= 2
            && (fuzzy_joined[root]
                || (best_tmdb.is_none() && best_imdb.is_none() && best_douban.is_none()));
        let is_following = followed_keys.contains(&merge_key);
        out.push(MergedVideoWork {
            merge_key,
            title: first.work.title.clone(),
            year: best_year.or(first.work.year),
            kind,
            region,
            language,
            poster,
            summary,
            episodes_total,
            rating,
            update_badge,
            identities: VideoIdentities {
                tmdb: best_tmdb,
                douban: best_douban,
                imdb: best_imdb,
            },
            is_fuzzy_match,
            is_split: false,
            is_following,
            sources,
        });
    }
    out
}

/// 计算单部作品标题与搜索词的相关性得分（按 Unicode 字符下标计算，精确匹配 > 前缀匹配 > 靠前包含 > 其他）。
pub fn video_search_relevance_score(title: &str, keyword_lower: &str) -> i32 {
    if keyword_lower.is_empty() {
        return 0;
    }
    let name_lower = title.trim().to_lowercase();
    if name_lower == keyword_lower {
        return 100;
    }
    if name_lower.starts_with(keyword_lower) {
        return 80;
    }
    if let Some(byte_idx) = name_lower.find(keyword_lower) {
        let char_idx = name_lower[..byte_idx].chars().count();
        return 60 - i32::try_from(char_idx.min(59)).unwrap_or(59);
    }
    let norm_name = normalize_work_title(title);
    let norm_kw = normalize_work_title(keyword_lower);
    if !norm_kw.is_empty() && norm_name == norm_kw {
        return 95;
    }
    if !norm_kw.is_empty() && norm_name.starts_with(&norm_kw) {
        return 75;
    }
    if !norm_kw.is_empty()
        && let Some(byte_idx) = norm_name.find(&norm_kw)
    {
        let char_idx = norm_name[..byte_idx].chars().count();
        return 55 - i32::try_from(char_idx.min(54)).unwrap_or(54);
    }
    0
}

/// 跨源流式搜索的四级确定性相关性排序：
/// 1) 文本相关度降序（精确 > 前缀 > 靠前包含）；
/// 2) 命中片源数量降序（多源验证优先）；
/// 3) 标题字符长度升序（剔除冗长垃圾副标题干扰）；
/// 4) 确定性键（`title`, `merge_key`）升序，彻底杜绝增量归并时的抖动换位。
pub fn sort_video_works_by_relevance(works: &mut [MergedVideoWork], keyword: &str) {
    let kw_lower = keyword.trim().to_lowercase();
    works.sort_by(|a, b| {
        let score_a = video_search_relevance_score(&a.title, &kw_lower);
        let score_b = video_search_relevance_score(&b.title, &kw_lower);
        score_b
            .cmp(&score_a)
            .then_with(|| b.sources.len().cmp(&a.sources.len()))
            .then_with(|| a.title.chars().count().cmp(&b.title.chars().count()))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.merge_key.cmp(&b.merge_key))
    });
}

/// 构造干净的标准磁力链接（严禁夹带源站账号、Cookie、Token 或私有查询参数）。
pub fn build_clean_magnet_uri(infohash: &str, display_name: &str) -> String {
    let mut encoded_dn = String::with_capacity(display_name.len());
    for byte in display_name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded_dn.push(byte as char);
            }
            b' ' => encoded_dn.push('+'),
            other => {
                use std::fmt::Write as _;
                let _ = write!(&mut encoded_dn, "%{other:02X}");
            }
        }
    }
    if encoded_dn.is_empty() {
        format!("magnet:?xt=urn:btih:{infohash}")
    } else {
        format!("magnet:?xt=urn:btih:{infohash}&dn={encoded_dn}")
    }
}

/// 将来自多个磁力源的检索结果按规范化 40 位小写 hex `infohash` 去重合并：
/// - 汇总命中的所有源列表（去重）与命中源数量；
/// - 汇总最大 `seeders` 与 `leechers` 健康度；
/// - 输出干净的标准 `magnet_uri`（零私有凭据），按做种数降序排列。
pub fn merge_torrent_hits(
    entries: Vec<(TorrentSourceHit, TorrentSearchItem)>,
) -> Vec<MergedTorrentItem> {
    let mut map: BTreeMap<String, MergedTorrentItem> = BTreeMap::new();

    for (source_hit, item) in entries {
        let Some(norm_hash) = normalize_infohash(&item.infohash) else {
            continue;
        };
        if let Some(existing) = map.get_mut(&norm_hash) {
            existing.seeders = existing.seeders.max(item.seeders);
            existing.leechers = existing.leechers.max(item.leechers);
            if existing.size == 0 && item.size > 0 {
                existing.size = item.size;
            }
            if existing.files_count.is_none() {
                existing.files_count = item.files_count;
            }
            if existing.published_at.is_none() {
                existing.published_at = item.published_at;
            }
            if existing.category.is_none() {
                existing.category = item.category;
            }
            let dup = existing.hit_sources.iter().any(|h| {
                h.plugin_id == source_hit.plugin_id && h.instance_id == source_hit.instance_id
            });
            if !dup {
                existing.hit_sources.push(source_hit);
            }
        } else {
            let magnet_uri = build_clean_magnet_uri(&norm_hash, &item.name);
            map.insert(
                norm_hash.clone(),
                MergedTorrentItem {
                    infohash: norm_hash,
                    magnet_uri,
                    name: item.name,
                    size: item.size,
                    seeders: item.seeders,
                    leechers: item.leechers,
                    files_count: item.files_count,
                    published_at: item.published_at,
                    category: item.category,
                    hit_sources: vec![source_hit],
                },
            );
        }
    }

    let mut out: Vec<MergedTorrentItem> = map.into_values().collect();
    out.sort_by(|a, b| {
        b.hit_sources
            .len()
            .cmp(&a.hit_sources.len())
            .then_with(|| b.seeders.cmp(&a.seeders))
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// 将单个实例返回的分类（可能带 `children`、`parent_id` 或扁平列表）规范化为两级父子树。
pub fn normalize_instance_categories(raw: &[VideoCategory]) -> Vec<VideoCategory> {
    if raw.is_empty() {
        return Vec::new();
    }
    let known_ids: BTreeSet<&str> = raw.iter().map(|c| c.id.as_str()).collect();
    let has_explicit_hierarchy = raw.iter().any(|c| {
        !c.children.is_empty()
            || c.parent_id
                .as_deref()
                .is_some_and(|pid| pid != c.id && known_ids.contains(pid))
    });

    if has_explicit_hierarchy {
        let parent_lookup: BTreeMap<&str, &str> = raw
            .iter()
            .filter_map(|c| {
                c.parent_id
                    .as_deref()
                    .filter(|pid| *pid != c.id && known_ids.contains(*pid))
                    .map(|pid| (c.id.as_str(), pid))
            })
            .collect();

        // 沿 parent_id 上溯至根顶层节点：
        // - 深度 >= 3（如 1 <- 2 <- 3）归挂到根顶层分类，避免被静默丢弃；
        // - 遇到环形引用（如 a <-> b）返回 None，将其安全降级为顶层分类，不清空整棵目录树。
        let resolve_root_ancestor = |start_id: &str| -> Option<String> {
            let mut cur = *parent_lookup.get(start_id)?;
            let mut visited: BTreeSet<&str> = BTreeSet::from([start_id]);
            loop {
                if !visited.insert(cur) {
                    return None;
                }
                match parent_lookup.get(cur) {
                    Some(&next_pid) => cur = next_pid,
                    None => return Some(cur.to_owned()),
                }
            }
        };

        let mut child_map: BTreeMap<String, Vec<VideoSubCategory>> = BTreeMap::new();
        let mut tops: Vec<VideoCategory> = Vec::new();
        for cat in raw {
            if let Some(root_id) = resolve_root_ancestor(&cat.id) {
                let entry = child_map.entry(root_id).or_default();
                entry.push(VideoSubCategory {
                    id: cat.id.clone(),
                    label: cat.label.clone(),
                });
                for nested in &cat.children {
                    entry.push(nested.clone());
                }
            } else {
                tops.push(cat.clone());
            }
        }
        for top in &mut tops {
            let mut seen: BTreeSet<String> = top.children.iter().map(|c| c.id.clone()).collect();
            if let Some(attached) = child_map.remove(&top.id) {
                for ch in attached {
                    if seen.insert(ch.id.clone()) {
                        top.children.push(ch);
                    }
                }
            }
        }
        return tops;
    }

    // 向后兼容旧版仅返回扁平列表的插件（如 vod-api 0.1.0）：
    // 若同一 kind 下既有通用父大类名（如“电影”“连续剧”）又有子分类（如“动作片”“国产剧”），自动组织为父子两级。
    let mut by_kind_count: BTreeMap<VideoCategoryKind, usize> = BTreeMap::new();
    for cat in raw {
        *by_kind_count.entry(cat.kind).or_insert(0) += 1;
    }
    let mut parent_id_by_kind: BTreeMap<VideoCategoryKind, String> = BTreeMap::new();
    for cat in raw {
        if by_kind_count.get(&cat.kind).copied().unwrap_or(0) >= 2
            && !parent_id_by_kind.contains_key(&cat.kind)
            && is_generic_kind_parent_label(cat.kind, &cat.label)
        {
            parent_id_by_kind.insert(cat.kind, cat.id.clone());
        }
    }
    if parent_id_by_kind.is_empty() {
        return raw.to_vec();
    }

    let mut tops: Vec<VideoCategory> = Vec::new();
    let mut children_for_parent: BTreeMap<String, Vec<VideoSubCategory>> = BTreeMap::new();
    for cat in raw {
        if let Some(parent_id) = parent_id_by_kind.get(&cat.kind) {
            if parent_id == &cat.id {
                tops.push(cat.clone());
            } else {
                children_for_parent
                    .entry(parent_id.clone())
                    .or_default()
                    .push(VideoSubCategory {
                        id: cat.id.clone(),
                        label: cat.label.clone(),
                    });
            }
        } else {
            tops.push(cat.clone());
        }
    }
    for top in &mut tops {
        if let Some(kids) = children_for_parent.remove(&top.id) {
            top.children = kids;
        }
    }
    tops
}

fn is_generic_kind_parent_label(kind: VideoCategoryKind, label: &str) -> bool {
    let clean = label.trim().to_ascii_lowercase();
    match kind {
        VideoCategoryKind::Movie => matches!(
            clean.as_str(),
            "电影" | "電影" | "电影片" | "影片" | "movie" | "movies" | "film" | "films"
        ),
        VideoCategoryKind::Series => matches!(
            clean.as_str(),
            "连续剧"
                | "連續劇"
                | "剧集"
                | "劇集"
                | "电视剧"
                | "電視劇"
                | "series"
                | "drama"
                | "tv"
                | "tv shows"
        ),
        VideoCategoryKind::Anime => matches!(
            clean.as_str(),
            "动漫" | "動漫" | "动画" | "動畫" | "番剧" | "番劇" | "anime" | "animation"
        ),
        VideoCategoryKind::Variety => matches!(clean.as_str(), "综艺" | "綜藝" | "variety"),
        VideoCategoryKind::Doc => matches!(
            clean.as_str(),
            "纪录片" | "紀錄片" | "纪录" | "紀錄" | "doc" | "documentary" | "documentaries"
        ),
        VideoCategoryKind::Other => false,
    }
}

/// 规范化子分类名以便跨源合并同义子类（如“科幻片”与“科幻”归并，保留更简洁名展示）。
fn normalize_sub_category_key(label: &str) -> (String, String) {
    let trimmed = label.trim();
    let stripped = if trimmed.chars().count() >= 3 {
        trimmed
            .strip_suffix('片')
            .or_else(|| trimmed.strip_suffix('剧'))
            .or_else(|| trimmed.strip_suffix('劇'))
            .unwrap_or(trimmed)
    } else {
        trimmed
    };
    let key: String = stripped
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    (key, stripped.to_owned())
}

/// 将 `VideoCategoryKind` 转为标准语义代码。
pub fn video_category_kind_code(kind: VideoCategoryKind) -> &'static str {
    match kind {
        VideoCategoryKind::Movie => "movie",
        VideoCategoryKind::Series => "series",
        VideoCategoryKind::Anime => "anime",
        VideoCategoryKind::Variety => "variety",
        VideoCategoryKind::Doc => "doc",
        VideoCategoryKind::Other => "other",
    }
}

/// 按已启用健康片源元数据 100% 动态构建一二级分类树与筛选能力（严禁写死静态假分类/假筛选框）。
pub fn build_catalog_tree(
    metas: &[InstanceCatalogMeta],
    only_instance_id: Option<&str>,
) -> VideoCatalogTree {
    if let Some(target_inst) = only_instance_id {
        let Some(meta) = metas
            .iter()
            .find(|m| m.instance_id.as_deref() == Some(target_inst))
        else {
            return VideoCatalogTree::default();
        };
        let src_key = meta.source_key();
        let normalized = normalize_instance_categories(&meta.categories);
        let mut primaries = Vec::with_capacity(normalized.len() + 1);
        primaries.push(CatalogPrimaryNode {
            id: "all".to_owned(),
            label: "全部".to_owned(),
            kind: None,
            source_categories: BTreeMap::new(),
            children: Vec::new(),
        });
        for cat in normalized {
            let mut src_map = BTreeMap::new();
            src_map.insert(src_key.clone(), cat.id.clone());
            let children = cat
                .children
                .into_iter()
                .map(|ch| {
                    let mut ch_map = BTreeMap::new();
                    ch_map.insert(src_key.clone(), ch.id.clone());
                    CatalogSubNode {
                        id: ch.id,
                        label: ch.label,
                        source_categories: ch_map,
                    }
                })
                .collect();
            primaries.push(CatalogPrimaryNode {
                id: cat.id,
                label: cat.label,
                kind: Some(cat.kind),
                source_categories: src_map,
                children,
            });
        }
        let filters = meta.filters.clone().filter(|f| !f.is_empty());
        return VideoCatalogTree {
            single_source_name: Some(meta.source_name.clone()),
            primaries,
            filters,
        };
    }

    // 全部片源聚合模式：
    // 1. 首项固定为「全部」（无二级假专题词）；
    // 2. 中间一级大类按各健康源实际返回的 kind 动态取并集；
    // 3. 每个具体大类下的二级子类按规范化名称跨源归并并记录各源真实 category_id；
    // 4. 右侧筛选器仅在至少一个健康源声明支持时才出现。
    let mut primaries = vec![CatalogPrimaryNode {
        id: "all".to_owned(),
        label: "全部".to_owned(),
        kind: None,
        source_categories: BTreeMap::new(),
        children: Vec::new(),
    }];

    let kind_order = [
        VideoCategoryKind::Movie,
        VideoCategoryKind::Series,
        VideoCategoryKind::Anime,
        VideoCategoryKind::Variety,
        VideoCategoryKind::Doc,
        VideoCategoryKind::Other,
    ];

    let normalized_by_source: Vec<(String, Vec<VideoCategory>)> = metas
        .iter()
        .map(|m| (m.source_key(), normalize_instance_categories(&m.categories)))
        .collect();

    for kind in kind_order {
        let mut primary_map: BTreeMap<String, String> = BTreeMap::new();
        let mut sub_order: Vec<String> = Vec::new();
        let mut sub_buckets: BTreeMap<String, (String, BTreeMap<String, String>)> = BTreeMap::new();

        for (src_key, cats) in &normalized_by_source {
            let matching: Vec<&VideoCategory> = cats.iter().filter(|c| c.kind == kind).collect();
            if matching.is_empty() {
                continue;
            }
            // 选择该源在该 kind 下的代表性一级分类 id（优先带子类的父节点或通用大类名）
            let primary_cat = matching
                .iter()
                .find(|c| !c.children.is_empty())
                .or_else(|| {
                    matching
                        .iter()
                        .find(|c| is_generic_kind_parent_label(kind, &c.label))
                })
                .copied()
                .unwrap_or(matching[0]);
            primary_map.insert(src_key.clone(), primary_cat.id.clone());

            // 收集二级子分类
            for cat in matching {
                if !cat.children.is_empty() {
                    for ch in &cat.children {
                        let (norm_key, display) = normalize_sub_category_key(&ch.label);
                        if norm_key.is_empty() {
                            continue;
                        }
                        if let Some((existing_label, map)) = sub_buckets.get_mut(&norm_key) {
                            if display.chars().count() < existing_label.chars().count() {
                                *existing_label = display;
                            }
                            map.entry(src_key.clone()).or_insert_with(|| ch.id.clone());
                        } else {
                            let mut map = BTreeMap::new();
                            map.insert(src_key.clone(), ch.id.clone());
                            sub_order.push(norm_key.clone());
                            sub_buckets.insert(norm_key, (display, map));
                        }
                    }
                } else if !is_generic_kind_parent_label(kind, &cat.label) {
                    // 无父节点的扁平子类（如只有“动作片/科幻片”）：作为该大类的二级子类收录
                    let (norm_key, display) = normalize_sub_category_key(&cat.label);
                    if norm_key.is_empty() {
                        continue;
                    }
                    if let Some((existing_label, map)) = sub_buckets.get_mut(&norm_key) {
                        if display.chars().count() < existing_label.chars().count() {
                            *existing_label = display;
                        }
                        map.entry(src_key.clone()).or_insert_with(|| cat.id.clone());
                    } else {
                        let mut map = BTreeMap::new();
                        map.insert(src_key.clone(), cat.id.clone());
                        sub_order.push(norm_key.clone());
                        sub_buckets.insert(norm_key, (display, map));
                    }
                }
            }
        }

        if primary_map.is_empty() {
            continue;
        }

        let children: Vec<CatalogSubNode> = sub_order
            .into_iter()
            .filter_map(|key| {
                sub_buckets
                    .remove(&key)
                    .map(|(label, source_categories)| CatalogSubNode {
                        id: format!("sub:{}:{key}", video_category_kind_code(kind)),
                        label,
                        source_categories,
                    })
            })
            .collect();

        primaries.push(CatalogPrimaryNode {
            id: format!("kind:{}", video_category_kind_code(kind)),
            label: video_category_kind_code(kind).to_owned(),
            kind: Some(kind),
            source_categories: primary_map,
            children,
        });
    }

    // 合并各源声明支持的服务端筛选器能力
    let mut regions = Vec::new();
    let mut region_seen = BTreeSet::new();
    let mut years = Vec::new();
    let mut year_seen = BTreeSet::new();
    let mut sorts: Vec<VideoSortOption> = Vec::new();
    let mut sort_seen = BTreeSet::new();

    for meta in metas {
        let Some(f) = &meta.filters else { continue };
        for r in &f.regions {
            if region_seen.insert(r.clone()) {
                regions.push(r.clone());
            }
        }
        for y in &f.years {
            if year_seen.insert(y.clone()) {
                years.push(y.clone());
            }
        }
        for s in &f.sorts {
            if sort_seen.insert(s.id.clone()) {
                sorts.push(s.clone());
            }
        }
    }

    let merged_filters = VideoCatalogFilters {
        regions,
        years,
        sorts,
    };

    VideoCatalogTree {
        single_source_name: None,
        primaries,
        filters: (!merged_filters.is_empty()).then_some(merged_filters),
    }
}

/// 从 `VideoDetail` 集合中提取去重后的全部分集标识（用于追更增量比对）。
pub fn collect_episode_names_from_detail(detail: &VideoDetail) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in &detail.lines {
        for ep in &line.episodes {
            let key = ep.name.trim().to_owned();
            if !key.is_empty() && seen.insert(key.clone()) {
                out.push(key);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_src(inst: &str, work_id: &str, latency_ms: Option<i64>) -> WorkSourceRef {
        WorkSourceRef {
            plugin_id: "vod-adapter".to_owned(),
            instance_id: inst.to_owned(),
            instance_name: format!("源-{inst}"),
            work_id: work_id.to_owned(),
            latency_ms,
            circuit_open: false,
        }
    }

    fn mk_work(id: &str, title: &str, year: Option<u32>, tmdb: Option<&str>) -> VideoWork {
        VideoWork {
            id: id.to_owned(),
            title: title.to_owned(),
            year,
            kind: "series".to_owned(),
            region: None,
            language: None,
            poster: None,
            summary: None,
            episodes_total: Some(8),
            rating: None,
            update_badge: None,
            identities: tmdb.map(|t| VideoIdentities {
                tmdb: Some(t.to_owned()),
                douban: None,
                imdb: None,
            }),
        }
    }

    #[test]
    fn batch_import_parses_lines_and_json_and_normalizes_urls() {
        let lines =
            "\n# comment\nhttps://A.Example.org:443/api/\n站点B | http://b.example.org:80/v1/\n";
        let parsed = parse_batch_import_input(lines, BatchImportFormat::Auto, None).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].normalized_url.as_deref(),
            Some("https://a.example.org/api")
        );
        assert_eq!(parsed[1].explicit_name.as_deref(), Some("站点B"));
        assert_eq!(
            parsed[1].normalized_url.as_deref(),
            Some("http://b.example.org/v1")
        );

        let json_raw = r#"[
            "https://c.example.org/api/",
            {"api": "https://d.example.org/api", "name": "D 站", "adult": true}
        ]"#;
        let parsed_json =
            parse_batch_import_input(json_raw, BatchImportFormat::Auto, None).unwrap();
        assert_eq!(parsed_json.len(), 2);
        assert!(!parsed_json[0].is_adult);
        assert!(parsed_json[1].is_adult);
        assert_eq!(parsed_json[1].explicit_name.as_deref(), Some("D 站"));
    }

    #[test]
    fn video_works_merge_by_strong_id_fuzzy_title_and_respect_split() {
        let s1 = mk_src("i1", "w1", Some(90));
        let s2 = mk_src("i2", "w2", Some(40));
        let s3 = mk_src("i3", "w3", Some(60));
        let s4 = mk_src("i4", "w4", Some(70));

        let entries = vec![
            (
                s1.clone(),
                mk_work("w1", "星际信标", Some(2026), Some("284910")),
            ),
            (
                s2.clone(),
                mk_work("w2", "星際信標", Some(2026), Some("284910")),
            ),
            (s3.clone(), mk_work("w3", "深空日蚀", Some(2025), None)),
            (s4.clone(), mk_work("w4", "深空·日蚀", Some(2025), None)),
        ];

        let merged = merge_video_works(entries.clone(), &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].merge_key, "tmdb:284910");
        assert!(!merged[0].is_fuzzy_match);
        assert_eq!(merged[0].sources.len(), 2);
        assert_eq!(merged[0].sources[0].instance_id, "i2"); // 延迟更低排前面

        assert!(merged[1].is_fuzzy_match);
        assert_eq!(merged[1].sources.len(), 2);

        // 手动拆开 s4 后不再合并
        let splits = BTreeSet::from([s4.split_key()]);
        let merged_split = merge_video_works(entries, &splits, &BTreeSet::new());
        assert_eq!(merged_split.len(), 3);
        assert!(merged_split.iter().any(|w| w.is_split));
    }

    #[test]
    fn torrent_hits_deduplicate_by_hex_and_base32_infohash() {
        let h_hex = "0000000000000000000000000000000000000000";
        let h_b32 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let hit1 = TorrentSourceHit {
            plugin_id: "bt-1".to_owned(),
            instance_id: Some("t1".to_owned()),
            instance_name: "节点 1".to_owned(),
            latency_ms: Some(50),
            seeders: 120,
            leechers: 10,
        };
        let hit2 = TorrentSourceHit {
            plugin_id: "bt-1".to_owned(),
            instance_id: Some("t2".to_owned()),
            instance_name: "节点 2".to_owned(),
            latency_ms: Some(80),
            seeders: 260,
            leechers: 22,
        };
        let item1 = TorrentSearchItem {
            name: "Sintel 4K Remux".to_owned(),
            infohash: h_hex.to_owned(),
            size: 10_000,
            seeders: 120,
            leechers: 10,
            files_count: Some(2),
            published_at: None,
            category: None,
            magnet: Some(format!("magnet:?xt=urn:btih:{h_hex}&secret_token=leak")),
        };
        let item2 = TorrentSearchItem {
            name: "Sintel 4K Remux".to_owned(),
            infohash: h_b32.to_owned(),
            size: 10_000,
            seeders: 260,
            leechers: 22,
            files_count: None,
            published_at: None,
            category: None,
            magnet: None,
        };

        let merged = merge_torrent_hits(vec![(hit1, item1), (hit2, item2)]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].infohash, h_hex);
        assert_eq!(merged[0].hit_sources.len(), 2);
        assert_eq!(merged[0].seeders, 260);
        assert_eq!(merged[0].leechers, 22);
        assert!(!merged[0].magnet_uri.contains("secret_token"));
    }

    #[test]
    fn redact_instance_fields_masks_secrets_and_url_userinfo() {
        let mut fields = BTreeMap::new();
        fields.insert(
            "api".to_owned(),
            serde_json::json!("https://user:pass@vod.example.org/api?apikey=123"),
        );
        fields.insert("api_key".to_owned(), serde_json::json!("super-secret"));
        let redacted = redact_instance_fields(&fields, None);
        assert_eq!(
            redacted.get("api_key").map(String::as_str),
            Some("<redacted>")
        );
        let api = redacted.get("api").unwrap();
        assert!(!api.contains("pass"));
        assert!(!api.contains("apikey"));
    }

    #[test]
    fn batch_import_supports_space_delimited_name_and_url() {
        let lines = "极光二号镜像 https://mirror2.example.org/api.php/provide/vod/\n北极星动漫源\thttps://polaris.example.org/v1/vod";
        let parsed = parse_batch_import_input(lines, BatchImportFormat::Auto, None).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].explicit_name.as_deref(), Some("极光二号镜像"));
        assert_eq!(
            parsed[0].normalized_url.as_deref(),
            Some("https://mirror2.example.org/api.php/provide/vod")
        );
        assert_eq!(parsed[1].explicit_name.as_deref(), Some("北极星动漫源"));
    }

    #[test]
    fn catalog_tree_dynamically_unions_kinds_merges_subs_and_hides_unsupported_filters() {
        let maccms_meta = InstanceCatalogMeta {
            plugin_id: "vod-api".to_owned(),
            instance_id: Some("inst-cms".to_owned()),
            source_name: "星河采集源".to_owned(),
            categories: vec![
                VideoCategory {
                    id: "1".to_owned(),
                    label: "电影".to_owned(),
                    kind: VideoCategoryKind::Movie,
                    parent_id: None,
                    children: Vec::new(),
                },
                VideoCategory {
                    id: "6".to_owned(),
                    label: "科幻片".to_owned(),
                    kind: VideoCategoryKind::Movie,
                    parent_id: None,
                    children: Vec::new(),
                },
                VideoCategory {
                    id: "4".to_owned(),
                    label: "动漫".to_owned(),
                    kind: VideoCategoryKind::Anime,
                    parent_id: None,
                    children: Vec::new(),
                },
            ],
            filters: None,
        };
        let rich_meta = InstanceCatalogMeta {
            plugin_id: "vod-api".to_owned(),
            instance_id: Some("inst-rich".to_owned()),
            source_name: "极光 4K 片源".to_owned(),
            categories: vec![VideoCategory {
                id: "m".to_owned(),
                label: "电影".to_owned(),
                kind: VideoCategoryKind::Movie,
                parent_id: None,
                children: vec![
                    VideoSubCategory {
                        id: "m-sf".to_owned(),
                        label: "科幻".to_owned(),
                    },
                    VideoSubCategory {
                        id: "m-act".to_owned(),
                        label: "动作".to_owned(),
                    },
                ],
            }],
            filters: Some(VideoCatalogFilters {
                regions: vec!["美国".to_owned(), "日本".to_owned()],
                years: vec!["2026".to_owned(), "2025".to_owned()],
                sorts: vec![VideoSortOption {
                    id: "latest".to_owned(),
                    label: "最新更新".to_owned(),
                }],
            }),
        };

        // 1. 切到标准 MacCMS 单源：扁平的“电影+科幻片”自动组为两级，“动漫”无子类自动单级，且无 filters -> None
        let cms_tree =
            build_catalog_tree(&[maccms_meta.clone(), rich_meta.clone()], Some("inst-cms"));
        assert_eq!(cms_tree.single_source_name.as_deref(), Some("星河采集源"));
        assert!(cms_tree.filters.is_none());
        assert_eq!(cms_tree.primaries.len(), 3); // 全部, 电影, 动漫
        assert_eq!(cms_tree.primaries[1].children.len(), 1);
        assert_eq!(cms_tree.primaries[1].children[0].label, "科幻片");
        assert!(cms_tree.primaries[2].children.is_empty());

        // 2. 全部片源聚合模式：只出现真实存在的 movie + anime；“科幻片”与“科幻”按规范化名归并为“科幻”并精确扇出两源各自 ID
        let all_tree = build_catalog_tree(&[maccms_meta, rich_meta], None);
        assert!(all_tree.single_source_name.is_none());
        assert!(all_tree.primaries[0].children.is_empty()); // 「全部」下无静态假专题词
        assert_eq!(all_tree.primaries.len(), 3); // 全部, movie, anime
        let movie = &all_tree.primaries[1];
        let scifi = movie.children.iter().find(|c| c.label == "科幻").unwrap();
        assert_eq!(
            scifi
                .source_categories
                .get("vod-api::inst-cms")
                .map(String::as_str),
            Some("6")
        );
        assert_eq!(
            scifi
                .source_categories
                .get("vod-api::inst-rich")
                .map(String::as_str),
            Some("m-sf")
        );
        let action = movie.children.iter().find(|c| c.label == "动作").unwrap();
        assert_eq!(action.source_categories.len(), 1);
        assert!(all_tree.filters.is_some());
    }

    #[test]
    fn normalize_instance_categories_handles_deep_and_cyclic_parent_ids() {
        let deep = vec![
            VideoCategory {
                id: "1".to_owned(),
                label: "电影".to_owned(),
                kind: VideoCategoryKind::Movie,
                parent_id: None,
                children: Vec::new(),
            },
            VideoCategory {
                id: "2".to_owned(),
                label: "动作".to_owned(),
                kind: VideoCategoryKind::Movie,
                parent_id: Some("1".to_owned()),
                children: Vec::new(),
            },
            VideoCategory {
                id: "3".to_owned(),
                label: "枪战".to_owned(),
                kind: VideoCategoryKind::Movie,
                parent_id: Some("2".to_owned()),
                children: Vec::new(),
            },
        ];
        let norm_deep = normalize_instance_categories(&deep);
        assert_eq!(norm_deep.len(), 1);
        let child_ids: Vec<&str> = norm_deep[0]
            .children
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(child_ids, vec!["2", "3"]);

        let cyclic = vec![
            VideoCategory {
                id: "a".to_owned(),
                label: "分类 A".to_owned(),
                kind: VideoCategoryKind::Movie,
                parent_id: Some("b".to_owned()),
                children: Vec::new(),
            },
            VideoCategory {
                id: "b".to_owned(),
                label: "分类 B".to_owned(),
                kind: VideoCategoryKind::Series,
                parent_id: Some("a".to_owned()),
                children: Vec::new(),
            },
        ];
        let norm_cyclic = normalize_instance_categories(&cyclic);
        assert_eq!(norm_cyclic.len(), 2);
    }

    #[test]
    fn search_relevance_sort_and_poster_upgrade_are_deterministic() {
        let mk_src = |id: &str| WorkSourceRef {
            plugin_id: "vod".to_owned(),
            instance_id: id.to_owned(),
            instance_name: format!("源 {id}"),
            work_id: format!("w-{id}"),
            latency_ms: Some(120),
            circuit_open: false,
        };
        let mk_work = |id: &str, title: &str, kind: &str, poster: Option<&str>| VideoWork {
            id: id.to_owned(),
            title: title.to_owned(),
            year: Some(2025),
            kind: kind.to_owned(),
            region: None,
            language: None,
            poster: poster.map(str::to_owned),
            summary: None,
            episodes_total: None,
            rating: None,
            update_badge: None,
            identities: None,
        };

        let entries = vec![
            (
                mk_src("s1"),
                mk_work(
                    "1",
                    "超时空沙丘冒险",
                    "other",
                    Some("http://cdn.example.org/a.jpg"),
                ),
            ),
            (
                mk_src("s1"),
                mk_work("2", "沙丘", "other", Some("http://cdn.example.org/b.jpg")),
            ),
            (
                mk_src("s2"),
                mk_work("2", "沙丘", "科幻片", Some("https://cdn.example.org/b.jpg")),
            ),
            (mk_src("s1"), mk_work("3", "沙丘：第二部", "科幻片", None)),
            (
                mk_src("s2"),
                mk_work("4", "沙丘：第二部特别加长典藏版", "科幻片", None),
            ),
        ];
        let mut merged = merge_video_works(entries, &BTreeSet::new(), &BTreeSet::new());
        sort_video_works_by_relevance(&mut merged, "沙丘");
        let ordered_titles: Vec<&str> = merged.iter().map(|w| w.title.as_str()).collect();
        assert_eq!(
            ordered_titles,
            vec![
                "沙丘",
                "沙丘：第二部",
                "沙丘：第二部特别加长典藏版",
                "超时空沙丘冒险"
            ]
        );
        // 合并时应优先保留 https:// 封面与更具体的源站分类名（而非退化为 other）
        assert_eq!(
            merged[0].poster.as_deref(),
            Some("https://cdn.example.org/b.jpg")
        );
        assert_eq!(merged[0].kind, "科幻片");
        assert_eq!(merged[0].sources.len(), 2);
    }
}
