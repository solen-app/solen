"""验证 macOS Safari Web Extension (.appex) 锁定清单、Entitlements、安全解包与 Swift 桥接构建。"""

from __future__ import annotations

import json
import plistlib
import subprocess
import sys
import zipfile
from typing import TYPE_CHECKING, Any, cast

import pytest

import macos_safari_appex
import macos_sign

if TYPE_CHECKING:
    from pathlib import Path


def test_lock_and_entitlements_comply_with_developer_id_notarization() -> None:
    lock = macos_safari_appex.load_lock()
    assert lock.repo == "solen-app/extension"
    assert len(lock.commit) == macos_safari_appex.GIT_SHA_HEX_LEN
    assert len(lock.safari_zip_sha256) == macos_safari_appex.SHA256_HEX_LEN

    ent_raw: Any = plistlib.loads(macos_safari_appex.ENTITLEMENTS_PATH.read_bytes())
    assert isinstance(ent_raw, dict)
    ent = cast("dict[str, Any]", ent_raw)
    assert ent.get("com.apple.security.app-sandbox") is True
    assert ent.get("com.apple.security.network.client") is True
    readonly_paths = ent.get("com.apple.security.temporary-exception.files.home-relative-path.read-only")
    assert readonly_paths == ["/Library/Application Support/solen/browser-bridge.json"]
    for forbidden in macos_sign.FORBIDDEN_APPEX_ENTITLEMENTS:
        assert forbidden not in ent

    done = subprocess.run(
        [sys.executable, "-I", str(macos_safari_appex.ROOT / "scripts" / "macos_safari_appex.py"), "verify-lock"],
        capture_output=True,
        text=True,
        check=True,
    )
    verified = json.loads(done.stdout)
    assert verified["commit"] == lock.commit
    assert verified["safari_zip_sha256"] == lock.safari_zip_sha256


def test_build_appex_info_plist_contains_safari_extension_point() -> None:
    raw = macos_safari_appex.build_appex_info_plist(short_version="0.7.10", bundle_version="0.7.10", min_macos="11.0")
    plist: Any = plistlib.loads(raw)
    assert plist["CFBundleIdentifier"] == macos_safari_appex.APPEX_BUNDLE_ID
    assert plist["CFBundleExecutable"] == macos_safari_appex.APPEX_EXECUTABLE
    assert plist["CFBundlePackageType"] == "XPC!"
    assert plist["CFBundleShortVersionString"] == "0.7.10"
    assert plist["LSMinimumSystemVersion"] == "11.0"
    assert plist["NSExtension"] == {
        "NSExtensionPointIdentifier": "com.apple.Safari.web-extension",
        "NSExtensionPrincipalClass": macos_safari_appex.APPEX_PRINCIPAL_CLASS,
    }


def test_extract_safari_resources_rejects_traversal_and_symlinks(tmp_path: Path) -> None:
    traversal_zip = tmp_path / "traversal.zip"
    with zipfile.ZipFile(traversal_zip, "w") as zf:
        zf.writestr("../escape.txt", "bad")
    with pytest.raises(ValueError, match="非法条目路径"):
        macos_safari_appex.extract_safari_resources(traversal_zip, tmp_path / "out1")

    symlink_zip = tmp_path / "symlink.zip"
    with zipfile.ZipFile(symlink_zip, "w") as zf:
        info = zipfile.ZipInfo("evil-link")
        info.external_attr = (0o120777) << 16
        zf.writestr(info, "/etc/passwd")
    with pytest.raises(ValueError, match="符号链接"):
        macos_safari_appex.extract_safari_resources(symlink_zip, tmp_path / "out2")


def test_resolve_safari_zip_rejects_sha256_mismatch(tmp_path: Path) -> None:
    fake_zip = tmp_path / "fake.zip"
    with zipfile.ZipFile(fake_zip, "w") as zf:
        zf.writestr("manifest.json", json.dumps({"manifest_version": 3}))
    lock = macos_safari_appex.load_lock()
    with pytest.raises(ValueError, match="SHA-256 校验失败"):
        macos_safari_appex.resolve_safari_zip(lock, cache_dir=tmp_path / "cache", safari_zip=fake_zip)


def test_resolve_safari_zip_never_executes_remote_scripts(tmp_path: Path) -> None:
    # 在模拟扩展仓中放置会写入标记的脚本，验证打包只读取 src/ 静态文件且绝不执行归档内任何代码
    fake_repo = tmp_path / "fake-ext-repo"
    marker = tmp_path / "executed.marker"
    (fake_repo / "scripts").mkdir(parents=True)
    (fake_repo / "scripts" / "browser_ext.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('pwned', encoding='utf-8')\n",
        encoding="utf-8",
    )
    (fake_repo / "src").mkdir(parents=True)
    (fake_repo / "src" / "manifest.safari.json").write_text(
        json.dumps({"manifest_version": 3, "name": "Solen", "version": "1.0.3"}) + "\n",
        encoding="utf-8",
    )
    (fake_repo / "src" / "background.js").write_text("console.log('ok');\n", encoding="utf-8")

    expected_zip = macos_safari_appex.resolve_safari_zip(
        macos_safari_appex.ExtensionLock(
            repo="solen-app/extension",
            version="1.0.3",
            commit="0" * macos_safari_appex.GIT_SHA_HEX_LEN,
            safari_zip_sha256=macos_safari_appex.sha256_file(
                macos_safari_appex.build_safari_zip_from_repo(fake_repo, tmp_path / "pre")
            ),
        ),
        cache_dir=tmp_path / "cache",
        extension_dir=fake_repo,
    )
    assert expected_zip.is_file()
    assert not marker.exists()
