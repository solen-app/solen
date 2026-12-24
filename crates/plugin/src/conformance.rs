//! 插件清单、认领测试集（`claims.tests.json`）与真实进程协议第 1 版的一致性核对。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::claims::{ClaimDecision, ClaimIndex, PluginClaims};
use crate::compat::SolenVersion;
use crate::manifest::{LoadedPlugin, Op, PROTOCOL_V3, RuntimeKind, SettingKind};
use crate::multiplex::SlotGateRegistry;
use crate::protocol::{HelloAck, PluginError};
use crate::runner::{Runner, RunnerConfig};

/// `claims.tests.json` 中的一条测试样例。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimTestCase {
    pub url: String,
    pub expect: ClaimExpect,
}

/// 测试网址预期的认领结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimExpect {
    Claim,
    Drm,
    None,
}

/// 一条不一致的认领测试结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimMismatch {
    pub test_index: usize,
    pub url: String,
    pub expected: ClaimExpect,
    pub actual: ClaimExpect,
    /// `ClaimIndex` 命中的规则下标（未命中任何规则时为 `None`）。
    pub rule_index: Option<usize>,
}

/// 一致性检查选项。
#[derive(Debug, Clone)]
pub struct CheckOptions {
    pub plugin_dir: PathBuf,
    pub runtimes: BTreeMap<RuntimeKind, PathBuf>,
    pub site_dir: Option<PathBuf>,
    /// 显式指定认领测试文件；为 `None` 时若包内存在 `claims.tests.json` 则自动加载。
    pub claims_tests: Option<PathBuf>,
    /// 允许标有 `ask: true` 的认领规则上限；超出时检查失败。
    pub max_ask: Option<usize>,
    /// 是否跳过询问进程而只核对纯静态正则匹配（供构建脚本定位需要标 `ask: true` 的规则）。
    pub static_claims_only: bool,
    pub timeout: Duration,
}

/// 一致性检查的汇总报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub plugin_id: String,
    pub version: String,
    pub package_version: Option<String>,
    pub protocol: u32,
    pub min_solen_version: Option<SolenVersion>,
    pub ui_version: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contracts: BTreeMap<String, u32>,
    pub legacy_compatible: bool,
    pub isolated: bool,
    pub isolation: String,
    pub total_rules: usize,
    pub ask_rules: usize,
    pub tested_urls: usize,
    pub asked_urls: usize,
    pub mismatches: Vec<ClaimMismatch>,
}

