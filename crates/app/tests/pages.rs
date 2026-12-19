//! 在内置网页里找流的端到端测试：真实的 SQLite 文件、测试内的本地网页与 HLS 服务、进程内的假宿主（网页由测试
//! 发事件）。任务都经粘贴建；等事件时把每一件都记进 [`Model`]，随手核对「以为自己开着网页的任务」不超过名额。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use hs_m3u8_core::hls::Preference;
use hs_m3u8_core::{Proxy, Url};
use solen_app::page::{Cookie, MIN_AUTO_ADOPT_FILE_BYTES, Stream, StreamMedia};
use solen_app::{
    Action, Answer, Ask, Error, Event, FailureKind, Kind, Offer, OutputKind, Page, PageAsk,
    PageEvent, PageHost, PagePace, PageSession, Recognized, Service, Stage, Status, Step, Store,
    TaskId, Verdict,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

const PLAYLIST: &str =
    "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n";
const MASTER: &str = "#EXTM3U\n\
    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\ntier.m3u8?low\n\
    #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720\ntier.m3u8\n";
/// `members/` 下的地址要带的 Cookie：网页引擎里有，直接请求没有。
const MEMBER: &str = "sid=1";
/// members/report.bin 的字节数。
const FILE: usize = 70_000;
/// 贴片广告直链视频的字节数（小于 5 MiB 自动采用阈值）。
const SMALL_VIDEO: usize = 64 * 1024;
/// 正片直链视频的字节数（等于 5 MiB 自动采用阈值）。
const LARGE_VIDEO: usize = MIN_AUTO_ADOPT_FILE_BYTES as usize;

/// 支持 `Range: bytes=start-[end]` 的简单文件响应，便于测试 `identify` 与分段文件下载。
fn ranged_bytes(headers: &HeaderMap, content_type: &'static str, body: Vec<u8>) -> Response {
    let total = body.len();
    if let Some(range) = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        && let Some((start, end)) = range.split_once('-')
        && let Ok(start) = start.parse::<usize>()
        && start < total
    {
        let end = end
            .parse::<usize>()
            .ok()
            .map_or(total - 1, |e| e.min(total - 1));
        if end >= start {
            let slice = body[start..=end].to_vec();
            return (
                StatusCode::PARTIAL_CONTENT,
                [
                    (header::CONTENT_TYPE, content_type.to_owned()),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                    (
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{total}"),
                    ),
                ],
                slice,
            )
                .into_response();
        }
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::ACCEPT_RANGES, "bytes".to_owned()),
        ],
        body,
    )
        .into_response()
}

