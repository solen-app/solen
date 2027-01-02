//! 插件与宿主的兼容要求（Solen 最低版本、插件协议版本、可选界面协议版本与运行时）及其判定。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::contracts::{ContractKind, default_supported_contracts};
use crate::manifest::{
    ManifestError, PROTOCOL_V2, PROTOCOL_V3, PROTOCOL_VERSION, RuntimeKind, UI_VERSIONS,
};

/// `min_solen_version` 字段、三语清单与协议 2 等能力引入的最低 Solen 版本。
pub const MIN_CAPABILITY_SOLEN_VERSION: SolenVersion = SolenVersion::new(0, 7, 0);
/// 插件协议第 3 版与 `provides` 契约引入的最低 Solen 版本。
pub const MIN_PROTOCOL_V3_SOLEN_VERSION: SolenVersion = SolenVersion::new(0, 7, 12);
/// `instances.presets` 预置默认实例能力引入的最低 Solen 版本。
pub const MIN_INSTANCE_PRESETS_SOLEN_VERSION: SolenVersion = SolenVersion::new(0, 9, 0);

/// Solen 的三段非负整数版本号（`主.次.修订`），用于比较 `min_solen_version`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SolenVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SolenVersion {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// 严格解析 `主.次.修订` 三段非负十进制整数（不允许空白、前导零、预发布或构建后缀）。
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let mut parts = raw.split('.');
        let parse_part = |part: Option<&str>| -> Result<u64, ManifestError> {
            let Some(part) = part else {
                return Err(ManifestError(format!(
                    "min_solen_version {raw:?} 须为 主.次.修订 三段非负整数"
                )));
            };
            if part.is_empty()
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return Err(ManifestError(format!(
                    "min_solen_version {raw:?} 须为 主.次.修订 三段非负整数"
                )));
            }
            part.parse::<u64>()
                .map_err(|_| ManifestError(format!("min_solen_version {raw:?} 超出版本号范围")))
        };
        let major = parse_part(parts.next())?;
        let minor = parse_part(parts.next())?;
        let patch = parse_part(parts.next())?;
        if parts.next().is_some() {
            return Err(ManifestError(format!(
                "min_solen_version {raw:?} 须为 主.次.修订 三段非负整数"
            )));
        }
        Ok(Self {
            major,
            minor,
            patch,
        })
    }

    /// 当前工作区编译期版本号。
    pub fn package_version() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("工作区版本号必为 主.次.修订")
    }

    /// 当前宿主实际具备插件兼容能力对应的版本：取编译期版本号与本代码树已实现能力基线的较大值。
    pub fn host_default() -> Self {
        Self::package_version().max(MIN_INSTANCE_PRESETS_SOLEN_VERSION)
    }
}

impl fmt::Display for SolenVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for SolenVersion {
    type Err = ManifestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for SolenVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for SolenVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        SolenVersion::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// 当前宿主的插件兼容能力声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCompat {
    /// 宿主 Solen 版本（满足 `min_solen_version <= solen_version`）。
    pub solen_version: SolenVersion,
    /// 支持的插件通信协议版本列表。
    pub protocols: Vec<u32>,
    /// 支持的可选界面协议版本列表。
    pub ui_versions: Vec<u32>,
    /// 宿主认识并可提供的运行时集合。
    pub runtimes: BTreeSet<RuntimeKind>,
    /// 宿主支持各契约的版本列表（支持当前版本与上一版本）。
    pub contracts: BTreeMap<ContractKind, Vec<u32>>,
}

impl HostCompat {
    /// 当前运行宿主的默认兼容能力。
    pub fn current() -> Self {
        Self {
            solen_version: SolenVersion::host_default(),
            protocols: vec![PROTOCOL_VERSION, PROTOCOL_V2, PROTOCOL_V3],
            ui_versions: UI_VERSIONS.to_vec(),
            runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
            contracts: default_supported_contracts(),
        }
    }

    /// 核对最低 Solen 版本要求（包含该版本）。
    pub fn check_solen_version(
        &self,
        min_solen_version: Option<SolenVersion>,
    ) -> Result<(), IncompatReason> {
        if let Some(required) = min_solen_version
            && self.solen_version < required
        {
            return Err(IncompatReason::SolenVersion {
                required,
                current: self.solen_version,
            });
        }
        Ok(())
    }

    /// 核对插件协议版本要求。
    pub fn check_protocol(&self, protocol: u32) -> Result<(), IncompatReason> {
        if !self.protocols.contains(&protocol) {
            return Err(IncompatReason::Protocol {
                required: protocol,
                supported: self.protocols.clone(),
            });
        }
        Ok(())
    }

    /// 核对可选界面协议版本要求。
    pub fn check_ui_version(&self, ui_version: Option<u32>) -> Result<(), IncompatReason> {
        if let Some(required) = ui_version
            && !self.ui_versions.contains(&required)
        {
            return Err(IncompatReason::UiVersion {
                required,
                supported: self.ui_versions.clone(),
            });
        }
        Ok(())
    }

