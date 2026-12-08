"""Solen 插件协议第 1 版的 Python 辅助模块、隔离启动引导与跨平台依赖锁定工具。

随桌面应用分发，供插件导入或命令行调用：
- 把插件与第三方库写向 `sys.stdout` 的杂散输出重定向到 `sys.stderr`，确保标准输出仅含逐行纯 ASCII 的协议 JSON。
- 处理开头的 `hello` 握手与自检，按 `op` 分发后续请求，将未捕获异常格式化为 `other` 错误回传。
- 后台线程读取标准输入：请求执行期间若宿主退出（管道关闭），立即终止当前进程，不留下孤儿下载进程。
- `--boot <plugin_dir> <entry_rel> [<site_dir>]`：在 `python -I -X utf8` 下配置受控的 `sys.path` 并启动插件。
- `lock <plugin_dir> [...]`：按清单 `requires` 与 `channels` 为各发布平台解析并生成 wheel 锁定文件。
- `verify-lock <plugin_dir> [...]`：核对锁定文件的来源、PyPI SHA-256、全平台依赖闭合性及本机离线安装。
"""

from __future__ import annotations

import argparse
import email.parser
import hashlib
import importlib
import io
import itertools
import json
import os
import platform
import queue
import runpy
import subprocess
import sys
import tempfile
import threading
import traceback
import urllib.error
import urllib.request
import zipfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any, NoReturn, TextIO, cast

if TYPE_CHECKING:
    from collections.abc import Callable, Iterable, Iterator

    from pip._vendor.packaging.requirements import Requirement
    from pip._vendor.packaging.tags import Tag
    from pip._vendor.packaging.utils import NormalizedName
    from pip._vendor.packaging.version import Version
    from pip._vendor.resolvelib import AbstractProvider
    from pip._vendor.resolvelib.resolvers import RequirementInformation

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

    @classmethod
    def from_manifest(cls, manifest_path: Path | str) -> Plugin:
        """从插件目录的 `plugin.json` 读取 `id` 与 `version` 初始化，适配 `follow` 打包时自动拼接的上架版本号。"""
        data = json.loads(Path(manifest_path).read_text(encoding="utf-8"))
        return cls(str(data["id"]), str(data["version"]))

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
            sys.stderr.write("用法：solen_plugin.py --boot <plugin_dir> <entry_rel> [<site_dir>]\n")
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
    sys.modules.setdefault("solen_plugin", sys.modules["__main__"])

    sys.argv = [entry_path, "serve"]
    runpy.run_path(entry_path, run_name="__main__")


# --- 跨平台 PyPI 依赖解析、锁定文件生成与核对 ---

DEFAULT_SIMPLE_URL = "https://pypi.org/simple/"
DEFAULT_FILES_PREFIX = "https://files.pythonhosted.org/packages/"
RUNTIME_PY_TUPLE = (3, 13)
RUNTIME_PY_STR = "3.13"
RUNTIME_PY_FULL = "3.13.18"
MACOS_MAX_VER = (15, 0)
GLIBC_MIN_MINOR = 17
GLIBC_MAX_MINOR = 28
SHA256_HEX_LEN = 64
DIST_INFO_DEPTH = 2
HTTP_TIMEOUT = 60
PIP_INSTALL_TIMEOUT = 300


class LockError(RuntimeError):
    """依赖解析或锁定文件核对失败。"""


@dataclass(frozen=True)
class TargetEnv:
    """一个应用发布目标平台的 PEP 508 环境标记与 PEP 425 兼容标签优先级表。"""

    triple: str
    markers: dict[str, str]
    tag_ranks: dict[Tag, int]


@dataclass(frozen=True)
class WheelFile:
    """PyPI Simple 索引中的一个预编译 wheel 文件记录。"""

    name: str
    version: Version
    version_str: str
    filename: str
    url: str
    size: int
    sha256: str
    requires_python: str | None
    has_core_metadata: bool
    metadata_sha256: str | None
    upload_time: str
    yanked: bool
    wheel_tags: frozenset[Tag]


@dataclass(frozen=True)
class _ReqEdge:
    """回溯求解器中的一条依赖边：`extra` 非空时指向虚拟 extra 节点。"""

    name: str
    req: Requirement
    extra: str | None = None

    @property
    def identifier(self) -> str:
        """求解器节点唯一标识。"""
        return f"{self.name}[{self.extra}]" if self.extra else self.name


@dataclass(frozen=True)
class _Candidate:
    """回溯求解器中的一个候选版本（基础包或特定 extra 视图）。"""

    name: str
    version: Version
    wheel: WheelFile
    extra: str | None = None

    @property
    def identifier(self) -> str:
        """求解器节点唯一标识。"""
        return f"{self.name}[{self.extra}]" if self.extra else self.name


@dataclass(frozen=True)
class _Vendor:
    """惰性加载随带 `pip._vendor` 中的 `packaging` 与 `resolvelib` 组件，避免插件常驻 `serve` 期的启动开销。"""

    tags: Any
    req_cls: type[Requirement]
    version_cls: type[Version]
    specifier_set_cls: Any
    invalid_specifier_exc: type[Exception]
    canonicalize_name: Callable[[str], NormalizedName]
    parse_wheel_filename: Callable[[str], tuple[NormalizedName, Version, object, frozenset[Tag]]]
    invalid_wheel_exc: type[Exception]
    resolver_cls: Any
    reporter_cls: Any
    resolution_err: type[Exception]


