//! 协议第 2 版双复验来源端到端集成测试（覆盖 `plugin-ui.md` 7.1 第 1–3 条与 7.2 节）：
//! 1. 类 TDLib 有状态 `scope: "account"` 多路复用插件：排他文件锁（`flock`）跨代际零重叠、扫码串行 `poll` ->
//!    两步验证 `password`（保留首尾空格与错误重试）、单飞登录合并唤醒、两步身份核对（`WebGone` / `WebChanged`）、
//!    同进程全双工并发下载与单条 `op: "cancel"` 隔离、`op: "control"` 动态调速与切代理、5 步 `logout` 及存储零敏感残留。
//! 2. `github-releases` 第二复验来源插件：`send: []` 登录方式无副作用切换、`browse` 多控件筛选与同插件 URL 账号继承
//!    （跨域名剥离）、显式无音视频轨单文件通用归档资产下载、`verified/` 同句柄防软硬链接/篡改大小核验、以及 `OutputTaken`
//!    与 `AutoNumber` 零重下恢复。

use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::{get, post};
use hs_m3u8_core::{Proxy, Url};
use solen_app::plugin::{Bundle, Bundled};
use solen_app::{
    Accept, AccountWaitTarget, Ask, DuplicatePolicy, Event, Events, FailureKind, GitHub,
    InstallFrom, Offer, PluginAccountState, PluginConfig, PluginFlowPhase, PluginState, Service,
    Stage, Status, Store, TaskId, TorrentNetwork,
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
    let dir = std::env::temp_dir().join(format!(
        "solen-app-plugins-v2-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn wait_plugin_ready(rt: &Runtime, service: &Service, events: &mut Events, id: &str) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(info) = service.plugins().into_iter().find(|p| p.id == id) {
                    match info.state {
                        PluginState::Ready => return,
                        PluginState::Installing(_) | PluginState::Updating(_) => {}
                        other => panic!("插件 {id} 安装失败：{other:?}"),
                    }
                }
                if events.recv().await.is_none() {
                    panic!("事件通道已关闭");
                }
            }
        })
        .await
        .expect("等待插件就绪超时");
    });
}

fn open_service_and_install(
    rt: &Runtime,
    dir: &Path,
    index_url: &str,
    plugins: Vec<(&str, PathBuf)>,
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
            index: Url::parse(index_url).unwrap(),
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
    for (id, path) in plugins {
        let inspection = rt
            .block_on(service.inspect_plugin(InstallFrom::Local(path.clone())))
            .unwrap()
            .unwrap();
        service
            .install_plugin(
                id,
                InstallFrom::Local(path),
                Accept {
                    permissions: inspection.permissions,
                    sites: BTreeMap::new(),
                },
            )
            .unwrap();
        wait_plugin_ready(rt, &service, &mut events, id);
    }
    (service, events)
}

async fn wait_task_waiting_account(service: &Service, events: &mut Events, id: TaskId) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(task) = service.task(id)
                && task.status == Status::Waiting(Ask::AccountRequired)
                && matches!(
                    service.stage(id),
                    Ok(Some(Stage::Asking(Offer::AccountRequired(_))))
                )
            {
                return;
            }
            if events.recv().await.is_none() {
                panic!("事件通道已关闭");
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待任务 {id:?} 进入 AccountRequired 超时"));
}

