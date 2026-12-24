//! 插件仓库的索引（`index-v2.json` 与旧版 `index.json`，格式见 `PLUGINS.md` 第 7.3 节）：
//! - `index.json`（version 1）：供 0.6.x 旧宿主使用，每条渠道仅列旧客户端可解析安装的一版。
//! - `index-v2.json`（version 2）：每条渠道按发布先后从新到旧保留多个可安装版本，每版自带兼容要求、运行时、
//!   权限、认领规则、包地址、大小、SHA-256 与依赖信息；新宿主先筛选兼容版本，再使用选中版本的权限与认领规则。

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use url::Url;

use crate::compat::{
    HostCompat, IncompatReason, MIN_CAPABILITY_SOLEN_VERSION, MIN_PROTOCOL_V3_SOLEN_VERSION,
    SolenVersion,
};
use crate::contracts::{CONTRACT_VERSION_1, ProvidesSpec};
use crate::lock::{is_https_or_loopback, is_sha256, url_field};
use crate::manifest::{
    ClaimRule, ManifestError, Op, PROTOCOL_V3, Permission, RuntimeKind, Translations,
    validate_claim_rules, validate_identifier, validate_version,
};

/// 兼容的旧版索引格式版本（`index.json`）。
const INDEX_VERSION_V1: u32 = 1;
/// 新版多版本兼容索引格式版本（`index-v2.json`）。
const INDEX_VERSION_V2: u32 = 2;

/// 一个插件仓库的索引（已统一归一化为每条渠道按发布时间从新到旧排列的候选版本列表）。
#[derive(Debug, Clone, PartialEq)]
pub struct Index {
    /// 原始索引格式版本（1 或 2）
    pub version: u32,
    /// 仓库在 GitHub 上的 `<所有者>/<仓库>`
    pub repository: String,
    /// 生成的时刻（Unix 秒）
    pub generated_at: i64,
    /// 各插件，按仓库给的先后
    pub plugins: Vec<Listing>,
}

/// 索引里的一个插件。
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub id: String,
    pub name: String,
    pub name_i18n: Translations,
    pub author: Option<String>,
    pub description: Option<String>,
    pub description_i18n: Translations,
    pub ops: Vec<Op>,
    pub runtimes: Vec<RuntimeKind>,
    pub permissions: Vec<Permission>,
    /// 跟随上游发版的包名：它的新版本不经仓库维护者审阅即上架
    pub follow: Option<String>,
    pub has_settings: bool,
    pub default_channel: String,
    /// 默认渠道选中兼容版的认领（无兼容版时为空；安装与推荐均以选中版本的 `Release.claims` 为准）
    pub claims: Vec<ClaimRule>,
    pub readme_url: Option<String>,
    /// 每条渠道的候选发布包，按发布时间从新到旧排列（下标 0 最新）。
    pub channels: BTreeMap<String, Vec<Release>>,
    pub history: Vec<History>,
}

/// 一条渠道上的一个可安装版本包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// 上架的版本号（包里清单的 `version`）
    pub version: String,
    /// 跟随的上游包此版的版本；没声明跟随时为 None
    pub package_version: Option<String>,
    pub prerelease: bool,
    /// 打出这个包的提交
    pub commit: String,
    /// 包的 https 地址
    pub url: Url,
    pub size: u64,
    /// 包的 SHA-256，小写十六进制
    pub sha256: String,
    /// 各平台要装的依赖库：平台（目标三元组）到个数与大小
    pub wheels: BTreeMap<String, Wheels>,
    pub updated_at: i64,
    /// 通信协议版本（旧版 v1 索引固定为 1）
    pub protocol: u32,
    /// 最低 Solen 版本要求（旧包未声明时为 None）
    pub min_solen_version: Option<SolenVersion>,
    /// 可选界面协议版本（未声明时为 None）
    pub ui_version: Option<u32>,
    /// 已识别的操作声明
    pub ops: Vec<Op>,
    /// 原始操作名列表（用于识别未来宿主新增操作）
    pub raw_ops: Vec<String>,
    /// 已识别的运行时声明
    pub runtimes: Vec<RuntimeKind>,
    /// 原始运行时名列表
    pub raw_runtimes: Vec<String>,
    /// 已识别的权限声明
    pub permissions: Vec<Permission>,
    /// 原始权限名列表
    pub raw_permissions: Vec<String>,
    /// 跟随上游发版的包名
    pub follow: Option<String>,
    pub has_settings: bool,
    /// 此版本的声明式网址认领规则
    pub claims: Vec<ClaimRule>,
    /// 未来版本的认领结构当前宿主无法解析时的说明
    pub claims_unsupported: Option<String>,
    /// 协议 3 的 `provides` 契约声明（未声明或解析不兼容时为 None）
    pub provides: Option<ProvidesSpec>,
    /// 未来版本的契约结构或契约版本当前宿主不支持时的说明
    pub provides_unsupported: Option<String>,
    /// 此版本对应的 README 地址（未单列时回退到 `Listing.readme_url`）
    pub readme_url: Option<String>,
    /// 此版本可选覆写的名称/描述/作者（未单列时回退到 `Listing`）
    pub name: Option<String>,
    pub name_i18n: Translations,
    pub description: Option<String>,
    pub description_i18n: Translations,
    pub author: Option<String>,
}

/// 一个平台要装的依赖库的个数与总字节数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Wheels {
    pub count: u64,
    pub size: u64,
}

/// 版本记录的一条（仅用于展示）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct History {
    pub version: String,
    pub channel: String,
    pub published_at: i64,
    pub summary: String,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    pub summary_i18n: Translations,
}

fn deserialize_lossy_translations<'de, D>(deserializer: D) -> Result<Translations, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
    Translations::from_map_lossy(raw).map_err(serde::de::Error::custom)
}

/// 按渠道为指定宿主筛选兼容版本时的失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelSelectionError {
    /// 索引中该插件没有这条渠道。
    MissingChannel,
    /// 该渠道存在发布包，但均不兼容当前宿主；返回渠道最新一版的版本号与未满足的要求。
    Incompatible {
        latest_version: String,
        reason: IncompatReason,
    },
}

