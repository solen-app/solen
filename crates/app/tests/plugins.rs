//! 服务层接入本地插件端到端测试：通过 `Service::paste` 走声明式认领、`ask: true` 动态询问、自身引擎下载、
//! `download: "plugin"` 代下、`redirect` 协议校验与请求头传递、以及多插件重合主机与 `site_plugin` 不变量检查。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use hs_m3u8_core::{Proxy, Url};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, Event, Events, FailureKind, GitHub, InstallFrom, Kind, PluginConfig, PluginState,
    Service, Status, Store, TaskId, TorrentNetwork,
};
use tokio::runtime::Runtime;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn runtime_bundle() -> Bundle {
    static BUNDLE: std::sync::OnceLock<Bundle> = std::sync::OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let dist = workspace_root().join("third_party/runtime/dist");
            let env = std::fs::read_to_string(dist.join("bundle.env"))
                .expect("缺少 third_party/runtime/dist/bundle.env，请先运行 make runtime");
            let get = |key: &str| {
                env.lines()
                    .find_map(|line| line.strip_prefix(&format!("{key}=")))
                    .unwrap_or_else(|| panic!("bundle.env 缺少 {key}"))
                    .to_owned()
            };
            let quickjs = get("QUICKJS_FILE");
            Bundle {
                python: Bundled {
                    id: get("PYTHON_ID"),
                    bytes: std::fs::read(dist.join("python.tar.zst")).unwrap().into(),
                    executable: get("PYTHON_EXECUTABLE"),
                },
                quickjs: Bundled {
                    id: get("QUICKJS_ID"),
                    bytes: std::fs::read(dist.join(&quickjs)).unwrap().into(),
                    executable: quickjs,
                },
            }
        })
        .clone()
}

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

fn test_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("solen-app-plugins-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn wait_plugin_ready(rt: &Runtime, service: &Service, events: &mut Events, id: &str) {
    rt.block_on(async {
        loop {
            if let Some(info) = service.plugins().into_iter().find(|p| p.id == id) {
                match info.state {
                    PluginState::Ready => return,
                    PluginState::Installing(_) | PluginState::Updating(_) => {}
                    other => panic!("插件 {id} 安装失败：{other:?}"),
                }
            }
            match events.recv().await {
                Some(_) => {}
                None => panic!("事件通道已关闭"),
            }
        }
    });
}

fn service_with_plugins(
    rt: &Runtime,
    dir: &Path,
    local_plugins: Vec<(String, PathBuf)>,
) -> (Service, Events) {
    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse("http://127.0.0.1:9/index.json").unwrap(),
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
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    for (id, path) in local_plugins {
        let inspection = rt
            .block_on(service.inspect_plugin(InstallFrom::Local(path.clone())))
            .unwrap()
            .unwrap();
        service
            .install_plugin(
                &id,
                InstallFrom::Local(path),
                Accept {
                    permissions: inspection.permissions,
                    sites: BTreeMap::new(),
                },
            )
            .unwrap();
        wait_plugin_ready(rt, &service, &mut events, &id);
    }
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
    let rt = Runtime::new().unwrap();
    let (service, mut events) =
        service_with_plugins(&rt, &dir, vec![("example".into(), example_dir)]);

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
    for task in [&task_own, &task_plug, &task_jump] {
        assert!(task.spec.source_page.is_some());
    }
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

    // 6. 批量预览后台探测处理 PluginResolved::Redirect：
    //    - 跨站跳转剥离原 cURL 的 Cookie 与 Authorization，并携带插件附加 X-Token 探测成功；
    //    - 自重定向环不重入插件认领，不会无界递归占死探测信号量；
    //    - 非法 file:// 重定向直接判为 Unusable 且不可勾选。
    let batch_redirect_input = [
        format!(
            "curl 'https://example.test/jump/b1?to={base}/protected.mp4&header=X-Token:pass123' \
             -H 'Cookie: sid=secret' -H 'Authorization: Bearer secret-tok'"
        ),
        "https://example.test/jump/b2?to=https://example.test/jump/b2".to_owned(),
        "https://example.test/jump/b3?to=file:///etc/passwd".to_owned(),
    ]
    .join("\n");
    let solen_app::SubmitOutcome::Batch(redir_batch) = rt
        .block_on(service.submit_text(
            &batch_redirect_input,
            Some("插件重定向预览".to_owned()),
            solen_app::BatchSource::Paste,
            &out_dir,
            true,
            100,
        ))
        .unwrap()
        .unwrap()
    else {
        panic!("3 条链接应进入批量预览");
    };
    let probed_redir = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let b = service.batch(redir_batch.id).unwrap();
            if b.items
                .iter()
                .all(|i| !matches!(i.probe_state, solen_app::BatchProbeState::Probing))
            {
                return b;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    });
    assert_eq!(
        probed_redir.items[0].probe_state,
        solen_app::BatchProbeState::Ready,
        "跨源重定向剥离 Cookie/Authorization 后 /protected.mp4 探测应就绪"
    );
    assert_eq!(
        probed_redir.items[0].media_kind,
        solen_app::BatchMediaKind::File
    );
    assert!(matches!(
        probed_redir.items[2].probe_state,
        solen_app::BatchProbeState::Unusable { .. }
    ));
    assert!(!probed_redir.items[2].can_check());
    let _ = rt
        .block_on(service.discard_batch(redir_batch.id))
        .unwrap()
        .unwrap();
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
        r#"from solen_plugin import Plugin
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
/// 安装第二个插件时未传 `sites` 则默认选中新装的 `beta`；显式调用 `set_site_plugin` 切换为 `alpha` 后路由随之改变。
#[test]
fn overlapping_host_routes_to_chosen_plugin_and_enforces_invariant() {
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
    let (service, mut events) = service_with_plugins(
        &rt,
        &dir,
        vec![("alpha".into(), alpha), ("beta".into(), beta)],
    );

    let first = paste_one(&rt, &service, "https://overlap.test/watch/1", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, first)), Status::Done);
    assert_eq!(
        service.task(first).unwrap().spec.web().unwrap().plugin,
        "beta"
    );

    service.set_site_plugin("overlap.test", "alpha").unwrap();
    let second = paste_one(&rt, &service, "https://overlap.test/watch/2", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, second)), Status::Done);
    let settled = service.task(second).unwrap();
    assert_eq!(settled.spec.web().unwrap().plugin, "alpha");
    assert_eq!(std::fs::read(out_dir.join("alpha.mp4")).unwrap(), payload);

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
        r#"from solen_plugin import Plugin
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
    let (svc_bad, mut ev_bad) =
        service_with_plugins(&rt, &dir.join("bad-svc"), vec![("nodl".into(), broken_dir)]);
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
from solen_plugin import Plugin, fail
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
        let (svc_snoop, mut ev_snoop) =
            service_with_plugins(&rt, &snoop_root, vec![("snoop".into(), snoop_plugin)]);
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

