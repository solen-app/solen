//! 通用「重新下载」（`Handle::redownload`）端到端集成测试：
//! 覆盖已完成（成品仍在 / 成品丢失）、失败/暂停（清理旧工作目录 + 无痕敏感头内存继承不落盘）、
//! 本地 `.torrent` 缺失回退磁力链接，以及非法状态拒绝。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::{Proxy, Url};
use solen_app::{
    Answer, Ask, ChecksumMode, DuplicateChoice, DuplicatePolicy, Error, Event, Events, Intake,
    Offer, PluginConfig, Service, Stage, Status, Store, TaskId, TorrentNetwork,
};
use tokio::runtime::Runtime;

fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "solen-redownload-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct CleanupDir(PathBuf);

impl std::ops::Deref for CleanupDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_service(dir: &Path) -> (Service, Events) {
    let store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    let (service, events) = Service::new(
        store,
        std::num::NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    service.set_checksum(ChecksumMode::Off).unwrap();
    (service, events)
}

#[derive(Clone)]
struct FileServer {
    body: Arc<Mutex<Vec<u8>>>,
    status: Arc<Mutex<StatusCode>>,
    required_cookie: Arc<Mutex<Option<String>>>,
}

impl FileServer {
    fn new(body: Vec<u8>) -> Self {
        Self {
            body: Arc::new(Mutex::new(body)),
            status: Arc::new(Mutex::new(StatusCode::OK)),
            required_cookie: Arc::new(Mutex::new(None)),
        }
    }

    fn set_body(&self, data: Vec<u8>) {
        *self.body.lock().unwrap() = data;
    }

    fn set_status(&self, code: StatusCode) {
        *self.status.lock().unwrap() = code;
    }

    fn require_cookie(&self, value: Option<&str>) {
        *self.required_cookie.lock().unwrap() = value.map(str::to_owned);
    }
}

async fn serve_file(State(state): State<FileServer>, headers: HeaderMap) -> Response {
    if let Some(expected) = state.required_cookie.lock().unwrap().clone() {
        let got = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if got != expected {
            return (StatusCode::FORBIDDEN, "missing cookie").into_response();
        }
    }
    let code = *state.status.lock().unwrap();
    if code != StatusCode::OK {
        return (code, "forced error").into_response();
    }
    let body = state.body.lock().unwrap().clone();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::ACCEPT_RANGES, "bytes"),
        ],
        body,
    )
        .into_response()
}

async fn start_server(state: FileServer) -> Url {
    let app = axum::Router::new()
        .route("/{*path}", axum::routing::get(serve_file))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Url::parse(&format!("http://{addr}/")).unwrap()
}

fn wait_until<F>(rt: &Runtime, events: &mut Events, timeout: Duration, mut pred: F)
where
    F: FnMut(&Event) -> bool,
{
    rt.block_on(async {
        tokio::time::timeout(timeout, async {
            loop {
                let event = events.recv().await.expect("事件流不应提前关闭");
                if pred(&event) {
                    return;
                }
            }
        })
        .await
        .expect("等待任务事件超时");
    });
}

fn minimal_torrent_bytes(name: &str) -> Vec<u8> {
    let piece = [0u8; 20];
    let mut info = Vec::new();
    info.extend_from_slice(b"d6:lengthi16e4:name");
    info.extend_from_slice(format!("{}:{name}", name.len()).as_bytes());
    info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
    info.extend_from_slice(&piece);
    info.push(b'e');

    let mut out = Vec::new();
    out.extend_from_slice(b"d4:info");
    out.extend_from_slice(&info);
    out.push(b'e');
    out
}

