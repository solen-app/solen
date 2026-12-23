//! 应用更新的端到端测试：本机的 HTTP 服务当 GitHub 的 API 与下载地址，经服务查最新版本、下载本平台的安装包并验签名。
//! 签名用的是测试的密钥对（tests/fixtures/update，与发布用的无关），版本为 99.0.0。安装要换掉正在运行的应用，不在
//! 这里测。

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::{Path as Segment, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse as _;
use futures_util::SinkExt as _;
use hs_m3u8_core::{Proxy, Url};
use solen_app::{
    Error, LiveUpdateEvent, ManagedBy, Service, Store, TorrentNetwork, UpdateCheckOutcome,
    UpdateFeed, UpdateMode,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/update");
const NAMES: [&str; 2] = ["Solen_99.0.0_aarch64.dmg", "solen_99.0.0_x64-setup.exe"];

type Files = Arc<HashMap<String, Vec<u8>>>;

async fn file(
    State(files): State<Files>,
    Segment(name): Segment<String>,
) -> Result<Vec<u8>, StatusCode> {
    files.get(&name).cloned().ok_or(StatusCode::NOT_FOUND)
}

/// 起服务：`/latest` 为 v99.0.0 的 Release，两个平台的安装包（`/files/<名>`；`tampered` 时内容改了一个字节）与签名。
fn serve(rt: &tokio::runtime::Runtime, tampered: bool) -> Url {
    let package = std::fs::read(Path::new(FIXTURES).join("package")).unwrap();
    let mut files = HashMap::new();
    for name in NAMES {
        let mut body = package.clone();
        if tampered {
            body[0] ^= 1;
        }
        files.insert(name.to_owned(), body);
        let signature = format!("{name}.minisig");
        files.insert(
            signature.clone(),
            std::fs::read(Path::new(FIXTURES).join(&signature)).unwrap(),
        );
    }
    let files: Files = Arc::new(files);
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let assets: Vec<serde_json::Value> = files
            .iter()
            .map(|(name, body)| {
                serde_json::json!({
                    "name": name,
                    "size": body.len(),
                    "browser_download_url": format!("{base}/files/{name}"),
                })
            })
            .collect();
        let latest = serde_json::json!({
            "tag_name": "v99.0.0",
            "html_url": format!("{base}/release"),
            "draft": false,
            "prerelease": false,
            "assets": assets,
        })
        .to_string();
        let app = axum::Router::new()
            .route("/latest", axum::routing::get(move || async move { latest }))
            .route("/files/{name}", axum::routing::get(file))
            .with_state(files);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Url::parse(&format!("{base}/latest")).unwrap()
    })
}

/// 等 `handle` 的结果，最多 30 秒。
fn wait<T: Send + 'static>(
    rt: &tokio::runtime::Runtime,
    handle: tokio_util::task::AbortOnDropHandle<T>,
) -> T {
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(30), handle).await })
        .expect("30 秒内没做完")
        .unwrap()
}

/// `latest` 上的更新，下载到 `dir`。
fn feed(latest: Url, dir: &Path) -> UpdateFeed {
    let key = std::fs::read_to_string(Path::new(FIXTURES).join("test.pub")).unwrap();
    UpdateFeed::github_only(
        latest,
        key.lines().nth(1).unwrap().to_owned(),
        dir.to_path_buf(),
        None,
    )
}

