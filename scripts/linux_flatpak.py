"""校验 Solen Flatpak 清单/AppStream 元数据，并基于已编译产物离线组装 `.flatpak` 单文件包。

提供两个子命令：
- `validate`：校验 `packaging/linux/org.solenapp.Solen.yml`、`org.solenapp.Solen.metainfo.xml`
  及渲染后的 `.desktop` 文件（若本机已安装 `appstreamcli` / `desktop-file-validate`，自动调用官方校验器）；
- `bundle`：使用 `flatpak build-finish` / `build-export` / `build-bundle` 从已编译好的二进制与资源
  离线生成 `solen_<版本>_<x86_64|aarch64>.flatpak` 单文件包（无需在沙盒内重编整套 Rust 依赖）。
"""

from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

from linux_rpm import (
    APP_ID,
    METAINFO,
    SUPPORTED_ARCHES,
    StageSpec,
    host_rpm_arch,
    render_desktop_entry,
    stage_tree,
    workspace_version,
)

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "packaging" / "linux" / f"{APP_ID}.yml"


@dataclass(frozen=True)
class FlatpakManifest:
    """从 `org.solenapp.Solen.yml` 解析出的核心字段。"""

    app_id: str
    runtime: str
    runtime_version: str
    sdk: str
    command: str
    finish_args: tuple[str, ...]


def parse_manifest(path: Path = MANIFEST) -> FlatpakManifest:
    """解析 Flatpak 清单的核心键与 `finish-args`（仅依赖标准库，不引入 PyYAML）。"""
    text = path.read_text(encoding="utf-8")
    scalars: dict[str, str] = {}
    finish_args: list[str] = []
    in_finish_args = False
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if not raw_line.startswith((" ", "\t")):
            in_finish_args = stripped == "finish-args:"
            if ":" in stripped and not stripped.endswith(":"):
                key, value = stripped.split(":", 1)
                scalars[key.strip()] = value.strip().strip("'\"")
            continue
        if in_finish_args and stripped.startswith("- "):
            finish_args.append(stripped[2:].strip().strip("'\""))

    required = ("id", "runtime", "runtime-version", "sdk", "command")
    missing = [key for key in required if not scalars.get(key)]
    if missing:
        sys.exit(f"Flatpak 清单 {path} 缺少必要字段：{', '.join(missing)}")
    if not finish_args:
        sys.exit(f"Flatpak 清单 {path} 缺少 finish-args 权限声明")

    return FlatpakManifest(
        app_id=scalars["id"],
        runtime=scalars["runtime"],
        runtime_version=scalars["runtime-version"],
        sdk=scalars["sdk"],
        command=scalars["command"],
        finish_args=tuple(finish_args),
    )


def expected_flatpak_name(version: str, arch: str) -> str:
    """与发版命名规则一致的 `.flatpak` 单文件包名称。"""
    if arch not in SUPPORTED_ARCHES:
        sys.exit(f"不支持的 Flatpak 架构：{arch!r}")
    return f"solen_{version}_{arch}.flatpak"


def _validate_manifest(manifest: FlatpakManifest) -> None:
    if manifest.app_id != APP_ID:
        sys.exit(f"Flatpak id 不一致：期望 {APP_ID}，实际 {manifest.app_id}")
    if manifest.command != "solen":
        sys.exit(f"Flatpak command 应为 solen，实际为 {manifest.command!r}")
    for needed_arg in ("--share=network", "--socket=x11", "--device=dri"):
        if needed_arg not in manifest.finish_args:
            sys.exit(f"Flatpak finish-args 缺少必要权限：{needed_arg}")


def _validate_metainfo(path: Path = METAINFO) -> None:
    text = path.read_text(encoding="utf-8")
    checks = (
        ('<component type="desktop-application">', "AppStream 根节点必须为 desktop-application component"),
        (f"<id>{APP_ID}</id>", f"AppStream id 必须为 {APP_ID}"),
        (f'<launchable type="desktop-id">{APP_ID}.desktop</launchable>', "AppStream launchable 与桌面文件不匹配"),
        ("<content_rating ", "AppStream 元数据缺少 content_rating 声明"),
    )
    for needle, error_msg in checks:
        if needle not in text:
            sys.exit(error_msg)


def _run_external_validators(desktop_text: str, *, strict_tools: bool) -> None:
    with tempfile.TemporaryDirectory(prefix="solen-flatpak-validate-") as tmp:
        desktop_file = Path(tmp) / f"{APP_ID}.desktop"
        desktop_file.write_text(desktop_text, encoding="utf-8")
        tools = (
            ("appstreamcli", ["validate", "--no-net", str(METAINFO)]),
            ("desktop-file-validate", [str(desktop_file)]),
        )
        for tool_name, tool_args in tools:
            tool_bin = shutil.which(tool_name)
            if tool_bin:
                subprocess.run([tool_bin, *tool_args], check=True)
            elif strict_tools:
                sys.exit(f"缺少 {tool_name}（--strict-tools 模式下必须安装）")


def validate_manifest_and_metadata(*, strict_tools: bool = False) -> FlatpakManifest:
    """校验 Flatpak 清单、AppStream XML 与渲染后的 `.desktop` 条目。"""
    manifest = parse_manifest(MANIFEST)
    _validate_manifest(manifest)
    _validate_metainfo(METAINFO)

    desktop_text = render_desktop_entry()
    if f"Icon={APP_ID}" not in desktop_text or "Exec=solen %u" not in desktop_text:
        sys.exit("渲染后的 .desktop 缺少必需的 Exec 或 Icon 字段")
    if "{{" in desktop_text or "}}" in desktop_text:
        sys.exit("渲染后的 .desktop 存在未替换的模板占位符")

    _run_external_validators(desktop_text, strict_tools=strict_tools)
    return manifest