    /// 核对运行时名称列表是否全部受当前宿主支持。
    pub fn check_raw_runtimes(&self, runtimes: &[String]) -> Result<(), IncompatReason> {
        for name in runtimes {
            let parsed = match name.as_str() {
                "python" => Some(RuntimeKind::Python),
                "quickjs" => Some(RuntimeKind::QuickJs),
                _ => None,
            };
            match parsed {
                Some(kind) if self.runtimes.contains(&kind) => {}
                _ => {
                    return Err(IncompatReason::Runtime {
                        runtime: name.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// 核对契约声明版本映射是否全部受当前宿主支持。
    pub fn check_raw_contracts(
        &self,
        declared: &BTreeMap<String, u32>,
    ) -> Result<(), IncompatReason> {
        for (name, &version) in declared {
            let Some(kind) = ContractKind::parse_known(name) else {
                return Err(IncompatReason::UnsupportedCapability {
                    detail: format!("契约 {name}"),
                });
            };
            let supported = self.contracts.get(&kind);
            if !supported.is_some_and(|versions| versions.contains(&version)) {
                return Err(IncompatReason::UnsupportedCapability {
                    detail: format!("契约 {name} 第 {version} 版"),
                });
            }
        }
        Ok(())
    }

    /// 核对所有兼容要求（按 Solen 版本 → 协议版本 → 界面协议版本 → 运行时顺序）。
    pub fn check_all(
        &self,
        min_solen_version: Option<SolenVersion>,
        protocol: u32,
        ui_version: Option<u32>,
        raw_runtimes: &[String],
    ) -> Result<(), IncompatReason> {
        self.check_solen_version(min_solen_version)?;
        self.check_protocol(protocol)?;
        self.check_ui_version(ui_version)?;
        self.check_raw_runtimes(raw_runtimes)
    }
}

/// 插件与当前宿主不兼容的具体原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum IncompatReason {
    /// 宿主 Solen 版本低于插件声明的 `min_solen_version`。
    SolenVersion {
        required: SolenVersion,
        current: SolenVersion,
    },
    /// 插件声明的通信协议版本不受当前宿主支持。
    Protocol { required: u32, supported: Vec<u32> },
    /// 插件声明的界面协议版本不受当前宿主支持。
    UiVersion { required: u32, supported: Vec<u32> },
    /// 插件声明了当前宿主不支持的运行时。
    Runtime { runtime: String },
    /// 插件声明了当前宿主不识别的能力（如新增操作、权限或认领格式）。
    UnsupportedCapability { detail: String },
}

impl fmt::Display for IncompatReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IncompatReason::SolenVersion { required, current } => {
                write!(f, "需要 Solen {required} 或更高版本（当前为 {current}）")
            }
            IncompatReason::Protocol {
                required,
                supported,
            } => {
                if supported.is_empty() {
                    write!(f, "需要插件协议第 {required} 版（当前版本不支持）")
                } else {
                    let list = supported
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join("、");
                    write!(f, "需要插件协议第 {required} 版（当前支持第 {list} 版）")
                }
            }
            IncompatReason::UiVersion {
                required,
                supported,
            } => {
                if supported.is_empty() {
                    write!(f, "需要插件界面协议第 {required} 版（当前版本不支持）")
                } else {
                    let list = supported
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join("、");
                    write!(
                        f,
                        "需要插件界面协议第 {required} 版（当前支持第 {list} 版）"
                    )
                }
            }
            IncompatReason::Runtime { runtime } => {
                write!(f, "需要当前版本不支持的运行时 {runtime}")
            }
            IncompatReason::UnsupportedCapability { detail } => {
                write!(f, "需要当前版本不支持的插件能力（{detail}）")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solen_version_parses_strict_three_part_non_negative_integers() {
        assert_eq!(
            SolenVersion::parse("0.7.0").unwrap(),
            SolenVersion::new(0, 7, 0)
        );
        assert_eq!(
            SolenVersion::parse("10.20.300").unwrap(),
            SolenVersion::new(10, 20, 300)
        );
        assert!(SolenVersion::new(0, 7, 0) < SolenVersion::new(0, 7, 1));
        assert!(SolenVersion::new(0, 7, 1) < SolenVersion::new(0, 8, 0));
        assert!(SolenVersion::new(0, 9, 9) < SolenVersion::new(1, 0, 0));

        for invalid in [
            "",
            "0.7",
            "0.7.0.1",
            "0.7.0-beta.1",
            "0.7.0+build",
            "v0.7.0",
            "01.7.0",
            "0.07.0",
            "0.7.00",
            "-1.0.0",
            "0.7.a",
            " 0.7.0",
        ] {
            assert!(SolenVersion::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn host_compat_checks_version_protocol_ui_and_runtime() {
        let host = HostCompat {
            solen_version: SolenVersion::new(0, 7, 0),
            protocols: vec![1],
            ui_versions: vec![],
            runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
            contracts: BTreeMap::new(),
        };
        assert!(
            host.check_all(
                Some(SolenVersion::new(0, 7, 0)),
                1,
                None,
                &["python".to_owned()]
            )
            .is_ok()
        );
        assert_eq!(
            host.check_all(
                Some(SolenVersion::new(0, 7, 1)),
                1,
                None,
                &["python".to_owned()]
            ),
            Err(IncompatReason::SolenVersion {
                required: SolenVersion::new(0, 7, 1),
                current: SolenVersion::new(0, 7, 0),
            })
        );
        assert_eq!(
            host.check_all(
                Some(SolenVersion::new(0, 7, 0)),
                2,
                None,
                &["python".to_owned()]
            ),
            Err(IncompatReason::Protocol {
                required: 2,
                supported: vec![1],
            })
        );
        assert_eq!(
            host.check_all(
                Some(SolenVersion::new(0, 7, 0)),
                1,
                Some(1),
                &["python".to_owned()]
            ),
            Err(IncompatReason::UiVersion {
                required: 1,
                supported: vec![],
            })
        );
        assert_eq!(
            host.check_all(
                Some(SolenVersion::new(0, 7, 0)),
                1,
                None,
                &["python".to_owned(), "wasm".to_owned()]
            ),
            Err(IncompatReason::Runtime {
                runtime: "wasm".to_owned(),
            })
        );
    }
}
