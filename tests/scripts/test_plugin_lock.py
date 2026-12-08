"""solen_plugin 跨平台依赖锁定文件生成与核对测试（本地 PEP 691 HTTP 服务与真实离线 pip 安装）。"""

from __future__ import annotations

import hashlib
import http.server
import io
import json
import subprocess
import sys
import threading
import zipfile
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

import solen_plugin

if TYPE_CHECKING:
    from collections.abc import Iterator

SOLEN_PLUGIN_SCRIPT = Path(solen_plugin.__file__).resolve()


def build_wheel_bytes(
    dist_name: str,
    version: str,
    tag: str,
    requires_dist: list[str] | None = None,
    module_code: str = "VALUE = 42\n",
) -> tuple[str, bytes, str, bytes, str]:
    """构造标准 `.whl` 压缩包与对应的 `METADATA` 字节及 SHA-256。"""
    norm_dist = dist_name.replace("-", "_")
    wheel_filename = f"{norm_dist}-{version}-{tag}.whl"
    dist_info = f"{norm_dist}-{version}.dist-info"
    meta_lines = [
        "Metadata-Version: 2.1",
        f"Name: {dist_name}",
        f"Version: {version}",
        "Requires-Python: >=3.11",
    ]
    meta_lines.extend(f"Requires-Dist: {req}" for req in requires_dist or [])
    metadata_bytes = ("\n".join(meta_lines) + "\n\n").encode("utf-8")
    metadata_sha = hashlib.sha256(metadata_bytes).hexdigest()

    parts = tag.split("-")
    wheel_meta = (
        "Wheel-Version: 1.0\n"
        "Generator: solen-test\n"
        f"Root-Is-Purelib: {'true' if parts[-1] == 'any' else 'false'}\n"
        f"Tag: {tag}\n"
    ).encode()

    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        mod_path = f"{norm_dist}/__init__.py"
        zf.writestr(mod_path, module_code.encode("utf-8"))
        zf.writestr(f"{dist_info}/METADATA", metadata_bytes)
        zf.writestr(f"{dist_info}/WHEEL", wheel_meta)
        record = f"{mod_path},,\n{dist_info}/METADATA,,\n{dist_info}/WHEEL,,\n{dist_info}/RECORD,,\n"
        zf.writestr(f"{dist_info}/RECORD", record.encode("utf-8"))

    whl_bytes = buf.getvalue()
    whl_sha = hashlib.sha256(whl_bytes).hexdigest()
    return wheel_filename, whl_bytes, whl_sha, metadata_bytes, metadata_sha


@dataclass
class FakePypi:
    """本地 PEP 691 Simple JSON 索引与文件服务器。"""

    root: Path
    base_url: str = ""
    projects: dict[str, list[dict[str, object]]] = field(default_factory=dict)

    def publish(
        self,
        name: str,
        version: str,
        tag: str = "py3-none-any",
        *,
        options: tuple[list[str] | None, str, bool] = (None, "2026-12-01T00:00:00Z", True),
    ) -> str:
        """发布一个 wheel 到本地索引，返回其 SHA-256。"""
        requires_dist, upload_time, core_metadata = options
        canon = name.lower().replace("_", "-")
        filename, whl_bytes, whl_sha, meta_bytes, meta_sha = build_wheel_bytes(
            name,
            version,
            tag,
            requires_dist=requires_dist,
        )
        files_dir = self.root / "packages"
        files_dir.mkdir(parents=True, exist_ok=True)
        (files_dir / filename).write_bytes(whl_bytes)
        if core_metadata:
            (files_dir / f"{filename}.metadata").write_bytes(meta_bytes)

        entry: dict[str, object] = {
            "filename": filename,
            "url": f"{self.base_url}/packages/{filename}",
            "size": len(whl_bytes),
            "hashes": {"sha256": whl_sha},
            "requires-python": ">=3.11",
            "upload-time": upload_time,
            "yanked": False,
        }
        if core_metadata:
            entry["core-metadata"] = {"sha256": meta_sha}
        self.projects.setdefault(canon, []).append(entry)
        self._flush_index(canon)
        return whl_sha

    def _flush_index(self, canon: str) -> None:
        simple_dir = self.root / "simple" / canon
        simple_dir.mkdir(parents=True, exist_ok=True)
        doc = {
            "meta": {"api-version": "1.1"},
            "name": canon,
            "files": self.projects[canon],
        }
        (simple_dir / "index.html").write_text(json.dumps(doc), encoding="utf-8")


@pytest.fixture
def fake_pypi(tmp_path: Path) -> Iterator[FakePypi]:
    root = tmp_path / "pypi"
    root.mkdir()
    handler = partial(http.server.SimpleHTTPRequestHandler, directory=str(root))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    pypi = FakePypi(root=root, base_url=f"http://127.0.0.1:{server.server_address[1]}")
    yield pypi
    server.shutdown()
    server.server_close()


