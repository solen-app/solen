//! 队列调度、限速、按类型分目录、重名策略与完成后校验的端到端集成测试。

use std::collections::HashMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::Url;
use solen_app::{
    Answer, Ask, ChecksumAlgorithm, ChecksumMatch, ChecksumMode, DuplicateChoice, DuplicatePolicy,
    Event, Offer, PluginConfig, Service, Stage, Status, Store, Task, TorrentNetwork,
    compare_checksum,
};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Notify,
}

impl Gate {
    async fn pass(&self) {
        loop {
            let notified = self.opened.notified();
            if *self.open.lock().unwrap() {
                return;
            }
            notified.await;
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_waiters();
    }
}

#[derive(Clone)]
struct ServerState {
    bodies: Arc<HashMap<String, Vec<u8>>>,
    gates: Arc<HashMap<String, Arc<Gate>>>,
    hits: Arc<Mutex<HashMap<String, usize>>>,
}

async fn handle_req(
    State(state): State<ServerState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let path = uri.path().trim_start_matches('/');
    let Some(body) = state.bodies.get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if method == Method::HEAD {
        return (
            [
                (header::CONTENT_LENGTH, body.len().to_string()),
                (header::ACCEPT_RANGES, "bytes".to_owned()),
            ],
            Vec::<u8>::new(),
        )
            .into_response();
    }
    let count = {
        let mut hits = state.hits.lock().unwrap();
        let entry = hits.entry(path.to_owned()).or_insert(0);
        *entry += 1;
        *entry
    };
    // 放行 identify 探测请求（首次 GET 或 0-0 探测），只阻塞实际下载请求
    let is_probe = count == 1 || headers.get(header::RANGE).is_some_and(|v| v == "bytes=0-0");
    if !is_probe && let Some(gate) = state.gates.get(path) {
        gate.pass().await;
    }
    (
        [
            (header::CONTENT_LENGTH, body.len().to_string()),
            (header::ACCEPT_RANGES, "bytes".to_owned()),
        ],
        body.clone(),
    )
        .into_response()
}

struct TestServer {
    base: Url,
    gates: HashMap<String, Arc<Gate>>,
}

impl TestServer {
    async fn start(entries: Vec<(&str, Vec<u8>, bool)>) -> Self {
        let mut bodies = HashMap::new();
        let mut gates = HashMap::new();
        for (name, data, gated) in entries {
            bodies.insert(name.to_owned(), data);
            if gated {
                gates.insert(name.to_owned(), Arc::new(Gate::default()));
            }
        }
        let state = ServerState {
            bodies: Arc::new(bodies),
            gates: Arc::new(gates.clone()),
            hits: Arc::new(Mutex::new(HashMap::new())),
        };
        let app = axum::Router::new().fallback(handle_req).with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base: Url::parse(&format!("http://{addr}/")).unwrap(),
            gates,
        }
    }

    fn url(&self, path: &str) -> Url {
        self.base.join(path).unwrap()
    }

    fn open(&self, path: &str) {
        self.gates[path].open();
    }
}

fn scratch(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "solen-queue-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn new_service(dir: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    let store = Store::open(&dir.join("store.sqlite")).unwrap();
    Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap()
}

async fn wait_for<T>(
    events: &mut mpsc::UnboundedReceiver<Event>,
    mut check: impl FnMut(&Event) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            if let Some(found) = check(&event) {
                return found;
            }
        }
        panic!("事件通道意外关闭");
    })
    .await
    .expect("等待事件超时")
}

fn paste_one(rt: &Runtime, service: &Service, url: &Url, folder: &Path) -> Task {
    let results = rt
        .block_on(service.paste(url.as_str(), folder, 100))
        .unwrap();
    results.into_iter().next().unwrap().unwrap()
}