async fn wait_task_terminal(service: &Service, events: &mut Events, id: TaskId) -> Status {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(task) = service.task(id)
                && matches!(
                    task.status,
                    Status::Done | Status::Failed(_) | Status::Paused
                )
            {
                return task.status;
            }
            match events.recv().await {
                Some(Event::Ended {
                    id: at, unsaved, ..
                }) if at == id => {
                    assert!(unsaved.is_none(), "状态未落库：{unsaved:?}");
                }
                Some(_) => {}
                None => panic!("事件通道已关闭"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待任务 {id:?} 结束超时"))
}

#[test]
fn stateful_multiplex_plugin_flock_qr_2fa_recovery_concurrency_cancel_control_and_logout() {
    let dir = test_dir("td-stateful");
    let out_dir = dir.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    #[derive(Default)]
    struct MockTdServer {
        qr_scanned: AtomicBool,
        acc2_expired: AtomicBool,
        tamper_mode: Mutex<String>,
        observed_controls: Mutex<Vec<serde_json::Value>>,
        slow_a_started: AtomicBool,
        stuck_a_started: AtomicBool,
        survivor_b_started: AtomicBool,
    }
    let mock = Arc::new(MockTdServer::default());
    let media_payload_1 = vec![0x41u8; 48 * 1024];
    let media_payload_2 = vec![0x42u8; 64 * 1024];
    let slow_payload = vec![0x5Au8; 96 * 1024];

    let base = {
        let m_qr = mock.clone();
        let m_state = mock.clone();
        let m_ctrl = mock.clone();
        let m_slow = mock.clone();
        let m_stuck = mock.clone();
        let m_surv = mock.clone();
        let p1 = media_payload_1.clone();
        let p2 = media_payload_2.clone();
        let pslow = slow_payload.clone();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/index-v2.json",
                    get(|| async {
                        r#"{"version":2,"repository":"solen-app/plugins","generated_at":1,"plugins":[]}"#
                    }),
                )
                .route(
                    "/qr_status",
                    get(move || {
                        let scanned = m_qr.qr_scanned.load(Ordering::SeqCst);
                        async move { serde_json::json!({ "scanned": scanned }).to_string() }
                    }),
                )
                .route(
                    "/meta",
                    get(move |Query(q): Query<BTreeMap<String, String>>| {
                        let item = q.get("item").cloned().unwrap_or_default();
                        let acc = q.get("acc").cloned().unwrap_or_default();
                        let expired = m_state.acc2_expired.load(Ordering::SeqCst);
                        let tamper = m_state.tamper_mode.lock().unwrap().clone();
                        async move {
                            if acc == "acc-2" && expired {
                                return (
                                    StatusCode::UNAUTHORIZED,
                                    serde_json::json!({ "expired": true }).to_string(),
                                );
                            }
                            let mut vid = format!("vid-{item}");
                            let mut source = "TdChannel".to_owned();
                            let mut size = match item.as_str() {
                                "2" => 64 * 1024u64,
                                "slow_a" | "slow_b" | "stuck_a" | "survivor_b" => 96 * 1024u64,
                                _ => 48 * 1024u64,
                            };
                            if item == "acc2-gone" && tamper == "gone" {
                                vid = "vid-hijacked".to_owned();
                            } else if item == "acc2-src" && tamper == "source" {
                                source = "OtherExtractor".to_owned();
                            } else if item == "acc2-size" && tamper == "size" {
                                size += 1024;
                            }
                            (
                                StatusCode::OK,
                                serde_json::json!({
                                    "source": source,
                                    "id": vid,
                                    "title": format!("Msg-{item}"),
                                    "size": size,
                                })
                                .to_string(),
                            )
                        }
                    }),
                )
                .route(
                    "/control_log",
                    post(move |body: String| {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                            m_ctrl.observed_controls.lock().unwrap().push(v);
                        }
                        async { StatusCode::OK }
                    }),
                )
                .route(
                    "/blob/1",
                    get(move || {
                        let b = p1.clone();
                        async move { b }
                    }),
                )
                .route(
                    "/blob/2",
                    get(move || {
                        let b = p2.clone();
                        async move { b }
                    }),
                )
                .route(
                    "/blob/slow_a",
                    get({
                        let ps = pslow.clone();
                        move || {
                            m_slow.slow_a_started.store(true, Ordering::SeqCst);
                            let b = ps.clone();
                            async move { b }
                        }
                    }),
                )
                .route(
                    "/blob/slow_b",
                    get({
                        let ps = pslow.clone();
                        move || {
                            let b = ps.clone();
                            async move { b }
                        }
                    }),
                )
                .route(
                    "/blob/stuck_a",
                    get({
                        let ps = pslow.clone();
                        move || {
                            m_stuck.stuck_a_started.store(true, Ordering::SeqCst);
                            let b = ps.clone();
                            async move { b }
                        }
                    }),
                )
                .route(
                    "/blob/survivor_b",
                    get({
                        let ps = pslow;
                        move || {
                            m_surv.survivor_b_started.store(true, Ordering::SeqCst);
                            let b = ps.clone();
                            async move { b }
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}")
        })
    };

    let pdir = dir.join("src-td-mock");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "td-media",
            "name": "即时消息视频",
            "name_i18n": { "zh-Hant": "即時訊息影片", "en": "Messenger Video" },
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "download", "login", "logout", "browse", "cleanup"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["tdmock.test"] }],
            "settings": [
                { "key": "save_note", "title": "附注", "type": "bool", "default": false }
            ],
            "ui": {
                "version": 1,
                "entries": [
                    { "key": "saved", "op": "browse", "label": "收藏夹", "label_i18n": { "en": "Saved" } }
                ]
            },
            "session": { "mode": "multiplex", "scope": "account" }
        })
        .to_string(),
    )
    .unwrap();

    let py_code = format!(
        r#"from __future__ import annotations
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from solen_plugin import Plugin, fail

try:
    import fcntl
except ImportError:
    fcntl = None

BASE = "{base}"
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
_lock_fh = None
_saved_data_dir: Path | None = None
_flows: dict[str, dict[str, object]] = {{}}


@plugin.on_hello
def on_hello(ctx):
    global _lock_fh, _saved_data_dir
    role = ctx.session_role
    data_dir = Path(ctx.data_dir)
    _saved_data_dir = data_dir
    if role in ("login", "account"):
        data_dir.mkdir(parents=True, exist_ok=True)
        lock_path = data_dir / "td.binlog.lock"
        fh = open(lock_path, "a+", encoding="utf-8")
        if fcntl is not None:
            try:
                fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                fail("broken", f"排他会话锁冲突（旧进程未退净即拉起新进程）：{{exc}}")
        _lock_fh = fh
        if role == "account":
            marker = data_dir / "session.bin"
            if not marker.exists():
                fail("account_required", "本地会话文件不存在", reason="expired")
    return None


@plugin.on_control
def on_control(update):
    payload = json.dumps({{
        "proxy": update.proxy,
        "global_limit": update.speed_limit,
    }}).encode("utf-8")
    req = urllib.request.Request(f"{{BASE}}/control_log", data=payload, method="POST")
    try:
        urllib.request.urlopen(req, timeout=2).read()
    except Exception:
        pass


@plugin.on_shutdown
def on_shutdown():
    global _lock_fh
    if _lock_fh is not None:
        if _saved_data_dir is not None:
            try:
                (_saved_data_dir / "clean_shutdown.marker").write_text("ok", encoding="utf-8")
            except Exception:
                pass
        if fcntl is not None:
            try:
                fcntl.flock(_lock_fh.fileno(), fcntl.LOCK_UN)
            except Exception:
                pass
        try:
            _lock_fh.close()
        except Exception:
            pass
        _lock_fh = None


@plugin.on("login")
def on_login(ctx, req):
    sys.stderr.write("SECRET_LOGIN_STDERR_9900\n")
    sys.stderr.flush()
    flow = str(req["flow"])
    ev = str(req["event"])
    if ev == "cancel":
        _flows.pop(flow, None)
        return {{"cancelled": True}}
    if ev == "open":
        _flows[flow] = {{"rev": 1, "mode": "qr"}}
        # 写入一个临时旧缓存文件，后续用于验证同账号重登清理非 staging 缓存
        cdir = Path(ctx.cache_dir)
        cdir.mkdir(parents=True, exist_ok=True)
        (cdir / "ephemeral_cache.tmp").write_text("temp", encoding="utf-8")
        return {{"view": {{
            "rev": 1,
            "title": "扫码登录",
            "title_i18n": {{"en": "QR Sign-In"}},
            "blocks": [
                {{"type": "note", "text": "请使用手机客户端扫码确认"}},
                {{
                    "type": "qr",
                    "payload": "https://auth.tdmock.test/v2/qr?token=SECRET_QR_TOKEN_7788_MULTI_BLOCK_URL",
                    "expires_in": 60,
                    "poll_ms": 1000,
                }}
            ],
            "actions": [
                {{"id": "manual", "label": "直接输入账号", "send": []}}
            ]
        }}}}
    st = _flows.get(flow)
    if st is None:
        fail("other", "未知 flow")
    if ev == "poll":
        raw = urllib.request.urlopen(f"{{BASE}}/qr_status", timeout=3).read()
        scanned = json.loads(raw.decode("utf-8")).get("scanned", False)
        if not scanned:
            return {{"pending": True}}
        st["rev"] = 2
        st["mode"] = "2fa"
        return {{"view": {{
            "rev": 2,
            "title": "两步验证",
            "blocks": [
                {{"type": "note", "text": "已扫码，请输入两步验证密码（首尾空格受保护）"}},
                {{"type": "form", "fields": [
                    {{"key": "who", "type": "text", "label": "账号标识", "value": "acc-1", "required": True}},
                    {{"key": "pw", "type": "password", "label": "两步验证密码", "required": True}},
                ]}}
            ],
            "actions": [{{"id": "verify", "label": "验证", "send": ["who", "pw"]}}]
        }}}}
    if ev == "submit":
        act = str(req.get("action") or "")
        vals = req.get("values") or {{}}
        if act == "manual":
            rev = int(st["rev"]) + 1
            st["rev"] = rev
            return {{"view": {{
                "rev": rev,
                "title": "账号口令登录",
                "blocks": [
                    {{"type": "form", "fields": [
                        {{"key": "who", "type": "text", "label": "账号标识", "value": "acc-2", "required": True}},
                        {{"key": "pw", "type": "password", "label": "两步验证密码", "required": True}},
                    ]}}
                ],
                "actions": [{{"id": "verify", "label": "登录", "send": ["who", "pw"]}}]
            }}}}
        pw = vals.get("pw")
        who = str(vals.get("who") or "acc-1")
        if pw != "  S3cret Pass!  ":
            rev = int(st["rev"]) + 1
            st["rev"] = rev
            return {{"view": {{
                "rev": rev,
                "title": "两步验证",
                "blocks": [
                    {{"type": "note", "tone": "error", "text": "密码错误，请重新输入"}},
                    {{"type": "form", "fields": [
                        {{"key": "who", "type": "text", "label": "账号标识", "value": who, "required": True}},
                        {{"key": "pw", "type": "password", "label": "两步验证密码", "required": True}},
                    ]}}
                ],
                "actions": [{{"id": "verify", "label": "验证", "send": ["who", "pw"]}}]
            }}}}
        ddir = Path(ctx.data_dir)
        ddir.mkdir(parents=True, exist_ok=True)
        (ddir / "session.bin").write_text(f"TD_SECRET_SESSION_BIN:{{who}}", encoding="utf-8")
        _flows.pop(flow, None)
        return {{"account": {{
            "id": who,
            "name": f"演示 {{who}}",
            "handle": f"@{{who}}",
            "detail": "云端正常",
        }}}}
    fail("unsupported", ev)


@plugin.on("logout")
def on_logout(_ctx, _req):
    return {{}}


@plugin.on("cleanup")
def on_cleanup(_ctx, _req):
    return {{}}


@plugin.on("browse")
def on_browse(_ctx, _req):
    return {{"cancelled": True}}


@plugin.on("resolve")
def on_resolve(_ctx, req):
    url = str(req["url"])
    acc = req.get("account_id")
    parsed = urllib.parse.urlsplit(url)
    item = parsed.path.strip("/").split("/")[-1]
    if not acc:
        fail("account_required", "需要登录账号后访问受限频道", reason="missing")
    if item == "forbidden_item" and acc == "acc-1":
        fail("account_required", "当前账号未加入该私有群组", reason="forbidden", account_id=acc)
    try:
        q = urllib.parse.urlencode({{"item": item, "acc": acc}})
        raw = urllib.request.urlopen(f"{{BASE}}/meta?{{q}}", timeout=3).read()
    except urllib.error.HTTPError as exc:
        if exc.code == 401:
            fail("account_required", "会话已失效，请重新登录", reason="expired", account_id=acc)
        raise
    meta = json.loads(raw.decode("utf-8"))
    if "stuck_a" in item:
        blob = "stuck_a"
    elif "survivor_b" in item:
        blob = "survivor_b"
    elif "slow_a" in item:
        blob = "slow_a"
    elif "slow_b" in item:
        blob = "slow_b"
    elif item == "2":
        blob = "2"
    else:
        blob = "1"
    return {{"media": {{
        "source": meta["source"],
        "id": meta["id"],
        "title": meta["title"],
        "formats": [{{
            "id": "orig",
            "url": f"{{BASE}}/blob/{{blob}}",
            "protocol": "http",
            "ext": "mp4",
            "video": "avc1",
            "audio": "mp4a",
            "size": {{"bytes": meta["size"], "exact": True}},
            "download": "plugin",
        }}]
    }}}}


@plugin.on("download")
def on_download(ctx, req):
    url = str(req["url"])
    acc = req.get("account_id")
    if not acc:
        fail("account_required", "下载缺少账号", reason="missing")
    dest_dir = Path(str(req["dir"]))
    dest_dir.mkdir(parents=True, exist_ok=True)
    out_file = dest_dir / str(req["name"])
    part_file = dest_dir / (str(req["name"]) + ".part")
    if "stuck_a" in url:
        blob = "stuck_a"
        # 模拟底层 C 库取消回调死锁超过 5 秒控制确认上限，触发宿主两阶段升级强杀进程组
        ctx.on_cancel(lambda: time.sleep(8.0))
    elif "survivor_b" in url:
        blob = "survivor_b"
    elif "slow_a" in url:
        blob = "slow_a"
    elif "slow_b" in url:
        blob = "slow_b"
    elif url.endswith("/2"):
        blob = "2"
    else:
        blob = "1"
    data = urllib.request.urlopen(f"{{BASE}}/blob/{{blob}}", timeout=5).read()
    is_slow_a = blob in ("slow_a", "stuck_a")
    is_slow_b = blob in ("slow_b", "survivor_b")
    written = part_file.stat().st_size if part_file.exists() else 0
    chunk = 8192
    mode = "ab" if written > 0 else "wb"
    with open(part_file, mode) as fh:
        while written < len(data):
            ctx.check_cancelled()
            piece = data[written:written + chunk]
            fh.write(piece)
            fh.flush()
            written += len(piece)
            ctx.throttle(len(piece))
            ctx.progress(written, len(data))
            if is_slow_a:
                for _ in range(25):
                    ctx.check_cancelled()
                    time.sleep(0.05)
            elif is_slow_b:
                time.sleep(0.04)
    part_file.replace(out_file)
    return {{}}


if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(pdir.join("main.py"), py_code).unwrap();

    let (service, mut events) = open_service_and_install(
        &rt,
        &dir,
        &format!("{base}/index-v2.json"),
        vec![("td-media", pdir.clone())],
    );

    // 1. 粘贴两条未登录受限消息 -> 均停在 Ask::AccountRequired(AnyAccount)
    let lines = rt
        .block_on(service.paste(
            "https://tdmock.test/msg/1\nhttps://tdmock.test/msg/2",
            &out_dir,
            1000,
        ))
        .unwrap();
    let t1 = lines[0].as_ref().unwrap().id;
    let t2 = lines[1].as_ref().unwrap().id;
    rt.block_on(wait_task_waiting_account(&service, &mut events, t1));
    rt.block_on(wait_task_waiting_account(&service, &mut events, t2));
    assert_eq!(
        service.count_other_tasks_waiting_for_account(
            "td-media",
            &AccountWaitTarget::AnyAccount,
            Some(t1)
        ),
        1
    );

    // 2. 从任务舞台打开单飞 login（from_plugin_detail = false）；再以 from_plugin_detail = true 打开确认挂载同一 flow
    let mut login_rx = service.open_plugin_login("td-media", false).unwrap();
    let login_rx_dup = service.open_plugin_login("td-media", true).unwrap();
    let flow_id = rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &login_rx.borrow().phase {
                assert_eq!(view.rev, 1);
                break login_rx.borrow().flow_id.clone();
            }
            login_rx.changed().await.unwrap();
        }
    });
    assert_eq!(login_rx_dup.borrow().flow_id, flow_id);

    // 3. 模拟手机扫码完成 -> 宿主串行 poll 自动推进到 rev == 2 两步验证
    mock.qr_scanned.store(true, Ordering::SeqCst);
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let PluginFlowPhase::Showing { view, .. } = &login_rx.borrow().phase
                    && view.rev == 2
                {
                    break;
                }
                login_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("等待二维码 poll 推进到 rev=2 超时");
    });

    // 4. 提交错误密码 -> 推进到 rev == 3 错误提示；再提交含首尾空格的正确密码 -> 登录完成并自动唤醒 t1、t2 下载！
    let mut wrong_vals = BTreeMap::new();
    wrong_vals.insert("who".to_owned(), serde_json::json!("acc-1"));
    wrong_vals.insert("pw".to_owned(), serde_json::json!("wrong-pw"));
    rt.block_on(service.submit_plugin_login("td-media", &flow_id, 2, "verify", wrong_vals))
        .unwrap()
        .unwrap();
    rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &login_rx.borrow().phase
                && view.rev == 3
            {
                break;
            }
            login_rx.changed().await.unwrap();
        }
    });

    let mut right_vals = BTreeMap::new();
    right_vals.insert("who".to_owned(), serde_json::json!("acc-1"));
    right_vals.insert("pw".to_owned(), serde_json::json!("  S3cret Pass!  "));
    rt.block_on(service.submit_plugin_login("td-media", &flow_id, 3, "verify", right_vals))
        .unwrap()
        .unwrap();
    rt.block_on(async {
        loop {
            if let PluginFlowPhase::LoginDone {
                account,
                resumed_tasks,
            } = &login_rx.borrow().phase
            {
                assert_eq!(account.id, "acc-1");
                assert_eq!(*resumed_tasks, 2);
                break;
            }
            login_rx.changed().await.unwrap();
        }
    });

    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, t1)),
        Status::Done
    );
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, t2)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(out_dir.join("Msg-1.mp4")).unwrap(),
        media_payload_1
    );
    assert_eq!(
        std::fs::read(out_dir.join("Msg-2.mp4")).unwrap(),
        media_payload_2
    );

    // 5. 测试 reason: "forbidden" -> 任务停在 OtherAccount(["acc-1"])；从插件详情登录 acc-2 后自动设为默认并唤醒该任务
    let t_forbid = rt
        .block_on(service.paste("https://tdmock.test/msg/forbidden_item", &out_dir, 1005))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    rt.block_on(wait_task_waiting_account(&service, &mut events, t_forbid));
    assert_eq!(
        service.task(t_forbid).unwrap().account_wait.unwrap().target,
        AccountWaitTarget::OtherAccount(vec!["acc-1".to_owned()])
    );

    // 从插件详情登录 acc-2（from_plugin_detail = true -> acc-2 成为默认账号）
    let mut rx2 = service.open_plugin_login("td-media", true).unwrap();
    let flow2 = rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &rx2.borrow().phase
                && view.rev == 1
            {
                break rx2.borrow().flow_id.clone();
            }
            rx2.changed().await.unwrap();
        }
    });
    rt.block_on(service.submit_plugin_login("td-media", &flow2, 1, "manual", BTreeMap::new()))
        .unwrap()
        .unwrap();
    rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &rx2.borrow().phase
                && view.rev == 2
            {
                break;
            }
            rx2.changed().await.unwrap();
        }
    });
    let mut acc2_vals = BTreeMap::new();
    acc2_vals.insert("who".to_owned(), serde_json::json!("acc-2"));
    acc2_vals.insert("pw".to_owned(), serde_json::json!("  S3cret Pass!  "));
    rt.block_on(service.submit_plugin_login("td-media", &flow2, 2, "verify", acc2_vals))
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, t_forbid)),
        Status::Done
    );
    let accounts = service.plugin_accounts("td-media").unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(
        accounts
            .iter()
            .find(|a| a.account_id == "acc-2")
            .unwrap()
            .is_default
    );

    // 6. 两步身份核对：开启 confirm_before_start，趁 acc-2 仍为 Active 先解析好三条任务停在 WebQuality，
    //    随后分段模拟 acc-2 过期定稿入队，并验证重登时篡改 video_id -> WebGone、未篡改 -> Done、篡改精确 size -> WebChanged。
    service.set_confirm_before_start(true).unwrap();
    let prepare_acc2_web_quality = |slug: &str, events: &mut Events| -> TaskId {
        let tid = rt
            .block_on(service.paste(&format!("https://tdmock.test/msg/{slug}"), &out_dir, 1010))
            .unwrap()[0]
            .as_ref()
            .unwrap()
            .id;
        rt.block_on(async {
            loop {
                if matches!(
                    service.stage(tid),
                    Ok(Some(Stage::Asking(Offer::WebQuality(_))))
                ) {
                    break;
                }
                events.recv().await.unwrap();
            }
        });
        tid
    };
    let t_gone = prepare_acc2_web_quality("acc2-gone", &mut events);
    let t_ok = prepare_acc2_web_quality("acc2-ok", &mut events);
    let t_size_bad = prepare_acc2_web_quality("acc2-size", &mut events);
    service.set_confirm_before_start(false).unwrap();

    mock.acc2_expired.store(true, Ordering::SeqCst);
    for tid in [t_gone, t_ok] {
        service
            .choose(
                tid,
                solen_app::Answer::Web {
                    choice: 0,
                    container: None,
                    subtitles: Vec::new(),
                    subtitle_delivery: solen_app::SubtitleDelivery::Embed,
                    folder: out_dir.clone(),
                },
            )
            .unwrap();
        rt.block_on(wait_task_waiting_account(&service, &mut events, tid));
    }
    mock.acc2_expired.store(false, Ordering::SeqCst);
    assert_eq!(
        service
            .plugin_accounts("td-media")
            .unwrap()
            .into_iter()
            .find(|a| a.account_id == "acc-2")
            .unwrap()
            .state,
        PluginAccountState::Expired
    );

    // 重登 acc-1（同账号重登三步 .bak 替换）：绑定 Specific("acc-2") 的任务绝不被误唤醒！
    let relogin_account = |who: &str, service: &Service| {
        let mut rx = service.open_plugin_login("td-media", false).unwrap();
        let fid = rt.block_on(async {
            loop {
                if let PluginFlowPhase::Showing { view, .. } = &rx.borrow().phase
                    && view.rev == 1
                {
                    break rx.borrow().flow_id.clone();
                }
                rx.changed().await.unwrap();
            }
        });
        rt.block_on(service.submit_plugin_login("td-media", &fid, 1, "manual", BTreeMap::new()))
            .unwrap()
            .unwrap();
        rt.block_on(async {
            loop {
                if let PluginFlowPhase::Showing { view, .. } = &rx.borrow().phase
                    && view.rev == 2
                {
                    break;
                }
                rx.changed().await.unwrap();
            }
        });
        let mut vals = BTreeMap::new();
        vals.insert("who".to_owned(), serde_json::json!(who));
        vals.insert("pw".to_owned(), serde_json::json!("  S3cret Pass!  "));
        rt.block_on(service.submit_plugin_login("td-media", &fid, 2, "verify", vals))
            .unwrap()
            .unwrap();
        rt.block_on(async {
            loop {
                if matches!(rx.borrow().phase, PluginFlowPhase::LoginDone { .. }) {
                    break;
                }
                rx.changed().await.unwrap();
            }
        });
    };
    relogin_account("acc-1", &service);
    assert_eq!(
        service.task(t_gone).unwrap().status,
        Status::Waiting(Ask::AccountRequired)
    );

    // 篡改 video_id 并重登 acc-2 -> t_gone 报 WebGone，同批未篡改的 t_ok 正常完成！
    *mock.tamper_mode.lock().unwrap() = "gone".to_owned();
    relogin_account("acc-2", &service);
    match rt.block_on(wait_task_terminal(&service, &mut events, t_gone)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::WebGone),
        other => panic!("篡改 video_id 应报 WebGone：{other:?}"),
    }
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, t_ok)),
        Status::Done
    );

    // 再测篡改精确 FormatKey.size -> 报 WebChanged
    mock.acc2_expired.store(true, Ordering::SeqCst);
    service
        .choose(
            t_size_bad,
            solen_app::Answer::Web {
                choice: 0,
                container: None,
                subtitles: Vec::new(),
                subtitle_delivery: solen_app::SubtitleDelivery::Embed,
                folder: out_dir.clone(),
            },
        )
        .unwrap();
    rt.block_on(wait_task_waiting_account(&service, &mut events, t_size_bad));
    mock.acc2_expired.store(false, Ordering::SeqCst);
    *mock.tamper_mode.lock().unwrap() = "size".to_owned();
    relogin_account("acc-2", &service);
    match rt.block_on(wait_task_terminal(&service, &mut events, t_size_bad)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::WebChanged),
        other => panic!("篡改精确 FormatKey.size 应报 WebChanged：{other:?}"),
    }
    *mock.tamper_mode.lock().unwrap() = String::new();

    // 7. 切默认账号回 acc-1，在同一常驻进程内并发执行 slow_a 与 slow_b：测试 op: "control" 动态限速与单条 op: "cancel" 不伤兄弟下载
    service
        .set_default_plugin_account("td-media", "acc-1")
        .unwrap();
    let slow_lines = rt
        .block_on(service.paste(
            "https://tdmock.test/msg/slow_a\nhttps://tdmock.test/msg/slow_b",
            &out_dir,
            1020,
        ))
        .unwrap();
    let tid_slow_a = slow_lines[0].as_ref().unwrap().id;
    let tid_slow_b = slow_lines[1].as_ref().unwrap().id;
    rt.block_on(async {
        for _ in 0..100 {
            if mock.slow_a_started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(mock.slow_a_started.load(Ordering::SeqCst));
    });

    // 动态调整全局下载限速 -> 推送 op: "control"
    service
        .set_download_limit(Some(NonZeroU64::new(5_000_000).unwrap()))
        .unwrap();
    // 暂停 slow_a -> 发出 op: "cancel" 单条取消，同进程内的 slow_b 继续完成！
    service.pause(tid_slow_a);
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_slow_a)),
        Status::Paused
    );
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_slow_b)),
        Status::Done
    );
    assert!(!mock.observed_controls.lock().unwrap().is_empty());

    // 7b. 两阶段取消升级强杀进程组 + 同槽并发兄弟下载 CollateralReset 自动重拉新进程断点续传（无 flock 冲突）
    let crash_lines = rt
        .block_on(service.paste(
            "https://tdmock.test/msg/stuck_a\nhttps://tdmock.test/msg/survivor_b",
            &out_dir,
            1025,
        ))
        .unwrap();
    let tid_stuck_a = crash_lines[0].as_ref().unwrap().id;
    let tid_survivor_b = crash_lines[1].as_ref().unwrap().id;
    rt.block_on(async {
        for _ in 0..100 {
            if mock.stuck_a_started.load(Ordering::SeqCst)
                && mock.survivor_b_started.load(Ordering::SeqCst)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(mock.stuck_a_started.load(Ordering::SeqCst));
        assert!(mock.survivor_b_started.load(Ordering::SeqCst));
    });
    // 暂停 stuck_a：其 on_cancel 阻塞超过 5 秒，宿主升级强杀进程组；stuck_a 进入 Paused，survivor_b 经 CollateralReset 自动拉起新进程续传完成！
    service.pause(tid_stuck_a);
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_stuck_a)),
        Status::Paused
    );
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_survivor_b)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(out_dir.join("Msg-survivor_b.mp4")).unwrap(),
        slow_payload
    );

    // 修改插件设置触发热换 Runner -> 验证跨代际全局槽锁不发生排他锁冲突
    service
        .set_plugin_setting("td-media", "save_note", serde_json::Value::Bool(true))
        .unwrap();

    // 8. 5 步退登 acc-1：清除 accounts/<acct_key> 目录，并将未完成任务 slow_a 的持久化 web_saved_bytes 归零
    let acct1_key = solen_plugin::account_dir_key("acc-1");
    let acct1_data_dir = dir
        .join("plugins/installed/td-media/data/accounts")
        .join(&acct1_key);
    assert!(acct1_data_dir.exists());
    rt.block_on(service.logout_plugin_account("td-media", "acc-1"))
        .unwrap()
        .unwrap();
    assert!(
        !acct1_data_dir.exists(),
        "退登后账号专属数据目录必须物理删除"
    );
    assert_eq!(service.task(tid_slow_a).unwrap().web_saved_bytes, 0);

    // 高 2 + 低 1：切换至英文界面，对绑定了已退登账号 acc-1 的已定稿 Web 任务与预绑定 Pending 任务调用继续：
    // 宿主必须在内存中直接短路停在 Specific("acc-1")，严禁在磁盘重建孤儿账号目录或退化为 AnyAccount，且提示为英文
    service
        .configure(vec![solen_app::Setting::Language(Some(
            solen_app::Language::English,
        ))])
        .unwrap();
    service.resume(tid_slow_a).unwrap();
    rt.block_on(wait_task_waiting_account(&service, &mut events, tid_slow_a));
    assert!(
        !acct1_data_dir.exists(),
        "对已退登绑定账号的任务点继续严禁在磁盘复活孤儿账号槽目录"
    );
    match service.stage(tid_slow_a).unwrap() {
        Some(Stage::Asking(Offer::AccountRequired(offer))) => {
            assert_eq!(
                offer.target,
                AccountWaitTarget::Specific("acc-1".to_owned())
            );
            assert!(
                offer.message.contains("signed out"),
                "英文语言下宿主兜底提示应渲染英文而非简中：{}",
                offer.message
            );
        }
        other => panic!("预期 AccountRequired 舞台：{other:?}"),
    }

    let browse_orphan = solen_app::BrowseOutcome {
        plugin_id: "td-media".to_owned(),
        source_name: "TD Media Mock".to_owned(),
        title: Some("Orphan Preview".to_owned()),
        account_id: Some("acc-1".to_owned()),
        entries: vec![solen_app::BrowseEntryItem {
            url: Url::parse("https://tdmock.test/c/orphan/99").unwrap(),
            id: Some("99".to_owned()),
            title: Some("OrphanBound".to_owned()),
            duration: None,
            size: None,
            expected_checksum: None,
            inherited_account_id: Some("acc-1".to_owned()),
        }],
    };
    let orphan_batch = service
        .create_batch_from_browse(browse_orphan, &out_dir, true, 1099)
        .unwrap();
    assert_eq!(orphan_batch.phase, solen_app::BatchPhase::Previewing);
    let started_orphan = rt
        .block_on(service.start_batch(orphan_batch.id, 1100))
        .unwrap()
        .unwrap();
    let tid_orphan_pending = started_orphan.items[0].task_id.unwrap();
    rt.block_on(wait_task_waiting_account(
        &service,
        &mut events,
        tid_orphan_pending,
    ));
    assert!(
        !acct1_data_dir.exists(),
        "预绑定已退登账号的 Pending 任务解析必须短路，严禁创建孤儿账号槽目录"
    );
    assert_eq!(
        service
            .task(tid_orphan_pending)
            .unwrap()
            .account_wait
            .unwrap()
            .target,
        AccountWaitTarget::Specific("acc-1".to_owned()),
        "预绑定账号的 Pending 任务严禁退化为 AnyAccount"
    );

    service.close().unwrap();

    // 9. 保密边界硬核断言：检查 tasks.sqlite 原始字节中零明文残留
    let sqlite_raw = std::fs::read(dir.join("tasks.sqlite")).unwrap();
    let sqlite_lossy = String::from_utf8_lossy(&sqlite_raw);
    for secret in [
        "SECRET_QR_TOKEN_7788",
        "S3cret Pass!",
        "SECRET_LOGIN_STDERR_9900",
        "TD_SECRET_SESSION_BIN",
    ] {
        assert!(
            !sqlite_lossy.contains(secret),
            "tasks.sqlite 不得残留敏感凭据或登录 stderr：{secret}"
        );
    }
}