def test_cross_platform_lock_and_verify_with_extras_markers_and_prereleases(
    fake_pypi: FakePypi,
    tmp_path: Path,
) -> None:
    # 通用纯 Python 包（走 zip 回退读取 METADATA 也一并覆盖）
    fake_pypi.publish("common-util", "1.0.0", "py3-none-any", options=(None, "2026-12-01T00:00:00Z", False))
    # 仅 Linux 条件依赖
    fake_pypi.publish("linux-ring", "2.1.0", "py3-none-any")
    # 三平台各自的原生 C 扩展 wheel（ABI3 以便当前解释器也能离线 pip 安装）
    for plat_tag in ("cp38-abi3-macosx_11_0_arm64", "cp38-abi3-manylinux2014_x86_64", "cp38-abi3-win_amd64"):
        fake_pypi.publish("fast-codec", "0.5.0", plat_tag)

    # 主包：含 extra、同日早于正式版上传的旧 .dev0（应被正式版压过），以及更新后的次日 .dev0
    reqs = [
        "common-util>=1.0",
        "fast-codec==0.5.0; extra == 'accel'",
    ]
    fake_pypi.publish(
        "demo-extractor",
        "2026.12.6.3813.dev0",
        options=(reqs, "2026-12-06T00:43:00Z", True),
    )
    fake_pypi.publish(
        "demo-extractor",
        "2026.12.6",
        options=(reqs, "2026-12-06T01:09:00Z", True),
    )

    plugin_dir = tmp_path / "demo-plugin"
    plugin_dir.mkdir()
    manifest = {
        "protocol": 1,
        "id": "demo",
        "name": "Demo",
        "version": "1.0.0",
        "entry": "main.py",
        "ops": ["resolve"],
        "requires": [
            "demo-extractor[accel]",
            "linux-ring>=2.0; sys_platform == 'linux'",
        ],
        "channels": {
            "stable": {"prerelease": False},
            "nightly": {"prerelease": True},
        },
        "follow": "demo-extractor",
    }
    (plugin_dir / "plugin.json").write_text(json.dumps(manifest), encoding="utf-8")
    (plugin_dir / "main.py").write_text("pass\n", encoding="utf-8")

    simple_url = f"{fake_pypi.base_url}/simple"
    files_prefix = f"{fake_pypi.base_url}/packages/"

    # 1. 同日早于 2026.12.6 正式版的 2026.12.6.3813.dev0 在 nightly 渠道下自动归位正式版 2026.12.6
    lock_cmd = [
        sys.executable,
        str(SOLEN_PLUGIN_SCRIPT),
        "lock",
        str(plugin_dir),
        "--simple-url",
        simple_url,
        "--json",
    ]
    completed = subprocess.run(lock_cmd, capture_output=True, text=True, check=True)
    summary = json.loads(completed.stdout)
    assert summary["channels"]["stable"]["follow_version"] == "2026.12.6"
    assert summary["channels"]["nightly"]["follow_version"] == "2026.12.6"

    # 2. 次日发布新的 nightly 2026.12.7.100.dev0 后，stable 保持 2026.12.6，nightly 升到 2026.12.7.100.dev0
    fake_pypi.publish(
        "demo-extractor",
        "2026.12.7.100.dev0",
        options=(reqs, "2026-12-07T01:00:00Z", True),
    )
    completed2 = subprocess.run(lock_cmd, capture_output=True, text=True, check=True)
    summary2 = json.loads(completed2.stdout)
    assert summary2["channels"]["stable"]["follow_version"] == "2026.12.6"
    assert summary2["channels"]["nightly"]["follow_version"] == "2026.12.7.100.dev0"

    stable_lock = json.loads((plugin_dir / "locks/stable.json").read_text(encoding="utf-8"))
    any_names = [item["name"] for item in stable_lock["any"]]
    assert any_names == ["common-util", "demo-extractor"]
    assert [item["name"] for item in stable_lock["aarch64-apple-darwin"]] == ["fast-codec"]
    assert [item["name"] for item in stable_lock["x86_64-pc-windows-msvc"]] == ["fast-codec"]
    assert [item["name"] for item in stable_lock["x86_64-unknown-linux-gnu"]] == ["fast-codec", "linux-ring"]

    # 3. verify-lock 核对全部三平台闭合性，并在当前平台执行真实离线 pip install --no-index --no-deps
    install_dir = tmp_path / "installed-site"
    verify_cmd = [
        sys.executable,
        str(SOLEN_PLUGIN_SCRIPT),
        "verify-lock",
        str(plugin_dir),
        "--channel",
        "stable",
        "--simple-url",
        simple_url,
        "--allowed-files-prefix",
        files_prefix,
        "--install-dir",
        str(install_dir),
    ]
    subprocess.run(verify_cmd, capture_output=True, text=True, check=True)
    assert (install_dir / "demo_extractor/__init__.py").is_file()
    assert (install_dir / "common_util/__init__.py").is_file()
    assert (install_dir / "fast_codec/__init__.py").is_file()

    # 4. 篡改 SHA-256、篡改来源 URL、或删掉 Linux 条件依赖均被 verify-lock 拒绝
    bad_sha = json.loads(json.dumps(stable_lock))
    bad_sha["any"][0]["sha256"] = "0" * 64
    with pytest.raises(solen_plugin.LockError, match="不一致"):
        solen_plugin.verify_lock_data(
            manifest,
            bad_sha,
            solen_plugin.VerifyConfig(simple_url=simple_url, allowed_files_prefix=files_prefix),
        )

    bad_url = json.loads(json.dumps(stable_lock))
    bad_url["any"][0]["url"] = "https://evil.example.com/packages/common_util-1.0.0-py3-none-any.whl"
    with pytest.raises(solen_plugin.LockError, match="非官方下载地址"):
        solen_plugin.verify_lock_data(
            manifest,
            bad_url,
            solen_plugin.VerifyConfig(simple_url=simple_url, allowed_files_prefix=files_prefix),
        )

    missing_linux_dep = json.loads(json.dumps(stable_lock))
    missing_linux_dep["x86_64-unknown-linux-gnu"] = [
        w for w in missing_linux_dep["x86_64-unknown-linux-gnu"] if w["name"] != "linux-ring"
    ]
    with pytest.raises(solen_plugin.LockError, match="linux-ring"):
        solen_plugin.verify_lock_data(
            manifest,
            missing_linux_dep,
            solen_plugin.VerifyConfig(simple_url=simple_url, allowed_files_prefix=files_prefix),
        )