/// 并发上限为 1：第 1 个任务运行，第 2、3 个进入排队；调序、立即开始绕过上限、释放名额自动唤醒按新顺序接棒。
#[test]
fn queue_concurrency_reorder_start_now_and_auto_drain() {
    let rt = Runtime::new().unwrap();
    let dir = scratch("concurrency");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let (service, mut events) = new_service(&dir);
    service.set_max_concurrent(1).unwrap();
    service.set_checksum(ChecksumMode::Off).unwrap();

    let server = rt.block_on(TestServer::start(vec![
        ("a.bin", vec![b'a'; 4096], true),
        ("b.bin", vec![b'b'; 4096], true),
        ("c.bin", vec![b'c'; 4096], true),
    ]));

    let t1 = paste_one(&rt, &service, &server.url("a.bin"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Changed { task } if task.id == t1.id && task.status == Status::Running => Some(()),
        _ => None,
    }));

    let t2 = paste_one(&rt, &service, &server.url("b.bin"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Changed { task } if task.id == t2.id && task.status == Status::Queued => Some(()),
        _ => None,
    }));
    let t3 = paste_one(&rt, &service, &server.url("c.bin"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Changed { task } if task.id == t3.id && task.status == Status::Queued => Some(()),
        _ => None,
    }));

    // 将 t3 移到最前，顺序变为 [t3, t2]
    service.move_to_front(&[t3.id]).unwrap();
    let t2_after = service.task(t2.id).unwrap();
    let t3_after = service.task(t3.id).unwrap();
    assert!(t3_after.queue_pos < t2_after.queue_pos);

    // 暂停 t2 后继续，回到排队且保留原序（仍在 t3 之后）
    service.pause(t2.id);
    assert_eq!(service.task(t2.id).unwrap().status, Status::Paused);
    service.resume(t2.id).unwrap();
    assert_eq!(service.task(t2.id).unwrap().status, Status::Queued);
    assert!(service.task(t3.id).unwrap().queue_pos < service.task(t2.id).unwrap().queue_pos);

    // 对 t2 点「立即开始」：绕过上限直接跑，t3 仍在排队
    let started = service.start_now(t2.id).unwrap();
    assert_eq!(started.status, Status::Running);
    assert_eq!(service.task(t3.id).unwrap().status, Status::Queued);

    // 放行 t2 完成：因为 t2 不占名额，t1 还在占着唯一名额，t3 仍应保持排队
    server.open("b.bin");
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t2.id => Some(()),
        _ => None,
    }));
    assert_eq!(service.task(t3.id).unwrap().status, Status::Queued);

    // 放行 t1 与 t3：t1 完成后释放名额，t3 自动唤醒并完成
    server.open("a.bin");
    server.open("c.bin");
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t3.id => Some(()),
        _ => None,
    }));
    assert_eq!(service.task(t1.id).unwrap().status, Status::Done);
    assert_eq!(service.task(t3.id).unwrap().status, Status::Done);

    // 校验 reorder / move_to_front 对不存在与已完成任务明确报错
    assert!(matches!(
        service.move_in_queue(solen_app::TaskId(999_999), None),
        Err(solen_app::Error::NotFound(_))
    ));
    assert!(matches!(
        service.move_in_queue(t1.id, None),
        Err(solen_app::Error::InvalidInput(_))
    ));
    assert!(matches!(
        service.move_to_front(&[solen_app::TaskId(999_999)]),
        Err(solen_app::Error::NotFound(_))
    ));
    assert!(matches!(
        service.move_to_front(&[t1.id]),
        Err(solen_app::Error::InvalidInput(_))
    ));
    // 校验 start_now 拒绝非排队状态任务，且超 i64::MAX 限速被写入侧拒绝
    assert!(matches!(
        service.start_now(t1.id),
        Err(solen_app::Error::AlreadyDone(_))
    ));
    let over_i64 = NonZeroU64::new((i64::MAX as u64) + 1);
    assert!(matches!(
        service.set_download_limit(over_i64),
        Err(solen_app::Error::InvalidInput(_))
    ));
    assert!(matches!(
        service.set_task_speed_limit(t1.id, over_i64),
        Err(solen_app::Error::InvalidInput(_))
    ));

    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 按类型分目录、重名询问（另存为 / 覆盖 / 改名）、自动编号记原名与完成后 SHA-256 + MD5 校验。
