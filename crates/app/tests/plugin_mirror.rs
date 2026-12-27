//! 默认官方插件仓库（`solen-app/plugins`）边缘缓存镜像自动回退与强校验隔离测试：
//! 1. 纯函数 `official_plugin_mirror_url` 白名单映射与非法/第三方/依赖库地址拒绝；
//! 2. 模拟主源超时/502 时自动切至官方镜像完成冷启动索引拉取、插件安装与 `hello` 自检；
//! 3. 镜像返回长度不符或 SHA-256 篡改包时严格拦截并拒绝落位；
//! 4. 第三方插件仓库（`alice/plugins`）主源故障时严禁向官方镜像发送任何请求。

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::{Proxy, Timeouts, Url};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, DEFAULT_REPOSITORY, Events, GitHub, InstallFrom, OFFICIAL_PLUGIN_MIRROR_BASE,
    PluginConfig, PluginState, Service, Store, TorrentNetwork, official_plugin_mirror_url,
};
use tokio::runtime::Runtime;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn runtime_bundle() -> Bundle {
    static BUNDLE: std::sync::OnceLock<Bundle> = std::sync::OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let dist = workspace_root().join("third_party/runtime/dist");
            let env = std::fs::read_to_string(dist.join("bundle.env"))
                .expect("缺少 third_party/runtime/dist/bundle.env，请先运行 make runtime");
            let get = |key: &str| {
                env.lines()
                    .find_map(|line| line.strip_prefix(&format!("{key}=")))
                    .unwrap_or_else(|| panic!("bundle.env 缺少 {key}"))
                    .to_owned()
            };
            let quickjs = get("QUICKJS_FILE");
            Bundle {
                python: Bundled {
                    id: get("PYTHON_ID"),
                    bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
                    executable: get("PYTHON_EXECUTABLE"),
                },
                quickjs: Bundled {
                    id: get("QUICKJS_ID"),
                    bytes: std::fs::read(dist.join(&quickjs)).unwrap().into(),
                    executable: quickjs,
                },
            }
        })
        .clone()
}

fn dev_python() -> PathBuf {
    let venv = workspace_root().join(".venv");
    let candidate = if cfg!(windows) {
        venv.join("Scripts/python.exe")
    } else {
        venv.join("bin/python")
    };
    if candidate.is_file() {
        candidate
    } else {
        PathBuf::from(if cfg!(windows) { "python" } else { "python3" })
    }
}

fn make_zip(out_zip: &Path, entries: &[(&str, &[u8])]) -> (Vec<u8>, String) {
    let src_dir = out_zip.parent().unwrap().join("zip-stage");
    let _ = std::fs::remove_dir_all(&src_dir);
    for (rel, content) in entries {
        let p = src_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let out = std::process::Command::new(dev_python())
        .arg("-I")
        .arg("-c")
        .arg(
            r#"
import hashlib, sys, zipfile
from pathlib import Path
src, dest = Path(sys.argv[1]), Path(sys.argv[2])
with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for p in sorted(src.rglob("*")):
        if p.is_file():
            zf.write(p, arcname=p.relative_to(src).as_posix())
sys.stdout.write(hashlib.sha256(dest.read_bytes()).hexdigest())
"#,
        )
        .arg(&src_dir)
        .arg(out_zip)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sha = String::from_utf8(out.stdout).unwrap();
    let bytes = std::fs::read(out_zip).unwrap();
    let _ = std::fs::remove_dir_all(&src_dir);
    (bytes, sha)
}

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "solen-app-plugin-mirror-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn wait_plugin_terminal(
    rt: &Runtime,
    service: &Service,
    events: &mut Events,
    id: &str,
) -> PluginState {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(info) = service.plugins().into_iter().find(|p| p.id == id) {
                    match info.state {
                        PluginState::Installing(_) | PluginState::Updating(_) => {}
                        other => return other,
                    }
                }
                if events.recv().await.is_none() {
                    panic!("事件通道已关闭");
                }
            }
        })
        .await
        .expect("等待插件安装终态超时")
    })
}