/// 运行完整插件检查：清单与认领规则校验、真实进程 `hello` 自检与已声明操作核对、以及 `claims.tests.json` 全量比对。
pub async fn run_check(options: &CheckOptions) -> Result<CheckReport, String> {
    let plugin = LoadedPlugin::load(&options.plugin_dir).map_err(|e| e.to_string())?;
    let index = ClaimIndex::build(
        &[PluginClaims {
            id: plugin.manifest.id.clone(),
            rules: plugin.rules.clone(),
        }],
        BTreeMap::new(),
    )
    .map_err(|e| e.to_string())?;

    let ask_rules = index.ask_rule_count();
    if let Some(limit) = options.max_ask
        && ask_rules > limit
    {
        return Err(format!(
            "标有 ask 的认领规则有 {ask_rules} 条，超过上限 {limit}"
        ));
    }

    static CHECK_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = CHECK_SEQ.fetch_add(1, Ordering::Relaxed);
    let work_root = std::env::temp_dir().join(format!(
        "solen-plugin-check-{}-{}-{seq}",
        plugin.manifest.id,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&work_root);
    let data_dir = work_root.join("data");
    let cache_dir = work_root.join("cache");
    let sdk_dir = work_root.join("sdk");

    let runner = Runner::new(RunnerConfig {
        plugin: plugin.clone(),
        runtimes: options.runtimes.clone(),
        site_dir: options.site_dir.clone(),
        data_dir,
        cache_dir,
        sdk_dir,
        settings: BTreeMap::new(),
        timeout: options.timeout,
        slot_gates: std::sync::Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    });

    let result = check_with_runner(&runner, &plugin, &index, options).await;
    runner.stop_workers().await;
    let _ = std::fs::remove_dir_all(&work_root);
    result
}

async fn check_with_runner(
    runner: &Runner,
    plugin: &LoadedPlugin,
    index: &ClaimIndex,
    options: &CheckOptions,
) -> Result<CheckReport, String> {
    let cancel = CancellationToken::new();
    let ack: HelloAck = runner
        .hello_check(&cancel)
        .await
        .map_err(|e| format!("hello 握手或自检失败：{e}"))?;

    // 对声明了 claim 操作的插件，验证无关地址能正常返回合法的 ClaimAnswer
    if plugin.manifest.ops.contains(&Op::Claim) {
        let probe_url = Url::parse("https://conformance-unclaimed.invalid/").expect("常量地址合法");
        runner
            .claim(&probe_url, &cancel)
            .await
            .map_err(|e| format!("claim 操作一致性探测失败：{e}"))?;
    }

    // 对协议 3 声明了 claims.resolve_url 的插件，验证无关网址能安全返回合法契约响应或业务错误（不崩溃、不越界）
    if plugin.manifest.protocol >= PROTOCOL_V3
        && plugin.manifest.ops.contains(&Op::ClaimsResolveUrl)
    {
        let probe_url = Url::parse("https://conformance-unclaimed.invalid/").expect("常量地址合法");
        match runner.resolve_url(&probe_url, None, None, &cancel).await {
            Ok(_)
            | Err(
                PluginError::Unsupported(_)
                | PluginError::AccountRequired { .. }
                | PluginError::Unavailable(_)
                | PluginError::Network(_),
            ) => {}
            Err(err) => {
                return Err(format!("claims.resolve_url 契约一致性探测失败：{err}"));
            }
        }
    }

    // 对所有 choice 类型的设置项，验证 options 操作返回非空且结构合法的可选项
    if plugin.manifest.ops.contains(&Op::Options) {
        for setting in &plugin.manifest.settings {
            if matches!(setting.kind, SettingKind::Choice { .. }) {
                let items = runner
                    .options(&setting.key, &cancel)
                    .await
                    .map_err(|e| format!("设置项 {} 的 options 调用失败：{e}", setting.key))?;
                if items.is_empty() {
                    return Err(format!("设置项 {} 的 options 返回了空列表", setting.key));
                }
            }
        }
    }

    let tests_path = match &options.claims_tests {
        Some(path) => Some(path.clone()),
        None => {
            let default = plugin.dir.join("claims.tests.json");
            default.is_file().then_some(default)
        }
    };

    let mut tested_urls = 0usize;
    let mut asked_urls = 0usize;
    let mut mismatches = Vec::new();

    if let Some(path) = tests_path {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
        let cases: Vec<ClaimTestCase> =
            serde_json::from_str(&raw).map_err(|e| format!("解析 {} 失败：{e}", path.display()))?;
        tested_urls = cases.len();

        for (test_index, case) in cases.iter().enumerate() {
            let Ok(url) = Url::parse(&case.url) else {
                // 非法或非 http(s) 地址在 ClaimIndex 下统一为 None
                if case.expect != ClaimExpect::None {
                    mismatches.push(ClaimMismatch {
                        test_index,
                        url: case.url.clone(),
                        expected: case.expect,
                        actual: ClaimExpect::None,
                        rule_index: None,
                    });
                }
                continue;
            };

            let trace = if options.static_claims_only {
                index.trace_lookup_static(&url).map_err(|e| e.to_string())?
            } else {
                let mut ask_live = |_id: &str, u: &Url| {
                    let u = u.clone();
                    let cancel = cancel.clone();
                    async move {
                        runner
                            .claim(&u, &cancel)
                            .await
                            .map_err(|e| format!("询问 claim({u}) 失败：{e}"))
                    }
                };
                index
                    .trace_lookup(&url, &mut ask_live)
                    .await
                    .map_err(|e| e.to_string())?
            };

            if !options.static_claims_only && trace.asked_process {
                asked_urls += 1;
            }
            let actual = match trace.decision {
                ClaimDecision::Plugin(_) => ClaimExpect::Claim,
                ClaimDecision::Drm { .. } => ClaimExpect::Drm,
                ClaimDecision::Nobody => ClaimExpect::None,
            };
            if actual != case.expect {
                mismatches.push(ClaimMismatch {
                    test_index,
                    url: case.url.clone(),
                    expected: case.expect,
                    actual,
                    rule_index: trace.rule_index,
                });
            }
        }
    }

    let isolation = runner.isolation();
    Ok(CheckReport {
        plugin_id: ack.id,
        version: ack.version,
        package_version: ack.package_version,
        protocol: plugin.manifest.protocol,
        min_solen_version: plugin.manifest.min_solen_version,
        ui_version: plugin.manifest.ui_version(),
        contracts: ack.contracts,
        legacy_compatible: plugin.manifest.is_legacy_compatible(),
        isolated: isolation.is_isolated(),
        isolation: isolation.to_string(),
        total_rules: plugin.rules.len(),
        ask_rules: index.ask_rule_count(),
        tested_urls,
        asked_urls,
        mismatches,
    })
}