_VENDOR_CACHE: list[_Vendor] = []


def _vendor() -> _Vendor:
    if _VENDOR_CACHE:
        return _VENDOR_CACHE[0]
    tags_mod = importlib.import_module("pip._vendor.packaging.tags")
    req_mod = importlib.import_module("pip._vendor.packaging.requirements")
    ver_mod = importlib.import_module("pip._vendor.packaging.version")
    spec_mod = importlib.import_module("pip._vendor.packaging.specifiers")
    utils_mod = importlib.import_module("pip._vendor.packaging.utils")
    res_mod = importlib.import_module("pip._vendor.resolvelib")
    loaded = _Vendor(
        tags=tags_mod,
        req_cls=req_mod.Requirement,
        version_cls=ver_mod.Version,
        specifier_set_cls=spec_mod.SpecifierSet,
        invalid_specifier_exc=spec_mod.InvalidSpecifier,
        canonicalize_name=utils_mod.canonicalize_name,
        parse_wheel_filename=utils_mod.parse_wheel_filename,
        invalid_wheel_exc=utils_mod.InvalidWheelFilename,
        resolver_cls=res_mod.Resolver,
        reporter_cls=res_mod.BaseReporter,
        resolution_err=res_mod.ResolutionError,
    )
    _VENDOR_CACHE.append(loaded)
    return loaded


def _build_targets() -> dict[str, TargetEnv]:
    tags = _vendor().tags

    def make_ranks(platforms: list[str]) -> dict[Tag, int]:
        all_tags = itertools.chain(
            tags.cpython_tags(RUNTIME_PY_TUPLE, abis=["cp313", "abi3", "none"], platforms=platforms),
            tags.compatible_tags(RUNTIME_PY_TUPLE, interpreter="cp313", platforms=platforms),
        )
        ranks: dict[Tag, int] = {}
        for idx, tag in enumerate(all_tags):
            ranks.setdefault(tag, idx)
        return ranks

    base_markers = {
        "implementation_name": "cpython",
        "implementation_version": RUNTIME_PY_FULL,
        "platform_python_implementation": "CPython",
        "python_version": RUNTIME_PY_STR,
        "python_full_version": RUNTIME_PY_FULL,
        "platform_version": "",
    }
    linux_plats = [f"manylinux_2_{m}_x86_64" for m in range(GLIBC_MAX_MINOR, GLIBC_MIN_MINOR - 1, -1)] + [
        "manylinux2014_x86_64",
        "manylinux2010_x86_64",
        "manylinux1_x86_64",
        "linux_x86_64",
    ]
    mac_plats = list(tags.mac_platforms(MACOS_MAX_VER, "arm64"))
    specs = (
        (
            "aarch64-apple-darwin",
            {
                **base_markers,
                "os_name": "posix",
                "sys_platform": "darwin",
                "platform_system": "Darwin",
                "platform_machine": "arm64",
                "platform_release": "24.0.0",
            },
            mac_plats,
        ),
        (
            "x86_64-unknown-linux-gnu",
            {
                **base_markers,
                "os_name": "posix",
                "sys_platform": "linux",
                "platform_system": "Linux",
                "platform_machine": "x86_64",
                "platform_release": "6.6.0",
            },
            linux_plats,
        ),
        (
            "x86_64-pc-windows-msvc",
            {
                **base_markers,
                "os_name": "nt",
                "sys_platform": "win32",
                "platform_system": "Windows",
                "platform_machine": "AMD64",
                "platform_release": "10",
            },
            ["win_amd64"],
        ),
    )
    return {
        triple: TargetEnv(triple=triple, markers=markers, tag_ranks=make_ranks(plats))
        for triple, markers, plats in specs
    }


def _check_http_url(url: str) -> None:
    if url.startswith(("https://", "http://127.0.0.1:", "http://localhost:", "http://[::1]:")):
        return
    msg = f"不允许访问非 HTTPS 索引或文件地址：{url}"
    raise LockError(msg)


def _http_get_bytes(url: str, *, accept: str | None = None) -> bytes:
    _check_http_url(url)
    headers = {"User-Agent": "solen-plugin-lock/1.0"}
    if accept:
        headers["Accept"] = accept
    req = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT) as resp:
            return bytes(resp.read())
    except urllib.error.HTTPError as err:
        msg = f"请求 {url} 返回 HTTP {err.code}"
        raise LockError(msg) from err
    except OSError as err:
        msg = f"请求 {url} 失败：{err}"
        raise LockError(msg) from err