/// 用 `.venv` Python 生成 zip（返回字节与 SHA-256 十六进制字符串）。
fn make_zip(out_zip: &Path, entries: &[(&str, &[u8])]) -> (Vec<u8>, String) {
    let src_dir = out_zip.parent().unwrap().join("zip-stage");
    let _ = std::fs::remove_dir_all(&src_dir);
    for (rel, content) in entries {
        let p = src_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let out = std::process::Command::new(dev_python())
        .arg("-I")
        .arg("-c")
        .arg(
            r#"
import hashlib, sys, zipfile
from pathlib import Path
src, dest = Path(sys.argv[1]), Path(sys.argv[2])
with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for p in sorted(src.rglob("*")):
        if p.is_file():
            zf.write(p, arcname=p.relative_to(src).as_posix())
sys.stdout.write(hashlib.sha256(dest.read_bytes()).hexdigest())
"#,
        )
        .arg(&src_dir)
        .arg(out_zip)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sha = String::from_utf8(out.stdout).unwrap();
    let bytes = std::fs::read(out_zip).unwrap();
    let _ = std::fs::remove_dir_all(&src_dir);
    (bytes, sha)
}

/// 生成合规纯 Python wheel（`helper_pkg-1.0.0-py3-none-any.whl`），返回（文件名、字节、SHA-256）。
fn make_helper_wheel(dir: &Path) -> (String, Vec<u8>, String) {
    let filename = "helper_pkg-1.0.0-py3-none-any.whl".to_owned();
    let whl = dir.join(&filename);
    let out = std::process::Command::new(dev_python())
        .arg("-I")
        .arg("-c")
        .arg(
            r#"
import base64, hashlib, sys, zipfile
from pathlib import Path
dest = Path(sys.argv[1])
files = {
    "helper_pkg/__init__.py": b"TAG = 'dep1'\n",
    "helper_pkg-1.0.0.dist-info/METADATA": b"Metadata-Version: 2.1\nName: helper-pkg\nVersion: 1.0.0\n",
    "helper_pkg-1.0.0.dist-info/WHEEL": b"Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
}
recs = []
for name, data in files.items():
    d = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode("ascii")
    recs.append(f"{name},sha256={d},{len(data)}")
recs.append("helper_pkg-1.0.0.dist-info/RECORD,,")
files["helper_pkg-1.0.0.dist-info/RECORD"] = ("\n".join(recs) + "\n").encode("utf-8")
with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for name, data in files.items():
        zf.writestr(name, data)
sys.stdout.write(hashlib.sha256(dest.read_bytes()).hexdigest())
"#,
        )
        .arg(&whl)
        .output()
        .unwrap();
    assert!(out.status.success());
    let sha = String::from_utf8(out.stdout).unwrap();
    (filename, std::fs::read(&whl).unwrap(), sha)
}

/// 等待插件 `id` 完成安装或换版本（不再处于 `Pending`、`Installing` 或 `Updating`），返回最新状态。
fn wait_plugin_settled(
    rt: &Runtime,
    service: &Service,
    events: &mut Events,
    id: &str,
) -> solen_app::PluginInfo {
    rt.block_on(async {
        loop {
            if let Some(info) = service.plugins().into_iter().find(|p| p.id == id)
                && info.state != PluginState::Pending
                && !info.state.busy()
            {
                return info;
            }
            assert!(events.recv().await.is_some(), "事件通道意外关闭");
        }
    })
}

/// 完整插件生命周期测试：
/// 1. 仓库安装权限校验（未确认 `browser-cookies` 被拒、确认后装好带 wheel 的 `1.0.0`）；
/// 2. 五类设置项（`secret` 读取只返布尔值不返明文、子进程实际收到明文，动态 `choice` 经 `plugin_options` 获取，非法 `enum` 值拒绝）；
/// 3. 渠道切换（`stable` -> `nightly`）、手动更新到 `2.0.0`、离线回退到 `1.0.0`、以及自动更新跳过刚被回退的 `2.0.0`；
/// 4. 解析遇到 `other` 错误时，开启自动更新的插件自动升级到新发布的 `2.1.0` 并重试解析成功完成下载；
/// 5. 从模拟 GitHub 标签（annotated tag -> commit -> 归档子路径）安装插件；
/// 6. 停用后已定下任务继续报 `FailureKind::Plugin`（不给 `InstallPlugin` 按钮），重新启用后恢复下载；卸载连同 `data/` 一并删除。
#[test]
fn plugin_lifecycle_repo_github_local_channels_rollback_autoupdate_settings_and_permissions() {
    use solen_app::plugin::Permission;
    use solen_app::{Action, Error};
    use std::sync::{Arc, Mutex};

    let Some(target) = solen_app::plugin::TARGET else {
        return;
    };
    let dir = test_dir("lifecycle");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let media_bytes = b"ftypisom-lifecycle-video-payload".to_vec();
    let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let index_doc: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let gh_commit = "0123456789abcdef0123456789abcdef01234567";

    let base = rt.block_on(async {
        let f_map = files.clone();
        let idx_ref = index_doc.clone();
        let clip = media_bytes.clone();
        let app = axum::Router::new()
            .route(
                "/clip.mp4",
                get(move || {
                    let b = clip.clone();
                    async move { ([("content-type", "video/mp4")], b) }
                }),
            )
            .route(
                "/index.json",
                get(move || {
                    let doc = idx_ref.lock().unwrap().clone();
                    async move { ([("content-type", "application/json")], doc) }
                }),
            )
            .route(
                "/repos/org/third/commits/{tag}",
                get(
                    move |axum::extract::Path(tag): axum::extract::Path<String>| async move {
                        if tag == "v0.3.0" {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "sha": gh_commit })),
                            )
                                .into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    },
                ),
            )
            .fallback(get(move |uri: axum::http::Uri| {
                let data = f_map.lock().unwrap().get(uri.path()).cloned();
                async move {
                    match data {
                        Some(b) => (StatusCode::OK, b),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let (whl_name, whl_bytes, whl_sha) = make_helper_wheel(&dir);
    let whl_size = whl_bytes.len() as u64;
    files
        .lock()
        .unwrap()
        .insert(format!("/wheels/{whl_name}"), whl_bytes);

    let lock_text = serde_json::json!({
        target: [{
            "name": "helper-pkg",
            "version": "1.0.0",
            "filename": whl_name,
            "url": format!("{base}/wheels/{whl_name}"),
            "size": whl_size,
            "sha256": whl_sha,
        }]
    })
    .to_string();

    let make_repo_plugin = |ver: &str, supports_v21_page: bool| -> (Vec<u8>, String) {
        let manifest = serde_json::json!({
            "protocol": 1,
            "id": "repo-vid",
            "name": "Repo Video",
            "version": ver,
            "entry": "main.py",
            "ops": ["resolve", "options"],
            "runtimes": ["python"],
            "permissions": ["browser-cookies"],
            "requires": ["helper-pkg==1.0.0"],
            "claims": [{ "hosts": ["repovid.test"] }],
            "settings": [
                { "key": "prefix", "title": "前缀", "type": "string", "default": "vid" },
                { "key": "api_secret", "title": "密钥", "type": "secret" },
                { "key": "hd", "title": "高清", "type": "bool", "default": true },
                {
                    "key": "container",
                    "title": "封装",
                    "type": "enum",
                    "default": "mp4",
                    "options": [{ "value": "mp4", "label": "MP4" }, { "value": "mkv", "label": "MKV" }]
                },
                { "key": "profile", "title": "配置集", "type": "choice", "default": "default" }
            ]
        })
        .to_string();
        let script = format!(
            r#"from pathlib import Path
import helper_pkg
from solen_plugin import Plugin, fail

plugin = Plugin("repo-vid", {ver:?})

@plugin.on("options")
def on_options(_ctx, req):
    if req.get("key") == "profile":
        return {{"options": [
            {{"value": "default", "label": "默认配置", "enabled": True, "reason": None}},
            {{"value": "pro", "label": "专业配置", "enabled": True, "reason": None}},
        ]}}
    return {{"options": []}}

@plugin.on("resolve")
def on_resolve(ctx, req):
    Path(ctx.data_dir, "state.db").write_text("alive", encoding="utf-8")
    url = str(req.get("url") or "")
    if "/needs-v21" in url and not {supports}:
        fail("other", "旧版解析器不认识新版页面结构")
    sec = "hassec" if ctx.settings.get("api_secret") == "top-secret-99" else "nosec"
    pref = ctx.settings.get("prefix", "vid")
    prof = ctx.settings.get("profile", "default")
    return {{
        "media": {{
            "id": "rv1",
            "title": f"{{pref}}-{{sec}}-{{prof}}-{{helper_pkg.TAG}}-{ver}",
            "formats": [{{
                "id": "f1",
                "url": "{base}/clip.mp4",
                "protocol": "http",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
            }}],
        }}
    }}

if __name__ == "__main__":
    plugin.run()
"#,
            supports = if supports_v21_page { "True" } else { "False" },
        );
        make_zip(
            &dir.join(format!("repo-vid-{ver}.zip")),
            &[
                ("plugin.json", manifest.as_bytes()),
                ("main.py", script.as_bytes()),
                ("requirements.lock.json", lock_text.as_bytes()),
            ],
        )
    };

    let (v1_bytes, v1_sha) = make_repo_plugin("1.0.0", false);
    let (v2_bytes, v2_sha) = make_repo_plugin("2.0.0", false);
    let (v21_bytes, v21_sha) = make_repo_plugin("2.1.0", true);

    // GitHub 源码归档：单顶层目录 third-<commit>/plugins/gh/
    let gh_manifest = serde_json::json!({
        "protocol": 1,
        "id": "gh-plug",
        "name": "GitHub Plugin",
        "version": "0.3.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["ghplug.test"] }]
    })
    .to_string();
    let gh_py = format!(
        r#"from solen_plugin import Plugin
plugin = Plugin("gh-plug", "0.3.0")
@plugin.on("resolve")
def r(_c, _q):
    return {{"media": {{"id": "g1", "title": "from-gh", "formats": [
        {{"id": "f1", "url": "{base}/clip.mp4", "protocol": "http", "ext": "mp4", "video": "avc1", "audio": "mp4a"}}
    ]}}}}
if __name__ == "__main__":
    plugin.run()
"#
    );
    let (gh_zip, _) = make_zip(
        &dir.join("gh.zip"),
        &[
            ("third-0123/plugins/gh/plugin.json", gh_manifest.as_bytes()),
            ("third-0123/plugins/gh/main.py", gh_py.as_bytes()),
        ],
    );

    {
        let mut f = files.lock().unwrap();
        f.insert("/pkg/v1.zip".to_owned(), v1_bytes.clone());
        f.insert("/pkg/v2.zip".to_owned(), v2_bytes.clone());
        f.insert("/pkg/v21.zip".to_owned(), v21_bytes.clone());
        f.insert(format!("/org/third/zip/{gh_commit}"), gh_zip);
    }

    let build_index =
        |nightly_ver: &str, nightly_path: &str, nightly_len: usize, nightly_sha: &str| {
            serde_json::json!({
                "version": 1,
                "repository": "solen-app/plugins",
                "generated_at": 1_796_621_898,
                "plugins": [{
                    "id": "repo-vid",
                    "name": "Repo Video",
                    "ops": ["resolve", "options"],
                    "runtimes": ["python"],
                    "permissions": ["browser-cookies"],
                    "has_settings": true,
                    "default_channel": "stable",
                    "claims": [{ "hosts": ["repovid.test"] }],
                    "channels": {
                        "stable": {
                            "version": "1.0.0",
                            "commit": "1111111111111111111111111111111111111111",
                            "url": format!("{base}/pkg/v1.zip"),
                            "size": v1_bytes.len(),
                            "sha256": v1_sha,
                            "wheels": { target: { "count": 1, "size": whl_size } },
                            "updated_at": 1_796_621_898
                        },
                        "nightly": {
                            "version": nightly_ver,
                            "prerelease": true,
                            "commit": "2222222222222222222222222222222222222222",
                            "url": format!("{base}{nightly_path}"),
                            "size": nightly_len,
                            "sha256": nightly_sha,
                            "wheels": { target: { "count": 1, "size": whl_size } },
                            "updated_at": 1_796_621_999
                        }
                    },
                    "history": []
                }]
            })
            .to_string()
        };
    *index_doc.lock().unwrap() = build_index("2.0.0", "/pkg/v2.zip", v2_bytes.len(), &v2_sha);

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("{base}/index.json")).unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub {
                api: Url::parse(&format!("{base}/")).unwrap(),
                archive: Url::parse(&format!("{base}/")).unwrap(),
            },
            legacy: None,
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. inspect_plugin 返回权限与依赖大小；未确认 browser-cookies 安装失败
    let inspected = rt
        .block_on(service.inspect_plugin(InstallFrom::Repo {
            repository: None,
            id: "repo-vid".to_owned(),
            channel: None,
        }))
        .unwrap()
        .unwrap();
    assert_eq!(inspected.version, "1.0.0");
    assert_eq!(inspected.permissions, vec![Permission::BrowserCookies]);
    assert_eq!(inspected.dependencies, Some((1, whl_size)));

    service
        .install_plugin(
            "repo-vid",
            InstallFrom::Repo {
                repository: None,
                id: "repo-vid".to_owned(),
                channel: None,
            },
            Accept::default(),
        )
        .unwrap();
    let failed_info = wait_plugin_settled(&rt, &service, &mut events, "repo-vid");
    assert!(
        matches!(failed_info.state, PluginState::Failed(ref msg) if msg.contains("browser-cookies")),
        "{failed_info:?}"
    );
    assert!(failed_info.version.is_none());

    // 确认权限后安装成功
    service
        .install_plugin(
            "repo-vid",
            InstallFrom::Repo {
                repository: None,
                id: "repo-vid".to_owned(),
                channel: None,
            },
            Accept {
                permissions: vec![Permission::BrowserCookies],
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    let ready_info = wait_plugin_settled(&rt, &service, &mut events, "repo-vid");
    assert_eq!(ready_info.state, PluginState::Ready);
    assert_eq!(ready_info.version.as_deref(), Some("1.0.0"));

    // 2. 设置项：secret 初始为 false，写入后读取仍为布尔 true（不泄漏明文），动态 choice options 可查，非法 enum 被拒
    let sec_before = ready_info
        .settings
        .iter()
        .find(|s| s.def.key == "api_secret")
        .unwrap();
    assert_eq!(sec_before.value, serde_json::Value::Bool(false));

    assert!(matches!(
        service.set_plugin_setting(
            "repo-vid",
            "container",
            serde_json::Value::String("avi".to_owned())
        ),
        Err(Error::InvalidInput(_))
    ));
    let opts = rt
        .block_on(service.plugin_options("repo-vid", "profile"))
        .unwrap()
        .unwrap();
    assert_eq!(opts.len(), 2);
    assert_eq!(opts[1].value, "pro");

    service
        .set_plugin_setting(
            "repo-vid",
            "api_secret",
            serde_json::Value::String("top-secret-99".to_owned()),
        )
        .unwrap();
    service
        .set_plugin_setting(
            "repo-vid",
            "prefix",
            serde_json::Value::String("my".to_owned()),
        )
        .unwrap();
    service
        .set_plugin_setting(
            "repo-vid",
            "profile",
            serde_json::Value::String("pro".to_owned()),
        )
        .unwrap();
    let updated_info = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "repo-vid")
        .unwrap();
    let sec_after = updated_info
        .settings
        .iter()
        .find(|s| s.def.key == "api_secret")
        .unwrap();
    assert_eq!(sec_after.value, serde_json::Value::Bool(true));

    let t1 = paste_one(&rt, &service, "https://repovid.test/v/1", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, t1)), Status::Done);
    assert!(
        out_dir.join("my-hassec-pro-dep1-1.0.0.mp4").is_file(),
        "子进程应收到新设置与离线安装的依赖库"
    );

    // 3. 切换渠道到 nightly，更新到 2.0.0（无需重复传已授权限），再回退到 1.0.0，验证自动更新标记 skipped
    assert!(matches!(
        service.set_plugin_channel("repo-vid", "unknown-ch"),
        Err(Error::InvalidInput(_))
    ));
    service.set_plugin_channel("repo-vid", "nightly").unwrap();
    service
        .update_plugin("repo-vid", Accept::default())
        .unwrap();
    let info_v2 = wait_plugin_settled(&rt, &service, &mut events, "repo-vid");
    assert_eq!(info_v2.version.as_deref(), Some("2.0.0"));
    assert_eq!(info_v2.previous.as_deref(), Some("1.0.0"));

    service.rollback_plugin("repo-vid").unwrap();
    let rolled = wait_plugin_settled(&rt, &service, &mut events, "repo-vid");
    assert_eq!(rolled.version.as_deref(), Some("1.0.0"));
    assert_eq!(rolled.previous.as_deref(), Some("2.0.0"));
    let avail = rolled.update.expect("索引缓存中 nightly 有 2.0.0");
    assert_eq!(avail.version, "2.0.0");
    assert!(avail.skipped, "刚被回退换下的版本应标为 skipped");

    // 开启自动更新后，遇到只支持 2.1.0 的页面：当前索引仍是 skipped 的 2.0.0，故不会升回 2.0.0，任务失败
    service.set_plugin_auto_update("repo-vid", true).unwrap();
    let t_fail = paste_one(&rt, &service, "https://repovid.test/needs-v21", &out_dir);
    assert!(matches!(
        rt.block_on(wait_ended(&mut events, t_fail)),
        Status::Failed(_)
    ));
    assert_eq!(
        service
            .plugins()
            .into_iter()
            .find(|p| p.id == "repo-vid")
            .unwrap()
            .version
            .as_deref(),
        Some("1.0.0"),
        "自动更新必须跳过用户回退换下的 2.0.0"
    );

    // 4. 仓库 nightly 上架新版本 2.1.0：刷新索引后粘贴 /needs-v21，解析报 other 触发自动升级到 2.1.0 并重试成功！
    *index_doc.lock().unwrap() = build_index("2.1.0", "/pkg/v21.zip", v21_bytes.len(), &v21_sha);
    rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    let t_auto = paste_one(&rt, &service, "https://repovid.test/needs-v21", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, t_auto)), Status::Done);
    assert_eq!(
        service
            .plugins()
            .into_iter()
            .find(|p| p.id == "repo-vid")
            .unwrap()
            .version
            .as_deref(),
        Some("2.1.0")
    );
    assert!(out_dir.join("my-hassec-pro-dep1-2.1.0.mp4").is_file());

    // 5. 从 GitHub 标签安装插件
    let gh_from = InstallFrom::GitHub {
        repository: "org/third".to_owned(),
        tag: "v0.3.0".to_owned(),
        path: "plugins/gh".to_owned(),
    };
    let gh_inspected = rt
        .block_on(service.inspect_plugin(gh_from.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(gh_inspected.id, "gh-plug");
    assert_eq!(gh_inspected.commit.as_deref(), Some(gh_commit));
    service
        .install_plugin("gh-plug", gh_from, Accept::default())
        .unwrap();
    let gh_ready = wait_plugin_settled(&rt, &service, &mut events, "gh-plug");
    assert_eq!(gh_ready.version.as_deref(), Some("0.3.0"));
    let t_gh = paste_one(&rt, &service, "https://ghplug.test/v/1", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, t_gh)), Status::Done);
    assert_eq!(
        std::fs::read(out_dir.join("from-gh.mp4")).unwrap(),
        media_bytes
    );

    // 6. 停用插件后，已定下的 Web 任务继续运行以 FailureKind::Plugin 失败，且不提供 InstallPlugin 动作
    service.set_confirm_before_start(false).unwrap();
    let unreach_plug = write_simple_plugin(
        &dir,
        "toggle-vid",
        "togglevid.test",
        &format!("{base}/missing.mp4"),
    );
    service
        .install_plugin(
            "toggle-vid",
            InstallFrom::Local(unreach_plug),
            Accept::default(),
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "toggle-vid");
    let t_settled = paste_one(&rt, &service, "https://togglevid.test/v/1", &out_dir);
    assert!(matches!(
        rt.block_on(wait_ended(&mut events, t_settled)),
        Status::Failed(_)
    ));
    assert!(service.task(t_settled).unwrap().spec.web().is_some());

    service
        .set_plugin_enabled("toggle-vid", false, &BTreeMap::new())
        .unwrap();
    assert!(!service.can_install_for_task("toggle-vid"));
    service.resume(t_settled).unwrap();
    match rt.block_on(wait_ended(&mut events, t_settled)) {
        Status::Failed(f) => {
            assert_eq!(f.kind, FailureKind::Plugin);
            assert!(f.message.contains("已停用"), "{}", f.message);
        }
        other => panic!("停用插件后应以 Plugin 失败：{other:?}"),
    }
    assert!(
        !service
            .actions(t_settled)
            .unwrap()
            .actions
            .contains(&Action::InstallPlugin),
        "用户主动停用的插件不得把『安装并重试』当作主操作"
    );

    // 仓库中的 repo-vid 新版 3.0.0 新增认领已有通配重合（*.shared.test -> w1）下的子域 vip.shared.test：必须标为 confirm = true
    let w1 = write_claims_plugin(
        &dir,
        "w1",
        "1.0.0",
        &["*.shared.test"],
        "http://127.0.0.1:9/x",
    );
    let w2 = write_claims_plugin(
        &dir,
        "w2",
        "1.0.0",
        &["*.shared.test"],
        "http://127.0.0.1:9/x",
    );
    service
        .install_plugin("w1", InstallFrom::Local(w1), Accept::default())
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "w1");
    service
        .install_plugin(
            "w2",
            InstallFrom::Local(w2),
            Accept {
                permissions: Vec::new(),
                sites: BTreeMap::from([("*.shared.test".to_owned(), "w1".to_owned())]),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "w2");
    let mut idx_v3: serde_json::Value = serde_json::from_str(&build_index(
        "3.0.0",
        "/pkg/v21.zip",
        v21_bytes.len(),
        &v21_sha,
    ))
    .unwrap();
    idx_v3["plugins"][0]["claims"] =
        serde_json::json!([{ "hosts": ["repovid.test", "vip.shared.test"] }]);
    *index_doc.lock().unwrap() = idx_v3.to_string();
    rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    let v3_avail = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "repo-vid")
        .unwrap()
        .update
        .expect("应检测到 3.0.0 新版");
    assert_eq!(v3_avail.version, "3.0.0");
    assert!(
        v3_avail.confirm,
        "新介入已有父域重合的子域时必须要求用户确认"
    );

    // 卸载 repo-vid 并立即原地重装同一编号：后台删目录不会误删紧随其后的新装版本，旧 data/state.db 已被清理
    *index_doc.lock().unwrap() = build_index("2.1.0", "/pkg/v21.zip", v21_bytes.len(), &v21_sha);
    rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    let data_file = dir.join("plugins/installed/repo-vid/data/state.db");
    assert!(data_file.is_file());
    service.uninstall_plugin("repo-vid").unwrap();
    assert!(!service.plugins().iter().any(|p| p.id == "repo-vid"));
    service
        .install_plugin(
            "repo-vid",
            InstallFrom::Repo {
                repository: None,
                id: "repo-vid".to_owned(),
                channel: Some("stable".to_owned()),
            },
            Accept {
                permissions: vec![Permission::BrowserCookies],
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    let reinstalled = wait_plugin_settled(&rt, &service, &mut events, "repo-vid");
    assert_eq!(reinstalled.state, PluginState::Ready);
    assert_eq!(reinstalled.version.as_deref(), Some("1.0.0"));
    assert!(
        !data_file.exists(),
        "前序卸载应在新版本就位前清掉旧 data/state.db"
    );
    let t_re = paste_one(
        &rt,
        &service,
        "https://repovid.test/v/after-reinstall",
        &out_dir,
    );
    assert_eq!(rt.block_on(wait_ended(&mut events, t_re)), Status::Done);

    // 再次卸载并关闭服务后，磁盘上的 installed/repo-vid 完全不存在
    service.uninstall_plugin("repo-vid").unwrap();
    service.close().unwrap();
    assert!(!dir.join("plugins/installed/repo-vid").exists());
}

fn write_claims_plugin(
    parent: &Path,
    id: &str,
    ver: &str,
    hosts: &[&str],
    media_url: &str,
) -> PathBuf {
    let dir = parent.join(format!("{id}-{ver}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = serde_json::json!({
        "protocol": 1,
        "id": id,
        "name": id,
        "version": ver,
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [{ "hosts": hosts }]
    });
    std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    let script = format!(
        r#"from solen_plugin import Plugin
plugin = Plugin({id:?}, {ver:?})
@plugin.on("resolve")
def resolve(_ctx, _req):
    return {{"media": {{"id": "1", "title": "{id}-{ver}", "formats": [
        {{"id": "f", "url": {media_url:?}, "protocol": "http", "ext": "mp4", "video": "avc1", "audio": "mp4a"}}
    ]}}}}
if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(dir.join("main.py"), script).unwrap();
    dir
}

/// 三个插件在精确主机（`sub.multi.test`）与通配主机（`*.multi.test`）上交叉重合：
/// 经安装、更新（认领范围增减）、停用、重新启用、卸载的完整序列，每一步核对 `plugin_sites()` 不变量与实际网址路由。
#[test]
fn three_plugins_overlapping_exact_and_wildcard_hosts_preserve_site_plugin_invariant() {
    let dir = test_dir("three-overlaps");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let payload = b"multi-overlap-payload".to_vec();
    let stream_url = rt.block_on(async {
        let b = payload.clone();
        let app = axum::Router::new().route("/m.mp4", get(move || async move { b.clone() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/m.mp4")
    });

    // p1: *.multi.test
    // p2: *.multi.test, sub.multi.test
    // p3: sub.multi.test, extra.multi.test
    let p1 = write_claims_plugin(&dir, "p1", "1.0.0", &["*.multi.test"], &stream_url);
    let p2_v1 = write_claims_plugin(
        &dir,
        "p2",
        "1.0.0",
        &["*.multi.test", "sub.multi.test"],
        &stream_url,
    );
    let p3 = write_claims_plugin(
        &dir,
        "p3",
        "1.0.0",
        &["sub.multi.test", "extra.multi.test"],
        &stream_url,
    );

    let (service, mut events) = service_with_plugins(&rt, &dir, vec![("p1".into(), p1)]);
    assert!(service.plugin_sites().is_empty());

    // 装 p2，显式把 *.multi.test 指给 p1，sub.multi.test 未写则默认归新装的 p2
    service
        .install_plugin(
            "p2",
            InstallFrom::Local(p2_v1),
            Accept {
                permissions: Vec::new(),
                sites: BTreeMap::from([("*.multi.test".to_owned(), "p1".to_owned())]),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "p2");

    let check_invariant = |svc: &Service| {
        for site in svc.plugin_sites() {
            assert!(
                site.plugins.len() >= 2,
                "只有重合主机才应出现在 plugin_sites：{site:?}"
            );
            assert!(
                site.plugins.contains(&site.chosen),
                "chosen 必须在候选列表里：{site:?}"
            );
        }
    };
    check_invariant(&service);

    let route_of = |svc: &Service, ev: &mut Events, url: &str| -> String {
        let id = paste_one(&rt, svc, url, &out_dir);
        assert_eq!(rt.block_on(wait_ended(ev, id)), Status::Done);
        let plug = svc.task(id).unwrap().spec.web().unwrap().plugin.clone();
        rt.block_on(svc.forget(id)).unwrap().unwrap();
        plug
    };

    assert_eq!(
        route_of(&service, &mut events, "https://other.multi.test/1"),
        "p1"
    );
    assert_eq!(
        route_of(&service, &mut events, "https://sub.multi.test/1"),
        "p2"
    );

    // 装 p3（认 sub.multi.test 与 extra.multi.test，与 p1 的 *.multi.test 也在这两个子域上相交！）
    // sub.multi.test 此前已在 site_plugin 记为 p2（已有重合保留原选择），extra.multi.test 是新出现的重合（默认归新装的 p3）
    let inspected_p3 = rt
        .block_on(service.inspect_plugin(InstallFrom::Local(p3.clone())))
        .unwrap()
        .unwrap();
    assert!(!inspected_p3.overlaps.is_empty());
    service
        .install_plugin("p3", InstallFrom::Local(p3), Accept::default())
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "p3");
    check_invariant(&service);
    assert_eq!(
        route_of(&service, &mut events, "https://sub.multi.test/2"),
        "p2"
    );
    assert_eq!(
        route_of(&service, &mut events, "https://extra.multi.test/2"),
        "p3"
    );

    // 手动把 sub.multi.test 切给 p3，再切回 p2
    service.set_site_plugin("sub.multi.test", "p3").unwrap();
    check_invariant(&service);
    assert_eq!(
        route_of(&service, &mut events, "https://sub.multi.test/2b"),
        "p3"
    );
    service.set_site_plugin("sub.multi.test", "p2").unwrap();
    check_invariant(&service);
    assert_eq!(
        route_of(&service, &mut events, "https://sub.multi.test/3"),
        "p2"
    );

    // 更新 p2 到 v2.0.0：不再认领 sub.multi.test，只认 *.multi.test -> sub.multi.test 原指向 p2（仍经 *.multi.test 覆盖，或候选仍含 p1/p2/p3）
    let p2_v2 = write_claims_plugin(&dir, "p2", "2.0.0", &["*.multi.test"], &stream_url);
    service
        .install_plugin("p2", InstallFrom::Local(p2_v2), Accept::default())
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "p2");
    check_invariant(&service);

    // 停用 p2：原来指向 p2 的重合主机自动回退到仍在启用的候选（p1 或 p3），不变量保持成立
    service
        .set_plugin_enabled("p2", false, &BTreeMap::new())
        .unwrap();
    check_invariant(&service);
    let chosen_after_disable = route_of(&service, &mut events, "https://sub.multi.test/4");
    assert!(
        chosen_after_disable == "p1" || chosen_after_disable == "p3",
        "{chosen_after_disable}"
    );

    // 重新启用 p2 并指定 sub.multi.test 用 p1
    service
        .set_plugin_enabled(
            "p2",
            true,
            &BTreeMap::from([("sub.multi.test".to_owned(), "p1".to_owned())]),
        )
        .unwrap();
    check_invariant(&service);
    assert_eq!(
        route_of(&service, &mut events, "https://sub.multi.test/5"),
        "p1"
    );

    // 用户将 *.multi.test 指定给 p1 后，p2 更新为 2.1.0 细分 vip.multi.test：候选集未引入新插件，继承父域 *.multi.test -> p1 的用户选择，不被 p2 篡改
    service.set_site_plugin("*.multi.test", "p1").unwrap();
    let p2_v21 = write_claims_plugin(
        &dir,
        "p2",
        "2.1.0",
        &["vip.multi.test", "*.multi.test"],
        &stream_url,
    );
    service
        .install_plugin("p2", InstallFrom::Local(p2_v21), Accept::default())
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "p2");
    check_invariant(&service);
    assert_eq!(
        route_of(&service, &mut events, "https://vip.multi.test/1"),
        "p1",
        "既有候选细分同域子规则时必须继承父域通配 *.multi.test -> p1 的用户选择"
    );

    // 依次卸载 p1、p3，最后只剩 p2，重合主机全部消退为空
    for victim in ["p1", "p3"] {
        service.uninstall_plugin(victim).unwrap();
        rt.block_on(async {
            loop {
                if !service.plugins().iter().any(|p| p.id == victim) {
                    break;
                }
                let _ = events.recv().await;
            }
        });
        check_invariant(&service);
    }
    assert!(service.plugin_sites().is_empty());
    assert_eq!(
        route_of(&service, &mut events, "https://sub.multi.test/6"),
        "p2"
    );
}

/// 未安装任何插件时经仓库索引认领：
/// 1. 索引里标为 `refuse: "drm"` 的主机直接以 `FailureKind::Unsupported` 失败；
/// 2. 索引里有插件支持的主机停在 `Offer::Components`，回答 `Answer::Install` 后自动下载安装并接着完成视频下载；
/// 3. 索引取不到时粘贴普通网页失败说明里写明「未能查询插件仓库」。
#[test]
fn uninstalled_plugin_suggested_from_index_installs_and_downloads_or_handles_offline_index() {
    use solen_app::{Answer, Ask, Offer, OfferState, Stage};

    let dir = test_dir("suggest-install");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let clip = b"ftypisom-suggested-video".to_vec();
    let files: Arc<std::sync::Mutex<BTreeMap<String, Vec<u8>>>> =
        Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let index_doc: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));

    let base = rt.block_on(async {
        let f_map = files.clone();
        let idx = index_doc.clone();
        let body = clip.clone();
        let app = axum::Router::new()
            .route(
                "/v.mp4",
                get(move || {
                    let b = body.clone();
                    async move { ([("content-type", "video/mp4")], b) }
                }),
            )
            .route(
                "/index.json",
                get(move || {
                    let d = idx.lock().unwrap().clone();
                    async move { ([("content-type", "application/json")], d) }
                }),
            )
            .route(
                "/page",
                get(|| async {
                    (
                        [("content-type", "text/html")],
                        "<html><body>plain</body></html>",
                    )
                }),
            )
            .fallback(get(move |uri: axum::http::Uri| {
                let d = f_map.lock().unwrap().get(uri.path()).cloned();
                async move {
                    match d {
                        Some(b) => (StatusCode::OK, b),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let manifest = serde_json::json!({
        "protocol": 1,
        "id": "suggest-vid",
        "name": "推荐视频插件",
        "version": "1.2.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [
            { "hosts": ["suggest.test"] },
            { "hosts": ["drm-index.test"], "refuse": "drm" }
        ]
    })
    .to_string();
    let py = format!(
        r#"from solen_plugin import Plugin
plugin = Plugin("suggest-vid", "1.2.0")
@plugin.on("resolve")
def resolve(_ctx, _req):
    return {{"media": {{"id": "s1", "title": "SuggestedOk", "formats": [
        {{"id": "f1", "url": "{base}/v.mp4", "protocol": "http", "ext": "mp4", "video": "avc1", "audio": "mp4a"}}
    ]}}}}
if __name__ == "__main__":
    plugin.run()
"#
    );
    let (zip_bytes, zip_sha) = make_zip(
        &dir.join("suggest.zip"),
        &[
            ("plugin.json", manifest.as_bytes()),
            ("main.py", py.as_bytes()),
        ],
    );
    files
        .lock()
        .unwrap()
        .insert("/suggest.zip".to_owned(), zip_bytes.clone());

    *index_doc.lock().unwrap() = serde_json::json!({
        "version": 1,
        "repository": "solen-app/plugins",
        "generated_at": 1_796_621_898,
        "plugins": [{
            "id": "suggest-vid",
            "name": "推荐视频插件",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "permissions": [],
            "default_channel": "stable",
            "claims": [
                { "hosts": ["suggest.test"] },
                { "hosts": ["drm-index.test"], "refuse": "drm" }
            ],
            "channels": {
                "stable": {
                    "version": "1.2.0",
                    "commit": "3333333333333333333333333333333333333333",
                    "url": format!("{base}/suggest.zip"),
                    "size": zip_bytes.len(),
                    "sha256": zip_sha,
                    "wheels": {},
                    "updated_at": 1_796_621_898
                }
            }
        }]
    })
    .to_string();

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("{base}/index.json")).unwrap(),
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
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. 索引里的 DRM 主机不安装插件直接以 Unsupported 失败
    let drm_id = paste_one(&rt, &service, "https://drm-index.test/song/1", &out_dir);
    match rt.block_on(wait_ended(&mut events, drm_id)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::Unsupported),
        other => panic!("索引 DRM 应直接失败：{other:?}"),
    }

    // 2. 索引推荐安装 -> Answer::Install -> 自动安装插件并下载完成
    let task_id = paste_one(&rt, &service, "https://suggest.test/watch/1", &out_dir);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, task_id)),
        Status::Waiting(Ask::Components)
    );
    match service.stage(task_id).unwrap() {
        Some(Stage::Asking(Offer::Components(offer))) => {
            assert_eq!(offer.id, "suggest-vid");
            assert_eq!(offer.name, "推荐视频插件");
            assert_eq!(offer.version.as_deref(), Some("1.2.0"));
            assert_eq!(offer.size, Some(zip_bytes.len() as u64));
            assert_eq!(offer.state, OfferState::Missing);
        }
        other => panic!("预期 Offer::Components：{other:?}"),
    }
    // 浏览器有可用视频时，拒绝安装或完成安装都回到原任务，不能自动采用插件结果。
    let page = Url::parse("https://suggest.test/watch/2").unwrap();
    let browser_id = rt
        .block_on(service.choose_browser_video(
            solen_app::BrowserSubmission {
                browser: solen_app::BrowserKind::Chrome,
                url: page.clone(),
                headers: Vec::new(),
                cookies: Vec::new(),
                folder: out_dir.clone(),
                source_page: None,
                filename: None,
                incognito: true,
                auto_categorize: false,
            },
            vec![solen_app::BrowserVideo {
                url: Url::parse(&format!("{base}/v.mp4")).unwrap(),
                headers: Vec::new(),
                label: None,
                frame_id: Some(0),
            }],
            2,
        ))
        .unwrap()
        .unwrap()
        .id;
    let mut wait = |ask| {
        assert_eq!(
            rt.block_on(wait_ended(&mut events, browser_id)),
            Status::Waiting(ask)
        )
    };
    wait(Ask::Stream);
    for answer in [Answer::SkipInstall, Answer::Install] {
        service.choose(browser_id, Answer::FindPlugin).unwrap();
        wait(Ask::Components);
        service.choose(browser_id, answer).unwrap();
        wait(Ask::Stream);
    }
    let Some(Stage::Asking(Offer::Streams(items))) = service.stage(browser_id).unwrap() else {
        panic!("安装后应返回选片");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].source, solen_app::StreamSource::Browser);
    assert!(matches!(
        items[1].probed,
        Ok(solen_app::StreamMedia::Web(_))
    ));
    // 此时插件已认领来源页，直接继续仍须保留原候选，不能改为下载插件的默认视频。
    service.resume(browser_id).unwrap();
    wait(Ask::Stream);
    let manual = out_dir.join("manual");
    service
        .choose(
            browser_id,
            Answer::Tracks {
                index: 0,
                audio: None,
                folder: Some(manual.clone()),
                name: Some("chosen".to_owned()),
            },
        )
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, browser_id)),
        Status::Done
    );
    assert_eq!(
        service.task(browser_id).unwrap().spec.source_page,
        Some(page)
    );
    assert_eq!(std::fs::read(manual.join("chosen.mp4")).unwrap(), clip);

    service
        .choose(task_id, Answer::Headers(Vec::new()))
        .unwrap();
    assert_eq!(rt.block_on(wait_ended(&mut events, task_id)), Status::Done);
    assert_eq!(
        std::fs::read(out_dir.join("SuggestedOk.mp4")).unwrap(),
        clip
    );

    // 3. 索引离线不可达时粘贴未认领网页：错误消息附带「未能查询插件仓库」
    let offline_dir = dir.join("offline");
    std::fs::create_dir_all(&offline_dir).unwrap();
    let (offline_svc, mut offline_ev) = Service::new(
        Store::open(&offline_dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: offline_dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("{base}/missing-index.json")).unwrap(),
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
        },
    )
    .unwrap();
    offline_svc.set_proxy(&Proxy::Direct).unwrap();
    let off_id = paste_one(&rt, &offline_svc, &format!("{base}/page"), &out_dir);
    match rt.block_on(wait_ended(&mut offline_ev, off_id)) {
        Status::Failed(f) => {
            assert!(
                f.message.contains("未能查询插件仓库"),
                "离线索引错误未告知用户：{}",
                f.message
            );
        }
        other => panic!("预期失败：{other:?}"),
    }
}

