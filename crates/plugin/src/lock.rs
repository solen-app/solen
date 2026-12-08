//! 插件包里的依赖锁定文件（`requirements.lock.json`）：应用发布的每个平台一组预编译 wheel（各平台都一样的在 `any`），
//! 每个给出包名、版本、文件名、地址、大小与 SHA-256。应用不解析依赖、不认 wheel 的标签，只照它下、核对、离线装。

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use url::Url;

use crate::manifest::ManifestError;

/// 锁定文件在包里的名字。
pub const LOCK_FILE: &str = "requirements.lock.json";

/// 各平台都用的那一组的键。
const ANY: &str = "any";

/// 这个平台在锁定文件里的键（Rust 的目标三元组，与应用发布的平台一致）；应用不发布的平台为 None，有依赖的插件在
/// 这里装不了。
pub const TARGET: Option<&str> = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("aarch64-apple-darwin")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("x86_64-unknown-linux-gnu")
} else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some("x86_64-pc-windows-msvc")
} else {
    None
};

/// 锁定的一个 wheel。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Wheel {
    pub name: String,
    pub version: String,
    /// 文件名：不含路径分隔符，以 `.whl` 结尾
    pub filename: String,
    /// https 地址
    #[serde(deserialize_with = "url_field")]
    pub url: Url,
    pub size: u64,
    /// 小写十六进制
    pub sha256: String,
}

/// 读出并核对过的锁定文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    groups: BTreeMap<String, Vec<Wheel>>,
}

impl Lock {
    /// 读出 `path` 处的锁定文件并核对每一项：文件名不含路径分隔符、以 `.whl` 结尾，地址是 https，SHA-256 是 64 位小写
    /// 十六进制。
    pub fn read(path: &Path) -> Result<Lock, ManifestError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| ManifestError(format!("读取 {} 失败：{error}", path.display())))?;
        Lock::parse(&text)
    }

    /// 同 [`Lock::read`]，内容为 `text`。
    pub fn parse(text: &str) -> Result<Lock, ManifestError> {
        let groups: BTreeMap<String, Vec<Wheel>> = serde_json::from_str(text)
            .map_err(|error| ManifestError(format!("{LOCK_FILE} 解析失败：{error}")))?;
        let mut total_size: u64 = 0;
        for wheel in groups.values().flatten() {
            let named = !wheel.filename.is_empty()
                && !wheel.filename.contains(['/', '\\'])
                && wheel.filename != ".."
                && wheel.filename.ends_with(".whl");
            if !named {
                return Err(ManifestError(format!(
                    "{LOCK_FILE} 中的文件名 {:?} 不合法",
                    wheel.filename
                )));
            }
            if !is_https_or_loopback(&wheel.url) {
                return Err(ManifestError(format!(
                    "{LOCK_FILE} 中 {} 的地址不是 https",
                    wheel.filename
                )));
            }
            if !is_sha256(&wheel.sha256) {
                return Err(ManifestError(format!(
                    "{LOCK_FILE} 中 {} 的 SHA-256 不合法",
                    wheel.filename
                )));
            }
            total_size = total_size
                .checked_add(wheel.size)
                .ok_or_else(|| ManifestError(format!("{LOCK_FILE} 中的依赖大小总和超出范围")))?;
        }
        Ok(Lock { groups })
    }

    /// 平台 `target` 要装的：`any` 与 `target` 两组，同一文件名只取一次。
    pub fn wheels(&self, target: &str) -> Vec<&Wheel> {
        let mut seen = std::collections::BTreeSet::new();
        [ANY, target]
            .iter()
            .filter_map(|key| self.groups.get(*key))
            .flatten()
            .filter(|wheel| seen.insert(wheel.filename.as_str()))
            .collect()
    }

    /// 各组里全部 wheel 的 SHA-256（清扫依赖库的缓存时，留着的版本用到的）。
    pub fn digests(&self) -> impl Iterator<Item = &str> {
        self.groups
            .values()
            .flatten()
            .map(|wheel| wheel.sha256.as_str())
    }
}

/// 把 JSON 字符串读成地址（`url` 没开 serde 特性）。
pub(crate) fn url_field<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Url, D::Error> {
    let text = String::deserialize(deserializer)?;
    Url::parse(&text).map_err(serde::de::Error::custom)
}

/// 地址是 `https`，或是本机回环上的 `http`（供本地集成测试走真实 HTTP 服务核对下载，与 `solen_plugin.py` 一致）。
pub(crate) fn is_https_or_loopback(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        },
        _ => false,
    }
}

/// `text` 是 64 位小写十六进制。
pub(crate) fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wheel(filename: &str, url: &str, sha: &str) -> serde_json::Value {
        serde_json::json!({
            "name": "x", "version": "1", "filename": filename, "url": url, "size": 3, "sha256": sha
        })
    }

    #[test]
    fn a_platform_gets_the_shared_group_and_its_own() {
        let sha = "a".repeat(64);
        let text = serde_json::json!({
            "any": [wheel("a-1-py3-none-any.whl", "https://files.pythonhosted.org/a.whl", &sha)],
            "aarch64-apple-darwin": [wheel("b-1-cp313-macosx.whl", "https://files.pythonhosted.org/b.whl", &sha)],
            "x86_64-unknown-linux-gnu": [wheel("c-1-cp313-linux.whl", "https://files.pythonhosted.org/c.whl", &sha)]
        })
        .to_string();
        let lock = Lock::parse(&text).unwrap();
        let names: Vec<&str> = lock
            .wheels("aarch64-apple-darwin")
            .iter()
            .map(|wheel| wheel.filename.as_str())
            .collect();
        assert_eq!(names, ["a-1-py3-none-any.whl", "b-1-cp313-macosx.whl"]);
        assert_eq!(lock.wheels("riscv").len(), 1);
    }

    #[test]
    fn unsafe_names_plain_http_and_bad_digests_are_refused() {
        let sha = "a".repeat(64);
        for bad in [
            wheel("../a.whl", "https://h/a.whl", &sha),
            wheel("a.tar.gz", "https://h/a.tar.gz", &sha),
            wheel("a.whl", "http://h/a.whl", &sha),
            wheel("a.whl", "https://h/a.whl", &"A".repeat(64)),
        ] {
            let text = serde_json::json!({ "any": [bad] }).to_string();
            assert!(Lock::parse(&text).is_err(), "{text}");
        }
        let mut huge = wheel("a.whl", "https://h/a.whl", &sha);
        huge["size"] = serde_json::json!(u64::MAX);
        let overflow = serde_json::json!({ "any": [huge.clone(), huge] }).to_string();
        assert!(Lock::parse(&overflow).is_err());
    }
}
