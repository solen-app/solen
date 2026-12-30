"""Solen 插件协议第 1 / 2 版的 Python 辅助模块、隔离启动引导与跨平台依赖锁定工具。

随桌面应用分发，供插件导入或命令行调用：
- 把插件与第三方库写向 `sys.stdout` 的杂散输出重定向到 `sys.stderr`，确保标准输出仅含逐行纯 ASCII 的协议 JSON。
- 处理开头的 `hello` 握手与自检，支持协议 1 无状态顺序模式与协议 2 全双工 `multiplex` 模式
  （控制面即时响应 `cancel`/`control`/`shutdown`、工作线程池与异步协程分发、双层令牌桶 `ctx.throttle`）。
- 监测标准输入 EOF：宿主意外退出时，无状态在途请求立即退出，`multiplex` 启动 2 秒看门狗并刷盘后退出。
- `--boot <plugin_dir> <entry_rel> [<site_dir>]`：在 `python -I -X utf8` 下配置受控的 `sys.path` 并启动插件。
- `lock <plugin_dir> [...]`：按清单 `requires` 与 `channels` 为各发布平台解析并生成 wheel 锁定文件。
- `verify-lock <plugin_dir> [...]`：核对锁定文件的来源、PyPI SHA-256、全平台依赖闭合性及本机离线安装。
"""

from __future__ import annotations

import argparse
import asyncio
import collections
import concurrent.futures
import contextlib
import email.parser
import functools
import hashlib
import importlib
import inspect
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
import time
import traceback
import urllib.error
import urllib.request
import zipfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, NoReturn, NotRequired, TextIO, TypedDict, cast

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Iterable, Iterator

    from pip._vendor.packaging.requirements import Requirement
    from pip._vendor.packaging.tags import Tag
    from pip._vendor.packaging.utils import NormalizedName
    from pip._vendor.packaging.version import Version
    from pip._vendor.resolvelib import AbstractProvider
    from pip._vendor.resolvelib.resolvers import RequirementInformation

    JsonObject = dict[str, object]
    SyncHandler = Callable[["Context", Mapping[str, object]], Mapping[str, object]]
    AsyncHandler = Callable[["Context", Mapping[str, object]], Awaitable[Mapping[str, object]]]
    Handler = SyncHandler | AsyncHandler
    HelloHook = Callable[["Context"], str | None]
    ControlHook = Callable[["ControlUpdate"], None]
    ShutdownHook = Callable[[], None]

TRACEBACK_TAIL = 2000
PROTOCOL_V1 = 1
PROTOCOL_V2 = 2
PROTOCOL_V3 = 3
CONTRACT_VERSION_1 = 1
MULTIPLEX_WORKERS = 16
EOF_WATCHDOG_SECONDS = 2.0
THROTTLE_MAX_SLEEP_SECONDS = 0.05
MIN_BUCKET_BURST_BYTES = 4096

# 协议第 3 版强类型契约辅助定义（供插件做 mypy / basedpyright 严格类型检查）
StorageRootKind = Literal["folder", "chat", "group", "topic"]
VideoCategoryKind = Literal["movie", "series", "anime", "doc", "variety", "other"]
VideoLineFormat = Literal["m3u8", "mp4"]
VideoResolveKind = Literal["hls", "file"]
GenericViewKind = Literal["rows", "grid", "chips"]
ImageAspectKind = Literal["poster", "wide", "square", "icon"]
GenericSelectKind = Literal["none", "multi"]
AttrKeyName = Literal[
    "size",
    "duration",
    "updated_at",
    "year",
    "episodes",
    "files",
    "seeders",
    "leechers",
    "downloads",
    "likes",
    "stars",
    "resolution",
    "language",
    "region",
    "license",
]


class ContractImage(TypedDict):
    """契约受控图片对象（仅限 `https://`，由宿主代理加载）。"""

    url: str
    aspect: ImageAspectKind


class StorageRoot(TypedDict):
    """`storage.roots` 返回的单个根节点。"""

    id: str
    name: str
    kind: StorageRootKind


class StorageEntry(TypedDict):
    """`storage.list` 返回的单个文件或目录条目。"""

    name: str
    path: str
    dir: bool
    size: NotRequired[int]
    mtime: NotRequired[str]
    mime: NotRequired[str]
    duration: NotRequired[int]
    resolution: NotRequired[str]
    thumb: NotRequired[str]


class StorageListPage(TypedDict):
    """`storage.list` 的分页响应。"""

    entries: list[StorageEntry]
    next: NotRequired[str]


class StorageLink(TypedDict):
    """`storage.resolve` 的下载地址响应。"""

    url: str
    headers: NotRequired[dict[str, str]]


class DownloadItem(TypedDict):
    """`claims.resolve_url` 的单条下载项。"""

    url: str
    id: NotRequired[str]
    title: NotRequired[str]
    headers: NotRequired[dict[str, str]]
    size: NotRequired[int]
    duration: NotRequired[float]
    expected_checksum: NotRequired[str]


class GenericHeader(TypedDict):
    """`generic` 页面的头部卡片。"""

    title: str
    subtitle: NotRequired[str]
    description: NotRequired[str]
    image: NotRequired[ContractImage]
    attrs: NotRequired[dict[str, int | str]]


class GenericPathCrumb(TypedDict):
    """`generic` 页面的面包屑项。"""

    label: str
    target: str


class GenericItem(TypedDict):
    """`generic` 列表中的单条条目。"""

    id: str
    title: str
    open: dict[str, object]
    subtitle: NotRequired[str]
    image: NotRequired[ContractImage]
    badges: NotRequired[list[str]]
    attrs: NotRequired[dict[str, int | str]]
    identities: NotRequired[dict[str, str]]
    preselect: NotRequired[bool]


class GenericSection(TypedDict):
    """`generic` 页面中的单个分节。"""

    title: NotRequired[str]
    caption: NotRequired[str]
    view: NotRequired[GenericViewKind]
    items: NotRequired[list[GenericItem]]
    collapsed: NotRequired[bool]
    count: NotRequired[int]


class GenericPage(TypedDict):
    """`generic.search` / `generic.list` 的页面响应。"""

    title: str
    view: GenericViewKind
    sections: list[GenericSection]
    header: NotRequired[GenericHeader]
    path: NotRequired[list[GenericPathCrumb]]
    tabs: NotRequired[dict[str, object]]
    filters: NotRequired[list[dict[str, object]]]
    sort: NotRequired[dict[str, object]]
    columns: NotRequired[list[AttrKeyName]]
    select: NotRequired[GenericSelectKind]
    next_cursor: NotRequired[str]
    subscribe: NotRequired[dict[str, str]]


