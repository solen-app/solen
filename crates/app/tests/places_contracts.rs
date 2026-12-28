//! 协议第 3 版功能区聚合、位置操作、统一粘贴解析、跨插件凭据隔离与两阶段游标分批下载端到端集成测试。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::Path as AxumPath;
use axum::routing::get;
use hs_m3u8_core::{Proxy, Url};
use solen_app::plugin::{Bundle, Bundled, ContainerRef, StorageRootKind};
use solen_app::{
    Accept, BulkDownloadSource, ContainerPreview, Events, FailureKind, GitHub, InstallFrom, Intake,
    NewPinnedPlace, NewRecentPlace, PasteResolution, PlaceDownloadItem, PlaceIconKind,
    PlaceTargetKind, PluginConfig, PluginState, Service, Status, Store, TorrentNetwork,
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
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "solen-app-places-{}-{name}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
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
            if events.recv().await.is_none() {
                panic!("事件通道提前关闭");
            }
        }
    });
}

fn write_storage_v3_plugin(dir: &Path, http_base: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{
            "protocol": 3,
            "min_solen_version": "0.7.12",
            "id": "v3-storage",
            "name": "测试网盘",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": [
                "login",
                "logout",
                "claims.resolve_url",
                "storage.roots",
                "storage.list",
                "storage.resolve"
            ],
            "runtimes": ["python"],
            "ui": { "version": 1 },
            "session": { "mode": "multiplex", "scope": "account" },
            "provides": {
                "claims": {
                    "hosts": ["shared.example.test", "drive.example.test"]
                },
                "storage": { "version": 1, "accounts": true }
            }
        }"#,
    )
    .unwrap();
    let script = format!(
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, download_items, fail, open_storage

HTTP_BASE = {http_base:?}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on("login")
def login(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    event = req.get("event")
    if event == "open":
        return {{
            "view": {{
                "rev": 1,
                "title": "登录测试网盘",
                "blocks": [
                    {{
                        "type": "form",
                        "fields": [{{"type": "text", "key": "user", "label": "账号", "value": "u1", "required": True}}]
                    }}
                ],
                "actions": [{{"id": "go", "label": "登录", "send": ["user"]}}],
            }}
        }}
    if event == "submit":
        vals = req.get("values")
        user = str(vals.get("user")) if isinstance(vals, dict) else "u1"
        return {{"account": {{"id": user, "name": f"用户 {{user}}", "handle": f"@{{user}}"}}}}
    return {{"cancelled": True}}


@plugin.on("logout")
def logout(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {{}}


@plugin.on_resolve_url
def resolve_url(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req.get("url") or "")
    if "/folder-beta" in url:
        return open_storage("drive-root", "/album", account="beta")
    if "/folder" in url:
        return open_storage("drive-root", "/album")
    if "/single" in url:
        return download_items([{{
            "url": f"{{HTTP_BASE}}/files/one.bin",
            "title": "single-cross-origin.bin",
            "size": 10,
            "headers": {{
                "Authorization": "Bearer cross-origin-secret",
                "X-Safe": "from-resolve-url",
            }},
        }}])
    fail("unsupported", "不支持该链接")


@plugin.on_storage_roots
def storage_roots(ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    acc = ctx.account_id or "anon"
    return {{"roots": [{{"id": "drive-root", "name": f"{{acc}} 网盘", "kind": "folder"}}]}}


@plugin.on_storage_list
def storage_list(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    path = str(req.get("path") or "/")
    cursor = req.get("cursor")
    if path == "/album":
        if cursor == "p2":
            return {{
                "entries": [
                    {{"name": "two.bin", "path": "/album/two.bin", "dir": False, "size": 20}},
                    {{"name": "sub", "path": "/album/sub", "dir": True}},
                    {{"name": "Season 1: Pilot", "path": "/album/Season 1: Pilot", "dir": True}},
                ]
            }}
        return {{
            "entries": [
                {{"name": "one.bin", "path": "/album/one.bin", "dir": False, "size": 10}},
            ],
            "next": "p2",
        }}
    if path == "/album/sub":
        return {{
            "entries": [
                {{"name": "deep.bin", "path": "/album/sub/deep.bin", "dir": False, "size": 30}},
            ]
        }}
    if path == "/album/Season 1: Pilot":
        return {{
            "entries": [
                {{"name": "ep01.bin", "path": "/album/Season 1: Pilot/ep01.bin", "dir": False, "size": 15}},
            ]
        }}
    return {{"entries": []}}


@plugin.on_storage_resolve
def storage_resolve(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    path = str(req.get("path") or "")
    name = path.rsplit("/", 1)[-1]
    return {{
        "url": f"{{HTTP_BASE}}/files/{{name}}",
        "headers": {{
            "X-Plugin": "v3-storage",
            "Authorization": "Bearer secret-storage-token",
            "X-Api-Key": "secret-storage-key",
        }},
    }}


if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(dir.join("main.py"), script).unwrap();
}

fn write_generic_v3_plugin(dir: &Path, http_base: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{
            "protocol": 3,
            "min_solen_version": "0.7.12",
            "id": "v3-generic",
            "name": "测试通用源",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": [
                "claims.resolve_url",
                "generic.list",
                "generic.search"
            ],
            "runtimes": ["python"],
            "session": { "mode": "multiplex", "scope": "plugin" },
            "provides": {
                "claims": {
                    "hosts": ["shared.example.test", "repo.example.test"]
                },
                "generic": {
                    "version": 1,
                    "search": { "filters": [] },
                    "lists": [{ "id": "featured", "title": "精选项目" }]
                }
            }
        }"#,
    )
    .unwrap();
    let script = format!(
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, open_generic

HTTP_BASE = {http_base:?}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on_resolve_url
def resolve_url(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req.get("url") or "")
    return open_generic(f"repo:{{url.rsplit('/', 1)[-1]}}")


@plugin.on_generic_list
def generic_list(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    target = str(req.get("target") or "")
    return {{
        "title": target,
        "view": "rows",
        "columns": ["size"],
        "sections": [
            {{
                "items": [
                    {{
                        "id": "a1",
                        "title": "release.bin",
                        "attrs": {{"size": 10}},
                        "open": {{"kind": "download", "url": f"{{HTTP_BASE}}/files/one.bin"}},
                    }}
                ]
            }}
        ],
    }}


@plugin.on_generic_search
def generic_search(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    q = str(req.get("q") or "")
    return {{
        "title": f"搜索 {{q}}",
        "view": "rows",
        "sections": [],
    }}


if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(dir.join("main.py"), script).unwrap();
}

#[test]
fn places_contracts_paste_isolation_and_two_phase_bulk_download_e2e() {
    let rt = Runtime::new().unwrap();
    let dir = test_dir("e2e");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    // 启动本地 HTTP 文件服务器（同时核验 storage.resolve 返回的敏感头经内存 ephemeral_headers 送达）
    let served_count = Arc::new(AtomicUsize::new(0));
    let auth_header_seen = Arc::new(AtomicUsize::new(0));
    let cross_origin_auth_seen = Arc::new(AtomicUsize::new(0));
    let served_clone = served_count.clone();
    let auth_clone = auth_header_seen.clone();
    let cross_origin_clone = cross_origin_auth_seen.clone();
    let flaky_attempts = Arc::new(AtomicUsize::new(0));
    let flaky_clone = flaky_attempts.clone();
    let http_base = rt.block_on(async move {
        let app = Router::new().route(
            "/files/{name}",
            get(
                move |AxumPath(name): AxumPath<String>, headers: axum::http::HeaderMap| {
                    let served = served_clone.clone();
                    let auth = auth_clone.clone();
                    let cross = cross_origin_clone.clone();
                    let flaky = flaky_clone.clone();
                    async move {
                        if name == "flaky-accepted-by-ask.bin"
                            && flaky.fetch_add(1, Ordering::Relaxed) == 0
                        {
                            return (axum::http::StatusCode::NOT_FOUND, Vec::new());
                        }
                        served.fetch_add(1, Ordering::Relaxed);
                        match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                            Some("Bearer secret-storage-token") => {
                                auth.fetch_add(1, Ordering::Relaxed);
                            }
                            Some("Bearer cross-origin-secret") => {
                                cross.fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {}
                        }
                        let len = match name.as_str() {
                            "one.bin" => 10,
                            "two.bin" => 20,
                            "deep.bin" => 30,
                            "ep01.bin" => 15,
                            _ => 8,
                        };
                        (axum::http::StatusCode::OK, vec![b'x'; len])
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    });

    let storage_dir = dir.join("pkg-storage");
    let generic_dir = dir.join("pkg-generic");
    write_storage_v3_plugin(&storage_dir, &http_base);
    write_generic_v3_plugin(&generic_dir, &http_base);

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
            index: Url::parse("http://127.0.0.1:9/index-v2.json").unwrap(),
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
            host_compat: solen_app::plugin::HostCompat::current(),
        },
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    service.set_folder(&downloads).unwrap();
    service.set_confirm_before_start(false).unwrap();

    // 1. 0 插件时，各插件能力标志为 false，但主导航分段切换器由主程序常驻呈现
    let zero_cap = service.workspace_capabilities();
    assert!(!zero_cap.has_video);
    assert!(!zero_cap.has_places);
    assert!(!zero_cap.has_search);
    assert!(zero_cap.show_section_switcher);

    // 2. 安装两个协议 3 插件
    service
        .install_plugin(
            "v3-storage",
            InstallFrom::Local(storage_dir.clone()),
            Accept::default(),
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "v3-storage");

    let mut sites = BTreeMap::new();
    sites.insert("shared.example.test".to_owned(), "v3-storage".to_owned());
    service
        .install_plugin(
            "v3-generic",
            InstallFrom::Local(generic_dir.clone()),
            Accept {
                permissions: Vec::new(),
                sites,
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "v3-generic");

    let cap = service.workspace_capabilities();
    assert!(!cap.has_video);
    assert!(cap.has_places);
    assert!(cap.has_search);
    assert!(cap.show_section_switcher);

    // 3. 登录两个账号到 v3-storage，验证左栏每个账户各占一行
    for user in ["alpha", "beta"] {
        rt.block_on(async {
            let mut rx = service.open_plugin_login("v3-storage", true).unwrap();
            loop {
                let snap = rx.borrow_and_update().clone();
                if let solen_app::PluginFlowPhase::Showing { view, .. } = snap.phase {
                    let mut vals = BTreeMap::new();
                    vals.insert(
                        "user".to_owned(),
                        serde_json::Value::String(user.to_owned()),
                    );
                    service
                        .submit_plugin_login("v3-storage", &snap.flow_id, view.rev, "go", vals)
                        .await
                        .unwrap()
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
            loop {
                let snap = rx.borrow_and_update().clone();
                if matches!(snap.phase, solen_app::PluginFlowPhase::LoginDone { .. }) {
                    break;
                }
                rx.changed().await.unwrap();
            }
        });
    }

    let sidebar = service.places_sidebar().unwrap();
    let storage_rows: Vec<_> = sidebar
        .accounts
        .iter()
        .filter(|row| row.plugin_id == "v3-storage")
        .collect();
    assert_eq!(storage_rows.len(), 2, "同插件两个已登录账号应各占一行");
    assert!(
        sidebar
            .accounts
            .iter()
            .any(|row| row.plugin_id == "v3-generic" && row.account_id.is_none()),
        "公开通用列表源应在左栏账户区占一行"
    );

    // 4. 跨插件凭据隔离：把 v3-storage 的账号 ID 传给 v3-generic 必须被拒绝
    let cross_err = rt.block_on(async {
        service
            .generic_list(
                "v3-generic",
                Some("alpha".to_owned()),
                "featured".to_owned(),
                solen_app::plugin::GenericListQuery::default(),
                None,
            )
            .await
            .unwrap()
    });
    assert!(cross_err.is_err(), "跨插件传入其他插件的账号 ID 必须被拒绝");

    // 5. 统一粘贴解析：多插件重合返回全部候选、容器返回 OpenContainer + 首层预览、单文件返回 DirectDownload
    let ambiguous = rt.block_on(async {
        service
            .inspect_paste("https://shared.example.test/folder", None)
            .await
            .unwrap()
            .unwrap()
    });
    match ambiguous {
        PasteResolution::Ambiguous {
            candidates,
            allow_plain_download,
            ..
        } => {
            assert_eq!(candidates.len(), 2);
            assert!(allow_plain_download);
        }
        other => panic!("重合域名应返回 Ambiguous，实际：{other:?}"),
    }

    let container = rt.block_on(async {
        service
            .inspect_paste("https://drive.example.test/folder", None)
            .await
            .unwrap()
            .unwrap()
    });
    match container {
        PasteResolution::OpenContainer {
            plugin_id,
            container: ContainerRef::Storage(s),
            preview,
            ..
        } => {
            assert_eq!(plugin_id, "v3-storage");
            assert_eq!(s.root, "drive-root");
            assert_eq!(s.path, "/album");
            match *preview {
                ContainerPreview::Storage(list) => {
                    assert_eq!(list.entries.len(), 1);
                    assert_eq!(list.next.as_deref(), Some("p2"));
                }
                other => panic!("应预加载 storage 第一层，实际：{other:?}"),
            }
        }
        other => panic!("应返回 OpenContainer(Storage)，实际：{other:?}"),
    }

    // 容器引用显式指定 account="beta" 时，PasteResolution::OpenContainer.account_id 必须回填生效账号
    let container_beta = rt.block_on(async {
        service
            .inspect_paste("https://drive.example.test/folder-beta", None)
            .await
            .unwrap()
            .unwrap()
    });
    match container_beta {
        PasteResolution::OpenContainer {
            account_id,
            container: ContainerRef::Storage(s),
            ..
        } => {
            assert_eq!(account_id.as_deref(), Some("beta"));
            assert_eq!(s.account.as_deref(), Some("beta"));
        }
        other => panic!("应返回带 beta 账号的 OpenContainer，实际：{other:?}"),
    }

    let direct = rt.block_on(async {
        service
            .inspect_paste("https://drive.example.test/single", None)
            .await
            .unwrap()
            .unwrap()
    });
    assert!(matches!(direct, PasteResolution::DirectDownload { .. }));

    // 5b. 协议 3 claims.resolve_url 单文件跨源重定向下载：敏感头必须送达跨源目标且绝不落盘到 SQLite
    let single_task = rt.block_on(async {
        service
            .add(
                Intake {
                    url: Url::parse("https://drive.example.test/single").unwrap(),
                    headers: Vec::new(),
                    post_body: None,
                    folder: downloads.clone(),
                },
                1001,
            )
            .await
            .unwrap()
            .unwrap()
    });
    rt.block_on(async {
        loop {
            if let Ok(t) = service.task(single_task.id) {
                if t.status == Status::Done {
                    assert!(
                        t.spec
                            .headers
                            .iter()
                            .all(|(k, _)| !k.eq_ignore_ascii_case("authorization")),
                        "单文件跨源重定向敏感头绝不能落盘：{:?}",
                        t.spec.headers
                    );
                    assert!(
                        t.spec
                            .headers
                            .iter()
                            .any(|(k, v)| k == "X-Safe" && v == "from-resolve-url"),
                        "非敏感头应正常保留：{:?}",
                        t.spec.headers
                    );
                    break;
                }
                if let Status::Failed(f) = &t.status {
                    panic!("协议 3 单文件跨源重定向任务失败：{f:?}");
                }
            }
            if events.recv().await.is_none() {
                panic!("等待协议 3 单文件跨源重定向任务完成超时");
            }
        }
    });
    assert!(
        cross_origin_auth_seen.load(Ordering::Relaxed) >= 1,
        "跨源重定向目标必须收到 claims.resolve_url 返回的敏感鉴权头"
    );
    rt.block_on(async {
        service.discard(single_task.id).await.unwrap().unwrap();
    });

    // 直接通过旧 add_url 提交容器链接不得变成「网页中未找到视频」假任务，应明确以容器引导拒绝
    let container_task = rt.block_on(async {
        service
            .add(
                Intake {
                    url: Url::parse("https://drive.example.test/folder").unwrap(),
                    headers: Vec::new(),
                    post_body: None,
                    folder: downloads.clone(),
                },
                1000,
            )
            .await
            .unwrap()
            .unwrap()
    });
    rt.block_on(async {
        loop {
            if let Ok(t) = service.task(container_task.id)
                && let Status::Failed(ref f) = t.status
                && f.kind == FailureKind::Unsupported
            {
                assert!(f.message.contains("容器"));
                break;
            }
            if events.recv().await.is_none() {
                panic!("等待容器任务失败超时");
            }
        }
    });
    rt.block_on(async {
        service.discard(container_task.id).await.unwrap().unwrap();
    });
    assert_eq!(service.tasks().unwrap().len(), 0);

    // 6. 位置常用与最近打开持久化
    let pinned = service
        .pin_place(NewPinnedPlace {
            plugin_id: "v3-storage".to_owned(),
            account_id: Some("alpha".to_owned()),
            target_kind: PlaceTargetKind::Storage,
            root: Some("drive-root".to_owned()),
            path_or_target: "/album".to_owned(),
            title: "相册".to_owned(),
            subtitle: None,
            icon_kind: PlaceIconKind::Folder,
        })
        .unwrap();
    let recent = service
        .record_recent_place(NewRecentPlace {
            plugin_id: "v3-generic".to_owned(),
            target_kind: PlaceTargetKind::Generic,
            root: None,
            path_or_target: "repo:demo".to_owned(),
            title: "Demo Repo".to_owned(),
            subtitle: None,
            icon_kind: PlaceIconKind::Repo,
        })
        .unwrap();
    let promoted = service.pin_recent_place(recent.id).unwrap();
    assert_eq!(promoted.path_or_target, "repo:demo");
    service.unpin_place(pinned.id).unwrap();

    // 7. 整文件夹两阶段游标分批下载：阶段一统计不建任务、取消零残留、确认后保留子目录层级
    let summary = rt.block_on(async {
        service
            .prepare_bulk_download(BulkDownloadSource::StorageFolder {
                plugin_id: "v3-storage".to_owned(),
                account_id: Some("alpha".to_owned()),
                root: "drive-root".to_owned(),
                path: "/album".to_owned(),
            })
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(summary.file_count, 4);
    assert_eq!(summary.total_bytes, 75);
    assert!(!summary.has_unknown_sizes);
    assert_eq!(
        service.tasks().unwrap().len(),
        0,
        "阶段一统计未确认前绝不能落库任务"
    );

    // 取消未确认计划：不残留任何任务
    assert!(service.cancel_bulk_download(&summary.plan_id));
    let after_cancel = rt.block_on(async {
        service
            .confirm_bulk_download(&summary.plan_id, Some(downloads.clone()))
            .await
            .unwrap()
    });
    assert!(after_cancel.is_err());
    assert_eq!(service.tasks().unwrap().len(), 0);

    // 重新统计并并发双确认同一 plan_id：仅一次成功，另一次被拒，零重复入队，且敏感头不落库
    let summary2 = rt.block_on(async {
        service
            .prepare_bulk_download(BulkDownloadSource::StorageFolder {
                plugin_id: "v3-storage".to_owned(),
                account_id: Some("alpha".to_owned()),
                root: "drive-root".to_owned(),
                path: "/album".to_owned(),
            })
            .await
            .unwrap()
            .unwrap()
    });
    let (res_a, res_b) = rt.block_on(async {
        let h1 = service.confirm_bulk_download(&summary2.plan_id, Some(downloads.clone()));
        let h2 = service.confirm_bulk_download(&summary2.plan_id, Some(downloads.clone()));
        let (r1, r2) = tokio::join!(h1, h2);
        (r1.unwrap(), r2.unwrap())
    });
    let (confirmed, rejected) = match (res_a, res_b) {
        (Ok(ok), Err(err)) | (Err(err), Ok(ok)) => (ok, err),
        other => panic!("同一 plan_id 并发双确认必须恰好一胜一负，实际：{other:?}"),
    };
    assert!(
        rejected.to_string().contains("找不到") || rejected.to_string().contains("确认"),
        "第二次并发确认应返回明确错误：{rejected}"
    );
    assert_eq!(confirmed.enqueued_count, 4);
    assert!(!confirmed.cancelled);

    // 等待全部 4 个文件下载完成并核对子目录层级（含带冒号目录规整）与敏感头脱敏落盘
    rt.block_on(async {
        loop {
            let tasks = service.tasks().unwrap();
            let done_count = tasks.iter().filter(|t| t.status == Status::Done).count();
            if done_count == 4 {
                break;
            }
            for t in &tasks {
                if let Status::Failed(f) = &t.status {
                    panic!("批量下载子任务 {} 失败：{f:?}", t.id.0);
                }
            }
            if events.recv().await.is_none() {
                panic!("等待批量任务完成时事件流关闭");
            }
        }
    });
    assert!(downloads.join("one.bin").is_file());
    assert!(downloads.join("two.bin").is_file());
    assert!(downloads.join("sub").join("deep.bin").is_file());
    assert!(
        downloads.join("Season 1_ Pilot").join("ep01.bin").is_file(),
        "含冒号的目录段应被安全规整而不是静默跳过"
    );

    // 验证敏感鉴权头经内存 ephemeral_headers 送达下载请求，且绝不落盘到持久化任务头中
    let persisted = service.tasks().unwrap();
    assert_eq!(persisted.len(), 4);
    for t in &persisted {
        assert!(
            t.spec.headers.is_empty(),
            "storage.resolve 的请求头应仅存于内存 ephemeral_headers，不落库：{:?}",
            t.spec.headers
        );
    }
    assert!(
        auth_header_seen.load(Ordering::Relaxed) >= 4,
        "内存 ephemeral_headers 应将 storage.resolve 的敏感头送达全部 4 个下载请求"
    );

    // 8. 精确主机 DRM 规则不被 any_host 绕过 + ask: true 动态认领过滤
    let drm_ask_dir = dir.join("pkg-drm-ask");
    std::fs::create_dir_all(&drm_ask_dir).unwrap();
    std::fs::write(
        drm_ask_dir.join("plugin.json"),
        r#"{
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "drm-and-ask",
            "name": "DRM与动态认领测试",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["claim", "resolve"],
            "runtimes": ["python"],
            "permissions": ["any-host"],
            "claims": [
                { "hosts": ["drm.example.test"], "refuse": "drm" },
                { "any_host": true, "pattern": "^https?://", "ask": true }
            ]
        }"#,
    )
    .unwrap();
    std::fs::write(
        drm_ask_dir.join("main.py"),
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on("claim")
def on_claim(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req.get("url") or "")
    return {"claim": "claim" if "accepted-by-ask" in url else "none"}


@plugin.on("resolve")
def on_resolve(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    if req.get("cookies"):
        raise RuntimeError("cross-plugin cookie leak detected")
    return {"entries": []}


if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    service
        .install_plugin(
            "drm-and-ask",
            InstallFrom::Local(drm_ask_dir),
            Accept {
                permissions: vec![solen_app::plugin::Permission::AnyHost],
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "drm-and-ask");

    // 精确主机 DRM 必须优先于 any_host 且保留 plugin_id
    let drm_res = rt.block_on(async {
        service
            .inspect_paste("https://drm.example.test/watch/1", None)
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(
        drm_res,
        PasteResolution::Drm {
            url: "https://drm.example.test/watch/1".to_owned(),
            plugin_id: "drm-and-ask".to_owned(),
        }
    );

    // ask: true 拒绝的链接应过滤后退回 PlainUrl
    let ask_rejected = rt.block_on(async {
        service
            .inspect_paste("https://random.example.test/no-match", None)
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(
        ask_rejected,
        PasteResolution::PlainUrl {
            url: "https://random.example.test/no-match".to_owned(),
        }
    );

    // ask: true 接受的链接应交由对应插件（协议 2 为 LegacyPlugin）
    let ask_accepted = rt.block_on(async {
        service
            .inspect_paste("https://random.example.test/accepted-by-ask", None)
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(
        ask_accepted,
        PasteResolution::LegacyPlugin {
            url: "https://random.example.test/accepted-by-ask".to_owned(),
            plugin_id: "drm-and-ask".to_owned(),
        }
    );

    let roots = rt.block_on(async {
        service
            .storage_roots("v3-storage", Some("alpha".to_owned()))
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(roots[0].kind, StorageRootKind::Folder);

    // 9. 位置与通用页直接/勾选入队（enqueue_place_items）及「按普通链接下载」跳过认领（add_url_with_paste_choice）
    // 附：自动探测遇插件返回 unsupported 回退 PlainUrl；显式选定插件时必须原样上抛错误，绝不静默吞错
    let auto_unsupported = rt.block_on(async {
        service
            .inspect_paste("https://drive.example.test/unsupported-path", None)
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(
        auto_unsupported,
        PasteResolution::PlainUrl {
            url: "https://drive.example.test/unsupported-path".to_owned(),
        }
    );
    let preferred_unsupported = rt.block_on(async {
        service
            .inspect_paste(
                "https://drive.example.test/unsupported-path",
                Some("v3-storage".to_owned()),
            )
            .await
            .unwrap()
    });
    let err = preferred_unsupported.expect_err("显式指定插件返回 Unsupported 时不应静默降级");
    assert!(
        err.to_string().contains("不支持该链接"),
        "应保留插件原始不支持说明，实际：{err}"
    );

    let direct_dir = dir.join("direct-downloads");
    std::fs::create_dir_all(&direct_dir).unwrap();
    let auth_before = auth_header_seen.load(Ordering::Relaxed);
    let cross_before = cross_origin_auth_seen.load(Ordering::Relaxed);
    let enqueued_ids = rt.block_on(async {
        service
            .enqueue_place_items(
                Some("v3-storage".to_owned()),
                Some("alpha".to_owned()),
                vec![
                    PlaceDownloadItem::StorageFile {
                        root: "drive-root".to_owned(),
                        path: "/album/single-accepted-by-ask.bin".to_owned(),
                        name: "single-accepted-by-ask.bin".to_owned(),
                    },
                    PlaceDownloadItem::Direct {
                        title: Some("direct-accepted-by-ask.bin".to_owned()),
                        url: format!("{http_base}/files/direct-accepted-by-ask.bin"),
                        headers: vec![
                            (
                                "Authorization".to_owned(),
                                "Bearer cross-origin-secret".to_owned(),
                            ),
                            (
                                "Cookie".to_owned(),
                                "sid=private-contract-cookie".to_owned(),
                            ),
                            ("X-Public".to_owned(), "release-asset".to_owned()),
                        ],
                        // 8 个 'x' (0x78) 的 SHA-256
                        expected_checksum: Some(
                            "sha256:256a41b25667f98810f308161a14a44830c025d8f01802f706cd24861e52f11f"
                                .to_owned(),
                        ),
                    },
                ],
                Some(direct_dir.clone()),
                false,
            )
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(enqueued_ids.len(), 2);

    // 即使启用了 any_host 动态认领插件（且链接含 accepted-by-ask 会被其认领并返回空 entries），
    // 用户选择「按普通链接下载」（preferred_plugin: None）必须跳过插件认领直连下载
    let plain_task = rt.block_on(async {
        service
            .add_url_with_paste_choice(
                &format!("{http_base}/files/accepted-by-ask.bin"),
                &direct_dir,
                false,
                None,
                1_700_000_999,
            )
            .await
            .unwrap()
            .unwrap()
    });

    // 选择「按普通链接下载」仍不得绕过 DRM 拒绝规则
    let drm_bypass_task = rt.block_on(async {
        service
            .add_url_with_paste_choice(
                "https://drm.example.test/watch/1",
                &direct_dir,
                false,
                None,
                1_700_001_000,
            )
            .await
            .unwrap()
            .unwrap()
    });

    rt.block_on(async {
        loop {
            let tasks = service.tasks().unwrap();
            let target_done = [&enqueued_ids[0], &enqueued_ids[1], &plain_task.id]
                .into_iter()
                .all(|id| {
                    tasks
                        .iter()
                        .find(|t| &t.id == id)
                        .is_some_and(|t| t.status == Status::Done)
                });
            let drm_blocked = tasks
                .iter()
                .find(|t| t.id == drm_bypass_task.id)
                .is_some_and(|t| {
                    matches!(
                        &t.status,
                        Status::Failed(f) if f.kind == FailureKind::Unsupported && f.message.contains("DRM")
                    )
                });
            if target_done && drm_blocked {
                break;
            }
            for t in &tasks {
                if t.id == drm_bypass_task.id {
                    continue;
                }
                if let Status::Failed(f) = &t.status {
                    panic!("契约直下或普通链接任务 {} 失败：{f:?}", t.id.0);
                }
            }
            if events.recv().await.is_none() {
                panic!("等待契约直下任务完成时事件流关闭");
            }
        }
    });
    assert!(direct_dir.join("single-accepted-by-ask.bin").is_file());
    assert!(direct_dir.join("direct-accepted-by-ask.bin").is_file());
    assert!(direct_dir.join("accepted-by-ask.bin").is_file());
    assert!(auth_header_seen.load(Ordering::Relaxed) > auth_before);
    assert!(cross_origin_auth_seen.load(Ordering::Relaxed) > cross_before);

    let all_tasks = service.tasks().unwrap();
    let storage_task = all_tasks.iter().find(|t| t.id == enqueued_ids[0]).unwrap();
    assert!(
        storage_task.spec.headers.is_empty(),
        "StorageFile 解析出的鉴权头不得落盘"
    );
    assert_eq!(
        storage_task.plugin_account, None,
        "非本插件专属地址不得残留绑定 plugin_account"
    );
    let direct_task = all_tasks.iter().find(|t| t.id == enqueued_ids[1]).unwrap();
    assert!(
        !direct_task.spec.headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie")
        }),
        "Direct 条目的 Authorization / Cookie 敏感头不得落盘：{:?}",
        direct_task.spec.headers
    );
    assert_eq!(direct_task.plugin_account, None);

    // 10. 未定稿契约任务在 Pending 态失败后 resume 不得退回 Entry::Fresh 跨插件泄漏 Cookie，
    //     且站点归属切换后非批次单任务的旧 plugin_account 必须被彻底剥离
    let cross_before_resume = cross_origin_auth_seen.load(Ordering::Relaxed);
    let resume_ids = rt.block_on(async {
        service
            .enqueue_place_items(
                Some("v3-storage".to_owned()),
                Some("alpha".to_owned()),
                vec![PlaceDownloadItem::Direct {
                    title: Some("flaky-accepted-by-ask.bin".to_owned()),
                    url: format!("{http_base}/files/flaky-accepted-by-ask.bin"),
                    headers: vec![
                        (
                            "Authorization".to_owned(),
                            "Bearer cross-origin-secret".to_owned(),
                        ),
                        ("Cookie".to_owned(), "sid=private-resume-cookie".to_owned()),
                    ],
                    expected_checksum: None,
                }],
                Some(direct_dir.clone()),
                false,
            )
            .await
            .unwrap()
            .unwrap()
    });
    let resume_tid = resume_ids[0];
    rt.block_on(async {
        loop {
            let t = service
                .tasks()
                .unwrap()
                .into_iter()
                .find(|t| t.id == resume_tid)
                .unwrap();
            if matches!(t.status, Status::Failed(_)) {
                assert!(t.spec.pending().is_some(), "首轮 404 后应仍处于 Pending 态");
                break;
            }
            if t.status == Status::Done {
                panic!("首轮 404 不应直接完成");
            }
            if events.recv().await.is_none() {
                panic!("事件流提前关闭");
            }
        }
    });
    // resume 时仍为 Pending 任务：若退回 Entry::Fresh 则会被 drm-and-ask 认领并触发 cross-plugin cookie leak 报错
    service.resume(resume_tid).unwrap();
    rt.block_on(async {
        loop {
            let t = service
                .tasks()
                .unwrap()
                .into_iter()
                .find(|t| t.id == resume_tid)
                .unwrap();
            if t.status == Status::Done {
                break;
            }
            if let Status::Failed(f) = &t.status
                && !f.message.contains("404")
            {
                panic!("Pending 失败后 resume 发生跨插件凭据泄漏或下载失败：{f:?}");
            }
            if events.recv().await.is_none() {
                panic!("事件流提前关闭");
            }
        }
    });
    assert!(direct_dir.join("flaky-accepted-by-ask.bin").is_file());
    assert!(cross_origin_auth_seen.load(Ordering::Relaxed) > cross_before_resume);

    // 安装同域备选插件 drive-alt：若收到 v3-storage 的账号 alpha 则报错，无跨插件账号时返回 clean-no-account
    let drive_alt_dir = dir.join("pkg-drive-alt");
    std::fs::create_dir_all(&drive_alt_dir).unwrap();
    std::fs::write(
        drive_alt_dir.join("plugin.json"),
        r#"{
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "drive-alt",
            "name": "备选网盘解析器",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["drive.example.test"] }]
        }"#,
    )
    .unwrap();
    std::fs::write(
        drive_alt_dir.join("main.py"),
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on("resolve")
def on_resolve(ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    if ctx.account_id is not None:
        raise RuntimeError(f"cross-plugin account leak: {ctx.account_id}")
    fail("not_found", "clean-no-account")


if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    let mut alt_sites = BTreeMap::new();
    alt_sites.insert("drive.example.test".to_owned(), "v3-storage".to_owned());
    service
        .install_plugin(
            "drive-alt",
            InstallFrom::Local(drive_alt_dir),
            Accept {
                permissions: Vec::new(),
                sites: alt_sites,
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "drive-alt");

    // 先在 v3-storage 归属 drive.example.test 时从 v3-storage 入队无敏感头 Direct 任务（绑定 plugin_account = Some("alpha")）
    let handoff_ids = rt.block_on(async {
        service
            .enqueue_place_items(
                Some("v3-storage".to_owned()),
                Some("alpha".to_owned()),
                vec![PlaceDownloadItem::Direct {
                    title: Some("account-handoff".to_owned()),
                    url: "https://drive.example.test/files/account-handoff".to_owned(),
                    headers: Vec::new(),
                    expected_checksum: None,
                }],
                Some(direct_dir.clone()),
                false,
            )
            .await
            .unwrap()
            .unwrap()
    });
    let handoff_tid = handoff_ids[0];
    rt.block_on(async {
        loop {
            let t = service
                .tasks()
                .unwrap()
                .into_iter()
                .find(|t| t.id == handoff_tid)
                .unwrap();
            if matches!(t.status, Status::Failed(_)) {
                assert_eq!(t.plugin_account.as_deref(), Some("alpha"));
                break;
            }
            if events.recv().await.is_none() {
                panic!("事件流提前关闭");
            }
        }
    });
    // 将 drive.example.test 站点归属切换给 drive-alt：
    // (a) 同进程内 resume：Entry::ContractResolved 检测到胜出插件变更，剥离 alpha 并直连探测；
    // (b) 重启进程后（内存表清空）resume：Entry::Fresh 进入 drive-alt.resolve，pending_account_owners 守卫剥离 alpha，drive-alt 返回 clean-no-account
    service
        .set_site_plugin("drive.example.test", "drive-alt")
        .unwrap();
    service.close().unwrap();
    drop(events);
    drop(service);

    let (service2, mut events2) = Service::new(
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
            index: Url::parse("http://127.0.0.1:9/index-v2.json").unwrap(),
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
            host_compat: solen_app::plugin::HostCompat::current(),
        },
    )
    .unwrap();
    wait_plugin_ready(&rt, &service2, &mut events2, "drive-alt");
    service2.set_proxy(&Proxy::Direct).unwrap();
    service2.resume(handoff_tid).unwrap();
    rt.block_on(async {
        loop {
            let t = service2
                .tasks()
                .unwrap()
                .into_iter()
                .find(|t| t.id == handoff_tid)
                .unwrap();
            if let Status::Failed(f) = &t.status
                && !f.message.contains("不支持该链接")
            {
                assert!(
                    !f.message.contains("cross-plugin account leak"),
                    "跨插件泄漏了原插件账号：{f:?}"
                );
                assert!(
                    f.message.contains("clean-no-account"),
                    "预期命中 drive-alt 无账号分支，实际：{f:?}"
                );
                assert_eq!(
                    t.plugin_account, None,
                    "跨插件接管后原插件账号必须被剥离并清零落库"
                );
                break;
            }
            if events2.recv().await.is_none() {
                panic!("事件流提前关闭");
            }
        }
    });

    service2.close().unwrap();
}