#[test]
fn official_plugin_mirror_url_enforces_whitelist_and_rejects_third_party() {
    let primary_index =
        Url::parse("https://github.com/solen-app/plugins/releases/download/index/index-v2.json")
            .unwrap();
    let mirror = Url::parse(OFFICIAL_PLUGIN_MIRROR_BASE).unwrap();

    // 1. 公开索引与签名精确映射
    for asset in [
        "index-v2.json",
        "index.json",
        "index-v2.json.minisig",
        "index.json.minisig",
    ] {
        let upstream = Url::parse(&format!(
            "https://github.com/solen-app/plugins/releases/download/index/{asset}"
        ))
        .unwrap();
        assert_eq!(
            official_plugin_mirror_url(&upstream, &primary_index, &mirror)
                .unwrap()
                .as_str(),
            format!("https://solenapp.org/mirror/plugins/index/{asset}")
        );
    }

    // 2. 官方插件包（含多连字符插件名与版本号）精确映射
    let pkg = Url::parse(
        "https://github.com/solen-app/plugins/releases/download/sample-tool-stable-2026.12.01-1/sample-tool-stable-2026.12.01-1.zip",
    )
    .unwrap();
    assert_eq!(
        official_plugin_mirror_url(&pkg, &primary_index, &mirror)
            .unwrap()
            .as_str(),
        "https://solenapp.org/mirror/plugins/sample-tool-stable-2026.12.01-1/sample-tool-stable-2026.12.01-1.zip"
    );

    // 3. 严格拒绝第三方仓库、PyPI wheel、查询串、路径穿越、错误文件名、以及镜像自身
    for rejected in [
        "https://github.com/alice/plugins/releases/download/index/index-v2.json",
        "https://github.com/alice/plugins/releases/download/demo-stable-1.0.0/demo-stable-1.0.0.zip",
        "https://files.pythonhosted.org/packages/demo-1.0.0-py3-none-any.whl",
        "https://codeload.github.com/solen-app/plugins/zip/abcdef",
        "https://github.com/solen-app/plugins/releases/download/demo-stable-1.0.0/demo-stable-1.0.0.zip?token=1",
        "https://github.com/solen-app/plugins/releases/download/demo-stable-1.0.0/other.zip",
        "https://github.com/solen-app/plugins/releases/download/demo-stable-1.0.0/..%2findex.json",
        "https://solenapp.org/mirror/plugins/index/index-v2.json",
    ] {
        let u = Url::parse(rejected).unwrap();
        assert_eq!(
            official_plugin_mirror_url(&u, &primary_index, &mirror),
            None,
            "不应映射到官方镜像：{rejected}"
        );
    }
}