class VideoSubCategory(TypedDict):
    """`video.categories` 中挂载在父分类下的二级子分类。"""

    id: str
    label: str


class VideoCategory(TypedDict):
    """`video.categories` 返回的单个影视分类。"""

    id: str
    label: str
    kind: VideoCategoryKind
    parent_id: NotRequired[str]
    children: NotRequired[list[VideoSubCategory]]


class VideoSortOption(TypedDict):
    """`video.categories` 声明支持的单条排序选项。"""

    id: str
    label: str


class VideoCatalogFilters(TypedDict, total=False):
    """`video.categories` 可选声明的片源级筛选能力。"""

    regions: list[str]
    years: list[str]
    sorts: list[VideoSortOption]


class VideoCategoriesResult(TypedDict):
    """`video.categories` 完整响应。"""

    categories: list[VideoCategory]
    filters: NotRequired[VideoCatalogFilters]


class VideoIdentities(TypedDict, total=False):
    """影视作品的跨源强身份标识。"""

    tmdb: str
    douban: str
    imdb: str


class VideoWork(TypedDict):
    """`video.search` / `video.browse` / `video.detail` 的影视作品摘要。"""

    id: str
    title: str
    kind: str
    year: NotRequired[int]
    region: NotRequired[str]
    language: NotRequired[str]
    poster: NotRequired[str]
    summary: NotRequired[str]
    episodes_total: NotRequired[int]
    rating: NotRequired[str]
    update_badge: NotRequired[str]
    identities: NotRequired[VideoIdentities]


class VideoEpisode(TypedDict):
    """影视单条播放线路中的一集。"""

    id: str
    name: str


class VideoLine(TypedDict):
    """`video.detail` 返回的一条播放线路及其分集列表。"""

    id: str
    name: str
    episodes: list[VideoEpisode]
    format: NotRequired[VideoLineFormat]
    quality: NotRequired[str]


class VideoDetail(TypedDict):
    """`video.detail` 的作品详情响应。"""

    work: VideoWork
    lines: list[VideoLine]


class VideoResolveResult(TypedDict):
    """`video.resolve` 返回的播放/下载直链对象。"""

    url: str
    kind: VideoResolveKind
    headers: NotRequired[dict[str, str]]


class TorrentItem(TypedDict):
    """`torrent.search` 返回的单条种子摘要。"""

    name: str
    infohash: str
    size: int
    seeders: int
    leechers: int
    files_count: NotRequired[int]
    published_at: NotRequired[str]
    category: NotRequired[str]
    magnet: NotRequired[str]


class TorrentSearchResult(TypedDict):
    """`torrent.search` 的分页响应。"""

    torrents: list[TorrentItem]
    next: NotRequired[str]


class TorrentFile(TypedDict):
    """`torrent.files` 返回的单条文件信息。"""

    path: str
    size: int


def validate_instance_ok(name: str) -> JsonObject:
    """构造 `video.validate_instance` / `torrent.validate_instance` 成功校验结果。"""
    return {"ok": True, "name": clean_str(name)}


def validate_instance_failed(reason: str) -> JsonObject:
    """构造 `video.validate_instance` / `torrent.validate_instance` 失败校验结果。"""
    return {"ok": False, "reason": clean_str(reason)}


def video_resolve_result(
    url: str,
    kind: VideoResolveKind,
    *,
    headers: Mapping[str, str] | None = None,
) -> JsonObject:
    """构造 `video.resolve` 的成功响应对象。"""
    payload: JsonObject = {"url": url, "kind": kind}
    if headers:
        payload["headers"] = {str(k): str(v) for k, v in headers.items()}
    return payload


def download_items(items: Sequence[DownloadItem]) -> JsonObject:
    """构造 `claims.resolve_url` 的下载项结果。"""
    return {"download": [dict(item) for item in items]}


def open_storage(root: str, path: str, *, account: str | None = None) -> JsonObject:
    """构造 `claims.resolve_url` 的存储容器引用结果。"""
    ref: JsonObject = {"root": root, "path": path}
    if account is not None:
        ref["account"] = account
    return {"open": {"storage": ref}}


def open_generic(target: str, *, account: str | None = None) -> JsonObject:
    """构造 `claims.resolve_url` 的通用列表容器引用结果。"""
    ref: JsonObject = {"target": target}
    if account is not None:
        ref["account"] = account
    return {"open": {"generic": ref}}


def open_video(work_id: str, *, instance: str | None = None) -> JsonObject:
    """构造 `claims.resolve_url` 的影视作品容器引用结果。"""
    ref: JsonObject = {"work_id": work_id}
    if instance is not None:
        ref["instance"] = instance
    return {"open": {"video": ref}}


def postprocess_output(
    output: str | Path,
    *,
    warnings: Sequence[str] | None = None,
    summary: str | None = None,
) -> JsonObject:
    """构造 `postprocess.run` 的成功结果对象（`output` 须位于宿主授予的临时目录内）。"""
    result: JsonObject = {"output": str(output)}
    if warnings:
        result["warnings"] = [str(w) for w in warnings]
    if summary is not None:
        result["summary"] = summary
    return result


def _parse_manifest_contracts(data: Mapping[str, object]) -> dict[str, int]:
    provides = as_mapping(data.get("provides"))
    if provides is None:
        return {}
    contracts: dict[str, int] = {}
    for name, raw_spec in provides.items():
        spec = as_mapping(raw_spec)
        if spec is None:
            continue
        raw_ver = spec.get("version")
        if isinstance(raw_ver, int) and not isinstance(raw_ver, bool) and raw_ver >= 1:
            contracts[name] = raw_ver
        elif name == "claims":
            contracts[name] = CONTRACT_VERSION_1
    return contracts


def _negotiate_contracts(
    declared: Mapping[str, int],
    req: Mapping[str, object],
) -> tuple[dict[str, int] | None, str | None]:
    if not declared:
        return {}, None
    host_contracts = as_mapping(req.get("contracts"))
    negotiated: dict[str, int] = {}
    for name, version in declared.items():
        if host_contracts is None:
            negotiated[name] = version
            continue
        raw_supported = host_contracts.get(name)
        if raw_supported is None:
            # 冻结但未开放运行期的契约（如 v0.7.12 中的 video/torrent）不阻断握手
            continue
        supported = [int(v) for v in as_list(raw_supported) if isinstance(v, int) and not isinstance(v, bool)]
        if version not in supported:
            return None, f"宿主不支持契约 {name} 第 {version} 版"
        negotiated[name] = version
    return negotiated, None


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