@dataclass
class _PypiIndex:
    """带进程内缓存的 PyPI PEP 691 Simple JSON API 与 wheel 元数据客户端。"""

    simple_url: str = DEFAULT_SIMPLE_URL
    _projects: dict[str, list[WheelFile]] = field(default_factory=dict)
    _metadata: dict[str, tuple[str | None, list[str]]] = field(default_factory=dict)

    def wheels_for(self, raw_name: str) -> list[WheelFile]:
        """获取包 `raw_name` 在索引中的全部合法 `.whl` 文件记录。"""
        v = _vendor()
        pkg = str(v.canonicalize_name(raw_name))
        if pkg in self._projects:
            return self._projects[pkg]
        url = f"{self.simple_url.rstrip('/')}/{pkg}/"
        payload = as_mapping(json.loads(_http_get_bytes(url, accept="application/vnd.pypi.simple.v1+json"))) or {}
        raw_files = as_list(payload.get("files"))
        wheels: list[WheelFile] = []
        for entry in raw_files:
            item = as_mapping(entry)
            if item is None:
                continue
            parsed = self._parse_wheel_item(pkg, item, v.parse_wheel_filename, v.invalid_wheel_exc)
            if parsed is not None:
                wheels.append(parsed)
        self._projects[pkg] = wheels
        return wheels

    @staticmethod
    def _parse_wheel_item(
        expected_pkg: str,
        item: Mapping[str, object],
        parse_fn: Callable[[str], tuple[NormalizedName, Version, object, frozenset[Tag]]],
        invalid_exc: type[Exception],
    ) -> WheelFile | None:
        filename = str(item.get("filename") or "")
        if not filename.endswith(".whl") or "/" in filename or "\\" in filename:
            return None
        hashes = as_mapping(item.get("hashes")) or {}
        sha256 = str(hashes.get("sha256") or "").lower()
        raw_size = item.get("size")
        size = int(raw_size) if isinstance(raw_size, int) and not isinstance(raw_size, bool) else 0
        file_url = str(item.get("url") or "")
        if len(sha256) != SHA256_HEX_LEN or size <= 0 or not file_url:
            return None
        try:
            w_name, w_ver, _build, w_tags = parse_fn(filename)
        except invalid_exc:
            return None
        if str(w_name) != expected_pkg:
            return None
        meta_field = item.get("core-metadata") or item.get("data-dist-info-metadata")
        meta_map = as_mapping(meta_field)
        meta_sha = str(meta_map.get("sha256") or "").lower() if meta_map is not None else None
        req_py = item.get("requires-python")
        return WheelFile(
            name=expected_pkg,
            version=w_ver,
            version_str=str(w_ver),
            filename=filename,
            url=file_url,
            size=size,
            sha256=sha256,
            requires_python=str(req_py) if isinstance(req_py, str) else None,
            has_core_metadata=bool(meta_field),
            metadata_sha256=meta_sha if meta_sha and len(meta_sha) == SHA256_HEX_LEN else None,
            upload_time=str(item.get("upload-time") or ""),
            yanked=bool(item.get("yanked")),
            wheel_tags=w_tags,
        )

    def metadata_of(self, wheel: WheelFile) -> tuple[str | None, list[str]]:
        """返回 `wheel` 的 `(Requires-Python, Requires-Dist 列表)`，优先走 PEP 658 `.metadata`。"""
        if wheel.sha256 in self._metadata:
            return self._metadata[wheel.sha256]
        text = self._fetch_metadata_text(wheel)
        msg = email.parser.Parser().parsestr(text)
        req_py = msg.get("Requires-Python") or wheel.requires_python
        req_dist = [str(line) for line in (msg.get_all("Requires-Dist") or [])]
        result = (req_py, req_dist)
        self._metadata[wheel.sha256] = result
        return result

    @staticmethod
    def _fetch_metadata_text(wheel: WheelFile) -> str:
        if wheel.has_core_metadata:
            raw = _http_get_bytes(f"{wheel.url}.metadata")
            if wheel.metadata_sha256 and hashlib.sha256(raw).hexdigest() != wheel.metadata_sha256:
                msg = f"{wheel.filename}.metadata 的 SHA-256 与索引不符"
                raise LockError(msg)
            return raw.decode("utf-8", errors="replace")
        raw_whl = _http_get_bytes(wheel.url)
        if len(raw_whl) != wheel.size or hashlib.sha256(raw_whl).hexdigest() != wheel.sha256:
            msg = f"下载 {wheel.filename} 提取元数据时大小或 SHA-256 与索引不符"
            raise LockError(msg)
        with zipfile.ZipFile(io.BytesIO(raw_whl)) as zf:
            for member in zf.namelist():
                parts = member.split("/")
                if len(parts) == DIST_INFO_DEPTH and parts[0].endswith(".dist-info") and parts[1] == "METADATA":
                    return zf.read(member).decode("utf-8", errors="replace")
        msg = f"{wheel.filename} 中未找到 .dist-info/METADATA"
        raise LockError(msg)


def _python_compatible(requires_python: str | None) -> bool:
    if not requires_python or not requires_python.strip():
        return True
    v = _vendor()
    try:
        spec = v.specifier_set_cls(requires_python)
    except v.invalid_specifier_exc:
        return True
    return bool(spec.contains(v.version_cls(RUNTIME_PY_FULL), prereleases=True))


def _expand_requirement_edges(req: Requirement) -> list[_ReqEdge]:
    v = _vendor()
    name = str(v.canonicalize_name(req.name))
    base_str = f"{name}{req.specifier}"
    base_req = v.req_cls(base_str)
    edges = [_ReqEdge(name=name, req=base_req, extra=None)]
    edges.extend(_ReqEdge(name=name, req=base_req, extra=str(v.canonicalize_name(ex))) for ex in sorted(req.extras))
    return edges


