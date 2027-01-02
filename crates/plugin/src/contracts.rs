//! 插件协议第 3 版（`protocol: 3` + `provides`）全部契约的清单声明、版本协商与运行期类型校验。
//!
//! 覆盖 `claims`、`video`、`torrent`、`storage`、`generic`、`postprocess` 全部契约的清单声明、
//! 握手版本协商及运行期 RPC 强类型响应校验。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

use crate::manifest::{
    ClaimRule, HostPattern, ManifestError, Refuse, Translations, validate_identifier,
};
use crate::protocol::normalize_expected_checksum;
use crate::ui::{UiField, validate_account_id};

/// 契约当前主版本号（第 1 版）。
pub const CONTRACT_VERSION_1: u32 = 1;

/// `generic` 页 `header.description` 纯文本最大字符数。
pub const MAX_GENERIC_DESCRIPTION_CHARS: usize = 600;
/// `generic` 页 `tabs.options` 最大条目数。
pub const MAX_GENERIC_TABS: usize = 12;
/// `generic` 页 `filters` 最大个数。
pub const MAX_GENERIC_FILTERS: usize = 4;
/// `generic` 页 `columns` 最大列数。
pub const MAX_GENERIC_COLUMNS: usize = 3;
/// `generic` 条目 `badges` 最大个数。
pub const MAX_GENERIC_BADGES: usize = 3;
/// `generic` 单个 badge 最大字符数。
pub const MAX_GENERIC_BADGE_CHARS: usize = 12;
/// `generic` 的 `chips` 视图单条标题最大字符数（超出时宿主自动退回 `rows`）。
pub const MAX_GENERIC_CHIPS_TITLE_CHARS: usize = 6;
/// `storage` 与 `generic` 分页游标（`next` / `next_cursor`）最大 UTF-8 字节数。
pub const MAX_CURSOR_BYTES: usize = 256;
/// `generic` 清单中 `lists` 最大声明数。
pub const MAX_GENERIC_LISTS: usize = 16;
/// `postprocess` 清单中 `actions` 最大声明数。
pub const MAX_POSTPROCESS_ACTIONS: usize = 16;
/// `postprocess` 单个动作允许声明的最大参数项个数。
pub const MAX_POSTPROCESS_PARAMS: usize = 16;
/// `postprocess` 单个枚举参数最多允许的选项个数。
pub const MAX_POSTPROCESS_PARAM_OPTIONS: usize = 32;

/// 协议第 3 版插件契约种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractKind {
    Claims,
    Video,
    Torrent,
    Storage,
    Generic,
    Postprocess,
    Cloud,
}

impl ContractKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ContractKind::Claims => "claims",
            ContractKind::Video => "video",
            ContractKind::Torrent => "torrent",
            ContractKind::Storage => "storage",
            ContractKind::Generic => "generic",
            ContractKind::Postprocess => "postprocess",
            ContractKind::Cloud => "cloud",
        }
    }

    pub fn parse_known(raw: &str) -> Option<Self> {
        match raw {
            "claims" => Some(ContractKind::Claims),
            "video" => Some(ContractKind::Video),
            "torrent" => Some(ContractKind::Torrent),
            "storage" => Some(ContractKind::Storage),
            "generic" => Some(ContractKind::Generic),
            "postprocess" => Some(ContractKind::Postprocess),
            "cloud" => Some(ContractKind::Cloud),
            _ => None,
        }
    }

    /// 该契约是否在当前宿主版本已开放运行期 RPC 调度。
    pub fn is_runtime_open(self) -> bool {
        matches!(
            self,
            ContractKind::Claims
                | ContractKind::Video
                | ContractKind::Torrent
                | ContractKind::Storage
                | ContractKind::Generic
                | ContractKind::Postprocess
                | ContractKind::Cloud
        )
    }
}

impl fmt::Display for ContractKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 宿主默认支持的契约版本表（遵循当前版本 + 上一版本兼容原则；`video`/`torrent` 结构已冻结为第 1 版）。
pub fn default_supported_contracts() -> BTreeMap<ContractKind, Vec<u32>> {
    BTreeMap::from([
        (ContractKind::Claims, vec![CONTRACT_VERSION_1]),
        (ContractKind::Video, vec![CONTRACT_VERSION_1]),
        (ContractKind::Torrent, vec![CONTRACT_VERSION_1]),
        (ContractKind::Storage, vec![CONTRACT_VERSION_1]),
        (ContractKind::Generic, vec![CONTRACT_VERSION_1]),
        (ContractKind::Postprocess, vec![CONTRACT_VERSION_1]),
        (ContractKind::Cloud, vec![CONTRACT_VERSION_1]),
    ])
}

/// 宿主在 `hello` 握手中通告的已开放运行期契约版本表（`claims` / `video` / `torrent` / `storage` / `generic` / `postprocess` / `cloud`）。
pub fn runtime_hello_contracts() -> BTreeMap<&'static str, Vec<u32>> {
    BTreeMap::from([
        (ContractKind::Claims.as_str(), vec![CONTRACT_VERSION_1]),
        (ContractKind::Video.as_str(), vec![CONTRACT_VERSION_1]),
        (ContractKind::Torrent.as_str(), vec![CONTRACT_VERSION_1]),
        (ContractKind::Storage.as_str(), vec![CONTRACT_VERSION_1]),
        (ContractKind::Generic.as_str(), vec![CONTRACT_VERSION_1]),
        (ContractKind::Postprocess.as_str(), vec![CONTRACT_VERSION_1]),
        (ContractKind::Cloud.as_str(), vec![CONTRACT_VERSION_1]),
    ])
}

fn default_contract_version() -> u32 {
    CONTRACT_VERSION_1
}

fn default_true() -> bool {
    true
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

// ---------------------------------------------------------------------------
// 清单声明（plugin.json 中的 provides）
// ---------------------------------------------------------------------------

/// `plugin.json` 中协议第 3 版的 `provides` 契约能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidesSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims: Option<ClaimsContractSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoContractSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentContractSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageContractSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generic: Option<GenericContractSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postprocess: Option<PostprocessContractSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudContractSpec>,
}

impl ProvidesSpec {
    /// 是否未声明任何契约。
    pub fn is_empty(&self) -> bool {
        self.claims.is_none()
            && self.video.is_none()
            && self.torrent.is_none()
            && self.storage.is_none()
            && self.generic.is_none()
            && self.postprocess.is_none()
            && self.cloud.is_none()
    }

    /// 列出全部已声明契约及其版本号。
    pub fn declared_versions(&self) -> BTreeMap<ContractKind, u32> {
        let mut out = BTreeMap::new();
        if let Some(c) = &self.claims {
            out.insert(ContractKind::Claims, c.version);
        }
        if let Some(v) = &self.video {
            out.insert(ContractKind::Video, v.version);
        }
        if let Some(t) = &self.torrent {
            out.insert(ContractKind::Torrent, t.version);
        }
        if let Some(s) = &self.storage {
            out.insert(ContractKind::Storage, s.version);
        }
        if let Some(g) = &self.generic {
            out.insert(ContractKind::Generic, g.version);
        }
        if let Some(p) = &self.postprocess {
            out.insert(ContractKind::Postprocess, p.version);
        }
        if let Some(c) = &self.cloud {
            out.insert(ContractKind::Cloud, c.version);
        }
        out
    }

    /// 列出本版运行期已开放契约的声明版本号（用于 `hello` 握手协商核对）。
    pub fn runtime_declared_versions(&self) -> BTreeMap<ContractKind, u32> {
        self.declared_versions()
            .into_iter()
            .filter(|(kind, _)| kind.is_runtime_open())
            .collect()
    }

    /// 该插件是否应出现在「浏览」功能区中（声明了 `storage`，或声明了含列表/搜索能力的 `generic`）。
    pub fn contributes_places(&self) -> bool {
        self.storage.is_some()
            || self
                .generic
                .as_ref()
                .is_some_and(|generic| !generic.lists.is_empty() || generic.search.is_some())
    }

    /// 该插件是否声明了影视能力（`video`）。
    pub fn contributes_video(&self) -> bool {
        self.video.is_some()
    }

    /// 该插件是否声明了磁力索引能力（`torrent`）。
    pub fn contributes_torrent(&self) -> bool {
        self.torrent.is_some()
    }

    /// 该插件是否声明了后处理流水线能力（`postprocess`）。
    pub fn contributes_postprocess(&self) -> bool {
        self.postprocess
            .as_ref()
            .is_some_and(|p| !p.actions.is_empty())
    }

    /// 该插件是否声明了通用云离线能力（`cloud`）。
    pub fn contributes_cloud(&self) -> bool {
        self.cloud.as_ref().is_some_and(|c| !c.schemes.is_empty())
    }

    /// 该插件是否在 `video` 或 `torrent` 契约中声明了非空预置默认实例（`instances.presets`）。
    pub fn uses_instance_presets(&self) -> bool {
        let video_has = self
            .video
            .as_ref()
            .and_then(|v| v.instances.as_ref())
            .is_some_and(|inst| !inst.presets.is_empty());
        let torrent_has = self
            .torrent
            .as_ref()
            .and_then(|t| t.instances.as_ref())
            .is_some_and(|inst| !inst.presets.is_empty());
        video_has || torrent_has
    }

    /// 该插件是否声明了任何译文字段（供 `min_solen_version` 检查使用）。
    pub fn uses_i18n(&self) -> bool {
        let video_i18n = self
            .video
            .as_ref()
            .and_then(|v| v.instances.as_ref())
            .is_some_and(|inst| {
                inst.fields.iter().any(ui_field_uses_i18n)
                    || inst.presets.iter().any(|p| !p.name_i18n.is_empty())
            });
        let torrent_i18n = self
            .torrent
            .as_ref()
            .and_then(|t| t.instances.as_ref())
            .is_some_and(|inst| {
                inst.fields.iter().any(ui_field_uses_i18n)
                    || inst.presets.iter().any(|p| !p.name_i18n.is_empty())
            });
        let generic_i18n = self.generic.as_ref().is_some_and(|g| {
            g.lists.iter().any(|entry| !entry.title_i18n.is_empty())
                || g.search.as_ref().is_some_and(|s| {
                    s.filters.iter().any(|f| {
                        !f.label_i18n.is_empty()
                            || f.options.iter().any(|o| !o.label_i18n.is_empty())
                    })
                })
        });
        let postprocess_i18n = self
            .postprocess
            .as_ref()
            .is_some_and(PostprocessContractSpec::uses_i18n);
        video_i18n || torrent_i18n || generic_i18n || postprocess_i18n
    }

    /// 静态校验 `provides` 内部全部契约字段约束。
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.is_empty() {
            return Err(ManifestError(
                "provides 声明时至少须包含一份契约（claims / video / torrent / storage / generic / postprocess / cloud）"
                    .to_owned(),
            ));
        }
        if let Some(claims) = &self.claims {
            claims.validate()?;
        }
        if let Some(video) = &self.video {
            video.validate()?;
        }
        if let Some(torrent) = &self.torrent {
            torrent.validate()?;
        }
        if let Some(storage) = &self.storage {
            storage.validate()?;
        }
        if let Some(generic) = &self.generic {
            generic.validate()?;
        }
        if let Some(postprocess) = &self.postprocess {
            postprocess.validate()?;
        }
        if let Some(cloud) = &self.cloud {
            cloud.validate()?;
        }
        Ok(())
    }
}

fn ui_field_uses_i18n(field: &UiField) -> bool {
    match field {
        UiField::Text { label_i18n, .. }
        | UiField::Bool { label_i18n, .. }
        | UiField::Otp { label_i18n, .. }
        | UiField::Password { label_i18n, .. } => !label_i18n.is_empty(),
        UiField::Enum {
            label_i18n,
            options,
            ..
        } => !label_i18n.is_empty() || options.iter().any(|o| !o.label_i18n.is_empty()),
    }
}

/// `provides.claims`：网址认领与粘贴解析契约声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimsContractSpec {
    #[serde(default = "default_contract_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostPattern>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub any_host: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refuse: Option<Refuse>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ask: bool,
}

impl ClaimsContractSpec {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.claims.version 须为正整数".to_owned(),
            ));
        }
        if self.any_host {
            if !self.hosts.is_empty() {
                return Err(ManifestError(
                    "provides.claims 不能同时声明 any_host 与 hosts".to_owned(),
                ));
            }
            if self.patterns.is_empty() {
                return Err(ManifestError(
                    "provides.claims 声明 any_host 时必须提供非空 patterns".to_owned(),
                ));
            }
        } else if self.hosts.is_empty() {
            return Err(ManifestError("provides.claims 缺少 hosts".to_owned()));
        }
        for (idx, pattern) in self.patterns.iter().enumerate() {
            if pattern.is_empty() {
                return Err(ManifestError(format!(
                    "provides.claims.patterns[{}] 不能为空串",
                    idx
                )));
            }
            fancy_regex::Regex::new(pattern).map_err(|err| {
                ManifestError(format!(
                    "provides.claims.patterns[{idx}] 正则编译失败：{err}"
                ))
            })?;
        }
        Ok(())
    }

    /// 展开为标准 [`ClaimRule`] 列表，统一并入宿主 `ClaimIndex`。
    pub fn to_claim_rules(&self) -> Vec<ClaimRule> {
        if self.patterns.is_empty() {
            vec![ClaimRule {
                hosts: self.hosts.clone(),
                any_host: self.any_host,
                pattern: None,
                refuse: self.refuse,
                ask: self.ask,
            }]
        } else {
            self.patterns
                .iter()
                .map(|pattern| ClaimRule {
                    hosts: self.hosts.clone(),
                    any_host: self.any_host,
                    pattern: Some(pattern.clone()),
                    refuse: self.refuse,
                    ask: self.ask,
                })
                .collect()
        }
    }
}

/// 批量导入实例时的文本格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceImportMode {
    Lines,
    Json,
}

/// 插件声明的开箱即用预置默认实例。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstancePresetSpec {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub name_i18n: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub fields: BTreeMap<String, serde_json::Value>,
}

/// 多实例站点配置表单（复用 `UiField`，并兼容契约 3.1 节的 `"type": "toggle"` 与省略默认 `value` 写法）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstancesSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<InstanceImportMode>,
    #[serde(deserialize_with = "deserialize_instance_fields")]
    pub fields: Vec<UiField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<InstancePresetSpec>,
}