def _opt_int(value: object) -> int | None:
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        parsed = int(value)
        return parsed if parsed > 0 else None
    return None


class PluginError(Exception):
    """插件主动报出的协议归类错误。"""

    def __init__(
        self,
        kind: str,
        message: str,
        *,
        reason: str | None = None,
        account_id: str | None = None,
    ) -> None:
        """构造种类为 `kind`、说明为 `message` 的协议错误；可附带 `reason` 或 `account_id`。"""
        super().__init__(message)
        self.kind = kind
        self.detail = clean_str(message)
        self.reason = reason
        self.account_id = account_id

    def to_wire(self) -> JsonObject:
        """转为协议的 `error` 字段对象。"""
        payload: JsonObject = {"kind": self.kind, "message": self.detail}
        if self.reason is not None:
            payload["reason"] = self.reason
        if self.account_id is not None:
            payload["account_id"] = self.account_id
        return payload


class AccountRequiredError(PluginError):
    """协议第 2 版原生账号鉴权缺失、失效或无权访问错误。"""

    def __init__(
        self,
        message: str,
        *,
        reason: str = "missing",
        account_id: str | None = None,
    ) -> None:
        """以 `reason`（`missing` / `expired` / `forbidden`）与可选 `account_id` 构造 `account_required` 错误。"""
        super().__init__("account_required", message, reason=reason, account_id=account_id)


class CancelledError(PluginError):
    """在途请求收到宿主协作取消（`op: "cancel"` 或 `shutdown`）时抛出的错误。"""

    def __init__(self, message: str = "已取消") -> None:
        """构造 `kind = "cancelled"` 的取消错误。"""
        super().__init__("cancelled", message)


def fail(
    kind: str,
    message: str,
    *,
    reason: str | None = None,
    account_id: str | None = None,
    cause: BaseException | None = None,
) -> NoReturn:
    """抛出种类为 `kind` 的 [`PluginError`]。"""
    err = PluginError(kind, message, reason=reason, account_id=account_id)
    if cause is not None:
        raise err from cause
    raise err


@dataclass(frozen=True)
class ControlUpdate:
    """运行期宿主通过 `op: "control"` 推送的动态代理与限速快照。"""

    proxy: str
    speed_limit: int | None
    downloads: Mapping[int, int | None]


class _CancelToken:
    """单条在途请求的协作取消令牌与同步取消回调表。"""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._event = threading.Event()
        self._callbacks: list[Callable[[], None]] = []

    @property
    def is_cancelled(self) -> bool:
        return self._event.is_set()

    def register(self, callback: Callable[[], None]) -> None:
        call_now = False
        with self._lock:
            if self._event.is_set():
                call_now = True
            else:
                self._callbacks.append(callback)
        if call_now:
            callback()

    def cancel(self) -> None:
        with self._lock:
            if self._event.is_set():
                return
            self._event.set()
            callbacks = list(self._callbacks)
            self._callbacks.clear()
        for callback in callbacks:
            with contextlib.suppress(Exception):
                callback()


class _TokenBucket:
    """单层平滑令牌桶（支持运行期动态修改速率）。"""

    def __init__(self, rate: int | None, now: float) -> None:
        self.rate: int | None = rate
        self.tokens: float = float(rate) if rate is not None else 0.0
        self.updated_at: float = now

    def set_rate(self, rate: int | None, now: float) -> None:
        self.refill(now)
        self.rate = rate
        if rate is not None:
            burst = float(max(rate, MIN_BUCKET_BURST_BYTES))
            self.tokens = min(self.tokens, burst)

    def refill(self, now: float) -> None:
        if self.rate is None:
            self.updated_at = now
            return
        elapsed = max(0.0, now - self.updated_at)
        self.updated_at = now
        burst = float(max(self.rate, MIN_BUCKET_BURST_BYTES))
        self.tokens = min(burst, self.tokens + elapsed * float(self.rate))

    def max_chunk(self, requested: int) -> int:
        if self.rate is None:
            return requested
        return min(requested, max(self.rate, MIN_BUCKET_BURST_BYTES))

    def deficit_seconds(self, amount: int) -> float:
        if self.rate is None:
            return 0.0
        if self.tokens >= float(amount):
            return 0.0
        missing = float(amount) - self.tokens
        return missing / float(self.rate)

    def consume(self, amount: int) -> None:
        if self.rate is not None:
            self.tokens -= float(amount)