/// 已安装插件在当前渠道上的更新筛选结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCandidate<'a> {
    /// 渠道上有比当前已安装版本更晚发布的兼容新版本。
    Available(&'a Release),
    /// 已是最新兼容版，或当前已安装版本比最新兼容版更晚发布（不自动降级）。
    UpToDate,
    /// 索引中该插件没有这条渠道。
    MissingChannel,
    /// 当前渠道没有任何兼容当前宿主的版本。
    Incompatible {
        latest_version: &'a str,
        reason: IncompatReason,
    },
}

impl Release {
    /// 核对此版本是否兼容给定宿主 `host`。
    pub fn check_compat(&self, host: &HostCompat) -> Result<(), IncompatReason> {
        host.check_all(
            self.min_solen_version,
            self.protocol,
            self.ui_version,
            &self.raw_runtimes,
        )?;
        for raw in &self.raw_ops {
            if parse_op(raw).is_none() {
                return Err(IncompatReason::UnsupportedCapability {
                    detail: format!("未知操作 {raw}"),
                });
            }
        }
        for raw in &self.raw_permissions {
            if parse_permission(raw).is_none() {
                return Err(IncompatReason::UnsupportedCapability {
                    detail: format!("未知权限 {raw}"),
                });
            }
        }
        if let Some(detail) = &self.claims_unsupported {
            return Err(IncompatReason::UnsupportedCapability {
                detail: detail.clone(),
            });
        }
        if let Some(detail) = &self.provides_unsupported {
            return Err(IncompatReason::UnsupportedCapability {
                detail: detail.clone(),
            });
        }
        if let Some(provides) = &self.provides {
            let raw_contracts: BTreeMap<String, u32> = provides
                .declared_versions()
                .into_iter()
                .map(|(k, v)| (k.as_str().to_owned(), v))
                .collect();
            host.check_raw_contracts(&raw_contracts)?;
        }
        Ok(())
    }

    /// 此版本的展示名称与译文（缺省回退到插件级信息）。
    pub fn display_name<'a>(&'a self, listing: &'a Listing) -> (&'a str, &'a Translations) {
        match &self.name {
            Some(name) => (name.as_str(), &self.name_i18n),
            None => (listing.name.as_str(), &listing.name_i18n),
        }
    }

    /// 此版本的展示说明与译文（缺省回退到插件级信息）。
    pub fn display_description<'a>(
        &'a self,
        listing: &'a Listing,
    ) -> (Option<&'a str>, &'a Translations) {
        if self.description.is_some() || !self.description_i18n.is_empty() {
            (self.description.as_deref(), &self.description_i18n)
        } else {
            (listing.description.as_deref(), &listing.description_i18n)
        }
    }

    /// 此版本的作者（缺省回退到插件级信息）。
    pub fn display_author<'a>(&'a self, listing: &'a Listing) -> Option<&'a str> {
        self.author.as_deref().or(listing.author.as_deref())
    }

    /// 此版本的 README 地址（缺省回退到插件级信息）。
    pub fn effective_readme_url<'a>(&'a self, listing: &'a Listing) -> Option<&'a str> {
        self.readme_url.as_deref().or(listing.readme_url.as_deref())
    }
}

impl Index {
    /// 仓库 `repository`（`<所有者>/<仓库>`）旧版 `index.json` 的地址；`repository` 格式不合法时为 None。
    pub fn url(repository: &str) -> Option<Url> {
        release_asset_url(repository, "index.json")
    }

    /// 仓库 `repository`（`<所有者>/<仓库>`）新版 `index-v2.json` 的地址；`repository` 格式不合法时为 None。
    pub fn v2_url(repository: &str) -> Option<Url> {
        release_asset_url(repository, "index-v2.json")
    }

    /// 按当前默认宿主能力读出并核对索引（同时支持 version 1 与 version 2）。
    pub fn parse(bytes: &[u8]) -> Result<Index, ManifestError> {
        Self::parse_for_host(bytes, &HostCompat::current())
    }

    /// 按指定宿主能力 `host` 读出并核对索引（同时支持 version 1 与 version 2）。
    ///
    /// 对兼容当前宿主的候选版本严格校验操作、运行时、权限与认领规则；对明确超出当前宿主版本或协议能力的
    /// 未来候选版本保留其基础结构校验与不兼容原因，不阻断同索引内其他兼容包的解析与选包。
    pub fn parse_for_host(bytes: &[u8], host: &HostCompat) -> Result<Index, ManifestError> {
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        let header: Header = serde_json::from_slice(bytes)
            .map_err(|error| ManifestError(format!("插件仓库的索引认不出：{error}")))?;
        match header.version {
            INDEX_VERSION_V1 => parse_v1(bytes),
            INDEX_VERSION_V2 => parse_v2(bytes, host),
            other => Err(ManifestError(format!(
                "插件仓库的索引格式版本为 {other}，此应用仅支持 {INDEX_VERSION_V1} 或 {INDEX_VERSION_V2}"
            ))),
        }
    }

    /// 编号为 `id` 的插件。
    pub fn get(&self, id: &str) -> Option<&Listing> {
        self.plugins.iter().find(|listing| listing.id == id)
    }
}

impl Listing {
    /// 渠道 `channel` 下的全部候选版本（按发布先后从新到旧排列）；没有这条渠道时为 None。
    pub fn releases(&self, channel: &str) -> Option<&[Release]> {
        self.channels.get(channel).map(Vec::as_slice)
    }

    /// 在指定渠道 `channel` 中为宿主 `host` 选择最新兼容版（按列表先后取首个兼容版本）。
    pub fn select_release(
        &self,
        channel: &str,
        host: &HostCompat,
    ) -> Result<&Release, ChannelSelectionError> {
        let releases = self
            .channels
            .get(channel)
            .ok_or(ChannelSelectionError::MissingChannel)?;
        if let Some(release) = releases
            .iter()
            .find(|release| release.check_compat(host).is_ok())
        {
            return Ok(release);
        }
        let Some(latest) = releases.first() else {
            return Err(ChannelSelectionError::MissingChannel);
        };
        let reason = latest
            .check_compat(host)
            .expect_err("已确认渠道内无兼容版本");
        Err(ChannelSelectionError::Incompatible {
            latest_version: latest.version.clone(),
            reason,
        })
    }