#[test]
fn official_plugin_timeout_falls_back_to_mirror_and_enforces_hash_and_third_party_isolation() {
    let dir = test_dir("fallback-install");
    let rt = Runtime::new().unwrap();

    let manifest = serde_json::json!({
        "protocol": 1,
        "id": "mirror-demo",
        "name": "镜像演示插件",
        "version": "1.0.0",
        "min_solen_version": "0.7.0",
        "runtimes": ["python"],
        "entry": "main.py",
        "ops": ["resolve"],
        "claims": [{ "hosts": ["mirrordemo.test"] }]
    })
    .to_string();
    let main_py = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "hello":
        resp = {"id": req["id"], "ok": {"id": "mirror-demo", "version": "1.0.0", "protocol": 1, "ops": ["resolve"]}}
    else:
        resp = {"id": req["id"], "error": {"kind": "unavailable", "message": "demo"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    let (pkg_bytes, pkg_sha) = make_zip(
        &dir.join("mirror-demo-stable-1.0.0.zip"),
        &[
            ("plugin.json", manifest.as_bytes()),
            ("main.py", main_py.as_bytes()),
        ],
    );
    let mut tampered_bytes = pkg_bytes.clone();
    if let Some(last) = tampered_bytes.last_mut() {
        *last ^= 0xFF;
    }

    let tag = "mirror-demo-stable-1.0.0";
    let asset = format!("{tag}.zip");

    let primary_index_hits = Arc::new(AtomicUsize::new(0));
    let primary_pkg_hits = Arc::new(AtomicUsize::new(0));
    let mirror_index_hits = Arc::new(AtomicUsize::new(0));
    let mirror_pkg_hits = Arc::new(AtomicUsize::new(0));
    let mirror_any_hits = Arc::new(AtomicUsize::new(0));
    let serve_tampered = Arc::new(AtomicBool::new(false));

    // 主源（模拟 GitHub）：所有请求均超时（睡 800ms > 150ms 超时）
    let primary_base = rt.block_on(async {
        let idx_hits = primary_index_hits.clone();
        let pkg_hits = primary_pkg_hits.clone();
        let app = axum::Router::new()
            .route(
                "/solen-app/plugins/releases/download/index/index-v2.json",
                get(move || {
                    let hits = idx_hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        (StatusCode::GATEWAY_TIMEOUT, "upstream timeout")
                    }
                }),
            )
            .route(
                &format!("/solen-app/plugins/releases/download/{tag}/{asset}"),
                get(move || {
                    let hits = pkg_hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        (StatusCode::GATEWAY_TIMEOUT, "upstream timeout")
                    }
                }),
            )
            .route(
                "/third/alice/plugins/index-v2.json",
                get(|| async move {
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    (StatusCode::BAD_GATEWAY, "third party failed")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let index_doc = serde_json::json!({
        "version": 2,
        "repository": DEFAULT_REPOSITORY,
        "generated_at": 1_760_000_000_i64,
        "plugins": [{
            "id": "mirror-demo",
            "name": "镜像演示插件",
            "default_channel": "stable",
            "channels": {
                "stable": [{
                    "version": "1.0.0",
                    "commit": "1".repeat(40),
                    "url": format!("{primary_base}/solen-app/plugins/releases/download/{tag}/{asset}"),
                    "size": pkg_bytes.len(),
                    "sha256": pkg_sha,
                    "updated_at": 1_760_000_000_i64,
                    "protocol": 1,
                    "min_solen_version": "0.7.0",
                    "ops": ["resolve"],
                    "runtimes": ["python"],
                    "permissions": [],
                    "claims": [{ "hosts": ["mirrordemo.test"] }]
                }]
            }
        }]
    })
    .to_string();

    // 镜像源（模拟 solenapp.org/mirror/plugins/）
    let mirror_base = rt.block_on(async {
        let idx_doc = Arc::new(index_doc);
        let good_pkg = Arc::new(pkg_bytes);
        let bad_pkg = Arc::new(tampered_bytes);
        let idx_hits = mirror_index_hits.clone();
        let pkg_hits = mirror_pkg_hits.clone();
        let any_hits = mirror_any_hits.clone();
        let any_hits_pkg = mirror_any_hits.clone();
        let tampered_flag = serve_tampered.clone();
        let app = axum::Router::new()
            .route(
                "/mirror/plugins/index/index-v2.json",
                get(move || {
                    let doc = idx_doc.clone();
                    let hits = idx_hits.clone();
                    let all = any_hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        all.fetch_add(1, Ordering::Relaxed);
                        (StatusCode::OK, doc.as_ref().clone())
                    }
                }),
            )
            .route(
                &format!("/mirror/plugins/{tag}/{asset}"),
                get(move || {
                    let good = good_pkg.clone();
                    let bad = bad_pkg.clone();
                    let hits = pkg_hits.clone();
                    let all = any_hits_pkg.clone();
                    let tampered = tampered_flag.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        all.fetch_add(1, Ordering::Relaxed);
                        let body = if tampered.load(Ordering::Relaxed) {
                            bad.as_ref().clone()
                        } else {
                            good.as_ref().clone()
                        };
                        (StatusCode::OK, body).into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/mirror/plugins/")
    });

    let short_timeout = Timeouts {
        connect: Duration::from_millis(150),
        read_idle: Duration::from_millis(150),
        request: Duration::from_millis(180),
    };

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: DEFAULT_REPOSITORY.to_owned(),
            index: Url::parse(&format!(
                "{primary_base}/solen-app/plugins/releases/download/index/index-v2.json"
            ))
            .unwrap(),
            repo_index_base: Some(Url::parse(&format!("{primary_base}/third/")).unwrap()),
            official_mirror: Some(Url::parse(&mirror_base).unwrap()),
            index_timeouts: short_timeout,
            package_timeouts: Some(short_timeout),
            github: GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: None,
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. 镜像篡改包校验：主源超时切镜像后，若镜像返回篡改字节，必须以 SHA-256 Mismatch 拒绝且不落位
    serve_tampered.store(true, Ordering::Relaxed);
    let idx = rt
        .block_on(service.plugin_index(true))
        .unwrap()
        .expect("主源超时后应自动切镜像拉取官方 index-v2.json");
    assert_eq!(idx.plugins.len(), 1);
    assert!(primary_index_hits.load(Ordering::Relaxed) >= 1);
    assert_eq!(mirror_index_hits.load(Ordering::Relaxed), 1);

    service
        .install_plugin(
            "mirror-demo",
            InstallFrom::Repo {
                repository: None,
                id: "mirror-demo".to_owned(),
                channel: None,
            },
            Accept::default(),
        )
        .unwrap();
    let tampered_state = wait_plugin_terminal(&rt, &service, &mut events, "mirror-demo");
    match tampered_state {
        PluginState::Failed(msg) => {
            assert!(
                msg.contains("SHA-256") || msg.contains("不符"),
                "篡改镜像包应报 SHA-256 不符，实得：{msg}"
            );
        }
        other => panic!("篡改镜像包绝不应安装成功，实得：{other:?}"),
    }
    assert!(primary_pkg_hits.load(Ordering::Relaxed) >= 1);
    assert_eq!(mirror_pkg_hits.load(Ordering::Relaxed), 1);

    // 2. 恢复正常镜像包：冷启动重装自动切镜像通过精确字节长度 + SHA-256 校验并完成 hello 自检
    serve_tampered.store(false, Ordering::Relaxed);
    service
        .install_plugin(
            "mirror-demo",
            InstallFrom::Repo {
                repository: None,
                id: "mirror-demo".to_owned(),
                channel: None,
            },
            Accept::default(),
        )
        .unwrap();
    assert_eq!(
        wait_plugin_terminal(&rt, &service, &mut events, "mirror-demo"),
        PluginState::Ready
    );
    assert_eq!(mirror_pkg_hits.load(Ordering::Relaxed), 2);

    // 3. 第三方仓库严禁回退到官方镜像（add_plugin_repo 联网拉取第三方索引超时直接失败，镜像计数必为 0）
    let hits_before_third = mirror_any_hits.load(Ordering::Relaxed);
    let third_res = rt
        .block_on(service.add_plugin_repo("alice/plugins"))
        .unwrap();
    assert!(
        third_res.is_err(),
        "第三方仓库主源超时应直接失败，绝不回退官方镜像"
    );
    assert_eq!(
        mirror_any_hits.load(Ordering::Relaxed),
        hits_before_third,
        "第三方仓库故障期间官方镜像源收到请求次数必须为 0"
    );

    service.close().unwrap();
}

#[test]
fn stale_cached_index_package_mismatch_auto_refreshes_and_installs_without_redownload() {
    let dir = test_dir("stale-cache-retry");
    let rt = Runtime::new().unwrap();

    let manifest = serde_json::json!({
        "protocol": 3,
        "id": "stale-demo",
        "name": "缓存自动刷新演示",
        "version": "0.2.0",
        "min_solen_version": "0.7.12",
        "runtimes": ["python"],
        "entry": "main.py",
        "ops": ["resolve", "claims.resolve_url"],
        "provides": {
            "claims": {
                "version": 1,
                "hosts": ["staledemo.test"],
                "patterns": ["^https://staledemo\\.test/"]
            }
        }
    })
    .to_string();
    let main_py = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "hello":
        resp = {"id": req["id"], "ok": {"id": "stale-demo", "version": "0.2.0", "protocol": 3, "ops": ["resolve", "claims.resolve_url"], "contracts": {"claims": 1}}}
    elif op == "shutdown":
        resp = {"id": req["id"], "ok": {}}
    else:
        resp = {"id": req["id"], "error": {"kind": "unavailable", "message": "demo"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    let (pkg_bytes, pkg_sha) = make_zip(
        &dir.join("stale-demo-stable-0.2.0.zip"),
        &[
            ("plugin.json", manifest.as_bytes()),
            ("main.py", main_py.as_bytes()),
        ],
    );
    let pkg_size = pkg_bytes.len() as u64;

    let serve_stale_index = Arc::new(AtomicBool::new(true));
    let index_hits = Arc::new(AtomicUsize::new(0));
    let pkg_hits = Arc::new(AtomicUsize::new(0));

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pkg_url = format!(
            "http://{addr}/solen-app/plugins/releases/download/stale-demo-stable-0.2.0/stale-demo-stable-0.2.0.zip"
        );
        let stale_index_body = serde_json::json!({
            "version": 2,
            "repository": DEFAULT_REPOSITORY,
            "generated_at": 1798270632u64,
            "plugins": [{
                "id": "stale-demo",
                "name": "缓存自动刷新演示",
                "default_channel": "stable",
                "channels": {
                    "stable": [{
                        "version": "0.2.0",
                        "commit": "1111111111111111111111111111111111111111",
                        "url": pkg_url,
                        "size": pkg_size,
                        "sha256": pkg_sha,
                        "wheels": {},
                        "updated_at": 1798270632u64,
                        "protocol": 3,
                        "min_solen_version": "0.7.12",
                        "ops": ["resolve", "claims.resolve_url"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "claims": [{"hosts": ["staledemo.test"], "pattern": "^https://staledemo\\.test/"}],
                        "provides": {
                            "claims": {
                                "version": 1,
                                "hosts": ["staledemo.test"],
                                "patterns": ["^https://staledemo\\.test/"]
                            }
                        }
                    }]
                }
            }]
        })
        .to_string();
        let fixed_index_body = serde_json::json!({
            "version": 2,
            "repository": DEFAULT_REPOSITORY,
            "generated_at": 1798379578u64,
            "plugins": [{
                "id": "stale-demo",
                "name": "缓存自动刷新演示",
                "default_channel": "stable",
                "channels": {
                    "stable": [{
                        "version": "0.2.0",
                        "commit": "1111111111111111111111111111111111111111",
                        "url": pkg_url,
                        "size": pkg_size,
                        "sha256": pkg_sha,
                        "wheels": {},
                        "updated_at": 1798270632u64,
                        "protocol": 3,
                        "min_solen_version": "0.7.12",
                        "ops": ["resolve", "claims.resolve_url"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "claims": [],
                        "provides": {
                            "claims": {
                                "version": 1,
                                "hosts": ["staledemo.test"],
                                "patterns": ["^https://staledemo\\.test/"]
                            }
                        }
                    }]
                }
            }]
        })
        .to_string();

        let app = axum::Router::new()
            .route(
                "/solen-app/plugins/releases/download/index/index-v2.json",
                get({
                    let serve_stale_index = serve_stale_index.clone();
                    let index_hits = index_hits.clone();
                    move || {
                        let serve_stale_index = serve_stale_index.clone();
                        let index_hits = index_hits.clone();
                        let stale_index_body = stale_index_body.clone();
                        let fixed_index_body = fixed_index_body.clone();
                        async move {
                            index_hits.fetch_add(1, Ordering::Relaxed);
                            let body = if serve_stale_index.load(Ordering::Relaxed) {
                                stale_index_body
                            } else {
                                fixed_index_body
                            };
                            (StatusCode::OK, body).into_response()
                        }
                    }
                }),
            )
            .route(
                "/solen-app/plugins/releases/download/stale-demo-stable-0.2.0/stale-demo-stable-0.2.0.zip",
                get({
                    let pkg_bytes = pkg_bytes.clone();
                    let pkg_hits = pkg_hits.clone();
                    move || {
                        let pkg_bytes = pkg_bytes.clone();
                        let pkg_hits = pkg_hits.clone();
                        async move {
                            pkg_hits.fetch_add(1, Ordering::Relaxed);
                            (StatusCode::OK, pkg_bytes).into_response()
                        }
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    });

    let store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    let mut plugins_cfg = PluginConfig::official(dir.join("plugins"), Some(runtime_bundle()));
    plugins_cfg.index = Url::parse(&format!(
        "http://{addr}/solen-app/plugins/releases/download/index/index-v2.json"
    ))
    .unwrap();
    plugins_cfg.official_mirror = None;
    plugins_cfg.update_every = None;
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(1).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        plugins_cfg,
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. 首次拉取将旧脏索引写入内存缓存，并确认 cached_plugin_indexes 同步可读
    assert!(service.cached_plugin_indexes().is_empty());
    rt.block_on(service.plugin_index(false))
        .unwrap()
        .expect("首次拉取旧索引应解析通过");
    assert_eq!(index_hits.load(Ordering::Relaxed), 1);
    assert_eq!(service.cached_plugin_indexes().len(), 1);

    // 2. 远端索引原地修复后，不手动刷新直接安装：命中旧缓存校验不符时自动重拉索引并零重复下载安装成功
    serve_stale_index.store(false, Ordering::Relaxed);
    service
        .install_plugin(
            "stale-demo",
            InstallFrom::Repo {
                repository: None,
                id: "stale-demo".to_owned(),
                channel: None,
            },
            Accept::default(),
        )
        .unwrap();
    assert_eq!(
        wait_plugin_terminal(&rt, &service, &mut events, "stale-demo"),
        PluginState::Ready
    );
    assert_eq!(
        index_hits.load(Ordering::Relaxed),
        2,
        "应在旧缓存校验失败后自动强制刷新一次索引"
    );
    assert_eq!(
        pkg_hits.load(Ordering::Relaxed),
        1,
        "包地址与 SHA-256 未变时应直接复用已解包暂存包，零重复下载"
    );

    service.close().unwrap();
}