#[test]
fn categorize_duplicate_policy_and_checksum() {
    let rt = Runtime::new().unwrap();
    let dir = scratch("files");
    let out = dir.join("downloads");
    std::fs::create_dir_all(&out).unwrap();
    let (service, mut events) = new_service(&dir);
    service.set_categorize(true).unwrap();
    service.set_checksum(ChecksumMode::Sha256AndMd5).unwrap();
    service
        .set_on_duplicate(DuplicatePolicy::AutoNumber)
        .unwrap();

    let payload = b"solen-checksum-payload-0.7.0".repeat(200);
    let server = rt.block_on(TestServer::start(vec![(
        "guide.pdf",
        payload.clone(),
        false,
    )]));

    // 1) 第一次下载：归入文档子目录，完成后自动算出 SHA-256 与 MD5
    let t1 = paste_one(&rt, &service, &server.url("guide.pdf"), &out);
    let done1 = rt.block_on(wait_for(&mut events, |e| match e {
        Event::Changed { task }
            if task.id == t1.id
                && task.status == Status::Done
                && task.checksums.sha256.is_some()
                && task.checksums.md5.is_some() =>
        {
            Some(task.clone())
        }
        _ => None,
    }));
    let doc_path = done1.spec.outputs()[0].to_path_buf();
    assert_ne!(doc_path.parent().unwrap(), out.as_path());
    assert!(doc_path.is_file());
    assert!(done1.renamed_from.is_none());
    let sha = done1.checksums.sha256.clone().unwrap();
    assert_eq!(
        compare_checksum(&done1.checksums, &sha),
        ChecksumMatch::Matched(ChecksumAlgorithm::Sha256)
    );

    // 2) 第二次下载（AutoNumber）：自动编号为 `guide 2.pdf` 且记下 `renamed_from`
    let t2 = paste_one(&rt, &service, &server.url("guide.pdf"), &out);
    let done2 = rt.block_on(wait_for(&mut events, |e| match e {
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t2.id => Some(service.task(*id).unwrap()),
        _ => None,
    }));
    assert_eq!(done2.spec.title, "guide 2.pdf");
    assert_eq!(done2.renamed_from.as_deref(), Some("guide.pdf"));

    // 3) 切换为重名询问（Ask）：下载同名文件应停在 Waiting(Ask::Duplicate)
    service.set_on_duplicate(DuplicatePolicy::Ask).unwrap();
    let t3 = paste_one(&rt, &service, &server.url("guide.pdf"), &out);
    let dup_offer = rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t3.id => match stage.as_ref() {
            Stage::Asking(Offer::Duplicate(offer)) => Some(offer.clone()),
            _ => None,
        },
        _ => None,
    }));
    assert_eq!(
        service.task(t3.id).unwrap().status,
        Status::Waiting(Ask::Duplicate)
    );
    assert_eq!(dup_offer.name, "guide.pdf");
    assert_eq!(dup_offer.suggested, "guide 3.pdf");
    assert!(dup_offer.can_overwrite);

    // 选择改名
    service
        .choose(
            t3.id,
            Answer::Duplicate(DuplicateChoice::Rename("custom.pdf".to_owned())),
        )
        .unwrap();
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t3.id => Some(()),
        _ => None,
    }));
    assert_eq!(service.task(t3.id).unwrap().spec.title, "custom.pdf");

    // 再下一次选择覆盖
    let t4 = paste_one(&rt, &service, &server.url("guide.pdf"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t4.id && matches!(stage.as_ref(), Stage::Asking(Offer::Duplicate(_))) => {
            Some(())
        }
        _ => None,
    }));
    service
        .choose(t4.id, Answer::Duplicate(DuplicateChoice::Overwrite))
        .unwrap();
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t4.id => Some(()),
        _ => None,
    }));
    let done4 = service.task(t4.id).unwrap();
    assert_eq!(done4.spec.title, "guide.pdf");
    assert!(done4.overwrite);

    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 回归 APP-01：开启「全部先确认」且「重名时 = 自动编号」时，确认页预览检测到重名后点击开始下载，