    /// 在默认渠道下为宿主 `host` 选择最新兼容版。
    pub fn default_release(&self, host: &HostCompat) -> Result<&Release, ChannelSelectionError> {
        self.select_release(&self.default_channel, host)
    }

    /// 为已安装版本 `installed_version` 在当前渠道 `channel` 中查找更晚发布的兼容更新。
    ///
    /// 只在当前渠道内筛选，不跨渠道、不自动降级：若最新兼容版在渠道发布顺序中不晚于已安装版本，返回
    /// [`UpdateCandidate::UpToDate`]。
    pub fn select_update(
        &self,
        channel: &str,
        installed_version: &str,
        host: &HostCompat,
    ) -> UpdateCandidate<'_> {
        let Some(releases) = self.channels.get(channel) else {
            return UpdateCandidate::MissingChannel;
        };
        let Some((compat_idx, compat)) = releases
            .iter()
            .enumerate()
            .find(|(_, release)| release.check_compat(host).is_ok())
        else {
            let Some(latest) = releases.first() else {
                return UpdateCandidate::MissingChannel;
            };
            let reason = latest
                .check_compat(host)
                .expect_err("已确认渠道内无兼容版本");
            return UpdateCandidate::Incompatible {
                latest_version: latest.version.as_str(),
                reason,
            };
        };
        if compat.version == installed_version {
            return UpdateCandidate::UpToDate;
        }
        if let Some(installed_idx) = releases
            .iter()
            .position(|release| release.version == installed_version)
        {
            return if compat_idx < installed_idx {
                UpdateCandidate::Available(compat)
            } else {
                UpdateCandidate::UpToDate
            };
        }
        // 已安装版本不在渠道保留列表时，先参考同渠道版本记录（亦按从新到旧排列）判断先后。
        let channel_history: Vec<&History> = self
            .history
            .iter()
            .filter(|entry| entry.channel == channel)
            .collect();
        if let Some(installed_hist_idx) = channel_history
            .iter()
            .position(|entry| entry.version == installed_version)
        {
            let installed_hist = channel_history[installed_hist_idx];
            if let Some(compat_hist_idx) = channel_history
                .iter()
                .position(|entry| entry.version == compat.version)
            {
                return if installed_hist_idx <= compat_hist_idx {
                    UpdateCandidate::UpToDate
                } else {
                    UpdateCandidate::Available(compat)
                };
            }
            if installed_hist.published_at > 0 && compat.updated_at > 0 {
                return if installed_hist.published_at >= compat.updated_at {
                    UpdateCandidate::UpToDate
                } else {
                    UpdateCandidate::Available(compat)
                };
            }
        }
        // 渠道已有更高宿主基线的新版（compat_idx > 0）且 history 无可靠顺序证据时：
        // 只有能明确判定已装核心版本低于兼容版才提示更新，避免把被顶出的高基线已装版自动降级。
        if compat_idx > 0 {
            let can_upgrade = parse_core_version(installed_version)
                .zip(parse_core_version(&compat.version))
                .is_some_and(|(installed_core, compat_core)| installed_core < compat_core);
            if !can_upgrade {
                return UpdateCandidate::UpToDate;
            }
        }
        UpdateCandidate::Available(compat)
    }
}

/// 取版本字符串的核心三段数字前缀（忽略 `-prerelease` 与 `+build` 后缀），用于缺少发布顺序记录时的防降级比较。
fn parse_core_version(version: &str) -> Option<SolenVersion> {
    let core = version.split(['-', '+']).next()?;
    SolenVersion::parse(core).ok()
}

fn release_asset_url(repository: &str, filename: &str) -> Option<Url> {
    let (owner, name) = repository.split_once('/')?;
    let part = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && text != "."
            && text != ".."
    };
    if !part(owner) || !part(name) {
        return None;
    }
    Url::parse(&format!(
        "https://github.com/{owner}/{name}/releases/download/index/{filename}"
    ))
    .ok()
}

#[derive(Deserialize)]
struct RawIndexV1 {
    version: u32,
    repository: String,
    generated_at: i64,
    plugins: Vec<RawListingV1>,
}

#[derive(Deserialize)]
struct RawListingV1 {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    name_i18n: Translations,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    description_i18n: Translations,
    ops: Vec<Op>,
    runtimes: Vec<RuntimeKind>,
    #[serde(default)]
    permissions: Vec<Permission>,
    #[serde(default)]
    follow: Option<String>,
    #[serde(default)]
    has_settings: bool,
    default_channel: String,
    #[serde(default)]
    claims: Vec<ClaimRule>,
    #[serde(default)]
    readme_url: Option<String>,
    channels: BTreeMap<String, RawReleaseV1>,
    #[serde(default)]
    history: Vec<History>,
}

#[derive(Deserialize)]
struct RawReleaseV1 {
    version: String,
    #[serde(default)]
    package_version: Option<String>,
    #[serde(default)]
    prerelease: bool,
    commit: String,
    #[serde(deserialize_with = "url_field")]
    url: Url,
    size: u64,
    sha256: String,
    #[serde(default)]
    wheels: BTreeMap<String, Wheels>,
    #[serde(default)]
    updated_at: i64,
}