/// 查到新版本、下载并验过签名；内容被改过的不认，文件删掉。不能自动装的平台（Linux）只给下载页。
#[test]
fn updates_are_found_downloaded_and_verified() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("app-update");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        // 网页视频不在这里测：不给组件
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap();
    // 系统代理可能不放过回环地址
    service.set_proxy(&Proxy::Direct).unwrap();

    let downloads = dir.join("downloads");
    let good = feed(serve(&rt, false), &downloads);
    let release = wait(&rt, service.check_update(&good).unwrap())
        .unwrap()
        .expect("99.0.0 比现在的新");
    assert_eq!(release.version.to_string(), "99.0.0");
    let Some(package) = &release.package else {
        assert!(matches!(
            service.download_update(&good, &release),
            Err(Error::Update(_))
        ));
        return;
    };
    assert!(NAMES.contains(&package.name.as_str()));
    let download = service.download_update(&good, &release).unwrap();
    let downloaded = wait(&rt, download.done).unwrap();
    assert_eq!(downloaded.version, release.version);
    assert_eq!(*download.received.borrow(), package.size);

    let bad = feed(serve(&rt, true), &downloads);
    let release = wait(&rt, service.check_update(&bad).unwrap())
        .unwrap()
        .unwrap();
    let download = service.download_update(&bad, &release).unwrap();
    let error = wait(&rt, download.done).unwrap_err();
    assert!(error.to_string().contains("与签名不符"), "{error}");
    let left = downloads.join(release.package.unwrap().name);
    assert!(!left.exists(), "签名不符的文件没删");

    // 由外部包管理器安装时仍可检查出新版本，但禁止应用内下载与覆盖安装
    let mut managed = good;
    managed.managed_by = Some(ManagedBy::Scoop);
    let release = wait(&rt, service.check_update(&managed).unwrap())
        .unwrap()
        .expect("外部管理时照常检查到 99.0.0");
    let blocked = service.download_update(&managed, &release).err().unwrap();
    assert!(
        blocked.to_string().contains("scoop update solen"),
        "{blocked}"
    );
    drop(service);
}

