//! 网页视频接进服务：插件目录里摆好一个轻量测试插件 `html5`（解析本地网页 `<video>` 下的 `<source>` 给出编号为 `0`、`1`
//! 的各路格式）与开发环境的 Python 符号链接，验证网页视频任务单路、转封装、双路合并、直链过期重解析、格式变化检测、
//! 请求头与扩展名校验、失败后网页登录与插件缺失提示流程。

use std::collections::BTreeMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hs_m3u8_core::Url;
use solen_plugin::{Bundle, Bundled, FormatKey, PluginError, Track};
use tokio::sync::mpsc;

use super::prepare::Entry;
use super::{Answer, Event, GitHub, Offer, PluginConfig, Service, Stage, Step, lock};
use crate::page::{Page, PageEvent, PageHost, PageSession};
use crate::plugins::{OfferState, PluginOffer, PluginSource, PluginState};
use crate::store::{self, NewPending, PluginRow, RowState, Slot};
use crate::task::{Draft, DraftKind, WebDraft};
use crate::web::Container;
use crate::{
    Action, Ask, Error, Failure, FailureKind, PagePace, Status, Store, TaskId, TorrentNetwork,
};

const TEST_PLUGIN: &str = "html5";

fn test_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("solen-web-tests-{}", std::process::id()))
        .join(format!("{name}-{seq}"));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn bundle() -> Bundle {
    let bundled = |executable: &str| Bundled {
        id: "test".to_owned(),
        bytes: Vec::new().into(),
        executable: executable.to_owned(),
    };
    Bundle {
        python: bundled("python/bin/python3"),
        quickjs: bundled("qjs"),
    }
}

/// 在 `plugins_root` 下摆好随带运行时符号链接与测试插件 `html5` 的 `v1` 版本目录，并在 `store` 中写入已安装记录。
fn lay_out(plugins_root: &Path, store: &mut Store) {
    let venv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv");
    let python = venv
        .join("bin/python")
        .canonicalize()
        .expect("先运行 uv sync");
    let py_bin = plugins_root.join("runtime/python-test/python/bin");
    std::fs::create_dir_all(&py_bin).unwrap();
    std::os::unix::fs::symlink(python, py_bin.join("python3")).unwrap();

    let qjs_dir = plugins_root.join("runtime/quickjs-test");
    std::fs::create_dir_all(&qjs_dir).unwrap();
    let qjs = qjs_dir.join("qjs");
    std::fs::write(
        &qjs,
        b"#!/bin/sh\n[ \"$1\" = --help ] && echo 'QuickJS-ng version 0.18.0' || echo 42\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&qjs, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let pkg = plugins_root
        .join("installed")
        .join(TEST_PLUGIN)
        .join("v1")
        .join("package");
    std::fs::create_dir_all(&pkg).unwrap();
    let manifest = serde_json::json!({
        "protocol": 1,
        "id": TEST_PLUGIN,
        "name": "HTML5 测试插件",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [
            { "hosts": ["claimed.example"] },
            { "hosts": ["open.spotify.com"], "refuse": "drm" }
        ]
    });
    std::fs::write(pkg.join("plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(
        pkg.join("main.py"),
        r#"import re
import urllib.error
import urllib.parse
import urllib.request
from solen_plugin import Plugin, fail

plugin = Plugin("html5", "1.0.0")

@plugin.on("resolve")
def resolve(ctx, req):
    ctx.stage("resolving")
    url = req["url"]
    headers = {}
    cookies = req.get("cookies") or []
    if cookies:
        headers["Cookie"] = "; ".join(f"{c['name']}={c['value']}" for c in cookies)
    request = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=10) as resp:
            html = resp.read().decode("utf-8", errors="replace")
    except urllib.error.URLError as exc:
        fail("network", str(exc))
    title_match = re.search(r"<title>(.*?)</title>", html)
    title = title_match.group(1) if title_match else "video"
    tags = re.findall(r'<source\s+([^>]+)>', html)
    formats = []
    for idx, attrs in enumerate(tags):
        src_match = re.search(r'src="([^"]+)"', attrs)
        if not src_match:
            continue
        src = src_match.group(1)
        full = urllib.parse.urljoin(url, src)
        path_part = urllib.parse.urlparse(full).path
        ext = path_part.rsplit(".", 1)[-1] if "." in path_part else "bin"
        vcodec = re.search(r'data-vcodec="([^"]+)"', attrs)
        acodec = re.search(r'data-acodec="([^"]+)"', attrs)
        proto = re.search(r'data-protocol="([^"]+)"', attrs)
        ext_attr = re.search(r'data-ext="([^"]+)"', attrs)
        if ext == "m3u8" and not proto and not vcodec and not acodec:
            formats.append({
                "id": str(idx),
                "url": full,
                "protocol": "hls",
                "ext": "m4a",
                "video": "none",
                "audio": "mp4a.40.2",
            })
        else:
            fmt = {
                "id": str(idx),
                "url": full,
                "protocol": proto.group(1) if proto else ("hls" if ext == "m3u8" else "http"),
                "ext": ext_attr.group(1) if ext_attr else ext,
            }
            if vcodec:
                fmt["video"] = vcodec.group(1)
            if acodec:
                fmt["audio"] = acodec.group(1)
            formats.append(fmt)
    return {
        "media": {
            "id": "page-1",
            "title": title,
            "source": "HTML5MediaEmbed",
            "formats": formats,
        }
    }

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let tx = store.transaction().unwrap();
    store::delete_plugin(&tx, TEST_PLUGIN).unwrap();
    store::put_plugin(
        &tx,
        &PluginRow {
            id: TEST_PLUGIN.to_owned(),
            state: RowState::Installed,
            source: PluginSource::Local { dir: pkg },
            installed: Some(Slot {
                version: "1.0.0".to_owned(),
                dir: "v1".to_owned(),
            }),
            previous: None,
            commit: None,
            skipped: None,
            enabled: true,
            auto_update: false,
            permissions: Vec::new(),
            settings: BTreeMap::new(),
            installed_at: 1,
        },
    )
    .unwrap();
    tx.commit().unwrap();
}

fn plugin_config(plugins_root: PathBuf, index_url: Url) -> PluginConfig {
    PluginConfig {
        root: plugins_root,
        bundle: Some(bundle()),
        repository: "solen-app/plugins".to_owned(),
        index: index_url,
        repo_index_base: None,
        official_mirror: None,
        index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
        package_timeouts: None,
        github: GitHub {
            api: Url::parse("http://127.0.0.1:9/").unwrap(),
            archive: Url::parse("http://127.0.0.1:9/").unwrap(),
        },
        legacy: None,
        update_every: None,
        host_compat: solen_plugin::HostCompat::current(),
    }
}

fn service(dir: &Path, plugins_root: PathBuf) -> Service {
    with_events(dir, plugins_root).0
}

fn with_events(dir: &Path, plugins_root: PathBuf) -> (Service, mpsc::UnboundedReceiver<Event>) {
    let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    lay_out(&plugins_root, &mut store);
    open_with_events(
        store,
        plugin_config(
            plugins_root,
            Url::parse("http://127.0.0.1:9/index.json").unwrap(),
        ),
    )
}

fn open_with_events(
    store: Store,
    config: PluginConfig,
) -> (Service, mpsc::UnboundedReceiver<Event>) {
    let (service, events) = Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        crate::pikpak::Endpoints::official(),
        config,
    )
    .unwrap();
    service.set_proxy(&hs_m3u8_core::Proxy::Direct).unwrap();
    (service, events)
}

/// 解析进程起不来（Python 还在而运行不了：被隔离、没了执行权限）：报插件坏了，状态随之记为坏了、不再拿它解析。
#[test]
fn plugins_that_cannot_start_are_marked_broken() {
    let dir = test_dir("broken");
    let root = dir.join("plugins");
    let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    lay_out(&root, &mut store);
    let python = root.join("runtime/python-test/python/bin/python3");
    std::fs::remove_file(&python).unwrap();
    std::fs::write(&python, b"").unwrap();
    let (service, _) = open_with_events(
        store,
        plugin_config(root, Url::parse("http://127.0.0.1:9/index.json").unwrap()),
    );
    let page = Url::parse("https://claimed.example/watch?v=x").unwrap();
    let runner = service.handle.shared.plugins.runner(TEST_PLUGIN).unwrap();
    let resolving = service
        .handle
        .shared
        .resolving_with(
            runner,
            page,
            &[],
            hs_m3u8_core::CancellationToken::new(),
            super::resolve::ResolveOptions {
                task_id: None,
                account_id: None,
                preference: crate::web::Preference::Compatible,
                max_height: None,
                route: Default::default(),
            },
        )
        .unwrap();
    let result = service.handle.shared.runtime.block_on(resolving);
    assert!(matches!(result, Err(PluginError::Broken(_))), "{result:?}");
    let info = service
        .plugins()
        .into_iter()
        .find(|p| p.id == TEST_PLUGIN)
        .unwrap();
    assert!(matches!(info.state, PluginState::Broken(_)));
    assert!(service.handle.shared.plugins.runner(TEST_PLUGIN).is_none());
}

/// 两路的样本：媒体测试样本里的两个 TS 分片（都有视频与音频）。
fn samples() -> (Vec<u8>, Vec<u8>) {
    let media = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a");
    (
        std::fs::read(media.join("seg0.ts")).unwrap(),
        std::fs::read(media.join("seg1.ts")).unwrap(),
    )
}

async fn start_page() -> Url {
    start_page_refusing(0).await.0
}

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
        source_page: None,
        source_browser: None,
        overwrite: false,
        auto_number: false,
        ask_duplicate: false,
        custom_name: None,
        plugin_account: None,
        kind: DraftKind::Web(Box::new(WebDraft {
            plugin: TEST_PLUGIN.to_owned(),
            title: "两路".to_owned(),
            extractor: "HTML5MediaEmbed".to_owned(),
            video_id: "page-1".to_owned(),
            video,
            audio,
            container,
            ext: ext.to_owned(),
            subtitles: Vec::new(),
            subtitle_delivery: crate::SubtitleDelivery::Embed,
        })),
    }
}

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
        auto_categorize: false,
        source_page: None,
        source_browser: None,
        torrent: None,
        plugin_account: None,
    };
    let id = store::insert_pending(&tx, &pending, 1).unwrap();
    let task = store::get(&tx, id).unwrap().unwrap();
    shared
        .begin_flow(
            tx,
            super::AppliedUnsaved::default(),
            task,
            Entry::Settle(Box::new(draft)),
            true,
        )
        .unwrap();
    id
}

