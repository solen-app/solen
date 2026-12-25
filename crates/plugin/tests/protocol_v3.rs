//! 插件协议第 3 版（`protocol: 3` + `provides`）契约协商、真实子进程 RPC 调度与 `conformance` 集成测试。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use solen_plugin::conformance::{CheckOptions, run_check};
use solen_plugin::{
    ContainerRef, GenericContainerRef, GenericView, HostCompat, IncompatReason, Index, LoadError,
    LoadedPlugin, Manifest, PROTOCOL_V3, ResolveUrlOutput, Runner, RunnerConfig, RuntimeKind,
    SlotGateRegistry, SolenVersion, StorageContainerRef, StorageRootKind,
};
use tokio_util::sync::CancellationToken;
use url::Url;

fn workspace_root() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("SOLEN_TEST_WORKSPACE") {
        return PathBuf::from(override_dir);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn find_python() -> PathBuf {
    if let Some(override_py) = std::env::var_os("SOLEN_TEST_PYTHON") {
        let p = PathBuf::from(override_py);
        assert!(p.is_file(), "SOLEN_TEST_PYTHON 不存在：{}", p.display());
        return p;
    }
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

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "solen-plugin-v3-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn v3_manifest_parses_all_five_contracts_and_enforces_compat_bounds() {
    let full_v3 = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "all-contracts",
        "name": "全契约测试",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": [
            "claims.resolve_url",
            "storage.roots",
            "storage.list",
            "storage.resolve",
            "generic.search",
            "generic.list"
        ],
        "provides": {
            "claims": {
                "hosts": ["hub.example.org"],
                "patterns": ["^https://hub\\.example\\.org/"]
            },
            "video": {
                "version": 1,
                "search": true,
                "browse": true,
                "instances": {
                    "import": "lines",
                    "fields": [
                        { "type": "text", "key": "api", "label": "接口地址", "value": "" },
                        { "type": "bool", "key": "adult", "label": "成人内容", "value": false }
                    ]
                }
            },
            "torrent": { "version": 1, "files": true },
            "storage": { "version": 1, "accounts": false },
            "generic": {
                "version": 1,
                "search": { "filters": [] },
                "lists": [{ "id": "starred", "title": "我的星标" }]
            }
        }
    }"#;

    let manifest = Manifest::parse_json_for_host(full_v3, &HostCompat::current()).unwrap();
    assert_eq!(manifest.protocol, PROTOCOL_V3);
    assert!(!manifest.is_legacy_compatible());
    let provides = manifest.provides.as_ref().unwrap();
    assert!(provides.contributes_video());
    assert!(provides.contributes_places());
    assert_eq!(provides.declared_versions().len(), 5);
    assert_eq!(provides.runtime_declared_versions().len(), 3);

    // 仅声明 generic.search 的插件也出现在「浏览」中，而纯 claims 网址解析插件不单独触发「浏览」
    let search_only_v3 = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "search-only",
        "name": "Search Only",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["generic.search"],
        "provides": {
            "generic": { "version": 1, "search": { "filters": [] } }
        }
    }"#;
    let search_manifest =
        Manifest::parse_json_for_host(search_only_v3, &HostCompat::current()).unwrap();
    assert!(
        search_manifest
            .provides
            .as_ref()
            .unwrap()
            .contributes_places()
    );

    let claims_only_v3 = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "claims-only",
        "name": "Claims Only",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["claims.resolve_url"],
        "provides": {
            "claims": { "hosts": ["example.org"] }
        }
    }"#;
    let claims_manifest =
        Manifest::parse_json_for_host(claims_only_v3, &HostCompat::current()).unwrap();
    assert!(
        !claims_manifest
            .provides
            .as_ref()
            .unwrap()
            .contributes_places()
    );

    // min_solen_version < 0.7.12 在协议 3 下必须拒绝
    let low_min = full_v3.replace("0.7.12", "0.7.11");
    assert!(matches!(
        Manifest::parse_json_for_host(&low_min, &HostCompat::current()),
        Err(LoadError::Manifest(_))
    ));

    // protocol: 2 不允许携带 provides
    let v2_with_provides = r#"{
        "protocol": 2,
        "min_solen_version": "0.7.0",
        "id": "bad-v2",
        "name": "坏协议2",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "provides": { "storage": { "version": 1, "accounts": false } }
    }"#;
    assert!(matches!(
        Manifest::parse_json_for_host(v2_with_provides, &HostCompat::current()),
        Err(LoadError::Manifest(_))
    ));

    // 未来未知契约在阶段一按不兼容处理，不误报清单损坏
    let future_contract = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "future-c",
        "name": "未来契约",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "provides": { "release": { "version": 1 } }
    }"#;
    assert!(matches!(
        Manifest::parse_json_for_host(future_contract, &HostCompat::current()),
        Err(LoadError::Incompatible(
            IncompatReason::UnsupportedCapability { .. }
        ))
    ));

    // 老版本宿主（0.7.11）加载协议 3 清单报告 SolenVersion 不兼容
    let host_0711 = HostCompat {
        solen_version: SolenVersion::new(0, 7, 11),
        protocols: vec![1, 2],
        ui_versions: vec![1, 2],
        runtimes: BTreeSet::from([RuntimeKind::Python, RuntimeKind::QuickJs]),
        contracts: BTreeMap::new(),
    };
    assert_eq!(
        Manifest::parse_json_for_host(full_v3, &host_0711),
        Err(LoadError::Incompatible(IncompatReason::SolenVersion {
            required: SolenVersion::new(0, 7, 12),
            current: SolenVersion::new(0, 7, 11),
        }))
    );
}