def render_flatpak_metadata(manifest: FlatpakManifest, arch: str) -> str:
    """生成离线构建目录所需的 Flatpak `metadata` 初始头（由 `flatpak build-finish` 补全权限与导出）。"""
    return (
        "[Application]\n"
        f"name={manifest.app_id}\n"
        f"runtime={manifest.runtime}/{arch}/{manifest.runtime_version}\n"
        f"sdk={manifest.sdk}/{arch}/{manifest.runtime_version}\n"
        f"command={manifest.command}\n"
    )


def build_bundle(binary: Path, out_dir: Path, arch: str, version: str) -> Path:
    """基于已编译产物离线组装 `.flatpak` 单文件包，并用 `flatpak info` / `build-bundle` 校验。"""
    manifest = validate_manifest_and_metadata()
    flatpak_bin = shutil.which("flatpak")
    if flatpak_bin is None:
        sys.exit("找不到 flatpak 命令（请在 Linux 上安装 flatpak 后重试）")

    out_dir.mkdir(parents=True, exist_ok=True)
    out_file = out_dir / expected_flatpak_name(version, arch)

    with tempfile.TemporaryDirectory(prefix="solen-flatpak-build-") as tmp:
        tmp_path = Path(tmp)
        build_dir = tmp_path / "build"
        repo_dir = tmp_path / "repo"
        (build_dir / "files").mkdir(parents=True)
        (build_dir / "metadata").write_text(render_flatpak_metadata(manifest, arch), encoding="utf-8")

        stage_tree(
            build_dir,
            StageSpec(
                binary=binary,
                licenses_dir=ROOT / "apps" / "desktop" / "LICENSES",
                player_dir=ROOT / "third_party" / "player" / "dist",
                prefix="files",
                managed_by="flatpak",
                version=version,
            ),
        )

        finish_cmd = [
            flatpak_bin,
            "build-finish",
            "--no-inherit-permissions",
            f"--command={manifest.command}",
            *manifest.finish_args,
            str(build_dir),
        ]
        subprocess.run(finish_cmd, check=True)
        final_meta = (build_dir / "metadata").read_text(encoding="utf-8")
        if re.search(rf"^name={re.escape(manifest.app_id)}$", final_meta, re.MULTILINE) is None:
            sys.exit(f"Flatpak build-finish 元数据缺少应用 ID：\n{final_meta}")
        exported_desktop = build_dir / "export" / "share" / "applications" / f"{manifest.app_id}.desktop"
        if not exported_desktop.is_file():
            sys.exit(f"Flatpak build-finish 未导出桌面入口：{exported_desktop}")

        subprocess.run(
            [
                flatpak_bin,
                "build-export",
                "--disable-sandbox",
                f"--arch={arch}",
                "--collection-id=org.solenapp.Solen",
                str(repo_dir),
                str(build_dir),
                "stable",
            ],
            check=True,
        )
        subprocess.run(
            [
                flatpak_bin,
                "build-bundle",
                "--runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo",
                f"--arch={arch}",
                str(repo_dir),
                str(out_file),
                manifest.app_id,
                "stable",
            ],
            check=True,
        )

    if not out_file.is_file() or out_file.stat().st_size == 0:
        sys.exit(f"未能生成有效的 Flatpak 包：{out_file}")
    return out_file


def main(argv: list[str] | None = None) -> int:
    """命令行入口：`validate` 或 `bundle`。"""
    parser = argparse.ArgumentParser(description="校验并离线构建 Solen Flatpak 单文件包")
    sub = parser.add_subparsers(dest="command", required=True)

    val_cmd = sub.add_parser("validate", help="校验 Flatpak 清单、AppStream 与 .desktop 文件")
    val_cmd.add_argument(
        "--strict-tools", action="store_true", help="要求 appstreamcli 与 desktop-file-validate 必须存在"
    )

    bundle_cmd = sub.add_parser("bundle", help="从已编译产物离线生成 .flatpak 单文件包")
    bundle_cmd.add_argument("--arch", choices=SUPPORTED_ARCHES, default=None, help="目标架构（默认本机）")
    bundle_cmd.add_argument(
        "--binary",
        type=Path,
        default=ROOT / "target" / "release" / "solen",
        help="已编译的 solen 二进制路径",
    )
    bundle_cmd.add_argument(
        "--out-dir",
        type=Path,
        default=ROOT / "target" / "release",
        help="输出目录（默认 target/release）",
    )
    bundle_cmd.add_argument("--skip-build", action="store_true", help="跳过 cargo build --release --locked -p solen")

    args = parser.parse_args(argv)
    if args.command == "validate":
        manifest = validate_manifest_and_metadata(strict_tools=args.strict_tools)
        sys.stdout.write(
            f"Flatpak manifest ok: {manifest.app_id} ({manifest.runtime} {manifest.runtime_version}, "
            f"{len(manifest.finish_args)} finish-args)\n"
        )
        return 0

    arch = args.arch or host_rpm_arch()
    version = workspace_version()
    if not args.skip_build:
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "-p", "solen"],
            cwd=ROOT,
            check=True,
        )
    out_file = build_bundle(args.binary, args.out_dir.resolve(), arch, version)
    sys.stdout.write(f"已生成：{out_file}（{out_file.stat().st_size} 字节）\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
