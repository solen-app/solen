"""构建 Solen 的 Linux `.rpm` 桌面安装包（支持 x86_64 与 aarch64）。

复用仓库已有的 `apps/desktop/assets/solen.desktop`、图标、`apps/desktop/LICENSES` 与
`third_party/player/dist`，在临时 staging 目录按 `/usr/bin/solen` + `/usr/lib/solen/{LICENSES,player,.solen-managed-by}`
的标准布局组装后调用 `rpmbuild -bb packaging/linux/solen.spec`，输出 `solen_<版本>_<x86_64|aarch64>.rpm`。
"""

from __future__ import annotations

import argparse
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SPEC = ROOT / "packaging" / "linux" / "solen.spec"
DESKTOP_TEMPLATE = ROOT / "apps" / "desktop" / "assets" / "solen.desktop"
METAINFO = ROOT / "packaging" / "linux" / "org.solenapp.Solen.metainfo.xml"
ICONS_DIR = ROOT / "apps" / "desktop" / "assets" / "icons"
ICON_SVG = ROOT / "apps" / "desktop" / "assets" / "icon.svg"

SUPPORTED_ARCHES = ("x86_64", "aarch64")
APP_ID = "org.solenapp.Solen"
ICON_MAP = (
    ("32.png", "32x32"),
    ("32@2x.png", "64x64"),
    ("128.png", "128x128"),
    ("256.png", "256x256"),
    ("512.png", "512x512"),
)


def workspace_version(cargo_toml: Path = ROOT / "Cargo.toml") -> str:
    """读取 `[workspace.package] version`（主.次.修订）。"""
    with cargo_toml.open("rb") as handle:
        data = tomllib.load(handle)
    version = data["workspace"]["package"]["version"]
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        sys.exit(f"工作区版本号格式不合法：{version!r}")
    return version


def host_rpm_arch() -> str:
    """识别当前机器对应的 RPM 架构名（`x86_64` 或 `aarch64`）。"""
    machine = platform.machine().lower()
    if machine in {"x86_64", "amd64"}:
        return "x86_64"
    if machine in {"aarch64", "arm64"}:
        return "aarch64"
    sys.exit(f"不支持的 Linux RPM 架构：{machine!r}")


def expected_rpm_name(version: str, arch: str) -> str:
    """与发版清单一致的 Linux `.rpm` 文件名。"""
    if arch not in SUPPORTED_ARCHES:
        sys.exit(f"不支持的 RPM 架构：{arch!r}")
    return f"solen_{version}_{arch}.rpm"


@dataclass(frozen=True)
class StageSpec:
    """Linux 打包暂存目录的输入资源与元信息。"""

    binary: Path
    licenses_dir: Path
    player_dir: Path
    prefix: str = "usr"
    managed_by: str = "rpm"
    version: str | None = None


@dataclass(frozen=True)
class RpmBuildSpec:
    """`rpmbuild -bb` 所需的构建参数。"""

    topdir: Path
    version: str
    arch: str
    stage_dir: Path
    spec_path: Path = SPEC


def render_desktop_entry(template_text: str | None = None) -> str:
    """将 `apps/desktop/assets/solen.desktop` 模板渲染为标准 `.desktop` 文件内容。"""
    raw = DESKTOP_TEMPLATE.read_text(encoding="utf-8") if template_text is None else template_text
    rendered = raw.replace("{{name}}", "Solen")
    rendered = rendered.replace("{{categories}}", "Network;FileTransfer;")
    rendered = rendered.replace("{{exec}}", "solen")
    rendered = rendered.replace("{{exec_arg}}", "%u")
    rendered = rendered.replace("{{icon}}", APP_ID)
    rendered = rendered.replace("{{#if mime_type}}\n", "")
    rendered = rendered.replace("{{/if}}\n", "")
    return rendered.replace("{{mime_type}}", "x-scheme-handler/magnet;application/x-bittorrent;")


