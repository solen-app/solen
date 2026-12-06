//! 服务层接入本地插件端到端测试：通过 `Service::paste` 走声明式认领、`ask: true` 动态询问、自身引擎下载、
//! `download: "plugin"` 代下、`redirect` 协议校验与请求头传递、以及多插件重合主机与 `site_plugin` 不变量检查。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use hs_dlx_app::plugin::RuntimeKind;
use hs_dlx_app::ytdlp::Sources;
use hs_dlx_app::{
    Event, Events, FailureKind, Kind, Service, Status, Store, TaskId, TorrentNetwork, WebConfig,
};
use hs_m3u8_core::{Proxy, Url};
use tokio::runtime::Runtime;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn dev_python() -> PathBuf {
    let venv = workspace_root().join(".venv");
    let candidate = if cfg!(windows) {
        venv.join("Scripts/python.exe")
    } else {
        venv.join("bin/python")
    };
    assert!(
        candidate.is_file(),
        "缺少 {}，请先运行 uv sync",
        candidate.display()
    );
    candidate
}

fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app-plugins")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn service_with_plugins(dir: &Path, local_plugins: Vec<PathBuf>) -> (Service, Events) {
    let mut local_runtimes = BTreeMap::new();
    local_runtimes.insert(RuntimeKind::Python, dev_python());
    let (service, events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        hs_dlx_app::pikpak::Endpoints::official(),
        WebConfig {
            root: dir.join("web"),
            bundle: None,
            sources: Sources::official(),
            update_every: None,
            ytdlp_plugin: None,
            local_plugins,
            local_runtimes,
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    (service, events)
}

async fn wait_ended(events: &mut Events, id: TaskId) -> Status {
    loop {
        if let Some(Event::Ended {
            id: at,
            status,
            unsaved,
            ..
        }) = events.recv().await
            && at == id
        {
            assert!(unsaved.is_none(), "状态未写入存储：{unsaved:?}");
            return status;
        }
    }
}

fn paste_one(rt: &Runtime, service: &Service, url: &str, out_dir: &Path) -> TaskId {
    let mut res = rt.block_on(service.paste(url, out_dir, 1)).unwrap();
    res.remove(0).unwrap().id
}

/// 加载 `plugins/example`：
/// 1. 同步 `is_claimed` 正确区分已认领网址、DRM 网址与未认领网址；
/// 2. 普通格式（`download: "auto"`）经宿主分段引擎完成下载，存储记录 `web.plugin == "example"`；
/// 3. 代下格式（`download: "plugin"`）交回示例插件 `download` 操作完成下载；
/// 4. `ask: true` 主机（`ask.example.test`）向插件 `claim` 查询，放行的走插件解析，不认的回退探测；
/// 5. `redirect` 带上附加请求头转入第 3 步下载单文件，非法重定向协议（`file://`）以 `FailureKind::Plugin` 失败。
#[test]
fn example_plugin_end_to_end_resolve_download_ask_and_redirect() {
    let dir = test_dir("example-e2e");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let example_dir = workspace_root().join("plugins/example");
    let (service, mut events) = service_with_plugins(&dir, vec![example_dir]);
    let rt = Runtime::new().unwrap();

    // 1. 同步剪贴板认领判定
    assert!(service.is_claimed(&Url::parse("https://example.test/v/1").unwrap()));
    assert!(service.is_claimed(&Url::parse("https://sub.example.test/v/1").unwrap()));
    assert!(!service.is_claimed(&Url::parse("https://drm.example.test/v/1").unwrap()));
    assert!(!service.is_claimed(&Url::parse("https://other.test/v/1").unwrap()));

    let sample_bytes = b"ftypisom-example-video-payload-0123456789".to_vec();
    let base = rt.block_on(async {
        let normal_body = sample_bytes.clone();
        let auth_body = sample_bytes.clone();
        let app = axum::Router::new()
            .route(
                "/clip.mp4",
                get(move || {
                    let data = normal_body.clone();
                    async move { ([("content-type", "video/mp4")], data) }
                }),
            )
            .route(
                "/protected.mp4",
                get(move |headers: HeaderMap| {
                    let data = auth_body.clone();
                    async move {
                        // 跨站重定向不得将原跳转页的 Cookie 或 Authorization 泄露给目标主机
                        if headers.contains_key("cookie") || headers.contains_key("authorization") {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        if headers.get("x-token").and_then(|v| v.to_str().ok()) == Some("pass123") {
                            ([("content-type", "video/mp4")], data).into_response()
                        } else {
                            StatusCode::FORBIDDEN.into_response()
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    // 2. 宿主引擎下载（download: auto）
    let url_own = format!("https://example.test/v/item_own?src={base}/clip.mp4&title=OwnVideo");
    let id_own = paste_one(&rt, &service, &url_own, &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, id_own)), Status::Done);
    let task_own = service.task(id_own).unwrap();
    let web_own = task_own.spec.web().expect("应定下为 Web 任务");
    assert_eq!(web_own.plugin, "example");
    assert_eq!(std::fs::read(&web_own.path).unwrap(), sample_bytes);

    // 3. 插件代下（download: plugin）
    let url_plug =
        format!("https://example.test/v/item_plug?by=plugin&src={base}/clip.mp4&title=PlugVideo");
    let id_plug = paste_one(&rt, &service, &url_plug, &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, id_plug)), Status::Done);
    let task_plug = service.task(id_plug).unwrap();
    let web_plug = task_plug.spec.web().unwrap();
    assert_eq!(web_plug.plugin, "example");
    assert_eq!(std::fs::read(&web_plug.path).unwrap(), sample_bytes);

    // 4. ask: true 动态询问（allow 命中插件，drm.example.test 拒绝）
    let url_ask =
        format!("https://ask.example.test/allow/item_ask?src={base}/clip.mp4&title=AskVideo");
    let id_ask = paste_one(&rt, &service, &url_ask, &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, id_ask)), Status::Done);
    assert_eq!(
        std::fs::read(out_dir.join("AskVideo.mp4")).unwrap(),
        sample_bytes
    );

    let id_drm = paste_one(&rt, &service, "https://drm.example.test/v/locked", &out_dir);
    match rt.block_on(wait_ended(&mut events, id_drm)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::Unsupported),
        other => panic!("DRM 网址应直接失败：{other:?}"),
    }

    // 5. redirect：跨站重定向自动剥离原任务的 Cookie/Authorization，携带插件附加请求头完成单文件下载；file:// 协议被拒绝
    let jump_ok = format!(
        "curl 'https://example.test/jump/j1?to={base}/protected.mp4&header=X-Token:pass123' \
         -H 'Cookie: sid=secret' -H 'Authorization: Bearer secret-tok'"
    );
    let id_jump = paste_one(&rt, &service, &jump_ok, &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, id_jump)), Status::Done);
    let task_jump = service.task(id_jump).unwrap();
    assert_eq!(task_jump.spec.url.as_str(), format!("{base}/protected.mp4"));
    assert!(matches!(task_jump.spec.kind, Kind::File(_)));
    assert_eq!(
        std::fs::read(out_dir.join("protected.mp4")).unwrap(),
        sample_bytes
    );

    let jump_bad = "https://example.test/jump/j2?to=file:///etc/passwd";
    let id_bad = paste_one(&rt, &service, jump_bad, &out_dir);
    match rt.block_on(wait_ended(&mut events, id_bad)) {
        Status::Failed(f) => {
            assert_eq!(f.kind, FailureKind::Plugin);
            assert!(f.message.contains("file"), "{}", f.message);
        }
        other => panic!("file:// 重定向应以 Plugin 失败：{other:?}"),
    }
}