class _RateController:
    """进程级 + 单请求级双层动态令牌桶与代理状态控制器。"""

    def __init__(self, initial_proxy: str = "", initial_speed_limit: int | None = None) -> None:
        self._cond = threading.Condition()
        now = time.monotonic()
        self._proxy = initial_proxy
        self._process_bucket = _TokenBucket(initial_speed_limit, now)
        self._request_buckets: dict[int, _TokenBucket] = {}
        self._shutting_down = False

    @property
    def proxy(self) -> str:
        with self._cond:
            return self._proxy

    @property
    def process_speed_limit(self) -> int | None:
        with self._cond:
            return self._process_bucket.rate

    def request_speed_limit(self, req_id: int) -> int | None:
        with self._cond:
            req_bucket = self._request_buckets.get(req_id)
            req_rate = req_bucket.rate if req_bucket is not None else None
            proc_rate = self._process_bucket.rate
            if req_rate is not None and proc_rate is not None:
                return min(req_rate, proc_rate)
            return req_rate if req_rate is not None else proc_rate

    def bind_request(self, req_id: int, limit: int | None) -> None:
        with self._cond:
            self._request_buckets[req_id] = _TokenBucket(limit, time.monotonic())

    def unbind_request(self, req_id: int) -> None:
        with self._cond:
            self._request_buckets.pop(req_id, None)

    def notify_wake(self) -> None:
        with self._cond:
            self._cond.notify_all()

    def mark_shutdown(self) -> None:
        with self._cond:
            self._shutting_down = True
            self._cond.notify_all()

    def apply_control(self, req: Mapping[str, object]) -> ControlUpdate:
        with self._cond:
            now = time.monotonic()
            if "proxy" in req and isinstance(req.get("proxy"), str):
                self._proxy = str(req["proxy"])
            if "speed_limit" in req:
                self._process_bucket.set_rate(_opt_int(req.get("speed_limit")), now)
            raw_downloads = as_mapping(req.get("downloads"))
            applied_downloads: dict[int, int | None] = {}
            if raw_downloads is not None:
                for raw_id, raw_lim in raw_downloads.items():
                    try:
                        did = int(raw_id)
                    except ValueError:
                        continue
                    lim = _opt_int(raw_lim)
                    applied_downloads[did] = lim
                    bucket = self._request_buckets.get(did)
                    if bucket is not None:
                        bucket.set_rate(lim, now)
            snapshot = ControlUpdate(
                proxy=self._proxy,
                speed_limit=self._process_bucket.rate,
                downloads=applied_downloads,
            )
            self._cond.notify_all()
            return snapshot

    def throttle(self, req_id: int, num_bytes: int, token: _CancelToken | None) -> None:
        if num_bytes <= 0:
            if token is not None and token.is_cancelled:
                raise CancelledError
            return
        remaining = num_bytes
        with self._cond:
            while remaining > 0:
                if self._shutting_down or (token is not None and token.is_cancelled):
                    raise CancelledError
                now = time.monotonic()
                self._process_bucket.refill(now)
                req_bucket = self._request_buckets.get(req_id)
                if req_bucket is not None:
                    req_bucket.refill(now)
                chunk = self._process_bucket.max_chunk(remaining)
                if req_bucket is not None:
                    chunk = min(chunk, req_bucket.max_chunk(remaining))
                wait_sec = self._process_bucket.deficit_seconds(chunk)
                if req_bucket is not None:
                    wait_sec = max(wait_sec, req_bucket.deficit_seconds(chunk))
                if wait_sec <= 0.0:
                    self._process_bucket.consume(chunk)
                    if req_bucket is not None:
                        req_bucket.consume(chunk)
                    remaining -= chunk
                else:
                    self._cond.wait(timeout=min(wait_sec, THROTTLE_MAX_SLEEP_SECONDS))


class _ReplyChannel:
    """带全局写锁与按 `req_id` 终态封口的协议输出管道。"""

    def __init__(self, replies: TextIO) -> None:
        self._replies = replies
        self._lock = threading.Lock()
        self._closed_ids: set[int] = set()
        self._closed_all = False

    def write_intermediate(self, req_id: int, payload: Mapping[str, object]) -> None:
        line = json.dumps(payload, ensure_ascii=True, allow_nan=False) + "\n"
        with self._lock:
            if self._closed_all or req_id in self._closed_ids:
                return
            self._replies.write(line)
            self._replies.flush()

    def write_terminal(self, req_id: int, payload: Mapping[str, object]) -> bool:
        line = json.dumps(payload, ensure_ascii=True, allow_nan=False) + "\n"
        with self._lock:
            if self._closed_all or req_id in self._closed_ids:
                return False
            self._closed_ids.add(req_id)
            self._replies.write(line)
            self._replies.flush()
            return True

    def write_untracked(self, payload: Mapping[str, object]) -> None:
        line = json.dumps(payload, ensure_ascii=True, allow_nan=False) + "\n"
        with self._lock:
            if self._closed_all:
                return
            self._replies.write(line)
            self._replies.flush()

    def close(self) -> None:
        with self._lock:
            self._closed_all = True


class _AsyncLoopRunner:
    """按需启动的后台 `asyncio` 事件循环线程，供 `async def` 插件处理函数桥接调用。"""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._loop: asyncio.AbstractEventLoop | None = None
        self._thread: threading.Thread | None = None

    def run_coroutine(
        self, handler: AsyncHandler, ctx: Context, request: Callable[[], Mapping[str, object]]
    ) -> Mapping[str, object]:
        async def invoke() -> Mapping[str, object]:
            ctx.check_cancelled()
            return await handler(ctx, request())

        loop = self._ensure_loop()
        future = asyncio.run_coroutine_threadsafe(invoke(), loop)

        def _cancel_future() -> None:
            with contextlib.suppress(RuntimeError):
                loop.call_soon_threadsafe(future.cancel)

        ctx.on_cancel(_cancel_future)
        return future.result()

    def _ensure_loop(self) -> asyncio.AbstractEventLoop:
        with self._lock:
            if self._loop is not None:
                return self._loop
            ready = threading.Event()
            created: list[asyncio.AbstractEventLoop] = []

            def run_loop() -> None:
                loop = asyncio.new_event_loop()
                asyncio.set_event_loop(loop)
                created.append(loop)
                ready.set()
                loop.run_forever()
                loop.close()

            thread = threading.Thread(target=run_loop, daemon=True)
            thread.start()
            ready.wait()
            self._loop = created[0]
            self._thread = thread
            return self._loop

    def close(self) -> None:
        with self._lock:
            loop = self._loop
            self._loop = None
        if loop is not None:
            loop.call_soon_threadsafe(loop.stop)


@dataclass(frozen=True)
class Context:
    """单次请求或握手的上下文。"""

    req_id: int
    runtimes: Mapping[str, str]
    data_dir: str
    cache_dir: str
    settings: Mapping[str, object]
    _writer: Callable[[Mapping[str, object]], None]
    account_id: str | None = None
    session_role: str = "worker"
    _initial_proxy: str = ""
    _cancel_token: _CancelToken | None = None
    _rate_controller: _RateController | None = None

    @property
    def proxy(self) -> str:
        """当前生效的代理地址（`""` 为直连；`multiplex` 模式下随宿主 `control` 动态刷新）。"""
        if self._rate_controller is not None:
            return self._rate_controller.proxy
        return self._initial_proxy

    @property
    def speed_limit(self) -> int | None:
        """当前请求生效的字节每秒速率上限（`None` 表示不限速）。"""
        if self._rate_controller is not None:
            return self._rate_controller.request_speed_limit(self.req_id)
        return None

    @property
    def is_cancelled(self) -> bool:
        """当前请求是否已被宿主协作取消。"""
        return self._cancel_token.is_cancelled if self._cancel_token is not None else False

    def check_cancelled(self) -> None:
        """若当前请求已取消则立即抛出 [`CancelledError`]。"""
        if self.is_cancelled:
            raise CancelledError

    def on_cancel(self, callback: Callable[[], None]) -> None:
        """注册请求被取消时的同步通知回调；若已处于取消态则立即调用。"""
        if self._cancel_token is not None:
            self._cancel_token.register(callback)

    def throttle(self, num_bytes: int) -> None:
        """按宿主分配的进程级与单请求级双层令牌桶对传输字节数 `num_bytes` 执行平滑限速等待。"""
        if self._rate_controller is not None:
            self._rate_controller.throttle(self.req_id, num_bytes, self._cancel_token)
        else:
            self.check_cancelled()

    def stage(self, name: str) -> None:
        """向宿主发送阶段通知 `{"id": n, "stage": name}`。"""
        self._writer({"id": self.req_id, "stage": name})

    def progress(self, bytes_done: float | None, total: float | None) -> None:
        """向宿主发送下载进度通知 `{"id": n, "progress": {"bytes": ..., "total": ...}}`。"""
        self._writer({"id": self.req_id, "progress": {"bytes": bytes_done, "total": total}})

    def progress_percent(self, percent: float, detail: str | None = None) -> None:
        """向宿主发送后处理百分比进度通知。"""
        payload: JsonObject = {"percent": float(percent)}
        if detail is not None:
            payload["detail"] = detail
        self._writer({"id": self.req_id, "progress": payload})