def _filter_superseded_prereleases(candidates: list[_Candidate]) -> list[_Candidate]:
    """在允许预发布的包中剔除同版本前缀下上传早于最新正式版的旧预发布构建（如正式版发出前的同日 .dev0）。"""
    stables = [c for c in candidates if not c.version.is_prerelease]
    if not stables:
        return candidates
    top_stable = max(stables, key=lambda c: c.version)
    stable_prefix = top_stable.version.release
    stable_time = top_stable.wheel.upload_time
    kept: list[_Candidate] = []
    for cand in candidates:
        if (
            cand.version.is_prerelease
            and cand.version > top_stable.version
            and cand.version.release[: len(stable_prefix)] <= stable_prefix
            and stable_time
            and cand.wheel.upload_time
            and cand.wheel.upload_time <= stable_time
        ):
            continue
        kept.append(cand)
    return kept


class _PypiProvider:
    """`resolvelib` 的依赖候选与元数据提供者（按单个目标平台的 PEP 508 标记与 PEP 425 标签筛选）。"""

    def __init__(self, index: _PypiIndex, target: TargetEnv, prerelease_pkgs: frozenset[str]) -> None:
        self._index = index
        self._target = target
        self._prerelease_pkgs = prerelease_pkgs

    def identify(self, requirement_or_candidate: _ReqEdge | _Candidate) -> str:
        return requirement_or_candidate.identifier

    def narrow_requirement_selection(
        self,
        identifiers: Iterable[str],
        resolutions: Mapping[str, _Candidate],
        candidates: Mapping[str, Iterator[_Candidate]],
        information: Mapping[str, Iterator[RequirementInformation[_ReqEdge, _Candidate]]],
        backtrack_causes: Sequence[RequirementInformation[_ReqEdge, _Candidate]],
    ) -> Iterable[str]:
        _ = (resolutions, candidates, information, backtrack_causes)
        return identifiers

    def get_preference(
        self,
        identifier: str,
        resolutions: Mapping[str, _Candidate],
        candidates: Mapping[str, Iterator[_Candidate]],
        information: Mapping[str, Iterator[RequirementInformation[_ReqEdge, _Candidate]]],
        backtrack_causes: Sequence[RequirementInformation[_ReqEdge, _Candidate]],
    ) -> tuple[int, int, int, int, str]:
        is_backtrack = 0 if any(info.requirement.identifier == identifier for info in backtrack_causes) else 1
        is_pinned = 0 if identifier in resolutions else 1
        is_root = 0 if any(info.parent is None for info in information[identifier]) else 1
        count = sum(1 for _ in candidates[identifier])
        return (is_backtrack, is_pinned, is_root, count, identifier)

    def find_matches(
        self,
        identifier: str,
        requirements: Mapping[str, Iterator[_ReqEdge]],
        incompatibilities: Mapping[str, Iterator[_Candidate]],
    ) -> list[_Candidate]:
        reqs = list(requirements[identifier])
        bad_versions = {c.version for c in incompatibilities[identifier]}
        pkg_name, extra = _split_identifier(identifier)
        best_by_ver = _compatible_wheels_by_version(self._index.wheels_for(pkg_name), self._target, reqs, bad_versions)
        allow_pre = pkg_name in self._prerelease_pkgs or any(r.req.specifier.prereleases is True for r in reqs)
        raw_cands = [
            _Candidate(name=pkg_name, version=ver, wheel=whl, extra=extra)
            for ver, whl in best_by_ver.items()
            if all(r.req.specifier.contains(ver, prereleases=True) for r in reqs)
        ]
        if allow_pre:
            filtered = _filter_superseded_prereleases(raw_cands)
        else:
            stables = [c for c in raw_cands if not c.version.is_prerelease]
            filtered = stables or raw_cands
        filtered.sort(key=lambda c: c.version, reverse=True)
        return filtered

    def is_satisfied_by(self, requirement: _ReqEdge, candidate: _Candidate) -> bool:
        if requirement.extra != candidate.extra or requirement.name != candidate.name:
            return False
        allow_pre = (
            candidate.name in self._prerelease_pkgs
            or requirement.req.specifier.prereleases is True
            or candidate.version.is_prerelease
        )
        return bool(requirement.req.specifier.contains(candidate.version, prereleases=allow_pre))

    def get_dependencies(self, candidate: _Candidate) -> list[_ReqEdge]:
        req_cls = _vendor().req_cls
        req_py, dist_lines = self._index.metadata_of(candidate.wheel)
        if not _python_compatible(req_py):
            return [_ReqEdge(name="__incompatible_python__", req=req_cls("nonexistent-pkg==0"))]
        if candidate.extra is not None:
            return self._extra_dependencies(candidate, dist_lines, req_cls)
        env = {**self._target.markers, "extra": ""}
        edges: list[_ReqEdge] = []
        for raw_line in dist_lines:
            sub = req_cls(raw_line)
            if sub.marker is None or sub.marker.evaluate(env):
                edges.extend(_expand_requirement_edges(sub))
        return edges

    def _extra_dependencies(
        self,
        candidate: _Candidate,
        dist_lines: Sequence[str],
        req_cls: type[Requirement],
    ) -> list[_ReqEdge]:
        pin = req_cls(f"{candidate.name}=={candidate.version}")
        edges = [_ReqEdge(name=candidate.name, req=pin, extra=None)]
        env = {**self._target.markers, "extra": candidate.extra or ""}
        for raw_line in dist_lines:
            sub = req_cls(raw_line)
            if sub.marker is not None and sub.marker.evaluate(env):
                edges.extend(_expand_requirement_edges(sub))
        return edges