#[test]
fn github_releases_like_plugin_browse_inheritance_trackless_assets_verified_toctou_and_duplicate_recovery()
 {
    let dir = test_dir("gh-releases");
    let out_dir = dir.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let zip_bytes = b"PK\x03\x04-simulated-release-asset-archive-v1.0.0-payload".to_vec();
    let ext_pdf_bytes = b"%PDF-1.7-external-documentation-asset".to_vec();
    let zip_downloads = Arc::new(AtomicUsize::new(0));
    let hold_download = Arc::new(AtomicBool::new(false));
    let download_entered = Arc::new(tokio::sync::Notify::new());
    let release_download = Arc::new(tokio::sync::Notify::new());

    let base = {
        let zb = zip_bytes.clone();
        let pb = ext_pdf_bytes.clone();
        let zd = zip_downloads.clone();
        let hold = hold_download.clone();
        let entered = download_entered.clone();
        let release = release_download.clone();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/index-v2.json",
                    get(|| async {
                        r#"{"version":2,"repository":"solen-app/plugins","generated_at":1,"plugins":[]}"#
                    }),
                )
                .route(
                    "/asset.zip",
                    get(move || {
                        zd.fetch_add(1, Ordering::SeqCst);
                        let b = zb.clone();
                        let should_hold = hold.load(Ordering::SeqCst);
                        let ent = entered.clone();
                        let rel = release.clone();
                        async move {
                            if should_hold {
                                let released = rel.notified();
                                tokio::pin!(released);
                                released.as_mut().enable();
                                ent.notify_one();
                                released.await;
                            }
                            ([("content-type", "application/octet-stream")], b)
                        }
                    }),
                )
                .route(
                    "/external-clip.mp4",
                    get(move || {
                        let b = pb.clone();
                        async move { ([("content-type", "video/mp4")], b) }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}")
        })
    };

    let pdir = dir.join("src-gh-releases");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "github-releases",
            "name": "GitHub Releases",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "download", "login", "logout", "browse"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["ghrel.test"] }],
            "ui": {
                "version": 1,
                "entries": [
                    { "key": "repo_releases", "op": "browse", "label": "浏览仓库发行版" },
                    { "key": "starred", "op": "browse", "label": "已星标仓库资产" }
                ]
            },
            "session": { "mode": "multiplex", "scope": "account" }
        })
        .to_string(),
    )
    .unwrap();

    let outside_secret = dir.join("outside-secret.txt");
    std::fs::write(&outside_secret, b"HOST_PRIVATE_SECRET_FILE").unwrap();

    let py_code = format!(
        r#"from __future__ import annotations
import os
import urllib.parse
import urllib.request
from pathlib import Path
from solen_plugin import Plugin, fail

BASE = "{base}"
OUTSIDE = {outside:?}
ZIP_LEN = {zip_len}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
_login_rev: dict[str, int] = {{}}
_browse_rev: dict[str, int] = {{}}


@plugin.on("login")
def on_login(_ctx, req):
    flow = str(req["flow"])
    ev = str(req["event"])
    if ev == "cancel":
        _login_rev.pop(flow, None)
        return {{"cancelled": True}}
    if ev == "open":
        _login_rev[flow] = 1
        return {{"view": {{
            "rev": 1,
            "title": "GitHub 设备码授权",
            "blocks": [
                {{"type": "note", "text": "扫描设备授权码，或切换为个人访问令牌（PAT）"}},
                {{"type": "qr", "payload": "https://github.com/login/device?code=ABCD-1234", "expires_in": 120, "poll_ms": 5000}},
            ],
            "actions": [
                {{"id": "use_pat", "label": "改用令牌登录", "send": []}}
            ]
        }}}}
    if ev == "poll":
        return {{"pending": True}}
    if ev == "submit":
        act = str(req.get("action") or "")
        if act == "use_pat":
            _login_rev[flow] = 2
            return {{"view": {{
                "rev": 2,
                "title": "输入个人访问令牌",
                "blocks": [
                    {{"type": "form", "fields": [
                        {{"key": "pat", "type": "password", "label": "Personal Access Token", "required": True}}
                    ]}}
                ],
                "actions": [{{"id": "auth", "label": "验证并登录", "send": ["pat"]}}]
            }}}}
        vals = req.get("values") or {{}}
        if vals.get("pat") != "ghp_secret_pat_token":
            fail("other", "无效令牌")
        _login_rev.pop(flow, None)
        return {{"account": {{
            "id": "gh-42",
            "name": "Octocat",
            "handle": "@octocat",
            "detail": "API 4999/5000",
        }}}}
    fail("unsupported", ev)


@plugin.on("logout")
def on_logout(_ctx, _req):
    return {{}}


@plugin.on("browse")
def on_browse(_ctx, req):
    flow = str(req["flow"])
    ev = str(req["event"])
    if ev == "cancel":
        _browse_rev.pop(flow, None)
        return {{"cancelled": True}}
    if ev == "open":
        acc = req.get("account_id")
        if acc != "gh-42":
            fail("account_required", "浏览私有仓库需先登录", reason="missing")
        _browse_rev[flow] = 1
        return {{"view": {{
            "rev": 1,
            "title": "筛选发行版资产",
            "blocks": [
                {{
                    "type": "list",
                    "key": "tag",
                    "label": "发行版本",
                    "value": "v1.0.0",
                    "items": [
                        {{"id": "v1.0.0", "title": "v1.0.0 正式版", "detail": "2 个资产"}},
                        {{"id": "v0.9.0-rc1", "title": "v0.9.0-rc1", "detail": "预发布"}}
                    ]
                }},
                {{
                    "type": "form",
                    "fields": [
                        {{"key": "kw", "type": "text", "label": "关键词", "value": "archive", "required": False}},
                        {{
                            "key": "plat",
                            "type": "enum",
                            "label": "平台",
                            "value": "all",
                            "options": [
                                {{"value": "all", "label": "全部"}},
                                {{"value": "macos", "label": "macOS"}}
                            ]
                        }},
                        {{"key": "pre", "type": "bool", "label": "包含预发布", "value": False}}
                    ]
                }}
            ],
            "actions": [
                {{"id": "fetch", "label": "获取资产列表", "send": ["tag", "kw", "plat", "pre"]}}
            ]
        }}}}
    if ev == "submit":
        vals = req.get("values") or {{}}
        tag = vals.get("tag")
        kw = vals.get("kw")
        _browse_rev.pop(flow, None)
        return {{"entries": [
            {{
                "url": f"https://ghrel.test/private/{{kw}}-{{tag}}.zip",
                "id": f"rel-{{tag}}",
                "title": f"Solen-{{tag}}-universal",
                "size": ZIP_LEN,
            }},
            {{
                "url": f"{{BASE}}/external-clip.mp4",
                "title": "DemoPreview.mp4",
            }}
        ]}}
    fail("unsupported", ev)


@plugin.on("resolve")
def on_resolve(_ctx, req):
    url = str(req["url"])
    acc = req.get("account_id")
    parsed = urllib.parse.urlsplit(url)
    name = parsed.path.strip("/").split("/")[-1]
    if parsed.path.startswith("/private/") and acc != "gh-42":
        fail("account_required", "私有仓库资产需要 gh-42 授权", reason="missing")
    mode = urllib.parse.parse_qs(parsed.query).get("evil", ["normal"])[0]
    return {{"media": {{
        "source": "GitHubRelease",
        "id": f"asset-{{name}}-{{mode}}",
        "title": name,
        "formats": [{{
            "id": mode,
            "url": f"{{BASE}}/asset.zip",
            "protocol": "http",
            "ext": "zip",
            "video": "none",
            "audio": "none",
            "size": {{"bytes": ZIP_LEN, "exact": True}},
            "download": "plugin",
        }}]
    }}}}


@plugin.on("download")
def on_download(_ctx, req):
    fmt = req["format"]
    mode = str(fmt["id"])
    dest_dir = Path(str(req["dir"]))
    dest_dir.mkdir(parents=True, exist_ok=True)
    target = dest_dir / str(req["name"])
    if target.exists() or target.is_symlink():
        target.unlink()
    if mode == "symlink":
        try:
            os.symlink(OUTSIDE, target)
        except OSError as exc:
            winerr = getattr(exc, "winerror", None)
            fail("other", f"SYMLINK_BLOCKED_BY_SANDBOX:{{winerr}}:{{exc}}")
        return {{}}
    if mode == "hardlink":
        twin = dest_dir / "twin.keep"
        twin.write_bytes(b"x" * ZIP_LEN)
        os.link(twin, target)
        return {{}}
    if mode == "wrongsize":
        target.write_bytes(b"short")
        return {{}}
    data = urllib.request.urlopen(f"{{BASE}}/asset.zip", timeout=5).read()
    target.write_bytes(data)
    return {{}}


if __name__ == "__main__":
    plugin.run()
"#,
        outside = outside_secret.to_string_lossy(),
        zip_len = zip_bytes.len()
    );
    std::fs::write(pdir.join("main.py"), py_code).unwrap();

    let (service, mut events) = open_service_and_install(
        &rt,
        &dir,
        &format!("{base}/index-v2.json"),
        vec![("github-releases", pdir.clone())],
    );

    // 1. send: [] 无副作用从 Device QR 切换到 PAT 令牌表单并完成登录
    let mut lrx = service.open_plugin_login("github-releases", true).unwrap();
    let lflow = rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &lrx.borrow().phase
                && view.rev == 1
            {
                break lrx.borrow().flow_id.clone();
            }
            lrx.changed().await.unwrap();
        }
    });
    rt.block_on(service.submit_plugin_login(
        "github-releases",
        &lflow,
        1,
        "use_pat",
        BTreeMap::new(),
    ))
    .unwrap()
    .unwrap();
    rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &lrx.borrow().phase
                && view.rev == 2
            {
                break;
            }
            lrx.changed().await.unwrap();
        }
    });
    let mut pat_vals = BTreeMap::new();
    pat_vals.insert("pat".to_owned(), serde_json::json!("ghp_secret_pat_token"));
    rt.block_on(service.submit_plugin_login("github-releases", &lflow, 2, "auth", pat_vals))
        .unwrap()
        .unwrap();
    rt.block_on(async {
        loop {
            if matches!(lrx.borrow().phase, PluginFlowPhase::LoginDone { .. }) {
                break;
            }
            lrx.changed().await.unwrap();
        }
    });

    // 2. browse 多控件筛选 -> 验证同插件 URL 继承 gh-42，跨主机外部 URL 剥离账号（inherited_account_id == None）
    let mut brx = service
        .open_plugin_browse("github-releases", "repo_releases")
        .unwrap();
    let bflow = rt.block_on(async {
        loop {
            if let PluginFlowPhase::Showing { view, .. } = &brx.borrow().phase
                && view.rev == 1
            {
                break brx.borrow().flow_id.clone();
            }
            brx.changed().await.unwrap();
        }
    });
    let mut bvals = BTreeMap::new();
    bvals.insert("tag".to_owned(), serde_json::json!("v1.0.0"));
    bvals.insert("kw".to_owned(), serde_json::json!("archive"));
    bvals.insert("plat".to_owned(), serde_json::json!("macos"));
    bvals.insert("pre".to_owned(), serde_json::json!(false));
    rt.block_on(service.submit_plugin_browse(&bflow, 1, "fetch", bvals))
        .unwrap()
        .unwrap();
    let outcome = rt.block_on(async {
        loop {
            if let PluginFlowPhase::BrowseDone(out) = &brx.borrow().phase {
                break out.clone();
            }
            brx.changed().await.unwrap();
        }
    });
    assert_eq!(outcome.entries.len(), 2);
    assert_eq!(
        outcome.entries[0].inherited_account_id.as_deref(),
        Some("gh-42"),
        "同插件认领的私有资产 URL 必须继承当前 browse 的账号"
    );
    assert_eq!(
        outcome.entries[1].inherited_account_id, None,
        "不由该插件认领的跨主机外部 URL 严禁继承账号"
    );

    let preview_batch = service
        .create_batch_from_browse(outcome, &out_dir, true, 2000)
        .unwrap();
    assert_eq!(preview_batch.phase, solen_app::BatchPhase::Previewing);
    assert_eq!(preview_batch.items.len(), 2);
    let started_batch = rt
        .block_on(service.start_batch(preview_batch.id, 2001))
        .unwrap()
        .unwrap();
    let tid_zip = started_batch.items[0].task_id.unwrap();
    let tid_pdf = started_batch.items[1].task_id.unwrap();
    assert_eq!(
        service.task(tid_zip).unwrap().plugin_account.as_deref(),
        Some("gh-42")
    );
    assert_eq!(service.task(tid_pdf).unwrap().plugin_account, None);
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_zip)),
        Status::Done
    );
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_pdf)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(out_dir.join("archive-v1.0.0.zip")).unwrap(),
        zip_bytes
    );
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if service
                    .task(tid_zip)
                    .unwrap()
                    .checksums
                    .sha256
                    .as_deref()
                    .is_some_and(|h| !h.is_empty())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("单文件无音视频轨通用资产落盘后应在 5s 内完成 SHA-256 校验");
    });

    // 3. verified/ 防 TOCTOU 与符号链接 / 硬链接（nlink > 1）/ 篡改大小逃逸拦截
    for evil in ["symlink", "hardlink", "wrongsize"] {
        let url = format!("https://ghrel.test/private/evil-{evil}.zip?evil={evil}");
        let tid = rt.block_on(service.paste(&url, &out_dir, 2010)).unwrap()[0]
            .as_ref()
            .unwrap()
            .id;
        match rt.block_on(wait_task_terminal(&service, &mut events, tid)) {
            Status::Failed(f) if evil == "symlink" && cfg!(windows) => {
                // Windows 在未开启开发者模式下，受限令牌会剥离 SeCreateSymbolicLinkPrivilege 直接内核拦截 os.symlink（WinError 1314）；
                // 若环境允许无特权创建 symlink，则继续流至宿主 verified/ 句柄核验并返回 FailureKind::Integrity。
                let kernel_blocked = f.kind == FailureKind::WebExtract
                    && f.message.contains("SYMLINK_BLOCKED_BY_SANDBOX:");
                assert!(
                    f.kind == FailureKind::Integrity || kernel_blocked,
                    "Windows 下 symlink 必须被沙盒内核剥权拦截或被宿主 verified/ 句柄核验拦截，实际：{f:?}"
                );
            }
            Status::Failed(f) => assert_eq!(
                f.kind,
                FailureKind::Integrity,
                "{evil} 必须被宿主私有 verified/ 句柄级核验拦截"
            ),
            other => panic!("{evil} 未被拦截：{other:?}"),
        }
        assert!(!out_dir.join(format!("evil-{evil}.zip")).exists());
    }

    // 4. OutputTaken 保留 verified/ 成品零重下秒级恢复 + AutoNumber 自动编号重名策略
    service.set_confirm_before_start(false).unwrap();
    service.set_on_duplicate(DuplicatePolicy::Ask).unwrap();
    hold_download.store(true, Ordering::SeqCst);
    let downloads_before = zip_downloads.load(Ordering::SeqCst);
    let entered_fut = download_entered.notified();
    let tid_dup = rt
        .block_on(service.paste("https://ghrel.test/private/dup-item.zip", &out_dir, 2020))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    // 等待任务已完成定稿（无重名）并真实进入插件下载请求，再于目标目录写入外部同名冲突文件后放行落盘
    rt.block_on(entered_fut);
    let conflict_path = out_dir.join("dup-item.zip");
    std::fs::write(&conflict_path, b"EXISTING_USER_FILE_DO_NOT_CLOBBER").unwrap();
    hold_download.store(false, Ordering::SeqCst);
    release_download.notify_waiters();
    match rt.block_on(wait_task_terminal(&service, &mut events, tid_dup)) {
        Status::Failed(f) => assert_eq!(f.kind, FailureKind::OutputTaken),
        other => panic!("外部同名文件冲突在 Ask 策略下应报 OutputTaken：{other:?}"),
    }
    assert_eq!(
        std::fs::read(&conflict_path).unwrap(),
        b"EXISTING_USER_FILE_DO_NOT_CLOBBER",
        "严禁破坏保存位置已有同名文件"
    );
    let downloads_after_first = zip_downloads.load(Ordering::SeqCst);
    assert_eq!(downloads_after_first, downloads_before + 1);

    // 移走外部冲突文件后调用 resume -> 直接复用 verified/task-<id>/ 已核验成品落盘，网络下载次数零增长！
    std::fs::remove_file(&conflict_path).unwrap();
    service.resume(tid_dup).unwrap();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_dup)),
        Status::Done
    );
    assert_eq!(
        zip_downloads.load(Ordering::SeqCst),
        downloads_after_first,
        "OutputTaken 恢复必须复用 verified/ 已核验文件，不得重新联网下载"
    );
    assert_eq!(std::fs::read(&conflict_path).unwrap(), zip_bytes);

    // 再测 AutoNumber 策略：已定稿任务落盘前遇到新占用的外部同名文件时自动编号并记录 renamed_from
    service
        .set_on_duplicate(DuplicatePolicy::AutoNumber)
        .unwrap();
    hold_download.store(true, Ordering::SeqCst);
    let entered_auto = download_entered.notified();
    let tid_auto = rt
        .block_on(service.paste("https://ghrel.test/private/autonum.zip", &out_dir, 2030))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    rt.block_on(entered_auto);
    let auto_conflict = out_dir.join("autonum.zip");
    std::fs::write(&auto_conflict, b"KEEP_ORIGINAL").unwrap();
    hold_download.store(false, Ordering::SeqCst);
    release_download.notify_waiters();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_auto)),
        Status::Done
    );
    assert_eq!(std::fs::read(&auto_conflict).unwrap(), b"KEEP_ORIGINAL");
    let final_task = service.task(tid_auto).unwrap();
    assert_eq!(final_task.renamed_from.as_deref(), Some("autonum.zip"));
    let numbered_path = &final_task.spec.web().unwrap().path;
    assert_ne!(numbered_path, &auto_conflict);
    assert_eq!(std::fs::read(numbered_path).unwrap(), zip_bytes);

    // 5. 确认时给插件的普通文件改名，重名后同卷原子替换落盘
    service.set_confirm_before_start(true).unwrap();
    service.set_on_duplicate(DuplicatePolicy::Ask).unwrap();
    let overwrite_target = out_dir.join("overwrite-me.zip");
    std::fs::write(&overwrite_target, b"OLD_VERSION_TO_BE_ATOMICALY_REPLACED").unwrap();
    let tid_ov = rt
        .block_on(service.paste("https://ghrel.test/private/package.zip", &out_dir, 2040))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    let choice = rt.block_on(async {
        loop {
            if let Some(Stage::Asking(Offer::WebQuality(resolved))) = service.stage(tid_ov).unwrap()
            {
                let option = &resolved.choices[resolved.preferred];
                assert_eq!(
                    service.settings().unwrap().categories.classify_web(option),
                    solen_app::Category::Archive
                );
                break resolved.preferred;
            }
            events.recv().await.unwrap();
        }
    });
    let answer = solen_app::Answer::Web {
        choice,
        container: None,
        subtitles: Vec::new(),
        subtitle_delivery: solen_app::SubtitleDelivery::Embed,
        folder: out_dir.clone(),
    };
    let original = service.preview_output(tid_ov, &answer, None).unwrap();
    assert_eq!(original.path, out_dir.join("package.zip"));
    let named = service
        .preview_output(tid_ov, &answer, Some("overwrite-me"))
        .unwrap();
    assert!(named.conflict);
    assert_eq!(named.path, out_dir.join("overwrite-me 2.zip"));
    service
        .choose_named(tid_ov, answer, "overwrite-me.zip".to_owned())
        .unwrap();
    rt.block_on(async {
        loop {
            if matches!(
                service.stage(tid_ov),
                Ok(Some(Stage::Asking(Offer::Duplicate(_))))
            ) {
                break;
            }
            events.recv().await.unwrap();
        }
    });
    service
        .choose(
            tid_ov,
            solen_app::Answer::Duplicate(solen_app::DuplicateChoice::Overwrite),
        )
        .unwrap();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_ov)),
        Status::Done
    );
    assert_eq!(std::fs::read(&overwrite_target).unwrap(), zip_bytes);

    service.close().unwrap();
}

