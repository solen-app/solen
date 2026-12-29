//! 影视（`provides.video`）与磁力（`provides.torrent`）同构多源实例、跨源合并、
//! 线路故障切换、追更、`infohash` 去重、搜索历史与隔离收藏的纯领域类型与算法（无 GUI 依赖）。

use std::collections::{BTreeMap, BTreeSet};

use hs_m3u8_core::Url;
use serde::{Deserialize, Serialize};
use solen_plugin::{
    InstanceCallPayload, InstancesSpec, TorrentFileEntry, TorrentSearchItem, UiField, VideoDetail,
    VideoIdentities, VideoLine, VideoResolveKind, VideoWork, normalize_infohash,
};

/// 跨源并发请求单实例默认超时时长（毫秒）。
pub const DEFAULT_INSTANCE_TIMEOUT_MS: u64 = 3_500;
/// 连续失败达到此次数后进入短期熔断冷却。
pub const CIRCUIT_FAILURE_THRESHOLD: u32 = 2;
/// 熔断冷却持续时长（毫秒，默认 60 秒）。
pub const CIRCUIT_COOLDOWN_MS: i64 = 60_000;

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

/// `video.browse` 跨源并发聚合结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoBrowseResult {
    pub works: Vec<MergedVideoWork>,
    pub statuses: Vec<SourceQueryStatus>,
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

/// 剥离跨源视频解析返回中的敏感凭据头（Cookie / Authorization / API Key 等），仅保留必要防盗链头。
pub fn sanitize_video_resolve_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| !is_sensitive_field_key(k))
        .cloned()
        .collect()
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
    let kind_part = work.kind.trim().to_ascii_lowercase();
    (
        format!("fuzzy:{norm_title}:{year_part}:{kind_part}"),
        true,
        false,
    )
}

/// 将来自多个影视实例的作品按强身份（TMDB/IMDb/豆瓣）或弱身份（名称+年份+类型）跨源合并，
/// 并尊重用户已持久化的拆开集合 `split_keys` 与追更集合 `followed_keys`。
pub fn merge_video_works(
    entries: Vec<(WorkSourceRef, VideoWork)>,
    split_keys: &BTreeSet<String>,
    followed_keys: &BTreeSet<String>,
) -> Vec<MergedVideoWork> {
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, MergedVideoWork> = BTreeMap::new();

    for (source, work) in entries {
        let (merge_key, is_fuzzy, is_split) = compute_work_merge_key(&source, &work, split_keys);
        if let Some(existing) = map.get_mut(&merge_key) {
            if existing.poster.is_none() && work.poster.is_some() {
                existing.poster = work.poster;
            }
            if existing.summary.is_none() && work.summary.is_some() {
                existing.summary = work.summary;
            }
            if existing.region.is_none() && work.region.is_some() {
                existing.region = work.region;
            }
            if existing.language.is_none() && work.language.is_some() {
                existing.language = work.language;
            }
            if existing.rating.is_none() && work.rating.is_some() {
                existing.rating = work.rating;
            }
            if existing.update_badge.is_none() && work.update_badge.is_some() {
                existing.update_badge = work.update_badge;
            }
            if let Some(ep) = work.episodes_total {
                existing.episodes_total =
                    Some(existing.episodes_total.map_or(ep, |cur| cur.max(ep)));
            }
            if let Some(ids) = work.identities {
                if existing.identities.tmdb.is_none() {
                    existing.identities.tmdb = ids.tmdb;
                }
                if existing.identities.douban.is_none() {
                    existing.identities.douban = ids.douban;
                }
                if existing.identities.imdb.is_none() {
                    existing.identities.imdb = ids.imdb;
                }
            }
            let dup_source = existing.sources.iter().any(|s| {
                s.plugin_id == source.plugin_id
                    && s.instance_id == source.instance_id
                    && s.work_id == source.work_id
            });
            if !dup_source {
                existing.sources.push(source);
            }
        } else {
            let is_following = followed_keys.contains(&merge_key);
            order.push(merge_key.clone());
            map.insert(
                merge_key.clone(),
                MergedVideoWork {
                    merge_key,
                    title: work.title,
                    year: work.year,
                    kind: work.kind,
                    region: work.region,
                    language: work.language,
                    poster: work.poster,
                    summary: work.summary,
                    episodes_total: work.episodes_total,
                    rating: work.rating,
                    update_badge: work.update_badge,
                    identities: work.identities.unwrap_or_default(),
                    is_fuzzy_match: is_fuzzy,
                    is_split,
                    is_following,
                    sources: vec![source],
                },
            );
        }
    }

    let mut out = Vec::with_capacity(order.len());
    for key in order {
        if let Some(mut item) = map.remove(&key) {
            item.sources.sort_by_key(|s| {
                (
                    s.circuit_open,
                    s.latency_ms.unwrap_or(i64::MAX),
                    s.instance_name.clone(),
                )
            });
            // 仅当存在 >= 2 个来源时弱身份才需要标注「可能是同一部」
            if item.sources.len() < 2 {
                item.is_fuzzy_match = false;
            }
            out.push(item);
        }
    }
    out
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
}