def _resolve_for_target(
    index: _PypiIndex,
    target: TargetEnv,
    root_reqs: Sequence[Requirement],
    prerelease_pkgs: frozenset[str],
) -> dict[str, WheelFile]:
    """使用 `resolvelib` 为单个目标平台求解完整依赖图并挑选最佳兼容 wheel。"""
    v = _vendor()
    root_edges: list[_ReqEdge] = []
    for req in root_reqs:
        if req.marker is None or req.marker.evaluate({**target.markers, "extra": ""}):
            root_edges.extend(_expand_requirement_edges(req))

    provider = cast("AbstractProvider[_ReqEdge, _Candidate, str]", _PypiProvider(index, target, prerelease_pkgs))
    resolver = v.resolver_cls(provider, v.reporter_cls())
    try:
        result = resolver.resolve(root_edges, max_rounds=200)
    except v.resolution_err as err:
        msg = f"平台 {target.triple} 无法解析满足约束的预编译 wheel：{err}"
        raise LockError(msg) from err

    mapping = cast("Mapping[str, _Candidate]", result.mapping)
    return {cand.name: cand.wheel for key, cand in sorted(mapping.items()) if "[" not in key and cand.extra is None}


def _split_identifier(identifier: str) -> tuple[str, str | None]:
    if "[" in identifier and identifier.endswith("]"):
        name, extra = identifier[:-1].split("[", 1)
        return name, extra
    return identifier, None


def _compatible_wheels_by_version(
    wheels: Sequence[WheelFile],
    target: TargetEnv,
    reqs: Sequence[_ReqEdge],
    bad_versions: set[Version],
) -> dict[Version, WheelFile]:
    pinned_exact = {spec.version for edge in reqs for spec in edge.req.specifier if spec.operator in ("==", "===")}
    best: dict[Version, tuple[int, WheelFile]] = {}
    for whl in wheels:
        if whl.version in bad_versions:
            continue
        if whl.yanked and whl.version_str not in pinned_exact:
            continue
        if not _python_compatible(whl.requires_python):
            continue
        ranks = [target.tag_ranks[t] for t in whl.wheel_tags if t in target.tag_ranks]
        if not ranks:
            continue
        rank = min(ranks)
        prev = best.get(whl.version)
        if prev is None or rank < prev[0]:
            best[whl.version] = (rank, whl)
    return {ver: pair[1] for ver, pair in best.items()}


def _wheel_to_dict(whl: WheelFile) -> JsonObject:
    return {
        "name": whl.name,
        "version": whl.version_str,
        "filename": whl.filename,
        "url": whl.url,
        "size": whl.size,
        "sha256": whl.sha256,
    }


def _load_manifest(plugin_dir: Path) -> Mapping[str, object]:
    manifest_path = plugin_dir / "plugin.json"
    if not manifest_path.is_file():
        msg = f"找不到插件清单：{manifest_path}"
        raise LockError(msg)
    parsed = as_mapping(json.loads(manifest_path.read_text(encoding="utf-8")))
    if parsed is None:
        msg = f"{manifest_path} 顶层须为 JSON 对象"
        raise LockError(msg)
    return parsed


def _channels_of(manifest: Mapping[str, object]) -> dict[str, bool]:
    raw_channels = as_mapping(manifest.get("channels"))
    if not raw_channels:
        return {"stable": False}
    out: dict[str, bool] = {}
    for ch_name, spec in raw_channels.items():
        spec_map = as_mapping(spec) or {}
        out[str(ch_name)] = bool(spec_map.get("prerelease", False))
    return out


def generate_lock_data(
    manifest: Mapping[str, object],
    *,
    prerelease: bool = False,
    simple_url: str = DEFAULT_SIMPLE_URL,
) -> tuple[JsonObject, str | None]:
    """按插件清单为全部目标平台生成 `requirements.lock.json` 对象，并返回 `follow` 包解析出的版本号。"""
    v = _vendor()
    targets = _build_targets()
    raw_reqs = [str(r) for r in as_list(manifest.get("requires")) if isinstance(r, str) and r.strip()]
    if not raw_reqs:
        empty: JsonObject = {"any": [], **{triple: [] for triple in targets}}
        return empty, None

    root_reqs = [v.req_cls(r) for r in raw_reqs]
    raw_follow = manifest.get("follow")
    follow_pkg = str(v.canonicalize_name(raw_follow)) if isinstance(raw_follow, str) and raw_follow.strip() else None

    if not prerelease:
        pre_pkgs: frozenset[str] = frozenset()
    elif follow_pkg is not None:
        pre_pkgs = frozenset({follow_pkg})
    else:
        pre_pkgs = frozenset(str(v.canonicalize_name(r.name)) for r in root_reqs)

    index = _PypiIndex(simple_url=simple_url)
    per_target = {
        triple: _resolve_for_target(index, target_env, root_reqs, pre_pkgs) for triple, target_env in targets.items()
    }

    all_triples = list(targets.keys())
    first_map = per_target[all_triples[0]]
    common_names = {
        pkg_name
        for pkg_name, whl in first_map.items()
        if all(
            (other := per_target[t].get(pkg_name)) is not None
            and other.filename == whl.filename
            and other.sha256 == whl.sha256
            for t in all_triples[1:]
        )
    }

    lock_doc: JsonObject = {
        "any": [_wheel_to_dict(first_map[name]) for name in sorted(common_names)],
    }
    for triple in all_triples:
        t_map = per_target[triple]
        lock_doc[triple] = [_wheel_to_dict(t_map[name]) for name in sorted(t_map) if name not in common_names]

    follow_ver: str | None = None
    if follow_pkg is not None:
        versions = {t_map[follow_pkg].version_str for t_map in per_target.values() if follow_pkg in t_map}
        if len(versions) != 1:
            msg = f"follow 包 {follow_pkg} 在各平台解析出不一致或缺失的版本：{sorted(versions)}"
            raise LockError(msg)
        follow_ver = next(iter(versions))
    return lock_doc, follow_ver