@dataclass
class _SessionState:
    """已握手进程的运行时环境。"""

    greeted: bool = False
    protocol: int = PROTOCOL_V1
    session_mode: str = "stateless"
    session_role: str = "worker"
    hello_account_id: str | None = None
    runtimes: dict[str, str] | None = None
    data_dir: str = ""
    cache_dir: str = ""
    settings: dict[str, object] | None = None
    rate_controller: _RateController = field(default_factory=_RateController)

    def context(
        self,
        req_id: int,
        writer: Callable[[Mapping[str, object]], None],
        *,
        req: Mapping[str, object] | None = None,
        cancel_token: _CancelToken | None = None,
    ) -> Context:
        """构造单次请求的 `Context`。"""
        cwd = str(Path.cwd())
        data = self.data_dir or cwd
        raw_acc = req.get("account_id") if req is not None and "account_id" in req else self.hello_account_id
        account_id = str(raw_acc) if isinstance(raw_acc, str) and raw_acc else None
        raw_proxy = req.get("proxy") if req is not None else None
        req_proxy = str(raw_proxy) if isinstance(raw_proxy, str) else self.rate_controller.proxy
        rate_ctrl = self.rate_controller if self.session_mode == "multiplex" else None
        return Context(
            req_id=req_id,
            runtimes=self.runtimes or {},
            data_dir=data,
            cache_dir=self.cache_dir or data,
            settings=self.settings or {},
            _writer=writer,
            account_id=account_id,
            session_role=self.session_role,
            _initial_proxy=req_proxy,
            _cancel_token=cancel_token,
            _rate_controller=rate_ctrl,
        )


def _extract_id(req: Mapping[str, object]) -> int:
    raw_id = req.get("id", 0)
    if isinstance(raw_id, (int, float)) and not isinstance(raw_id, bool):
        return int(raw_id)
    return 0


class _AbortGuard:
    """无状态模式下在锁内同步跟踪标准输入 EOF 与请求执行态，防止宿主异常退出时留下孤儿下载进程。"""

    def __init__(self, *, exit_on_abort: bool) -> None:
        self._lock = threading.Lock()
        self._busy = False
        self._eof = False
        self._shutting_down = False
        self._exit_on_abort = exit_on_abort

    def mark_eof(self) -> None:
        with self._lock:
            self._eof = True
            if self._exit_on_abort and self._busy and not self._shutting_down:
                os._exit(1)

    def enter_shutdown(self) -> None:
        with self._lock:
            self._shutting_down = True

    def begin_request(self) -> bool:
        with self._lock:
            if self._exit_on_abort and self._eof and not self._shutting_down:
                return False
            self._busy = True
            return True

    def end_request(self) -> None:
        with self._lock:
            self._busy = False


def _line_is_shutdown_frame(line: str) -> bool:
    stripped = line.strip()
    if not stripped.startswith("{") or "shutdown" not in stripped:
        return False
    try:
        raw: object = json.loads(stripped)
    except json.JSONDecodeError:
        return False
    return isinstance(raw, dict) and str(cast("dict[str, object]", raw).get("op") or "") == "shutdown"


def _start_stdin_reader(
    requests: TextIO,
    guard: _AbortGuard | None,
) -> queue.Queue[str | None]:
    inbox: queue.Queue[str | None] = queue.Queue()

    def read_stdin() -> None:
        while True:
            line = requests.readline()
            if line == "":
                if guard is not None:
                    guard.mark_eof()
                inbox.put(None)
                return
            if guard is not None and _line_is_shutdown_frame(line):
                guard.enter_shutdown()
            inbox.put(line)

    threading.Thread(target=read_stdin, daemon=True).start()
    return inbox


def _parse_hello_env(req: Mapping[str, object], default_mode: str) -> _SessionState:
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
    raw_proto = req.get("protocol")
    protocol = int(raw_proto) if isinstance(raw_proto, int) and not isinstance(raw_proto, bool) else PROTOCOL_V1
    session_map = as_mapping(req.get("session"))
    mode = str(session_map.get("mode") or default_mode) if session_map is not None else default_mode
    role = str(session_map.get("role") or "worker") if session_map is not None else "worker"
    raw_acc = session_map.get("account_id") if session_map is not None else None
    hello_acc = str(raw_acc) if isinstance(raw_acc, str) and raw_acc else None
    init_proxy = str(req.get("proxy") or "") if isinstance(req.get("proxy"), str) else ""
    init_limit = _opt_int(req.get("speed_limit"))
    return _SessionState(
        greeted=True,
        protocol=protocol,
        session_mode=mode,
        session_role=role,
        hello_account_id=hello_acc,
        runtimes=runtimes,
        data_dir=data_dir,
        cache_dir=cache_dir,
        settings=settings,
        rate_controller=_RateController(init_proxy, init_limit),
    )


