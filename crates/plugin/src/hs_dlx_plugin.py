"""hs-dlx 插件协议第 1 版的 Python 辅助模块与隔离启动引导。

随桌面应用分发，供插件导入使用：
- 把插件与第三方库写向 `sys.stdout` 的杂散输出重定向到 `sys.stderr`，确保标准输出仅含逐行纯 ASCII 的协议 JSON。
- 处理开头的 `hello` 握手与自检，按 `op` 分发后续请求，将未捕获异常格式化为 `other` 错误回传。
- 后台线程读取标准输入：请求执行期间若宿主退出（管道关闭），立即终止当前进程，不留下孤儿下载进程。

同时提供 `--boot <plugin_dir> <entry_rel> [<site_dir>]` 引导入口：在 `python -I -X utf8`（`safe_path` 开启）下
将辅助模块目录、插件目录与可选的依赖目录加入 `sys.path`，不把可读写的数据工作目录放进模块搜索路径。
"""

from __future__ import annotations

import json
import os
import queue
import runpy
import sys
import threading
import traceback
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, NoReturn, TextIO, cast

if TYPE_CHECKING:
    from collections.abc import Callable

    JsonObject = dict[str, object]
    Handler = Callable[["Context", Mapping[str, object]], Mapping[str, object]]
    HelloHook = Callable[["Context"], str | None]

TRACEBACK_TAIL = 2000


def clean_str(value: str) -> str:
    """将孤立的 UTF-16 代理项字符替换为替代符，保证编码为严格合法的 UTF-8 / JSON。"""
    return value.encode("utf-16", "surrogatepass").decode("utf-16", "replace")


def as_mapping(value: object) -> Mapping[str, object] | None:
    """若 `value` 为字典，收敛类型为键值映射；否则返回 `None`。"""
    return cast("Mapping[str, object]", value) if isinstance(value, Mapping) else None


def as_list(value: object) -> Sequence[object]:
    """若 `value` 为列表或元组，收敛为序列；否则返回空元组。"""
    if isinstance(value, (list, tuple)):
        return cast("Sequence[object]", value)
    return ()


class PluginError(Exception):
    """插件主动报出的协议归类错误。"""

    def __init__(self, kind: str, message: str, *, reason: str | None = None) -> None:
        """构造种类为 `kind`、说明为 `message` 的协议错误；`cookies` 错误可附带 `reason`。"""
        super().__init__(message)
        self.kind = kind
        self.detail = clean_str(message)
        self.reason = reason

    def to_wire(self) -> JsonObject:
        """转为协议的 `error` 字段对象。"""
        payload: JsonObject = {"kind": self.kind, "message": self.detail}
        if self.reason is not None:
            payload["reason"] = self.reason
        return payload


def fail(
    kind: str,
    message: str,
    *,
    reason: str | None = None,
    cause: BaseException | None = None,
) -> NoReturn:
    """抛出种类为 `kind` 的 [`PluginError`]。"""
    err = PluginError(kind, message, reason=reason)
    if cause is not None:
        raise err from cause
    raise err


@dataclass(frozen=True)
class Context:
    """单次请求或握手的上下文。"""

    req_id: int
    runtimes: Mapping[str, str]
    data_dir: str
    cache_dir: str
    settings: Mapping[str, object]
    _writer: Callable[[Mapping[str, object]], None]

    def stage(self, name: str) -> None:
        """向宿主发送阶段通知 `{"id": n, "stage": name}`。"""
        self._writer({"id": self.req_id, "stage": name})

    def progress(self, bytes_done: float | None, total: float | None) -> None:
        """向宿主发送下载进度通知 `{"id": n, "progress": {"bytes": ..., "total": ...}}`。"""
        self._writer({"id": self.req_id, "progress": {"bytes": bytes_done, "total": total}})


@dataclass
class _SessionState:
    """已握手进程的运行时环境。"""

    greeted: bool = False
    runtimes: dict[str, str] | None = None
    data_dir: str = ""
    cache_dir: str = ""
    settings: dict[str, object] | None = None

    def context(self, req_id: int, writer: Callable[[Mapping[str, object]], None]) -> Context:
        """构造单次请求的 `Context`。"""
        cwd = str(Path.cwd())
        data = self.data_dir or cwd
        return Context(
            req_id=req_id,
            runtimes=self.runtimes or {},
            data_dir=data,
            cache_dir=self.cache_dir or data,
            settings=self.settings or {},
            _writer=writer,
        )