def host_target_triple() -> str | None:
    """返回当前运行机器对应的应用发布目标三元组；不在三平台之列时返回 `None`。"""
    machine = platform.machine().lower()
    if sys.platform == "darwin" and machine in ("arm64", "aarch64"):
        return "aarch64-apple-darwin"
    if sys.platform.startswith("linux") and machine in ("x86_64", "amd64"):
        return "x86_64-unknown-linux-gnu"
    if sys.platform == "win32" and machine in ("amd64", "x86_64"):
        return "x86_64-pc-windows-msvc"
    return None


@dataclass(frozen=True)
class VerifyConfig:
    """锁定文件核对选项。"""

    simple_url: str = DEFAULT_SIMPLE_URL
    allowed_files_prefix: str = DEFAULT_FILES_PREFIX
    install_dir: Path | None = None
    install_target: str | None = None


def verify_lock_data(
    manifest: Mapping[str, object],
    lock_doc: Mapping[str, object],
    config: VerifyConfig | None = None,
) -> None:
    """核对锁定文件的来源白名单、PyPI 索引 SHA-256、全平台 PEP 425 标签与依赖闭合性，以及可选离线安装。"""
    v = _vendor()
    cfg = config or VerifyConfig()
    targets = _build_targets()
    expected_keys = {"any", *targets.keys()}
    actual_keys = set(lock_doc.keys())
    if actual_keys != expected_keys:
        msg = f"锁定文件顶层键须为 {sorted(expected_keys)}，实际为 {sorted(actual_keys)}"
        raise LockError(msg)

    raw_reqs = [str(r) for r in as_list(manifest.get("requires")) if isinstance(r, str) and r.strip()]
    index = _PypiIndex(simple_url=cfg.simple_url)
    any_wheels = [_verify_single_entry(e, index, cfg.allowed_files_prefix) for e in as_list(lock_doc.get("any"))]
    target_wheels = {
        triple: [_verify_single_entry(e, index, cfg.allowed_files_prefix) for e in as_list(lock_doc.get(triple))]
        for triple in targets
    }

    if not raw_reqs:
        if any_wheels or any(target_wheels.values()):
            msg = "清单未声明 requires，但锁定文件非空"
            raise LockError(msg)
        return

    root_reqs = [v.req_cls(r) for r in raw_reqs]
    for triple, target_env in targets.items():
        combined = [*any_wheels, *target_wheels[triple]]
        _verify_target_closure(triple, target_env, combined, root_reqs, index)

    if cfg.install_dir is not None:
        chosen_triple = cfg.install_target or host_target_triple()
        if chosen_triple is None or chosen_triple not in targets:
            msg = f"无法确定用于离线安装验证的目标平台：{chosen_triple!r}"
            raise LockError(msg)
        _verify_offline_pip_install([*any_wheels, *target_wheels[chosen_triple]], cfg.install_dir)


def _verify_single_entry(raw_entry: object, index: _PypiIndex, allowed_prefix: str) -> WheelFile:
    v = _vendor()
    entry = as_mapping(raw_entry)
    if entry is None:
        msg = "锁定文件条目须为 JSON 对象"
        raise LockError(msg)
    name = str(entry.get("name") or "")
    ver_str = str(entry.get("version") or "")
    filename = str(entry.get("filename") or "")
    url = str(entry.get("url") or "")
    sha256 = str(entry.get("sha256") or "")
    raw_size = entry.get("size")
    size = int(raw_size) if isinstance(raw_size, int) and not isinstance(raw_size, bool) else -1

    if not url.startswith(allowed_prefix):
        msg = f"不允许的非官方下载地址：{url}（须以 {allowed_prefix} 开头）"
        raise LockError(msg)
    if not filename.endswith(".whl") or "/" in filename or "\\" in filename or not url.endswith(f"/{filename}"):
        msg = f"非法或与 URL 不一致的 wheel 文件名：{filename!r}"
        raise LockError(msg)
    if len(sha256) != SHA256_HEX_LEN or sha256 != sha256.lower():
        msg = f"{filename} 的 sha256 格式非法：{sha256!r}"
        raise LockError(msg)

    w_name, w_ver, _, _ = v.parse_wheel_filename(filename)
    if (
        str(v.canonicalize_name(name)) != name
        or str(w_name) != name
        or v.version_cls(ver_str) != w_ver
        or str(w_ver) != ver_str
    ):
        msg = f"{filename} 的 name/version（{name} {ver_str}）与规范化 wheel 文件名不一致"
        raise LockError(msg)

    indexed = next((w for w in index.wheels_for(name) if w.filename == filename), None)
    if indexed is None:
        msg = f"PyPI 索引中不存在 {name} 的文件 {filename}"
        raise LockError(msg)
    if indexed.sha256 != sha256 or indexed.size != size or indexed.url != url:
        msg = f"{filename} 的 url/size/sha256 与 PyPI 索引记录不一致"
        raise LockError(msg)
    return indexed