/// 构造一个真实的第 12 版（0.5.x）`tasks.sqlite`：
/// 包含 `web_channel = 'nightly'`、`web_browser = 'chrome'`、`web_browser_profile = '/Users/u/Profile 1'`，
/// 一条因 `web-components` 失败的网页视频任务，以及一条暂停中的已定下网页视频任务。
fn create_v12_database(db_path: &Path, out_dir: &Path, page_url: &str) -> (TaskId, TaskId) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            folder TEXT,
            proxy TEXT NOT NULL DEFAULT 'direct',
            theme TEXT NOT NULL DEFAULT 'eclipse',
            torrent_port INTEGER,
            torrent_dht BLOB,
            seed INTEGER NOT NULL DEFAULT 1,
            seed_ratio_percent INTEGER DEFAULT 100,
            seed_minutes INTEGER DEFAULT 1440,
            upload_limit INTEGER,
            check_updates INTEGER NOT NULL DEFAULT 1,
            torrent_proxy TEXT,
            web_channel TEXT NOT NULL DEFAULT 'stable',
            web_preference TEXT NOT NULL DEFAULT 'compatible',
            web_browser TEXT,
            web_browser_profile TEXT
        ) STRICT;
        INSERT INTO settings (id, proxy, check_updates, web_channel, web_browser, web_browser_profile)
            VALUES (1, 'direct', 0, 'nightly', 'chrome', '/Users/u/Profile 1');
        CREATE TABLE task (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            headers TEXT NOT NULL,
            preference TEXT,
            output_kind TEXT,
            mp4_path TEXT,
            hls_path TEXT,
            live INTEGER,
            file_path TEXT,
            file_length INTEGER,
            file_accepts_ranges INTEGER,
            file_etag TEXT,
            file_last_modified TEXT,
            file_content_type TEXT,
            chunk_size INTEGER,
            torrent_info_hash TEXT UNIQUE,
            torrent_root TEXT,
            torrent_resume BLOB,
            torrent_trusted INTEGER,
            torrent_seeding INTEGER,
            cloud_provider TEXT,
            cloud_user TEXT,
            cloud_job TEXT,
            cloud_before TEXT,
            cloud_folder TEXT,
            cloud_root TEXT,
            web_extractor TEXT,
            web_video_id TEXT,
            web_video TEXT,
            web_audio TEXT,
            web_container TEXT,
            web_path TEXT,
            work_dir TEXT,
            status TEXT NOT NULL,
            error TEXT,
            failure TEXT,
            created_at INTEGER NOT NULL,
            total INTEGER,
            duration_ms INTEGER,
            bytes INTEGER,
            width INTEGER,
            height INTEGER,
            write_only INTEGER NOT NULL DEFAULT 0
        ) STRICT;
        CREATE TABLE cloud_file (
            task_id INTEGER NOT NULL,
            seq INTEGER NOT NULL,
            file_id TEXT NOT NULL,
            path TEXT NOT NULL,
            size INTEGER NOT NULL,
            gcid TEXT NOT NULL,
            fetched INTEGER NOT NULL DEFAULT 0,
            done INTEGER NOT NULL DEFAULT 0,
            skipped INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (task_id, seq)
        ) STRICT;
        CREATE TABLE cloud_account (
            provider TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            refresh_token TEXT NOT NULL,
            access_token TEXT NOT NULL,
            access_expires_at INTEGER NOT NULL
        ) STRICT;",
    )
    .unwrap();

    let fmt_json = r#"{"id":"mp4","ext":"mp4","video":{"codec":"avc1"},"audio":{"codec":"mp4a"},"height":null,"language":null,"size":null}"#;
    conn.execute(
        "INSERT INTO task (kind, title, url, headers, web_extractor, web_video_id, web_video, web_container,
                           web_path, work_dir, status, created_at)
         VALUES ('web', 'LegacyPaused.mp4', ?1, '[]', 'LegacyExt', 'leg1', ?2, 'original', ?3, ?4, 'paused', 100)",
        rusqlite::params![
            page_url,
            fmt_json,
            out_dir.join("LegacyPaused.mp4").to_str().unwrap(),
            out_dir.join("LegacyPaused.mp4.hsdl").to_str().unwrap(),
        ],
    )
    .unwrap();
    let paused_id = TaskId(conn.last_insert_rowid());

    conn.execute(
        "INSERT INTO task (kind, title, url, headers, web_extractor, web_video_id, web_video, web_container,
                           web_path, work_dir, status, error, failure, created_at)
         VALUES ('web', 'LegacyCompFail.mp4', ?1, '[]', 'LegacyExt', 'leg2', ?2, 'original', ?3, ?4,
                 'failed', '组件坏了', 'web-components', 101)",
        rusqlite::params![
            page_url,
            fmt_json,
            out_dir.join("LegacyCompFail.mp4").to_str().unwrap(),
            out_dir.join("LegacyCompFail.mp4.hsdl").to_str().unwrap(),
        ],
    )
    .unwrap();
    let failed_id = TaskId(conn.last_insert_rowid());

    conn.pragma_update(None, "user_version", 12).unwrap();
    (paused_id, failed_id)
}