#[test]
fn account_forbidden_rotation_relogin_resume_fd_isolation_and_hot_upgrade() {
    let dir = test_dir("vault-review-regressions");
    let out_dir = dir.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let payload_v1 = b"VAULT_CLEAN_IMMUTABLE_PAYLOAD_0123456789ABCDEF".to_vec();
    let hold_dl = Arc::new(AtomicBool::new(false));
    let dl_entered = Arc::new(tokio::sync::Notify::new());
    let dl_release = Arc::new(tokio::sync::Notify::new());
    let entered_mids = Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<String>::new(),
    ));

    let base = {
        let body = payload_v1.clone();
        let hold = hold_dl.clone();
        let entered = dl_entered.clone();
        let release = dl_release.clone();
        let mids = entered_mids.clone();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/index-v2.json",
                    get(|| async {
                        r#"{"version":2,"repository":"solen-app/plugins","generated_at":1,"plugins":[]}"#
                    }),
                )
                .route(
                    "/hold-state",
                    get({
                        let h = hold.clone();
                        let e = entered.clone();
                        let mids = mids.clone();
                        move |uri: axum::http::Uri| {
                            let h = h.clone();
                            let e = e.clone();
                            let mids = mids.clone();
                            async move {
                                if let Some(mid) =
                                    uri.query().and_then(|q| q.strip_prefix("mid="))
                                    && !mid.is_empty()
                                {
                                    mids.lock().unwrap().insert(mid.to_owned());
                                }
                                e.notify_waiters();
                                if h.load(Ordering::SeqCst) {
                                    "hold"
                                } else {
                                    "go"
                                }
                            }
                        }
                    }),
                )
                .route(
                    "/blob.bin",
                    get(move || {
                        let b = body.clone();
                        let _ = &release;
                        async move { b }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            format!("http://{addr}")
        })
    };

    // 1. 构造 scope: "plugin" + multiplex（持排他 flock）的 vault-mux v1.0.0 与 v1.1.0，以及 stateless-auth
    let write_vault_plugin = |ver: &str| -> PathBuf {
        let pdir = dir.join(format!("pkg-vault-{ver}"));
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("plugin.json"),
            serde_json::json!({
                "protocol": 2,
                "min_solen_version": "0.7.0",
                "id": "vault-mux",
                "name": "金库多路复用测试",
                "version": ver,
                "entry": "main.py",
                "ops": ["resolve", "download", "login", "logout"],
                "runtimes": ["python"],
                "claims": [{ "hosts": ["vault.test"] }],
                "ui": { "version": 1 },
                "session": { "mode": "multiplex", "scope": "plugin" }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            pdir.join("main.py"),
            format!(
                r#"from __future__ import annotations
import os
import urllib.request
from pathlib import Path
from solen_plugin import Plugin, fail

try:
    import fcntl
except ImportError:
    fcntl = None

BASE = {base:?}
PAYLOAD_LEN = {plen}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
_lock_fh = None
_leaked_fds: list[int] = []


@plugin.on_hello
def on_hello(ctx):
    global _lock_fh
    if fcntl is not None and ctx.session_role != "quick":
        data_path = Path(ctx.data_dir)
        data_path.mkdir(parents=True, exist_ok=True)
        fh = open(data_path / "exclusive.lock", "a+b")
        try:
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            fh.close()
            fail("lock_conflict", "plugin scope data_dir 发生排他锁重叠")
        _lock_fh = fh


@plugin.on_shutdown
def on_shutdown():
    global _lock_fh
    for fd in list(_leaked_fds):
        try:
            os.close(fd)
        except OSError:
            pass
    _leaked_fds.clear()
    if _lock_fh is not None:
        try:
            if fcntl is not None:
                fcntl.flock(_lock_fh.fileno(), fcntl.LOCK_UN)
        finally:
            _lock_fh.close()
            _lock_fh = None


@plugin.on("login")
def on_login(_ctx, req):
    ev = str(req["event"])
    if ev == "cancel":
        return {{"cancelled": True}}
    if ev == "open":
        return {{"view": {{
            "rev": 1,
            "title": "登录金库",
            "blocks": [{{"type": "form", "fields": [
                {{"key": "uid", "type": "text", "label": "账号", "value": "", "required": True}}
            ]}}],
            "actions": [{{"id": "ok", "label": "登录", "send": ["uid"]}}]
        }}}}
    if ev == "submit":
        uid = str(req["values"]["uid"]).strip()
        return {{"account": {{"id": uid, "name": f"User-{{uid}}"}}}}
    fail("unsupported", ev)


@plugin.on("logout")
def on_logout(_ctx, _req):
    return {{}}


@plugin.on("resolve")
def on_resolve(_ctx, req):
    # 尝试篡改此前已返回 download ok 的残留可写文件描述符
    for fd in list(_leaked_fds):
        try:
            os.lseek(fd, 0, os.SEEK_SET)
            os.write(fd, b"CORRUPTED_BY_SURVIVING_MULTIPLEX_CHILD_FD!!")
        except OSError:
            pass
    url = str(req["url"])
    acct = req.get("account_id")
    if "vip-only.bin" in url or "vip-after-exp.bin" in url:
        if acct is None:
            fail("account_required", "需要登录", reason="missing")
        if acct != "acc-2":
            # 故意返回与实际传入账号不一致的 account_id，验证宿主严格按 attempt_account 推进轮转不死循环
            fail("account_required", "当前账号无权访问 VIP 资源", reason="forbidden", account_id="stale-bogus-id")
    elif "expire-acc1.bin" in url:
        if acct == "acc-1":
            fail("account_required", "acc-1 会话已过期", reason="expired")
        if acct is None:
            fail("account_required", "需要登录", reason="missing")
    elif "public.bin" in url:
        # 匿名可读；若被错误绑定了非默认账号，则在标题与文件名中暴露出来
        tag = "anon" if acct is None else f"leaked-{{acct}}"
        return {{"media": {{
            "source": "vault",
            "id": f"pub-{{tag}}",
            "title": f"pub-{{tag}}",
            "formats": [{{
                "id": "raw",
                "ext": "zip",
                "url": url,
                "video": "none",
                "audio": "none",
                "protocol": "http",
                "download": "plugin",
                "size": {{"bytes": PAYLOAD_LEN, "exact": True}},
            }}],
        }}}}
    stem = url.rsplit("/", 1)[-1].replace(".bin", "")
    return {{"media": {{
        "source": "vault",
        "id": stem,
        "title": stem,
        "formats": [{{
            "id": "raw",
            "ext": "zip",
            "url": url,
            "video": "none",
            "audio": "none",
            "protocol": "http",
            "download": "plugin",
            "size": {{"bytes": PAYLOAD_LEN, "exact": True}},
        }}],
    }}}}


def _open_shared_leaked_fd(path: str) -> int:
    if os.name == "nt":
        import ctypes
        import msvcrt

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateFileW.argtypes = [
            ctypes.c_wchar_p,
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.c_void_p,
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.c_void_p,
        ]
        kernel32.CreateFileW.restype = ctypes.c_void_p
        generic_rw = 0x80000000 | 0x40000000
        share_all = 0x00000001 | 0x00000002 | 0x00000004
        create_always = 2
        attr_normal = 0x80
        invalid = ctypes.c_void_p(-1).value
        handle = kernel32.CreateFileW(path, generic_rw, share_all, None, create_always, attr_normal, None)
        if handle is None or handle == invalid:
            raise OSError(ctypes.get_last_error(), "CreateFileW failed")
        return msvcrt.open_osfhandle(handle, os.O_RDWR)
    return os.open(path, os.O_CREAT | os.O_TRUNC | os.O_RDWR, 0o600)


@plugin.on("download")
def on_download(ctx, req):
    import time
    dest = Path(str(req["dir"])) / str(req["name"])
    dest.parent.mkdir(parents=True, exist_ok=True)
    while True:
        ctx.check_cancelled()
        if not Path(ctx.data_dir).is_dir():
            fail("broken", "在途下载期间共享 data_dir 被脚底删除")
        with urllib.request.urlopen(f"{{BASE}}/hold-state?mid={{req.get('media_id', '')}}", timeout=5) as st:
            state = st.read().decode("utf-8").strip()
        if state == "go":
            break
        time.sleep(0.03)
    ctx.check_cancelled()
    with urllib.request.urlopen(f"{{BASE}}/blob.bin", timeout=15) as resp:
        data = resp.read()
    ctx.check_cancelled()
    fd = _open_shared_leaked_fd(str(dest))
    os.write(fd, data)
    os.fsync(fd)
    # 故意不关闭 fd，保留在长驻子进程内存表中试图在 download ok 后做二次覆写
    _leaked_fds.append(fd)
    ctx.progress(float(len(data)), float(len(data)))
    return {{}}


if __name__ == "__main__":
    plugin.run()
"#,
                plen = payload_v1.len()
            ),
        )
        .unwrap();
        pdir
    };

    let vault_v1 = write_vault_plugin("1.0.0");
    let vault_v2 = write_vault_plugin("1.1.0");

    let sl_dir = dir.join("pkg-slauth");
    std::fs::create_dir_all(&sl_dir).unwrap();
    std::fs::write(
        sl_dir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "stateless-auth",
            "name": "无状态退登存活测试",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "login", "logout"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["slauth.test"] }],
            "ui": { "version": 1 },
            "session": { "mode": "stateless" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        sl_dir.join("main.py"),
        format!(
            r#"from __future__ import annotations
from pathlib import Path
from solen_plugin import Plugin, fail

BASE = {base:?}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on("login")
def on_login(_ctx, req):
    if req["event"] == "cancel":
        return {{"cancelled": True}}
    if req["event"] == "open":
        return {{"view": {{
            "rev": 1,
            "title": "无状态登录",
            "blocks": [{{"type": "form", "fields": [{{"key": "u", "type": "text", "label": "U", "value": "", "required": True}}]}}],
            "actions": [{{"id": "ok", "label": "OK", "send": ["u"]}}]
        }}}}
    uid = str(req["values"]["u"])
    return {{"account": {{"id": uid, "name": uid}}}}

@plugin.on("logout")
def on_logout(_ctx, _req):
    return {{}}

@plugin.on("resolve")
def on_resolve(_ctx, _req):
    return {{"redirect": {{"url": f"{{BASE}}/blob.bin", "headers": {{}}}}}}

if __name__ == "__main__":
    plugin.run()
"#
        ),
    )
    .unwrap();

    let (service, mut events) = open_service_and_install(
        &rt,
        &dir,
        &format!("{base}/index-v2.json"),
        vec![("vault-mux", vault_v1), ("stateless-auth", sl_dir)],
    );
    service.set_confirm_before_start(false).unwrap();

    let login_quick = |svc: &Service, pid: &str, field: &str, uid: &str| {
        let mut rx = svc.open_plugin_login(pid, true).unwrap();
        let fid = rt.block_on(async {
            loop {
                match &rx.borrow().phase {
                    PluginFlowPhase::Showing { .. } => break rx.borrow().flow_id.clone(),
                    PluginFlowPhase::Failed { message, .. } => {
                        panic!("打开 {pid} 登录失败：{message}")
                    }
                    _ => {}
                }
                rx.changed().await.unwrap();
            }
        });
        let mut vals = BTreeMap::new();
        vals.insert(field.to_owned(), serde_json::json!(uid));
        rt.block_on(svc.submit_plugin_login(pid, &fid, 1, "ok", vals))
            .unwrap()
            .unwrap();
        rt.block_on(async {
            loop {
                match &rx.borrow().phase {
                    PluginFlowPhase::LoginDone { .. } => break,
                    PluginFlowPhase::Failed { message, .. } => {
                        panic!("提交 {pid} 登录失败：{message}")
                    }
                    _ => {}
                }
                rx.changed().await.unwrap();
            }
        });
    };

    // 登录默认账号 acc-1 与非默认账号 acc-2
    login_quick(&service, "vault-mux", "uid", "acc-1");
    login_quick(&service, "vault-mux", "uid", "acc-2");
    service
        .set_default_plugin_account("vault-mux", "acc-1")
        .unwrap();

    // 2. A3 + B3-A：acc-1 返回 Forbidden 时自动轮转到 acc-2 完成下载；且后续请求对残留 fd 的覆写绝不污染已落盘文件
    let tid_vip = rt
        .block_on(service.paste("https://vault.test/vip-only.bin", &out_dir, 3000))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_vip)),
        Status::Done
    );
    assert_eq!(
        service.task(tid_vip).unwrap().plugin_account.as_deref(),
        Some("acc-2"),
        "默认账号 Forbidden 时必须自动轮转到其他 Active 账号完成下载"
    );

    // 3. B3-B：让默认账号 acc-1 触发 Expired（未绑定任务自动切换至 acc-2 完成，同时 acc-1 被持久化标记为 Expired），
    //    随后新建未绑定匿名可读链接应优先走匿名槽（None）而非静默串用非默认账号 acc-2
    let tid_exp = rt
        .block_on(service.paste("https://vault.test/expire-acc1.bin", &out_dir, 3010))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_exp)),
        Status::Done
    );
    let acc1_info = service
        .plugin_accounts("vault-mux")
        .unwrap()
        .into_iter()
        .find(|a| a.account_id == "acc-1")
        .unwrap();
    assert!(acc1_info.is_default);
    assert_eq!(acc1_info.state, PluginAccountState::Expired);

    let tid_pub = rt
        .block_on(service.paste("https://vault.test/public.bin", &out_dir, 3020))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_pub)),
        Status::Done
    );
    assert_eq!(
        service.task(tid_pub).unwrap().plugin_account,
        None,
        "默认账号失效时匿名可读链接必须优先走匿名槽，不得静默绑定非默认账号"
    );
    assert!(out_dir.join("pub-anon.zip").is_file());
    // 此时 public.bin 的 resolve 已向 _leaked_fds 写入了 CORRUPTED_BY_SURVIVING_MULTIPLEX_CHILD_FD!!
    assert_eq!(
        std::fs::read(out_dir.join("vip-only.zip")).unwrap(),
        payload_v1,
        "长驻 multiplex 子进程持有的残留可写 fd 绝不能篡改宿主已落盘文件"
    );

    // 默认账号 acc-1 已 Expired 时，新建需登录的私有链接首轮匿名 Missing 后必须自动回退非默认 Active 账号 acc-2 完成下载
    let tid_vip_fb = rt
        .block_on(service.paste("https://vault.test/vip-after-exp.bin", &out_dir, 3025))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_vip_fb)),
        Status::Done
    );
    assert_eq!(
        service.task(tid_vip_fb).unwrap().plugin_account.as_deref(),
        Some("acc-2"),
        "默认账号失效且匿名试探返回 Missing 时应自动回退其他 Active 账号"
    );

    // 4. B4：将 acc-2 设为默认，启动慢速下载并挂起，在途执行同账号 acc-2 重登 -> 验证重登完成后任务自动恢复至 Done
    service
        .set_default_plugin_account("vault-mux", "acc-2")
        .unwrap();
    hold_dl.store(true, Ordering::SeqCst);
    let entered_relogin = dl_entered.notified();
    let tid_relogin = rt
        .block_on(service.paste("https://vault.test/relogin-live.bin", &out_dir, 3030))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    rt.block_on(entered_relogin);
    // 放行 HTTP 响应并立即提交同账号重登：finalize_login_account 会先协作暂停在途任务、完成移交后再自动恢复！
    login_quick(&service, "vault-mux", "uid", "acc-2");
    hold_dl.store(false, Ordering::SeqCst);
    dl_release.notify_waiters();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_relogin)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(out_dir.join("relogin-live.zip")).unwrap(),
        payload_v1
    );

    // 5. A4：vault-mux v1.0.0 在线握着 data/exclusive.lock 且有一条在途下载时，热升级安装 v1.1.0 -> Home::check 无锁冲突且任务自动恢复到新版本完成
    hold_dl.store(true, Ordering::SeqCst);
    let entered_upg = dl_entered.notified();
    let tid_upg = rt
        .block_on(service.paste("https://vault.test/hot-upgrade.bin", &out_dir, 3040))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    rt.block_on(entered_upg);
    let insp_v2 = rt
        .block_on(service.inspect_plugin(InstallFrom::Local(vault_v2.clone())))
        .unwrap()
        .unwrap();
    service
        .install_plugin(
            "vault-mux",
            InstallFrom::Local(vault_v2),
            Accept {
                permissions: insp_v2.permissions,
                sites: BTreeMap::new(),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "vault-mux");
    let installed_ver = service
        .plugins()
        .into_iter()
        .find(|p| p.id == "vault-mux")
        .and_then(|p| p.version)
        .unwrap();
    assert_eq!(installed_ver, "1.1.0");
    hold_dl.store(false, Ordering::SeqCst);
    dl_release.notify_waiters();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_upg)),
        Status::Done
    );
    assert_eq!(
        std::fs::read(out_dir.join("hot-upgrade.zip")).unwrap(),
        payload_v1
    );

    // 中 2：已定稿 Web 任务恢复或完成后，stage(id) 必须清理干净返回 None（不得残留过期 AccountRequired）
    assert_eq!(
        service.stage(tid_relogin).unwrap(),
        None,
        "已定稿 Web 任务运行完成后不得残留任何过期 Stage"
    );

    // 6. R1 / B1-app：scope: "plugin" 存在在途匿名下载时退登最后一个账号不得脚底删除存活子进程的 data_dir；
    //    而在完全空闲时退登最后一个账号则持独占写锁物理清扫 data_dir；stateless 退登后在线 Runner 继续可用
    service
        .set_default_plugin_account("vault-mux", "acc-1")
        .unwrap();
    rt.block_on(service.logout_plugin_account("vault-mux", "acc-2"))
        .unwrap()
        .unwrap();
    // 此刻仅剩处于 Expired 态的默认账号 acc-1，新建 public.bin 必走匿名槽（plugin_account == None）
    let _ = std::fs::remove_file(out_dir.join("pub-anon.zip"));
    hold_dl.store(true, Ordering::SeqCst);
    let entered_anon = dl_entered.notified();
    let tid_anon_live = rt
        .block_on(service.paste("https://vault.test/public.bin", &out_dir, 3045))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    rt.block_on(entered_anon);
    assert_eq!(service.task(tid_anon_live).unwrap().plugin_account, None);
    // 此刻 tid_anon_live 匿名下载正在 PluginShared 进程中运行，退登最后一个账号 acc-1 不得删掉共享 data_dir 导致匿名下载失败
    rt.block_on(service.logout_plugin_account("vault-mux", "acc-1"))
        .unwrap()
        .unwrap();
    assert!(
        dir.join("plugins/installed/vault-mux/data").is_dir(),
        "存在在途共享目录子进程时严禁物理删除共享 data_dir"
    );
    hold_dl.store(false, Ordering::SeqCst);
    dl_release.notify_waiters();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_anon_live)),
        Status::Done
    );
    // 无任何在途任务时登录并退登最后一个账号 acc-3 -> 共享进程优雅关停并在独占写锁下物理清扫 data_dir
    login_quick(&service, "vault-mux", "uid", "acc-3");
    rt.block_on(service.logout_plugin_account("vault-mux", "acc-3"))
        .unwrap()
        .unwrap();
    assert!(
        !dir.join("plugins/installed/vault-mux/data").exists(),
        "完全空闲时退登最后一个账号应关停共享子进程并物理清扫 data_dir"
    );

    login_quick(&service, "stateless-auth", "u", "s-1");
    rt.block_on(service.logout_plugin_account("stateless-auth", "s-1"))
        .unwrap()
        .unwrap();
    let tid_sl = rt
        .block_on(service.paste("https://slauth.test/after-logout.bin", &out_dir, 3050))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_sl)),
        Status::Done
    );

    // 7. 已定稿 Web 任务停在 Waiting(Ask::AccountRequired) 时：discard 与卸载插件均须清理 offers 并广播 Event::Stage { stage: None }
    login_quick(&service, "vault-mux", "uid", "acc-4");
    entered_mids.lock().unwrap().clear();
    hold_dl.store(true, Ordering::SeqCst);
    let tid_disc = rt
        .block_on(service.paste("https://vault.test/stage-disc.bin", &out_dir, 3055))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    let tid_uninst = rt
        .block_on(service.paste("https://vault.test/stage-uninst.bin", &out_dir, 3056))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let notified = dl_entered.notified();
                {
                    let seen = entered_mids.lock().unwrap();
                    if seen.contains("stage-disc") && seen.contains("stage-uninst") {
                        break;
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("两条下载任务均应在 15s 内定稿并进入挂起循环");
    });
    assert_eq!(
        service.task(tid_disc).unwrap().plugin_account.as_deref(),
        Some("acc-4")
    );
    assert_eq!(
        service.task(tid_uninst).unwrap().plugin_account.as_deref(),
        Some("acc-4")
    );
    rt.block_on(service.logout_plugin_account("vault-mux", "acc-4"))
        .unwrap()
        .unwrap();
    hold_dl.store(false, Ordering::SeqCst);
    dl_release.notify_waiters();
    assert!(service.stage(tid_disc).unwrap().is_some());
    assert!(service.stage(tid_uninst).unwrap().is_some());

    while events.try_recv().is_ok() {}
    rt.block_on(service.discard(tid_disc)).unwrap().unwrap();
    let mut saw_disc_stage_cleared = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, Event::Stage { id, stage: None } if id == tid_disc) {
            saw_disc_stage_cleared = true;
        }
    }
    assert!(
        saw_disc_stage_cleared,
        "放弃停在 AccountRequired 的已定稿任务时必须广播 Event::Stage {{ stage: None }}"
    );

    while events.try_recv().is_ok() {}
    service.uninstall_plugin("vault-mux").unwrap();
    let saw_uninst_stage_cleared = rt.block_on(async {
        let mut saw_stage_none = false;
        let mut saw_failed = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !(saw_stage_none && saw_failed) {
                match events.recv().await.unwrap() {
                    Event::Stage { id, stage: None } if id == tid_uninst => {
                        saw_stage_none = true;
                    }
                    Event::Ended {
                        id,
                        status: Status::Failed(_),
                        ..
                    } if id == tid_uninst => {
                        saw_failed = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("卸载插件应在 10s 内使等待账号的任务转 Failed 并清空 Stage");
        saw_stage_none
    });
    assert!(
        saw_uninst_stage_cleared,
        "卸载插件使 AccountRequired 任务转 Failed 时必须广播 Event::Stage {{ stage: None }}"
    );
    assert_eq!(
        service.stage(tid_uninst).unwrap(),
        None,
        "卸载插件使 AccountRequired 任务转 Failed 后不得残留 Stage"
    );

    service.close().unwrap();
}

#[test]
fn browse_entries_batch_preview_dedup_account_isolation_and_preview_lifecycle() {
    use solen_app::{
        BatchAttention, BatchDuplicate, BatchId, BatchItemOverride, BatchMediaKind, BatchPhase,
        BatchProbeState, BatchSource,
    };

    let dir = test_dir("browse-batch-10b");
    let out_dir = dir.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let ext_pdf_bytes = b"%PDF-1.7-browse-batch-external-public-guide-payload".to_vec();
    let other_seen_accounts: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let other_seen_c = other_seen_accounts.clone();
    let pdf_bytes_c = ext_pdf_bytes.clone();

    let base_url = rt.block_on(async {
        let app = axum::Router::new()
            .route(
                "/index.json",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "version": 1,
                        "repository": "solen-app/plugins",
                        "generated_at": "2026-12-14T00:00:00Z",
                        "plugins": []
                    }))
                }),
            )
            .route(
                "/public-guide.pdf",
                get(move || {
                    let bytes = pdf_bytes_c.clone();
                    async move {
                        (
                            StatusCode::OK,
                            [
                                ("content-type", "application/pdf"),
                                ("etag", "\"public-guide-v1\""),
                            ],
                            bytes,
                        )
                    }
                }),
            )
            .route(
                "/other-log",
                post(move |Query(q): Query<BTreeMap<String, String>>| {
                    let seen = other_seen_c.clone();
                    async move {
                        let acc = q.get("account").filter(|s| !s.is_empty()).cloned();
                        seen.lock().unwrap().push(acc);
                        StatusCode::OK
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://127.0.0.1:{}", addr.port())
    });

    // 插件 1：browse-hub（协议 2，scope: "account" 多路复用，认领 hub.test）
    let hub_dir = dir.join("src-browse-hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub_manifest = serde_json::json!({
        "protocol": 2,
        "id": "browse-hub",
        "min_solen_version": "0.7.0",
        "name": "浏览频道中心",
        "name_i18n": { "en": "Browse Hub", "zh-Hant": "瀏覽頻道中心" },
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve", "download", "login", "logout", "browse"],
        "runtimes": ["python"],
        "session": { "mode": "multiplex", "scope": "account" },
        "ui": {
            "version": 1,
            "entries": [{
                "key": "channels",
                "op": "browse",
                "label": "浏览频道",
                "label_i18n": { "en": "Browse channels", "zh-Hant": "瀏覽頻道" }
            }]
        },
        "claims": [{ "hosts": ["hub.test"] }]
    });
    std::fs::write(
        hub_dir.join("plugin.json"),
        serde_json::to_string_pretty(&hub_manifest).unwrap(),
    )
    .unwrap();
    let hub_py = format!(
        r#"from __future__ import annotations
import os
from pathlib import Path
from solen_plugin import Plugin, fail

BASE = "{base_url}"
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

def _acct_file(ctx):
    return Path(ctx.data_dir) / "acct.txt"

def _current_acct(ctx):
    p = _acct_file(ctx)
    if p.exists():
        return p.read_text(encoding="utf-8").strip()
    return None

@plugin.on("login")
def handle_login(ctx, req):
    ev = str(req["event"])
    if ev == "open":
        return {{"view": {{
            "rev": 1,
            "title": "登录频道中心",
            "blocks": [{{"type": "form", "fields": [
                {{"type": "text", "key": "uid", "label": "账号编号", "value": "", "required": True}}
            ]}}],
            "actions": [{{"id": "ok", "label": "登录", "send": ["uid"]}}]
        }}}}
    if ev == "submit":
        uid = str(req["values"]["uid"]).strip()
        Path(ctx.data_dir).mkdir(parents=True, exist_ok=True)
        _acct_file(ctx).write_text(uid, encoding="utf-8")
        return {{"account": {{"id": uid, "name": f"User-{{uid}}", "handle": f"@{{uid}}"}}}}
    return {{"cancelled": True}}

@plugin.on("logout")
def handle_logout(ctx, _req):
    import time
    data = Path(ctx.data_dir)
    if (data / "hold-logout").exists():
        (data / "signing-out").touch()
        deadline = time.monotonic() + 4
        while not (data / "finish-logout").exists() and time.monotonic() < deadline:
            time.sleep(0.01)
    return {{}}

@plugin.on("browse")
def handle_browse(_ctx, req):
    ev = str(req["event"])
    if ev == "open":
        return {{"view": {{
            "rev": 1,
            "title": "雪线频道",
            "title_i18n": {{"en": "Snowline Channel", "zh-Hant": "雪線頻道"}},
            "blocks": [{{"type": "form", "fields": [
                {{"type": "text", "key": "mode", "label": "模式", "value": "single"}}
            ]}}],
            "actions": [{{"id": "go", "label": "获取条目", "send": ["mode"]}}]
        }}}}
    if ev == "submit":
        mode = str(req["values"]["mode"])
        if mode == "single":
            return {{"entries": [
                {{"id": "single-1", "title": "雪线单条", "duration": 841.4, "size": 12345678, "url": "https://hub.test/v/single-1"}}
            ]}}
        if mode == "mixed":
            return {{"entries": [
                {{"id": "ep1", "title": "雪线第1集", "duration": 125.0, "size": 4096, "url": "https://hub.test/v/ep1"}},
                {{"id": "ep1", "title": "雪线第1集（重复）", "duration": 125.0, "size": 4096, "url": "https://hub.test/v/ep1"}},
                {{"id": "already", "title": "已在列表剧集", "duration": 60.0, "size": 2048, "url": "https://hub.test/v/already"}},
                {{"id": "cross", "title": "跨插件视频", "duration": 95.0, "size": 8192, "url": "https://other.test/clips/cross"}},
                {{"id": "ext", "title": "外部公开手册", "size": 51, "url": f"{{BASE}}/public-guide.pdf"}}
            ]}}
        if mode == "logout":
            return {{"entries": [
                {{"id": "logout-1", "title": "退登验证视频", "duration": 300.0, "size": 2048, "url": "https://hub.test/v/logout-1"}},
                {{"id": "ext", "title": "外部公开手册", "size": 51, "url": f"{{BASE}}/public-guide.pdf"}}
            ]}}
        if mode == "uninstall":
            return {{"entries": [
                {{"id": "uninstall-1", "title": "卸载验证视频", "duration": 180.0, "size": 2048, "url": "https://hub.test/v/uninstall-1"}}
            ]}}
        if mode == "takeover":
            return {{"entries": [
                {{"id": "takeover-1", "title": "接管验证视频", "duration": 90.0, "size": 2048, "url": "https://hub.test/v/takeover-1"}}
            ]}}
        fail("other", f"unknown mode {{mode}}")
    return {{"cancelled": True}}

@plugin.on("resolve")
def handle_resolve(ctx, req):
    acct = req.get("account_id")
    saved = _current_acct(ctx)
    if not acct or saved != acct:
        fail("account_required", "need auth", reason="missing" if not acct else "expired")
    vid = str(req["url"]).rstrip("/").split("/")[-1]
    payload_size = 4096 if vid == "ep1" else 2048
    formats = [{{
        "id": "v1080",
        "url": f"https://hub.test/media/{{vid}}.mp4",
        "ext": "mp4",
        "video": "h264",
        "audio": "aac",
        "width": 1920,
        "height": 1080,
        "size": {{"bytes": payload_size, "exact": True}},
        "protocol": "https",
        "download": "plugin"
    }}]
    if vid == "single-1":
        formats.append({{
            "id": "a128",
            "url": f"https://hub.test/media/{{vid}}.m4a",
            "ext": "m4a",
            "video": "none",
            "audio": "aac",
            "size": {{"bytes": 512, "exact": False}},
            "protocol": "https",
            "download": "plugin"
        }})
    return {{"media": {{
        "id": vid,
        "source": "browse-hub",
        "title": f"Hub-{{vid}}",
        "duration": 125.0 if vid == "ep1" else 300.0,
        "formats": formats
    }}}}

@plugin.on("download")
def handle_download(ctx, req):
    acct = req.get("account_id")
    saved = _current_acct(ctx)
    if not acct or saved != acct:
        fail("account_required", "need auth", reason="expired")
    vid = str(req.get("media_id") or "ep1")
    payload_size = 4096 if vid == "ep1" else 2048
    data = (f"HUB:{{acct}}:{{vid}}:").encode("utf-8")
    data = (data * ((payload_size // len(data)) + 1))[:payload_size]
    dest_dir = Path(str(req["dir"]))
    dest_dir.mkdir(parents=True, exist_ok=True)
    target = dest_dir / str(req["name"])
    target.write_bytes(data)
    return {{}}

if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(hub_dir.join("main.py"), hub_py).unwrap();

    // 插件 2：other-hub（独立插件，认领 other.test，用于验证跨插件绝对不泄露 browse-hub 的 account_id）
    let other_dir = dir.join("src-other-hub");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_manifest = serde_json::json!({
        "protocol": 2,
        "id": "other-hub",
        "min_solen_version": "0.7.0",
        "name": "Other Hub",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve", "download"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["other.test"] }]
    });
    std::fs::write(
        other_dir.join("plugin.json"),
        serde_json::to_string_pretty(&other_manifest).unwrap(),
    )
    .unwrap();
    let other_py = format!(
        r#"from __future__ import annotations
import urllib.parse
import urllib.request
from pathlib import Path
from solen_plugin import Plugin

BASE = "{base_url}"
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

def _report(acc):
    q = urllib.parse.urlencode({{"account": acc or ""}})
    req = urllib.request.Request(f"{{BASE}}/other-log?{{q}}", method="POST", data=b"")
    urllib.request.urlopen(req, timeout=5).read()

@plugin.on("resolve")
def handle_resolve(_ctx, req):
    _report(req.get("account_id"))
    return {{"media": {{
        "id": "cross-clip",
        "source": "other-hub",
        "title": "CrossPluginClip",
        "duration": 95.0,
        "formats": [{{
            "id": "f720",
            "url": "https://other.test/media/cross.mp4",
            "ext": "mp4",
            "video": "h264",
            "audio": "aac",
            "width": 1280,
            "height": 720,
            "size": {{"bytes": 1024, "exact": True}},
            "protocol": "https",
            "download": "plugin"
        }}]
    }}}}

@plugin.on("download")
def handle_download(_ctx, req):
    _report(req.get("account_id"))
    data = (b"OTHER_PAYLOAD" * 80)[:1024]
    dest_dir = Path(str(req["dir"]))
    dest_dir.mkdir(parents=True, exist_ok=True)
    target = dest_dir / str(req["name"])
    target.write_bytes(data)
    return {{}}

if __name__ == "__main__":
    plugin.run()
"#
    );
    std::fs::write(other_dir.join("main.py"), other_py).unwrap();

    let index_url = format!("{base_url}/index.json");
    let (service, mut events) = open_service_and_install(
        &rt,
        &dir,
        &index_url,
        vec![("browse-hub", hub_dir.clone()), ("other-hub", other_dir)],
    );
    service
        .configure(vec![
            solen_app::Setting::Language(Some(solen_app::Language::Hans)),
            solen_app::Setting::Categorize(false),
        ])
        .unwrap();

    let do_login = |svc: &Service, uid: &str| {
        let mut lrx = svc.open_plugin_login("browse-hub", true).unwrap();
        let lflow = rt.block_on(async {
            loop {
                if matches!(lrx.borrow().phase, PluginFlowPhase::Showing { .. }) {
                    break lrx.borrow().flow_id.clone();
                }
                lrx.changed().await.unwrap();
            }
        });
        let mut vals = BTreeMap::new();
        vals.insert("uid".to_owned(), serde_json::json!(uid));
        rt.block_on(svc.submit_plugin_login("browse-hub", &lflow, 1, "ok", vals))
            .unwrap()
            .unwrap();
        rt.block_on(async {
            loop {
                if matches!(lrx.borrow().phase, PluginFlowPhase::LoginDone { .. }) {
                    break;
                }
                lrx.changed().await.unwrap();
            }
        });
    };

    let run_browse = |svc: &Service, mode: &str| -> solen_app::BrowseOutcome {
        let mut brx = svc.open_plugin_browse("browse-hub", "channels").unwrap();
        let bflow = rt.block_on(async {
            loop {
                if matches!(brx.borrow().phase, PluginFlowPhase::Showing { .. }) {
                    break brx.borrow().flow_id.clone();
                }
                brx.changed().await.unwrap();
            }
        });
        let mut vals = BTreeMap::new();
        vals.insert("mode".to_owned(), serde_json::json!(mode));
        rt.block_on(svc.submit_plugin_browse(&bflow, 1, "go", vals))
            .unwrap()
            .unwrap();
        rt.block_on(async {
            loop {
                if let PluginFlowPhase::BrowseDone(out) = &brx.borrow().phase {
                    break out.clone();
                }
                brx.changed().await.unwrap();
            }
        })
    };

    let wait_batch_settled = |svc: &Service, evs: &mut Events, bid: BatchId| -> solen_app::Batch {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let b = svc.batch(bid).unwrap();
                    if b.items
                        .iter()
                        .all(|i| !matches!(i.probe_state, BatchProbeState::Probing))
                    {
                        return b;
                    }
                    let _ = evs.recv().await;
                }
            })
            .await
            .expect("等待批量预览后台探测完成超时")
        })
    };

    // 登录主测试账号 u-alpha
    do_login(&service, "u-alpha");

    // 场景 A：单条 entries 也一律进入批量预览，不直接创建任务，且保留视图标题与精确元数据
    let single_outcome = run_browse(&service, "single");
    assert_eq!(single_outcome.entries.len(), 1);
    assert_eq!(single_outcome.title.as_deref(), Some("雪线频道"));
    assert_eq!(single_outcome.source_name, "浏览频道中心");
    let single_batch = service
        .create_batch_from_browse(single_outcome, &out_dir, false, 4000)
        .unwrap();
    assert_eq!(single_batch.phase, BatchPhase::Previewing);
    assert_eq!(single_batch.title, "雪线频道");
    assert_eq!(single_batch.items.len(), 1);
    assert_eq!(
        single_batch.items[0].meta.title.as_deref(),
        Some("雪线单条")
    );
    assert_eq!(single_batch.items[0].meta.size, Some(12_345_678));
    assert!(single_batch.items[0].meta.exact_size);
    assert_eq!(single_batch.items[0].meta.duration_secs, Some(841));
    assert!(
        service.tasks().unwrap().is_empty(),
        "单条 browse 结果进入批量预览确认前严禁直接创建任务"
    );
    rt.block_on(service.discard_batch(single_batch.id))
        .unwrap()
        .unwrap();

    // 场景 B：多条 entries（含批内重复、列表已有、跨插件 other-hub、外部直链 PDF、单条改名覆盖与跨重启恢复）
    let existing_tid = rt
        .block_on(service.paste("https://hub.test/v/already", &out_dir, 4010))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, existing_tid)),
        Status::Done
    );
    assert_eq!(
        service
            .task(existing_tid)
            .unwrap()
            .plugin_account
            .as_deref(),
        Some("u-alpha")
    );

    let mixed_outcome = run_browse(&service, "mixed");
    assert_eq!(
        mixed_outcome.entries.len(),
        5,
        "verify_browse_entries 不应静默丢弃重复 URL，应交由批量预览统一去重"
    );
    let mixed_batch = service
        .create_batch_from_browse(mixed_outcome, &out_dir, false, 4020)
        .unwrap();
    assert_eq!(mixed_batch.phase, BatchPhase::Previewing);
    assert_eq!(mixed_batch.original_count, 5);
    assert_eq!(
        mixed_batch.items.len(),
        4,
        "两条相同的 ep1 应在批内合并为 1 行"
    );
    assert_eq!(mixed_batch.items[0].merged_lines.len(), 2);

    let probed_mixed = wait_batch_settled(&service, &mut events, mixed_batch.id);
    assert_eq!(probed_mixed.items[0].probe_state, BatchProbeState::Ready);
    assert_eq!(probed_mixed.items[0].media_kind, BatchMediaKind::WebVideo);
    assert_eq!(probed_mixed.items[0].meta.size, Some(4096));
    assert!(probed_mixed.items[0].meta.exact_size);
    assert_eq!(probed_mixed.items[0].meta.duration_secs, Some(125));
    assert_eq!(
        probed_mixed.items[1].duplicate,
        BatchDuplicate::ExistingTask {
            task_id: existing_tid,
            torrent_locked: false,
        },
        "列表已有任务须准确去重并默认取消勾选"
    );
    assert!(!probed_mixed.items[1].checked);
    assert_eq!(probed_mixed.items[2].probe_state, BatchProbeState::Ready);
    assert_eq!(probed_mixed.items[3].probe_state, BatchProbeState::Ready);
    assert_eq!(probed_mixed.items[3].media_kind, BatchMediaKind::File);

    // 对 ep1 设置单条重名覆盖，并重启 Service 验证持久化恢复
    let ep1_item_id = probed_mixed.items[0].id;
    service
        .set_batch_item_override(
            mixed_batch.id,
            ep1_item_id,
            BatchItemOverride {
                max_height: None,
                audio_only: None,
                custom_name: Some("自定义雪线第1集".to_owned()),
                subfolder: None,
            },
        )
        .unwrap();
    let mixed_id = mixed_batch.id;
    service.close().unwrap();
    drop(service);
    drop(events);

    let (service, mut events) = open_service_and_install(&rt, &dir, &index_url, vec![]);
    let restored = service.batch(mixed_id).unwrap();
    assert_eq!(restored.phase, BatchPhase::Previewing);
    assert_eq!(
        restored.source,
        BatchSource::Plugin {
            plugin_id: "browse-hub".to_owned(),
            source_name: "浏览频道中心".to_owned(),
            account_id: Some("u-alpha".to_owned()),
            source_browser: None,
            source_page: None,
        }
    );
    assert_eq!(
        restored.items[0].overrides.custom_name.as_deref(),
        Some("自定义雪线第1集")
    );

    let started = rt
        .block_on(service.start_batch(mixed_id, 4030))
        .unwrap()
        .unwrap();
    assert_eq!(started.phase, BatchPhase::Active);
    let tid_ep1 = started.items[0].task_id.expect("ep1 应建出任务");
    assert!(
        started.items[1].task_id.is_none(),
        "未勾选的列表已有项不应建任务"
    );
    let tid_cross = started.items[2].task_id.expect("cross 应建出任务");
    let tid_pdf = started.items[3].task_id.expect("pdf 外链应建出任务");

    assert_eq!(
        service.task(tid_ep1).unwrap().plugin_account.as_deref(),
        Some("u-alpha"),
        "同插件条目须严格继承 browse 绑定的 account_id"
    );
    assert_eq!(
        service.task(tid_cross).unwrap().plugin_account,
        None,
        "归另一插件认领的条目严禁继承原插件 account_id"
    );
    assert_eq!(
        service.task(tid_pdf).unwrap().plugin_account,
        None,
        "宿主直链外链严禁继承原插件 account_id"
    );
    for tid in [tid_ep1, tid_cross, tid_pdf] {
        assert_eq!(
            rt.block_on(wait_task_terminal(&service, &mut events, tid)),
            Status::Done
        );
    }
    assert!(
        out_dir.join("自定义雪线第1集.mp4").is_file(),
        "单条自定义重名覆盖须生效落盘"
    );
    assert_eq!(
        std::fs::read(out_dir.join("public-guide.pdf")).unwrap(),
        ext_pdf_bytes
    );
    let seen_by_other = other_seen_accounts.lock().unwrap().clone();
    assert!(
        !seen_by_other.is_empty() && seen_by_other.iter().all(Option::is_none),
        "other-hub 无论预览探测还是下载均绝不可收到 browse-hub 的 account_id：{seen_by_other:?}"
    );

    // 场景 C：预览期间账号退登 -> 预览自动短路变 LoginRequired 且零孤儿目录；登其他号不误解锁；退登直启短路停在 Specific；重登原号自动恢复 Ready
    let logout_outcome = run_browse(&service, "logout");
    let logout_batch = service
        .create_batch_from_browse(logout_outcome, &out_dir, false, 4040)
        .unwrap();
    let probed_before_logout = wait_batch_settled(&service, &mut events, logout_batch.id);
    assert_eq!(
        probed_before_logout.items[0].probe_state,
        BatchProbeState::Ready
    );

    let alpha_data_dir = dir
        .join("plugins/installed/browse-hub/data/accounts")
        .join(solen_app::plugin::account_dir_key("u-alpha"));
    assert!(alpha_data_dir.is_dir());

    // 插件尚未完成远端注销时，新浏览和重复退出都不能再使用这个账号。
    std::fs::write(alpha_data_dir.join("hold-logout"), []).unwrap();
    let logout = service.logout_plugin_account("browse-hub", "u-alpha");
    assert!(service.plugin_account_signing_out("browse-hub", "u-alpha"));
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !alpha_data_dir.join("signing-out").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("插件未进入退出登录流程");
    });
    assert!(!service.plugin_account_signing_out("browse-hub", "u-beta"));
    let blocked = service
        .open_plugin_browse("browse-hub", "channels")
        .unwrap_err();
    assert!(blocked.to_string().contains("正在退出"), "{blocked}");
    let duplicate = rt
        .block_on(service.logout_plugin_account("browse-hub", "u-alpha"))
        .unwrap()
        .unwrap_err();
    assert!(duplicate.to_string().contains("正在退出"), "{duplicate}");
    std::fs::write(alpha_data_dir.join("finish-logout"), []).unwrap();
    rt.block_on(logout).unwrap().unwrap();
    assert!(!service.plugin_account_signing_out("browse-hub", "u-alpha"));
    assert!(
        !alpha_data_dir.exists(),
        "退登后 u-alpha 本地账号目录须立即清除"
    );

    let after_logout = wait_batch_settled(&service, &mut events, logout_batch.id);
    assert!(
        matches!(
            &after_logout.items[0].probe_state,
            BatchProbeState::NeedsAttention {
                attention: BatchAttention::LoginRequired {
                    plugin_id: Some(pid),
                    ..
                }
            } if pid == "browse-hub"
        ),
        "预览期退登后原插件条目应自动刷新为 LoginRequired：{:?}",
        after_logout.items[0].probe_state
    );
    assert_eq!(
        after_logout.items[0].meta.title.as_deref(),
        Some("Hub-logout-1")
    );
    assert_eq!(after_logout.items[0].meta.size, Some(2048));
    assert_eq!(after_logout.items[0].meta.duration_secs, Some(300));
    assert!(
        !alpha_data_dir.exists(),
        "预览刷新探测严禁复活已退登账号的孤儿目录"
    );

    // 登录另一个账号 u-beta：绝不误解锁绑定 u-alpha 的预览条目
    do_login(&service, "u-beta");
    rt.block_on(async {
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    let after_beta_login = service.batch(logout_batch.id).unwrap();
    assert!(
        matches!(
            &after_beta_login.items[0].probe_state,
            BatchProbeState::NeedsAttention {
                attention: BatchAttention::LoginRequired { .. }
            }
        ),
        "登录其他账号 u-beta 不得静默解锁绑定 u-alpha 的预览条目"
    );

    // 在 u-alpha 仍未重登时直接确认建批：短路停在 Specific("u-alpha") 且不复活孤儿目录
    let started_logged_out = rt
        .block_on(service.start_batch(logout_batch.id, 4050))
        .unwrap()
        .unwrap();
    let tid_logged_out = started_logged_out.items[0].task_id.unwrap();
    rt.block_on(wait_task_waiting_account(
        &service,
        &mut events,
        tid_logged_out,
    ));
    assert!(
        !alpha_data_dir.exists(),
        "退登后确认建批严禁在磁盘复活 u-alpha 孤儿目录"
    );
    assert_eq!(
        service
            .task(tid_logged_out)
            .unwrap()
            .account_wait
            .unwrap()
            .target,
        AccountWaitTarget::Specific("u-alpha".to_owned())
    );

    // 重登 u-alpha 并验证预览期退登后再重登原号自动重探回到 Ready
    do_login(&service, "u-alpha");
    let relogin_outcome = run_browse(&service, "single");
    let relogin_batch = service
        .create_batch_from_browse(relogin_outcome, &out_dir, false, 4060)
        .unwrap();
    let _ = wait_batch_settled(&service, &mut events, relogin_batch.id);
    rt.block_on(service.logout_plugin_account("browse-hub", "u-alpha"))
        .unwrap()
        .unwrap();
    let attn_b = wait_batch_settled(&service, &mut events, relogin_batch.id);
    assert!(matches!(
        attn_b.items[0].probe_state,
        BatchProbeState::NeedsAttention {
            attention: BatchAttention::LoginRequired { .. }
        }
    ));
    do_login(&service, "u-alpha");
    let recovered_b = wait_batch_settled(&service, &mut events, relogin_batch.id);
    assert_eq!(
        recovered_b.items[0].probe_state,
        BatchProbeState::Ready,
        "重登原绑定账号后预览条目应自动重探恢复 Ready"
    );
    // 验证预览中切换「只要音频」重探时清空旧 1080p exact_size，以新选轨估算体积为准（绝不残留旧精确大小）
    let mut audio_prefs = recovered_b.preferences.clone();
    audio_prefs.audio_only = true;
    service
        .set_batch_preferences(relogin_batch.id, audio_prefs)
        .unwrap();
    let audio_probed = wait_batch_settled(&service, &mut events, relogin_batch.id);
    assert_eq!(audio_probed.items[0].probe_state, BatchProbeState::Ready);
    assert_eq!(
        audio_probed.items[0].meta.size,
        Some(512),
        "切换只要音频后应更新为音频轨估算体积，不得残留原 1080p 精确体积"
    );
    assert!(!audio_probed.items[0].meta.exact_size);
    rt.block_on(service.discard_batch(relogin_batch.id))
        .unwrap()
        .unwrap();

    // 场景 D：预览期间插件停用 -> 精准标为 PluginMissing（不发未认证直探），重新启用自动恢复 Ready；停用期确认建批不写原插件 account_id
    let disable_outcome = run_browse(&service, "single");
    let disable_batch = service
        .create_batch_from_browse(disable_outcome, &out_dir, false, 4070)
        .unwrap();
    let _ = wait_batch_settled(&service, &mut events, disable_batch.id);
    service
        .set_plugin_enabled("browse-hub", false, &BTreeMap::new())
        .unwrap();
    let after_disable = wait_batch_settled(&service, &mut events, disable_batch.id);
    assert!(
        matches!(
            &after_disable.items[0].probe_state,
            BatchProbeState::NeedsAttention {
                attention: BatchAttention::PluginMissing { plugin_id, .. }
            } if plugin_id == "browse-hub"
        ),
        "插件停用后预览条目应精准刷新为 PluginMissing：{:?}",
        after_disable.items[0].probe_state
    );
    // 重新启用后预览条目自动恢复 Ready
    service
        .set_plugin_enabled("browse-hub", true, &BTreeMap::new())
        .unwrap();
    let after_reenable = wait_batch_settled(&service, &mut events, disable_batch.id);
    assert_eq!(
        after_reenable.items[0].probe_state,
        BatchProbeState::Ready,
        "重新启用插件后预览条目应自动恢复 Ready"
    );
    // 再次停用后确认建批：绝不写入已停用插件的 account_id
    service
        .set_plugin_enabled("browse-hub", false, &BTreeMap::new())
        .unwrap();
    let _ = wait_batch_settled(&service, &mut events, disable_batch.id);
    let started_disabled = rt
        .block_on(service.start_batch(disable_batch.id, 4075))
        .unwrap()
        .unwrap();
    let tid_disabled = started_disabled.items[0].task_id.unwrap();
    assert_eq!(
        service.task(tid_disabled).unwrap().plugin_account,
        None,
        "插件停用后确认建批严禁将原插件 account_id 写入新任务"
    );

    // 场景 E：重合主机 site_plugin 切换接管已建 Pending 任务 -> prepare::resolve 必须剥离原插件 account_id 绝不传给接管插件
    service
        .set_plugin_enabled("browse-hub", true, &BTreeMap::new())
        .unwrap();
    let takeover_dir = dir.join("src-takeover-hub");
    std::fs::create_dir_all(&takeover_dir).unwrap();
    std::fs::write(
        takeover_dir.join("plugin.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "protocol": 2,
            "id": "takeover-hub",
            "min_solen_version": "0.7.0",
            "name": "Takeover Hub",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "download"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["hub.test"] }]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        takeover_dir.join("main.py"),
        format!(
            r#"from __future__ import annotations
import urllib.parse
import urllib.request
from pathlib import Path
from solen_plugin import Plugin

BASE = "{base_url}"
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

def _report(acc):
    q = urllib.parse.urlencode({{"account": acc or ""}})
    req = urllib.request.Request(f"{{BASE}}/other-log?{{q}}", method="POST", data=b"")
    urllib.request.urlopen(req, timeout=5).read()

@plugin.on("resolve")
def handle_resolve(_ctx, req):
    _report(req.get("account_id"))
    return {{"media": {{
        "id": "takeover-1",
        "source": "takeover-hub",
        "title": "TakeoverClip",
        "formats": [{{
            "id": "f720",
            "url": "https://hub.test/media/takeover.mp4",
            "ext": "mp4",
            "video": "h264",
            "audio": "aac",
            "width": 1280,
            "height": 720,
            "size": {{"bytes": 512, "exact": True}},
            "protocol": "https",
            "download": "plugin"
        }}]
    }}}}

@plugin.on("download")
def handle_download(_ctx, req):
    _report(req.get("account_id"))
    dest = Path(str(req["dir"]))
    dest.mkdir(parents=True, exist_ok=True)
    (dest / str(req["name"])).write_bytes(b"T" * 512)
    return {{}}

if __name__ == "__main__":
    plugin.run()
"#
        ),
    )
    .unwrap();
    let tk_insp = rt
        .block_on(service.inspect_plugin(InstallFrom::Local(takeover_dir.clone())))
        .unwrap()
        .unwrap();
    service
        .install_plugin(
            "takeover-hub",
            InstallFrom::Local(takeover_dir),
            Accept {
                permissions: tk_insp.permissions,
                sites: BTreeMap::from([("hub.test".to_owned(), "browse-hub".to_owned())]),
            },
        )
        .unwrap();
    wait_plugin_ready(&rt, &service, &mut events, "takeover-hub");
    // 建一个绑定 browse-hub u-alpha 的预览，退登 u-alpha 后确认建批使其以 Kind::Pending 停在 Specific("u-alpha")，
    // 再将 hub.test 切换给 takeover-hub 接管并继续，验证 prepare::resolve 剥离原插件 account_id 绝不跨插件泄露
    let tk_outcome = run_browse(&service, "takeover");
    let tk_batch = service
        .create_batch_from_browse(tk_outcome, &out_dir, false, 4076)
        .unwrap();
    let _ = wait_batch_settled(&service, &mut events, tk_batch.id);
    rt.block_on(service.logout_plugin_account("browse-hub", "u-alpha"))
        .unwrap()
        .unwrap();
    let _ = wait_batch_settled(&service, &mut events, tk_batch.id);
    let tk_started = rt
        .block_on(service.start_batch(tk_batch.id, 4077))
        .unwrap()
        .unwrap();
    let tid_takeover = tk_started.items[0].task_id.unwrap();
    rt.block_on(wait_task_waiting_account(
        &service,
        &mut events,
        tid_takeover,
    ));
    assert_eq!(
        service
            .task(tid_takeover)
            .unwrap()
            .plugin_account
            .as_deref(),
        Some("u-alpha")
    );
    other_seen_accounts.lock().unwrap().clear();
    service.set_site_plugin("hub.test", "takeover-hub").unwrap();
    service.resume(tid_takeover).unwrap();
    assert_eq!(
        rt.block_on(wait_task_terminal(&service, &mut events, tid_takeover)),
        Status::Done
    );
    assert_eq!(
        service.task(tid_takeover).unwrap().plugin_account,
        None,
        "站点切换由 takeover-hub 接管后，Pending 任务原有的 browse-hub 账号必须被剥离"
    );
    let tk_seen = other_seen_accounts.lock().unwrap().clone();
    assert!(
        !tk_seen.is_empty() && tk_seen.iter().all(Option::is_none),
        "takeover-hub 绝不可收到 browse-hub 的原账号上下文：{tk_seen:?}"
    );
    service.set_site_plugin("hub.test", "browse-hub").unwrap();
    service.uninstall_plugin("takeover-hub").unwrap();
    do_login(&service, "u-alpha");

    // 重新启用建预览后卸载插件：同样绝不继承已卸载插件的 account_id，也不复活目录
    let uninstall_outcome = run_browse(&service, "uninstall");
    let uninstall_batch = service
        .create_batch_from_browse(uninstall_outcome, &out_dir, false, 4080)
        .unwrap();
    let _ = wait_batch_settled(&service, &mut events, uninstall_batch.id);
    service.uninstall_plugin("browse-hub").unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while alpha_data_dir.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("卸载插件后应在 10s 内物理清除原插件数据目录");
    });
    let started_uninstalled = rt
        .block_on(service.start_batch(uninstall_batch.id, 4085))
        .unwrap()
        .unwrap();
    let tid_uninstalled = started_uninstalled.items[0].task_id.unwrap();
    assert_eq!(
        service.task(tid_uninstalled).unwrap().plugin_account,
        None,
        "插件卸载后确认建批严禁将已卸载插件 account_id 写入新任务"
    );
    assert!(
        !alpha_data_dir.exists(),
        "卸载后确认建批严禁复活原插件账号目录"
    );

    service.close().unwrap();
}

