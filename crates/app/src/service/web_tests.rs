//! 网页视频接进服务：组件目录里摆好「装好的」组件（Python 与 yt-dlp 链到仓库开发环境 .venv 里的）。网页视频任务对着本地网页（`<video>` 里两个 `<source>`，yt-dlp 的通用解析器给出编号为
//! `0`、`1` 的两个格式）跑完整流程，准备时不解析这种网页，测试
//! 由 [`create`] 给出选好的画质。组件的下载与安装见 crates/ytdlp 的测试。符号链接只在类 Unix 系统上建。

use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hs_dlx_plugin::{FormatKey, PluginError, Track};
use hs_dlx_ytdlp::{Bundle, Bundled, Sources};
use hs_m3u8_core::Url;
use tokio::sync::mpsc;

use super::prepare::Entry;
use super::{Answer, Event, Offer, Service, Stage, Step, WebConfig, WebState, lock};
use crate::page::{Page, PageEvent, PageHost, PageSession};
use crate::store::{self, NewPending};
use crate::task::{Draft, DraftKind, WebDraft};
use crate::web::Container;
use crate::{
    Action, Ask, Error, Failure, FailureKind, PagePace, Status, Store, TaskId, TorrentNetwork,
    WebSpec,
};

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("hs-dlx-web-tests").join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 随应用带的运行时（内容用不到：组件已摆好，见 [`lay_out`]）。
fn bundle() -> Bundle {
    let bundled = |executable: &str| Bundled {
        id: "test".to_owned(),
        bytes: Vec::new().into(),
        executable: executable.to_owned(),
    };
    Bundle {
        python: bundled("python/bin/python3"),
        python_abi: "test".to_owned(),
        quickjs: bundled("qjs"),
    }
}