class _DaemonWorkerPool:
    """有界守护工作线程池：收到 `op: "shutdown"` 刷盘后无需 `join` 阻塞在底层 I/O 的已取消线程即可退出 0。"""

    def __init__(self, max_workers: int) -> None:
        self._max_workers = max(1, max_workers)
        self._tasks: collections.deque[Callable[[], None]] = collections.deque()
        self._cond = threading.Condition(threading.Lock())
        self._spawned = 0
        self._busy = 0
        self._closed = False

    def submit(self, task: Callable[[], None]) -> None:
        should_spawn = False
        with self._cond:
            if self._closed:
                return
            self._tasks.append(task)
            available = self._spawned - self._busy
            if len(self._tasks) > available and self._spawned < self._max_workers:
                self._spawned += 1
                should_spawn = True
            else:
                self._cond.notify()
        if should_spawn:
            try:
                threading.Thread(target=self._worker_loop, daemon=True).start()
            except BaseException:
                with self._cond:
                    self._spawned = max(0, self._spawned - 1)
                    self._cond.notify()
                raise

    def _worker_loop(self) -> None:
        while True:
            with self._cond:
                while not self._tasks and not self._closed:
                    self._cond.wait()
                if self._closed:
                    return
                item = self._tasks.popleft()
                self._busy += 1
            try:
                with contextlib.suppress(Exception):
                    item()
            finally:
                with self._cond:
                    self._busy = max(0, self._busy - 1)

    def shutdown(self) -> None:
        with self._cond:
            if self._closed:
                return
            self._closed = True
            self._tasks.clear()
            self._cond.notify_all()


@dataclass
class _MultiplexRuntime:
    """`multiplex` 常驻循环的控制面共享状态。"""

    state: _SessionState
    channel: _ReplyChannel
    tokens_lock: threading.Lock
    active_tokens: dict[int, _CancelToken]
    cancel_all_active: Callable[[], None]
    submit_worker: Callable[[int, str, dict[str, object], _CancelToken], object]


