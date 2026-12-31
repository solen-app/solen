//! 任务服务的端到端测试：真实的 SQLite 文件、测试内的本地 HLS 与文件服务（分片取自 tests/fixtures/media/ts_a）。
//! 任务都经粘贴建（[`Handle::paste`]），要选的经 [`Handle::choose`] 选。服务自带 tokio 运行时，在测试自己的运行时
//! 外面建、外面丢弃；等事件与本地服务在测试的运行时里。

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::hls::{Preference, RenditionChoice, Renditions};
use hs_m3u8_core::{Saved, Url};
use solen_app::{
    Answer, Ask, Error, Event, FailureKind, Kind, Offer, OutputKind, OutputSpec, Recognized,
    Service, Stage, Status, Step, Store, Task, TaskId,
};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};

const PLAYLIST: &str =
    "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n";

/// 本地 HLS 与文件服务：index.m3u8 与 ts_a 的两个分片，两档都指向它的主播放列表 master.m3u8，一个文件 report.pdf
/// （[`FILE`] 字节，不支持范围请求），一个网页 page；`gate` 打开前 seg1.ts 与 gated.m3u8（内容同 index.m3u8）的请求挂着
/// 不回。changing.bin 第一次请求回 [`FILE`] 字节，之后少回一个字节。
struct Server {
    base: Url,
    gate: Arc<Gate>,
}

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Notify,
}