fn deserialize_instance_fields<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<UiField>, D::Error> {
    let raw_items = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut out = Vec::with_capacity(raw_items.len());
    for mut item in raw_items {
        if let Some(obj) = item.as_object_mut() {
            let field_type = obj
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            match field_type.as_deref() {
                Some("toggle") => {
                    obj.insert(
                        "type".to_owned(),
                        serde_json::Value::String("bool".to_owned()),
                    );
                    obj.entry("value".to_owned())
                        .or_insert(serde_json::Value::Bool(false));
                }
                Some("bool") => {
                    obj.entry("value".to_owned())
                        .or_insert(serde_json::Value::Bool(false));
                }
                Some("text") => {
                    obj.entry("value".to_owned())
                        .or_insert_with(|| serde_json::Value::String(String::new()));
                }
                Some("enum") => {
                    if !obj.contains_key("value")
                        && let Some(first_val) = obj
                            .get("options")
                            .and_then(serde_json::Value::as_array)
                            .and_then(|opts| opts.first())
                            .and_then(|opt| opt.get("value"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    {
                        obj.insert("value".to_owned(), serde_json::Value::String(first_val));
                    }
                }
                _ => {}
            }
        }
        let field: UiField = serde_json::from_value(item).map_err(serde::de::Error::custom)?;
        out.push(field);
    }
    Ok(out)
}

fn validate_instances_spec(instances: &InstancesSpec, path: &str) -> Result<(), ManifestError> {
    if instances.fields.is_empty() {
        return Err(ManifestError(format!("{path}.fields 不能为空")));
    }
    let mut field_by_key = BTreeMap::new();
    for field in &instances.fields {
        let key = field.key();
        validate_identifier(key, &format!("{path}.fields[].key"))?;
        if field_by_key.insert(key, field).is_some() {
            return Err(ManifestError(format!("{path}.fields 中 key 重复：{key}")));
        }
        if matches!(field, UiField::Otp { .. }) {
            return Err(ManifestError(format!("{path}.fields 不允许使用 otp 字段")));
        }
    }
    let mut preset_ids = BTreeSet::new();
    for (idx, preset) in instances.presets.iter().enumerate() {
        validate_identifier(&preset.id, &format!("{path}.presets[{idx}].id"))?;
        if !preset_ids.insert(preset.id.as_str()) {
            return Err(ManifestError(format!(
                "{path}.presets 中 id 重复：{}",
                preset.id
            )));
        }
        if preset.name.trim().is_empty()
            || preset.name.len() > 128
            || preset.name.chars().any(char::is_control)
        {
            return Err(ManifestError(format!(
                "{path}.presets[{idx}].name 须非空、不含控制字符且不超过 128 字节"
            )));
        }
        for (locale, text) in &preset.name_i18n {
            if locale.trim().is_empty()
                || text.trim().is_empty()
                || text.len() > 128
                || text.chars().any(char::is_control)
            {
                return Err(ManifestError(format!(
                    "{path}.presets[{idx}].name_i18n[{locale}] 须非空、不含控制字符且不超过 128 字节"
                )));
            }
        }
        for (fkey, fval) in &preset.fields {
            let Some(declared_field) = field_by_key.get(fkey.as_str()) else {
                return Err(ManifestError(format!(
                    "{path}.presets[{idx}].fields 包含未在 {path}.fields 中声明的键：{fkey}"
                )));
            };
            match declared_field {
                UiField::Password { .. } => {
                    let is_empty_pw = match fval {
                        serde_json::Value::Null => true,
                        serde_json::Value::String(s) => s.is_empty(),
                        _ => false,
                    };
                    if !is_empty_pw {
                        return Err(ManifestError(format!(
                            "{path}.presets[{idx}].fields.{fkey} 禁止为 password 字段提供非空预置值"
                        )));
                    }
                }
                UiField::Enum { options, .. } => {
                    let Some(s) = fval.as_str() else {
                        return Err(ManifestError(format!(
                            "{path}.presets[{idx}].fields.{fkey} 须为字符串枚举值"
                        )));
                    };
                    if !options.iter().any(|opt| opt.value == s) {
                        return Err(ManifestError(format!(
                            "{path}.presets[{idx}].fields.{fkey} 的预置值 {s:?} 不在声明的 enum options 中"
                        )));
                    }
                }
                UiField::Text { .. } => {
                    if !fval.is_string() {
                        return Err(ManifestError(format!(
                            "{path}.presets[{idx}].fields.{fkey} 须为字符串"
                        )));
                    }
                }
                UiField::Bool { .. } => {
                    if !fval.is_boolean() {
                        return Err(ManifestError(format!(
                            "{path}.presets[{idx}].fields.{fkey} 须为布尔值"
                        )));
                    }
                }
                UiField::Otp { .. } => {}
            }
        }
    }
    Ok(())
}

/// `provides.video`：影视契约声明（支持同构多源实例管理与批量导入）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoContractSpec {
    pub version: u32,
    #[serde(default)]
    pub search: bool,
    #[serde(default)]
    pub browse: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<InstancesSpec>,
}

impl VideoContractSpec {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.video.version 须为正整数".to_owned(),
            ));
        }
        if let Some(instances) = &self.instances {
            validate_instances_spec(instances, "provides.video.instances")?;
        }
        Ok(())
    }
}

/// `provides.torrent`：磁力与种子搜索契约声明（与 `video` 100% 同构支持多源实例管理与批量导入）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentContractSpec {
    pub version: u32,
    #[serde(default = "default_true")]
    pub search: bool,
    #[serde(default)]
    pub files: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<InstancesSpec>,
}

impl TorrentContractSpec {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.torrent.version 须为正整数".to_owned(),
            ));
        }
        if let Some(instances) = &self.instances {
            validate_instances_spec(instances, "provides.torrent.instances")?;
        }
        Ok(())
    }
}

/// `provides.storage`：位置与存储源契约声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageContractSpec {
    pub version: u32,
    #[serde(default)]
    pub accounts: bool,
}

impl StorageContractSpec {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.storage.version 须为正整数".to_owned(),
            ));
        }
        Ok(())
    }
}

/// `generic` 筛选器的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenericFilterKind {
    Select,
    Multi,
    Toggle,
}

/// `generic` 筛选器的单个候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericFilterOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub label_i18n: Translations,
}

/// `generic` 清单与页面共用的筛选器定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericFilter {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub label_i18n: Translations,
    #[serde(rename = "type")]
    pub kind: GenericFilterKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<GenericFilterOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
}

impl GenericFilter {
    pub fn validate(&self, context: &str) -> Result<(), String> {
        validate_identifier(&self.id, &format!("{context}.id")).map_err(|e| e.0)?;
        validate_single_line(&self.label, &format!("{context}.label"), 64)?;
        match self.kind {
            GenericFilterKind::Toggle => {
                if !self.options.is_empty() {
                    return Err(format!("{context} 为 toggle 类型时不允许携带 options"));
                }
                if let Some(val) = &self.value
                    && !val.is_boolean()
                {
                    return Err(format!("{context} 为 toggle 类型时 value 须为布尔值"));
                }
            }
            GenericFilterKind::Select | GenericFilterKind::Multi => {
                if self.options.is_empty() {
                    return Err(format!("{context} 缺少非空 options"));
                }
                let mut seen = BTreeSet::new();
                for opt in &self.options {
                    validate_single_line(&opt.id, &format!("{context}.options[].id"), 128)?;
                    validate_single_line(&opt.label, &format!("{context}.options[].label"), 64)?;
                    if !seen.insert(opt.id.as_str()) {
                        return Err(format!("{context}.options 中 id 重复：{}", opt.id));
                    }
                }
                if let Some(val) = &self.value {
                    match self.kind {
                        GenericFilterKind::Select => {
                            let Some(s) = val.as_str() else {
                                return Err(format!("{context} 为 select 类型时 value 须为字符串"));
                            };
                            if !s.is_empty() && !seen.contains(s) {
                                return Err(format!("{context} 的选中值 {s:?} 不在 options 中"));
                            }
                        }
                        GenericFilterKind::Multi => {
                            let Some(arr) = val.as_array() else {
                                return Err(format!(
                                    "{context} 为 multi 类型时 value 须为字符串数组"
                                ));
                            };
                            for item in arr {
                                let Some(s) = item.as_str() else {
                                    return Err(format!("{context} 的 multi value 元素须为字符串"));
                                };
                                if !seen.contains(s) {
                                    return Err(format!(
                                        "{context} 的选中值 {s:?} 不在 options 中"
                                    ));
                                }
                            }
                        }
                        GenericFilterKind::Toggle => {}
                    }
                }
            }
        }
        Ok(())
    }
}

/// `provides.generic.search` 能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericSearchSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<GenericFilter>,
}

/// `provides.generic.lists[]` 账户列表入口声明（出现在位置左栏「账户」下）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericListEntry {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub title_i18n: Translations,
    #[serde(default, skip_serializing_if = "is_false")]
    pub requires_account: bool,
}

/// `provides.generic`：通用列表与搜索契约声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericContractSpec {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<GenericSearchSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lists: Vec<GenericListEntry>,
}

impl GenericContractSpec {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.generic.version 须为正整数".to_owned(),
            ));
        }
        if self.lists.len() > MAX_GENERIC_LISTS {
            return Err(ManifestError(format!(
                "provides.generic.lists 最多允许 {MAX_GENERIC_LISTS} 项，当前为 {} 项",
                self.lists.len()
            )));
        }
        let mut list_ids = BTreeSet::new();
        for entry in &self.lists {
            validate_identifier(&entry.id, "provides.generic.lists[].id")?;
            if !list_ids.insert(entry.id.as_str()) {
                return Err(ManifestError(format!(
                    "provides.generic.lists 中 id 重复：{}",
                    entry.id
                )));
            }
            validate_single_line(&entry.title, "provides.generic.lists[].title", 64)
                .map_err(ManifestError)?;
        }
        if let Some(search) = &self.search {
            if search.filters.len() > MAX_GENERIC_FILTERS {
                return Err(ManifestError(format!(
                    "provides.generic.search.filters 最多允许 {MAX_GENERIC_FILTERS} 项"
                )));
            }
            let mut filter_ids = BTreeSet::new();
            for filter in &search.filters {
                filter
                    .validate("provides.generic.search.filters")
                    .map_err(ManifestError)?;
                if !filter_ids.insert(filter.id.as_str()) {
                    return Err(ManifestError(format!(
                        "provides.generic.search.filters 中 id 重复：{}",
                        filter.id
                    )));
                }
            }
        }
        Ok(())
    }
}

/// 有限浮点数包装器（拒绝 `NaN` / `Infinity`，实现 `Eq` 以保持清单结构可精确比较）。
#[derive(Debug, Clone, Copy)]
pub struct FiniteF64(f64);

impl FiniteF64 {
    pub fn new(value: f64) -> Result<Self, String> {
        if value.is_finite() {
            Ok(Self(if value == 0.0 { 0.0 } else { value }))
        } else {
            Err("浮点参数必须为有限数值".to_owned())
        }
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl PartialEq for FiniteF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for FiniteF64 {}

impl Serialize for FiniteF64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0)
    }
}

impl<'de> Deserialize<'de> for FiniteF64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        FiniteF64::new(value).map_err(serde::de::Error::custom)
    }
}

/// 后处理步骤适用的输入媒体分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostprocessMediaKind {
    Video,
    Audio,
    Subtitle,
    Any,
}

fn default_postprocess_input_kinds() -> Vec<PostprocessMediaKind> {
    vec![PostprocessMediaKind::Video]
}

/// 后处理步骤中 `select` 参数的单个候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostprocessParamOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub label_i18n: Translations,
}

/// 后处理步骤声明的通用参数字段（宿主界面据此动态渲染步骤参数检查器）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PostprocessParamSpec {
    Select {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        options: Vec<PostprocessParamOption>,
        default: String,
    },
    Bool {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(default)]
        default: bool,
    },
    Int {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        default: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<i64>,
    },
    Float {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        default: FiniteF64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<FiniteF64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<FiniteF64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<FiniteF64>,
    },
    String {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(default)]
        default: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        placeholder_i18n: Translations,
    },
}

impl PostprocessParamSpec {
    pub fn key(&self) -> &str {
        match self {
            PostprocessParamSpec::Select { key, .. }
            | PostprocessParamSpec::Bool { key, .. }
            | PostprocessParamSpec::Int { key, .. }
            | PostprocessParamSpec::Float { key, .. }
            | PostprocessParamSpec::String { key, .. } => key,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            PostprocessParamSpec::Select { label, .. }
            | PostprocessParamSpec::Bool { label, .. }
            | PostprocessParamSpec::Int { label, .. }
            | PostprocessParamSpec::Float { label, .. }
            | PostprocessParamSpec::String { label, .. } => label,
        }
    }

    pub fn label_i18n(&self) -> &Translations {
        match self {
            PostprocessParamSpec::Select { label_i18n, .. }
            | PostprocessParamSpec::Bool { label_i18n, .. }
            | PostprocessParamSpec::Int { label_i18n, .. }
            | PostprocessParamSpec::Float { label_i18n, .. }
            | PostprocessParamSpec::String { label_i18n, .. } => label_i18n,
        }
    }

    pub fn default_json(&self) -> serde_json::Value {
        match self {
            PostprocessParamSpec::Select { default, .. } => {
                serde_json::Value::String(default.clone())
            }
            PostprocessParamSpec::Bool { default, .. } => serde_json::Value::Bool(*default),
            PostprocessParamSpec::Int { default, .. } => serde_json::Value::from(*default),
            PostprocessParamSpec::Float { default, .. } => serde_json::json!(default.get()),
            PostprocessParamSpec::String { default, .. } => {
                serde_json::Value::String(default.clone())
            }
        }
    }

    fn uses_i18n(&self) -> bool {
        match self {
            PostprocessParamSpec::Select {
                label_i18n,
                options,
                ..
            } => !label_i18n.is_empty() || options.iter().any(|o| !o.label_i18n.is_empty()),
            PostprocessParamSpec::Bool { label_i18n, .. }
            | PostprocessParamSpec::Int { label_i18n, .. }
            | PostprocessParamSpec::Float { label_i18n, .. } => !label_i18n.is_empty(),
            PostprocessParamSpec::String {
                label_i18n,
                placeholder_i18n,
                ..
            } => !label_i18n.is_empty() || !placeholder_i18n.is_empty(),
        }
    }