fn parse_v1(bytes: &[u8]) -> Result<Index, ManifestError> {
    let raw: RawIndexV1 = serde_json::from_slice(bytes)
        .map_err(|error| ManifestError(format!("插件仓库的索引认不出：{error}")))?;
    let mut ids = BTreeSet::new();
    let mut plugins = Vec::with_capacity(raw.plugins.len());
    for listing in raw.plugins {
        let at =
            |error: ManifestError| ManifestError(format!("索引中的 {}：{}", listing.id, error.0));
        validate_identifier(&listing.id, "插件编号").map_err(at)?;
        if !ids.insert(listing.id.clone()) {
            return Err(ManifestError(format!("索引中插件 {} 重复", listing.id)));
        }
        if !listing.channels.contains_key(&listing.default_channel) {
            return Err(at(ManifestError(format!(
                "默认渠道 {} 不在渠道里",
                listing.default_channel
            ))));
        }
        validate_claim_rules(&listing.claims, &listing.permissions, &listing.ops).map_err(at)?;
        let raw_ops: Vec<String> = listing
            .ops
            .iter()
            .map(|op| op.as_str().to_owned())
            .collect();
        let raw_runtimes: Vec<String> = listing
            .runtimes
            .iter()
            .map(|rt| rt.as_str().to_owned())
            .collect();
        let raw_permissions: Vec<String> = listing
            .permissions
            .iter()
            .map(|perm| perm.as_str().to_owned())
            .collect();
        let mut channels = BTreeMap::new();
        for (channel, rel) in listing.channels {
            validate_identifier(&channel, "渠道名").map_err(at)?;
            validate_release_basics(
                &channel,
                &rel.version,
                &rel.url,
                rel.size,
                &rel.sha256,
                &rel.wheels,
            )
            .map_err(at)?;
            channels.insert(
                channel,
                vec![Release {
                    version: rel.version,
                    package_version: rel.package_version,
                    prerelease: rel.prerelease,
                    commit: rel.commit,
                    url: rel.url,
                    size: rel.size,
                    sha256: rel.sha256,
                    wheels: rel.wheels,
                    updated_at: rel.updated_at,
                    protocol: 1,
                    min_solen_version: None,
                    ui_version: None,
                    ops: listing.ops.clone(),
                    raw_ops: raw_ops.clone(),
                    runtimes: listing.runtimes.clone(),
                    raw_runtimes: raw_runtimes.clone(),
                    permissions: listing.permissions.clone(),
                    raw_permissions: raw_permissions.clone(),
                    follow: listing.follow.clone(),
                    has_settings: listing.has_settings,
                    claims: listing.claims.clone(),
                    claims_unsupported: None,
                    provides: None,
                    provides_unsupported: None,
                    readme_url: listing.readme_url.clone(),
                    name: None,
                    name_i18n: Translations::default(),
                    description: None,
                    description_i18n: Translations::default(),
                    author: None,
                }],
            );
        }
        plugins.push(Listing {
            id: listing.id,
            name: listing.name,
            name_i18n: listing.name_i18n,
            author: listing.author,
            description: listing.description,
            description_i18n: listing.description_i18n,
            ops: listing.ops,
            runtimes: listing.runtimes,
            permissions: listing.permissions,
            follow: listing.follow,
            has_settings: listing.has_settings,
            default_channel: listing.default_channel,
            claims: listing.claims,
            readme_url: listing.readme_url,
            channels,
            history: listing.history,
        });
    }
    Ok(Index {
        version: raw.version,
        repository: raw.repository,
        generated_at: raw.generated_at,
        plugins,
    })
}

#[derive(Deserialize)]
struct RawIndexV2 {
    version: u32,
    repository: String,
    generated_at: i64,
    plugins: Vec<RawListingV2>,
}

#[derive(Deserialize)]
struct RawListingV2 {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    name_i18n: Translations,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    description_i18n: Translations,
    default_channel: String,
    #[serde(default)]
    readme_url: Option<String>,
    channels: BTreeMap<String, Vec<RawReleaseV2>>,
    #[serde(default)]
    history: Vec<History>,
}

#[derive(Deserialize)]
struct RawReleaseV2 {
    version: String,
    #[serde(default)]
    package_version: Option<String>,
    #[serde(default)]
    prerelease: bool,
    commit: String,
    #[serde(deserialize_with = "url_field")]
    url: Url,
    size: u64,
    sha256: String,
    #[serde(default)]
    wheels: BTreeMap<String, Wheels>,
    #[serde(default)]
    updated_at: i64,
    #[serde(default = "default_protocol_v1")]
    protocol: u32,
    #[serde(default)]
    min_solen_version: Option<SolenVersion>,
    #[serde(default)]
    ui_version: Option<u32>,
    #[serde(default)]
    ops: Vec<String>,
    #[serde(default = "default_raw_runtimes")]
    runtimes: Vec<String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    follow: Option<String>,
    #[serde(default)]
    has_settings: bool,
    #[serde(default)]
    claims: Vec<serde_json::Value>,
    #[serde(default)]
    provides: Option<serde_json::Value>,
    #[serde(default)]
    readme_url: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    name_i18n: Translations,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_translations")]
    description_i18n: Translations,
    #[serde(default)]
    author: Option<String>,
}

fn default_protocol_v1() -> u32 {
    1
}

fn default_raw_runtimes() -> Vec<String> {
    vec!["python".to_owned()]
}