/// 必须直接按自动编号保存并开始下载，绝不二次停入 `Waiting(Ask::Duplicate)`；而「询问」模式下传入
/// 建议名可直接开始、保留冲突原名才停入 `Waiting(Ask::Duplicate)`。
#[test]
fn confirm_start_with_auto_number_never_stops_at_duplicate_ask() {
    let rt = Runtime::new().unwrap();
    let dir = scratch("app01-confirm-autonum");
    let out = dir.join("downloads");
    std::fs::create_dir_all(&out).unwrap();
    let (service, mut events) = new_service(&dir);
    service.set_confirm_before_start(true).unwrap();
    service
        .set_on_duplicate(DuplicatePolicy::AutoNumber)
        .unwrap();

    let payload = b"solen-app01-regression-payload".repeat(128);
    let server = rt.block_on(TestServer::start(vec![(
        "clip.mp4",
        payload.clone(),
        false,
    )]));

    // 预置同名文件模拟已下载过一次
    std::fs::write(out.join("clip.mp4"), b"existing-first-download").unwrap();

    // 1) AutoNumber + 确认页：预览报冲突并给建议路径 `clip 2.mp4`
    let t1 = paste_one(&rt, &service, &server.url("clip.mp4"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t1.id && matches!(stage.as_ref(), Stage::Asking(Offer::Confirm(_))) => Some(()),
        _ => None,
    }));
    let answer = Answer::File {
        folder: out.clone(),
    };
    let preview = service.preview_output(t1.id, &answer, None).unwrap();
    assert!(preview.conflict);
    assert_eq!(preview.path, out.join("clip 2.mp4"));

    // 点击开始下载（不传覆盖名）：绝不进入 Ask::Duplicate，直接下载完成为 `clip 2.mp4`
    service.choose(t1.id, answer.clone()).unwrap();
    let done1 = rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t1.id && matches!(stage.as_ref(), Stage::Asking(Offer::Duplicate(_))) => {
            panic!("AutoNumber 策略下确认页点开始下载不应再次停在 Ask::Duplicate");
        }
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t1.id => Some(service.task(*id).unwrap()),
        _ => None,
    }));
    assert_eq!(done1.spec.title, "clip 2.mp4");
    assert_eq!(done1.renamed_from.as_deref(), Some("clip.mp4"));
    assert!(out.join("clip 2.mp4").is_file());

    // 2) Ask 策略下：若在确认页点「改用建议名」（传入 `clip 3`）提交，直接开始不二次询问；
    //    若保留冲突原名提交，则按 Ask 策略进入 Waiting(Ask::Duplicate)。
    service.set_on_duplicate(DuplicatePolicy::Ask).unwrap();
    let t2 = paste_one(&rt, &service, &server.url("clip.mp4"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t2.id && matches!(stage.as_ref(), Stage::Asking(Offer::Confirm(_))) => Some(()),
        _ => None,
    }));
    service
        .choose_named(t2.id, answer.clone(), "clip 3".to_owned())
        .unwrap();
    let done2 = rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t2.id && matches!(stage.as_ref(), Stage::Asking(Offer::Duplicate(_))) => {
            panic!("确认页已改用不冲突的建议名时不应停在 Ask::Duplicate");
        }
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == t2.id => Some(service.task(*id).unwrap()),
        _ => None,
    }));
    assert_eq!(done2.spec.title, "clip 3.mp4");
    assert!(out.join("clip 3.mp4").is_file());

    // 3) Ask 策略下：保留冲突原名直接提交，必须停入 Waiting(Ask::Duplicate) 询问用户
    let t3 = paste_one(&rt, &service, &server.url("clip.mp4"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t3.id && matches!(stage.as_ref(), Stage::Asking(Offer::Confirm(_))) => Some(()),
        _ => None,
    }));
    service.choose(t3.id, answer).unwrap();
    let dup = rt.block_on(wait_for(&mut events, |e| match e {
        Event::Stage {
            id,
            stage: Some(stage),
        } if *id == t3.id => match stage.as_ref() {
            Stage::Asking(Offer::Duplicate(offer)) => Some(offer.clone()),
            _ => None,
        },
        _ => None,
    }));
    assert_eq!(
        service.task(t3.id).unwrap().status,
        Status::Waiting(Ask::Duplicate)
    );
    assert_eq!(dup.name, "clip.mp4");
    assert_eq!(dup.suggested, "clip 4.mp4");

    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 全局下载限速生效验证。
#[test]
fn global_download_limit_throttles_file_transfer() {
    let rt = Runtime::new().unwrap();
    let dir = scratch("speed");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let (service, mut events) = new_service(&dir);
    service.set_checksum(ChecksumMode::Off).unwrap();
    // 限速 128 KB/s，下 96 KB 至少需要约 500ms
    service
        .set_download_limit(NonZeroU64::new(128 * 1024))
        .unwrap();

    let server = rt.block_on(TestServer::start(vec![(
        "blob.bin",
        vec![0x5a; 96 * 1024],
        false,
    )]));

    let started = Instant::now();
    let task = paste_one(&rt, &service, &server.url("blob.bin"), &out);
    rt.block_on(wait_for(&mut events, |e| match e {
        Event::Ended {
            id,
            status: Status::Done,
            ..
        } if *id == task.id => Some(()),
        _ => None,
    }));
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(450),
        "全局限速 128 KB/s 下 96 KB 用时过短：{elapsed:?}"
    );

    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}