    fn validate(&self, context: &str) -> Result<(), ManifestError> {
        validate_identifier(self.key(), &format!("{context}.key"))?;
        validate_single_line(self.label(), &format!("{context}.label"), 64)
            .map_err(ManifestError)?;
        match self {
            PostprocessParamSpec::Select {
                options, default, ..
            } => {
                if options.is_empty() || options.len() > MAX_POSTPROCESS_PARAM_OPTIONS {
                    return Err(ManifestError(format!(
                        "{context}.options 须包含 1–{MAX_POSTPROCESS_PARAM_OPTIONS} 项"
                    )));
                }
                let mut seen = BTreeSet::new();
                for opt in options {
                    validate_single_line(&opt.value, &format!("{context}.options[].value"), 128)
                        .map_err(ManifestError)?;
                    validate_single_line(&opt.label, &format!("{context}.options[].label"), 64)
                        .map_err(ManifestError)?;
                    if !seen.insert(opt.value.as_str()) {
                        return Err(ManifestError(format!(
                            "{context}.options 中 value 重复：{}",
                            opt.value
                        )));
                    }
                }
                if !seen.contains(default.as_str()) {
                    return Err(ManifestError(format!(
                        "{context}.default ({default:?}) 不在 options 中"
                    )));
                }
            }
            PostprocessParamSpec::Bool { .. } => {}
            PostprocessParamSpec::Int {
                default,
                min,
                max,
                step,
                ..
            } => {
                if let (Some(lo), Some(hi)) = (min, max)
                    && lo > hi
                {
                    return Err(ManifestError(format!("{context} 的 min 不能大于 max")));
                }
                if let Some(lo) = min
                    && default < lo
                {
                    return Err(ManifestError(format!("{context} 的 default 小于 min")));
                }
                if let Some(hi) = max
                    && default > hi
                {
                    return Err(ManifestError(format!("{context} 的 default 大于 max")));
                }
                if let Some(st) = step
                    && *st <= 0
                {
                    return Err(ManifestError(format!("{context} 的 step 须为正整数")));
                }
            }
            PostprocessParamSpec::Float {
                default,
                min,
                max,
                step,
                ..
            } => {
                if let (Some(lo), Some(hi)) = (min, max)
                    && lo.get() > hi.get()
                {
                    return Err(ManifestError(format!("{context} 的 min 不能大于 max")));
                }
                if let Some(lo) = min
                    && default.get() < lo.get()
                {
                    return Err(ManifestError(format!("{context} 的 default 小于 min")));
                }
                if let Some(hi) = max
                    && default.get() > hi.get()
                {
                    return Err(ManifestError(format!("{context} 的 default 大于 max")));
                }
                if let Some(st) = step
                    && st.get() <= 0.0
                {
                    return Err(ManifestError(format!("{context} 的 step 须大于 0")));
                }
            }
            PostprocessParamSpec::String {
                default,
                placeholder,
                ..
            } => {
                if default.len() > 512 || default.chars().any(char::is_control) {
                    return Err(ManifestError(format!(
                        "{context}.default 不能含控制字符且不超过 512 字节"
                    )));
                }
                if let Some(ph) = placeholder {
                    validate_single_line(ph, &format!("{context}.placeholder"), 128)
                        .map_err(ManifestError)?;
                }
            }
        }
        Ok(())
    }

    fn validate_value(&self, value: &serde_json::Value) -> Result<serde_json::Value, String> {
        let key = self.key();
        match self {
            PostprocessParamSpec::Select { options, .. } => {
                let Some(s) = value.as_str() else {
                    return Err(format!("参数 {key} 须为字符串"));
                };
                if !options.iter().any(|opt| opt.value == s) {
                    return Err(format!("参数 {key} 的值 {s:?} 不在声明选项中"));
                }
                Ok(serde_json::Value::String(s.to_owned()))
            }
            PostprocessParamSpec::Bool { .. } => {
                let Some(b) = value.as_bool() else {
                    return Err(format!("参数 {key} 须为布尔值"));
                };
                Ok(serde_json::Value::Bool(b))
            }
            PostprocessParamSpec::Int { min, max, .. } => {
                let Some(n) = value.as_i64() else {
                    return Err(format!("参数 {key} 须为整数"));
                };
                if let Some(lo) = min
                    && n < *lo
                {
                    return Err(format!("参数 {key} 的值 {n} 小于下限 {lo}"));
                }
                if let Some(hi) = max
                    && n > *hi
                {
                    return Err(format!("参数 {key} 的值 {n} 大于上限 {hi}"));
                }
                Ok(serde_json::Value::from(n))
            }
            PostprocessParamSpec::Float { min, max, .. } => {
                let Some(n) = value.as_f64() else {
                    return Err(format!("参数 {key} 须为有限数字"));
                };
                let finite = FiniteF64::new(n)?;
                if let Some(lo) = min
                    && finite.get() < lo.get()
                {
                    return Err(format!(
                        "参数 {key} 的值 {} 小于下限 {}",
                        finite.get(),
                        lo.get()
                    ));
                }
                if let Some(hi) = max
                    && finite.get() > hi.get()
                {
                    return Err(format!(
                        "参数 {key} 的值 {} 大于上限 {}",
                        finite.get(),
                        hi.get()
                    ));
                }
                Ok(serde_json::json!(finite.get()))
            }
            PostprocessParamSpec::String { .. } => {
                let Some(s) = value.as_str() else {
                    return Err(format!("参数 {key} 须为字符串"));
                };
                if s.len() > 2048 || s.chars().any(char::is_control) {
                    return Err(format!("参数 {key} 包含控制字符或超过 2048 字节上限"));
                }
                Ok(serde_json::Value::String(s.to_owned()))
            }
        }
    }
}

/// 单个后处理步骤动作声明（`provides.postprocess.actions[]`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostprocessActionSpec {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub title_i18n: Translations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub description_i18n: Translations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub badge_i18n: Translations,
    #[serde(default = "default_postprocess_input_kinds")]
    pub input_kinds: Vec<PostprocessMediaKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mime_types: Vec<String>,
    #[serde(default)]
    pub lossless: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ext: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<PostprocessParamSpec>,
}

impl PostprocessActionSpec {
    fn uses_i18n(&self) -> bool {
        !self.title_i18n.is_empty()
            || !self.description_i18n.is_empty()
            || !self.badge_i18n.is_empty()
            || self.params.iter().any(PostprocessParamSpec::uses_i18n)
    }

    pub fn default_params(&self) -> BTreeMap<String, serde_json::Value> {
        self.params
            .iter()
            .map(|p| (p.key().to_owned(), p.default_json()))
            .collect()
    }

    /// 校验并补齐调用参数：未填参数按声明默认值补齐，拒绝未声明键与越界/错类型值。
    pub fn validate_and_normalize_params(
        &self,
        raw: &BTreeMap<String, serde_json::Value>,
    ) -> Result<BTreeMap<String, serde_json::Value>, String> {
        let mut allowed = BTreeMap::new();
        for spec in &self.params {
            allowed.insert(spec.key(), spec);
        }
        for key in raw.keys() {
            if !allowed.contains_key(key.as_str()) {
                return Err(format!("后处理动作 {} 未声明参数 {key:?}", self.id));
            }
        }
        let mut out = BTreeMap::new();
        for spec in &self.params {
            let val = match raw.get(spec.key()) {
                Some(v) => spec.validate_value(v)?,
                None => spec.default_json(),
            };
            out.insert(spec.key().to_owned(), val);
        }
        Ok(out)
    }

    fn validate(&self, context: &str) -> Result<(), ManifestError> {
        validate_identifier(&self.id, &format!("{context}.id"))?;
        validate_single_line(&self.title, &format!("{context}.title"), 64)
            .map_err(ManifestError)?;
        if let Some(desc) = &self.description {
            validate_single_line(desc, &format!("{context}.description"), 200)
                .map_err(ManifestError)?;
        }
        if let Some(badge) = &self.badge {
            validate_single_line(badge, &format!("{context}.badge"), 24).map_err(ManifestError)?;
        }
        if self.input_kinds.is_empty() {
            return Err(ManifestError(format!(
                "{context}.input_kinds 至少须包含一项"
            )));
        }
        let mut seen_kinds = BTreeSet::new();
        for kind in &self.input_kinds {
            if !seen_kinds.insert(*kind) {
                return Err(ManifestError(format!("{context}.input_kinds 包含重复项")));
            }
        }
        for ext in &self.extensions {
            validate_safe_media_ext(ext, &format!("{context}.extensions[]"))
                .map_err(ManifestError)?;
        }
        for mime in &self.mime_types {
            validate_single_line(mime, &format!("{context}.mime_types[]"), 96)
                .map_err(ManifestError)?;
            if !mime.contains('/') || mime.bytes().any(|b| b.is_ascii_whitespace()) {
                return Err(ManifestError(format!(
                    "{context}.mime_types[] {mime:?} 须为合法 MIME 类型或前缀（如 video/mp4、video/）"
                )));
            }
        }
        if let Some(out_ext) = &self.output_ext {
            validate_safe_media_ext(out_ext, &format!("{context}.output_ext"))
                .map_err(ManifestError)?;
        }
        if self.params.len() > MAX_POSTPROCESS_PARAMS {
            return Err(ManifestError(format!(
                "{context}.params 最多允许 {MAX_POSTPROCESS_PARAMS} 项"
            )));
        }
        let mut seen_keys = BTreeSet::new();
        for param in &self.params {
            if !seen_keys.insert(param.key()) {
                return Err(ManifestError(format!(
                    "{context}.params 中 key 重复：{}",
                    param.key()
                )));
            }
            param.validate(&format!("{context}.params[{}]", param.key()))?;
        }
        Ok(())
    }
}

/// `provides.postprocess`：开放后处理插件契约声明（协议第 3 版）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostprocessContractSpec {
    pub version: u32,
    pub actions: Vec<PostprocessActionSpec>,
}

impl PostprocessContractSpec {
    pub fn uses_i18n(&self) -> bool {
        self.actions.iter().any(PostprocessActionSpec::uses_i18n)
    }

    pub fn action(&self, action_id: &str) -> Option<&PostprocessActionSpec> {
        self.actions.iter().find(|a| a.id == action_id)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.postprocess.version 须为正整数".to_owned(),
            ));
        }
        if self.actions.is_empty() || self.actions.len() > MAX_POSTPROCESS_ACTIONS {
            return Err(ManifestError(format!(
                "provides.postprocess.actions 须包含 1–{MAX_POSTPROCESS_ACTIONS} 项"
            )));
        }
        let mut seen = BTreeSet::new();
        for action in &self.actions {
            if !seen.insert(action.id.as_str()) {
                return Err(ManifestError(format!(
                    "provides.postprocess.actions 中 id 重复：{}",
                    action.id
                )));
            }
            action.validate(&format!("provides.postprocess.actions[{}]", action.id))?;
        }
        Ok(())
    }
}

/// 一次 `postprocess.run` 调用的请求参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostprocessRunRequest {
    pub action: String,
    pub input: std::path::PathBuf,
    pub params: BTreeMap<String, serde_json::Value>,
}

/// `postprocess.run` 流式进度快照。
#[derive(Debug, Clone, PartialEq)]
pub struct PostprocessProgress {
    /// 千分比进度 `0..=1000`（插件可上报 `progress: { bytes, total }` 或 `percent`）
    pub permille: Option<u16>,
    pub stage: Option<String>,
    pub detail: Option<String>,
}

/// `postprocess.run` 成功并经宿主沙盒核验后的输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostprocessRunOutput {
    /// 经规范化且确认严格位于专属 `.solen-pp-tmp-*` 目录内的常规非空输出文件路径。
    pub output: std::path::PathBuf,
    pub warnings: Vec<String>,
    pub summary: Option<String>,
}

fn validate_safe_media_ext(raw: &str, field: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 12
        || trimmed.starts_with('.')
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(format!(
            "{field} {raw:?} 须为不含点号的 1–12 位 ASCII 字母数字扩展名"
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if crate::protocol::is_unsafe_extension(&lower) {
        return Err(format!("{field} 不允许使用不安全扩展名 {raw:?}"));
    }
    Ok(())
}

/// 校验插件 `postprocess.run` 成功响应，并严格核验输出文件位于受控临时目录 `temp_dir` 内（拦截路径穿越与符号链接逃逸）。
pub fn parse_postprocess_run_ok(
    value: serde_json::Value,
    temp_dir: &std::path::Path,
) -> Result<PostprocessRunOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawPostprocessOk {
        output: String,
        #[serde(default)]
        warnings: Vec<String>,
        #[serde(default)]
        summary: Option<String>,
    }

    let raw: RawPostprocessOk =
        serde_json::from_value(value).map_err(|e| format!("postprocess.run 响应解析失败：{e}"))?;
    let out_str = raw.output.trim();
    if out_str.is_empty() || out_str.chars().any(char::is_control) {
        return Err("postprocess.run 返回的 output 为空或包含控制字符".to_owned());
    }
    let rel_or_abs = std::path::Path::new(out_str);
    for comp in rel_or_abs.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err("postprocess.run 返回的 output 禁止包含 .. 路径穿越".to_owned());
        }
    }

    let canon_tmp = std::fs::canonicalize(temp_dir)
        .map_err(|e| format!("无法规整后处理临时目录 {}：{e}", temp_dir.display()))?;
    let candidate = if rel_or_abs.is_absolute() {
        rel_or_abs.to_path_buf()
    } else {
        temp_dir.join(rel_or_abs)
    };
    let parent = candidate
        .parent()
        .ok_or_else(|| "postprocess.run 返回的输出路径缺少父目录".to_owned())?;
    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|e| format!("postprocess.run 输出父目录不存在或不可访问：{e}"))?;
    if !canon_parent.starts_with(&canon_tmp) {
        return Err(format!(
            "postprocess.run 输出路径越界，必须位于专属临时沙盒目录内：{}",
            candidate.display()
        ));
    }
    solen_sandbox::verify_no_reparse_under(&canon_tmp, &canon_parent)
        .map_err(|e| format!("postprocess.run 输出路径包含非法符号链接或重解析点：{e}"))?;

    let meta = std::fs::symlink_metadata(&candidate)
        .map_err(|e| format!("postprocess.run 声明的输出文件不存在：{e}"))?;
    if meta.file_type().is_symlink() {
        return Err("postprocess.run 禁止返回符号链接作为输出成品".to_owned());
    }
    if !meta.is_file() {
        return Err("postprocess.run 输出目标必须为常规文件".to_owned());
    }
    if meta.len() == 0 {
        return Err("postprocess.run 输出文件为空（0 字节）".to_owned());
    }
    let canon_out = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("规整 postprocess.run 输出路径失败：{e}"))?;
    if !canon_out.starts_with(&canon_tmp) {
        return Err("postprocess.run 输出文件真实路径逃逸出临时沙盒目录".to_owned());
    }
    if let Some(raw_ext) = canon_out.extension() {
        let ext = raw_ext
            .to_str()
            .ok_or_else(|| "postprocess.run 输出文件扩展名包含非 UTF-8 字符".to_owned())?;
        let lower = ext.to_ascii_lowercase();
        if lower.is_empty()
            || lower.len() > 16
            || !lower.bytes().all(|b| b.is_ascii_alphanumeric())
            || crate::protocol::is_unsafe_extension(&lower)
        {
            return Err(format!(
                "postprocess.run 输出文件包含不安全或非法扩展名：{ext:?}"
            ));
        }
    }

    let mut warnings = Vec::with_capacity(raw.warnings.len().min(16));
    for w in raw.warnings.into_iter().take(16) {
        let trimmed = w.trim();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            warnings.push(trimmed.chars().take(240).collect());
        }
    }
    let summary = raw
        .summary
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(|s| s.chars().take(240).collect());

    Ok(PostprocessRunOutput {
        output: canon_out,
        warnings,
        summary,
    })
}

// ---------------------------------------------------------------------------
// 运行期契约：video 与 torrent（同构多源实例载荷与响应校验）
// ---------------------------------------------------------------------------

/// 调用带 `instances` 声明插件的 `video.*` 或 `torrent.*` 操作时统一传入的实例载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceCallPayload {
    pub id: String,
    #[serde(default)]
    pub fields: BTreeMap<String, serde_json::Value>,
}