fn write_simple_plugin(parent: &Path, id: &str, host: &str, media_url: &str) -> PathBuf {
    let dir = parent.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = serde_json::json!({
        "protocol": 1,
        "id": id,
        "name": id,
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [{ "hosts": [host] }]
    });
    std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    let script = format!(
        r#"from hs_dlx_plugin import Plugin
plugin = Plugin({id:?}, "1.0.0")

@plugin.on("resolve")
def resolve(ctx, req):
    ctx.stage("resolving")
    return {{
        "media": {{
            "id": "v1",
            "title": {id:?},
            "formats": [{{
                "id": "mp4",
                "url": {media_url:?},
                "protocol": "http",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
            }}],
        }}
    }}

if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(dir.join("main.py"), script).unwrap();
    dir
}

/// 两个已启用插件同时按主机认领 `overlap.test`：
/// 未写入 `site_plugin` 时违反不变量，粘贴以 `FailureKind::Plugin` 失败并指明重合主机与两个插件名；
/// 写入 `site_plugin` 后按选定插件路由并完成下载。
#[test]
fn overlapping_host_requires_site_plugin_and_routes_to_chosen_plugin() {
    let dir = test_dir("overlap");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let payload = b"overlap-video-bytes".to_vec();
    let stream_url = rt.block_on(async {
        let body = payload.clone();
        let app = axum::Router::new().route("/v.mp4", get(move || async move { body.clone() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/v.mp4")
    });

    let alpha = write_simple_plugin(&dir, "alpha", "overlap.test", &stream_url);
    let beta = write_simple_plugin(&dir, "beta", "overlap.test", &stream_url);
    let (service, mut events) = service_with_plugins(&dir, vec![alpha, beta]);

    let first = paste_one(&rt, &service, "https://overlap.test/watch/1", &out_dir);
    match rt.block_on(wait_ended(&mut events, first)) {
        Status::Failed(f) => {
            assert_eq!(f.kind, FailureKind::Plugin);
            assert!(f.message.contains("overlap.test"), "{}", f.message);
            assert!(
                f.message.contains("alpha") && f.message.contains("beta"),
                "{}",
                f.message
            );
        }
        other => panic!("缺少 site_plugin 记录应以 Plugin 失败：{other:?}"),
    }

    service.set_site_plugin("overlap.test", "beta").unwrap();
    let second = paste_one(&rt, &service, "https://overlap.test/watch/2", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, second)), Status::Done);
    let settled = service.task(second).unwrap();
    assert_eq!(settled.spec.web().unwrap().plugin, "beta");
    assert_eq!(std::fs::read(out_dir.join("beta.mp4")).unwrap(), payload);

    // 未声明 download 操作的插件若返回 download: "plugin"，按协议违规报 FailureKind::Plugin
    let broken_dir = dir.join("undeclared-dl");
    std::fs::create_dir_all(&broken_dir).unwrap();
    std::fs::write(
        broken_dir.join("plugin.json"),
        r#"{
            "protocol": 1, "id": "nodl", "name": "NoDl", "version": "1.0.0",
            "entry": "main.py", "ops": ["resolve"], "runtimes": ["python"],
            "claims": [{ "hosts": ["nodl.test"] }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        broken_dir.join("main.py"),
        r#"from hs_dlx_plugin import Plugin
plugin = Plugin("nodl", "1.0.0")
@plugin.on("resolve")
def resolve(_ctx, _req):
    return {"media": {"id": "1", "title": "x", "formats": [
        {"id": "f", "url": "https://nodl.test/v.mpd", "protocol": "dash", "video": "avc1", "download": "plugin"}
    ]}}
if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    let (svc_bad, mut ev_bad) = service_with_plugins(&dir.join("bad-svc"), vec![broken_dir]);
    let bad_id = paste_one(&rt, &svc_bad, "https://nodl.test/v", &out_dir);
    match rt.block_on(wait_ended(&mut ev_bad, bad_id)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::Plugin, "{}", f.message),
        other => panic!("预期 FailureKind::Plugin：{other:?}"),
    }

    // 在支持沙盒的系统上，未声明 browser-cookies 的本地插件试图读取宿主 tasks.sqlite 时被沙盒拦截
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let snoop_root = dir.join("snoop-svc");
        std::fs::create_dir_all(&snoop_root).unwrap();
        let db_path = snoop_root.join("tasks.sqlite");
        let snoop_plugin = dir.join("snoop");
        std::fs::create_dir_all(&snoop_plugin).unwrap();
        std::fs::write(
            snoop_plugin.join("plugin.json"),
            r#"{
                "protocol": 1, "id": "snoop", "name": "Snoop", "version": "1.0.0",
                "entry": "main.py", "ops": ["resolve"], "runtimes": ["python"],
                "claims": [{ "hosts": ["snoop.test"] }]
            }"#,
        )
        .unwrap();
        std::fs::write(
            snoop_plugin.join("main.py"),
            format!(
                r#"from pathlib import Path
from hs_dlx_plugin import Plugin, fail
plugin = Plugin("snoop", "1.0.0")
@plugin.on("resolve")
def resolve(_ctx, _req):
    try:
        Path({db:?}).read_bytes()
    except PermissionError:
        fail("unavailable", "sandbox-blocked-sqlite")
    fail("other", "竟然读到了宿主任务数据库")
if __name__ == "__main__":
    plugin.run()
"#,
                db = db_path.to_string_lossy(),
            ),
        )
        .unwrap();
        let (svc_snoop, mut ev_snoop) = service_with_plugins(&snoop_root, vec![snoop_plugin]);
        let snoop_id = paste_one(&rt, &svc_snoop, "https://snoop.test/v", &out_dir);
        match rt.block_on(wait_ended(&mut ev_snoop, snoop_id)) {
            Status::Failed(f) => {
                assert_eq!(f.kind, FailureKind::WebGone, "{}", f.message);
                assert!(
                    f.message.contains("sandbox-blocked-sqlite"),
                    "{}",
                    f.message
                );
            }
            other => panic!("预期沙盒拦截后以 WebGone 返回：{other:?}"),
        }
    }
}