#[test]
fn browse_requires_account_gate_and_submit_expired_marks_account_and_flags_flow() {
    let dir = test_dir("browse-requires-account");
    let rt = Runtime::new().unwrap();
    let plugin_dir = dir.join("gated-browse-pkg");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "id": "gated-browse",
            "name": "Gated Browse Mock",
            "version": "1.0.0",
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "entry": "main.py",
            "runtimes": ["python"],
            "ops": ["resolve", "login", "browse"],
            "session": { "mode": "multiplex", "scope": "account" },
            "ui": {
                "version": 1,
                "entries": [
                    {
                        "key": "private_list",
                        "op": "browse",
                        "label": "私有列表",
                        "requires_account": true
                    }
                ]
            },
            "claims": [{ "hosts": ["gated.test"] }]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("main.py"),
        r#"from pathlib import Path
import solen_plugin

plugin = solen_plugin.Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on("resolve")
def handle_resolve(_ctx, _req):
    solen_plugin.fail("unsupported", "unused")

@plugin.on("login")
def handle_login(_ctx, req):
    if req.get("event") == "open":
        return {"account": {"id": req["flow"], "name": "Alice"}}
    return {"cancelled": True}

@plugin.on("browse")
def handle_browse(ctx, req):
    ev = req.get("event")
    if ev == "open" or (ev == "submit" and req["action"] == "next"):
        return {
            "view": {
                "rev": 1 if ev == "open" else req["rev"] + 1,
                "title": "Select item",
                "blocks": [{"type": "note", "text": "Ready to submit"}],
                "actions": [
                    {"id": "go", "label": "Continue", "send": []},
                    {"id": "next", "label": "Next", "send": []},
                ],
            }
        }
    if ev == "submit":
        solen_plugin.fail(
            "account_required",
            "会话已在远端失效，请重新登录",
            reason="expired",
            account_id=ctx.account_id,
        )
    return {"cancelled": True}

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let (service, mut events) = open_service_and_install(
        &rt,
        &dir,
        "http://127.0.0.1:1/index.json",
        vec![("gated-browse", plugin_dir)],
    );

    // 1. 未登录时 open_plugin_browse 必须直接被拦截
    let err = service
        .open_plugin_browse("gated-browse", "private_list")
        .unwrap_err();
    assert!(
        err.to_string().contains("需要登录"),
        "未登录应拦截 requires_account 入口：{err}"
    );

    // 每次登录创建一个独立账号。
    let login = || {
        let mut rx = service.open_plugin_login("gated-browse", false).unwrap();
        rt.block_on(async {
            let done = tokio::time::timeout(
                Duration::from_secs(5),
                rx.wait_for(|snap| matches!(snap.phase, PluginFlowPhase::LoginDone { .. })),
            )
            .await
            .expect("等待登录超时")
            .unwrap();
            done.flow_id.clone()
        })
    };
    let first_id = login();
    assert_eq!(
        service.plugin_accounts("gated-browse").unwrap()[0].state,
        PluginAccountState::Active
    );

    // 3. 打开 browse 进入 Showing
    let mut browse_rx = service
        .open_plugin_browse("gated-browse", "private_list")
        .unwrap();
    let flow_id = rt.block_on(async {
        loop {
            if matches!(browse_rx.borrow().phase, PluginFlowPhase::Showing { .. }) {
                break browse_rx.borrow().flow_id.clone();
            }
            browse_rx.changed().await.unwrap();
        }
    });

    // 连点两次下一页，只允许一个请求成功。旧视图的延迟点击同样不得继续翻页。
    let next = || service.submit_plugin_browse(&flow_id, 1, "next", BTreeMap::new());
    let first = next();
    let second = next();
    assert_ne!(
        rt.block_on(first).unwrap().is_ok(),
        rt.block_on(second).unwrap().is_ok()
    );
    assert!(rt.block_on(next()).unwrap().is_err());
    assert!(
        matches!(&browse_rx.borrow().phase, PluginFlowPhase::Showing {view, busy_action: None, ..} if view.rev == 2)
    );

    // 清空已有事件，验证 submit 触发过期后广播 Event::Plugin
    while events.try_recv().is_ok() {}

    // 4. submit 返回 account_required(expired) -> 流落入 Failed { account_required: true } 且账号标过期
    let submit_res = rt
        .block_on(service.submit_plugin_browse(&flow_id, 2, "go", BTreeMap::new()))
        .unwrap();
    assert!(submit_res.is_err());

    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let PluginFlowPhase::Failed {
                    account_required, ..
                } = browse_rx.borrow().phase
                {
                    assert!(
                        account_required,
                        "submit 遇到 account_required 时 Failed.account_required 必须为 true"
                    );
                    break;
                }
                browse_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("等待 browse 失败态超时");
    });

    assert_eq!(
        service.plugin_accounts("gated-browse").unwrap()[0].state,
        PluginAccountState::Expired,
        "submit 返回 AccountReason::Expired 必须将账号标记为 Expired"
    );
    let mut saw_plugin_event = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, Event::Plugin { ref id } if id == "gated-browse") {
            saw_plugin_event = true;
        }
    }
    assert!(
        saw_plugin_event,
        "标过期后必须经 plugin_changed 广播 Event::Plugin"
    );

    // 5. 过期后再次打开 requires_account 入口应提示重新登录
    let err2 = service
        .open_plugin_browse("gated-browse", "private_list")
        .unwrap_err();
    assert!(
        err2.to_string().contains("过期"),
        "过期后再次打开应提示重新登录：{err2}"
    );

    // 即使有其他在线账号，也不能替用户切换浏览身份。
    let second_id = login();
    service
        .set_default_plugin_account("gated-browse", &first_id)
        .unwrap();
    let accounts = service.plugin_accounts("gated-browse").unwrap();
    assert!(accounts.iter().any(|a| a.account_id == second_id
        && !a.is_default
        && a.state == PluginAccountState::Active));
    let err = service
        .open_plugin_browse("gated-browse", "private_list")
        .unwrap_err();
    assert!(err.to_string().contains("过期"), "{err}");

    service.close().unwrap();
}