impl Gate {
    async fn pass(&self) {
        loop {
            let opened = self.opened.notified();
            if *self.open.lock().unwrap() {
                return;
            }
            opened.await;
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_waiters();
    }
}

#[derive(Clone)]
struct Files {
    bodies: Arc<HashMap<String, Vec<u8>>>,
    gate: Arc<Gate>,
    /// changing.bin 被请求了几次
    changing: Arc<AtomicUsize>,
}

async fn serve(State(files): State<Files>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if matches!(path, "seg1.ts" | "gated.m3u8") {
        files.gate.pass().await;
    }
    match path {
        "page" => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<html><body>没有视频</body></html>",
        )
            .into_response(),
        "live-gap.m3u8" if !*files.gate.open.lock().unwrap() => {
            LIVE_START.as_bytes().into_response()
        }
        "long-name" => (
            [(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}.mp3\"", "a".repeat(200)),
            )],
            file_body(),
        )
            .into_response(),
        "changing.bin" => {
            let mut body = file_body();
            if files.changing.fetch_add(1, Ordering::SeqCst) > 0 {
                body.pop();
            }
            body.into_response()
        }
        _ => match files.bodies.get(path) {
            Some(body) => body.clone().into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

const MASTER: &str = "#EXTM3U\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\"\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"Chinese\",LANGUAGE=\"zh\"\n\
    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,AUDIO=\"a\"\nindex.m3u8?low\n\
    #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,AUDIO=\"b\"\nindex.m3u8\n";

const LIVE_START: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n";

const BILINGUAL: &str = "#EXTM3U\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES,URI=\"index.m3u8?en\"\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Chinese\",LANGUAGE=\"zh\",URI=\"index.m3u8?zh\"\n\
    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,AUDIO=\"a\"\nindex.m3u8\n";

impl Server {
    async fn start(gate_open: bool) -> Server {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a");
        let bodies = HashMap::from([
            ("index.m3u8".to_owned(), PLAYLIST.as_bytes().to_vec()),
            ("gated.m3u8".to_owned(), PLAYLIST.as_bytes().to_vec()),
            ("master.m3u8".to_owned(), MASTER.as_bytes().to_vec()),
            ("bilingual.m3u8".to_owned(), BILINGUAL.as_bytes().to_vec()),
            (
                "live-gap.m3u8".to_owned(),
                format!("{LIVE_START}#EXT-X-GAP\n#EXTINF:1,\nmissing.ts\n").into_bytes(),
            ),
            (
                "seg0.ts".to_owned(),
                std::fs::read(fixtures.join("seg0.ts")).unwrap(),
            ),
            (
                "seg1.ts".to_owned(),
                std::fs::read(fixtures.join("seg1.ts")).unwrap(),
            ),
            ("report.pdf".to_owned(), file_body()),
        ]);
        let gate = Arc::new(Gate::default());
        if gate_open {
            gate.open();
        }
        let files = Files {
            bodies: Arc::new(bodies),
            gate: gate.clone(),
            changing: Arc::default(),
        };
        let app = axum::Router::new().fallback(serve).with_state(files);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Server { base, gate }
    }
}

/// report.pdf 的字节数。
const FILE: usize = 300_007;

/// report.pdf 的内容。
fn file_body() -> Vec<u8> {
    (0..FILE as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

/// 每个测试独立的空目录。
fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// HLS 任务 `task` 的输出。
fn output(task: &Task) -> OutputSpec {
    task.spec.hls().expect("测试只建 HLS 任务").output.clone()
}

/// 粘贴 `text`、存到 `folder`，返回建出的那一个任务（准备中）。
fn paste(rt: &Runtime, service: &Service, text: &str, folder: &Path) -> Task {
    let mut pasted = rt.block_on(service.paste(text, folder, 1)).unwrap();
    match pasted.pop() {
        Some(Ok(task)) if pasted.is_empty() => task,
        other => panic!("应建出一个任务：{other:?}（另有 {} 行）", pasted.len()),
    }
}

/// 等到任务 `id` 定下、开始下载，返回定下后的任务。
async fn settled(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Task {
    loop {
        match events.recv().await.expect("服务还在，事件通道不会关闭") {
            Event::Changed { task } if task.id == id && task.spec.pending().is_none() => {
                return *task;
            }
            Event::Ended { id: at, status, .. } if at == id => panic!("没定下就停了：{status:?}"),
            _ => {}
        }
    }
}

/// 等到任务 `id` 停下等用户，返回给出的可选项。
async fn asked(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Offer {
    loop {
        match events.recv().await.expect("服务还在，事件通道不会关闭") {
            Event::Stage { id: at, stage } if at == id => {
                if let Some(Stage::Asking(offer)) = stage.map(|stage| *stage) {
                    return offer;
                }
            }
            Event::Ended {
                id: at,
                status: status @ (Status::Failed(_) | Status::Paused),
                ..
            } if at == id => panic!("没等到可选项就停了：{status:?}"),
            _ => {}
        }
    }
}

/// 粘贴 `url`、存到 `folder`，等它定下、开始下载（没有要选的），返回定下后的任务。
fn start(rt: &Runtime, service: &Service, url: &Url, folder: &Path) -> Task {
    let mut events = service.subscribe();
    let id = paste(rt, service, url.as_str(), folder).id;
    rt.block_on(settled(&mut events, id))
}

fn service(store: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        // 网页视频不在这里测：不给组件
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

/// 等到任务 `id` 停下（停下等用户的不算），返回它的状态与没写进存储的原因；中途的进度事件交给 `on_progress`。
async fn stopped(
    events: &mut mpsc::UnboundedReceiver<Event>,
    id: TaskId,
    mut on_progress: impl FnMut(&hs_m3u8_core::Progress),
) -> (Status, Option<String>) {
    loop {
        match events.recv().await.expect("服务还在，事件通道不会关闭") {
            Event::Progress { id: at, progress } if at == id => on_progress(&progress),
            Event::Ended {
                id: at,
                status,
                unsaved,
                ..
            } if at == id && !matches!(status, Status::Waiting(_)) => return (status, unsaved),
            _ => {}
        }
    }
}

/// 等到任务 `id` 停下等用户、状态写进存储，返回它的状态。
async fn stopped_waiting(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Status {
    loop {
        if let Event::Ended {
            id: at,
            status,
            unsaved,
            ..
        } = events.recv().await.expect("服务还在，事件通道不会关闭")
            && at == id
        {
            assert!(unsaved.is_none(), "没写进存储：{unsaved:?}");
            return status;
        }
    }
}

/// 等到任务 `id` 停下、状态写进存储，返回它的状态；中途的进度事件交给 `on_progress`。
async fn ended(
    events: &mut mpsc::UnboundedReceiver<Event>,
    id: TaskId,
    on_progress: impl FnMut(&hs_m3u8_core::Progress),
) -> Status {
    match stopped(events, id, on_progress).await {
        (status, None) => status,
        (_, Some(error)) => panic!("没写进存储：{error}"),
    }
}

/// 等到任务 `id` 下完第一个分片。
async fn first_segment(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) {
    loop {
        if let Some(Event::Progress { id: at, progress }) = events.recv().await
            && at == id
            && progress.segments.done == 1
        {
            return;
        }
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// 新建即开始，下完写出 MP4（标题与主名取自地址）、删掉任务目录，存储里记为已完成；从列表移除只删记录，输出留着。
#[test]
fn a_task_downloads_and_is_recorded_as_done() {
    let dir = test_dir("done");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));

    let task = start(
        &rt,
        &service,
        &server.base.join("index.m3u8").unwrap(),
        &folder,
    );
    assert_eq!(task.spec.title, "index");
    assert_eq!(output(&task), OutputSpec::Mp4(folder.join("index.mp4")));
    let status = rt.block_on(ended(&mut events, task.id, |_| {}));

    assert_eq!(status, Status::Done);
    assert!(folder.join("index.mp4").is_file());
    assert!(!folder.join("index.hsdl").exists());
    let done = service.tasks().unwrap().remove(0);
    assert_eq!(done.status, Status::Done);
    let result = done.result.expect("完成时记下写出的结果");
    assert!(result.bytes > 0 && result.duration.is_some(), "{result:?}");
    assert!(!result.segment_bytes);
    assert_eq!(
        result.bytes,
        folder.join("index.mp4").metadata().unwrap().len()
    );
    assert_eq!(done.total, Some(2));
    assert!(done.finished_at.is_some() && !done.active.is_zero());
    assert!(matches!(
        service.resume(task.id),
        Err(Error::AlreadyDone(_))
    ));
    assert!(matches!(
        service.set_headers(task.id, Vec::new()),
        Err(Error::AlreadyDone(_))
    ));
    rt.block_on(service.forget(task.id)).unwrap().unwrap();
    assert!(service.tasks().unwrap().is_empty());
    assert!(folder.join("index.mp4").is_file());
}

/// 第一个分片下完后暂停：停下为暂停、任务目录保留、总片数记下，查看任务目录得到已下的 1 片；关掉应用重开后改请求头、
/// 继续，只补下没完成的分片。
#[test]
fn a_paused_task_resumes_after_reopening() {
    let dir = test_dir("pause");
    let folder = dir.join("out");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let id = {
        let (service, mut events) = service(&store);
        let id = start(
            &rt,
            &service,
            &server.base.join("index.m3u8").unwrap(),
            &folder,
        )
        .id;
        let mut paused = false;
        let status = rt.block_on(ended(&mut events, id, |progress| {
            if progress.segments.done == 1 && !paused {
                service.pause(id);
                paused = true;
            }
        }));
        assert_eq!(status, Status::Paused);
        assert!(folder.join("index.hsdl").is_dir());
        id
    };

    server.gate.open();
    let (service, mut events) = service(&store);
    let task = service.tasks().unwrap().remove(0);
    assert_eq!((task.status, task.total), (Status::Paused, Some(2)));
    // 没完成的任务不能只从列表移除，任务目录要一起放弃
    assert!(matches!(
        rt.block_on(service.forget(id)).unwrap(),
        Err(Error::NotFinished(_))
    ));
    let Saved::Hls(saved) = rt.block_on(service.inspect(id)).unwrap().unwrap().unwrap() else {
        panic!("HLS 任务的任务目录");
    };
    assert_eq!((saved.segments, saved.live), (1, false));
    // 停着时可以改请求头，不合要求的拒收
    let bad = vec![("Bad Name".to_owned(), "x".to_owned())];
    assert!(matches!(
        service.set_headers(id, bad),
        Err(Error::InvalidInput(_))
    ));
    let referer = vec![("Referer".to_owned(), "https://example.com/".to_owned())];
    service.set_headers(id, referer.clone()).unwrap();
    assert_eq!(service.tasks().unwrap()[0].spec.headers, referer);
    service.resume(id).unwrap();
    assert!(matches!(
        service.set_headers(id, Vec::new()),
        Err(Error::Running(_))
    ));
    let status = rt.block_on(ended(&mut events, id, |_| {}));

    assert_eq!(status, Status::Done);
    assert!(folder.join("index.mp4").is_file());
}

/// 同一地址新建两次：第二个任务的主名避开第一个任务占用的（第一个还没在磁盘上留下输出）。
#[test]
fn the_same_link_twice_gets_separate_outputs() {
    let dir = test_dir("twice");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, _events) = service(&dir.join("tasks.sqlite"));
    let url = server.base.join("index.m3u8").unwrap();

    let first = start(&rt, &service, &url, &folder);
    let second = start(&rt, &service, &url, &folder);

    assert_eq!(output(&first), OutputSpec::Mp4(folder.join("index.mp4")));
    assert_eq!(output(&second), OutputSpec::Mp4(folder.join("index 2.mp4")));
    assert_eq!(second.spec.title, "index 2");
    for id in [first.id, second.id] {
        rt.block_on(service.discard(id)).unwrap().unwrap();
    }
}

/// 运行中放弃：先停下，再删掉任务目录与存储里的记录；放弃做完之前不能继续、再放弃或移除。
#[test]
fn discarding_a_running_task_removes_it() {
    let dir = test_dir("discard");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let id = start(
        &rt,
        &service,
        &server.base.join("index.m3u8").unwrap(),
        &folder,
    )
    .id;
    rt.block_on(first_segment(&mut events, id));

    let discarding = service.discard(id);
    // 放弃很快：机器忙时下面这几步之前它可能已经做完、任务已不在（不在也是拒绝）
    let refused = |result: Result<(), Error>| {
        matches!(
            result,
            Err(Error::Discarding(_) | Error::Running(_) | Error::NotFound(_))
        )
    };
    assert!(refused(service.resume(id).map(|_| ())));
    assert!(refused(rt.block_on(service.forget(id)).unwrap()));
    assert!(matches!(
        rt.block_on(service.discard(id)).unwrap(),
        Err(Error::Discarding(_) | Error::NotFound(_))
    ));
    let leftovers = rt.block_on(discarding).unwrap().unwrap();

    assert_eq!(leftovers, []);
    assert!(!folder.join("index.hsdl").exists());
    assert!(service.tasks().unwrap().is_empty());
}

/// 保存目录不是绝对路径的拒收，什么也不存；不是链接的一行不收，别的行照建。建了任务的事件在它的其他事件之前。
#[test]
fn lines_that_cannot_become_tasks_are_refused_one_by_one() {
    let dir = test_dir("relative");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, _events) = service(&dir.join("tasks.sqlite"));
    let url = server.base.join("index.m3u8").unwrap();
    let refused = rt
        .block_on(service.paste(url.as_str(), Path::new("out"), 1))
        .unwrap();
    assert!(
        matches!(refused.as_slice(), [Err(rejected)] if matches!(*rejected.reason, Error::RelativeFolder(_))),
        "{refused:?}"
    );
    assert!(service.tasks().unwrap().is_empty());

    let mut events = service.subscribe();
    let pasted = rt
        .block_on(service.paste(&format!("这不是链接\n{url}\n"), &dir.join("out"), 1))
        .unwrap();
    let [Err(rejected), Ok(task)] = pasted.as_slice() else {
        panic!("{pasted:?}");
    };
    assert_eq!(rejected.text, "这不是链接");
    assert_eq!(
        (task.status.clone(), task.spec.title.as_str()),
        (Status::Preparing, "index")
    );
    assert_eq!(
        task.spec.pending().map(|pending| pending.folder.clone()),
        Some(dir.join("out"))
    );
    let first = rt.block_on(events.recv()).unwrap();
    assert!(
        matches!(&first, Event::Added { task: added } if added.id == task.id),
        "{first:?}"
    );
    rt.block_on(settled(&mut events, task.id));
    rt.block_on(service.discard(task.id)).unwrap().unwrap();
}

/// 任务停下时存储被别的连接占着：结束状态没写进去，事件里带着原因，服务记着它、列任务时按它返回；存储放开后关闭服务
/// 时补写进去，重开后是已完成。
#[test]
fn an_ending_that_cannot_be_saved_is_saved_later() {
    let dir = test_dir("unsaved");
    let folder = dir.join("out");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let id = {
        let (service, mut events) = service(&store);
        let id = start(
            &rt,
            &service,
            &server.base.join("index.m3u8").unwrap(),
            &folder,
        )
        .id;
        rt.block_on(first_segment(&mut events, id));
        let mut other = rusqlite::Connection::open(&store).unwrap();
        let holding = other
            .transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
            .unwrap();
        server.gate.open();
        let (status, unsaved) = rt.block_on(stopped(&mut events, id, |_| {}));
        assert_eq!(status, Status::Done);
        assert!(unsaved.is_some());
        drop(holding);
        let task = service.tasks().unwrap().remove(0);
        assert_eq!(task.status, Status::Done);
        assert!(task.result.is_some());
        id
    };
    let (service, _events) = service(&store);
    let task = service.tasks().unwrap().remove(0);
    assert_eq!((task.id, task.status), (id, Status::Done));
    assert!(task.result.is_some());
}

async fn wait_for_gap(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                Event::Progress { id: at, progress } if at == id && progress.segments.gap == 1 => {
                    return;
                }
                Event::Ended { id: at, status, .. } if at == id => {
                    panic!("未检测到缺片就已停止：{status:?}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("等待来源标记的缺片超时");
}

/// 录制中断后历史和结束状态一起补写，重开应用续录再只合并已录内容时仍保留同一条记录。
#[test]
fn recording_marks_survive_a_failed_commit_restart_and_write_only() {
    let dir = test_dir("recording-history");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (id, saved) = {
        let (service, mut events) = service(&store);
        let url = server.base.join("live-gap.m3u8").unwrap();
        let id = start(&rt, &service, &url, &dir.join("out")).id;
        rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                first_segment(&mut events, id),
            )
            .await
            .expect("等待直播首个分片超时");
            // 等到首片落盘后再让来源报告 GAP，保证两轮都在同一个已录位置检测到它。
            server.gate.open();
            wait_for_gap(&mut events, id).await;
        });
        let mut other = rusqlite::Connection::open(&store).unwrap();
        let holding = other
            .transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
            .unwrap();
        service.pause(id);
        let log = rt.block_on(async {
            loop {
                if let Event::Ended {
                    id: at,
                    status,
                    recording,
                    unsaved,
                    ..
                } = events.recv().await.unwrap()
                    && at == id
                {
                    assert_eq!(status, Status::Paused);
                    assert!(unsaved.is_some());
                    break recording.expect("数据库被锁时结束事件也应包含录制记录");
                }
            }
        });
        drop(holding);
        assert_eq!(service.task(id).unwrap().recording, log);
        let [mark] = log.marks() else {
            panic!("来源声明恰好一个分片缺失：{log:?}");
        };
        assert_eq!(mark.missing, 1);
        assert!(!mark.reconnected);
        service.flush().unwrap();
        (id, log)
    };
    {
        let (service, mut events) = service(&store);
        assert_eq!(service.task(id).unwrap().recording, saved);
        service.resume(id).unwrap();
        rt.block_on(wait_for_gap(&mut events, id));
        service.pause(id);
        assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Paused);
        assert_eq!(service.task(id).unwrap().recording, saved);
        service.write_recorded(id).unwrap();
        assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
    }
    let (service, _events) = service(&store);
    let task = service.task(id).unwrap();
    assert_eq!(task.status, Status::Done);
    assert_eq!(task.recording, saved);
}

/// 关闭服务：运行中的任务取消、停下、按暂停写进存储；之后不再开始任务。
#[test]
fn closing_pauses_running_tasks() {
    let dir = test_dir("close");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let url = server.base.join("index.m3u8").unwrap();
    let id = start(&rt, &service, &url, &folder).id;
    rt.block_on(first_segment(&mut events, id));

    service.close().unwrap();

    let task = service.tasks().unwrap().remove(0);
    assert_eq!(task.status, Status::Paused);
    assert!(folder.join("index.hsdl").is_dir());
    assert!(matches!(service.resume(id), Err(Error::Closed)));
    let refused = rt
        .block_on(service.paste(url.as_str(), &folder, 1))
        .unwrap();
    assert!(
        matches!(refused.as_slice(), [Err(rejected)] if matches!(*rejected.reason, Error::Closed)),
        "{refused:?}"
    );
}

/// 定下时提交被别的连接挡住（它持着读事务）：任务以失败停下、照旧没定下，已开始的下载取消、它建出的任务目录删掉；
/// 存储放开后继续，从头准备、下完。
#[test]
fn a_settling_that_cannot_commit_leaves_the_task_unsettled() {
    let dir = test_dir("settle-uncommitted");
    let folder = dir.join("out");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, mut events) = service(&store);
    // 探测挂在服务器上的时候占住存储
    let id = paste(
        &rt,
        &service,
        server.base.join("gated.m3u8").unwrap().as_str(),
        &folder,
    )
    .id;
    let mut other = rusqlite::Connection::open(&store).unwrap();
    let reading = other.transaction().unwrap();
    let count: i64 = reading
        .query_row("SELECT count(*) FROM task", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    server.gate.open();

    let (status, unsaved) = rt.block_on(stopped(&mut events, id, |_| {}));
    assert!(
        matches!(&status, Status::Failed(failure) if failure.kind == FailureKind::Other),
        "{status:?}"
    );
    // 失败的状态这时也写不进，记着待补写
    assert!(unsaved.is_some());
    drop(reading);
    let task = service.task(id).unwrap();
    assert_eq!(task.status, status);
    assert!(task.spec.pending().is_some() && task.work_dir.is_none());

    service.resume(id).unwrap();
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
    let done = service.task(id).unwrap();
    assert_eq!(output(&done), OutputSpec::Mp4(folder.join("gated.mp4")));
    // 没定下的那一次没留下任务目录
    let left: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["gated.mp4"]);
}

/// 任务目录里有不是本库写的文件时放弃删不干净：任务留在列表里、记为放弃没做完（不能继续）、报出留下的东西；拿走那个
/// 文件后再放弃即删掉。
#[test]
fn a_discard_that_leaves_the_work_dir_keeps_the_task() {
    let dir = test_dir("discard-left");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let id = start(
        &rt,
        &service,
        &server.base.join("index.m3u8").unwrap(),
        &folder,
    )
    .id;
    rt.block_on(first_segment(&mut events, id));
    service.pause(id);
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Paused);
    let foreign = folder.join("index.hsdl").join("notes.txt");
    std::fs::write(&foreign, b"mine").unwrap();

    let left = rt.block_on(service.discard(id)).unwrap();
    assert!(matches!(left, Err(Error::WorkDirLeft { .. })), "{left:?}");
    // 放弃没做完：任务留着、记为放弃没做完，不能继续
    assert_eq!(
        service.tasks().unwrap()[0].status,
        Status::DiscardUnfinished
    );
    assert!(matches!(
        service.resume(id),
        Err(Error::DiscardUnfinished(_))
    ));

    std::fs::remove_file(&foreign).unwrap();
    assert_eq!(rt.block_on(service.discard(id)).unwrap().unwrap(), []);
    assert!(service.tasks().unwrap().is_empty());
    assert!(!folder.join("index.hsdl").exists());
}

/// 同一地址同时粘贴两次（取名都在定下之前）：定下时后一个撞上前一个占用的路径，重新取名，两个各用各的输出。保存目录的
/// 写法不规整（带 `.`）也照样认出已有任务占用的路径。
#[test]
fn concurrent_pastes_get_separate_outputs() {
    let dir = test_dir("concurrent");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, _events) = service(&dir.join("tasks.sqlite"));
    let url = server.base.join("index.m3u8").unwrap();

    let mut events = service.subscribe();
    let first = service.paste(url.as_str(), &folder, 1);
    let second = service.paste(url.as_str(), &folder.join("."), 1);
    let (first, second) = rt.block_on(async {
        let (mut first, mut second) = (first.await.unwrap(), second.await.unwrap());
        let ids = [first.remove(0).unwrap().id, second.remove(0).unwrap().id];
        // 两个任务定下的先后不定：各等到自己的那一次
        let mut settled: Vec<Task> = Vec::new();
        while settled.len() < 2 {
            if let Event::Changed { task } = events.recv().await.unwrap()
                && ids.contains(&task.id)
                && task.spec.pending().is_none()
                && settled.iter().all(|seen| seen.id != task.id)
            {
                settled.push(*task);
            }
        }
        (settled.remove(0), settled.remove(0))
    });
    let mut outputs = vec![output(&first), output(&second)];
    outputs.sort_by_key(|output| format!("{output:?}"));
    assert_eq!(
        outputs,
        [
            OutputSpec::Mp4(folder.join("index 2.mp4")),
            OutputSpec::Mp4(folder.join("index.mp4")),
        ]
    );
    for id in [first.id, second.id] {
        rt.block_on(service.discard(id)).unwrap().unwrap();
    }
}

