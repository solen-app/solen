//! 插件清单、认领测试集与协议第 1 版的一致性检查命令行工具。
//!
//! 用法：
//! `plugin-check <插件目录> [--python <路径>] [--quickjs <路径>] [--site <路径>] [--claims-tests <路径>] [--max-ask <N>] [--static-claims] [--json]`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use solen_plugin::RuntimeKind;
use solen_plugin::conformance::{CheckOptions, run_check};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("创建 tokio 运行时失败");

    match runtime.block_on(run_check(&parsed.options)) {
        Ok(report) => {
            if parsed.json {
                println!(
                    "{}",
                    serde_json::to_string(&report).expect("报告可序列化为 JSON")
                );
            } else {
                println!(
                    "插件 {} {}（{}）：{} 条认领规则（ask {} 条），核对 {} 条测试网址（询问进程 {} 次），不一致 {} 条",
                    report.plugin_id,
                    report.version,
                    report.isolation,
                    report.total_rules,
                    report.ask_rules,
                    report.tested_urls,
                    report.asked_urls,
                    report.mismatches.len(),
                );
                for item in report.mismatches.iter().take(20) {
                    eprintln!(
                        "  不一致 [{}] {}：预期 {:?}，实际 {:?}（规则 {:?}）",
                        item.test_index, item.url, item.expected, item.actual, item.rule_index
                    );
                }
            }
            if report.mismatches.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(error) => {
            eprintln!("检查失败：{error}");
            ExitCode::from(1)
        }
    }
}

struct CliArgs {
    options: CheckOptions,
    json: bool,
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    if args.is_empty() {
        return Err(usage());
    }
    let mut plugin_dir: Option<PathBuf> = None;
    let mut python: Option<PathBuf> = None;
    let mut quickjs: Option<PathBuf> = None;
    let mut site_dir: Option<PathBuf> = None;
    let mut claims_tests: Option<PathBuf> = None;
    let mut max_ask: Option<usize> = None;
    let mut static_claims_only = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--python" => {
                i += 1;
                python = Some(PathBuf::from(args.get(i).ok_or_else(usage)?));
            }
            "--quickjs" => {
                i += 1;
                quickjs = Some(PathBuf::from(args.get(i).ok_or_else(usage)?));
            }
            "--site" => {
                i += 1;
                site_dir = Some(PathBuf::from(args.get(i).ok_or_else(usage)?));
            }
            "--claims-tests" => {
                i += 1;
                claims_tests = Some(PathBuf::from(args.get(i).ok_or_else(usage)?));
            }
            "--max-ask" => {
                i += 1;
                let val = args.get(i).ok_or_else(usage)?;
                max_ask = Some(
                    val.parse::<usize>()
                        .map_err(|_| format!("--max-ask 需要非负整数，收到 {val:?}"))?,
                );
            }
            "--static-claims" => static_claims_only = true,
            "--json" => json = true,
            flag if flag.starts_with('-') => {
                return Err(format!("未知参数：{flag}\n{}", usage()));
            }
            pos => {
                if plugin_dir.is_some() {
                    return Err(format!("多余的位置参数：{pos}\n{}", usage()));
                }
                plugin_dir = Some(PathBuf::from(pos));
            }
        }
        i += 1;
    }

    let plugin_dir = plugin_dir.ok_or_else(usage)?;
    let mut runtimes = BTreeMap::new();
    if let Some(py) = python.or_else(|| try_find_executable(&["python3", "python"])) {
        runtimes.insert(RuntimeKind::Python, py);
    }
    if let Some(qjs) = quickjs
        .or_else(|| try_find_executable(&["qjs"]))
        .or_else(try_find_bundled_quickjs)
    {
        runtimes.insert(RuntimeKind::QuickJs, qjs);
    }

    Ok(CliArgs {
        options: CheckOptions {
            plugin_dir,
            runtimes,
            site_dir,
            claims_tests,
            max_ask,
            static_claims_only,
            timeout: Duration::from_secs(30),
        },
        json,
    })
}

fn try_find_bundled_quickjs() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("third_party/runtime/dist"));
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(5) {
            candidates.push(anc.join("third_party/runtime/dist"));
        }
    }
    for dir in candidates {
        let bin = candidate_in(&dir, "qjs");
        if bin.is_file() {
            return Some(bin);
        }
    }
    None
}

fn try_find_executable(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = candidate_in(&dir, name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn candidate_in(dir: &Path, name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let exe = dir.join(format!("{name}.exe"));
        if exe.is_file() {
            return exe;
        }
    }
    dir.join(name)
}

fn usage() -> String {
    "用法：plugin-check <插件目录> [--python <路径>] [--quickjs <路径>] [--site <路径>] [--claims-tests <路径>] [--max-ask <N>] [--static-claims] [--json]".to_owned()
}