/// `torrent.search` 请求查询参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentSearchQuery {
    pub q: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `video.browse` 请求筛选参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoBrowseQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCategoryKind {
    Movie,
    Series,
    Anime,
    Doc,
    Variety,
    Other,
}

/// `video.categories` 中挂载在顶层分类下的二级子分类节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoSubCategory {
    pub id: String,
    pub label: String,
}

/// `video.categories` 返回的单个影视分类（向后兼容单层扁平分类、基于 `parent_id` 的树与内嵌 `children`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoCategory {
    pub id: String,
    pub label: String,
    pub kind: VideoCategoryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<VideoSubCategory>,
}

/// `video.categories` 声明支持的单条排序选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoSortOption {
    pub id: String,
    pub label: String,
}

/// `video.categories` 可选声明的片源级服务端筛选能力（未返回或全空时前端自动隐藏对应下拉框）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoCatalogFilters {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub years: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sorts: Vec<VideoSortOption>,
}

impl VideoCatalogFilters {
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.years.is_empty() && self.sorts.is_empty()
    }
}

/// `video.categories` 完整响应（向后兼容直接数组与仅含 `categories` 的对象）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoCategoriesOutput {
    pub categories: Vec<VideoCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<VideoCatalogFilters>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoIdentities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub douban: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imdb: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoWork {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episodes_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identities: Option<VideoIdentities>,
}

/// `video.search` / `video.browse` 分页响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoWorkPage {
    pub works: Vec<VideoWork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoLineFormat {
    M3u8,
    Mp4,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoEpisode {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoLine {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<VideoLineFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    pub episodes: Vec<VideoEpisode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoDetail {
    pub work: VideoWork,
    pub lines: Vec<VideoLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoResolveKind {
    Hls,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoResolveOutput {
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    pub kind: VideoResolveKind,
}

/// `video.validate_instance` 与 `torrent.validate_instance` 强类型校验响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidateInstanceOutput {
    Ok { name: String },
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentSearchItem {
    pub name: String,
    pub infohash: String,
    pub size: u64,
    pub seeders: u64,
    pub leechers: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentSearchOutput {
    pub torrents: Vec<TorrentSearchItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentFileEntry {
    pub path: String,
    pub size: u64,
}

/// 规范化 BT `infohash`：支持 40 位十六进制（转小写）与 32 位 RFC 4648 Base32（解码为 40 位小写十六进制）。
pub fn normalize_infohash(raw: &str) -> Option<String> {
    let raw_trimmed = raw.trim();
    let trimmed = if raw_trimmed
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("urn:btih:"))
    {
        &raw_trimmed[9..]
    } else {
        raw_trimmed
    };
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_ascii_lowercase());
    }
    if trimmed.len() == 32 {
        let mut out = [0u8; 20];
        let mut buffer: u32 = 0;
        let mut bits: u8 = 0;
        let mut idx = 0usize;
        for ch in trimmed.bytes() {
            let val: u8 = match ch {
                b'A'..=b'Z' => ch - b'A',
                b'a'..=b'z' => ch - b'a',
                b'2'..=b'7' => ch - b'2' + 26,
                _ => return None,
            };
            buffer = (buffer << 5) | u32::from(val);
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out[idx] = ((buffer >> bits) & 0xff) as u8;
                idx += 1;
            }
        }
        if idx != 20 || bits != 0 {
            return None;
        }
        let mut hex = String::with_capacity(40);
        for b in out {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        return Some(hex);
    }
    None
}

fn validate_video_work(work: &mut VideoWork, prefix: &str) -> Result<(), String> {
    validate_single_line(&work.id, &format!("{prefix}.id"), 256)?;
    validate_single_line(&work.title, &format!("{prefix}.title"), 256)?;
    validate_single_line(&work.kind, &format!("{prefix}.kind"), 64)?;
    if let Some(region) = &work.region
        && !region.trim().is_empty()
    {
        validate_single_line(region, &format!("{prefix}.region"), 64)?;
    } else {
        work.region = None;
    }
    if let Some(lang) = &work.language
        && !lang.trim().is_empty()
    {
        validate_single_line(lang, &format!("{prefix}.language"), 64)?;
    } else {
        work.language = None;
    }
    if let Some(poster) = work.poster.as_deref() {
        let trimmed = poster.trim();
        if trimmed.is_empty() {
            work.poster = None;
        } else {
            validate_video_poster_ref(trimmed, &format!("{prefix}.poster"))?;
            work.poster = Some(trimmed.to_owned());
        }
    }
    if let Some(summary) = &mut work.summary {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            work.summary = None;
        } else {
            let norm = trimmed.replace("\r\n", "\n").replace('\r', "\n");
            validate_multiline(&norm, &format!("{prefix}.summary"), 4096)?;
            *summary = norm;
        }
    }
    if let Some(rating) = &work.rating
        && !rating.trim().is_empty()
    {
        validate_single_line(rating, &format!("{prefix}.rating"), 24)?;
    } else {
        work.rating = None;
    }
    if let Some(badge) = &work.update_badge
        && !badge.trim().is_empty()
    {
        validate_single_line(badge, &format!("{prefix}.update_badge"), 48)?;
    } else {
        work.update_badge = None;
    }
    if let Some(ids) = &mut work.identities {
        for (slot, name) in [
            (&mut ids.tmdb, "tmdb"),
            (&mut ids.douban, "douban"),
            (&mut ids.imdb, "imdb"),
        ] {
            if let Some(raw) = slot.as_deref() {
                let t = raw.trim();
                if t.is_empty() {
                    *slot = None;
                } else {
                    validate_single_line(t, &format!("{prefix}.identities.{name}"), 64)?;
                    *slot = Some(t.to_owned());
                }
            }
        }
        if ids.tmdb.is_none() && ids.douban.is_none() && ids.imdb.is_none() {
            work.identities = None;
        }
    }
    Ok(())
}

/// 解析并校验 `video.categories` 响应（支持 `{"categories": [...], "filters"?: {...}}` 或直接数组 `[...]`）。
pub fn parse_video_categories_ok(
    value: serde_json::Value,
) -> Result<VideoCategoriesOutput, String> {
    let mut out: VideoCategoriesOutput = if value.is_array() {
        let categories: Vec<VideoCategory> = serde_json::from_value(value)
            .map_err(|err| format!("video.categories 响应格式错误：{err}"))?;
        VideoCategoriesOutput {
            categories,
            filters: None,
        }
    } else if value.is_object() {
        serde_json::from_value(value)
            .map_err(|err| format!("video.categories 响应格式错误：{err}"))?
    } else {
        return Err("video.categories 响应须为数组或包含 categories 的对象".to_owned());
    };

    let mut seen = BTreeSet::new();
    for (idx, cat) in out.categories.iter_mut().enumerate() {
        validate_single_line(&cat.id, &format!("categories[{idx}].id"), 128)?;
        validate_single_line(&cat.label, &format!("categories[{idx}].label"), 64)?;
        if !seen.insert(cat.id.clone()) {
            return Err(format!("video.categories 中存在重复 id：{}", cat.id));
        }
        if let Some(pid) = cat.parent_id.as_deref() {
            let trimmed = pid.trim();
            if trimmed.is_empty() || trimmed == "0" {
                cat.parent_id = None;
            } else {
                validate_single_line(trimmed, &format!("categories[{idx}].parent_id"), 128)?;
                cat.parent_id = Some(trimmed.to_owned());
            }
        }
        let mut child_seen = BTreeSet::new();
        for (c_idx, child) in cat.children.iter().enumerate() {
            validate_single_line(
                &child.id,
                &format!("categories[{idx}].children[{c_idx}].id"),
                128,
            )?;
            validate_single_line(
                &child.label,
                &format!("categories[{idx}].children[{c_idx}].label"),
                64,
            )?;
            if !child_seen.insert(child.id.as_str()) {
                return Err(format!(
                    "video.categories 分类 {} 中存在重复子分类 id：{}",
                    cat.id, child.id
                ));
            }
        }
    }

    if let Some(mut filters) = out.filters.take() {
        let mut clean_regions = Vec::new();
        let mut region_seen = BTreeSet::new();
        for (idx, r) in filters.regions.drain(..).enumerate() {
            let trimmed = r.trim();
            if trimmed.is_empty() {
                continue;
            }
            validate_single_line(trimmed, &format!("filters.regions[{idx}]"), 48)?;
            if region_seen.insert(trimmed.to_owned()) {
                clean_regions.push(trimmed.to_owned());
            }
        }
        filters.regions = clean_regions;

        let mut clean_years = Vec::new();
        let mut year_seen = BTreeSet::new();
        for (idx, y) in filters.years.drain(..).enumerate() {
            let trimmed = y.trim();
            if trimmed.is_empty() {
                continue;
            }
            validate_single_line(trimmed, &format!("filters.years[{idx}]"), 24)?;
            if year_seen.insert(trimmed.to_owned()) {
                clean_years.push(trimmed.to_owned());
            }
        }
        filters.years = clean_years;

        let mut clean_sorts = Vec::new();
        let mut sort_seen = BTreeSet::new();
        for (idx, s) in filters.sorts.drain(..).enumerate() {
            validate_single_line(&s.id, &format!("filters.sorts[{idx}].id"), 48)?;
            validate_single_line(&s.label, &format!("filters.sorts[{idx}].label"), 48)?;
            if sort_seen.insert(s.id.clone()) {
                clean_sorts.push(s);
            }
        }
        filters.sorts = clean_sorts;

        if !filters.is_empty() {
            out.filters = Some(filters);
        }
    }

    Ok(out)
}

/// 解析并校验 `video.search` / `video.browse` 响应。
pub fn parse_video_works_ok(value: serde_json::Value) -> Result<VideoWorkPage, String> {
    let mut page: VideoWorkPage = serde_json::from_value(value)
        .map_err(|err| format!("video 作品列表响应格式错误：{err}"))?;
    if let Some(next) = &page.next {
        validate_cursor(next, "video.next")?;
    }
    for (idx, work) in page.works.iter_mut().enumerate() {
        validate_video_work(work, &format!("works[{idx}]"))?;
    }
    Ok(page)
}

/// 解析并校验 `video.detail` 响应。
pub fn parse_video_detail_ok(value: serde_json::Value) -> Result<VideoDetail, String> {
    let mut detail: VideoDetail =
        serde_json::from_value(value).map_err(|err| format!("video.detail 响应格式错误：{err}"))?;
    validate_video_work(&mut detail.work, "detail.work")?;
    let mut line_ids = BTreeSet::new();
    for (l_idx, line) in detail.lines.iter().enumerate() {
        validate_single_line(&line.id, &format!("lines[{l_idx}].id"), 128)?;
        validate_single_line(&line.name, &format!("lines[{l_idx}].name"), 128)?;
        if !line_ids.insert(line.id.as_str()) {
            return Err(format!("video.detail 中存在重复线路 id：{}", line.id));
        }
        if let Some(q) = &line.quality {
            validate_single_line(q, &format!("lines[{l_idx}].quality"), 64)?;
        }
        let mut ep_ids = BTreeSet::new();
        for (e_idx, ep) in line.episodes.iter().enumerate() {
            validate_single_line(&ep.id, &format!("lines[{l_idx}].episodes[{e_idx}].id"), 256)?;
            validate_single_line(
                &ep.name,
                &format!("lines[{l_idx}].episodes[{e_idx}].name"),
                128,
            )?;
            if !ep_ids.insert(ep.id.as_str()) {
                return Err(format!(
                    "video.detail 线路 {} 中存在重复分集 id：{}",
                    line.id, ep.id
                ));
            }
        }
    }
    Ok(detail)
}

/// 解析并校验 `video.resolve` 响应。
pub fn parse_video_resolve_ok(value: serde_json::Value) -> Result<VideoResolveOutput, String> {
    let out: VideoResolveOutput = serde_json::from_value(value)
        .map_err(|err| format!("video.resolve 响应格式错误：{err}"))?;
    validate_http_url(&out.url, "video.resolve.url")?;
    let validated = validate_headers(out.headers, "video.resolve.headers")?;
    Ok(VideoResolveOutput {
        url: out.url,
        headers: validated.into_iter().collect(),
        kind: out.kind,
    })
}

/// 解析并强类型校验 `video.validate_instance` / `torrent.validate_instance` 响应。
pub fn parse_validate_instance_ok(
    value: serde_json::Value,
) -> Result<ValidateInstanceOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawValidate {
        ok: bool,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        reason: Option<String>,
    }

    let raw: RawValidate = serde_json::from_value(value)
        .map_err(|err| format!("validate_instance 响应格式错误：{err}"))?;
    if raw.ok {
        let Some(name) = raw.name else {
            return Err("validate_instance 返回 ok: true 时必须提供 name".to_owned());
        };
        validate_single_line(&name, "validate_instance.name", 128)?;
        Ok(ValidateInstanceOutput::Ok {
            name: name.trim().to_owned(),
        })
    } else {
        let Some(reason) = raw.reason else {
            return Err("validate_instance 返回 ok: false 时必须提供 reason".to_owned());
        };
        validate_single_line(&reason, "validate_instance.reason", 256)?;
        Ok(ValidateInstanceOutput::Failed {
            reason: reason.trim().to_owned(),
        })
    }
}

/// 解析并校验 `torrent.search` 响应（自动规范化 40 位 hex / 32 位 base32 `infohash`）。
pub fn parse_torrent_search_ok(value: serde_json::Value) -> Result<TorrentSearchOutput, String> {
    let mut out: TorrentSearchOutput = serde_json::from_value(value)
        .map_err(|err| format!("torrent.search 响应格式错误：{err}"))?;
    if let Some(next) = &out.next {
        validate_cursor(next, "torrent.search.next")?;
    }
    for (idx, item) in out.torrents.iter_mut().enumerate() {
        validate_single_line(&item.name, &format!("torrents[{idx}].name"), 512)?;
        let Some(norm_hash) = normalize_infohash(&item.infohash) else {
            return Err(format!(
                "torrents[{idx}].infohash {:?} 不是合法的 40 位十六进制或 32 位 Base32 infohash",
                item.infohash
            ));
        };
        item.infohash = norm_hash;
        if let Some(pub_at) = item.published_at.as_deref() {
            let t = pub_at.trim();
            if t.is_empty() {
                item.published_at = None;
            } else {
                validate_single_line(t, &format!("torrents[{idx}].published_at"), 64)?;
                item.published_at = Some(t.to_owned());
            }
        }
        if let Some(cat) = item.category.as_deref() {
            let t = cat.trim();
            if t.is_empty() {
                item.category = None;
            } else {
                validate_single_line(t, &format!("torrents[{idx}].category"), 64)?;
                item.category = Some(t.to_owned());
            }
        }
        if let Some(magnet) = item.magnet.as_deref() {
            let t = magnet.trim();
            if t.is_empty() {
                item.magnet = None;
            } else if !t.starts_with("magnet:?")
                || t.len() > 2048
                || t.chars().any(char::is_control)
            {
                return Err(format!("torrents[{idx}].magnet 不是合法的磁力链接"));
            } else {
                item.magnet = Some(t.to_owned());
            }
        }
    }
    Ok(out)
}

/// 解析并校验 `torrent.files` 响应（支持 `{"files": [...]}` 或直接数组 `[...]`）。
pub fn parse_torrent_files_ok(value: serde_json::Value) -> Result<Vec<TorrentFileEntry>, String> {
    let raw_list = if let Some(obj) = value.as_object() {
        if obj.len() != 1 || !obj.contains_key("files") {
            return Err("torrent.files 对象响应仅允许包含 files 字段".to_owned());
        }
        obj.get("files")
            .cloned()
            .ok_or_else(|| "torrent.files 响应缺少 files 字段".to_owned())?
    } else {
        value
    };
    let files: Vec<TorrentFileEntry> = serde_json::from_value(raw_list)
        .map_err(|err| format!("torrent.files 响应格式错误：{err}"))?;
    for (idx, entry) in files.iter().enumerate() {
        validate_path_string(&entry.path, &format!("files[{idx}].path"))?;
        if entry.path.trim().is_empty() {
            return Err(format!("files[{idx}].path 不能为空"));
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// 运行期契约 1：claims.resolve_url
// ---------------------------------------------------------------------------

/// `claims.resolve_url` 返回的单条下载项。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractDownloadItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_checksum: Option<String>,
}

/// 指向影视作品的带类型容器引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoContainerRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub work_id: String,
}

/// 指向存储源目录或频道的带类型容器引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageContainerRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub root: String,
    pub path: String,
}

/// 指向通用列表页面的带类型容器引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericContainerRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub target: String,
}

/// `claims.resolve_url` 返回的带类型容器引用（三选一）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerRef {
    Video(VideoContainerRef),
    Storage(StorageContainerRef),
    Generic(GenericContainerRef),
}