/// 只写出已录的用于直播录制：点播下载的任务目录照样开始一次运行，核心报目录里不是直播录制，任务以「没有可写出的」
/// 失败停下、任务目录留着；这个选择存进存储，续传时改回。
#[test]
fn writing_recorded_content_of_a_download_fails_visibly() {
    let dir = test_dir("write-recorded");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let id = start(
        &rt,
        &service,
        &server.base.join("index.m3u8").unwrap(),
        &folder,
    )
    .id;
    rt.block_on(first_segment(&mut events, id));
    service.pause(id);
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Paused);

    service.write_recorded(id).unwrap();
    let status = rt.block_on(ended(&mut events, id, |_| {}));

    assert!(
        matches!(&status, Status::Failed(failure) if failure.kind == FailureKind::NothingToWrite),
        "{status:?}"
    );
    let task = service.task(id).unwrap();
    assert_eq!(task.status, status);
    assert!(task.write_only);
    assert!(folder.join("index.hsdl").is_dir());

    server.gate.open();
    service.resume(id).unwrap();
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
    assert!(!service.task(id).unwrap().write_only);
}

/// 下到一半改存本地 HLS：任务目录不变，继续后写出同名的本地 HLS 目录，不再写 MP4。
#[test]
fn a_paused_task_can_switch_to_local_hls() {
    let dir = test_dir("switch-hls");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let id = start(
        &rt,
        &service,
        &server.base.join("index.m3u8").unwrap(),
        &folder,
    )
    .id;
    rt.block_on(first_segment(&mut events, id));
    service.pause(id);
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Paused);

    let switched = service.switch_to_hls(id).unwrap();
    assert_eq!(output(&switched), OutputSpec::Hls(folder.join("index")));
    assert_eq!(service.task(id).unwrap(), switched);
    server.gate.open();
    service.resume(id).unwrap();

    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
    assert!(folder.join("index").join("index.m3u8").is_file());
    assert!(!folder.join("index.mp4").exists());
    assert!(service.task(id).unwrap().result.unwrap().segment_bytes);
}

