"""用 Inno Setup 7 构建 Solen 的 Windows 安装程序与便携压缩包（支持 x64 与 arm64）。

产物为 `solen_<版本>_<x64|arm64>-setup.exe` 与 `solen_<版本>_<x64|arm64>.zip`。
Windows 上不再经 cargo-packager 生成 NSIS 模板，而是先以 `--locked` 编译 release 二进制，
从 MSVC `VCToolsRedistDir` 收集对应架构的应用本地（App-Local）可再发行运行库 DLL（`vcruntime140.dll`、
`vcruntime140_1.dll`、`msvcp140.dll`）确保纯净 Windows 零依赖启动，再调用 Inno Setup 7.1+ 的
`ISCC.exe` 编译 `packaging/windows/solen.iss`，并同步打包供免安装使用与 Scoop 解压的便携压缩包。
"""

from __future__ import annotations

import argparse
import io
import os
import platform
import re
import shutil
import subprocess
import sys
import tomllib
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from collections.abc import Mapping

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "packaging" / "windows" / "solen.iss"
BACKGROUND = ROOT / "packaging" / "windows" / "installer-bg.png"
MIN_INNO_VERSION = (7, 1)
SUPPORTED_ARCHES = ("x64", "arm64")

# 静态核对 PE 导入表得到的非系统 MSVC 运行库 DLL（App-Local Deployment，微软 REDIST 许可允许随程序分发）
MSVC_CRT_DLLS = ("vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll")
# 确定性便携压缩包固定时间戳（2026-01-01 00:00:00）
ZIP_TIMESTAMP = (2026, 1, 1, 0, 0, 0)

# 常见的 Inno Setup 7 安装位置（按优先级排列）
DEFAULT_ISCC_CANDIDATES = (
    Path(r"C:\Program Files (x86)\Inno Setup 7\ISCC.exe"),
    Path(r"C:\Program Files\Inno Setup 7\ISCC.exe"),
)


def workspace_version(cargo_toml: Path = ROOT / "Cargo.toml") -> str:
    """读取 `[workspace.package] version`（格式为主.次.修订）。"""
    with cargo_toml.open("rb") as handle:
        data = tomllib.load(handle)
    version = data["workspace"]["package"]["version"]
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        sys.exit(f"工作区版本号格式不合法：{version!r}")
    return version


def host_arch(env: Mapping[str, str] | None = None) -> str:
    """识别当前 Windows 构建目标架构（优先 `VSCMD_ARG_TGT_ARCH`，其次本机 CPU 架构，默认 `x64`）。"""
    source = os.environ if env is None else env
    raw = (source.get("VSCMD_ARG_TGT_ARCH") or source.get("PROCESSOR_ARCHITECTURE") or platform.machine()).lower()
    if raw in {"arm64", "aarch64"}:
        return "arm64"
    return "x64"


def _validate_arch(arch: str) -> str:
    if arch not in SUPPORTED_ARCHES:
        sys.exit(f"不支持的 Windows 架构：{arch!r}（仅支持 {', '.join(SUPPORTED_ARCHES)}）")
    return arch


def expected_output_name(version: str, arch: str = "x64") -> str:
    """与 `crates/app/src/update.rs` 及发版流程一致的 Windows 安装包文件名。"""
    arch = _validate_arch(arch)
    return f"solen_{version}_{arch}-setup.exe"


def expected_portable_name(version: str, arch: str = "x64") -> str:
    """Windows 便携压缩包与 Scoop 安装源使用的文件名。"""
    arch = _validate_arch(arch)
    return f"solen_{version}_{arch}.zip"


def parse_inno_version(banner: str) -> tuple[int, int] | None:
    """从 `ISCC.exe --version` 或旧版帮助标题行解析主次版本号（如 `7.1.1`、`Inno Setup 7.1.1`）。"""
    match = re.search(r"(?:Inno Setup\s+)?(\d+)\.(\d+)(?:\.\d+)?", banner)
    if match is None:
        return None
    return (int(match.group(1)), int(match.group(2)))


def find_iscc(explicit: str | None = None) -> Path:
    """定位 `ISCC.exe`：优先参数与 `SOLEN_ISCC`，其次默认安装路径与 `PATH`。"""
    raw = explicit or os.environ.get("SOLEN_ISCC")
    if raw:
        candidate = Path(raw)
        if not candidate.is_file():
            sys.exit(f"指定的 ISCC.exe 不存在：{candidate}")
        return candidate
    for candidate in DEFAULT_ISCC_CANDIDATES:
        if candidate.is_file():
            return candidate
    in_path = shutil.which("ISCC.exe") or shutil.which("iscc")
    if in_path:
        return Path(in_path)
    sys.exit("找不到 Inno Setup 7 的 ISCC.exe（可设置环境变量 SOLEN_ISCC 或安装 Inno Setup 7.1+）")