/// `claims.resolve_url` 的运行期输出：互斥二选一。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResolveUrlOutput {
    Download(Vec<ContractDownloadItem>),
    Open(ContainerRef),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResolveUrlOk {
    #[serde(default)]
    download: Option<Vec<RawDownloadItem>>,
    #[serde(default)]
    open: Option<RawContainerRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDownloadItem {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    expected_checksum: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawContainerRef {
    #[serde(default)]
    video: Option<VideoContainerRef>,
    #[serde(default)]
    storage: Option<StorageContainerRef>,
    #[serde(default)]
    generic: Option<GenericContainerRef>,
}

/// 解析并严格校验 `claims.resolve_url` 的 `ok` 载荷。
pub fn parse_resolve_url_ok(value: serde_json::Value) -> Result<ResolveUrlOutput, String> {
    let raw: RawResolveUrlOk = serde_json::from_value(value)
        .map_err(|err| format!("claims.resolve_url 响应格式错误：{err}"))?;
    match (raw.download, raw.open) {
        (Some(items), None) => {
            if items.is_empty() {
                return Err("claims.resolve_url 的 download 列表不能为空".to_owned());
            }
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.into_iter().enumerate() {
                validate_http_url(&item.url, &format!("download[{idx}].url"))?;
                if let Some(title) = &item.title {
                    validate_single_line(title, &format!("download[{idx}].title"), 256)?;
                }
                if let Some(id) = &item.id {
                    validate_single_line(id, &format!("download[{idx}].id"), 256)?;
                }
                let headers = validate_headers(item.headers, &format!("download[{idx}].headers"))?;
                let duration = item.duration.filter(|d| d.is_finite() && *d >= 0.0);
                let expected_checksum = match item.expected_checksum.as_deref() {
                    Some(raw_sum) => {
                        Some(normalize_expected_checksum(raw_sum).ok_or_else(|| {
                            format!("download[{idx}].expected_checksum 格式不合法")
                        })?)
                    }
                    None => None,
                };
                out.push(ContractDownloadItem {
                    id: item.id,
                    title: item.title,
                    url: item.url,
                    headers,
                    size: item.size,
                    duration,
                    expected_checksum,
                });
            }
            Ok(ResolveUrlOutput::Download(out))
        }
        (None, Some(open)) => match (open.video, open.storage, open.generic) {
            (Some(video), None, None) => {
                if let Some(inst) = &video.instance {
                    validate_single_line(inst, "open.video.instance", 128)?;
                }
                validate_single_line(&video.work_id, "open.video.work_id", 256)?;
                Ok(ResolveUrlOutput::Open(ContainerRef::Video(video)))
            }
            (None, Some(storage), None) => {
                if let Some(acc) = &storage.account {
                    validate_account_id(acc)?;
                }
                validate_single_line(&storage.root, "open.storage.root", 256)?;
                validate_path_string(&storage.path, "open.storage.path")?;
                Ok(ResolveUrlOutput::Open(ContainerRef::Storage(storage)))
            }
            (None, None, Some(generic)) => {
                if let Some(acc) = &generic.account {
                    validate_account_id(acc)?;
                }
                validate_single_line(&generic.target, "open.generic.target", 512)?;
                Ok(ResolveUrlOutput::Open(ContainerRef::Generic(generic)))
            }
            _ => {
                Err("claims.resolve_url 的 open 须恰好包含 video、storage、generic 之一".to_owned())
            }
        },
        _ => Err("claims.resolve_url 的 ok 须恰好包含 download 或 open 之一".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// 运行期契约 2：storage（roots / list / resolve）
// ---------------------------------------------------------------------------

/// 存储源根节点种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageRootKind {
    Folder,
    Chat,
    Group,
    Topic,
}

impl StorageRootKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageRootKind::Folder => "folder",
            StorageRootKind::Chat => "chat",
            StorageRootKind::Group => "group",
            StorageRootKind::Topic => "topic",
        }
    }
}

/// `storage.roots` 返回的单个根节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageRoot {
    pub id: String,
    pub name: String,
    pub kind: StorageRootKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
}

/// `storage.list` 返回的单个目录或文件条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageEntry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
}

/// `storage.list` 响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageListOutput {
    pub entries: Vec<StorageEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// `storage.resolve` 响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageResolveOutput {
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
}

/// 解析并校验 `storage.roots` 响应（`{"roots": [...]}`）。
pub fn parse_storage_roots_ok(value: serde_json::Value) -> Result<Vec<StorageRoot>, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawRootsOk {
        roots: Vec<StorageRoot>,
    }
    let raw: RawRootsOk = serde_json::from_value(value)
        .map_err(|err| format!("storage.roots 响应格式错误：{err}"))?;
    let mut seen = BTreeSet::new();
    for (idx, root) in raw.roots.iter().enumerate() {
        validate_single_line(&root.id, &format!("roots[{idx}].id"), 256)?;
        validate_single_line(&root.name, &format!("roots[{idx}].name"), 256)?;
        if let Some(thumb) = &root.thumb {
            validate_contract_image_ref(thumb, &format!("roots[{idx}].thumb"))?;
        }
        if !seen.insert(root.id.as_str()) {
            return Err(format!("storage.roots 中存在重复根节点 id：{}", root.id));
        }
    }
    Ok(raw.roots)
}

/// 解析并校验 `storage.list` 响应（`{"entries": [...], "next"?: "..."}`）。
pub fn parse_storage_list_ok(value: serde_json::Value) -> Result<StorageListOutput, String> {
    let out: StorageListOutput =
        serde_json::from_value(value).map_err(|err| format!("storage.list 响应格式错误：{err}"))?;
    if let Some(next) = &out.next {
        validate_cursor(next, "storage.list.next")?;
    }
    for (idx, entry) in out.entries.iter().enumerate() {
        validate_single_line(&entry.name, &format!("entries[{idx}].name"), 256)?;
        validate_path_string(&entry.path, &format!("entries[{idx}].path"))?;
        if let Some(mtime) = &entry.mtime {
            validate_single_line(mtime, &format!("entries[{idx}].mtime"), 64)?;
        }
        if let Some(mime) = &entry.mime {
            validate_single_line(mime, &format!("entries[{idx}].mime"), 128)?;
        }
        if let Some(res) = &entry.resolution {
            validate_single_line(res, &format!("entries[{idx}].resolution"), 32)?;
        }
        if let Some(thumb) = &entry.thumb {
            validate_contract_image_ref(thumb, &format!("entries[{idx}].thumb"))?;
        }
    }
    Ok(out)
}

/// 解析并校验 `storage.resolve` 响应（`{"url": "...", "headers"?: {...}}`）。
pub fn parse_storage_resolve_ok(value: serde_json::Value) -> Result<StorageResolveOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawStorageResolveOk {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    }
    let raw: RawStorageResolveOk = serde_json::from_value(value)
        .map_err(|err| format!("storage.resolve 响应格式错误：{err}"))?;
    validate_http_url(&raw.url, "storage.resolve.url")?;
    let headers = validate_headers(raw.headers, "storage.resolve.headers")?;
    Ok(StorageResolveOutput {
        url: raw.url,
        headers,
    })
}

// ---------------------------------------------------------------------------
// 运行期契约 3：generic（search / list）
// ---------------------------------------------------------------------------

/// `generic` 封闭词表属性键（15 个固定键，扩充须改宿主并发版）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttrKey {
    Size,
    Duration,
    UpdatedAt,
    Year,
    Episodes,
    Files,
    Seeders,
    Leechers,
    Downloads,
    Likes,
    Stars,
    Resolution,
    Language,
    Region,
    License,
}

impl AttrKey {
    pub fn as_str(self) -> &'static str {
        match self {
            AttrKey::Size => "size",
            AttrKey::Duration => "duration",
            AttrKey::UpdatedAt => "updated_at",
            AttrKey::Year => "year",
            AttrKey::Episodes => "episodes",
            AttrKey::Files => "files",
            AttrKey::Seeders => "seeders",
            AttrKey::Leechers => "leechers",
            AttrKey::Downloads => "downloads",
            AttrKey::Likes => "likes",
            AttrKey::Stars => "stars",
            AttrKey::Resolution => "resolution",
            AttrKey::Language => "language",
            AttrKey::Region => "region",
            AttrKey::License => "license",
        }
    }

    pub fn parse_known(raw: &str) -> Option<Self> {
        match raw {
            "size" => Some(AttrKey::Size),
            "duration" => Some(AttrKey::Duration),
            "updated_at" => Some(AttrKey::UpdatedAt),
            "year" => Some(AttrKey::Year),
            "episodes" => Some(AttrKey::Episodes),
            "files" => Some(AttrKey::Files),
            "seeders" => Some(AttrKey::Seeders),
            "leechers" => Some(AttrKey::Leechers),
            "downloads" => Some(AttrKey::Downloads),
            "likes" => Some(AttrKey::Likes),
            "stars" => Some(AttrKey::Stars),
            "resolution" => Some(AttrKey::Resolution),
            "language" => Some(AttrKey::Language),
            "region" => Some(AttrKey::Region),
            "license" => Some(AttrKey::License),
            _ => None,
        }
    }

    pub fn is_integer(self) -> bool {
        matches!(
            self,
            AttrKey::Size
                | AttrKey::Duration
                | AttrKey::Year
                | AttrKey::Episodes
                | AttrKey::Files
                | AttrKey::Seeders
                | AttrKey::Leechers
                | AttrKey::Downloads
                | AttrKey::Likes
                | AttrKey::Stars
        )
    }
}

/// 封闭词表属性的值（强类型匹配所属 `AttrKey`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    Int(u64),
    Text(String),
}

impl Serialize for AttrValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            AttrValue::Int(v) => serializer.serialize_u64(*v),
            AttrValue::Text(s) => serializer.serialize_str(s),
        }
    }
}

/// `generic` 的封闭词表属性集合。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct GenericAttrs(pub BTreeMap<AttrKey, AttrValue>);

impl GenericAttrs {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<'de> Deserialize<'de> for GenericAttrs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = BTreeMap::<String, serde_json::Value>::deserialize(deserializer)?;
        let mut out = BTreeMap::new();
        for (raw_key, val) in raw {
            let Some(key) = AttrKey::parse_known(&raw_key) else {
                return Err(serde::de::Error::custom(format!(
                    "attrs 包含不在封闭词表中的键 {raw_key:?}"
                )));
            };
            if key.is_integer() {
                let Some(num) = val.as_u64() else {
                    return Err(serde::de::Error::custom(format!(
                        "attrs.{raw_key} 须为非负整数"
                    )));
                };
                out.insert(key, AttrValue::Int(num));
            } else {
                let Some(text) = val.as_str() else {
                    return Err(serde::de::Error::custom(format!(
                        "attrs.{raw_key} 须为字符串"
                    )));
                };
                validate_single_line(text, &format!("attrs.{raw_key}"), 128)
                    .map_err(serde::de::Error::custom)?;
                out.insert(key, AttrValue::Text(text.to_owned()));
            }
        }
        Ok(GenericAttrs(out))
    }
}

/// 图片画幅比例。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageAspect {
    Poster,
    Wide,
    Square,
    Icon,
}

/// 受控图片引用（支持 `https://` 远端代理与 `cache://` 插件沙箱缓存相对路径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractImage {
    pub url: String,
    pub aspect: ImageAspect,
}

impl ContractImage {
    pub fn validate(&self, context: &str) -> Result<(), String> {
        validate_contract_image_ref(&self.url, &format!("{context}.url"))
    }
}

/// `generic` 视图模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenericView {
    Rows,
    Grid,
    Chips,
}

/// `generic` 头部卡片。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericHeader {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ContractImage>,
    #[serde(default, skip_serializing_if = "GenericAttrs::is_empty")]
    pub attrs: GenericAttrs,
}

/// 面包屑路径段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericPathCrumb {
    pub label: String,
    pub target: String,
}

/// 页签选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericTabOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/// 页签条。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericTabs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub value: String,
    pub options: Vec<GenericTabOption>,
}

/// 排序选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericSortOption {
    pub id: String,
    pub label: String,
}

/// 排序选择器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericSort {
    pub value: String,
    pub options: Vec<GenericSortOption>,
}

/// 选择模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenericSelectMode {
    #[default]
    None,
    Multi,
}

/// 强标识键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKey {
    Infohash,
    Sha256,
    Imdb,
    Tmdb,
    Douban,
}

/// 条目点击/打开行为。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GenericItemOpen {
    Download {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_checksum: Option<String>,
    },
    Page {
        target: String,
    },
    Expand {
        target: String,
    },
}

/// 通用列表条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericItem {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ContractImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<String>,
    #[serde(default, skip_serializing_if = "GenericAttrs::is_empty")]
    pub attrs: GenericAttrs,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub identities: BTreeMap<IdentityKey, String>,
    pub open: GenericItemOpen,
    #[serde(default, skip_serializing_if = "is_false")]
    pub preselect: bool,
}

/// 通用列表分节。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<GenericView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<GenericItem>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/// 订阅提示（`v0.11.0` 消费）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericSubscribe {
    pub label: String,
}

/// `generic.list` 请求中的可选页签、筛选与排序控制参数（`target` 本身保持不透明，不由宿主改写）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filters: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
}

