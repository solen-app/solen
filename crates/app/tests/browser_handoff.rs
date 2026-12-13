//! 浏览器扩展单条交接、私密窗口零持久化与设置/状态管理的端到端集成测试。

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::Url;
use solen_app::{
    BrowserKind, BrowserSettings, BrowserSubmission, Event, PluginConfig, Service, Status, Store,
    TorrentNetwork,
};
use tokio::runtime::Runtime;

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "solen-browser-handoff-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const SECRET_COOKIE: &str = "sid=incognito-only-secret-cookie-991";
const SECRET_AUTH: &str = "Bearer incognito-only-bearer-token-773";
const PUBLIC_BODY: &[u8] = b"solen-browser-handoff-file-payload-1234567890";

async fn serve_protected_file(method: Method, headers: HeaderMap, uri: Uri) -> Response {
    match uri.path() {
        "/public/archive.bin" => {
            if method == Method::HEAD {
                return (
                    [
                        (header::CONTENT_LENGTH, PUBLIC_BODY.len().to_string()),
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                    ],
                    Vec::<u8>::new(),
                )
                    .into_response();
            }
            (
                [
                    (header::CONTENT_LENGTH, PUBLIC_BODY.len().to_string()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                ],
                PUBLIC_BODY.to_vec(),
            )
                .into_response()
        }
        "/private/secret.bin" => {
            let cookie_ok = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == SECRET_COOKIE);
            let auth_ok = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == SECRET_AUTH);
            if !cookie_ok || !auth_ok {
                return StatusCode::FORBIDDEN.into_response();
            }
            if method == Method::HEAD {
                return (
                    [
                        (header::CONTENT_LENGTH, PUBLIC_BODY.len().to_string()),
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                    ],
                    Vec::<u8>::new(),
                )
                    .into_response();
            }
            (
                [
                    (header::CONTENT_LENGTH, PUBLIC_BODY.len().to_string()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                ],
                PUBLIC_BODY.to_vec(),
            )
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn spawn_test_server() -> (Runtime, Url) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(serve_protected_file);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let base = Url::parse(&format!("http://{addr}")).unwrap();
    (rt, base)
}

#[test]
fn incognito_handoff_uses_credentials_in_memory_and_never_persists_to_sqlite() {
    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("incognito");
    let db_path = root.join("tasks.sqlite");
    let download_dir = root.join("downloads");
    std::fs::create_dir_all(&download_dir).unwrap();

    let store = Store::open(&db_path).unwrap();
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(root.join("plugins")),
    )
    .unwrap();

    let page_url = Url::parse("https://private.example.test/files").unwrap();
    let submission = BrowserSubmission {
        browser: BrowserKind::Chrome,
        url: base.join("/private/secret.bin").unwrap(),
        headers: vec![
            ("Cookie".to_owned(), SECRET_COOKIE.to_owned()),
            ("Authorization".to_owned(), SECRET_AUTH.to_owned()),
            ("Referer".to_owned(), page_url.to_string()),
            ("User-Agent".to_owned(), "SolenTestBrowser/1.0".to_owned()),
        ],
        folder: download_dir.clone(),
        source_page: Some(page_url.clone()),
        filename: Some("classified-report.bin".to_owned()),
        incognito: true,
        auto_categorize: false,
    };

    let rt = Runtime::new().unwrap();
    let task = rt
        .block_on(service.add_from_browser(submission, 1_700_000_000))
        .unwrap()
        .unwrap();
    assert_eq!(task.spec.source_browser, Some(BrowserKind::Chrome));
    assert_eq!(task.spec.source_page.as_ref(), Some(&page_url));
    // 任务快照与返回对象中严禁出现敏感头
    assert!(
        task.spec
            .headers
            .iter()
            .all(|(k, v)| !k.eq_ignore_ascii_case("cookie")
                && !k.eq_ignore_ascii_case("authorization")
                && !v.contains(SECRET_COOKIE)
                && !v.contains(SECRET_AUTH)),
        "私密窗口敏感头不应出现在 TaskSpec.headers 中：{:?}",
        task.spec.headers
    );

    // 等待任务成功下完（证明内存敏感头确实随当次传输发往了受保护服务端）
    let ended_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if let Event::Added { task: t } | Event::Changed { task: t } = &event {
                    for (_, v) in &t.spec.headers {
                        assert!(!v.contains(SECRET_COOKIE));
                        assert!(!v.contains(SECRET_AUTH));
                    }
                }
                if let Event::Ended { id, status, .. } = event
                    && id == task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("下载超时")
    });
    assert_eq!(ended_status, Status::Done);

    let finished_task = service.task(task.id).unwrap();
    assert_eq!(finished_task.spec.source_browser, Some(BrowserKind::Chrome));
    assert_eq!(finished_task.spec.openable_source_page(), Some(&page_url));
    let out_file = finished_task.spec.outputs()[0].to_path_buf();
    assert_eq!(
        out_file.file_name().and_then(|n| n.to_str()),
        Some("classified-report.bin")
    );
    assert_eq!(std::fs::read(&out_file).unwrap(), PUBLIC_BODY);

    service.close().unwrap();

    // 直接扫描磁盘上的 SQLite 主库及 WAL/SHM 全部原始字节：绝不能存在私密 Cookie 或 Authorization 明文
    for file_name in ["tasks.sqlite", "tasks.sqlite-wal", "tasks.sqlite-shm"] {
        let p = root.join(file_name);
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            assert!(
                !raw.windows(SECRET_COOKIE.len())
                    .any(|w| w == SECRET_COOKIE.as_bytes()),
                "{file_name} 中出现了私密窗口 Cookie 明文"
            );
            assert!(
                !raw.windows(SECRET_AUTH.len())
                    .any(|w| w == SECRET_AUTH.as_bytes()),
                "{file_name} 中出现了私密窗口 Authorization 明文"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn browser_settings_and_connection_status_events_work() {
    let root = temp_dir("settings-and-status");
    let db_path = root.join("tasks.sqlite");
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

    let custom = BrowserSettings {
        auto_takeover: false,
        min_size_bytes: 5_000_000,
        extensions: vec![".ZIP".to_owned(), "mp4".to_owned()],
        excluded_sites: vec!["https://Docs.Google.com/file".to_owned()],
    };
    service.set_browser_settings(custom).unwrap();
    let loaded = service.settings().unwrap().browser;
    assert!(!loaded.auto_takeover);
    assert_eq!(loaded.min_size_bytes, 5_000_000);
    assert_eq!(loaded.extensions, vec!["zip", "mp4"]);
    assert_eq!(loaded.excluded_sites, vec!["docs.google.com"]);

    service.record_browser_connection(BrowserKind::Chrome, "0.7.0".to_owned(), 1_700_000_123);
    service.record_browser_connection(BrowserKind::Edge, "0.6.5".to_owned(), 1_700_000_124);
    let statuses = service.browser_statuses();
    let chrome = statuses
        .iter()
        .find(|s| s.browser == BrowserKind::Chrome)
        .unwrap();
    assert!(chrome.is_connected());
    assert!(!chrome.version_outdated);
    let edge = statuses
        .iter()
        .find(|s| s.browser == BrowserKind::Edge)
        .unwrap();
    assert!(!edge.is_connected());
    assert!(edge.version_outdated);

    service.notify_browser_handoff_failed(BrowserKind::Firefox, "地址无效".to_owned());
    let mut saw_changed = false;
    let mut saw_failed = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            Event::BrowserChanged => saw_changed = true,
            Event::BrowserHandoffFailed { browser, reason } => {
                assert_eq!(browser, BrowserKind::Firefox);
                assert_eq!(reason, "地址无效");
                saw_failed = true;
            }
            _ => {}
        }
    }
    assert!(saw_changed);
    assert!(saw_failed);

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
