//! 通用云离线协议（`provides.cloud`）、历史内置 PikPak 三类任务零数据丢失平滑迁出
//! 以及 MCP 幂等建单查重的端到端集成测试（使用真实 QuickJS-NG 插件进程 + 本地 HTTP 服务器 + 真实 SQLite）。

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hs_m3u8_core::{Proxy, Url};
use serde_json::{Value, json};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, CloudProgress, CloudProvider, Event, Events, FailureKind, Gcid, GitHub, InstallFrom,
    Intake, Kind, PluginConfig, PluginState, Service, Status, Store, TaskId, TorrentNetwork,
    sha256_hex,
};
use tokio::runtime::Runtime;

const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Show";
const ED2K: &str = "ed2k://|file|Clip.bin|262144|0123456789abcdef0123456789abcdef|/";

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
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("solen-app-cloud-{}-{name}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn body_bytes(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed) >> 13) as u8)
        .collect()
}

fn gcid_hex(body: &[u8]) -> String {
    let mut g = Gcid::new(body.len() as u64);
    g.update(body);
    g.finish()
}

#[derive(Clone)]
struct RemoteFile {
    id: String,
    path: String,
    body: Vec<u8>,
    algo: &'static str,
    checksum: String,
    trashed: bool,
}

struct FakeCloudApi {
    files: Vec<RemoteFile>,
    submits: u32,
    polls: u32,
    links: HashMap<String, u32>,
    cleanups: Vec<(String, Vec<String>)>,
    expire_once: Vec<String>,
    download_hits: HashMap<String, u32>,
    last_torrent_b64: Option<String>,
    base_url: String,
}

type ApiState = Arc<Mutex<FakeCloudApi>>;

async fn api_offload(State(state): State<ApiState>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    s.submits += 1;
    let job_id = format!("JOB-{}", s.submits);
    let scheme = req["scheme"].as_str().unwrap_or("magnet");
    if let Some(b64) = req["torrent_base64"].as_str() {
        s.last_torrent_b64 = Some(b64.to_owned());
    }
    Json(json!({
        "job_id": job_id,
        "name": if scheme == "ed2k" { "Clip.bin" } else { "Show" }
    }))
    .into_response()
}

async fn api_poll(State(state): State<ApiState>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    s.polls += 1;
    let job_id = req["job_id"].as_str().unwrap_or("");
    let phase = if s.polls == 1 && job_id == "JOB-1" {
        "running"
    } else {
        "complete"
    };
    let progress = if phase == "complete" { 100 } else { 60 };
    Json(json!({
        "phase": phase,
        "progress": progress,
        "file_ref": "root-1"
    }))
    .into_response()
}

async fn api_files(State(state): State<ApiState>) -> Response {
    let s = state.lock().unwrap();
    let list: Vec<Value> = s
        .files
        .iter()
        .map(|f| {
            json!({
                "id": f.id,
                "path": f.path,
                "size": f.body.len() as u64,
                "checksum": { "algorithm": f.algo, "value": f.checksum },
                "complete": true,
                "trashed": f.trashed
            })
        })
        .collect();
    Json(json!({
        "root_name": "Show",
        "is_folder": true,
        "files": list
    }))
    .into_response()
}

async fn api_link(State(state): State<ApiState>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    let file_id = req["file_id"].as_str().unwrap_or("").to_owned();
    match s.files.iter().find(|f| f.id == file_id) {
        None => return Json(json!({ "gone": true })).into_response(),
        Some(f) if f.trashed => return Json(json!({ "trashed": true })).into_response(),
        Some(_) => {}
    }
    let count = s.links.entry(file_id.clone()).or_insert(0);
    *count += 1;
    let seq = *count;
    let url = format!("{}/dl/{file_id}/{seq}", s.base_url);
    Json(json!({
        "url": url,
        "headers": { "X-Cloud-Token": "secret-link-token" }
    }))
    .into_response()
}