/// 在 `root` 下摆好装好的组件：Python 与 yt-dlp 链到开发环境的。
fn lay_out(root: &Path) {
    let venv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv");
    let python = venv
        .join("bin/python")
        .canonicalize()
        .expect("先运行 uv sync");
    let site = std::fs::read_dir(venv.join("lib"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("python3")
        })
        .unwrap()
        .join("site-packages");
    std::fs::create_dir_all(root.join("python-test/python/bin")).unwrap();
    std::os::unix::fs::symlink(python, root.join("python-test/python/bin/python3")).unwrap();
    std::fs::create_dir_all(root.join("quickjs-test")).unwrap();
    let qjs = root.join("quickjs-test/qjs");
    std::fs::write(
        &qjs,
        b"#!/bin/sh\n[ \"$1\" = --help ] && echo 'QuickJS-ng version 0.18.0' || echo 42\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&qjs, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::os::unix::fs::symlink(site, root.join("yt-dlp-dev")).unwrap();
    std::fs::write(
        root.join("state.json"),
        r#"{"yt_dlp":"dev","previous":null,"python":"test"}"#,
    )
    .unwrap();
}

fn service(dir: &Path, root: PathBuf) -> Service {
    with_events(dir, root).0
}

fn with_events(dir: &Path, root: PathBuf) -> (Service, mpsc::UnboundedReceiver<Event>) {
    let (service, events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        crate::pikpak::Endpoints::official(),
        WebConfig::for_ytdlp(
            root,
            Some(bundle()),
            Sources::official(),
            None,
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/yt-dlp"),
        ),
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
    (service, events)
}

/// 解析进程起不来（Python 还在而运行不了：被隔离、没了执行权限）：报组件坏了，状态随之记为坏了、不再拿它解析
/// （要重装）。
#[test]
fn components_that_cannot_start_are_marked_broken() {
    let dir = test_dir("broken");
    let root = dir.join("components");
    lay_out(&root);
    let python = root.join("python-test/python/bin/python3");
    std::fs::remove_file(&python).unwrap();
    std::fs::write(&python, b"").unwrap();
    let service = service(&dir, root);
    let page = Url::parse("https://www.youtube.com/watch?v=x").unwrap();
    let resolving = service
        .handle
        .shared
        .resolving(WebSpec::YT_DLP, page.clone(), &[])
        .unwrap();
    let result = service.handle.shared.runtime.block_on(resolving);
    assert!(matches!(result, Err(PluginError::Broken(_))), "{result:?}");
    assert!(matches!(*service.web_state().borrow(), WebState::Broken(_)));
    assert!(matches!(
        service.handle.shared.resolving(WebSpec::YT_DLP, page, &[]),
        Err(Error::WebNotReady)
    ));
}

/// 两路的样本：媒体测试样本里的两个 TS 分片（都有视频与音频）。
fn samples() -> (Vec<u8>, Vec<u8>) {
    let media = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a");
    (
        std::fs::read(media.join("seg0.ts")).unwrap(),
        std::fs::read(media.join("seg1.ts")).unwrap(),
    )
}

/// 本地网页 `/page`：`<video>` 里两个 `<source>`（`/a.ts`、`/b.ts`）。
async fn start_page() -> Url {
    start_page_refusing(0).await.0
}

/// 同 [`start_page`]，`/a.ts` 的前 `refusals` 次请求回 403（直链过期的样子）；另给网页被请求的次数。
async fn start_page_refusing(refusals: usize) -> (Url, Arc<AtomicUsize>) {
    use axum::http::StatusCode;
    use axum::response::{Html, IntoResponse as _};
    use axum::routing::get;
    let (a, b) = samples();
    let (pages, refused) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let seen = pages.clone();
    let app = axum::Router::new()
        .route(
            "/page",
            get(move || async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Html(
                    "<html><head><title>两路</title></head><body><video>\
                     <source src=\"/a.ts\" type=\"video/mp2t\"><source src=\"/b.ts\" type=\"video/mp2t\">\
                     </video></body></html>",
                )
            }),
        )
        .route(
            "/a.ts",
            get(move || async move {
                if refused.fetch_add(1, Ordering::SeqCst) < refusals {
                    StatusCode::FORBIDDEN.into_response()
                } else {
                    a.clone().into_response()
                }
            }),
        )
        .route("/b.ts", get(move || async move { b.clone().into_response() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, pages)
}

/// 本地网页上编号为 `id` 的格式（通用解析器只给扩展名）。
fn key(id: &str) -> FormatKey {
    FormatKey {
        id: id.to_owned(),
        ext: Some("ts".to_owned()),
        video: Track::Unknown,
        audio: Track::Unknown,
        height: None,
        language: None,
        size: None,
    }
}

fn web_draft(
    base: &Url,
    folder: PathBuf,
    video: Option<FormatKey>,
    audio: Option<FormatKey>,
    container: Container,
    ext: &str,
) -> Draft {
    Draft {
        url: base.join("page").unwrap(),
        headers: Vec::new(),
        folder,
        kind: DraftKind::Web(Box::new(WebDraft {
            plugin: WebSpec::YT_DLP.to_owned(),
            title: "两路".to_owned(),
            extractor: "HTML5MediaEmbed".to_owned(),
            video_id: "page-1".to_owned(),
            video,
            audio,
            container,
            ext: ext.to_owned(),
        })),
    }
}

/// 建一个没定下的任务，照 `draft` 定下并开始。
fn create(service: &Service, draft: Draft) -> TaskId {
    let shared = &service.handle.shared;
    let _entered = shared.runtime.enter();
    let mut store = lock(&shared.store);
    let tx = store.transaction().unwrap();
    let pending = NewPending {
        title: "网页",
        url: &draft.url,
        headers: &draft.headers,
        folder: &draft.folder,
        torrent: None,
    };
    let id = store::insert_pending(&tx, &pending, 1).unwrap();
    let task = store::get(&tx, id).unwrap().unwrap();
    shared
        .begin_flow(tx, Vec::new(), task, Entry::Settle(Box::new(draft)), true)
        .unwrap();
    id
}

/// 照 `draft` 定不下的原因。
fn refused(service: &Service, draft: Draft) -> Error {
    let shared = service.handle.shared.clone();
    shared
        .runtime
        .clone()
        .block_on(shared.establish(draft, |_, _, _| unreachable!("应当定不下")))
        .unwrap_err()
}

async fn ended(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> Status {
    loop {
        match events.recv().await.expect("服务还在，事件通道不会关闭") {
            Event::Ended {
                id: at,
                status,
                unsaved,
                ..
            } if at == id => {
                assert!(unsaved.is_none(), "没写进存储：{unsaved:?}");
                return status;
            }
            _ => {}
        }
    }
}

/// 只要一路：下完直接改名成输出，内容不动；任务目录随之删掉。
#[test]
fn a_single_format_becomes_the_output() {
    let dir = test_dir("single");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let folder = dir.join("out");
    let id = create(
        &service,
        web_draft(
            &base,
            folder.clone(),
            Some(key("0")),
            None,
            Container::Original,
            "ts",
        ),
    );
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    assert_eq!(service.task(id).unwrap().spec.title, "两路.ts");
    assert_eq!(std::fs::read(folder.join("两路.ts")).unwrap(), samples().0);
    assert!(!folder.join("两路.ts.hsdl").exists());
}

/// 只要一路、要转封装（交回 yt-dlp 下的 HLS 写出的是 TS）：下完转封装成 MP4。
#[test]
fn a_single_format_is_repacked_when_asked() {
    let dir = test_dir("repack");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let folder = dir.join("out");
    let draft = web_draft(
        &base,
        folder.clone(),
        Some(key("0")),
        None,
        Container::Mp4,
        "mp4",
    );
    let id = create(&service, draft);
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    let output = std::fs::read(folder.join("两路.mp4")).unwrap();
    assert_eq!(&output[4..8], b"ftyp");
}

/// 视频与另配的音频：各下一路再合并成 MP4（视频取第一路的、音频取第二路的）。
#[test]
fn video_and_audio_are_fetched_apart_and_merged() {
    let dir = test_dir("merged");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let folder = dir.join("out");
    let id = create(
        &service,
        web_draft(
            &base,
            folder.clone(),
            Some(key("0")),
            Some(key("1")),
            Container::Mp4,
            "mp4",
        ),
    );
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    let output = std::fs::read(folder.join("两路.mp4")).unwrap();
    assert_eq!(&output[4..8], b"ftyp");
    let done = service.task(id).unwrap();
    assert!(done.result.unwrap().resolution.is_some());
    assert!(!folder.join("两路.mp4.hsdl").exists());
}

/// 直链被拒（过期、与出口绑定）：重新解析换新的再下，不以 403 停下；一直被拒时以直链被拒停下（可继续）。
#[test]
fn a_refused_link_is_resolved_again() {
    let dir = test_dir("relink");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (name, refusals, pages) in [("once", 1, 2), ("always", usize::MAX, 4)] {
        let (base, seen) = runtime.block_on(start_page_refusing(refusals));
        let folder = dir.join(name);
        let id = create(
            &service,
            web_draft(
                &base,
                folder.clone(),
                Some(key("0")),
                None,
                Container::Original,
                "ts",
            ),
        );
        let status = runtime.block_on(ended(&mut events, id));
        assert_eq!(seen.load(Ordering::SeqCst), pages, "{name}");
        match (name, status) {
            ("once", Status::Done) => {
                assert_eq!(std::fs::read(folder.join("两路.ts")).unwrap(), samples().0);
            }
            ("always", Status::Failed(failure)) => {
                assert_eq!(failure.kind, FailureKind::WebDenied);
                assert!(failure.kind.retry_helps());
            }
            (name, other) => panic!("{name}：{other:?}"),
        }
    }
}

/// 认不出选中的格式：编号没了，或编号还在、属性不同（编号移了位）：以格式变了停下，不拿别的格式顶上。
#[test]
fn a_format_not_recognized_fails_the_task_instead_of_taking_another() {
    let dir = test_dir("changed");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let mut shifted = key("0");
    shifted.language = Some("ja".to_owned());
    for (name, format) in [("gone", key("9")), ("shifted", shifted)] {
        let id = create(
            &service,
            web_draft(
                &base,
                dir.join(name),
                Some(format),
                None,
                Container::Original,
                "ts",
            ),
        );
        match runtime.block_on(ended(&mut events, id)) {
            Status::Failed(failure) => {
                assert_eq!(failure.kind, FailureKind::WebChanged, "{name}");
                assert!(failure.kind.retry_helps());
            }
            other => panic!("{name} 应以格式变了停下：{other:?}"),
        }
        assert!(!dir.join(name).join("两路.ts").exists());
    }
}

/// 网页视频只带 Cookie。
#[test]
fn web_tasks_take_only_cookies() {
    let dir = test_dir("headers");
    let root = dir.join("components");
    lay_out(&root);
    let service = service(&dir, root);
    let mut draft = web_draft(
        &Url::parse("http://127.0.0.1:9/").unwrap(),
        dir.join("out"),
        Some(key("0")),
        None,
        Container::Original,
        "ts",
    );
    let mut tabbed = draft.clone();
    draft.headers.push(("Referer".to_owned(), "x".to_owned()));
    assert!(matches!(refused(&service, draft), Error::InvalidInput(_)));
    // Cookie 的值同换请求头时一样校验（制表符会让 cookies.txt 错列）
    tabbed
        .headers
        .push(("Cookie".to_owned(), "a=b\tc".to_owned()));
    assert!(matches!(refused(&service, tabbed), Error::InvalidInput(_)));
}

/// 扩展名拼进文件名：输出的与各路的只能是字母与数字。
#[test]
fn web_extensions_other_than_letters_and_digits_are_refused() {
    let dir = test_dir("ext");
    let root = dir.join("components");
    lay_out(&root);
    let service = service(&dir, root);
    let base = Url::parse("http://127.0.0.1:9/").unwrap();
    let mut traversal = key("0");
    traversal.ext = Some("../x".to_owned());
    for (video, ext) in [(key("0"), "../ts"), (key("0"), ""), (traversal, "ts")] {
        let draft = web_draft(
            &base,
            dir.join("out"),
            Some(video),
            None,
            Container::Original,
            ext,
        );
        assert!(
            matches!(refused(&service, draft), Error::InvalidInput(_)),
            "{ext}"
        );
    }
}

/// 改用 MKV：停着的、合并成 MP4 的任务容器与输出的扩展名随之改；只有一路的不合并，拒绝。
#[test]
fn a_stopped_merging_task_switches_to_matroska() {
    let dir = test_dir("matroska");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // 连不上：以网络失败停下
    let base = Url::parse("http://127.0.0.1:9/").unwrap();
    let mut ids = Vec::new();
    for (video, audio, container, ext) in [
        (Some(key("0")), Some(key("1")), Container::Mp4, "mp4"),
        (Some(key("0")), None, Container::Original, "ts"),
    ] {
        let draft = web_draft(&base, dir.join("out"), video, audio, container, ext);
        let id = create(&service, draft);
        assert!(matches!(
            runtime.block_on(ended(&mut events, id)),
            Status::Failed(_)
        ));
        ids.push(id);
    }
    let switched = service.switch_web_to_matroska(ids[0]).unwrap();
    let web = switched.spec.web().unwrap();
    assert_eq!(web.container, Container::Matroska);
    assert_eq!(web.path, dir.join("out").join("两路.mkv"));
    assert_eq!(service.task(ids[0]).unwrap().spec, switched.spec);
    assert!(matches!(
        service.switch_web_to_matroska(ids[1]),
        Err(Error::InvalidInput(_))
    ));
}

/// 停着的任务已下的：下完的一路按文件，没下完的按 yt-dlp 的 `.part`；不是网页视频任务的报错。
#[test]
fn a_stopped_task_reports_what_it_has_saved() {
    let dir = test_dir("saved");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = Url::parse("http://127.0.0.1:9/").unwrap();
    let draft = web_draft(
        &base,
        dir.join("out"),
        Some(key("0")),
        Some(key("1")),
        Container::Mp4,
        "mp4",
    );
    let id = create(&service, draft);
    assert!(matches!(
        runtime.block_on(ended(&mut events, id)),
        Status::Failed(_)
    ));
    let work_dir = service.task(id).unwrap().work_dir.unwrap();
    assert_eq!(
        runtime.block_on(service.inspect_web(id)).unwrap().unwrap(),
        0
    );
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(work_dir.join("video.ts"), vec![0; 100]).unwrap();
    std::fs::write(work_dir.join("audio.ts.part"), vec![0; 30]).unwrap();
    assert_eq!(
        runtime.block_on(service.inspect_web(id)).unwrap().unwrap(),
        130
    );
}

/// 粘贴网页地址：先查认领。没有插件认领的（本地网页只有通用解析器认得）不交给 yt-dlp，自己取到的是网页即到内置
/// 网页里找流——这里没有网页宿主，以「返回的是网页」失败，任务还没定下。标为 DRM 的网站不发请求即以不支持失败。
/// 组件没装时查不了认领：取到的是网页即停下等用户同意安装，可选项是组件的状态；不安装的照没人认领往下走。
#[test]
fn a_pasted_page_is_claimed_before_it_is_fetched() {
    let dir = test_dir("paste");
    let root = dir.join("components");
    lay_out(&root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let page = base.join("page").unwrap();
    let paste = |service: &Service, text: &str, dir: &Path| {
        let mut pasted = runtime
            .block_on(service.paste(text, &dir.join("out"), 1))
            .unwrap();
        pasted.remove(0).unwrap().id
    };
    let failed = |status: Status| match status {
        Status::Failed(failure) => (failure.kind, failure.message),
        other => panic!("应当失败：{other:?}"),
    };
    {
        let (service, mut events) = with_events(&dir, root);
        assert_eq!(
            *service.web_state().borrow(),
            WebState::Ready("dev".to_owned())
        );
        let id = paste(&service, page.as_str(), &dir);
        let (resolving, status) = runtime.block_on(async {
            let mut resolving = false;
            loop {
                match events.recv().await.unwrap() {
                    Event::Stage { id: at, stage } if at == id => {
                        resolving |= matches!(
                            stage.as_deref(),
                            Some(Stage::Working(Step::Resolving { .. }))
                        );
                    }
                    Event::Ended { id: at, status, .. } if at == id => {
                        return (resolving, status);
                    }
                    _ => {}
                }
            }
        });
        assert!(!resolving, "没有插件认领的网址不该交给插件解析");
        let (kind, message) = failed(status);
        assert_eq!(kind, FailureKind::Malformed);
        assert!(message.contains("没有内置网页"), "{message}");
        assert!(service.task(id).unwrap().spec.pending().is_some());

        let drm = paste(&service, "https://open.spotify.com/track/x", &dir);
        let (kind, message) = failed(runtime.block_on(ended(&mut events, drm)));
        assert_eq!(kind, FailureKind::Unsupported);
        assert!(message.contains("DRM"), "{message}");
    }

    let dir = test_dir("paste-missing");
    let (service, mut events) = with_events(&dir, dir.join("components"));
    let id = paste(&service, page.as_str(), &dir);
    assert_eq!(
        runtime.block_on(ended(&mut events, id)),
        Status::Waiting(Ask::Components)
    );
    assert_eq!(
        service.stage(id).unwrap(),
        Some(Stage::Asking(Offer::Components(WebState::Missing)))
    );
    service.choose(id, Answer::SkipInstall).unwrap();
    let (kind, message) = failed(runtime.block_on(ended(&mut events, id)));
    assert_eq!(kind, FailureKind::Malformed);
    assert!(message.contains("没有内置网页"), "{message}");
    assert_eq!(*service.web_state().borrow(), WebState::Missing);
    runtime.block_on(service.discard(id)).unwrap().unwrap();
}

/// 登录用的假宿主：开网页只是记下来；网页引擎里的 Cookie 由测试给。
struct LoginHost {
    /// 开着的网页各自的事件发送端
    pages: Mutex<Vec<mpsc::UnboundedSender<PageEvent>>>,
    /// 开着几个网页
    open: Arc<AtomicUsize>,
    cookies: Vec<crate::page::Cookie>,
}

struct LoginPage {
    open: Arc<AtomicUsize>,
    cookies: Vec<crate::page::Cookie>,
}

impl PageHost for LoginHost {
    fn open(&self, _: TaskId, _: &Url, _: &hs_m3u8_core::Proxy) -> Option<PageSession> {
        let (events, receiver) = mpsc::unbounded_channel();
        lock(&self.pages).push(events);
        self.open.fetch_add(1, Ordering::SeqCst);
        Some(PageSession {
            events: receiver,
            page: Box::new(LoginPage {
                open: self.open.clone(),
                cookies: self.cookies.clone(),
            }),
        })
    }
}

impl Page for LoginPage {
    fn cookies(
        &self,
        _: &Url,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<crate::page::Cookie>, String>> + Send>> {
        let cookies = self.cookies.clone();
        Box::pin(async move { Ok(cookies) })
    }
}

impl Drop for LoginPage {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 等到任务 `id` 的 [`Event::Stage`] 为 `wanted`。
async fn staged(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId, wanted: Option<&Stage>) {
    loop {
        match events.recv().await.expect("服务还在，事件通道不会关闭") {
            Event::Stage { id: at, stage } if at == id && stage.as_deref() == wanted => return,
            _ => {}
        }
    }
}

/// 定下的网页视频任务以要登录失败之后到网页里登录：经名额开网页、报出网页开着，任务的状态仍是失败，这期间只能
/// 放弃、继续报在运行。不登录了：网页关掉，任务照旧。登录好了：网页引擎里的 Cookie 并进任务的请求头（同名的换成新
/// 的），网页关掉，任务随即继续、下完。
#[test]
fn a_failed_web_task_logs_in_through_a_page_and_resumes() {
    use axum::http::StatusCode;
    use axum::response::{Html, IntoResponse as _};
    use axum::routing::get;
    let dir = test_dir("login");
    let root = dir.join("components");
    lay_out(&root);
    let (service, mut events) = with_events(&dir, root);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // `/a.ts` 在放行之前回 403：没登录时直链被拒的样子
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let base = runtime.block_on(async {
        let (a, _) = samples();
        let gate = allowed.clone();
        let app = axum::Router::new()
            .route(
                "/page",
                get(|| async {
                    Html(
                        "<html><head><title>两路</title></head><body><video>\
                         <source src=\"/a.ts\" type=\"video/mp2t\"></video></body></html>",
                    )
                }),
            )
            .route(
                "/a.ts",
                get(move || async move {
                    if gate.load(Ordering::SeqCst) {
                        a.clone().into_response()
                    } else {
                        StatusCode::FORBIDDEN.into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    });
    let folder = dir.join("out");
    let mut draft = web_draft(
        &base,
        folder.clone(),
        Some(key("0")),
        None,
        Container::Original,
        "ts",
    );
    draft.headers = vec![("Cookie".to_owned(), "sid=old; theme=dark".to_owned())];
    let id = create(&service, draft);
    assert!(matches!(
        runtime.block_on(ended(&mut events, id)),
        Status::Failed(_)
    ));
    // 真实的网站由 yt-dlp 报要登录；本地网页报不出，这里把失败改记成它
    let login = Status::Failed(Failure {
        kind: FailureKind::WebLogin,
        message: "网站要求登录".to_owned(),
    });
    let shared = &service.handle.shared;
    shared
        .write(|tx| store::set_status(tx, id, &login))
        .unwrap();
    // 没有网页宿主：没有「到网页里登录」，也开不了
    assert!(
        !service
            .actions(id)
            .unwrap()
            .actions
            .contains(&Action::OpenPage)
    );
    assert!(matches!(service.open_page(id), Err(Error::InvalidInput(_))));

    let cookie = |name: &str, value: &str| crate::page::Cookie {
        name: name.to_owned(),
        value: value.to_owned(),
        cross_site: false,
    };
    let open = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(LoginHost {
        pages: Mutex::new(Vec::new()),
        open: open.clone(),
        cookies: vec![cookie("sid", "new"), cookie("token", "t")],
    });
    service.set_page_host(host.clone(), PagePace::default());
    assert_eq!(service.actions(id).unwrap().actions[0], Action::OpenPage);
    let asking = Stage::Asking(Offer::Page(crate::PageAsk::Login));

    // 不登录了：网页关掉，任务照旧是要登录的失败
    service.open_page(id).unwrap();
    runtime.block_on(staged(&mut events, id, Some(&asking)));
    assert_eq!(open.load(Ordering::SeqCst), 1);
    assert_eq!(service.task(id).unwrap().status, login);
    assert_eq!(
        service.actions(id).unwrap().actions,
        [Action::Pause, Action::Discard]
    );
    assert!(matches!(service.resume(id), Err(Error::Running(_))));
    assert!(matches!(
        service.choose(id, Answer::Headers(Vec::new())),
        Err(Error::Running(_))
    ));
    service.choose(id, Answer::SkipLogin).unwrap();
    assert_eq!(runtime.block_on(ended(&mut events, id)), login);
    assert_eq!(open.load(Ordering::SeqCst), 0);
    assert_eq!(service.stage(id).unwrap(), None);

    // 登录好了：Cookie 并进请求头，任务继续、下完
    service.open_page(id).unwrap();
    runtime.block_on(staged(&mut events, id, Some(&asking)));
    allowed.store(true, Ordering::SeqCst);
    service.choose(id, Answer::LoggedIn).unwrap();
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    assert_eq!(open.load(Ordering::SeqCst), 0);
    assert_eq!(
        service.task(id).unwrap().spec.headers,
        [(
            "Cookie".to_owned(),
            "sid=new; theme=dark; token=t".to_owned()
        )]
    );
    assert_eq!(std::fs::read(folder.join("两路.ts")).unwrap(), samples().0);
}
