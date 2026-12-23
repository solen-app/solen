"""验证 Windows Inno Setup 打包脚本、`.iss` 关键契约、MSVC 运行库随带与便携 ZIP 规格。"""

from __future__ import annotations

import struct
import zipfile
from typing import TYPE_CHECKING

import pytest

import windows_installer as wi

if TYPE_CHECKING:
    from pathlib import Path


def test_workspace_version_and_output_names() -> None:
    version = wi.workspace_version()
    assert wi.expected_output_name(version) == f"solen_{version}_x64-setup.exe"
    assert wi.expected_portable_name(version) == f"solen_{version}_x64.zip"
    assert wi.expected_output_name(version, "arm64") == f"solen_{version}_arm64-setup.exe"
    assert wi.expected_portable_name(version, "arm64") == f"solen_{version}_arm64.zip"


def test_host_arch_prefers_vscmd_target_arch() -> None:
    assert wi.host_arch({"VSCMD_ARG_TGT_ARCH": "arm64", "PROCESSOR_ARCHITECTURE": "AMD64"}) == "arm64"
    assert wi.host_arch({"VSCMD_ARG_TGT_ARCH": "x64", "PROCESSOR_ARCHITECTURE": "ARM64"}) == "x64"
    assert wi.host_arch({"PROCESSOR_ARCHITECTURE": "ARM64"}) == "arm64"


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
    crt_dir = tmp_path / "crt"
    cmd = wi.build_command(
        iscc,
        wi.InstallerBuildSpec(version="0.6.1", out_dir=out_dir, crt_dir=crt_dir, repo_root=tmp_path),
    )
    assert cmd == [
        str(iscc),
        "--define=AppVersion=0.6.1",
        "--define=AppArch=x64",
        f"--define=RepoRoot={tmp_path}",
        f"--define=CrtDir={crt_dir}",
        f"--define=OutDir={out_dir}",
        str(tmp_path / "packaging" / "windows" / "solen.iss"),
    ]
    arm_cmd = wi.build_command(
        iscc,
        wi.InstallerBuildSpec(version="0.7.10", out_dir=out_dir, crt_dir=crt_dir, repo_root=tmp_path, arch="arm64"),
    )
    assert "--define=AppArch=arm64" in arm_cmd


def test_find_iscc_rejects_missing_explicit_path(tmp_path: Path) -> None:
    missing = tmp_path / "missing.exe"
    with pytest.raises(SystemExit, match="不存在"):
        wi.find_iscc(str(missing))


def test_find_msvc_crt_dir_resolves_latest_vc14_and_rejects_incomplete(tmp_path: Path) -> None:
    redist = tmp_path / "Redist" / "MSVC" / "14.44"
    old_crt = redist / "x64" / "Microsoft.VC142.CRT"
    new_crt = redist / "x64" / "Microsoft.VC143.CRT"
    old_crt.mkdir(parents=True)
    new_crt.mkdir(parents=True)
    for dll in wi.MSVC_CRT_DLLS:
        (old_crt / dll).write_bytes(b"old")
        (new_crt / dll).write_bytes(b"new")

    found = wi.find_msvc_crt_dir(env={"VCToolsRedistDir": str(redist)})
    assert found == new_crt

    arm_crt = redist / "arm64" / "Microsoft.VC143.CRT"
    arm_crt.mkdir(parents=True)
    for dll in wi.MSVC_CRT_DLLS:
        (arm_crt / dll).write_bytes(b"arm64")
    assert wi.find_msvc_crt_dir(env={"VCToolsRedistDir": str(redist)}, arch="arm64") == arm_crt

    # 缺少单个 DLL 时显式指定必须失败
    incomplete = tmp_path / "incomplete"
    incomplete.mkdir()
    (incomplete / "vcruntime140.dll").write_bytes(b"only-one")
    with pytest.raises(SystemExit, match=r"msvcp140\.dll"):
        wi.find_msvc_crt_dir(explicit=str(incomplete), env={})


def test_build_portable_zip_contains_exe_crt_licenses_marker_and_data_dir(tmp_path: Path) -> None:
    binary = tmp_path / "solen.exe"
    binary.write_bytes(b"MZ-fake-solen")
    crt_dir = tmp_path / "crt"
    crt_dir.mkdir()
    for dll in wi.MSVC_CRT_DLLS:
        (crt_dir / dll).write_bytes(f"dll-{dll}".encode())
    licenses = tmp_path / "LICENSES"
    licenses.mkdir()
    (licenses / "NOTICE.txt").write_text("notice", encoding="utf-8")
    (licenses / "LICENSE.txt").write_text("mit", encoding="utf-8")
    player_dir = tmp_path / "player"
    player_dir.mkdir()
    (player_dir / "mpv.exe").write_bytes(b"MZ-mpv")
    (player_dir / "vulkan-1.dll").write_bytes(b"MZ-vk")

    out_a = tmp_path / "a.zip"
    out_b = tmp_path / "b.zip"
    wi.build_portable_zip(out_a, binary, crt_dir, licenses, player_dir)
    wi.build_portable_zip(out_b, binary, crt_dir, licenses, player_dir)
    assert out_a.read_bytes() == out_b.read_bytes(), "便携压缩包应具备确定性字节输出"

    with zipfile.ZipFile(out_a) as archive:
        names = set(archive.namelist())
        assert {
            "solen.exe",
            "vcruntime140.dll",
            "vcruntime140_1.dll",
            "msvcp140.dll",
            ".solen-managed-by",
            "data/",
            "LICENSES/NOTICE.txt",
            "LICENSES/LICENSE.txt",
            "player/mpv.exe",
            "player/vulkan-1.dll",
        } <= names
        assert archive.read(".solen-managed-by") == b"portable\n"


def test_iss_script_enforces_design_and_upgrade_invariants() -> None:
    raw = wi.SCRIPT.read_bytes()
    assert raw.startswith(b"\xef\xbb\xbf"), "含中文字符的 .iss 脚本必须带 UTF-8 BOM，避免在英文代码页 Windows 上乱码"
    text = raw.decode("utf-8-sig")
    # 强制深色 + 日蚀底色 + 背景图 + 简繁英三语 + 当前用户免管理员 + 禁网络盘与 UNC + MSVC CRT 随带
    for required in [
        "AppId=io.github.solen-app.solen",
        "OutputBaseFilename=solen_{#AppVersion}_{#AppArch}-setup",
        "ArchitecturesAllowed={#ArchFilter}",
        "ArchitecturesInstallIn64BitMode={#ArchFilter}",
        '#define ArchFilter "arm64"',
        '#define ArchFilter "x64compatible"',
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
        "CloseApplicationsFilter=solen.exe,mpv.exe",
        r'MessagesFile: "compiler:Languages\ChineseSimplified.isl"',
        r'MessagesFile: "compiler:Languages\ChineseTraditional.isl"',
        'MessagesFile: "compiler:Default.isl"',
        'Name: "{app}\\data"',
        r'Source: "{#CrtDir}\vcruntime140.dll"; DestDir: "{app}"',
        r'Source: "{#CrtDir}\vcruntime140_1.dll"; DestDir: "{app}"',
        r'Source: "{#CrtDir}\msvcp140.dll"; DestDir: "{app}"',
        r'Source: "{#RepoRoot}\third_party\player\dist\*"; DestDir: "{app}\player"',
        "RemoveDataFolder(Prefix + 'player-run');",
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
