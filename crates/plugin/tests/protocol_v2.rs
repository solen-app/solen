//! 协议第 2 版 `solen-plugin` 真实子进程管道与磁盘状态机集成测试：
//! 1. `scope: "account"` 多路复用四类隔离槽、一致性自检（`role: "quick"` + `shutdown`）、`login`（二维码 `poll` +
//!    全控件类型表单校验与保密 `stderr`）、`browse`、同槽全双工并发 `resolve` / `download`、单条 `op: "cancel"`、
//!    `op: "control"` 动态调速与切代理、多路复用 `HookSession`（`key` / `segment`）、跨代际全局槽锁热换与 `Home` 临时槽转正。
//! 2. `scope: "plugin"` 请求超时两阶段升级（优雅取消 vs 超时强杀进程组 + 同进程 `CollateralReset`）及协议违例重置恢复。
//! 3. `stateless` 协议第 2 版交互会话独占子进程绑定、跨步内存状态连续性与统一 `op: "shutdown"` 优雅退出。
//! 4. `Home::sweep_runtime_state` 启动清扫（`.bak` 原子回滚与清理、孤儿账号槽、孤儿 `verified/` 与 `staging/`）及 `UiView` 校验边界。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use solen_plugin::conformance::{CheckOptions, run_check};
use solen_plugin::{
    AccountReason, BrowseStep, ClaimAnswer, DownloadRequest, Home, KeyRequest, LoadedPlugin,
    LoginStep, Op, PluginError, ResolveOutput, ResolveRequest, Runner, RunnerConfig, RuntimeKind,
    SegmentRequest, SlotGateRegistry, UiView, account_dir_key,
};
use tokio::runtime::Runtime;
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

