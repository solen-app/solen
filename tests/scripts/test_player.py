"""验证 scripts/player.py 的目标配置、裁剪逻辑与就绪检查。"""

from __future__ import annotations

import io
import tarfile
import zipfile
from typing import TYPE_CHECKING

import pytest

import player

if TYPE_CHECKING:
    from pathlib import Path


SHA256_HEX_LEN = 64
DYLIB_MODE = 0o755


def test_targets_cover_all_release_triples_with_valid_hashes() -> None:
    expected = {
        "aarch64-apple-darwin",
        "aarch64-pc-windows-msvc",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
    }
    assert set(player.TARGETS) == expected
    for triple, target in player.TARGETS.items():
        if target.mode == "bundled":
            assert target.asset is not None
            assert target.executable is not None
            assert target.sha256 is not None
            assert len(target.sha256) == SHA256_HEX_LEN, f"{triple} 的 SHA-256 长度应为 {SHA256_HEX_LEN}"
            assert all(c in "0123456789abcdef" for c in target.sha256)
        else:
            assert target.mode == "system"
            assert target.asset is None


def test_extract_windows_keeps_only_runtime_files(tmp_path: Path) -> None:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("mpv.exe", b"MZ-mpv")
        zf.writestr("vulkan-1.dll", b"MZ-vk")
        zf.writestr("mpv-register.bat", b"rem reg")
        zf.writestr("mpv-unregister.bat", b"rem unreg")
        zf.writestr("mpv.com", b"MZ-com")

    dest = tmp_path / "win"
    player.extract_windows(buf.getvalue(), dest)
    kept = sorted(p.name for p in dest.rglob("*") if p.is_file())
    assert kept == ["mpv.exe", "vulkan-1.dll"]


def test_extract_windows_fails_when_required_file_missing(tmp_path: Path) -> None:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr("mpv.exe", b"MZ-mpv")
    with pytest.raises(RuntimeError, match=r"vulkan-1\.dll"):
        player.extract_windows(buf.getvalue(), tmp_path / "win_bad")


def test_extract_macos_strips_app_chrome_and_keeps_runtime(tmp_path: Path) -> None:
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w:gz") as tar:
        files = {
            "mpv.app/Contents/MacOS/mpv": (b"macho-mpv", 0o755),
            "mpv.app/Contents/MacOS/.gitkeep": (b"", 0o644),
            "mpv.app/Contents/MacOS/lib/libass.9.dylib": (b"dylib-ass", 0o755),
            "mpv.app/Contents/Frameworks/libMoltenVK.dylib": (b"dylib-mvk", 0o444),
            "mpv.app/Contents/Resources/vulkan/icd.d/MoltenVK_icd.json": (b"{}", 0o644),
            "mpv.app/Contents/Resources/icon.icns": (b"icns", 0o644),
            "mpv.app/Contents/Resources/Assets.car": (b"car", 0o644),
            "mpv.app/Contents/Info.plist": (b"<plist/>", 0o644),
            "mpv.app/Contents/_CodeSignature/CodeResources": (b"<sig/>", 0o644),
        }
        for name, (data, mode) in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = mode
            tar.addfile(info, io.BytesIO(data))

    zip_buf = io.BytesIO()
    with zipfile.ZipFile(zip_buf, "w") as zf:
        zf.writestr("mpv.tar.gz", tar_buf.getvalue())

    dest = tmp_path / "mac"
    player.extract_macos(zip_buf.getvalue(), dest)
    kept = sorted(p.relative_to(dest).as_posix() for p in dest.rglob("*") if p.is_file())
    assert kept == [
        "Frameworks/libMoltenVK.dylib",
        "MacOS/lib/libass.9.dylib",
        "MacOS/mpv",
        "Resources/vulkan/icd.d/MoltenVK_icd.json",
    ]
    # 原本只读的 libMoltenVK.dylib 提取后必须具备用户可写位，防止 codesign 重签报 PermissionError
    molten_mode = (dest / "Frameworks/libMoltenVK.dylib").stat().st_mode & 0o777
    assert molten_mode == DYLIB_MODE
    assert (dest / "MacOS/lib/libass.9.dylib").stat().st_mode & 0o200 != 0