def _index_target_wheels(
    triple: str,
    target_env: TargetEnv,
    wheels: Sequence[WheelFile],
    index: _PypiIndex,
) -> tuple[dict[str, WheelFile], list[tuple[Requirement, str]]]:
    req_cls = _vendor().req_cls
    by_name: dict[str, WheelFile] = {}
    discovered: list[tuple[Requirement, str]] = []
    for whl in wheels:
        if whl.name in by_name:
            msg = f"平台 {triple} 中包 {whl.name} 重复出现"
            raise LockError(msg)
        if not any(tag in target_env.tag_ranks for tag in whl.wheel_tags):
            msg = f"wheel {whl.filename} 的标签不兼容目标平台 {triple}"
            raise LockError(msg)
        by_name[whl.name] = whl
        req_py, dist_lines = index.metadata_of(whl)
        if not _python_compatible(req_py):
            msg = f"{whl.filename} 的 Requires-Python ({req_py}) 不兼容运行时 {RUNTIME_PY_FULL}"
            raise LockError(msg)
        for line in dist_lines:
            sub = req_cls(line)
            if sub.marker is None or sub.marker.evaluate({**target_env.markers, "extra": ""}):
                discovered.append((sub, whl.filename))
    return by_name, discovered


def _collect_extra_reqs(
    locked: WheelFile,
    extra: str,
    target_env: TargetEnv,
    index: _PypiIndex,
) -> list[tuple[Requirement, str]]:
    req_cls = _vendor().req_cls
    _, dist_lines = index.metadata_of(locked)
    out: list[tuple[Requirement, str]] = []
    for line in dist_lines:
        sub = req_cls(line)
        if sub.marker is not None and sub.marker.evaluate({**target_env.markers, "extra": extra}):
            out.append((sub, f"{locked.filename}[{extra}]"))
    return out


def _verify_target_closure(
    triple: str,
    target_env: TargetEnv,
    wheels: Sequence[WheelFile],
    root_reqs: Sequence[Requirement],
    index: _PypiIndex,
) -> None:
    canonicalize = _vendor().canonicalize_name
    by_name, discovered = _index_target_wheels(triple, target_env, wheels, index)
    pending: list[tuple[Requirement, str]] = [*((r, "plugin.json") for r in root_reqs), *discovered]
    activated_extras: set[tuple[str, str]] = set()

    while pending:
        req, source = pending.pop()
        if (
            req.marker is not None
            and source == "plugin.json"
            and not req.marker.evaluate({**target_env.markers, "extra": ""})
        ):
            continue
        pkg = str(canonicalize(req.name))
        locked = by_name.get(pkg)
        if locked is None:
            msg = f"平台 {triple} 缺少 {source} 要求的依赖 {req}"
            raise LockError(msg)
        if not req.specifier.contains(locked.version, prereleases=True):
            msg = f"平台 {triple} 锁定的 {pkg}=={locked.version_str} 不满足 {source} 的约束 {req}"
            raise LockError(msg)
        for raw_ex in req.extras:
            ex = str(canonicalize(raw_ex))
            if (pkg, ex) not in activated_extras:
                activated_extras.add((pkg, ex))
                pending.extend(_collect_extra_reqs(locked, ex, target_env, index))