fn dev_python() -> PathBuf {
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
    let dir = std::env::temp_dir().join(format!("solen-plugin-v2-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn make_arc_runner(
    plugin_dir: &Path,
    work_dir: &Path,
    slot_gates: Arc<SlotGateRegistry>,
    timeout: Duration,
) -> Arc<Runner> {
    let loaded = LoadedPlugin::load(plugin_dir).unwrap();
    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, dev_python());
    Arc::new(Runner::new(RunnerConfig {
        plugin: loaded,
        runtimes,
        site_dir: None,
        data_dir: work_dir.join("data"),
        cache_dir: work_dir.join("cache"),
        sdk_dir: work_dir.join("sdk"),
        settings: BTreeMap::new(),
        timeout,
        slot_gates,
        initial_proxy: "http://127.0.0.1:7890".to_owned(),
        initial_speed_limit: Some(8_000_000),
    }))
}

#[test]
fn multiplex_account_scope_full_duplex_cancel_control_hooks_conformance_and_slot_gates() {
    let dir = test_dir("acct-mux");
    let pdir = dir.join("pkg");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "acct-mux",
            "name": "账号多路复用测试",
            "name_i18n": { "zh-Hant": "帳號多工測試", "en": "Account Multiplex Test" },
            "version": "1.2.0",
            "entry": "main.py",
            "ops": [
                "resolve", "download", "login", "logout", "browse",
                "cleanup", "claim", "options", "key", "segment"
            ],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["acctmux.test"], "ask": true }],
            "settings": [
                { "key": "tier", "title": "档位", "type": "choice", "default": "std" }
            ],
            "ui": {
                "version": 1,
                "entries": [
                    { "key": "feed", "op": "browse", "label": "订阅流", "label_i18n": { "en": "Feed" } }
                ]
            },
            "session": { "mode": "multiplex", "scope": "account" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pdir.join("claims.tests.json"),
        serde_json::json!([
            { "url": "https://acctmux.test/ok/1", "expect": "claim" },
            { "url": "https://acctmux.test/skip/1", "expect": "none" }
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pdir.join("main.py"),
        r#"from __future__ import annotations
import base64
import json
import sys
import time
from pathlib import Path
from solen_plugin import Plugin, fail

try:
    import fcntl
except ImportError:
    fcntl = None

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
_lock_fh = None
_last_control: dict[str, object] = {}
_login_ready: dict[str, bool] = {}


@plugin.on_hello
def on_hello(ctx):
    global _lock_fh
    ddir = Path(ctx.data_dir)
    ddir.mkdir(parents=True, exist_ok=True)
    if ctx.session_role in ("account", "login"):
        fh = open(ddir / "exclusive.lock", "a+", encoding="utf-8")
        if fcntl is not None:
            try:
                fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                fail("broken", f"lock conflict: {exc}")
        _lock_fh = fh


@plugin.on_control
def on_control(upd):
    _last_control["proxy"] = upd.proxy
    _last_control["speed_limit"] = upd.speed_limit
    _last_control["downloads"] = dict(upd.downloads)


@plugin.on_shutdown
def on_shutdown():
    global _lock_fh
    if _lock_fh is not None:
        if fcntl is not None:
            try:
                fcntl.flock(_lock_fh.fileno(), fcntl.LOCK_UN)
            except Exception:
                pass
        _lock_fh.close()
        _lock_fh = None


@plugin.on("claim")
def on_claim(_ctx, req):
    return {"claim": "claim" if "/ok/" in str(req["url"]) else "none"}


@plugin.on("options")
def on_options(_ctx, _req):
    return {"options": [{"value": "std", "label": "标准", "enabled": True, "reason": None}]}


@plugin.on("login")
def on_login(ctx, req):
    sys.stderr.write("TOP_SECRET_LOGIN_STDERR_TOKEN\n")
    sys.stderr.flush()
    flow = str(req["flow"])
    ev = str(req["event"])
    if ev == "cancel":
        _login_ready.pop(flow, None)
        return {"cancelled": True}
    if ev == "open":
        if flow == "fail-open":
            fail("other", "故意在 open 失败验证 stderr 被屏蔽")
        _login_ready[flow] = False
        cdir = Path(ctx.cache_dir)
        cdir.mkdir(parents=True, exist_ok=True)
        (cdir / "login_cache.bin").write_bytes(b"ephem")
        return {"view": {
            "rev": 1,
            "title": "扫码或表单",
            "blocks": [
                {"type": "note", "tone": "error", "text": "多行说明\n第二行"},
                {"type": "qr", "payload": "https://acctmux.test/qr/abc", "expires_in": 45, "poll_ms": 1000}
            ],
            "actions": [{"id": "to_form", "label": "切表单", "send": []}]
        }}
    if ev == "poll":
        if not _login_ready.get(flow, False):
            _login_ready[flow] = True
            return {"pending": True}
        return {"view": {
            "rev": 2,
            "title": "完整表单验证",
            "blocks": [
                {"type": "form", "fields": [
                    {"key": "user", "type": "text", "label": "用户", "value": "u-1", "required": True},
                    {"key": "rem", "type": "bool", "label": "记住", "value": True},
                    {"key": "region", "type": "enum", "label": "区域", "value": "ap", "options": [
                        {"value": "ap", "label": "亚太"},
                        {"value": "eu", "label": "欧洲"}
                    ]},
                    {"key": "code", "type": "otp", "label": "验证码", "length": 6, "required": True},
                    {"key": "pwd", "type": "password", "label": "密码", "required": True}
                ]}
            ],
            "actions": [{"id": "finish", "label": "完成登录", "send": ["user", "rem", "region", "code", "pwd"]}]
        }}
    if ev == "submit":
        act = str(req["action"])
        if act == "to_form":
            _login_ready[flow] = True
            return on_login(ctx, {"flow": flow, "event": "poll"})
        vals = req["values"]
        assert vals["code"] == "123456"
        assert vals["pwd"] == "  keep-spaces  "
        assert vals["rem"] is True
        assert vals["region"] == "eu"
        uid = str(vals["user"])
        (Path(ctx.data_dir) / "session.db").write_text(f"sess:{uid}", encoding="utf-8")
        return {"account": {"id": uid, "name": f"Name-{uid}", "handle": f"@{uid}", "detail": "OK"}}
    fail("unsupported", ev)


@plugin.on("browse")
def on_browse(_ctx, req):
    ev = str(req["event"])
    if ev == "cancel":
        return {"cancelled": True}
    if ev == "open":
        if not req.get("account_id"):
            fail("account_required", "浏览需账号", reason="missing")
        return {"view": {
            "rev": 1,
            "title": "选择频道",
            "blocks": [
                {"type": "list", "key": "ch", "label": "频道", "value": "c1", "items": [
                    {"id": "c1", "title": "频道一", "detail": "10 项"},
                    {"id": "c2", "title": "频道二"}
                ]},
                {"type": "form", "fields": [
                    {"key": "q", "type": "text", "label": "过滤", "value": "", "required": False}
                ]}
            ],
            "actions": [
                {"id": "next_page", "label": "下一页", "send": ["ch"]},
                {"id": "pick", "label": "选定", "send": ["ch", "q"]}
            ]
        }}
    if ev == "submit":
        if req["action"] == "next_page":
            return {"view": {
                "rev": 2,
                "title": "选择频道（第 2 页）",
                "blocks": [
                    {"type": "list", "key": "ch", "label": "频道", "value": "c2", "items": [
                        {"id": "c2", "title": "频道二"}
                    ]}
                ],
                "actions": [{"id": "pick", "label": "选定", "send": ["ch"]}]
            }}
        ch = req["values"]["ch"]
        return {"entries": [
            {"url": f"https://acctmux.test/ok/{ch}", "id": f"e-{ch}", "title": f"Item-{ch}", "size": 4096}
        ]}
    fail("unsupported", ev)


@plugin.on("resolve")
def on_resolve(ctx, req):
    url = str(req["url"])
    ctx.stage("cookies")
    ctx.stage("extracting")
    if "/redirect" in url:
        return {"redirect": {"url": "https://acctmux.test/direct.mp4", "headers": {"X-Test": "1"}}}
    if "/playlist" in url:
        return {"entries": [{"url": "https://acctmux.test/ok/p1", "id": "p1", "title": "P1", "size": 1024}]}
    if "/private" in url and not req.get("account_id"):
        fail("account_required", "需登录", reason="expired", account_id="u-1")
    time.sleep(0.05)
    return {"media": {
        "source": "AcctMux",
        "id": f"m-{req.get('account_id') or 'anon'}",
        "title": "Sample",
        "formats": [{
            "id": "f1",
            "url": url,
            "protocol": "http",
            "ext": "mp4",
            "video": "avc1",
            "audio": "mp4a",
            "size": {"bytes": 32768, "exact": True},
            "download": "plugin"
        }]
    }}


@plugin.on("download")
def on_download(ctx, req):
    dest = Path(str(req["dir"])) / str(req["name"])
    slow = "slow" in str(req["url"])
    total = 32768
    done = 0
    with open(dest, "wb") as fh:
        for _ in range(4):
            ctx.check_cancelled()
            chunk = b"D" * 8192
            fh.write(chunk)
            fh.flush()
            done += len(chunk)
            ctx.throttle(len(chunk))
            ctx.progress(done, total)
            if slow:
                for _ in range(20):
                    ctx.check_cancelled()
                    time.sleep(0.03)
    return {}


@plugin.on("key")
def on_key(_ctx, req):
    raw = base64.b64decode(req["raw"])
    key_bytes = (raw + b"\x00" * 16)[:16]
    return {"key": base64.b64encode(key_bytes).decode("ascii")}


@plugin.on("segment")
def on_segment(_ctx, req):
    data = Path(str(req["input"])).read_bytes()
    Path(str(req["output"])).write_bytes(data[::-1])
    return {}


@plugin.on("logout")
def on_logout(_ctx, _req):
    return {"revoked": True}


@plugin.on("cleanup")
def on_cleanup(_ctx, _req):
    return {"cleaned": json.dumps(_last_control, sort_keys=True)}


if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let rt = Runtime::new().unwrap();
    let cancel = CancellationToken::new();

    // 1. conformance 一致性自检（role: "quick" + shutdown 退出码 0 + claims.tests.json）
    let mut runtimes = BTreeMap::new();
    runtimes.insert(RuntimeKind::Python, dev_python());
    let report = rt
        .block_on(run_check(&CheckOptions {
            plugin_dir: pdir.clone(),
            runtimes,
            site_dir: None,
            claims_tests: None,
            max_ask: Some(2),
            static_claims_only: false,
            timeout: Duration::from_secs(15),
        }))
        .unwrap();
    assert_eq!(report.tested_urls, 2);
    assert!(report.mismatches.is_empty());

    let home = Home::new(dir.join("home"), None);
    let plugin_work = home.root().join("installed/acct-mux");
    std::fs::create_dir_all(&plugin_work).unwrap();
    let gates = home.slot_gates();
    let runner = make_arc_runner(&pdir, &plugin_work, gates.clone(), Duration::from_secs(15));
    assert!(runner.is_multiplex());

    let ack = rt.block_on(runner.hello_check(&cancel)).unwrap();
    assert_eq!(ack.protocol, Some(2));
    assert_eq!(ack.ui_version, Some(1));

    // 2. Quick 槽 claim 与 options
    assert_eq!(
        rt.block_on(runner.claim(&Url::parse("https://acctmux.test/ok/9").unwrap(), &cancel))
            .unwrap(),
        ClaimAnswer::Claim
    );
    let opts = rt.block_on(runner.options("tier", &cancel)).unwrap();
    assert_eq!(opts.len(), 1);

    // 3. 登录 open 失败时 stderr 被严格屏蔽（不含 TOP_SECRET_LOGIN_STDERR_TOKEN）
    let Err(err) = rt.block_on(runner.open_login("fail-open", None, &cancel)) else {
        panic!("fail-open 应当返回错误");
    };
    assert!(
        !err.to_string().contains("TOP_SECRET_LOGIN_STDERR_TOKEN"),
        "login 错误消息绝不能拼接子进程 stderr：{err}"
    );
    rt.block_on(home.discard_ephemeral_login("acct-mux", "fail-open"));

    // 4. 打开临时登录槽取消 + 正常扫码 poll -> 完整表单提交 -> commit_ephemeral_account 转正 + 同号重登 .bak 替换
    let (cancel_sess, _) = rt
        .block_on(runner.open_login("flow-cancel", None, &cancel))
        .unwrap();
    assert_eq!(cancel_sess.flow(), "flow-cancel");
    assert_eq!(cancel_sess.op(), Op::Login);
    assert!(!cancel_sess.is_finished());
    rt.block_on(cancel_sess.cancel()).unwrap();
    rt.block_on(home.discard_ephemeral_login("acct-mux", "flow-cancel"));

    let login_once = |flow_name: &str| {
        let (mut sess, step1) = rt
            .block_on(runner.open_login(flow_name, None, &cancel))
            .unwrap();
        assert!(matches!(step1, LoginStep::View(_)));
        assert_eq!(sess.current_rev(), 1);
        assert!(sess.current_view().unwrap().qr_block().is_some());
        let p1 = rt.block_on(sess.poll_login(&cancel)).unwrap();
        assert!(matches!(p1, LoginStep::Pending));
        let p2 = rt.block_on(sess.poll_login(&cancel)).unwrap();
        assert!(matches!(p2, LoginStep::View(_)));
        assert_eq!(sess.current_rev(), 2);
        // rev=2 无二维码，再调 poll_login 必须在宿主侧直接拒绝
        assert!(rt.block_on(sess.poll_login(&cancel)).is_err());

        let mut inputs = BTreeMap::new();
        inputs.insert("user".to_owned(), serde_json::json!("u-1"));
        inputs.insert("rem".to_owned(), serde_json::json!(true));
        inputs.insert("region".to_owned(), serde_json::json!("eu"));
        inputs.insert("code".to_owned(), serde_json::json!("123456"));
        inputs.insert("pwd".to_owned(), serde_json::json!("  keep-spaces  "));
        let done = rt
            .block_on(sess.submit_login("finish", &inputs, &cancel))
            .unwrap();
        match done {
            LoginStep::Account(acct) => assert_eq!(acct.id, "u-1"),
            other => panic!("预期登录返回 Account，实际：{other:?}"),
        }
        assert!(sess.is_finished());
        rt.block_on(home.commit_ephemeral_account("acct-mux", flow_name, "u-1"))
            .unwrap();
    };
    login_once("flow-1");

    // 在账号缓存目录放入 staging 断点文件与非 staging 旧缓存，验证同账号重登保留 staging 并清理旧缓存
    let acct_key = account_dir_key("u-1");
    let acct_cache = home.cache_dir("acct-mux").join("accounts").join(&acct_key);
    std::fs::create_dir_all(acct_cache.join("staging/task-7")).unwrap();
    std::fs::write(acct_cache.join("staging/task-7/media.mp4.part"), b"part").unwrap();
    std::fs::write(acct_cache.join("stale.cache"), b"old").unwrap();
    login_once("flow-2");
    assert!(acct_cache.join("staging/task-7/media.mp4.part").is_file());
    assert!(!acct_cache.join("stale.cache").exists());

    // 5. browse 多步翻页提交与取消
    let (bsess_cancel, _) = rt
        .block_on(runner.open_browse("b-cancel", "feed", Some("u-1"), None, &cancel))
        .unwrap();
    rt.block_on(bsess_cancel.cancel()).unwrap();

    let (mut bsess, bstep1) = rt
        .block_on(runner.open_browse("b-1", "feed", Some("u-1"), None, &cancel))
        .unwrap();
    assert!(matches!(bstep1, BrowseStep::View(_)));
    let mut b_in = BTreeMap::new();
    b_in.insert("ch".to_owned(), serde_json::json!("c1"));
    let bstep2 = rt
        .block_on(bsess.submit_browse("next_page", &b_in, &cancel))
        .unwrap();
    assert!(matches!(bstep2, BrowseStep::View(_)));
    b_in.insert("ch".to_owned(), serde_json::json!("c2"));
    let bdone = rt
        .block_on(bsess.submit_browse("pick", &b_in, &cancel))
        .unwrap();
    match bdone {
        BrowseStep::Entries(entries) => {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].size, Some(4096));
        }
        other => panic!("预期返回 Entries：{other:?}"),
    }

    // 6. 匿名槽 AccountRequired 映射 + 同账号常驻进程全双工并发 resolve（Media / Redirect / Entries）
    let mut anon_req = ResolveRequest::new(Url::parse("https://acctmux.test/private").unwrap());
    match rt.block_on(runner.resolve(&anon_req, None, &cancel)) {
        Err(PluginError::AccountRequired {
            reason, account_id, ..
        }) => {
            assert_eq!(reason, AccountReason::Expired);
            assert_eq!(account_id.as_deref(), Some("u-1"));
        }
        other => panic!("预期 AccountRequired：{other:?}"),
    }

    anon_req.account_id = Some("u-1".to_owned());
    let mut redir_req = ResolveRequest::new(Url::parse("https://acctmux.test/redirect").unwrap());
    redir_req.account_id = Some("u-1".to_owned());
    let mut list_req = ResolveRequest::new(Url::parse("https://acctmux.test/playlist").unwrap());
    list_req.account_id = Some("u-1".to_owned());
    let (r1, r2, r3) = rt.block_on(async {
        tokio::join!(
            runner.resolve(&anon_req, None, &cancel),
            runner.resolve(&redir_req, None, &cancel),
            runner.resolve(&list_req, None, &cancel),
        )
    });
    let ResolveOutput::Media(media) = r1.unwrap() else {
        panic!("预期 Media");
    };
    assert!(matches!(r2.unwrap(), ResolveOutput::Redirect(_)));
    assert!(matches!(r3.unwrap(), ResolveOutput::Entries(_)));

    // 7. 同进程并发 download + update_control 动态调速切代理 + 单条 cancel 隔离 + HookSession 复用
    let stage1 = runner.slot_staging_task_dir(Some("u-1"), 101);
    let stage2 = runner.slot_staging_task_dir(Some("u-1"), 102);
    let fmt = media.formats[0].key();
    let mut dl_slow = DownloadRequest::new(Url::parse("https://acctmux.test/dl/slow").unwrap());
    dl_slow.account_id = Some("u-1".to_owned());
    dl_slow.media_id = "m-u-1".to_owned();
    dl_slow.task_id = Some(101);
    dl_slow.speed_limit = Some(1_048_576);

    let mut dl_fast = DownloadRequest::new(Url::parse("https://acctmux.test/dl/fast").unwrap());
    dl_fast.account_id = Some("u-1".to_owned());
    dl_fast.media_id = "m-u-1".to_owned();
    dl_fast.task_id = Some(102);

    let cancel_slow = CancellationToken::new();
    let r_slow = runner.clone();
    let r_fast = runner.clone();
    let fmt1 = fmt.clone();
    let fmt2 = fmt;
    let out_slow = stage1.join("media.mp4");
    let out_fast = stage2.join("media.mp4");
    let cs = cancel_slow.clone();
    let cf = cancel.clone();

    rt.block_on(async {
        let h_slow = tokio::spawn(async move {
            r_slow
                .download(&dl_slow, &fmt1, &out_slow, None, &|_, _| {}, &cs)
                .await
        });
        let h_fast = tokio::spawn(async move {
            r_fast
                .download(&dl_fast, &fmt2, &out_fast, None, &|_, _| {}, &cf)
                .await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let new_proxy = Url::parse("socks5://127.0.0.1:1080").unwrap();
        let mut tlimits = BTreeMap::new();
        tlimits.insert(101, Some(2_097_152));
        runner
            .update_control(
                Some(Some(&new_proxy)),
                Some(Some(4_194_304)),
                Some(&tlimits),
            )
            .await;
        cancel_slow.cancel();
        assert!(matches!(h_slow.await.unwrap(), Err(PluginError::Cancelled)));
        runner.wait_task_settled(101).await;
        h_fast.await.unwrap().unwrap();
    });

    // HookSession 在同一账号槽上直接走多路复用请求，不触发 exclusive.lock 冲突
    let hook_dir = acct_cache.join("hooks");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let seg_in = hook_dir.join("in.ts");
    let seg_out = hook_dir.join("out.ts");
    std::fs::write(&seg_in, b"ABCD").unwrap();
    let hooks = runner.hook_session_for_account(Some(&hook_dir), Some("u-1"));
    let src_url = Url::parse("https://acctmux.test/hls/master.m3u8").unwrap();
    let key_url = Url::parse("https://acctmux.test/hls/key.bin").unwrap();
    let seg_url = Url::parse("https://acctmux.test/hls/seg0.ts").unwrap();
    let key = rt
        .block_on(hooks.key(
            &KeyRequest {
                url: &src_url,
                key_url: &key_url,
                raw: b"0123456789abcdef",
                iv: Some("0x01"),
            },
            &cancel,
        ))
        .unwrap();
    assert_eq!(&key, b"0123456789abcdef");
    rt.block_on(hooks.segment(
        &SegmentRequest {
            url: &src_url,
            segment_url: &seg_url,
            sequence: Some(0),
            init: false,
            input: &seg_in,
            output: &seg_out,
        },
        &cancel,
    ))
    .unwrap();
    assert_eq!(std::fs::read(&seg_out).unwrap(), b"DCBA");
    rt.block_on(hooks.close());

    // cleanup + logout + shutdown_account_slot + 跨代际 Runner 热换无锁冲突
    rt.block_on(runner.cleanup(&src_url, Some("u-1"), "m-u-1", "f1", &cancel))
        .unwrap();
    rt.block_on(runner.logout(Some("u-1"), None, &cancel))
        .unwrap();
    rt.block_on(runner.shutdown_account_slot("u-1"));

    rt.block_on(runner.retire_idle_workers());
    let runner_gen2 = make_arc_runner(&pdir, &plugin_work, gates.clone(), Duration::from_secs(15));
    assert!(matches!(
        rt.block_on(runner_gen2.resolve(&anon_req, None, &cancel))
            .unwrap(),
        ResolveOutput::Media(_)
    ));
    rt.block_on(runner_gen2.wait_idle());
    rt.block_on(runner_gen2.stop_workers());
    rt.block_on(runner.stop_workers());
}

#[tokio::test]
async fn multiplex_syncs_control_before_first_request_and_retires_rejected_sessions() {
    let dir = test_dir("mux-control");
    let pkg = dir.join("pkg");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.json"),
        serde_json::json!({
            "protocol": 2, "min_solen_version": "0.7.0", "id": "mux-control",
            "name": "控制消息测试", "version": "1.0.0", "entry": "main.py",
            "ops": ["resolve", "download"], "runtimes": ["python"], "claims": [{"hosts": ["control.test"]}],
            "session": {"mode": "multiplex", "scope": "plugin"}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pkg.join("main.py"),
        r#"import time
from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on_hello
def hello(ctx):
    Path("entered").touch()
    while not Path("release").exists():
        time.sleep(0.01)

@plugin.on_control
def control(update):
    if update.proxy.startswith("socks4:"):
        fail("proxy", "proxy rejected")

@plugin.on("resolve")
def resolve(ctx, req):
    with Path("requests").open("a", encoding="utf8") as f:
        print(ctx.proxy, req["proxy"], sep="|", file=f)
    if req["url"].endswith("/pending"):
        pending = Path("pending")
        pending.touch()
        while pending.exists():
            time.sleep(0.01)
    return {"redirect": {"url": req["url"], "headers": {}}}

@plugin.on("download")
def download(ctx, req):
    (Path(req["dir"]) / req["name"]).write_text(ctx.proxy + "|" + req["proxy"], encoding="utf8")
    return {}

@plugin.on_shutdown
def shutdown():
    Path("stopped").touch()

plugin.run()
"#,
    )
    .unwrap();
    let runner = make_arc_runner(
        &pkg,
        &dir,
        Arc::new(SlotGateRegistry::new()),
        Duration::from_secs(5),
    );
    let data = dir.join("data");
    let request = ResolveRequest::new(Url::parse("https://control.test/file").unwrap());
    let cancel = CancellationToken::new();
    let proxy = Url::parse("socks5://127.0.0.1:1080").unwrap();
    let rejected = Url::parse("socks4://127.0.0.1:1080").unwrap();
    let during_hello = async |target: &Url| {
        let change = async {
            while !data.join("entered").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            runner.update_control(Some(Some(target)), None, None).await;
            std::fs::write(data.join("release"), []).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(runner.resolve(&request, None, &cancel), change).0
        })
        .await
        .unwrap()
    };
    during_hello(&proxy).await.unwrap();
    // 未改代理时，每次请求仍保留系统代理按站点决定的直连结果。
    runner.resolve(&request, None, &cancel).await.unwrap();
    let expected = format!("{proxy}|{proxy}\n{proxy}|\n");
    let requests = || {
        std::fs::read_to_string(data.join("requests"))
            .unwrap()
            .replace("\r\n", "\n")
    };
    assert_eq!(requests(), expected);

    runner
        .update_control(Some(Some(&rejected)), None, None)
        .await;
    assert!(data.join("stopped").exists());
    let error = runner
        .resolve(&request, Some(&rejected), &cancel)
        .await
        .unwrap_err();
    let rejected_error = PluginError::Connection {
        fault: solen_plugin::ConnectionFault::Proxy,
        direct: false,
        detail: "proxy rejected".to_owned(),
    };
    assert_eq!(error, rejected_error);
    runner.update_control(Some(None), None, None).await;
    for name in ["entered", "release", "stopped"] {
        std::fs::remove_file(data.join(name)).unwrap();
    }
    let error = during_hello(&rejected).await.unwrap_err();
    assert_eq!(error, rejected_error);
    assert!(data.join("stopped").exists());
    assert_eq!(requests(), expected);
    runner.update_control(Some(None), None, None).await;
    runner.resolve(&request, None, &cancel).await.unwrap();
    assert_eq!(requests(), format!("{expected}|\n"));
    // 错误配置已经改正时，首次重试应直接拉起新进程。
    runner
        .update_control(Some(Some(&rejected)), None, None)
        .await;
    runner.update_control(Some(None), None, None).await;
    runner.resolve(&request, None, &cancel).await.unwrap();
    assert_eq!(requests(), format!("{expected}|\n|\n"));

    // 模拟保存设置后广播延迟、乱序，以及下载携带任务启动时的旧代理。
    let mut broadcasts = Vec::new();
    for port in 8081..=8085 {
        let latest = Url::parse(&format!("socks5://127.0.0.1:{port}")).unwrap();
        runner.set_proxy_resolver(move |url| {
            Ok((url.and_then(Url::host_str) != Some("local.test")).then(|| latest.clone()))
        });
        broadcasts.push(runner.refresh_proxy());
    }
    let (_, selected) = runner
        .resolve_with_proxy(&request, None, &cancel)
        .await
        .unwrap();
    for broadcast in broadcasts.into_iter().rev() {
        broadcast.await;
    }
    runner.update_control(None, Some(Some(7777)), None).await;
    let latest = "socks5://127.0.0.1:8085";
    assert_eq!(selected.as_ref().map(Url::as_str), Some(latest));
    let output = runner.slot_staging_task_dir(None, 17).join("media.bin");
    let format = solen_plugin::FormatKey {
        id: "one".to_owned(),
        ext: None,
        video: solen_plugin::Track::Unknown,
        audio: solen_plugin::Track::Unknown,
        height: None,
        language: None,
        size: None,
    };
    let download = DownloadRequest::new(request.url.clone());
    runner
        .download(&download, &format, &output, None, &|_, _| {}, &cancel)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        format!("{latest}|{latest}")
    );
    let bypass = ResolveRequest::new(Url::parse("https://local.test/file").unwrap());
    let (_, selected) = runner
        .resolve_with_proxy(&bypass, Some(&proxy), &cancel)
        .await
        .unwrap();
    assert!(selected.is_none());
    assert!(requests().ends_with(&format!("{latest}|{latest}\n{latest}|\n")));

    let failed = std::sync::atomic::AtomicBool::new(false);
    runner.set_proxy_resolver(move |_| {
        if failed.swap(true, std::sync::atomic::Ordering::Relaxed) {
            Ok(None)
        } else {
            Err(PluginError::Proxy("系统代理不可用".to_owned()))
        }
    });
    let before = requests();
    assert!(matches!(
        runner.resolve(&request, None, &cancel).await,
        Err(PluginError::Proxy(_))
    ));
    assert_eq!(requests(), before);
    runner
        .resolve(&request, Some(&proxy), &cancel)
        .await
        .unwrap();
    assert_eq!(requests(), format!("{before}|\n"));

    // 在插件收到请求后切换代理，第一次结果失效。仅调速不影响第二次解析签发的地址。
    let pending = data.join("pending");
    let slow = ResolveRequest::new(Url::parse("https://control.test/pending").unwrap());
    let wait_pending = async || {
        while !pending.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let change = async |target: Option<Url>| {
        wait_pending().await;
        runner.set_proxy_resolver(move |_| Ok(target.clone()));
        runner.refresh_proxy().await;
        std::fs::remove_file(&pending).unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let (result, ()) = tokio::join!(runner.resolve_with_proxy(&slow, None, &cancel), async {
            change(Some(proxy.clone())).await;
            wait_pending().await;
            runner.update_control(None, Some(Some(1234)), None).await;
            std::fs::remove_file(&pending).unwrap();
        });
        assert_eq!(result.unwrap().1.as_ref(), Some(&proxy));
        let (result, ()) = tokio::join!(runner.resolve_with_proxy(&slow, None, &cancel), async {
            change(None).await;
            change(Some(proxy.clone())).await;
        });
        assert!(matches!(result, Err(PluginError::Network(_))));
    })
    .await
    .unwrap();
    runner.stop_workers().await;
}

#[test]
fn multiplex_plugin_scope_timeout_escalation_protocol_violations_and_collateral_reset() {
    let dir = test_dir("plug-mux-faults");
    let pdir = dir.join("pkg");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "plug-faults",
            "name": "多路复用容错测试",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["faults.test"] }],
            "session": { "mode": "multiplex", "scope": "plugin" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pdir.join("main.py"),
        r#"from __future__ import annotations
import sys
import time
from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on("resolve")
def on_resolve(ctx, req):
    url = str(req["url"])
    if "polite_timeout" in url:
        for _ in range(40):
            ctx.check_cancelled()
            time.sleep(0.05)
    elif "hard_hang" in url:
        (Path(ctx.data_dir) / "hang_entered").write_text("1", encoding="utf-8")
        ctx.on_cancel(lambda: time.sleep(15.0))
        time.sleep(15.0)
    elif "sibling_wait" in url:
        (Path(ctx.data_dir) / "sib_entered").write_text("1", encoding="utf-8")
        time.sleep(15.0)
    elif "bad_wire_id" in url:
        sys.__stdout__.write('{"id": 999999, "ok": {}}\n')
        sys.__stdout__.flush()
        time.sleep(2.0)
    return {"redirect": {"url": "https://faults.test/ok.mp4", "headers": {}}}


if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let rt = Runtime::new().unwrap();
    let cancel = CancellationToken::new();
    let gates = Arc::new(SlotGateRegistry::new());
    let runner = make_arc_runner(&pdir, &dir.join("work"), gates, Duration::from_secs(1));

    // 1. 礼貌响应取消的超时请求：1 秒超时后经 op: "cancel" 协作退出，返回 TimedOut(1)，进程继续可用
    let polite = ResolveRequest::new(Url::parse("https://faults.test/polite_timeout").unwrap());
    match rt.block_on(runner.resolve(&polite, None, &cancel)) {
        Err(PluginError::TimedOut(1)) => {}
        other => panic!("预期 TimedOut(1)：{other:?}"),
    }
    let ok_req = ResolveRequest::new(Url::parse("https://faults.test/normal").unwrap());
    assert!(rt.block_on(runner.resolve(&ok_req, None, &cancel)).is_ok());

    // 2. 协议违例（未分配请求 id）：立即强杀进程并返回 Crashed；下一次请求自动拉起新进程成功
    let bad = ResolveRequest::new(Url::parse("https://faults.test/bad_wire_id").unwrap());
    assert!(matches!(
        rt.block_on(runner.resolve(&bad, None, &cancel)),
        Err(PluginError::Crashed(_))
    ));
    assert!(rt.block_on(runner.resolve(&ok_req, None, &cancel)).is_ok());

    // 3. 卡死且不响应 op: "cancel"：两阶段升级强杀进程组，主请求返回 TimedOut(1)，同进程并发兄弟请求返回 CollateralReset
    let r1 = runner.clone();
    let r2 = runner.clone();
    let c1 = cancel.clone();
    let c2 = cancel.clone();
    rt.block_on(async {
        let hang_req = ResolveRequest::new(Url::parse("https://faults.test/hard_hang").unwrap());
        let sib_req = ResolveRequest::new(Url::parse("https://faults.test/sibling_wait").unwrap());
        // 给 sibling_wait 留更长的超时，避免它自己先超时（此处 runner.timeout 为 1s，故改用 user cancel 触发 5s 升级强杀）
        let hang_cancel = CancellationToken::new();
        let hc = hang_cancel.clone();
        let work_long = dir.join("work-long");
        let runner_long = make_arc_runner(
            &pdir,
            &work_long,
            Arc::new(SlotGateRegistry::new()),
            Duration::from_secs(20),
        );
        let rl1 = runner_long.clone();
        let rl2 = runner_long.clone();
        let h1 = tokio::spawn(async move { rl1.resolve(&hang_req, None, &hc).await });
        let h2 = tokio::spawn(async move { rl2.resolve(&sib_req, None, &c2).await });
        let hang_flag = work_long.join("data/hang_entered");
        let sib_flag = work_long.join("data/sib_entered");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !hang_flag.is_file() || !sib_flag.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("等待两条并发请求进入同一常驻子进程超时");
        hang_cancel.cancel();
        assert!(matches!(h1.await.unwrap(), Err(PluginError::Cancelled)));
        assert!(matches!(
            h2.await.unwrap(),
            Err(PluginError::CollateralReset(_))
        ));
        runner_long.stop_workers().await;
        let _ = (r1, r2, c1);
    });

    rt.block_on(runner.stop_workers());
}