/// 0.5.x 旧数据两阶段迁移与离线恢复测试：
/// 1. 0.5.x 未装过组件（无 `components/state.json`）时，升到第 13 版产生的 `legacy` 记录在服务启动时直接清除；
/// 2. 0.5.x 装过组件（有 `components/state.json`）时：
///    - 旧 `web-components` 失败迁为 `FailureKind::Plugin` 且主操作为 `Action::InstallPlugin`；
///    - 旧 `components/` 目录在启动时被删除，`legacy` 记录转为 `pending` 并保留 `nightly` 渠道与 `browser = "chrome:/Users/u/Profile 1"` 设置；
///    - 若启动时离线未能自动装上，继续旧 `web` 任务报 `FailureKind::Plugin` 且主操作为 `Action::InstallPlugin`；
///    - 仓库恢复可达后调用 `install_task_plugin`，服务自动从仓库的 `nightly` 渠道安装 `yt-dlp`（子进程收到迁移过来的 `browser` 设置）并把旧任务下载完成。
#[test]
fn legacy_05x_database_and_components_migrate_and_recover_offline_tasks() {
    use solen_app::{Action, PluginSource};
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = test_dir("legacy-05x");
    let rt = Runtime::new().unwrap();

    // 分支 A：0.5.x 未装过组件 -> 启动后 legacy 行直接删除
    let clean_dir = dir.join("never-installed");
    std::fs::create_dir_all(clean_dir.join("out")).unwrap();
    create_v12_database(
        &clean_dir.join("tasks.sqlite"),
        &clean_dir.join("out"),
        "https://legacy.test/v/1",
    );
    let (clean_svc, _) = Service::new(
        Store::open(&clean_dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: clean_dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse("http://127.0.0.1:9/index.json").unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: Some(clean_dir.join("components")),
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    // 等启动任务扫完 legacy
    rt.block_on(async {
        for _ in 0..50 {
            if clean_svc.plugins().is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("未装过旧组件时应删掉 legacy 行：{:?}", clean_svc.plugins());
    });
    drop(clean_svc);

    // 分支 B：0.5.x 装过组件，首次启动离线 -> 随后联网点 install_task_plugin 恢复下载
    let mig_dir = dir.join("had-components");
    let out_dir = mig_dir.join("out");
    let comp_dir = mig_dir.join("components");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::create_dir_all(comp_dir.join("runtime")).unwrap();
    std::fs::write(
        comp_dir.join("state.json"),
        r#"{"yt_dlp": "2026.10.26", "python": "3.13"}"#,
    )
    .unwrap();
    std::fs::write(comp_dir.join("runtime/old.bin"), b"old-runtime").unwrap();

    let online = Arc::new(AtomicBool::new(false));
    let clip = b"ftypisom-migrated-05x-video".to_vec();
    let files: Arc<std::sync::Mutex<BTreeMap<String, Vec<u8>>>> =
        Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let index_doc: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));

    let base = rt.block_on(async {
        let gate = online.clone();
        let idx = index_doc.clone();
        let f_map = files.clone();
        let body = clip.clone();
        let app = axum::Router::new()
            .route(
                "/v.mp4",
                get(move || {
                    let b = body.clone();
                    async move { ([("content-type", "video/mp4")], b) }
                }),
            )
            .route(
                "/index.json",
                get(move || {
                    let on = gate.load(Ordering::SeqCst);
                    let d = idx.lock().unwrap().clone();
                    async move {
                        if on {
                            (StatusCode::OK, d)
                        } else {
                            (StatusCode::NOT_FOUND, String::new())
                        }
                    }
                }),
            )
            .fallback(get(move |uri: axum::http::Uri| {
                let d = f_map.lock().unwrap().get(uri.path()).cloned();
                async move {
                    match d {
                        Some(b) => (StatusCode::OK, b),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    // 模拟仓库上的 yt-dlp nightly 包：校验自身收到了迁移过来的 browser 设置（chrome:/Users/u/Profile 1）！
    let ytdlp_manifest = serde_json::json!({
        "protocol": 1,
        "id": "yt-dlp",
        "name": "yt-dlp",
        "version": "2026.12.07",
        "entry": "main.py",
        "ops": ["resolve", "options"],
        "runtimes": ["python"],
        "permissions": ["browser-cookies", "any-host"],
        "claims": [{ "hosts": ["legacy.test"] }],
        "settings": [
            { "key": "browser", "title": "浏览器", "type": "choice", "default": "" }
        ]
    })
    .to_string();
    let ytdlp_py = format!(
        r#"from solen_plugin import Plugin, fail
plugin = Plugin("yt-dlp", "2026.12.07")
@plugin.on("options")
def on_options(_ctx, _req):
    return {{"options": []}}
@plugin.on("resolve")
def resolve(ctx, _req):
    if ctx.settings.get("browser") != "chrome:/Users/u/Profile 1":
        fail("other", f"browser 设置未迁移成功：{{ctx.settings!r}}")
    return {{"media": {{"source": "LegacyExt", "id": "leg1", "title": "LegacyPaused", "formats": [
        {{"id": "mp4", "url": "{base}/v.mp4", "protocol": "http", "ext": "mp4", "video": "avc1", "audio": "mp4a"}}
    ]}}}}
if __name__ == "__main__":
    plugin.run()
"#
    );
    let (nightly_zip, nightly_sha) = make_zip(
        &dir.join("ytdlp-nightly.zip"),
        &[
            ("plugin.json", ytdlp_manifest.as_bytes()),
            ("main.py", ytdlp_py.as_bytes()),
        ],
    );
    files
        .lock()
        .unwrap()
        .insert("/ytdlp-nightly.zip".to_owned(), nightly_zip.clone());

    *index_doc.lock().unwrap() = serde_json::json!({
        "version": 1,
        "repository": "solen-app/plugins",
        "generated_at": 1_796_621_898,
        "plugins": [{
            "id": "yt-dlp",
            "name": "yt-dlp",
            "ops": ["resolve", "options"],
            "runtimes": ["python"],
            "permissions": ["browser-cookies", "any-host"],
            "has_settings": true,
            "default_channel": "stable",
            "claims": [{ "hosts": ["legacy.test"] }],
            "channels": {
                "stable": {
                    "version": "2026.11.01",
                    "commit": "4444444444444444444444444444444444444444",
                    "url": format!("{base}/missing-stable.zip"),
                    "size": 10,
                    "sha256": "a".repeat(64),
                    "wheels": {},
                    "updated_at": 1_796_621_800
                },
                "nightly": {
                    "version": "2026.12.07",
                    "prerelease": true,
                    "commit": "5555555555555555555555555555555555555555",
                    "url": format!("{base}/ytdlp-nightly.zip"),
                    "size": nightly_zip.len(),
                    "sha256": nightly_sha,
                    "wheels": {},
                    "updated_at": 1_796_621_898
                }
            }
        }]
    })
    .to_string();

    let (paused_id, comp_fail_id) = create_v12_database(
        &mig_dir.join("tasks.sqlite"),
        &out_dir,
        "https://legacy.test/watch/1",
    );

    let (service, mut events) = Service::new(
        Store::open(&mig_dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: mig_dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("{base}/index.json")).unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: Some(comp_dir.clone()),
            update_every: None,
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 旧 web-components 失败已迁移为 FailureKind::Plugin，主操作为 InstallPlugin
    match service.task(comp_fail_id).unwrap().status {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::Plugin),
        other => panic!("预期迁移为 FailureKind::Plugin：{other:?}"),
    }
    assert_eq!(
        service.actions(comp_fail_id).unwrap().actions[0],
        Action::InstallPlugin
    );

    // 等待启动时离线自动安装尝试结束：旧 components/ 目录已被删除，渠道保持 nightly
    let offline_info = wait_plugin_settled(&rt, &service, &mut events, "yt-dlp");
    assert!(
        !comp_dir.exists(),
        "迁移后旧 0.5.x components/ 目录应被删除"
    );
    assert!(matches!(offline_info.state, PluginState::Failed(_)));
    assert_eq!(
        offline_info.source,
        Some(PluginSource::Repo {
            repository: "solen-app/plugins".to_owned(),
            channel: "nightly".to_owned(),
        })
    );

    // 离线未装上时继续旧 paused 任务：以 FailureKind::Plugin 失败，主操作为 InstallPlugin
    service.resume(paused_id).unwrap();
    match rt.block_on(wait_ended(&mut events, paused_id)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::Plugin),
        other => panic!("插件未装好时继续任务应报 Plugin：{other:?}"),
    }
    assert_eq!(
        service.actions(paused_id).unwrap().actions[0],
        Action::InstallPlugin
    );

    // 仓库恢复在线：调用 install_task_plugin 一键安装 nightly 渠道的 yt-dlp（保留迁移权限与 browser 设置）并完成下载！
    online.store(true, Ordering::SeqCst);
    service.install_task_plugin(paused_id).unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, paused_id)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(out_dir.join("LegacyPaused.mp4")).unwrap(),
        clip
    );
    let final_info = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "yt-dlp")
        .unwrap();
    assert_eq!(final_info.state, PluginState::Ready);
    assert_eq!(final_info.version.as_deref(), Some("2026.12.07"));
}

/// 插件页查询接口：
/// - `PluginInfo` 带出本地插件的 `author`、`description`、`hosts`；
/// - `plugin_enable_overlaps` 对停用插件准确报出启用时新重合的主机；
/// - `match_plugins` 汇总已启用插件与仓库索引插件并标出 DRM；
/// - `plugin_data_dir` 确保目录存在；
/// - `plugin_readme` 读取本地 `README.md`、拉取并缓存远端说明、拒绝非 https 地址。
#[test]
fn plugin_page_queries_match_urls_enable_overlaps_data_dir_and_readme() {
    let dir = test_dir("page-queries");
    let rt = Runtime::new().unwrap();

    let make_local = |id: &str, host: &str, readme: Option<&str>| {
        let pdir = dir.join(format!("src-{id}"));
        std::fs::create_dir_all(&pdir).unwrap();
        let manifest = serde_json::json!({
            "protocol": 1,
            "id": id,
            "name": format!("Plugin {id}"),
            "version": "1.0.0",
            "author": "Tester",
            "description": format!("Desc {id}"),
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "claims": [{ "hosts": [host] }]
        });
        std::fs::write(pdir.join("plugin.json"), manifest.to_string()).unwrap();
        let py = format!(
            "from solen_plugin import Plugin\nplugin = Plugin({id:?}, '1.0.0')\n@plugin.on('resolve')\ndef r(_c, _q): return {{'entries': []}}\nif __name__ == '__main__': plugin.run()\n"
        );
        std::fs::write(pdir.join("main.py"), py).unwrap();
        if let Some(body) = readme {
            std::fs::write(pdir.join("README.md"), body).unwrap();
        }
        pdir
    };

    let p1_dir = make_local("one", "shared.test", Some("# Local One\n\n本地说明"));
    let p2_dir = make_local("two", "shared.test", None);

    let readme_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let readme_hits_srv = readme_hits.clone();
    let index_json = Arc::new(std::sync::Mutex::new(String::new()));
    let index_srv = index_json.clone();
    let base = rt.block_on(async {
        let app = axum::Router::new()
            .route(
                "/index.json",
                get(move || {
                    let body = index_srv.lock().unwrap().clone();
                    async move { (StatusCode::OK, body) }
                }),
            )
            .route(
                "/readme.md",
                get(move || {
                    readme_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move { (StatusCode::OK, "# Remote\n\n远端说明") }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });

    *index_json.lock().unwrap() = serde_json::json!({
        "version": 1,
        "repository": "solen-app/plugins",
        "generated_at": 1_796_621_898,
        "plugins": [{
            "id": "repo-only",
            "name": "Repo Only",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "default_channel": "stable",
            "claims": [
                { "hosts": ["shared.test"] },
                { "hosts": ["drm.test"], "refuse": "drm" }
            ],
            "readme_url": format!("{base}/readme.md"),
            "channels": {
                "stable": {
                    "version": "1.0.0",
                    "commit": "abcdef1234567890",
                    "url": "https://github.com/solen-app/plugins/releases/download/x/x.zip",
                    "size": 10,
                    "sha256": "a".repeat(64),
                    "updated_at": 1_796_621_898
                }
            }
        }]
    })
    .to_string();

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("{base}/index.json")).unwrap(),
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
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    for (id, pdir) in [("one", p1_dir), ("two", p2_dir)] {
        service
            .install_plugin(id, InstallFrom::Local(pdir), Accept::default())
            .unwrap();
        wait_plugin_ready(&rt, &service, &mut events, id);
    }

    // 停用 two 后再检查启用 two 会产生的重合主机
    service
        .set_plugin_enabled("two", false, &BTreeMap::new())
        .unwrap();
    let overlaps = service.plugin_enable_overlaps("two").unwrap();
    assert_eq!(overlaps.len(), 1);
    assert_eq!(overlaps[0].pattern.as_pattern_str(), "shared.test");
    service
        .set_plugin_enabled("two", true, &BTreeMap::new())
        .unwrap();
    assert!(service.plugin_enable_overlaps("two").unwrap().is_empty());

    // PluginInfo 补齐的详情字段
    let one = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "one")
        .unwrap();
    assert_eq!(one.author.as_deref(), Some("Tester"));
    assert_eq!(one.description.as_deref(), Some("Desc one"));
    assert_eq!(one.hosts.len(), 1);
    assert!(!one.any_host);

    // 拉取仓库索引后按网址查找
    rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    let matched = service.match_plugins(&Url::parse("https://shared.test/v/1").unwrap());
    assert_eq!(matched.installed, vec!["one", "two"]);
    assert_eq!(matched.repo, vec!["repo-only"]);
    assert!(!matched.drm);
    let drm = service.match_plugins(&Url::parse("https://drm.test/play").unwrap());
    assert!(drm.installed.is_empty());
    assert!(drm.repo.is_empty());
    assert!(drm.drm);

    // 数据目录自动创建
    let data_dir = service.plugin_data_dir("one").unwrap();
    assert!(data_dir.is_dir());

    // 本地与远端 README（含内存缓存与非 https 拦截）
    let local_md = rt
        .block_on(service.plugin_readme("one", None))
        .unwrap()
        .unwrap();
    assert!(local_md.as_deref().unwrap().contains("本地说明"));
    assert_eq!(
        rt.block_on(service.plugin_readme("two", None))
            .unwrap()
            .unwrap(),
        None
    );
    let remote_url = Url::parse(&format!("{base}/readme.md")).unwrap();
    let first = rt
        .block_on(service.plugin_readme("repo-only", Some(remote_url.clone())))
        .unwrap()
        .unwrap();
    let second = rt
        .block_on(service.plugin_readme("repo-only", Some(remote_url)))
        .unwrap()
        .unwrap();
    assert_eq!(first, second);
    assert!(first.as_deref().unwrap().contains("远端说明"));
    assert_eq!(readme_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    let rejected = rt
        .block_on(service.plugin_readme(
            "repo-only",
            Some(Url::parse("http://evil.test/r.md").unwrap()),
        ))
        .unwrap();
    assert!(rejected.is_err());
}

/// 纯 Rust AES-128-CBC 加密（PKCS#7 填充），用于生成真实加密 HLS 分片交由核心解密交叉验证。
fn aes128_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    fn gmul(mut a: u8, mut b: u8) -> u8 {
        let mut p = 0u8;
        for _ in 0..8 {
            if b & 1 != 0 {
                p ^= a;
            }
            let hi = a & 0x80;
            a <<= 1;
            if hi != 0 {
                a ^= 0x1b;
            }
            b >>= 1;
        }
        p
    }
    fn sbox(a: u8) -> u8 {
        let inv = if a == 0 {
            0
        } else {
            let mut res = 1u8;
            let mut base = a;
            let mut exp = 254u8;
            while exp > 0 {
                if exp & 1 != 0 {
                    res = gmul(res, base);
                }
                base = gmul(base, base);
                exp >>= 1;
            }
            res
        };
        inv ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63
    }
    const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];
    let mut rk = [[0u8; 16]; 11];
    rk[0] = *key;
    for r in 0..10 {
        let prev = rk[r];
        let mut next = [0u8; 16];
        next[0] = prev[0] ^ sbox(prev[13]) ^ RCON[r];
        next[1] = prev[1] ^ sbox(prev[14]);
        next[2] = prev[2] ^ sbox(prev[15]);
        next[3] = prev[3] ^ sbox(prev[12]);
        for i in 4..16 {
            next[i] = prev[i] ^ next[i - 4];
        }
        rk[r + 1] = next;
    }
    let encrypt_block = |block: [u8; 16]| -> [u8; 16] {
        let mut s = block;
        for i in 0..16 {
            s[i] ^= rk[0][i];
        }
        for (round, round_key) in rk.iter().enumerate().skip(1) {
            for b in &mut s {
                *b = sbox(*b);
            }
            // ShiftRows（列主序）
            s = [
                s[0], s[5], s[10], s[15], s[4], s[9], s[14], s[3], s[8], s[13], s[2], s[7], s[12],
                s[1], s[6], s[11],
            ];
            if round < 10 {
                for col in 0..4 {
                    let i = col * 4;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    s[i] = gmul(a0, 2) ^ gmul(a1, 3) ^ a2 ^ a3;
                    s[i + 1] = a0 ^ gmul(a1, 2) ^ gmul(a2, 3) ^ a3;
                    s[i + 2] = a0 ^ a1 ^ gmul(a2, 2) ^ gmul(a3, 3);
                    s[i + 3] = gmul(a0, 3) ^ a1 ^ a2 ^ gmul(a3, 2);
                }
            }
            for i in 0..16 {
                s[i] ^= round_key[i];
            }
        }
        s
    };

    let pad = 16 - (plain.len() % 16);
    let mut padded = Vec::with_capacity(plain.len() + pad);
    padded.extend_from_slice(plain);
    padded.resize(plain.len() + pad, pad as u8);

    let mut out = Vec::with_capacity(padded.len());
    let mut prev = *iv;
    for chunk in padded.as_chunks::<16>().0 {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ prev[i];
        }
        let enc = encrypt_block(block);
        out.extend_from_slice(&enc);
        prev = enc;
    }
    out
}

fn find_hooks_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("hooks-"))
                {
                    found.push(path);
                } else {
                    stack.push(path);
                }
            }
        }
    }
    found
}