/// 只回 403 的 HTTP 代理：记下经它的请求行。
async fn refusing_proxy() -> (Url, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let mut stream = tokio::io::BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                log.lock().unwrap().push(line.trim_end().to_owned());
                // 读完请求头再回
                loop {
                    let mut header = String::new();
                    if stream.read_line(&mut header).await.unwrap() <= 2 {
                        break;
                    }
                }
                stream
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
            });
        }
    });
    (url, seen)
}

/// 设置里的代理用于之后开始的任务（从认地址起），重开后还在；用不了的代理地址存不进。
#[test]
fn the_proxy_setting_applies_to_new_tasks() {
    let dir = test_dir("proxy");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (proxy, seen) = rt.block_on(refusing_proxy());
    let playlist = server.base.join("index.m3u8").unwrap();
    let (service, mut events) = service(&dir.join("tasks.sqlite"));

    assert!(matches!(
        service.set_proxy(&hs_m3u8_core::Proxy::Url(
            Url::parse("ftp://127.0.0.1:21").unwrap()
        )),
        Err(Error::InvalidInput(_))
    ));
    service
        .set_proxy(&hs_m3u8_core::Proxy::Url(proxy.clone()))
        .unwrap();
    // 认地址经代理：被拒，以失败停下，还没定下
    let task = paste(&rt, &service, playlist.as_str(), &dir.join("out"));
    let status = rt.block_on(ended(&mut events, task.id, |_| {}));
    assert!(
        matches!(&status, Status::Failed(f) if f.kind == FailureKind::Status(403)),
        "{status:?}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1, "{:?}", seen.lock().unwrap());
    assert!(seen.lock().unwrap()[0].contains(playlist.as_str()));
    assert!(service.task(task.id).unwrap().spec.pending().is_some());
    drop(service);

    // 重开后照旧；改为直连后不再经代理
    let (service, mut events) = self::service(&dir.join("tasks.sqlite"));
    assert!(service.settings().unwrap().proxy == hs_m3u8_core::Proxy::Url(proxy));
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
    let task = start(&rt, &service, &playlist, &dir.join("out"));
    assert_eq!(
        rt.block_on(ended(&mut events, task.id, |_| {})),
        Status::Done
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// 文件任务：粘贴后直接开始，文件名由地址得出，下完装到保存目录、删掉任务目录，记下字节数；同名的第二个加编号。
#[test]
fn a_file_task_downloads_into_the_folder() {
    let dir = test_dir("file");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let url = server.base.join("report.pdf").unwrap();

    let task = start(&rt, &service, &url, &folder);
    assert_eq!(task.spec.title, "report.pdf");
    let Kind::File(file) = &task.spec.kind else {
        panic!("定下的是文件任务");
    };
    assert_eq!(file.path, folder.join("report.pdf"));
    assert_eq!(file.expected.length, Some(FILE as u64));
    let mut progressed = false;
    let status = rt.block_on(async {
        loop {
            match events.recv().await.expect("服务还在，事件通道不会关闭") {
                Event::FileProgress { id, .. } if id == task.id => progressed = true,
                Event::Ended {
                    id,
                    status,
                    unsaved,
                    ..
                } if id == task.id => {
                    assert!(unsaved.is_none());
                    return status;
                }
                _ => {}
            }
        }
    });
    assert_eq!(status, Status::Done);
    assert!(progressed, "下载中发了进度");
    assert_eq!(
        std::fs::read(folder.join("report.pdf")).unwrap(),
        file_body()
    );
    assert!(!folder.join("report.pdf.hsdl").exists());
    let done = service.tasks().unwrap().remove(0);
    assert_eq!(done.result.map(|r| r.bytes), Some(FILE as u64));

    let second = start(&rt, &service, &url, &folder);
    assert_eq!(second.spec.title, "report 2.pdf");
    assert_eq!(
        rt.block_on(ended(&mut events, second.id, |_| {})),
        Status::Done
    );
}

/// 第一次下载时地址回的与认地址时看到的不是同一个文件（大小不同）：以「不是之前的文件」失败；放弃后不留东西。
#[test]
fn a_file_that_changed_since_it_was_seen_fails_visibly() {
    let dir = test_dir("file-changed");
    let folder = dir.join("out");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));

    let task = start(
        &rt,
        &service,
        &server.base.join("changing.bin").unwrap(),
        &folder,
    );
    let status = rt.block_on(ended(&mut events, task.id, |_| {}));
    assert!(
        matches!(&status, Status::Failed(f) if f.kind == FailureKind::NotExpected),
        "{status:?}"
    );
    assert!(!folder.join("changing.bin").exists());
    // 停着的文件任务不能只写出已录的，也不能改存本地 HLS
    assert!(matches!(
        service.write_recorded(task.id),
        Err(Error::NotHls(_))
    ));
    assert!(matches!(
        service.switch_to_hls(task.id),
        Err(Error::NotHls(_))
    ));
    let leftovers = rt.block_on(service.discard(task.id)).unwrap().unwrap();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert!(!folder.join("changing.bin.hsdl").exists());
}

/// 主播放列表有两档：停下等选画质，可选项在内存里、状态在存储里；对不上的选择不收。重开应用后还在等、可选项不在，
/// 继续即重新准备、再停在同一处；选了一档即定下、下完。
#[test]
fn a_master_playlist_waits_for_a_quality_and_asks_again_after_reopening() {
    let dir = test_dir("quality");
    let folder = dir.join("out");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let url = server.base.join("master.m3u8").unwrap();
    let id = {
        let (service, mut events) = service(&store);
        let id = paste(&rt, &service, url.as_str(), &folder).id;
        let offer = rt.block_on(asked(&mut events, id));
        let Offer::Quality(probe) = &offer else {
            panic!("两档的 HLS 等选画质：{offer:?}");
        };
        assert_eq!(probe.master.as_ref().unwrap().variants.len(), 2);
        // 停下的状态随后写进存储
        assert_eq!(
            rt.block_on(stopped_waiting(&mut events, id)),
            Status::Waiting(Ask::Quality)
        );
        let task = service.task(id).unwrap();
        assert_eq!(task.status, Status::Waiting(Ask::Quality));
        assert_eq!(service.stage(id).unwrap(), Some(Stage::Asking(offer)));
        // 停下等用户不是在运行：暂停不起作用，也不能只从列表移除
        service.pause(id);
        assert_eq!(service.task(id).unwrap().status, task.status);
        assert!(matches!(
            rt.block_on(service.forget(id)).unwrap(),
            Err(Error::NotFinished(_))
        ));
        for wrong in [
            Answer::Install,
            Answer::File {
                folder: folder.clone(),
            },
            Answer::Hls {
                preference: Preference::default(),
                output: OutputKind::Mp4,
                subtitles: solen_app::SubtitleDelivery::default(),
                audio_only: false,
                folder: PathBuf::from("out"),
                clip: None,
                live_options: Default::default(),
            },
        ] {
            assert!(
                matches!(
                    service.choose(id, wrong.clone()),
                    Err(Error::InvalidInput(_) | Error::RelativeFolder(_))
                ),
                "{wrong:?}"
            );
        }
        id
    };

    let (service, mut events) = service(&store);
    assert_eq!(
        service.task(id).unwrap().status,
        Status::Waiting(Ask::Quality)
    );
    assert_eq!(service.stage(id).unwrap(), None);
    let stale = Answer::Hls {
        preference: Preference::default(),
        output: OutputKind::Mp4,
        subtitles: solen_app::SubtitleDelivery::default(),
        audio_only: false,
        folder: folder.clone(),
        clip: None,
        live_options: Default::default(),
    };
    assert!(matches!(
        service.choose(id, stale),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(service.resume(id).unwrap().status, Status::Preparing);
    let Offer::Quality(probe) = rt.block_on(asked(&mut events, id)) else {
        panic!("重新准备后还是等选画质");
    };
    assert_eq!(
        rt.block_on(stopped_waiting(&mut events, id)),
        Status::Waiting(Ask::Quality)
    );
    let low = probe
        .master
        .as_ref()
        .unwrap()
        .variants
        .iter()
        .min_by_key(|variant| variant.bandwidth)
        .unwrap();
    let select = |language: &str| Answer::Hls {
        preference: Preference {
            variant: low.choice(),
            audio: Renditions::These(vec![RenditionChoice::Language(language.to_owned())]),
            ..Preference::default()
        },
        output: OutputKind::Hls,
        subtitles: solen_app::SubtitleDelivery::default(),
        audio_only: false,
        folder: folder.clone(),
        clip: None,
        live_options: Default::default(),
    };
    assert!(matches!(
        service.choose(id, select("zh")),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(
        service.task(id).unwrap().status,
        Status::Waiting(Ask::Quality)
    );
    let chosen = service.choose(id, select("EN")).unwrap();
    assert_eq!(chosen.status, Status::Preparing);
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
    let done = service.task(id).unwrap();
    assert_eq!(output(&done), OutputSpec::Hls(folder.join("master")));
    assert!(folder.join("master").join("index.m3u8").is_file());
    assert_eq!(service.stage(id).unwrap(), None);
}

/// 准备中暂停：停掉在做的那一步，状态为暂停、还没定下；继续即从头准备、下完。准备中关掉应用：重开后是暂停。准备中
/// 放弃：直接删记录，磁盘上什么也没有。
#[test]
fn a_preparing_task_pauses_resumes_and_discards() {
    let dir = test_dir("preparing");
    let folder = dir.join("out");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let server = rt.block_on(Server::start(false));
    let url = server.base.join("gated.m3u8").unwrap();
    let (kept, interrupted) = {
        let (service, mut events) = service(&store);
        let task = paste(&rt, &service, url.as_str(), &folder);
        assert_eq!(
            service.stage(task.id).unwrap(),
            Some(Stage::Working(Step::Identifying))
        );
        // 准备中算在运行：不能再继续、改请求头
        assert!(matches!(service.resume(task.id), Err(Error::Running(_))));
        assert!(matches!(
            service.set_headers(task.id, Vec::new()),
            Err(Error::Running(_))
        ));
        service.pause(task.id);
        assert_eq!(
            rt.block_on(ended(&mut events, task.id, |_| {})),
            Status::Paused
        );
        let paused = service.task(task.id).unwrap();
        assert!(paused.spec.pending().is_some() && paused.active.is_zero());
        assert_eq!(service.stage(task.id).unwrap(), None);
        // 停着时可以改请求头
        let referer = vec![("Referer".to_owned(), "https://example.com/".to_owned())];
        service.set_headers(task.id, referer.clone()).unwrap();
        assert_eq!(service.task(task.id).unwrap().spec.headers, referer);
        // 另一个任务准备中时关掉应用
        let interrupted = paste(&rt, &service, url.as_str(), &folder).id;
        (task.id, interrupted)
    };

    let (service, mut events) = service(&store);
    assert_eq!(service.task(interrupted).unwrap().status, Status::Paused);
    service.resume(interrupted).unwrap();
    let mut watching = service.subscribe();
    assert_eq!(
        rt.block_on(service.discard(interrupted)).unwrap().unwrap(),
        []
    );
    assert!(matches!(service.task(interrupted), Err(Error::NotFound(_))));
    rt.block_on(async {
        loop {
            if let Event::Removed { id } = watching.recv().await.unwrap() {
                assert_eq!(id, interrupted);
                break;
            }
        }
    });
    assert!(!folder.exists());

    server.gate.open();
    service.resume(kept).unwrap();
    assert_eq!(rt.block_on(ended(&mut events, kept, |_| {})), Status::Done);
    let done = service.task(kept).unwrap();
    assert_eq!(done.spec.headers.len(), 1);
    assert_eq!(output(&done), OutputSpec::Mp4(folder.join("gated.mp4")));
}

#[test]
fn single_resolution_still_offers_independent_audio_tracks() {
    let dir = test_dir("bilingual");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    service
        .set_max_height(std::num::NonZeroU32::new(720))
        .unwrap();
    for confirm in [false, true] {
        service.set_confirm_before_start(confirm).unwrap();
        let id = paste(
            &rt,
            &service,
            server.base.join("bilingual.m3u8").unwrap().as_str(),
            &dir.join("out"),
        )
        .id;
        let Offer::Quality(probe) = rt.block_on(asked(&mut events, id)) else {
            panic!("多语言音轨应等待选择");
        };
        let master = probe.master.as_ref().unwrap();
        assert_eq!(master.variants.len(), 1);
        let track = master
            .audio
            .iter()
            .find(|a| a.language.as_deref() == Some("zh"))
            .unwrap();
        let answer = Answer::Hls {
            preference: solen_app::track_preference(&probe, None, Some(track.index)).unwrap(),
            output: OutputKind::Mp4,
            subtitles: solen_app::SubtitleDelivery::default(),
            audio_only: false,
            folder: dir.join("out"),
            clip: None,
            live_options: Default::default(),
        };
        let preview = service.preview_output(id, &answer, None).unwrap();
        assert_eq!(preview.path, dir.join("out/bilingual.mp4"));
        rt.block_on(service.discard(id)).unwrap().unwrap();
    }
}

/// 设置里开了「开始前先停下确认」：没有要选的任务也停下，确认时可改保存目录与输出；换请求头即从头准备、再停在同一处。
#[test]
fn tasks_without_choices_wait_for_confirmation_when_asked_to() {
    let dir = test_dir("confirm");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    service.set_confirm_before_start(true).unwrap();
    assert!(service.settings().unwrap().confirm_before_start);

    let file = paste(
        &rt,
        &service,
        server.base.join("report.pdf").unwrap().as_str(),
        &dir.join("out"),
    )
    .id;
    let offer = rt.block_on(asked(&mut events, file));
    assert!(
        matches!(&offer, Offer::Confirm(Recognized::File(info)) if info.length == Some(FILE as u64)),
        "{offer:?}"
    );
    rt.block_on(stopped_waiting(&mut events, file));
    assert_eq!(service.task(file).unwrap().spec.title, "report.pdf");
    let cookie = vec![("Cookie".to_owned(), "a=1".to_owned())];
    assert_eq!(
        service
            .choose(file, Answer::Headers(cookie.clone()))
            .unwrap()
            .spec
            .headers,
        cookie
    );
    assert!(matches!(
        rt.block_on(asked(&mut events, file)),
        Offer::Confirm(Recognized::File(_))
    ));
    rt.block_on(stopped_waiting(&mut events, file));
    let elsewhere = dir.join("elsewhere");
    let answer = Answer::File {
        folder: elsewhere.clone(),
    };
    for invalid in [
        "",
        "../report",
        "  ",
        "a:b",
        "CON",
        ".pdf",
        &"长".repeat(67),
    ] {
        assert!(matches!(
            service.choose_named(file, answer.clone(), invalid.to_owned()),
            Err(Error::InvalidInput(_))
        ));
    }
    let preview = service.preview_output(file, &answer, None).unwrap();
    assert_eq!(preview.stem, "report");
    assert_eq!(preview.suffix, ".pdf");
    assert_eq!(preview.path, elsewhere.join("report.pdf"));
    assert!(!preview.conflict);
    assert!(!elsewhere.exists());
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("讲义.pdf"), b"existing").unwrap();
    let named = service
        .preview_output(file, &answer, Some("讲义.PDF"))
        .unwrap();
    assert!(named.conflict);
    assert_eq!(named.stem, "讲义");
    assert_eq!(named.path, elsewhere.join("讲义 2.pdf"));
    // 预览不占用路径，提交时须重新核对工作目录和同名文件。
    std::fs::create_dir(elsewhere.join("讲义 2.pdf.hsdl")).unwrap();
    service
        .choose_named(file, answer, "讲义.PDF".to_owned())
        .unwrap();
    assert_eq!(rt.block_on(ended(&mut events, file, |_| {})), Status::Done);
    assert_eq!(
        std::fs::read(elsewhere.join("讲义.pdf")).unwrap(),
        b"existing"
    );
    assert_eq!(
        std::fs::read(elsewhere.join("讲义 3.pdf")).unwrap(),
        file_body()
    );
    assert_eq!(service.task(file).unwrap().spec.headers, cookie);

    let hls = paste(
        &rt,
        &service,
        server.base.join("index.m3u8").unwrap().as_str(),
        &dir.join("out"),
    )
    .id;
    let offer = rt.block_on(asked(&mut events, hls));
    assert!(
        matches!(&offer, Offer::Confirm(Recognized::Hls(probe)) if probe.master.is_none() && !probe.live),
        "{offer:?}"
    );
    rt.block_on(stopped_waiting(&mut events, hls));
    let answer = Answer::Hls {
        preference: Preference::default(),
        output: OutputKind::Both,
        subtitles: solen_app::SubtitleDelivery::default(),
        audio_only: false,
        folder: elsewhere.clone(),
        clip: None,
        live_options: Default::default(),
    };
    let preview = service
        .preview_output(hls, &answer, Some("课程.mp4"))
        .unwrap();
    assert_eq!(preview.stem, "课程");
    assert_eq!(preview.suffix, ".mp4");
    assert_eq!(preview.path, elsewhere.join("课程.mp4"));
    assert_eq!(preview.secondary, Some(elsewhere.join("课程")));
    assert_eq!(preview.entries, solen_app::OutputEntries::Both);
    let local = Answer::Hls {
        preference: Preference::default(),
        output: OutputKind::Hls,
        subtitles: solen_app::SubtitleDelivery::default(),
        audio_only: false,
        folder: elsewhere.clone(),
        clip: None,
        live_options: Default::default(),
    };
    assert_eq!(
        service.preview_output(hls, &local, None).unwrap().entries,
        solen_app::OutputEntries::Directory
    );
    service
        .choose_named(hls, answer, "课程".to_owned())
        .unwrap();
    assert_eq!(rt.block_on(ended(&mut events, hls, |_| {})), Status::Done);
    assert!(preview.path.is_file());
    assert!(preview.secondary.unwrap().join("index.m3u8").is_file());
}

#[test]
fn file_confirmation_keeps_the_extension_for_classification() {
    let dir = test_dir("long-file-name");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    service.set_confirm_before_start(true).unwrap();
    let id = paste(
        &rt,
        &service,
        server.base.join("long-name").unwrap().as_str(),
        &dir,
    )
    .id;
    rt.block_on(stopped_waiting(&mut events, id));
    let title = service.task(id).unwrap().spec.title;
    assert_eq!(title, format!("{}.mp3", "a".repeat(200)));
    assert_eq!(
        service.settings().unwrap().categories.classify_file(&title),
        solen_app::Category::Audio
    );
    let answer = Answer::File {
        folder: dir.clone(),
    };
    let preview = service.preview_output(id, &answer, None).unwrap();
    assert_eq!(preview.path, dir.join(title));
    service.choose(id, answer).unwrap();
    assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
    assert!(preview.path.is_file());
}

/// 两种封装共用主名和任务目录，只有另一种输出已存在时仍应询问，且不能覆盖它。
#[test]
fn hls_duplicate_prompt_matches_preview_for_related_outputs() {
    let dir = test_dir("hls-dupes");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    service.set_confirm_before_start(true).unwrap();
    service
        .set_on_duplicate(solen_app::DuplicatePolicy::Ask)
        .unwrap();
    for (audio_only, existing, suggested) in [
        (true, "clip.mp4", "clip 2.m4a"),
        (false, "clip.m4a", "clip 2.mp4"),
    ] {
        let folder = dir.join(existing);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join(existing), b"original").unwrap();
        let id = paste(
            &rt,
            &service,
            server.base.join("index.m3u8").unwrap().as_str(),
            &folder,
        )
        .id;
        rt.block_on(stopped_waiting(&mut events, id));
        let answer = Answer::Hls {
            preference: Preference::default(),
            output: OutputKind::Mp4,
            subtitles: solen_app::SubtitleDelivery::default(),
            audio_only,
            folder: folder.clone(),
            clip: None,
            live_options: Default::default(),
        };
        let (name, stem, expected) = if audio_only {
            ("讲义.mp4", "讲义.mp4", "讲义.mp4.m4a")
        } else {
            ("讲义.mp4.mp4", "讲义.mp4", "讲义.mp4.mp4")
        };
        let named = service.preview_output(id, &answer, Some(name)).unwrap();
        assert_eq!(named.stem, stem);
        assert_eq!(named.path, folder.join(expected));
        let preview = service.preview_output(id, &answer, Some("clip")).unwrap();
        assert!(preview.conflict);
        assert_eq!(preview.path, folder.join(suggested));
        service.choose_named(id, answer, "clip".to_owned()).unwrap();
        let offer = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), asked(&mut events, id))
                .await
                .expect("重名后应等待另存或改名")
        });
        let Offer::Duplicate(offer) = offer else {
            panic!("重名后未询问")
        };
        assert_eq!(offer.suggested, suggested);
        assert!(!offer.can_overwrite);
        assert!(matches!(
            service.choose(id, Answer::Duplicate(solen_app::DuplicateChoice::Overwrite)),
            Err(Error::InvalidInput(_))
        ));
        service
            .choose(
                id,
                Answer::Duplicate(solen_app::DuplicateChoice::AutoNumber),
            )
            .unwrap();
        assert_eq!(rt.block_on(ended(&mut events, id, |_| {})), Status::Done);
        assert!(preview.path.is_file());
        assert_eq!(std::fs::read(folder.join(existing)).unwrap(), b"original");
    }
}