#[tokio::test]
async fn browse_navigation_handles_split_replies_and_imports_only_explicit_selection() {
    use base64::Engine as _;
    use serde_json::json;
    let dir = test_dir("navigation");
    let pkg = dir.join("pkg");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.json"),
        json!({
            "protocol": 2, "min_solen_version": "0.7.0",
            "id": "navigation", "name": "浏览测试", "version": "1.0.0",
            "entry": "main.py", "ops": ["browse"], "runtimes": ["python"], "claims": [],
            "session": {"mode": "multiplex", "scope": "plugin"},
            "ui": {"version": 2, "entries": [{"key": "media", "op": "browse", "label": "媒体"}]}
        })
        .to_string(),
    )
    .unwrap();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode_image(&image::RgbImage::new(128, 128))
        .unwrap();
    std::fs::write(
        pkg.join("avatar"),
        base64::engine::general_purpose::STANDARD.encode(jpeg),
    )
    .unwrap();
    // 视图超过管道容量。插件在转义序列中间暂停，等待宿主调速唤醒响应读取循环。
    std::fs::write(
        pkg.join("main.py"),
        r#"import json, sys
from pathlib import Path

def reply(req, ok):
    print(json.dumps({"id": req["id"], "ok": ok}), flush=True)

def receive():
    return json.loads(sys.stdin.buffer.readline())

hello = receive()
assert 2 in hello["ui_versions"]
reply(hello, {"id": "navigation", "version": "1.0.0", "ops": ["browse"],
              "protocol": 2, "ui_version": 2, "session": "multiplex"})
avatar = Path(__file__).with_name("avatar").read_text(encoding="ascii")
nav = {"type": "navigation", "key": "folder", "label": "目录", "action": "open",
       "items": [{"id": str(i), "title": "目录", "avatar_jpeg": avatar} for i in range(90)],
       "tools": [{"id": "refresh", "label": "刷新", "send": []}]}
first = {"rev": 1, "title": "目录", "blocks": [nav], "actions": []}
guard = receive()
assert guard["flow"] == "guard" and guard["event"] == "open"
reply(guard, {"view": first})
req = receive()
assert req["flow"] == "main" and req["event"] == "open"
data = json.dumps({"id": req["id"], "ok": {"view": first}}).encode("ascii") + b"\n"
split = data.rindex(b"\\u") + 2
sys.stdout.buffer.write(data[:split])
sys.stdout.buffer.flush()
(Path(hello["data_dir"]) / "partial").touch()
control = receive()
assert control["op"] == "control"
sys.stdout.buffer.write(data[split:])
sys.stdout.buffer.flush()
reply(control, {})
nav["items"] = nav["items"][:3]

req = receive()
assert req["action"] == "refresh" and req["values"] == {} and req["rev"] == 1
reply(req, {"view": dict(first, rev=2)})
req = receive()
assert req["action"] == "open" and req["values"] == {"folder": "2"} and req["rev"] == 2
files = {"type": "multi_list", "label": "媒体", "key": "files", "value": [],
         "items": [{"id": i, "title": i} for i in ("a", "b", "c")]}
reply(req, {"view": {"rev": 3, "title": "媒体", "blocks": [dict(nav, value="2"), files],
                     "actions": [{"id": "import", "label": "导入", "send": ["files"]}]}})
req = receive()
assert req["action"] == "import" and req["values"] == {"files": ["c", "a"]} and req["rev"] == 3
results = {"entries": [{"url": "https://example.test/" + i} for i in req["values"]["files"]]}
reply(req, results)
req = receive()
assert req["flow"] == "guard" and req["action"] == "open"
reply(req, results)
reply(receive(), {})
"#,
    )
    .unwrap();
    let runner = make_arc_runner(
        &pkg,
        &dir,
        Arc::new(SlotGateRegistry::new()),
        Duration::from_secs(10),
    );
    let cancel = CancellationToken::new();
    // 两个会话共用一个进程。启动和握手由运行器限时，10 秒只计分段读取和并发调速。
    let (mut guard, _) = runner
        .open_browse("guard", "media", None, None, &cancel)
        .await
        .expect("打开导航校验会话失败");
    let change_speed = async {
        while !dir.join("data/partial").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        runner.update_control(None, Some(Some(7777)), None).await;
        Ok(())
    };
    let ((mut flow, first), ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            runner.open_browse("main", "media", None, None, &cancel),
            change_speed
        )
    })
    .await
    .expect("分段读取和并发调速超过 10 秒")
    .expect("打开分段响应的浏览会话失败");
    let BrowseStep::View(view) = first else {
        panic!("应先返回目录")
    };
    let solen_plugin::UiBlock::Navigation { items, .. } = &view.blocks[0] else {
        panic!("应返回导航列表")
    };
    assert_eq!(
        items[89].avatar_rgba().unwrap().unwrap().dimensions(),
        (128, 128)
    );
    let mut values = BTreeMap::from([
        ("folder".to_owned(), json!("missing")),
        ("files".to_owned(), json!(["other"])),
    ]);
    flow.submit_browse("refresh", &values, &cancel)
        .await
        .unwrap();
    assert!(matches!(
        flow.submit_browse("open", &values, &cancel).await,
        Err(PluginError::Other(_))
    ));
    values.insert("folder".to_owned(), json!("2"));
    flow.submit_browse("open", &values, &cancel).await.unwrap();
    for invalid in [
        json!([]),
        json!(["a", "a"]),
        json!(["missing"]),
        json!("a"),
        json!([3]),
    ] {
        values.insert("files".to_owned(), invalid);
        assert!(matches!(
            flow.submit_browse("import", &values, &cancel).await,
            Err(PluginError::Other(_))
        ));
    }
    values.insert("files".to_owned(), json!(["c", "a"]));
    let BrowseStep::Entries(entries) = flow
        .submit_browse("import", &values, &cancel)
        .await
        .unwrap()
    else {
        panic!("应返回选中条目")
    };
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].url.as_deref(), Some("https://example.test/c"));
    assert!(matches!(
        guard.submit_browse("open", &values, &cancel).await,
        Err(PluginError::Crashed(msg)) if msg.contains("导航")
    ));
    runner.stop_workers().await;
}

