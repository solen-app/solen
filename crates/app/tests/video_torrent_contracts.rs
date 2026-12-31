//! 协议第 3 版影视（`provides.video`）与磁力（`provides.torrent`）同构多源实例引擎、
//! 批量导入探活去重、跨源合并与手动拆开、单源熔断、线路故障切换、追更巡检、
//! 磁力 `infohash` 去重与双入口联动、流式聚合搜索及历史/隔离收藏端到端测试。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::Path as AxumPath;
use axum::routing::get;
use hs_m3u8_core::{Proxy, Url};
use solen_app::plugin::{Bundle, Bundled, VideoBrowseQuery};
use solen_app::{
    Accept, BatchImportFormat, BatchImportItemStatus, CrossSourceSearchChunk, Events, GitHub,
    InstallFrom, InstanceContractKind, NewIsolatedFavorite, NewPluginInstance, PluginConfig,
    PluginState, Service, SourceQueryState, Store, TorrentNetwork, UpdatePluginInstance,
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
        "solen-app-video-{}-{name}-{}",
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

fn write_video_v3_plugin(dir: &Path, http_base: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{
            "protocol": 3,
            "min_solen_version": "0.7.12",
            "id": "v3-vod",
            "name": "测试影视多源",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": [
                "video.categories",
                "video.browse",
                "video.search",
                "video.detail",
                "video.resolve",
                "video.validate_instance"
            ],
            "runtimes": ["python"],
            "session": { "mode": "multiplex", "scope": "plugin" },
            "provides": {
                "video": {
                    "version": 1,
                    "search": true,
                    "browse": true,
                    "instances": {
                        "import": "lines",
                        "fields": [
                            { "type": "text", "key": "api", "label": "接口地址", "value": "", "required": true },
                            { "type": "password", "key": "token", "label": "访问令牌" }
                        ]
                    }
                }
            }
        }"#,
    )
    .unwrap();
    let script = format!(
        r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import (
    Context,
    Plugin,
    fail,
    validate_instance_failed,
    validate_instance_ok,
    video_resolve_result,
)

HTTP_BASE = {http_base:?}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


def _api(req: Mapping[str, object]) -> str:
    inst = req.get("instance")
    if isinstance(inst, Mapping):
        fields = inst.get("fields")
        if isinstance(fields, Mapping):
            return str(fields.get("api") or "")
    return ""


@plugin.on_video_validate_instance
def validate(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    fields = req.get("fields")
    api = str(fields.get("api") or "") if isinstance(fields, Mapping) else ""
    if "dead" in api:
        return validate_instance_failed("connection refused")
    if "node-a" in api:
        return validate_instance_ok("站点 A")
    if "node-b" in api:
        return validate_instance_ok("站点 B")
    if "node-fail" in api:
        return validate_instance_ok("故障站点")
    return validate_instance_ok("自定义站点")


@plugin.on_video_categories
def categories(_ctx: Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    return {{
        "categories": [
            {{"id": "movie", "label": "电影", "kind": "movie"}},
            {{"id": "series", "label": "剧集", "kind": "series"}},
        ]
    }}


@plugin.on_video_browse
def browse(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    api = _api(req)
    if "node-fail" in api:
        fail("upstream 503", retryable=True)
    if "adult" in api:
        return {{
            "works": [
                {{"id": "adult-1", "title": "不应默认出现", "year": 2024, "kind": "movie"}}
            ]
        }}
    if "node-a" in api:
        cur = str(req.get("cursor") or "")
        if cur == "2":
            return {{
                "works": [
                    {{
                        "id": "a-page2",
                        "title": "沙丘：第三部预告",
                        "year": 2027,
                        "kind": "movie",
                    }},
                ]
            }}
        return {{
            "works": [
                {{
                    "id": "a-dune",
                    "title": "沙丘2",
                    "year": 2024,
                    "kind": "movie",
                    "rating": "8.6",
                    "identities": {{"tmdb": "693134", "imdb": "tt15239678"}},
                }},
                {{
                    "id": "a-fuzzy",
                    "title": "星际迷航：未知",
                    "year": 2023,
                    "kind": "series",
                }},
            ],
            "next": "2",
        }}
    return {{
        "works": [
            {{
                "id": "b-dune",
                "title": "沙丘：第二部",
                "year": 2024,
                "kind": "movie",
                "rating": "8.8",
                "identities": {{"tmdb": "693134", "imdb": "tt15239678"}},
            }},
            {{
                "id": "b-fuzzy",
                "title": "星际迷航 未知",
                "year": 2023,
                "kind": "series",
            }},
        ]
    }}


@plugin.on_video_search
def search(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    api = _api(req)
    q = str(req.get("q") or "")
    if "node-fail" in api:
        fail("search timeout", retryable=True)
    if "沙丘" not in q and "dune" not in q.lower():
        return {{"works": []}}
    wid = "a-dune" if "node-a" in api else "b-dune"
    return {{
        "works": [
            {{
                "id": wid,
                "title": "沙丘2",
                "year": 2024,
                "kind": "movie",
                "identities": {{"tmdb": "693134", "imdb": "tt15239678"}},
            }}
        ]
    }}


@plugin.on_video_detail
def detail(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    api = _api(req)
    wid = str(req.get("work_id") or "")
    if "node-a" in api:
        return {{
            "work": {{
                "id": wid,
                "title": "沙丘2",
                "year": 2024,
                "kind": "movie",
                "summary": "A 站简介",
                "identities": {{"tmdb": "693134", "imdb": "tt15239678"}},
            }},
            "lines": [
                {{
                    "id": "a-bad-line",
                    "name": "A 损坏线路",
                    "episodes": [
                        {{"id": "a-bad-ep-1", "name": "第 1 集"}},
                        {{"id": "a-bad-ep-2", "name": "第 2 集"}},
                    ],
                }},
                {{
                    "id": "a-bad-line-2",
                    "name": "A 备用损坏线路",
                    "episodes": [
                        {{"id": "a-bad-2-ep-1", "name": "第 1 集"}},
                    ],
                }},
            ],
        }}
    return {{
        "work": {{
            "id": wid,
            "title": "沙丘：第二部",
            "year": 2024,
            "kind": "movie",
            "summary": "B 站简介",
            "identities": {{"tmdb": "693134", "imdb": "tt15239678"}},
        }},
        "lines": [
            {{
                "id": "b-good-line",
                "name": "B 极速主线",
                "episodes": [
                    {{"id": "b-ep-1", "name": "第 1 集"}},
                    {{"id": "b-ep-2", "name": "第 2 集"}},
                    {{"id": "b-ep-3", "name": "第 3 集"}},
                ],
            }}
        ],
    }}


@plugin.on_video_resolve
def resolve(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    ep_id = str(req.get("episode_id") or "")
    if ep_id.startswith("a-bad"):
        fail("line dead", retryable=True)
    # 故意带敏感头，测试宿主转交下载时严格剥离敏感凭据头
    return video_resolve_result(
        f"{{HTTP_BASE}}/video/ep1.mp4",
        "file",
        headers={{
            "Authorization": "Bearer secret-vod-token",
            "Cookie": "sid=secret-cookie",
            "X-Custom-Safe": "keep",
        }},
    )


if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(dir.join("main.py"), script).unwrap();
}

fn write_torrent_v3_plugin(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        r#"{
            "protocol": 3,
            "min_solen_version": "0.7.12",
            "id": "v3-bt",
            "name": "测试磁力多源",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": [
                "torrent.search",
                "torrent.files",
                "torrent.validate_instance"
            ],
            "runtimes": ["python"],
            "session": { "mode": "multiplex", "scope": "plugin" },
            "provides": {
                "torrent": {
                    "version": 1,
                    "search": true,
                    "files": true,
                    "instances": {
                        "import": "lines",
                        "fields": [
                            { "type": "text", "key": "url", "label": "索引地址", "value": "", "required": true }
                        ]
                    }
                }
            }
        }"#,
    )
    .unwrap();
    let script = r#"from collections.abc import Mapping
from pathlib import Path
from solen_plugin import (
    Context,
    Plugin,
    validate_instance_failed,
    validate_instance_ok,
)

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


def _url(req: Mapping[str, object]) -> str:
    inst = req.get("instance")
    if isinstance(inst, Mapping):
        fields = inst.get("fields")
        if isinstance(fields, Mapping):
            return str(fields.get("url") or "")
    return ""


@plugin.on_torrent_validate_instance
def validate(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    fields = req.get("fields")
    url = str(fields.get("url") or "") if isinstance(fields, Mapping) else ""
    if "dead" in url:
        return validate_instance_failed("timeout")
    return validate_instance_ok("BT-1" if "bt-1" in url else "BT-2")


@plugin.on_torrent_search
def search(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = _url(req)
    q = str(req.get("q") or "")
    if "bt-1" in url:
        return {
            "torrents": [
                {
                    "name": f"{q}.2160p.UHD.BluRay.REMUX",
                    "size": 52_000_000_000,
                    "seeders": 85,
                    "leechers": 10,
                    "infohash": "0123456789ABCDEF0123456789ABCDEF01234567",
                }
            ]
        }
    return {
        "torrents": [
            {
                "name": f"{q}.2160p.UHD.BluRay.REMUX",
                "size": 52_000_000_000,
                "seeders": 320,
                "leechers": 42,
                "infohash": "0123456789abcdef0123456789abcdef01234567",
            },
            {
                "name": f"{q}.1080p.WEB-DL",
                "size": 6_400_000_000,
                "seeders": 64,
                "leechers": 9,
                "infohash": "fedcba9876543210fedcba9876543210fedcba98",
            },
        ]
    }


@plugin.on_torrent_files
def files(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    ih = str(req.get("infohash") or "")
    return {
        "files": [
            {"path": f"{ih[:8]}/Dune.Part.Two.2160p.mkv", "size": 51_900_000_000},
            {"path": f"{ih[:8]}/Dune.Part.Two.srt", "size": 128_000},
        ]
    }


if __name__ == "__main__":
    plugin.run()
"#;
    std::fs::write(dir.join("main.py"), script).unwrap();
}

#[test]
fn video_and_torrent_multi_source_end_to_end() {
    let dir = test_dir("e2e");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    let rt = Runtime::new().unwrap();
    let leaked_credential_headers = Arc::new(AtomicUsize::new(0));
    let leaked_clone = leaked_credential_headers.clone();
    let http_base = rt.block_on(async move {
        let app = Router::new().route(
            "/video/{name}",
            get(
                move |AxumPath(_name): AxumPath<String>, headers: axum::http::HeaderMap| {
                    let leaked = leaked_clone.clone();
                    async move {
                        if headers.contains_key("authorization") || headers.contains_key("cookie") {
                            leaked.fetch_add(1, Ordering::Relaxed);
                        }
                        (axum::http::StatusCode::OK, vec![b'V'; 64])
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

    let vod_dir = dir.join("pkg-vod");
    let bt_dir = dir.join("pkg-bt");
    write_video_v3_plugin(&vod_dir, &http_base);
    write_torrent_v3_plugin(&bt_dir);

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

    // 1. 安装影视和磁力两个同构多源插件
    service
        .install_plugin("v3-vod", InstallFrom::Local(vod_dir), Accept::default())
        .unwrap();
    service
        .install_plugin("v3-bt", InstallFrom::Local(bt_dir), Accept::default())
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "v3-vod");
    wait_plugin_ready(&rt, &service, &mut events, "v3-bt");

    let cap = service.workspace_capabilities();
    assert!(cap.has_video);
    assert!(cap.show_section_switcher);

    // 2. 两阶段批量导入（lines）：包含可用、重复跳过、失效剔除
    let preview = rt
        .block_on(service.preview_batch_import_instances(
            "v3-vod",
            InstanceContractKind::Video,
            "https://node-a.example.test/api/\nhttps://node-a.example.test/api\nhttps://node-b.example.test/api\nhttps://dead.example.test/api\n",
            BatchImportFormat::Lines,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(preview.ok_count, 2);
    assert_eq!(preview.duplicate_count, 1);
    assert_eq!(preview.failed_count, 1);
    assert!(
        preview
            .items
            .iter()
            .any(|i| matches!(i.status, BatchImportItemStatus::Duplicate { .. }))
    );
    assert!(
        preview
            .items
            .iter()
            .any(|i| matches!(i.status, BatchImportItemStatus::Failed { .. }))
    );

    let created_vods = service.commit_batch_import_instances(preview).unwrap();
    assert_eq!(created_vods.len(), 2);

    // 追加 1 个成人实例（默认不参与浏览与搜索）与 1 个持续故障实例（验证单源熔断）
    let adult_inst = service
        .add_plugin_instance(NewPluginInstance {
            plugin_id: "v3-vod".to_owned(),
            contract: InstanceContractKind::Video,
            name: "成人源".to_owned(),
            fields: BTreeMap::from([(
                "api".to_owned(),
                serde_json::json!("https://adult.example.test/api"),
            )]),
            enabled: true,
            is_adult: true,
        })
        .unwrap();
    assert!(adult_inst.is_adult);

    let fail_inst = service
        .add_plugin_instance(NewPluginInstance {
            plugin_id: "v3-vod".to_owned(),
            contract: InstanceContractKind::Video,
            name: "故障站点".to_owned(),
            fields: BTreeMap::from([(
                "api".to_owned(),
                serde_json::json!("https://node-fail.example.test/api"),
            )]),
            enabled: true,
            is_adult: false,
        })
        .unwrap();

    // 同构批量导入两个磁力索引源（JSON 数组格式）
    let bt_preview = rt
        .block_on(service.preview_batch_import_instances(
            "v3-bt",
            InstanceContractKind::Torrent,
            r#"[{"name":"索引一","url":"https://bt-1.example.test"},{"name":"索引二","url":"https://bt-2.example.test"}]"#,
            BatchImportFormat::Json,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(bt_preview.ok_count, 2);
    let created_bts = service.commit_batch_import_instances(bt_preview).unwrap();
    assert_eq!(created_bts.len(), 2);

    // 3. 并发探活 + 实例更新与排序
    let probe_statuses = rt
        .block_on(service.probe_plugin_instances(Some(InstanceContractKind::Video)))
        .unwrap()
        .unwrap();
    assert!(probe_statuses.len() >= 3);

    service
        .update_plugin_instance(UpdatePluginInstance {
            id: fail_inst.id.clone(),
            name: Some("故障站点（已重命名）".to_owned()),
            fields: None,
            enabled: Some(true),
            is_adult: Some(false),
        })
        .unwrap();

    // 4. 按实例缓存目录树 + 跨源精确扇出与完整多源分页续页 + 页内搜索分页
    let cats = rt.block_on(service.video_categories()).unwrap().unwrap();
    assert_eq!(cats.len(), 2);

    let metas = rt
        .block_on(service.video_catalog_metas(false))
        .unwrap()
        .unwrap();
    assert!(
        metas.len() >= 2,
        "应按每个健康影视实例独立返回目录元数据并缓存"
    );
    let metas_cached = rt
        .block_on(service.video_catalog_metas(false))
        .unwrap()
        .unwrap();
    assert_eq!(metas.len(), metas_cached.len());

    let browse1 = rt
        .block_on(service.video_browse(VideoBrowseQuery::default(), None))
        .unwrap()
        .unwrap();
    assert!(
        browse1.has_more && !browse1.next_cursors.is_empty(),
        "应完整保留带下一页游标的实例 next_cursors"
    );

    let fanout_p2 = rt
        .block_on(service.video_browse_fanout(
            VideoBrowseQuery::default(),
            BTreeMap::new(),
            browse1.next_cursors.clone(),
            None,
        ))
        .unwrap()
        .unwrap();
    assert!(
        fanout_p2.works.iter().any(|w| w.title.contains("第三部")),
        "按 next_cursors 续页应精确拉取第 2 页作品"
    );
    assert!(!fanout_p2.has_more);

    let page_search = rt
        .block_on(service.video_search_page("沙丘".to_owned(), BTreeMap::new(), None))
        .unwrap()
        .unwrap();
    assert!(
        page_search
            .works
            .iter()
            .any(|w| w.identities.tmdb.as_deref() == Some("693134")),
        "页内搜索分页接口应返回跨源合并作品"
    );
    assert!(
        !browse1
            .works
            .iter()
            .any(|w| w.title.contains("不应默认出现")),
        "adult=true 实例绝不能进入默认浏览"
    );
    let dune = browse1
        .works
        .iter()
        .find(|w| w.identities.tmdb.as_deref() == Some("693134"))
        .expect("应按 TMDB 强身份合并沙丘2");
    assert_eq!(dune.sources.len(), 2);
    assert!(!dune.is_fuzzy_match);

    let fuzzy = browse1
        .works
        .iter()
        .find(|w| w.is_fuzzy_match)
        .expect("无强身份作品应按规范化片名+年份+类型归组并标注 is_fuzzy_match");
    assert_eq!(fuzzy.sources.len(), 2);

    // 连续失败达到 CIRCUIT_FAILURE_THRESHOLD (4) 次才进入熔断冷却（2-3 次不应误熔断）
    for attempt in 2..=4 {
        let b = rt
            .block_on(service.video_browse(VideoBrowseQuery::default(), None))
            .unwrap()
            .unwrap();
        if attempt < 4 {
            assert!(
                !b.statuses.iter().any(|s| {
                    s.instance_id.as_deref() == Some(fail_inst.id.as_str())
                        && matches!(s.state, SourceQueryState::CircuitOpen { .. })
                }),
                "未达连续失败阈值前（第 {attempt} 次）不应提前熔断"
            );
        }
    }
    let browse5 = rt
        .block_on(service.video_browse(VideoBrowseQuery::default(), None))
        .unwrap()
        .unwrap();
    assert!(
        browse5.statuses.iter().any(|s| {
            s.instance_id.as_deref() == Some(fail_inst.id.as_str())
                && matches!(s.state, SourceQueryState::CircuitOpen { .. })
        }),
        "连续失败达到阈值后的实例应进入熔断冷却状态"
    );

    // 验证 SQLite v47 持久化分类缓存、偏好设置与 include_adult 显隐控制
    let cached_no_adult = service.cached_video_catalog_metas(false).unwrap();
    assert!(
        !cached_no_adult.is_empty(),
        "拉取过的分类目录应已持久化到 SQLite"
    );
    service
        .set_video_ui_prefs(Some(created_vods[0].id.clone()), true)
        .unwrap();
    let prefs = service.get_video_ui_prefs().unwrap();
    assert_eq!(
        prefs.selected_instance_id.as_deref(),
        Some(created_vods[0].id.as_str())
    );
    assert!(prefs.show_adult);
    let adult_browse = rt
        .block_on(service.video_browse_fanout_with_options(
            VideoBrowseQuery::default(),
            BTreeMap::new(),
            BTreeMap::new(),
            None,
            true,
        ))
        .unwrap()
        .unwrap();
    assert!(
        adult_browse
            .works
            .iter()
            .any(|w| w.title.contains("不应默认出现")),
        "显式开启 include_adult 后应能浏览已配置的成人源"
    );
    service.set_video_ui_prefs(None, false).unwrap();

    // 5. 手动拆开合并并持久化，随后再浏览确认不再合并
    service.split_merged_video_work(&fuzzy.sources).unwrap();
    let browse_after_split = rt
        .block_on(service.video_browse(VideoBrowseQuery::default(), None))
        .unwrap()
        .unwrap();
    let fuzzy_works: Vec<_> = browse_after_split
        .works
        .iter()
        .filter(|w| w.title.contains("星际迷航"))
        .collect();
    assert_eq!(fuzzy_works.len(), 2, "用户手动拆开后应按单实例分别展示");

    // 重置熔断与删除故障源
    service
        .reset_plugin_instance_circuit(&fail_inst.id)
        .unwrap();
    service.delete_plugin_instance(&fail_inst.id).unwrap();

    // 6. 作品详情多线路聚合 + 跨实例自动故障切源（A 的 2 条线路全失败 -> 自动切到 B 的极速主线）
    let detail = rt
        .block_on(service.video_work_detail(dune.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(detail.source_groups.len(), 2);
    let node_a_group = detail
        .source_groups
        .iter()
        .find(|g| g.lines.iter().any(|l| l.id == "a-bad-line"))
        .expect("应包含 A 站线路组");

    let resolved = rt
        .block_on(service.video_resolve_with_failover(
            detail.clone(),
            node_a_group.source.instance_id.clone(),
            "a-bad-line".to_owned(),
            "a-bad-ep-1".to_owned(),
            "第 1 集".to_owned(),
        ))
        .unwrap()
        .unwrap();
    assert_eq!(resolved.line_id, "b-good-line");
    assert!(
        resolved.switched_from.is_some(),
        "故障切源必须返回 switched_from 说明"
    );

    // 入队该分集，校验转交下载时严格剥离 Authorization/Cookie 敏感头
    let (ep_task_id, _) = rt
        .block_on(service.enqueue_video_episode(
            detail.clone(),
            node_a_group.source.instance_id.clone(),
            "a-bad-line".to_owned(),
            "a-bad-ep-1".to_owned(),
            "第 1 集".to_owned(),
            None,
        ))
        .unwrap()
        .unwrap();
    assert!(
        service
            .snapshot(&events)
            .unwrap()
            .0
            .iter()
            .any(|s| s.task.id == ep_task_id)
    );

    // 7. ★ 追更与增量新集巡检
    let followed = service
        .toggle_follow_work(dune, vec!["第 1 集".to_owned()], false)
        .unwrap();
    assert!(followed);
    let updates = rt
        .block_on(service.check_followed_works_updates(None))
        .unwrap()
        .unwrap();
    assert_eq!(updates.len(), 1);
    assert!(
        updates[0].new_episodes.len() >= 2,
        "应发现第 2 集与第 3 集等新更新"
    );

    // 8. 磁力双入口：独立搜索 + 作品详情自动关联（按 IMDb / 片名）+ infohash 去重 + 文件清单 + 零凭据干净入队
    let bt_for_work = rt
        .block_on(service.torrent_search_for_work(dune.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(
        bt_for_work.torrents.len(),
        2,
        "两个索引源的同 infohash 应去重为 1 条，加上另一条共 2 条"
    );
    let top_bt = &bt_for_work.torrents[0];
    assert_eq!(top_bt.hit_sources.len(), 2);
    assert_eq!(top_bt.seeders, 320);
    assert_eq!(top_bt.leechers, 42);

    let bt_files = rt
        .block_on(service.torrent_source_files(top_bt.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(bt_files.files.len(), 2);

    let bt_task_id = rt
        .block_on(service.enqueue_merged_torrent(top_bt.clone(), None, true))
        .unwrap()
        .unwrap();
    assert!(
        service
            .snapshot(&events)
            .unwrap()
            .0
            .iter()
            .any(|s| s.task.id == bt_task_id)
    );

    // 9. ⌘K 跨源并发流式聚合搜索（含 Started 源数快照）
    let (mut rx, _cancel) = service.start_cross_source_search("沙丘".to_owned(), true, true);
    let mut started_video_sources = 0usize;
    let mut got_video_chunks = 0usize;
    let mut got_torrent_chunks = 0usize;
    let mut got_done = false;
    rt.block_on(async {
        while let Some(chunk) = rx.recv().await {
            match chunk {
                CrossSourceSearchChunk::Started { video_sources, .. } => {
                    started_video_sources = video_sources;
                }
                CrossSourceSearchChunk::VideoHits { works, .. } => {
                    if !works.is_empty() {
                        got_video_chunks += 1;
                    }
                }
                CrossSourceSearchChunk::TorrentHits { items, .. } => {
                    if !items.is_empty() {
                        got_torrent_chunks += 1;
                    }
                }
                CrossSourceSearchChunk::Done => {
                    got_done = true;
                    break;
                }
            }
        }
    });
    assert!(got_done);
    assert!(started_video_sources >= 2);
    assert!(got_video_chunks >= 1);
    assert!(got_torrent_chunks >= 1);

    // 10. 搜索历史（开关 / 记录 / 删除 / 清空）与隔离收藏
    assert!(service.search_history_enabled().unwrap());
    let h1 = service.record_search_history("沙丘2", "all").unwrap();
    assert!(h1.is_some());
    assert_eq!(service.list_search_history(10).unwrap().len(), 1);
    service.delete_search_history_item(h1.unwrap().id).unwrap();
    assert!(service.list_search_history(10).unwrap().is_empty());

    service.set_search_history_enabled(false).unwrap();
    assert!(
        service
            .record_search_history("隐私词", "all")
            .unwrap()
            .is_none()
    );
    service.set_search_history_enabled(true).unwrap();
    let _ = service.record_search_history("三体", "video").unwrap();
    service.clear_search_history().unwrap();
    assert!(service.list_search_history(10).unwrap().is_empty());

    let fav = service
        .toggle_isolated_favorite(NewIsolatedFavorite {
            contract: "video".to_owned(),
            plugin_id: "v3-vod".to_owned(),
            instance_id: Some(created_vods[0].id.clone()),
            account_id: None,
            item_key: "a-dune".to_owned(),
            title: "沙丘2".to_owned(),
            subtitle: Some("2024".to_owned()),
            payload_json: "{}".to_owned(),
        })
        .unwrap()
        .expect("首次切换隔离收藏应返回已保存记录");
    assert_eq!(
        service
            .list_isolated_favorites(None, None, None, None)
            .unwrap()
            .len(),
        1
    );
    service.delete_isolated_favorite(fav.id).unwrap();
    assert!(
        service
            .list_isolated_favorites(None, None, None, None)
            .unwrap()
            .is_empty()
    );

    // 11. 审查回归断言：流式取消不误熔断、非法 infohash 被拦截
    let before_failures: BTreeMap<String, u32> = service
        .list_plugin_instances(Some(InstanceContractKind::Video))
        .unwrap()
        .into_iter()
        .map(|i| (i.id, i.consecutive_failures))
        .collect();
    let (_rx_cancel, cancel_tok) = service.start_cross_source_search("沙丘".to_owned(), true, true);
    cancel_tok.cancel();
    let (_rx_cancel2, cancel_tok2) =
        service.start_cross_source_search("沙丘".to_owned(), true, true);
    cancel_tok2.cancel();
    std::thread::sleep(std::time::Duration::from_millis(120));
    for inst in service
        .list_plugin_instances(Some(InstanceContractKind::Video))
        .unwrap()
    {
        assert_eq!(
            inst.consecutive_failures,
            before_failures.get(&inst.id).copied().unwrap_or(0),
            "取消流式搜索绝不能误增加实例连续失败次数"
        );
    }

    let mut bad_bt = top_bt.clone();
    bad_bt.infohash = "not-a-valid-hash&tr=https://evil.test?passkey=leak".to_owned();
    assert!(
        rt.block_on(service.enqueue_merged_torrent(bad_bt, None, false))
            .unwrap()
            .is_err(),
        "非法 infohash 必须被拒绝"
    );

    assert_eq!(
        leaked_credential_headers.load(Ordering::Relaxed),
        0,
        "跨源转交下载绝不能泄漏 Authorization 或 Cookie"
    );
}