class Plugin:
    """协议第 1 / 2 / 3 版插件服务：注册握手、控制/退出钩子、业务 `op` 与契约处理函数并运行 `serve` 循环。"""

    def __init__(
        self,
        plugin_id: str,
        version: str,
        *,
        protocol: int = PROTOCOL_V1,
        ui_version: int | None = None,
        session_mode: str = "stateless",
    ) -> None:
        """以清单中的插件编号、版本及协议配置初始化。"""
        self.plugin_id = plugin_id
        self.version = version
        self.protocol = protocol
        self.ui_version = ui_version
        self.session_mode = session_mode
        self.contracts: dict[str, int] = {}
        self._hello_hook: HelloHook | None = None
        self._control_hook: ControlHook | None = None
        self._shutdown_hook: ShutdownHook | None = None
        self._handlers: dict[str, Handler] = {}

    def set_contracts(self, contracts: Mapping[str, int]) -> Plugin:
        """设置协议第 3 版声明的契约版本映射并返回自身。"""
        self.contracts = dict(contracts)
        return self

    @classmethod
    def from_manifest(cls, manifest_path: Path | str) -> Plugin:
        """从 `plugin.json` 解析 `id`、`version`、`protocol`、`ui`、`session` 与 `provides` 初始化。"""
        data = as_mapping(json.loads(Path(manifest_path).read_text(encoding="utf-8"))) or {}
        raw_proto = data.get("protocol", PROTOCOL_V1)
        protocol = int(raw_proto) if isinstance(raw_proto, int) and not isinstance(raw_proto, bool) else PROTOCOL_V1
        ui_map = as_mapping(data.get("ui"))
        raw_ui_ver = ui_map.get("version") if ui_map is not None else None
        ui_version = int(raw_ui_ver) if isinstance(raw_ui_ver, int) and not isinstance(raw_ui_ver, bool) else None
        session_map = as_mapping(data.get("session"))
        session_mode = str(session_map.get("mode") or "stateless") if session_map is not None else "stateless"
        instance = cls(
            str(data["id"]),
            str(data["version"]),
            protocol=protocol,
            ui_version=ui_version,
            session_mode=session_mode,
        )
        return instance.set_contracts(_parse_manifest_contracts(data))

    def on_hello(self, hook: HelloHook) -> HelloHook:
        """注册 `hello` 自检函数；返回的字符串会作为 `package_version` 附在握手响应中。"""
        self._hello_hook = hook
        return hook

    def on_control(self, hook: ControlHook) -> ControlHook:
        """注册 `op: "control"` 动态代理与限速更新钩子。"""
        self._control_hook = hook
        return hook

    def on_shutdown(self, hook: ShutdownHook) -> ShutdownHook:
        """注册 `op: "shutdown"` 或异常断连时的数据库刷盘清理钩子。"""
        self._shutdown_hook = hook
        return hook

    def register[H: Handler](self, op: str, handler: H) -> H:
        """为操作 `op` 注册同步或 `async def` 处理函数。"""
        self._handlers[op] = handler
        return handler

    def on(self, op: str) -> Callable[[Handler], Any]:
        """装饰器：为操作 `op` 注册处理函数。"""

        def decorator[H: Handler](handler: H) -> H:
            return self.register(op, handler)

        return decorator

    def op(self, op_name: str) -> Callable[[Handler], Any]:
        """装饰器别名：与 [`Plugin.on`] 等价。"""
        return self.on(op_name)

    def on_resolve_url[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `claims.resolve_url` 粘贴解析处理函数。"""
        return self.register("claims.resolve_url", handler)

    def on_storage_roots[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `storage.roots` 根节点列表处理函数。"""
        return self.register("storage.roots", handler)

    def on_storage_list[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `storage.list` 目录分页处理函数。"""
        return self.register("storage.list", handler)

    def on_storage_resolve[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `storage.resolve` 文件地址解析处理函数。"""
        return self.register("storage.resolve", handler)

    def on_generic_search[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `generic.search` 通用搜索处理函数。"""
        return self.register("generic.search", handler)

    def on_generic_list[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `generic.list` 通用列表处理函数。"""
        return self.register("generic.list", handler)

    def on_video_categories[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `video.categories` 分类列表处理函数。"""
        return self.register("video.categories", handler)

    def on_video_search[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `video.search` 影视搜索处理函数。"""
        return self.register("video.search", handler)

    def on_video_browse[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `video.browse` 影视分类浏览处理函数。"""
        return self.register("video.browse", handler)

    def on_video_detail[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `video.detail` 影视作品详情处理函数。"""
        return self.register("video.detail", handler)

    def on_video_resolve[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `video.resolve` 影视分集解析处理函数。"""
        return self.register("video.resolve", handler)

    def on_video_validate_instance[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `video.validate_instance` 影视实例校验处理函数。"""
        return self.register("video.validate_instance", handler)

    def on_torrent_search[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `torrent.search` 磁力搜索处理函数。"""
        return self.register("torrent.search", handler)

    def on_torrent_files[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `torrent.files` 种子文件列表处理函数。"""
        return self.register("torrent.files", handler)

    def on_torrent_validate_instance[H: Handler](self, handler: H) -> H:
        """装饰器：注册协议第 3 版 `torrent.validate_instance` 磁力实例校验处理函数。"""
        return self.register("torrent.validate_instance", handler)

    def serve_streams(self, requests: TextIO, replies: TextIO, *, exit_on_abort: bool = True) -> None:
        """从 `requests` 逐行读取请求并将响应写往 `replies`，直到优雅退出或输入结束。"""
        is_multiplex = self.protocol >= PROTOCOL_V2 and self.session_mode == "multiplex"
        guard = None if is_multiplex else _AbortGuard(exit_on_abort=exit_on_abort)
        inbox = _start_stdin_reader(requests, guard)
        channel = _ReplyChannel(replies)
        async_runner = _AsyncLoopRunner()

        try:
            state = self._await_hello(inbox, guard, channel)
            if state is None:
                return
            if state.protocol >= PROTOCOL_V2 and state.session_mode == "multiplex":
                self._serve_multiplex(inbox, state, channel, async_runner, exit_on_abort=exit_on_abort)
            else:
                self._serve_stateless(inbox, guard, state, channel, async_runner)
        finally:
            async_runner.close()

    def _await_hello(
        self,
        inbox: queue.Queue[str | None],
        guard: _AbortGuard | None,
        channel: _ReplyChannel,
    ) -> _SessionState | None:
        while True:
            line = inbox.get()
            if line is None:
                return None
            if not line.strip():
                continue
            if guard is not None and not guard.begin_request():
                return None
            try:
                raw: object = json.loads(line)
                if not isinstance(raw, dict):
                    channel.write_untracked({"id": 0, "error": {"kind": "other", "message": "请求须为 JSON 对象"}})
                    return None
                req = cast("dict[str, object]", raw)
                req_id = _extract_id(req)
                return self._handle_hello(req_id, req, channel)
            finally:
                if guard is not None:
                    guard.end_request()

    def _serve_stateless(
        self,
        inbox: queue.Queue[str | None],
        guard: _AbortGuard | None,
        state: _SessionState,
        channel: _ReplyChannel,
        async_runner: _AsyncLoopRunner,
    ) -> None:
        while True:
            line = inbox.get()
            if line is None:
                return
            if not line.strip():
                continue
            try:
                peek_raw: object = json.loads(line)
            except json.JSONDecodeError:
                peek_raw = None
            is_v2_shutdown = (
                state.protocol >= PROTOCOL_V2
                and isinstance(peek_raw, dict)
                and str(cast("dict[str, object]", peek_raw).get("op") or "") == "shutdown"
            )
            if is_v2_shutdown:
                if guard is not None:
                    guard.enter_shutdown()
                req = cast("dict[str, object]", peek_raw)
                req_id = _extract_id(req)
                self._invoke_shutdown_hook()
                channel.write_terminal(req_id, {"id": req_id, "ok": {}})
                channel.close()
                return
            if guard is not None and not guard.begin_request():
                return
            try:
                raw: object = json.loads(line)
                if not isinstance(raw, dict):
                    channel.write_untracked({"id": 0, "error": {"kind": "other", "message": "请求须为 JSON 对象"}})
                    continue
                req = cast("dict[str, object]", raw)
                req_id = _extract_id(req)
                ctx = state.context(req_id, functools.partial(channel.write_intermediate, req_id), req=req)
                self._execute_handler(ctx, req, channel, async_runner)
            finally:
                if guard is not None:
                    guard.end_request()

    def _serve_multiplex(
        self,
        inbox: queue.Queue[str | None],
        state: _SessionState,
        channel: _ReplyChannel,
        async_runner: _AsyncLoopRunner,
        *,
        exit_on_abort: bool,
    ) -> None:
        tokens_lock = threading.Lock()
        active_tokens: dict[int, _CancelToken] = {}
        pool = _DaemonWorkerPool(max_workers=MULTIPLEX_WORKERS)

        def cancel_all_active() -> None:
            with tokens_lock:
                tokens = list(active_tokens.values())
            for tok in tokens:
                tok.cancel()
            state.rate_controller.mark_shutdown()

        def run_worker(
            req_id: int, op_name: str, req: dict[str, object], token: _CancelToken, queued_proxy: str
        ) -> None:
            try:
                ctx = state.context(
                    req_id,
                    functools.partial(channel.write_intermediate, req_id),
                    req=req,
                    cancel_token=token,
                )
                self._execute_handler(ctx, req, channel, async_runner, queued_proxy=queued_proxy)
            finally:
                if op_name == "download":
                    state.rate_controller.unbind_request(req_id)
                with tokens_lock:
                    active_tokens.pop(req_id, None)

        runtime = _MultiplexRuntime(
            state=state,
            channel=channel,
            tokens_lock=tokens_lock,
            active_tokens=active_tokens,
            cancel_all_active=cancel_all_active,
            submit_worker=lambda rid, op_n, r, tok: pool.submit(
                functools.partial(run_worker, rid, op_n, r, tok, state.rate_controller.proxy)
            ),
        )

        try:
            while True:
                line = inbox.get()
                if line is None:
                    self._handle_multiplex_eof(cancel_all_active, channel, exit_on_abort=exit_on_abort)
                    return
                if not line.strip():
                    continue
                if not self._dispatch_multiplex_line(line, runtime):
                    return
        finally:
            pool.shutdown()

    def _handle_multiplex_eof(
        self,
        cancel_all_active: Callable[[], None],
        channel: _ReplyChannel,
        *,
        exit_on_abort: bool,
    ) -> None:
        watchdog: threading.Timer | None = None
        if exit_on_abort:
            watchdog = threading.Timer(EOF_WATCHDOG_SECONDS, os._exit, args=(1,))
            watchdog.daemon = True
            watchdog.start()
        cancel_all_active()
        self._invoke_shutdown_hook()
        channel.close()
        if watchdog is not None:
            watchdog.cancel()
        if exit_on_abort:
            os._exit(1)

    def _dispatch_multiplex_line(self, line: str, runtime: _MultiplexRuntime) -> bool:
        raw: object = json.loads(line)
        if not isinstance(raw, dict):
            runtime.channel.write_untracked({"id": 0, "error": {"kind": "other", "message": "请求须为 JSON 对象"}})
            return True
        req = cast("dict[str, object]", raw)
        req_id = _extract_id(req)
        op_name = str(req.get("op") or "")

        if op_name == "cancel":
            target_id = _extract_id({"id": req.get("target_id", 0)})
            with runtime.tokens_lock:
                target_tok = runtime.active_tokens.get(target_id)
            if target_tok is not None:
                target_tok.cancel()
                runtime.state.rate_controller.notify_wake()
            runtime.channel.write_terminal(req_id, {"id": req_id, "ok": {"cancelled": True}})
            return True

        if op_name == "control":
            self._handle_control_frame(req_id, req, runtime.state, runtime.channel)
            return True

        if op_name == "shutdown":
            runtime.cancel_all_active()
            self._invoke_shutdown_hook()
            runtime.channel.write_terminal(req_id, {"id": req_id, "ok": {}})
            runtime.channel.close()
            return False

        token = _CancelToken()
        with runtime.tokens_lock:
            runtime.active_tokens[req_id] = token
        if op_name == "download":
            runtime.state.rate_controller.bind_request(req_id, _opt_int(req.get("speed_limit")))
        runtime.submit_worker(req_id, op_name, req, token)
        return True

    def _handle_control_frame(
        self,
        req_id: int,
        req: Mapping[str, object],
        state: _SessionState,
        channel: _ReplyChannel,
    ) -> None:
        update = state.rate_controller.apply_control(req)
        if self._control_hook is not None:
            try:
                self._control_hook(update)
            except PluginError as failure:
                channel.write_terminal(req_id, {"id": req_id, "error": failure.to_wire()})
                return
            except Exception as err:
                channel.write_terminal(
                    req_id,
                    {"id": req_id, "error": {"kind": "other", "message": clean_str(str(err))}},
                )
                return
        channel.write_terminal(req_id, {"id": req_id, "ok": {}})

    def _invoke_shutdown_hook(self) -> None:
        if self._shutdown_hook is not None:
            with contextlib.suppress(Exception):
                self._shutdown_hook()

    def _validate_hello_request(self, req: Mapping[str, object]) -> tuple[dict[str, int], str | None]:
        if req.get("op") != "hello":
            return {}, "首条消息须为 hello"
        if req.get("protocol") != self.protocol:
            return {}, f"不支持的协议版本：{req.get('protocol')!r}"
        if self.protocol >= PROTOCOL_V2 and self.ui_version is not None:
            host_ui_versions = [
                int(v) for v in as_list(req.get("ui_versions")) if isinstance(v, int) and not isinstance(v, bool)
            ]
            if self.ui_version not in host_ui_versions:
                return {}, f"宿主不支持界面版本 {self.ui_version}"
        if self.protocol >= PROTOCOL_V3:
            negotiated, err_msg = _negotiate_contracts(self.contracts, req)
            if err_msg is not None or negotiated is None:
                return {}, err_msg or "契约版本协商失败"
            return negotiated, None
        return {}, None

    def _handle_hello(
        self,
        req_id: int,
        req: Mapping[str, object],
        channel: _ReplyChannel,
    ) -> _SessionState | None:
        negotiated_contracts, err_msg = self._validate_hello_request(req)
        if err_msg is not None:
            channel.write_terminal(req_id, {"id": req_id, "error": {"kind": "other", "message": err_msg}})
            return None

        parsed = _parse_hello_env(req, self.session_mode)
        ctx = parsed.context(req_id, lambda msg: channel.write_intermediate(req_id, msg))
        try:
            pkg_version = self._hello_hook(ctx) if self._hello_hook is not None else None
        except PluginError as failure:
            channel.write_terminal(req_id, {"id": req_id, "error": failure.to_wire()})
            return None
        except Exception as error:
            stack = traceback.format_exc()[-TRACEBACK_TAIL:]
            channel.write_terminal(
                req_id,
                {
                    "id": req_id,
                    "error": {"kind": "other", "message": clean_str(f"{type(error).__name__}：{error}\n{stack}")},
                },
            )
            return None

        ack: JsonObject = {
            "id": self.plugin_id,
            "version": self.version,
            "ops": list(self._handlers.keys()),
        }
        if self.protocol >= PROTOCOL_V2:
            ack["protocol"] = self.protocol
            ack["ui_version"] = self.ui_version
            ack["session"] = parsed.session_mode
        if self.protocol >= PROTOCOL_V3 and negotiated_contracts:
            ack["contracts"] = negotiated_contracts
        if pkg_version is not None:
            ack["package_version"] = pkg_version
        channel.write_terminal(req_id, {"id": req_id, "ok": ack})
        return parsed

    def _execute_handler(
        self,
        ctx: Context,
        req: Mapping[str, object],
        channel: _ReplyChannel,
        async_runner: _AsyncLoopRunner,
        *,
        queued_proxy: str | None = None,
    ) -> None:
        op = str(req.get("op") or "")
        handler = self._handlers.get(op)
        if handler is None:
            channel.write_terminal(
                ctx.req_id,
                {"id": ctx.req_id, "error": {"kind": "unsupported", "message": f"未实现操作：{op}"}},
            )
            return

        def request() -> Mapping[str, object]:
            # 在线程池或事件循环排队期间代理可能变化。未变时保留宿主按目标网址选出的路由。
            if queued_proxy is not None and "proxy" in req and (current := ctx.proxy) != queued_proxy:
                return {**req, "proxy": current}
            return req

        try:
            ctx.check_cancelled()
            if inspect.iscoroutinefunction(handler):
                result = async_runner.run_coroutine(handler, ctx, request)
            else:
                sync_handler = cast("SyncHandler", handler)
                result = sync_handler(ctx, request())
        except PluginError as failure:
            channel.write_terminal(ctx.req_id, {"id": ctx.req_id, "error": failure.to_wire()})
            return
        except (concurrent.futures.CancelledError, asyncio.CancelledError):
            channel.write_terminal(ctx.req_id, {"id": ctx.req_id, "error": CancelledError().to_wire()})
            return
        except Exception as error:
            if ctx.is_cancelled:
                channel.write_terminal(ctx.req_id, {"id": ctx.req_id, "error": CancelledError().to_wire()})
                return
            # 8.5.6：login 异常绝不在错误消息或回溯中输出敏感请求参数值
            if op == "login":
                safe_msg = f"login 处理异常：{type(error).__name__}"
            else:
                stack = traceback.format_exc()[-TRACEBACK_TAIL:]
                safe_msg = clean_str(f"{type(error).__name__}：{error}\n{stack}")
            channel.write_terminal(
                ctx.req_id,
                {"id": ctx.req_id, "error": {"kind": "other", "message": safe_msg}},
            )
            return
        channel.write_terminal(ctx.req_id, {"id": ctx.req_id, "ok": dict(result)})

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