#[test]
fn done_with_existing_file_preserves_original_and_asks_duplicate_even_under_auto_number() {
    let rt = Runtime::new().unwrap();
    let dir = CleanupDir(scratch_dir("done-existing"));
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let server = FileServer::new(b"version-1-payload".to_vec());
    let base = rt.block_on(start_server(server.clone()));
    let (service, mut events) = new_service(&dir);
    assert_eq!(
        service.settings().unwrap().on_duplicate,
        DuplicatePolicy::AutoNumber
    );

    let url = base.join("release.bin").unwrap();
    let original = rt
        .block_on(service.add(
            Intake {
                url,
                headers: Vec::new(),
                post_body: None,
                folder: out_dir.clone(),
            },
            10,
        ))
        .unwrap()
        .unwrap();
    wait_until(
        &rt,
        &mut events,
        Duration::from_secs(10),
        |e| matches!(e, Event::Changed { task } if task.id == original.id && task.status == Status::Done),
    );
    let orig_path = out_dir.join("release.bin");
    assert_eq!(std::fs::read(&orig_path).unwrap(), b"version-1-payload");

    // 上游文件更新，触发重新下载：默认 AutoNumber 策略下仍应保护旧成品并停在 Ask::Duplicate
    server.set_body(b"version-2-payload".to_vec());
    let copy_task = rt
        .block_on(service.redownload(original.id, 20))
        .unwrap()
        .unwrap();
    assert_ne!(copy_task.id, original.id);
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task }
                if task.id == copy_task.id && task.status == Status::Waiting(Ask::Duplicate)
        )
    });
    // 原已完成任务与原成品文件丝毫无损
    assert_eq!(service.task(original.id).unwrap().status, Status::Done);
    assert_eq!(std::fs::read(&orig_path).unwrap(), b"version-1-payload");
    match service.stage(copy_task.id).unwrap() {
        Some(Stage::Asking(Offer::Duplicate(offer))) => {
            assert!(offer.can_overwrite);
            assert_eq!(offer.name, "release.bin");
        }
        other => panic!("期望停在重名询问舞台，实际为 {other:?}"),
    }

    // 选择自动编号另存：新文件落盘为 release 2.bin，原文件仍为 v1
    service
        .choose(copy_task.id, Answer::Duplicate(DuplicateChoice::AutoNumber))
        .unwrap();
    wait_until(
        &rt,
        &mut events,
        Duration::from_secs(10),
        |e| matches!(e, Event::Changed { task } if task.id == copy_task.id && task.status == Status::Done),
    );
    assert_eq!(std::fs::read(&orig_path).unwrap(), b"version-1-payload");
    assert_eq!(
        std::fs::read(out_dir.join("release 2.bin")).unwrap(),
        b"version-2-payload"
    );

    // 再次重下并选择覆盖：确认覆盖后原路径更新为 v2
    let overwrite_task = rt
        .block_on(service.redownload(original.id, 30))
        .unwrap()
        .unwrap();
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task }
                if task.id == overwrite_task.id && task.status == Status::Waiting(Ask::Duplicate)
        )
    });
    service
        .choose(
            overwrite_task.id,
            Answer::Duplicate(DuplicateChoice::Overwrite),
        )
        .unwrap();
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task } if task.id == overwrite_task.id && task.status == Status::Done
        )
    });
    assert_eq!(std::fs::read(&orig_path).unwrap(), b"version-2-payload");
}

#[test]
fn done_with_missing_file_forgets_shell_and_redownloads_to_original_path() {
    let rt = Runtime::new().unwrap();
    let dir = CleanupDir(scratch_dir("done-missing"));
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let server = FileServer::new(b"fresh-download-body".to_vec());
    let base = rt.block_on(start_server(server));
    let (service, mut events) = new_service(&dir);

    let original = rt
        .block_on(service.add(
            Intake {
                url: base.join("missing.bin").unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: out_dir.clone(),
            },
            10,
        ))
        .unwrap()
        .unwrap();
    wait_until(
        &rt,
        &mut events,
        Duration::from_secs(10),
        |e| matches!(e, Event::Changed { task } if task.id == original.id && task.status == Status::Done),
    );
    let orig_path = out_dir.join("missing.bin");
    std::fs::remove_file(&orig_path).unwrap();

    let redownloaded = rt
        .block_on(service.redownload(original.id, 20))
        .unwrap()
        .unwrap();
    assert!(matches!(
        service.task(original.id),
        Err(Error::NotFound(id)) if id == original.id
    ));
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task } if task.id == redownloaded.id && task.status == Status::Done
        )
    });
    assert_eq!(std::fs::read(&orig_path).unwrap(), b"fresh-download-body");
}

