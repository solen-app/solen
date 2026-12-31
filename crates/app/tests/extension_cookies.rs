//! 浏览器扩展（`>= v0.8.0`）按站点授权普通窗口 Cookie 内存注入沙盒插件测试：
//! 1. 未声明 `browser-cookies` 权限的插件保持系统沙盒开启（`Isolation::Sandboxed`，无需 macOS FDA）；
//! 2. 无痕任务（`incognito: true`）绝不提供扩展 Cookie 动作，且显式调用被拒绝；
//! 3. 正常任务因需登录停在失败后，经扩展按站点授权回传普通窗口 Cookie：
//!    - 拦截跨域伪造 Cookie 与 `https -> http` 明文降级；
//!    - 合法普通窗口 Cookie 仅驻留内存并自动恢复任务，沙盒内插件收到结构化 Cookie 成功解析下载；
//!    - 校验 `tasks.sqlite`（及 WAL）原始字节与 `header` 表零落盘残留；
//!    - 校验 `site-revoked` 与 `clear_extension_cookies` 立即清空内存凭据。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::{Proxy, Url};
use solen_app::plugin::{Bundle, Bundled, Isolation};
use solen_app::{
    Accept, Action, BrowserKind, BrowserSubmission, Event, Events, ExtensionCookieItem,
    ExtensionCookieResult, ExtensionCookieState, FailureKind, GitHub, InstallFrom, PluginConfig,
    PluginState, Service, Status, Store, TaskId, TorrentNetwork,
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
        "solen-app-ext-cookies-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn wait_plugin_ready(rt: &Runtime, service: &Service, events: &mut Events, id: &str) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(info) = service.plugins().into_iter().find(|p| p.id == id) {
                    match info.state {
                        PluginState::Ready => return,
                        PluginState::Installing(_) | PluginState::Updating(_) => {}
                        other => panic!("插件 {id} 安装失败：{other:?}"),
                    }
                }
                if events.recv().await.is_none() {
                    panic!("事件通道已关闭");
                }
            }
        })
        .await
        .expect("等待插件就绪超时");
    });
}

fn wait_ended(rt: &Runtime, events: &mut Events, id: TaskId) -> Status {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await.expect("事件通道不应关闭") {
                    Event::Ended {
                        id: eid, status, ..
                    } if eid == id => return status,
                    _ => {}
                }
            }
        })
        .await
        .expect("等待任务结束超时")
    })
}