/// 本地服务：`watch/…` 是网页；index.m3u8（两个分片）、master.m3u8（两档，都是 tier.m3u8）是谁都能取的流，missing.m3u8 没有；
/// `ad.mp4`、`clip.webm` 为小于 5 MiB 的直链视频，`poster.png` 为图片，`seg.ts` 为 TS 分片；
/// `members/` 下的 index.m3u8、它的分片、report.bin 与 big.mp4（5 MiB 直链视频）要带 [`MEMBER`] 这条 Cookie，不然回 403。
async fn serve(headers: HeaderMap, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a");
    if path.starts_with("watch/") {
        return (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<html><body>播放器</body></html>",
        )
            .into_response();
    }
    if path == "play-redirect" {
        return (
            StatusCode::FOUND,
            [(header::LOCATION, "/members/big.mp4")],
            "",
        )
            .into_response();
    }
    let (member, name) = match path.strip_prefix("members/") {
        Some(name) => (true, name),
        None => (false, path),
    };
    let allowed = headers
        .get(header::COOKIE)
        .is_some_and(|cookie| cookie.as_bytes() == MEMBER.as_bytes());
    if member && !allowed {
        return StatusCode::FORBIDDEN.into_response();
    }
    match name {
        "video" | "audio" if member => {
            let folder = fixtures.with_file_name("fmp4_a").join(name);
            let mut bytes = std::fs::read(folder.join("init.mp4")).unwrap();
            let audio = name == "audio";
            for i in 0..if audio { 3 } else { 2 } {
                bytes.extend(std::fs::read(folder.join(format!("seg{i}.m4s"))).unwrap());
            }
            ranged_bytes(
                &headers,
                if audio { "audio/mp4" } else { "video/mp4" },
                bytes,
            )
        }
        "index.m3u8" | "tier.m3u8" => PLAYLIST.into_response(),
        "master.m3u8" => MASTER.into_response(),
        "seg0.ts" | "seg1.ts" => std::fs::read(fixtures.join(name)).unwrap().into_response(),
        "report.bin" if member => vec![7u8; FILE].into_response(),
        "big.mp4" if member => {
            use hs_m3u8_core::remux::{Container, FileInput, Streams, WriteProgress};
            static MOVIE: tokio::sync::OnceCell<Vec<u8>> = tokio::sync::OnceCell::const_new();
            let movie = MOVIE
                .get_or_init(|| async {
                    let dir = tempfile::tempdir().unwrap();
                    let out = dir.path().join("clip.mp4");
                    hs_m3u8_core::merge_files(
                        vec![FileInput {
                            path: fixtures.join("seg0.ts"),
                            streams: Streams::All,
                        }],
                        out.clone(),
                        Container::Mp4,
                        None,
                        hs_m3u8_core::CancellationToken::new(),
                        WriteProgress::new(|_| {}),
                    )
                    .await
                    .unwrap();
                    let mut data = std::fs::read(out).unwrap();
                    data.extend(((LARGE_VIDEO - data.len()) as u32).to_be_bytes());
                    data.extend(b"free");
                    data.resize(LARGE_VIDEO, 0);
                    data
                })
                .await;
            ranged_bytes(&headers, "video/mp4", movie.clone())
        }
        "ad.mp4" => ranged_bytes(&headers, "video/mp4", vec![0x11u8; SMALL_VIDEO]),
        "clip.webm" => ranged_bytes(&headers, "video/webm", vec![0x22u8; SMALL_VIDEO]),
        "poster.png" => ([(header::CONTENT_TYPE, "image/png")], vec![0x89u8; 256]).into_response(),
        "seg.ts" => ([(header::CONTENT_TYPE, "video/mp2t")], vec![0x47u8; 1024]).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// 假宿主：开网页只是记下来，网页里发生什么由测试发事件。
#[derive(Default)]
struct Host {
    state: Mutex<HostState>,
}

#[derive(Default)]
struct HostState {
    /// 开着的网页：向服务发事件的一端
    open: HashMap<TaskId, mpsc::UnboundedSender<PageEvent>>,
    /// 同时开着的网页最多到过几个
    peak: usize,
    /// 各任务开过几次网页
    opened: HashMap<TaskId, usize>,
    /// 主窗口关着：开不了网页
    away: bool,
    /// 下一个网页建不出
    broken: bool,
}

/// 假宿主里的一个网页；释放即从宿主里去掉。
struct FakePage {
    host: Arc<Host>,
    task: TaskId,
}

/// 假宿主作为 [`PageHost`] 注册的一端。
struct Hosting(Arc<Host>);

impl PageHost for Hosting {
    fn open(&self, task: TaskId, _: &Url, _: &Proxy) -> Option<PageSession> {
        let mut state = self.0.state.lock().unwrap();
        if state.away {
            return None;
        }
        let (sender, events) = mpsc::unbounded_channel();
        if std::mem::take(&mut state.broken) {
            let unbuilt = PageEvent::Unbuilt("没有显示器".to_owned());
            sender.send(unbuilt).expect("接收的一端在手里");
        }
        assert!(
            state.open.insert(task, sender).is_none(),
            "{task}已开着一个网页"
        );
        state.peak = state.peak.max(state.open.len());
        *state.opened.entry(task).or_default() += 1;
        Some(PageSession {
            events,
            page: Box::new(FakePage {
                host: self.0.clone(),
                task,
            }),
        })
    }
}

impl Page for FakePage {
    fn cookies(
        &self,
        _: &Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Cookie>, String>> + Send>> {
        // 网页引擎里登录过：一条只在同站带的 Cookie
        Box::pin(async {
            Ok(vec![Cookie {
                name: "sid".to_owned(),
                value: "1".to_owned(),
                cross_site: false,
            }])
        })
    }
}

impl Drop for FakePage {
    fn drop(&mut self) {
        self.host.state.lock().unwrap().open.remove(&self.task);
    }
}

impl Host {
    /// 开着网页的任务。
    fn open(&self) -> HashSet<TaskId> {
        self.state.lock().unwrap().open.keys().copied().collect()
    }

    /// 任务 `task` 的网页里发生了 `event`。
    fn send(&self, task: TaskId, event: PageEvent) {
        let state = self.state.lock().unwrap();
        let sender = state.open.get(&task).expect("这个任务的网页开着");
        sender.send(event).expect("服务还在看着这个网页");
    }

    /// 主窗口关了：开着的网页都关掉，之后开不了。
    fn close_window(&self) {
        let mut state = self.state.lock().unwrap();
        state.away = true;
        for sender in state.open.values() {
            sender
                .send(PageEvent::Closed)
                .expect("服务还在看着这个网页");
        }
    }
}

/// 照事件记下的各任务的样子。
#[derive(Default)]
struct Model {
    tasks: HashMap<TaskId, (Status, Option<Stage>)>,
    /// 以为自己开着网页的任务最多到过几个
    peak: usize,
}

impl Model {
    fn on(&mut self, event: &Event) {
        match event {
            Event::Added { task } => {
                self.tasks.insert(task.id, (task.status.clone(), None));
            }
            Event::Changed { task } => {
                let entry = self
                    .tasks
                    .get_mut(&task.id)
                    .expect("任务的事件都在建了它之后");
                entry.0 = task.status.clone();
                if !matches!(task.status, Status::Preparing | Status::Waiting(_)) {
                    entry.1 = None;
                }
            }
            Event::Stage { id, stage } => {
                let entry = self.tasks.get_mut(id).expect("任务的事件都在建了它之后");
                entry.1 = stage.as_deref().cloned();
            }
            Event::Removed { id } => {
                self.tasks.remove(id);
            }
            _ => {}
        }
        self.peak = self.peak.max(self.paged().len());
    }

    /// 以为自己开着网页的任务：步骤是在网页里找流，或停在网页上等用户。
    fn paged(&self) -> HashSet<TaskId> {
        self.tasks
            .iter()
            .filter(|(_, (_, stage))| {
                matches!(
                    stage,
                    Some(
                        Stage::Working(Step::Page { .. })
                            | Stage::Asking(Offer::Page(_) | Offer::Browsing(_))
                    )
                )
            })
            .map(|(id, _)| *id)
            .collect()
    }

    fn status(&self, id: TaskId) -> Option<&Status> {
        self.tasks.get(&id).map(|(status, _)| status)
    }

    fn step(&self, id: TaskId) -> Option<&Step> {
        match self.tasks.get(&id) {
            Some((_, Some(Stage::Working(step)))) => Some(step),
            _ => None,
        }
    }

    fn offer(&self, id: TaskId) -> Option<&Offer> {
        match self.tasks.get(&id) {
            Some((_, Some(Stage::Asking(offer)))) => Some(offer),
            _ => None,
        }
    }
}

struct Rig {
    rt: Runtime,
    base: Url,
    folder: PathBuf,
    service: Service,
    events: mpsc::UnboundedReceiver<Event>,
    host: Arc<Host>,
    model: Model,
}

/// 找流的时长：采用与等播放都很短，定论给足。
fn quick() -> PagePace {
    PagePace {
        decide_within: Duration::from_secs(20),
        adopt_after: Duration::from_millis(150),
        play_after: Duration::from_millis(400),
    }
}

/// 找流的时长：到时没有流也不显示网页（由测试决定任务何时离开网页）。
fn patient() -> PagePace {
    PagePace {
        play_after: Duration::from_secs(600),
        ..quick()
    }
}

fn open_service(store: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        solen_app::TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        // 没有解析组件：网页直接到内置网页里找流
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

impl Rig {
    /// 每个测试独立的空目录、本地服务、服务与注册好的假宿主。
    fn new(name: &str, pace: PagePace) -> Rig {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("pages")
            .join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let base = rt.block_on(async {
            let app = axum::Router::new().fallback(serve);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            base
        });
        let (service, events) = open_service(&dir.join("tasks.sqlite"));
        let host = Arc::new(Host::default());
        service.set_page_host(Arc::new(Hosting(host.clone())), pace);
        Rig {
            rt,
            base,
            folder: dir.join("out"),
            service,
            events,
            host,
            model: Model::default(),
        }
    }

    fn url(&self, path: &str) -> Url {
        self.base.join(path).unwrap()
    }

    /// 粘贴本地服务上的 `path`，返回建出的任务。
    fn paste(&self, path: &str) -> TaskId {
        let url = self.url(path);
        let mut pasted = self
            .rt
            .block_on(self.service.paste(url.as_str(), &self.folder, 1))
            .unwrap();
        pasted.remove(0).expect("建出任务").id
    }

    /// 一边收事件（记进 [`Rig::model`]，核对以为开着网页的任务不超过 `limit` 个）一边等，直到 `done`；20 秒没等到即
    /// 失败，`what` 为在等什么。
    fn wait_within(&mut self, limit: usize, what: &str, done: impl Fn(&Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "没等到：{what}（open={:?}, tasks={:?}）",
                self.host.open(),
                self.model.tasks
            );
            let received = self.rt.block_on(async {
                tokio::time::timeout(Duration::from_millis(50), self.events.recv()).await
            });
            if let Ok(event) = received {
                let event = event.expect("服务还在，事件通道不会关闭");
                self.model.on(&event);
                let paged = self.model.paged();
                assert!(
                    paged.len() <= limit,
                    "{} 个任务以为自己开着网页，名额只有 {limit} 个：{paged:?}（刚收到 {event:?}）",
                    paged.len()
                );
            }
        }
    }

    /// 同 [`Rig::wait_within`]，名额为默认的 2 个。
    fn wait(&mut self, what: &str, done: impl Fn(&Rig) -> bool) {
        self.wait_within(2, what, done);
    }

    /// 等到任务 `id` 的网页开着，并让它报出「是网页」。
    fn page_loaded(&mut self, id: TaskId) {
        self.wait("网页打开", |rig| rig.host.open().contains(&id));
        self.host.send(id, PageEvent::Navigated);
        self.host.send(id, PageEvent::Verdict(Verdict::Page));
    }

    /// 任务 `id` 的网页里找到本地服务上 `path` 的流，由顶层页面报出。
    fn stream(&self, id: TaskId, path: &str) {
        self.stream_labeled(id, path, None);
    }

    /// 任务 `id` 的网页里找到本地服务上 `path` 的流并带可选清晰度线索，由顶层页面报出。
    fn stream_labeled(&self, id: TaskId, path: &str, label: Option<&str>) {
        let top = self.url("watch/1");
        self.host.send(
            id,
            PageEvent::Stream(Box::new(Stream {
                url: self.url(path),
                frame: Some(top.clone()),
                top: Some(top),
                agent: "FakeBrowser/1".to_owned(),
                label: label.map(str::to_owned),
            })),
        );
    }

    /// 等到任务 `id` 的状态为 `status`。
    fn status(&mut self, id: TaskId, status: &Status) {
        self.wait(&format!("{id}变成 {status:?}"), |rig| {
            rig.model.status(id) == Some(status)
        });
    }

    /// 等到任务 `id` 失败，返回失败的种类与说明。
    fn failed(&mut self, id: TaskId) -> (FailureKind, String) {
        self.wait("失败", |rig| {
            matches!(rig.model.status(id), Some(Status::Failed(_)))
        });
        match self.model.status(id) {
            Some(Status::Failed(failure)) => (failure.kind, failure.message.clone()),
            other => unreachable!("刚等到失败：{other:?}"),
        }
    }
}

#[test]
fn browser_download_and_video_selection_with_the_same_source_page() {
    let mut rig = Rig::new("browser-source", quick());
    let page = rig.url("watch/1");
    for path in ["ad.mp4", "index.m3u8"] {
        let url = rig.url(path);
        let submission = solen_app::BrowserSubmission {
            browser: solen_app::BrowserKind::Chrome,
            url: url.clone(),
            headers: vec![],
            folder: rig.folder.join("direct"),
            source_page: Some(page.clone()),
            filename: None,
            incognito: false,
            auto_categorize: false,
        };
        let direct = rig
            .rt
            .block_on(rig.service.add_from_browser(submission.clone(), 1))
            .unwrap()
            .unwrap()
            .id;
        rig.status(direct, &Status::Done);
        let task = rig.service.task(direct).unwrap();
        assert_eq!(task.spec.source_page.as_ref(), Some(&page));
        assert!(!task.can_reselect_video());
        assert!(matches!(
            rig.rt
                .block_on(rig.service.reselect_video(direct, 2))
                .unwrap(),
            Err(Error::InvalidInput(_))
        ));

        let picked = rig
            .rt
            .block_on(rig.service.choose_browser_video(
                solen_app::BrowserSubmission {
                    url: page.clone(),
                    source_page: None,
                    folder: rig.folder.join(path),
                    ..submission
                },
                vec![solen_app::BrowserVideo {
                    url,
                    headers: vec![],
                    label: None,
                    frame_id: Some(0),
                }],
                3,
            ))
            .unwrap()
            .unwrap()
            .id;
        rig.status(picked, &Status::Waiting(Ask::Stream));
        rig.service.choose(picked, Answer::Stream(0)).unwrap();
        rig.status(picked, &Status::Done);
        let selected = rig.service.task(picked).unwrap();
        assert_eq!(selected.spec.source_page, task.spec.source_page);
        assert_eq!(selected.spec.url, task.spec.url);
        assert!(selected.can_reselect_video());
    }
}

/// 网页里只找到一条流：等一阵没有第二条即采用，任务定下为 HLS 任务（地址是流的，请求头是照网页配的：网站作
/// Referer、网页的 User-Agent、同站的 Cookie；标题是网页的），网页随即关掉，照常下完。
#[test]
fn the_only_stream_found_in_a_page_is_adopted() {
    let mut rig = Rig::new("adopt", quick());
    let page = rig.url("watch/1");
    let id = rig
        .rt
        .block_on(rig.service.add_from_browser(
            solen_app::BrowserSubmission {
                browser: solen_app::BrowserKind::Chrome,
                url: page.clone(),
                headers: vec![],
                folder: rig.folder.clone(),
                source_page: Some(rig.url("watch/2")),
                filename: None,
                incognito: false,
                auto_categorize: false,
            },
            1,
        ))
        .unwrap()
        .unwrap()
        .id;
    rig.page_loaded(id);
    rig.host
        .send(id, PageEvent::Title("公开课 / 第 1 讲".to_owned()));
    rig.wait("找流", |rig| {
        rig.model.step(id) == Some(&Step::Page { found: 0 })
    });
    assert_eq!(
        rig.service.actions(id).unwrap().actions,
        [Action::Pause, Action::Discard]
    );
    rig.stream(id, "members/index.m3u8");
    rig.status(id, &Status::Done);
    assert!(rig.host.open().is_empty(), "采用后网页关掉");
    let task = rig.service.task(id).unwrap();
    assert!(matches!(task.spec.kind, Kind::Hls(_)));
    assert_eq!(task.spec.url, rig.url("members/index.m3u8"));
    assert_eq!(task.spec.title, "公开课 _ 第 1 讲");
    assert!(task.can_reselect_video());
    assert_eq!(task.spec.source_page, Some(page));
    let site = format!("{}/", rig.base.origin().ascii_serialization());
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    assert_eq!(
        task.spec.headers,
        [
            pair("Referer", &site),
            pair("User-Agent", "FakeBrowser/1"),
            pair("Cookie", MEMBER),
        ]
    );
    assert!(rig.folder.join("公开课 _ 第 1 讲.mp4").is_file());
}

/// 找到几条探测成功的流：停下让用户选，没探测成的列着原因、不能选；选的那条有两档时接着停下选画质，定下后地址与
/// 请求头是那条流的。
#[test]
fn several_streams_stop_for_a_choice() {
    let mut rig = Rig::new("choose", quick());
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.stream(id, "index.m3u8");
    rig.stream(id, "missing.m3u8");
    rig.stream(id, "master.m3u8");
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.wait("可选项", |rig| rig.model.offer(id).is_some());
    assert!(rig.host.open().is_empty(), "停下选流时网页关掉");
    let Some(Offer::Streams(options)) = rig.model.offer(id).cloned() else {
        panic!("应是选流：{:?}", rig.model.offer(id));
    };
    assert_eq!(
        options
            .iter()
            .map(|option| (option.url.path(), option.probed.is_ok()))
            .collect::<Vec<_>>(),
        [
            ("/index.m3u8", true),
            ("/missing.m3u8", false),
            ("/master.m3u8", true)
        ]
    );
    // 没探测成的、没有的不能选，任务照旧等着
    for wrong in [1, 3] {
        assert!(matches!(
            rig.service.choose(id, Answer::Stream(wrong)),
            Err(Error::InvalidInput(_))
        ));
    }
    assert_eq!(
        rig.service.actions(id).unwrap().actions,
        [Action::EditHeaders, Action::Discard]
    );
    rig.service.choose(id, Answer::Stream(2)).unwrap();
    rig.status(id, &Status::Waiting(Ask::Quality));
    rig.wait("画质的可选项", |rig| {
        matches!(rig.model.offer(id), Some(Offer::Quality(_)))
    });
    let answer = Answer::Hls {
        preference: Preference::default(),
        output: OutputKind::Mp4,
        audio_only: false,
        folder: rig.folder.clone(),
    };
    rig.service.choose(id, answer).unwrap();
    rig.status(id, &Status::Done);
    let task = rig.service.task(id).unwrap();
    assert_eq!(task.spec.url, rig.url("master.m3u8"));
    assert!(
        task.spec
            .headers
            .iter()
            .any(|(name, _)| name == "User-Agent")
    );
}

/// 找到的流都没探测成：到时停下，列出原因；换请求头即从头准备，重新开网页。
#[test]
fn streams_that_all_failed_are_listed_with_their_reasons() {
    let mut rig = Rig::new("all-failed", quick());
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.stream(id, "missing.m3u8");
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.wait("可选项", |rig| rig.model.offer(id).is_some());
    let Some(Offer::Streams(options)) = rig.model.offer(id).cloned() else {
        panic!("应是选流：{:?}", rig.model.offer(id));
    };
    let reason = options[0].probed.as_ref().unwrap_err();
    assert!(reason.contains("404"), "{reason}");
    let headers = vec![("X-Token".to_owned(), "1".to_owned())];
    rig.service
        .choose(id, Answer::Headers(headers.clone()))
        .unwrap();
    rig.wait("重新开网页", |rig| rig.host.open().contains(&id));
    assert_eq!(rig.service.task(id).unwrap().spec.headers, headers);
    assert_eq!(rig.host.state.lock().unwrap().opened[&id], 2);
}

/// 选流时打开网页自己找：网页一开就显示，找到的流随时列出来，不自己往下走；说找好了即关掉网页，保留先前的选择。
#[test]
fn a_page_opened_from_the_stream_choice_waits_for_the_user() {
    let mut rig = Rig::new("browse", quick());
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.stream(id, "index.m3u8");
    rig.stream(id, "master.m3u8");
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.service.choose(id, Answer::OpenPage).unwrap();
    let playing = Status::Waiting(Ask::Page(PageAsk::Play));
    rig.status(id, &playing);
    // 出错页、打不开都由用户看；没有能用的流时不能说找好了
    rig.host.send(id, PageEvent::Navigated);
    rig.host.send(id, PageEvent::Verdict(Verdict::Refused(403)));
    rig.host.send(id, PageEvent::Failed("连不上".to_owned()));
    rig.stream(id, "missing.m3u8");
    let usable = |rig: &Rig| match rig.model.offer(id) {
        Some(Offer::Browsing(options)) => options
            .iter()
            .map(|option| option.probed.is_ok())
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    rig.wait("没探测成的列出来", |rig| usable(rig) == [false]);
    assert!(matches!(
        rig.service.choose(id, Answer::Found),
        Err(Error::InvalidInput(_))
    ));
    rig.stream(id, "master.m3u8");
    rig.wait("能用的列出来", |rig| usable(rig) == [false, true]);
    // 播放器接着取它的一档：不另算一条
    rig.stream(id, "tier.m3u8");
    std::thread::sleep(quick().adopt_after * 3);
    assert_eq!(rig.service.task(id).unwrap().status, playing);
    rig.service.choose(id, Answer::Found).unwrap();
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.service.choose(id, Answer::Stream(1)).unwrap();
    rig.status(id, &Status::Waiting(Ask::Quality));
    rig.wait("网页关掉", |rig| rig.host.open().is_empty());
}

/// 有了能用的流之后才报来的出错状态码不碍事：照常采用。
#[test]
fn a_refused_status_after_a_usable_stream_is_ignored() {
    let pace = PagePace {
        adopt_after: Duration::from_millis(800),
        ..quick()
    };
    let mut rig = Rig::new("late-refusal", pace);
    let id = rig.paste("watch/1");
    rig.wait("网页打开", |rig| rig.host.open().contains(&id));
    rig.host.send(id, PageEvent::Navigated);
    rig.stream(id, "index.m3u8");
    std::thread::sleep(pace.adopt_after / 2);
    rig.host.send(id, PageEvent::Verdict(Verdict::Refused(404)));
    rig.status(id, &Status::Done);
}

/// 整页的人机验证：网页显示出来，任务停下等用户（照旧在跑、占着名额）；过了自动收起、接着找。到时还没有流：网页
/// 再显示出来等用户点播放，找到流后自己接着走到下完。
#[test]
fn a_challenge_then_a_page_that_needs_a_click() {
    let mut rig = Rig::new("challenge", quick());
    let id = rig.paste("watch/1");
    rig.wait("网页打开", |rig| rig.host.open().contains(&id));
    rig.host.send(id, PageEvent::Navigated);
    rig.host
        .send(id, PageEvent::Title("Just a moment...".to_owned()));
    rig.host.send(id, PageEvent::Challenge(true));
    rig.host.send(id, PageEvent::Verdict(Verdict::Page));
    let challenge = Status::Waiting(Ask::Page(PageAsk::Challenge));
    rig.status(id, &challenge);
    rig.wait("验证的可选项", |rig| {
        rig.model.offer(id) == Some(&Offer::Page(PageAsk::Challenge))
    });
    assert_eq!(
        rig.service.stage(id).unwrap(),
        Some(Stage::Asking(Offer::Page(PageAsk::Challenge)))
    );
    // 验证页的标题不留在任务上；这一轮在跑，不能继续，也不到时显示成「点播放」
    assert_eq!(rig.service.task(id).unwrap().spec.title, "1");
    assert!(matches!(rig.service.resume(id), Err(Error::Running(_))));
    std::thread::sleep(quick().play_after * 2);
    assert_eq!(rig.service.task(id).unwrap().status, challenge);
    // 过了验证：新页面的标题先于「不是验证页」报来
    rig.host.send(id, PageEvent::Navigated);
    rig.host.send(id, PageEvent::Title("公开课 上".to_owned()));
    rig.host.send(id, PageEvent::Challenge(false));
    rig.status(id, &Status::Preparing);
    assert_eq!(rig.service.task(id).unwrap().spec.title, "公开课 上");
    // 到时没有流
    let play = Status::Waiting(Ask::Page(PageAsk::Play));
    rig.status(id, &play);
    // 显示着时网页的故障留给用户刷新
    rig.host
        .send(id, PageEvent::Failed("网页进程意外退出了".to_owned()));
    rig.host.send(id, PageEvent::Title("公开课".to_owned()));
    rig.stream(id, "index.m3u8");
    rig.status(id, &Status::Done);
    assert!(rig.host.open().is_empty());
    assert_eq!(rig.service.task(id).unwrap().spec.title, "公开课");
}

/// 停在网页上等用户的任务：暂停即关掉网页；换请求头顶掉这一轮、从头准备；关闭服务时照旧等着，重开后没有可选项，
/// 继续即重新准备。
#[test]
fn a_task_waiting_on_its_page_can_be_paused_reheaded_and_survives_a_restart() {
    let mut rig = Rig::new("waiting", quick());
    let id = rig.paste("watch/1");
    let play = Status::Waiting(Ask::Page(PageAsk::Play));
    rig.page_loaded(id);
    rig.status(id, &play);
    rig.service.pause(id);
    rig.status(id, &Status::Paused);
    assert!(rig.host.open().is_empty(), "暂停后网页关掉");
    assert_eq!(rig.service.stage(id).unwrap(), None);

    rig.service.resume(id).unwrap();
    rig.page_loaded(id);
    rig.status(id, &play);
    let headers = vec![("X-Token".to_owned(), "1".to_owned())];
    rig.service
        .choose(id, Answer::Headers(headers.clone()))
        .unwrap();
    rig.status(id, &Status::Preparing);
    rig.wait("重新开网页", |rig| {
        rig.host.state.lock().unwrap().opened[&id] == 3 && rig.host.open().contains(&id)
    });
    rig.host.send(id, PageEvent::Verdict(Verdict::Page));
    rig.status(id, &play);

    rig.service.close().unwrap();
    assert!(rig.host.open().is_empty(), "关闭后网页关掉");
    let Rig {
        service, folder, ..
    } = rig;
    let store = folder.with_file_name("tasks.sqlite");
    drop(service);
    let (service, _events) = open_service(&store);
    let task = service.task(id).unwrap();
    assert_eq!(task.status, play);
    assert_eq!(task.spec.headers, headers);
    assert_eq!(service.stage(id).unwrap(), None);
    assert_eq!(
        service.actions(id).unwrap().actions,
        [Action::Resume, Action::EditHeaders, Action::Discard]
    );
}

/// 网页引擎打开的不是网页：出错页以状态码失败；是播放列表、是文件的带着网页引擎里的 Cookie 重新取，照它定下。
#[test]
fn what_is_not_a_page_is_refetched_with_the_page_s_cookies() {
    let mut rig = Rig::new("not-a-page", quick());
    // 直接取回 403（缺 Cookie），到网页里：网页引擎也回 403
    let refused = rig.paste("members/index.m3u8");
    rig.wait("网页打开", |rig| rig.host.open().contains(&refused));
    rig.host
        .send(refused, PageEvent::Verdict(Verdict::Refused(403)));
    assert_eq!(rig.failed(refused).0, FailureKind::Status(403));
    assert!(rig.host.open().is_empty());
    assert_eq!(
        rig.service.actions(refused).unwrap().actions,
        [
            Action::PasteCurl,
            Action::EditHeaders,
            Action::Resume,
            Action::Discard
        ]
    );

    // 网页引擎打开它是播放列表
    rig.service.resume(refused).unwrap();
    rig.wait("网页打开", |rig| rig.host.open().contains(&refused));
    rig.host
        .send(refused, PageEvent::Verdict(Verdict::Playlist));
    rig.status(refused, &Status::Done);
    let task = rig.service.task(refused).unwrap();
    assert!(matches!(task.spec.kind, Kind::Hls(_)));
    assert_eq!(
        task.spec.headers,
        [("Cookie".to_owned(), MEMBER.to_owned())]
    );

    // 网页引擎要下载它
    let file = rig.paste("members/report.bin");
    rig.wait("网页打开", |rig| rig.host.open().contains(&file));
    rig.host.send(file, PageEvent::Verdict(Verdict::Download));
    rig.status(file, &Status::Done);
    let task = rig.service.task(file).unwrap();
    assert!(matches!(task.spec.kind, Kind::File(_)));
    assert_eq!(
        std::fs::metadata(rig.folder.join("report.bin"))
            .unwrap()
            .len(),
        FILE as u64
    );
}

/// 网页开不了、坏了、迟迟没有定论、宿主没交代就关了它：任务以失败结束，名额让出来。
#[test]
fn a_page_that_cannot_be_used_fails_the_task() {
    let pace = PagePace {
        decide_within: Duration::from_millis(300),
        ..quick()
    };
    let mut rig = Rig::new("broken", pace);
    rig.host.state.lock().unwrap().broken = true;
    let unbuilt = rig.paste("watch/1");
    let (kind, message) = rig.failed(unbuilt);
    assert_eq!(kind, FailureKind::Network);
    assert!(message.contains("没有显示器"), "{message}");

    let crashed = rig.paste("watch/2");
    rig.wait("网页打开", |rig| rig.host.open().contains(&crashed));
    rig.host
        .send(crashed, PageEvent::Failed("网页进程意外退出了".to_owned()));
    let (kind, message) = rig.failed(crashed);
    assert_eq!(kind, FailureKind::Network);
    assert!(message.contains("网页进程意外退出了"), "{message}");

    // 一直没有定论
    let silent = rig.paste("watch/3");
    assert_eq!(rig.failed(silent).0, FailureKind::Network);

    let dropped = rig.paste("watch/4");
    rig.wait("网页打开", |rig| rig.host.open().contains(&dropped));
    // 发送端没发 Closed 就释放（网页还登记着，由服务丢弃会话时去掉）
    let (replacement, _) = mpsc::unbounded_channel();
    let mut state = rig.host.state.lock().unwrap();
    state.open.insert(dropped, replacement);
    drop(state);
    assert_eq!(rig.failed(dropped).0, FailureKind::Other);
    rig.wait("网页都关掉", |rig| rig.host.open().is_empty());
}

/// 没注册宿主：要到网页里找流的任务以原来的失败结束，说明里写明这里没有内置网页。
#[test]
fn without_a_host_the_task_fails_with_the_original_reason() {
    let rig = Rig::new("no-host", quick());
    let Rig {
        rt,
        base,
        folder,
        service,
        ..
    } = rig;
    let store = folder.with_file_name("tasks.sqlite");
    drop(service);
    let (service, mut events) = open_service(&store);
    let url = base.join("watch/1").unwrap();
    let mut pasted = rt
        .block_on(service.paste(url.as_str(), &folder, 1))
        .unwrap();
    let id = pasted.remove(0).unwrap().id;
    let failure = rt.block_on(async {
        loop {
            if let Event::Ended {
                id: at,
                status: Status::Failed(failure),
                ..
            } = events.recv().await.unwrap()
                && at == id
            {
                return failure;
            }
        }
    });
    assert_eq!(failure.kind, FailureKind::Malformed);
    assert!(failure.message.contains("没有内置网页"), "{failure:?}");
}

/// 六个任务抢两个名额：先到的两个开网页，其余按到的先后排队；暂停、放弃（占着的与排着的）、调名额、主窗口关掉又
/// 打开、采用了流、关闭服务，每一步之后开着网页的任务都正是该开的那几个。全程照事件看，以为自己开着网页的任务从不
/// 超过名额。
#[test]
fn tasks_take_turns_at_the_page_seats() {
    let mut rig = Rig::new("seats", patient());
    let queued = |ahead| Step::PageQueued { ahead, away: false };
    let away = |ahead| Step::PageQueued { ahead, away: true };
    // 先到先得按走到「要开网页」这一步的先后：一个到了再粘贴下一个
    let mut ids = Vec::new();
    for index in 0..6 {
        let id = rig.paste(&format!("watch/{index}"));
        rig.wait("开了网页或排上了", |rig| match index {
            0 | 1 => rig.host.open().contains(&id),
            _ => rig.model.step(id) == Some(&queued(index - 2)),
        });
        ids.push(id);
    }
    let [a, b, c, d, e, f] = ids[..] else {
        unreachable!("建了六个");
    };
    /// 等到开着网页的正是 `open` 这几个任务，事件里以为自己开着的也是它们；`steps` 里的任务排在所写的位置。
    fn settle(rig: &mut Rig, limit: usize, open: &[TaskId], steps: &[(TaskId, Step)]) {
        let open: HashSet<TaskId> = open.iter().copied().collect();
        rig.wait_within(
            limit,
            &format!("开着网页的是 {open:?}，排着的是 {steps:?}"),
            |rig| {
                rig.host.open() == open
                    && rig.model.paged() == open
                    && steps
                        .iter()
                        .all(|(id, step)| rig.model.step(*id) == Some(step))
            },
        );
    }
    let all_queued = [
        (c, queued(0)),
        (d, queued(1)),
        (e, queued(2)),
        (f, queued(3)),
    ];
    settle(&mut rig, 2, &[a, b], &all_queued);
    assert_eq!(
        rig.service.stage(f).unwrap(),
        Some(Stage::Working(queued(3)))
    );

    // 暂停占着名额的：下一个排着的补上
    rig.service.pause(a);
    rig.status(a, &Status::Paused);
    settle(
        &mut rig,
        2,
        &[b, c],
        &[(d, queued(0)), (e, queued(1)), (f, queued(2))],
    );
    // 放弃占着名额的
    rig.rt.block_on(rig.service.discard(b)).unwrap().unwrap();
    settle(&mut rig, 2, &[c, d], &[(e, queued(0)), (f, queued(1))]);
    // 暂停、放弃排着的：后面的往前挪，开着的不动
    rig.service.pause(e);
    rig.status(e, &Status::Paused);
    settle(&mut rig, 2, &[c, d], &[(f, queued(0))]);
    rig.rt.block_on(rig.service.discard(f)).unwrap().unwrap();
    settle(&mut rig, 2, &[c, d], &[]);
    // 继续的排到最后（先后按走到「要开网页」这一步：一个排上了再继续下一个）
    rig.service.resume(a).unwrap();
    settle(&mut rig, 2, &[c, d], &[(a, queued(0))]);
    rig.service.resume(e).unwrap();
    settle(&mut rig, 2, &[c, d], &[(a, queued(0)), (e, queued(1))]);

    // 名额调大：排着的随即放行；调小：开着的不关
    rig.service.set_web_pages(3).unwrap();
    settle(&mut rig, 3, &[c, d, a], &[(e, queued(0))]);
    rig.service.set_web_pages(1).unwrap();
    assert!(matches!(
        rig.service.set_web_pages(4),
        Err(Error::WebPages(4))
    ));
    settle(&mut rig, 3, &[c, d, a], &[(e, queued(0))]);

    // 主窗口关了：开着的都排回去，照原来的先后
    rig.host.close_window();
    let all_away = [(c, away(0)), (d, away(1)), (a, away(2)), (e, away(3))];
    settle(&mut rig, 3, &[], &all_away);
    for id in [c, d, a, e] {
        assert_eq!(rig.model.status(id), Some(&Status::Preparing));
    }
    // 窗口回来：名额此刻是 1 个
    rig.host.state.lock().unwrap().away = false;
    rig.service.set_page_host_ready(true);
    settle(
        &mut rig,
        1,
        &[c],
        &[(d, queued(0)), (a, queued(1)), (e, queued(2))],
    );
    rig.service.set_web_pages(2).unwrap();
    settle(&mut rig, 2, &[c, d], &[(a, queued(0)), (e, queued(1))]);

    // 采用了流：离开网页，下一个补上
    rig.host.send(c, PageEvent::Verdict(Verdict::Page));
    rig.stream(c, "index.m3u8");
    rig.status(c, &Status::Done);
    settle(&mut rig, 2, &[d, a], &[(e, queued(0))]);

    // 窗口关着时宿主开不了（没有开着的网页可关，服务从开不成得知）
    rig.service.pause(d);
    rig.service.pause(a);
    rig.status(a, &Status::Paused);
    settle(&mut rig, 2, &[e], &[]);
    rig.host.state.lock().unwrap().away = true;
    rig.service.resume(d).unwrap();
    settle(&mut rig, 2, &[e], &[(d, away(0))]);
    rig.host.state.lock().unwrap().away = false;
    rig.service.set_page_host_ready(true);
    settle(&mut rig, 2, &[e, d], &[]);

    // 关闭服务：网页都关掉，任务记为暂停
    rig.service.close().unwrap();
    assert!(rig.host.open().is_empty());
    for id in [d, e] {
        assert_eq!(rig.service.task(id).unwrap().status, Status::Paused);
    }
    let state = rig.host.state.lock().unwrap();
    assert!(state.peak <= 3, "同时开着 {} 个网页", state.peak);
    assert!(rig.model.peak <= 3);
}

/// 主窗口关掉时停在网页上等用户的任务：照旧等用户，可选项作废（事件里报出），名额让出来；继续即重新准备、排队。
#[test]
fn closing_the_window_voids_the_offer_of_a_task_waiting_on_its_page() {
    let mut rig = Rig::new("window", quick());
    let id = rig.paste("watch/1");
    let play = Status::Waiting(Ask::Page(PageAsk::Play));
    rig.page_loaded(id);
    rig.status(id, &play);
    rig.wait("可选项", |rig| rig.model.offer(id).is_some());
    rig.host.close_window();
    rig.wait("可选项作废", |rig| {
        rig.model.tasks.get(&id) == Some(&(play.clone(), None)) && rig.host.open().is_empty()
    });
    assert_eq!(rig.service.task(id).unwrap().status, play);
    assert_eq!(rig.service.stage(id).unwrap(), None);
    // 宿主还开不了：继续后排着
    rig.service.resume(id).unwrap();
    rig.wait("排着", |rig| {
        rig.model.step(id)
            == Some(&Step::PageQueued {
                ahead: 0,
                away: true,
            })
    });
    rig.host.state.lock().unwrap().away = false;
    rig.service.set_page_host_ready(true);
    rig.wait("重新开网页", |rig| rig.host.open().contains(&id));
}

/// 宿主关掉网页的消息晚到、它已经说了又开得了：不把它记成开不了，任务随即重新开网页，不用等它下一次回来。
#[test]
fn a_close_that_arrives_after_the_host_returned_does_not_hold_the_queue() {
    let mut rig = Rig::new("late-close", patient());
    let id = rig.paste("watch/1");
    let reopened = |times: usize| {
        move |rig: &Rig| {
            rig.host.state.lock().unwrap().opened[&id] == times && rig.host.open().contains(&id)
        }
    };
    rig.wait("网页打开", |rig| rig.host.open().contains(&id));
    // 窗口关了随即又打开：服务多半还没处理到 Closed
    rig.host.close_window();
    rig.host.state.lock().unwrap().away = false;
    rig.service.set_page_host_ready(true);
    rig.wait("重新开网页", reopened(2));
    // 宿主先说开得了，这之前占上名额的网页的 Closed 才到
    rig.service.set_page_host_ready(true);
    rig.host.send(id, PageEvent::Closed);
    rig.wait("再重新开网页", reopened(3));
    // 开不成（Away）的消息同样：宿主回来之后才处理到的不算
    rig.service.pause(id);
    rig.status(id, &Status::Paused);
    rig.host.state.lock().unwrap().away = true;
    rig.service.resume(id).unwrap();
    rig.wait("排着", |rig| {
        rig.model.step(id)
            == Some(&Step::PageQueued {
                ahead: 0,
                away: true,
            })
    });
    rig.host.state.lock().unwrap().away = false;
    rig.service.set_page_host_ready(true);
    rig.wait("又开了网页", reopened(4));
}

/// 暂停了停在网页上等用户的任务、随即退出：照暂停记，不当成退出时还等着用户的。
#[test]
fn pausing_a_task_waiting_on_its_page_right_before_quitting_leaves_it_paused() {
    let mut rig = Rig::new("pause-then-quit", quick());
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.status(id, &Status::Waiting(Ask::Page(PageAsk::Play)));
    rig.service.pause(id);
    rig.service.close().unwrap();
    assert!(rig.host.open().is_empty());
    assert_eq!(rig.service.task(id).unwrap().status, Status::Paused);
}

/// 网页里只找到一条大于等于 5 MiB 的直链视频（含重定向去重）：等一阵没有第二条即自动采用，走 `file_next` 保留网页
/// 标题与视频扩展名以及网页配出的请求头，直接下载完成；开启开始前确认时停在 `Offer::Confirm(Recognized::File)`。
#[test]
fn a_large_direct_video_found_in_a_page_is_adopted_with_page_title_and_headers() {
    let mut rig = Rig::new("direct-adopt", quick());
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.host
        .send(id, PageEvent::Title("直链演示 / 第 1 集".to_owned()));
    // 原始重定向地址与最终地址同时报来：同框架重定向到同一最终地址，应去重成一条并自动采用
    rig.stream(id, "play-redirect");
    rig.stream_labeled(id, "members/big.mp4", Some("1080p"));
    rig.status(id, &Status::Done);
    assert!(rig.host.open().is_empty(), "采用后网页关掉");

    let task = rig.service.task(id).unwrap();
    assert!(matches!(task.spec.kind, Kind::File(_)));
    assert_eq!(task.spec.title, "直链演示 _ 第 1 集.mp4");
    let site = format!("{}/", rig.base.origin().ascii_serialization());
    assert_eq!(
        task.spec.headers,
        [
            ("Referer".to_owned(), site),
            ("User-Agent".to_owned(), "FakeBrowser/1".to_owned()),
            ("Cookie".to_owned(), MEMBER.to_owned()),
        ]
    );
    let saved = rig.folder.join("直链演示 _ 第 1 集.mp4");
    assert_eq!(std::fs::metadata(&saved).unwrap().len(), LARGE_VIDEO as u64);

    // 开启开始前确认时：停在 Confirm(File) 并同样保留网页标题与请求头
    rig.service.set_confirm_before_start(true).unwrap();
    let confirm_id = rig.paste("watch/2");
    rig.page_loaded(confirm_id);
    rig.host
        .send(confirm_id, PageEvent::Title("需要确认的视频".to_owned()));
    rig.stream(confirm_id, "members/big.mp4");
    rig.status(confirm_id, &Status::Waiting(Ask::Confirm));
    rig.wait("确认可选项", |rig| {
        matches!(
            rig.model.offer(confirm_id),
            Some(Offer::Confirm(Recognized::File(_)))
        )
    });
    assert_eq!(
        rig.service.task(confirm_id).unwrap().spec.title,
        "需要确认的视频.mp4"
    );
    rig.service
        .choose(
            confirm_id,
            Answer::File {
                folder: rig.folder.clone(),
            },
        )
        .unwrap();
    rig.status(confirm_id, &Status::Done);
    assert_eq!(
        std::fs::metadata(rig.folder.join("需要确认的视频.mp4"))
            .unwrap()
            .len(),
        LARGE_VIDEO as u64
    );
}

/// 单条小于 5 MiB 的直链视频（广告/预览短片）不自动采用：若随后出现正片流则一并停在选流页；若一直无其他流则在
/// `play_after` 后停在选流页，用户仍可手动选中下载。
#[test]
fn a_small_direct_video_is_not_auto_adopted() {
    // 场景 1：仅有一条小视频，等过 adopt_after 仍不自动采用，play_after 到期后停在选流页，用户可手动选中下载
    let pace = PagePace {
        decide_within: Duration::from_secs(20),
        adopt_after: Duration::from_millis(120),
        play_after: Duration::from_millis(500),
    };
    let mut rig = Rig::new("direct-small-only", pace);
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.host.send(id, PageEvent::Title("短视频".to_owned()));
    rig.stream_labeled(id, "ad.mp4", Some("480p"));
    // 超过 adopt_after 但早于 play_after 时，仍在准备中且未自动采用
    std::thread::sleep(Duration::from_millis(240));
    assert_eq!(rig.service.task(id).unwrap().status, Status::Preparing);
    // play_after 到期后停在选流页
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.wait("选流可选项", |rig| rig.model.offer(id).is_some());
    let Some(Offer::Streams(options)) = rig.model.offer(id).cloned() else {
        panic!("应停在选流：{:?}", rig.model.offer(id));
    };
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].label.as_deref(), Some("480p"));
    assert!(matches!(
        &options[0].probed,
        Ok(StreamMedia::File(info)) if info.length == Some(SMALL_VIDEO as u64)
    ));
    rig.service.choose(id, Answer::Stream(0)).unwrap();
    rig.status(id, &Status::Done);
    assert_eq!(
        std::fs::metadata(rig.folder.join("短视频.mp4"))
            .unwrap()
            .len(),
        SMALL_VIDEO as u64
    );

    // 场景 2：先来小广告，随后正片大视频出现；两者都留在选流页，非视频与分片标记为不可选
    let id2 = rig.paste("watch/2");
    rig.page_loaded(id2);
    rig.host
        .send(id2, PageEvent::Title("正片与广告".to_owned()));
    rig.stream_labeled(id2, "ad.mp4", Some("广告"));
    rig.stream(id2, "poster.png");
    rig.stream(id2, "seg.ts");
    std::thread::sleep(Duration::from_millis(240));
    assert_eq!(rig.service.task(id2).unwrap().status, Status::Preparing);
    rig.stream_labeled(id2, "members/big.mp4", Some("1080p"));
    rig.status(id2, &Status::Waiting(Ask::Stream));
    rig.wait("多流可选项", |rig| rig.model.offer(id2).is_some());
    let Some(Offer::Streams(options)) = rig.model.offer(id2).cloned() else {
        panic!("应停在选流：{:?}", rig.model.offer(id2));
    };
    assert_eq!(options.len(), 4);
    assert!(matches!(&options[0].probed, Ok(StreamMedia::File(_))));
    assert!(options[1].probed.is_err(), "图片应被拒");
    assert!(options[2].probed.is_err(), "TS 分片应被拒");
    assert!(matches!(
        &options[3].probed,
        Ok(StreamMedia::File(info)) if info.length == Some(LARGE_VIDEO as u64)
    ));
    assert_eq!(options[3].label.as_deref(), Some("1080p"));
    rig.service.choose(id2, Answer::Stream(3)).unwrap();
    rig.status(id2, &Status::Done);
    assert_eq!(
        std::fs::metadata(rig.folder.join("正片与广告.mp4"))
            .unwrap()
            .len(),
        LARGE_VIDEO as u64
    );
}

/// `Browsing` 模式下找到单条直链视频（即使小于 5 MiB），即便网页标题在流探测完成之后才更新，用户点「选择视频流」后
/// 仍保留最新网页标题，明确选择新增候选后才下载。
#[test]
fn browsing_accepts_a_single_direct_video_stream() {
    let mut rig = Rig::new("browse-direct", quick());
    let id = rig.paste("watch/1");
    rig.page_loaded(id);
    rig.stream(id, "index.m3u8");
    rig.stream(id, "master.m3u8");
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.service.choose(id, Answer::OpenPage).unwrap();
    rig.status(id, &Status::Waiting(Ask::Page(PageAsk::Play)));
    rig.host.send(id, PageEvent::Navigated);
    rig.stream_labeled(id, "clip.webm", Some("720p"));
    rig.wait("直链列出来", |rig| {
        matches!(
            rig.model.offer(id),
            Some(Offer::Browsing(options))
                if options.len() == 1
                    && matches!(options[0].probed, Ok(StreamMedia::File(_)))
        )
    });
    // 标题晚于流探测到达时，应刷新 Browsing 缓存中的网页标题
    rig.host
        .send(id, PageEvent::Title("浏览选中的 WebM".to_owned()));
    rig.wait("标题已更新", |rig| {
        rig.service
            .task(id)
            .is_ok_and(|task| task.spec.title == "浏览选中的 WebM")
    });
    // 等 reoffer 落入 offers（紧跟 retitle 后的下一轮循环）
    std::thread::sleep(Duration::from_millis(50));
    rig.service.choose(id, Answer::Found).unwrap();
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.service.choose(id, Answer::Stream(2)).unwrap();
    rig.status(id, &Status::Done);
    assert_eq!(
        std::fs::metadata(rig.folder.join("浏览选中的 WebM.webm"))
            .unwrap()
            .len(),
        SMALL_VIDEO as u64
    );
}

/// 已有探测成功的小直链视频（不触发自动采用）之后才报来拒绝状态码：不报失败，而是按 `play_after` 停在选流页。
#[test]
fn a_refused_status_after_a_small_direct_video_still_stops_at_streams() {
    let mut rig = Rig::new("late-refusal-small", quick());
    let id = rig.paste("watch/1");
    rig.wait("网页打开", |rig| rig.host.open().contains(&id));
    rig.host.send(id, PageEvent::Navigated);
    rig.stream(id, "ad.mp4");
    // 等小直链先探测完成，再发 404 定论
    std::thread::sleep(Duration::from_millis(200));
    rig.host.send(id, PageEvent::Verdict(Verdict::Refused(404)));
    rig.status(id, &Status::Waiting(Ask::Stream));
    rig.wait("选流可选项", |rig| {
        matches!(
            rig.model.offer(id),
            Some(Offer::Streams(options))
                if options.len() == 1 && matches!(options[0].probed, Ok(StreamMedia::File(_)))
        )
    });
}

/// 网页并发验收：默认 2 个网页名额下，先打开 2 个都会停在等用户点播放的网页，再加 1 个可自动检出的网页和 1 个直链
/// 文件；后两者无需暂停前两个即可完成，前两个保持等用户状态（未变为已暂停）且随后仍能在原任务继续下完，全程同时打开
/// 的内置网页绝不超过并发上限 2。
#[test]
fn idle_waiting_pages_yield_to_auto_page_and_direct_file_then_resume_in_place() {
    let mut rig = Rig::new("yield-idle-pages", quick());
    let play = Status::Waiting(Ask::Page(PageAsk::Play));

    // 1. 先依次让 2 个网页进入等用户点播放（确保 first 先于 second 进入等用户），占满默认的 2 个网页名额
    let first = rig.paste("watch/1");
    rig.page_loaded(first);
    rig.status(first, &play);
    let second = rig.paste("watch/2");
    rig.page_loaded(second);
    rig.status(second, &play);
    assert_eq!(
        rig.host.open(),
        HashSet::from([first, second]),
        "前两个网页均开着等用户"
    );

    // 2. 不暂停前两个，再加 1 个可自动检出的网页和 1 个直链文件
    let auto_page = rig.paste("watch/3");
    let direct_file = rig.paste("ad.mp4");

    // 最早进入等用户的 first 自动让出网页名额（状态仍保持 Waiting(Page(Play))，绝不变为 Paused），auto_page 随即开页
    rig.wait("auto_page 打开网页且 first 保持等用户", |rig| {
        rig.host.open().contains(&auto_page) && !rig.host.open().contains(&first)
    });
    assert_eq!(rig.service.task(first).unwrap().status, play);
    assert_eq!(rig.service.stage(first).unwrap(), None);
    assert_eq!(rig.service.task(second).unwrap().status, play);
    assert!(
        rig.host.open().contains(&second),
        "只需腾出 1 个名额时，第二个等用户网页保持不关"
    );

    // auto_page 自动检出单条流并连同直链文件一起完成下载
    rig.host.send(auto_page, PageEvent::Navigated);
    rig.host.send(auto_page, PageEvent::Verdict(Verdict::Page));
    rig.host
        .send(auto_page, PageEvent::Title("自动检出网页".to_owned()));
    rig.stream(auto_page, "index.m3u8");

    rig.status(direct_file, &Status::Done);
    rig.status(auto_page, &Status::Done);
    assert!(rig.folder.join("ad.mp4").is_file());
    assert!(rig.folder.join("自动检出网页.mp4").is_file());

    // 再次确认前两个从未变成已暂停
    assert_eq!(rig.service.task(first).unwrap().status, play);
    assert_eq!(rig.service.task(second).unwrap().status, play);

    // 3. 前两个随后仍能在原任务继续并完成（first 重开网页点播放，second 直接在仍在开着的网页点播放）
    rig.service.resume(first).unwrap();
    rig.page_loaded(first);
    rig.status(first, &play);
    rig.host
        .send(first, PageEvent::Title("第一条原任务".to_owned()));
    rig.stream(first, "index.m3u8");
    rig.host
        .send(second, PageEvent::Title("第二条原任务".to_owned()));
    rig.stream(second, "index.m3u8");

    rig.status(first, &Status::Done);
    rig.status(second, &Status::Done);
    assert!(rig.folder.join("第一条原任务.mp4").is_file());
    assert!(rig.folder.join("第二条原任务.mp4").is_file());
    assert!(rig.host.open().is_empty());

    // 全程物理宿主与事件模型中同时打开的内置网页均不超过默认上限 2
    assert!(
        rig.host.state.lock().unwrap().peak <= 2,
        "宿主同时打开网页峰值超出上限"
    );
    assert!(rig.model.peak <= 2, "事件模型同时开页峰值超出上限");
}

#[test]
fn separate_tracks_require_an_unambiguous_player_or_an_explicit_choice() {
    let mut rig = Rig::new("page-tracks", quick());
    rig.service.set_confirm_before_start(true).unwrap();
    for (case, partners) in [
        ("other-frame", vec![("watch/2", "members/audio")]),
        (
            "conflict",
            vec![
                ("watch/1", "members/audio"),
                ("watch/1", "members/audio?alt"),
            ],
        ),
        ("shared-url", vec![("watch/1", "members/audio")]),
        ("one-player", vec![("watch/1", "members/audio")]),
    ] {
        let id = rig.paste("watch/1");
        rig.page_loaded(id);
        rig.host.send(id, PageEvent::Title(case.to_owned()));
        rig.stream(id, "members/video");
        rig.stream(id, "members/audio");
        rig.stream(id, "members/audio?alt");
        for (frame, audio) in partners {
            rig.host.send(
                id,
                PageEvent::Pair(Box::new((
                    rig.url(frame),
                    rig.url("members/video"),
                    rig.url(audio),
                ))),
            );
        }
        if case == "shared-url" {
            rig.stream(id, "members/video?alt");
            rig.host.send(
                id,
                PageEvent::Pair(Box::new((
                    rig.url("watch/1"),
                    rig.url("members/video?alt"),
                    rig.url("members/audio"),
                ))),
            );
            for path in ["members/video", "members/audio"] {
                rig.host.send(
                    id,
                    PageEvent::Stream(Box::new(Stream {
                        url: rig.url(path),
                        frame: Some(rig.url("watch/2")),
                        top: Some(rig.url("watch/1")),
                        agent: "FakeBrowser/1".to_owned(),
                        label: None,
                    })),
                );
            }
            rig.host.send(
                id,
                PageEvent::Pair(Box::new((
                    rig.url("watch/2"),
                    rig.url("members/video"),
                    rig.url("members/audio"),
                ))),
            );
        }
        rig.wait("分轨候选", |rig| {
            matches!(rig.model.offer(id), Some(Offer::Streams(_)))
        });
        let Some(Offer::Streams(options)) = rig.model.offer(id) else {
            unreachable!()
        };
        if case == "shared-url" {
            assert_eq!(options.len(), 6);
            assert_eq!(options[4].paired_audio, Some(5));
        } else {
            assert_eq!(options.len(), 3);
        }
        assert!(options[0].tracks().unwrap().video_only());
        assert!(options[1].tracks().unwrap().audio_only());
        assert_eq!(options[0].paired_audio, (case == "one-player").then_some(1));
        let choose = |index, audio| Answer::Tracks {
            index,
            audio,
            folder: None,
            name: None,
        };
        assert!(matches!(
            rig.service.choose(id, choose(1, Some(2))),
            Err(Error::InvalidInput(_))
        ));
        let answer = if case == "one-player" {
            Answer::Stream(0)
        } else {
            choose(0, Some(2))
        };
        rig.service.choose(id, answer).unwrap();
        rig.wait("合并确认", |rig| {
            matches!(
                rig.model.offer(id),
                Some(Offer::Confirm(Recognized::Paired { .. }))
            )
        });
        let output = rig.folder.join(case);
        let save = Answer::File {
            folder: output.clone(),
        };
        rig.service.choose(id, save.clone()).unwrap();
        rig.status(id, &Status::Done);
        let first = rig.service.task(id).unwrap();
        let file = first.spec.outputs()[0].to_owned();
        assert_eq!(file.parent().unwrap(), output);
        let kept = std::fs::read(&file).unwrap();
        let copy = rig
            .rt
            .block_on(rig.service.reselect_video(id, 2))
            .unwrap()
            .unwrap()
            .id;
        rig.wait("重选", |rig| {
            matches!(rig.model.offer(copy), Some(Offer::Streams(_)))
        });
        assert!(rig.host.open().is_empty());
        let Some(Offer::Streams(options)) = rig.model.offer(copy) else {
            unreachable!()
        };
        assert!(options[0].previous);
        assert_eq!(options[1].previous, case == "one-player");
        assert_eq!(options[2].previous, case != "one-player");
        assert_eq!(
            rig.service
                .task(copy)
                .unwrap()
                .spec
                .pending()
                .unwrap()
                .folder,
            output
        );
        rig.service.choose(copy, choose(0, None)).unwrap();
        rig.wait("仅画面", |rig| {
            matches!(
                rig.model.offer(copy),
                Some(Offer::Confirm(Recognized::File(_)))
            )
        });
        rig.service.choose(copy, save).unwrap();
        rig.status(copy, &Status::Done);
        assert_ne!(rig.service.task(copy).unwrap().spec.outputs()[0], file);
        assert_eq!(std::fs::read(file).unwrap(), kept);
    }
}
