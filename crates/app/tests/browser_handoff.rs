//! 浏览器扩展单条交接、私密窗口零持久化与设置/状态管理的端到端集成测试。

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::Url;
use solen_app::{
    Answer, Ask, BrowserKind, BrowserSettings, BrowserSubmission, Event, PluginConfig, Service,
    Status, Store, TorrentNetwork,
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
const ROTATED_COOKIE: &str = "sid=incognito-rotated-secret-cookie-552";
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
            let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
            let cookie_ok = cookie.is_some_and(|v| v == SECRET_COOKIE || v == ROTATED_COOKIE);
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
        "/private/rotated.bin" => {
            let cookie_ok = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == ROTATED_COOKIE);
            if !cookie_ok {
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
        "/private/redirect-step1" => {
            let cookie_ok = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains(SECRET_COOKIE));
            if !cookie_ok {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            (
                StatusCode::FOUND,
                [
                    (header::LOCATION, "/private/redirect-step2.bin".to_owned()),
                    (
                        header::SET_COOKIE,
                        "redir_ticket=ok-step2; Path=/".to_owned(),
                    ),
                ],
            )
                .into_response()
        }
        "/private/redirect-step2.bin" => {
            let cookie = headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !cookie.contains(SECRET_COOKIE) || !cookie.contains("redir_ticket=ok-step2") {
                return StatusCode::FORBIDDEN.into_response();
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
        "/private/html-login-as-bin" => {
            let body = b"<!doctype html><html><body>Please sign in</body></html>".to_vec();
            if method == Method::HEAD {
                return (
                    [
                        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                        (header::CONTENT_LENGTH, body.len().to_string()),
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                    ],
                    Vec::<u8>::new(),
                )
                    .into_response();
            }
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (header::CONTENT_LENGTH, body.len().to_string()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                ],
                body,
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
        cookies: Vec::new(),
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

    service.record_browser_connection(
        BrowserKind::Chrome,
        solen_app::MIN_EXTENSION_VERSION.to_owned(),
        1_700_000_123,
    );
    service.record_browser_connection(BrowserKind::Edge, "0.7.0".to_owned(), 1_700_000_124);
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

#[test]
fn incognito_confirm_and_header_rotation_preserve_filename_and_never_persist_secrets() {
    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("incognito-confirm");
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
    service.set_confirm_before_start(true).unwrap();

    let page_url = Url::parse("https://private.example.test/rotated").unwrap();
    let submission = BrowserSubmission {
        browser: BrowserKind::Edge,
        url: base.join("/private/rotated.bin").unwrap(),
        headers: vec![
            ("Cookie".to_owned(), SECRET_COOKIE.to_owned()),
            ("Referer".to_owned(), page_url.to_string()),
        ],
        cookies: Vec::new(),
        folder: download_dir.clone(),
        source_page: Some(page_url),
        filename: Some("confirmed-private-name.bin".to_owned()),
        incognito: true,
        auto_categorize: false,
    };

    let rt = Runtime::new().unwrap();
    let task = rt
        .block_on(service.add_from_browser(submission, 1_700_000_200))
        .unwrap()
        .unwrap();

    // 初次请求因 Cookie 不符被服务端拒绝并进入等待替换请求头或失败；随后通过 Answer::Headers 替换敏感头
    let waited = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待首次探测结果超时")
    });
    assert!(matches!(waited, Status::Waiting(_) | Status::Failed(_)));

    // 换用有效的新 Cookie 后重新探测，此时应进入 Offer::Confirm(Recognized::File)
    if matches!(waited, Status::Waiting(_)) {
        let updated = service
            .choose(
                task.id,
                Answer::Headers(vec![
                    ("Cookie".to_owned(), ROTATED_COOKIE.to_owned()),
                    (
                        "Referer".to_owned(),
                        "https://private.example.test/rotated".to_owned(),
                    ),
                ]),
            )
            .unwrap();
        assert!(
            updated
                .spec
                .headers
                .iter()
                .all(|(k, v)| !k.eq_ignore_ascii_case("cookie") && !v.contains(ROTATED_COOKIE))
        );
    } else {
        service
            .set_headers(
                task.id,
                vec![
                    ("Cookie".to_owned(), ROTATED_COOKIE.to_owned()),
                    (
                        "Referer".to_owned(),
                        "https://private.example.test/rotated".to_owned(),
                    ),
                ],
            )
            .unwrap();
        service.resume(task.id).unwrap();
    }

    let confirm_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if let Event::Added { task: t } | Event::Changed { task: t } = &event {
                    for (_, v) in &t.spec.headers {
                        assert!(!v.contains(SECRET_COOKIE));
                        assert!(!v.contains(ROTATED_COOKIE));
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
        .expect("等待确认阶段超时")
    });
    assert!(
        matches!(confirm_status, Status::Waiting(Ask::Confirm)),
        "预期进入单文件确认，实际：{confirm_status:?}"
    );

    // 确认下载：应保留浏览器建议文件名 confirmed-private-name.bin 并完成传输
    service
        .choose(
            task.id,
            Answer::File {
                folder: download_dir.clone(),
            },
        )
        .unwrap();

    let final_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if let Event::Added { task: t } | Event::Changed { task: t } = &event {
                    for (_, v) in &t.spec.headers {
                        assert!(!v.contains(SECRET_COOKIE));
                        assert!(!v.contains(ROTATED_COOKIE));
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
        .expect("等待下载完成超时")
    });
    assert_eq!(final_status, Status::Done);

    let finished = service.task(task.id).unwrap();
    let out_file = finished.spec.outputs()[0].to_path_buf();
    assert_eq!(
        out_file.file_name().and_then(|n| n.to_str()),
        Some("confirmed-private-name.bin")
    );
    assert_eq!(std::fs::read(&out_file).unwrap(), PUBLIC_BODY);

    service.close().unwrap();

    for file_name in ["tasks.sqlite", "tasks.sqlite-wal", "tasks.sqlite-shm"] {
        let p = root.join(file_name);
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            assert!(
                !raw.windows(SECRET_COOKIE.len())
                    .any(|w| w == SECRET_COOKIE.as_bytes()),
                "{file_name} 泄漏了初始私密 Cookie"
            );
            assert!(
                !raw.windows(ROTATED_COOKIE.len())
                    .any(|w| w == ROTATED_COOKIE.as_bytes()),
                "{file_name} 泄漏了轮换后的私密 Cookie"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn incognito_batch_probes_and_downloads_with_ephemeral_headers_and_zero_sqlite_leak() {
    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("incognito-batch");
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

    let page_url = Url::parse("https://private.example.test/gallery").unwrap();
    let draft = solen_app::BatchDraft {
        title: Some("私密网页媒体合集".to_owned()),
        source: solen_app::BatchSource::Extension {
            browser: Some(BrowserKind::Firefox),
            page_title: Some("私密网页媒体合集".to_owned()),
            page_url: Some(page_url.to_string()),
        },
        entries: vec![
            solen_app::BatchEntryInput {
                raw_text: base.join("/private/secret.bin").unwrap().to_string(),
                parsed: Ok(solen_app::BatchParsedInput {
                    url: base.join("/private/secret.bin").unwrap(),
                    headers: vec![
                        ("Cookie".to_owned(), SECRET_COOKIE.to_owned()),
                        ("Authorization".to_owned(), SECRET_AUTH.to_owned()),
                        ("Referer".to_owned(), page_url.to_string()),
                    ],
                    prefilled_title: Some("part-one.bin".to_owned()),
                    prefilled_size: None,
                    prefilled_exact_size: false,
                    prefilled_duration: None,
                    prefilled_resolution: None,
                    prefilled_media: None,
                    prefilled_kind: Some(solen_app::BatchMediaKind::File),
                    prefilled_expected_checksum: None,
                }),
            },
            solen_app::BatchEntryInput {
                raw_text: base.join("/private/rotated.bin").unwrap().to_string(),
                parsed: Ok(solen_app::BatchParsedInput {
                    url: base.join("/private/rotated.bin").unwrap(),
                    headers: vec![
                        ("Cookie".to_owned(), ROTATED_COOKIE.to_owned()),
                        ("Referer".to_owned(), page_url.to_string()),
                    ],
                    prefilled_title: Some("part-two.bin".to_owned()),
                    prefilled_size: None,
                    prefilled_exact_size: false,
                    prefilled_duration: None,
                    prefilled_resolution: None,
                    prefilled_media: None,
                    prefilled_kind: Some(solen_app::BatchMediaKind::File),
                    prefilled_expected_checksum: None,
                }),
            },
        ],
        folder: download_dir.clone(),
        auto_categorize: false,
        incognito: true,
        proxy: Default::default(),
        created_at: 1_700_000_500,
    };

    let created = service.create_batch(draft).unwrap();
    assert_eq!(created.title, "私密网页媒体合集");
    assert_eq!(created.phase, solen_app::BatchPhase::Previewing);
    assert_eq!(created.items.len(), 2);
    // 批次快照及每条 BatchItem.headers 中绝不允许出现任何敏感请求头
    for item in &created.items {
        assert!(
            item.headers.iter().all(|(k, v)| {
                !k.eq_ignore_ascii_case("cookie")
                    && !k.eq_ignore_ascii_case("authorization")
                    && !v.contains(SECRET_COOKIE)
                    && !v.contains(SECRET_AUTH)
                    && !v.contains(ROTATED_COOKIE)
            }),
            "无痕批次快照泄露敏感头：{:?}",
            item.headers
        );
    }

    // 等待后台预览探测完成：两个受保护地址均须凭内存敏感头探测成功为 Ready
    let rt = Runtime::new().unwrap();
    let probed = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let current = service.batch(created.id).unwrap();
                if current
                    .items
                    .iter()
                    .all(|i| matches!(i.probe_state, solen_app::BatchProbeState::Ready))
                {
                    return current;
                }
                if let Some(ev) = events.recv().await
                    && let Event::BatchAdded { batch, .. } | Event::BatchChanged { batch } = ev
                {
                    for item in &batch.items {
                        for (_, v) in &item.headers {
                            assert!(!v.contains(SECRET_COOKIE));
                            assert!(!v.contains(SECRET_AUTH));
                            assert!(!v.contains(ROTATED_COOKIE));
                        }
                    }
                }
            }
        })
        .await
        .expect("无痕批次后台探测超时")
    });
    assert_eq!(probed.items.len(), 2);
    assert_eq!(probed.items[0].meta.size, Some(PUBLIC_BODY.len() as u64));
    assert_eq!(probed.items[1].meta.size, Some(PUBLIC_BODY.len() as u64));

    // 启动批次：将内存敏感头迁移至新建子任务的 ephemeral_headers 并继承来源浏览器与来源页
    let started = rt
        .block_on(service.start_batch(created.id, 1_700_000_510))
        .unwrap()
        .unwrap();
    assert_eq!(started.phase, solen_app::BatchPhase::Active);
    let task_ids: Vec<_> = started.items.iter().filter_map(|i| i.task_id).collect();
    assert_eq!(task_ids.len(), 2);

    // 等待全部子任务下载完成
    let done_count = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut finished = std::collections::HashSet::new();
            while finished.len() < task_ids.len() {
                let ev = events.recv().await.expect("事件流提前关闭");
                match &ev {
                    Event::Added { task } | Event::Changed { task } => {
                        for (_, v) in &task.spec.headers {
                            assert!(!v.contains(SECRET_COOKIE));
                            assert!(!v.contains(SECRET_AUTH));
                            assert!(!v.contains(ROTATED_COOKIE));
                        }
                    }
                    Event::Ended { id, status, .. } if task_ids.contains(id) => {
                        assert_eq!(*status, Status::Done, "无痕批次子任务应成功下载");
                        finished.insert(*id);
                    }
                    _ => {}
                }
            }
            finished.len()
        })
        .await
        .expect("无痕批次子任务下载超时")
    });
    assert_eq!(done_count, 2);

    for tid in &task_ids {
        let task = service.task(*tid).unwrap();
        assert_eq!(task.spec.source_browser, Some(BrowserKind::Firefox));
        assert_eq!(task.spec.openable_source_page(), Some(&page_url));
        let out_file = task.spec.outputs()[0].to_path_buf();
        assert_eq!(std::fs::read(&out_file).unwrap(), PUBLIC_BODY);
    }

    // 另测：无痕批次含同 URL 但不同凭据（或列表已有同 URL 无凭据任务）绝不误合并或误判为列表已有
    let dup_check = service
        .create_batch(solen_app::BatchDraft {
            title: Some("私密凭据去重测试".to_owned()),
            source: solen_app::BatchSource::Extension {
                browser: Some(BrowserKind::Chrome),
                page_title: Some("私密凭据去重测试".to_owned()),
                page_url: Some(page_url.to_string()),
            },
            entries: vec![
                solen_app::BatchEntryInput {
                    raw_text: base.join("/private/secret.bin").unwrap().to_string(),
                    parsed: Ok(solen_app::BatchParsedInput::plain(
                        base.join("/private/secret.bin").unwrap(),
                        vec![("Cookie".to_owned(), SECRET_COOKIE.to_owned())],
                    )),
                },
                solen_app::BatchEntryInput {
                    raw_text: base.join("/private/secret.bin").unwrap().to_string(),
                    parsed: Ok(solen_app::BatchParsedInput::plain(
                        base.join("/private/secret.bin").unwrap(),
                        vec![("Cookie".to_owned(), ROTATED_COOKIE.to_owned())],
                    )),
                },
            ],
            folder: download_dir.clone(),
            auto_categorize: false,
            incognito: true,
            proxy: Default::default(),
            created_at: 1_700_000_515,
        })
        .unwrap();
    assert_eq!(
        dup_check.items.len(),
        2,
        "无痕批次同 URL 但不同 Cookie 凭据绝不应被剥离后误合并"
    );
    assert!(
        dup_check
            .items
            .iter()
            .all(|i| matches!(i.duplicate, solen_app::BatchDuplicate::None) && i.checked),
        "无痕批次不同凭据不应误判为列表已有"
    );
    rt.block_on(service.discard_batch(dup_check.id))
        .unwrap()
        .unwrap();

    // 另测无痕预览批次直接放弃不会残留敏感头
    let discarded = service
        .create_batch(solen_app::BatchDraft {
            title: Some("私密放弃批次".to_owned()),
            source: solen_app::BatchSource::Extension {
                browser: Some(BrowserKind::Chrome),
                page_title: Some("私密放弃批次".to_owned()),
                page_url: Some(page_url.to_string()),
            },
            entries: vec![
                solen_app::BatchEntryInput {
                    raw_text: base.join("/private/secret.bin").unwrap().to_string(),
                    parsed: Ok(solen_app::BatchParsedInput::plain(
                        base.join("/private/secret.bin").unwrap(),
                        vec![("Cookie".to_owned(), SECRET_COOKIE.to_owned())],
                    )),
                },
                solen_app::BatchEntryInput {
                    raw_text: base.join("/public/archive.bin").unwrap().to_string(),
                    parsed: Ok(solen_app::BatchParsedInput::plain(
                        base.join("/public/archive.bin").unwrap(),
                        Vec::new(),
                    )),
                },
            ],
            folder: download_dir.clone(),
            auto_categorize: false,
            incognito: true,
            proxy: Default::default(),
            created_at: 1_700_000_520,
        })
        .unwrap();
    rt.block_on(service.discard_batch(discarded.id))
        .unwrap()
        .unwrap();

    service.close().unwrap();

    // 字节级扫描 tasks.sqlite、WAL 与 SHM：严禁存在任何私密 Cookie 或 Authorization 明文
    for file_name in ["tasks.sqlite", "tasks.sqlite-wal", "tasks.sqlite-shm"] {
        let p = root.join(file_name);
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            for secret in [SECRET_COOKIE, SECRET_AUTH, ROTATED_COOKIE] {
                assert!(
                    !raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
                    "{file_name} 泄露了无痕批次敏感请求头：{secret}"
                );
            }
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn scoped_cookies_survive_redirect_set_cookie_and_stay_memory_only_in_incognito() {
    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("scoped-cookies-redirect");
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

    let target_url = base.join("/private/redirect-step1").unwrap();
    let scoped = solen_app::validate_browser_scoped_cookies(
        &target_url,
        None,
        &[solen_app::ExtensionCookieItem {
            name: "sid".to_owned(),
            value: "incognito-only-secret-cookie-991".to_owned(),
            domain: "127.0.0.1".to_owned(),
            path: "/".to_owned(),
            secure: false,
            session: true,
            expiration_date: None,
        }],
    );
    assert_eq!(scoped.len(), 1);

    let submission = BrowserSubmission {
        browser: BrowserKind::Chrome,
        url: target_url,
        headers: vec![("Cookie".to_owned(), SECRET_COOKIE.to_owned())],
        cookies: scoped,
        folder: download_dir.clone(),
        source_page: None,
        filename: Some("redirected-secret.bin".to_owned()),
        incognito: true,
        auto_categorize: false,
    };

    let rt = Runtime::new().unwrap();
    let task = rt
        .block_on(service.add_from_browser(submission, 1_700_000_600))
        .unwrap()
        .unwrap();

    let ended = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待重定向受保护文件下载超时")
    });
    assert_eq!(ended, Status::Done);

    let done_task = service.task(task.id).unwrap();
    let out_file = done_task.spec.outputs()[0].to_path_buf();
    assert_eq!(std::fs::read(&out_file).unwrap(), PUBLIC_BODY);

    service.close().unwrap();
    for file_name in ["tasks.sqlite", "tasks.sqlite-wal", "tasks.sqlite-shm"] {
        let p = root.join(file_name);
        if p.is_file() {
            let raw = std::fs::read(&p).unwrap();
            assert!(
                !raw.windows(SECRET_COOKIE.len())
                    .any(|w| w == SECRET_COOKIE.as_bytes()),
                "{file_name} 泄露了无痕结构化 Cookie"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v3_claimed_url_falls_back_to_browser_auth_when_plugin_requires_account() {
    use std::collections::BTreeMap;

    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("v3-browser-auth-fallback");
    let db_path = root.join("tasks.sqlite");
    let download_dir = root.join("downloads");
    let plugin_src = root.join("mock-v3-claim");
    std::fs::create_dir_all(&download_dir).unwrap();
    std::fs::create_dir_all(&plugin_src).unwrap();

    let manifest = serde_json::json!({
        "protocol": 3,
        "id": "mock-v3-claim",
        "min_solen_version": "0.7.12",
        "name": "Mock V3 Claim",
        "version": "0.1.0",
        "author": "test",
        "entry": "main.py",
        "ops": ["login", "logout", "claims.resolve_url"],
        "runtimes": ["python"],
        "ui": { "version": 1 },
        "session": { "mode": "multiplex", "scope": "account" },
        "provides": {
            "claims": {
                "version": 1,
                "hosts": ["127.0.0.1"],
                "patterns": ["^http://127\\.0\\.0\\.1:[0-9]+/private/secret\\.bin$"]
            }
        }
    });
    std::fs::write(
        plugin_src.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(
        plugin_src.join("main.py"),
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on("login")
def login(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {"cancelled": True}


@plugin.on("logout")
def logout(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {}


@plugin.on_resolve_url
def resolve_url(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    fail("account_required", "需要登录插件账号", reason="missing")


plugin.run()
"#,
    )
    .unwrap();

    let dist =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/runtime/dist");
    let env_text = std::fs::read_to_string(dist.join("bundle.env"))
        .expect("缺少 third_party/runtime/dist/bundle.env");
    let get_env = |key: &str| {
        env_text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("bundle.env 缺少 {key}"))
            .to_owned()
    };
    let quickjs = get_env("QUICKJS_FILE");
    let bundle = solen_plugin::Bundle {
        python: solen_plugin::Bundled {
            id: get_env("PYTHON_ID"),
            bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
            executable: get_env("PYTHON_EXECUTABLE"),
        },
        quickjs: solen_plugin::Bundled {
            id: get_env("QUICKJS_ID"),
            bytes: std::fs::read(dist.join(&quickjs)).unwrap().into(),
            executable: quickjs,
        },
    };

    let store = Store::open(&db_path).unwrap();
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: root.join("plugins"),
            bundle: Some(bundle),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse("http://127.0.0.1:9/index.json").unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: solen_app::GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: None,
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();

    let rt = Runtime::new().unwrap();
    let inspection = rt
        .block_on(service.inspect_plugin(solen_app::InstallFrom::Local(plugin_src.clone())))
        .unwrap()
        .unwrap();
    service
        .install_plugin(
            "mock-v3-claim",
            solen_app::InstallFrom::Local(plugin_src),
            solen_app::Accept {
                permissions: inspection.permissions,
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some(info) = service
                    .plugins()
                    .into_iter()
                    .find(|p| p.id == "mock-v3-claim")
                {
                    match info.state {
                        solen_app::PluginState::Ready => return,
                        solen_app::PluginState::Installing(_)
                        | solen_app::PluginState::Updating(_) => {}
                        other => panic!("测试插件安装失败：{other:?}"),
                    }
                }
                if events.recv().await.is_none() {
                    panic!("等待测试插件就绪时事件流关闭");
                }
            }
        })
        .await
        .expect("等待测试插件就绪超时");
    });

    // 1. 不带浏览器登录态的普通提交应继续由插件引导至 Ask::AccountRequired
    let plain_task = rt
        .block_on(service.add(
            solen_app::Intake {
                url: base.join("/private/secret.bin").unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: download_dir.clone(),
            },
            1_700_000_700,
        ))
        .unwrap()
        .unwrap();
    let plain_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == plain_task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待普通提交停在 AccountRequired 超时")
    });
    assert_eq!(plain_status, Status::Waiting(Ask::AccountRequired));

    // 2. 经浏览器扩展接管且携带登录态（Cookie + Authorization）时，匿名 v3 插件失败后自动回落直下成功
    let browser_task = rt
        .block_on(service.add_from_browser(
            BrowserSubmission {
                browser: BrowserKind::Chrome,
                url: base.join("/private/secret.bin").unwrap(),
                headers: vec![
                    ("Cookie".to_owned(), SECRET_COOKIE.to_owned()),
                    ("Authorization".to_owned(), SECRET_AUTH.to_owned()),
                ],
                cookies: Vec::new(),
                folder: download_dir.clone(),
                source_page: None,
                filename: Some("v3-fallback-secret.bin".to_owned()),
                incognito: false,
                auto_categorize: false,
            },
            1_700_000_701,
        ))
        .unwrap()
        .unwrap();
    let browser_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == browser_task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待浏览器鉴权直下回落超时")
    });
    assert_eq!(browser_status, Status::Done);
    let out_file = service.task(browser_task.id).unwrap().spec.outputs()[0].to_path_buf();
    assert_eq!(std::fs::read(&out_file).unwrap(), PUBLIC_BODY);

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v3_drm_not_bypassed_and_ambiguous_html_fallback_rejected() {
    use std::collections::BTreeMap;

    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("v3-drm-and-html");
    let db_path = root.join("tasks.sqlite");
    let download_dir = root.join("downloads");
    let plugin_src = root.join("mock-v3-guard");
    std::fs::create_dir_all(&download_dir).unwrap();
    std::fs::create_dir_all(&plugin_src).unwrap();

    let manifest = serde_json::json!({
        "protocol": 3,
        "id": "mock-v3-guard",
        "min_solen_version": "0.7.12",
        "name": "Mock V3 Guard",
        "version": "0.1.0",
        "author": "test",
        "entry": "main.py",
        "ops": ["login", "logout", "claims.resolve_url"],
        "runtimes": ["python"],
        "ui": { "version": 1 },
        "session": { "mode": "multiplex", "scope": "account" },
        "provides": {
            "claims": {
                "version": 1,
                "hosts": ["127.0.0.1"],
                "patterns": ["^http://127\\.0\\.0\\.1:[0-9]+/private/(secret\\.bin|html-login-as-bin)$"]
            }
        }
    });
    std::fs::write(
        plugin_src.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(
        plugin_src.join("main.py"),
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on("login")
def login(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {"cancelled": True}


@plugin.on("logout")
def logout(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {}


@plugin.on_resolve_url
def resolve_url(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req.get("url", ""))
    if url.endswith("/private/secret.bin"):
        fail("drm", "此内容受 DRM 保护")
    fail("account_required", "需要登录插件账号", reason="missing")


plugin.run()
"#,
    )
    .unwrap();

    let dist =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/runtime/dist");
    let env_text = std::fs::read_to_string(dist.join("bundle.env"))
        .expect("缺少 third_party/runtime/dist/bundle.env");
    let get_env = |key: &str| {
        env_text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("bundle.env 缺少 {key}"))
            .to_owned()
    };
    let quickjs = get_env("QUICKJS_FILE");
    let bundle = solen_plugin::Bundle {
        python: solen_plugin::Bundled {
            id: get_env("PYTHON_ID"),
            bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
            executable: get_env("PYTHON_EXECUTABLE"),
        },
        quickjs: solen_plugin::Bundled {
            id: get_env("QUICKJS_ID"),
            bytes: std::fs::read(dist.join(&quickjs)).unwrap().into(),
            executable: quickjs,
        },
    };

    let store = Store::open(&db_path).unwrap();
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: root.join("plugins"),
            bundle: Some(bundle),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse("http://127.0.0.1:9/index.json").unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: solen_app::GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: None,
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();

    let rt = Runtime::new().unwrap();
    let inspection = rt
        .block_on(service.inspect_plugin(solen_app::InstallFrom::Local(plugin_src.clone())))
        .unwrap()
        .unwrap();
    service
        .install_plugin(
            "mock-v3-guard",
            solen_app::InstallFrom::Local(plugin_src),
            solen_app::Accept {
                permissions: inspection.permissions,
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some(info) = service
                    .plugins()
                    .into_iter()
                    .find(|p| p.id == "mock-v3-guard")
                {
                    match info.state {
                        solen_app::PluginState::Ready => return,
                        solen_app::PluginState::Installing(_)
                        | solen_app::PluginState::Updating(_) => {}
                        other => panic!("测试插件安装失败：{other:?}"),
                    }
                }
                if events.recv().await.is_none() {
                    panic!("等待测试插件就绪时事件流关闭");
                }
            }
        })
        .await
        .expect("等待测试插件就绪超时");
    });

    // 1. 插件返回 drm 错误时，即使浏览器携带有效 Cookie + Authorization 也绝不绕过 DRM 直接下载
    let drm_task = rt
        .block_on(service.add_from_browser(
            BrowserSubmission {
                browser: BrowserKind::Chrome,
                url: base.join("/private/secret.bin").unwrap(),
                headers: vec![
                    ("Cookie".to_owned(), SECRET_COOKIE.to_owned()),
                    ("Authorization".to_owned(), SECRET_AUTH.to_owned()),
                ],
                cookies: Vec::new(),
                folder: download_dir.clone(),
                source_page: None,
                filename: Some("drm-blocked.bin".to_owned()),
                incognito: false,
                auto_categorize: false,
            },
            1_700_000_710,
        ))
        .unwrap()
        .unwrap();
    let drm_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == drm_task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待 DRM 拒绝超时")
    });
    assert!(
        matches!(drm_status, Status::Failed(ref f) if f.kind == solen_app::FailureKind::Unsupported),
        "DRM 错误不应被浏览器直下绕过，实际状态：{drm_status:?}"
    );

    // 2. 直下回落嗅探到伪装为 application/octet-stream 的 HTML 登录页时，必须退回插件 AccountRequired 引导
    let html_task = rt
        .block_on(service.add_from_browser(
            BrowserSubmission {
                browser: BrowserKind::Chrome,
                url: base.join("/private/html-login-as-bin").unwrap(),
                headers: vec![("Cookie".to_owned(), SECRET_COOKIE.to_owned())],
                cookies: Vec::new(),
                folder: download_dir.clone(),
                source_page: None,
                filename: Some("should-not-download.bin".to_owned()),
                incognito: false,
                auto_categorize: false,
            },
            1_700_000_711,
        ))
        .unwrap()
        .unwrap();
    let html_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == html_task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待 HTML 嗅探退回 AccountRequired 超时")
    });
    assert_eq!(html_status, Status::Waiting(Ask::AccountRequired));

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn set_headers_clears_scoped_cookies_so_stale_cookies_are_not_sent_on_resume() {
    let (_server_rt, base) = spawn_test_server();
    let root = temp_dir("set-headers-clears-scoped");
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
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();

    let rt = Runtime::new().unwrap();
    let target = base.join("/private/secret.bin").unwrap();
    let scoped = solen_app::validate_browser_scoped_cookies(
        &target,
        None,
        &[solen_app::ExtensionCookieItem {
            name: "sid".to_owned(),
            value: "incognito-only-secret-cookie-991".to_owned(),
            domain: "127.0.0.1".to_owned(),
            path: "/".to_owned(),
            secure: false,
            session: true,
            expiration_date: None,
        }],
    );
    assert_eq!(scoped.len(), 1);

    // 首次提交仅带 scoped_cookies（无 Authorization）应因 403 失败
    let task = rt
        .block_on(service.add_from_browser(
            BrowserSubmission {
                browser: BrowserKind::Chrome,
                url: target,
                headers: Vec::new(),
                cookies: scoped,
                folder: download_dir.clone(),
                source_page: None,
                filename: Some("secret.bin".to_owned()),
                incognito: true,
                auto_categorize: false,
            },
            1_700_000_720,
        ))
        .unwrap()
        .unwrap();
    let first_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待首次 403 失败超时")
    });
    assert!(
        matches!(first_status, Status::Failed(_)),
        "{first_status:?}"
    );

    // 调用 set_headers 仅设置 Authorization（不含 Cookie）必须清空旧 scoped_cookies，
    // 否则继续下载时会携带旧 Cookie + 新 Authorization 意外返回 200 Done
    service
        .set_headers(
            task.id,
            vec![("Authorization".to_owned(), SECRET_AUTH.to_owned())],
        )
        .unwrap();
    service.resume(task.id).unwrap();
    let second_status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = events.recv().await {
                if let Event::Ended { id, status, .. } = event
                    && id == task.id
                {
                    return status;
                }
            }
            panic!("事件流提前关闭");
        })
        .await
        .expect("等待二次续下失败超时")
    });
    assert!(
        matches!(second_status, Status::Failed(_)),
        "set_headers 未清空旧 scoped_cookies 导致续下意外成功：{second_status:?}"
    );

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