async fn api_cleanup(State(state): State<ApiState>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    let job_id = req["job_id"].as_str().unwrap_or("").to_owned();
    let ids = req["file_ids"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    s.cleanups.push((job_id, ids));
    Json(json!({ "cleaned": true })).into_response()
}

async fn api_download(
    State(state): State<ApiState>,
    UrlPath((file_id, seq)): UrlPath<(String, u32)>,
    headers: HeaderMap,
) -> Response {
    let (body, expired) = {
        let mut s = state.lock().unwrap();
        *s.download_hits.entry(file_id.clone()).or_insert(0) += 1;
        let expired = seq == 1 && s.expire_once.iter().any(|x| x == &file_id);
        let body = s
            .files
            .iter()
            .find(|f| f.id == file_id)
            .map(|f| f.body.clone());
        (body, expired)
    };
    if expired {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(body) = body else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let len = body.len();
    let etag = format!("\"etag-{file_id}\"");
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = range.strip_prefix("bytes=")
        && let Some((start_s, end_s)) = spec.split_once('-')
    {
        let start: usize = start_s.parse().unwrap_or(0);
        let end: usize = end_s
            .parse::<usize>()
            .ok()
            .map(|e| e.min(len.saturating_sub(1)))
            .unwrap_or_else(|| len.saturating_sub(1));
        if start >= len || start > end {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        let slice = body[start..=end].to_vec();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::ACCEPT_RANGES, "bytes".to_owned()),
                (header::ETAG, etag),
                (header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}")),
                (header::CONTENT_LENGTH, slice.len().to_string()),
            ],
            slice,
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (header::ACCEPT_RANGES, "bytes".to_owned()),
            (header::ETAG, etag),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        body,
    )
        .into_response()
}

fn start_fake_api(
    rt: &Runtime,
    files: Vec<RemoteFile>,
    expire_once: Vec<String>,
) -> (ApiState, String) {
    let state = Arc::new(Mutex::new(FakeCloudApi {
        files,
        submits: 0,
        polls: 0,
        links: HashMap::new(),
        cleanups: Vec::new(),
        expire_once,
        download_hits: HashMap::new(),
        last_torrent_b64: None,
        base_url: String::new(),
    }));
    let addr = rt.block_on(async {
        let app = Router::new()
            .route("/offload", post(api_offload))
            .route("/poll", post(api_poll))
            .route("/files", post(api_files))
            .route("/link", post(api_link))
            .route("/cleanup", post(api_cleanup))
            .route("/dl/{file_id}/{seq}", get(api_download))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let base = format!("http://{addr}");
    state.lock().unwrap().base_url = base.clone();
    (state, base)
}

/// 写入一个使用纯 QuickJS-NG（`runtimes: ["quickjs"]`）实现的 `provides.cloud` 插件。
fn write_qjs_cloud_plugin(dir: &Path, api_base: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let manifest = json!({
        "protocol": 3,
        "id": "demo-cloud",
        "min_solen_version": "0.8.0",
        "name": "Demo Cloud Offload",
        "version": "1.0.0",
        "entry": "main.mjs",
        "runtimes": ["quickjs"],
        "permissions": ["any-host"],
        "ops": [
            "cloud.offload",
            "cloud.poll",
            "cloud.files",
            "cloud.link",
            "cloud.cleanup"
        ],
        "settings": [
            { "key": "server", "title": "Server", "type": "string", "default": "" }
        ],
        "provides": {
            "cloud": {
                "version": 1,
                "schemes": ["magnet", "ed2k", "torrent"],
                "accounts": false
            }
        }
    });
    std::fs::write(
        dir.join("plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let script = format!(
        r#"
const BASE = "{api_base}";
solen.meta({{
  id: "demo-cloud",
  version: "1.0.0",
  protocol: 3,
  ops: ["cloud.offload", "cloud.poll", "cloud.files", "cloud.link", "cloud.cleanup"],
  contracts: {{ cloud: 1 }}
}});
solen.serve(async (ctx, req) => {{
  const postJson = async (path, payload) => {{
    const r = await ctx.host.http.post(BASE + path, JSON.stringify(payload), {{
      headers: {{ "Content-Type": "application/json" }},
      responseType: "json",
    }});
    if (r.status !== 200) {{
      solen.fail("network", "HTTP " + r.status);
    }}
    return r.json;
  }};
  if (req.op === "cloud.offload") {{
    return await postJson("/offload", req);
  }}
  if (req.op === "cloud.poll") {{
    return await postJson("/poll", req);
  }}
  if (req.op === "cloud.files") {{
    return await postJson("/files", req);
  }}
  if (req.op === "cloud.link") {{
    return await postJson("/link", req);
  }}
  if (req.op === "cloud.cleanup") {{
    return await postJson("/cleanup", req);
  }}
  solen.fail("unsupported", "unknown op " + req.op);
}});
"#
    );
    std::fs::write(dir.join("main.mjs"), script).unwrap();
}

fn plugin_config(root: PathBuf) -> PluginConfig {
    PluginConfig {
        root,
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
    }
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

fn wait_ended(rt: &Runtime, events: &mut Events, id: TaskId) -> Status {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(ev) = events.recv().await {
                if let Event::Ended {
                    id: got, status, ..
                } = ev
                    && got == id
                {
                    return status;
                }
            }
            panic!("事件通道提前关闭");
        })
        .await
        .expect("等待任务结束超时")
    })
}

fn install_demo_cloud(
    rt: &Runtime,
    service: &Service,
    events: &mut Events,
    src: &Path,
    api_base: &str,
) {
    service
        .install_plugin(
            "demo-cloud",
            InstallFrom::Local(src.to_path_buf()),
            Accept {
                permissions: vec![solen_app::plugin::Permission::AnyHost],
                sites: Default::default(),
            },
        )
        .unwrap();
    wait_plugin_ready(rt, service, events, "demo-cloud");
    // 由用户显式配置实例端点（仅用户保存的 settings 允许放行本机回环端点，manifest 默认值绝不获豁免）
    service
        .set_plugin_setting("demo-cloud", "server", json!(api_base))
        .unwrap();
}

#[test]
fn generic_cloud_plugin_end_to_end_offload_poll_files_link_checksum_and_cleanup() {
    let rt = Runtime::new().unwrap();
    let dir = test_dir("e2e");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();

    let a_bytes = body_bytes(32 * 1024, 11);
    let b_bytes = body_bytes(96 * 1024, 29);
    let trash_bytes = body_bytes(4096, 7);
    let files = vec![
        RemoteFile {
            id: "f-a".to_owned(),
            path: "a.bin".to_owned(),
            checksum: gcid_hex(&a_bytes),
            algo: "gcid",
            body: a_bytes.clone(),
            trashed: false,
        },
        RemoteFile {
            id: "f-b".to_owned(),
            path: "Sub/b.bin".to_owned(),
            checksum: sha256_hex(&b_bytes),
            algo: "sha256",
            body: b_bytes.clone(),
            trashed: false,
        },
        RemoteFile {
            id: "f-trash".to_owned(),
            path: "trash.bin".to_owned(),
            checksum: gcid_hex(&trash_bytes),
            algo: "gcid",
            body: trash_bytes,
            trashed: true,
        },
    ];
    let (api, base) = start_fake_api(&rt, files, vec!["f-b".to_owned()]);
    let plugin_src = dir.join("plugin-src");
    write_qjs_cloud_plugin(&plugin_src, &base);

    let (service, mut events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        plugin_config(dir.join("plugins")),
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    service.set_folder(&out).unwrap();

    // 未装插件时 cloud_plugins 为空，offload 明确拒绝
    assert!(service.cloud_plugins().is_empty());
    let pending = rt
        .block_on(service.add(
            Intake {
                url: Url::parse(MAGNET).unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: out.clone(),
            },
            10,
        ))
        .unwrap()
        .unwrap();
    assert!(service.offload(pending.id, CloudProvider::Plugin).is_err());

    // 安装纯 QuickJS 的 provides.cloud 插件
    install_demo_cloud(&rt, &service, &mut events, &plugin_src, &base);
    let options = service.cloud_plugins();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].plugin_id, "demo-cloud");
    assert!(options[0].ready);

    // 转交云离线并跑通全链路（含 f-b 首次 403 刷新直链、GCID + SHA-256 双算法校验、跳过回收站、cloud.cleanup）
    let task = service
        .offload_with_plugin(pending.id, "demo-cloud", None)
        .unwrap();
    let mut saw_remote = false;
    let mut saw_verifying = false;
    let status = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(ev) = events.recv().await {
                match ev {
                    Event::CloudProgress { id, progress } if id == task.id => match *progress {
                        CloudProgress::Remote { .. } => saw_remote = true,
                        CloudProgress::Verifying { .. } => saw_verifying = true,
                        _ => {}
                    },
                    Event::Ended { id, status, .. } if id == task.id => return status,
                    _ => {}
                }
            }
            panic!("事件通道关闭");
        })
        .await
        .expect("等待云离线完成超时")
    });
    assert_eq!(status, Status::Done);
    assert!(saw_remote, "应发出云端轮询进度事件");
    assert!(saw_verifying, "应发出摘要校验进度事件");

    let saved = service.task(task.id).unwrap();
    let Kind::Cloud(spec) = &saved.spec.kind else {
        panic!("预期 Cloud 任务");
    };
    assert_eq!(spec.provider, CloudProvider::Plugin);
    assert_eq!(spec.plugin.as_deref(), Some("demo-cloud"));
    let root = spec.root.as_ref().unwrap();
    assert_eq!(std::fs::read(root.join("a.bin")).unwrap(), a_bytes);
    assert_eq!(std::fs::read(root.join("Sub/b.bin")).unwrap(), b_bytes);
    assert!(!root.join("trash.bin").exists(), "回收站文件应自动跳过");

    let snap = api.lock().unwrap();
    assert_eq!(snap.submits, 1);
    assert_eq!(
        snap.links.get("f-b").copied(),
        Some(2),
        "f-b 403 后应自动刷新一次直链"
    );
    assert_eq!(snap.cleanups.len(), 1, "全部校验通过后应调用 cloud.cleanup");
    drop(snap);

    // 验证 ed2k 链接也能自动路由到通用 provides.cloud 插件完成云离线下载
    let ed2k_url = solen_app::intake::parse_ed2k_url(ED2K).unwrap();
    let ed2k_task = rt
        .block_on(service.add(
            Intake {
                url: ed2k_url,
                headers: Vec::new(),
                post_body: None,
                folder: out.clone(),
            },
            20,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(wait_ended(&rt, &mut events, ed2k_task.id), Status::Done);

    // 验证本地 .torrent 种子文件通过 offload_with_plugin 走锁外临时缓存 + torrent_base64 上传 + 自动清理缓存
    let torrent_path = dir.join("sample.torrent");
    let torrent_bytes =
        b"d4:infod6:lengthi4096e4:name8:demo.bin12:piece lengthi4096e6:pieces20:01234567890123456789ee";
    std::fs::write(&torrent_path, torrent_bytes).unwrap();
    let pending_torrent = rt
        .block_on(service.add(
            Intake {
                url: Url::from_file_path(&torrent_path).unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: out.clone(),
            },
            30,
        ))
        .unwrap()
        .unwrap();
    let torrent_task = service
        .offload_with_plugin(pending_torrent.id, "demo-cloud", None)
        .unwrap();
    // 移走原临时种子文件，验证私有缓存仍可确保 cloud.offload 成功上传
    let _ = std::fs::remove_file(&torrent_path);
    assert_eq!(wait_ended(&rt, &mut events, torrent_task.id), Status::Done);
    assert!(
        api.lock().unwrap().last_torrent_b64.is_some(),
        ".torrent 云离线提交必须上传 torrent_base64"
    );

    // 验证摘要校验不匹配时拒绝标为完成并返回明确的校验失败
    api.lock().unwrap().files[0].checksum = "0".repeat(40);
    let bad_magnet = "magnet:?xt=urn:btih:fedcba9876543210fedcba9876543210fedcba98&dn=BadChecksum";
    let bad_pending = rt
        .block_on(service.add(
            Intake {
                url: Url::parse(bad_magnet).unwrap(),
                headers: Vec::new(),
                post_body: None,
                folder: out.clone(),
            },
            40,
        ))
        .unwrap()
        .unwrap();
    let bad_task = service
        .offload_with_plugin(bad_pending.id, "demo-cloud", None)
        .unwrap();
    let bad_status = wait_ended(&rt, &mut events, bad_task.id);
    assert!(
        matches!(bad_status, Status::Failed(_)),
        "摘要不匹配必须失败而非完成，实得 {bad_status:?}"
    );
}

#[test]
fn legacy_pikpak_tasks_migrate_zero_loss_zero_credential_leak_and_resume_without_redownload() {
    let rt = Runtime::new().unwrap();
    let dir = test_dir("legacy-migration");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let db_path = dir.join("tasks.sqlite");

    let a_bytes = body_bytes(32 * 1024, 3);
    let b_bytes = body_bytes(64 * 1024, 9);
    let a_gcid = gcid_hex(&a_bytes);
    let b_gcid = gcid_hex(&b_bytes);

    let files = vec![
        RemoteFile {
            id: "f-a".to_owned(),
            path: "a.bin".to_owned(),
            checksum: a_gcid.clone(),
            algo: "gcid",
            body: a_bytes.clone(),
            trashed: false,
        },
        RemoteFile {
            id: "f-b".to_owned(),
            path: "Sub/b.bin".to_owned(),
            checksum: b_gcid.clone(),
            algo: "gcid",
            body: b_bytes.clone(),
            trashed: false,
        },
    ];
    let (api, base) = start_fake_api(&rt, files, Vec::new());
    let plugin_src = dir.join("plugin-src");
    write_qjs_cloud_plugin(&plugin_src, &base);

    // 先建库落盘，再直接写入模拟升级前遗留的 PikPak 旧凭据与三类旧任务（A 已完成 / B 已提交轮询中 / C 部分文件已取回）
    {
        let store = Store::open(&db_path).unwrap();
        drop(store);
    }
    let done_root = out.join("LegacyDone");
    std::fs::create_dir_all(&done_root).unwrap();
    std::fs::write(done_root.join("a.bin"), &a_bytes).unwrap();

    let partial_root = out.join("LegacyPartial");
    std::fs::create_dir_all(&partial_root).unwrap();
    std::fs::write(partial_root.join("a.bin"), &a_bytes).unwrap();
    let partial_work = out.join(".LegacyPartial.hsdl");
    let sentinel_dir = partial_work.join("1");
    std::fs::create_dir_all(&sentinel_dir).unwrap();
    let legacy_digest = sha256_hex(format!("pikpak:f-b:{b_gcid}").as_bytes());
    std::fs::write(
        sentinel_dir.join("job.json"),
        serde_json::to_vec(&json!({ "identity_digest": legacy_digest })).unwrap(),
    )
    .unwrap();
    std::fs::write(
        sentinel_dir.join("sentinel.part"),
        b"keep-my-partial-progress",
    )
    .unwrap();

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO cloud_account (provider, user_id, device_id, refresh_token, access_token, access_expires_at)
         VALUES ('pikpak', 'legacy-user-42', 'legacy-dev-1', 'SECRET_REFRESH_TOKEN', 'SECRET_ACCESS_TOKEN', 9999999999)",
        [],
    )
    .unwrap();
    // 任务 A：已完成历史 PikPak 任务
    let done_work = out.join(".LegacyDone.hsdl");
    conn.execute(
        "INSERT INTO task (id, title, url, headers, status, created_at, finished_at, kind, work_dir, cloud_provider, cloud_plugin, cloud_user, cloud_job, cloud_folder, cloud_root, bytes)
         VALUES (101, 'LegacyDone', ?1, '[]', 'done', 100, 200, 'cloud', ?2, 'pikpak', NULL, 'legacy-user-42', 'LEGACY_DONE_JOB', ?3, ?4, ?5)",
        rusqlite::params![
            MAGNET,
            done_work.to_str().unwrap(),
            out.to_str().unwrap(),
            done_root.to_str().unwrap(),
            a_bytes.len() as i64
        ],
    )
    .unwrap();
    // 任务 B：已提交云端轮询中历史 PikPak 任务
    conn.execute(
        "INSERT INTO task (id, title, url, headers, status, created_at, kind, cloud_provider, cloud_plugin, cloud_user, cloud_job, cloud_folder)
         VALUES (102, 'LegacyRemote', ?1, '[]', 'paused', 101, 'cloud', 'pikpak', NULL, 'legacy-user-42', 'LEGACY_JOB_B', ?2)",
        rusqlite::params![MAGNET, out.to_str().unwrap()],
    )
    .unwrap();
    // 任务 C：部分分片已取回本地历史 PikPak 任务（文件 0 已完成，文件 1 待取回）
    conn.execute(
        "INSERT INTO task (id, title, url, headers, status, created_at, kind, work_dir, cloud_provider, cloud_plugin, cloud_user, cloud_job, cloud_folder, cloud_root)
         VALUES (103, 'LegacyPartial', ?1, '[]', 'paused', 102, 'cloud', ?2, 'pikpak', NULL, 'legacy-user-42', 'LEGACY_JOB_C', ?3, ?4)",
        rusqlite::params![
            MAGNET,
            partial_work.to_str().unwrap(),
            out.to_str().unwrap(),
            partial_root.to_str().unwrap()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cloud_file (task_id, seq, file_id, path, size, checksum_algo, gcid, fetched, done, skipped)
         VALUES (103, 0, 'f-a', 'a.bin', ?1, 'gcid', ?2, 1, 1, 0),
                (103, 1, 'f-b', 'Sub/b.bin', ?3, 'gcid', ?4, 0, 0, 0)",
        rusqlite::params![a_bytes.len() as i64, a_gcid, b_bytes.len() as i64, b_gcid],
    )
    .unwrap();
    drop(conn);

    // 模拟升级备份 tasks.sqlite.bak-v44 中同样留有旧 PikPak 凭据，验证清除动作同步擦除备份文件
    let bak_path = dir.join("tasks.sqlite.bak-v44");
    std::fs::copy(&db_path, &bak_path).unwrap();

    // 重新打开服务验证零数据丢失、零凭据自动移交与清晰引导
    let (service, mut events) = Service::new(
        Store::open(&db_path).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        plugin_config(dir.join("plugins")),
    )
    .unwrap();
    service.set_proxy(&Proxy::Direct).unwrap();
    service.set_folder(&out).unwrap();

    // 凭据红线：绝不自动读取旧 PikPak 账号
    assert_eq!(service.pikpak_user().unwrap(), None);
    assert!(service.has_legacy_pikpak_credentials().unwrap());

    // 三类旧任务 100% 保留
    assert_eq!(service.task(TaskId(101)).unwrap().status, Status::Done);
    assert_eq!(std::fs::read(done_root.join("a.bin")).unwrap(), a_bytes);
    assert!(service.task(TaskId(102)).is_ok());
    assert!(service.task(TaskId(103)).is_ok());

    // 未绑定插件时尝试恢复旧任务 B 与 C：报清晰书面引导，且不删任务 C 任何本地分片
    service.resume(TaskId(102)).unwrap();
    let s102 = wait_ended(&rt, &mut events, TaskId(102));
    match s102 {
        Status::Failed(f) => {
            assert_eq!(f.kind, FailureKind::CloudLogin);
            assert!(f.message.contains("云离线插件"));
            assert!(!f.message.contains("SECRET_ACCESS_TOKEN"));
        }
        other => panic!("预期未绑定插件返回 CloudLogin 引导，实得 {other:?}"),
    }
    service.resume(TaskId(103)).unwrap();
    let s103 = wait_ended(&rt, &mut events, TaskId(103));
    assert!(matches!(s103, Status::Failed(ref f) if f.kind == FailureKind::CloudLogin));
    assert!(
        sentinel_dir.join("sentinel.part").is_file(),
        "未绑定插件失败时严禁删除已有本地分片"
    );
    assert!(partial_root.join("a.bin").is_file());

    // 用户主动彻底清除历史旧凭据（主库与 .bak-v44 升级备份均须彻底清空）
    assert!(service.clear_legacy_pikpak_credentials().unwrap());
    assert!(!service.has_legacy_pikpak_credentials().unwrap());
    {
        let bak_conn = rusqlite::Connection::open(&bak_path).unwrap();
        let remaining: i64 = bak_conn
            .query_row(
                "SELECT COUNT(*) FROM cloud_account WHERE provider = 'pikpak'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "升级备份中的历史 PikPak 明文凭据必须同步清除");
    }

    // 安装通用 provides.cloud 插件并显式绑定旧任务 B 与 C，无缝续传完成
    install_demo_cloud(&rt, &service, &mut events, &plugin_src, &base);

    // 验证旧任务 C 若误绑到找不到 f-b（gone）的账号/插件时，必须硬失败且绝不删光已有本地分片 sentinel.part！
    let saved_files = api.lock().unwrap().files.clone();
    api.lock().unwrap().files.retain(|f| f.id != "f-b");
    service
        .bind_cloud_plugin(TaskId(103), "demo-cloud", None)
        .unwrap();
    service.resume(TaskId(103)).unwrap();
    let mismatch_status = wait_ended(&rt, &mut events, TaskId(103));
    assert!(
        matches!(mismatch_status, Status::Failed(ref f) if f.kind == FailureKind::CloudLogin),
        "旧任务已下分片遇到云端 gone 必须按账号/插件不匹配失败而非清空分片，实得 {mismatch_status:?}"
    );
    assert!(
        sentinel_dir.join("sentinel.part").is_file(),
        "误绑账号/插件触发 gone 时严禁清空本地已下载分片目录"
    );
    api.lock().unwrap().files = saved_files;

    service
        .bind_cloud_plugin(TaskId(102), "demo-cloud", None)
        .unwrap();
    service.resume(TaskId(102)).unwrap();
    assert_eq!(wait_ended(&rt, &mut events, TaskId(102)), Status::Done);
    // 任务 B 原已有 LEGACY_JOB_B，绝不重复提交 cloud.offload！
    assert_eq!(
        api.lock().unwrap().submits,
        0,
        "已提交云端轮询中的历史任务续传不得重复提交 cloud.offload"
    );

    // 清掉下载计数后恢复任务 C：应跳过已完成的 a.bin，只取回未完成的 b.bin 并通过 GCID 校验
    api.lock().unwrap().download_hits.clear();
    let _ = std::fs::remove_file(sentinel_dir.join("sentinel.part"));
    let _ = std::fs::remove_file(sentinel_dir.join("job.json"));
    service
        .bind_cloud_plugin(TaskId(103), "demo-cloud", None)
        .unwrap();
    service.resume(TaskId(103)).unwrap();
    assert_eq!(wait_ended(&rt, &mut events, TaskId(103)), Status::Done);
    assert_eq!(std::fs::read(partial_root.join("a.bin")).unwrap(), a_bytes);
    assert_eq!(
        std::fs::read(partial_root.join("Sub/b.bin")).unwrap(),
        b_bytes
    );
    let hits = api.lock().unwrap().download_hits.clone();
    assert_eq!(
        hits.get("f-a").copied().unwrap_or(0),
        0,
        "已完成文件 a.bin 绝不重复下载"
    );
    assert!(
        hits.get("f-b").copied().unwrap_or(0) >= 1,
        "未完成文件 b.bin 正常拉取完成"
    );
}

#[test]
fn mcp_create_download_is_idempotent_by_key_and_normalized_url() {
    let rt = Runtime::new().unwrap();
    let dir = test_dir("mcp-idempotent");
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();

    let (service, _events) = Service::new(
        Store::open(&dir.join("tasks.sqlite")).unwrap(),
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap();
    service.set_folder(&out).unwrap();

    // 首次创建（paused = true，保持在途状态便于稳定查重）
    let first = rt
        .block_on(service.mcp_create_download(
            "https://example.test:443/archive/pkg.zip#section1".to_owned(),
            Some(out.clone()),
            None,
            Some("req-idem-001".to_owned()),
            true,
        ))
        .unwrap()
        .unwrap();
    assert!(!first.deduplicated);

    // 1. 相同 idempotency_key 重试直接返回原任务
    let second = rt
        .block_on(service.mcp_create_download(
            "https://example.test/archive/pkg.zip".to_owned(),
            Some(out.clone()),
            None,
            Some("req-idem-001".to_owned()),
            true,
        ))
        .unwrap()
        .unwrap();
    assert!(second.deduplicated);
    assert_eq!(second.deduplication_reason, Some("idempotency_key"));
    assert_eq!(second.task.id, first.task.id);

    // 1b. 相同 idempotency_key 传入不同下载链接必须明确报错拦截，且数据库中不得存放明文带参 URL
    let conflict = rt
        .block_on(service.mcp_create_download(
            "https://example.test/archive/other-pkg.zip?token=TOP_SECRET_123".to_owned(),
            Some(out.clone()),
            None,
            Some("req-idem-001".to_owned()),
            true,
        ))
        .unwrap();
    assert!(conflict.is_err(), "相同幂等键对应不同 URL 必须被拒绝");

    // 2. 更换 key（或省略 key）但归一化 URL 相同，命中在途任务防重下
    let third = rt
        .block_on(service.mcp_create_download(
            "https://example.test/archive/pkg.zip#other".to_owned(),
            Some(out.clone()),
            None,
            Some("req-idem-002".to_owned()),
            true,
        ))
        .unwrap()
        .unwrap();
    assert!(third.deduplicated);
    assert_eq!(third.deduplication_reason, Some("in_flight_url"));
    assert_eq!(third.task.id, first.task.id);

    assert_eq!(service.tasks().unwrap().len(), 1);

    // 3. 验证 MCP 建单安全边界（危险域名/IP、非允许协议、超长幂等键、相对路径与越界/符号链接目录）
    for bad_url in [
        "ftp://example.test/a.bin",
        "http://127.0.0.1:8080/a.bin",
        "http://[::1]/a.bin",
        "http://[fe80::1]/a.bin",
        "http://[::ffff:169.254.169.254]/latest",
        "http://169.254.169.254.nip.io/latest",
        "http://metadata.google.internal/v1",
        "http://db.internal/dump",
        "http://192.168.1.25/nas.iso",
        "http://10.0.0.8/private.zip",
        "http://[64:ff9b::c0a8:0101]/nat64.zip",
    ] {
        assert!(
            rt.block_on(service.mcp_create_download(bad_url.to_owned(), None, None, None, true,))
                .unwrap()
                .is_err(),
            "MCP 必须拒绝危险 URL：{bad_url}"
        );
    }
    assert!(
        rt.block_on(service.mcp_create_download(
            "https://example.test/ok.zip".to_owned(),
            None,
            None,
            Some("k".repeat(129)),
            true,
        ))
        .unwrap()
        .is_err(),
        "超长 idempotency_key 必须被拒绝"
    );
    for bad_folder in [
        PathBuf::from("relative/sub"),
        out.join("../escape"),
        dir.join("outside"),
    ] {
        assert!(
            rt.block_on(service.mcp_create_download(
                "https://example.test/ok2.zip".to_owned(),
                Some(bad_folder.clone()),
                None,
                None,
                true,
            ))
            .unwrap()
            .is_err(),
            "MCP 必须拒绝非法保存目录：{}",
            bad_folder.display()
        );
    }
    #[cfg(unix)]
    {
        let dangling = out.join("dangling-sub");
        std::os::unix::fs::symlink(dir.join("outside/nonexistent"), &dangling).unwrap();
        assert!(
            rt.block_on(service.mcp_create_download(
                "https://example.test/ok3.zip".to_owned(),
                Some(PathBuf::from(format!("{}/", dangling.display()))),
                None,
                None,
                true,
            ))
            .unwrap()
            .is_err(),
            "MCP 必须拒绝带尾斜杠的悬空符号链接目录"
        );
    }

    // 4. 验证 MCP 设置项（含 mcp_allow_lan 与 mcp_storage_grants）持久化往返及局域网开关放行语义
    service.set_mcp_enabled(true).unwrap();
    service.set_mcp_allow_query(true).unwrap();
    service.set_mcp_allow_search(true).unwrap();
    service.set_mcp_allow_create(true).unwrap();
    service.set_mcp_allow_lan(true).unwrap();
    service
        .set_mcp_storage_grants(vec!["demo-storage:acc1".to_owned()])
        .unwrap();
    let mcp_port = std::num::NonZeroU16::new(27688).unwrap();
    service.set_mcp_port(mcp_port).unwrap();
    let cfg = service.settings().unwrap();
    assert!(cfg.mcp_enabled);
    assert!(cfg.mcp_allow_query);
    assert!(cfg.mcp_allow_search);
    assert!(cfg.mcp_allow_create);
    assert!(cfg.mcp_allow_lan);
    assert_eq!(cfg.mcp_storage_grants, vec!["demo-storage:acc1".to_owned()]);
    assert_eq!(cfg.mcp_port, mcp_port);

    // 开启 mcp_allow_lan 后允许私有局域网 IP，但回环与云元数据仍永久阻断
    let lan_ok = rt
        .block_on(service.mcp_create_download(
            "http://192.168.1.25/nas.iso".to_owned(),
            Some(out.clone()),
            None,
            Some("req-lan-001".to_owned()),
            true,
        ))
        .unwrap()
        .unwrap();
    assert!(!lan_ok.deduplicated);
    for still_blocked in [
        "http://127.0.0.1:8080/a.bin",
        "http://169.254.169.254/latest/meta-data/",
    ] {
        assert!(
            rt.block_on(service.mcp_create_download(
                still_blocked.to_owned(),
                None,
                None,
                None,
                true,
            ))
            .unwrap()
            .is_err(),
            "即使开启 mcp_allow_lan，回环与云元数据仍须永久阻断：{still_blocked}"
        );
    }
}