/// 地址回的是网页而这个平台没有解析组件：以「回的是网页」失败，还没定下；每个订阅方都收到同样的事件。
#[test]
fn a_page_without_a_resolver_fails_visibly() {
    let dir = test_dir("page");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let mut second = service.subscribe();
    let id = paste(
        &rt,
        &service,
        server.base.join("page").unwrap().as_str(),
        &dir.join("out"),
    )
    .id;
    for events in [&mut events, &mut second] {
        let status = rt.block_on(ended(events, id, |_| {}));
        assert!(
            matches!(&status, Status::Failed(f) if f.kind == FailureKind::Malformed),
            "{status:?}"
        );
    }
    assert!(service.task(id).unwrap().spec.pending().is_some());
    // 没定下的任务没有只写出已录的
    assert!(matches!(service.write_recorded(id), Err(Error::NotHls(_))));
}

/// 测试用本地 DASH 服务器：服务 `fmp4_a` 分片与点播、超限、直播、受门控阻塞的 MPD。
struct DashServer {
    base: Url,
    gate: Arc<Gate>,
}

#[derive(Clone)]
struct DashFiles {
    bodies: Arc<HashMap<String, Vec<u8>>>,
    live: Arc<Vec<String>>,
    live_step: Arc<AtomicUsize>,
    gate: Arc<Gate>,
    /// 非零时仅在请求 `gated/audio/seg1.m4s` 前等 `gate`
    audio_hits: Arc<AtomicUsize>,
}