fn parse_v2(bytes: &[u8], host: &HostCompat) -> Result<Index, ManifestError> {
    let raw: RawIndexV2 = serde_json::from_slice(bytes)
        .map_err(|error| ManifestError(format!("插件仓库的 v2 索引认不出：{error}")))?;
    let mut ids = BTreeSet::new();
    let mut plugins = Vec::with_capacity(raw.plugins.len());
    for listing in raw.plugins {
        let at =
            |error: ManifestError| ManifestError(format!("索引中的 {}：{}", listing.id, error.0));
        validate_identifier(&listing.id, "插件编号").map_err(at)?;
        if !ids.insert(listing.id.clone()) {
            return Err(ManifestError(format!("索引中插件 {} 重复", listing.id)));
        }
        if !listing.channels.contains_key(&listing.default_channel) {
            return Err(at(ManifestError(format!(
                "默认渠道 {} 不在渠道里",
                listing.default_channel
            ))));
        }
        let mut channels = BTreeMap::new();
        for (channel, raw_releases) in listing.channels {
            validate_identifier(&channel, "渠道名").map_err(at)?;
            if raw_releases.is_empty() {
                return Err(at(ManifestError(format!("渠道 {channel} 没有可安装版本"))));
            }
            let mut seen_versions = BTreeSet::new();
            let mut releases = Vec::with_capacity(raw_releases.len());
            for rel in raw_releases {
                validate_release_basics(
                    &channel,
                    &rel.version,
                    &rel.url,
                    rel.size,
                    &rel.sha256,
                    &rel.wheels,
                )
                .map_err(at)?;
                if !seen_versions.insert(rel.version.clone()) {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 存在重复版本号 {}",
                        rel.version
                    ))));
                }
                if rel.protocol == 0 {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 版本 {} 的 protocol 不能为 0",
                        rel.version
                    ))));
                }
                if let Some(ui_ver) = rel.ui_version
                    && ui_ver == 0
                {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 版本 {} 的 ui_version 不能为 0",
                        rel.version
                    ))));
                }
                if let Some(min_ver) = rel.min_solen_version
                    && min_ver < MIN_CAPABILITY_SOLEN_VERSION
                {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 版本 {} 的 min_solen_version 不能低于 {MIN_CAPABILITY_SOLEN_VERSION}",
                        rel.version
                    ))));
                }
                if rel.protocol < 2 && rel.ui_version.is_some() {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 版本 {} 的 protocol < 2 禁止声明 ui_version",
                        rel.version
                    ))));
                }
                if rel.protocol < PROTOCOL_V3 && rel.provides.is_some() {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 版本 {} 的 protocol < 3 禁止声明 provides",
                        rel.version
                    ))));
                }
                if rel.protocol >= PROTOCOL_V3 {
                    match rel.min_solen_version {
                        Some(v) if v >= MIN_PROTOCOL_V3_SOLEN_VERSION => {}
                        _ => {
                            return Err(at(ManifestError(format!(
                                "渠道 {channel} 版本 {} 使用协议 {}，要求 min_solen_version 不低于 {MIN_PROTOCOL_V3_SOLEN_VERSION}",
                                rel.version, rel.protocol
                            ))));
                        }
                    }
                } else if (rel.protocol >= 2 || rel.ui_version.is_some())
                    && rel.min_solen_version.is_none()
                {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 版本 {} 使用协议 {} 或界面协议，必须声明 min_solen_version",
                        rel.version, rel.protocol
                    ))));
                }

                let base_compat = host.check_all(
                    rel.min_solen_version,
                    rel.protocol,
                    rel.ui_version,
                    &rel.runtimes,
                );

                let mut ops = Vec::new();
                let mut all_ops_known = true;
                for name in &rel.ops {
                    match parse_op(name) {
                        Some(op) => ops.push(op),
                        None => all_ops_known = false,
                    }
                }
                let mut runtimes = Vec::new();
                for name in &rel.runtimes {
                    if let Some(rt) = parse_runtime(name) {
                        runtimes.push(rt);
                    }
                }
                let mut permissions = Vec::new();
                let mut all_perms_known = true;
                for name in &rel.permissions {
                    match parse_permission(name) {
                        Some(perm) => permissions.push(perm),
                        None => all_perms_known = false,
                    }
                }

                // 仅在版本/协议/界面/运行时与操作/权限均被当前宿主识别时，才将认领错误上抛为整份索引无效；
                // 含未知操作或未知权限的候选版本会在 `Release::check_compat` 中标为不兼容，绝不阻断同索引其他包。
                let candidate_known = base_compat.is_ok() && all_ops_known && all_perms_known;
                let (claims, claims_unsupported) = match serde_json::from_value::<Vec<ClaimRule>>(
                    serde_json::Value::Array(rel.claims),
                ) {
                    Ok(rules) => {
                        if all_ops_known && all_perms_known {
                            match validate_claim_rules(&rules, &permissions, &ops) {
                                Ok(()) => (rules, None),
                                Err(err) if candidate_known => {
                                    return Err(at(ManifestError(format!(
                                        "渠道 {channel} 版本 {}：{}",
                                        rel.version, err.0
                                    ))));
                                }
                                Err(err) => {
                                    (Vec::new(), Some(format!("认领规则不兼容：{}", err.0)))
                                }
                            }
                        } else {
                            (rules, None)
                        }
                    }
                    Err(error) => {
                        if candidate_known {
                            return Err(at(ManifestError(format!(
                                "渠道 {channel} 版本 {} 的认领规则不合法：{error}",
                                rel.version
                            ))));
                        }
                        (Vec::new(), Some(format!("认领规则不兼容：{error}")))
                    }
                };

                // 解析协议 3 的 provides 声明（未来未知契约/版本仅标记本候选不兼容，不拒载整份索引；
                // 但对当前宿主声称兼容的版本，畸形 provides 结构必须作为索引格式错误拒绝）
                let (provides, provides_unsupported) = match rel.provides {
                    None => (None, None),
                    Some(raw_val) => match extract_raw_provides_compat(&raw_val, host) {
                        Err(ProvidesCompatError::Format(reason)) => {
                            if candidate_known {
                                return Err(at(ManifestError(format!(
                                    "渠道 {channel} 版本 {} 的 provides 格式不合法：{reason}",
                                    rel.version
                                ))));
                            }
                            (None, Some(format!("契约声明不兼容：{reason}")))
                        }
                        Err(ProvidesCompatError::Incompatible(reason)) => (None, Some(reason)),
                        Ok(()) => match serde_json::from_value::<ProvidesSpec>(raw_val) {
                            Ok(spec) => match spec.validate() {
                                Ok(()) => (Some(spec), None),
                                Err(err) if candidate_known => {
                                    return Err(at(ManifestError(format!(
                                        "渠道 {channel} 版本 {} 的 provides 不合法：{}",
                                        rel.version, err.0
                                    ))));
                                }
                                Err(err) => (None, Some(format!("契约声明不兼容：{}", err.0))),
                            },
                            Err(err) => {
                                if candidate_known {
                                    return Err(at(ManifestError(format!(
                                        "渠道 {channel} 版本 {} 的 provides 解析失败：{err}",
                                        rel.version
                                    ))));
                                }
                                (None, Some(format!("契约声明不兼容：{err}")))
                            }
                        },
                    },
                };

                let mut claims = claims;
                if let Some(claims_spec) = provides.as_ref().and_then(|p| p.claims.as_ref()) {
                    let expanded = claims_spec.to_claim_rules();
                    if all_ops_known && all_perms_known {
                        if let Err(err) = validate_claim_rules(&expanded, &permissions, &ops) {
                            if candidate_known {
                                return Err(at(ManifestError(format!(
                                    "渠道 {channel} 版本 {}：{}",
                                    rel.version, err.0
                                ))));
                            }
                        } else {
                            claims.extend(expanded);
                        }
                    } else {
                        claims.extend(expanded);
                    }
                }

                releases.push(Release {
                    version: rel.version,
                    package_version: rel.package_version,
                    prerelease: rel.prerelease,
                    commit: rel.commit,
                    url: rel.url,
                    size: rel.size,
                    sha256: rel.sha256,
                    wheels: rel.wheels,
                    updated_at: rel.updated_at,
                    protocol: rel.protocol,
                    min_solen_version: rel.min_solen_version,
                    ui_version: rel.ui_version,
                    ops,
                    raw_ops: rel.ops,
                    runtimes,
                    raw_runtimes: rel.runtimes,
                    permissions,
                    raw_permissions: rel.permissions,
                    follow: rel.follow,
                    has_settings: rel.has_settings,
                    claims,
                    claims_unsupported,
                    provides,
                    provides_unsupported,
                    readme_url: rel.readme_url,
                    name: rel.name,
                    name_i18n: rel.name_i18n,
                    description: rel.description,
                    description_i18n: rel.description_i18n,
                    author: rel.author,
                });
            }
            channels.insert(channel, releases);
        }

        let default_releases = channels
            .get(&listing.default_channel)
            .expect("上面已核对默认渠道在列");
        let chosen_compat = default_releases
            .iter()
            .find(|rel| rel.check_compat(host).is_ok());
        let summary_source = chosen_compat.or_else(|| default_releases.first());

        let (ops, runtimes, permissions, follow, has_settings, claims, readme_url) =
            match summary_source {
                Some(rel) => (
                    rel.ops.clone(),
                    rel.runtimes.clone(),
                    rel.permissions.clone(),
                    rel.follow.clone(),
                    rel.has_settings,
                    if chosen_compat.is_some() {
                        rel.claims.clone()
                    } else {
                        Vec::new()
                    },
                    rel.readme_url.clone().or(listing.readme_url.clone()),
                ),
                None => (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    None,
                    false,
                    Vec::new(),
                    listing.readme_url.clone(),
                ),
            };

        plugins.push(Listing {
            id: listing.id,
            name: listing.name,
            name_i18n: listing.name_i18n,
            author: listing.author,
            description: listing.description,
            description_i18n: listing.description_i18n,
            ops,
            runtimes,
            permissions,
            follow,
            has_settings,
            default_channel: listing.default_channel,
            claims,
            readme_url,
            channels,
            history: listing.history,
        });
    }
    Ok(Index {
        version: raw.version,
        repository: raw.repository,
        generated_at: raw.generated_at,
        plugins,
    })
}

