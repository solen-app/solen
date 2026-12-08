"""验证 Windows Inno Setup 打包脚本、`.iss` 关键契约与日蚀背景图规格。"""

from __future__ import annotations

import struct
from typing import TYPE_CHECKING

import pytest

import windows_installer as wi

if TYPE_CHECKING:
    from pathlib import Path


def test_workspace_version_and_output_name() -> None:
    version = wi.workspace_version()
    assert wi.expected_output_name(version) == f"solen_{version}_x64-setup.exe"


def test_parse_inno_version() -> None:
    assert wi.parse_inno_version("7.1.1\n") == (7, 1)
    assert wi.parse_inno_version("Inno Setup 7.1.1 Command-Line Compiler") == (7, 1)
    assert wi.parse_inno_version("Inno Setup 6.7.1 Command-Line Compiler") == (6, 7)
    assert wi.parse_inno_version("Inno Setup 7.0 Command-Line Compiler") == (7, 0)
    assert wi.parse_inno_version("Inno Setup 7 Command-Line Compiler") is None
    assert wi.parse_inno_version("unrelated output") is None


def test_build_command_passes_required_defines(tmp_path: Path) -> None:
    iscc = tmp_path / "ISCC.exe"
    out_dir = tmp_path / "out"
    cmd = wi.build_command(iscc, "0.6.0", out_dir, tmp_path)
    assert cmd == [
        str(iscc),
        "--define=AppVersion=0.6.0",
        f"--define=RepoRoot={tmp_path}",
        f"--define=OutDir={out_dir}",
        str(tmp_path / "packaging" / "windows" / "solen.iss"),
    ]


def test_find_iscc_rejects_missing_explicit_path(tmp_path: Path) -> None:
    missing = tmp_path / "missing.exe"
    with pytest.raises(SystemExit, match="不存在"):
        wi.find_iscc(str(missing))


def test_iss_script_enforces_design_and_upgrade_invariants() -> None:
    raw = wi.SCRIPT.read_bytes()
    assert raw.startswith(b"\xef\xbb\xbf"), "含中文字符的 .iss 脚本必须带 UTF-8 BOM，避免在英文代码页 Windows 上乱码"
    text = raw.decode("utf-8-sig")
    # 强制深色 + 日蚀底色 + 背景图 + 简繁英三语 + 当前用户免管理员 + 禁网络盘与 UNC
    for required in [
        "AppId=io.github.solen-app.solen",
        "OutputBaseFilename=solen_{#AppVersion}_x64-setup",
        "WizardStyle=modern dark hidebevels includetitlebar",
        "WizardBackColor=#04060A",
        r"WizardBackImageFile={#RepoRoot}\packaging\windows\installer-bg.png",
        r"WizardSmallImageFile={#RepoRoot}\apps\desktop\assets\icons\128.png",
        "WizardImageAlphaFormat=defined",
        "SetupMessage(msgButtonInstall)",
        "PrivilegesRequired=lowest",
        "AllowNetworkDrive=no",
        "AllowUNCPath=no",
        "DisableWelcomePage=yes",
        "DisableProgramGroupPage=yes",
        "DisableReadyPage=yes",
        "CloseApplications=yes",
        "CloseApplicationsFilter=solen.exe",
        r'MessagesFile: "compiler:Languages\ChineseSimplified.isl"',
        r'MessagesFile: "compiler:Languages\ChineseTraditional.isl"',
        'MessagesFile: "compiler:Default.isl"',
        'Name: "{app}\\data"',
        "GenerateUniqueName(",
        "CreateDir(ProbeDir)",
        "HasCommandLineSwitch('/NS')",
        "MB_YESNO or MB_DEFBUTTON2",
        "procedure RegisterExtraCloseApplicationsResources;",
        "RegisterExtraCloseApplicationsResource(OldBin)",
        "if not BinRemoved then",
        "CleanupLegacyNsis('Solen', 'solen.exe', True)",
        "CleanupLegacyNsis('hs-dlx', 'hs-dlx.exe', False)",
    ]:
        assert required in text, f"solen.iss 缺少必要配置：{required}"
    assert "GetTickCount" not in text, "solen.iss 不得调用未声明的外部函数 GetTickCount"


def test_installer_background_png_dimensions() -> None:
    data = wi.BACKGROUND.read_bytes()
    assert data.startswith(b"\x89PNG\r\n\x1a\n")
    assert data[12:16] == b"IHDR"
    width, height = struct.unpack(">II", data[16:24])
    assert (width, height) == (994, 720)
