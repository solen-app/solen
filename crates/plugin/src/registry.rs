//! 插件仓库的索引（`index.json`，格式见 PLUGINS.md 第 7.3 节）：每个插件一条，带它的认领（默认渠道那一版的）、各渠道
//! 的包（版本、提交、地址、大小与 SHA-256、依赖库的个数与大小）与版本记录。应用经 HTTPS 从仓库的固定 Release 取它。

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use url::Url;

use crate::lock::{is_https_or_loopback, is_sha256, url_field};
use crate::manifest::{
    ClaimRule, ManifestError, Op, Permission, RuntimeKind, validate_claim_rules,
    validate_identifier, validate_version,
};

/// 这个应用认识的索引格式版本。
const INDEX_VERSION: u32 = 1;

/// 一个插件仓库的索引。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Index {
    pub version: u32,
    /// 仓库在 GitHub 上的 `<所有者>/<仓库>`
    pub repository: String,
    /// 生成的时刻（Unix 秒）
    pub generated_at: i64,
    /// 各插件，按仓库给的先后
    pub plugins: Vec<Listing>,
}

/// 索引里的一个插件。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Listing {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub name_i18n: crate::Translations,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub description_i18n: crate::Translations,
    pub ops: Vec<Op>,
    pub runtimes: Vec<RuntimeKind>,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    /// 跟随上游发版的包名：它的新版本不经仓库维护者审阅即上架
    #[serde(default)]
    pub follow: Option<String>,
    #[serde(default)]
    pub has_settings: bool,
    pub default_channel: String,
    /// 默认渠道那一版的认领
    #[serde(default)]
    pub claims: Vec<ClaimRule>,
    #[serde(default)]
    pub readme_url: Option<String>,
    pub channels: BTreeMap<String, Release>,
    #[serde(default)]
    pub history: Vec<History>,
}

/// 一条渠道上的那一版。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Release {
    /// 上架的版本号（包里清单的 `version`）
    pub version: String,
    /// 跟随的上游包此版的版本；没声明跟随时为 None
    #[serde(default)]
    pub package_version: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    /// 打出这个包的提交
    pub commit: String,
    /// 包的 https 地址
    #[serde(deserialize_with = "url_field")]
    pub url: Url,
    pub size: u64,
    /// 包的 SHA-256，小写十六进制
    pub sha256: String,
    /// 各平台要装的依赖库：平台（目标三元组）到个数与大小
    #[serde(default)]
    pub wheels: BTreeMap<String, Wheels>,
    #[serde(default)]
    pub updated_at: i64,
}

/// 一个平台要装的依赖库的个数与总字节数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Wheels {
    pub count: u64,
    pub size: u64,
}

/// 版本记录的一条。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct History {
    pub version: String,
    pub channel: String,
    pub published_at: i64,
    pub summary: String,
    #[serde(default)]
    pub summary_i18n: crate::Translations,
}

impl Index {
    /// 仓库 `repository`（`<所有者>/<仓库>`）的索引的地址；`repository` 不是这个写法时为 None。
    pub fn url(repository: &str) -> Option<Url> {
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
            "https://github.com/{owner}/{name}/releases/download/index/index.json"
        ))
        .ok()
    }

    /// 读出并核对索引：格式版本、编号与版本号的写法、编号不重复、默认渠道在列、包的地址是 https、SHA-256 的写法、
    /// 认领合规则（正则编得过）。认不出的字段不管（之后的仓库可能多给）。
    pub fn parse(bytes: &[u8]) -> Result<Index, ManifestError> {
        let index: Index = serde_json::from_slice(bytes)
            .map_err(|error| ManifestError(format!("插件仓库的索引认不出：{error}")))?;
        if index.version != INDEX_VERSION {
            return Err(ManifestError(format!(
                "插件仓库的索引格式版本为 {}，此应用只认 {INDEX_VERSION}",
                index.version
            )));
        }
        let mut ids = BTreeSet::new();
        for listing in &index.plugins {
            let at = |error: ManifestError| {
                ManifestError(format!("索引中的 {}：{}", listing.id, error.0))
            };
            validate_identifier(&listing.id, "插件编号").map_err(at)?;
            if !ids.insert(listing.id.as_str()) {
                return Err(ManifestError(format!("索引中插件 {} 重复", listing.id)));
            }
            if !listing.channels.contains_key(&listing.default_channel) {
                return Err(at(ManifestError(format!(
                    "默认渠道 {} 不在渠道里",
                    listing.default_channel
                ))));
            }
            for (channel, release) in &listing.channels {
                validate_identifier(channel, "渠道名").map_err(at)?;
                validate_version(&release.version).map_err(at)?;
                if !is_https_or_loopback(&release.url) {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 的包地址不是 https"
                    ))));
                }
                if !is_sha256(&release.sha256) {
                    return Err(at(ManifestError(format!(
                        "渠道 {channel} 的 SHA-256 不合法"
                    ))));
                }
                for (target, wheels) in &release.wheels {
                    if release.size.checked_add(wheels.size).is_none() {
                        return Err(at(ManifestError(format!(
                            "渠道 {channel} 在 {target} 上的包与依赖大小总和超出范围"
                        ))));
                    }
                }
            }
            validate_claim_rules(&listing.claims, &listing.permissions, &listing.ops)
                .map_err(at)?;
        }
        Ok(index)
    }

    /// 编号为 `id` 的插件。
    pub fn get(&self, id: &str) -> Option<&Listing> {
        self.plugins.iter().find(|listing| listing.id == id)
    }
}

impl Listing {
    /// 渠道 `channel` 上的那一版；没有这条渠道时为 None。
    pub fn release(&self, channel: &str) -> Option<&Release> {
        self.channels.get(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(listing: serde_json::Value) -> Vec<u8> {
        serde_json::json!({
            "version": 1, "repository": "solen-app/plugins", "generated_at": 1, "plugins": [listing]
        })
        .to_string()
        .into_bytes()
    }

    fn listing() -> serde_json::Value {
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

    #[test]
    fn a_well_formed_index_is_read_and_its_url_is_the_fixed_release() {
        let read = Index::parse(&index(listing())).unwrap();
        assert_eq!(
            read.get("example")
                .unwrap()
                .release("stable")
                .unwrap()
                .version,
            "1.0.0"
        );
        assert_eq!(
            Index::url("solen-app/plugins").unwrap().as_str(),
            "https://github.com/solen-app/plugins/releases/download/index/index.json"
        );
        assert!(Index::url("solen-app").is_none());
        assert!(Index::url("../x/y").is_none());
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
            let mut bad = listing();
            mutate(&mut bad);
            assert!(Index::parse(&index(bad.clone())).is_err(), "{bad}");
        }
        let wrong = serde_json::json!({ "version": 2, "repository": "a/b", "generated_at": 1, "plugins": [] });
        assert!(Index::parse(wrong.to_string().as_bytes()).is_err());
    }
}