fn validate_release_basics(
    channel: &str,
    version: &str,
    url: &Url,
    size: u64,
    sha256: &str,
    wheels: &BTreeMap<String, Wheels>,
) -> Result<(), ManifestError> {
    validate_version(version)?;
    if !is_https_or_loopback(url) {
        return Err(ManifestError(format!("渠道 {channel} 的包地址不是 https")));
    }
    if !is_sha256(sha256) {
        return Err(ManifestError(format!("渠道 {channel} 的 SHA-256 不合法")));
    }
    for (target, item) in wheels {
        if size.checked_add(item.size).is_none() {
            return Err(ManifestError(format!(
                "渠道 {channel} 在 {target} 上的包与依赖大小总和超出范围"
            )));
        }
    }
    Ok(())
}

fn parse_op(raw: &str) -> Option<Op> {
    Op::parse_known(raw)
}

fn parse_runtime(raw: &str) -> Option<RuntimeKind> {
    match raw {
        "python" => Some(RuntimeKind::Python),
        "quickjs" => Some(RuntimeKind::QuickJs),
        _ => None,
    }
}

fn parse_permission(raw: &str) -> Option<Permission> {
    Permission::parse_known(raw)
}

enum ProvidesCompatError {
    Format(String),
    Incompatible(String),
}

