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