def _verify_crt_dir(crt_dir: Path) -> Path:
    """校验目录中包含全部必需的 MSVC 运行库 DLL。"""
    if not crt_dir.is_dir():
        sys.exit(f"指定的 MSVC 运行库目录不存在：{crt_dir}")
    missing = [name for name in MSVC_CRT_DLLS if not (crt_dir / name).is_file()]
    if missing:
        sys.exit(f"MSVC 运行库目录 {crt_dir} 缺少必要文件：{', '.join(missing)}")
    return crt_dir


def find_msvc_crt_dir(
    explicit: str | None = None,
    env: Mapping[str, str] | None = None,
    arch: str = "x64",
) -> Path:
    """定位包含对应架构（`x64` 或 `arm64`）App-Local MSVC 运行库 DLL 的目录。

    优先级：显式参数 `--crt-dir` → `SOLEN_MSVC_CRT_DIR` → `VCToolsRedistDir/<arch>/Microsoft.VC14*.CRT`。
    """
    arch = _validate_arch(arch)
    source = os.environ if env is None else env
    raw = explicit or source.get("SOLEN_MSVC_CRT_DIR")
    if raw:
        return _verify_crt_dir(Path(raw))

    redist_root = source.get("VCToolsRedistDir")
    if not redist_root:
        sys.exit(
            f"未设置 VCToolsRedistDir 或 SOLEN_MSVC_CRT_DIR，无法定位 MSVC 运行库 DLL（请先加载 vcvarsall {arch} 环境）"
        )
    arch_dir = Path(redist_root) / arch
    if not arch_dir.is_dir():
        sys.exit(f"VCToolsRedistDir 下缺少 {arch} 目录：{arch_dir}")
    candidates = sorted(
        (path for path in arch_dir.iterdir() if path.is_dir() and re.fullmatch(r"Microsoft\.VC14\d+\.CRT", path.name)),
        key=lambda path: path.name,
        reverse=True,
    )
    for candidate in candidates:
        if all((candidate / name).is_file() for name in MSVC_CRT_DLLS):
            return candidate
    sys.exit(f"在 {arch_dir} 未找到包含 {', '.join(MSVC_CRT_DLLS)} 的 Microsoft.VC14*.CRT 目录")