fn extract_raw_provides_compat(
    value: &serde_json::Value,
    host: &HostCompat,
) -> Result<(), ProvidesCompatError> {
    let Some(obj) = value.as_object() else {
        return Err(ProvidesCompatError::Format(
            "provides 须为 JSON 对象".to_owned(),
        ));
    };
    let mut versions = BTreeMap::new();
    for (name, spec) in obj {
        let Some(spec_obj) = spec.as_object() else {
            return Err(ProvidesCompatError::Format(format!(
                "provides.{name} 须为 JSON 对象"
            )));
        };
        let version = match spec_obj.get("version") {
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n >= 1)
                .ok_or_else(|| {
                    ProvidesCompatError::Format(format!("provides.{name}.version 须为正整数"))
                })?,
            None if name == "claims" => CONTRACT_VERSION_1,
            None => {
                return Err(ProvidesCompatError::Format(format!(
                    "provides.{name} 缺少必填字段 version"
                )));
            }
        };
        versions.insert(name.clone(), version);
    }
    host.check_raw_contracts(&versions)
        .map_err(|reason| ProvidesCompatError::Incompatible(reason.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_v1(listing: serde_json::Value) -> Vec<u8> {
        serde_json::json!({
            "version": 1, "repository": "solen-app/plugins", "generated_at": 1, "plugins": [listing]
        })
        .to_string()
        .into_bytes()
    }

    fn listing_v1() -> serde_json::Value {
        serde_json::json!({
            "id": "example", "name": "示例", "ops": ["resolve"], "runtimes": ["python"],
            "default_channel": "stable",
            "claims": [{ "hosts": ["example.test"] }],
            "channels": { "stable": {
                "version": "1.0.0", "commit": "c", "url": "https://github.com/a/b/x.zip",
                "size": 3, "sha256": "a".repeat(64)
            } },
            "extra": "之后的仓库多给的字段"
        })
    }

    fn host_070() -> HostCompat {
        HostCompat {
            solen_version: SolenVersion::new(0, 7, 0),
            protocols: vec![1],
            ui_versions: vec![],
            runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
            contracts: BTreeMap::new(),
        }
    }

    #[test]
    fn a_well_formed_v1_index_is_read_and_urls_match_fixed_release() {
        let host = host_070();
        let read = Index::parse_for_host(&index_v1(listing_v1()), &host).unwrap();
        assert_eq!(read.version, 1);
        assert_eq!(
            read.get("example")
                .unwrap()
                .select_release("stable", &host)
                .unwrap()
                .version,
            "1.0.0"
        );
        assert_eq!(
            Index::url("solen-app/plugins").unwrap().as_str(),
            "https://github.com/solen-app/plugins/releases/download/index/index.json"
        );
        assert_eq!(
            Index::v2_url("solen-app/plugins").unwrap().as_str(),
            "https://github.com/solen-app/plugins/releases/download/index/index-v2.json"
        );
        assert!(Index::url("solen-app").is_none());
        assert!(Index::v2_url("../x/y").is_none());
    }

    #[test]
    fn bad_listings_are_refused() {
        let mutations: [fn(&mut serde_json::Value); 5] = [
            |l| l["default_channel"] = "nightly".into(),
            |l| l["channels"]["stable"]["url"] = "http://h/x.zip".into(),
            |l| l["channels"]["stable"]["sha256"] = "zz".into(),
            |l| l["claims"] = serde_json::json!([{ "any_host": true, "pattern": "x" }]),
            |l| {
                l["channels"]["stable"]["size"] = serde_json::json!(u64::MAX);
                l["channels"]["stable"]["wheels"] =
                    serde_json::json!({ "aarch64-apple-darwin": { "count": 1, "size": 10 } });
            },
        ];
        for mutate in mutations {
            let mut bad = listing_v1();
            mutate(&mut bad);
            assert!(Index::parse(&index_v1(bad.clone())).is_err(), "{bad}");
        }
        let wrong = serde_json::json!({ "version": 3, "repository": "a/b", "generated_at": 1, "plugins": [] });
        assert!(Index::parse(wrong.to_string().as_bytes()).is_err());
    }

    #[test]
    fn v2_selects_latest_compatible_and_never_downgrades_or_crosses_channel() {
        let doc = serde_json::json!({
            "version": 2,
            "repository": "solen-app/plugins",
            "generated_at": 300,
            "plugins": [{
                "id": "demo",
                "name": "演示",
                "default_channel": "stable",
                "channels": {
                    "stable": [
                        {
                            "version": "3.0.0",
                            "commit": "c3",
                            "url": "https://github.com/a/b/3.zip",
                            "size": 10,
                            "sha256": "3".repeat(64),
                            "updated_at": 300,
                            "protocol": 2,
                            "min_solen_version": "0.7.0",
                            "ui_version": 1,
                            "ops": ["resolve", "login", "browse"],
                            "runtimes": ["python"],
                            "permissions": ["future-perm"],
                            "claims": [{ "future_field": true }]
                        },
                        {
                            "version": "2.0.0",
                            "commit": "c2",
                            "url": "https://github.com/a/b/2.zip",
                            "size": 10,
                            "sha256": "2".repeat(64),
                            "updated_at": 200,
                            "protocol": 1,
                            "min_solen_version": "0.7.1",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": ["any-host"],
                            "claims": [{ "any_host": true, "pattern": "^https://a/" }]
                        },
                        {
                            "version": "1.1.0",
                            "commit": "c1",
                            "url": "https://github.com/a/b/11.zip",
                            "size": 10,
                            "sha256": "1".repeat(64),
                            "updated_at": 150,
                            "protocol": 1,
                            "min_solen_version": "0.7.0",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["demo.test"] }]
                        },
                        {
                            "version": "1.0.0",
                            "commit": "c0",
                            "url": "https://github.com/a/b/10.zip",
                            "size": 10,
                            "sha256": "0".repeat(64),
                            "updated_at": 100,
                            "protocol": 1,
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["old.test"] }]
                        }
                    ]
                }
            }]
        });
        let host = host_070();
        let parsed = Index::parse_for_host(doc.to_string().as_bytes(), &host).unwrap();
        let listing = parsed.get("demo").unwrap();

        // 0.7.0 跳过 3.0.0（协议 2）与 2.0.0（要求 0.7.1），选中 1.1.0 并使用其权限和认领
        let selected = listing.select_release("stable", &host).unwrap();
        assert_eq!(selected.version, "1.1.0");
        assert!(selected.permissions.is_empty());
        assert_eq!(selected.claims[0].hosts[0].as_pattern_str(), "demo.test");

        // 从 1.0.0 可升级到 1.1.0
        assert_eq!(
            listing.select_update("stable", "1.0.0", &host),
            UpdateCandidate::Available(selected)
        );
        // 已是 1.1.0 无更新
        assert_eq!(
            listing.select_update("stable", "1.1.0", &host),
            UpdateCandidate::UpToDate
        );
        // 已是更晚发布的 2.0.0（如从 0.7.1 退回 0.7.0），绝不自动降级到 1.1.0
        assert_eq!(
            listing.select_update("stable", "2.0.0", &host),
            UpdateCandidate::UpToDate
        );
        // 即使已装的高基线版本 2.0.0 已被同基线更新版本顶出 channels 且无 history，也绝不降级到 1.1.0
        assert_eq!(
            listing.select_update("stable", "2.0.1", &host),
            UpdateCandidate::UpToDate
        );

        // 0.7.1 宿主选择 2.0.0
        let host_071 = HostCompat {
            solen_version: SolenVersion::new(0, 7, 1),
            ..host.clone()
        };
        assert_eq!(
            listing.select_release("stable", &host_071).unwrap().version,
            "2.0.0"
        );
    }

    #[test]
    fn v2_tolerates_future_incompatible_claim_rules_without_breaking_compatible_release() {
        let doc = serde_json::json!({
            "version": 2,
            "repository": "solen-app/plugins",
            "generated_at": 100,
            "plugins": [{
                "id": "demo",
                "name": "示例",
                "default_channel": "stable",
                "channels": {
                    "stable": [
                        {
                            "version": "2.0.0",
                            "commit": "c2",
                            "url": "https://github.com/a/b/2.zip",
                            "size": 10,
                            "sha256": "b".repeat(64),
                            "updated_at": 200,
                            "protocol": 2,
                            "min_solen_version": "0.8.0",
                            "ops": ["download"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["example.com"] }]
                        },
                        {
                            "version": "1.0.0",
                            "commit": "c1",
                            "url": "https://github.com/a/b/1.zip",
                            "size": 10,
                            "sha256": "a".repeat(64),
                            "updated_at": 100,
                            "protocol": 1,
                            "min_solen_version": "0.7.0",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["example.com"] }]
                        }
                    ]
                }
            }]
        });
        let host = host_070();
        let parsed = Index::parse_for_host(doc.to_string().as_bytes(), &host).unwrap();
        let listing = parsed.get("demo").unwrap();
        let selected = listing.select_release("stable", &host).unwrap();
        assert_eq!(selected.version, "1.0.0");
        assert!(
            listing.releases("stable").unwrap()[0]
                .claims_unsupported
                .is_some()
        );
    }

    #[test]
    fn v2_ignores_unknown_i18n_languages_and_marks_unknown_ops_or_perms_incompatible() {
        let doc = serde_json::json!({
            "version": 2,
            "repository": "solen-app/plugins",
            "generated_at": 300,
            "plugins": [{
                "id": "polyglot",
                "name": "多语插件",
                "name_i18n": { "en": "Polyglot", "ja": "多言語プラグイン" },
                "description": "描述",
                "description_i18n": { "zh-Hant": "描述繁", "ko": "설명" },
                "default_channel": "stable",
                "channels": {
                    "stable": [
                        {
                            "version": "1.2.0",
                            "commit": "c3",
                            "url": "https://github.com/a/b/120.zip",
                            "size": 10,
                            "sha256": "c".repeat(64),
                            "updated_at": 300,
                            "protocol": 1,
                            "min_solen_version": "0.7.0",
                            "ops": ["resolve", "future_op"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["poly.test"] }],
                            "name": "多语新版",
                            "name_i18n": { "en": "Polyglot New", "ja": "新版" },
                            "description": "新版描述",
                            "description_i18n": { "en": "New desc", "fr": "Nouveau" }
                        },
                        {
                            "version": "1.1.0",
                            "commit": "c2",
                            "url": "https://github.com/a/b/110.zip",
                            "size": 10,
                            "sha256": "b".repeat(64),
                            "updated_at": 200,
                            "protocol": 1,
                            "min_solen_version": "0.7.0",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": ["future-perm"],
                            "claims": [{ "hosts": ["poly.test"] }]
                        },
                        {
                            "version": "1.0.0",
                            "commit": "c1",
                            "url": "https://github.com/a/b/100.zip",
                            "size": 10,
                            "sha256": "a".repeat(64),
                            "updated_at": 100,
                            "protocol": 1,
                            "min_solen_version": "0.7.0",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["poly.test"] }],
                            "name": "多语稳定版",
                            "name_i18n": { "en": "Polyglot Stable", "de": "Stabil" }
                        }
                    ]
                },
                "history": [{
                    "version": "1.2.0",
                    "channel": "stable",
                    "published_at": 300,
                    "summary": "更新说明",
                    "summary_i18n": { "en": "Release notes", "ja": "リリースノート" }
                }]
            }]
        });
        let host = host_070();
        let parsed = Index::parse_for_host(doc.to_string().as_bytes(), &host).unwrap();
        let listing = parsed.get("polyglot").unwrap();

        // 未知语言键被忽略，已支持语言键保留
        assert_eq!(listing.name_i18n.get("en"), Some("Polyglot"));
        assert_eq!(listing.name_i18n.get("ja"), None);
        assert_eq!(listing.description_i18n.get("zh-Hant"), Some("描述繁"));
        assert_eq!(listing.description_i18n.get("ko"), None);
        assert_eq!(
            listing.history[0].summary_i18n.get("en"),
            Some("Release notes")
        );
        assert_eq!(listing.history[0].summary_i18n.get("ja"), None);

        // 含未知操作（1.2.0）或未知权限（1.1.0）的候选版本标为不兼容而不阻断索引，选包落到兼容的 1.0.0
        let releases = listing.releases("stable").unwrap();
        assert!(matches!(
            releases[0].check_compat(&host),
            Err(IncompatReason::UnsupportedCapability { .. })
        ));
        assert!(matches!(
            releases[1].check_compat(&host),
            Err(IncompatReason::UnsupportedCapability { .. })
        ));
        let selected = listing.select_release("stable", &host).unwrap();
        assert_eq!(selected.version, "1.0.0");
        assert_eq!(selected.name_i18n.get("en"), Some("Polyglot Stable"));
        assert_eq!(selected.name_i18n.get("de"), None);
    }

    #[test]
    fn v2_reports_ui_incompatibility_when_version_matches() {
        let doc = serde_json::json!({
            "version": 2,
            "repository": "solen-app/plugins",
            "generated_at": 100,
            "plugins": [{
                "id": "ui-only",
                "name": "界面插件",
                "default_channel": "stable",
                "channels": {
                    "stable": [{
                        "version": "1.0.0",
                        "commit": "c1",
                        "url": "https://github.com/a/b/1.zip",
                        "size": 10,
                        "sha256": "a".repeat(64),
                        "updated_at": 100,
                        "protocol": 2,
                        "min_solen_version": "0.7.0",
                        "ui_version": 2,
                        "ops": ["resolve"],
                        "runtimes": ["python"],
                        "claims": []
                    }]
                }
            }]
        });
        let host = HostCompat {
            protocols: vec![1, 2],
            ui_versions: vec![1],
            ..host_070()
        };
        let parsed = Index::parse_for_host(doc.to_string().as_bytes(), &host).unwrap();
        let listing = parsed.get("ui-only").unwrap();
        assert_eq!(
            listing.select_release("stable", &host),
            Err(ChannelSelectionError::Incompatible {
                latest_version: "1.0.0".to_owned(),
                reason: IncompatReason::UiVersion {
                    required: 2,
                    supported: vec![1],
                },
            })
        );
    }
}
