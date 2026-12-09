"""从发版产物 `SHA256SUMS` 生成 Homebrew Tap、Scoop Bucket 与 WinGet 清单文件。

由 `.github/workflows/release.yml` 的 `sync-packages` 作业调用，也可在本地手动预览生成结果：
`python3 scripts/sync_packages.py render --version 0.6.1 --sums dist/SHA256SUMS --out target/packages`
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO = "solen-app/solen"
VERSION_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
WINGET_SCHEMA_VERSION = "1.28.0"


@dataclass(frozen=True)
class ReleaseHashes:
    """一次正式发布四份核心产物的 SHA-256（小写十六进制）。"""

    version: str
    macos_dmg: str
    windows_setup: str
    windows_zip: str
    linux_deb: str


def expected_asset_names(version: str) -> dict[str, str]:
    """返回指定版本号对应的四份预期发布产物文件名。"""
    if VERSION_RE.fullmatch(version) is None:
        message = f"版本号格式不合法：{version!r}"
        raise SystemExit(message)
    return {
        "macos_dmg": f"Solen_{version}_aarch64.dmg",
        "windows_setup": f"solen_{version}_x64-setup.exe",
        "windows_zip": f"solen_{version}_x64.zip",
        "linux_deb": f"solen_{version}_amd64.deb",
    }


def parse_sha256sums(text: str, version: str) -> ReleaseHashes:
    """解析 `sha256sum` 输出文本并校验四份发布产物全部存在。"""
    found: dict[str, str] = {}
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        match line.split(None, 1):
            case [digest_raw, filename_raw]:
                digest = digest_raw.lower()
                filename = filename_raw.lstrip("*").strip()
            case _:
                message = f"SHA256SUMS 行格式不合法：{raw_line!r}"
                raise SystemExit(message)
        if SHA256_RE.fullmatch(digest) is None:
            message = f"SHA256SUMS 摘要格式不合法：{raw_line!r}"
            raise SystemExit(message)
        if filename in found:
            message = f"SHA256SUMS 存在重复条目：{filename}"
            raise SystemExit(message)
        found[filename] = digest

    expected = expected_asset_names(version)
    missing = [name for name in expected.values() if name not in found]
    if missing:
        message = f"SHA256SUMS 缺少预期产物：{', '.join(missing)}"
        raise SystemExit(message)

    return ReleaseHashes(
        version=version,
        macos_dmg=found[expected["macos_dmg"]],
        windows_setup=found[expected["windows_setup"]],
        windows_zip=found[expected["windows_zip"]],
        linux_deb=found[expected["linux_deb"]],
    )


def render_homebrew_cask(hashes: ReleaseHashes) -> str:
    """生成 `solen-app/homebrew-tap` 的 `Casks/solen.rb`。"""
    return (
        'cask "solen" do\n'
        f'  version "{hashes.version}"\n'
        f'  sha256 "{hashes.macos_dmg}"\n'
        "\n"
        f'  url "https://github.com/{REPO}/releases/download/v#{{version}}/Solen_#{{version}}_aarch64.dmg"\n'
        '  name "Solen"\n'
        '  desc "Video-first native desktop downloader built with Rust and GPUI"\n'
        f'  homepage "https://github.com/{REPO}"\n'
        "\n"
        "  livecheck do\n"
        "    url :url\n"
        "    strategy :github_latest\n"
        "  end\n"
        "\n"
        "  auto_updates true\n"
        "  depends_on arch: :arm64\n"
        "  depends_on :macos\n"
        "\n"
        '  app "Solen.app"\n'
        "\n"
        "  zap trash: [\n"
        '    "~/Library/Application Support/solen",\n'
        '    "~/Library/Caches/io.github.solen-app.solen",\n'
        '    "~/Library/Caches/solen",\n'
        '    "~/Library/HTTPStorages/io.github.solen-app.solen",\n'
        '    "~/Library/HTTPStorages/solen.binarycookies",\n'
        '    "~/Library/Preferences/io.github.solen-app.solen.plist",\n'
        '    "~/Library/Preferences/solen.plist",\n'
        '    "~/Library/WebKit/io.github.solen-app.solen",\n'
        '    "~/Library/WebKit/solen",\n'
        "  ]\n"
        "end\n"
    )


def render_scoop_manifest(hashes: ReleaseHashes) -> str:
    """生成 `solen-app/scoop-bucket` 的 `bucket/solen.json`。

    使用官方便携 ZIP（已随带 App-Local MSVC 运行库 DLL），`persist` 持久化 `data` 目录，
    并在 `post_install` 将 `.solen-managed-by` 置为 `scoop` 防止应用内覆盖安装破坏 Scoop 目录结构。
    """
    manifest = {
        "version": hashes.version,
        "description": "Video-first native desktop downloader built with Rust and GPUI",
        "homepage": f"https://github.com/{REPO}",
        "license": "MIT",
        "architecture": {
            "64bit": {
                "url": f"https://github.com/{REPO}/releases/download/v{hashes.version}/solen_{hashes.version}_x64.zip",
                "hash": hashes.windows_zip,
            },
        },
        "bin": "solen.exe",
        "shortcuts": [["solen.exe", "Solen"]],
        "persist": "data",
        "post_install": [
            'Set-Content -Path "$dir\\.solen-managed-by" -Value "scoop" -Encoding ascii -NoNewline',
        ],
        "checkver": "github",
        "autoupdate": {
            "architecture": {
                "64bit": {
                    "url": f"https://github.com/{REPO}/releases/download/v$version/solen_$version_x64.zip",
                    "hash": {
                        "url": "$baseurl/SHA256SUMS",
                    },
                },
            },
        },
    }
    return json.dumps(manifest, indent=4, ensure_ascii=False) + "\n"


def render_winget_manifests(hashes: ReleaseHashes) -> dict[str, str]:
    """生成 `microsoft/winget-pkgs` 所需的四份 1.28.0 清单文件。"""
    ver = hashes.version
    sha_upper = hashes.windows_setup.upper()
    release_url = f"https://github.com/{REPO}/releases/tag/v{ver}"
    installer_url = f"https://github.com/{REPO}/releases/download/v{ver}/solen_{ver}_x64-setup.exe"

    version_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        "PackageIdentifier: Solen.Solen\n"
        f"PackageVersion: {ver}\n"
        "DefaultLocale: en-US\n"
        "ManifestType: version\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    installer_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        "PackageIdentifier: Solen.Solen\n"
        f"PackageVersion: {ver}\n"
        "InstallerLocale: en-US\n"
        "InstallerType: inno\n"
        "Scope: user\n"
        "InstallModes:\n"
        "- interactive\n"
        "- silent\n"
        "- silentWithProgress\n"
        "UpgradeBehavior: install\n"
        "ProductCode: io.github.solen-app.solen_is1\n"
        "AppsAndFeaturesEntries:\n"
        "- DisplayName: Solen\n"
        f"  DisplayVersion: '{ver}'\n"
        "  Publisher: Solen\n"
        "  ProductCode: io.github.solen-app.solen_is1\n"
        "  InstallerType: inno\n"
        "Installers:\n"
        "- Architecture: x64\n"
        f"  InstallerUrl: {installer_url}\n"
        f"  InstallerSha256: {sha_upper}\n"
        "ManifestType: installer\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    en_locale_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        "PackageIdentifier: Solen.Solen\n"
        f"PackageVersion: {ver}\n"
        "PackageLocale: en-US\n"
        "Publisher: Solen\n"
        f"PublisherUrl: https://github.com/{REPO}\n"
        f"PublisherSupportUrl: https://github.com/{REPO}/issues\n"
        "PackageName: Solen\n"
        f"PackageUrl: https://github.com/{REPO}\n"
        "License: MIT\n"
        f"LicenseUrl: https://github.com/{REPO}/blob/main/LICENSE\n"
        "ShortDescription: Video-first native desktop downloader built with Rust and GPUI\n"
        "Moniker: solen\n"
        "Tags:\n"
        "- bittorrent\n"
        "- download-manager\n"
        "- downloader\n"
        "- hls\n"
        "- m3u8\n"
        "- video\n"
        f"ReleaseNotesUrl: {release_url}\n"
        "ManifestType: defaultLocale\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    zh_locale_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.locale.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        "PackageIdentifier: Solen.Solen\n"
        f"PackageVersion: {ver}\n"
        "PackageLocale: zh-CN\n"
        "Publisher: Solen\n"
        f"PublisherUrl: https://github.com/{REPO}\n"
        f"PublisherSupportUrl: https://github.com/{REPO}/issues\n"
        "PackageName: Solen\n"
        f"PackageUrl: https://github.com/{REPO}\n"
        "License: MIT\n"
        f"LicenseUrl: https://github.com/{REPO}/blob/main/LICENSE\n"
        "ShortDescription: 围绕视频打造的跨平台原生桌面下载器（HLS、直链分段、磁力与插件）\n"
        f"ReleaseNotesUrl: {release_url}\n"
        "ManifestType: locale\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    return {
        "Solen.Solen.yaml": version_yaml,
        "Solen.Solen.installer.yaml": installer_yaml,
        "Solen.Solen.locale.en-US.yaml": en_locale_yaml,
        "Solen.Solen.locale.zh-CN.yaml": zh_locale_yaml,
    }


def write_all(hashes: ReleaseHashes, out_dir: Path) -> list[Path]:
    """将三家包管理器清单写出至 `out_dir` 下各自子目录并返回写入路径列表。"""
    files: dict[Path, str] = {
        out_dir / "homebrew" / "Casks" / "solen.rb": render_homebrew_cask(hashes),
        out_dir / "scoop" / "bucket" / "solen.json": render_scoop_manifest(hashes),
    }
    winget_dir = out_dir / "winget" / "manifests" / "s" / "Solen" / "Solen" / hashes.version
    for name, content in render_winget_manifests(hashes).items():
        files[winget_dir / name] = content

    written: list[Path] = []
    for path, content in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")
        written.append(path)
    return written


def main(argv: list[str] | None = None) -> int:
    """命令行入口：`render --version <ver> --sums <SHA256SUMS> --out <dir>`。"""
    parser = argparse.ArgumentParser(description="生成 Homebrew Tap、Scoop Bucket 与 WinGet 发布清单")
    sub = parser.add_subparsers(dest="command", required=True)
    render_cmd = sub.add_parser("render", help="按 SHA256SUMS 渲染全部包管理器清单")
    render_cmd.add_argument("--version", required=True, help="正式版本号（如 0.6.1）")
    render_cmd.add_argument("--sums", type=Path, required=True, help="SHA256SUMS 文件路径")
    render_cmd.add_argument("--out", type=Path, required=True, help="输出根目录")
    args = parser.parse_args(argv)

    if args.command == "render":
        text = args.sums.read_text(encoding="utf-8")
        hashes = parse_sha256sums(text, args.version)
        written = write_all(hashes, args.out)
        for path in written:
            sys.stdout.write(f"{path}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
