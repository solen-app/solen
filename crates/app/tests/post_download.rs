//! 显式 POST 单连接下载与隐私零落盘集成测试。

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse as _;
use axum::routing::post;
use solen_app::{
    DiagnosticsContext, FailureKind, PluginConfig, Service, Status, Store, TorrentNetwork,
};
use tempfile::TempDir;
use tokio::net::TcpListener;

const SECRET_BODY: &str = "token=super-secret-post-body-98765&file_id=42";
const SECRET_AUTH: &str = "Bearer top-secret-post-bearer-12345";
const SECRET_COOKIE: &str = "sid=top-secret-post-cookie-67890";
const FILE_PAYLOAD: &[u8] = b"solen-explicit-post-binary-payload-0123456789abcdef";

#[test]
fn explicit_post_downloads_single_connection_and_never_leaks_body_or_secrets() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("tasks.sqlite");
    let save_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();

    let store = Store::open(&db_path).unwrap();
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.path().join("plugins")),
    )
    .unwrap();
    service.set_confirm_before_start(false).unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let post_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = post_hits.clone();
    let (base_url, server) = rt.block_on(async move {
        let app = Router::new()
            .route(
                "/export",
                post(move |headers: HeaderMap, body: Bytes| {
                    let hits = hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        // 显式 POST 不应携带 Range 分段头
                        assert!(!headers.contains_key(header::RANGE));
                        assert_eq!(
                            headers
                                .get(header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok()),
                            Some(SECRET_AUTH)
                        );
                        assert_eq!(
                            headers.get(header::COOKIE).and_then(|v| v.to_str().ok()),
                            Some(SECRET_COOKIE)
                        );
                        assert_eq!(body.as_ref(), SECRET_BODY.as_bytes());
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, "application/octet-stream"),
                                (
                                    header::CONTENT_DISPOSITION,
                                    "attachment; filename=\"report.bin\"",
                                ),
                            ],
                            FILE_PAYLOAD,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/login-html",
                post(|| async {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        "<html><body>Please sign in</body></html>",
                    )
                        .into_response()
                }),
            )
            .route(
                "/redirect",
                post(|| async {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(header::LOCATION, "/export")],
                    )
                        .into_response()
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    });

    let curl_cmd = format!(
        "curl -X POST '{base_url}/export' -H 'Authorization: {SECRET_AUTH}' -H 'Cookie: {SECRET_COOKIE}' -H 'X-Custom-Token: custom-secret-xyz' --data-raw '{SECRET_BODY}'"
    );
    let now = jiff::Timestamp::now().as_second();
    let lines = rt
        .block_on(service.paste(&curl_cmd, &save_dir, now))
        .unwrap();
    let id = lines[0].as_ref().unwrap().id;

    // 等待单连接 POST 下载完成
    let finished_task = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let task = service.task(id).unwrap();
            if task.status == Status::Done {
                return task;
            }
            assert!(
                !matches!(task.status, Status::Failed(_)),
                "显式 POST 下载意外失败：{:?}",
                task.status
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待显式 POST 下载完成超时"
            );
            let _ = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
        }
    });

    assert_eq!(
        post_hits.load(Ordering::SeqCst),
        1,
        "POST 必须且只能发送 1 次"
    );
    let out_path = save_dir.join("report.bin");
    assert_eq!(std::fs::read(&out_path).unwrap(), FILE_PAYLOAD);
    assert_eq!(finished_task.spec.title, "report.bin");

    // 1. 验证 SQLite 物理文件不含任何 POST 请求体、Authorization 或 Cookie 原文
    let db_bytes = std::fs::read(&db_path).unwrap();
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(!db_lossy.contains(SECRET_BODY));
    assert!(!db_lossy.contains(SECRET_AUTH));
    assert!(!db_lossy.contains(SECRET_COOKIE));
    assert!(!db_lossy.contains("custom-secret-xyz"));

    // 2. 验证导出诊断包不含任何 POST 请求体、Authorization 或 Cookie 原文
    let diag_zip = dir.path().join("diag.zip");
    let _ = service
        .export_diagnostics(&diag_zip, DiagnosticsContext::default())
        .unwrap();
    let zip_bytes = std::fs::read(&diag_zip).unwrap();
    let zip_lossy = String::from_utf8_lossy(&zip_bytes);
    assert!(!zip_lossy.contains(SECRET_BODY));
    assert!(!zip_lossy.contains(SECRET_AUTH));
    assert!(!zip_lossy.contains(SECRET_COOKIE));

    // 3. 验证返回 text/html 错误页时坚决拒收不落盘成品
    let html_cmd = format!("curl -d 'a=1' '{base_url}/login-html'");
    let html_lines = rt
        .block_on(service.paste(&html_cmd, &save_dir, now))
        .unwrap();
    let html_id = html_lines[0].as_ref().unwrap().id;
    let html_task = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let task = service.task(html_id).unwrap();
            if matches!(task.status, Status::Failed(_)) {
                return task;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "HTML 响应应立即拒收失败"
            );
            let _ = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
        }
    });
    assert!(matches!(
        html_task.status,
        Status::Failed(ref f) if f.kind == FailureKind::SourceChanged
    ));

    // 4. 失败后的显式 POST 任务严禁经 resume 降级为 GET 重放
    assert!(service.resume(html_id).is_err());

    // 5. 验证 307 重定向被直接拒绝且不会跟随重放 POST 请求体到 /export
    let redir_cmd = format!("curl -d 'a=1' '{base_url}/redirect'");
    let redir_lines = rt
        .block_on(service.paste(&redir_cmd, &save_dir, now))
        .unwrap();
    let redir_id = redir_lines[0].as_ref().unwrap().id;
    let redir_task = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let task = service.task(redir_id).unwrap();
            if matches!(task.status, Status::Failed(_)) {
                return task;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "POST 307 重定向应立即失败"
            );
            let _ = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
        }
    });
    assert!(matches!(
        redir_task.status,
        Status::Failed(ref f) if f.kind == FailureKind::SourceChanged
    ));
    assert_eq!(
        post_hits.load(Ordering::SeqCst),
        1,
        "307 重定向绝不能重放 POST 到 /export"
    );

    server.abort();
    let _ = service.close();
}
