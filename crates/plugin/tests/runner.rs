//! `Runner` 进程池生命周期、并发与快速槽隔离、`download` 进度与续传、`plugins/example` 一致性核对以及子进程沙盒隔离验证。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::routing::get;
use solen_plugin::conformance::{CheckOptions, CheckReport, run_check};
use solen_plugin::{
    ClaimAnswer, ConnectionFault, CookieReason, DownloadRequest, FormatKey, HostPattern, Isolation,
    KEY_RAW_LIMIT, KeyRequest, LoadedPlugin, Manifest, PluginError, ResolveOutput, ResolveRequest,
    Runner, RunnerConfig, RuntimeKind, SegmentRequest, SlotGateRegistry, Track, UnisolatedReason,
    WORKERS, sandbox_support_for_path,
};
use tokio_util::sync::CancellationToken;
use url::Url;

fn workspace_root() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("SOLEN_TEST_WORKSPACE") {
        return PathBuf::from(override_dir);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn dev_python() -> PathBuf {
    if let Some(override_py) = std::env::var_os("SOLEN_TEST_PYTHON") {
        let p = PathBuf::from(override_py);
        assert!(p.is_file(), "SOLEN_TEST_PYTHON 不存在：{}", p.display());
        return p;
    }
    let venv = workspace_root().join(".venv");
    let candidate = if cfg!(windows) {
        venv.join("Scripts/python.exe")
    } else {
        venv.join("bin/python")
    };
    assert!(
        candidate.is_file(),
        "缺少 {}，请先运行 uv sync",
        candidate.display()
    );
    candidate
}

fn test_dir(name: &str) -> PathBuf {
    let base = {
        let baked = Path::new(env!("CARGO_TARGET_TMPDIR"));
        if baked.is_dir() {
            baked.to_path_buf()
        } else {
            std::env::temp_dir().join("solen-cargo-target-tmp")
        }
    };
    let dir = base.join("plugin-runner").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn quickjs_for_test(dir: &Path) -> PathBuf {
    if let Some(override_qjs) = std::env::var_os("SOLEN_TEST_QUICKJS") {
        let p = PathBuf::from(override_qjs);
        assert!(p.is_file(), "SOLEN_TEST_QUICKJS 不存在：{}", p.display());
        return p;
    }
    let dist = workspace_root()
        .join("third_party/runtime/dist")
        .join(if cfg!(windows) { "qjs.exe" } else { "qjs" });
    if dist.is_file() {
        return dist;
    }
    std::fs::create_dir_all(dir).unwrap();
    if cfg!(windows) {
        let stub_exe = dir.join("qjs.exe");
        let stub_src = dir.join("qjs_stub.rs");
        std::fs::write(
            &stub_src,
            r#"fn main() {
    let is_help = std::env::args().any(|a| a == "--help");
    println!("{}", if is_help { "QuickJS-ng version 0.18.0" } else { "42" });
}
"#,
        )
        .unwrap();
        let status = std::process::Command::new("rustc")
            .arg(&stub_src)
            .arg("-o")
            .arg(&stub_exe)
            .status()
            .expect(
                "Windows 测试缺少 qjs.exe 时需 rustc 生成原生 PE 桩（或设置 SOLEN_TEST_QUICKJS）",
            );
        assert!(status.success(), "编译 qjs.exe 测试桩失败");
        return stub_exe;
    }
    let stub = dir.join("qjs");
    let py = dev_python();
    std::fs::write(
        &stub,
        format!(
            "#!{}\nimport sys\nprint('QuickJS-ng version 0.18.0' if '--help' in sys.argv else '42')\n",
            py.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    stub
}

fn make_runner(
    plugin_dir: &Path,
    work_dir: &Path,
    site_dir: Option<PathBuf>,
    timeout: Duration,
) -> Runner {
    let loaded = LoadedPlugin::load(plugin_dir).unwrap();
    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, dev_python());
    if loaded.manifest.runtimes.contains(&RuntimeKind::QuickJs) {
        runtimes.insert(RuntimeKind::QuickJs, quickjs_for_test(work_dir));
    }
    Runner::new(RunnerConfig {
        plugin: loaded,
        runtimes,
        site_dir,
        data_dir: work_dir.join("data"),
        cache_dir: work_dir.join("cache"),
        sdk_dir: work_dir.join("sdk"),
        settings: BTreeMap::new(),
        timeout,
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    })
}

/// 写出一个自定义测试插件：支持慢速 `resolve`（用于验证超时、取消与并发槽上限）以及快速 `claim` / `options`。
fn write_slow_plugin(dir: &Path) -> PathBuf {
    let pdir = dir.join("slow-plugin");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        r#"{
  "protocol": 1,
  "id": "slow",
  "name": "Slow Test Plugin",
  "version": "1.0.0",
  "entry": "main.py",
  "ops": ["resolve", "claim", "options"],
  "runtimes": ["python"],
  "settings": [
    { "key": "mode", "title": "模式", "type": "choice", "default": "fast" }
  ],
  "claims": [
    { "hosts": ["slow.test"], "ask": true }
  ]
}
"#,
    )
    .unwrap();
    std::fs::write(
        pdir.join("main.py"),
        r#"import os
import time
import urllib.parse
from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin("slow", "1.0.0")

@plugin.on("claim")
def on_claim(_ctx, req):
    url = str(req.get("url") or "")
    return {"claim": "claim" if "/ok/" in url else "none"}

@plugin.on("options")
def on_options(_ctx, _req):
    return {"options": [{"value": "fast", "label": "快速", "enabled": True, "reason": None}]}

@plugin.on("resolve")
def on_resolve(ctx, req):
    url = str(req.get("url") or "")
    q = urllib.parse.parse_qs(urllib.parse.urlsplit(url).query)
    ctx.stage("resolving")
    marker = q.get("marker", [""])[0]
    if marker:
        Path(marker).write_text(str(os.getpid()), encoding="utf-8")
    sleep_s = float(q.get("sleep", ["0"])[0])
    if sleep_s > 0:
        time.sleep(sleep_s)
    return {
        "media": {
            "id": str(os.getpid()),
            "title": "ok",
            "formats": [
                {
                    "id": "f1",
                    "url": "https://slow.test/f.mp4",
                    "protocol": "http",
                    "ext": "mp4",
                    "video": "avc1",
                    "audio": "mp4a",
                }
            ],
        }
    }

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    pdir
}

/// 当全部 `WORKERS`（2 个）常驻 `resolve` 槽位均被慢请求占满时，`claim` 与 `options` 走独立快速槽立即返回，不被阻塞；
/// 取消或超时的 `resolve` 自动销毁旧进程并在后续请求重起新进程。
#[tokio::test(flavor = "multi_thread")]
async fn quick_ops_bypass_busy_resolve_slots_and_timeouts_respawn_workers() {
    let dir = test_dir("quick-and-timeout");
    let plugin_dir = write_slow_plugin(&dir);
    let runner = Arc::new(make_runner(
        &plugin_dir,
        &dir,
        None,
        Duration::from_secs(30),
    ));

    std::fs::create_dir_all(dir.join("data")).unwrap();
    let occupy_cancel = CancellationToken::new();
    let mut handles = Vec::new();
    let mut markers = Vec::new();
    for i in 0..WORKERS {
        let marker = dir.join("data").join(format!("worker-{i}.pid"));
        markers.push(marker.clone());
        let r = runner.clone();
        let c = occupy_cancel.clone();
        handles.push(tokio::spawn(async move {
            let url = Url::parse(&format!(
                "https://slow.test/ok/{i}?sleep=30&marker={}",
                marker.display()
            ))
            .unwrap();
            let req = ResolveRequest::new(url);
            r.resolve(&req, None, &c).await
        }));
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        while !markers.iter().all(|m| m.is_file()) {
            if let Some(idx) = handles
                .iter()
                .position(tokio::task::JoinHandle::is_finished)
            {
                let early = handles.swap_remove(idx).await.unwrap();
                panic!("占槽 resolve 提前退出：{early:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("等待两个常驻 resolve 进程启动超时");

    // 两个 resolve 进程都在运行中，此时调 claim 与 options 走快速槽立即完成
    let cancel = CancellationToken::new();
    let claim_ans = tokio::time::timeout(
        Duration::from_secs(5),
        runner.claim(&Url::parse("https://slow.test/ok/1").unwrap(), &cancel),
    )
    .await
    .expect("claim 不应被慢 resolve 阻塞")
    .unwrap();
    assert_eq!(claim_ans, ClaimAnswer::Claim);

    let opts = tokio::time::timeout(Duration::from_secs(5), runner.options("mode", &cancel))
        .await
        .expect("options 不应被慢 resolve 阻塞")
        .unwrap();
    assert_eq!(opts.len(), 1);
    assert_eq!(opts[0].value, "fast");

    // 取消两个慢请求，旧进程被销毁
    occupy_cancel.cancel();
    for h in handles {
        let res = h.await.unwrap();
        assert!(matches!(res, Err(PluginError::Cancelled)), "{res:?}");
    }
    runner.stop_workers().await;

    // 单请求超时：1 秒超时返回 TimedOut(1)，随后新请求自动拉起健康进程完成解析
    let short_runner = make_runner(&plugin_dir, &dir, None, Duration::from_secs(1));
    let slow_req = ResolveRequest::new(Url::parse("https://slow.test/ok/slow?sleep=10").unwrap());
    let timed_out = short_runner.resolve(&slow_req, None, &cancel).await;
    assert!(
        matches!(timed_out, Err(PluginError::TimedOut(1))),
        "{timed_out:?}"
    );

    let fast_req = ResolveRequest::new(Url::parse("https://slow.test/ok/fast?sleep=0").unwrap());
    let out = short_runner
        .resolve(&fast_req, None, &cancel)
        .await
        .unwrap();
    assert!(matches!(out, ResolveOutput::Media(_)));

    short_runner.wait_idle().await;
    // wait_idle 关闭名额后，新请求返回 Replacing
    let after_close = short_runner.resolve(&fast_req, None, &cancel).await;
    assert!(matches!(after_close, Err(PluginError::Replacing)));
    short_runner.stop_workers().await;
}

/// 示例插件经 `Runner` 完整跑通一致性核对、`resolve`（媒体/重定向/播放列表）与 `download`（含进度回调与格式变化报错）。
#[tokio::test(flavor = "multi_thread")]
async fn example_plugin_conformance_resolve_and_download() {
    let dir = test_dir("example");
    let example_dir = workspace_root().join("plugins/example");

    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, dev_python());
    let report = run_check(&CheckOptions {
        plugin_dir: example_dir.clone(),
        runtimes,
        site_dir: None,
        claims_tests: None,
        max_ask: Some(5),
        static_claims_only: false,
        timeout: Duration::from_secs(30),
    })
    .await
    .unwrap();
    assert_eq!(report.plugin_id, "example");
    assert_eq!(report.tested_urls, 9);
    assert!(report.mismatches.is_empty(), "{:?}", report.mismatches);

    let payload = b"0123456789abcdef".repeat(2048);
    let body = payload.clone();
    let app = axum::Router::new().route("/media.mp4", get(move || async move { body.clone() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stream_url = format!("http://{}/media.mp4", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let runner = make_runner(&example_dir, &dir, None, Duration::from_secs(30));
    let page_url = Url::parse(&format!(
        "https://example.test/v/demo1?by=plugin&src={}",
        stream_url
    ))
    .unwrap();
    let cancel = CancellationToken::new();
    let out = runner
        .resolve(&ResolveRequest::new(page_url.clone()), None, &cancel)
        .await
        .unwrap();
    let ResolveOutput::Media(media) = out else {
        panic!("预期返回 Media：{out:?}");
    };
    assert_eq!(media.id, "demo1");
    assert_eq!(media.formats.len(), 1);
    let key = media.formats[0].key();

    let out_file = dir.join("downloads/demo1.mp4");
    std::fs::create_dir_all(out_file.parent().unwrap()).unwrap();
    let progress_calls = AtomicUsize::new(0);
    runner
        .download(
            &DownloadRequest::new(page_url.clone()),
            &key,
            &out_file,
            None,
            &|_bytes, _total| {
                progress_calls.fetch_add(1, Ordering::SeqCst);
            },
            &cancel,
        )
        .await
        .unwrap();
    assert!(progress_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(std::fs::read(&out_file).unwrap(), payload);

    // 格式编号不匹配时报 Changed
    let bad_key = FormatKey {
        id: "missing".to_owned(),
        ext: Some("mp4".to_owned()),
        video: Track::Absent,
        audio: Track::Absent,
        height: None,
        language: None,
        size: None,
    };
    let err = runner
        .download(
            &DownloadRequest::new(page_url),
            &bad_key,
            &dir.join("downloads/other.mp4"),
            None,
            &|_, _| {},
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Changed(_)), "{err:?}");
    runner.stop_workers().await;
}

/// 缺失运行时可执行文件时，`Runner` 直接返回 `PluginError::Broken`。
#[tokio::test]
async fn missing_runtime_binary_reports_broken() {
    let dir = test_dir("missing-runtime");
    let loaded = LoadedPlugin::load(&workspace_root().join("plugins/example")).unwrap();
    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, dir.join("no-such-python"));
    let runner = Runner::new(RunnerConfig {
        plugin: loaded,
        runtimes,
        site_dir: None,
        data_dir: dir.join("data"),
        cache_dir: dir.join("cache"),
        sdk_dir: dir.join("sdk"),
        settings: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    });
    let err = runner
        .hello_check(&CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Broken(_)), "{err:?}");
}

/// 真实运行 `plugin-check` 命令行工具：验证默认输出、`--json`、`--static-claims`、`--max-ask` 超限、认领不一致与非法参数退出码。
#[test]
fn plugin_check_cli_verifies_example_and_flags_mismatches_and_bad_args() {
    let bin_buf = std::env::var_os("SOLEN_TEST_PLUGIN_CHECK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_plugin-check")));
    let bin = bin_buf.as_path();
    let python = dev_python();
    let example_dir = workspace_root().join("plugins/example");
    let dir = test_dir("cli-check");
    let qjs = quickjs_for_test(&dir);

    let ok_text = std::process::Command::new(bin)
        .arg(&example_dir)
        .arg("--python")
        .arg(&python)
        .arg("--quickjs")
        .arg(&qjs)
        .output()
        .unwrap();
    assert!(
        ok_text.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_text.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok_text.stdout);
    assert!(stdout.contains("插件 example 1.0.0"), "stdout: {stdout}");

    let ok_json = std::process::Command::new(bin)
        .arg(&example_dir)
        .arg("--python")
        .arg(&python)
        .arg("--max-ask")
        .arg("5")
        .arg("--json")
        .output()
        .unwrap();
    assert!(ok_json.status.success());
    let parsed: CheckReport = serde_json::from_slice(&ok_json.stdout).unwrap();
    assert_eq!(parsed.plugin_id, "example");
    assert!(parsed.mismatches.is_empty());

    let static_json = std::process::Command::new(bin)
        .arg(&example_dir)
        .arg("--python")
        .arg(&python)
        .arg("--static-claims")
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(static_json.status.code(), Some(1));
    let static_report: CheckReport = serde_json::from_slice(&static_json.stdout).unwrap();
    assert_eq!(static_report.asked_urls, 0);
    assert!(!static_report.mismatches.is_empty());

    let over_ask = std::process::Command::new(bin)
        .arg(&example_dir)
        .arg("--python")
        .arg(&python)
        .arg("--max-ask")
        .arg("0")
        .output()
        .unwrap();
    assert_eq!(over_ask.status.code(), Some(1));

    let bad_tests = dir.join("mismatch.tests.json");
    std::fs::write(
        &bad_tests,
        r#"[
            { "url": "https://example.test/about", "expect": "drm" },
            { "url": "not a valid url", "expect": "claim" }
        ]"#,
    )
    .unwrap();
    let mismatch = std::process::Command::new(bin)
        .arg(&example_dir)
        .arg("--python")
        .arg(&python)
        .arg("--claims-tests")
        .arg(&bad_tests)
        .output()
        .unwrap();
    assert_eq!(mismatch.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("不一致"));

    let empty_args = std::process::Command::new(bin).output().unwrap();
    assert_eq!(empty_args.status.code(), Some(2));
    let bad_flag = std::process::Command::new(bin)
        .arg("--no-such-flag")
        .output()
        .unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));
    let bad_max = std::process::Command::new(bin)
        .args(["plugins/example", "--max-ask", "abc"])
        .output()
        .unwrap();
    assert_eq!(bad_max.status.code(), Some(2));
}

/// 清单与外置认领文件的写入侧校验：覆盖五种设置项默认值合并、`follow` 包名规范化、以及各类非法字段拒绝。
#[test]
fn manifest_validation_and_effective_settings_enforce_contracts() {
    let dir = test_dir("manifest-contracts");
    let pdir = dir.join("full");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(pdir.join("main.py"), "pass\n").unwrap();
    std::fs::write(
        pdir.join("claims.json"),
        r#"[
            { "hosts": ["example.com"], "refuse": "drm" },
            { "any_host": true, "pattern": "^https://[^/]+/watch/\\d+" }
        ]"#,
    )
    .unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "full_plugin-1",
            "name": "完整清单测试",
            "version": "1.2.0+2026.11",
            "description": "测试全部设置种类与外置认领",
            "author": "solen",
            "entry": "main.py",
            "ops": ["resolve", "options"],
            "runtimes": ["python", "quickjs"],
            "permissions": ["any-host", "browser-cookies"],
            "requires": ["sample-extractor[default]>=2026.1"],
            "channels": { "stable": { "prerelease": false }, "nightly": { "prerelease": true } },
            "build": "build.py",
            "follow": "sample_extractor",
            "claims": "claims.json",
            "settings": [
                { "key": "api_base", "title": "接口地址", "type": "string", "default": "https://a" },
                { "key": "token", "title": "访问令牌", "type": "secret" },
                { "key": "fast", "title": "快速模式", "type": "bool", "default": true },
                {
                    "key": "fmt",
                    "title": "偏好容器",
                    "type": "enum",
                    "default": "mp4",
                    "options": [
                        { "value": "mp4", "label": "MP4" },
                        { "value": "mkv", "label": "MKV" }
                    ]
                },
                { "key": "browser", "title": "浏览器", "type": "choice" }
            ]
        }"#,
    )
    .unwrap();

    let loaded = LoadedPlugin::load(&pdir).unwrap();
    assert_eq!(loaded.rules.len(), 2);
    assert!(loaded.entry_path().ends_with("main.py"));

    let mut stored = BTreeMap::new();
    stored.insert("token".to_owned(), serde_json::json!("sec-1"));
    stored.insert("stale_key".to_owned(), serde_json::json!(123));
    let eff = loaded.manifest.effective_settings(&stored);
    assert_eq!(eff.len(), 5);
    assert_eq!(eff["api_base"], serde_json::json!("https://a"));
    assert_eq!(eff["token"], serde_json::json!("sec-1"));
    assert_eq!(eff["fast"], serde_json::json!(true));
    assert_eq!(eff["fmt"], serde_json::json!("mp4"));
    assert_eq!(eff["browser"], serde_json::json!(""));

    let invalid_cases = [
        r#"{"protocol":2,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"]}"#,
        r#"{"protocol":1,"id":"BadUpper","name":"A","version":"1.0","entry":"m.py","ops":["resolve"]}"#,
        r#"{"protocol":1,"id":"a","name":" ","version":"1.0","entry":"m.py","ops":["resolve"]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0/bad","entry":"m.py","ops":["resolve"]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.sh","ops":["resolve"]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":[]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve","resolve"]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"],"runtimes":["quickjs"]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"],"follow":"missing"}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"],"settings":[{"key":"k","title":"T","type":"enum","default":"x","options":[{"value":"y","label":"Y"}]}]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"],"settings":[{"key":"k","title":"T","type":"bool"},{"key":"k","title":"T2","type":"bool"}]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"],"permissions":["any-host"],"claims":[{"any_host":true,"hosts":["x.com"],"pattern":"^https://"}]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["resolve"],"claims":[{"hosts":[]}]}"#,
        r#"{"protocol":1,"id":"a","name":"A","version":"1.0","entry":"m.py","ops":["claim"],"claims":[{"hosts":["x.com"]}]}"#,
    ];
    for (idx, raw) in invalid_cases.iter().enumerate() {
        assert!(
            Manifest::parse_json(raw).is_err(),
            "第 {idx} 条非法清单未被拒绝：{raw}"
        );
    }
    assert!(HostPattern::parse("*.127.0.0.1").is_err());
    assert!(HostPattern::parse("*.[::1]").is_err());
    assert!(HostPattern::parse("").is_err());
}

