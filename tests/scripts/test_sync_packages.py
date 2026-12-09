"""验证三家包管理器清单生成脚本（Homebrew Tap、Scoop Bucket、WinGet）。"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

import sync_packages as sp

if TYPE_CHECKING:
    from pathlib import Path

SAMPLE_SUMS = """\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  Solen_0.6.1_aarch64.dmg
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  solen_0.6.1_x64-setup.exe
cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc  solen_0.6.1_x64.zip
dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd  solen_0.6.1_amd64.deb
"""


def test_parse_sha256sums_validates_all_four_assets() -> None:
    hashes = sp.parse_sha256sums(SAMPLE_SUMS, "0.6.1")
    assert hashes.version == "0.6.1"
    assert hashes.macos_dmg == "a" * 64
    assert hashes.windows_setup == "b" * 64
    assert hashes.windows_zip == "c" * 64
    assert hashes.linux_deb == "d" * 64


def test_parse_sha256sums_rejects_missing_or_malformed() -> None:
    with pytest.raises(SystemExit, match="缺少预期产物"):
        sp.parse_sha256sums(SAMPLE_SUMS.splitlines()[0] + "\n", "0.6.1")
    with pytest.raises(SystemExit, match="摘要格式不合法"):
        sp.parse_sha256sums("not-a-hash  Solen_0.6.1_aarch64.dmg\n", "0.6.1")
    with pytest.raises(SystemExit, match="版本号格式不合法"):
        sp.parse_sha256sums(SAMPLE_SUMS, "v0.6.1")


def test_write_all_renders_valid_homebrew_scoop_and_winget_files(tmp_path: Path) -> None:
    sums_path = tmp_path / "SHA256SUMS"
    sums_path.write_text(SAMPLE_SUMS, encoding="utf-8")
    out_dir = tmp_path / "out"

    assert sp.main(["render", "--version", "0.6.1", "--sums", str(sums_path), "--out", str(out_dir)]) == 0

    cask = (out_dir / "homebrew" / "Casks" / "solen.rb").read_text(encoding="utf-8")
    assert 'version "0.6.1"' in cask
    assert f'sha256 "{"a" * 64}"' in cask
    assert "auto_updates true" in cask
    assert "depends_on arch: :arm64" in cask

    scoop = json.loads((out_dir / "scoop" / "bucket" / "solen.json").read_text(encoding="utf-8"))
    assert scoop["version"] == "0.6.1"
    assert scoop["architecture"]["64bit"]["url"].endswith("/v0.6.1/solen_0.6.1_x64.zip")
    assert scoop["architecture"]["64bit"]["hash"] == "c" * 64
    assert scoop["persist"] == "data"
    assert any(".solen-managed-by" in line and "scoop" in line for line in scoop["post_install"])

    winget_dir = out_dir / "winget" / "manifests" / "s" / "Solen" / "Solen" / "0.6.1"
    installer_yaml = (winget_dir / "Solen.Solen.installer.yaml").read_text(encoding="utf-8")
    assert "InstallerType: inno" in installer_yaml
    assert "ProductCode: io.github.solen-app.solen_is1" in installer_yaml
    assert f"InstallerSha256: {'B' * 64}" in installer_yaml
    assert "VCRedist" not in installer_yaml, "0.6.1 起随带 App-Local MSVC 运行库 DLL，不再挂外部 VCRedist 依赖"
    assert (winget_dir / "Solen.Solen.yaml").is_file()
    assert (winget_dir / "Solen.Solen.locale.en-US.yaml").is_file()
    assert (winget_dir / "Solen.Solen.locale.zh-CN.yaml").is_file()
