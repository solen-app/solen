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
    download_items,
    open_generic,
    open_storage,
    open_video,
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
                    "video": {"version": CONTRACT_VERSION_1, "search": True, "browse": False},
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

    return plugin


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
                "contracts": {"claims": [1], "storage": [1], "generic": [1]},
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
        # 冻结但未开放的 video 不影响握手，开放的 claims/storage/generic 协商完成
        assert ok_ack["contracts"] == {"claims": 1, "storage": 1, "generic": 1}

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

        _send(req_w, {"id": 10, "op": "shutdown"})
        assert _recv(rep_r) == {"id": 10, "ok": {}}
        server.join(timeout=3.0)
        assert not server.is_alive()
    finally:
        for stream in (req_w, req_r, rep_w, rep_r):
            stream.close()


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
