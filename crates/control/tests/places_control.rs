//! 控制协议第 3 版插件契约、功能区能力与位置操作端到端测试。

mod client;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use hs_m3u8_core::{Proxy, Url};
use serde_json::json;
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{Accept, GitHub, InstallFrom, PluginConfig, PluginState, Service, Store};
use solen_control::{Host, Options, Quitting, Server, new_token};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

use self::client::Client;

struct IdleHost;

impl Host for IdleHost {
    fn quit(&self, _force: bool) -> oneshot::Receiver<Quitting> {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Quitting::Leaving);
        rx
    }
}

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
                .expect("缺少 third_party/runtime/dist/bundle.env");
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

#[test]
fn control_protocol_exposes_workspace_paste_and_places_operations() {
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let dir = std::env::temp_dir().join(format!(
        "solen-control-places-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let pkg_dir = dir.join("pkg-v3");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(
        pkg_dir.join("plugin.json"),
        r#"{
            "protocol": 3,
            "min_solen_version": "0.7.12",
            "id": "ctrl-v3",
            "name": "控制测试源",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": [
                "claims.resolve_url",
                "storage.roots",
                "storage.list",
                "storage.resolve",
                "generic.list",
                "generic.search"
            ],
            "runtimes": ["python"],
            "session": { "mode": "multiplex", "scope": "plugin" },
            "provides": {
                "claims": { "hosts": ["ctrl.example.test"] },
                "storage": { "version": 1, "accounts": false },
                "generic": {
                    "version": 1,
                    "search": { "filters": [] },
                    "lists": [{ "id": "top", "title": "推荐" }]
                }
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        pkg_dir.join("main.py"),
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, open_generic

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on_resolve_url
def resolve_url(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return open_generic("repo/ctrl")


@plugin.on_storage_roots
def storage_roots(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {"roots": [{"id": "r1", "name": "根目录", "kind": "folder"}]}


@plugin.on_storage_list
def storage_list(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {"entries": [{"name": "a.txt", "path": "/a.txt", "dir": False, "size": 12}]}


@plugin.on_storage_resolve
def storage_resolve(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {
        "url": "https://cdn.example.test/a.txt",
        "headers": {
            "Authorization": "Bearer top-secret-token",
            "Cookie": "sid=secret",
            "X-Safe": "ok",
        },
    }


@plugin.on_generic_list
def generic_list(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    return {
        "title": str(req.get("target") or ""),
        "view": "rows",
        "sections": [
            {
                "items": [
                    {
                        "id": "x1",
                        "title": "pkg.zip",
                        "attrs": {"size": 100},
                        "open": {
                            "kind": "download",
                            "url": "https://cdn.example.test/pkg.zip",
                            "headers": {
                                "Authorization": "Bearer generic-list-secret",
                                "Cookie": "gsid=secret",
                                "X-Public": "list-ok",
                            },
                        },
                    }
                ]
            }
        ],
    }


@plugin.on_generic_search
def generic_search(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    return {
        "title": f"q:{req.get('q')}",
        "view": "rows",
        "sections": [
            {
                "items": [
                    {
                        "id": "s1",
                        "title": "search.zip",
                        "open": {
                            "kind": "download",
                            "url": "https://cdn.example.test/search.zip",
                            "headers": {
                                "Authorization": "Bearer generic-search-secret",
                                "X-Public": "search-ok",
                            },
                        },
                    }
                ]
            }
        ],
    }


if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        solen_app::TorrentNetwork::Loopback {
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

    let token = new_token().unwrap();
    let server = Server::start(
        solen_app::Handle::clone(&service),
        Arc::new(IdleHost),
        Options {
            port: 0,
            token: token.clone(),
            folder: downloads.clone(),
            file: dir.join("control.json"),
        },
    )
    .unwrap();
    let addr = format!("ws://127.0.0.1:{}/v1", server.port());

    let rt = Runtime::new().unwrap();
    rt.block_on(async {
        let mut client = Client::connect(&addr).await;
        client
            .call("auth", json!({ "token": token }))
            .await
            .unwrap();

        // 0 插件时插件能力为 false，但顶栏主导航切换器常驻为 true
        let cap0 = client
            .call("workspace.capabilities", json!({}))
            .await
            .unwrap();
        assert_eq!(cap0["hasVideo"], false);
        assert_eq!(cap0["hasPlaces"], false);
        assert_eq!(cap0["hasSearch"], false);
        assert_eq!(cap0["showSectionSwitcher"], true);

        // 安装 v3 插件并通过控制协议通知流等待就绪
        service
            .install_plugin("ctrl-v3", InstallFrom::Local(pkg_dir), Accept::default())
            .unwrap();
        loop {
            if let Some(p) = service.plugins().into_iter().find(|p| p.id == "ctrl-v3")
                && p.state == PluginState::Ready
            {
                break;
            }
            let _ = client
                .until(|method, params| method == "plugin.changed" && params["id"] == "ctrl-v3")
                .await;
        }

        // plugins.list 暴露 provides
        let list = client.call("plugins.list", json!({})).await.unwrap();
        assert!(list["plugins"][0]["provides"]["storage"].is_object());
        assert!(list["plugins"][0]["provides"]["generic"].is_object());

        let cap1 = client
            .call("workspace.capabilities", json!({}))
            .await
            .unwrap();
        assert_eq!(cap1["hasPlaces"], true);
        assert_eq!(cap1["hasSearch"], true);
        assert_eq!(cap1["showSectionSwitcher"], true);

        // paste.inspect 返回容器与第一层预览，且必须剥离 generic 下载项的敏感头
        let pasted = client
            .call(
                "paste.inspect",
                json!({ "text": "https://ctrl.example.test/r/1" }),
            )
            .await
            .unwrap();
        assert_eq!(pasted["kind"], "open-container");
        assert_eq!(pasted["preview"]["kind"], "generic");
        assert_eq!(pasted["preview"]["page"]["title"], "repo/ctrl");
        let pasted_str = pasted.to_string();
        assert!(
            !pasted_str.contains("generic-list-secret") && !pasted_str.contains("gsid=secret"),
            "paste.inspect 容器预览严禁外泄 generic 敏感头：{pasted_str}"
        );
        let preview_open = &pasted["preview"]["page"]["sections"][0]["items"][0]["open"];
        assert_eq!(preview_open["hasSensitiveHeaders"], true);
        assert_eq!(preview_open["headers"], json!({ "X-Public": "list-ok" }));

        // 位置持久化与契约操作
        let rec = client
            .call(
                "places.recordRecent",
                json!({
                    "pluginId": "ctrl-v3",
                    "targetKind": "generic",
                    "pathOrTarget": "repo/ctrl",
                    "title": "Ctrl Repo",
                    "iconKind": "repo"
                }),
            )
            .await
            .unwrap();
        let recent_id = rec["place"]["id"].as_i64().unwrap();
        let pinned = client
            .call("places.pinRecent", json!({ "id": recent_id }))
            .await
            .unwrap();
        let pinned_id = pinned["place"]["id"].as_i64().unwrap();

        let sidebar = client.call("places.sidebar", json!({})).await.unwrap();
        assert_eq!(sidebar["pinned"].as_array().unwrap().len(), 1);
        assert_eq!(sidebar["recent"].as_array().unwrap().len(), 1);
        assert_eq!(sidebar["accounts"].as_array().unwrap().len(), 1);

        let roots = client
            .call("places.storageRoots", json!({ "pluginId": "ctrl-v3" }))
            .await
            .unwrap();
        assert_eq!(roots["roots"][0]["id"], "r1");

        let slist = client
            .call(
                "places.storageList",
                json!({ "pluginId": "ctrl-v3", "root": "r1", "path": "/" }),
            )
            .await
            .unwrap();
        assert_eq!(slist["entries"][0]["name"], "a.txt");

        let sres = client
            .call(
                "places.storageResolve",
                json!({ "pluginId": "ctrl-v3", "root": "r1", "path": "/a.txt" }),
            )
            .await
            .unwrap();
        assert_eq!(sres["url"], "https://cdn.example.test/a.txt");
        assert_eq!(sres["hasSensitiveHeaders"], true);
        let serialized_sres = sres.to_string();
        assert!(
            !serialized_sres.contains("top-secret-token")
                && !serialized_sres.contains("sid=secret"),
            "控制协议严禁外泄插件鉴权敏感头：{serialized_sres}"
        );
        assert_eq!(sres["headers"], json!([["X-Safe", "ok"]]));

        let glist = client
            .call(
                "places.genericList",
                json!({ "pluginId": "ctrl-v3", "target": "top" }),
            )
            .await
            .unwrap();
        let glist_str = glist.to_string();
        assert!(
            !glist_str.contains("generic-list-secret") && !glist_str.contains("gsid=secret"),
            "places.genericList 严禁外泄敏感头：{glist_str}"
        );
        assert_eq!(
            glist["page"]["sections"][0]["items"][0]["open"]["hasSensitiveHeaders"],
            true
        );
        assert_eq!(
            glist["page"]["sections"][0]["items"][0]["open"]["headers"],
            json!({ "X-Public": "list-ok" })
        );

        let gsearch = client
            .call(
                "places.genericSearch",
                json!({ "pluginId": "ctrl-v3", "q": "hello" }),
            )
            .await
            .unwrap();
        assert_eq!(gsearch["page"]["title"], "q:hello");
        let gsearch_str = gsearch.to_string();
        assert!(
            !gsearch_str.contains("generic-search-secret"),
            "places.genericSearch 严禁外泄敏感头：{gsearch_str}"
        );
        assert_eq!(
            gsearch["page"]["sections"][0]["items"][0]["open"]["hasSensitiveHeaders"],
            true
        );
        assert_eq!(
            gsearch["page"]["sections"][0]["items"][0]["open"]["headers"],
            json!({ "X-Public": "search-ok" })
        );

        let plan = client
            .call(
                "places.bulkPrepare",
                json!({
                    "source": {
                        "kind": "storage-folder",
                        "pluginId": "ctrl-v3",
                        "root": "r1",
                        "path": "/"
                    }
                }),
            )
            .await
            .unwrap();
        let plan_id = plan["plan"]["planId"].as_str().unwrap().to_owned();
        assert_eq!(plan["plan"]["fileCount"], 1);
        assert_eq!(plan["plan"]["totalBytes"], 12);

        let cancelled = client
            .call("places.bulkCancel", json!({ "planId": plan_id }))
            .await
            .unwrap();
        assert_eq!(cancelled["cancelled"], true);

        client
            .call("places.unpin", json!({ "id": pinned_id }))
            .await
            .unwrap();
    });

    drop(server);
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