def _extract_id(req: Mapping[str, object]) -> int:
    raw_id = req.get("id", 0)
    if isinstance(raw_id, (int, float)) and not isinstance(raw_id, bool):
        return int(raw_id)
    return 0


class _AbortGuard:
    """在锁内同步跟踪标准输入 EOF 与请求执行态，防止宿主异常退出时留下孤儿下载进程。"""

    def __init__(self, *, exit_on_abort: bool) -> None:
        self._lock = threading.Lock()
        self._busy = False
        self._eof = False
        self._exit_on_abort = exit_on_abort

    def mark_eof(self) -> None:
        with self._lock:
            self._eof = True
            if self._exit_on_abort and self._busy:
                os._exit(1)

    def begin_request(self) -> bool:
        with self._lock:
            if self._exit_on_abort and self._eof:
                return False
            self._busy = True
            return True

    def end_request(self) -> None:
        with self._lock:
            self._busy = False


def _start_stdin_reader(
    requests: TextIO,
    guard: _AbortGuard,
) -> queue.Queue[str | None]:
    inbox: queue.Queue[str | None] = queue.Queue()

    def read_stdin() -> None:
        while True:
            line = requests.readline()
            if line == "":
                guard.mark_eof()
                inbox.put(None)
                return
            inbox.put(line)

    threading.Thread(target=read_stdin, daemon=True).start()
    return inbox


def _parse_hello_env(req: Mapping[str, object]) -> _SessionState:
    raw_runtimes = req.get("runtimes")
    runtimes = (
        {str(k): str(v) for k, v in cast("dict[object, object]", raw_runtimes).items() if isinstance(v, str)}
        if isinstance(raw_runtimes, dict)
        else {}
    )
    data_dir = str(req.get("data_dir") or Path.cwd())
    cache_dir = str(req.get("cache_dir") or data_dir)
    raw_settings = req.get("settings")
    settings = (
        {str(k): v for k, v in cast("dict[object, object]", raw_settings).items()}
        if isinstance(raw_settings, dict)
        else {}
    )
    return _SessionState(
        greeted=True,
        runtimes=runtimes,
        data_dir=data_dir,
        cache_dir=cache_dir,
        settings=settings,
    )