#[tokio::test]
async fn sdk_browse_poll_completes_first_column_without_advancing_revision() {
    use serde_json::json;
    for session in [
        json!({"mode":"stateless"}),
        json!({"mode":"multiplex","scope":"plugin"}),
    ] {
        let dir = test_dir("navigation-poll");
        let pkg = dir.join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(
            pkg.join("plugin.json"),
            json!({
                "protocol":2,"min_solen_version":"0.7.0","id":"navigation","version":"1.0.0",
                "name":"浏览测试","entry":"main.py","ops":["browse"],"session":session,
                "ui":{"version":2,"entries":[{"key":"library","op":"browse","label":"媒体"}]}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            pkg.join("main.py"),
            r#"from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
first = {"id": "a", "title": "相册"}
items = [{"id": "b", "title": "相册", "detail": "2"}, dict(first, detail="1")]
nav = {"type": "navigation", "key": "album", "label": "目录", "action": "open"}
files = {"type": "multi_list", "key": "files", "label": "照片", "value": ["x"],
         "items": [{"id": "x", "title": "春游"}]}
waiting = True

@plugin.on("browse")
def browse(ctx, req):
    global waiting
    if req["event"] == "open":
        return {"view": {"rev": 1, "title": "媒体", "actions": [],
                         "blocks": [dict(nav, items=[first], value="a", pending=True), files]}}
    if req["event"] == "cancel":
        return {"cancelled": True}
    assert req["rev"] == 1
    if req["event"] == "poll":
        assert set(req) == {"id", "op", "event", "flow", "rev"}
        if req["flow"] == "invalid":
            return {"entries": [{"url": "https://example.test/x"}]}
        if waiting:
            waiting = False
            return {"pending": True}
        return {"items": items}
    assert req["event"] == "submit" and req["action"] == "open" and req["values"] == {"album": "b"}
    return {"view": {"rev": 2, "title": "相册", "actions": [],
                     "blocks": [dict(nav, items=items, value="b")]}}

plugin.run()
"#,
        )
        .unwrap();
        let runner = make_arc_runner(
            &pkg,
            &dir,
            Arc::new(SlotGateRegistry::new()),
            Duration::from_secs(10),
        );
        let cancel = CancellationToken::new();
        let (mut flow, BrowseStep::View(initial)) = runner
            .open_browse("media", "library", None, None, &cancel)
            .await
            .unwrap()
        else {
            panic!("应打开目录")
        };
        assert!(initial.navigation_pending());
        assert!(flow.poll_navigation(&cancel).await.unwrap().is_none());
        assert_eq!(flow.current_view(), Some(&initial));
        let updated = flow.poll_navigation(&cancel).await.unwrap().unwrap();
        assert!(!updated.navigation_pending());
        assert_eq!(updated.rev, initial.rev);
        assert_eq!(updated.blocks[1..], initial.blocks[1..]);
        assert_eq!(flow.current_view(), Some(&updated));
        let solen_plugin::UiBlock::Navigation { items, value, .. } = &updated.blocks[0] else {
            panic!("应保留首栏")
        };
        assert_eq!(value.as_deref(), Some("a"));
        assert_eq!(items[0].id, "b");
        assert_eq!(items[1].detail.as_deref(), Some("1"));
        assert!(matches!(
            flow.poll_navigation(&cancel).await,
            Err(PluginError::Other(_))
        ));
        let values = BTreeMap::from([("album".to_owned(), json!("b"))]);
        flow.submit_browse("open", &values, &cancel).await.unwrap();
        assert_eq!(flow.current_rev(), 2);
        flow.cancel().await.unwrap();

        let (mut invalid, _) = runner
            .open_browse("invalid", "library", None, None, &cancel)
            .await
            .unwrap();
        assert!(matches!(
            invalid.poll_navigation(&cancel).await,
            Err(PluginError::Crashed(_))
        ));
        assert!(invalid.is_finished());
        assert!(invalid.current_view().is_none());
        runner.stop_workers().await;
    }
}

#[tokio::test]
async fn sdk_navigation_read_errors_preserve_offsets_and_selection_until_a_terminal_error() {
    use serde_json::json;
    for session in [
        json!({"mode":"stateless"}),
        json!({"mode":"multiplex","scope":"plugin"}),
    ] {
        let dir = test_dir("navigation-retry");
        let pkg = dir.join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(
            pkg.join("plugin.json"),
            json!({
                "protocol":2, "min_solen_version":"0.7.0", "id":"navigation", "version":"1.0.0",
                "name":"浏览测试", "entry":"main.py", "ops":["browse", "login", "logout"], "session":session,
                "ui":{"version":2,"entries":[{"key":"library","op":"browse","label":"媒体"}]}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            pkg.join("main.py"),
            r#"from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
folders = {"type":"navigation", "key":"folder", "action":"pick", "label":"目录",
           "value":"a", "items":[{"id":"a", "title":"收藏"}], "pending":True}
albums = {"type":"navigation", "key":"album", "action":"open", "label":"相册",
          "value":"x", "items":[{"id":"x", "title":"春游"}], "more":True}
active = {}

@plugin.on("login")
def login(ctx, req):
    fail("unsupported", "未打开登录")

@plugin.on("logout")
def logout(ctx, req):
    return {}

@plugin.on("browse")
def browse(ctx, req):
    flow, event = req["flow"], req["event"]
    if event == "open":
        active[flow] = iter(["network", "retry_poll", "changed", "proxy", "ok", "rate_limited"])
        if flow == "opening":
            fail("network", "打开失败")
        return {"view":{"rev":1,"title":"媒体","actions":[],"blocks":[folders, albums]}}
    if event == "cancel":
        assert req["rev"] == {"opening":0, "reading":2}.get(flow, 1)
        del active[flow]
        with (Path(ctx.data_dir) / "released").open("a", encoding="ascii") as out:
            print(flow, file=out)
        return {"cancelled":True}
    assert req["rev"] == 1 and flow in active
    if flow == "expired":
        fail("account_required", "请重新登录", reason="expired")
    if event == "submit":
        if flow == "submit":
            fail("network", "提交失败")
        assert req["values"] == {"album":"y"}
        return {"view":{"rev":2,"title":"相册","actions":[],"blocks":[
            dict(folders, pending=False), dict(albums, items=[], reuse=True, value="y")]}}
    status = next(active[flow])
    if status in ("network", "retry_poll"):
        assert event == "poll"
        if status == "retry_poll":
            return {"items": folders["items"]}
    else:
        assert event == "extend" and req["key"] == "album"
        assert req["offset"] == (2 if status == "rate_limited" else 1)
    if status != "ok":
        fail(status, status)
    return {"items":[{"id":"y","title":"初雪"}],"more":True}

plugin.run()
"#,
        )
        .unwrap();
        let runner = make_arc_runner(
            &pkg,
            &dir,
            Arc::new(SlotGateRegistry::new()),
            Duration::from_secs(10),
        );
        let cancel = CancellationToken::new();
        let open = |flow| runner.open_browse(flow, "library", None, None, &cancel);
        let (mut reading, BrowseStep::View(initial)) = open("reading").await.unwrap() else {
            panic!("应打开目录")
        };
        assert!(matches!(
            reading.poll_navigation(&cancel).await,
            Err(PluginError::Network(_))
        ));
        assert!(!reading.is_finished());
        assert_eq!(reading.current_view(), Some(&initial));
        let synced = reading.poll_navigation(&cancel).await.unwrap().unwrap();
        assert!(!synced.navigation_pending());
        assert!(matches!(
            reading.extend_navigation(&cancel).await,
            Err(PluginError::Changed(_))
        ));
        assert!(matches!(
            reading.extend_navigation(&cancel).await,
            Err(PluginError::Connection {
                fault: solen_plugin::ConnectionFault::Proxy,
                ..
            })
        ));
        assert_eq!(reading.current_view(), Some(&synced));
        let appended = reading.extend_navigation(&cancel).await.unwrap();
        assert!(matches!(
            reading.extend_navigation(&cancel).await,
            Err(PluginError::RateLimited(_))
        ));
        assert_eq!(reading.current_view(), Some(&appended));

        assert!(matches!(
            open("opening").await,
            Err(PluginError::Network(_))
        ));
        let (mut expired, _) = open("expired").await.unwrap();
        assert!(matches!(
            expired.poll_navigation(&cancel).await,
            Err(PluginError::AccountRequired {
                reason: AccountReason::Expired,
                ..
            })
        ));
        assert!(expired.is_finished());
        assert!(expired.current_view().is_none());
        expired.cancel().await.unwrap();

        let (mut submit, _) = open("submit").await.unwrap();
        let mut values = BTreeMap::from([("album".to_owned(), json!("x"))]);
        assert!(matches!(
            submit.submit_browse("open", &values, &cancel).await,
            Err(PluginError::Network(_))
        ));
        assert!(submit.is_finished());
        submit.cancel().await.unwrap();
        if runner.is_multiplex() {
            assert_eq!(
                std::fs::read_to_string(dir.join("data/released"))
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>(),
                ["opening", "expired", "submit"]
            );
        }
        values.insert("album".to_owned(), json!("y"));
        reading
            .submit_browse("open", &values, &cancel)
            .await
            .unwrap();
        assert_eq!(reading.current_rev(), 2);
        reading.cancel().await.unwrap();
        runner.stop_workers().await;
    }
}

#[tokio::test]
async fn sdk_browse_loads_visible_avatars_and_streams_media_across_empty_batches() {
    use base64::Engine as _;
    use serde_json::json;
    use solen_plugin::UiBlock;
    for session in [
        json!({"mode":"stateless"}),
        json!({"mode":"multiplex","scope":"plugin"}),
    ] {
        let dir = test_dir("browse-media");
        let pkg = dir.join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(
            pkg.join("plugin.json"),
            json!({
                "protocol":2,"min_solen_version":"0.7.0","id":"library","version":"1.0.0",
                "name":"浏览测试","entry":"main.py","ops":["browse"],"session":session,
                "ui":{"version":2,"entries":[{"key":"library","op":"browse","label":"媒体"}]}
            })
            .to_string(),
        )
        .unwrap();
        for size in [8, 64] {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
                .encode_image(&image::RgbImage::new(size, size))
                .unwrap();
            std::fs::write(
                pkg.join(size.to_string()),
                base64::engine::general_purpose::STANDARD.encode(jpeg),
            )
            .unwrap();
        }
        std::fs::write(
            pkg.join("main.py"),
            r#"from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
thumb = Path(__file__).with_name("8").read_text(encoding="ascii")
image = Path(__file__).with_name("64").read_text(encoding="ascii")
group = {"type":"navigation","key":"group","label":"分组","action":"pick","pending":True,
         "items":[{"id":"all","title":"全部"}],"value":"all"}
album = {"type":"navigation","key":"album","label":"相册","action":"open","value":"a","more":True}
kind = {"type":"enum","key":"kind","label":"类型","on_change":"filter",
        "options":[{"value":i,"label":i} for i in ("all","photo")]}
actions = [{"id":"filter","label":"筛选","send":["kind","query"]},{"id":"import","label":"导入","send":["files"]}]
files = {"type":"multi_list","label":"媒体","key":"files","value":[],"items":[],"more":True}
entries = {"entries":[{"url":"https://example.test/file"}]}
avatar_calls = 0
steps = iter([(0,0), (1,0), (1,0), (2,100)])
retry = True

@plugin.on("browse")
def browse(ctx, req):
    global avatar_calls, retry
    event = req["event"]
    if event == "cancel":
        return {"cancelled":True}
    if event == "open" or (event == "submit" and req["action"] == "filter"):
        if event == "open":
            nav = dict(album,items=[{"id":i,"title":i,"avatar_jpeg":thumb,"avatar_pending":True} for i in "abcd"])
            rev, value = 1, "all"
        else:
            assert req["rev"] == 1 and req["values"] == {"kind":"photo","query":"中"*1365+"a"}
            if req["flow"] == "guard":
                return entries
            nav = dict(album,items=[],reuse=True)
            rev, value = 2, "photo"
        form = {"type":"form","fields":[dict(kind,value=value),
                {"type":"text","key":"query","label":"关键词","value":""}]}
        return {"view":{"rev":rev,"title":"媒体","blocks":[group,nav,form,files],"actions":actions}}
    if event == "avatars":
        assert req["rev"] == 1 and req["key"] == "album"
        avatar_calls += 1
        if avatar_calls == 3:
            assert req["ids"] == ["b","c"]
            return {"items":[{"id":"b","error":"资源不可用"},{"id":"c","avatar_jpeg":image}]}
        if avatar_calls == 4:
            assert req["ids"] == ["d"]
            return {"items":[{"id":"d","avatar_jpeg":"/9j/2Q=="}]}
        assert req["ids"] == ["a","b"]
        if avatar_calls == 1:
            fail("network","读取失败")
        return {"items":[{"id":"b","pending":True},{"id":"a","avatar_jpeg":image}]}
    assert req["rev"] == 2
    if event == "extend":
        p, offset = next(steps)
        assert req["key"] == "files" and (req["progress"],req["offset"]) == (p,offset)
        if p == 0:
            return {"items":[],"more":True}
        if retry:
            retry = False
            fail("rate_limited","稍后再试")
        return {"items":[{"id":str(i),"title":str(i),"caption":"第一行\n" + "x"*1400}
                         for i in range(offset,offset+100)],"more":p == 1}
    if event == "poll":
        return {"items":group["items"]}
    assert event == "submit" and req["action"] == "import" and req["values"] == {"files":["0","199"]}
    return entries

plugin.run()
"#,
        ).unwrap();
        let runner = make_arc_runner(
            &pkg,
            &dir,
            Arc::new(SlotGateRegistry::new()),
            Duration::from_secs(10),
        );
        let cancel = CancellationToken::new();
        let open = |flow| runner.open_browse(flow, "library", None, None, &cancel);
        let (mut flow, BrowseStep::View(initial)) = open("media").await.unwrap() else {
            panic!("应打开媒体视图")
        };
        let ids = ["a".to_owned(), "b".to_owned()];
        assert!(matches!(
            flow.load_avatars("album", &ids, &cancel).await,
            Err(PluginError::Network(_))
        ));
        assert_eq!(flow.current_view(), Some(&initial));
        let pending = flow.load_avatars("album", &ids, &cancel).await.unwrap();
        assert!(pending.avatar_target("album", &ids[1..]).is_ok());
        assert!(matches!(
            flow.load_avatars("album", &ids, &cancel).await,
            Err(PluginError::Other(_))
        ));
        flow.load_avatars("album", &["b".to_owned(), "c".to_owned()], &cancel)
            .await
            .unwrap();
        let complete = flow
            .load_avatars("album", &["d".to_owned()], &cancel)
            .await
            .unwrap();
        let mut values = BTreeMap::from([
            ("kind".to_owned(), json!("photo")),
            ("query".to_owned(), json!("中".repeat(1365) + "a")),
        ]);
        let BrowseStep::View(filtered) = flow
            .submit_browse("filter", &values, &cancel)
            .await
            .unwrap()
        else {
            panic!("筛选应仅更新视图")
        };
        assert_eq!(filtered.blocks[1], complete.blocks[1]);
        let UiBlock::Navigation {
            items,
            loaded_bytes,
            ..
        } = &filtered.blocks[1]
        else {
            panic!("应保留导航栏")
        };
        assert_eq!(*loaded_bytes, serde_json::to_vec(items).unwrap().len());
        assert!(items.iter().all(|item| item.avatar_pending.is_none()));
        assert_eq!(items[0].avatar_rgba().unwrap().unwrap().width(), 64);
        assert_eq!(items[1].avatar_rgba().unwrap().unwrap().width(), 8);
        assert_eq!(items[1].avatar_error.as_deref(), Some("资源不可用"));
        assert!(
            serde_json::to_value(&items[1])
                .unwrap()
                .get("avatar_error")
                .is_none()
        );
        assert_eq!(items[2].avatar_rgba().unwrap().unwrap().width(), 64);
        assert!(items[2].avatar_error.is_none());
        assert_eq!(items[3].avatar_rgba().unwrap().unwrap().width(), 8);
        assert!(items[3].avatar_error.is_some());
        let empty = flow.extend_media(&cancel).await.unwrap();
        assert!(empty.media_more());
        assert!(matches!(
            flow.extend_media(&cancel).await,
            Err(PluginError::RateLimited(_))
        ));
        assert_eq!(flow.current_view(), Some(&empty));
        flow.extend_media(&cancel).await.unwrap();
        let all = flow.extend_media(&cancel).await.unwrap();
        assert!(!all.media_more() && all.navigation_more());
        assert_eq!(all.rev, 2);
        assert!(serde_json::to_vec(&all).unwrap().len() > solen_plugin::MAX_VIEW_JSON_BYTES);
        let synced = flow.poll_navigation(&cancel).await.unwrap().unwrap();
        assert_eq!(synced.blocks[1..], all.blocks[1..]);
        let UiBlock::MultiList {
            items,
            loaded_bytes,
            ..
        } = &synced.blocks[3]
        else {
            panic!("应保留所有批次的媒体")
        };
        assert_eq!(*loaded_bytes, serde_json::to_vec(items).unwrap().len());
        assert!(items[199].caption.as_ref().unwrap().starts_with("第一行\n"));
        values.insert(
            "files".to_owned(),
            json!((0..101).map(|i| i.to_string()).collect::<Vec<_>>()),
        );
        assert!(matches!(
            flow.submit_browse("import", &values, &cancel).await,
            Err(PluginError::Other(_))
        ));
        values.insert("files".to_owned(), json!(["0", "199"]));
        let mut oversized = values.clone();
        oversized.insert("query".to_owned(), json!("中".repeat(1366)));
        let invalid = synced.prepare_submission("filter", &oversized).unwrap_err();
        assert_eq!(invalid.field_key.as_deref(), Some("query"));
        assert!(matches!(
            flow.submit_browse("filter", &oversized, &cancel).await,
            Err(PluginError::Other(_))
        ));
        assert_eq!(flow.current_view(), Some(&synced));
        assert!(matches!(
            flow.submit_browse("import", &values, &cancel)
                .await
                .unwrap(),
            BrowseStep::Entries(_)
        ));
        let (mut guard, _) = open("guard").await.unwrap();
        assert!(matches!(
            guard.submit_browse("filter", &values, &cancel).await,
            Err(PluginError::Crashed(_))
        ));
        assert!(guard.is_finished());
        runner.stop_workers().await;
    }
}

#[tokio::test]
async fn multiplex_browse_tracks_proxy_changes_and_reports_cleanup_timeout_after_cancellation() {
    use serde_json::json;
    use solen_plugin::multiplex::FLOW_CANCEL_TIMEOUT;

    let dir = test_dir("browse-cancel-timeout");
    let pkg = dir.join("pkg");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.json"),
        json!({
            "protocol":2,"min_solen_version":"0.7.0","id":"library","version":"1.0.0",
            "name":"浏览测试","entry":"main.py","ops":["browse"],
            "session":{"mode":"multiplex","scope":"plugin"},
            "ui":{"version":2,"entries":[{"key":"library","op":"browse","label":"媒体"}]}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pkg.join("main.py"),
        r#"import time
from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
first_read = True

@plugin.on("browse")
def browse(ctx, req):
    global first_read
    state = Path(ctx.data_dir)
    event = req["event"]
    if event == "open":
        assert req["proxy"] == ctx.proxy == ""
        return {"view":{"rev":1,"title":"相册","actions":[],"blocks":[
            {"type":"navigation","key":"group","label":"分组","action":"pick",
             "items":[{"id":"all","title":"全部"}]},
            {"type":"navigation","key":"album","label":"相册","action":"open",
             "items":[{"id":"a","title":"收藏","avatar_pending":True}]},
            {"type":"multi_list","key":"files","label":"照片","items":[],"value":[],"more":True}]}}
    if event == "avatars":
        assert ctx.proxy
        fail("proxy","代理异常")
    if event == "cancel":
        with (state/"released").open("a",encoding="ascii") as f:
            print(req["flow"],req["rev"],file=f)
        time.sleep(30)
        return {"cancelled":True}
    assert event == "extend" and not ctx.proxy
    if first_read:
        first_read = False
        fail("reset","连接已断开")
    ctx.on_cancel(lambda: (state/"stopped").touch())
    (state/"reading").touch()
    while True:
        ctx.check_cancelled()
        time.sleep(0.01)

plugin.run()
"#,
    )
    .unwrap();
    let runner = make_arc_runner(
        &pkg,
        &dir,
        Arc::new(SlotGateRegistry::new()),
        Duration::from_secs(10),
    );
    runner.update_control(Some(None), None, None).await;
    let cancel = CancellationToken::new();
    let (mut flow, _) = runner
        .open_browse("media", "library", None, None, &cancel)
        .await
        .unwrap();
    let proxy = Url::parse("http://127.0.0.1:1234").unwrap();
    runner.update_control(Some(Some(&proxy)), None, None).await;
    assert!(matches!(
        flow.load_avatars("album", &["a".to_owned()], &cancel).await,
        Err(PluginError::Connection {
            direct: false,
            fault: solen_plugin::ConnectionFault::Proxy,
            ..
        })
    ));
    runner.update_control(Some(None), None, None).await;
    assert!(matches!(
        flow.extend_media(&cancel).await,
        Err(PluginError::Connection {
            direct: true,
            fault: solen_plugin::ConnectionFault::Reset,
            ..
        })
    ));
    let stop = async {
        while !dir.join("data/reading").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(flow.extend_media(&cancel), stop).0
    })
    .await
    .unwrap();
    assert_eq!(result, Err(PluginError::Cancelled));
    assert!(flow.is_finished());
    assert!(dir.join("data/stopped").is_file());
    assert_eq!(
        flow.cancel().await,
        Err(PluginError::TimedOut(FLOW_CANCEL_TIMEOUT.as_secs()))
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("data/released"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["media 1"]
    );
    runner.stop_workers().await;
}

#[tokio::test]
async fn multiplex_extends_and_reuses_navigation_while_another_flow_is_cancelled() {
    use serde_json::json;
    use solen_plugin::UiBlock;
    let dir = test_dir("navigation-extend");
    let pkg = dir.join("pkg");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.json"),
        json!({
            "protocol":2, "min_solen_version":"0.7.0", "id":"navigation", "version":"1.0.0",
            "name":"浏览测试", "entry":"main.py", "ops":["browse"],
            "session":{"mode":"multiplex","scope":"plugin"},
            "ui":{"version":2,"entries":[{"key":"library","op":"browse","label":"媒体"}]}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pkg.join("main.py"),
        r#"import time
from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
first = {"id":"a", "title":"收藏"}
folders = {"type":"navigation", "key":"folder", "action":"pick", "label":"目录",
           "value":"a", "items":[first]}
albums = {"type":"navigation", "key":"album", "action":"open", "label":"相册"}
files = {"type":"navigation", "key":"file", "action":"choose", "label":"文件"}

@plugin.on("browse")
def browse(ctx, req):
    state = Path(ctx.data_dir)
    event, flow = req["event"], req["flow"]
    if event == "open":
        return {"view":{"rev":1,"title":"媒体","actions":[],"blocks":[
            dict(folders, pending=True),
            dict(albums, value="0", items=[{"id":"0","title":"首页"}], more=True),
            dict(files, items=[{"id":"x","title":"原片"}], more=True)]}}
    if event == "cancel":
        with (state / "released").open("a", encoding="ascii") as out:
            print(flow, req["rev"], file=out)
        return {"cancelled":True}
    if event == "poll" and flow == "wait":
        (state / "polling").touch()
        while True:
            ctx.check_cancelled()
            time.sleep(0.01)
    assert flow == "media"
    if event == "poll":
        return {"items":[first, {"id":"b","title":"共享"}]}
    if event == "extend":
        assert set(req) == {"id","op","flow","rev","event","key","offset"}
        if req["key"] == "file":
            assert req["offset"] == 1 and req["rev"] == 1
            return {"items":[{"id":"y","title":"剪辑"}],"more":False}
        assert req["key"] == "album"
        offset = req["offset"]
        assert (offset, req["rev"]) in ((1,1), (101,1), (201,2))
        if offset == 201:
            return {"items":[],"more":False}
        return {"items":[{"id":str(i),"title":str(i),"detail_i18n":{"en":"x"*1400}}
                         for i in range(offset,offset+100)],"more":True}
    assert event == "submit" and req["action"] == "open" and req["values"] == {"album":"200"}
    return {"view":{"rev":2,"title":"相册","actions":[],"blocks":[
        folders, dict(albums, items=[], reuse=True, more=True, value="200")]}}

plugin.run()
"#,
    )
    .unwrap();
    let runner = make_arc_runner(
        &pkg,
        &dir,
        Arc::new(SlotGateRegistry::new()),
        Duration::from_secs(10),
    );
    let cancel = CancellationToken::new();
    let (mut flow, _) = runner
        .open_browse("media", "library", None, None, &cancel)
        .await
        .unwrap();
    let (mut waiting, _) = runner
        .open_browse("wait", "library", None, None, &cancel)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let release = async {
        while !dir.join("data/polling").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop.cancel();
    };
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(waiting.poll_navigation(&stop), release).0
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(PluginError::Cancelled)));
    waiting.cancel().await.unwrap();
    let released = || {
        std::fs::read_to_string(dir.join("data/released"))
            .unwrap()
            .replace("\r\n", "\n")
    };
    assert_eq!(released(), "wait 1\n");

    let added = flow.extend_navigation(&cancel).await.unwrap();
    assert!(matches!(&added.blocks[2],UiBlock::Navigation{items,..} if items[1].id=="y"));
    flow.extend_navigation(&cancel).await.unwrap();
    let all = flow.extend_navigation(&cancel).await.unwrap();
    assert!(serde_json::to_vec(&all).unwrap().len() > solen_plugin::MAX_VIEW_JSON_BYTES);
    let synced = flow.poll_navigation(&cancel).await.unwrap().unwrap();
    assert_eq!(all.blocks[1..], synced.blocks[1..]);
    let values = BTreeMap::from([("album".to_owned(), json!("200"))]);
    flow.submit_browse("open", &values, &cancel).await.unwrap();
    let final_view = flow.extend_navigation(&cancel).await.unwrap();
    assert!(!final_view.navigation_more());
    assert_eq!(final_view.rev, 2);
    assert!(
        matches!(&final_view.blocks[1],UiBlock::Navigation{items,value,..}
        if items.len()==201 && value.as_deref()==Some("200"))
    );
    assert!(matches!(
        flow.extend_navigation(&cancel).await,
        Err(PluginError::Other(_))
    ));
    flow.cancel().await.unwrap();
    assert_eq!(released(), "wait 1\nmedia 2\n");
    runner.stop_workers().await;
}

#[test]
fn stateless_protocol_v2_exclusive_flows_and_graceful_shutdown() {
    let dir = test_dir("stateless-v2");
    let pdir = dir.join("pkg");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "stateless-v2",
            "name": "无状态协议 2 测试",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve", "download", "login", "logout", "browse", "cleanup", "key"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["slv2.test"] }],
            "ui": {
                "version": 1,
                "entries": [{ "key": "top", "op": "browse", "label": "热门" }]
            },
            "session": { "mode": "stateless" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pdir.join("main.py"),
        r#"from __future__ import annotations
import time
from pathlib import Path
from solen_plugin import Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))
_step_token: str | None = None


@plugin.on("login")
def on_login(ctx, req):
    global _step_token
    assert not ctx.proxy
    ev = str(req["event"])
    if req["flow"] == "qr":
        data = Path(ctx.data_dir)
        if ev == "open":
            return {"view":{"rev":1, "title":"扫码登录",
                "blocks":[{"type":"qr", "payload":"https://slv2.test/qr", "expires_in":45, "poll_ms":1000}],
                "actions":[{"id":"phone", "label":"手机号登录", "send":[]}]}}
        if ev == "poll":
            (data / "polling").touch()
            while not (data / "release").exists():
                time.sleep(0.01)
            return {"pending":True}
        if ev == "submit":
            (data / "unexpected-submit").touch()
            return {"account":{"id":"unexpected", "name":"unexpected"}}
    if ev == "cancel":
        return {"cancelled": True}
    if ev == "open":
        _step_token = "IN_MEMORY_CONTINUITY"
        return {"view": {
            "rev": 1,
            "title": "无状态独占会话登录",
            "blocks": [{"type": "form", "fields": [
                {"key": "u", "type": "text", "label": "账号", "value": "sl-1", "required": True}
            ]}],
            "actions": [{"id": "ok", "label": "确定", "send": ["u"]}]
        }}
    if ev == "submit":
        if _step_token != "IN_MEMORY_CONTINUITY":
            fail("broken", "跨步丢失了独占子进程内存状态")
        u = str(req["values"]["u"])
        return {"account": {"id": u, "name": u}}
    fail("unsupported", ev)


@plugin.on("browse")
def on_browse(_ctx, req):
    global _step_token
    ev = str(req["event"])
    if ev == "cancel":
        return {"cancelled": True}
    if ev == "open":
        _step_token = "BROWSE_MEM"
        return {"view": {
            "rev": 1,
            "title": "浏览",
            "blocks": [{"type": "note", "text": "单页"}],
            "actions": [{"id": "go", "label": "加载", "send": []}]
        }}
    if ev == "submit":
        assert _step_token == "BROWSE_MEM"
        return {"entries": [{"url": "https://slv2.test/v/1", "title": "V1"}]}
    fail("unsupported", ev)


@plugin.on("key")
def on_key(ctx, req):
    assert ctx.proxy == "http://127.0.0.1:5678/"
    return {"key": req["raw"]}


@plugin.on("resolve")
def on_resolve(_ctx, req):
    return {"redirect": {"url": str(req["url"]), "headers": {}}}


@plugin.on("download")
def on_download(_ctx, _req):
    return {}


@plugin.on("logout")
def on_logout(_ctx, _req):
    return {}


@plugin.on("cleanup")
def on_cleanup(_ctx, _req):
    return {}


if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();

    let rt = Runtime::new().unwrap();
    let cancel = CancellationToken::new();
    let runner = make_arc_runner(
        &pdir,
        &dir.join("work"),
        Arc::new(SlotGateRegistry::new()),
        Duration::from_secs(10),
    );
    assert!(!runner.is_multiplex());
    let hooks = runner.hook_session_with_proxy(None, None, Some("http://127.0.0.1:5678/"));
    let page = Url::parse("https://slv2.test/v/1").unwrap();
    let raw = b"0123456789abcdef";
    let key = rt
        .block_on(hooks.key(
            &KeyRequest {
                url: &page,
                key_url: &page.join("/key").unwrap(),
                raw,
                iv: None,
            },
            &cancel,
        ))
        .unwrap();
    assert_eq!(&key, raw);
    rt.block_on(hooks.close());

    rt.block_on(async {
        let data = dir.join("work/data");
        let (mut qr, _) = runner.open_login("qr", None, &cancel).await.unwrap();
        // 条件成立时直接丢弃轮询 future，此时插件尚未写出对应的终态。
        tokio::select! {
            result = qr.poll_login(&cancel) => panic!("轮询提前结束：{result:?}"),
            () = async {
                while !data.join("polling").is_file() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        std::fs::write(data.join("release"), b"").unwrap();
        let next = qr.submit_login("phone", &BTreeMap::new(), &cancel).await;
        assert!(matches!(next, Err(PluginError::Other(_))), "{next:?}");
        assert!(qr.is_finished());
        assert!(qr.current_view().is_none());
        qr.cancel().await.unwrap();
        assert!(!data.join("unexpected-submit").exists());
    });

    let (mut lsess, _) = rt
        .block_on(runner.open_login("sl-f1", None, &cancel))
        .unwrap();
    let mut vals = BTreeMap::new();
    vals.insert("u".to_owned(), serde_json::json!("sl-acc"));
    let ldone = rt
        .block_on(lsess.submit_login("ok", &vals, &cancel))
        .unwrap();
    assert!(matches!(ldone, LoginStep::Account(_)));

    let (lsess_cancel, _) = rt
        .block_on(runner.open_login("sl-f2", None, &cancel))
        .unwrap();
    rt.block_on(lsess_cancel.cancel()).unwrap();

    let (mut bsess, _) = rt
        .block_on(runner.open_browse("sl-b1", "top", Some("sl-acc"), None, &cancel))
        .unwrap();
    let bdone = rt
        .block_on(bsess.submit_browse("go", &BTreeMap::new(), &cancel))
        .unwrap();
    assert!(matches!(bdone, BrowseStep::Entries(_)));

    let url = Url::parse("https://slv2.test/v/1").unwrap();
    let mut rreq = ResolveRequest::new(url.clone());
    rreq.account_id = Some("sl-acc".to_owned());
    assert!(rt.block_on(runner.resolve(&rreq, None, &cancel)).is_ok());
    rt.block_on(runner.cleanup(&url, Some("sl-acc"), "m1", "f1", &cancel))
        .unwrap();
    rt.block_on(runner.logout(Some("sl-acc"), None, &cancel))
        .unwrap();
    rt.block_on(runner.stop_workers());
}

#[test]
fn home_sweep_runtime_state_recovers_bak_and_cleans_orphans_and_ui_edge_contracts() {
    let dir = test_dir("sweep-and-ui");
    let home = Home::new(dir.join("plugins"), None);
    let pid = "demo-plug";
    let slot_v1 = home.slot_dir(pid, "v1");
    std::fs::create_dir_all(&slot_v1).unwrap();

    let data = home.data_dir(pid);
    let cache = home.cache_dir(pid);
    let verified = home.verified_dir(pid);

    // 1. 构造 ephemeral、tmp、.bak（一组需要回滚恢复，一组并存需清理）、孤儿账号与孤儿 task 核验/暂存目录
    std::fs::create_dir_all(data.join("ephemeral/f-old")).unwrap();
    std::fs::create_dir_all(cache.join("ephemeral/f-old/tmp")).unwrap();
    std::fs::create_dir_all(cache.join("shared/tmp")).unwrap();

    let k_recover = account_dir_key("acc-recover");
    let k_coexist = account_dir_key("acc-coexist");
    let k_orphan = account_dir_key("acc-orphan");

    let bak_recover = data.join("accounts").join(format!("{k_recover}.bak"));
    std::fs::create_dir_all(&bak_recover).unwrap();
    std::fs::write(bak_recover.join("db.bin"), b"recovered").unwrap();

    let main_coexist = data.join("accounts").join(&k_coexist);
    let bak_coexist = data.join("accounts").join(format!("{k_coexist}.bak"));
    std::fs::create_dir_all(&main_coexist).unwrap();
    std::fs::write(main_coexist.join("db.bin"), b"new").unwrap();
    std::fs::create_dir_all(&bak_coexist).unwrap();
    std::fs::write(bak_coexist.join("db.bin"), b"old").unwrap();

    std::fs::create_dir_all(data.join("accounts").join(&k_orphan)).unwrap();
    std::fs::create_dir_all(cache.join("accounts").join(&k_orphan)).unwrap();

    std::fs::create_dir_all(
        cache
            .join("accounts")
            .join(&k_coexist)
            .join("staging/task-1"),
    )
    .unwrap();
    std::fs::create_dir_all(
        cache
            .join("accounts")
            .join(&k_coexist)
            .join("staging/task-99"),
    )
    .unwrap();
    std::fs::create_dir_all(verified.join("task-1")).unwrap();
    std::fs::create_dir_all(verified.join("task-99")).unwrap();

    let mut keep = BTreeMap::new();
    keep.insert(pid.to_owned(), BTreeSet::from(["v1".to_owned()]));
    let mut valid_accounts = BTreeMap::new();
    valid_accounts.insert(
        pid.to_owned(),
        BTreeSet::from(["acc-recover".to_owned(), "acc-coexist".to_owned()]),
    );
    let active_tasks = BTreeSet::from([1i64]);

    let rt = Runtime::new().unwrap();
    rt.block_on(home.sweep_runtime_state(
        keep,
        BTreeSet::new(),
        Some(valid_accounts),
        Some(active_tasks),
    ));

    assert!(!data.join("ephemeral").exists());
    assert!(!cache.join("ephemeral").exists());
    assert!(!cache.join("shared/tmp").exists());
    assert_eq!(
        std::fs::read(data.join("accounts").join(&k_recover).join("db.bin")).unwrap(),
        b"recovered"
    );
    assert!(!bak_recover.exists());
    assert_eq!(std::fs::read(main_coexist.join("db.bin")).unwrap(), b"new");
    assert!(!bak_coexist.exists());
    assert!(!data.join("accounts").join(&k_orphan).exists());
    assert!(!cache.join("accounts").join(&k_orphan).exists());
    assert!(verified.join("task-1").is_dir());
    assert!(!verified.join("task-99").exists());
    assert!(
        cache
            .join("accounts")
            .join(&k_coexist)
            .join("staging/task-1")
            .is_dir()
    );
    assert!(
        !cache
            .join("accounts")
            .join(&k_coexist)
            .join("staging/task-99")
            .exists()
    );

    rt.block_on(home.remove_account_dirs(pid, "acc-coexist"));
    assert!(!main_coexist.exists());
    rt.block_on(home.remove(pid));
    assert!(!home.root().join("installed").join(pid).exists());

    // 2. UiView 提交校验边界（otp 长度与纯数字、enum 候选白名单、list 候选白名单、未知 action）
    let view: UiView = serde_json::from_value(serde_json::json!({
        "rev": 1,
        "title": "表单校验",
        "blocks": [
            {
                "type": "list",
                "key": "item",
                "label": "项目",
                "value": "a",
                "items": [{ "id": "a", "title": "A" }]
            },
            {
                "type": "form",
                "fields": [
                    { "key": "otp6", "type": "otp", "label": "验证码", "length": 6, "required": true },
                    { "key": "mode", "type": "enum", "label": "模式", "value": "x", "options": [{ "value": "x", "label": "X" }] },
                    { "key": "flag", "type": "bool", "label": "开关", "value": false }
                ]
            }
        ],
        "actions": [
            { "id": "go", "label": "提交", "send": ["item", "otp6", "mode", "flag"] }
        ]
    }))
    .unwrap();
    view.validate(Op::Login, 0).unwrap();

    assert!(
        view.prepare_submission("unknown", &BTreeMap::new())
            .is_err()
    );

    let mut bad_list = BTreeMap::new();
    bad_list.insert("item".to_owned(), serde_json::json!("not-in-list"));
    bad_list.insert("otp6".to_owned(), serde_json::json!("123456"));
    bad_list.insert("mode".to_owned(), serde_json::json!("x"));
    bad_list.insert("flag".to_owned(), serde_json::json!(false));
    assert!(view.prepare_submission("go", &bad_list).is_err());

    let mut bad_otp = bad_list.clone();
    bad_otp.insert("item".to_owned(), serde_json::json!("a"));
    bad_otp.insert("otp6".to_owned(), serde_json::json!("1234567"));
    assert!(view.prepare_submission("go", &bad_otp).is_err());
    bad_otp.insert("otp6".to_owned(), serde_json::json!("   "));
    assert!(view.prepare_submission("go", &bad_otp).is_err());

    let mut bad_enum = bad_otp.clone();
    bad_enum.insert("otp6".to_owned(), serde_json::json!("123456"));
    bad_enum.insert("mode".to_owned(), serde_json::json!("invalid"));
    assert!(view.prepare_submission("go", &bad_enum).is_err());

    let mut bad_bool = bad_enum;
    bad_bool.insert("mode".to_owned(), serde_json::json!("x"));
    bad_bool.insert("flag".to_owned(), serde_json::json!("not_bool"));
    assert!(view.prepare_submission("go", &bad_bool).is_err());
}

#[test]
fn manifest_settings_reject_unknown_fields_and_drain_idle_stateless_keeps_runner_live() {
    let dir = test_dir("settings-strict-and-drain");

    // 1. settings[] 严禁静默忽略未知字段或 secret 携带 default
    for (name, bad_setting) in [
        (
            "unknown-key",
            serde_json::json!({
                "key": "k",
                "title": "标题",
                "type": "text",
                "defualt": "typo"
            }),
        ),
        (
            "secret-with-default",
            serde_json::json!({
                "key": "sec",
                "title": "密钥",
                "type": "secret",
                "default": "forbidden"
            }),
        ),
    ] {
        let pdir = dir.join(name);
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("main.py"), "pass\n").unwrap();
        std::fs::write(
            pdir.join("plugin.json"),
            serde_json::json!({
                "protocol": 2,
                "min_solen_version": "0.7.0",
                "id": "bad-settings",
                "name": "严格设置项校验",
                "version": "1.0.0",
                "entry": "main.py",
                "ops": ["resolve"],
                "runtimes": ["python"],
                "claims": [{ "hosts": ["badset.test"] }],
                "settings": [bad_setting]
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            LoadedPlugin::load(&pdir).is_err(),
            "{name} 应当被清单严格校验拒绝"
        );
    }

    // 2. stateless Runner 调用 drain_idle_stateless 后不得标记 retired，后续请求继续正常处理
    let pdir = dir.join("stateless-live");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
        serde_json::json!({
            "protocol": 2,
            "min_solen_version": "0.7.0",
            "id": "stateless-live",
            "name": "无状态排空存活",
            "version": "1.0.0",
            "entry": "main.py",
            "ops": ["resolve"],
            "runtimes": ["python"],
            "claims": [{ "hosts": ["sllive.test"] }],
            "session": { "mode": "stateless" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        pdir.join("main.py"),
        r#"from __future__ import annotations
from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))

@plugin.on("resolve")
def on_resolve(_ctx, req):
    return {"redirect": {"url": str(req["url"]), "headers": {}}}

@plugin.on("logout")
def on_logout(_ctx, _req):
    return {}

if __name__ == "__main__":
    plugin.run()
"#,
    )
    .unwrap();
    let rt = Runtime::new().unwrap();
    let cancel = CancellationToken::new();
    let runner = make_arc_runner(
        &pdir,
        &dir.join("work"),
        Arc::new(SlotGateRegistry::new()),
        Duration::from_secs(10),
    );
    let req = ResolveRequest::new(Url::parse("https://sllive.test/1").unwrap());
    assert!(rt.block_on(runner.resolve(&req, None, &cancel)).is_ok());
    rt.block_on(runner.drain_idle_stateless());
    assert!(
        rt.block_on(runner.resolve(&req, None, &cancel)).is_ok(),
        "drain_idle_stateless 后在线 Runner 必须继续可用"
    );
    rt.block_on(runner.stop_workers());
}