def stage_tree(stage_root: Path, spec: StageSpec) -> Path:
    """在 `stage_root/<prefix>` 下按标准 Linux 布局装配二进制、第三方声明、播放器目录与桌面元数据。"""
    if not spec.binary.is_file():
        sys.exit(f"缺少编译产物：{spec.binary}")
    if not (spec.licenses_dir / "NOTICE.txt").is_file():
        sys.exit(f"缺少第三方声明：{spec.licenses_dir / 'NOTICE.txt'}")
    if not spec.player_dir.is_dir():
        sys.exit(f"缺少播放器资源目录：{spec.player_dir}")

    base = stage_root / spec.prefix
    bin_dst = base / "bin" / "solen"
    bin_dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(spec.binary, bin_dst)
    bin_dst.chmod(0o755)

    lib_dir = base / "lib" / "solen"
    shutil.copytree(spec.licenses_dir, lib_dir / "LICENSES")
    shutil.copytree(spec.player_dir, lib_dir / "player")
    (lib_dir / ".solen-managed-by").write_text(f"{spec.managed_by}\n", encoding="utf-8")

    apps_dir = base / "share" / "applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    (apps_dir / f"{APP_ID}.desktop").write_text(render_desktop_entry(), encoding="utf-8")

    metainfo_dir = base / "share" / "metainfo"
    metainfo_dir.mkdir(parents=True, exist_ok=True)
    metainfo_text = METAINFO.read_text(encoding="utf-8")
    if spec.version is not None:
        metainfo_text = re.sub(
            r'(<release\s+version=")[^"]+(")',
            rf"\g<1>{spec.version}\g<2>",
            metainfo_text,
            count=1,
        )
    (metainfo_dir / f"{APP_ID}.metainfo.xml").write_text(metainfo_text, encoding="utf-8")

    for src_name, size_dir in ICON_MAP:
        src = ICONS_DIR / src_name
        if not src.is_file():
            sys.exit(f"缺少图标文件：{src}")
        dst = base / "share" / "icons" / "hicolor" / size_dir / "apps" / f"{APP_ID}.png"
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
    svg_dst = base / "share" / "icons" / "hicolor" / "scalable" / "apps" / f"{APP_ID}.svg"
    svg_dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(ICON_SVG, svg_dst)
    return stage_root


def build_rpm_command(rpmbuild: Path, spec: RpmBuildSpec) -> list[str]:
    """组装调用 `rpmbuild -bb` 的命令行参数。"""
    return [
        str(rpmbuild),
        "-bb",
        "--target",
        spec.arch,
        "--define",
        f"_topdir {spec.topdir}",
        "--define",
        f"solen_version {spec.version}",
        "--define",
        f"solen_arch {spec.arch}",
        "--define",
        f"solen_stage_dir {spec.stage_dir}",
        str(spec.spec_path),
    ]


def main(argv: list[str] | None = None) -> int:
    """编译（可选）并打包 Linux `.rpm` 安装包。"""
    parser = argparse.ArgumentParser(description="使用 rpmbuild 打包 Solen Linux .rpm 安装包")
    parser.add_argument("--arch", choices=SUPPORTED_ARCHES, default=None, help="目标 RPM 架构（默认自动探测本机架构）")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=ROOT / "target" / "release",
        help="输出目录（默认 target/release）",
    )
    parser.add_argument(
        "--binary",
        type=Path,
        default=ROOT / "target" / "release" / "solen",
        help="已编译的 solen 二进制路径（默认 target/release/solen）",
    )
    parser.add_argument("--skip-build", action="store_true", help="跳过 cargo build --release --locked -p solen")
    args = parser.parse_args(argv)

    if not SPEC.is_file():
        sys.exit(f"缺少 RPM spec 文件：{SPEC}")

    arch = args.arch or host_rpm_arch()
    version = workspace_version()

    if not args.skip_build:
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "-p", "solen"],
            cwd=ROOT,
            check=True,
        )

    rpmbuild_raw = shutil.which("rpmbuild")
    if rpmbuild_raw is None:
        sys.exit("找不到 rpmbuild（Debian/Ubuntu 请安装 rpm 包，Fedora/RHEL 请安装 rpm-build 包）")
    rpmbuild = Path(rpmbuild_raw)

    licenses_dir = ROOT / "apps" / "desktop" / "LICENSES"
    player_dir = ROOT / "third_party" / "player" / "dist"
    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="solen-rpm-") as tmp:
        tmp_path = Path(tmp)
        topdir = tmp_path / "rpmbuild"
        for subdir in ("BUILD", "RPMS", "SOURCES", "SPECS", "SRPMS"):
            (topdir / subdir).mkdir(parents=True, exist_ok=True)
        stage_dir = tmp_path / "stage"
        stage_tree(
            stage_dir,
            StageSpec(
                binary=args.binary,
                licenses_dir=licenses_dir,
                player_dir=player_dir,
                prefix="usr",
                managed_by="rpm",
                version=version,
            ),
        )

        cmd = build_rpm_command(rpmbuild, RpmBuildSpec(topdir=topdir, version=version, arch=arch, stage_dir=stage_dir))
        subprocess.run(cmd, cwd=ROOT, check=True)

        rpms = list((topdir / "RPMS").rglob("*.rpm"))
        if len(rpms) != 1:
            sys.exit(f"预期生成 1 个 .rpm，实际找到 {len(rpms)} 个：{rpms}")
        dest = out_dir / expected_rpm_name(version, arch)
        shutil.copy2(rpms[0], dest)
        sys.stdout.write(f"已生成：{dest}（{dest.stat().st_size} 字节）\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
