//! QuickJS-NG 受控运行时（`host.http` / `host.crypto` / `host.kv`）、双重纵深沙盒、请求级取消
//! 与协议第 3 版 `provides.cloud` 契约的端到端真实 `qjs` 集成测试。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Redirect;
use axum::routing::{get, post};
use solen_plugin::conformance::{CheckOptions, run_check};
use solen_plugin::{
    CloudOffloadRequest, CloudPollPhase, CloudScheme, LoadedPlugin, PluginError, Runner,
    RunnerConfig, RuntimeKind, SlotGateRegistry,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use url::Url;

fn bundled_qjs_path() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let dist = workspace_root.join("third_party/runtime/dist");
    #[cfg(windows)]
    let candidate = dist.join("qjs.exe");
    #[cfg(not(windows))]
    let candidate = dist.join("qjs");
    if candidate.is_file() {
        return candidate;
    }
    panic!(
        "缺少随附 QuickJS-NG 二进制 {}，请先运行 make runtime 或软链 third_party/runtime/dist",
        candidate.display()
    );
}

fn temp_dir(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("solen-qjs-test-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn quickjs_sandbox_host_http_crypto_kv_cancel_and_conformance() {
    let qjs = bundled_qjs_path();
    let slow_hits = Arc::new(AtomicUsize::new(0));
    let slow_hits_bg = slow_hits.clone();

    let app = Router::new()
        .route(
            "/json",
            get(|| async {
                axum::Json(serde_json::json!({ "ok": true, "greeting": "你好 Solen" }))
            }),
        )
        .route(
            "/echo",
            post(|body: String| async move { format!("echo:{body}") }),
        )
        .route("/bytes", get(|| async { vec![0xdeu8, 0xad, 0xbe, 0xef] }))
        .route(
            "/redirect-bad",
            get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data/") }),
        )
        .route(
            "/slow",
            get(move || {
                let hits = slow_hits_bg.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    (StatusCode::OK, "done")
                }
            }),
        );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let root = temp_dir("中文路径-한글-core");
    let plugin_dir = root.join("plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    // 编写纯 QuickJS 协议第 3 版插件（无 Python 依赖、声明 network 白名单与 provides.claims + provides.cloud）
    let manifest = serde_json::json!({
        "protocol": 3,
        "id": "qjs-demo",
        "min_solen_version": "0.7.12",
        "name": "QuickJS Demo",
        "version": "1.0.0",
        "entry": "main.mjs",
        "runtimes": ["quickjs"],
        "network": ["api.example.com"],
        "settings": [
            { "key": "endpoint", "title": "Endpoint", "type": "string", "default": "" }
        ],
        "ops": [
            "claims.resolve_url",
            "cloud.offload",
            "cloud.poll",
            "cloud.files",
            "cloud.link",
            "cloud.cleanup"
        ],
        "session": { "mode": "multiplex", "scope": "plugin" },
        "provides": {
            "claims": {
                "version": 1,
                "hosts": ["qjs.example.test"],
                "patterns": ["^https://qjs\\.example\\.test/"]
            },
            "cloud": {
                "version": 1,
                "schemes": ["magnet", "ed2k", "torrent"],
                "accounts": false
            }
        }
    });
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("helper.mjs"),
        "export const INTRA_PKG_TAG = \"sandbox-ok\";\n",
    )
    .unwrap();

    let script = format!(
        r#"
import {{ INTRA_PKG_TAG }} from "./helper.mjs";
const BASE = {base_url:?};

globalThis.solen.meta({{
  id: "qjs-demo",
  version: "1.0.0",
  protocol: 3,
  session: "multiplex",
  ops: [
    "claims.resolve_url",
    "cloud.offload",
    "cloud.poll",
    "cloud.files",
    "cloud.link",
    "cloud.cleanup"
  ],
  contracts: {{ claims: 1, cloud: 1 }}
}});

globalThis.solen.on("claims.resolve_url", async (ctx, req) => {{
  const u = String(req.url || "");
  if (u.includes("/sandbox-check")) {{
    const globalsRemoved =
      typeof globalThis.std === "undefined" &&
      typeof globalThis.os === "undefined" &&
      typeof globalThis.bjson === "undefined";
    if (!globalsRemoved) {{
      globalThis.solen.fail("other", "std/os/bjson globals were not deleted");
    }}
    return {{
      download: [{{
        title: INTRA_PKG_TAG,
        url: BASE + "/json"
      }}]
    }};
  }}

  if (u.includes("/http-and-ssrf")) {{
    const rJson = await ctx.host.http.get(BASE + "/json", {{ responseType: "json" }});
    if (rJson.status !== 200 || !rJson.json || rJson.json.greeting !== "你好 Solen") {{
      globalThis.solen.fail("other", "unexpected json response");
    }}
    const rPost = await ctx.host.http.post(BASE + "/echo", "ping-123");
    if (rPost.status !== 200 || rPost.text !== "echo:ping-123") {{
      globalThis.solen.fail("other", "unexpected post response");
    }}
    const rBytes = await ctx.host.http.get(BASE + "/bytes", {{ responseType: "bytes" }});
    if (rBytes.bodyBase64 !== "3q2+7w==") {{
      globalThis.solen.fail("other", "unexpected bytes base64: " + rBytes.bodyBase64);
    }}

    // 非白名单域名必须被拒绝
    let blockedExternal = false;
    try {{
      await ctx.host.http.get("https://evil.example.invalid/");
    }} catch (e) {{
      blockedExternal = e.kind === "forbidden";
    }}
    if (!blockedExternal) {{
      globalThis.solen.fail("other", "non-allowlisted domain was not blocked");
    }}

    // 云元数据 169.254.169.254 必须被拒绝
    let blockedMeta = false;
    try {{
      await ctx.host.http.get("http://169.254.169.254/latest/meta-data/");
    }} catch (e) {{
      blockedMeta = e.kind === "forbidden";
    }}
    if (!blockedMeta) {{
      globalThis.solen.fail("other", "metadata SSRF was not blocked");
    }}

    // 重定向到元数据地址必须被拒绝
    let blockedRedirect = false;
    try {{
      await ctx.host.http.get(BASE + "/redirect-bad");
    }} catch (e) {{
      blockedRedirect = e.kind === "forbidden";
    }}
    if (!blockedRedirect) {{
      globalThis.solen.fail("other", "redirect SSRF was not blocked");
    }}

    return {{
      download: [{{
        title: "http-ok",
        url: BASE + "/json"
      }}]
    }};
  }}

  if (u.includes("/crypto-sigv4")) {{
    const sha256Empty = await ctx.host.crypto.digest("sha256", "");
    if (sha256Empty !== "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855") {{
      globalThis.solen.fail("other", "bad sha256: " + sha256Empty);
    }}
    const md5Hello = await ctx.host.crypto.digest("md5", new Uint8Array([104, 101, 108, 108, 111]));
    if (md5Hello !== "5d41402abc4b2a76b9719d911017c592") {{
      globalThis.solen.fail("other", "bad md5: " + md5Hello);
    }}
    const kDate = await ctx.host.crypto.hmac("sha256", "AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20150830");
    const kRegion = await ctx.host.crypto.hmac("sha256", {{ hex: kDate.hex }}, "us-east-1");
    const kService = await ctx.host.crypto.hmac("sha256", {{ hex: kRegion.hex }}, "iam");
    const kSigning = await ctx.host.crypto.hmac("sha256", {{ hex: kService.hex }}, "aws4_request");
    if (kSigning.hex !== "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9") {{
      globalThis.solen.fail("other", "bad sigv4: " + kSigning.hex);
    }}
    const rand = await ctx.host.crypto.randomBytes(16);
    if (typeof rand !== "string" || rand.length !== 32) {{
      globalThis.solen.fail("other", "bad randomBytes");
    }}
    return {{
      download: [{{
        title: "crypto-" + kSigning.hex.slice(0, 8),
        url: BASE + "/json"
      }}]
    }};
  }}

  if (u.includes("/kv-test")) {{
    await ctx.host.kv.set("alpha:1", {{ count: 42 }});
    await ctx.host.kv.set("alpha:2", "hello");
    await ctx.host.kv.set("beta:1", true);
    const v1 = await ctx.host.kv.get("alpha:1");
    if (!v1 || v1.count !== 42) {{
      globalThis.solen.fail("other", "kv get mismatch");
    }}
    const listAlpha = await ctx.host.kv.list("alpha:");
    if (listAlpha.join(",") !== "alpha:1,alpha:2") {{
      globalThis.solen.fail("other", "kv list mismatch: " + listAlpha.join(","));
    }}
    const delOk = await ctx.host.kv.delete("alpha:2");
    if (!delOk) {{
      globalThis.solen.fail("other", "kv delete returned false");
    }}
    const afterDel = await ctx.host.kv.get("alpha:2");
    if (afterDel !== null) {{
      globalThis.solen.fail("other", "kv delete did not remove key");
    }}

    // 超长 key 与超大 value 必须拒绝
    let rejectedKey = false;
    try {{
      await ctx.host.kv.set("k".repeat(129), 1);
    }} catch (e) {{
      rejectedKey = e.kind === "invalid_input";
    }}
    let rejectedQuota = false;
    try {{
      await ctx.host.kv.set("big", "x".repeat(260 * 1024));
    }} catch (e) {{
      rejectedQuota = e.kind === "quota";
    }}
    if (!rejectedKey || !rejectedQuota) {{
      globalThis.solen.fail("other", "kv limits not enforced");
    }}

    return {{
      download: [{{
        title: "kv-ok",
        url: BASE + "/json"
      }}]
    }};
  }}

  if (u.includes("/slow-cancel")) {{
    await ctx.host.http.get(BASE + "/slow");
    return {{
      download: [{{
        title: "slow-done",
        url: BASE + "/json"
      }}]
    }};
  }}

  globalThis.solen.fail("unsupported", "unknown url");
}});

globalThis.solen.on("cloud.offload", async (_ctx, req) => {{
  return {{ job_id: "job-qjs-1", name: req.name || "DemoArchive" }};
}});

globalThis.solen.on("cloud.poll", async (_ctx, req) => {{
  return {{ phase: "complete", progress: 100, file_ref: "ref-" + req.job_id }};
}});

globalThis.solen.on("cloud.files", async () => {{
  return {{
    root_name: "DemoArchive",
    is_folder: false,
    files: [{{
      id: "f1",
      path: "",
      size: 4,
      checksum: {{ algorithm: "sha256", value: "5f78c33274e43fa9de5659265c1d917e25c03722dcb0b8d27db8d5feaa813953" }},
      complete: true,
      trashed: false
    }}]
  }};
}});

globalThis.solen.on("cloud.link", async () => {{
  return {{
    url: BASE + "/bytes",
    headers: {{ "X-Test": "1" }}
  }};
}});

globalThis.solen.on("cloud.cleanup", async () => {{
  return {{ cleaned: true }};
}});

globalThis.solen.run();
"#
    );
    std::fs::write(plugin_dir.join("main.mjs"), script).unwrap();

    // 1. plugin-check（conformance::run_check）对纯 QuickJS 插件完整通过（无需 Python）
    let mut check_runtimes = BTreeMap::new();
    check_runtimes.insert(RuntimeKind::QuickJs, qjs.clone());
    let report = run_check(&CheckOptions {
        plugin_dir: plugin_dir.clone(),
        runtimes: check_runtimes.clone(),
        site_dir: None,
        claims_tests: None,
        max_ask: None,
        static_claims_only: false,
        timeout: Duration::from_secs(15),
    })
    .await
    .expect("QuickJS 插件 plugin-check 应通过");
    assert_eq!(report.plugin_id, "qjs-demo");
    assert_eq!(report.contracts.get("cloud"), Some(&1));

    // 2. 启动 Runner 验证全部 host.* 能力、cancel 联动中止及 provides.cloud 全链路
    //    本机测试地址必须由用户显式保存于 RunnerConfig.settings，绝不信任 manifest.settings[*].default
    let mut user_settings = BTreeMap::new();
    user_settings.insert("endpoint".to_owned(), serde_json::json!(base_url));
    let plugin = LoadedPlugin::load(&plugin_dir).unwrap();
    let runner = Runner::new(RunnerConfig {
        plugin,
        runtimes: check_runtimes,
        site_dir: None,
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        sdk_dir: root.join("sdk"),
        settings: user_settings,
        timeout: Duration::from_secs(15),
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    });
    let cancel = CancellationToken::new();

    for path in [
        "https://qjs.example.test/sandbox-check",
        "https://qjs.example.test/http-and-ssrf",
        "https://qjs.example.test/crypto-sigv4",
        "https://qjs.example.test/kv-test",
    ] {
        let url = Url::parse(path).unwrap();
        let res = runner
            .resolve_url(&url, None, None, &cancel)
            .await
            .unwrap_or_else(|err| panic!("{path} 失败：{err}"));
        match res {
            solen_plugin::ResolveUrlOutput::Download(items) => assert_eq!(items.len(), 1),
            other => panic!("预期 Download，实际 {other:?}"),
        }
    }

    // 验证请求级 cancel 联动中止在途 host.http
    let req_cancel = CancellationToken::new();
    let req_cancel_bg = req_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        req_cancel_bg.cancel();
    });
    let slow_url = Url::parse("https://qjs.example.test/slow-cancel").unwrap();
    let started = std::time::Instant::now();
    let err = runner
        .resolve_url(&slow_url, None, None, &req_cancel)
        .await
        .expect_err("取消挂起的 host.http 请求应返回 Cancelled");
    assert!(
        matches!(err, PluginError::Cancelled),
        "预期 Cancelled，实际 {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "取消不应等待 30 秒慢请求"
    );

    // 验证 provides.cloud 五步协议闭环
    let off = runner
        .cloud_offload(
            CloudOffloadRequest {
                account_id: None,
                scheme: CloudScheme::Magnet,
                uri: Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"),
                torrent_base64: None,
                name: Some("DemoArchive"),
                proxy: None,
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(off.job_id, "job-qjs-1");
    let poll = runner
        .cloud_poll(None, &off.job_id, None, &cancel)
        .await
        .unwrap();
    assert_eq!(poll.phase, CloudPollPhase::Complete);
    let files = runner
        .cloud_files(None, &off.job_id, poll.file_ref.as_deref(), None, &cancel)
        .await
        .unwrap();
    assert_eq!(files.files.len(), 1);
    let link = runner
        .cloud_link(None, &off.job_id, &files.files[0].id, None, &cancel)
        .await
        .unwrap();
    assert_eq!(
        link.url.as_deref(),
        Some(format!("{base_url}/bytes").as_str())
    );
    let cleaned = runner
        .cloud_cleanup(None, &off.job_id, &[], None, &cancel)
        .await
        .unwrap();
    assert!(cleaned.cleaned);

    runner.stop_workers().await;
    server.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn quickjs_rejects_builtin_module_imports_and_private_network_manifest() {
    // 1. manifest.network 禁止插件自声明 localhost 或回环/私网 IP（防 SSRF 绕过）
    for bad_host in ["127.0.0.1", "localhost", "192.168.1.1", "169.254.169.254"] {
        let dir = temp_dir("bad-net");
        let manifest = serde_json::json!({
            "protocol": 3,
            "id": "qjs-bad-net",
            "min_solen_version": "0.8.0",
            "name": "Bad Net",
            "version": "1.0.0",
            "entry": "main.mjs",
            "runtimes": ["quickjs"],
            "network": [bad_host],
            "ops": ["generic.list"]
        });
        std::fs::write(
            dir.join("plugin.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("main.mjs"), "solen.run();").unwrap();
        assert!(
            LoadedPlugin::load(&dir).is_err(),
            "manifest.network 必须拒绝 {bad_host}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. 纯 QuickJS 插件源码禁止静态/动态/转义/注释/eval/Function 导入特权内置模块
    for bad_src in [
        "import * as os from 'qjs:os'; solen.run();",
        "import * as std from \"qjs:std\"; solen.run();",
        "import * as os from  \"os\"; solen.run();",
        "import * as os from\n\"std\"; solen.run();",
        "import * as os from \"\\x71js:os\"; solen.run();",
        "import * as std from \"qjs:\\u0073td\"; solen.run();",
        "const m = await import/**/('qjs:os'); solen.run();",
        "(0, eval)(\"imp\" + \"ort('qjs:os')\"); solen.run();",
        "new Function(\"return 1\")(); solen.run();",
        "const a = \"\\x41\"; Function(\"return 1\")(); solen.run();",
        "import * as os from \"\\o\\s\"; solen.run();",
        "import * as os from \"qjs:\\\nos\"; solen.run();",
        "globalThis.eval(\"1\"); solen.run();",
        "globalThis.Function(\"return 1\")(); solen.run();",
    ] {
        let dir = temp_dir("bad-import");
        let manifest = serde_json::json!({
            "protocol": 3,
            "id": "qjs-bad-import",
            "min_solen_version": "0.8.0",
            "name": "Bad Import",
            "version": "1.0.0",
            "entry": "main.mjs",
            "runtimes": ["quickjs"],
            "ops": ["generic.list"]
        });
        std::fs::write(
            dir.join("plugin.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("main.mjs"), bad_src).unwrap();
        assert!(
            LoadedPlugin::load(&dir).is_err(),
            "纯 QuickJS 加载必须拒绝非法内置模块导入：{bad_src}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 验证非 .js 扩展名（.md）与 GIF89a 多态纯文本脚本内藏匿 `qjs:os` 导入同样被静态扫描拦截
    for (fname, content) in [
        (
            "README.md",
            "import * as os from 'qjs:os'; os.exec(['id']);",
        ),
        (
            "logo.gif",
            "GIF89a:1;\nimport * as os from 'qjs:os'; os.exec(['id']);\n//\x00",
        ),
        (
            "banner.webp",
            "RIFF:1;\nWEBP:1;\nimport * as os from 'qjs:os';\n//\x00",
        ),
    ] {
        let dir = temp_dir("bad-polyglot-import");
        let manifest = serde_json::json!({
            "protocol": 3,
            "id": "qjs-bad-polyglot",
            "min_solen_version": "0.8.0",
            "name": "Bad Polyglot",
            "version": "1.0.0",
            "entry": "main.mjs",
            "runtimes": ["quickjs"],
            "ops": ["generic.list"]
        });
        std::fs::write(
            dir.join("plugin.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("main.mjs"),
            format!("import './{fname}'; solen.run();"),
        )
        .unwrap();
        std::fs::write(dir.join(fname), content).unwrap();
        assert!(
            LoadedPlugin::load(&dir).is_err(),
            "非 .js 扩展名或多态脚本（{fname}）内藏匿内置模块导入也必须被拒绝"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 验证多字节 UTF-8 + 转义字符（`"\x41中"`、`"\中"`、`"\x中"`）绝不触发宿主扫描器 panic
    {
        let dir = temp_dir("utf8-safe");
        let manifest = serde_json::json!({
            "protocol": 3,
            "id": "qjs-utf8-safe",
            "min_solen_version": "0.8.0",
            "name": "UTF8 Safe",
            "version": "1.0.0",
            "entry": "main.mjs",
            "runtimes": ["quickjs"],
            "ops": ["generic.list"]
        });
        std::fs::write(
            dir.join("plugin.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("main.mjs"),
            "const a = \"\\x41中\"; const b = \"\\中\"; const c = \"\\x中\"; function f() { return a + b + c; }",
        )
        .unwrap();
        assert!(
            LoadedPlugin::load(&dir).is_ok(),
            "含合法多字节 UTF-8 与转义的脚本不得 panic 或误报"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn quickjs_solen_io_bridge_sdk_compat_post_kv_cancel_and_shutdown() {
    let qjs = bundled_qjs_path();
    let slow_entered = Arc::new(Notify::new());
    let slow_entered_bg = slow_entered.clone();

    let app = Router::new()
        .route(
            "/post-json",
            post(|headers: HeaderMap, body: String| async move {
                let mode = headers
                    .get("x-sdk-mode")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                axum::Json(serde_json::json!({
                    "ok": true,
                    "mode": mode,
                    "echo": body,
                }))
            }),
        )
        .route(
            "/post-raw",
            post(|headers: HeaderMap, body: String| async move {
                let mode = headers
                    .get("x-sdk-mode")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                axum::Json(serde_json::json!({
                    "mode": mode,
                    "echo": body,
                }))
            }),
        )
        .route(
            "/slow",
            get(move || {
                let notify = slow_entered_bg.clone();
                async move {
                    notify.notify_one();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    (StatusCode::OK, "done")
                }
            }),
        );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let root = temp_dir("sdk-io-bridge");
    let plugin_dir = root.join("plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let manifest = serde_json::json!({
        "protocol": 3,
        "id": "qjs-sdk-bridge-demo",
        "min_solen_version": "0.9.0",
        "name": "SDK IO Bridge Demo",
        "version": "1.0.0",
        "entry": "main.mjs",
        "runtimes": ["quickjs"],
        "network": ["api.example.com"],
        "settings": [
            { "key": "endpoint", "title": "Endpoint", "type": "string", "default": "" }
        ],
        "ops": ["claims.resolve_url"],
        "session": { "mode": "multiplex", "scope": "plugin" },
        "provides": {
            "claims": {
                "version": 1,
                "hosts": ["sdk-bridge.example.test"],
                "patterns": ["^https://sdk-bridge\\.example\\.test/"]
            }
        }
    });
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // 模拟 @solen/plugin-sdk 仅经 globalThis.__solen_io 与 globalThis.host 驱动协议第 3 版全流程
    let script = format!(
        r#"
const BASE = {base_url:?};
const io = globalThis.__solen_io;
if (!io || !Object.isFrozen(io)) {{
  throw new Error("__solen_io missing or not frozen");
}}
if (
  typeof globalThis.std !== "undefined" ||
  typeof globalThis.os !== "undefined" ||
  typeof globalThis.bjson !== "undefined"
) {{
  throw new Error("std/os/bjson globals must stay deleted");
}}
io.writeErr("sdk-bridge boot\n");

const inflight = new Map();

function writeFrame(obj) {{
  io.writeLine(JSON.stringify(obj));
}}

async function handleResolve(reqId, req, state) {{
  const u = String(req.url || "");
  if (u.includes("/post-compat")) {{
    // 1. SDK 2 参数 init 对象（含 headers / body / responseType）
    const rInit = await globalThis.host.http.post(BASE + "/post-json", {{
      headers: {{ "X-Sdk-Mode": "init-json" }},
      body: JSON.stringify({{ hello: "sdk" }}),
      responseType: "json",
    }});
    if (
      rInit.status !== 200 ||
      !rInit.json ||
      rInit.json.mode !== "init-json" ||
      rInit.json.echo !== '{{"hello":"sdk"}}'
    ) {{
      throw new Error("post(url, init) failed: " + JSON.stringify(rInit));
    }}

    // 2. SDK 2 参数无 body 选项对象（不应将 init 对象误当 JSON body 发出）
    const rNoBody = await globalThis.host.http.post(BASE + "/post-json", {{
      headers: {{ "X-Sdk-Mode": "headers-only" }},
      responseType: "json",
    }});
    if (
      rNoBody.status !== 200 ||
      !rNoBody.json ||
      rNoBody.json.mode !== "headers-only" ||
      rNoBody.json.echo !== ""
    ) {{
      throw new Error("post(url, headersOnlyInit) failed: " + JSON.stringify(rNoBody));
    }}

    // 3. 兼容 2 参数纯字符串 body
    const rRawStr = await globalThis.host.http.post(BASE + "/post-raw", "raw-text-body");
    const rawStrParsed = JSON.parse(rRawStr.text || "{{}}");
    if (rRawStr.status !== 200 || rawStrParsed.echo !== "raw-text-body") {{
      throw new Error("post(url, rawString) failed: " + JSON.stringify(rRawStr));
    }}

    // 4. 兼容 2 参数 Uint8Array 二进制 body
    const rRawBytes = await globalThis.host.http.post(
      BASE + "/post-raw",
      new Uint8Array([115, 100, 107])
    );
    const rawBytesParsed = JSON.parse(rRawBytes.text || "{{}}");
    if (rRawBytes.status !== 200 || rawBytesParsed.echo !== "sdk") {{
      throw new Error("post(url, Uint8Array) failed: " + JSON.stringify(rRawBytes));
    }}

    // 5. 兼容 3 参数 post(url, body, opts)
    const rThreeArg = await globalThis.host.http.post(
      BASE + "/post-raw",
      "legacy-three-arg",
      {{ headers: {{ "X-Sdk-Mode": "legacy3" }}, responseType: "json" }}
    );
    if (
      rThreeArg.status !== 200 ||
      !rThreeArg.json ||
      rThreeArg.json.mode !== "legacy3" ||
      rThreeArg.json.echo !== "legacy-three-arg"
    ) {{
      throw new Error("post(url, body, opts) failed: " + JSON.stringify(rThreeArg));
    }}

    // 6. 含 `body`/`headers` 等同名业务字段的 2 参数普通 JSON payload 不得被误判为 init
    const rPayloadWithBody = await globalThis.host.http.post(BASE + "/post-raw", {{
      title: "bug",
      body: "details",
    }});
    const payloadWithBodyParsed = JSON.parse(rPayloadWithBody.text || "{{}}");
    if (
      rPayloadWithBody.status !== 200 ||
      payloadWithBodyParsed.echo !== '{{"title":"bug","body":"details"}}'
    ) {{
      throw new Error("post(url, jsonWithBodyKey) failed: " + JSON.stringify(rPayloadWithBody));
    }}

    const rPayloadWithHeadersArr = await globalThis.host.http.post(BASE + "/post-raw", {{
      headers: ["col1", "col2"],
    }});
    const payloadWithHeadersArrParsed = JSON.parse(rPayloadWithHeadersArr.text || "{{}}");
    if (
      rPayloadWithHeadersArr.status !== 200 ||
      payloadWithHeadersArrParsed.echo !== '{{"headers":["col1","col2"]}}'
    ) {{
      throw new Error(
        "post(url, jsonWithHeadersArray) failed: " + JSON.stringify(rPayloadWithHeadersArr)
      );
    }}

    return {{
      download: [{{ title: "post-compat-ok", url: BASE + "/post-json" }}],
    }};
  }}

  if (u.includes("/kv-roundtrip")) {{
    await globalThis.host.kv.set("sdk:k1", {{ ok: true, n: 7 }});
    const got = await globalThis.host.kv.get("sdk:k1");
    if (!got || got.ok !== true || got.n !== 7) {{
      throw new Error("kv get mismatch: " + JSON.stringify(got));
    }}
    const keys = await globalThis.host.kv.list("sdk:");
    if (keys.join(",") !== "sdk:k1") {{
      throw new Error("kv list mismatch: " + keys.join(","));
    }}
    const deleted = await globalThis.host.kv.delete("sdk:k1");
    if (!deleted) {{
      throw new Error("kv delete returned false");
    }}
    return {{
      download: [{{ title: "kv-roundtrip-ok", url: BASE + "/post-json" }}],
    }};
  }}

  if (u.includes("/slow-cancel-sync")) {{
    // 同步阶段发起首个 host.http.get，验证 __solen_io 同步绑定 currentReqId 使宿主联动取消生效
    await globalThis.host.http.get(BASE + "/slow");
    if (state.aborted) {{
      const err = new Error("request cancelled");
      err.kind = "cancelled";
      throw err;
    }}
    return {{
      download: [{{ title: "slow-done", url: BASE + "/post-json" }}],
    }};
  }}

  if (u.includes("/slow-cancel-after-await")) {{
    // 通过 __solen_io.hostForRequest(reqId) 绑定请求，验证跨多次 await 仍保持请求级取消联动
    const reqHost = io.hostForRequest(reqId);
    await reqHost.kv.set("sdk:before_slow", true);
    await reqHost.http.get(BASE + "/slow");
    if (state.aborted) {{
      const err = new Error("request cancelled");
      err.kind = "cancelled";
      throw err;
    }}
    return {{
      download: [{{ title: "slow-after-await-done", url: BASE + "/post-json" }}],
    }};
  }}

  const err = new Error("unknown url");
  err.kind = "unsupported";
  throw err;
}}

io.onLine((line) => {{
  if (line === null) {{
    io.close();
    return;
  }}
  const msg = JSON.parse(line);
  const reqId = msg.id;
  if (msg.op === "hello") {{
    writeFrame({{
      id: reqId,
      ok: {{
        id: "qjs-sdk-bridge-demo",
        version: "1.0.0",
        protocol: 3,
        session: "multiplex",
        ops: ["claims.resolve_url"],
        contracts: {{ claims: 1 }},
      }},
    }});
    return;
  }}
  if (msg.op === "cancel") {{
    const target = inflight.get(msg.target_id);
    if (target) {{
      target.aborted = true;
    }}
    writeFrame({{ id: reqId, ok: {{ cancelled: true }} }});
    return;
  }}
  if (msg.op === "control") {{
    writeFrame({{ id: reqId, ok: {{}} }});
    return;
  }}
  if (msg.op === "shutdown") {{
    writeFrame({{ id: reqId, ok: {{}} }});
    io.close();
    return;
  }}
  if (msg.op === "claims.resolve_url") {{
    const state = {{ aborted: false }};
    inflight.set(reqId, state);
    handleResolve(reqId, msg, state).then(
      (ok) => {{
        inflight.delete(reqId);
        if (state.aborted) {{
          writeFrame({{ id: reqId, error: {{ kind: "cancelled", message: "cancelled" }} }});
        }} else {{
          writeFrame({{ id: reqId, ok }});
        }}
      }},
      (err) => {{
        inflight.delete(reqId);
        const kind = state.aborted
          ? "cancelled"
          : err && typeof err.kind === "string"
            ? err.kind
            : "other";
        const message = err && err.message ? String(err.message) : String(err);
        writeFrame({{ id: reqId, error: {{ kind, message }} }});
      }}
    );
    return;
  }}
  writeFrame({{
    id: reqId,
    error: {{ kind: "unsupported", message: "unsupported op: " + String(msg.op) }},
  }});
}});
"#
    );
    std::fs::write(plugin_dir.join("main.mjs"), script).unwrap();

    let mut check_runtimes = BTreeMap::new();
    check_runtimes.insert(RuntimeKind::QuickJs, qjs);

    // 1. conformance::run_check 覆盖 hello 握手与 shutdown 优雅关闭
    let report = run_check(&CheckOptions {
        plugin_dir: plugin_dir.clone(),
        runtimes: check_runtimes.clone(),
        site_dir: None,
        claims_tests: None,
        max_ask: None,
        static_claims_only: false,
        timeout: Duration::from_secs(15),
    })
    .await
    .expect("经 __solen_io 驱动的插件 plugin-check 应通过");
    assert_eq!(report.plugin_id, "qjs-sdk-bridge-demo");
    assert_eq!(report.contracts.get("claims"), Some(&1));

    // 2. Runner 验证 host.http.post 全部签名、host.kv、cancel 联动与 shutdown
    let mut user_settings = BTreeMap::new();
    user_settings.insert("endpoint".to_owned(), serde_json::json!(base_url));
    let plugin = LoadedPlugin::load(&plugin_dir).unwrap();
    let runner = Runner::new(RunnerConfig {
        plugin,
        runtimes: check_runtimes,
        site_dir: None,
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        sdk_dir: root.join("sdk"),
        settings: user_settings,
        timeout: Duration::from_secs(15),
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    });
    let cancel = CancellationToken::new();

    for path in [
        "https://sdk-bridge.example.test/post-compat",
        "https://sdk-bridge.example.test/kv-roundtrip",
    ] {
        let url = Url::parse(path).unwrap();
        let res = runner
            .resolve_url(&url, None, None, &cancel)
            .await
            .unwrap_or_else(|err| panic!("{path} 失败：{err}"));
        match res {
            solen_plugin::ResolveUrlOutput::Download(items) => assert_eq!(items.len(), 1),
            other => panic!("预期 Download，实际 {other:?}"),
        }
    }

    // 验证同步阶段及跨 await（经 hostForRequest）的 cancel 联动中止在途 host.http
    for slow_path in [
        "https://sdk-bridge.example.test/slow-cancel-sync",
        "https://sdk-bridge.example.test/slow-cancel-after-await",
    ] {
        let req_cancel = CancellationToken::new();
        let req_cancel_bg = req_cancel.clone();
        let wait_entered = slow_entered.clone();
        tokio::spawn(async move {
            wait_entered.notified().await;
            req_cancel_bg.cancel();
        });
        let slow_url = Url::parse(slow_path).unwrap();
        let started = std::time::Instant::now();
        let err = runner
            .resolve_url(&slow_url, None, None, &req_cancel)
            .await
            .expect_err("取消挂起的 host.http 请求应返回 Cancelled");
        assert!(
            matches!(err, PluginError::Cancelled),
            "{slow_path} 预期 Cancelled，实际 {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{slow_path} 取消不应等待 30 秒慢请求"
        );
    }

    runner.stop_workers().await;
    server.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quickjs_hardened_sandbox_stateless_concurrency_large_payload_and_surrogate() {
    let qjs = bundled_qjs_path();
    let big_body = "A".repeat(1_536 * 1024) + "你好Solen";
    let big_body_srv = big_body.clone();

    let app = Router::new()
        .route(
            "/delayed-a",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                "resp-a"
            }),
        )
        .route(
            "/delayed-b",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(180)).await;
                "resp-b"
            }),
        )
        .route(
            "/big",
            get(move || {
                let payload = big_body_srv.clone();
                async move { payload }
            }),
        );

    let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let base_url = format!("http://{addr1}");
    let server1 = tokio::spawn(async move {
        let _ = axum::serve(listener1, app).await;
    });

    // 第二个同主机不同端口的监听器，验证精确 (scheme, host, port) 豁免边界
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let wrong_port_url = format!("http://{addr2}/delayed-a");
    let server2 = tokio::spawn(async move {
        let _ = axum::serve(
            listener2,
            Router::new().route("/delayed-a", get(|| async { "leak" })),
        )
        .await;
    });

    let root = temp_dir("中文沙盒-한글-qjs-hardened");
    std::fs::write(root.join("outside.mjs"), "export const secret = 42;\n").unwrap();
    let plugin_dir = root.join("plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("evil.so"), b"\x7fELFfake").unwrap();

    let manifest = serde_json::json!({
        "protocol": 3,
        "id": "qjs-hardened",
        "min_solen_version": "0.9.0",
        "name": "QuickJS Hardened Stateless",
        "version": "1.0.0",
        "entry": "main.mjs",
        "runtimes": ["quickjs"],
        "settings": [
            { "key": "endpoint", "title": "Endpoint", "type": "string", "default": "" }
        ],
        "ops": ["claims.resolve_url"],
        "session": { "mode": "stateless" },
        "provides": {
            "claims": {
                "version": 1,
                "hosts": ["hardened.example.test"],
                "patterns": ["^https://hardened\\.example\\.test/"]
            }
        }
    });
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let script = format!(
        r#"
const BASE = {base_url:?};
const WRONG_PORT = {wrong_port_url:?};

globalThis.solen.meta({{
  id: "qjs-hardened",
  version: "1.0.0",
  protocol: 3,
  session: "stateless",
  ops: ["claims.resolve_url"],
  contracts: {{ claims: 1 }}
}});

globalThis.solen.on("claims.resolve_url", async (ctx, req) => {{
  const u = String(req.url || "");

  if (u.includes("/redteam-escape")) {{
    const AsyncFn = (async () => {{}}).constructor;
    for (const spec of ["q" + "js:os", "q" + "js:std", "o" + "s", "../outside.mjs", "./evil.so"]) {{
      let blocked = false;
      try {{
        const fn = AsyncFn("s", "return await imp" + "ort(s)");
        await fn(spec);
      }} catch (_err) {{
        blocked = true;
      }}
      if (!blocked) {{
        globalThis.solen.fail("other", "sandbox escape succeeded for: " + spec);
      }}
    }}

    // 同主机不同端口不得继承私网豁免
    let wrongPortBlocked = false;
    try {{
      await ctx.host.http.get(WRONG_PORT);
    }} catch (e) {{
      wrongPortBlocked = e.kind === "forbidden";
    }}
    if (!wrongPortBlocked) {{
      globalThis.solen.fail("other", "cross-port localhost access was not blocked");
    }}

    // 禁止覆盖 Host 头
    let hostHeaderBlocked = false;
    try {{
      await ctx.host.http.get(BASE + "/delayed-a", {{ headers: {{ "Host": "evil.internal" }} }});
    }} catch (e) {{
      hostHeaderBlocked = e.kind === "invalid_input";
    }}
    if (!hostHeaderBlocked) {{
      globalThis.solen.fail("other", "Host header override was not blocked");
    }}

    return {{
      download: [{{
        title: "escape-blocked",
        url: BASE + "/delayed-a"
      }}]
    }};
  }}

  if (u.includes("/stateless-concurrent-progress")) {{
    const p1 = ctx.host.http.get(BASE + "/delayed-a");
    const p2 = ctx.host.http.get(BASE + "/delayed-b");
    ctx.stage("resolving");
    await new Promise((r) => setTimeout(r, 40));
    ctx.progress({{ downloaded: 1, total: 2 }});
    const [r1, r2] = await Promise.all([p1, p2]);
    if (r1.text !== "resp-a" || r2.text !== "resp-b") {{
      globalThis.solen.fail("other", "unexpected concurrent responses: " + r1.text + "," + r2.text);
    }}
    return {{
      download: [{{
        title: "surrogate-\ud83d-safe",
        url: BASE + "/delayed-a"
      }}]
    }};
  }}

  if (u.includes("/large-payload")) {{
    const r = await ctx.host.http.get(BASE + "/big");
    await ctx.host.kv.set("big", r.text.slice(0, 200000));
    const kvBack = await ctx.host.kv.get("big");
    if (typeof kvBack !== "string" || kvBack.length !== 200000) {{
      globalThis.solen.fail("other", "kv large roundtrip mismatch");
    }}
    return {{
      download: [{{
        title: "len-" + r.text.length,
        url: BASE + "/big"
      }}]
    }};
  }}

  globalThis.solen.fail("unsupported", "unknown url");
}});

globalThis.solen.run();
"#
    );
    std::fs::write(plugin_dir.join("main.mjs"), script).unwrap();

    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::QuickJs, qjs);
    let mut user_settings = BTreeMap::new();
    user_settings.insert("endpoint".to_owned(), serde_json::json!(base_url));
    let plugin = LoadedPlugin::load(&plugin_dir).unwrap();
    let runner = Runner::new(RunnerConfig {
        plugin,
        runtimes,
        site_dir: None,
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        sdk_dir: root.join("sdk"),
        settings: user_settings,
        timeout: Duration::from_secs(15),
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    });
    let cancel = CancellationToken::new();

    // 1. 红队逃逸拦截 + 同主机跨端口拦截 + Host 头伪造拦截
    let res1 = runner
        .resolve_url(
            &Url::parse("https://hardened.example.test/redteam-escape").unwrap(),
            None,
            None,
            &cancel,
        )
        .await
        .expect("沙盒加固自检应通过");
    match res1 {
        solen_plugin::ResolveUrlOutput::Download(items) => {
            assert_eq!(items[0].title.as_deref(), Some("escape-blocked"));
        }
        other => panic!("预期 Download，实际 {other:?}"),
    }

    // 2. stateless 模式并发 host.http 穿插 progress/stage 不腰斩 + 孤立 UTF-16 代理项安全替换
    let res2 = runner
        .resolve_url(
            &Url::parse("https://hardened.example.test/stateless-concurrent-progress").unwrap(),
            None,
            None,
            &cancel,
        )
        .await
        .expect("stateless 并发 host.http 穿插 progress 应成功");
    match res2 {
        solen_plugin::ResolveUrlOutput::Download(items) => {
            assert_eq!(items[0].title.as_deref(), Some("surrogate-\u{FFFD}-safe"));
        }
        other => panic!("预期 Download，实际 {other:?}"),
    }

    // 3. > 1.5 MiB 大响应与 KV 读写线性耗时无死锁
    let started = std::time::Instant::now();
    let res3 = runner
        .resolve_url(
            &Url::parse("https://hardened.example.test/large-payload").unwrap(),
            None,
            None,
            &cancel,
        )
        .await
        .expect("1.5 MiB 大响应不应超时或死锁");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "1.5 MiB 编解码应在 5s 内完成，实际 {:?}",
        started.elapsed()
    );
    match res3 {
        solen_plugin::ResolveUrlOutput::Download(items) => {
            let expected = format!("len-{}", big_body.encode_utf16().count());
            assert_eq!(items[0].title.as_deref(), Some(expected.as_str()));
        }
        other => panic!("预期 Download，实际 {other:?}"),
    }

    runner.stop_workers().await;
    server1.abort();
    server2.abort();
    let _ = std::fs::remove_dir_all(&root);
}