fn refused(service: &Service, draft: Draft) -> Error {
    let shared = service.handle.shared.clone();
    shared
        .runtime
        .clone()
        .block_on(shared.establish(draft, None, |_| unreachable!("应当定不下")))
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

#[test]
fn a_single_format_becomes_the_output() {
    let dir = test_dir("single");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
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

#[test]
fn a_single_format_is_repacked_when_asked() {
    let dir = test_dir("repack");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let folder = dir.join("out");
    let mut draft = web_draft(
        &base,
        folder.clone(),
        Some(key("0")),
        None,
        Container::Mp4,
        "mp4",
    );
    if let DraftKind::Web(web) = &mut draft.kind {
        web.title = "...".into();
    }
    let id = create(&service, draft);
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    let output = std::fs::read(folder.join("page.mp4")).unwrap();
    assert_eq!(&output[4..8], b"ftyp");
}

#[test]
fn video_and_audio_are_fetched_apart_and_merged() {
    let dir = test_dir("merged");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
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

#[test]
fn a_refused_link_is_resolved_again() {
    let dir = test_dir("relink");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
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

#[test]
fn a_format_not_recognized_fails_the_task_instead_of_taking_another() {
    let dir = test_dir("changed");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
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

#[test]
fn web_tasks_take_only_cookies() {
    let dir = test_dir("headers");
    let service = service(&dir, dir.join("plugins"));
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
    tabbed
        .headers
        .push(("Cookie".to_owned(), "a=b\tc".to_owned()));
    assert!(matches!(refused(&service, tabbed), Error::InvalidInput(_)));
}

#[test]
fn web_extensions_other_than_letters_and_digits_are_refused() {
    let dir = test_dir("ext");
    let service = service(&dir, dir.join("plugins"));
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

#[test]
fn a_stopped_merging_task_switches_to_matroska() {
    let dir = test_dir("matroska");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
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
    assert_eq!(switched.spec.title, "两路.mkv");
    assert!(matches!(switched.status, Status::Failed(_)));
    assert_eq!(service.task(ids[0]).unwrap().spec, switched.spec);
    assert!(matches!(
        service.switch_web_to_matroska(ids[1]),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn a_stopped_task_reports_what_it_has_saved() {
    let dir = test_dir("saved");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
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

/// 粘贴网页地址：先查已装插件认领与仓库索引。没有插件认领的不交给插件解析，直接取到网页后进入内置网页找流；
/// 标为 DRM 的网站不发请求即以不支持失败；仓库索引中有未安装插件认领时停下等待确认安装，选「不安装」则继续探测。
#[test]
fn a_pasted_page_is_claimed_before_it_is_fetched() {
    use axum::routing::get;
    let dir = test_dir("paste");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let page = base.join("page").unwrap();

    let index_json = serde_json::json!({
        "version": 1,
        "repository": "solen-app/plugins",
        "generated_at": 1_796_621_898,
        "plugins": [{
            "id": "remote-vid",
            "name": "远程视频插件",
            "author": "solen",
            "description": "测试索引推荐",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "permissions": [],
            "follow": null,
            "has_settings": false,
            "default_channel": "stable",
            "claims": [{ "hosts": ["localhost"] }],
            "channels": {
                "stable": {
                    "version": "1.0.0",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "url": "https://solen.example/remote-vid.zip",
                    "size": 1024,
                    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "wheels": {},
                    "updated_at": 1_796_621_898
                }
            },
            "readme_url": null,
            "history": []
        }]
    })
    .to_string();
    let index_url = runtime.block_on(async move {
        let app = axum::Router::new().route("/index.json", get(move || async move { index_json }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Url::parse(&format!("http://{addr}/index.json")).unwrap()
    });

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
    let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    lay_out(&dir.join("plugins"), &mut store);
    let (service, mut events) =
        open_with_events(store, plugin_config(dir.join("plugins"), index_url));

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

    // 仓库索引中有未安装的插件支持该主机：停在 Offer::Components，选 SkipInstall 则转走探测
    let remote_id = paste(&service, "http://localhost:9/v/1", &dir);
    assert_eq!(
        runtime.block_on(ended(&mut events, remote_id)),
        Status::Waiting(Ask::Components)
    );
    match service.stage(remote_id).unwrap() {
        Some(Stage::Asking(Offer::Components(PluginOffer {
            id,
            name,
            state: OfferState::Missing,
            ..
        }))) => {
            assert_eq!(id, "remote-vid");
            assert_eq!(name, "远程视频插件");
        }
        other => panic!("预期等待安装 remote-vid：{other:?}"),
    }
    service.choose(remote_id, Answer::SkipInstall).unwrap();
    let (_kind, _msg) = failed(runtime.block_on(ended(&mut events, remote_id)));
    runtime
        .block_on(service.discard(remote_id))
        .unwrap()
        .unwrap();
}

struct LoginHost {
    pages: Mutex<Vec<mpsc::UnboundedSender<PageEvent>>>,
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

async fn staged(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId, wanted: Option<&Stage>) {
    loop {
        match events.recv().await.expect("服务还在，事件通道不会关闭") {
            Event::Stage { id: at, stage } if at == id && stage.as_deref() == wanted => return,
            _ => {}
        }
    }
}

#[test]
fn a_failed_web_task_logs_in_through_a_page_and_resumes() {
    use axum::http::StatusCode;
    use axum::response::{Html, IntoResponse as _};
    use axum::routing::get;
    let dir = test_dir("login");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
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
    let login = Status::Failed(Failure {
        kind: FailureKind::WebLogin,
        message: "网站要求登录".to_owned(),
        detail: None,
    });
    let shared = &service.handle.shared;
    shared
        .write(|tx| store::set_status(tx, id, &login))
        .unwrap();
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

/// 浏览器登录信息被拒（`web-cookies-denied`）后，任务（含尚在准备阶段的 `Pending` 与已定稿的 `Web`）
/// 均可通过 `open_page` 转入内置网页登录，拿到网页 Cookie 并入请求头后自动继续。
#[test]
fn web_cookies_denied_task_can_switch_to_builtin_login_and_resume() {
    use axum::http::StatusCode;
    use axum::response::{Html, IntoResponse as _};
    use axum::routing::get;
    use std::sync::atomic::AtomicBool;

    let dir = test_dir("cookies-denied-login");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let allowed = Arc::new(AtomicBool::new(false));
    let base = runtime.block_on(async {
        let (a, _) = samples();
        let gate_page = allowed.clone();
        let gate_seg = allowed.clone();
        let gate_seg2 = allowed.clone();
        let app = axum::Router::new()
            .route(
                "/index.json",
                get(|| async { r#"{"version":1,"plugins":{}}"# }),
            )
            .route(
                "/page",
                get(move || async move {
                    if gate_page.load(Ordering::SeqCst) {
                        Html(
                            "<html><head><title>两路</title></head><body><video>\
                             <source src=\"/a.ts\" type=\"video/mp2t\"></video></body></html>",
                        )
                        .into_response()
                    } else {
                        StatusCode::FORBIDDEN.into_response()
                    }
                }),
            )
            .route(
                "/file.bin",
                get(move || async move {
                    if gate_seg.load(Ordering::SeqCst) {
                        (
                            [
                                (axum::http::header::CONTENT_TYPE, "application/octet-stream"),
                                (
                                    axum::http::header::CONTENT_DISPOSITION,
                                    "attachment; filename=\"file.bin\"",
                                ),
                            ],
                            vec![0xABu8; 2048],
                        )
                            .into_response()
                    } else {
                        StatusCode::FORBIDDEN.into_response()
                    }
                }),
            )
            .route(
                "/a.ts",
                get(move || async move {
                    if gate_seg2.load(Ordering::SeqCst) {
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
    let plugins_root = dir.join("plugins");
    let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    lay_out(&plugins_root, &mut store);
    let (service, mut events) = open_with_events(
        store,
        plugin_config(plugins_root, base.join("index.json").unwrap()),
    );
    let folder = dir.join("out");
    std::fs::create_dir_all(&folder).unwrap();
    let denied = Status::Failed(Failure {
        kind: FailureKind::WebCookiesDenied,
        message: "系统拒绝访问 Chrome 数据目录".to_owned(),
        detail: None,
    });

    // 1. 准备阶段（Pending）以 WebCookiesDenied 停下，改用内置网页登录并保留/合并 Cookie 后自动继续下载完成
    async fn timed<F: Future>(fut: F, label: &'static str) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(3), fut)
            .await
            .unwrap_or_else(|_| panic!("timeout at {label}"))
    }
    let pending_id = runtime
        .block_on(service.paste(base.join("file.bin").unwrap().as_str(), &folder, 1))
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .unwrap()
        .id;
    service.pause(pending_id);
    let _ = runtime.block_on(timed(
        ended(&mut events, pending_id),
        "initial pending paused",
    ));
    service
        .handle
        .shared
        .write(|tx| store::set_status(tx, pending_id, &denied))
        .unwrap();

    let open = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(LoginHost {
        pages: Mutex::new(Vec::new()),
        open: open.clone(),
        cookies: vec![crate::page::Cookie {
            name: "sid".to_owned(),
            value: "from-builtin".to_owned(),
            cross_site: false,
        }],
    });
    service.set_page_host(host, PagePace::default());
    assert!(
        service
            .actions(pending_id)
            .unwrap()
            .actions
            .contains(&Action::OpenPage)
    );

    let asking = Stage::Asking(Offer::Page(crate::PageAsk::Login));
    service.open_page(pending_id).unwrap();
    runtime.block_on(timed(
        staged(&mut events, pending_id, Some(&asking)),
        "pending asking 1",
    ));
    assert_eq!(open.load(Ordering::SeqCst), 1);
    assert_eq!(
        service.actions(pending_id).unwrap().actions,
        [Action::Pause, Action::Discard]
    );
    assert!(matches!(
        service.choose(pending_id, Answer::Headers(Vec::new())),
        Err(Error::Running(_))
    ));
    service.choose(pending_id, Answer::SkipLogin).unwrap();
    assert_eq!(
        runtime.block_on(timed(ended(&mut events, pending_id), "pending skip login")),
        denied
    );
    assert_eq!(open.load(Ordering::SeqCst), 0);

    service.open_page(pending_id).unwrap();
    runtime.block_on(timed(
        staged(&mut events, pending_id, Some(&asking)),
        "pending asking 2",
    ));
    allowed.store(true, Ordering::SeqCst);
    service.choose(pending_id, Answer::LoggedIn).unwrap();
    // 登录拿到 Cookie 后自动回到准备流程并持久化了 Cookie 请求头
    let after = runtime.block_on(timed(ended(&mut events, pending_id), "pending after login"));
    assert_eq!(after, Status::Done);
    assert_eq!(
        service.task(pending_id).unwrap().spec.headers,
        [("Cookie".to_owned(), "sid=from-builtin".to_owned())]
    );

    // 2. 已定稿（Web）任务以 WebCookiesDenied 停下，同样支持转入内置网页登录并继续下载完成
    allowed.store(false, Ordering::SeqCst);
    let web_id = create(
        &service,
        web_draft(
            &base,
            folder.join("web"),
            Some(key("0")),
            None,
            Container::Original,
            "ts",
        ),
    );
    let _ = runtime.block_on(timed(ended(&mut events, web_id), "initial web ended"));
    service
        .handle
        .shared
        .write(|tx| store::set_status(tx, web_id, &denied))
        .unwrap();
    assert!(
        service
            .actions(web_id)
            .unwrap()
            .actions
            .contains(&Action::OpenPage)
    );
    service.open_page(web_id).unwrap();
    runtime.block_on(timed(
        staged(&mut events, web_id, Some(&asking)),
        "web asking",
    ));
    allowed.store(true, Ordering::SeqCst);
    service.choose(web_id, Answer::LoggedIn).unwrap();
    assert_eq!(
        runtime.block_on(timed(ended(&mut events, web_id), "web after login")),
        Status::Done
    );
}

/// 网页视频从混流格式无损提取原音轨：仅保留音频流写出 `.m4a`，返回时长且无视频分辨率。
#[test]
fn single_muxed_web_format_extracts_audio_only_to_m4a() {
    let dir = test_dir("web-audio-extract");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base = runtime.block_on(start_page());
    let folder = dir.join("out");
    let id = create(
        &service,
        web_draft(
            &base,
            folder.clone(),
            None,
            Some(key("0")),
            Container::Mp4,
            "m4a",
        ),
    );
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    let task = service.task(id).unwrap();
    let finished = task.result.as_ref().unwrap();
    assert!(finished.resolution.is_none());
    assert!(finished.duration.is_some());
    let out = folder.join("两路.m4a");
    let bytes = std::fs::read(&out).unwrap();
    assert!(bytes.windows(4).any(|w| w == b"soun"));
    assert!(!bytes.windows(4).any(|w| w == b"vide"));
}

/// 升级前遗留的纯音频 HLS 网页任务（`media.hsdl/job.json` 记着 `audio_only = false` 且已有已完成分片）
/// 续传时不触发 `TracksMismatch`，直接复用已下载分片完成。
#[test]
fn legacy_hls_audio_lane_resumes_without_tracks_mismatch() {
    use axum::http::header;
    use axum::response::{Html, IntoResponse as _};
    use axum::routing::get;
    use tokio::sync::Notify;

    let dir = test_dir("legacy-hls-audio-resume");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let audio_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/fmp4_a/audio");
    let init = std::fs::read(audio_dir.join("init.mp4")).unwrap();
    let seg0 = std::fs::read(audio_dir.join("seg0.m4s")).unwrap();
    let seg1 = std::fs::read(audio_dir.join("seg1.m4s")).unwrap();
    let seg2 = std::fs::read(audio_dir.join("seg2.m4s")).unwrap();
    let done_hits = Arc::new(AtomicUsize::new(0));
    let gate_arrived = Arc::new(Notify::new());
    let gate_release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate_open = Arc::new(Notify::new());

    let base = runtime.block_on(async {
        let hits0 = done_hits.clone();
        let hits1 = done_hits.clone();
        let arrived = gate_arrived.clone();
        let release = gate_release.clone();
        let open = gate_open.clone();
        let playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXTINF:1,\nseg0.m4s\n#EXTINF:1,\nseg1.m4s\n#EXTINF:1,\nseg2.m4s\n#EXT-X-ENDLIST\n";
        let app = axum::Router::new()
            .route(
                "/page",
                get(|| async {
                    Html(
                        "<html><head><title>两路</title></head><body><video>\
                         <source src=\"/audio.m3u8\" type=\"application/vnd.apple.mpegurl\">\
                         </video></body></html>",
                    )
                }),
            )
            .route(
                "/audio.m3u8",
                get(move || async move {
                    (
                        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        playlist,
                    )
                        .into_response()
                }),
            )
            .route(
                "/init.mp4",
                get(move || {
                    let init = init.clone();
                    async move { init.into_response() }
                }),
            )
            .route(
                "/seg0.m4s",
                get(move || {
                    let seg0 = seg0.clone();
                    let hits = hits0.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        seg0.into_response()
                    }
                }),
            )
            .route(
                "/seg1.m4s",
                get(move || {
                    let seg1 = seg1.clone();
                    let hits = hits1.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        seg1.into_response()
                    }
                }),
            )
            .route(
                "/seg2.m4s",
                get(move || {
                    let seg2 = seg2.clone();
                    let arrived = arrived.clone();
                    let release = release.clone();
                    let open = open.clone();
                    async move {
                        arrived.notify_one();
                        while !release.load(Ordering::SeqCst) {
                            open.notified().await;
                        }
                        seg2.into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    });

    let folder = dir.join("out");
    let work_dir = folder.join("两路.m4a.hsdl");
    let media_dir = work_dir.join("media.hsdl");
    std::fs::create_dir_all(&work_dir).unwrap();

    // 先以 v0.6.1 的方式（audio_only = false）下载 seg0 并在 seg1 阻塞时取消，留下带已完成分片的旧 job.json
    runtime.block_on(async {
        let engine = hs_m3u8_core::Engine::new(NonZeroUsize::new(4).unwrap());
        let source = hs_m3u8_core::Source::new(base.join("audio.m3u8").unwrap());
        let mut output = hs_m3u8_core::OutputOptions::new(hs_m3u8_core::Target::File(
            hs_m3u8_core::MergedFile {
                path: work_dir.join("media.m4a"),
                container: hs_m3u8_core::remux::Container::Mp4,
            },
        ));
        output.work_dir = Some(media_dir.clone());
        let mut req = hs_m3u8_core::JobRequest::new(source, output);
        req.audio_only = false;
        let job = engine.start(req).unwrap();
        let control = job.control();
        let mut progress = control.progress();
        // 等待 seg0、seg1 落盘且 seg2 请求已到达门控
        gate_arrived.notified().await;
        while progress.borrow().segments.done < 2 {
            progress.changed().await.unwrap();
        }
        control.cancel();
        let res = job.wait().await;
        assert!(
            matches!(res, Err(hs_m3u8_core::Error::Cancelled)),
            "{res:?}"
        );
    });
    assert!(media_dir.join("job.json").is_file());
    assert_eq!(done_hits.load(Ordering::SeqCst), 2);

    // 放行 seg2 并清零计数；把已暂停的旧版纯音频 HLS 网页任务写入 store（指向上述 work_dir）并 resume
    done_hits.store(0, Ordering::SeqCst);
    gate_release.store(true, Ordering::SeqCst);
    gate_open.notify_waiters();

    let out = folder.join("两路.m4a");
    let audio_key = FormatKey {
        id: "0".to_owned(),
        ext: Some("m4a".to_owned()),
        video: Track::Absent,
        audio: Track::Codec("mp4a.40.2".to_owned()),
        height: None,
        language: None,
        size: None,
    };
    let spec = crate::TaskSpec {
        title: "两路.m4a".to_owned(),
        url: base.join("page").unwrap(),
        headers: Vec::new(),
        source_page: None,
        source_browser: None,
        kind: crate::Kind::Web(crate::WebSpec {
            plugin: TEST_PLUGIN.to_owned(),
            extractor: "HTML5MediaEmbed".to_owned(),
            video_id: "page-1".to_owned(),
            video: None,
            audio: Some(audio_key),
            container: Container::Mp4,
            path: out.clone(),
            subtitles: Vec::new(),
            subtitle_delivery: crate::SubtitleDelivery::Embed,
        }),
    };
    let id = service
        .handle
        .shared
        .write(|tx| {
            let pending = NewPending {
                title: &spec.title,
                url: &spec.url,
                headers: &spec.headers,
                folder: &folder,
                torrent: None,
                source_page: None,
                source_browser: None,
                auto_categorize: false,
                plugin_account: None,
            };
            let id = store::insert_pending(tx, &pending, 1)?;
            store::settle(tx, id, &spec, Some(&work_dir), None)?;
            store::set_status(tx, id, &Status::Paused)?;
            Ok(id)
        })
        .unwrap();
    service.resume(id).unwrap();
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    // 续传时核心最多重取 1 片核对内容一致性，不重下全部已完成分片，且不报 TracksMismatch
    assert_eq!(done_hits.load(Ordering::SeqCst), 1);
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(&bytes[4..8], b"ftyp");
    assert!(bytes.windows(4).any(|w| w == b"soun"));
    assert!(!bytes.windows(4).any(|w| w == b"vide"));
}

/// 从媒体测试样本提取出的纯视频（无音轨）MP4 字节。
fn video_only_mp4_sample() -> Vec<u8> {
    let dir = test_dir("video-only-sample");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/ts_a/seg0.ts");
    let out = dir.join("silent.mp4");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime
        .block_on(hs_m3u8_core::merge_files(
            vec![hs_m3u8_core::remux::FileInput {
                path: src,
                streams: hs_m3u8_core::remux::Streams::Video,
            }],
            out.clone(),
            hs_m3u8_core::remux::Container::Mp4,
            None,
            hs_m3u8_core::CancellationToken::new(),
            hs_m3u8_core::remux::WriteProgress::new(|_| {}),
        ))
        .unwrap();
    std::fs::read(&out).unwrap()
}

/// 单路无音轨视频（含明确 `Track::Absent` 与未标明 `Track::Unknown`）在封装为 MP4 或 MKV 时均应正常完成，
/// 不报「第 0 个输入里没有音频流」；正常双流单路视频仍保留音频；明确「只要音频」遇到无音轨视频仍明确报错。
#[test]
fn single_lane_video_without_audio_remuxes_while_audio_only_still_fails() {
    use axum::response::{Html, IntoResponse as _};
    use axum::routing::get;

    let silent_mp4 = video_only_mp4_sample();
    let (av_ts, _) = samples();
    let fmp4_video_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/fmp4_a/video");
    let hls_init = std::fs::read(fmp4_video_dir.join("init.mp4")).unwrap();
    let hls_seg0 = std::fs::read(fmp4_video_dir.join("seg0.m4s")).unwrap();
    let hls_seg1 = std::fs::read(fmp4_video_dir.join("seg1.m4s")).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let silent_for_http = silent_mp4.clone();
    let av_for_http = av_ts.clone();
    let base = runtime.block_on(async move {
        let app = axum::Router::new()
            .route(
                "/page",
                get(|| async {
                    Html(
                        "<html><head><title>无声视频</title></head><body><video>\
                         <source src=\"/silent-absent.mp4\" data-vcodec=\"avc1.640032\" data-acodec=\"none\" data-ext=\"mp4\">\
                         <source src=\"/silent-unknown.mp4\" data-ext=\"mp4\">\
                         <source src=\"/av.ts\" data-ext=\"ts\">\
                         <source src=\"/silent.m3u8\" data-protocol=\"hls\" data-vcodec=\"avc1.640032\" data-acodec=\"none\" data-ext=\"mp4\">\
                         <source src=\"/silent-unknown.m3u8\" data-protocol=\"hls\" data-ext=\"mp4\">\
                         </video></body></html>",
                    )
                }),
            )
            .route(
                "/silent-absent.mp4",
                get(move || {
                    let data = silent_for_http.clone();
                    async move { data.into_response() }
                }),
            )
            .route(
                "/silent-unknown.mp4",
                get(move || {
                    let data = silent_mp4.clone();
                    async move { data.into_response() }
                }),
            )
            .route(
                "/av.ts",
                get(move || {
                    let data = av_for_http.clone();
                    async move { data.into_response() }
                }),
            )
            .route(
                "/silent.m3u8",
                get(|| async {
                    "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
                     #EXT-X-MAP:URI=\"/hls/init.mp4\"\n\
                     #EXTINF:1.0,\n/hls/seg0.m4s\n\
                     #EXTINF:1.0,\n/hls/seg1.m4s\n\
                     #EXT-X-ENDLIST\n"
                }),
            )
            .route(
                "/silent-unknown.m3u8",
                get(|| async {
                    "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
                     #EXT-X-MAP:URI=\"/hls/init.mp4\"\n\
                     #EXTINF:1.0,\n/hls/seg0.m4s\n\
                     #EXTINF:1.0,\n/hls/seg1.m4s\n\
                     #EXT-X-ENDLIST\n"
                }),
            )
            .route(
                "/hls/init.mp4",
                get(move || {
                    let data = hls_init.clone();
                    async move { data.into_response() }
                }),
            )
            .route(
                "/hls/seg0.m4s",
                get(move || {
                    let data = hls_seg0.clone();
                    async move { data.into_response() }
                }),
            )
            .route(
                "/hls/seg1.m4s",
                get(move || {
                    let data = hls_seg1.clone();
                    async move { data.into_response() }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    });

    let dir = test_dir("silent-video-remux");
    let (service, mut events) = with_events(&dir, dir.join("plugins"));

    // 1. 明确无音轨（Track::Absent）封装为 MP4 与 MKV 均成功，且 MediaSummary 如实反映有视频无音频
    let absent_key = FormatKey {
        id: "0".to_owned(),
        ext: Some("mp4".to_owned()),
        video: Track::Codec("avc1.640032".to_owned()),
        audio: Track::Absent,
        height: None,
        language: None,
        size: None,
    };
    for (name, container, ext, magic) in [
        ("absent-mp4", Container::Mp4, "mp4", &b"ftyp"[..]),
        (
            "absent-mkv",
            Container::Matroska,
            "mkv",
            &[0x1a, 0x45, 0xdf, 0xa3][..],
        ),
    ] {
        let folder = dir.join(name);
        let id = create(
            &service,
            web_draft(
                &base,
                folder.clone(),
                Some(absent_key.clone()),
                None,
                container,
                ext,
            ),
        );
        assert_eq!(
            runtime.block_on(ended(&mut events, id)),
            Status::Done,
            "{name}"
        );
        let output = std::fs::read(folder.join(format!("两路.{ext}"))).unwrap();
        if container == Container::Mp4 {
            assert_eq!(&output[4..8], magic);
            assert!(output.windows(4).any(|w| w == b"vide"));
            assert!(!output.windows(4).any(|w| w == b"soun"));
        } else {
            assert_eq!(&output[0..4], magic);
        }
        let finished = service.task(id).unwrap().result.unwrap();
        assert!(finished.resolution.is_some());
        let media = finished.media.unwrap();
        assert!(matches!(media.video, crate::TrackOutcome::Present { .. }));
        assert_eq!(media.audio, crate::TrackOutcome::Absent);
    }

    // 2. 未标明音轨（Track::Unknown）但实际无音轨，封装为 MP4 自动回退仅封装视频流并成功
    let unknown_silent_key = FormatKey {
        id: "1".to_owned(),
        ext: Some("mp4".to_owned()),
        video: Track::Unknown,
        audio: Track::Unknown,
        height: None,
        language: None,
        size: None,
    };
    let folder = dir.join("unknown-silent-mp4");
    let id = create(
        &service,
        web_draft(
            &base,
            folder.clone(),
            Some(unknown_silent_key.clone()),
            None,
            Container::Mp4,
            "mp4",
        ),
    );
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    let output = std::fs::read(folder.join("两路.mp4")).unwrap();
    assert_eq!(&output[4..8], b"ftyp");
    assert!(output.windows(4).any(|w| w == b"vide"));
    assert!(!output.windows(4).any(|w| w == b"soun"));
    let media = service.task(id).unwrap().result.unwrap().media.unwrap();
    assert!(matches!(media.video, crate::TrackOutcome::Present { .. }));
    assert_eq!(media.audio, crate::TrackOutcome::Absent);

    // 3. 正常音画双流单路视频（Track::Unknown）封装为 MP4 仍保留音画双流
    let av_key = FormatKey {
        id: "2".to_owned(),
        ext: Some("ts".to_owned()),
        video: Track::Unknown,
        audio: Track::Unknown,
        height: None,
        language: None,
        size: None,
    };
    let folder = dir.join("av-single-mp4");
    let id = create(
        &service,
        web_draft(
            &base,
            folder.clone(),
            Some(av_key),
            None,
            Container::Mp4,
            "mp4",
        ),
    );
    assert_eq!(runtime.block_on(ended(&mut events, id)), Status::Done);
    let output = std::fs::read(folder.join("两路.mp4")).unwrap();
    assert_eq!(&output[4..8], b"ftyp");
    assert!(output.windows(4).any(|w| w == b"vide"));
    assert!(output.windows(4).any(|w| w == b"soun"));
    let media = service.task(id).unwrap().result.unwrap().media.unwrap();
    assert!(matches!(media.video, crate::TrackOutcome::Present { .. }));
    assert!(matches!(media.audio, crate::TrackOutcome::Present { .. }));

    // 5. HLS 单路无音轨视频（复现 x.com hls-4502：Track::Absent 与 Track::Unknown 均走 fetch_hls -> merge）
    for (name, id_str, video, audio) in [
        (
            "hls-silent-absent",
            "3",
            Track::Codec("avc1.640032".to_owned()),
            Track::Absent,
        ),
        ("hls-silent-unknown", "4", Track::Unknown, Track::Unknown),
    ] {
        let folder = dir.join(name);
        let hls_key = FormatKey {
            id: id_str.to_owned(),
            ext: Some("mp4".to_owned()),
            video,
            audio,
            height: None,
            language: None,
            size: None,
        };
        let id = create(
            &service,
            web_draft(
                &base,
                folder.clone(),
                Some(hls_key),
                None,
                Container::Mp4,
                "mp4",
            ),
        );
        assert_eq!(
            runtime.block_on(ended(&mut events, id)),
            Status::Done,
            "{name}"
        );
        let output = std::fs::read(folder.join("两路.mp4")).unwrap();
        assert_eq!(&output[4..8], b"ftyp");
        assert!(output.windows(4).any(|w| w == b"vide"));
        assert!(!output.windows(4).any(|w| w == b"soun"));
        let media = service.task(id).unwrap().result.unwrap().media.unwrap();
        assert!(matches!(media.video, crate::TrackOutcome::Present { .. }));
        assert_eq!(media.audio, crate::TrackOutcome::Absent);
    }

    // 4. 用户明确选择「只要音频」遇到无音轨视频时，明确失败且不产出成品文件
    let folder = dir.join("audio-only-silent");
    let id = create(
        &service,
        web_draft(
            &base,
            folder.clone(),
            None,
            Some(unknown_silent_key),
            Container::Mp4,
            "m4a",
        ),
    );
    match runtime.block_on(ended(&mut events, id)) {
        Status::Failed(failure) => {
            assert_eq!(failure.kind, FailureKind::Unrecoverable);
            assert!(
                failure.message.contains("没有音频流"),
                "unexpected failure: {}",
                failure.message
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!folder.join("两路.m4a").exists());
}

/// 直播端到端回归测试：
/// 1) 插件返回多条直播候选且首条 504 时，自动回退到下一条可用候选并完成探测与录制；
/// 2) 录制遇 0 分片或暂停且旧临时流地址失效后，点击 `resume` 自动通过认领插件重新解析 `source_page` 获取新流地址，
///    更新任务地址并成功录下分片写出可播放 MP4；
/// 3) 插件返回 `upcoming` 或主播下播（`not currently live`）时，精准归入 `live_offline_state` 并允许手动重试。
#[test]
fn live_stream_fallback_refresh_on_resume_and_offline_states() {
    let dir = test_dir("live-refresh");
    let root = dir.join("plugins");
    let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    lay_out(&root, &mut store);
    // 写入支持 live 状态、多候选与动态刷新地址的专用测试插件脚本
    let pkg = root.join("installed").join(TEST_PLUGIN).join("v1/package");
    std::fs::write(
        pkg.join("main.py"),
        r#"import json
import urllib.error
import urllib.request
from solen_plugin import Plugin, fail

plugin = Plugin("html5", "1.0.0")

@plugin.on("resolve")
def resolve(ctx, req):
    ctx.stage("resolving")
    url = req["url"]
    try:
        with urllib.request.urlopen(url, timeout=10) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.URLError as exc:
        fail("network", str(exc))
    if "error" in payload:
        fail(payload["error"]["kind"], payload["error"]["message"])
    return payload

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    let (service, events) = open_with_events(
        store,
        plugin_config(root, Url::parse("http://127.0.0.1:9/index.json").unwrap()),
    );
    service.set_confirm_before_start(false).unwrap();

    let (seg_bytes, _) = samples();
    // (resolve_calls, v1_expired, v1_media_fetches, v2_media_fetches)
    let state = Arc::new(Mutex::new((0usize, false, 0usize, 0usize)));
    let state_srv = state.clone();
    let seg_srv = seg_bytes.clone();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let base_srv = base.clone();

    let server = runtime.spawn(async move {
        use axum::body::Body;
        use axum::extract::Path as AxumPath;
        use axum::http::{StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;

        let s_room = state_srv.clone();
        let b_room = base_srv.clone();
        let room_handler = move |AxumPath(name): AxumPath<String>| {
            let s = s_room.clone();
            let b = b_room.clone();
            async move {
                match name.as_str() {
                    "upcoming" => Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "media": {
                                    "id": "up-1",
                                    "title": "Upcoming Show",
                                    "source": "LiveTest",
                                    "live": "upcoming",
                                    "formats": []
                                }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                    "offline" => Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "error": {
                                    "kind": "unavailable",
                                    "message": "[live] demo: The channel is not currently live"
                                }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                    _ => {
                        let mut guard = s.lock().unwrap();
                        guard.0 += 1;
                        let call = guard.0;
                        let payload = if call == 1 {
                            // 第一次解析：高码率候选 504、次候选为非直播垫片（应跳过）、第三候选指向真正直播流 v1
                            serde_json::json!({
                                "media": {
                                    "id": "room-1",
                                    "title": "Live Demo",
                                    "source": "LiveTest",
                                    "live": "live",
                                    "formats": [
                                        {
                                            "id": "hls-broken",
                                            "url": format!("{b}/broken.m3u8"),
                                            "protocol": "hls",
                                            "ext": "mp4",
                                            "video": "h264",
                                            "height": 1080,
                                            "bitrate": 3000.0
                                        },
                                        {
                                            "id": "hls-vod-bumper",
                                            "url": format!("{b}/bumper.m3u8"),
                                            "protocol": "hls",
                                            "ext": "mp4",
                                            "video": "h264",
                                            "height": 1080,
                                            "bitrate": 2000.0
                                        },
                                        {
                                            "id": "hls-v1",
                                            "url": format!("{b}/v1/master.m3u8"),
                                            "protocol": "hls",
                                            "ext": "mp4",
                                            "video": "h264",
                                            "height": 720,
                                            "bitrate": 1500.0
                                        }
                                    ]
                                }
                            })
                        } else {
                            // 重试刷新：返回带流 Cookie 的全新 v2 地址（动态码率不同，验证单变体 Best 不锁死且扩展 Cookie 零落盘）
                            serde_json::json!({
                                "media": {
                                    "id": "room-1",
                                    "title": "Live Demo",
                                    "source": "LiveTest",
                                    "live": "live",
                                    "formats": [
                                        {
                                            "id": "hls-v2",
                                            "url": format!("{b}/v2/master.m3u8"),
                                            "protocol": "hls",
                                            "ext": "mp4",
                                            "video": "h264",
                                            "height": 720,
                                            "bitrate": 1800.0,
                                            "cookie": "stream_token=secret-ephemeral"
                                        }
                                    ]
                                }
                            })
                        };
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(payload.to_string()))
                            .unwrap()
                    }
                }
            }
        };

        let s_v1 = state_srv.clone();
        let b_v1 = base_srv.clone();
        let v1_master = move || {
            let s = s_v1.clone();
            let b = b_v1.clone();
            async move {
                if s.lock().unwrap().1 {
                    return StatusCode::GONE.into_response();
                }
                let body = format!(
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1500000\n{b}/v1/media.m3u8\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                    .body(Body::from(body))
                    .unwrap()
            }
        };
        let s_v1m = state_srv.clone();
        let v1_media = move || {
            let s = s_v1m.clone();
            async move {
                let mut guard = s.lock().unwrap();
                if guard.1 {
                    return StatusCode::GONE.into_response();
                }
                guard.2 += 1;
                let fetches = guard.2;
                drop(guard);
                // 第 1 次（probe）与第 2 次（start 初始）不带 ENDLIST 以进入直播录制；第 3 次刷新带 ENDLIST，快速触发 0 分片 NothingToWrite
                let end = if fetches >= 3 { "#EXT-X-ENDLIST\n" } else { "" };
                let body = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\n/missing.ts\n{end}"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                    .body(Body::from(body))
                    .unwrap()
            }
        };

        let b_v2 = base_srv.clone();
        let v2_master = move || {
            let b = b_v2.clone();
            async move {
                let body = format!(
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1920000\n{b}/v2/media.m3u8\n"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                    .body(Body::from(body))
                    .unwrap()
            }
        };
        let s_v2m = state_srv.clone();
        let v2_media = move || {
            let s = s_v2m.clone();
            async move {
                let mut guard = s.lock().unwrap();
                guard.3 += 1;
                let fetches = guard.3;
                drop(guard);
                let end = if fetches >= 3 { "#EXT-X-ENDLIST\n" } else { "" };
                let body = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2.0,\n/seg.ts\n{end}"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                    .body(Body::from(body))
                    .unwrap()
            }
        };
        let seg_handler = move || {
            let bytes = seg_srv.clone();
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/MP2T")
                    .body(Body::from(bytes))
                    .unwrap()
            }
        };

        let app = axum::Router::new()
            .route("/room/{name}", get(room_handler))
            .route("/broken.m3u8", get(|| async { StatusCode::GATEWAY_TIMEOUT }))
            .route(
                "/bumper.m3u8",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                        .body(Body::from(
                            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/seg.ts\n#EXT-X-ENDLIST\n",
                        ))
                        .unwrap()
                }),
            )
            .route("/v1/master.m3u8", get(v1_master))
            .route("/v1/media.m3u8", get(v1_media))
            .route("/v2/master.m3u8", get(v2_master))
            .route("/v2/media.m3u8", get(v2_media))
            .route("/missing.ts", get(|| async { StatusCode::NOT_FOUND }))
            .route("/seg.ts", get(seg_handler));
        axum::serve(listener, app).await.unwrap();
    });

    // 把本地端口域名加入测试插件的认领范围
    {
        let mut store = lock(&service.handle.shared.store);
        let tx = store.transaction().unwrap();
        let pkg = dir
            .join("plugins/installed")
            .join(TEST_PLUGIN)
            .join("v1/package");
        let manifest = serde_json::json!({
            "protocol": 1,
            "id": TEST_PLUGIN,
            "name": "HTML5 测试插件",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["127.0.0.1"] }]
        });
        std::fs::write(pkg.join("plugin.json"), manifest.to_string()).unwrap();
        drop(tx);
    }
    // 重新打开以重新加载 claims 表
    drop(service);
    drop(events);
    let store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    let (service, mut events) = open_with_events(
        store,
        plugin_config(
            dir.join("plugins"),
            Url::parse("http://127.0.0.1:9/index.json").unwrap(),
        ),
    );
    service.set_confirm_before_start(false).unwrap();

    // A. 未开播（Live::Upcoming）与主播下播（UserNotLive）
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let add_url = |path: &str| {
        let intake = crate::Intake {
            url: Url::parse(&format!("{base}{path}")).unwrap(),
            headers: Vec::new(),
            post_body: None,
            folder: out_dir.clone(),
        };
        runtime
            .block_on(service.add(intake, 1))
            .unwrap()
            .unwrap()
            .id
    };
    let up_id = add_url("/room/upcoming");
    match runtime.block_on(ended(&mut events, up_id)) {
        Status::Failed(f) => {
            assert_eq!(
                crate::live_offline_state(&f),
                Some(crate::LiveOfflineState::Upcoming)
            );
            assert!(
                service
                    .actions(up_id)
                    .unwrap()
                    .actions
                    .contains(&Action::Resume)
            );
        }
        other => panic!("expected Failed(Upcoming), got {other:?}"),
    }

    let off_id = add_url("/room/offline");
    match runtime.block_on(ended(&mut events, off_id)) {
        Status::Failed(f) => {
            assert_eq!(
                crate::live_offline_state(&f),
                Some(crate::LiveOfflineState::Offline)
            );
            assert!(
                service
                    .actions(off_id)
                    .unwrap()
                    .actions
                    .contains(&Action::Resume)
            );
        }
        other => panic!("expected Failed(Offline), got {other:?}"),
    }

    // B. 首次解析：第一条 HLS 504 -> 自动回退到第二条 v1；v1 分片 404 后以 NothingToWrite 停下
    // 随后把 v1 置为 410 过期并调用 resume，验证自动重解析拿到 v2 并成功产出 MP4！
    let live_id = add_url("/room/live");
    match runtime.block_on(ended(&mut events, live_id)) {
        Status::Failed(f) => {
            assert_eq!(f.kind, FailureKind::NothingToWrite, "unexpected: {f:?}");
        }
        other => panic!("expected Failed(NothingToWrite), got {other:?}"),
    }
    let after_v1 = service.task(live_id).unwrap();
    assert!(
        after_v1.spec.url.as_str().ends_with("/v1/master.m3u8"),
        "should have fallen back from broken 504 candidate to v1, got {}",
        after_v1.spec.url
    );
    assert_eq!(
        after_v1.spec.source_page.as_ref().map(Url::as_str),
        Some(format!("{base}/room/live").as_str())
    );

    // 令旧 v1 地址彻底过期（返回 410），并模拟该任务持有扩展内存 Cookie，验证：
    // 1) 调用 resume 自动重新解析 source_page 切换到 v2 并录下成品；
    // 2) 扩展内存 Cookie 存在时，插件返回的 Cookie 绝不落盘到 SQLite `headers` 列。
    state.lock().unwrap().1 = true;
    lock(&service.handle.shared.extension_cookies).insert(
        live_id,
        super::ExtensionTaskCookies {
            site: "ext-origin.example".to_owned(),
            authorized_https: true,
            cookies: vec![solen_plugin::Cookie {
                domain: "ext-origin.example".to_owned(),
                include_subdomains: false,
                path: "/".to_owned(),
                secure: true,
                expires: None,
                name: "ext_sid".to_owned(),
                value: "never-persist".to_owned(),
            }],
        },
    );
    service.resume(live_id).unwrap();
    assert_eq!(runtime.block_on(ended(&mut events, live_id)), Status::Done);
    let after_v2 = service.task(live_id).unwrap();
    assert!(
        after_v2.spec.url.as_str().ends_with("/v2/master.m3u8"),
        "resume should have refreshed live stream URL to v2, got {}",
        after_v2.spec.url
    );
    assert!(
        !after_v2
            .spec
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie")
                || name.eq_ignore_ascii_case("cookie2")),
        "extension-cookie task must never persist Cookie headers to SQLite: {:?}",
        after_v2.spec.headers
    );
    let mp4 = std::fs::read(out_dir.join("Live Demo.mp4")).unwrap();
    assert_eq!(&mp4[4..8], b"ftyp");
    assert_eq!(state.lock().unwrap().0, 2);

    server.abort();
}

/// 网页非 DRM DASH 接管与异常 MPD 安全回退端到端测试：
/// 1) 合法非 DRM DASH 清单（`download: "plugin"` + `manifest_url` + `manifest_cookie`）由宿主 Rust `hs-m3u8` 引擎高速并发接管，
///    同源请求带 `manifest_cookie`，插件 `download` 回调计数严格为 0；
/// 2) 当 DASH 清单含不支持的 DRM 声明时自动回退至插件 `download` 链路并安全落盘，绝不静默损坏输出。
#[test]
fn web_non_drm_dash_takeover_and_fallback_to_plugin() {
    use axum::body::Body;
    use axum::extract::Path as AxumPath;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::Response;
    use axum::routing::get;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = test_dir("web-dash-takeover");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let plugins_root = dir.join("plugins");

    let dash_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/dash_dual");
    let sample_mp4 = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/media/fmp4_a/video/init.mp4");
    let sample_mp4_bytes = std::fs::read(&sample_mp4).unwrap();

    let seen_manifest_cookies = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let mpd_hits = Arc::new(AtomicUsize::new(0));
    let plugin_dl_hits = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let seen_srv = seen_manifest_cookies.clone();
    let mpd_hits_srv = mpd_hits.clone();
    let dash_dir_srv = dash_dir.clone();
    let plugin_dl_srv = plugin_dl_hits.clone();
    let sample_srv = sample_mp4_bytes.clone();
    let server = runtime.spawn(async move {
        let app = axum::Router::new()
            .route(
                "/dash/{name}",
                get(
                    move |AxumPath(name): AxumPath<String>, headers: HeaderMap| {
                        let dash_dir = dash_dir_srv.clone();
                        let seen = seen_srv.clone();
                        let hits = mpd_hits_srv.clone();
                        async move {
                            if name == "drm.mpd" {
                                let drm_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S">
  <Period id="0">
    <AdaptationSet contentType="video">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <Representation id="0" mimeType="video/mp4" codecs="avc1.64000c" bandwidth="291274" width="320" height="180">
        <SegmentTemplate timescale="12800" initialization="init-stream0.m4s" media="chunk-stream0-$Number%05d$.m4s" startNumber="1">
          <SegmentTimeline><S t="0" d="25600" r="1"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
                                return Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, "application/dash+xml")
                                    .body(Body::from(drm_xml))
                                    .unwrap();
                            }
                            if name == "test.mpd" {
                                hits.fetch_add(1, Ordering::SeqCst);
                                let cookie = headers
                                    .get(header::COOKIE)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned);
                                seen.lock().unwrap().push(cookie);
                            }
                            let bytes = std::fs::read(dash_dir.join(&name)).unwrap();
                            let ct = if name.ends_with(".mpd") {
                                "application/dash+xml"
                            } else {
                                "video/iso.segment"
                            };
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, ct)
                                .body(Body::from(bytes))
                                .unwrap()
                        }
                    },
                ),
            )
            .route(
                "/plugin-fallback/{fmt}",
                get(move |AxumPath(fmt): AxumPath<String>| {
                    let hits = plugin_dl_srv.clone();
                    let sample = sample_srv.clone();
                    async move {
                        hits.lock().unwrap().push(fmt);
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/mp4")
                            .body(Body::from(sample))
                            .unwrap()
                    }
                }),
            )
            .route("/watch/ok", get(|| async { "ok" }))
            .route("/watch/drm", get(|| async { "drm" }));
        axum::serve(listener, app).await.unwrap();
    });

    let mut store = Store::open(&dir.join("tasks.sqlite")).unwrap();
    lay_out(&plugins_root, &mut store);
    let pkg = plugins_root
        .join("installed")
        .join(TEST_PLUGIN)
        .join("v1/package");
    let manifest = serde_json::json!({
        "protocol": 1,
        "id": TEST_PLUGIN,
        "name": "DASH 测试插件",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve", "download"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["127.0.0.1"] }]
    });
    std::fs::write(pkg.join("plugin.json"), manifest.to_string()).unwrap();

    let py = format!(
        r#"import urllib.request
from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin("html5", "1.0.0")
BASE = {base:?}

@plugin.on("resolve")
def resolve(ctx, req):
    url = req["url"]
    if url.endswith("/watch/drm"):
        return {{
            "media": {{
                "id": "dash-drm",
                "title": "Dash DRM Fallback",
                "source": "DashTest",
                "formats": [{{
                    "id": "0",
                    "url": BASE + "/dash/drm.mpd",
                    "manifest_url": BASE + "/dash/drm.mpd",
                    "protocol": "dash",
                    "download": "plugin",
                    "ext": "mp4",
                    "video": "avc1.64000c",
                    "audio": "none",
                    "width": 320,
                    "height": 180,
                    "bitrate": 291.0,
                }}],
            }}
        }}
    return {{
        "media": {{
            "id": "dash-ok",
            "title": "Dash Own Takeover",
            "source": "DashTest",
            "formats": [
                {{
                    "id": "0",
                    "url": BASE + "/dash/chunk-stream0-00001.m4s",
                    "manifest_url": BASE + "/dash/test.mpd",
                    "manifest_cookie": "dash_tok=secret123",
                    "protocol": "dash",
                    "download": "plugin",
                    "ext": "mp4",
                    "video": "avc1.64000c",
                    "audio": "none",
                    "width": 320,
                    "height": 180,
                    "bitrate": 291.0,
                }},
                {{
                    "id": "1",
                    "url": BASE + "/dash/chunk-stream1-00001.m4s",
                    "manifest_url": BASE + "/dash/test.mpd",
                    "manifest_cookie": "dash_tok=secret123",
                    "protocol": "dash",
                    "download": "plugin",
                    "ext": "m4a",
                    "video": "none",
                    "audio": "mp4a.40.2",
                    "bitrate": 96.0,
                }},
            ],
        }}
    }}

@plugin.on("download")
def download(ctx, req):
    fmt_id = req["format"]["id"]
    with urllib.request.urlopen(BASE + "/plugin-fallback/" + fmt_id, timeout=10) as resp:
        data = resp.read()
    dest = Path(req["dir"]) / req["name"]
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(data)
    return {{"bytes": len(data)}}

if __name__ == "__main__":
    plugin.run()
"#,
        base = base,
    );
    std::fs::write(pkg.join("main.py"), py).unwrap();

    let (service, mut events) = open_with_events(
        store,
        plugin_config(
            plugins_root,
            Url::parse("http://127.0.0.1:9/index.json").unwrap(),
        ),
    );
    service.set_confirm_before_start(false).unwrap();

    // 1. 非 DRM DASH：由宿主 Rust 引擎直接接管拉取 MPD 与分片，插件 download 零调用，同源带 manifest_cookie
    let ok_task = runtime
        .block_on(service.paste(&format!("{base}/watch/ok"), &out_dir, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    let ok_status = match runtime.block_on(ended(&mut events, ok_task.id)) {
        Status::Waiting(Ask::Quality) => {
            service
                .choose(
                    ok_task.id,
                    Answer::Web {
                        choice: 0,
                        container: None,
                        subtitles: Vec::new(),
                        subtitle_delivery: crate::SubtitleDelivery::Embed,
                        folder: out_dir.clone(),
                    },
                )
                .unwrap();
            runtime.block_on(ended(&mut events, ok_task.id))
        }
        other => other,
    };
    assert_eq!(ok_status, Status::Done);
    assert!(
        mpd_hits.load(Ordering::SeqCst) >= 1,
        "宿主引擎应直接拉取了 test.mpd"
    );
    assert!(
        seen_manifest_cookies
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.as_deref() == Some("dash_tok=secret123")),
        "同源 manifest 请求应携带 manifest_cookie: {:?}",
        seen_manifest_cookies.lock().unwrap()
    );
    assert!(
        plugin_dl_hits.lock().unwrap().is_empty(),
        "非 DRM DASH 由宿主成功接管时不应调用插件 download，实际: {:?}",
        plugin_dl_hits.lock().unwrap()
    );
    let ok_mp4 = std::fs::read(out_dir.join("Dash Own Takeover.mp4")).unwrap();
    assert_eq!(&ok_mp4[4..8], b"ftyp");

    // 2. 含 DRM ContentProtection 的 MPD：宿主自动回退插件 download 并安全落盘
    let drm_task = runtime
        .block_on(service.paste(&format!("{base}/watch/drm"), &out_dir, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    let drm_status = match runtime.block_on(ended(&mut events, drm_task.id)) {
        Status::Waiting(Ask::Quality) => {
            service
                .choose(
                    drm_task.id,
                    Answer::Web {
                        choice: 0,
                        container: None,
                        subtitles: Vec::new(),
                        subtitle_delivery: crate::SubtitleDelivery::Embed,
                        folder: out_dir.clone(),
                    },
                )
                .unwrap();
            runtime.block_on(ended(&mut events, drm_task.id))
        }
        other => other,
    };
    assert_eq!(drm_status, Status::Done);
    assert_eq!(
        plugin_dl_hits.lock().unwrap().as_slice(),
        ["0"],
        "DRM DASH 应自动回退插件 download"
    );
    let fallback_bytes = std::fs::read(out_dir.join("Dash DRM Fallback.mp4")).unwrap();
    assert_eq!(fallback_bytes, sample_mp4_bytes);

    service.close().unwrap();
    server.abort();
}

/// 端到端验证通用插件字幕链路：
/// 1. 未开开始前确认时，自动选中人工字幕并默认软内封至 MP4（同源携带 Cookie，产物经 `solen_toolbox::probe` 真实核验含字幕流）；
/// 2. 显式多选 `.srt` + `.vtt` 字幕并以 `SubtitleDelivery::Both` 交付时，MP4 内封 2 条软字幕轨且同目录写出 2 份标准 `.srt` 并登记入 `sidecar_files`。
#[test]
fn web_plugin_subtitles_embed_and_sidecar_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("out");
    let plugins_root = dir.path().join("plugins");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut store = Store::open(&dir.path().join("tasks.sqlite")).unwrap();

    let mp4_bytes = video_only_mp4_sample();
    let srt_en = "1\n00:00:00,000 --> 00:00:01,500\nHello linguistics\n\n".to_owned();
    let vtt_es = "WEBVTT\n\n00:00:00.200 --> 00:00:01.800\n<b>Hola lingüística</b>\n\n".to_owned();
    let seen_sub_cookies = Arc::new(Mutex::new(Vec::<Option<String>>::new()));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (base, server) = {
        let mp4 = mp4_bytes.clone();
        let en = srt_en.clone();
        let es = vtt_es.clone();
        let cookies = Arc::clone(&seen_sub_cookies);
        runtime.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/video.mp4",
                    axum::routing::get({
                        let mp4 = mp4.clone();
                        move || {
                            let mp4 = mp4.clone();
                            async move { ([(axum::http::header::CONTENT_TYPE, "video/mp4")], mp4) }
                        }
                    }),
                )
                .route(
                    "/subs/en.srt",
                    axum::routing::get({
                        let en = en.clone();
                        let cookies = Arc::clone(&cookies);
                        move |headers: axum::http::HeaderMap| {
                            let en = en.clone();
                            let cookies = Arc::clone(&cookies);
                            async move {
                                let ck = headers
                                    .get(axum::http::header::COOKIE)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned);
                                cookies.lock().unwrap().push(ck);
                                (
                                    [(
                                        axum::http::header::CONTENT_TYPE,
                                        "text/plain; charset=utf-8",
                                    )],
                                    en,
                                )
                            }
                        }
                    }),
                )
                .route(
                    "/subs/es.vtt",
                    axum::routing::get({
                        let es = es.clone();
                        move || {
                            let es = es.clone();
                            async move {
                                (
                                    [
                                        (
                                            axum::http::header::CONTENT_TYPE,
                                            "text/vtt; charset=utf-8",
                                        ),
                                    ],
                                    es,
                                )
                            }
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (format!("http://{addr}"), task)
        })
    };

    lay_out(&plugins_root, &mut store);
    let pkg = plugins_root
        .join("installed")
        .join(TEST_PLUGIN)
        .join("v1/package");
    let manifest = serde_json::json!({
        "protocol": 1,
        "id": TEST_PLUGIN,
        "name": "Subtitle Test",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["127.0.0.1"] }]
    });
    std::fs::write(pkg.join("plugin.json"), manifest.to_string()).unwrap();
    let py = format!(
        r#"from solen_plugin import Plugin

plugin = Plugin("html5", "1.0.0")
BASE = {base:?}

@plugin.on("resolve")
def resolve(ctx, req):
    url = req["url"]
    is_both = url.endswith("/both")
    vid = "sub-both" if is_both else "sub-auto"
    title = "Subtitles Both" if is_both else "Subtitles Auto"
    return {{
        "media": {{
            "id": vid,
            "title": title,
            "source": "SubTest",
            "duration": 2.0,
            "formats": [
                {{
                    "id": "18",
                    "url": BASE + "/video.mp4",
                    "protocol": "http",
                    "ext": "mp4",
                    "video": "avc1.64000c",
                    "audio": "mp4a.40.2",
                    "width": 320,
                    "height": 180,
                    "size": {{"bytes": {mp4_len}, "exact": True}},
                }}
            ],
            "subtitles": [
                {{
                    "language": "en",
                    "name": "English",
                    "auto": False,
                    "ext": "srt",
                    "url": BASE + "/subs/en.srt",
                    "headers": {{
                        "X-Sub": "1",
                        "Accept-Encoding": "gzip, deflate",
                        "Range": "bytes=0-10",
                        "Cookie2": "bad=1",
                    }},
                    "cookie": "sub_tok=ok",
                }},
                {{
                    "language": "es",
                    "name": "Spanish",
                    "auto": False,
                    "ext": "vtt",
                    "url": BASE + "/subs/es.vtt",
                }},
            ],
        }}
    }}

if __name__ == "__main__":
    plugin.run()
"#,
        base = base,
        mp4_len = mp4_bytes.len(),
    );
    std::fs::write(pkg.join("main.py"), py).unwrap();

    let (service, mut events) = open_with_events(
        store,
        plugin_config(
            plugins_root,
            Url::parse("http://127.0.0.1:9/index.json").unwrap(),
        ),
    );
    service.set_confirm_before_start(false).unwrap();

    // 1. 自动直下：默认匹配首条人工字幕（en）并无损软封入 MP4
    let auto_task = runtime
        .block_on(service.paste(&format!("{base}/watch/auto"), &out_dir, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime.block_on(ended(&mut events, auto_task.id)),
        Status::Done
    );
    let auto_done = service.task(auto_task.id).unwrap();
    let auto_summary = auto_done
        .result
        .as_ref()
        .and_then(|r| r.media.as_deref())
        .expect("应生成 MediaSummary");
    assert_eq!(auto_summary.subtitle_tracks.len(), 1);
    assert!(auto_summary.sidecar_files.is_empty());
    let auto_mp4 = out_dir.join("Subtitles Auto.mp4");
    let probed_auto = solen_toolbox::probe_media(&auto_mp4).unwrap();
    let auto_sub_tracks: Vec<_> = probed_auto
        .tracks
        .iter()
        .filter(|t| t.kind == solen_toolbox::StreamKind::Subtitle)
        .collect();
    assert_eq!(
        auto_sub_tracks.len(),
        1,
        "自动直下产物 MP4 应内封 1 条软字幕轨"
    );
    assert_eq!(auto_sub_tracks[0].language.as_deref(), Some("eng"));
    assert!(
        seen_sub_cookies
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.as_deref() == Some("sub_tok=ok")),
        "同源字幕请求应携带 Cookie"
    );

    // 2. 确认选轨：同时选 en (.srt) 与 es (.vtt)，以 Both 交付（内封 2 轨 + 外挂 2 份 .srt）
    service.set_confirm_before_start(true).unwrap();
    let both_task = runtime
        .block_on(service.paste(&format!("{base}/watch/both"), &out_dir, 1))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime.block_on(ended(&mut events, both_task.id)),
        Status::Waiting(Ask::Quality)
    );
    service
        .choose(
            both_task.id,
            Answer::Web {
                choice: 0,
                container: Some(Container::Mp4),
                subtitles: vec![0, 1],
                subtitle_delivery: crate::SubtitleDelivery::Both,
                folder: out_dir.clone(),
            },
        )
        .unwrap();
    assert_eq!(
        runtime.block_on(ended(&mut events, both_task.id)),
        Status::Done
    );
    let both_done = service.task(both_task.id).unwrap();
    let both_summary = both_done
        .result
        .as_ref()
        .and_then(|r| r.media.as_deref())
        .expect("应生成 MediaSummary");
    assert_eq!(both_summary.subtitle_tracks.len(), 2);
    assert_eq!(both_summary.sidecar_files.len(), 2);
    for sidecar in &both_summary.sidecar_files {
        assert!(sidecar.is_file(), "外挂字幕应落盘：{}", sidecar.display());
    }
    let es_sidecar = std::fs::read_to_string(out_dir.join("Subtitles Both.es.srt")).unwrap();
    assert!(es_sidecar.contains("Hola lingüística"));
    assert!(es_sidecar.contains("00:00:00,200 --> 00:00:01,800"));
    let probed_both = solen_toolbox::probe_media(&out_dir.join("Subtitles Both.mp4")).unwrap();
    let both_sub_tracks: Vec<_> = probed_both
        .tracks
        .iter()
        .filter(|t| t.kind == solen_toolbox::StreamKind::Subtitle)
        .collect();
    assert_eq!(both_sub_tracks.len(), 2, "MP4 应内封 2 条软字幕轨");

    service.close().unwrap();
    server.abort();
}

/// 验证网页字幕默认预选、必选语言核验与 Answer::Web 边界拦截（重复下标、越界、纯音频、不支持内封的原格式）。
#[test]
fn web_subtitle_defaults_required_check_and_answer_validation() {
    use solen_plugin::{Format, Live, Media, Protocol, SubtitleTrack, Track};

    let make_media = |subtitles: Vec<SubtitleTrack>, formats: Vec<Format>| Media {
        source: "SubTest".to_owned(),
        id: "vid1".to_owned(),
        title: "Demo".to_owned(),
        page_url: None,
        duration: Some(10.0),
        thumbnail: None,
        live: Live::No,
        uploader: None,
        formats,
        subtitles,
        has_drm: false,
        warnings: Vec::new(),
        incomplete: false,
        cookies: Vec::new(),
        expected_checksum: None,
    };
    let vid_fmt = Format {
        id: "v1".to_owned(),
        url: "https://cdn.example/v.webm".to_owned(),
        protocol: Protocol::Http,
        ext: Some("webm".to_owned()),
        video: Track::Codec("vp09.00.10.08".to_owned()),
        audio: Track::Codec("opus".to_owned()),
        width: Some(1280),
        height: Some(720),
        fps: Some(30.0),
        bitrate: Some(1000.0),
        size: None,
        note: None,
        language: None,
        language_preference: None,
        dynamic_range: None,
        headers: Vec::new(),
        cookie: None,
        manifest_url: None,
        manifest_cookie: None,
        chunk_size: None,
        available_at: None,
        download: solen_plugin::DownloadBy::Auto,
        hooks: Vec::new(),
        segment_query: None,
        key_query: None,
    };
    let aud_fmt = Format {
        id: "a1".to_owned(),
        url: "https://cdn.example/a.m4a".to_owned(),
        protocol: Protocol::Http,
        ext: Some("m4a".to_owned()),
        video: Track::Absent,
        audio: Track::Codec("mp4a.40.2".to_owned()),
        width: None,
        height: None,
        fps: None,
        bitrate: Some(128.0),
        size: None,
        note: None,
        language: Some("en".to_owned()),
        language_preference: None,
        dynamic_range: None,
        headers: Vec::new(),
        cookie: None,
        manifest_url: None,
        manifest_cookie: None,
        chunk_size: None,
        available_at: None,
        download: solen_plugin::DownloadBy::Auto,
        hooks: Vec::new(),
        segment_query: None,
        key_query: None,
    };
    let subs = vec![
        SubtitleTrack {
            language: "en".to_owned(),
            name: Some("English".to_owned()),
            auto: false,
            ext: "srt".to_owned(),
            url: "https://cdn.example/en.srt".to_owned(),
            headers: Vec::new(),
            cookie: None,
        },
        SubtitleTrack {
            language: "zh-Hant".to_owned(),
            name: Some("繁體中文".to_owned()),
            auto: false,
            ext: "vtt".to_owned(),
            url: "https://cdn.example/zh-hant.vtt".to_owned(),
            headers: Vec::new(),
            cookie: None,
        },
        SubtitleTrack {
            language: "ja-orig".to_owned(),
            name: Some("Japanese".to_owned()),
            auto: true,
            ext: "vtt".to_owned(),
            url: "https://cdn.example/ja.vtt".to_owned(),
            headers: Vec::new(),
            cookie: None,
        },
    ];
    let media = make_media(subs, vec![vid_fmt, aud_fmt]);
    let choices = crate::web::choices(&media, crate::web::Preference::Compatible);
    let audio_idx = choices
        .iter()
        .position(|c| c.video.is_none())
        .expect("含纯音频档位");
    let resolved = crate::Resolved {
        plugin: "demo".to_owned(),
        media,
        choices,
        preferred: 0,
        account_id: None,
        freshness: None,
    };

    // 按界面语言匹配人工字幕
    assert_eq!(
        crate::default_web_subtitles(&resolved, 0, crate::Language::Hant, &[]),
        vec![1]
    );
    assert_eq!(
        crate::default_web_subtitles(&resolved, 0, crate::Language::English, &[]),
        vec![0]
    );
    // 必选语言：命中时返回命中列表，缺失时标记缺失；纯音频档位跳过必选字幕校验
    let check_ok = crate::resolve_required_web_tracks(&resolved, 0, &[], &["zh-Hant".to_owned()]);
    assert!(!check_ok.has_missing());
    assert_eq!(check_ok.matched_subtitle_indices, vec![1]);
    let check_miss = crate::resolve_required_web_tracks(&resolved, 0, &[], &["fr".to_owned()]);
    assert_eq!(check_miss.missing_subtitle_languages, vec!["fr"]);
    let check_audio =
        crate::resolve_required_web_tracks(&resolved, audio_idx, &[], &["fr".to_owned()]);
    assert!(!check_audio.has_missing());
    assert!(
        crate::default_web_subtitles(&resolved, audio_idx, crate::Language::English, &[])
            .is_empty()
    );

    // 全为自动字幕时默认选第 0 条
    let auto_only_media = make_media(
        vec![SubtitleTrack {
            language: "en-orig".to_owned(),
            name: None,
            auto: true,
            ext: "vtt".to_owned(),
            url: "https://cdn.example/en-orig.vtt".to_owned(),
            headers: Vec::new(),
            cookie: None,
        }],
        resolved.media.formats.clone(),
    );
    let auto_resolved = crate::Resolved {
        plugin: "demo".to_owned(),
        choices: crate::web::choices(&auto_only_media, crate::web::Preference::Compatible),
        media: auto_only_media,
        preferred: 0,
        account_id: None,
        freshness: None,
    };
    assert_eq!(
        crate::default_web_subtitles(&auto_resolved, 0, crate::Language::Hans, &[]),
        vec![0]
    );
}