class Plugin:
    """协议第 1 版插件服务：注册 `hello` 自检与各 `op` 处理函数并运行 `serve` 循环。"""

    def __init__(self, plugin_id: str, version: str) -> None:
        """以清单中的插件编号 `plugin_id` 与版本 `version` 初始化。"""
        self.plugin_id = plugin_id
        self.version = version
        self._hello_hook: HelloHook | None = None
        self._handlers: dict[str, Handler] = {}

    def on_hello(self, hook: HelloHook) -> HelloHook:
        """注册 `hello` 自检函数；返回的字符串会作为 `package_version` 附在握手响应中。"""
        self._hello_hook = hook
        return hook

    def register(self, op: str, handler: Handler) -> Handler:
        """为操作 `op` 注册处理函数。"""
        self._handlers[op] = handler
        return handler

    def on(self, op: str) -> Callable[[Handler], Handler]:
        """装饰器：为操作 `op` 注册处理函数。"""

        def decorator(handler: Handler) -> Handler:
            return self.register(op, handler)

        return decorator

    def serve_streams(self, requests: TextIO, replies: TextIO, *, exit_on_abort: bool = True) -> None:
        """从 `requests` 逐行读取请求并将响应写往 `replies`，直到输入结束。"""
        guard = _AbortGuard(exit_on_abort=exit_on_abort)
        inbox = _start_stdin_reader(requests, guard)
        state = _SessionState()

        def write(payload: Mapping[str, object]) -> None:
            replies.write(json.dumps(payload, ensure_ascii=True, allow_nan=False) + "\n")
            replies.flush()

        while True:
            line = inbox.get()
            if line is None:
                return
            if not line.strip():
                continue
            if not guard.begin_request():
                return
            try:
                if not self._process_line(line, state, write):
                    return
            finally:
                guard.end_request()

    def _process_line(
        self,
        line: str,
        state: _SessionState,
        write: Callable[[Mapping[str, object]], None],
    ) -> bool:
        raw: object = json.loads(line)
        if not isinstance(raw, dict):
            write({"id": 0, "error": {"kind": "other", "message": "请求须为 JSON 对象"}})
            return True
        req = cast("dict[str, object]", raw)
        req_id = _extract_id(req)
        if not state.greeted:
            next_state = self._handle_hello(req_id, req, write)
            if next_state is None:
                return False
            state.greeted = True
            state.runtimes = next_state.runtimes
            state.data_dir = next_state.data_dir
            state.cache_dir = next_state.cache_dir
            state.settings = next_state.settings
            return True
        self._dispatch(state.context(req_id, write), str(req.get("op") or ""), req, write)
        return True

    def _handle_hello(
        self,
        req_id: int,
        req: Mapping[str, object],
        write: Callable[[Mapping[str, object]], None],
    ) -> _SessionState | None:
        if req.get("op") != "hello":
            write({"id": req_id, "error": {"kind": "other", "message": "首条消息须为 hello"}})
            return None
        if req.get("protocol") != 1:
            write(
                {
                    "id": req_id,
                    "error": {"kind": "other", "message": f"不支持的协议版本：{req.get('protocol')!r}"},
                }
            )
            return None
        parsed = _parse_hello_env(req)
        ctx = parsed.context(req_id, write)
        try:
            pkg_version = self._hello_hook(ctx) if self._hello_hook is not None else None
        except PluginError as failure:
            write({"id": req_id, "error": failure.to_wire()})
            return None
        except Exception as error:
            stack = traceback.format_exc()[-TRACEBACK_TAIL:]
            write(
                {
                    "id": req_id,
                    "error": {"kind": "other", "message": clean_str(f"{type(error).__name__}：{error}\n{stack}")},
                }
            )
            return None

        ack: JsonObject = {
            "id": self.plugin_id,
            "version": self.version,
            "ops": list(self._handlers.keys()),
        }
        if pkg_version is not None:
            ack["package_version"] = pkg_version
        write({"id": req_id, "ok": ack})
        return parsed

    def _dispatch(
        self,
        ctx: Context,
        op: str,
        req: Mapping[str, object],
        write: Callable[[Mapping[str, object]], None],
    ) -> None:
        handler = self._handlers.get(op)
        if handler is None:
            write({"id": ctx.req_id, "error": {"kind": "unsupported", "message": f"未实现操作：{op}"}})
            return
        try:
            result = handler(ctx, req)
        except PluginError as failure:
            write({"id": ctx.req_id, "error": failure.to_wire()})
            return
        except Exception as error:
            stack = traceback.format_exc()[-TRACEBACK_TAIL:]
            write(
                {
                    "id": ctx.req_id,
                    "error": {"kind": "other", "message": clean_str(f"{type(error).__name__}：{error}\n{stack}")},
                }
            )
            return
        write({"id": ctx.req_id, "ok": dict(result)})

    def run(self, argv: list[str] | None = None) -> None:
        """命令行入口：只接收 `serve` 子命令，重定向 `sys.stdout` 到 `sys.stderr` 后进入循环。"""
        args = sys.argv[1:] if argv is None else argv
        if args != ["serve"]:
            sys.stderr.write(f"用法：{sys.argv[0]} serve\n")
            raise SystemExit(2)
        replies = sys.stdout
        sys.stdout = sys.stderr
        self.serve_streams(sys.stdin, replies)


def _boot(argv: list[str]) -> None:
    """在 `python -I` 下设置受控的 `sys.path` 并以 `serve` 启动插件入口脚本。"""
    match argv:
        case [raw_plugin_dir, entry_rel]:
            raw_site = ""
        case [raw_plugin_dir, entry_rel, raw_site]:
            pass
        case _:
            sys.stderr.write("用法：hs_dlx_plugin.py --boot <plugin_dir> <entry_rel> [<site_dir>]\n")
            raise SystemExit(2)

    plugin_dir = str(Path(raw_plugin_dir).resolve())
    entry_path = str((Path(plugin_dir) / entry_rel).resolve())
    sdk_dir = str(Path(__file__).resolve().parent)

    if raw_site:
        site_dir = str(Path(raw_site).resolve())
        if site_dir not in sys.path:
            sys.path.insert(0, site_dir)
    if plugin_dir not in sys.path:
        sys.path.insert(0, plugin_dir)
    if sdk_dir not in sys.path:
        sys.path.insert(0, sdk_dir)
    sys.modules.setdefault("hs_dlx_plugin", sys.modules["__main__"])

    sys.argv = [entry_path, "serve"]
    runpy.run_path(entry_path, run_name="__main__")


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["--boot", *rest]:
            _boot(rest)
        case _:
            sys.stderr.write("hs_dlx_plugin 是辅助模块，请由插件脚本导入或以 --boot 调用\n")
            raise SystemExit(2)