/// `generic.search` / `generic.list` 的页面结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericPage {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<GenericHeader>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<GenericPathCrumb>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tabs: Option<GenericTabs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<GenericFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<GenericSort>,
    pub view: GenericView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<AttrKey>,
    #[serde(default)]
    pub select: GenericSelectMode,
    pub sections: Vec<GenericSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<GenericSubscribe>,
}

/// 解析并严格校验 `generic.search` / `generic.list` 返回的 `Page`（自动执行 `chips -> rows` 退回规则）。
pub fn parse_generic_page_ok(value: serde_json::Value) -> Result<GenericPage, String> {
    let mut page: GenericPage =
        serde_json::from_value(value).map_err(|err| format!("generic Page 响应格式错误：{err}"))?;
    validate_and_normalize_generic_page(&mut page)?;
    Ok(page)
}

/// 校验并规整 [`GenericPage`] 的全部硬上限、封闭词表、HTTPS 图片及 `chips` 自动退回规则。
pub fn validate_and_normalize_generic_page(page: &mut GenericPage) -> Result<(), String> {
    validate_single_line(&page.title, "page.title", 256)?;
    if page.columns.len() > MAX_GENERIC_COLUMNS {
        return Err(format!(
            "page.columns 最多允许 {MAX_GENERIC_COLUMNS} 列，当前为 {} 列",
            page.columns.len()
        ));
    }
    let mut col_set = BTreeSet::new();
    for col in &page.columns {
        if !col_set.insert(*col) {
            return Err(format!("page.columns 存在重复列：{}", col.as_str()));
        }
    }
    if page.filters.len() > MAX_GENERIC_FILTERS {
        return Err(format!(
            "page.filters 最多允许 {MAX_GENERIC_FILTERS} 项，当前为 {} 项",
            page.filters.len()
        ));
    }
    let mut filter_ids = BTreeSet::new();
    for (idx, filter) in page.filters.iter().enumerate() {
        filter.validate(&format!("page.filters[{idx}]"))?;
        if !filter_ids.insert(filter.id.as_str()) {
            return Err(format!("page.filters 中 id 重复：{}", filter.id));
        }
    }
    if let Some(header) = &mut page.header {
        validate_single_line(&header.title, "page.header.title", 256)?;
        if let Some(sub) = &header.subtitle {
            validate_single_line(sub, "page.header.subtitle", 256)?;
        }
        if let Some(desc) = &mut header.description {
            if desc.contains('\r') {
                *desc = desc.replace("\r\n", "\n").replace('\r', "\n");
            }
            validate_multiline(
                desc,
                "page.header.description",
                MAX_GENERIC_DESCRIPTION_CHARS * 4,
            )?;
            if desc.chars().count() > MAX_GENERIC_DESCRIPTION_CHARS {
                return Err(format!(
                    "page.header.description 不能超过 {MAX_GENERIC_DESCRIPTION_CHARS} 个字符"
                ));
            }
        }
        if let Some(image) = &header.image {
            image.validate("page.header.image")?;
        }
    }
    for (idx, crumb) in page.path.iter().enumerate() {
        validate_single_line(&crumb.label, &format!("page.path[{idx}].label"), 128)?;
        validate_single_line(&crumb.target, &format!("page.path[{idx}].target"), 512)?;
    }
    if let Some(tabs) = &page.tabs {
        if let Some(label) = &tabs.label {
            validate_single_line(label, "page.tabs.label", 64)?;
        }
        if tabs.options.is_empty() {
            return Err("page.tabs.options 不能为空".to_owned());
        }
        if tabs.options.len() > MAX_GENERIC_TABS {
            return Err(format!(
                "page.tabs.options 最多允许 {MAX_GENERIC_TABS} 项，当前为 {} 项",
                tabs.options.len()
            ));
        }
        let mut seen = BTreeSet::new();
        for (idx, opt) in tabs.options.iter().enumerate() {
            validate_single_line(&opt.id, &format!("page.tabs.options[{idx}].id"), 128)?;
            validate_single_line(&opt.label, &format!("page.tabs.options[{idx}].label"), 64)?;
            if !seen.insert(opt.id.as_str()) {
                return Err(format!("page.tabs.options 中 id 重复：{}", opt.id));
            }
        }
        if !seen.contains(tabs.value.as_str()) {
            return Err(format!("page.tabs.value {:?} 不在 options 中", tabs.value));
        }
    }
    if let Some(sort) = &page.sort {
        if sort.options.is_empty() {
            return Err("page.sort.options 不能为空".to_owned());
        }
        let mut seen = BTreeSet::new();
        for (idx, opt) in sort.options.iter().enumerate() {
            validate_single_line(&opt.id, &format!("page.sort.options[{idx}].id"), 128)?;
            validate_single_line(&opt.label, &format!("page.sort.options[{idx}].label"), 64)?;
            if !seen.insert(opt.id.as_str()) {
                return Err(format!("page.sort.options 中 id 重复：{}", opt.id));
            }
        }
        if !seen.contains(sort.value.as_str()) {
            return Err(format!("page.sort.value {:?} 不在 options 中", sort.value));
        }
    }
    if let Some(cursor) = &page.next_cursor {
        validate_cursor(cursor, "page.next_cursor")?;
    }
    if let Some(sub) = &page.subscribe {
        validate_single_line(&sub.label, "page.subscribe.label", 64)?;
    }

    let mut page_level_chips_overflow = false;
    for (s_idx, section) in page.sections.iter_mut().enumerate() {
        if let Some(title) = &section.title {
            validate_single_line(title, &format!("sections[{s_idx}].title"), 256)?;
        }
        if let Some(caption) = &section.caption {
            validate_single_line(caption, &format!("sections[{s_idx}].caption"), 256)?;
        }
        let mut section_chips_overflow = false;
        let mut item_ids = BTreeSet::new();
        for (i_idx, item) in section.items.iter_mut().enumerate() {
            let prefix = format!("sections[{s_idx}].items[{i_idx}]");
            validate_single_line(&item.id, &format!("{prefix}.id"), 256)?;
            if !item_ids.insert(item.id.clone()) {
                return Err(format!("sections[{s_idx}] 中存在重复条目 id：{}", item.id));
            }
            validate_single_line(&item.title, &format!("{prefix}.title"), 256)?;
            if item.title.chars().count() > MAX_GENERIC_CHIPS_TITLE_CHARS {
                section_chips_overflow = true;
            }
            if let Some(sub) = &item.subtitle {
                validate_single_line(sub, &format!("{prefix}.subtitle"), 256)?;
            }
            if let Some(image) = &item.image {
                image.validate(&format!("{prefix}.image"))?;
            }
            if item.badges.len() > MAX_GENERIC_BADGES {
                return Err(format!(
                    "{prefix}.badges 最多允许 {MAX_GENERIC_BADGES} 个，当前为 {} 个",
                    item.badges.len()
                ));
            }
            for (b_idx, badge) in item.badges.iter().enumerate() {
                validate_single_line(badge, &format!("{prefix}.badges[{b_idx}]"), 64)?;
                if badge.chars().count() > MAX_GENERIC_BADGE_CHARS {
                    return Err(format!(
                        "{prefix}.badges[{b_idx}] 超过 {MAX_GENERIC_BADGE_CHARS} 个字符上限"
                    ));
                }
            }
            for (id_key, id_val) in &item.identities {
                validate_single_line(id_val, &format!("{prefix}.identities.{id_key:?}"), 128)?;
            }
            match &mut item.open {
                GenericItemOpen::Download {
                    url,
                    headers,
                    expected_checksum,
                } => {
                    if let Some(u) = url {
                        validate_http_url(u, &format!("{prefix}.open.url"))?;
                    }
                    let validated = validate_headers(
                        std::mem::take(headers),
                        &format!("{prefix}.open.headers"),
                    )?;
                    *headers = validated.into_iter().collect();
                    if let Some(raw_sum) = expected_checksum.as_deref() {
                        let norm = normalize_expected_checksum(raw_sum)
                            .ok_or_else(|| format!("{prefix}.open.expected_checksum 格式不合法"))?;
                        *expected_checksum = Some(norm);
                    }
                }
                GenericItemOpen::Page { target } | GenericItemOpen::Expand { target } => {
                    validate_single_line(target, &format!("{prefix}.open.target"), 512)?;
                }
            }
        }

        // chips 视图下任一条目标题超过 6 个字符时宿主自动退回 rows
        match section.view {
            Some(GenericView::Chips) if section_chips_overflow => {
                section.view = Some(GenericView::Rows);
            }
            None if page.view == GenericView::Chips && section_chips_overflow => {
                page_level_chips_overflow = true;
            }
            _ => {}
        }
    }
    if page_level_chips_overflow {
        page.view = GenericView::Rows;
    }
    Ok(())
}

/// `provides.cloud` 支持提交的云离线来源协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudScheme {
    Magnet,
    Ed2k,
    Torrent,
}

impl CloudScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            CloudScheme::Magnet => "magnet",
            CloudScheme::Ed2k => "ed2k",
            CloudScheme::Torrent => "torrent",
        }
    }
}

fn default_cloud_schemes() -> Vec<CloudScheme> {
    vec![CloudScheme::Magnet]
}

fn default_true_bool() -> bool {
    true
}

/// `provides.cloud`：通用云离线契约声明（第 1 版）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudContractSpec {
    #[serde(default = "default_contract_version")]
    pub version: u32,
    #[serde(default = "default_cloud_schemes", alias = "offload_schemes")]
    pub schemes: Vec<CloudScheme>,
    #[serde(default = "default_true_bool")]
    pub accounts: bool,
}

impl CloudContractSpec {
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version == 0 {
            return Err(ManifestError(
                "provides.cloud.version 须为正整数".to_owned(),
            ));
        }
        if self.schemes.is_empty() {
            return Err(ManifestError(
                "provides.cloud.schemes 不能为空（至少声明 magnet / ed2k / torrent 之一）"
                    .to_owned(),
            ));
        }
        let mut seen = BTreeSet::new();
        for scheme in &self.schemes {
            if !seen.insert(*scheme) {
                return Err(ManifestError(format!(
                    "provides.cloud.schemes 中包含重复项：{}",
                    scheme.as_str()
                )));
            }
        }
        Ok(())
    }

    pub fn supports_scheme(&self, scheme: CloudScheme) -> bool {
        self.schemes.contains(&scheme)
    }
}

/// `provides.cloud` 文件摘要算法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudChecksumAlgo {
    Md5,
    Sha1,
    Sha256,
    Gcid,
}

impl CloudChecksumAlgo {
    pub fn as_str(self) -> &'static str {
        match self {
            CloudChecksumAlgo::Md5 => "md5",
            CloudChecksumAlgo::Sha1 => "sha1",
            CloudChecksumAlgo::Sha256 => "sha256",
            CloudChecksumAlgo::Gcid => "gcid",
        }
    }

    pub fn expected_hex_len(self) -> usize {
        match self {
            CloudChecksumAlgo::Md5 => 32,
            CloudChecksumAlgo::Sha1 | CloudChecksumAlgo::Gcid => 40,
            CloudChecksumAlgo::Sha256 => 64,
        }
    }
}

/// `provides.cloud` 单个文件的期望摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudChecksum {
    pub algorithm: CloudChecksumAlgo,
    pub value: String,
}

/// `cloud.offload` 的校验后返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudOffloadOutput {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `cloud.poll` 返回的云端离线任务阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudPollPhase {
    Queued,
    Running,
    Paused,
    Complete,
    Failed,
    Missing,
}

/// `cloud.poll` 的校验后返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudPollOutput {
    pub phase: CloudPollPhase,
    pub progress: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `cloud.files` 返回的单个云端文件元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudFileItem {
    pub id: String,
    /// 相对根目录的路径（以 `/` 分隔，单文件时可为空串或文件名）。
    pub path: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<CloudChecksum>,
    pub complete: bool,
    pub trashed: bool,
}

/// `cloud.files` 的校验后返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudFilesOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_name: Option<String>,
    pub is_folder: bool,
    pub files: Vec<CloudFileItem>,
}

/// `cloud.link` 的校验后返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudLinkOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    pub trashed: bool,
    pub gone: bool,
}

/// `cloud.cleanup` 的校验后返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudCleanupOutput {
    pub cleaned: bool,
}

/// 解析并校验 `cloud.offload` 的 `ok` 载荷。
pub fn parse_cloud_offload_ok(value: serde_json::Value) -> Result<CloudOffloadOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        job_id: String,
        #[serde(default)]
        name: Option<String>,
    }
    let raw: Raw = serde_json::from_value(value)
        .map_err(|err| format!("cloud.offload 响应格式错误：{err}"))?;
    validate_single_line(&raw.job_id, "cloud.offload.job_id", 256)?;
    let name = match raw.name {
        Some(n) if !n.trim().is_empty() => {
            validate_single_line(&n, "cloud.offload.name", 512)?;
            Some(n)
        }
        _ => None,
    };
    Ok(CloudOffloadOutput {
        job_id: raw.job_id,
        name,
    })
}

/// 解析并校验 `cloud.poll` 的 `ok` 载荷。
pub fn parse_cloud_poll_ok(value: serde_json::Value) -> Result<CloudPollOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        phase: CloudPollPhase,
        #[serde(default)]
        progress: u8,
        #[serde(default)]
        file_ref: Option<String>,
        #[serde(default)]
        message: Option<String>,
    }
    let raw: Raw =
        serde_json::from_value(value).map_err(|err| format!("cloud.poll 响应格式错误：{err}"))?;
    let progress = raw.progress.min(100);
    if let Some(fref) = &raw.file_ref {
        validate_single_line(fref, "cloud.poll.file_ref", 256)?;
    }
    let message = match raw.message {
        Some(m) if !m.trim().is_empty() => {
            validate_multiline(&m, "cloud.poll.message", 1024)?;
            Some(m)
        }
        _ => None,
    };
    Ok(CloudPollOutput {
        phase: raw.phase,
        progress,
        file_ref: raw.file_ref,
        message,
    })
}