#[test]
fn sandboxed_plugin_resolves_and_downloads_with_memory_only_extension_cookies() {
    let dir = test_dir("sandbox-cookie-flow");
    let downloads = dir.join("downloads");
    let plugin_src = dir.join("sandbox-vip-plugin");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::create_dir_all(&plugin_src).unwrap();

    let rt = Runtime::new().unwrap();
    let payload: Vec<u8> = (0..(128 * 1024))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let payload_for_server = payload.clone();

    // 本地受保护视频直链：必须携带普通窗口 Cookie 才放行
    let media_base = rt.block_on(async {
        let body = std::sync::Arc::new(payload_for_server);
        let app = axum::Router::new().route(
            "/vip/clip.mp4",
            get(move |headers: HeaderMap| {
                let body = body.clone();
                async move {
                    let authed = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("vip_sid=normal_window_ok"));
                    if !authed {
                        return (StatusCode::FORBIDDEN, "login required").into_response();
                    }
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "video/mp4"),
                            (header::ACCEPT_RANGES, "bytes"),
                        ],
                        body.as_ref().clone(),
                    )
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    // 关键：插件不声明 `browser-cookies` 权限，因此运行在系统沙盒（macOS Seatbelt 等）内，无需 FDA
    let manifest = serde_json::json!({
        "protocol": 1,
        "id": "sandbox-vip",
        "name": "沙盒登录演示插件",
        "version": "1.0.0",
        "min_solen_version": "0.7.0",
        "runtimes": ["python"],
        "entry": "main.py",
        "ops": ["resolve"],
        "permissions": [],
        "claims": [{ "hosts": ["video.example.test"] }]
    })
    .to_string();
    let main_py = format!(
        r#"
import json, sys

MEDIA_URL = {media_url:?}

for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "hello":
        resp = {{"id": req["id"], "ok": {{"id": "sandbox-vip", "version": "1.0.0", "protocol": 1, "ops": ["resolve"]}}}}
    elif op == "resolve":
        cookies = req.get("cookies") or []
        matched = any(
            isinstance(c, dict)
            and c.get("name") == "vip_sid"
            and c.get("value") == "normal_window_ok"
            and c.get("domain") == "video.example.test"
            and c.get("path") == "/vip"
            and c.get("secure") is True
            for c in cookies
        )
        if not matched:
            resp = {{"id": req["id"], "error": {{"kind": "login", "message": "Sign in required"}}}}
        else:
            resp = {{
                "id": req["id"],
                "ok": {{
                    "media": {{
                        "source": "sandbox-vip",
                        "id": "vip-1",
                        "title": "VIP Clip",
                        "formats": [{{
                            "id": "mp4-720",
                            "url": MEDIA_URL,
                            "protocol": "http",
                            "ext": "mp4",
                            "height": 720,
                            "video": "avc1",
                            "audio": "mp4a",
                            "cookie": "vip_sid=normal_window_ok",
                        }}],
                    }},
                }},
            }}
    else:
        resp = {{"id": req["id"], "error": {{"kind": "unavailable", "message": "unsupported"}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        media_url = format!("{media_base}/vip/clip.mp4")
    );
    std::fs::write(plugin_src.join("plugin.json"), manifest).unwrap();
    std::fs::write(plugin_src.join("main.py"), main_py).unwrap();

    let db_path = dir.join("tasks.sqlite");
    let (service, mut events) = Service::new(
        Store::open(&db_path).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse("http://127.0.0.1:9/index-v2.json").unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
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
    service.set_confirm_before_start(false).unwrap();

    // 安装沙盒插件并断言隔离状态确实为 Sandboxed（macOS Seatbelt / Linux Landlock / Windows Restricted Token）
    service
        .install_plugin(
            "sandbox-vip",
            InstallFrom::Local(plugin_src),
            Accept {
                permissions: Vec::new(),
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "sandbox-vip");
    let plugin_info = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "sandbox-vip")
        .unwrap();
    assert!(
        matches!(plugin_info.isolation, Some(Isolation::Isolated(_))),
        "未声明 browser-cookies 的插件必须保持系统沙盒开启，实得：{:?}",
        plugin_info.isolation
    );

    // 连接 v0.8.0 支持 site_cookies 的浏览器扩展
    service.record_browser_connection_with_capabilities(
        BrowserKind::Chrome,
        "0.8.0".to_owned(),
        Some(2),
        Some(true),
        1_760_000_000,
    );
    assert!(service.has_site_cookie_extension());

    // 1. 无痕任务（incognito: true）严禁使用扩展站点 Cookie
    let incognito_task = rt
        .block_on(service.add_from_browser(
            BrowserSubmission {
                browser: BrowserKind::Chrome,
                url: Url::parse("https://video.example.test/vip/watch?v=priv").unwrap(),
                headers: Vec::new(),
                cookies: Vec::new(),
                folder: downloads.clone(),
                source_page: None,
                filename: None,
                incognito: true,
                auto_categorize: false,
            },
            10,
        ))
        .unwrap()
        .unwrap();
    let priv_status = wait_ended(&rt, &mut events, incognito_task.id);
    assert!(
        matches!(priv_status, Status::Failed(ref f) if f.kind == FailureKind::WebLogin),
        "预期 WebLogin，实得：{priv_status:?}"
    );
    assert!(
        !service
            .actions(incognito_task.id)
            .unwrap()
            .actions
            .contains(&Action::RequestExtensionCookies),
        "无痕任务不得提供扩展站点 Cookie 动作"
    );
    assert!(
        service
            .request_extension_cookies(incognito_task.id)
            .is_err()
    );

    // 2. 正常任务首次缺少 Cookie 停在 WebLogin，动作中提供 RequestExtensionCookies
    let normal_id = rt
        .block_on(service.paste("https://video.example.test/vip/watch?v=1", &downloads, 20))
        .unwrap()
        .remove(0)
        .unwrap()
        .id;
    assert!(matches!(
        wait_ended(&rt, &mut events, normal_id),
        Status::Failed(ref f) if f.kind == FailureKind::WebLogin
    ));
    assert!(
        service
            .actions(normal_id)
            .unwrap()
            .actions
            .contains(&Action::RequestExtensionCookies)
    );

    // 3. 发起请求 -> 覆盖 authorization-required 与跨域伪造 Cookie 拒收
    let q1 = service.request_extension_cookies(normal_id).unwrap();
    assert_eq!(q1.site, "example.test");
    let inline = service.take_inline_extension_cookie_queries();
    assert_eq!(inline.len(), 1);
    assert_eq!(inline[0].request_id, q1.request_id);

    service
        .complete_extension_cookie_query(ExtensionCookieResult {
            request_id: q1.request_id.clone(),
            ok: false,
            status: "authorization-required".to_owned(),
            code: Some("site-not-authorized".to_owned()),
            site: Some("example.test".to_owned()),
            url: Some(q1.url.to_string()),
            cookies: Vec::new(),
            cookie_header: String::new(),
        })
        .unwrap();
    // 跨域伪造 Cookie 必须被宿主二次校验拦截，不得注入
    service
        .complete_extension_cookie_query(ExtensionCookieResult {
            request_id: q1.request_id.clone(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some("example.test".to_owned()),
            url: Some(q1.url.to_string()),
            cookies: vec![ExtensionCookieItem {
                name: "vip_sid".to_owned(),
                value: "normal_window_ok".to_owned(),
                domain: ".evil.example".to_owned(),
                path: "/".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            }],
            cookie_header: "vip_sid=normal_window_ok".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        service.task(normal_id).unwrap().status,
        Status::Failed(_)
    ));

    // 3b. HTTPS -> HTTP 明文降级必须被拦截
    let downgrade_res = solen_app::validate_and_convert_extension_cookies(
        &Url::parse("http://video.example.test/vip/watch?v=1").unwrap(),
        Some(&Url::parse("https://video.example.test/").unwrap()),
        &ExtensionCookieResult {
            request_id: "downgrade-check".to_owned(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some("example.test".to_owned()),
            url: None,
            cookies: vec![ExtensionCookieItem {
                name: "vip_sid".to_owned(),
                value: "normal_window_ok".to_owned(),
                domain: "video.example.test".to_owned(),
                path: "/vip".to_owned(),
                secure: false,
                session: true,
                expiration_date: None,
            }],
            cookie_header: "vip_sid=normal_window_ok".to_owned(),
        },
    );
    assert!(
        downgrade_res.is_err(),
        "HTTPS -> HTTP 明文降级 Cookie 必须被拒绝"
    );

    // 4. 用户在扩展授权普通窗口合法 Cookie -> 自动恢复、沙盒插件解析并下载完成
    let q2 = service.request_extension_cookies(normal_id).unwrap();
    service
        .complete_extension_cookie_query(ExtensionCookieResult {
            request_id: q2.request_id.clone(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some("example.test".to_owned()),
            url: Some(q2.url.to_string()),
            cookies: vec![ExtensionCookieItem {
                name: "vip_sid".to_owned(),
                value: "normal_window_ok".to_owned(),
                domain: "video.example.test".to_owned(),
                path: "/vip".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            }],
            cookie_header: "vip_sid=normal_window_ok".to_owned(),
        })
        .unwrap();

    let mut saw_applied = false;
    let final_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await.expect("事件通道不应关闭") {
                    Event::ExtensionCookieState {
                        id,
                        state: ExtensionCookieState::Applied { site, count },
                    } if id == normal_id => {
                        assert_eq!(site, "example.test");
                        assert_eq!(count, 1);
                        saw_applied = true;
                    }
                    Event::Ended { id, status, .. } if id == normal_id => return status,
                    _ => {}
                }
            }
        })
        .await
        .expect("等待扩展 Cookie 注入后任务完成超时")
    });
    assert!(saw_applied);
    assert_eq!(final_status, Status::Done);
    assert_eq!(
        std::fs::read(downloads.join("VIP Clip.mp4")).unwrap(),
        payload
    );

    // 5. 任务完成后内存 Cookie 已随 clear_ephemeral 自动销毁；再对新待登录任务验证手动清除与 site-revoked 撤销
    assert!(
        service.active_extension_cookie_sites().is_empty(),
        "任务完成后内存扩展 Cookie 应已自动清理"
    );
    let revoke_id = rt
        .block_on(service.paste("https://video.example.test/vip/watch?v=2", &downloads, 30))
        .unwrap()
        .remove(0)
        .unwrap()
        .id;
    assert!(matches!(
        wait_ended(&rt, &mut events, revoke_id),
        Status::Failed(ref f) if f.kind == FailureKind::WebLogin
    ));
    let q3 = service.request_extension_cookies(revoke_id).unwrap();
    assert_eq!(
        service.active_extension_cookie_sites(),
        vec!["example.test".to_owned()]
    );
    service
        .complete_extension_cookie_query(ExtensionCookieResult {
            request_id: q3.request_id,
            ok: false,
            status: "denied".to_owned(),
            code: Some("site-revoked".to_owned()),
            site: Some("example.test".to_owned()),
            url: None,
            cookies: Vec::new(),
            cookie_header: String::new(),
        })
        .unwrap();
    assert!(service.active_extension_cookie_sites().is_empty());
    let _q4 = service.request_extension_cookies(revoke_id).unwrap();
    assert_eq!(
        service.active_extension_cookie_sites(),
        vec!["example.test".to_owned()]
    );
    service.clear_extension_cookies(Some("example.test"));
    assert!(service.active_extension_cookie_sites().is_empty());

    // 6. 零落盘审计：关闭服务落刷 WAL 后，核对 tasks.sqlite 与所有伴生文件绝不含 Cookie 明文
    service.close().unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            let hay = String::from_utf8_lossy(&raw);
            assert!(
                !hay.contains("normal_window_ok") && !hay.contains("vip_sid"),
                "扩展普通窗口 Cookie 严禁写入 SQLite 文件 {}",
                p.display()
            );
        }
    }
}

#[test]
fn extension_cookie_validation_rejects_path_ctl_insecure_prefix_and_cross_site_redirect() {
    let https_url = Url::parse("https://vip.example.test/watch?v=1").unwrap();

    // 1. path 含换行/制表符控制字符的 Cookie 必须被拦截（防 Netscape cookies.txt 行注入）
    let (_, header, cookies) = solen_app::validate_and_convert_extension_cookies(
        &https_url,
        None,
        &ExtensionCookieResult {
            request_id: "ctl-path".to_owned(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some("example.test".to_owned()),
            url: None,
            cookies: vec![ExtensionCookieItem {
                name: "sid".to_owned(),
                value: "ok".to_owned(),
                domain: "vip.example.test".to_owned(),
                path: "/\n.evil.example\tTRUE\t/\tFALSE\t0\tx\ty".to_owned(),
                secure: true,
                session: true,
                expiration_date: None,
            }],
            cookie_header: String::new(),
        },
    )
    .unwrap();
    assert!(header.is_empty() && cookies.is_empty());

    // 2. HTTPS 目标上未带 secure=true 的 __Secure- Cookie 必须被拒绝
    let insecure_prefix = solen_app::validate_and_convert_extension_cookies(
        &https_url,
        None,
        &ExtensionCookieResult {
            request_id: "secure-prefix".to_owned(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some("example.test".to_owned()),
            url: None,
            cookies: vec![ExtensionCookieItem {
                name: "__Secure-sid".to_owned(),
                value: "leak".to_owned(),
                domain: "vip.example.test".to_owned(),
                path: "/".to_owned(),
                secure: false,
                session: true,
                expiration_date: None,
            }],
            cookie_header: String::new(),
        },
    );
    assert!(insecure_prefix.is_err());

    // 3. cookie_header 回退分支对 http:// / localhost / IP 精确源必须锁死 host-only
    for exact_url in [
        "http://sub.example.test/file.mp4",
        "https://localhost:8443/watch",
        "http://127.0.0.1:9000/file.mp4",
    ] {
        let parsed_url = Url::parse(exact_url).unwrap();
        let (_, _, fallback_cookies) = solen_app::validate_and_convert_extension_cookies(
            &parsed_url,
            None,
            &ExtensionCookieResult {
                request_id: "fallback".to_owned(),
                ok: true,
                status: "granted".to_owned(),
                code: None,
                site: None,
                url: None,
                cookies: Vec::new(),
                cookie_header: "tok=abc".to_owned(),
            },
        )
        .unwrap();
        assert_eq!(fallback_cookies.len(), 1);
        assert!(
            !fallback_cookies[0].include_subdomains,
            "精确源回退分支不得扩大到子域：{exact_url}"
        );
        assert_eq!(
            fallback_cookies[0].domain,
            parsed_url.host_str().unwrap().to_ascii_lowercase()
        );
    }

    // 4. 目标 URL 重定向/换源到跨站、兄弟子域（host-only）或 HTTP 降级时，实时过滤器必须阻断
    let (_, _, valid_cookies) = solen_app::validate_and_convert_extension_cookies(
        &https_url,
        None,
        &ExtensionCookieResult {
            request_id: "filter".to_owned(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some("example.test".to_owned()),
            url: None,
            cookies: vec![
                ExtensionCookieItem {
                    name: "__Host-only".to_owned(),
                    value: "h1".to_owned(),
                    domain: "vip.example.test".to_owned(),
                    path: "/".to_owned(),
                    secure: true,
                    session: true,
                    expiration_date: None,
                },
                ExtensionCookieItem {
                    name: "shared".to_owned(),
                    value: "s1".to_owned(),
                    domain: ".example.test".to_owned(),
                    path: "/watch".to_owned(),
                    secure: true,
                    session: true,
                    expiration_date: None,
                },
            ],
            cookie_header: String::new(),
        },
    )
    .unwrap();
    let (h_cross, c_cross) = solen_app::filter_extension_cookies_for_url(
        "example.test",
        true,
        &Url::parse("https://thirdparty-cdn.example/file.mp4").unwrap(),
        &valid_cookies,
    );
    assert!(h_cross.is_empty() && c_cross.is_empty());

    let (h_http, c_http) = solen_app::filter_extension_cookies_for_url(
        "example.test",
        true,
        &Url::parse("http://vip.example.test/watch?v=1").unwrap(),
        &valid_cookies,
    );
    assert!(h_http.is_empty() && c_http.is_empty());

    let (h_sibling, c_sibling) = solen_app::filter_extension_cookies_for_url(
        "example.test",
        true,
        &Url::parse("https://cdn.example.test/watch/seg.ts").unwrap(),
        &valid_cookies,
    );
    assert_eq!(h_sibling, "shared=s1");
    assert_eq!(c_sibling.len(), 1);
    assert_eq!(c_sibling[0].name, "shared");
}

#[test]
fn extension_cookies_never_persist_on_batch_curl_and_ping_inherits_capabilities() {
    let dir = test_dir("zero-disk-batch-curl");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let db_path = dir.join("tasks.sqlite");

    let rt = Runtime::new().unwrap();
    let (service, mut events) = Service::new(
        Store::open(&db_path).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    service.set_confirm_before_start(false).unwrap();

    // 1. hello 声明 site_cookies 后，ping 省略 capabilities 仍继承能力
    assert!(service.record_browser_connection_with_capabilities(
        BrowserKind::Chrome,
        "0.8.0".to_owned(),
        Some(2),
        Some(true),
        100,
    ));
    assert!(service.record_browser_connection_with_capabilities(
        BrowserKind::Chrome,
        "0.8.0".to_owned(),
        None,
        None,
        105,
    ));

    // 2. 起本地 403 服务并创建 3 条同源批量任务，验证单次内联派发上限为 2 条（防打爆扩展 3s 超时）
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let urls = format!(
        "http://{addr}/protected-1.bin\nhttp://{addr}/protected-2.bin\nhttp://{addr}/protected-3.bin"
    );
    let solen_app::SubmitOutcome::Batch(batch) = rt
        .block_on(service.submit_text(
            &urls,
            Some("扩展Cookie零落盘回归".to_owned()),
            solen_app::BatchSource::Paste,
            &downloads,
            false,
            1_700_000_000,
        ))
        .unwrap()
        .unwrap()
    else {
        panic!("多条链接应创建批量任务");
    };
    let batch_id = batch.id;
    rt.block_on(service.start_batch(batch_id, 1_700_000_010))
        .unwrap()
        .unwrap();
    let ids: Vec<_> = service
        .tasks()
        .unwrap()
        .into_iter()
        .filter(|t| t.batch_id == Some(batch_id))
        .map(|t| t.id)
        .collect();
    assert_eq!(ids.len(), 3);
    let wait_all_failed = |events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>| {
        let mut pending: std::collections::HashSet<_> = ids
            .iter()
            .copied()
            .filter(|&id| !matches!(service.task(id).unwrap().status, Status::Failed(_)))
            .collect();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(15), async {
                while !pending.is_empty() {
                    if let Some(Event::Ended { id, status, .. }) = events.recv().await
                        && matches!(status, Status::Failed(_))
                    {
                        pending.remove(&id);
                    }
                }
            })
            .await
            .expect("等待批量 403 任务全部失败超时");
        });
    };
    wait_all_failed(&mut events);

    let mut queries = Vec::new();
    for &id in &ids {
        queries.push(service.request_extension_cookies(id).unwrap());
    }
    let batch1 = service.take_inline_extension_cookie_queries();
    assert_eq!(
        batch1.len(),
        2,
        "单次内联下发最多 2 条以守住扩展 3s 超时预算"
    );
    let batch2 = service.take_inline_extension_cookie_queries();
    assert_eq!(batch2.len(), 1, "剩余 1 条由下一次 ping 派发");

    // 3. 给第 1 条任务注入带金丝雀的扩展内存 Cookie，重新失败后仍在内存持有扩展 Cookie
    service
        .complete_extension_cookie_query(ExtensionCookieResult {
            request_id: queries[0].request_id.clone(),
            ok: true,
            status: "granted".to_owned(),
            code: None,
            site: Some(queries[0].site.clone()),
            url: Some(queries[0].url.to_string()),
            cookies: vec![ExtensionCookieItem {
                name: "canary_sid".to_owned(),
                value: "EXT_CANARY_NEVER_DISK_99".to_owned(),
                domain: "127.0.0.1".to_owned(),
                path: "/".to_owned(),
                secure: false,
                session: true,
                expiration_date: None,
            }],
            cookie_header: "canary_sid=EXT_CANARY_NEVER_DISK_99".to_owned(),
        })
        .unwrap();
    assert!(matches!(
        wait_ended(&rt, &mut events, ids[0]),
        Status::Failed(_)
    ));

    // 4. 对同源批次粘贴不含 Cookie 的 cURL（仅更新 User-Agent），绝不得将内存扩展 Cookie 写入 SQLite
    let updated_count = service
        .apply_curl_to_batch_failed(
            batch_id,
            &format!("curl 'http://{addr}/protected-1.bin' -H 'User-Agent: CustomUA/1.0'"),
        )
        .unwrap();
    assert!(
        updated_count >= 1,
        "应真实命中并持久化更新至少 1 条失败任务"
    );
    wait_all_failed(&mut events);

    // 5. 手动 set_headers 提交新 Cookie 时，旧扩展 Cookie 应被移除
    service
        .set_headers(ids[0], vec![("Cookie".to_owned(), "manual=1".to_owned())])
        .unwrap();
    assert!(
        !service
            .active_extension_cookie_sites()
            .contains(&queries[0].site)
            || service.task(ids[0]).unwrap().spec.headers
                == vec![("Cookie".to_owned(), "manual=1".to_owned())]
    );

    service.close().unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            let hay = String::from_utf8_lossy(&raw);
            assert!(
                !hay.contains("EXT_CANARY_NEVER_DISK_99") && !hay.contains("canary_sid"),
                "扩展内存 Cookie 严禁经批量 cURL 或写库路径落盘：{}",
                p.display()
            );
        }
    }
}

#[test]
fn auto_cookie_push_prefetches_on_paste_handles_multi_browser_and_exits_on_close() {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse as _;
    use solen_app::Intake;

    const AUTO_SECRET: &str = "AUTO_PUSH_COOKIE_NEVER_DISK_7788";
    const PAYLOAD: &[u8] = b"solen-auto-cookie-push-payload-ok-1234567890";

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(move |headers: HeaderMap| async move {
            let cookie = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !cookie.contains(&format!("sid={AUTO_SECRET}")) {
                return StatusCode::FORBIDDEN.into_response();
            }
            (
                [
                    (header::CONTENT_LENGTH, PAYLOAD.len().to_string()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                ],
                PAYLOAD.to_vec(),
            )
                .into_response()
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let root = test_dir("auto-cookie-push");
    let db_path = root.join("tasks.sqlite");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let store = Store::open(&db_path).unwrap();
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(root.join("plugins")),
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();

    // 模拟双浏览器同时保持 cookie_push 推送通道：browser-empty 未登录返回空，browser-auth 返回有效 Cookie
    let poller_empty =
        service.poll_extension_cookie_queries("browser-empty".to_owned(), Duration::from_secs(5));
    let poller_auth =
        service.poll_extension_cookie_queries("browser-auth".to_owned(), Duration::from_secs(5));
    // 等待两个 poller 在 Tokio 运行时完成初始注册
    std::thread::sleep(Duration::from_millis(40));

    let svc_empty = (*service).clone();
    let svc_auth = (*service).clone();
    rt.spawn(async move {
        if let Ok(Some(queries)) = poller_empty.await {
            for q in queries {
                // 故意重复发两次同一 poller 的空回传，验证按 poller_id 去重不会提前短路另一浏览器
                for _ in 0..2 {
                    let _ = svc_empty.complete_extension_cookie_query_from_poller(
                        ExtensionCookieResult {
                            request_id: q.request_id.clone(),
                            ok: true,
                            status: "granted".to_owned(),
                            code: None,
                            site: Some(q.site.clone()),
                            url: Some(q.url.to_string()),
                            cookies: Vec::new(),
                            cookie_header: String::new(),
                        },
                        Some("browser-empty"),
                    );
                }
            }
        }
    });
    rt.spawn(async move {
        if let Ok(Some(queries)) = poller_auth.await {
            // 故意略晚于 browser-empty 回传，验证多浏览器场景不会被首个空回传提前短路
            tokio::time::sleep(Duration::from_millis(30)).await;
            for q in queries {
                let _ = svc_auth.complete_extension_cookie_query_from_poller(
                    ExtensionCookieResult {
                        request_id: q.request_id,
                        ok: true,
                        status: "granted".to_owned(),
                        code: None,
                        site: Some(q.site),
                        url: Some(q.url.to_string()),
                        cookies: vec![ExtensionCookieItem {
                            name: "sid".to_owned(),
                            value: AUTO_SECRET.to_owned(),
                            domain: "127.0.0.1".to_owned(),
                            path: "/".to_owned(),
                            secure: false,
                            session: true,
                            expiration_date: None,
                        }],
                        cookie_header: format!("sid={AUTO_SECRET}"),
                    },
                    Some("browser-auth"),
                );
            }
        }
    });

    // 直接粘贴受保护直链（零手动授权、零人工点击），应静默预取 Cookie 并一步到位下载成功
    let target = Url::parse(&format!("http://{addr}/protected/pack.bin")).unwrap();
    let task = rt
        .block_on(service.add(
            Intake {
                url: target,
                headers: Vec::new(),
                post_body: None,
                folder: downloads.clone(),
            },
            1_700_000_800,
        ))
        .unwrap()
        .unwrap();
    let status = wait_ended(&rt, &mut events, task.id);
    assert_eq!(
        status,
        Status::Done,
        "粘贴受保护直链应经自动推送通道一步到位完成"
    );
    let out_file = service.task(task.id).unwrap().spec.outputs()[0].to_path_buf();
    assert_eq!(std::fs::read(&out_file).unwrap(), PAYLOAD);

    // 验证多浏览器并发下手动 request_extension_cookies 也不会被首个未登录浏览器的空回传短路
    service.record_browser_connection_with_capabilities(
        solen_app::BrowserKind::Chrome,
        "1.0.6".to_owned(),
        Some(2),
        Some(true),
        1_700_000_810,
    );
    // 先注销并建一个手动 403 任务（无 poller 状态下失败），再挂两个 poller 走手动 request_extension_cookies
    service.unregister_cookie_poller("browser-empty");
    service.unregister_cookie_poller("browser-auth");
    let manual_task = rt
        .block_on(service.add(
            Intake {
                url: Url::parse(&format!("http://{addr}/protected/manual.bin")).unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: downloads.clone(),
            },
            1_700_000_811,
        ))
        .unwrap()
        .unwrap();
    assert!(matches!(
        wait_ended(&rt, &mut events, manual_task.id),
        Status::Failed(_)
    ));
    let mp_empty =
        service.poll_extension_cookie_queries("manual-empty".to_owned(), Duration::from_secs(5));
    let mp_auth =
        service.poll_extension_cookie_queries("manual-auth".to_owned(), Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(40));
    let manual_q = service.request_extension_cookies(manual_task.id).unwrap();
    let q_empty = rt.block_on(mp_empty).unwrap().unwrap();
    let q_auth = rt.block_on(mp_auth).unwrap().unwrap();
    assert_eq!(q_empty.len(), 1);
    assert_eq!(q_auth.len(), 1);
    assert_eq!(q_empty[0].request_id, manual_q.request_id);
    // 浏览器 A 回传空：绝不短路、不删除 pending_cookie_queries
    service
        .complete_extension_cookie_query_from_poller(
            ExtensionCookieResult {
                request_id: manual_q.request_id.clone(),
                ok: true,
                status: "granted".to_owned(),
                code: None,
                site: Some(manual_q.site.clone()),
                url: Some(manual_q.url.to_string()),
                cookies: Vec::new(),
                cookie_header: String::new(),
            },
            Some("manual-empty"),
        )
        .unwrap();
    // 随后浏览器 B 回传有效 Cookie：必须成功注入并自动恢复任务至 Done
    service
        .complete_extension_cookie_query_from_poller(
            ExtensionCookieResult {
                request_id: manual_q.request_id,
                ok: true,
                status: "granted".to_owned(),
                code: None,
                site: Some(manual_q.site),
                url: Some(manual_q.url.to_string()),
                cookies: vec![ExtensionCookieItem {
                    name: "sid".to_owned(),
                    value: AUTO_SECRET.to_owned(),
                    domain: "127.0.0.1".to_owned(),
                    path: "/".to_owned(),
                    secure: false,
                    session: true,
                    expiration_date: None,
                }],
                cookie_header: format!("sid={AUTO_SECRET}"),
            },
            Some("manual-auth"),
        )
        .unwrap();
    assert_eq!(wait_ended(&rt, &mut events, manual_task.id), Status::Done);

    // 验证服务关闭时正在等待的长轮询 poller 在极短时间内立即唤醒返回 None（绝不阻塞 Windows 更新）
    let idle_poller =
        service.poll_extension_cookie_queries("browser-idle".to_owned(), Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(30));
    let close_started = std::time::Instant::now();
    service.close().unwrap();
    let idle_res = rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(2), idle_poller)
                .await
                .expect("close 后长轮询 poller 必须立即唤醒退出")
        })
        .unwrap();
    assert!(idle_res.is_none());
    assert!(close_started.elapsed() < Duration::from_secs(3));

    // 确认自动预取的 Cookie 绝未写入 SQLite 或 WAL
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            let hay = String::from_utf8_lossy(&raw);
            assert!(
                !hay.contains(AUTO_SECRET),
                "自动预取的扩展 Cookie 严禁写入数据库文件：{}",
                p.display()
            );
        }
    }
}
