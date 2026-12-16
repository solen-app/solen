"""`solen_plugin.py` 协议第 2 版（`multiplex`、控制面、令牌桶、异步协程与登录异常脱敏）单元测试。"""

from __future__ import annotations

import asyncio
import io
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import IO, TYPE_CHECKING, TextIO, cast

import pytest

import solen_plugin
from solen_plugin import AccountRequiredError, ControlUpdate, Plugin

if TYPE_CHECKING:
    from collections.abc import Mapping

EXPECTED_PROTOCOL_V2 = 2
TEST_SPEED_LIMIT = 65536
DL_FIRST_REQ_ID = 10
DL_SECOND_REQ_ID = 11
CANCEL_CTRL_REQ_ID = 12


def _open_pipe_pair() -> tuple[TextIO, TextIO]:
    r_fd, w_fd = os.pipe()
    reader = os.fdopen(r_fd, "r", encoding="utf-8")
    writer = os.fdopen(w_fd, "w", encoding="utf-8", buffering=1)
    return reader, writer


def _send(writer: IO[str], payload: Mapping[str, object]) -> None:
    writer.write(json.dumps(payload, ensure_ascii=True) + "\n")
    writer.flush()


def _recv(reader: IO[str]) -> dict[str, object]:
    line = reader.readline()
    assert line.endswith("\n"), f"未读到完整协议行：{line!r}"
    parsed: object = json.loads(line)
    assert isinstance(parsed, dict)
    return cast("dict[str, object]", parsed)