/// 真实插件子进程故障与协议错误映射：`hello` 自检失败/身份不符、请求期崩溃带 stderr、非 JSON 输出、协议归类错误（直连与代理）以及重定向/列表输出。
#[tokio::test(flavor = "multi_thread")]
async fn worker_faults_and_error_kinds_translate_cleanly() {
    let dir = test_dir("worker-faults");
    let cancel = CancellationToken::new();

    // 1. hello 自检抛错或返回身份不匹配 -> PluginError::Broken
    let bad_hello_dir = dir.join("bad-hello");
    std::fs::create_dir_all(&bad_hello_dir).unwrap();
    std::fs::write(
        bad_hello_dir.join("plugin.json"),
        r#"{
            "protocol": 1, "id": "badhello", "name": "Bad", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        bad_hello_dir.join("main.py"),
        r#"from solen_plugin import Plugin, fail
plugin = Plugin("wrong-id", "1.0.0")
@plugin.on("resolve")
def r(_c, _q): return {}
if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    let bad_runner = make_runner(
        &bad_hello_dir,
        &dir.join("bh"),
        None,
        Duration::from_secs(5),
    );
    let hello_err = bad_runner.hello_check(&cancel).await.unwrap_err();
    assert!(matches!(hello_err, PluginError::Broken(_)), "{hello_err:?}");

    // 2. 运行期各种分支：崩溃（带 stderr）、非 JSON 行、cookies/reset 错误、redirect 与 entries、未声明操作
    let fault_dir = dir.join("faulty");
    std::fs::create_dir_all(&fault_dir).unwrap();
    std::fs::write(
        fault_dir.join("plugin.json"),
        r#"{
            "protocol": 1, "id": "faulty", "name": "Faulty", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        fault_dir.join("main.py"),
        r#"import os, sys
from solen_plugin import Plugin, fail

plugin = Plugin("faulty", "1.0.0")

@plugin.on("resolve")
def on_resolve(_ctx, req):
    url = str(req.get("url") or "")
    if "/crash" in url:
        sys.stderr.write("fatal-worker-boom\n")
        sys.stderr.flush()
        os._exit(2)
    if "/garbage" in url:
        os.write(1, b"not-json-at-all\n")
        os._exit(0)
    if "/cookies" in url:
        fail("cookies", "数据库已锁", reason="locked")
    if "/reset" in url:
        fail("reset", "连接被重置")
    if "/redirect" in url:
        return {"redirect": {"url": "https://cdn.test/v.m3u8", "headers": {"Referer": "https://faulty.test/"}}}
    if "/entries" in url:
        return {"entries": [{"url": "https://faulty.test/1", "id": "1", "title": "P1", "duration": 12.5}]}
    fail("login", "需要登录")

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let runner = make_runner(&fault_dir, &dir.join("f"), None, Duration::from_secs(10));
    let call = |path: &str, proxy: Option<Url>| {
        let r = &runner;
        let c = &cancel;
        let url = Url::parse(&format!("https://faulty.test{path}")).unwrap();
        async move {
            r.resolve(&ResolveRequest::new(url), proxy.as_ref(), c)
                .await
        }
    };

    let crashed = call("/crash", None).await.unwrap_err();
    match crashed {
        PluginError::Crashed(msg) => assert!(msg.contains("fatal-worker-boom"), "{msg}"),
        other => panic!("预期 Crashed：{other:?}"),
    }

    // 崩溃后下一次调用自动重起新进程并正常返回协议结果
    let garbage = call("/garbage", None).await.unwrap_err();
    assert!(matches!(garbage, PluginError::Crashed(_)), "{garbage:?}");

    let cookie_err = call("/cookies", None).await.unwrap_err();
    assert!(
        matches!(
            cookie_err,
            PluginError::Cookies {
                reason: CookieReason::Locked,
                ..
            }
        ),
        "{cookie_err:?}"
    );

    let reset_direct = call("/reset", None).await.unwrap_err();
    assert!(
        matches!(
            reset_direct,
            PluginError::Connection {
                fault: ConnectionFault::Reset,
                direct: true,
                ..
            }
        ),
        "{reset_direct:?}"
    );

    let via_proxy = Url::parse("http://127.0.0.1:7890").unwrap();
    let reset_proxied = call("/reset", Some(via_proxy)).await.unwrap_err();
    assert!(
        matches!(
            reset_proxied,
            PluginError::Connection {
                fault: ConnectionFault::Reset,
                direct: false,
                ..
            }
        ),
        "{reset_proxied:?}"
    );

    let redir = call("/redirect", None).await.unwrap();
    assert!(matches!(redir, ResolveOutput::Redirect(_)), "{redir:?}");

    let entries = call("/entries", None).await.unwrap();
    assert!(
        matches!(entries, ResolveOutput::Entries(ref list) if list.len() == 1),
        "{entries:?}"
    );

    let login = call("/login", None).await.unwrap_err();
    assert!(matches!(login, PluginError::Login(_)), "{login:?}");

    // 未声明 download 操作时直接报 Unsupported
    let dummy_key = FormatKey {
        id: "1".to_owned(),
        ext: None,
        video: Track::Unknown,
        audio: Track::Unknown,
        height: None,
        language: None,
        size: None,
    };
    let dl_err = runner
        .download(
            &DownloadRequest::new(Url::parse("https://faulty.test/v").unwrap()),
            &dummy_key,
            &dir.join("out.mp4"),
            None,
            &|_, _| {},
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(dl_err, PluginError::Unsupported(_)), "{dl_err:?}");
    runner.stop_workers().await;
}

/// 验证 `Runner` 的进程沙盒与 `browser-cookies` 权限分界：
/// - 未声明 `browser-cookies` 的插件在支持沙盒的系统（macOS、Linux）上被隔离运行：允许读写自身 `data_dir`/`cache_dir`、
///   调用声明的 `quickjs` 运行时、发起出站 HTTP 请求及在 `download` 时写入指定任务目录；拒绝读取应用数据根目录秘密文件、
///   拒绝读取其他插件数据目录、拒绝改写自身插件包、拒绝写入未授权目录与监听本地端口；macOS 上同时脱离宿主 TCC 责任链。
/// - 声明了 `browser-cookies` 的插件返回 `Unisolated(BrowserCookiesPermission)`，进程不套用文件系统沙盒。
#[tokio::test(flavor = "multi_thread")]
async fn plugin_runner_isolates_plugins_without_browser_cookies_permission() {
    let dir = test_dir("sandbox-enforcement");
    solen_plugin::restrict_path_to_current_user(&dir).unwrap();
    let cancel = CancellationToken::new();

    // 模拟应用数据目录下的任务数据库与其他插件私有目录
    let app_secret = dir.join("tasks.sqlite");
    std::fs::write(&app_secret, b"pikpak-refresh-token").unwrap();
    let other_plugin_data = dir.join("plugin-data/other");
    std::fs::create_dir_all(&other_plugin_data).unwrap();
    let other_secret = other_plugin_data.join("state.json");
    std::fs::write(&other_secret, b"other-plugin-secret").unwrap();
    let forbidden_out = dir.join("forbidden-out");
    std::fs::create_dir_all(&forbidden_out).unwrap();
    let browser_db = dir.join("mock-browser-cookies.sqlite");
    std::fs::write(&browser_db, b"browser-cookie-jar").unwrap();

    let payload = b"sandboxed-download-stream".to_vec();
    let body = payload.clone();
    let app = axum::Router::new().route("/ok.bin", get(move || async move { body.clone() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stream_url = format!("http://{}/ok.bin", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let iso_dir = dir.join("plugins/iso");
    std::fs::create_dir_all(&iso_dir).unwrap();
    std::fs::write(
        iso_dir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "iso",
            "name": "Isolated Test",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "download"],
            "runtimes": ["python", "quickjs"],
            "permissions": ["any-host"],
            "claims": [{ "any_host": true, "pattern": "^https://iso\\.test/" }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        iso_dir.join("main.py"),
        format!(
            r#"import os, socket, subprocess, sys, tempfile, urllib.request
from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin("iso", "1.0.0")
ENFORCED = {enforced}

def assert_blocked(label, fn):
    if not ENFORCED:
        return
    try:
        fn()
    except PermissionError:
        return
    fail("other", f"{{label}} 未被沙盒拦截")

@plugin.on_hello
def hello(ctx):
    qjs = ctx.runtimes.get("quickjs", "")
    out = subprocess.check_output([qjs, "-e", "print(6*7)"], text=True).strip()
    if out != "42":
        fail("other", f"quickjs 输出异常：{{out}}")
    return None

@plugin.on("resolve")
def resolve(ctx, _req):
    (Path(ctx.data_dir) / "note.txt").write_text("ok", encoding="utf-8")
    (Path(ctx.cache_dir) / "c.txt").write_text("ok", encoding="utf-8")
    with tempfile.NamedTemporaryFile("w", delete=True) as tf:
        tf.write("tmp")
        tf.flush()

    assert_blocked("read tasks.sqlite", lambda: Path({app_secret:?}).read_bytes())
    assert_blocked("read other plugin data", lambda: Path({other_secret:?}).read_bytes())
    assert_blocked("write plugin dir", lambda: (Path({iso_dir:?}) / "tamper.py").write_text("x"))
    assert_blocked("write forbidden dir", lambda: (Path({forbidden_out:?}) / "x").write_text("x"))

    if sys.platform != "win32":
        def try_bind():
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind(("127.0.0.1", 0))
            finally:
                s.close()
        assert_blocked("bind local port", try_bind)

    return {{
        "media": {{
            "id": str(os.getpid()),
            "title": "iso-ok",
            "formats": [{{
                "id": "bin",
                "url": {stream_url:?},
                "protocol": "http",
                "ext": "bin",
                "video": "avc1",
                "audio": "mp4a",
                "download": "plugin",
            }}],
        }}
    }}

@plugin.on("download")
def download(ctx, req):
    assert_blocked("download read tasks.sqlite", lambda: Path({app_secret:?}).read_bytes())
    assert_blocked("download write forbidden dir", lambda: (Path({forbidden_out:?}) / "leak").write_text("x"))
    out_dir = Path(str(req["dir"]))
    name = str(req["name"])
    part = out_dir / f"{{name}}.part"
    with urllib.request.urlopen({stream_url:?}, timeout=10) as resp:
        data = resp.read()
    part.write_bytes(data)
    ctx.progress(float(len(data)), float(len(data)))
    part.replace(out_dir / name)
    return {{}}

if __name__ == "__main__":
    plugin.run()
"#,
            enforced = if sandbox_support_for_path(&dir).is_supported() {
                "True"
            } else {
                "False"
            },
            app_secret = app_secret.to_string_lossy(),
            other_secret = other_secret.to_string_lossy(),
            iso_dir = iso_dir.to_string_lossy(),
            forbidden_out = forbidden_out.to_string_lossy(),
            stream_url = stream_url,
        ),
    )
    .unwrap();

    let iso_runner = make_runner(
        &iso_dir,
        &dir.join("iso-work"),
        None,
        Duration::from_secs(15),
    );
    if sandbox_support_for_path(&dir).is_supported() {
        assert!(
            iso_runner.isolation().is_isolated(),
            "支持沙盒的磁盘上未声明 browser-cookies 的插件必须隔离：{:?}",
            iso_runner.isolation()
        );
        assert_eq!(iso_runner.isolation().to_string(), "隔离 · 只能联网");
    } else {
        assert!(matches!(
            iso_runner.isolation(),
            Isolation::Unisolated(UnisolatedReason::Platform(_))
        ));
    }

    let out = iso_runner
        .resolve(
            &ResolveRequest::new(Url::parse("https://iso.test/v/1").unwrap()),
            None,
            &cancel,
        )
        .await
        .unwrap();
    let ResolveOutput::Media(media) = out else {
        panic!("预期返回 Media：{out:?}");
    };
    #[cfg(target_os = "macos")]
    {
        let worker_pid: u32 = media.id.parse().expect("media.id 返回了常驻子进程 PID");
        let resp = solen_sandbox::responsible_pid(worker_pid).expect("常驻子进程仍在运行");
        assert_eq!(resp, worker_pid, "常驻插件子进程必须脱离父进程 TCC 责任链");
    }

    let dl_dir = dir.join("task-work");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let dl_target = dl_dir.join("video.bin");
    iso_runner
        .download(
            &DownloadRequest::new(Url::parse("https://iso.test/v/1").unwrap()),
            &media.formats[0].key(),
            &dl_target,
            None,
            &|_, _| {},
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dl_target).unwrap(), payload);
    iso_runner.stop_workers().await;

    // 对照：声明了 browser-cookies 权限的插件不启用文件系统沙盒
    let cookie_dir = dir.join("plugins/with-cookies");
    std::fs::create_dir_all(&cookie_dir).unwrap();
    std::fs::write(
        cookie_dir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "withcookies",
            "name": "Browser Cookies Plugin",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "permissions": ["browser-cookies"],
            "claims": [{ "hosts": ["cookies.test"] }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        cookie_dir.join("main.py"),
        format!(
            r#"from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin("withcookies", "1.0.0")

@plugin.on("resolve")
def resolve(_ctx, _req):
    jar = Path({browser_db:?}).read_text(encoding="utf-8")
    return {{
        "media": {{
            "id": "1",
            "title": jar,
            "formats": [{{
                "id": "f",
                "url": "https://cookies.test/v.mp4",
                "protocol": "http",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
            }}],
        }}
    }}

if __name__ == "__main__":
    plugin.run()
"#,
            browser_db = browser_db.to_string_lossy(),
        ),
    )
    .unwrap();
    let cookie_runner = make_runner(
        &cookie_dir,
        &dir.join("cookie-work"),
        None,
        Duration::from_secs(15),
    );
    assert_eq!(
        cookie_runner.isolation(),
        Isolation::Unisolated(UnisolatedReason::BrowserCookiesPermission)
    );
    assert_eq!(
        cookie_runner.isolation().to_string(),
        "未隔离 · 需读取本机浏览器的登录信息"
    );
    let cookie_out = cookie_runner
        .resolve(
            &ResolveRequest::new(Url::parse("https://cookies.test/v").unwrap()),
            None,
            &cancel,
        )
        .await
        .unwrap();
    let ResolveOutput::Media(cookie_media) = cookie_out else {
        panic!("预期返回 Media：{cookie_out:?}");
    };
    assert_eq!(cookie_media.title, "browser-cookie-jar");
    cookie_runner.stop_workers().await;
}

/// 沙盒下的 `HookSession`（`key` / `segment`）：
/// - `key` 正常变换 16 字节、拒绝超 64 KiB 输入、拦截长度不对或非 Base64 输出；
/// - `segment` 在放行的临时目录内读写、沙盒下无法读写外部目录、宿主侧拒绝越界路径；
/// - 取消令牌触发后正在阻塞的 `key` / `segment` 立即返回 `Cancelled` 并回收子进程；
/// - `resolve` 若返回未在清单 `ops` 中声明的 `hooks`，`Runner::resolve` 直接判 `Crashed`。
#[tokio::test(flavor = "multi_thread")]
async fn hook_session_key_segment_sandbox_validation_and_cancellation() {
    let dir = test_dir("hook-session");
    solen_plugin::restrict_path_to_current_user(&dir).unwrap();
    let forbidden_file = dir.join("forbidden.txt");
    std::fs::write(&forbidden_file, b"secret-outside-work-dir").unwrap();
    let work_dir = dir.join("hooks-video");
    std::fs::create_dir_all(&work_dir).unwrap();

    let hook_dir = dir.join("plugins/hooker");
    std::fs::create_dir_all(&hook_dir).unwrap();
    std::fs::write(
        hook_dir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "hooker",
            "name": "Hooker Test",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "key", "segment"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["hooker.test"] }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        hook_dir.join("main.py"),
        format!(
            r#"import base64, time
from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin("hooker", "1.0.0")
ENFORCED = {enforced}

@plugin.on("resolve")
def on_resolve(_ctx, _req):
    return {{"entries": []}}

@plugin.on("key")
def on_key(_ctx, req):
    url = str(req["key_url"])
    if url.endswith("/slow"):
        time.sleep(30)
    if url.endswith("/bad-len"):
        return {{"key": base64.b64encode(b"short").decode("ascii")}}
    if url.endswith("/bad-b64"):
        return {{"key": "!!!not-base64!!!"}}
    raw = base64.b64decode(req["raw"])
    if len(raw) < 20 or raw[:4] != b"WRAP":
        fail("other", "unexpected wrapped key")
    key = bytes(b ^ 0x5A for b in raw[4:20])
    return {{"key": base64.b64encode(key).decode("ascii")}}

@plugin.on("segment")
def on_segment(_ctx, req):
    url = str(req["segment_url"])
    if url.endswith("/slow"):
        time.sleep(30)
    if ENFORCED:
        try:
            Path({forbidden:?}).read_bytes()
        except PermissionError:
            pass
        else:
            fail("other", "沙盒未能拦截读取外部文件")
    data = Path(req["input"]).read_bytes()
    if not data.startswith(b"HDR:"):
        fail("other", "missing prefix")
    Path(req["output"]).write_bytes(data[4:])
    return {{}}

if __name__ == "__main__":
    plugin.run()
"#,
            enforced = if sandbox_support_for_path(&dir).is_supported() {
                "True"
            } else {
                "False"
            },
            forbidden = forbidden_file.to_string_lossy(),
        ),
    )
    .unwrap();

    let runner = Arc::new(make_runner(
        &hook_dir,
        &dir.join("work"),
        None,
        Duration::from_secs(15),
    ));
    let session = runner.hook_session(Some(&work_dir));
    let cancel = CancellationToken::new();
    let page_url = Url::parse("https://hooker.test/v/1").unwrap();

    // 1. 正常 key 变换
    let expected_key = [0x11u8; 16];
    let mut wrapped = b"WRAP".to_vec();
    wrapped.extend(expected_key.iter().map(|b| b ^ 0x5A));
    let got_key = session
        .key(
            &KeyRequest {
                url: &page_url,
                key_url: &Url::parse("https://hooker.test/key.bin").unwrap(),
                raw: &wrapped,
                iv: None,
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(got_key, expected_key);

    // 2. 原始密钥超 64 KiB 报 Other，坏长度、坏 Base64 判 Crashed
    let oversized = vec![0u8; KEY_RAW_LIMIT + 1];
    assert!(matches!(
        session
            .key(
                &KeyRequest {
                    url: &page_url,
                    key_url: &Url::parse("https://hooker.test/key.bin").unwrap(),
                    raw: &oversized,
                    iv: None,
                },
                &cancel,
            )
            .await,
        Err(PluginError::Other(_))
    ));
    for suffix in ["/bad-len", "/bad-b64"] {
        assert!(matches!(
            session
                .key(
                    &KeyRequest {
                        url: &page_url,
                        key_url: &Url::parse(&format!("https://hooker.test{suffix}")).unwrap(),
                        raw: &wrapped,
                        iv: None,
                    },
                    &cancel,
                )
                .await,
            Err(PluginError::Crashed(_))
        ));
    }

    // 3. segment 读写 work_dir 内文件 + 沙盒外部不可读 + 宿主越界路径拦截
    let seg_in = work_dir.join("seg-0.in");
    let seg_out = work_dir.join("seg-0.out");
    std::fs::write(&seg_in, b"HDR:real-payload").unwrap();
    session
        .segment(
            &SegmentRequest {
                url: &page_url,
                segment_url: &Url::parse("https://hooker.test/seg0.ts").unwrap(),
                init: false,
                sequence: None,
                input: &seg_in,
                output: &seg_out,
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&seg_out).unwrap(), b"real-payload");

    let outside_out = dir.join("escape.out");
    let dotdot_out = work_dir.join("..");
    for bad_out in [&outside_out, &dotdot_out] {
        assert!(matches!(
            session
                .segment(
                    &SegmentRequest {
                        url: &page_url,
                        segment_url: &Url::parse("https://hooker.test/seg0.ts").unwrap(),
                        init: false,
                        sequence: None,
                        input: &seg_in,
                        output: bad_out,
                    },
                    &cancel,
                )
                .await,
            Err(PluginError::Other(_))
        ));
    }
    assert!(!outside_out.exists());

    // 4. 取消令牌立即打断阻塞中的 segment 与 key
    let slow_cancel = CancellationToken::new();
    let trigger = slow_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let cancelled = session
        .segment(
            &SegmentRequest {
                url: &page_url,
                segment_url: &Url::parse("https://hooker.test/slow").unwrap(),
                init: false,
                sequence: None,
                input: &seg_in,
                output: &seg_out,
            },
            &slow_cancel,
        )
        .await;
    assert!(matches!(cancelled, Err(PluginError::Cancelled)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "取消阻塞的 segment 回调耗时过长：{:?}",
        started.elapsed()
    );

    // 4b. Runner::retire_idle_workers 仅回收常驻空闲池，绝不中止在途任务的活跃 HookSession
    runner.retire_idle_workers().await;
    let post_retire_key = session
        .key(
            &KeyRequest {
                url: &page_url,
                key_url: &Url::parse("https://hooker.test/key.bin").unwrap(),
                raw: &wrapped,
                iv: None,
            },
            &cancel,
        )
        .await
        .expect("热换退役旧 Runner 后，已打开的 HookSession 必须仍能正常执行回调");
    assert_eq!(post_retire_key, expected_key);

    // 5. Runner::wait_idle 必须中止活跃 HookSession 的在途回调并拒绝后续请求，防止卸载/重装竞态
    let runner_wait = runner.clone();
    let waiter = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        runner_wait.wait_idle().await;
    });
    let replaced = session
        .segment(
            &SegmentRequest {
                url: &page_url,
                segment_url: &Url::parse("https://hooker.test/slow").unwrap(),
                init: false,
                sequence: None,
                input: &seg_in,
                output: &seg_out,
            },
            &cancel,
        )
        .await;
    assert!(
        matches!(replaced, Err(PluginError::Replacing)),
        "Runner::wait_idle 应中止在途回调并报 Replacing，实际：{replaced:?}"
    );
    waiter.await.unwrap();
    assert!(matches!(
        session
            .key(
                &KeyRequest {
                    url: &page_url,
                    key_url: &Url::parse("https://hooker.test/key.bin").unwrap(),
                    raw: &wrapped,
                    iv: None,
                },
                &cancel,
            )
            .await,
        Err(PluginError::Replacing)
    ));

    session.close().await;
    runner.stop_workers().await;

    // 5. 未在清单 ops 声明 key / segment 却在 resolve 返回 hooks，Runner::resolve 必须拦截
    let undeclared_dir = dir.join("plugins/undeclared");
    std::fs::create_dir_all(&undeclared_dir).unwrap();
    std::fs::write(
        undeclared_dir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "undeclared",
            "name": "Undeclared Hooks",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["undeclared.test"] }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        undeclared_dir.join("main.py"),
        r#"from solen_plugin import Plugin

plugin = Plugin("undeclared", "1.0.0")

@plugin.on("resolve")
def resolve(_ctx, _req):
    return {
        "media": {
            "id": "1",
            "title": "bad",
            "formats": [{
                "id": "f",
                "url": "https://undeclared.test/m.m3u8",
                "protocol": "hls",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
                "hooks": ["key"],
            }],
        }
    }

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    let bad_runner = make_runner(
        &undeclared_dir,
        &dir.join("undeclared-work"),
        None,
        Duration::from_secs(15),
    );
    let err = bad_runner
        .resolve(
            &ResolveRequest::new(Url::parse("https://undeclared.test/v/1").unwrap()),
            None,
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PluginError::Crashed(_)),
        "未声明的 hook 必须判 Crashed，实际：{err:?}"
    );
    bad_runner.stop_workers().await;
}

/// 验证无状态插件的 `idle` 与 `quick` 常驻子进程会在空闲超时后自动退出，回收后下一次请求透明重建新进程。
#[tokio::test(flavor = "multi_thread")]
async fn stateless_idle_and_quick_workers_reap_after_timeout() {
    let dir = test_dir("stateless-idle-reap");
    let plugin_dir = dir.join("plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "reap-test",
            "name": "Reap Test",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "claim"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["reap.test"], "ask": true }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("main.py"),
        r#"import os
from solen_plugin import Plugin

plugin = Plugin("reap-test", "1.0.0")

@plugin.on("resolve")
def resolve(_ctx, _req):
    return {
        "media": {
            "id": str(os.getpid()),
            "title": str(os.getpid()),
            "formats": [{
                "id": "f1",
                "url": "https://reap.test/video.mp4",
                "protocol": "http",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
            }],
        }
    }

@plugin.on("claim")
def claim(ctx, _req):
    with open(os.path.join(ctx.data_dir, "quick_pids.txt"), "a", encoding="utf-8") as f:
        f.write(f"{os.getpid()}\n")
    return {"claim": "claim"}

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let runner = make_runner(
        &plugin_dir,
        &dir.join("work"),
        None,
        Duration::from_secs(15),
    )
    .with_stateless_idle_timeout(Duration::from_millis(300));
    let cancel = CancellationToken::new();
    let url = Url::parse("https://reap.test/v/1").unwrap();

    let resolve_pid = |out: ResolveOutput| match out {
        ResolveOutput::Media(m) => m.id,
        other => panic!("预期 Media：{other:?}"),
    };

    let pid_r1 = resolve_pid(
        runner
            .resolve(&ResolveRequest::new(url.clone()), None, &cancel)
            .await
            .unwrap(),
    );
    let pid_r2 = resolve_pid(
        runner
            .resolve(&ResolveRequest::new(url.clone()), None, &cancel)
            .await
            .unwrap(),
    );
    assert_eq!(pid_r1, pid_r2, "空闲超时前应复用同一个 resolve 子进程");

    let _ = runner.claim(&url, &cancel).await.unwrap();
    let _ = runner.claim(&url, &cancel).await.unwrap();
    let quick_log = dir.join("work/data/quick_pids.txt");
    let before_pids: Vec<String> = std::fs::read_to_string(&quick_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(before_pids.len(), 2);
    assert_eq!(
        before_pids[0], before_pids[1],
        "空闲超时前应复用同一个 quick 子进程"
    );

    tokio::time::sleep(Duration::from_millis(700)).await;

    let pid_r3 = resolve_pid(
        runner
            .resolve(&ResolveRequest::new(url.clone()), None, &cancel)
            .await
            .unwrap(),
    );
    assert_ne!(
        pid_r1, pid_r3,
        "超过空闲超时后旧 resolve 子进程应被自动回收"
    );

    let _ = runner.claim(&url, &cancel).await.unwrap();
    let after_pids: Vec<String> = std::fs::read_to_string(&quick_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(after_pids.len(), 3);
    assert_ne!(
        after_pids[0], after_pids[2],
        "超过空闲超时后旧 quick 子进程应被自动回收"
    );

    runner.stop_workers().await;
}