#[test]
fn failed_task_discards_old_and_inherits_ephemeral_headers_without_persisting() {
    let rt = Runtime::new().unwrap();
    let dir = CleanupDir(scratch_dir("failed-incognito"));
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let server = FileServer::new(b"secret-protected-data".to_vec());
    server.require_cookie(Some("sid=secret123"));
    let base = rt.block_on(start_server(server.clone()));
    let (service, mut events) = new_service(&dir);

    // 先正常探测定稿并暂停/失败：先让探测成功，再切 500 制造已定稿 File 任务的 Failed 状态
    // 开启 confirm_before_start 可精确在定稿后触发失败
    service.set_confirm_before_start(true).unwrap();
    let task = rt
        .block_on(service.add_from_browser(
            solen_app::BrowserSubmission {
                browser: solen_app::BrowserKind::Chrome,
                url: base.join("private.bin").unwrap(),
                headers: vec![
                    ("Cookie".to_owned(), "sid=secret123".to_owned()),
                    ("X-Trace".to_owned(), "keep-me".to_owned()),
                ],
                cookies: Vec::new(),
                folder: out_dir.clone(),
                source_page: Some(Url::parse("https://portal.example/item").unwrap()),
                filename: Some("private.bin".to_owned()),
                incognito: true,
                auto_categorize: false,
            },
            10,
        ))
        .unwrap()
        .unwrap();
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task: t } if t.id == task.id && t.status == Status::Waiting(Ask::Confirm)
        )
    });
    // 切换 410 让下载阶段立即失败（保持已定稿的 Kind::File）
    server.set_status(StatusCode::GONE);
    service
        .choose(
            task.id,
            Answer::File {
                folder: out_dir.clone(),
            },
        )
        .unwrap();
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task: t } if t.id == task.id && matches!(t.status, Status::Failed(_))
        )
    });
    let failed_snapshot = service.task(task.id).unwrap();
    assert!(failed_snapshot.spec.file().is_some());
    assert!(service.is_ephemeral_task(task.id));
    assert!(
        !failed_snapshot
            .spec
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
    );

    // 恢复 200（仍强制要求 Cookie: sid=secret123），关闭开始前确认后执行重新下载
    server.set_status(StatusCode::OK);
    service.set_confirm_before_start(false).unwrap();
    let redownloaded = rt
        .block_on(service.redownload(task.id, 30))
        .unwrap()
        .unwrap();
    assert!(matches!(
        service.task(task.id),
        Err(Error::NotFound(id)) if id == task.id
    ));
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task: t } if t.id == redownloaded.id && t.status == Status::Done
        )
    });
    let finished = service.task(redownloaded.id).unwrap();
    // 完成后内存敏感头自动清除，且持久化存储中始终不含 Cookie
    assert!(!service.is_ephemeral_task(redownloaded.id));
    assert!(
        !finished
            .spec
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("cookie")),
        "无痕敏感头绝不可明文落库"
    );
    assert!(
        finished
            .spec
            .headers
            .iter()
            .any(|(k, v)| k == "X-Trace" && v == "keep-me")
    );
    assert_eq!(
        finished.spec.openable_source_page().map(Url::as_str),
        Some("https://portal.example/item")
    );
    assert_eq!(
        std::fs::read(out_dir.join("private.bin")).unwrap(),
        b"secret-protected-data"
    );
}

#[test]
fn missing_local_torrent_file_falls_back_to_magnet_on_redownload() {
    let rt = Runtime::new().unwrap();
    let dir = CleanupDir(scratch_dir("torrent-fallback"));
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let torrent_path = dir.join("sample.torrent");
    std::fs::write(&torrent_path, minimal_torrent_bytes("demo file.bin")).unwrap();
    let file_url = Url::from_file_path(&torrent_path).unwrap();

    let (service, mut events) = new_service(&dir);
    let added = rt
        .block_on(service.add(
            Intake {
                url: file_url,
                headers: Vec::new(),
                post_body: None,
                folder: out_dir.clone(),
            },
            10,
        ))
        .unwrap()
        .unwrap();
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task }
                if task.id == added.id && task.spec.torrent().is_some()
        )
    });
    service.pause(added.id);
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task } if task.id == added.id && task.status == Status::Paused
        )
    });
    let paused = service.task(added.id).unwrap();
    let info_hash = paused.spec.torrent().unwrap().info_hash.clone();

    // 损坏本地 .torrent 文件后重下：在清理旧任务前校验失败并自动回退为标准 magnet:?xt=urn:btih:<info_hash>&dn=...
    std::fs::write(&torrent_path, b"corrupted-not-bencode").unwrap();
    let redownloaded = rt
        .block_on(service.redownload(added.id, 20))
        .unwrap()
        .unwrap();
    assert_ne!(redownloaded.id, added.id);
    assert!(
        redownloaded
            .spec
            .url
            .as_str()
            .starts_with(&format!("magnet:?xt=urn:btih:{info_hash}")),
        "实际 URL: {}",
        redownloaded.spec.url
    );
    assert!(redownloaded.spec.url.as_str().contains("&dn="));
    service.pause(redownloaded.id);
}

#[test]
fn redownload_rejects_pending_and_not_found_tasks() {
    let rt = Runtime::new().unwrap();
    let dir = CleanupDir(scratch_dir("reject-invalid"));
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let server = FileServer::new(b"hello".to_vec());
    let base = rt.block_on(start_server(server));
    let (service, mut events) = new_service(&dir);
    service.set_confirm_before_start(true).unwrap();

    let pending = rt
        .block_on(service.add(
            Intake {
                url: base.join("pending.bin").unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: out_dir,
            },
            10,
        ))
        .unwrap()
        .unwrap();
    wait_until(&rt, &mut events, Duration::from_secs(10), |e| {
        matches!(
            e,
            Event::Changed { task }
                if task.id == pending.id && task.status == Status::Waiting(Ask::Confirm)
        )
    });

    assert!(matches!(
        rt.block_on(service.redownload(pending.id, 20)).unwrap(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        rt.block_on(service.redownload(TaskId(999_999), 20))
            .unwrap(),
        Err(Error::NotFound(TaskId(999_999)))
    ));
}