fn dash_mpd(
    attributes: &str,
    variants: &[(&str, u32, u32, u64)],
    first: [usize; 2],
    count: [usize; 2],
    prefix: &str,
) -> String {
    let reps: String = variants
        .iter()
        .map(|(id, w, h, bw)| {
            format!(
                "<Representation id=\"{id}\" width=\"{w}\" height=\"{h}\" bandwidth=\"{bw}\" codecs=\"avc1.64001f\">\
                 <SegmentTemplate initialization=\"{prefix}video/init.mp4\" media=\"{prefix}video/seg$Number$.m4s\" startNumber=\"{0}\">\
                 <SegmentTimeline><S t=\"{0}\" d=\"1\" r=\"{1}\"/></SegmentTimeline></SegmentTemplate></Representation>",
                first[0],
                count[0] - 1
            )
        })
        .collect();
    let audio = format!(
        "<AdaptationSet mimeType=\"audio/mp4\" lang=\"en\"><Role value=\"main\"/>\
         <Representation id=\"a128\" bandwidth=\"128000\" codecs=\"mp4a.40.2\">\
         <SegmentTemplate initialization=\"{prefix}audio/init.mp4\" media=\"{prefix}audio/seg$Number$.m4s\" startNumber=\"{0}\">\
         <SegmentTimeline><S t=\"{0}\" d=\"1\" r=\"{1}\"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>",
        first[1],
        count[1] - 1
    );
    format!(
        "<?xml version=\"1.0\"?><MPD {attributes}><Period id=\"p\" start=\"PT0S\">\
         <AdaptationSet mimeType=\"video/mp4\"><Role value=\"main\"/>{reps}</AdaptationSet>{audio}</Period></MPD>"
    )
}