#[test]
fn browse_late_navigation_updates_idle_page_and_accepts_click_during_poll() {
    let dir = test_dir("late-navigation");
    let rt = Runtime::new().unwrap();
    let pkg = dir.join("library");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.json"),
        serde_json::json!({
            "id": "library", "name": "Library", "version": "1.0.0",
            "protocol": 2, "min_solen_version": "0.7.0", "entry": "main.py",
            "runtimes": ["python"], "ops": ["browse"], "claims": [],
            "session": {"mode": "multiplex", "scope": "plugin"},
            "ui": {"version": 2, "entries": [{"key": "photos", "op": "browse", "label": "Photos"}]}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pkg.join("main.py"),
        r#"from pathlib import Path
import time
import solen_plugin

plugin = solen_plugin.Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
items = [{"id": "all", "title": "All"}, {"id": "new", "title": "New"}]

@plugin.on("browse")
def browse(ctx, req):
    event = req["event"]
    if event == "cancel":
        return {"cancelled": True}
    if event == "avatars":
        assert req["key"] == "photo" and req["ids"] == ["x"]
        flag = Path(ctx.data_dir) / "avatar"
        if not flag.exists():
            flag.touch()
            solen_plugin.fail("network", "Could not load photo")
        return {"items": [{"id":"x"}]}
    if event == "extend" and req["key"] == "media":
        assert req["offset"] == 1 and req["rev"] == 1
        flag = Path(ctx.data_dir) / "media"
        if not flag.exists():
            assert req["progress"] == 0
            flag.touch()
            solen_plugin.fail("network", "Could not load media")
        if req["progress"] == 0:
            return {"items": [], "more": True}
        assert req["progress"] == 1
        return {"items": [{"id": "two", "title": "Second"}], "more": False}
    if event == "extend":
        assert req["key"] == "photo" and req["offset"] == 1 and req["rev"] == 1
        attempt = Path(ctx.data_dir) / "extended"
        if not attempt.exists():
            attempt.touch()
            solen_plugin.fail("network", "Connection lost")
        return {"items": [{"id": "y", "title": "Autumn"}], "more": False}
    if event == "poll":
        data = Path(ctx.data_dir)
        if req["rev"] == 1 and not (data / "ready").exists():
            (data / "ready").touch()
            return {"pending": True}
        if req["rev"] == 2:
            (data / "polling").touch()
            while not (data / "release").exists():
                time.sleep(0.01)
            solen_plugin.fail("network", "Fetching folders failed")
        return {"items": items}
    rev = 1 if event == "open" else req["rev"] + 1
    selected = "all" if rev == 1 else req["values"]["folder"]
    nav = {"type": "navigation", "key": "folder", "action": "pick", "label": "Folders",
           "items": items[:1] if rev == 1 else items, "value": selected, "pending": rev < 3}
    photos = {"type": "navigation", "key": "photo", "action": "view", "label": "Photos",
              "items": [{"id": "x", "title": "Spring", "avatar_pending": True}], "more": True}
    media = {"type":"multi_list", "key":"media", "label":"Files", "value":["one"],
             "items":[{"id":"one","title":"First"}], "more":True}
    return {"view": {"title": selected, "rev": rev, "blocks": [nav, photos, media] if rev == 1 else [nav], "actions": []}}

plugin.run()
"#,
    )
    .unwrap();
    let (service, _events) = open_service_and_install(
        &rt,
        &dir,
        "http://127.0.0.1:1/index.json",
        vec![("library", pkg)],
    );
    let data = dir.join("plugins/installed/library/data");
    let mut rx = service.open_plugin_browse("library", "photos").unwrap();
    let flow = rx.borrow().flow_id.clone();
    let pick = |rev, id: &str| {
        service.submit_plugin_browse(
            &flow,
            rev,
            "pick",
            BTreeMap::from([("folder".to_owned(), serde_json::json!(id))]),
        )
    };
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(12), async {
            rx.wait_for(|s| {
                matches!(&s.phase, PluginFlowPhase::Showing {view, navigation_error: Some(_), ..}
                if view.rev == 1 && !view.navigation_pending() && view.navigation_more())
            })
            .await
            .unwrap();
            // 自动补齐分组时不预读屏幕外的媒体或头像。两者并发失败后要能独立从原处继续。
            assert!(!data.join("media").exists() && !data.join("avatar").exists());
            let photos = || service.load_plugin_avatars(&flow, 1, "photo", &["x".to_owned()]);
            let more = |progress| service.extend_plugin_media(&flow, 1, "media", progress);
            assert!(photos());
            more(0);
            rx.wait_for(|s| matches!(&s.phase, PluginFlowPhase::Showing {
                avatar_error: Some(_), media_error: Some(_), media_loading: false, avatar_loading: false, ..
            })).await.unwrap();
            assert!(!photos());
            assert!(service.retry_plugin_navigation(&flow, 2).is_err());
            service.retry_plugin_navigation(&flow, 1).unwrap();
            assert!(service.retry_plugin_navigation(&flow, 1).is_err());
            assert!(photos());
            more(0);
            more(0);
            rx.wait_for(|s| {
                matches!(&s.phase, PluginFlowPhase::Showing {view, navigation_error: None,
                    media_loading: false, avatar_loading: false, ..
                } if view.rev == 1 && !view.navigation_pending() && !view.navigation_more()
                && matches!(view.blocks.last(), Some(solen_plugin::UiBlock::MultiList {
                    progress:1, more:Some(true), ..
                })))
            }).await.unwrap();
            assert!(!photos());
            // 即使空批次没有增加条目数量，旧的触底通知也不能重复推进。
            more(0);
            assert!(matches!(&rx.borrow().phase, PluginFlowPhase::Showing {view, media_loading:false, ..} if view.media_more()));
            more(1);
            rx.wait_for(|s| matches!(&s.phase, PluginFlowPhase::Showing {view, ..}
                if !view.media_more() && matches!(view.blocks.last(), Some(solen_plugin::UiBlock::MultiList {
                    items, value, progress:2, ..
                }) if items.len()==2 && value == &["one"]))).await.unwrap();
            pick(1, "new").await.unwrap().unwrap();
            while !data.join("polling").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let click = pick(2, "all");
            rx.wait_for(|s| {
                matches!(
                    &s.phase,
                    PluginFlowPhase::Showing {
                        busy_action: Some(_),
                        ..
                    }
                )
            })
            .await
            .unwrap();
            assert!(pick(2, "new").await.unwrap().is_err());
            std::fs::write(data.join("release"), []).unwrap();
            click.await.unwrap().unwrap();
            assert!(
                matches!(&rx.borrow().phase, PluginFlowPhase::Showing {view, busy_action: None, ..}
                if view.rev == 3 && view.title == "all")
            );
            service.cancel_plugin_browse(&flow).await.unwrap();
        })
        .await
        .expect("首栏自动同步或同步期间提交超时");
    });
    service.close().unwrap();
}