/// 端到端测试：
/// 1. 官网 `release.json` 的 `If-None-Match` (ETag) 条件请求 200 -> 304，官网返回 503 时自动回退 GitHub REST API；
/// 2. 边缘镜像单字节篡改时被 `minisign` 拒绝并清理临时文件，随后自动回退官方直链下载并验签通过；
/// 3. 只读 WebSocket 实时订阅连接建立即收首帧，并实时收到后续广播的更高版本快照；
/// 4. 三档 `UpdateMode` 持久化与向后兼容 `check_updates`。
#[test]
fn conditional_etag_mirror_fallback_and_live_ws_subscription() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("app-update-live");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins-2")),
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. 验证 UpdateMode 与 check_updates 同步持久化
    assert_eq!(
        service.settings().unwrap().update_mode,
        UpdateMode::AutoPrepare
    );
    assert!(service.settings().unwrap().check_updates);
    service.set_update_mode(UpdateMode::NotifyOnly).unwrap();
    assert_eq!(
        service.settings().unwrap().update_mode,
        UpdateMode::NotifyOnly
    );
    assert!(service.settings().unwrap().check_updates);
    service.set_update_mode(UpdateMode::Manual).unwrap();
    assert!(!service.settings().unwrap().check_updates);
    service.set_check_updates(true).unwrap();
    assert_eq!(
        service.settings().unwrap().update_mode,
        UpdateMode::AutoPrepare
    );

    // 2. 启动带 ETag 与可控故障的本地官网 release.json + GitHub 回退服务
    let site_fail_mode = Arc::new(AtomicUsize::new(0));
    let site_fail_clone = site_fail_mode.clone();
    let package_bytes = std::fs::read(Path::new(FIXTURES).join("package")).unwrap();
    let pkg_len = package_bytes.len();
    let site_json = serde_json::json!({
        "version": "99.0.0",
        "date": "2026-12-23",
        "files": {
            "macos": { "name": "Solen_99.0.0_aarch64.dmg", "bytes": pkg_len },
            "windows": { "name": "solen_99.0.0_x64-setup.exe", "bytes": pkg_len }
        }
    })
    .to_string();

    let (site_url, mirror_base, origin_base) = rt.block_on(async {
        let mut origin_files = HashMap::new();
        let mut tampered_mirror_files = HashMap::new();
        for name in NAMES {
            origin_files.insert(name.to_owned(), package_bytes.clone());
            let mut bad = package_bytes.clone();
            bad[0] ^= 1;
            tampered_mirror_files.insert(name.to_owned(), bad);
            let sig_name = format!("{name}.minisig");
            let sig = std::fs::read(Path::new(FIXTURES).join(&sig_name)).unwrap();
            origin_files.insert(sig_name.clone(), sig.clone());
            // 镜像同时提供被篡改签名体的 .minisig（保留合法 trusted comment），验证不会毒化 GitHub 官方回退
            let sig_text = String::from_utf8(sig).unwrap();
            let mut sig_lines: Vec<String> = sig_text.lines().map(str::to_owned).collect();
            let mut line1: Vec<u8> = sig_lines[1].as_bytes().to_vec();
            line1[20] = if line1[20] == b'A' { b'B' } else { b'A' };
            sig_lines[1] = String::from_utf8(line1).unwrap();
            tampered_mirror_files.insert(sig_name, (sig_lines.join("\n") + "\n").into_bytes());
        }
        let origin_files: Files = Arc::new(origin_files);
        let mirror_files: Files = Arc::new(tampered_mirror_files);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .route(
                "/release.json",
                axum::routing::get({
                    let site_json = site_json.clone();
                    let fail_flag = site_fail_clone.clone();
                    move |headers: HeaderMap| {
                        let site_json = site_json.clone();
                        let fail_flag = fail_flag.clone();
                        async move {
                            if fail_flag.load(Ordering::SeqCst) == 1 {
                                return StatusCode::SERVICE_UNAVAILABLE.into_response();
                            }
                            if headers
                                .get(header::IF_NONE_MATCH)
                                .and_then(|v| v.to_str().ok())
                                == Some("\"v99-etag\"")
                            {
                                return (
                                    StatusCode::NOT_MODIFIED,
                                    [(header::ETAG, HeaderValue::from_static("\"v99-etag\""))],
                                )
                                    .into_response();
                            }
                            (
                                StatusCode::OK,
                                [(header::ETAG, HeaderValue::from_static("\"v99-etag\""))],
                                site_json,
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/mirror/{name}",
                axum::routing::get({
                    let mirror_files = mirror_files.clone();
                    move |Segment(name): Segment<String>| {
                        let mirror_files = mirror_files.clone();
                        async move {
                            mirror_files
                                .get(&name)
                                .cloned()
                                .ok_or(StatusCode::NOT_FOUND)
                        }
                    }
                }),
            )
            .route(
                "/origin/{name}",
                axum::routing::get({
                    let origin_files = origin_files.clone();
                    move |Segment(name): Segment<String>| {
                        let origin_files = origin_files.clone();
                        async move {
                            origin_files
                                .get(&name)
                                .cloned()
                                .ok_or(StatusCode::NOT_FOUND)
                        }
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            Url::parse(&format!("{base}/release.json")).unwrap(),
            Url::parse(&format!("{base}/mirror/")).unwrap(),
            Url::parse(&format!("{base}/origin/")).unwrap(),
        )
    });

    let github_latest = serve(&rt, false);
    let key = std::fs::read_to_string(Path::new(FIXTURES).join("test.pub")).unwrap();
    let pub_key = key.lines().nth(1).unwrap().to_owned();
    let mut live_feed = UpdateFeed {
        latest: github_latest,
        site_release: Some(site_url),
        live_ws: None,
        mirror_dl_base: Some(mirror_base.clone()),
        public_key: pub_key.clone(),
        dir: dir.join("downloads"),
        managed_by: None,
    };

    // 首次请求返回 200 + ETag
    let first = wait(
        &rt,
        service.check_update_conditional(&live_feed, None).unwrap(),
    )
    .unwrap();
    let (mut release, etag) = match first {
        UpdateCheckOutcome::Checked {
            release: Some(rel),
            etag,
        } => (*rel, etag),
        other => panic!("期望首次命中 200 新版本，实际：{other:?}"),
    };
    assert_eq!(release.version.to_string(), "99.0.0");
    assert_eq!(etag.as_deref(), Some("\"v99-etag\""));

    // 携带匹配 ETag 再次请求返回 304 NotModified
    let second = wait(
        &rt,
        service.check_update_conditional(&live_feed, etag).unwrap(),
    )
    .unwrap();
    assert!(matches!(second, UpdateCheckOutcome::NotModified { .. }));

    // 官网故障（503）时无缝回退 GitHub REST API
    site_fail_mode.store(1, Ordering::SeqCst);
    let fallback = wait(
        &rt,
        service.check_update_conditional(&live_feed, None).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        fallback,
        UpdateCheckOutcome::Checked {
            release: Some(_),
            ..
        }
    ));

    // 3. 边缘镜像提供损坏 .minisig + 篡改安装包，且预留残缺 .hsdl 目录时，自动清理并回退官方直链与官方 .minisig 完成验签
    if let Some(pkg) = release.package.as_mut() {
        let stale_work = live_feed.dir.join(format!("{}.hsdl", pkg.name));
        std::fs::create_dir_all(&stale_work).unwrap();
        std::fs::write(stale_work.join("job.json"), b"{\"stale\":true}").unwrap();
        pkg.mirror_url = Some(mirror_base.join(&pkg.name).unwrap());
        pkg.mirror_signature = Some(mirror_base.join(&format!("{}.minisig", pkg.name)).unwrap());
        pkg.url = origin_base.join(&pkg.name).unwrap();
        pkg.signature = origin_base.join(&format!("{}.minisig", pkg.name)).unwrap();

        let dl = service.download_update(&live_feed, &release).unwrap();
        let downloaded = wait(&rt, dl.done).unwrap();
        assert_eq!(downloaded.version.to_string(), "99.0.0");
        assert!(!stale_work.exists(), "回退官方源后不应残留脏 .hsdl 目录");
    }

    // 4. 启动本地 WebSocket 广播服务端，验证首帧即时到达与二次广播推送
    let ws_url = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let frame1 = serde_json::json!({
                "type": "release",
                "version": "99.0.0",
                "date": "2026-12-23",
                "files": {
                    "macos": { "name": "Solen_99.0.0_aarch64.dmg", "bytes": pkg_len },
                    "windows": { "name": "solen_99.0.0_x64-setup.exe", "bytes": pkg_len }
                }
            })
            .to_string();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(frame1.into()))
                .await
                .unwrap();
            let frame2 = serde_json::json!({
                "type": "release",
                "version": "99.1.0",
                "date": "2026-12-24",
                "files": {
                    "macos": { "name": "Solen_99.1.0_aarch64.dmg", "bytes": pkg_len },
                    "windows": { "name": "solen_99.1.0_x64-setup.exe", "bytes": pkg_len }
                }
            })
            .to_string();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(frame2.into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        Url::parse(&format!("ws://{addr}/updates/live")).unwrap()
    });

    live_feed.live_ws = Some(ws_url);
    let mut sub = service
        .subscribe_updates(&live_feed)
        .unwrap()
        .expect("配置了 live_ws 必须返回订阅句柄");
    // 通过独立 async move 任务接收，验证整个订阅句柄（含后台 AbortOnDropHandle）被整体移入，
    // 不会被 Rust 2024 闭包拆解捕获提前取消。
    let recv_task = rt.spawn(async move {
        let ev1 = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("应在 10 秒内收到首帧")
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("应在 10 秒内收到二次广播帧")
            .unwrap();
        (ev1, ev2)
    });
    let (ev1, ev2) = rt.block_on(recv_task).unwrap();
    match ev1 {
        LiveUpdateEvent::Snapshot(Some(rel)) => assert_eq!(rel.version.to_string(), "99.0.0"),
        other => panic!("首帧不符合预期：{other:?}"),
    }
    match ev2 {
        LiveUpdateEvent::Snapshot(Some(rel)) => assert_eq!(rel.version.to_string(), "99.1.0"),
        other => panic!("广播帧不符合预期：{other:?}"),
    }
    drop(service);
}