/// 解析并校验 `cloud.files` 的 `ok` 载荷。
pub fn parse_cloud_files_ok(value: serde_json::Value) -> Result<CloudFilesOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawFile {
        id: String,
        #[serde(default)]
        path: String,
        size: u64,
        #[serde(default)]
        checksum: Option<CloudChecksum>,
        #[serde(default = "default_true_bool")]
        complete: bool,
        #[serde(default)]
        trashed: bool,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        #[serde(default)]
        root_name: Option<String>,
        #[serde(default)]
        is_folder: bool,
        files: Vec<RawFile>,
    }
    let raw: Raw =
        serde_json::from_value(value).map_err(|err| format!("cloud.files 响应格式错误：{err}"))?;
    if let Some(root_name) = &raw.root_name {
        validate_single_line(root_name, "cloud.files.root_name", 512)?;
    }
    if raw.files.len() > 20_000 {
        return Err("cloud.files.files 数量超出 20000 条上限".to_owned());
    }
    let mut files = Vec::with_capacity(raw.files.len());
    for (idx, item) in raw.files.into_iter().enumerate() {
        validate_single_line(&item.id, &format!("cloud.files.files[{idx}].id"), 256)?;
        validate_path_string(&item.path, &format!("cloud.files.files[{idx}].path"))?;
        let checksum = match item.checksum {
            Some(cs) => {
                let hex = cs.value.trim().to_ascii_lowercase();
                if hex.len() != cs.algorithm.expected_hex_len()
                    || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(format!(
                        "cloud.files.files[{idx}].checksum 的 {} 摘要长度或十六进制格式不合法",
                        cs.algorithm.as_str()
                    ));
                }
                Some(CloudChecksum {
                    algorithm: cs.algorithm,
                    value: hex,
                })
            }
            None => None,
        };
        files.push(CloudFileItem {
            id: item.id,
            path: item.path,
            size: item.size,
            checksum,
            complete: item.complete,
            trashed: item.trashed,
        });
    }
    Ok(CloudFilesOutput {
        root_name: raw.root_name,
        is_folder: raw.is_folder,
        files,
    })
}

/// 解析并校验 `cloud.link` 的 `ok` 载荷。
pub fn parse_cloud_link_ok(value: serde_json::Value) -> Result<CloudLinkOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        trashed: bool,
        #[serde(default)]
        gone: bool,
    }
    let raw: Raw =
        serde_json::from_value(value).map_err(|err| format!("cloud.link 响应格式错误：{err}"))?;
    if !raw.trashed && !raw.gone {
        let Some(url) = raw.url.as_deref() else {
            return Err("cloud.link 未标明 trashed/gone 时必须提供 url".to_owned());
        };
        validate_http_url(url, "cloud.link.url")?;
    } else if let Some(url) = raw.url.as_deref() {
        validate_http_url(url, "cloud.link.url")?;
    }
    let headers = validate_headers(raw.headers, "cloud.link.headers")?;
    Ok(CloudLinkOutput {
        url: raw.url,
        headers,
        trashed: raw.trashed,
        gone: raw.gone,
    })
}

/// 解析并校验 `cloud.cleanup` 的 `ok` 载荷。
pub fn parse_cloud_cleanup_ok(value: serde_json::Value) -> Result<CloudCleanupOutput, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        #[serde(default = "default_true_bool")]
        cleaned: bool,
    }
    let raw: Raw = serde_json::from_value(value)
        .map_err(|err| format!("cloud.cleanup 响应格式错误：{err}"))?;
    Ok(CloudCleanupOutput {
        cleaned: raw.cleaned,
    })
}

// ---------------------------------------------------------------------------
// 公共边界校验辅助函数
// ---------------------------------------------------------------------------

/// 校验单行非空纯文本（无控制字符，UTF-8 长度不超过 `max_bytes`）。
fn validate_single_line(text: &str, what: &str, max_bytes: usize) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > max_bytes || text.chars().any(char::is_control) {
        return Err(format!(
            "{what} 须为非空单行纯文本且不超过 {max_bytes} 字节"
        ));
    }
    Ok(())
}

/// 校验多行纯文本（允许换行 `\n` 与制表符 `\t`，拒绝其余控制字符，UTF-8 长度不超过 `max_bytes`）。
fn validate_multiline(text: &str, what: &str, max_bytes: usize) -> Result<(), String> {
    if text.trim().is_empty()
        || text.len() > max_bytes
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(format!(
            "{what} 须为非空纯文本（不含非法控制字符）且不超过 {max_bytes} 字节"
        ));
    }
    Ok(())
}

/// 校验分页游标（不透明字符串，非空、无控制字符、UTF-8 长度 `<= 256` 字节）。
pub fn validate_cursor(cursor: &str, field: &str) -> Result<(), String> {
    if cursor.is_empty() || cursor.len() > MAX_CURSOR_BYTES || cursor.chars().any(char::is_control)
    {
        return Err(format!(
            "{field} 须为非空、无控制字符且不超过 {MAX_CURSOR_BYTES} 字节的不透明游标"
        ));
    }
    Ok(())
}

/// 校验存储路径字符串（允许空串表示根目录，不允许控制字符或过长路径）。
pub fn validate_path_string(path: &str, field: &str) -> Result<(), String> {
    if path.len() > 2048 || path.chars().any(char::is_control) {
        return Err(format!("{field} 不能含控制字符且不超过 2048 字节"));
    }
    Ok(())
}

/// 校验下载 URL：仅允许 `http://` 或 `https://` 且包含有效主机。
pub fn validate_http_url(raw: &str, field: &str) -> Result<(), String> {
    let parsed = Url::parse(raw).map_err(|err| format!("{field} 不是合法 URL：{err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("{field} 仅允许 http:// 或 https:// 网址"));
    }
    Ok(())
}

/// 插件本地 `cache/` 沙箱图片引用的协议前缀。
pub const PLUGIN_CACHE_IMAGE_PREFIX: &str = "cache://";
/// 插件清单声明的包内光栅图标哨兵引用（由宿主读取已验证的 `manifest.icon` 相对路径）。
pub const PLUGIN_MANIFEST_ICON_URI: &str = "icon://manifest";

/// 校验契约图片 URL：严格仅允许 `https://`、包含有效主机且禁止 userinfo。
pub fn validate_https_image_url(raw: &str, field: &str) -> Result<(), String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{field} 不能包含控制字符"));
    }
    let parsed = Url::parse(raw).map_err(|err| format!("{field} 不是合法 URL：{err}"))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(format!("{field} 仅允许 https:// 图片地址"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{field} 禁止在图片 URL 中携带凭据"));
    }
    Ok(())
}

/// 校验公网封面图片 URL：允许无凭据的 `http://` 与 `https://`、有效主机且禁止控制字符（宿主代理仍强制执行完整 SSRF 与光栅魔数校验）。
pub fn validate_public_image_url(raw: &str, field: &str) -> Result<(), String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{field} 不能包含控制字符"));
    }
    let parsed = Url::parse(raw).map_err(|err| format!("{field} 不是合法 URL：{err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("{field} 仅允许 http:// 或 https:// 图片地址"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{field} 禁止在图片 URL 中携带凭据"));
    }
    Ok(())
}

/// 校验影视封面图片引用：允许无凭据公网 `http://` / `https://` 或插件沙箱 `cache://` 相对路径。
pub fn validate_video_poster_ref(raw: &str, field: &str) -> Result<(), String> {
    if raw.starts_with(PLUGIN_CACHE_IMAGE_PREFIX) {
        return validate_contract_image_ref(raw, field);
    }
    validate_public_image_url(raw, field)
}

/// 校验契约图片引用：允许无凭据 `https://` URL，或指向插件自身 `cache/` 沙箱内的 `cache://<相对路径>`。
pub fn validate_contract_image_ref(raw: &str, field: &str) -> Result<(), String> {
    if let Some(rel) = raw.strip_prefix(PLUGIN_CACHE_IMAGE_PREFIX) {
        if rel.is_empty() || rel.len() > 512 {
            return Err(format!(
                "{field} 的 cache:// 相对路径长度须在 1..=512 字节之间"
            ));
        }
        if rel.chars().any(char::is_control)
            || rel.contains('\\')
            || rel.contains('?')
            || rel.contains('#')
            || rel.starts_with('/')
            || rel.ends_with('/')
        {
            return Err(format!("{field} 包含不合法的 cache:// 相对路径字符"));
        }
        for segment in rel.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(format!("{field} 禁止包含空段或路径穿越段"));
            }
        }
        return Ok(());
    }
    validate_https_image_url(raw, field)
}

