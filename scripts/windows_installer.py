"""用 Inno Setup 7 构建 Solen 的 Windows 安装程序（`solen_<版本>_x64-setup.exe`）。

Windows 上不再经 cargo-packager 生成 NSIS 模板，而是先以 `--locked` 编译 release 二进制，
再调用 Inno Setup 7.1+ 的 `ISCC.exe` 编译 `packaging/windows/solen.iss`。
"""

from __future__ import annotations

import argparse
import io
import os
import re
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "packaging" / "windows" / "solen.iss"
BACKGROUND = ROOT / "packaging" / "windows" / "installer-bg.png"
MIN_INNO_VERSION = (7, 1)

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


def expected_output_name(version: str) -> str:
    """与 `crates/app/src/update.rs` 及发版流程一致的 Windows 安装包文件名。"""
    return f"solen_{version}_x64-setup.exe"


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


def build_command(iscc: Path, version: str, out_dir: Path, repo_root: Path = ROOT) -> list[str]:
    """组装调用 `ISCC.exe` 的命令行参数。"""
    return [
        str(iscc),
        f"--define=AppVersion={version}",
        f"--define=RepoRoot={repo_root}",
        f"--define=OutDir={out_dir}",
        str(repo_root / "packaging" / "windows" / "solen.iss"),
    ]


def main(argv: list[str] | None = None) -> int:
    """解析命令行参数，编译 Release 二进制并调用 Inno Setup 7 生成安装程序。"""
    for stream in (sys.stdout, sys.stderr):
        if isinstance(stream, io.TextIOWrapper):
            stream.reconfigure(encoding="utf-8", errors="replace")

    parser = argparse.ArgumentParser(description="使用 Inno Setup 7 打包 Windows 安装程序")
    parser.add_argument("--iscc", help="ISCC.exe 路径（默认读 SOLEN_ISCC 或常见路径）")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=ROOT / "target" / "release",
        help="安装程序输出目录（默认 target/release）",
    )
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="跳过 cargo build --release --locked -p solen（已编好二进制时用）",
    )
    args = parser.parse_args(argv)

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
    licenses_notice = ROOT / "apps" / "desktop" / "LICENSES" / "NOTICE.txt"
    if not licenses_notice.is_file():
        sys.exit(f"缺少第三方声明：{licenses_notice}")

    iscc = find_iscc(args.iscc)
    inno_ver = verify_iscc_version(iscc)
    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    cmd = build_command(iscc, version, out_dir)
    sys.stdout.write(
        f"使用 Inno Setup {inno_ver[0]}.{inno_ver[1]} ({iscc}) 编译 {expected_output_name(version)}\n",
    )
    subprocess.run(cmd, cwd=ROOT, check=True)

    installer = out_dir / expected_output_name(version)
    if not installer.is_file():
        sys.exit(f"Inno Setup 执行完成，但未生成预期安装包：{installer}")
    sys.stdout.write(f"已生成：{installer}（{installer.stat().st_size} 字节）\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
