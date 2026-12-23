"""验证 macOS 嵌套 `.appex` 签名顺序、Entitlements 核验与隔离模式（`python -I`）调用兼容性。"""

from __future__ import annotations

import plistlib
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

import macos_safari_appex
import macos_sign

if TYPE_CHECKING:
    from collections.abc import Mapping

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

    # 内置 mpv 必须携带最小 JIT entitlements，`.appex` 必须携带专属沙盒 entitlements，外层 `.app` 不携带它们
    mpv_cmd = recorded[0]
    assert "--entitlements" in mpv_cmd
    assert str(macos_sign.MPV_ENTITLEMENTS_PATH) in mpv_cmd
    appex_cmd = recorded[2]
    assert "--entitlements" in appex_cmd
    assert str(macos_safari_appex.ENTITLEMENTS_PATH) in appex_cmd
    assert "--entitlements" not in recorded[3]


def test_sign_app_bundle_ad_hoc_omits_timestamp_and_runtime(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    app, helper_bin, appex, _ = _make_fake_app(tmp_path)
    recorded: list[tuple[str, ...]] = []

    def fake_run(*args: str, timeout: int = macos_sign.STEP_TIMEOUT) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        recorded.append(args)
        return subprocess.CompletedProcess(args, 0, "", "")

    monkeypatch.setattr(macos_sign, "run", fake_run)
    macos_sign.sign_app_bundle(app, macos_sign.AD_HOC_IDENTITY, runtime=False)

    assert recorded[0][-1] == str(helper_bin)
    assert "--entitlements" in recorded[0]
    assert str(macos_sign.MPV_ENTITLEMENTS_PATH) in recorded[0]
    assert recorded[-2][-1] == str(appex)
    assert "--entitlements" in recorded[-2]
    assert recorded[-1][-1] == str(app)
    for cmd in recorded:
        assert "--timestamp" not in cmd
        assert "--options" not in cmd


def test_check_app_rejects_mpv_missing_jit_entitlements(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    app, helper_bin, _, _ = _make_fake_app(tmp_path)
    good_appex = plistlib.dumps(
        {
            "com.apple.security.app-sandbox": True,
            "com.apple.security.network.client": True,
        }
    ).decode("utf-8")
    bad_mpv = plistlib.dumps({"com.apple.security.cs.allow-jit": True}).decode("utf-8")

    def fake_run(*args: str, timeout: int = macos_sign.STEP_TIMEOUT) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        if "--entitlements" in args:
            return subprocess.CompletedProcess(args, 0, bad_mpv if args[-1] == str(helper_bin) else good_appex, "")
        return subprocess.CompletedProcess(args, 0, "", "")

    def fake_said(*args: str) -> str:
        assert args
        return "flags=0x10000(runtime)"

    monkeypatch.setattr(macos_sign, "run", fake_run)
    monkeypatch.setattr(macos_sign, "said", fake_said)
    with pytest.raises(SystemExit) as exc:
        macos_sign.check_app(app, notarized=False, require_runtime=True)
    assert exc.value.code == 1


def test_check_app_runs_post_sign_mpv_smoke_and_fails_if_lua_not_executed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    app, helper_bin, _, _ = _make_fake_app(tmp_path)
    good_appex = plistlib.dumps(
        {
            "com.apple.security.app-sandbox": True,
            "com.apple.security.network.client": True,
        }
    ).decode("utf-8")
    good_mpv = plistlib.dumps(
        {
            "com.apple.security.cs.allow-jit": True,
            "com.apple.security.cs.allow-unsigned-executable-memory": True,
        }
    ).decode("utf-8")
    smoke_calls: list[tuple[str, ...]] = []

    def fake_run(
        *args: str,
        timeout: int = macos_sign.STEP_TIMEOUT,
        env: Mapping[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        if args[0] == str(helper_bin):
            assert env is not None
            assert "SOLEN_MPV_SMOKE_OUT" in env
            smoke_calls.append(args)
            return subprocess.CompletedProcess(args, 0, "", "")
        if "--entitlements" in args:
            return subprocess.CompletedProcess(args, 0, good_mpv if args[-1] == str(helper_bin) else good_appex, "")
        return subprocess.CompletedProcess(args, 0, "", "")

    def fake_said(*args: str) -> str:
        assert args
        return "flags=0x10000(runtime)"

    monkeypatch.setattr(macos_sign, "run", fake_run)
    monkeypatch.setattr(macos_sign, "said", fake_said)
    # fake_run 返回 0 但没有真正执行 Lua 写出哨兵文件时必须失败
    with pytest.raises(SystemExit) as exc:
        macos_sign.check_app(app, notarized=False, require_runtime=True)
    assert exc.value.code == 1
    assert len(smoke_calls) == 1
    assert "--no-config" in smoke_calls[0]
    assert "--vo=null" in smoke_calls[0]
    assert "--ao=null" in smoke_calls[0]
    assert any(arg.startswith("--script=") for arg in smoke_calls[0])

    # 真实写出预期哨兵值时应顺利通过
    def fake_run_ok(
        *args: str,
        timeout: int = macos_sign.STEP_TIMEOUT,
        env: Mapping[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        assert timeout > 0
        if args[0] == str(helper_bin):
            assert env is not None
            Path(env["SOLEN_MPV_SMOKE_OUT"]).write_text(macos_sign.MPV_SMOKE_EXPECTED, encoding="utf-8")
            return subprocess.CompletedProcess(args, 0, "", "")
        if "--entitlements" in args:
            return subprocess.CompletedProcess(args, 0, good_mpv if args[-1] == str(helper_bin) else good_appex, "")
        return subprocess.CompletedProcess(args, 0, "", "")

    monkeypatch.setattr(macos_sign, "run", fake_run_ok)
    macos_sign.check_app(app, notarized=False, require_runtime=True)

    # 缺少内置 mpv 时 check_app 必须硬失败而不是静默跳过
    helper_bin.unlink()
    with pytest.raises(SystemExit) as exc:
        macos_sign.check_app(app, notarized=False, require_runtime=True)
    assert exc.value.code == 1


def test_mpv_entitlements_plist_contains_only_minimal_jit_keys() -> None:
    raw = macos_sign.MPV_ENTITLEMENTS_PATH.read_bytes()
    parsed = plistlib.loads(raw)
    assert parsed == {
        "com.apple.security.cs.allow-jit": True,
        "com.apple.security.cs.allow-unsigned-executable-memory": True,
    }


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