/// 网页视频 HLS 端到端插件钩子测试：
/// 1. `key_query` / `segment_query` 原样附加到请求 URL 且不二次转义 `%2B` / `%2F`；
/// 2. 服务端返回 20 字节包装密钥 + 带 8 字节伪装头的 AES-128 加密 TS 分片，插件 `key` 与 `segment` 依次解包后核心成功解密并封装为 MP4；
/// 3. `segment` 输出空文件时归类为 `FailureKind::Plugin`（而非 `Unrecoverable`）；
/// 4. 暂停能立刻打断阻塞中的 `segment` 回调并清理 `hooks-*` 临时目录。
#[test]
fn hls_plugin_hooks_key_segment_query_and_cancellation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let dir = test_dir("hls-hooks");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let key: [u8; 16] = [
        0x10, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];
    let iv: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let mut wrapped_key = b"WRAP".to_vec();
    wrapped_key.extend(key.iter().map(|b| b ^ 0xA5));

    let media_dir = workspace_root().join("tests/fixtures/media/ts_a");
    let seg0_raw = std::fs::read(media_dir.join("seg0.ts")).unwrap();
    let seg1_raw = std::fs::read(media_dir.join("seg1.ts")).unwrap();
    let fake_png_prefix: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut seg0_disguised = fake_png_prefix.to_vec();
    seg0_disguised.extend_from_slice(&aes128_cbc_encrypt(&key, &iv, &seg0_raw));
    let mut seg1_disguised = fake_png_prefix.to_vec();
    seg1_disguised.extend_from_slice(&aes128_cbc_encrypt(&key, &iv, &seg1_raw));

    let key_hits = Arc::new(AtomicUsize::new(0));
    let seg_hits = Arc::new(AtomicUsize::new(0));

    let base = rt.block_on(async {
        let kh = key_hits.clone();
        let sh = seg_hits.clone();
        let wk = wrapped_key.clone();
        let s0 = seg0_disguised.clone();
        let s1 = seg1_disguised.clone();
        let s0_plain = seg0_raw.clone();

        let m3u8_ok = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:2\n\
            #EXT-X-MEDIA-SEQUENCE:0\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"/key.bin?base=1\",IV=0x00000000000000000000000000000001\n\
            #EXTINF:1.0,\n\
            /seg0.ts?idx=0\n\
            #EXTINF:1.0,\n\
            /seg1.ts\n\
            #EXT-X-ENDLIST\n";
        let m3u8_bad = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:2\n\
            #EXTINF:1.0,\n\
            /bad.ts\n\
            #EXT-X-ENDLIST\n";
        let m3u8_slow = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:2\n\
            #EXTINF:1.0,\n\
            /slow.ts\n\
            #EXT-X-ENDLIST\n";

        let m3u8_mid = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:2\n\
            #EXTINF:1.0,\n\
            /mid.ts?idx=0\n\
            #EXT-X-ENDLIST\n";

        let app = axum::Router::new()
            .route(
                "/ok.m3u8",
                get(move || async move {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        m3u8_ok,
                    )
                }),
            )
            .route(
                "/mid.m3u8",
                get(move || async move {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        m3u8_mid,
                    )
                }),
            )
            .route(
                "/bad.m3u8",
                get(move || async move {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        m3u8_bad,
                    )
                }),
            )
            .route(
                "/slow.m3u8",
                get(move || async move {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
                        m3u8_slow,
                    )
                }),
            )
            .route(
                "/key.bin",
                get(move |uri: axum::http::Uri| {
                    let body = wk.clone();
                    let hits = kh.clone();
                    async move {
                        if uri.query() == Some("base=1&k=1&sig=a%2Bb") {
                            hits.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::OK, body).into_response()
                        } else {
                            (
                                StatusCode::FORBIDDEN,
                                format!("unexpected key query: {:?}", uri.query()),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/seg0.ts",
                get(move |uri: axum::http::Uri| {
                    let body = s0.clone();
                    let hits = sh.clone();
                    async move {
                        if uri.query() == Some("idx=0&s=2&tok=x%2Fy") {
                            hits.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::OK, body).into_response()
                        } else {
                            (
                                StatusCode::FORBIDDEN,
                                format!("unexpected seg0 query: {:?}", uri.query()),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/seg1.ts",
                get(move |uri: axum::http::Uri| {
                    let body = s1.clone();
                    async move {
                        if uri.query() == Some("s=2&tok=x%2Fy") {
                            (StatusCode::OK, body).into_response()
                        } else {
                            (
                                StatusCode::FORBIDDEN,
                                format!("unexpected seg1 query: {:?}", uri.query()),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/bad.ts",
                get({
                    let body = s0_plain.clone();
                    move || {
                        let b = body.clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/mid.ts",
                get({
                    let mut disguised_plain = fake_png_prefix.to_vec();
                    disguised_plain.extend_from_slice(&s0_plain);
                    move || {
                        let b = disguised_plain.clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/slow.ts",
                get(move || {
                    let b = s0_plain.clone();
                    async move { (StatusCode::OK, b) }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });

    // 写本地测试插件（声明 resolve / key / segment）
    let plugin_dir = dir.join("hls-hook-plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "protocol": 1,
            "id": "hlshook",
            "name": "HLS Hook Plugin",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "key", "segment"],
            "runtimes": ["python"],
            "settings": [
                { "key": "tag", "title": "Tag", "type": "string", "default": "v1" }
            ],
            "claims": [{ "hosts": ["hlshook.test"] }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("main.py"),
        format!(
            r#"import base64, time
from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin("hlshook", "1.0.0")
BASE = {base:?}

@plugin.on("resolve")
def on_resolve(_ctx, req):
    url = str(req["url"])
    if "/bad" in url:
        return {{
            "media": {{
                "id": "bad",
                "title": "BadHook",
                "formats": [{{
                    "id": "hls-bad",
                    "url": f"{{BASE}}/bad.m3u8",
                    "protocol": "hls",
                    "ext": "mp4",
                    "video": "avc1",
                    "audio": "mp4a",
                    "hooks": ["segment"],
                }}],
            }}
        }}
    if "/slow" in url:
        return {{
            "media": {{
                "id": "slow",
                "title": "SlowHook",
                "formats": [{{
                    "id": "hls-slow",
                    "url": f"{{BASE}}/slow.m3u8",
                    "protocol": "hls",
                    "ext": "mp4",
                    "video": "avc1",
                    "audio": "mp4a",
                    "hooks": ["segment"],
                }}],
            }}
        }}
    if "/mid" in url:
        return {{
            "media": {{
                "id": "mid",
                "title": "MidHook",
                "formats": [{{
                    "id": "hls-mid",
                    "url": f"{{BASE}}/mid.m3u8",
                    "protocol": "hls",
                    "ext": "mp4",
                    "video": "avc1",
                    "audio": "mp4a",
                    "hooks": ["segment"],
                }}],
            }}
        }}
    return {{
        "media": {{
            "id": "ok",
            "title": "HookedVideo",
            "formats": [{{
                "id": "hls-ok",
                "url": f"{{BASE}}/ok.m3u8",
                "protocol": "hls",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
                "hooks": ["key", "segment"],
                "key_query": "k=1&sig=a%2Bb",
                "segment_query": "s=2&tok=x%2Fy",
            }}],
        }}
    }}

@plugin.on("key")
def on_key(_ctx, req):
    raw = base64.b64decode(req["raw"])
    if len(raw) != 20 or raw[:4] != b"WRAP":
        fail("other", "unexpected key payload")
    plain_key = bytes(b ^ 0xA5 for b in raw[4:])
    return {{"key": base64.b64encode(plain_key).decode("ascii")}}

@plugin.on("segment")
def on_segment(ctx, req):
    url = str(req["segment_url"])
    out = Path(req["output"])
    if "/bad.ts" in url:
        out.write_bytes(b"")
        return {{}}
    if "/slow.ts" in url:
        (Path(ctx.data_dir) / "slow-entered").write_text("1", encoding="utf-8")
        time.sleep(30)
    if "/mid.ts" in url:
        (Path(ctx.data_dir) / "mid-entered").write_text("1", encoding="utf-8")
        time.sleep(0.6)
    data = Path(req["input"]).read_bytes()
    if not data.startswith(b"\x89PNG\r\n\x1a\n"):
        fail("other", "missing disguised prefix")
    out.write_bytes(data[8:])
    return {{}}

if __name__ == "__main__":
    plugin.run()
"#,
            base = base,
        ),
    )
    .unwrap();

    let (service, mut events) =
        service_with_plugins(&rt, &dir, vec![("hlshook".into(), plugin_dir)]);

    // 1. 完整加密 + 伪装头 + 自定义 query 的 HLS 下载并转封装为 MP4
    let ok_id = paste_one(&rt, &service, "https://hlshook.test/v/ok", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, ok_id)), Status::Done);
    assert!(key_hits.load(Ordering::SeqCst) >= 1, "密钥接口未命中");
    assert!(seg_hits.load(Ordering::SeqCst) >= 1, "分片接口未命中");
    let mp4 = out_dir.join("HookedVideo.mp4");
    let mp4_bytes = std::fs::read(&mp4).expect("应输出封装后的 HookedVideo.mp4");
    assert!(mp4_bytes.len() > 1024, "输出 MP4 过小：{}", mp4_bytes.len());
    assert_eq!(&mp4_bytes[4..8], b"ftyp", "输出应为合法 MP4 容器");
    assert!(
        find_hooks_dirs(&dir).is_empty(),
        "完成后不应残留 hooks-* 目录：{:?}",
        find_hooks_dirs(&dir)
    );

    // 2. 插件输出空分片文件 -> 精准归类为 FailureKind::Plugin
    let bad_id = paste_one(&rt, &service, "https://hlshook.test/v/bad", &out_dir);
    match rt.block_on(wait_ended(&mut events, bad_id)) {
        Status::Failed(f) => assert_eq!(
            f.kind,
            FailureKind::Plugin,
            "插件回调异常应归为 FailureKind::Plugin，实际：{f:?}"
        ),
        other => panic!("预期失败，实际：{other:?}"),
    }
    assert!(find_hooks_dirs(&dir).is_empty());

    // 2b. HLS 回调下载进行中切换插件自动更新开关或修改设置项热换 Runner，不得强杀在途 HookSession
    let mid_marker = service
        .plugin_data_dir("hlshook")
        .unwrap()
        .join("mid-entered");
    let mid_id = paste_one(&rt, &service, "https://hlshook.test/v/mid", &out_dir);
    let mid_wait = Instant::now();
    while !mid_marker.exists() {
        assert!(
            mid_wait.elapsed() < Duration::from_secs(15),
            "插件未进入 mid segment 回调"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    service.set_plugin_auto_update("hlshook", false).unwrap();
    service
        .set_plugin_setting("hlshook", "tag", serde_json::json!("v2"))
        .unwrap();
    assert_eq!(
        rt.block_on(wait_ended(&mut events, mid_id)),
        Status::Done,
        "热换插件 Runner 不得中断正在运行的 HLS 回调下载"
    );
    assert!(out_dir.join("MidHook.mp4").is_file());

    // 3. 暂停应立刻打断正在阻塞的 segment 回调并清理 hooks-* 目录
    let slow_marker = service
        .plugin_data_dir("hlshook")
        .unwrap()
        .join("slow-entered");
    let slow_id = paste_one(&rt, &service, "https://hlshook.test/v/slow", &out_dir);
    let wait_start = Instant::now();
    while !slow_marker.exists() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(15),
            "插件未进入 slow segment 回调"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    let pause_start = Instant::now();
    service.pause(slow_id);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, slow_id)),
        Status::Paused
    );
    assert!(
        pause_start.elapsed() < Duration::from_secs(5),
        "暂停未及时中断阻塞中的 segment 回调：{:?}",
        pause_start.elapsed()
    );
    assert!(
        find_hooks_dirs(&dir).is_empty(),
        "暂停后不应残留 hooks-* 目录：{:?}",
        find_hooks_dirs(&dir)
    );
}

/// 多仓库管理、同名插件来源隔离、单仓库故障容错与持久化测试。
#[test]
fn multi_repo_management_isolation_and_persistence() {
    use solen_app::{Error, PluginSource};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = test_dir("multi-repo");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let media_bytes = b"ftypisom-multirepo-payload".to_vec();
    let files: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let org_a_index: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let org_b_fail = Arc::new(AtomicBool::new(false));

    let base = rt.block_on(async {
        let f_map = files.clone();
        let a_idx = org_a_index.clone();
        let b_fail = org_b_fail.clone();
        let clip = media_bytes.clone();
        let app = axum::Router::new()
            .route(
                "/clip.mp4",
                get(move || {
                    let b = clip.clone();
                    async move { ([("content-type", "video/mp4")], b) }
                }),
            )
            .route(
                "/repos/org-a/plugins/index.json",
                get(move || {
                    let doc = a_idx.lock().unwrap().clone();
                    async move { ([("content-type", "application/json")], doc) }
                }),
            )
            .route(
                "/repos/org-b/plugins/index.json",
                get(move || {
                    let fail = b_fail.load(Ordering::SeqCst);
                    async move {
                        if fail {
                            return (StatusCode::INTERNAL_SERVER_ERROR, "boom".to_owned())
                                .into_response();
                        }
                        let doc = serde_json::json!({
                            "version": 1,
                            "repository": "org-b/plugins",
                            "generated_at": 1_796_621_900,
                            "plugins": [{
                                "id": "only-b",
                                "name": "Only B",
                                "ops": ["resolve"],
                                "runtimes": ["python"],
                                "default_channel": "stable",
                                "claims": [{ "hosts": ["only-b.test"] }],
                                "channels": {
                                    "stable": {
                                        "version": "1.0.0",
                                        "commit": "bbbbbbbbbbbbbbbb",
                                        "url": "https://github.com/org-b/plugins/releases/download/x/b.zip",
                                        "size": 10,
                                        "sha256": "b".repeat(64),
                                        "updated_at": 1_796_621_900
                                    }
                                }
                            }]
                        })
                        .to_string();
                        (StatusCode::OK, doc).into_response()
                    }
                }),
            )
            .route(
                "/repos/org-mismatch/plugins/index.json",
                get(|| async {
                    serde_json::json!({
                        "version": 1,
                        "repository": "other/wrong",
                        "generated_at": 1_796_621_900,
                        "plugins": []
                    })
                    .to_string()
                }),
            )
            .fallback(get(move |uri: axum::http::Uri| {
                let data = f_map.lock().unwrap().get(uri.path()).cloned();
                async move {
                    match data {
                        Some(b) => (StatusCode::OK, b),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });

    let make_shared_zip = |ver: &str, host: &str, title: &str| -> (Vec<u8>, String) {
        let manifest = serde_json::json!({
            "protocol": 1,
            "id": "shared-vid",
            "name": format!("Shared {title}"),
            "version": ver,
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "permissions": ["any-host"],
            "claims": [{ "hosts": [host] }]
        })
        .to_string();
        let py = format!(
            r#"from solen_plugin import Plugin
plugin = Plugin("shared-vid", {ver:?})
@plugin.on("resolve")
def resolve(_ctx, _req):
    return {{
        "media": {{
            "id": "1",
            "title": {title:?},
            "formats": [{{
                "id": "f",
                "url": "{base}/clip.mp4",
                "protocol": "http",
                "ext": "mp4",
                "video": "avc1",
                "audio": "mp4a",
            }}]
        }}
    }}
if __name__ == "__main__":
    plugin.run()
"#
        );
        make_zip(
            &dir.join(format!("shared-{title}-{ver}.zip")),
            &[
                ("plugin.json", manifest.as_bytes()),
                ("main.py", py.as_bytes()),
            ],
        )
    };

    let (off_bytes, off_sha) = make_shared_zip("9.9.9", "shared-off.test", "Off");
    let (a10_bytes, a10_sha) = make_shared_zip("1.0.0", "shared-a.test", "OrgA10");
    let (a11_bytes, a11_sha) = make_shared_zip("1.1.0", "shared-a.test", "OrgA11");
    {
        let mut map = files.lock().unwrap();
        map.insert("/pkg/off-9.9.9.zip".into(), off_bytes.clone());
        map.insert("/pkg/a-1.0.0.zip".into(), a10_bytes.clone());
        map.insert("/pkg/a-1.1.0.zip".into(), a11_bytes.clone());
        let official_index = serde_json::json!({
            "version": 1,
            "repository": "solen-app/plugins",
            "generated_at": 1_796_621_900,
            "plugins": [{
                "id": "shared-vid",
                "name": "Shared Off",
                "ops": ["resolve"],
                "runtimes": ["python"],
                "permissions": ["any-host"],
                "default_channel": "stable",
                "claims": [{ "hosts": ["shared-off.test"] }],
                "channels": {
                    "stable": {
                        "version": "9.9.9",
                        "commit": "9999999999999999",
                        "url": format!("{base}/pkg/off-9.9.9.zip"),
                        "size": off_bytes.len(),
                        "sha256": off_sha,
                        "updated_at": 1_796_621_900
                    }
                }
            }]
        })
        .to_string();
        map.insert("/index.json".into(), official_index.into_bytes());
    }

    let build_org_a_index = |ver: &str, path: &str, size: usize, sha: &str| {
        serde_json::json!({
            "version": 1,
            "repository": "org-a/plugins",
            "generated_at": 1_796_621_900,
            "plugins": [{
                "id": "shared-vid",
                "name": "Shared OrgA",
                "ops": ["resolve"],
                "runtimes": ["python"],
                "permissions": ["any-host"],
                "default_channel": "stable",
                "claims": [{ "hosts": ["shared-a.test"] }],
                "channels": {
                    "stable": {
                        "version": ver,
                        "commit": "aaaaaaaaaaaaaaaa",
                        "url": format!("{base}{path}"),
                        "size": size,
                        "sha256": sha,
                        "updated_at": 1_796_621_900
                    }
                }
            }]
        })
        .to_string()
    };
    *org_a_index.lock().unwrap() =
        build_org_a_index("1.0.0", "/pkg/a-1.0.0.zip", a10_bytes.len(), &a10_sha);

    let open_service = || {
        let (service, events) = Service::new(
            Store::open(&dir.join("tasks.sqlite")).unwrap(),
            NonZeroUsize::new(8).unwrap(),
            TorrentNetwork::Loopback {
                public_trackers: Vec::new(),
            },
            solen_app::pikpak::Endpoints::official(),
            PluginConfig {
                root: dir.join("plugins"),
                bundle: Some(runtime_bundle()),
                repository: "solen-app/plugins".to_owned(),
                index: Url::parse(&format!("{base}/index.json")).unwrap(),
                repo_index_base: Some(Url::parse(&format!("{base}/repos/")).unwrap()),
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
            },
        )
        .unwrap();
        service.set_proxy(&Proxy::Direct).unwrap();
        (service, events)
    };

    let (service, mut events) = open_service();

    // 1. 初始仅含内置仓库；非法/重复/仓库名不符/404 均拒绝
    let initial = service.plugin_repos();
    assert_eq!(initial.len(), 1);
    assert!(initial[0].builtin);
    assert_eq!(initial[0].repository, "solen-app/plugins");

    for bad in [
        "not-a-repo",
        "solen-app/plugins",
        "org-mismatch/plugins",
        "missing-org/plugins",
    ] {
        assert!(
            rt.block_on(service.add_plugin_repo(bad)).unwrap().is_err(),
            "应当拒绝非法或无效仓库：{bad}"
        );
    }

    // 2. 添加 org-a（完整 GitHub URL 规整）与 org-b
    let (added_a, idx_a) = rt
        .block_on(service.add_plugin_repo("https://github.com/org-a/plugins.git"))
        .unwrap()
        .unwrap();
    assert_eq!(added_a.repository, "org-a/plugins");
    assert!(!added_a.builtin);
    assert_eq!(idx_a.plugins[0].id, "shared-vid");
    let (added_b, _) = rt
        .block_on(service.add_plugin_repo("org-b/plugins"))
        .unwrap()
        .unwrap();
    assert_eq!(added_b.repository, "org-b/plugins");

    // 3. 单仓库 500 故障不影响其余仓库的索引拉取
    org_b_fail.store(true, Ordering::SeqCst);
    let partial = rt.block_on(service.plugin_indexes(true)).unwrap();
    assert_eq!(partial.len(), 3);
    assert!(partial[0].result.is_ok());
    assert!(partial[1].result.is_ok());
    assert!(partial[2].result.is_err());
    org_b_fail.store(false, Ordering::SeqCst);
    let all_ok = rt.block_on(service.plugin_indexes(true)).unwrap();
    assert!(all_ok.iter().all(|entry| entry.result.is_ok()));

    // 4. 跨仓库按网址匹配给出准确来源仓库
    let matched = service.match_plugins(&Url::parse("https://only-b.test/v/1").unwrap());
    assert_eq!(matched.repo_plugins.len(), 1);
    assert_eq!(matched.repo_plugins[0].repository, "org-b/plugins");
    assert_eq!(matched.repo_plugins[0].id, "only-b");

    // 5. 从 org-a/plugins 安装 shared-vid 1.0.0（需显式授予 any-host 权限）：不被默认仓库的 9.9.9 串库更新
    service
        .install_plugin(
            "shared-vid",
            InstallFrom::Repo {
                repository: Some("org-a/plugins".to_owned()),
                id: "shared-vid".to_owned(),
                channel: None,
            },
            Accept {
                permissions: vec![solen_app::plugin::Permission::AnyHost],
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    let info_v1 = wait_plugin_settled(&rt, &service, &mut events, "shared-vid");
    assert_eq!(info_v1.state, PluginState::Ready);
    assert_eq!(info_v1.version.as_deref(), Some("1.0.0"));
    assert_eq!(
        info_v1.source,
        Some(PluginSource::Repo {
            repository: "org-a/plugins".to_owned(),
            channel: "stable".to_owned(),
        })
    );
    assert!(
        info_v1.update.is_none(),
        "不得将默认仓库同名 9.9.9 误判为 org-a 插件的更新：{:?}",
        info_v1.update
    );

    // 跨仓库替换同名插件不得沿用旧来源已授的 any-host 权限（不传权限必须报错）
    service
        .install_plugin(
            "shared-vid",
            InstallFrom::Repo {
                repository: Some("solen-app/plugins".to_owned()),
                id: "shared-vid".to_owned(),
                channel: None,
            },
            Accept::default(),
        )
        .unwrap();
    let cross_info = wait_plugin_settled(&rt, &service, &mut events, "shared-vid");
    assert!(
        matches!(cross_info.state, PluginState::UpdateFailed(_)),
        "跨来源同名替换未重新授权应失败，实际：{:?}",
        cross_info.state
    );
    assert_eq!(
        cross_info.source,
        Some(PluginSource::Repo {
            repository: "org-a/plugins".to_owned(),
            channel: "stable".to_owned(),
        })
    );

    // org-a 上架 1.1.0 后仅检出 org-a 的 1.1.0 并成功更新
    *org_a_index.lock().unwrap() =
        build_org_a_index("1.1.0", "/pkg/a-1.1.0.zip", a11_bytes.len(), &a11_sha);
    rt.block_on(service.plugin_indexes(true)).unwrap();
    let with_update = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "shared-vid")
        .unwrap();
    assert_eq!(
        with_update.update.as_ref().map(|u| u.version.as_str()),
        Some("1.1.0")
    );
    service
        .update_plugin("shared-vid", Accept::default())
        .unwrap();
    let info_v11 = wait_plugin_settled(&rt, &service, &mut events, "shared-vid");
    assert_eq!(info_v11.version.as_deref(), Some("1.1.0"));
    assert_eq!(
        info_v11.source,
        Some(PluginSource::Repo {
            repository: "org-a/plugins".to_owned(),
            channel: "stable".to_owned(),
        })
    );

    // 6. 默认仓库不可移除；重开 Service 后第三方仓库列表持久化；移除第三方仓库不影响已装插件运行
    assert!(matches!(
        service.remove_plugin_repo("solen-app/plugins"),
        Err(Error::Repository(solen_app::RepositoryError::Builtin))
    ));
    service.close().unwrap();
    drop(events);
    drop(service);

    let (service, mut events) = open_service();
    let persisted: Vec<String> = service
        .plugin_repos()
        .into_iter()
        .map(|r| r.repository)
        .collect();
    assert_eq!(
        persisted,
        vec!["solen-app/plugins", "org-a/plugins", "org-b/plugins"]
    );

    service.remove_plugin_repo("org-a/plugins").unwrap();
    let after_remove: Vec<String> = service
        .plugin_repos()
        .into_iter()
        .map(|r| r.repository)
        .collect();
    assert_eq!(after_remove, vec!["solen-app/plugins", "org-b/plugins"]);

    let tid = paste_one(&rt, &service, "https://shared-a.test/v/1", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, tid)), Status::Done);
    assert_eq!(
        std::fs::read(out_dir.join("OrgA11.mp4")).unwrap(),
        media_bytes
    );
    service.close().unwrap();
}

/// 0.7.0 第 4 批验收：
/// - `index-v2.json` 同渠道共存 0.7.0 与 0.7.1 两个包：0.7.0 宿主只选前者，不提示升到 0.7.1，0.7.1 宿主可选后者；
/// - 最低版本满足但界面版本不兼容、索引与包内清单冲突、手动安装（本地/GitHub）不兼容、回退到不兼容上一版
///   均在装依赖和启动插件之前拒绝，且保留当前已安装可用版本；
/// - `index-v2.json` 404 时平滑回退 `index.json`，500/损坏时不静默降级。
#[test]
fn plugin_version_compat_selection_mismatch_manual_and_rollback_preserve_working_version() {
    use solen_app::Error;
    use solen_plugin::{
        HostCompat, IncompatReason, InstallError, Permission, RuntimeKind, SolenVersion,
    };
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    let dir = test_dir("compat-selection");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let media_bytes = b"COMPAT-VIDEO-STREAM".to_vec();
    let media_server_bytes = media_bytes.clone();

    let (media_base, _media_task) = rt.block_on(async move {
        let app = axum::Router::new().route(
            "/video.mp4",
            axum::routing::get(move || {
                let bytes = media_server_bytes.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "video/mp4")], bytes) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), task)
    });

    let make_script = |title: &str, version: &str| -> String {
        format!(
            r#"from solen_plugin import Plugin
plugin = Plugin("compat-demo", {version:?})

@plugin.on("resolve")
def resolve(ctx, req):
    ctx.stage("resolving")
    return {{
        "media": {{
            "id": "v1",
            "title": {title:?},
            "formats": [{{
                "id": "mp4",
                "url": "{media_base}/video.mp4",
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
        )
    };

    // 1. 构造 3 个发布包：
    //    - 1.0.0：旧协议 1（无 min_solen_version、无 _i18n，0.6.x 兼容）
    //    - 1.1.0：协议 1 + 三语清单 + min_solen_version = 0.7.0
    //    - 2.0.0：协议 1 + 三语清单 + min_solen_version = 0.7.1 + 新增 any-host 权限
    //    - 1.2.0-conflict：索引宣称无权限，但包内清单声明了 any-host（索引与包冲突）
    let manifest_100 = serde_json::json!({
        "protocol": 1,
        "id": "compat-demo",
        "name": "兼容演示",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["legacy-compat.test"] }]
    })
    .to_string();
    let (zip_100, sha_100) = make_zip(
        &dir.join("pkg-100.zip"),
        &[
            ("plugin.json", manifest_100.as_bytes()),
            ("main.py", make_script("Compat100", "1.0.0").as_bytes()),
        ],
    );

    let manifest_110 = serde_json::json!({
        "protocol": 1,
        "id": "compat-demo",
        "min_solen_version": "0.7.0",
        "name": "兼容演示三语",
        "name_i18n": { "en": "Compat Demo i18n", "zh-Hant": "相容展示三語" },
        "version": "1.1.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["compat070.test"] }]
    })
    .to_string();
    let (zip_110, sha_110) = make_zip(
        &dir.join("pkg-110.zip"),
        &[
            ("plugin.json", manifest_110.as_bytes()),
            ("main.py", make_script("Compat110", "1.1.0").as_bytes()),
        ],
    );

    let manifest_200 = serde_json::json!({
        "protocol": 1,
        "id": "compat-demo",
        "min_solen_version": "0.7.1",
        "name": "兼容演示071",
        "name_i18n": { "en": "Compat Demo 071" },
        "version": "2.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "permissions": ["any-host"],
        "claims": [{ "any_host": true, "pattern": "^https://compat071\\.test/" }]
    })
    .to_string();
    let (zip_200, sha_200) = make_zip(
        &dir.join("pkg-200.zip"),
        &[
            ("plugin.json", manifest_200.as_bytes()),
            ("main.py", make_script("Compat200", "2.0.0").as_bytes()),
        ],
    );

    let manifest_conflict = serde_json::json!({
        "protocol": 1,
        "id": "compat-demo",
        "min_solen_version": "0.7.0",
        "name": "冲突包",
        "version": "1.2.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "permissions": ["any-host"],
        "claims": [{ "hosts": ["compat070.test"] }]
    })
    .to_string();
    let (zip_conflict, sha_conflict) = make_zip(
        &dir.join("pkg-conflict.zip"),
        &[
            ("plugin.json", manifest_conflict.as_bytes()),
            ("main.py", make_script("Conflict", "1.2.0").as_bytes()),
        ],
    );

    // GitHub 不兼容源码包（协议 2，要求 ui.version = 2，min_solen_version = 0.7.0）
    let gh_commit = "a".repeat(40);
    let manifest_gh_ui = serde_json::json!({
        "protocol": 2,
        "id": "compat-demo",
        "min_solen_version": "0.7.0",
        "name": "界面不兼容",
        "version": "1.3.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "runtimes": ["python"],
        "ui": { "version": 2, "entries": [] }
    })
    .to_string();
    let (gh_zip, _gh_sha) = make_zip(
        &dir.join("gh-ui-incompat.zip"),
        &[
            ("repo-top/plugin.json", manifest_gh_ui.as_bytes()),
            ("repo-top/main.py", b"raise SystemExit('must not run')\n"),
        ],
    );

    // 本地目录：不兼容界面版本（含哨兵脚本，验证绝不启动）
    let sentinel = dir.join("must-not-run.sentinel");
    let sentinel_script = format!(
        "from pathlib import Path\nPath({:?}).write_text('ran')\n",
        sentinel.to_string_lossy()
    );
    let local_ui_incompat = dir.join("local-ui-incompat");
    std::fs::create_dir_all(&local_ui_incompat).unwrap();
    std::fs::write(local_ui_incompat.join("plugin.json"), &manifest_gh_ui).unwrap();
    std::fs::write(local_ui_incompat.join("main.py"), &sentinel_script).unwrap();

    // 动态可控的索引服务端
    #[derive(Clone)]
    struct IndexResp {
        v2_status: axum::http::StatusCode,
        v2_body: String,
        v1_body: String,
    }
    let state = Arc::new(Mutex::new(IndexResp {
        v2_status: axum::http::StatusCode::OK,
        v2_body: String::new(),
        v1_body: String::new(),
    }));

    let (base, _server_task) = {
        let state = state.clone();
        let z100 = zip_100.clone();
        let z110 = zip_110.clone();
        let z200 = zip_200.clone();
        let zconf = zip_conflict.clone();
        let zgh = gh_zip.clone();
        let gh_sha_path = format!("/owner/repo/zip/{gh_commit}");
        let gh_commit_json = serde_json::json!({ "sha": gh_commit }).to_string();
        rt.block_on(async move {
            let s_v2 = state.clone();
            let s_v1 = state.clone();
            let app = axum::Router::new()
                .route(
                    "/index-v2.json",
                    axum::routing::get(move || {
                        let resp = s_v2.lock().unwrap().clone();
                        async move { (resp.v2_status, resp.v2_body) }
                    }),
                )
                .route(
                    "/index.json",
                    axum::routing::get(move || {
                        let body = s_v1.lock().unwrap().v1_body.clone();
                        async move { body }
                    }),
                )
                .route(
                    "/pkg/100.zip",
                    axum::routing::get(move || {
                        let b = z100.clone();
                        async move { b }
                    }),
                )
                .route(
                    "/pkg/110.zip",
                    axum::routing::get(move || {
                        let b = z110.clone();
                        async move { b }
                    }),
                )
                .route(
                    "/pkg/200.zip",
                    axum::routing::get(move || {
                        let b = z200.clone();
                        async move { b }
                    }),
                )
                .route(
                    "/pkg/conflict.zip",
                    axum::routing::get(move || {
                        let b = zconf.clone();
                        async move { b }
                    }),
                )
                .route(
                    "/repos/owner/repo/commits/v1.3.0",
                    axum::routing::get(move || {
                        let body = gh_commit_json.clone();
                        async move { body }
                    }),
                )
                .route(
                    &gh_sha_path,
                    axum::routing::get(move || {
                        let b = zgh.clone();
                        async move { b }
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

    // 写入 v1（仅含 0.6.x 兼容包 1.0.0）与 v2（同渠道含 2.0.0[0.7.1]、1.1.0[0.7.0]、1.0.0[0.6.x] 与仅界面不兼容插件）
    let v1_index = serde_json::json!({
        "version": 1,
        "repository": "solen-app/plugins",
        "generated_at": 100,
        "plugins": [{
            "id": "compat-demo",
            "name": "兼容演示",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "default_channel": "stable",
            "claims": [{ "hosts": ["legacy-compat.test"] }],
            "channels": {
                "stable": {
                    "version": "1.0.0",
                    "commit": "1".repeat(40),
                    "url": format!("{base}/pkg/100.zip"),
                    "size": zip_100.len(),
                    "sha256": sha_100,
                    "updated_at": 100
                }
            }
        }]
    })
    .to_string();

    let v2_index_normal = serde_json::json!({
        "version": 2,
        "repository": "solen-app/plugins",
        "generated_at": 300,
        "plugins": [
            {
                "id": "compat-demo",
                "name": "兼容演示三语",
                "name_i18n": { "en": "Compat Demo i18n" },
                "default_channel": "stable",
                "channels": {
                    "stable": [
                        {
                            "version": "2.0.0",
                            "commit": "2".repeat(40),
                            "url": format!("{base}/pkg/200.zip"),
                            "size": zip_200.len(),
                            "sha256": sha_200,
                            "updated_at": 300,
                            "protocol": 1,
                            "min_solen_version": "0.7.1",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": ["any-host"],
                            "claims": [{ "any_host": true, "pattern": "^https://compat071\\.test/" }]
                        },
                        {
                            "version": "1.1.0",
                            "commit": "1".repeat(40),
                            "url": format!("{base}/pkg/110.zip"),
                            "size": zip_110.len(),
                            "sha256": sha_110,
                            "updated_at": 200,
                            "protocol": 1,
                            "min_solen_version": "0.7.0",
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["compat070.test"] }],
                            "name": "兼容演示三语",
                            "name_i18n": { "en": "Compat Demo i18n", "zh-Hant": "相容展示三語" }
                        },
                        {
                            "version": "1.0.0",
                            "commit": "0".repeat(40),
                            "url": format!("{base}/pkg/100.zip"),
                            "size": zip_100.len(),
                            "sha256": sha_100,
                            "updated_at": 100,
                            "protocol": 1,
                            "ops": ["resolve"],
                            "runtimes": ["python"],
                            "permissions": [],
                            "claims": [{ "hosts": ["legacy-compat.test"] }]
                        }
                    ]
                }
            },
            {
                "id": "ui-mismatch",
                "name": "界面版本不兼容插件",
                "default_channel": "stable",
                "channels": {
                    "stable": [{
                        "version": "1.0.0",
                        "commit": "3".repeat(40),
                        "url": format!("{base}/pkg/110.zip"),
                        "size": zip_110.len(),
                        "sha256": sha_110,
                        "updated_at": 250,
                        "protocol": 2,
                        "min_solen_version": "0.7.0",
                        "ui_version": 2,
                        "ops": ["resolve"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "claims": [{ "hosts": ["ui-mismatch.test"] }]
                    }]
                }
            }
        ]
    })
    .to_string();

    {
        let mut guard = state.lock().unwrap();
        guard.v1_body = v1_index.clone();
        guard.v2_body = v2_index_normal.clone();
    }

    let host_070 = HostCompat {
        solen_version: SolenVersion::new(0, 7, 0),
        protocols: vec![1, 2],
        ui_versions: vec![1],
        runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
        contracts: BTreeMap::new(),
    };
    let host_071 = HostCompat {
        solen_version: SolenVersion::new(0, 7, 1),
        ..host_070.clone()
    };

    let open_service = |compat: HostCompat| {
        let (service, events) = Service::new(
            Store::open(&dir.join("tasks.sqlite")).unwrap(),
            NonZeroUsize::new(8).unwrap(),
            TorrentNetwork::Loopback {
                public_trackers: Vec::new(),
            },
            solen_app::pikpak::Endpoints::official(),
            PluginConfig {
                root: dir.join("plugins"),
                bundle: Some(runtime_bundle()),
                repository: "solen-app/plugins".to_owned(),
                index: Url::parse(&format!("{base}/index-v2.json")).unwrap(),
                repo_index_base: None,
                official_mirror: None,
                index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
                package_timeouts: None,
                github: GitHub {
                    api: Url::parse(&format!("{base}/")).unwrap(),
                    archive: Url::parse(&format!("{base}/")).unwrap(),
                },
                legacy: None,
                update_every: None,
                host_compat: compat,
            },
        )
        .unwrap();
        service.set_proxy(&Proxy::Direct).unwrap();
        (service, events)
    };

    // --- 阶段 1：0.7.0 宿主面对 index-v2.json（同渠道 0.7.1 + 0.7.0 + 0.6.x） ---
    let (service, mut events) = open_service(host_070.clone());

    // 1a. 先测试仅存在旧索引（v2 返回 404 时平滑回退 index.json 并安装旧包 1.0.0）
    {
        let mut guard = state.lock().unwrap();
        guard.v2_status = axum::http::StatusCode::NOT_FOUND;
    }
    let idx_v1 = rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    assert_eq!(idx_v1.version, 1);
    service
        .install_plugin(
            "compat-demo",
            InstallFrom::Repo {
                repository: None,
                id: "compat-demo".to_owned(),
                channel: None,
            },
            Accept::default(),
        )
        .unwrap();
    let installed_100 = wait_plugin_settled(&rt, &service, &mut events, "compat-demo");
    assert_eq!(installed_100.version.as_deref(), Some("1.0.0"));
    assert_eq!(installed_100.state, PluginState::Ready);

    // 1b. v2 返回 500 时绝不静默降级到 index.json
    {
        let mut guard = state.lock().unwrap();
        guard.v2_status = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    }
    assert!(matches!(
        rt.block_on(service.plugin_index(true)).unwrap(),
        Err(Error::PluginIndex(_))
    ));

    // 1c. 恢复 v2：0.7.0 宿主只选中 1.1.0（跳过 2.0.0[0.7.1]），并以此版本计算更新与权限
    {
        let mut guard = state.lock().unwrap();
        guard.v2_status = axum::http::StatusCode::OK;
    }
    let idx_v2 = rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    assert_eq!(idx_v2.version, 2);

    let inspect_repo = rt
        .block_on(service.inspect_plugin(InstallFrom::Repo {
            repository: None,
            id: "compat-demo".to_owned(),
            channel: None,
        }))
        .unwrap()
        .unwrap();
    assert_eq!(inspect_repo.version, "1.1.0");
    assert!(inspect_repo.permissions.is_empty());

    // 界面版本不兼容插件：最低版本满足(0.7.0)但 ui_version=2 不兼容，明确报错
    let ui_err = rt
        .block_on(service.inspect_plugin(InstallFrom::Repo {
            repository: None,
            id: "ui-mismatch".to_owned(),
            channel: None,
        }))
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        ui_err,
        Error::Install(InstallError::Incompatible(IncompatReason::UiVersion {
            required: 2,
            ..
        }))
    ));

    // 从 1.0.0 更新：应检测到 1.1.0（而非 2.0.0），更新后 1.1.0 为当前、1.0.0 为上一版
    let before_update = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "compat-demo")
        .unwrap();
    assert_eq!(
        before_update.update.as_ref().map(|u| u.version.as_str()),
        Some("1.1.0")
    );
    service
        .update_plugin("compat-demo", Accept::default())
        .unwrap();
    let installed_110 = wait_plugin_settled(&rt, &service, &mut events, "compat-demo");
    assert_eq!(installed_110.version.as_deref(), Some("1.1.0"));
    assert_eq!(installed_110.previous.as_deref(), Some("1.0.0"));
    assert_eq!(installed_110.state, PluginState::Ready);
    assert_eq!(installed_110.update, None);

    // 验证 1.1.0（三语清单）真实可下载
    let tid = paste_one(&rt, &service, "https://compat070.test/v/1", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, tid)), Status::Done);
    assert_eq!(
        std::fs::read(out_dir.join("Compat110.mp4")).unwrap(),
        media_bytes
    );

    // 1d. 索引与包冲突：索引声称 1.2.0 无权限，但包内声明 any-host → 拒绝安装并保留 1.1.0
    {
        let mut guard = state.lock().unwrap();
        guard.v2_body = serde_json::json!({
            "version": 2,
            "repository": "solen-app/plugins",
            "generated_at": 400,
            "plugins": [{
                "id": "compat-demo",
                "name": "冲突包",
                "default_channel": "stable",
                "channels": {
                    "stable": [{
                        "version": "1.2.0",
                        "commit": "4".repeat(40),
                        "url": format!("{base}/pkg/conflict.zip"),
                        "size": zip_conflict.len(),
                        "sha256": sha_conflict,
                        "updated_at": 400,
                        "protocol": 1,
                        "min_solen_version": "0.7.0",
                        "ops": ["resolve"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "claims": [{ "hosts": ["compat070.test"] }]
                    }]
                }
            }]
        })
        .to_string();
    }
    let _ = rt.block_on(service.plugin_index(true)).unwrap().unwrap();
    service
        .update_plugin("compat-demo", Accept::default())
        .unwrap();
    let after_conflict = wait_plugin_settled(&rt, &service, &mut events, "compat-demo");
    assert_eq!(after_conflict.version.as_deref(), Some("1.1.0"));
    assert!(matches!(after_conflict.state, PluginState::UpdateFailed(_)));

    // 1e. 手动安装（本地目录与 GitHub 标签）不兼容界面版本：在启动插件前拒绝，且保留 1.1.0
    let local_err = rt
        .block_on(service.inspect_plugin(InstallFrom::Local(local_ui_incompat.clone())))
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        local_err,
        Error::Install(InstallError::Incompatible(IncompatReason::UiVersion {
            required: 2,
            ..
        }))
    ));
    service
        .install_plugin(
            "compat-demo",
            InstallFrom::Local(local_ui_incompat.clone()),
            Accept::default(),
        )
        .unwrap();
    let after_local = wait_plugin_settled(&rt, &service, &mut events, "compat-demo");
    assert_eq!(after_local.version.as_deref(), Some("1.1.0"));
    assert!(matches!(after_local.state, PluginState::UpdateFailed(_)));
    assert!(!sentinel.exists(), "不兼容的本地插件不应启动子进程");

    service
        .install_plugin(
            "compat-demo",
            InstallFrom::GitHub {
                repository: "owner/repo".to_owned(),
                tag: "v1.3.0".to_owned(),
                path: String::new(),
            },
            Accept::default(),
        )
        .unwrap();
    let after_gh = wait_plugin_settled(&rt, &service, &mut events, "compat-demo");
    assert_eq!(after_gh.version.as_deref(), Some("1.1.0"));
    assert!(matches!(after_gh.state, PluginState::UpdateFailed(_)));

    // 1f. 篡改上一版槽位为不兼容清单 + 哨兵脚本，验证回退在启动前被拒绝，不运行子进程且保留 1.1.0
    let installed_root = dir.join("plugins/installed/compat-demo");
    let prev_slot_dir = std::fs::read_dir(&installed_root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("v1.0.0-"))
        })
        .expect("应存在 1.0.0 上一版槽位");
    std::fs::write(
        prev_slot_dir.join("package/plugin.json"),
        serde_json::json!({
            "protocol": 1,
            "id": "compat-demo",
            "min_solen_version": "0.7.1",
            "name": "高版本上一版",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(prev_slot_dir.join("package/main.py"), &sentinel_script).unwrap();

    service.rollback_plugin("compat-demo").unwrap();
    let after_rb = wait_plugin_settled(&rt, &service, &mut events, "compat-demo");
    assert_eq!(after_rb.version.as_deref(), Some("1.1.0"));
    assert!(matches!(after_rb.state, PluginState::UpdateFailed(_)));
    assert!(!sentinel.exists(), "不兼容的上一版在回退时不得启动子进程");

    // 确认 1.1.0 依旧完好可用
    let tid2 = paste_one(&rt, &service, "https://compat070.test/v/2", &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, tid2)), Status::Done);
    service.close().unwrap();
    drop(events);
    drop(service);

    // --- 阶段 2：升级宿主到 0.7.1，确认同一 index-v2.json 立即识别 2.0.0 并可安装 ---
    {
        let mut guard = state.lock().unwrap();
        guard.v2_body = v2_index_normal;
    }
    let (service_071, mut events_071) = open_service(host_071);
    let _ = rt
        .block_on(service_071.plugin_index(true))
        .unwrap()
        .unwrap();
    let info_071 = service_071
        .plugins()
        .into_iter()
        .find(|p| p.id == "compat-demo")
        .unwrap();
    assert_eq!(
        info_071.update.as_ref().map(|u| u.version.as_str()),
        Some("2.0.0")
    );
    assert!(info_071.update.as_ref().unwrap().confirm);
    service_071
        .update_plugin(
            "compat-demo",
            Accept {
                permissions: vec![Permission::AnyHost],
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    let installed_200 = wait_plugin_settled(&rt, &service_071, &mut events_071, "compat-demo");
    assert_eq!(installed_200.version.as_deref(), Some("2.0.0"));
    assert_eq!(installed_200.state, PluginState::Ready);
    service_071.close().unwrap();
    drop(events_071);
    drop(service_071);

    // --- 阶段 3：把已装 2.0.0 的数据目录交回 0.7.0 宿主，且索引中 2.0.0 已被 2.1.0 顶出、无 history，
    //     验证绝不自动降级到 1.1.0 ---
    {
        let mut guard = state.lock().unwrap();
        let mut evicted: serde_json::Value = serde_json::from_str(&guard.v2_body).unwrap();
        evicted["plugins"][0]["channels"]["stable"][0]["version"] = serde_json::json!("2.1.0");
        evicted["plugins"][0]["history"] = serde_json::json!([]);
        guard.v2_body = evicted.to_string();
    }
    let (service_back, _events_back) = open_service(host_070);
    let _ = rt
        .block_on(service_back.plugin_index(true))
        .unwrap()
        .unwrap();
    let back_info = service_back
        .plugins()
        .into_iter()
        .find(|p| p.id == "compat-demo")
        .unwrap();
    assert_eq!(back_info.version.as_deref(), Some("2.0.0"));
    assert!(
        matches!(back_info.state, PluginState::Broken(_)),
        "启动加载不兼容的 2.0.0 应标为不可运行"
    );
    assert_eq!(
        back_info.update, None,
        "即使 2.0.0 已被顶出且无 history，也绝不自动降级到 1.1.0"
    );
    service_back.close().unwrap();
}

/// 回归验证 13b P1：
/// 1. 冷启动时代理拒绝 GitHub 索引（502），后台更新检查与新任务 `suggest`、非强制 `plugin_index(false)` 并发合并单飞、共享失败，
///    总代理连接次数受 `INDEX_RETRY`（2 次）严格约束，本地直链下载在数秒内完成（不再串行耗时 137 秒 / 32 次连接）；
/// 2. 负缓存窗口内非强制调用与后续直链任务 0 新增代理连接且不掩盖错误；
/// 3. 手动 `refresh: true`、修改代理设置与增删第三方仓库均立即清除负缓存，允许立刻重试恢复。
#[test]
fn index_single_flight_negative_cache_and_invalidation_under_refusing_proxy() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = test_dir("index-single-flight-backoff");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    let connect_hits = Arc::new(AtomicUsize::new(0));
    let index_hits = Arc::new(AtomicUsize::new(0));
    let index_healthy = Arc::new(AtomicBool::new(false));

    let valid_index_json = |repo: &str| {
        serde_json::json!({
            "version": 2,
            "repository": repo,
            "generated_at": 1_796_621_898,
            "plugins": []
        })
        .to_string()
    };

    let (media_base, index_base, proxy_url) = rt.block_on(async {
        // 1. 本地媒体服务器
        let body = payload.clone();
        let media_app = axum::Router::new().route(
            "/cold_test.bin",
            get(move || {
                let b = body.clone();
                async move { ([("content-type", "application/octet-stream")], b) }
            }),
        );
        let media_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let media_addr = media_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(media_listener, media_app).await.unwrap() });

        // 2. 可控故障/恢复的本地索引服务器（含第三方仓库端点）
        let hits = index_hits.clone();
        let healthy = index_healthy.clone();
        let default_doc = valid_index_json("solen-app/plugins");
        let extra_doc = valid_index_json("third/repo");
        let index_app = axum::Router::new()
            .route(
                "/index-v2.json",
                get(move || {
                    let hits = hits.clone();
                    let healthy = healthy.clone();
                    let doc = default_doc.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if healthy.load(Ordering::SeqCst) {
                            (
                                StatusCode::OK,
                                [("content-type", "application/json")],
                                doc,
                            )
                        } else {
                            (
                                StatusCode::BAD_GATEWAY,
                                [("content-type", "text/plain")],
                                "upstream proxy error".to_owned(),
                            )
                        }
                    }
                }),
            )
            .route(
                "/third/repo/index-v2.json",
                get(move || {
                    let doc = extra_doc.clone();
                    async move { (StatusCode::OK, [("content-type", "application/json")], doc) }
                }),
            );
        let index_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let index_addr = index_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(index_listener, index_app).await.unwrap() });

        // 3. 本地代理：对 CONNECT（如 github.com:443）计数并回 502，对本地媒体 GET 透传到 media_addr
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let c_hits = connect_hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = proxy_listener.accept().await else {
                    break;
                };
                let c_hits = c_hits.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = client.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("CONNECT ") {
                        c_hits.fetch_add(1, Ordering::SeqCst);
                        let _ = client
                            .write_all(
                                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    // 明文代理转发本地媒体请求（重写绝对 URI 为路径）
                    let mut parts = first_line.split_whitespace();
                    let (Some(method), Some(uri), Some(ver)) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        return;
                    };
                    let Ok(parsed) = Url::parse(uri) else {
                        return;
                    };
                    if parsed.port() != Some(media_addr.port()) {
                        let _ = client
                            .write_all(
                                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let Ok(mut upstream) = tokio::net::TcpStream::connect(media_addr).await else {
                        return;
                    };
                    let path = parsed.path();
                    let rest = req.split_once("\r\n").map_or("", |(_, r)| r);
                    let rewritten = format!("{method} {path} {ver}\r\n{rest}");
                    if upstream.write_all(rewritten.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });

        (
            format!("http://{media_addr}"),
            format!("http://{index_addr}"),
            Url::parse(&format!("http://{proxy_addr}")).unwrap(),
        )
    });

    // --- 阶段 1：预写 502 代理配置后冷启动（开启后台更新检查），模拟 13b 冷启动场景 ---
    let cold_db = dir.join("cold/tasks.sqlite");
    std::fs::create_dir_all(cold_db.parent().unwrap()).unwrap();
    {
        let (init_svc, _) = Service::new(
            Store::open(&cold_db).unwrap(),
            NonZeroUsize::new(4).unwrap(),
            TorrentNetwork::Loopback {
                public_trackers: Vec::new(),
            },
            solen_app::pikpak::Endpoints::official(),
            PluginConfig::without_plugins(dir.join("cold/plugins")),
        )
        .unwrap();
        init_svc.set_proxy(&Proxy::Url(proxy_url.clone())).unwrap();
        init_svc.close().unwrap();
    }

    let started = Instant::now();
    let (cold_svc, mut cold_ev) = Service::new(
        Store::open(&cold_db).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("cold/plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(
                "https://github.com/solen-app/plugins/releases/download/index/index-v2.json",
            )
            .unwrap(),
            repo_index_base: None,
            official_mirror: None,
            index_timeouts: PluginConfig::DEFAULT_INDEX_TIMEOUTS,
            package_timeouts: None,
            github: GitHub {
                api: Url::parse("http://127.0.0.1:9/").unwrap(),
                archive: Url::parse("http://127.0.0.1:9/").unwrap(),
            },
            legacy: None,
            update_every: Some(Duration::from_secs(3600)),
            host_compat: solen_plugin::HostCompat::current(),
        },
    )
    .unwrap();

    // 紧接着并发触发：粘贴本地直链（走 suggest）+ 2 个非强制 plugin_index(false)
    let f1 = cold_svc.plugin_index(false);
    let f2 = cold_svc.plugin_index(false);
    let tid = paste_one(
        &rt,
        &cold_svc,
        &format!("{media_base}/cold_test.bin"),
        &out_dir,
    );
    assert_eq!(rt.block_on(wait_ended(&mut cold_ev, tid)), Status::Done);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "冷启动 502 代理下本地直链下载耗时过长：{elapsed:?}"
    );
    assert_eq!(
        std::fs::read(out_dir.join("cold_test.bin")).unwrap(),
        payload
    );

    let r1 = rt.block_on(f1).unwrap();
    let r2 = rt.block_on(f2).unwrap();
    assert!(matches!(r1, Err(solen_app::Error::PluginIndex(_))));
    assert!(matches!(r2, Err(solen_app::Error::PluginIndex(_))));
    let hits_after_burst = connect_hits.load(Ordering::SeqCst);
    assert!(
        hits_after_burst <= 2,
        "后台检查 + suggest + 并发非强制索引查询应合并为单飞 1 轮（<=2 次连接），实测 {hits_after_burst}"
    );

    // 负缓存窗口内再调用 3 次非强制查询与 1 次本地直链下载：0 新增代理连接
    for _ in 0..3 {
        let err = rt.block_on(cold_svc.plugin_index(false)).unwrap();
        assert!(matches!(err, Err(solen_app::Error::PluginIndex(_))));
    }
    let tid2 = paste_one(
        &rt,
        &cold_svc,
        &format!("{media_base}/cold_test.bin?second=1"),
        &out_dir,
    );
    assert_eq!(rt.block_on(wait_ended(&mut cold_ev, tid2)), Status::Done);
    assert_eq!(
        connect_hits.load(Ordering::SeqCst),
        hits_after_burst,
        "负缓存窗口内非强制调用不应新增任何代理连接"
    );

    // 手动 refresh: true 跳过负缓存重新尝试并如实上抛错误
    let refresh_err = rt.block_on(cold_svc.plugin_index(true)).unwrap();
    assert!(matches!(refresh_err, Err(solen_app::Error::PluginIndex(_))));
    assert!(
        connect_hits.load(Ordering::SeqCst) > hits_after_burst,
        "手动 refresh: true 必须清除负缓存重新请求代理"
    );
    cold_svc.close().unwrap();

    // --- 阶段 2：无成功缓存前提下，分别验证 refresh: true、增删仓库、代理变更清除负缓存即时恢复 ---
    let open_recover_service = |name: &str| {
        let sub = dir.join(name);
        std::fs::create_dir_all(&sub).unwrap();
        let (svc, _ev) = Service::new(
            Store::open(&sub.join("tasks.sqlite")).unwrap(),
            NonZeroUsize::new(4).unwrap(),
            TorrentNetwork::Loopback {
                public_trackers: Vec::new(),
            },
            solen_app::pikpak::Endpoints::official(),
            PluginConfig {
                root: sub.join("plugins"),
                bundle: Some(runtime_bundle()),
                repository: "solen-app/plugins".to_owned(),
                index: Url::parse(&format!("{index_base}/index-v2.json")).unwrap(),
                repo_index_base: Some(Url::parse(&format!("{index_base}/")).unwrap()),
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
            },
        )
        .unwrap();
        svc.set_proxy(&Proxy::Direct).unwrap();
        svc
    };

    // 2a. 502 失败写入负缓存 -> 服务端恢复 -> 非强制仍在负缓存 -> 手动 refresh: true 立即成功
    {
        index_healthy.store(false, Ordering::SeqCst);
        let svc = open_recover_service("recover-refresh");
        let before = index_hits.load(Ordering::SeqCst);
        let err = rt.block_on(svc.plugin_index(false)).unwrap();
        assert!(matches!(err, Err(solen_app::Error::PluginIndex(_))));
        let after_fail = index_hits.load(Ordering::SeqCst);
        assert!(after_fail - before <= 2);

        index_healthy.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                rt.block_on(svc.plugin_index(false)).unwrap(),
                Err(solen_app::Error::PluginIndex(_))
            ),
            "负缓存窗口内非强制调用应直接返回失败"
        );
        assert_eq!(index_hits.load(Ordering::SeqCst), after_fail);

        let ok_idx = rt.block_on(svc.plugin_index(true)).unwrap().unwrap();
        assert_eq!(ok_idx.repository, "solen-app/plugins");
        assert_eq!(index_hits.load(Ordering::SeqCst), after_fail + 1);
        svc.close().unwrap();
    }

    // 2b. 添加第三方仓库清除负缓存：默认仓库失败进负缓存后添加 third/repo，非强制查询立即重拉成功
    {
        index_healthy.store(false, Ordering::SeqCst);
        let svc = open_recover_service("recover-add-repo");
        assert!(matches!(
            rt.block_on(svc.plugin_index(false)).unwrap(),
            Err(solen_app::Error::PluginIndex(_))
        ));
        let before_add_hits = index_hits.load(Ordering::SeqCst);
        index_healthy.store(true, Ordering::SeqCst);
        let _added = rt
            .block_on(svc.add_plugin_repo("third/repo"))
            .unwrap()
            .unwrap();
        let after_add = rt.block_on(svc.plugin_index(false)).unwrap().unwrap();
        assert_eq!(after_add.repository, "solen-app/plugins");
        assert_eq!(index_hits.load(Ordering::SeqCst), before_add_hits + 1);
        svc.close().unwrap();
    }

    // 2c. 移除第三方仓库清除负缓存：先预加 third/repo，再让默认仓库失败进负缓存，移除 third/repo 后非强制查询立即重拉成功
    {
        index_healthy.store(false, Ordering::SeqCst);
        let svc = open_recover_service("recover-remove-repo");
        let _added = rt
            .block_on(svc.add_plugin_repo("third/repo"))
            .unwrap()
            .unwrap();
        assert!(matches!(
            rt.block_on(svc.plugin_index(false)).unwrap(),
            Err(solen_app::Error::PluginIndex(_))
        ));
        let before_rm_hits = index_hits.load(Ordering::SeqCst);
        index_healthy.store(true, Ordering::SeqCst);
        svc.remove_plugin_repo("third/repo").unwrap();
        let after_rm = rt.block_on(svc.plugin_index(false)).unwrap().unwrap();
        assert_eq!(after_rm.repository, "solen-app/plugins");
        assert_eq!(index_hits.load(Ordering::SeqCst), before_rm_hits + 1);
        svc.close().unwrap();
    }

    // 2d. 代理指向关闭端口（Connection Refused）写入负缓存 -> 改回 Direct 立即清负缓存，非强制查询立刻重拉成功
    {
        index_healthy.store(true, Ordering::SeqCst);
        let svc = open_recover_service("recover-proxy-change");
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let closed_proxy = Url::parse(&format!("http://127.0.0.1:{closed_port}")).unwrap();
        svc.set_proxy(&Proxy::Url(closed_proxy)).unwrap();
        assert!(matches!(
            rt.block_on(svc.plugin_index(false)).unwrap(),
            Err(solen_app::Error::PluginIndex(_))
        ));
        let before_switch = index_hits.load(Ordering::SeqCst);
        svc.set_proxy(&Proxy::Direct).unwrap();
        let recovered = rt.block_on(svc.plugin_index(false)).unwrap().unwrap();
        assert_eq!(recovered.repository, "solen-app/plugins");
        assert_eq!(index_hits.load(Ordering::SeqCst), before_switch + 1);
        svc.close().unwrap();
    }
}

/// 验证新任务 `suggest` 在索引挂死/极慢时受短时上限超时约束、响应任务取消，且单仓库慢/失败不拖垮其他健康仓库。
#[test]
fn suggest_respects_short_timeout_and_cancellation_on_stalled_index() {
    use std::time::{Duration, Instant};

    use solen_app::{Ask, Offer, Stage};

    let dir = test_dir("suggest-timeout-cancel");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let clip = b"fast-local-file-body-0123456789".to_vec();
    let extra_index_doc = serde_json::json!({
        "version": 2,
        "repository": "fast/repo",
        "generated_at": 1_796_621_898,
        "plugins": [{
            "id": "fast-vid",
            "name": "快速推荐插件",
            "default_channel": "stable",
            "channels": {
                "stable": [{
                    "version": "1.0.0",
                    "protocol": 1,
                    "commit": "4444444444444444444444444444444444444444",
                    "url": "https://example.invalid/fast.zip",
                    "size": 128,
                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                    "ops": ["resolve"],
                    "runtimes": ["python"],
                    "permissions": [],
                    "claims": [{ "hosts": ["fast-suggest.test"] }],
                    "wheels": {},
                    "updated_at": 1_796_621_898
                }]
            }
        }]
    })
    .to_string();

    let base = rt.block_on(async {
        let body = clip.clone();
        let fast_doc = extra_index_doc.clone();
        let app = axum::Router::new()
            .route(
                "/stalled/index-v2.json",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    (StatusCode::OK, "{}")
                }),
            )
            .route(
                "/fast/repo/index-v2.json",
                get(move || {
                    let doc = fast_doc.clone();
                    async move { (StatusCode::OK, [("content-type", "application/json")], doc) }
                }),
            )
            .route(
                "/fast.bin",
                get(move || {
                    let b = body.clone();
                    async move { ([("content-type", "application/octet-stream")], b) }
                }),
            )
            .route(
                "/plain-page",
                get(|| async {
                    (
                        [("content-type", "text/html")],
                        "<html><body>plain</body></html>",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    });

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig {
            root: dir.join("plugins"),
            bundle: Some(runtime_bundle()),
            repository: "solen-app/plugins".to_owned(),
            index: Url::parse(&format!("{base}/stalled/index-v2.json")).unwrap(),
            repo_index_base: Some(Url::parse(&format!("{base}/")).unwrap()),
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
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();

    // 1. 索引挂死 30 秒时，本地直链在约 2.5 秒（SUGGEST_TIMEOUT）跳过推荐并完成下载
    let t0 = Instant::now();
    let fast_id = paste_one(&rt, &service, &format!("{base}/fast.bin"), &out_dir);
    assert_eq!(rt.block_on(wait_ended(&mut events, fast_id)), Status::Done);
    let fast_elapsed = t0.elapsed();
    assert!(
        fast_elapsed < Duration::from_secs(6),
        "挂死索引下 suggest 应在短超时内放行本地直链，实测 {fast_elapsed:?}"
    );
    assert_eq!(std::fs::read(out_dir.join("fast.bin")).unwrap(), clip);

    // 2. 索引挂死期间暂停任务：suggest 立即响应取消（远快于 2.5s 超时）
    let t_cancel = Instant::now();
    let cancel_id = paste_one(&rt, &service, &format!("{base}/fast.bin?c=1"), &out_dir);
    std::thread::sleep(Duration::from_millis(120));
    service.pause(cancel_id);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, cancel_id)),
        Status::Paused
    );
    let cancel_elapsed = t_cancel.elapsed();
    assert!(
        cancel_elapsed < Duration::from_millis(1500),
        "任务暂停时 suggest 应立即取消，不应等满超时，实测 {cancel_elapsed:?}"
    );

    // 3. 索引超时时粘贴未认领网页：错误说明仍保留「未能查询插件仓库」与超时信息
    let page_id = paste_one(&rt, &service, &format!("{base}/plain-page"), &out_dir);
    match rt.block_on(wait_ended(&mut events, page_id)) {
        Status::Failed(f) => {
            assert!(
                f.message.contains("未能查询插件仓库") && f.message.contains("超时"),
                "超时跳过推荐后网页失败信息应提示仓库查询超时：{}",
                f.message
            );
        }
        other => panic!("预期网页失败：{other:?}"),
    }

    // 4. 添加健康的第三方仓库：即使默认仓库挂死超时，仍能命中第三方仓库推荐插件
    let _added = rt
        .block_on(service.add_plugin_repo("fast/repo"))
        .unwrap()
        .unwrap();
    let sug_id = paste_one(&rt, &service, "https://fast-suggest.test/watch/1", &out_dir);
    assert_eq!(
        rt.block_on(wait_ended(&mut events, sug_id)),
        Status::Waiting(Ask::Components)
    );
    match service.stage(sug_id).unwrap() {
        Some(Stage::Asking(Offer::Components(offer))) => {
            assert_eq!(offer.id, "fast-vid");
            assert_eq!(offer.repository.as_deref(), Some("fast/repo"));
        }
        other => panic!("预期来自健康第三方仓库的 Offer::Components：{other:?}"),
    }
    service.close().unwrap();
}