def verify_iscc_version(iscc: Path) -> tuple[int, int]:
    """核对 `ISCC.exe` 至少为 7.1，避免误用 runner 预装的旧版 Inno Setup 6。"""
    # Inno Setup 7 的 `/?` 只打印大版本「Inno Setup 7」，精确版本号由 `--version` 输出；
    # 若遇到不认识 `--version` 的旧版 6.x，再回退读 `/?` 以便明确报出版本过低。
    output = ""
    version: tuple[int, int] | None = None
    for flag in ("--version", "/?"):
        completed = subprocess.run(
            [str(iscc), flag],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        output = f"{completed.stdout}\n{completed.stderr}"
        version = parse_inno_version(output)
        if version is not None:
            break
    if version is None:
        sys.exit(f"无法从 {iscc} 的输出识别 Inno Setup 版本：\n{output.strip()}")
    if version < MIN_INNO_VERSION:
        min_text = ".".join(map(str, MIN_INNO_VERSION))
        got_text = ".".join(map(str, version))
        sys.exit(f"Inno Setup 版本过低：需要 >= {min_text}，当前 {iscc} 为 {got_text}")
    return version


@dataclass(frozen=True)
class InstallerBuildSpec:
    """Inno Setup 编译参数。"""

    version: str
    out_dir: Path
    crt_dir: Path
    repo_root: Path = ROOT
    arch: str = "x64"


def build_command(iscc: Path, spec: InstallerBuildSpec) -> list[str]:
    """组装调用 `ISCC.exe` 的命令行参数。"""
    arch = _validate_arch(spec.arch)
    return [
        str(iscc),
        f"--define=AppVersion={spec.version}",
        f"--define=AppArch={arch}",
        f"--define=RepoRoot={spec.repo_root}",
        f"--define=CrtDir={spec.crt_dir}",
        f"--define=OutDir={spec.out_dir}",
        str(spec.repo_root / "packaging" / "windows" / "solen.iss"),
    ]


def _write_zip_entry(archive: zipfile.ZipFile, arcname: str, data: bytes, *, is_dir: bool = False) -> None:
    info = zipfile.ZipInfo(arcname, date_time=ZIP_TIMESTAMP)
    info.compress_type = zipfile.ZIP_STORED if is_dir else zipfile.ZIP_DEFLATED
    info.external_attr = (0o40755 << 16) | 0x10 if is_dir else (0o100644 << 16)
    archive.writestr(info, data)


def build_portable_zip(
    out_zip: Path,
    binary: Path,
    crt_dir: Path,
    licenses_dir: Path,
    player_dir: Path | None = None,
) -> Path:
    """构建确定性的 Windows 便携压缩包（同时作为 Scoop 安装源）。

    内含 `solen.exe`、必需 MSVC 运行库 DLL、`LICENSES/`、内置播放器 `player/`（如传入）、
    `.solen-managed-by`（内容 `portable`）与空 `data/` 目录。
    """
    _verify_crt_dir(crt_dir)
    if not binary.is_file():
        sys.exit(f"缺少编译产物：{binary}")
    if not (licenses_dir / "NOTICE.txt").is_file():
        sys.exit(f"缺少第三方声明：{licenses_dir / 'NOTICE.txt'}")
    if player_dir is not None and not (player_dir / "mpv.exe").is_file():
        sys.exit(f"缺少内置播放器内核：{player_dir / 'mpv.exe'}")

    entries: list[tuple[str, bytes, bool]] = [
        (".solen-managed-by", b"portable\n", False),
        ("data/", b"", True),
        ("solen.exe", binary.read_bytes(), False),
    ]
    entries.extend((dll, (crt_dir / dll).read_bytes(), False) for dll in MSVC_CRT_DLLS)
    entries.extend(
        (f"LICENSES/{file_path.relative_to(licenses_dir).as_posix()}", file_path.read_bytes(), False)
        for file_path in sorted(p for p in licenses_dir.rglob("*") if p.is_file())
    )
    if player_dir is not None:
        entries.extend(
            (f"player/{file_path.relative_to(player_dir).as_posix()}", file_path.read_bytes(), False)
            for file_path in sorted(p for p in player_dir.rglob("*") if p.is_file())
        )

    entries.sort(key=lambda item: item[0])
    out_zip.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for arcname, data, is_dir in entries:
            _write_zip_entry(archive, arcname, data, is_dir=is_dir)
    return out_zip


def main(argv: list[str] | None = None) -> int:
    """解析命令行参数，编译 Release 二进制，打包 Inno Setup 安装程序与便携压缩包。"""
    for stream in (sys.stdout, sys.stderr):
        if isinstance(stream, io.TextIOWrapper):
            stream.reconfigure(encoding="utf-8", errors="replace")

    parser = argparse.ArgumentParser(description="使用 Inno Setup 7 打包 Windows 安装程序与便携压缩包")
    parser.add_argument("--arch", choices=SUPPORTED_ARCHES, default=None, help="目标架构：x64 或 arm64（默认自动检测）")
    parser.add_argument("--iscc", help="ISCC.exe 路径（默认读 SOLEN_ISCC 或常见路径）")
    parser.add_argument("--crt-dir", help="MSVC 运行库 DLL 目录（默认读 SOLEN_MSVC_CRT_DIR 或 VCToolsRedistDir）")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=ROOT / "target" / "release",
        help="安装程序与便携压缩包输出目录（默认 target/release）",
    )
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="跳过 cargo build --release --locked -p solen（已编好二进制时用）",
    )
    args = parser.parse_args(argv)
    arch = _validate_arch(args.arch or host_arch())

    if not SCRIPT.is_file():
        sys.exit(f"缺少安装脚本：{SCRIPT}")
    if not BACKGROUND.is_file():
        sys.exit(f"缺少安装程序背景图：{BACKGROUND}")

    version = workspace_version()
    if not args.skip_build:
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "-p", "solen"],
            cwd=ROOT,
            check=True,
        )

    binary = ROOT / "target" / "release" / "solen.exe"
    if not binary.is_file():
        sys.exit(f"缺少编译产物：{binary}")
    licenses_dir = ROOT / "apps" / "desktop" / "LICENSES"
    if not (licenses_dir / "NOTICE.txt").is_file():
        sys.exit(f"缺少第三方声明：{licenses_dir / 'NOTICE.txt'}")
    player_dir = ROOT / "third_party" / "player" / "dist"
    if not (player_dir / "mpv.exe").is_file():
        sys.exit(f"缺少内置播放器内核（请先运行 make player）：{player_dir / 'mpv.exe'}")

    crt_dir = find_msvc_crt_dir(args.crt_dir, arch=arch)
    iscc = find_iscc(args.iscc)
    inno_ver = verify_iscc_version(iscc)
    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    cmd = build_command(
        iscc,
        InstallerBuildSpec(version=version, out_dir=out_dir, crt_dir=crt_dir, arch=arch),
    )
    out_name = expected_output_name(version, arch)
    sys.stdout.write(
        f"使用 Inno Setup {inno_ver[0]}.{inno_ver[1]} ({iscc}) 与运行库 ({crt_dir}) 编译 {out_name}\n",
    )
    subprocess.run(cmd, cwd=ROOT, check=True)

    installer = out_dir / expected_output_name(version, arch)
    if not installer.is_file():
        sys.exit(f"Inno Setup 执行完成，但未生成预期安装包：{installer}")
    sys.stdout.write(f"已生成：{installer}（{installer.stat().st_size} 字节）\n")

    portable = out_dir / expected_portable_name(version, arch)
    build_portable_zip(portable, binary, crt_dir, licenses_dir, player_dir)
    sys.stdout.write(f"已生成：{portable}（{portable.stat().st_size} 字节）\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