def _verify_offline_pip_install(wheels: Sequence[WheelFile], install_dir: Path) -> None:
    if not wheels:
        install_dir.mkdir(parents=True, exist_ok=True)
        return
    with tempfile.TemporaryDirectory(prefix="solen-lock-wheels-") as wheel_dir_str:
        wheel_dir = Path(wheel_dir_str)
        wheel_paths: list[str] = []
        for whl in wheels:
            data = _http_get_bytes(whl.url)
            actual_sha = hashlib.sha256(data).hexdigest()
            if len(data) != whl.size or actual_sha != whl.sha256:
                msg = f"下载 {whl.filename} 校验失败（预期 {whl.size}B/{whl.sha256}，实际 {len(data)}B/{actual_sha}）"
                raise LockError(msg)
            dest = wheel_dir / whl.filename
            dest.write_bytes(data)
            wheel_paths.append(str(dest))

        install_dir.mkdir(parents=True, exist_ok=True)
        cmd = [
            sys.executable,
            "-I",
            "-m",
            "pip",
            "--isolated",
            "install",
            "--no-input",
            "--disable-pip-version-check",
            "--no-cache-dir",
            "--no-color",
            "--progress-bar",
            "off",
            "--no-index",
            "--no-deps",
            "--target",
            str(install_dir),
            *wheel_paths,
        ]
        env = {
            k: v
            for k, v in os.environ.items()
            if k.upper() not in {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"}
        }
        completed = subprocess.run(
            cmd,
            env=env,
            capture_output=True,
            text=True,
            timeout=PIP_INSTALL_TIMEOUT,
            check=False,
        )
        if completed.returncode != 0:
            msg = f"pip 离线安装失败（退出码 {completed.returncode}）：\n{completed.stderr.strip()}"
            raise LockError(msg)


def _cli_lock(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="solen_plugin.py lock", description="生成插件跨平台 wheel 锁定文件")
    parser.add_argument("plugin_dir", help="包含 plugin.json 的插件目录")
    parser.add_argument("--channel", default=None, help="只生成指定渠道（省略时生成清单中的全部渠道）")
    parser.add_argument("--output", default=None, help="输出文件路径（仅单渠道时可用；默认写入 locks/<渠道>.json）")
    parser.add_argument("--simple-url", default=DEFAULT_SIMPLE_URL, help="PyPI PEP 691 Simple API 根地址")
    parser.add_argument("--json", action="store_true", help="在标准输出输出 JSON 摘要")
    args = parser.parse_args(argv)

    pdir = Path(args.plugin_dir).resolve()
    manifest = _load_manifest(pdir)
    channels = _channels_of(manifest)
    if args.channel is not None:
        if args.channel not in channels:
            msg = f"清单未声明渠道 {args.channel!r}（可选：{sorted(channels)}）"
            raise LockError(msg)
        selected = {args.channel: channels[args.channel]}
    else:
        selected = channels

    if args.output is not None and len(selected) != 1:
        msg = "指定 --output 时必须同时通过 --channel 选择单个渠道"
        raise LockError(msg)

    summary_channels: dict[str, object] = {}
    for ch_name, is_pre in selected.items():
        lock_doc, follow_ver = generate_lock_data(manifest, prerelease=is_pre, simple_url=args.simple_url)
        out_path = Path(args.output) if args.output else (pdir / "locks" / f"{ch_name}.json")
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(lock_doc, indent=2) + "\n", encoding="utf-8")
        summary_channels[ch_name] = {
            "lock_file": str(out_path),
            "follow_version": follow_ver,
        }

    if args.json:
        sys.stdout.write(
            json.dumps(
                {
                    "plugin_id": manifest.get("id"),
                    "follow": manifest.get("follow"),
                    "channels": summary_channels,
                }
            )
            + "\n"
        )
    return 0


def _cli_verify_lock(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="solen_plugin.py verify-lock", description="核对插件 wheel 锁定文件")
    parser.add_argument("plugin_dir", help="包含 plugin.json 的插件目录")
    parser.add_argument("--channel", default="stable", help="渠道名（未给 --lock-file 时默认读 locks/<渠道>.json）")
    parser.add_argument("--lock-file", default=None, help="显式指定待核对的锁定文件路径")
    parser.add_argument("--simple-url", default=DEFAULT_SIMPLE_URL, help="PyPI PEP 691 Simple API 根地址")
    parser.add_argument("--allowed-files-prefix", default=DEFAULT_FILES_PREFIX, help="允许的 wheel 下载地址前缀")
    parser.add_argument("--install-dir", default=None, help="可选：下载当前平台 wheel 并离线 pip 安装到该目录")
    parser.add_argument("--target", default=None, help="可选：离线安装验证使用的目标平台三元组")
    args = parser.parse_args(argv)

    pdir = Path(args.plugin_dir).resolve()
    manifest = _load_manifest(pdir)
    raw_reqs = [str(r) for r in as_list(manifest.get("requires")) if isinstance(r, str) and r.strip()]
    if args.lock_file:
        lock_path = Path(args.lock_file)
    else:
        candidate = pdir / "locks" / f"{args.channel}.json"
        lock_path = candidate if candidate.is_file() else (pdir / "requirements.lock.json")

    if not lock_path.is_file():
        if not raw_reqs:
            if args.install_dir:
                Path(args.install_dir).mkdir(parents=True, exist_ok=True)
            return 0
        msg = f"清单声明了 requires，但找不到锁定文件：{lock_path}"
        raise LockError(msg)

    lock_doc = as_mapping(json.loads(lock_path.read_text(encoding="utf-8")))
    if lock_doc is None:
        msg = f"{lock_path} 顶层须为 JSON 对象"
        raise LockError(msg)

    verify_lock_data(
        manifest,
        lock_doc,
        VerifyConfig(
            simple_url=args.simple_url,
            allowed_files_prefix=args.allowed_files_prefix,
            install_dir=Path(args.install_dir) if args.install_dir else None,
            install_target=args.target,
        ),
    )
    return 0


def _main_cli(argv: list[str]) -> int:
    match argv:
        case ["--boot", *rest]:
            _boot(rest)
            return 0
        case ["lock", *rest]:
            return _cli_lock(rest)
        case ["verify-lock", *rest]:
            return _cli_verify_lock(rest)
        case _:
            sys.stderr.write(
                "用法：\n"
                "  solen_plugin.py --boot <plugin_dir> <entry_rel> [<site_dir>]\n"
                "  solen_plugin.py lock <plugin_dir> [--channel <渠道>] [--output <路径>] [--json]\n"
                "  solen_plugin.py verify-lock <plugin_dir> [--channel <渠道>]"
                " [--lock-file <路径>] [--install-dir <目录>]\n"
            )
            return 2


if __name__ == "__main__":
    try:
        raise SystemExit(_main_cli(sys.argv[1:]))
    except LockError as lock_err:
        sys.stderr.write(f"锁定错误：{lock_err}\n")
        raise SystemExit(1) from None