def _build_demo_v2_plugin(
    tmp_path: Path,
    shutdown_called: threading.Event,
    control_seen: list[ControlUpdate],
) -> Plugin:
    manifest_path = tmp_path / "plugin.json"
    manifest_path.write_text(
        json.dumps(
            {
                "protocol": EXPECTED_PROTOCOL_V2,
                "id": "demo-v2",
                "name": "Demo V2",
                "version": "2.1.0",
                "entry": "main.py",
                "ops": ["login", "browse", "resolve"],
                "runtimes": ["python"],
                "ui": {"version": 1, "entries": [{"key": "feed", "label": "浏览", "op": "browse"}]},
                "session": {"mode": "multiplex", "scope": "account"},
            }
        ),
        encoding="utf-8",
    )
    plugin = Plugin.from_manifest(manifest_path)

    @plugin.on_hello
    def hello_hook(_ctx: solen_plugin.Context) -> str:
        return "sdk-v2"

    @plugin.on_control
    def control_hook(update: ControlUpdate) -> None:
        control_seen.append(update)

    @plugin.on_shutdown
    def shutdown_hook() -> None:
        shutdown_called.set()

    @plugin.op("login")
    def login_handler(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        secret = str(req.get("values"))
        msg = f"boom-with-secret:{secret}"
        raise ValueError(msg)

    @plugin.op("browse")
    async def browse_handler(ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        await asyncio.sleep(0.01)
        return {"entries": [{"url": f"https://demo.test/{ctx.account_id or 'anon'}/1", "title": ctx.proxy}]}

    @plugin.op("resolve")
    def resolve_handler(ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        if ctx.account_id is None:
            msg = "请先登录账号"
            raise AccountRequiredError(msg, reason="missing")
        return {"redirect": {"url": f"https://cdn.demo.test/{ctx.account_id}"}}

    return plugin


def test_from_manifest_v2_hello_async_login_redaction_and_shutdown(tmp_path: Path) -> None:
    shutdown_called = threading.Event()
    control_seen: list[ControlUpdate] = []
    plugin = _build_demo_v2_plugin(tmp_path, shutdown_called, control_seen)

    req_r, req_w = _open_pipe_pair()
    rep_r, rep_w = _open_pipe_pair()
    server = threading.Thread(
        target=plugin.serve_streams,
        args=(req_r, rep_w),
        kwargs={"exit_on_abort": False},
        daemon=True,
    )
    server.start()

    try:
        _send(
            req_w,
            {
                "id": 0,
                "op": "hello",
                "protocol": EXPECTED_PROTOCOL_V2,
                "ui_versions": [1],
                "session": {"mode": "multiplex", "scope": "account", "role": "account", "account_id": "u42"},
                "data_dir": str(tmp_path / "data"),
                "cache_dir": str(tmp_path / "cache"),
                "settings": {},
                "proxy": "http://127.0.0.1:7890",
                "speed_limit": None,
            },
        )
        ok_ack = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
        assert ok_ack is not None
        assert ok_ack["protocol"] == EXPECTED_PROTOCOL_V2
        assert ok_ack["ui_version"] == 1
        assert ok_ack["session"] == "multiplex"
        assert ok_ack["package_version"] == "sdk-v2"

        _send(
            req_w,
            {
                "id": 1,
                "op": "login",
                "flow": "f1",
                "event": "submit",
                "action": "verify",
                "values": {"password": "TOP-SECRET-PASSWORD-9988"},
            },
        )
        login_err = solen_plugin.as_mapping(_recv(rep_r).get("error"))
        assert login_err is not None
        assert login_err["kind"] == "other"
        assert "TOP-SECRET-PASSWORD-9988" not in str(login_err["message"])

        _send(
            req_w,
            {"id": 2, "op": "control", "proxy": "socks5://127.0.0.1:1080", "speed_limit": TEST_SPEED_LIMIT},
        )
        assert _recv(rep_r) == {"id": 2, "ok": {}}
        assert len(control_seen) == 1
        assert control_seen[0].proxy == "socks5://127.0.0.1:1080"
        assert control_seen[0].speed_limit == TEST_SPEED_LIMIT

        _send(req_w, {"id": 3, "op": "browse", "flow": "b1", "event": "open", "entry": "feed", "account_id": "u42"})
        browse_ok = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
        assert browse_ok is not None
        first = solen_plugin.as_mapping(solen_plugin.as_list(browse_ok.get("entries"))[0])
        assert first == {"url": "https://demo.test/u42/1", "title": "socks5://127.0.0.1:1080"}

        _send(req_w, {"id": 4, "op": "resolve", "url": "https://demo.test/p", "account_id": None})
        ar_err = solen_plugin.as_mapping(_recv(rep_r).get("error"))
        assert ar_err == {"kind": "account_required", "message": "请先登录账号", "reason": "missing"}

        _send(req_w, {"id": 5, "op": "shutdown"})
        assert _recv(rep_r) == {"id": 5, "ok": {}}
        server.join(timeout=3.0)
        assert not server.is_alive()
        assert shutdown_called.is_set()
    finally:
        for stream in (req_w, req_r, rep_w, rep_r):
            stream.close()


def test_multiplex_cancel_keeps_sibling_download_alive_and_throttles(tmp_path: Path) -> None:
    plugin = Plugin("mux-dl", "1.0.0", protocol=EXPECTED_PROTOCOL_V2, session_mode="multiplex")
    dl1_started = threading.Event()
    dl1_cancel_callback_fired = threading.Event()
    allow_dl2_finish = threading.Event()

    @plugin.op("download")
    def download_handler(ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        name = str(req.get("name"))
        if name == "first.bin":
            ctx.on_cancel(dl1_cancel_callback_fired.set)
            dl1_started.set()
            for _ in range(100):
                ctx.throttle(16384)
                time.sleep(0.02)
            return {}
        allow_dl2_finish.wait(timeout=5.0)
        ctx.progress(1024.0, 1024.0)
        return {"done": name}

    req_r, req_w = _open_pipe_pair()
    rep_r, rep_w = _open_pipe_pair()
    server = threading.Thread(
        target=plugin.serve_streams,
        args=(req_r, rep_w),
        kwargs={"exit_on_abort": False},
        daemon=True,
    )
    server.start()

    try:
        _send(
            req_w,
            {
                "id": 0,
                "op": "hello",
                "protocol": EXPECTED_PROTOCOL_V2,
                "session": {"mode": "multiplex", "scope": "plugin", "role": "worker", "account_id": None},
                "data_dir": str(tmp_path),
                "cache_dir": str(tmp_path),
                "settings": {},
                "speed_limit": 8192,
            },
        )
        assert "ok" in _recv(rep_r)

        _send(req_w, {"id": DL_FIRST_REQ_ID, "op": "download", "name": "first.bin", "speed_limit": 4096})
        _send(req_w, {"id": DL_SECOND_REQ_ID, "op": "download", "name": "second.bin", "speed_limit": None})
        assert dl1_started.wait(timeout=3.0)

        _send(req_w, {"id": CANCEL_CTRL_REQ_ID, "op": "cancel", "target_id": DL_FIRST_REQ_ID})
        seen: dict[int, dict[str, object]] = {}
        while DL_FIRST_REQ_ID not in seen or CANCEL_CTRL_REQ_ID not in seen:
            frame = _recv(rep_r)
            fid = int(cast("int", frame["id"]))
            if "ok" in frame or "error" in frame:
                seen[fid] = frame

        assert seen[CANCEL_CTRL_REQ_ID] == {"id": CANCEL_CTRL_REQ_ID, "ok": {"cancelled": True}}
        err_first = solen_plugin.as_mapping(seen[DL_FIRST_REQ_ID].get("error"))
        assert err_first is not None
        assert err_first["kind"] == "cancelled"
        assert dl1_cancel_callback_fired.is_set()

        allow_dl2_finish.set()
        while DL_SECOND_REQ_ID not in seen:
            frame = _recv(rep_r)
            fid = int(cast("int", frame["id"]))
            if "ok" in frame or "error" in frame:
                seen[fid] = frame
        assert seen[DL_SECOND_REQ_ID] == {"id": DL_SECOND_REQ_ID, "ok": {"done": "second.bin"}}

        _send(req_w, {"id": 13, "op": "shutdown"})
        assert _recv(rep_r) == {"id": 13, "ok": {}}
        server.join(timeout=3.0)
    finally:
        for stream in (req_w, req_r, rep_w, rep_r):
            stream.close()


@pytest.mark.parametrize("queue_name", ["thread_pool", "event_loop"])
def test_control_applies_to_queued_downloads(queue_name: str) -> None:
    plugin = Plugin("mux-queued", "1.0.0", protocol=EXPECTED_PROTOCOL_V2, session_mode="multiplex")
    release = threading.Event()

    def resolve(ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        ctx.stage("started")
        assert release.wait(timeout=5)
        return {}

    def download(ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        return {"proxy": req["proxy"], "speed": ctx.speed_limit}

    async def async_resolve(ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        return resolve(ctx, req)

    async def async_download(ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        return download(ctx, req)

    @plugin.op("claim")
    def claim(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        return {"accept": True}

    event_loop = queue_name == "event_loop"
    plugin.register("resolve", async_resolve if event_loop else resolve)
    plugin.register("download", async_download if event_loop else download)

    req_r, req_w = _open_pipe_pair()
    rep_r, rep_w = _open_pipe_pair()
    server = threading.Thread(
        target=plugin.serve_streams, args=(req_r, rep_w), kwargs={"exit_on_abort": False}, daemon=True
    )
    server.start()
    try:
        _send(req_w, {"id": 0, "op": "hello", "protocol": EXPECTED_PROTOCOL_V2, "session": {"mode": "multiplex"}})
        assert "ok" in _recv(rep_r)
        workers = 1 if event_loop else solen_plugin.MULTIPLEX_WORKERS
        for rid in range(1, workers + 1):
            _send(req_w, {"id": rid, "op": "resolve"})
            assert _recv(rep_r) == {"id": rid, "stage": "started"}
        queued = workers + 1
        proxy = "socks5://127.0.0.1:1080"
        _send(req_w, {"id": queued, "op": "download", "proxy": "", "speed_limit": 3000})
        control = queued + 1
        if event_loop:
            # 后续同步请求已完成，download 已离开线程池队列，仍需等事件循环空闲。
            _send(req_w, {"id": control, "op": "claim"})
            assert _recv(rep_r) == {"id": control, "ok": {"accept": True}}
            control += 1
        _send(req_w, {"id": control, "op": "control", "proxy": proxy, "downloads": {str(queued): 100}})
        assert _recv(rep_r) == {"id": control, "ok": {}}
        release.set()
        replies = [_recv(rep_r) for _ in range(queued)]
        assert {"id": queued, "ok": {"proxy": proxy, "speed": 100}} in replies

        # 控制帧之后的请求仍可使用系统代理针对具体网址的绕过结果。
        _send(req_w, {"id": control + 1, "op": "download", "proxy": ""})
        assert _recv(rep_r) == {"id": control + 1, "ok": {"proxy": "", "speed": None}}
        _send(req_w, {"id": control + 2, "op": "shutdown"})
        assert _recv(rep_r) == {"id": control + 2, "ok": {}}
    finally:
        release.set()
        req_w.close()
        server.join(timeout=3)
        for stream in (req_r, rep_w, rep_r):
            stream.close()


def test_reply_channel_seals_closed_request_ids() -> None:
    buf = io.StringIO()
    plugin = Plugin("seal", "1.0.0", protocol=EXPECTED_PROTOCOL_V2, session_mode="stateless")
    late_ctx: list[solen_plugin.Context] = []

    @plugin.op("resolve")
    def resolve_handler(ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        late_ctx.append(ctx)
        return {"redirect": {"url": "https://seal.test/1"}}

    inp = io.StringIO(
        json.dumps({"id": 0, "op": "hello", "protocol": EXPECTED_PROTOCOL_V2, "session": {"mode": "stateless"}})
        + "\n"
        + json.dumps({"id": 1, "op": "resolve", "url": "https://seal.test"})
        + "\n"
        + json.dumps({"id": 2, "op": "shutdown"})
        + "\n"
    )
    plugin.serve_streams(inp, buf, exit_on_abort=False)
    assert len(late_ctx) == 1
    late_ctx[0].stage("late")
    late_ctx[0].progress(10.0, 20.0)
    lines = [json.loads(line) for line in buf.getvalue().splitlines()]
    assert [line["id"] for line in lines] == [0, 1, 2]


def test_hello_rejects_empty_ui_versions_when_plugin_declares_ui() -> None:
    buf = io.StringIO()
    plugin = Plugin("ui-empty", "1.0.0", protocol=EXPECTED_PROTOCOL_V2, ui_version=1, session_mode="stateless")
    inp = io.StringIO(
        json.dumps(
            {
                "id": 0,
                "op": "hello",
                "protocol": EXPECTED_PROTOCOL_V2,
                "ui_versions": [],
                "session": {"mode": "stateless"},
            }
        )
        + "\n"
    )
    plugin.serve_streams(inp, buf, exit_on_abort=False)
    lines = [json.loads(line) for line in buf.getvalue().splitlines()]
    assert len(lines) == 1
    err = solen_plugin.as_mapping(lines[0].get("error"))
    assert err is not None
    assert err["kind"] == "other"
    assert "宿主不支持界面版本 1" in str(err.get("message", ""))


def test_stateless_shutdown_followed_by_eof_completes_gracefully(tmp_path: Path) -> None:
    script = tmp_path / "stateless_eof.py"
    marker = tmp_path / "flushed.txt"
    script.write_text(
        f"""from __future__ import annotations
import time
from pathlib import Path
from solen_plugin import Plugin

plugin = Plugin("sl-eof", "1.0.0", protocol=2, session_mode="stateless")

@plugin.on_shutdown
def _on_shutdown() -> None:
    time.sleep(0.15)
    Path({str(marker)!r}).write_text("flushed", encoding="utf-8")

if __name__ == "__main__":
    plugin.run()
""",
        encoding="utf-8",
    )
    sdk_dir = str(Path(solen_plugin.__file__).resolve().parent)
    env = dict(os.environ)
    env["PYTHONPATH"] = sdk_dir + (os.pathsep + env["PYTHONPATH"] if env.get("PYTHONPATH") else "")
    proc = subprocess.Popen(
        [sys.executable, str(script), "serve"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    assert proc.stdin is not None
    assert proc.stdout is not None
    payload = (
        json.dumps({"id": 0, "op": "hello", "protocol": 2, "session": {"mode": "stateless"}})
        + "\n"
        + json.dumps({"id": 1, "op": "shutdown"})
        + "\n"
    )
    out, err = proc.communicate(payload, timeout=5.0)
    assert proc.returncode == 0, f"stderr={err}"
    frames = [json.loads(line) for line in out.splitlines() if line.strip()]
    assert [f["id"] for f in frames] == [0, 1]
    assert frames[1] == {"id": 1, "ok": {}}
    assert marker.read_text(encoding="utf-8") == "flushed"


def test_async_handler_propagates_op_cancel_and_daemon_pool_exits_on_shutdown(tmp_path: Path) -> None:
    async_req_id = 21
    async_cancel_id = 22
    blocking_req_id = 31
    shutdown_req_id = 32
    fast_limit_sec = 1.5
    script = tmp_path / "async_cancel_and_daemon_exit.py"
    marker = tmp_path / "shutdown_flushed.txt"
    script.write_text(
        f"""from __future__ import annotations
import asyncio
import time
from collections.abc import Mapping
from pathlib import Path
import solen_plugin
from solen_plugin import Plugin

plugin = Plugin("async-mux", "1.0.0", protocol=2, session_mode="multiplex")

@plugin.on("resolve")
async def on_resolve(ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    ctx.stage("entered_async")
    await asyncio.sleep(30.0)
    return {{"redirect": {{"url": "https://never.test"}}}}

@plugin.on("download")
def on_download(ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
    ctx.stage("entered_blocking")
    time.sleep(30.0)
    return {{}}

@plugin.on_shutdown
def _on_shutdown() -> None:
    Path({str(marker)!r}).write_text("flushed", encoding="utf-8")

if __name__ == "__main__":
    plugin.run()
""",
        encoding="utf-8",
    )
    sdk_dir = str(Path(solen_plugin.__file__).resolve().parent)
    env = dict(os.environ)
    env["PYTHONPATH"] = sdk_dir + (os.pathsep + env["PYTHONPATH"] if env.get("PYTHONPATH") else "")
    proc = subprocess.Popen(
        [sys.executable, str(script), "serve"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
        env=env,
    )
    assert proc.stdin is not None
    assert proc.stdout is not None
    try:
        _send(proc.stdin, {"id": 0, "op": "hello", "protocol": 2, "session": {"mode": "multiplex", "scope": "plugin"}})
        assert "ok" in _recv(proc.stdout)

        # 1. async def 处理函数收到 op: "cancel" 时立即触发 future.cancel() 并回传 kind: "cancelled"
        _send(proc.stdin, {"id": async_req_id, "op": "resolve", "url": "https://async.test/1"})
        assert _recv(proc.stdout) == {"id": async_req_id, "stage": "entered_async"}
        t0 = time.monotonic()
        _send(proc.stdin, {"id": async_cancel_id, "op": "cancel", "target_id": async_req_id})
        seen: dict[int, dict[str, object]] = {}
        while async_req_id not in seen or async_cancel_id not in seen:
            frame = _recv(proc.stdout)
            fid = int(cast("int", frame["id"]))
            if "ok" in frame or "error" in frame:
                seen[fid] = frame
        assert time.monotonic() - t0 < fast_limit_sec
        assert seen[async_cancel_id] == {"id": async_cancel_id, "ok": {"cancelled": True}}
        err_21 = solen_plugin.as_mapping(seen[async_req_id].get("error"))
        assert err_21 is not None
        assert err_21["kind"] == "cancelled"

        # 2. 存在卡在底层阻塞调用中的工作线程时，收到 op: "shutdown" 跑完 @on_shutdown 后守护池不阻塞退出 0
        _send(proc.stdin, {"id": blocking_req_id, "op": "download", "name": "stuck.bin"})
        assert _recv(proc.stdout) == {"id": blocking_req_id, "stage": "entered_blocking"}
        t_shut = time.monotonic()
        _send(proc.stdin, {"id": shutdown_req_id, "op": "shutdown"})
        assert _recv(proc.stdout) == {"id": shutdown_req_id, "ok": {}}
        rc = proc.wait(timeout=fast_limit_sec)
        assert time.monotonic() - t_shut < fast_limit_sec
        assert rc == 0
        assert marker.read_text(encoding="utf-8") == "flushed"
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2.0)
        proc.stdin.close()
        proc.stdout.close()
        if proc.stderr is not None:
            proc.stderr.close()


def test_multiplex_worker_pool_scales_under_back_to_back_burst_after_idle(tmp_path: Path) -> None:
    warmup_req_id = 11
    burst_ids = (12, 13, 14)
    shutdown_id = 99
    script = tmp_path / "burst_plugin.py"
    script.write_text(
        """from collections.abc import Mapping
import threading
import solen_plugin

plugin = solen_plugin.Plugin("burst-v2", "1.0.0", protocol=2)
barrier = threading.Barrier(3, timeout=3.0)

@plugin.on("resolve")
def on_resolve(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req["url"])
    if url.endswith("/warmup"):
        return {"redirect": {"url": url}}
    barrier.wait()
    return {"redirect": {"url": url}}

if __name__ == "__main__":
    plugin.run()
""",
        encoding="utf-8",
    )
    sdk_dir = str(Path(solen_plugin.__file__).resolve().parent)
    env = dict(os.environ)
    env["PYTHONPATH"] = sdk_dir + (os.pathsep + env["PYTHONPATH"] if env.get("PYTHONPATH") else "")
    proc = subprocess.Popen(
        [sys.executable, str(script), "serve"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
        env=env,
    )
    assert proc.stdin is not None
    assert proc.stdout is not None
    try:
        _send(proc.stdin, {"id": 0, "op": "hello", "protocol": 2, "session": {"mode": "multiplex", "scope": "plugin"}})
        assert "ok" in _recv(proc.stdout)

        # 先跑完 1 次热身请求，使首个守护工作线程进入空闲等待态
        _send(proc.stdin, {"id": warmup_req_id, "op": "resolve", "url": "https://burst.test/warmup"})
        assert "ok" in _recv(proc.stdout)

        # 单次写入背靠背连续下发 3 条必须在 Barrier(3) 同时汇合的请求：线程池必须立即扩容至 3 个并发工作线程
        burst_payload = "".join(
            json.dumps({"id": rid, "op": "resolve", "url": f"https://burst.test/{rid}"}) + "\n" for rid in burst_ids
        )
        proc.stdin.write(burst_payload)
        proc.stdin.flush()

        seen: set[int] = set()
        while len(seen) < len(burst_ids):
            frame = _recv(proc.stdout)
            assert "ok" in frame, f"背靠背突发请求未并发扩容导致 Barrier 超时失败: {frame}"
            seen.add(int(cast("int", frame["id"])))
        assert seen == set(burst_ids)

        _send(proc.stdin, {"id": shutdown_id, "op": "shutdown"})
        assert _recv(proc.stdout) == {"id": shutdown_id, "ok": {}}
        assert proc.wait(timeout=3.0) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2.0)
        proc.stdin.close()
        proc.stdout.close()
        if proc.stderr is not None:
            proc.stderr.close()
