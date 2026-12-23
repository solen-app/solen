"""验证 macOS 嵌套 `.appex` 签名顺序、Entitlements 核验与隔离模式（`python -I`）调用兼容性。"""

from __future__ import annotations

import plistlib
import subprocess
import sys
from typing import TYPE_CHECKING

import pytest

import macos_safari_appex
import macos_sign

if TYPE_CHECKING:
    from pathlib import Path

MACHO_HEADER = bytes.fromhex("cffaedfe") + b"\x00" * 12


def _make_fake_app(root: Path) -> tuple[Path, Path, Path, Path]:
    app = root / "Solen.app"
    main_exe = app / "Contents" / "MacOS" / "solen"
    helper_bin = app / "Contents" / "Resources" / "player" / "MacOS" / "mpv"
    appex = app / "Contents" / "PlugIns" / macos_safari_appex.APPEX_NAME
    appex_exe = appex / "Contents" / "MacOS" / macos_safari_appex.APPEX_EXECUTABLE
    appex_helper = appex / "Contents" / "Frameworks" / "libhelper.dylib"

    for path in (main_exe, helper_bin, appex_exe, appex_helper):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(MACHO_HEADER)

    (app / "Contents" / "Info.plist").write_bytes(
        plistlib.dumps({"CFBundleShortVersionString": "0.7.10", "CFBundleVersion": "0.7.10"})
    )
    (appex / "Contents" / "Info.plist").write_bytes(
        macos_safari_appex.build_appex_info_plist(short_version="0.7.10", bundle_version="0.7.10")
    )
    return app, helper_bin, appex, appex_helper


def test_sign_app_bundle_signs_inside_out_with_appex_entitlements(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    app, helper_bin, appex, appex_helper = _make_fake_app(tmp_path)
    recorded: list[tuple[str, ...]] = []

    def fake_run(*args: str, timeout: int = macos_sign.STEP_TIMEOUT) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        recorded.append(args)
        return subprocess.CompletedProcess(args, 0, "", "")

    monkeypatch.setattr(macos_sign, "run", fake_run)
    macos_sign.sign_app_bundle(app, "Developer ID Application: Test", runtime=True)

    targets = [cmd[-1] for cmd in recorded]
    assert targets == [str(helper_bin), str(appex_helper), str(appex), str(app)]

    # 所有 Developer ID 签名均须带 --timestamp 与 --options runtime，且外层绝不使用 --deep
    for cmd in recorded:
        assert "--timestamp" in cmd
        assert "--options" in cmd
        assert "runtime" in cmd
        assert "--deep" not in cmd

    # `.appex` 必须携带专属沙盒 entitlements，外层 `.app` 不携带该 entitlements
    appex_cmd = recorded[2]
    assert "--entitlements" in appex_cmd
    assert str(macos_safari_appex.ENTITLEMENTS_PATH) in appex_cmd
    assert "--entitlements" not in recorded[3]


def test_sign_app_bundle_ad_hoc_omits_timestamp_and_runtime(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    app, _, appex, _ = _make_fake_app(tmp_path)
    recorded: list[tuple[str, ...]] = []

    def fake_run(*args: str, timeout: int = macos_sign.STEP_TIMEOUT) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        recorded.append(args)
        return subprocess.CompletedProcess(args, 0, "", "")

    monkeypatch.setattr(macos_sign, "run", fake_run)
    macos_sign.sign_app_bundle(app, macos_sign.AD_HOC_IDENTITY, runtime=False)

    assert recorded[-2][-1] == str(appex)
    assert "--entitlements" in recorded[-2]
    assert recorded[-1][-1] == str(app)
    for cmd in recorded:
        assert "--timestamp" not in cmd
        assert "--options" not in cmd


def test_check_app_rejects_forbidden_appex_entitlements(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    app, _, _, _ = _make_fake_app(tmp_path)
    bad_entitlements = plistlib.dumps(
        {
            "com.apple.security.app-sandbox": True,
            "com.apple.security.network.client": True,
            "com.apple.security.application-groups": ["TEAM.io.github.solen-app.solen"],
        }
    ).decode("utf-8")

    def fake_run(*args: str, timeout: int = macos_sign.STEP_TIMEOUT) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        if "--entitlements" in args:
            return subprocess.CompletedProcess(args, 0, bad_entitlements, "")
        return subprocess.CompletedProcess(args, 0, "", "")

    def fake_said(*args: str) -> str:
        assert args
        return "flags=0x10000(runtime)"

    monkeypatch.setattr(macos_sign, "run", fake_run)
    monkeypatch.setattr(macos_sign, "said", fake_said)
    with pytest.raises(SystemExit) as exc:
        macos_sign.check_app(app, notarized=False, require_runtime=True)
    assert exc.value.code == 1


def test_macos_sign_cli_imports_cleanly_under_python_isolated_mode(tmp_path: Path) -> None:
    # 未设 CARGO_PACKAGER_FORMAT 时 hook 应安全无操作退出，同时验证 `python -I` 下导入同级模块正常
    done = subprocess.run(
        [sys.executable, "-I", str(macos_safari_appex.ROOT / "scripts" / "macos_sign.py"), "hook", str(tmp_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert done.returncode == 0, done.stderr