/// 校验插件返回的附加请求头：过滤非法控制字符，拒绝空头名与危险换行注入。
fn validate_headers(
    headers: BTreeMap<String, String>,
    field: &str,
) -> Result<Vec<(String, String)>, String> {
    if headers.len() > 32 {
        return Err(format!("{field} 最多允许 32 个请求头"));
    }
    let mut out = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(format!("{field} 包含不合法的请求头名称 {name:?}"));
        }
        if value.len() > 8192 || value.chars().any(char::is_control) {
            return Err(format!("{field}.{name} 包含控制字符或超过长度上限"));
        }
        out.push((name, value));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generic_page_enforces_closed_attrs_limits_https_and_chips_fallback() {
        let valid = json!({
            "title": "Releases",
            "header": {
                "title": "solen-app/solen",
                "description": "Solen release archive",
                "image": { "url": "https://cdn.example.org/icon.png", "aspect": "icon" },
                "attrs": { "stars": 1200, "license": "MIT", "updated_at": "2026-12-24T00:00:00Z" }
            },
            "view": "chips",
            "columns": ["size", "downloads", "updated_at"],
            "filters": [
                {
                    "id": "kind",
                    "label": "类型",
                    "type": "select",
                    "options": [{ "id": "all", "label": "全部" }],
                    "value": "all"
                }
            ],
            "tabs": {
                "value": "releases",
                "options": [
                    { "id": "releases", "label": "发行版", "count": 5 },
                    { "id": "tags", "label": "标签" }
                ]
            },
            "sections": [
                {
                    "title": "标签",
                    "items": [
                        {
                            "id": "i1",
                            "title": "七个字以上的标题",
                            "badges": ["v0.7.12", "macOS"],
                            "attrs": { "size": 1024 },
                            "identities": { "sha256": "deadbeef" },
                            "open": { "kind": "download", "url": "https://cdn.example.org/a.dmg" }
                        }
                    ]
                }
            ],
            "next_cursor": "cursor-1"
        });
        let page = parse_generic_page_ok(valid).unwrap();
        assert_eq!(
            page.view,
            GenericView::Rows,
            "chips 标题超过 6 字符时应自动退回 rows"
        );

        // 短标题（<= 6 字符）保持 chips
        let short_chips = json!({
            "title": "短标签",
            "view": "chips",
            "sections": [
                {
                    "items": [
                        { "id": "c1", "title": "六字符以内", "open": { "kind": "page", "target": "t1" } }
                    ]
                }
            ]
        });
        assert_eq!(
            parse_generic_page_ok(short_chips).unwrap().view,
            GenericView::Chips
        );

        // 非封闭词表 attr 必须拒绝
        let unknown_attr = json!({
            "title": "Bad",
            "view": "rows",
            "sections": [{
                "items": [{
                    "id": "1",
                    "title": "a",
                    "attrs": { "custom_color": "red" },
                    "open": { "kind": "download" }
                }]
            }]
        });
        assert!(parse_generic_page_ok(unknown_attr).is_err());

        // Image.url 非 https 必须拒绝
        let http_image = json!({
            "title": "BadImg",
            "view": "grid",
            "sections": [{
                "items": [{
                    "id": "1",
                    "title": "a",
                    "image": { "url": "http://example.org/a.png", "aspect": "square" },
                    "open": { "kind": "download" }
                }]
            }]
        });
        assert!(parse_generic_page_ok(http_image).is_err());

        // columns > 3、filters > 4、tabs > 12、badges > 3、badge > 12 字符、description > 600、next_cursor > 256 字节均拒绝
        let too_many_cols = json!({
            "title": "Cols",
            "view": "rows",
            "columns": ["size", "downloads", "stars", "likes"],
            "sections": []
        });
        assert!(parse_generic_page_ok(too_many_cols).is_err());

        let too_long_desc = json!({
            "title": "Desc",
            "header": { "title": "H", "description": "字".repeat(601) },
            "view": "rows",
            "sections": []
        });
        assert!(parse_generic_page_ok(too_long_desc).is_err());

        let too_long_cursor = json!({
            "title": "Cur",
            "view": "rows",
            "sections": [],
            "next_cursor": "a".repeat(257)
        });
        assert!(parse_generic_page_ok(too_long_cursor).is_err());

        let too_long_badge = json!({
            "title": "Badge",
            "view": "rows",
            "sections": [{
                "items": [{
                    "id": "1",
                    "title": "a",
                    "badges": ["超过十二个字符的徽章文本啦"],
                    "open": { "kind": "download" }
                }]
            }]
        });
        assert!(parse_generic_page_ok(too_long_badge).is_err());
    }

    #[test]
    fn resolve_url_and_storage_parsers_validate_variants_and_bounds() {
        let open_storage = json!({
            "open": { "storage": { "account": "u1", "root": "drive", "path": "/docs" } }
        });
        assert_eq!(
            parse_resolve_url_ok(open_storage).unwrap(),
            ResolveUrlOutput::Open(ContainerRef::Storage(StorageContainerRef {
                account: Some("u1".to_owned()),
                root: "drive".to_owned(),
                path: "/docs".to_owned(),
            }))
        );

        let both = json!({
            "download": [{ "url": "https://example.org/a.zip" }],
            "open": { "generic": { "target": "repo/a" } }
        });
        assert!(parse_resolve_url_ok(both).is_err());

        let list_ok = json!({
            "entries": [{
                "name": "a.mp4",
                "path": "/a.mp4",
                "dir": false,
                "size": 100,
                "thumb": "https://cdn.example.org/t.jpg"
            }],
            "next": "p2"
        });
        assert_eq!(parse_storage_list_ok(list_ok).unwrap().entries.len(), 1);

        let bad_thumb = json!({
            "entries": [{
                "name": "a.mp4",
                "path": "/a.mp4",
                "dir": false,
                "thumb": "http://cdn.example.org/t.jpg"
            }]
        });
        assert!(parse_storage_list_ok(bad_thumb).is_err());

        let roots_ok = json!({
            "roots": [{
                "id": "chat:1",
                "name": "Channel",
                "kind": "group",
                "thumb": "cache://avatars/chat_1.jpg"
            }]
        });
        let roots = parse_storage_roots_ok(roots_ok).unwrap();
        assert_eq!(
            roots[0].thumb.as_deref(),
            Some("cache://avatars/chat_1.jpg")
        );

        for bad_cache in [
            "cache://",
            "cache:///abs.jpg",
            "cache://../secret.jpg",
            "cache://avatars/../secret.jpg",
            "cache://avatars\\a.jpg",
            "cache://avatars/a.jpg?x=1",
        ] {
            assert!(
                validate_contract_image_ref(bad_cache, "thumb").is_err(),
                "{bad_cache} 应被拒绝"
            );
        }
        assert!(validate_contract_image_ref("cache://thumbs/42.jpg", "thumb").is_ok());
    }

    #[test]
    fn postprocess_contract_and_param_validation_covers_all_types_and_bounds() {
        assert!(FiniteF64::new(f64::NAN).is_err());
        assert!(FiniteF64::new(f64::INFINITY).is_err());
        let zero = FiniteF64::new(-0.0).unwrap();
        assert_eq!(zero, FiniteF64::new(0.0).unwrap());

        let action = PostprocessActionSpec {
            id: "enhance".to_owned(),
            title: "画质增强".to_owned(),
            title_i18n: Translations::default(),
            description: Some("通用后处理测试动作".to_owned()),
            description_i18n: Translations::default(),
            badge: Some("测试".to_owned()),
            badge_i18n: Translations::default(),
            input_kinds: vec![PostprocessMediaKind::Video, PostprocessMediaKind::Audio],
            extensions: vec!["mp4".to_owned(), "mkv".to_owned()],
            mime_types: vec!["video/mp4".to_owned()],
            lossless: false,
            output_ext: Some("mp4".to_owned()),
            params: vec![
                PostprocessParamSpec::Select {
                    key: "mode".to_owned(),
                    label: "模式".to_owned(),
                    label_i18n: Translations::default(),
                    options: vec![
                        PostprocessParamOption {
                            value: "fast".to_owned(),
                            label: "快".to_owned(),
                            label_i18n: Translations::default(),
                        },
                        PostprocessParamOption {
                            value: "quality".to_owned(),
                            label: "高".to_owned(),
                            label_i18n: Translations::default(),
                        },
                    ],
                    default: "fast".to_owned(),
                },
                PostprocessParamSpec::Bool {
                    key: "denoise".to_owned(),
                    label: "降噪".to_owned(),
                    label_i18n: Translations::default(),
                    default: true,
                },
                PostprocessParamSpec::Int {
                    key: "threads".to_owned(),
                    label: "线程".to_owned(),
                    label_i18n: Translations::default(),
                    default: 4,
                    min: Some(1),
                    max: Some(16),
                    step: Some(1),
                },
                PostprocessParamSpec::Float {
                    key: "strength".to_owned(),
                    label: "强度".to_owned(),
                    label_i18n: Translations::default(),
                    default: FiniteF64::new(0.5).unwrap(),
                    min: Some(FiniteF64::new(0.0).unwrap()),
                    max: Some(FiniteF64::new(1.0).unwrap()),
                    step: Some(FiniteF64::new(0.1).unwrap()),
                },
                PostprocessParamSpec::String {
                    key: "tag".to_owned(),
                    label: "标签".to_owned(),
                    label_i18n: Translations::default(),
                    default: "ok".to_owned(),
                    placeholder: None,
                    placeholder_i18n: Translations::default(),
                },
            ],
        };

        let spec = PostprocessContractSpec {
            version: 1,
            actions: vec![action.clone()],
        };
        assert!(spec.validate().is_ok());
        assert_eq!(
            action.params[0].default_json(),
            serde_json::Value::String("fast".to_owned())
        );
        assert_eq!(
            action.params[1].default_json(),
            serde_json::Value::Bool(true)
        );
        assert_eq!(action.params[2].default_json(), serde_json::Value::from(4));
        assert!(action.params[3].default_json().as_f64().is_some());
        assert_eq!(
            action.params[4].default_json(),
            serde_json::Value::String("ok".to_owned())
        );

        // 合法全量参数归一化与缺省补齐
        let normalized = action
            .validate_and_normalize_params(&BTreeMap::from([
                ("mode".to_owned(), json!("quality")),
                ("denoise".to_owned(), json!(false)),
                ("threads".to_owned(), json!(8)),
                ("strength".to_owned(), json!(0.75)),
            ]))
            .unwrap();
        assert_eq!(normalized.get("mode").unwrap(), &json!("quality"));
        assert_eq!(normalized.get("tag").unwrap(), &json!("ok"));

        // 各类非法值均应被拒绝
        for bad in [
            BTreeMap::from([("unknown_key".to_owned(), json!(1))]),
            BTreeMap::from([("mode".to_owned(), json!("invalid"))]),
            BTreeMap::from([("mode".to_owned(), json!(123))]),
            BTreeMap::from([("denoise".to_owned(), json!("yes"))]),
            BTreeMap::from([("threads".to_owned(), json!(0))]),
            BTreeMap::from([("threads".to_owned(), json!(32))]),
            BTreeMap::from([("threads".to_owned(), json!("4"))]),
            BTreeMap::from([("strength".to_owned(), json!(-0.5))]),
            BTreeMap::from([("strength".to_owned(), json!(1.5))]),
            BTreeMap::from([("strength".to_owned(), json!("high"))]),
            BTreeMap::from([("tag".to_owned(), json!(99))]),
            BTreeMap::from([("tag".to_owned(), json!("bad\0char"))]),
        ] {
            assert!(
                action.validate_and_normalize_params(&bad).is_err(),
                "非法参数应被拒绝：{bad:?}"
            );
        }

        // 清单层非法定义均应被拒绝：空动作列表、重复动作 ID、危险输出扩展名、上下界倒挂
        assert!(
            PostprocessContractSpec {
                version: 1,
                actions: vec![]
            }
            .validate()
            .is_err()
        );
        assert!(
            PostprocessContractSpec {
                version: 1,
                actions: vec![action.clone(), action.clone()]
            }
            .validate()
            .is_err()
        );
        let mut bad_ext = action.clone();
        bad_ext.output_ext = Some("exe".to_owned());
        assert!(
            PostprocessContractSpec {
                version: 1,
                actions: vec![bad_ext]
            }
            .validate()
            .is_err()
        );
        let mut bad_range = action;
        bad_range.params = vec![PostprocessParamSpec::Int {
            key: "n".to_owned(),
            label: "N".to_owned(),
            label_i18n: Translations::default(),
            default: 5,
            min: Some(10),
            max: Some(1),
            step: Some(1),
        }];
        assert!(
            PostprocessContractSpec {
                version: 1,
                actions: vec![bad_range]
            }
            .validate()
            .is_err()
        );

        // 运行期返回不安全扩展名（含大小写变体 .exe / .EXE / .Command）必须拦截
        let tmp = std::env::temp_dir().join(format!("solen-pp-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        for bad_name in ["payload.exe", "payload.EXE", "script.Command"] {
            let bad_path = tmp.join(bad_name);
            std::fs::write(&bad_path, b"MZ-fake").unwrap();
            assert!(
                parse_postprocess_run_ok(json!({ "output": bad_name }), &tmp).is_err(),
                "运行期返回 {bad_name} 输出应被拦截"
            );
        }
        let ok_mp4 = tmp.join("result.mp4");
        std::fs::write(&ok_mp4, b"ok-video").unwrap();
        assert!(parse_postprocess_run_ok(json!({ "output": "result.mp4" }), &tmp).is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn video_and_torrent_contracts_open_isomorphic_and_validated() {
        assert!(ContractKind::Video.is_runtime_open());
        assert!(ContractKind::Torrent.is_runtime_open());
        let hello = runtime_hello_contracts();
        assert_eq!(hello.get("video"), Some(&vec![CONTRACT_VERSION_1]));
        assert_eq!(hello.get("torrent"), Some(&vec![CONTRACT_VERSION_1]));

        // TorrentContractSpec 与 VideoContractSpec 同构：默认 search=true，支持 instances 与 i18n
        let provides: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "files": true,
                "instances": {
                    "import": "lines",
                    "fields": [
                        { "type": "text", "key": "api", "label": "API", "label_i18n": { "en": "Endpoint" } },
                        { "type": "password", "key": "api_key", "label": "Key" },
                        { "type": "toggle", "key": "adult", "label": "成人内容" }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(provides.validate().is_ok());
        assert!(provides.contributes_torrent());
        assert!(provides.uses_i18n());
        assert!(provides.torrent.as_ref().unwrap().search);

        // validate_instance 强类型校验
        assert_eq!(
            parse_validate_instance_ok(json!({ "ok": true, "name": "Node A" })).unwrap(),
            ValidateInstanceOutput::Ok {
                name: "Node A".to_owned()
            }
        );
        assert_eq!(
            parse_validate_instance_ok(json!({ "ok": false, "reason": "超时" })).unwrap(),
            ValidateInstanceOutput::Failed {
                reason: "超时".to_owned()
            }
        );
        assert!(parse_validate_instance_ok(json!({ "ok": true })).is_err());
        assert!(parse_validate_instance_ok(json!({ "ok": false })).is_err());

        // 40 位 hex 与 32 位 base32 infohash 规范化
        assert_eq!(
            normalize_infohash("ABCDEF0123456789ABCDEF0123456789ABCDEF01"),
            Some("abcdef0123456789abcdef0123456789abcdef01".to_owned())
        );
        // 20 字节全 0x00 的 RFC 4648 base32 为 32 个 'A'
        assert_eq!(
            normalize_infohash("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            Some("0000000000000000000000000000000000000000".to_owned())
        );
        assert_eq!(normalize_infohash("not-a-hash"), None);

        // torrent.search 解析校验
        let bt = parse_torrent_search_ok(json!({
            "torrents": [{
                "name": "Sintel 4K",
                "infohash": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "size": 1024,
                "seeders": 42,
                "leechers": 3
            }]
        }))
        .unwrap();
        assert_eq!(
            bt.torrents[0].infohash,
            "0000000000000000000000000000000000000000"
        );

        // video.categories / video.works / video.detail / video.resolve 校验
        let cats = parse_video_categories_ok(json!({
            "categories": [{
                "id": "movie",
                "label": "电影",
                "kind": "movie",
                "children": [{ "id": "scifi", "label": "科幻" }]
            }],
            "filters": {
                "regions": ["中国大陆", "美国"],
                "years": ["2026", "2025"],
                "sorts": [{ "id": "latest", "label": "最新更新" }]
            }
        }))
        .unwrap();
        assert_eq!(cats.categories.len(), 1);
        assert_eq!(cats.categories[0].children.len(), 1);
        assert_eq!(cats.filters.as_ref().unwrap().regions.len(), 2);

        // 兼容旧版直接数组且不含 filters 的返回
        let legacy_cats = parse_video_categories_ok(json!([
            { "id": "1", "label": "电影", "kind": "movie" },
            { "id": "6", "label": "动作片", "kind": "movie", "parent_id": "1" }
        ]))
        .unwrap();
        assert_eq!(legacy_cats.categories.len(), 2);
        assert_eq!(legacy_cats.categories[1].parent_id.as_deref(), Some("1"));
        assert!(legacy_cats.filters.is_none());

        let works = parse_video_works_ok(json!({
            "works": [{
                "id": "w1",
                "title": "星际信标",
                "year": 2026,
                "kind": "series",
                "poster": "",
                "identities": { "tmdb": "284910", "imdb": "tt3109482" }
            }]
        }))
        .unwrap();
        assert_eq!(works.works[0].poster, None);

        let detail = parse_video_detail_ok(json!({
            "work": { "id": "w1", "title": "星际信标", "kind": "series" },
            "lines": [{
                "id": "l1",
                "name": "主线",
                "format": "m3u8",
                "quality": "4K",
                "episodes": [{ "id": "e1", "name": "E01" }]
            }]
        }))
        .unwrap();
        assert_eq!(detail.lines[0].episodes.len(), 1);

        let resolved = parse_video_resolve_ok(json!({
            "url": "https://cdn.example.org/e1.m3u8",
            "headers": { "Referer": "https://cdn.example.org/" },
            "kind": "hls"
        }))
        .unwrap();
        assert_eq!(resolved.kind, VideoResolveKind::Hls);

        let files = parse_torrent_files_ok(json!({
            "files": [{ "path": "Sintel/Sintel.mkv", "size": 2048 }]
        }))
        .unwrap();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn instance_presets_validate_ids_names_fields_and_forbid_password_values() {
        let valid: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [
                        { "key": "kind", "type": "text", "label": "类型" },
                        { "key": "api", "type": "text", "label": "接口地址", "required": true },
                        { "key": "api_key", "type": "password", "label": "密钥" }
                    ],
                    "presets": [
                        {
                            "id": "knaben",
                            "name": "Knaben 综合聚合",
                            "name_i18n": {
                                "zh-Hans": "Knaben 综合聚合",
                                "zh-Hant": "Knaben 綜合聚合",
                                "en": "Knaben"
                            },
                            "enabled": true,
                            "fields": {
                                "kind": "knaben",
                                "api": "https://api.knaben.org/v1",
                                "api_key": ""
                            }
                        }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(valid.validate().is_ok());
        assert!(valid.uses_i18n());

        // 重复 preset.id 被拒绝
        let dup_id: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [{ "key": "api", "type": "text", "label": "API" }],
                    "presets": [
                        { "id": "knaben", "name": "A", "fields": { "api": "https://a.example" } },
                        { "id": "knaben", "name": "B", "fields": { "api": "https://b.example" } }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(dup_id.validate().is_err());

        // 未声明的 fields 键被拒绝
        let unknown_key: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [{ "key": "api", "type": "text", "label": "API" }],
                    "presets": [
                        { "id": "knaben", "name": "A", "fields": { "undeclared": "1" } }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(unknown_key.validate().is_err());

        // password 字段非空预置值被拒绝
        let non_empty_pw: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [
                        { "key": "api", "type": "text", "label": "API" },
                        { "key": "api_key", "type": "password", "label": "Key" }
                    ],
                    "presets": [
                        {
                            "id": "jackett",
                            "name": "Jackett",
                            "fields": { "api": "https://j.example", "api_key": "secret-123" }
                        }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(non_empty_pw.validate().is_err());

        // 非法或超长 name 被拒绝
        let bad_name: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [{ "key": "api", "type": "text", "label": "API" }],
                    "presets": [
                        { "id": "knaben", "name": "Bad\nName", "fields": { "api": "https://a.example" } }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(bad_name.validate().is_err());

        // enum 字段合法预置值通过，非法选项或非字符串值被拒绝
        let valid_enum: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [{
                        "key": "kind",
                        "type": "enum",
                        "label": "协议",
                        "value": "auto",
                        "options": [
                            { "value": "auto", "label": "自动" },
                            { "value": "knaben", "label": "Knaben" }
                        ]
                    }],
                    "presets": [
                        { "id": "knaben", "name": "Knaben", "fields": { "kind": "knaben" } }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(valid_enum.validate().is_ok());
        assert!(valid_enum.uses_instance_presets());

        let invalid_enum: ProvidesSpec = serde_json::from_value(json!({
            "torrent": {
                "version": 1,
                "instances": {
                    "fields": [{
                        "key": "kind",
                        "type": "enum",
                        "label": "协议",
                        "value": "auto",
                        "options": [
                            { "value": "auto", "label": "自动" },
                            { "value": "knaben", "label": "Knaben" }
                        ]
                    }],
                    "presets": [
                        { "id": "knaben", "name": "Knaben", "fields": { "kind": "unknown_kind" } }
                    ]
                }
            }
        }))
        .unwrap();
        assert!(invalid_enum.validate().is_err());
    }

    #[test]
    fn cloud_contract_spec_accepts_schemes_and_offload_schemes_alias() {
        let by_schemes: CloudContractSpec = serde_json::from_value(json!({
            "version": 1,
            "schemes": ["magnet", "torrent"]
        }))
        .unwrap();
        assert_eq!(
            by_schemes.schemes,
            vec![CloudScheme::Magnet, CloudScheme::Torrent]
        );

        let by_alias: CloudContractSpec = serde_json::from_value(json!({
            "version": 1,
            "offload_schemes": ["magnet", "ed2k"]
        }))
        .unwrap();
        assert_eq!(
            by_alias.schemes,
            vec![CloudScheme::Magnet, CloudScheme::Ed2k]
        );
        assert!(by_alias.validate().is_ok());
    }
}
