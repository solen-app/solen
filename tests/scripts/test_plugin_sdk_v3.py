"""`solen_plugin.py` 协议第 3 版（`provides` 契约协商、装饰器与强类型辅助函数）单元测试。"""

from __future__ import annotations

import json
import os
import threading
from typing import IO, TYPE_CHECKING, TextIO, cast

import solen_plugin
from solen_plugin import (
    CONTRACT_VERSION_1,
    PROTOCOL_V3,
    GenericPage,
    Plugin,
    StorageEntry,
    StorageRoot,
    TorrentItem,
    VideoCategory,
    VideoDetail,
    VideoWork,
    download_items,
    open_generic,
    open_storage,
    open_video,
    validate_instance_failed,
    validate_instance_ok,
    video_resolve_result,
)

if TYPE_CHECKING:
    from collections.abc import Mapping
    from pathlib import Path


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


def _build_v3_plugin(tmp_path: Path) -> Plugin:
    manifest_path = tmp_path / "plugin.json"
    manifest_path.write_text(
        json.dumps(
            {
                "protocol": PROTOCOL_V3,
                "min_solen_version": "0.7.12",
                "id": "demo-v3",
                "name": "Demo V3",
                "version": "1.0.0",
                "entry": "main.py",
                "ops": [
                    "claims.resolve_url",
                    "storage.roots",
                    "storage.list",
                    "storage.resolve",
                    "generic.search",
                    "generic.list",
                    "video.categories",
                    "video.search",
                    "video.browse",
                    "video.detail",
                    "video.resolve",
                    "video.validate_instance",
                    "torrent.search",
                    "torrent.files",
                    "torrent.validate_instance",
                ],
                "runtimes": ["python"],
                "session": {"mode": "multiplex", "scope": "plugin"},
                "provides": {
                    "claims": {"hosts": ["files.example.org"]},
                    "storage": {"version": CONTRACT_VERSION_1, "accounts": False},
                    "generic": {
                        "version": CONTRACT_VERSION_1,
                        "search": {"filters": []},
                        "lists": [{"id": "featured", "title": "精选"}],
                    },
                    "video": {
                        "version": CONTRACT_VERSION_1,
                        "search": True,
                        "browse": True,
                        "instances": {"import": "lines", "fields": [{"type": "text", "key": "api", "label": "API"}]},
                    },
                    "torrent": {
                        "version": CONTRACT_VERSION_1,
                        "search": True,
                        "files": True,
                        "instances": {"import": "lines", "fields": [{"type": "text", "key": "api", "label": "API"}]},
                    },
                },
            }
        ),
        encoding="utf-8",
    )
    plugin = Plugin.from_manifest(manifest_path)

    @plugin.on_resolve_url
    def resolve_url(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        url = str(req.get("url") or "")
        if url.endswith("/dir"):
            return open_storage("drive", "/dir")
        if url.endswith("/repo"):
            return open_generic("org/repo")
        if url.endswith("/work"):
            return open_video("w-1", instance="main")
        return download_items([{"url": "https://cdn.example.org/file.bin", "title": "file.bin", "size": 100}])

    @plugin.on_storage_roots
    def storage_roots(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        roots: list[StorageRoot] = [{"id": "drive", "name": "共享盘", "kind": "folder"}]
        return {"roots": roots}

    @plugin.on_storage_list
    def storage_list(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        entries: list[StorageEntry] = [{"name": "readme.txt", "path": "/readme.txt", "dir": False, "size": 12}]
        return {"entries": entries}

    @plugin.on_storage_resolve
    def storage_resolve(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        return {"url": "https://cdn.example.org/readme.txt", "headers": {"X-Test": "1"}}

    @plugin.on_generic_search
    def generic_search(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        page: GenericPage = {
            "title": f"搜索：{req.get('q')}",
            "view": "rows",
            "sections": [],
        }
        return page

    @plugin.on_generic_list
    def generic_list(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        page: GenericPage = {
            "title": f"列表：{req.get('target')}",
            "view": "chips",
            "sections": [
                {
                    "items": [
                        {
                            "id": "a1",
                            "title": "短标题",
                            "open": {"kind": "download", "url": "https://cdn.example.org/a1.zip"},
                        }
                    ]
                }
            ],
        }
        return page

    _attach_video_handlers(plugin)
    _attach_torrent_handlers(plugin)
    return plugin


def _attach_video_handlers(plugin: Plugin) -> None:
    @plugin.on_video_categories
    def video_categories(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        cats: list[VideoCategory] = [{"id": "movie", "label": "电影", "kind": "movie"}]
        return {"categories": cats}

    @plugin.on_video_search
    def video_search(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        works: list[VideoWork] = [{"id": "w-1", "title": f"搜索:{req.get('q')}", "kind": "movie"}]
        return {"works": works}

    @plugin.on_video_browse
    def video_browse(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        works: list[VideoWork] = [{"id": "w-1", "title": "星际信标", "kind": "series", "year": 2026}]
        return {"works": works}

    @plugin.on_video_detail
    def video_detail(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        detail: VideoDetail = {
            "work": {"id": str(req.get("work_id") or "w-1"), "title": "星际信标", "kind": "series"},
            "lines": [{"id": "l1", "name": "主线", "format": "m3u8", "episodes": [{"id": "e1", "name": "E01"}]}],
        }
        return detail

    @plugin.on_video_resolve
    def video_resolve(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        return video_resolve_result(
            "https://cdn.example.org/e1.m3u8",
            "hls",
            headers={"Referer": "https://cdn.example.org/"},
        )

    @plugin.on_video_validate_instance
    def video_validate(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        fields = solen_plugin.as_mapping(req.get("fields")) or {}
        if str(fields.get("api") or "").startswith("https://"):
            return validate_instance_ok("家庭影视源")
        return validate_instance_failed("地址须以 https:// 开头")


def _attach_torrent_handlers(plugin: Plugin) -> None:
    @plugin.on_torrent_search
    def torrent_search(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        items: list[TorrentItem] = [
            {
                "name": "Sintel.2010.4K.Remux.mkv",
                "infohash": "a" * 40,
                "size": 4096,
                "seeders": 120,
                "leechers": 5,
            }
        ]
        return {"torrents": items}

    @plugin.on_torrent_files
    def torrent_files(_ctx: solen_plugin.Context, _req: Mapping[str, object]) -> Mapping[str, object]:
        return {"files": [{"path": "Sintel/Sintel.mkv", "size": 4096}]}

    @plugin.on_torrent_validate_instance
    def torrent_validate(_ctx: solen_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        fields = solen_plugin.as_mapping(req.get("fields")) or {}
        if str(fields.get("api") or "").startswith("https://"):
            return validate_instance_ok("Torznab 节点")
        return validate_instance_failed("无效接口")


def test_v3_contract_negotiation_and_rpc_decorators(tmp_path: Path) -> None:
    plugin = _build_v3_plugin(tmp_path)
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
                "protocol": PROTOCOL_V3,
                "ui_versions": [1, 2],
                "contracts": {"claims": [1], "video": [1], "torrent": [1], "storage": [1], "generic": [1]},
                "session": {"mode": "multiplex", "scope": "plugin", "role": "worker", "account_id": None},
                "data_dir": str(tmp_path / "data"),
                "cache_dir": str(tmp_path / "cache"),
                "settings": {},
                "proxy": "",
                "speed_limit": None,
            },
        )
        ok_ack = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
        assert ok_ack is not None
        assert ok_ack["protocol"] == PROTOCOL_V3
        assert ok_ack["contracts"] == {"claims": 1, "video": 1, "torrent": 1, "storage": 1, "generic": 1}

        _send(req_w, {"id": 1, "op": "claims.resolve_url", "url": "https://files.example.org/dir"})
        assert _recv(rep_r)["ok"] == {"open": {"storage": {"root": "drive", "path": "/dir"}}}

        _send(req_w, {"id": 2, "op": "claims.resolve_url", "url": "https://files.example.org/repo"})
        assert _recv(rep_r)["ok"] == {"open": {"generic": {"target": "org/repo"}}}

        _send(req_w, {"id": 3, "op": "claims.resolve_url", "url": "https://files.example.org/work"})
        assert _recv(rep_r)["ok"] == {"open": {"video": {"work_id": "w-1", "instance": "main"}}}

        _send(req_w, {"id": 4, "op": "claims.resolve_url", "url": "https://files.example.org/file"})
        dl_ok = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
        assert dl_ok is not None
        assert len(solen_plugin.as_list(dl_ok.get("download"))) == 1

        _send(req_w, {"id": 5, "op": "storage.roots", "account": None})
        assert _recv(rep_r)["ok"] == {"roots": [{"id": "drive", "name": "共享盘", "kind": "folder"}]}

        _send(req_w, {"id": 6, "op": "storage.list", "root": "drive", "path": "/"})
        assert _recv(rep_r)["ok"] == {
            "entries": [{"name": "readme.txt", "path": "/readme.txt", "dir": False, "size": 12}]
        }

        _send(req_w, {"id": 7, "op": "storage.resolve", "root": "drive", "path": "/readme.txt"})
        assert _recv(rep_r)["ok"] == {"url": "https://cdn.example.org/readme.txt", "headers": {"X-Test": "1"}}

        _send(req_w, {"id": 8, "op": "generic.search", "q": "solen", "filters": {}})
        assert _recv(rep_r)["ok"] == {"title": "搜索：solen", "view": "rows", "sections": []}

        _send(req_w, {"id": 9, "op": "generic.list", "target": "featured"})
        list_ok = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
        assert list_ok is not None
        assert list_ok["title"] == "列表：featured"

        _assert_video_torrent_rpcs(req_w, rep_r)

        _send(req_w, {"id": 10, "op": "shutdown"})
        assert _recv(rep_r) == {"id": 10, "ok": {}}
        server.join(timeout=3.0)
        assert not server.is_alive()
    finally:
        for stream in (req_w, req_r, rep_w, rep_r):
            stream.close()


def _assert_video_torrent_rpcs(req_w: TextIO, rep_r: TextIO) -> None:
    _send(
        req_w,
        {"id": 11, "op": "video.categories", "instance": {"id": "i1", "fields": {"api": "https://vod.example.org"}}},
    )
    assert _recv(rep_r)["ok"] == {"categories": [{"id": "movie", "label": "电影", "kind": "movie"}]}

    _send(req_w, {"id": 12, "op": "video.search", "q": "信标", "instance": {"id": "i1", "fields": {}}})
    assert _recv(rep_r)["ok"] == {"works": [{"id": "w-1", "title": "搜索:信标", "kind": "movie"}]}

    _send(req_w, {"id": 13, "op": "video.browse", "category": "all", "instance": {"id": "i1", "fields": {}}})
    assert _recv(rep_r)["ok"] == {"works": [{"id": "w-1", "title": "星际信标", "kind": "series", "year": 2026}]}

    _send(req_w, {"id": 14, "op": "video.detail", "work_id": "w-1", "instance": {"id": "i1", "fields": {}}})
    det_ok = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
    assert det_ok is not None
    assert len(solen_plugin.as_list(det_ok.get("lines"))) == 1

    _send(req_w, {"id": 15, "op": "video.resolve", "episode_id": "e1", "instance": {"id": "i1", "fields": {}}})
    assert _recv(rep_r)["ok"] == {
        "url": "https://cdn.example.org/e1.m3u8",
        "kind": "hls",
        "headers": {"Referer": "https://cdn.example.org/"},
    }

    _send(req_w, {"id": 16, "op": "video.validate_instance", "fields": {"api": "https://vod.example.org"}})
    assert _recv(rep_r)["ok"] == {"ok": True, "name": "家庭影视源"}

    _send(req_w, {"id": 17, "op": "video.validate_instance", "fields": {"api": "ftp://bad"}})
    assert _recv(rep_r)["ok"] == {"ok": False, "reason": "地址须以 https:// 开头"}

    _send(req_w, {"id": 18, "op": "torrent.search", "q": "Sintel", "instance": {"id": "t1", "fields": {}}})
    bt_ok = solen_plugin.as_mapping(_recv(rep_r).get("ok"))
    assert bt_ok is not None
    assert len(solen_plugin.as_list(bt_ok.get("torrents"))) == 1

    _send(req_w, {"id": 19, "op": "torrent.files", "infohash": "a" * 40, "instance": {"id": "t1", "fields": {}}})
    assert _recv(rep_r)["ok"] == {"files": [{"path": "Sintel/Sintel.mkv", "size": 4096}]}

    _send(req_w, {"id": 20, "op": "torrent.validate_instance", "fields": {"api": "https://bt.example.org"}})
    assert _recv(rep_r)["ok"] == {"ok": True, "name": "Torznab 节点"}


def test_v3_hello_rejects_incompatible_contract_version(tmp_path: Path) -> None:
    plugin = Plugin("bad-ver", "1.0.0", protocol=PROTOCOL_V3).set_contracts({"storage": 2})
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
                "protocol": PROTOCOL_V3,
                "ui_versions": [1, 2],
                "contracts": {"storage": [1]},
                "data_dir": str(tmp_path),
                "cache_dir": str(tmp_path),
                "settings": {},
            },
        )
        err = solen_plugin.as_mapping(_recv(rep_r).get("error"))
        assert err is not None
        assert err["kind"] == "other"
        assert "storage" in str(err["message"])
    finally:
        for stream in (req_w, req_r, rep_w, rep_r):
            stream.close()
        server.join(timeout=3.0)