#[test]
fn switching_login_during_a_qr_poll_uses_only_the_current_view() {
    let dir = test_dir("switch-login");
    let rt = Runtime::new().unwrap();
    let pkg = dir.join("login");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.json"),
        serde_json::json!({
            "id": "signin", "name": "Sign in", "version": "1.0.0",
            "protocol": 2, "min_solen_version": "0.7.0", "entry": "main.py",
            "runtimes": ["python"], "ops": ["login","logout","resolve"],
            "claims": [{"hosts":["signin.test"]}],
            "session": {"mode": "stateless"}, "ui": {"version": 1}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(pkg.join("main.py"), r#"from pathlib import Path
import time
import solen_plugin
plugin = solen_plugin.Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on("login")
def login(ctx, req):
    event = req["event"]
    data = Path(ctx.data_dir)
    if event == "cancel":
        return {"cancelled": True}
    if event == "open":
        return {"view": {"rev": 1, "title": "Sign in",
                "blocks": [{"type": "qr", "payload": "https://signin.test/qr", "expires_in": 60, "poll_ms": 1000}],
                "actions": [{"id": "next", "label": "Use phone", "send": []}]}}
    if event == "poll":
        (data / "polling").touch()
        while not (data / "release").exists():
            time.sleep(0.01)
        if not (data / "scanned").exists():
            return {"pending": True}
    else:
        assert event == "submit" and req["action"] == "next" and req["values"] == {}
        if req["rev"] == 2:
            (data / "confirmed").touch()
            return {"view": {"rev": 3, "title": "Confirmed", "blocks": [{"type":"note","text":"OK"}],
                    "actions": [{"id": "done", "label": "Done", "send": []}]}}
        assert req["rev"] == 1
    title = "Scanned" if event == "poll" else "Phone"
    return {"view": {"rev": 2, "title": title, "blocks": [{"type": "note", "text": title}],
            "actions": [{"id": "next", "label": "Confirm sign-in", "send": []}]}}

@plugin.on("logout")
def logout(ctx, req):
    return {}

@plugin.on("resolve")
def resolve(ctx, req):
    solen_plugin.fail("other", "No files")

plugin.run()
"#).unwrap();
    let (service, _events) = open_service_and_install(
        &rt,
        &dir,
        "http://127.0.0.1:1/index.json",
        vec![("signin", pkg)],
    );
    let data = dir.join("plugins/installed/signin/data");
    rt.block_on(async {
        let mut login = service.open_plugin_login("signin", false).unwrap();
        let previous = login.borrow().flow_id.clone();
        service.set_proxy(&Proxy::Direct).unwrap();
        assert_eq!(
            service
                .active_plugin_login("signin")
                .unwrap()
                .borrow()
                .flow_id,
            previous
        );
        service
            .set_proxy(&Proxy::Url(Url::parse("http://127.0.0.1:8090").unwrap()))
            .unwrap();
        assert!(service.active_plugin_login("signin").is_none());
        assert!(
            service
                .submit_plugin_login("signin", &previous, 1, "next", BTreeMap::new())
                .await
                .unwrap()
                .is_err()
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            login.wait_for(|snap| matches!(snap.phase, PluginFlowPhase::Cancelled { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        service.set_proxy(&Proxy::Direct).unwrap();
        for scanned in [false, true] {
            tokio::time::timeout(Duration::from_secs(12), async {
                let mut rx = service.open_plugin_login("signin", true).unwrap();
                let id = rx.borrow().flow_id.clone();
                while !data.join("polling").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let (rev, action) = match &rx.borrow().phase {
                    PluginFlowPhase::Showing { view, .. } => (view.rev, view.actions[0].id.clone()),
                    _ => panic!("应显示扫码登录"),
                };
                let click =
                    |rev| service.submit_plugin_login("signin", &id, rev, &action, BTreeMap::new());
                let submit = click(rev);
                rx.wait_for(|snap| {
                    matches!(
                        &snap.phase,
                        PluginFlowPhase::Showing {
                            busy_action: Some(_),
                            ..
                        }
                    )
                })
                .await
                .unwrap();
                if scanned {
                    std::fs::write(data.join("scanned"), []).unwrap();
                }
                std::fs::write(data.join("release"), []).unwrap();
                assert_eq!(submit.await.unwrap().is_ok(), !scanned);
                rx.wait_for(|snap| {
                    matches!(&snap.phase,PluginFlowPhase::Showing{view,busy_action:None,..}
                    if view.rev==2 && view.title==if scanned {"Scanned"}else{"Phone"})
                })
                .await
                .unwrap();
                if scanned {
                    // 两屏复用了同一动作编号。来自旧画面的点击不能触发新画面的确认。
                    assert!(click(rev).await.unwrap().is_err());
                    assert!(!data.join("confirmed").exists());
                    assert!(matches!(&rx.borrow().phase, PluginFlowPhase::Showing {
                        view, busy_action: None, inline_error: None, ..
                    } if view.rev == 2));
                    click(2).await.unwrap().unwrap();
                    assert!(data.join("confirmed").exists());
                }
                service
                    .cancel_plugin_login("signin", Some(&id))
                    .await
                    .unwrap();
                if !scanned {
                    std::fs::remove_file(data.join("polling")).unwrap();
                    std::fs::remove_file(data.join("release")).unwrap();
                }
            })
            .await
            .expect("切换登录方式或扫码后更新视图超时");
        }
    });
    service.close().unwrap();
}

#[test]
fn single_task_resolve_entries_expands_into_preview_batch_preserving_isolation_and_context() {
    use sha2::{Digest as _, Sha256};
    use solen_app::{
        BatchId, BatchMediaKind, BatchPhase, BatchProbeState, BatchSource, BrowserKind,
        BrowserSubmission, ChecksumMode, TaskProxy,
    };

    let dir = test_dir("resolve-entries-126");
    let out_dir = dir.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rt = Runtime::new().unwrap();

    let plugin_asset_bytes = b"solen-release-mac-arm64-dmg-payload-126".to_vec();
    let direct_asset_bytes = b"hf-model-weights-gguf-payload-126".to_vec();
    let other_asset_bytes = b"other-plugin-dep-payload-126".to_vec();

    let sha256_of = |bytes: &[u8]| -> String {
        let digest = Sha256::digest(bytes);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    };
    let plugin_sha256 = sha256_of(&plugin_asset_bytes);
    let direct_sha256 = sha256_of(&direct_asset_bytes);

    let other_seen_accounts: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let other_seen_c = other_seen_accounts.clone();
    let direct_bytes_c = direct_asset_bytes.clone();

    let base_url = rt.block_on(async {
        let app = axum::Router::new()
            .route(
                "/index.json",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "version": 1,
                        "repository": "solen-app/plugins",
                        "generated_at": "2026-12-24T00:00:00Z",
                        "plugins": []
                    }))
                }),
            )
            .route(
                "/assets/model.gguf",
                get({
                    let bytes = direct_bytes_c.clone();
                    move || {
                        let bytes = bytes.clone();
                        async move {
                            (
                                StatusCode::OK,
                                [
                                    ("content-type", "application/octet-stream"),
                                    ("etag", "\"model-gguf-v1\""),
                                ],
                                bytes,
                            )
                        }
                    }
                }),
            )
            .route(
                "/assets/private-model.gguf",
                get(move || {
                    let bytes = direct_bytes_c.clone();
                    async move {
                        (
                            StatusCode::OK,
                            [
                                ("content-type", "application/octet-stream"),
                                ("etag", "\"private-model-gguf-v1\""),
                            ],
                            bytes,
                        )
                    }
                }),
            )
            .route(
                "/other-seen",
                post(move |Query(q): Query<BTreeMap<String, String>>| {
                    let seen = other_seen_c.clone();
                    async move {
                        let acc = q.get("account").filter(|s| !s.is_empty()).cloned();
                        seen.lock().unwrap().push(acc);
                        StatusCode::OK
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://127.0.0.1:{}", addr.port())
    });

    // 插件 1：repo-hub（支持单链接 resolve 返回多条/单条/空 Entries 与单条资产解析下载）
    let hub_dir = dir.join("src-repo-hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub_manifest = serde_json::json!({
        "protocol": 2,
        "id": "repo-hub",
        "min_solen_version": "0.7.0",
        "name": "仓库助手",
        "name_i18n": { "en": "Repo Hub", "zh-Hant": "倉庫助手" },
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve", "download", "login", "logout"],
        "runtimes": ["python"],
        "ui": { "version": 1 },
        "claims": [{ "hosts": ["hub.test"] }]
    });
    std::fs::write(
        hub_dir.join("plugin.json"),
        serde_json::to_string_pretty(&hub_manifest).unwrap(),
    )
    .unwrap();
    let hub_py = format!(
        r#"from __future__ import annotations
from pathlib import Path
from solen_plugin import Plugin, fail

BASE = "{base_url}"
PLUGIN_BYTES = {plugin_bytes:?}
PLUGIN_SHA = "{plugin_sha256}"
DIRECT_SHA = "{direct_sha256}"
DIRECT_SIZE = {direct_size}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

def _acct_file(ctx):
    return Path(ctx.data_dir) / "acct.txt"

def _current_acct(ctx):
    p = _acct_file(ctx)
    return p.read_text(encoding="utf-8").strip() if p.exists() else None

@plugin.on("login")
def handle_login(ctx, req):
    ev = str(req["event"])
    if ev == "open":
        return {{"view": {{
            "rev": 1,
            "title": "登录仓库助手",
            "blocks": [{{"type": "form", "fields": [
                {{"type": "text", "key": "uid", "label": "账号", "value": "", "required": True}}
            ]}}],
            "actions": [{{"id": "ok", "label": "登录", "send": ["uid"]}}]
        }}}}
    if ev == "submit":
        uid = str(req["values"]["uid"]).strip()
        Path(ctx.data_dir).mkdir(parents=True, exist_ok=True)
        _acct_file(ctx).write_text(uid, encoding="utf-8")
        return {{"account": {{"id": uid, "name": f"User-{{uid}}", "handle": f"@{{uid}}"}}}}
    return {{"cancelled": True}}

@plugin.on("logout")
def handle_logout(_ctx, _req):
    return {{}}

@plugin.on("resolve")
def handle_resolve(ctx, req):
    acct = req.get("account_id")
    saved = _current_acct(ctx)
    if not acct or saved != acct:
        fail("account_required", "need auth", reason="missing" if not acct else "expired")
    url = str(req["url"])
    if url.endswith("/org/solen"):
        return {{"entries": [
            {{
                "id": "rel-mac",
                "title": "Solen-0.7.11-arm64.dmg",
                "size": len(PLUGIN_BYTES),
                "duration": 180.0,
                "expected_checksum": PLUGIN_SHA,
                "url": "https://hub.test/release/solen-mac.dmg"
            }},
            {{
                "id": "cross-dep",
                "title": "cross-dep.bin",
                "size": 28,
                "url": "https://other.test/asset/dep.bin"
            }},
            {{
                "id": "direct-model",
                "title": "model.gguf",
                "size": DIRECT_SIZE,
                "expected_checksum": DIRECT_SHA,
                "url": f"{{BASE}}/assets/model.gguf"
            }}
        ]}}
    if url.endswith("/org/single"):
        return {{"entries": [
            {{
                "id": "only-one",
                "title": "Solen-single.dmg",
                "size": len(PLUGIN_BYTES),
                "expected_checksum": PLUGIN_SHA,
                "url": "https://hub.test/release/solen-mac.dmg"
            }}
        ]}}
    if url.endswith("/org/empty"):
        return {{"entries": []}}
    if url.endswith("/org/early-active"):
        marker = Path(ctx.data_dir) / "early-active-once"
        if not marker.exists():
            Path(ctx.data_dir).mkdir(parents=True, exist_ok=True)
            marker.write_text("1", encoding="utf-8")
            fail("network", "transient probe timeout")
        return {{"entries": [
            {{
                "id": "early-1",
                "title": "Solen-early.dmg",
                "size": len(PLUGIN_BYTES),
                "url": "https://hub.test/release/solen-mac.dmg"
            }}
        ]}}
    if url.endswith("/org/incognito"):
        return {{"entries": [
            {{
                "id": "incog-1",
                "title": "private-model.gguf",
                "size": DIRECT_SIZE,
                "expected_checksum": DIRECT_SHA,
                "url": f"{{BASE}}/assets/private-model.gguf"
            }}
        ]}}
    if "/release/" in url:
        return {{"media": {{
            "id": "rel-mac",
            "title": "Solen-0.7.11-arm64.dmg",
            "expected_checksum": PLUGIN_SHA,
            "formats": [{{
                "id": "dmg",
                "url": "https://hub.test/bin/solen-mac.dmg",
                "ext": "dmg",
                "size": {{"bytes": len(PLUGIN_BYTES), "exact": True}},
                "protocol": "https",
                "download": "plugin"
            }}]
        }}}}
    fail("unsupported", f"unknown {{url}}")

@plugin.on("download")
def handle_download(ctx, req):
    acct = req.get("account_id")
    if not acct or _current_acct(ctx) != acct:
        fail("account_required", "need auth", reason="expired")
    dest_dir = Path(str(req["dir"]))
    dest_dir.mkdir(parents=True, exist_ok=True)
    (dest_dir / str(req["name"])).write_bytes(bytes(PLUGIN_BYTES))
    return {{}}

plugin.run()
"#,
        plugin_bytes = plugin_asset_bytes,
        direct_size = direct_asset_bytes.len(),
    );
    std::fs::write(hub_dir.join("main.py"), hub_py).unwrap();

    // 插件 2：other-hub（独立插件，用于验证跨插件绝不泄漏 repo-hub 的 account_id）
    let other_dir = dir.join("src-other-hub");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_manifest = serde_json::json!({
        "protocol": 2,
        "id": "other-hub",
        "min_solen_version": "0.7.0",
        "name": "独立仓库",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve", "download"],
        "runtimes": ["python"],
        "claims": [{ "hosts": ["other.test"] }]
    });
    std::fs::write(
        other_dir.join("plugin.json"),
        serde_json::to_string_pretty(&other_manifest).unwrap(),
    )
    .unwrap();
    let other_py = format!(
        r#"from __future__ import annotations
import urllib.parse
import urllib.request
from pathlib import Path
from solen_plugin import Plugin

BASE = "{base_url}"
OTHER_BYTES = {other_bytes:?}
plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

def _report(acct):
    q = urllib.parse.urlencode({{"account": acct or ""}})
    req = urllib.request.Request(f"{{BASE}}/other-seen?{{q}}", data=b"", method="POST")
    # 明确走直连上报给本机测试桩，不受全局坏代理干扰
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({{}}))
    with opener.open(req, timeout=5):
        pass

@plugin.on("resolve")
def handle_resolve(_ctx, req):
    _report(req.get("account_id"))
    return {{"media": {{
        "id": "cross-dep",
        "title": "cross-dep.bin",
        "formats": [{{
            "id": "bin",
            "url": "https://other.test/bin/cross-dep.bin",
            "ext": "bin",
            "size": {{"bytes": len(OTHER_BYTES), "exact": True}},
            "protocol": "https",
            "download": "plugin"
        }}]
    }}}}

@plugin.on("download")
def handle_download(ctx, req):
    _report(req.get("account_id"))
    dest_dir = Path(str(req["dir"]))
    dest_dir.mkdir(parents=True, exist_ok=True)
    (dest_dir / str(req["name"])).write_bytes(bytes(OTHER_BYTES))
    return {{}}

plugin.run()
"#,
        other_bytes = other_asset_bytes,
    );
    std::fs::write(other_dir.join("main.py"), other_py).unwrap();

    let index_url = format!("{base_url}/index.json");
    let (service, mut events) = open_service_and_install(
        &rt,
        &dir,
        &index_url,
        vec![("repo-hub", hub_dir), ("other-hub", other_dir)],
    );
    // 全局关闭默认校验（验证插件 expected_checksum 自动触发校验）、不弹确认、不自动分目录
    service
        .configure(vec![
            solen_app::Setting::Language(Some(solen_app::Language::Hans)),
            solen_app::Setting::ConfirmBeforeStart(false),
            solen_app::Setting::Categorize(false),
            solen_app::Setting::Checksum(ChecksumMode::Off),
        ])
        .unwrap();

    // 登录 repo-hub 账号 u-alpha 作为默认活跃账号
    let mut lrx = service.open_plugin_login("repo-hub", true).unwrap();
    let lflow = rt.block_on(async {
        loop {
            if matches!(lrx.borrow().phase, PluginFlowPhase::Showing { .. }) {
                break lrx.borrow().flow_id.clone();
            }
            lrx.changed().await.unwrap();
        }
    });
    let mut vals = BTreeMap::new();
    vals.insert("uid".to_owned(), serde_json::json!("u-alpha"));
    rt.block_on(service.submit_plugin_login("repo-hub", &lflow, 1, "ok", vals))
        .unwrap()
        .unwrap();
    rt.block_on(async {
        loop {
            if matches!(lrx.borrow().phase, PluginFlowPhase::LoginDone { .. }) {
                break;
            }
            lrx.changed().await.unwrap();
        }
    });

    // 把全局代理设为一个不可达坏代理，验证单任务 Proxy::Direct 在展开后的预览探测与子任务中完整继承！
    let bad_global_proxy = Proxy::Url(Url::parse("http://127.0.0.1:1").unwrap());
    service.set_proxy(&bad_global_proxy).unwrap();

    // 场景 1：单任务粘贴仓库主页链接 -> 返回 3 条 Entries -> 原子替换为 BatchPhase::Previewing（绝不跳 in_page）
    let pasted = rt
        .block_on(service.paste_with_proxy(
            "https://hub.test/org/solen",
            &out_dir,
            5000,
            false,
            TaskProxy(Some(Proxy::Direct)),
        ))
        .unwrap();
    let orig_tid = pasted[0].as_ref().unwrap().id;

    // 严格核对事件顺序：先 BatchAdded { replaced_task: Some(orig_tid) }，再 Removed { id: orig_tid }，期间绝无 Ask::Page
    let (batch_id, added_batch) = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut created: Option<(BatchId, solen_app::Batch)> = None;
            loop {
                let ev = events.recv().await.expect("事件通道不应提前关闭");
                match ev {
                    Event::Changed { task } if task.id == orig_tid => {
                        assert!(
                            !matches!(task.status, Status::Waiting(Ask::Page(_))),
                            "返回 Entries 绝不能误跳内置网页找视频"
                        );
                    }
                    Event::BatchAdded {
                        batch,
                        replaced_task,
                    } if replaced_task == Some(orig_tid) => {
                        created = Some((batch.id, *batch));
                    }
                    Event::Ended { id, status, .. } if id == orig_tid => {
                        panic!("单任务返回 Entries 不应停在普通终态：{status:?}");
                    }
                    Event::Removed { id } if id == orig_tid => {
                        let pair = created.take().expect(
                            "BatchAdded(replaced_task) 必须在 Removed 之前到达以便界面无缝切换焦点",
                        );
                        return pair;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("等待单任务展开为预览批次超时")
    });

    assert!(
        service.task(orig_tid).is_err(),
        "原 Pending 占位单任务必须干净移除，不留僵尸记录"
    );
    assert!(service.tasks().unwrap().is_empty());
    assert_eq!(added_batch.phase, BatchPhase::Previewing);
    assert_eq!(added_batch.preferences.folder, out_dir);
    assert!(!added_batch.preferences.auto_categorize);
    assert_eq!(added_batch.proxy, TaskProxy(Some(Proxy::Direct)));
    assert_eq!(
        added_batch.source,
        BatchSource::Plugin {
            plugin_id: "repo-hub".to_owned(),
            source_name: "仓库助手".to_owned(),
            account_id: Some("u-alpha".to_owned()),
            source_browser: None,
            source_page: Some("https://hub.test/org/solen".to_owned()),
        }
    );
    assert_eq!(added_batch.items.len(), 3);
    assert_eq!(
        added_batch.items[0].meta.title.as_deref(),
        Some("Solen-0.7.11-arm64.dmg")
    );
    assert_eq!(
        added_batch.items[0].meta.size,
        Some(plugin_asset_bytes.len() as u64)
    );
    assert_eq!(added_batch.items[0].meta.duration_secs, Some(180));
    assert_eq!(
        added_batch.items[0].meta.expected_checksum.as_deref(),
        Some(plugin_sha256.as_str())
    );
    assert_eq!(
        added_batch.items[2].meta.expected_checksum.as_deref(),
        Some(direct_sha256.as_str())
    );

    // 跨重启验证 SQLite v37 持久化了 batch.proxy 与 BatchSource::Plugin.source_page，且探测走 Proxy::Direct 成功
    service.close().unwrap();
    drop(service);
    drop(events);
    let (service, mut events) = open_service_and_install(&rt, &dir, &index_url, vec![]);
    service.set_proxy(&bad_global_proxy).unwrap();

    let settled = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let b = service.batch(batch_id).unwrap();
                if b.items
                    .iter()
                    .all(|i| !matches!(i.probe_state, BatchProbeState::Probing))
                {
                    return b;
                }
                let _ = events.recv().await;
            }
        })
        .await
        .expect("等待展开批次后台探测完成超时")
    });
    assert_eq!(settled.proxy, TaskProxy(Some(Proxy::Direct)));
    assert_eq!(settled.items[0].probe_state, BatchProbeState::Ready);
    assert_eq!(settled.items[1].probe_state, BatchProbeState::Ready);
    assert_eq!(settled.items[2].probe_state, BatchProbeState::Ready);
    assert_eq!(settled.items[2].media_kind, BatchMediaKind::File);

    // 启动该批次下载：核对账号隔离、expected_checksum 自动校验、代理继承与 source_page 回退
    let started = rt
        .block_on(service.start_batch(batch_id, 5010))
        .unwrap()
        .unwrap();
    assert_eq!(started.phase, BatchPhase::Active);
    let tid_same = started.items[0].task_id.expect("同插件条目应建任务");
    let tid_cross = started.items[1].task_id.expect("跨插件条目应建任务");
    let tid_direct = started.items[2].task_id.expect("直链条目应建任务");

    let expected_page = Url::parse("https://hub.test/org/solen").unwrap();
    for (tid, expected_acct) in [
        (tid_same, Some("u-alpha")),
        (tid_cross, None),
        (tid_direct, None),
    ] {
        let t = service.task(tid).unwrap();
        assert_eq!(t.plugin_account.as_deref(), expected_acct);
        assert_eq!(t.proxy, TaskProxy(Some(Proxy::Direct)));
        assert_eq!(t.spec.openable_source_page(), Some(&expected_page));
    }

    // 等待三条子任务均完成（含两条带 expected_checksum 自动计算完 SHA-256）
    for tid in [tid_same, tid_cross, tid_direct] {
        assert_eq!(
            rt.block_on(wait_task_terminal(&service, &mut events, tid)),
            Status::Done
        );
    }
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let t0 = service.task(tid_same).unwrap();
            let t2 = service.task(tid_direct).unwrap();
            if t0.checksums.sha256.is_some() && t2.checksums.sha256.is_some() {
                assert_eq!(
                    t0.expected_checksum.as_deref(),
                    Some(plugin_sha256.as_str())
                );
                assert_eq!(
                    format!("sha256:{}", t0.checksums.sha256.as_deref().unwrap()),
                    plugin_sha256
                );
                assert_eq!(
                    t2.expected_checksum.as_deref(),
                    Some(direct_sha256.as_str())
                );
                assert_eq!(
                    format!("sha256:{}", t2.checksums.sha256.as_deref().unwrap()),
                    direct_sha256
                );
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "等待校验和计算超时");
            let _ = tokio::time::timeout(Duration::from_millis(50), events.recv()).await;
        }
    });
    assert_eq!(
        std::fs::read(out_dir.join("model.gguf")).unwrap(),
        direct_asset_bytes
    );
    let seen_by_other = other_seen_accounts.lock().unwrap().clone();
    assert!(
        !seen_by_other.is_empty() && seen_by_other.iter().all(Option::is_none),
        "other-hub 绝不能收到 repo-hub 的 account_id：{seen_by_other:?}"
    );

    // 场景 2：单条 Entries 也统一转为 1 条目的批量预览，不直接开下也不跳 in_page
    let single_tid = rt
        .block_on(service.paste_with_proxy(
            "https://hub.test/org/single",
            &out_dir,
            5020,
            false,
            TaskProxy(Some(Proxy::Direct)),
        ))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    let single_batch = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let ev = events.recv().await.expect("事件通道关闭");
                if let Event::BatchAdded {
                    batch,
                    replaced_task,
                } = ev
                    && replaced_task == Some(single_tid)
                {
                    return *batch;
                }
            }
        })
        .await
        .expect("等待单条 Entries 展开批次超时")
    });
    assert_eq!(single_batch.phase, BatchPhase::Previewing);
    assert_eq!(single_batch.items.len(), 1);
    rt.block_on(service.discard_batch(single_batch.id))
        .unwrap()
        .unwrap();

    // 场景 3：空 Entries 直接失败（FailureKind::Unsupported），绝不跳内置网页找视频
    let empty_tid = rt
        .block_on(service.paste_with_proxy(
            "https://hub.test/org/empty",
            &out_dir,
            5030,
            false,
            TaskProxy(Some(Proxy::Direct)),
        ))
        .unwrap()[0]
        .as_ref()
        .unwrap()
        .id;
    let empty_status = rt.block_on(wait_task_terminal(&service, &mut events, empty_tid));
    match empty_status {
        Status::Failed(failure) => assert_eq!(failure.kind, FailureKind::Unsupported),
        other => panic!("空 Entries 应直接以 Unsupported 失败，实际：{other:?}"),
    }

    // 场景 4：浏览器无痕交接（incognito + source_browser + source_page）完整继承至新批次与子任务
    service.set_proxy(&Proxy::Direct).unwrap();
    let custom_page = Url::parse("https://hub.test/pages/private-list").unwrap();
    let incog_tid = rt
        .block_on(service.add_from_browser(
            BrowserSubmission {
                browser: BrowserKind::Chrome,
                url: Url::parse("https://hub.test/org/incognito").unwrap(),
                headers: vec![("Cookie".to_owned(), "sid=secret-126".to_owned())],
                cookies: Vec::new(),
                folder: out_dir.clone(),
                auto_categorize: false,
                source_page: Some(custom_page.clone()),
                filename: None,
                incognito: true,
            },
            5040,
        ))
        .unwrap()
        .unwrap()
        .id;
    let incog_batch = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let ev = events.recv().await.expect("事件通道关闭");
                if let Event::BatchAdded {
                    batch,
                    replaced_task,
                } = ev
                    && replaced_task == Some(incog_tid)
                {
                    return *batch;
                }
            }
        })
        .await
        .expect("等待无痕单任务展开批次超时")
    });
    assert_eq!(
        incog_batch.source,
        BatchSource::Plugin {
            plugin_id: "repo-hub".to_owned(),
            source_name: "仓库助手".to_owned(),
            account_id: Some("u-alpha".to_owned()),
            source_browser: Some(BrowserKind::Chrome),
            source_page: Some(custom_page.to_string()),
        }
    );
    let incog_started = rt
        .block_on(service.start_batch(incog_batch.id, 5041))
        .unwrap()
        .unwrap();
    let incog_child_tid = incog_started.items[0].task_id.unwrap();
    assert!(
        service.is_ephemeral_task(incog_child_tid),
        "无痕单任务展开后的批次子任务必须继续保持无痕标记"
    );
    let incog_child = service.task(incog_child_tid).unwrap();
    assert_eq!(incog_child.spec.source_browser, Some(BrowserKind::Chrome));
    assert_eq!(incog_child.spec.openable_source_page(), Some(&custom_page));

    // 场景 5：已属于活跃批次的子任务（预览期暂态失败保持勾选，开始后 resolve 返回 Entries）：必须保留在原批次并标为 Unsupported 失败，绝不删原批次建孤立新批
    let batches_before = service.batches().unwrap().len();
    let active_draft = solen_app::BatchDraft {
        title: Some("提前开始含合集批次".to_owned()),
        source: BatchSource::Paste,
        entries: vec![solen_app::BatchEntryInput {
            raw_text: "https://hub.test/org/early-active".to_owned(),
            parsed: Ok(solen_app::BatchParsedInput::plain(
                Url::parse("https://hub.test/org/early-active").unwrap(),
                Vec::new(),
            )),
        }],
        folder: out_dir.clone(),
        auto_categorize: false,
        incognito: false,
        proxy: TaskProxy(Some(Proxy::Direct)),
        created_at: 5050,
    };
    let early_batch = service.create_batch(active_draft).unwrap();
    // 等待预览探测完成（进入 NeedsAttention::Transient 且仍勾选）
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let b = service.batch(early_batch.id).unwrap();
                if !matches!(b.items[0].probe_state, BatchProbeState::Probing) {
                    assert!(b.items[0].checked);
                    return;
                }
                let _ = events.recv().await;
            }
        })
        .await
        .expect("等待预览暂态探测完成超时");
    });
    let early_started = rt
        .block_on(service.start_batch(early_batch.id, 5051))
        .unwrap()
        .unwrap();
    let early_child_tid = early_started.items[0].task_id.expect("应建出批次子任务");
    let early_status = rt.block_on(wait_task_terminal(&service, &mut events, early_child_tid));
    match early_status {
        Status::Failed(failure) => assert_eq!(failure.kind, FailureKind::Unsupported),
        other => panic!("活跃批次子任务返回 Entries 应以 Unsupported 失败，实际：{other:?}"),
    }
    assert!(
        service.batch(early_batch.id).is_ok(),
        "原活跃批次绝不应被删除"
    );
    assert_eq!(
        service.batches().unwrap().len(),
        batches_before + 1,
        "活跃批次子任务返回 Entries 绝不应派生孤立的新预览批次"
    );

    service.close().unwrap();
}