#[test]
fn index_v2_parses_v3_provides_and_falls_back_on_old_host() {
    let doc = serde_json::json!({
        "version": 2,
        "repository": "solen-app/plugins",
        "generated_at": 1000,
        "plugins": [{
            "id": "cloud-drive",
            "name": "网盘",
            "default_channel": "stable",
            "channels": {
                "stable": [
                    {
                        "version": "2.0.0",
                        "commit": "c2",
                        "url": "https://github.com/solen-app/plugins/releases/download/cloud-drive-stable-2.0.0/cloud-drive-stable-2.0.0.zip",
                        "size": 100,
                        "sha256": "b".repeat(64),
                        "updated_at": 200,
                        "protocol": 3,
                        "min_solen_version": "0.7.12",
                        "ops": ["claims.resolve_url", "storage.roots", "storage.list", "storage.resolve"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "provides": {
                            "claims": { "hosts": ["drive.example.org"] },
                            "storage": { "version": 1, "accounts": false }
                        }
                    },
                    {
                        "version": "1.0.0",
                        "commit": "c1",
                        "url": "https://github.com/solen-app/plugins/releases/download/cloud-drive-stable-1.0.0/cloud-drive-stable-1.0.0.zip",
                        "size": 100,
                        "sha256": "a".repeat(64),
                        "updated_at": 100,
                        "protocol": 2,
                        "min_solen_version": "0.7.0",
                        "ui_version": 1,
                        "ops": ["resolve"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "claims": [{ "hosts": ["drive.example.org"] }]
                    }
                ]
            }
        }]
    });

    let current = HostCompat::current();
    let idx_new = Index::parse_for_host(doc.to_string().as_bytes(), &current).unwrap();
    let rel_new = idx_new
        .get("cloud-drive")
        .unwrap()
        .select_release("stable", &current)
        .unwrap();
    assert_eq!(rel_new.version, "2.0.0");
    assert!(rel_new.provides.as_ref().unwrap().storage.is_some());
    assert_eq!(rel_new.claims.len(), 1);

    let old_host = HostCompat {
        solen_version: SolenVersion::new(0, 7, 11),
        protocols: vec![1, 2],
        ui_versions: vec![1, 2],
        runtimes: BTreeSet::from([RuntimeKind::Python]),
        contracts: BTreeMap::new(),
    };
    let idx_old = Index::parse_for_host(doc.to_string().as_bytes(), &old_host).unwrap();
    let rel_old = idx_old
        .get("cloud-drive")
        .unwrap()
        .select_release("stable", &old_host)
        .unwrap();
    assert_eq!(rel_old.version, "1.0.0");
}

#[test]
fn v3_review_regressions_toggle_crlf_and_malformed_index_provides() {
    use solen_plugin::{GenericPage, validate_and_normalize_generic_page};

    // 1. 规范 3.1 的 instances.fields 支持 "type": "toggle" 且可省略默认 value
    let toggle_v3 = r#"{
        "protocol": 3,
        "min_solen_version": "0.7.12",
        "id": "video-toggle",
        "name": "影视切换项",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "provides": {
            "video": {
                "version": 1,
                "search": true,
                "browse": true,
                "instances": {
                    "import": "lines",
                    "fields": [
                        { "type": "text", "key": "api", "label": "接口地址", "required": true },
                        { "type": "toggle", "key": "adult", "label": "成人内容" }
                    ]
                }
            }
        }
    }"#;
    let parsed = Manifest::parse_json_for_host(toggle_v3, &HostCompat::current()).unwrap();
    let fields = &parsed
        .provides
        .as_ref()
        .unwrap()
        .video
        .as_ref()
        .unwrap()
        .instances
        .as_ref()
        .unwrap()
        .fields;
    assert_eq!(fields.len(), 2);

    // 2. generic.header.description 含 \r\n 与 \r 经宿主归一化为 \n 后通过校验
    let mut page: GenericPage = serde_json::from_value(serde_json::json!({
        "title": "说明页",
        "header": {
            "title": "标题",
            "description": "第一行\r\n第二行\r第三行"
        },
        "view": "rows",
        "sections": []
    }))
    .unwrap();
    validate_and_normalize_generic_page(&mut page).unwrap();
    assert_eq!(
        page.header.unwrap().description.as_deref(),
        Some("第一行\n第二行\n第三行")
    );

    // 3. index-v2.json 中面向当前宿主兼容版本的畸形 provides 必须返回格式错误拒载，而非静默标为不兼容
    let malformed_doc = serde_json::json!({
        "version": 2,
        "repository": "solen-app/plugins",
        "generated_at": 1000,
        "plugins": [{
            "id": "bad-provides",
            "name": "畸形契约",
            "default_channel": "stable",
            "channels": {
                "stable": [
                    {
                        "version": "1.0.0",
                        "commit": "c1",
                        "url": "https://github.com/solen-app/plugins/releases/download/bad-1.0.0/bad-1.0.0.zip",
                        "size": 100,
                        "sha256": "a".repeat(64),
                        "updated_at": 100,
                        "protocol": 3,
                        "min_solen_version": "0.7.12",
                        "ops": ["storage.roots", "storage.list", "storage.resolve"],
                        "runtimes": ["python"],
                        "permissions": [],
                        "provides": {
                            "storage": { "accounts": false }
                        }
                    }
                ]
            }
        }]
    });
    assert!(
        Index::parse_for_host(malformed_doc.to_string().as_bytes(), &HostCompat::current())
            .is_err(),
        "兼容版本的畸形 provides 必须返回错误，不得静默降级为不兼容"
    );
}

#[tokio::test]
async fn v3_real_python_process_contracts_rpc_and_conformance_succeed() {
    let root = temp_dir("real-proc");
    let plugin_dir = root.join("pkg");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "protocol": 3,
            "min_solen_version": "0.7.12",
            "id": "v3-e2e",
            "name": "V3 端到端插件",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": [
                "claims.resolve_url",
                "storage.roots",
                "storage.list",
                "storage.resolve",
                "generic.search",
                "generic.list"
            ],
            "runtimes": ["python"],
            "session": { "mode": "multiplex", "scope": "plugin" },
            "provides": {
                "claims": {
                    "hosts": ["demo.example.org"],
                    "patterns": ["^https://demo\\.example\\.org/"]
                },
                "storage": { "version": 1, "accounts": false },
                "generic": {
                    "version": 1,
                    "search": { "filters": [] },
                    "lists": [{ "id": "featured", "title": "精选" }]
                }
            }
        }"#,
    )
    .unwrap();

    std::fs::write(
        plugin_dir.join("main.py"),
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, download_items, fail, open_generic, open_storage

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on_resolve_url
def resolve_url(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req.get("url") or "")
    if "conformance-unclaimed" in url:
        fail("unsupported", "未认领测试网址")
    if url.endswith("/folder"):
        return open_storage("drive", "/folder")
    if url.endswith("/repo"):
        return open_generic("org/repo")
    return download_items([{"url": "https://cdn.example.org/app.zip", "title": "app.zip", "size": 2048}])


@plugin.on_storage_roots
def storage_roots(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {"roots": [{"id": "drive", "name": "共享网盘", "kind": "folder"}]}


@plugin.on_storage_list
def storage_list(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    cursor = req.get("cursor")
    if cursor == "p2":
        return {"entries": [{"name": "b.bin", "path": "/folder/b.bin", "dir": False, "size": 500}]}
    return {
        "entries": [{"name": "a.bin", "path": "/folder/a.bin", "dir": False, "size": 300}],
        "next": "p2",
    }


@plugin.on_storage_resolve
def storage_resolve(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    return {
        "url": f"https://cdn.example.org{req.get('path')}",
        "headers": {"X-Source": "v3-e2e"},
    }


@plugin.on_generic_search
def generic_search(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    q = str(req.get("q") or "")
    return {
        "title": f"搜索 {q}",
        "view": "chips",
        "sections": [
            {
                "items": [
                    {
                        "id": "long1",
                        "title": "标题超过了六个字符触发退回",
                        "badges": ["MIT"],
                        "attrs": {"stars": 42, "license": "MIT"},
                        "open": {"kind": "page", "target": "org/repo"},
                    }
                ]
            }
        ],
    }


@plugin.on_generic_list
def generic_list(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    target = str(req.get("target") or "")
    tab = str(req.get("tab") or "")
    filters = req.get("filters") or {}
    os_val = filters.get("os") if isinstance(filters, Mapping) else ""
    sort = str(req.get("sort") or "")
    title = f"{target}:{tab}:{os_val}:{sort}" if (tab or os_val or sort) else target
    return {
        "title": title,
        "view": "rows",
        "columns": ["size"],
        "sections": [
            {
                "items": [
                    {
                        "id": "asset1",
                        "title": "solen.dmg",
                        "attrs": {"size": 1048576},
                        "open": {"kind": "download", "url": "https://cdn.example.org/solen.dmg"},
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

    std::fs::write(
        plugin_dir.join("claims.tests.json"),
        r#"[
            { "url": "https://demo.example.org/folder", "expect": "claim" },
            { "url": "https://other.example.org/x", "expect": "none" }
        ]"#,
    )
    .unwrap();

    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, find_python());

    // 1. conformance / plugin-check 全流程核对
    let report = run_check(&CheckOptions {
        plugin_dir: plugin_dir.clone(),
        runtimes: runtimes.clone(),
        site_dir: None,
        claims_tests: None,
        max_ask: Some(0),
        static_claims_only: false,
        timeout: Duration::from_secs(30),
    })
    .await
    .unwrap();
    assert_eq!(report.protocol, PROTOCOL_V3);
    assert_eq!(report.contracts.get("claims"), Some(&1));
    assert_eq!(report.contracts.get("storage"), Some(&1));
    assert_eq!(report.contracts.get("generic"), Some(&1));
    assert!(report.mismatches.is_empty());

    // 2. Runner 运行期 6 项契约 RPC 全链路调用
    let loaded = LoadedPlugin::load_for_host(&plugin_dir, &HostCompat::current()).unwrap();
    let runner = Runner::new(RunnerConfig {
        plugin: loaded,
        runtimes,
        site_dir: None,
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        sdk_dir: root.join("sdk"),
        settings: BTreeMap::new(),
        timeout: Duration::from_secs(30),
        slot_gates: Arc::new(SlotGateRegistry::new()),
        initial_proxy: String::new(),
        initial_speed_limit: None,
    });
    let cancel = CancellationToken::new();

    let folder_ref = runner
        .resolve_url(
            &Url::parse("https://demo.example.org/folder").unwrap(),
            None,
            None,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        folder_ref,
        ResolveUrlOutput::Open(ContainerRef::Storage(StorageContainerRef {
            account: None,
            root: "drive".to_owned(),
            path: "/folder".to_owned(),
        }))
    );

    let repo_ref = runner
        .resolve_url(
            &Url::parse("https://demo.example.org/repo").unwrap(),
            None,
            None,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        repo_ref,
        ResolveUrlOutput::Open(ContainerRef::Generic(GenericContainerRef {
            account: None,
            target: "org/repo".to_owned(),
        }))
    );

    let roots = runner.storage_roots(None, None, &cancel).await.unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].kind, StorageRootKind::Folder);

    let page1 = runner
        .storage_list(None, "drive", "/folder", None, None, &cancel)
        .await
        .unwrap();
    assert_eq!(page1.next.as_deref(), Some("p2"));
    let page2 = runner
        .storage_list(
            None,
            "drive",
            "/folder",
            page1.next.as_deref(),
            None,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(page2.next, None);
    assert_eq!(page2.entries[0].name, "b.bin");

    let resolved = runner
        .storage_resolve(None, "drive", "/folder/a.bin", None, &cancel)
        .await
        .unwrap();
    assert_eq!(resolved.url, "https://cdn.example.org/folder/a.bin");
    assert_eq!(
        resolved.headers,
        vec![("X-Source".to_owned(), "v3-e2e".to_owned())]
    );

    let search_page = runner
        .generic_search(None, "solen", &BTreeMap::new(), None, None, &cancel)
        .await
        .unwrap();
    assert_eq!(
        search_page.view,
        GenericView::Rows,
        "chips 标题超过 6 字符由宿主自动退回 rows"
    );

    let list_page = runner
        .generic_list(
            None,
            "org/repo",
            &solen_plugin::GenericListQuery {
                tab: Some("branches".to_owned()),
                filters: BTreeMap::from([("os".to_owned(), serde_json::json!("macos"))]),
                sort: Some("updated".to_owned()),
            },
            None,
            None,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(list_page.title, "org/repo:branches:macos:updated");
    assert_eq!(list_page.sections[0].items[0].title, "solen.dmg");

    runner.stop_workers().await;
    let _ = std::fs::remove_dir_all(&root);
}