async fn serve_dash(State(files): State<DashFiles>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "gated/audio/seg1.m4s" {
        files.audio_hits.fetch_add(1, Ordering::SeqCst);
        files.gate.pass().await;
    }
    if path == "live.mpd" {
        let index = files.live_step.fetch_add(1, Ordering::SeqCst);
        let body = &files.live[index.min(files.live.len() - 1)];
        return (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            body.clone(),
        )
            .into_response();
    }
    let key = path.strip_prefix("gated/").unwrap_or(path);
    match files.bodies.get(key) {
        Some(body) if key.ends_with(".mpd") => (
            [(header::CONTENT_TYPE, "application/dash+xml")],
            body.clone(),
        )
            .into_response(),
        Some(body) => body.clone().into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

impl DashServer {
    async fn start(gate_open: bool) -> (DashServer, Arc<AtomicUsize>) {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/fmp4_a");
        let mut bodies = HashMap::new();
        for (kind, names) in [
            ("video", &["init.mp4", "seg0.m4s", "seg1.m4s"][..]),
            (
                "audio",
                &["init.mp4", "seg0.m4s", "seg1.m4s", "seg2.m4s"][..],
            ),
        ] {
            for name in names {
                let rel = format!("{kind}/{name}");
                bodies.insert(rel.clone(), std::fs::read(fixtures.join(&rel)).unwrap());
            }
        }
        let vod = dash_mpd(
            "type=\"static\"",
            &[
                ("v1080", 1920, 1080, 4_000_000),
                ("v720", 1280, 720, 1_800_000),
            ],
            [0, 0],
            [2, 3],
            "",
        );
        let uhd = dash_mpd(
            "type=\"static\"",
            &[
                ("v2160", 3840, 2160, 8_000_000),
                ("v1080", 1920, 1080, 4_000_000),
            ],
            [0, 0],
            [2, 3],
            "",
        );
        let gated = dash_mpd(
            "type=\"static\"",
            &[("v720", 1280, 720, 1_800_000)],
            [0, 0],
            [2, 3],
            "gated/",
        );
        bodies.insert("vod.mpd".to_owned(), vod.into_bytes());
        bodies.insert("uhd.mpd".to_owned(), uhd.into_bytes());
        bodies.insert("gated.mpd".to_owned(), gated.into_bytes());

        let live_attrs = "type=\"dynamic\" availabilityStartTime=\"2020-01-01T00:00:00Z\" maxSegmentDuration=\"PT0.1S\"";
        let live_seq = vec![
            dash_mpd(
                live_attrs,
                &[("v720", 1280, 720, 1_800_000)],
                [0, 0],
                [1, 1],
                "",
            ),
            dash_mpd(
                live_attrs,
                &[("v720", 1280, 720, 1_800_000)],
                [0, 0],
                [2, 2],
                "",
            ),
            dash_mpd(
                "type=\"static\"",
                &[("v720", 1280, 720, 1_800_000)],
                [1, 1],
                [1, 2],
                "",
            ),
        ];
        let gate = Arc::new(Gate::default());
        if gate_open {
            gate.open();
        }
        let audio_hits = Arc::new(AtomicUsize::new(0));
        let files = DashFiles {
            bodies: Arc::new(bodies),
            live: Arc::new(live_seq),
            live_step: Arc::default(),
            gate: gate.clone(),
            audio_hits: audio_hits.clone(),
        };
        let app = axum::Router::new().fallback(serve_dash).with_state(files);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (DashServer { base, gate }, audio_hits)
    }
}

/// MP4/M4A 字节里是否含指定 4 字节盒/handler 标记（例如 `b"vide"`、`b"soun"`）。
fn contains_tag(bytes: &[u8], tag: &[u8; 4]) -> bool {
    bytes.windows(4).any(|w| w == tag)
}

/// 直链 DASH 点播与直播：点播停在选画质、选档写出 MP4；直播自动开录并在转静态后正常完成。
#[test]
fn dash_vod_and_live_download_and_finish() {
    let dir = test_dir("dash-vod-live");
    let folder = dir.join("out");
    let rt = runtime();
    let (server, _) = rt.block_on(DashServer::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));

    // 点播：两档视频，停下等选画质
    let vod = paste(
        &rt,
        &service,
        server.base.join("vod.mpd").unwrap().as_str(),
        &folder,
    )
    .id;
    let Offer::Quality(probe) = rt.block_on(asked(&mut events, vod)) else {
        panic!("两档 DASH 点播应停在选画质");
    };
    assert!(!probe.live);
    let variants = &probe.master.as_ref().unwrap().variants;
    assert_eq!(variants.len(), 2);
    rt.block_on(stopped_waiting(&mut events, vod));
    service
        .choose(
            vod,
            Answer::Hls {
                preference: Preference {
                    variant: variants[1].choice(),
                    ..Preference::default()
                },
                output: OutputKind::Mp4,
                subtitles: solen_app::SubtitleDelivery::default(),
                audio_only: false,
                folder: folder.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(rt.block_on(ended(&mut events, vod, |_| {})), Status::Done);
    let vod_file = folder.join("vod.mp4");
    let vod_bytes = std::fs::read(&vod_file).unwrap();
    assert!(contains_tag(&vod_bytes, b"vide") && contains_tag(&vod_bytes, b"soun"));

    // 直播：单档滑动窗口，直接开录并在转静态后结束
    let live = paste(
        &rt,
        &service,
        server.base.join("live.mpd").unwrap().as_str(),
        &folder,
    )
    .id;
    let live_task = rt.block_on(settled(&mut events, live));
    assert!(live_task.spec.hls().unwrap().live);
    assert_eq!(rt.block_on(ended(&mut events, live, |_| {})), Status::Done);
    let live_file = folder.join("live.mp4");
    let live_bytes = std::fs::read(&live_file).unwrap();
    assert!(contains_tag(&live_bytes, b"vide") && contains_tag(&live_bytes, b"soun"));
}

/// 画质上限：存在合规档时自动选上限内最高档，所有候选均高于上限时自动回退选最接近上限的最低档并锁定具体身份；
/// 开启开始前确认时停下选画质，可选「仅音频」输出 `.m4a`，且拒绝搭配本地 HLS。
#[test]
fn quality_limit_auto_picks_within_limit_and_falls_back_to_lowest_when_exceeded() {
    let dir = test_dir("dash-limit");
    let folder = dir.join("out");
    let rt = runtime();
    let (server, _) = rt.block_on(DashServer::start(true));
    let (service, mut events) = service(&dir.join("tasks.sqlite"));

    service
        .set_max_height(std::num::NonZeroU32::new(720))
        .unwrap();
    let both = format!(
        "{}\n{}",
        server.base.join("vod.mpd").unwrap(),
        server.base.join("uhd.mpd").unwrap()
    );
    let pasted = rt.block_on(service.paste(&both, &folder, 1)).unwrap();
    let ok_id = pasted[0].as_ref().unwrap().id;
    let exceeded_id = pasted[1].as_ref().unwrap().id;

    let mut ok_done = false;
    let mut exceeded_done = false;
    rt.block_on(async {
        while !(ok_done && exceeded_done) {
            match events.recv().await.unwrap() {
                Event::Ended { id, status, .. } if id == ok_id => {
                    assert_eq!(status, Status::Done);
                    ok_done = true;
                }
                Event::Ended { id, status, .. } if id == exceeded_id => {
                    assert_eq!(status, Status::Done);
                    exceeded_done = true;
                }
                _ => {}
            }
        }
    });

    // 符合上限的已落盘具体 VariantKey（720p），而不是 Best
    let ok_task = service.task(ok_id).unwrap();
    let ok_pref = Preference::from(&ok_task.spec.hls().unwrap().preference);
    assert!(
        matches!(
            ok_pref.variant,
            hs_m3u8_core::hls::VariantChoice::Matching(hs_m3u8_core::hls::VariantKey::Stable {
                ref id,
                ..
            }) if id == "v720"
        ) || matches!(
            ok_pref.variant,
            hs_m3u8_core::hls::VariantChoice::Matching(hs_m3u8_core::hls::VariantKey::Attributes {
                resolution: Some(r),
                ..
            }) if r.height == 720
        ),
        "{ok_pref:?}"
    );
    assert!(folder.join("vod.mp4").is_file());

    // 全部超限的自动回退选最接近上限的最低档（1080p，而非 2160p）并落盘具体 VariantKey
    let exceeded_task = service.task(exceeded_id).unwrap();
    let exceeded_pref = Preference::from(&exceeded_task.spec.hls().unwrap().preference);
    assert!(
        matches!(
            exceeded_pref.variant,
            hs_m3u8_core::hls::VariantChoice::Matching(hs_m3u8_core::hls::VariantKey::Stable {
                ref id,
                ..
            }) if id == "v1080"
        ) || matches!(
            exceeded_pref.variant,
            hs_m3u8_core::hls::VariantChoice::Matching(hs_m3u8_core::hls::VariantKey::Attributes {
                resolution: Some(r),
                ..
            }) if r.height == 1080
        ),
        "{exceeded_pref:?}"
    );
    assert!(folder.join("uhd.mp4").is_file());

    // 开启开始前确认后停在选画质，预选为最低档 v1080；验证仅音频校验与 `.m4a` 输出
    service.set_confirm_before_start(true).unwrap();
    let audio_id = paste(
        &rt,
        &service,
        server.base.join("uhd.mpd").unwrap().as_str(),
        &folder,
    )
    .id;
    let Offer::Quality(probe) = rt.block_on(asked(&mut events, audio_id)) else {
        panic!("开启确认时应停在 Offer::Quality");
    };
    assert_eq!(
        probe.master.as_ref().unwrap().selected.variant.resolution,
        Some(hs_m3u8_core::hls::Resolution {
            width: 1920,
            height: 1080
        })
    );
    rt.block_on(stopped_waiting(&mut events, audio_id));

    // 仅音频禁止搭配 Hls / Both 输出
    for bad in [OutputKind::Hls, OutputKind::Both] {
        assert!(matches!(
            service.choose(
                audio_id,
                Answer::Hls {
                    preference: Preference::default(),
                    output: bad,
                    subtitles: solen_app::SubtitleDelivery::default(),
                    audio_only: true,
                    folder: folder.clone(),
                    clip: None,
                    live_options: Default::default(),
                },
            ),
            Err(Error::InvalidInput(_))
        ));
    }

    // 选择「仅音频」后完成并写出仅含音轨的 `.m4a`
    service
        .choose(
            audio_id,
            Answer::Hls {
                preference: Preference::default(),
                output: OutputKind::Mp4,
                subtitles: solen_app::SubtitleDelivery::default(),
                audio_only: true,
                folder: folder.clone(),
                clip: None,
                live_options: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(
        rt.block_on(ended(&mut events, audio_id, |_| {})),
        Status::Done
    );
    let done = service.task(audio_id).unwrap();
    let hls = done.spec.hls().unwrap();
    assert!(hls.audio_only);
    let OutputSpec::Mp4(m4a_path) = &hls.output else {
        panic!("仅音频任务输出应为 MP4/M4A：{hls:?}");
    };
    assert_eq!(m4a_path.extension().and_then(|e| e.to_str()), Some("m4a"));
    let m4a_bytes = std::fs::read(m4a_path).unwrap();
    assert!(contains_tag(&m4a_bytes, b"soun") && !contains_tag(&m4a_bytes, b"vide"));
}

/// 仅音频任务中途暂停、重开服务后照常续传并写出 `.m4a`，拒绝 `switch_to_hls`；普通任务照常续传。
#[test]
fn audio_only_task_resumes_across_restart_and_rejects_switch_to_hls() {
    let dir = test_dir("dash-audio-resume");
    let folder = dir.join("out");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let (dash_server, audio_hits) = rt.block_on(DashServer::start(false));
    let hls_server = rt.block_on(Server::start(false));

    let (audio_id, normal_id) = {
        let (service, mut events) = service(&store);
        service.set_confirm_before_start(true).unwrap();

        let audio_id = paste(
            &rt,
            &service,
            dash_server.base.join("gated.mpd").unwrap().as_str(),
            &folder,
        )
        .id;
        rt.block_on(asked(&mut events, audio_id));
        rt.block_on(stopped_waiting(&mut events, audio_id));
        service
            .choose(
                audio_id,
                Answer::Hls {
                    preference: Preference::default(),
                    output: OutputKind::Mp4,
                    subtitles: solen_app::SubtitleDelivery::default(),
                    audio_only: true,
                    folder: folder.clone(),
                    clip: None,
                    live_options: Default::default(),
                },
            )
            .unwrap();
        // 等到音频分片 1 请求到达门控（说明 seg0 已下且正在下 seg1）
        rt.block_on(async {
            while audio_hits.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        service.pause(audio_id);
        assert_eq!(
            rt.block_on(ended(&mut events, audio_id, |_| {})),
            Status::Paused
        );

        // 普通 HLS 任务也在 seg1 处暂停
        service.set_confirm_before_start(false).unwrap();
        let normal_id = start(
            &rt,
            &service,
            &hls_server.base.join("index.m3u8").unwrap(),
            &folder,
        )
        .id;
        service.pause(normal_id);
        assert_eq!(
            rt.block_on(ended(&mut events, normal_id, |_| {})),
            Status::Paused
        );
        (audio_id, normal_id)
    };

    // 重启服务，核对持久化与续传
    dash_server.gate.open();
    hls_server.gate.open();
    let (service, mut events) = service(&store);
    let restored_audio = service.task(audio_id).unwrap();
    assert!(restored_audio.spec.hls().unwrap().audio_only);
    assert_eq!(
        restored_audio.spec.hls().unwrap().output,
        OutputSpec::Mp4(folder.join("gated.m4a"))
    );
    assert!(matches!(
        service.switch_to_hls(audio_id),
        Err(Error::InvalidInput(_))
    ));

    service.resume(audio_id).unwrap();
    assert_eq!(
        rt.block_on(ended(&mut events, audio_id, |_| {})),
        Status::Done
    );
    let m4a_bytes = std::fs::read(folder.join("gated.m4a")).unwrap();
    assert!(contains_tag(&m4a_bytes, b"soun") && !contains_tag(&m4a_bytes, b"vide"));

    service.resume(normal_id).unwrap();
    assert_eq!(
        rt.block_on(ended(&mut events, normal_id, |_| {})),
        Status::Done
    );
    assert!(folder.join("index.mp4").is_file());
}

#[test]
fn failed_task_immediate_resume_never_hits_running_race() {
    let rt = runtime();
    let dir = tempfile::tempdir().unwrap();
    let server = rt.block_on(Server::start(true));
    let (service, mut events) = service(&dir.path().join("tasks.sqlite"));
    let url = server.base.join("missing.bin").unwrap();
    let folder = dir.path().join("out");
    let id = paste(&rt, &service, url.as_str(), &folder).id;

    for round in 0..25 {
        let status = rt.block_on(ended(&mut events, id, |_| {}));
        assert!(
            matches!(status, Status::Failed(_)),
            "round {round}: expected Failed, got {status:?}"
        );
        // 收到 Failed 结束事件瞬间立即 resume，不得命中 Error::Running(id)
        service
            .resume(id)
            .unwrap_or_else(|err| panic!("round {round}: immediate resume failed: {err:?}"));
    }
    let final_status = rt.block_on(ended(&mut events, id, |_| {}));
    assert!(matches!(final_status, Status::Failed(_)));
}

#[test]
fn desktop_defaults_auto_start_unambiguous_and_pause_ambiguous() {
    let dir = test_dir("desktop-auto-start");
    let rt = runtime();
    let server = rt.block_on(Server::start(true));
    let store = Store::open_for_desktop(&dir.join("tasks.sqlite")).unwrap();
    let (service, mut events) = Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        solen_app::PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    let folder = dir.join("out");

    // 1. 无歧义单文件直链：零点击直达 Done
    let direct_id = paste(
        &rt,
        &service,
        server.base.join("report.pdf").unwrap().as_str(),
        &folder,
    )
    .id;
    assert_eq!(
        rt.block_on(ended(&mut events, direct_id, |_| {})),
        Status::Done
    );
    assert!(folder.join("report.pdf").is_file());

    // 2. 重名文件冲突：桌面默认 DuplicatePolicy::Ask，必须停在 Waiting(Ask::Duplicate)
    let dup_id = paste(
        &rt,
        &service,
        server.base.join("report.pdf").unwrap().as_str(),
        &folder,
    )
    .id;
    let Offer::Duplicate(_) = rt.block_on(asked(&mut events, dup_id)) else {
        panic!("桌面端默认策略下同名文件应停在 Duplicate 询问");
    };
    rt.block_on(service.discard(dup_id)).unwrap().unwrap();

    // 3. 浏览器扩展接管幂等 GET 单文件：零点击直达 Done
    let ext_task = rt
        .block_on(service.add_from_browser(
            solen_app::BrowserSubmission {
                browser: solen_app::BrowserKind::Chrome,
                url: server.base.join("report.pdf").unwrap(),
                headers: Vec::new(),
                cookies: Vec::new(),
                folder: folder.join("ext"),
                source_page: None,
                filename: Some("from-ext.pdf".to_owned()),
                auto_categorize: true,
                incognito: false,
            },
            1,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.block_on(ended(&mut events, ext_task.id, |_| {})),
        Status::Done
    );
    assert!(folder.join("ext").join("from-ext.pdf").is_file());

    // 4. 单正片多分辨率 HLS（默认 1080p 上限唯一命中偏好）：零点击直达 Done
    let hls_id = paste(
        &rt,
        &service,
        server.base.join("master.m3u8").unwrap().as_str(),
        &folder,
    )
    .id;
    assert_eq!(
        rt.block_on(ended(&mut events, hls_id, |_| {})),
        Status::Done
    );

    // 5. 多独立语言音轨 HLS（存在语言歧义）：必须停在 Waiting(Ask::Quality)
    let bilingual_id = paste(
        &rt,
        &service,
        server.base.join("bilingual.m3u8").unwrap().as_str(),
        &folder,
    )
    .id;
    let Offer::Quality(_) = rt.block_on(asked(&mut events, bilingual_id)) else {
        panic!("多独立语言音轨应停下等待用户选择");
    };
    rt.block_on(service.discard(bilingual_id)).unwrap().unwrap();

    service.close().unwrap();
}
