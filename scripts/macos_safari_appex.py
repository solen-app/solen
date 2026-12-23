"""构建并嵌入 macOS `Solen.app` 内置 Safari Web Extension（`SolenSafariExtension.appex`）。

流程：
1. 读取 `packaging/macos/safari-extension/lock.json` 中锁定的 `solen-app/extension` 提交哈希与确定性
   `solen-extension-safari.zip` SHA-256；
2. 优先复用本地缓存（或显式指定的 `--extension-dir` / `--safari-zip`），否则从 GitHub 拉取锁定提交归档，
   **仅读取静态 `src/` 文件在本地执行确定性打包（绝不执行远程归档中的任何脚本）**，并强校验 SHA-256 完全一致；
3. 使用本机 Xcode 工具链编译 `packaging/macos/safari-extension/SafariWebExtensionHandler.swift` 生成 App Extension
   二进制（入口 `_NSExtensionMain`），写入 `Info.plist` 与解包后的 Web Extension 静态资源，原子嵌入
   `Solen.app/Contents/PlugIns/SolenSafariExtension.appex`。

脚本仅依赖 Python 标准库，确保在无虚拟环境的 `cargo-packager` 钩子与 GitHub Actions `macos-*` 环境下开箱即用。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import plistlib
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any, cast

ROOT = Path(__file__).resolve().parent.parent
SAFARI_DIR = ROOT / "packaging" / "macos" / "safari-extension"
LOCK_PATH = SAFARI_DIR / "lock.json"
SWIFT_SOURCE = SAFARI_DIR / "SafariWebExtensionHandler.swift"
ENTITLEMENTS_PATH = SAFARI_DIR / "SolenSafariExtension.entitlements"
CACHE_DIR = ROOT / "target" / "safari-extension-cache"

APPEX_NAME = "SolenSafariExtension.appex"
APPEX_EXECUTABLE = "SolenSafariExtension"
APPEX_BUNDLE_ID = "io.github.solen-app.solen.safari-extension"
APPEX_PRINCIPAL_CLASS = "SafariWebExtensionHandler"
DEFAULT_MIN_MACOS = "11.0"
DOWNLOAD_ATTEMPTS = 5
STEP_TIMEOUT = 300
XCODE_DEVELOPER_FALLBACK = Path("/Applications/Xcode.app/Contents/Developer")
GIT_SHA_HEX_LEN = 40
SHA256_HEX_LEN = 64
UNIX_SYMLINK_MODE = 0o120000
MANIFEST_V3 = 3
ZIP_FIXED_TIME = (2026, 1, 1, 0, 0, 0)
MANIFEST_SOURCE_FILES = (
    "manifest.chromium.json",
    "manifest.firefox.json",
    "manifest.safari.json",
)


@dataclass(frozen=True)
class EmbedOptions:
    """构建与嵌入 `.appex` 时的可选覆盖项。"""

    lock_path: Path = LOCK_PATH
    swift_source: Path = SWIFT_SOURCE
    cache_dir: Path = CACHE_DIR
    extension_dir: Path | None = None
    safari_zip: Path | None = None
    arch: str | None = None


@dataclass(frozen=True)
class ExtensionLock:
    """锁定的 `solen-app/extension` 版本与 Safari 产物哈希。"""

    repo: str
    version: str
    commit: str
    safari_zip_sha256: str


def sha256_bytes(data: bytes) -> str:
    """计算字节串的小写十六进制 SHA-256 摘要。"""
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    """计算文件的小写十六进制 SHA-256 摘要。"""
    return sha256_bytes(path.read_bytes())


def load_lock(lock_path: Path = LOCK_PATH) -> ExtensionLock:
    """读取并校验 `lock.json`。"""
    raw: Any = json.loads(lock_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        msg = f"{lock_path} 顶层必须是 JSON 对象"
        raise TypeError(msg)
    data = cast("dict[str, Any]", raw)
    repo = str(data.get("repo") or "").strip()
    version = str(data.get("version") or "").strip()
    commit = str(data.get("commit") or "").strip().lower()
    digest = str(data.get("safari_zip_sha256") or "").strip().lower()
    if not repo or "/" not in repo:
        msg = f"{lock_path} 缺少合法 repo 字段：{repo!r}"
        raise ValueError(msg)
    if not version:
        msg = f"{lock_path} 缺少 version 字段"
        raise ValueError(msg)
    if len(commit) != GIT_SHA_HEX_LEN or not all(c in "0123456789abcdef" for c in commit):
        msg = f"{lock_path} 的 commit 必须是 {GIT_SHA_HEX_LEN} 位十六进制 SHA：{commit!r}"
        raise ValueError(msg)
    if len(digest) != SHA256_HEX_LEN or not all(c in "0123456789abcdef" for c in digest):
        msg = f"{lock_path} 的 safari_zip_sha256 必须是 {SHA256_HEX_LEN} 位十六进制 SHA-256：{digest!r}"
        raise ValueError(msg)
    return ExtensionLock(repo=repo, version=version, commit=commit, safari_zip_sha256=digest)


def _download_bytes(url: str) -> bytes:
    if not url.startswith("https://"):
        msg = f"仅允许从 https:// 下载锁定归档：{url!r}"
        raise ValueError(msg)
    request = urllib.request.Request(url, headers={"User-Agent": "solen-build"})
    for attempt in range(1, DOWNLOAD_ATTEMPTS):
        try:
            with urllib.request.urlopen(request, timeout=180) as response:
                return bytes(response.read())
        except OSError:
            time.sleep(attempt * 2)
    with urllib.request.urlopen(request, timeout=180) as response:
        return bytes(response.read())


def _safe_extract_tar_gz(archive_path: Path, dest_dir: Path) -> Path:
    """安全解压 GitHub 源码归档并防止路径穿越与符号链接注入，返回解压后的顶层仓库目录。"""
    dest_resolved = dest_dir.resolve()
    with tarfile.open(archive_path, "r:gz") as tf:
        members = tf.getmembers()
        for member in members:
            name = member.name
            if not name or name.startswith("/") or ".." in Path(name).parts:
                msg = f"归档包含非法路径：{name!r}"
                raise ValueError(msg)
            if member.issym() or member.islnk():
                msg = f"归档包含禁止的链接条目：{name!r}"
                raise ValueError(msg)
            target = (dest_resolved / name).resolve()
            if not target.is_relative_to(dest_resolved):
                msg = f"归档条目越界：{name!r}"
                raise ValueError(msg)
        tf.extractall(dest_resolved, members=members, filter="data")
    top_dirs = [p for p in sorted(dest_resolved.iterdir()) if p.is_dir()]
    if len(top_dirs) != 1:
        msg = f"归档顶层目录数量异常：期望 1 个，实际 {len(top_dirs)} 个"
        raise ValueError(msg)
    return top_dirs[0]


def build_safari_zip_from_repo(repo_dir: Path, out_dir: Path) -> Path:
    """仅读取扩展仓库 `src/` 静态文件生成确定性 Safari ZIP，严禁执行远程归档中的任何脚本代码。"""
    src_dir = repo_dir / "src"
    manifest_src = src_dir / "manifest.safari.json"
    if not src_dir.is_dir() or not manifest_src.is_file():
        msg = f"扩展仓库缺少 src/ 或 manifest.safari.json：{src_dir}"
        raise FileNotFoundError(msg)

    out_dir.mkdir(parents=True, exist_ok=True)
    zip_path = out_dir / "solen-extension-safari.zip"

    entries: dict[str, bytes] = {"manifest.json": manifest_src.read_bytes()}
    for item in sorted(src_dir.rglob("*")):
        if item.is_dir():
            continue
        if item.is_symlink():
            msg = f"扩展源码包含禁止的符号链接：{item}"
            raise ValueError(msg)
        rel = item.relative_to(src_dir)
        if rel.name in MANIFEST_SOURCE_FILES:
            continue
        entries[rel.as_posix()] = item.read_bytes()

    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for rel_posix in sorted(entries):
            info = zipfile.ZipInfo(rel_posix, date_time=ZIP_FIXED_TIME)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o644 << 16
            zf.writestr(info, entries[rel_posix])
    return zip_path


def _verify_zip_digest(zip_path: Path, expected_sha256: str) -> None:
    actual = sha256_file(zip_path)
    if actual != expected_sha256:
        msg = f"Safari 扩展资源包 SHA-256 校验失败：期望 {expected_sha256}，实际 {actual}（{zip_path}）"
        raise ValueError(msg)


def resolve_safari_zip(
    lock: ExtensionLock,
    *,
    cache_dir: Path = CACHE_DIR,
    extension_dir: Path | None = None,
    safari_zip: Path | None = None,
) -> Path:
    """获取并通过 SHA-256 强校验锁定的确定性 Safari Web Extension ZIP 包。"""
    if safari_zip is not None:
        _verify_zip_digest(safari_zip, lock.safari_zip_sha256)
        return safari_zip

    cache_dir.mkdir(parents=True, exist_ok=True)
    cached_zip = cache_dir / f"solen-extension-safari-{lock.commit[:12]}.zip"
    if cached_zip.is_file() and sha256_file(cached_zip) == lock.safari_zip_sha256:
        return cached_zip

    with tempfile.TemporaryDirectory(prefix="solen-safari-ext-") as scratch:
        scratch_path = Path(scratch)
        out_dir = scratch_path / "dist"
        if extension_dir is not None:
            built_zip = build_safari_zip_from_repo(extension_dir, out_dir)
        else:
            archive_url = f"https://github.com/{lock.repo}/archive/{lock.commit}.tar.gz"
            archive_path = scratch_path / f"{lock.commit}.tar.gz"
            archive_path.write_bytes(_download_bytes(archive_url))
            extracted_repo = _safe_extract_tar_gz(archive_path, scratch_path / "src")
            built_zip = build_safari_zip_from_repo(extracted_repo, out_dir)

        _verify_zip_digest(built_zip, lock.safari_zip_sha256)
        tmp_cache = cache_dir / f".{cached_zip.name}.{os.getpid()}.tmp"
        shutil.copy2(built_zip, tmp_cache)
        tmp_cache.replace(cached_zip)
    return cached_zip


def _sdk_has_safari_services(developer_dir: str | None) -> bool:
    env = os.environ.copy()
    if developer_dir is not None:
        env["DEVELOPER_DIR"] = developer_dir
    done = subprocess.run(
        ["xcrun", "--show-sdk-path", "--sdk", "macosx"],
        env=env,
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    if done.returncode != 0:
        return False
    sdk_path = Path(done.stdout.strip())
    return (sdk_path / "System" / "Library" / "Frameworks" / "SafariServices.framework").exists()


def resolve_xcode_developer_dir() -> str | None:
    """返回包含 `SafariServices.framework` 的 `DEVELOPER_DIR`（默认环境已具备时返回 `None`）。"""
    explicit = os.environ.get("DEVELOPER_DIR")
    if explicit:
        if _sdk_has_safari_services(explicit):
            return explicit
        msg = f"已设置的 DEVELOPER_DIR ({explicit}) 缺少 SafariServices.framework"
        raise RuntimeError(msg)
    if _sdk_has_safari_services(None):
        return None
    if XCODE_DEVELOPER_FALLBACK.is_dir() and _sdk_has_safari_services(str(XCODE_DEVELOPER_FALLBACK)):
        return str(XCODE_DEVELOPER_FALLBACK)
    msg = "未找到包含 SafariServices.framework 的 macOS SDK（请安装完整 Xcode.app 或设置 DEVELOPER_DIR）"
    raise RuntimeError(msg)


def compile_appex_binary(
    swift_source: Path,
    output_binary: Path,
    *,
    arch: str | None = None,
    min_macos: str = DEFAULT_MIN_MACOS,
    developer_dir: str | None = None,
) -> None:
    """使用 Xcode `swiftc` 编译 Safari App Extension 主可执行文件（入口 `_NSExtensionMain`）。"""
    target_arch = arch or platform.machine()
    if target_arch not in {"arm64", "x86_64"}:
        msg = f"不支持的 macOS 架构：{target_arch!r}"
        raise ValueError(msg)
    output_binary.parent.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    if developer_dir is not None:
        env["DEVELOPER_DIR"] = developer_dir
    cmd = [
        "xcrun",
        "swiftc",
        "-parse-as-library",
        "-O",
        "-module-name",
        APPEX_EXECUTABLE,
        "-target",
        f"{target_arch}-apple-macosx{min_macos}",
        "-framework",
        "Foundation",
        "-framework",
        "SafariServices",
        "-Xlinker",
        "-e",
        "-Xlinker",
        "_NSExtensionMain",
        "-o",
        str(output_binary),
        str(swift_source),
    ]
    done = subprocess.run(cmd, env=env, capture_output=True, text=True, check=False, timeout=STEP_TIMEOUT)
    if done.returncode != 0:
        msg = f"编译 {swift_source.name} 失败：{done.stderr.strip() or done.stdout.strip()}"
        raise RuntimeError(msg)


def extract_safari_resources(zip_path: Path, resources_dir: Path) -> None:
    """安全解压确定性 Safari Web Extension ZIP 包到 `.appex/Contents/Resources/`。"""
    if resources_dir.exists():
        shutil.rmtree(resources_dir)
    resources_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = resources_dir.resolve()
    with zipfile.ZipFile(zip_path, "r") as zf:
        for info in zf.infolist():
            name = info.filename
            if not name or name.startswith("/") or ".." in Path(name).parts:
                msg = f"扩展包包含非法条目路径：{name!r}"
                raise ValueError(msg)
            # 拒绝符号链接（Unix mode 0120000）
            mode = (info.external_attr >> 16) & 0o170000
            if mode == UNIX_SYMLINK_MODE:
                msg = f"扩展包包含禁止的符号链接：{name!r}"
                raise ValueError(msg)
            if info.is_dir():
                continue
            target = (dest_resolved / name).resolve()
            if not target.is_relative_to(dest_resolved):
                msg = f"扩展包条目越界：{name!r}"
                raise ValueError(msg)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(zf.read(info))

    manifest_path = resources_dir / "manifest.json"
    if not manifest_path.is_file():
        msg = f"解压后的 Safari 资源缺少 manifest.json：{manifest_path}"
        raise FileNotFoundError(msg)
    manifest_raw: Any = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(manifest_raw, dict):
        msg = f"Safari manifest.json 顶层不是 JSON 对象：{manifest_path}"
        raise TypeError(msg)
    manifest = cast("dict[str, Any]", manifest_raw)
    if manifest.get("manifest_version") != MANIFEST_V3:
        msg = f"Safari manifest.json 无效或非 MV3：{manifest_path}"
        raise ValueError(msg)


def build_appex_info_plist(
    *,
    short_version: str,
    bundle_version: str,
    min_macos: str = DEFAULT_MIN_MACOS,
) -> bytes:
    """生成符合 Apple Safari Web Extension 规范的 `Contents/Info.plist` XML 字节。"""
    plist: dict[str, Any] = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": "Solen",
        "CFBundleExecutable": APPEX_EXECUTABLE,
        "CFBundleIdentifier": APPEX_BUNDLE_ID,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "Solen Safari Extension",
        "CFBundlePackageType": "XPC!",
        "CFBundleShortVersionString": short_version,
        "CFBundleVersion": bundle_version,
        "LSMinimumSystemVersion": min_macos,
        "NSHumanReadableCopyright": "Copyright © Solen maintainers",
        "NSExtension": {
            "NSExtensionPointIdentifier": "com.apple.Safari.web-extension",
            "NSExtensionPrincipalClass": APPEX_PRINCIPAL_CLASS,
        },
    }
    return plistlib.dumps(plist, fmt=plistlib.FMT_XML, sort_keys=True)


def read_host_app_versions(app_bundle: Path) -> tuple[str, str, str]:
    """从 `Solen.app/Contents/Info.plist` 读取 `(short_version, bundle_version, min_macos)`。"""
    info_plist = app_bundle / "Contents" / "Info.plist"
    if not info_plist.is_file():
        msg = f"缺少主应用 Info.plist：{info_plist}"
        raise FileNotFoundError(msg)
    raw: Any = plistlib.loads(info_plist.read_bytes())
    if not isinstance(raw, dict):
        msg = f"主应用 Info.plist 格式无效：{info_plist}"
        raise TypeError(msg)
    info = cast("dict[str, Any]", raw)
    short_ver = str(info.get("CFBundleShortVersionString") or "0.0.0").strip()
    bundle_ver = str(info.get("CFBundleVersion") or short_ver).strip()
    min_macos = str(info.get("LSMinimumSystemVersion") or DEFAULT_MIN_MACOS).strip()
    return short_ver, bundle_ver, min_macos


def embed_safari_appex(app_bundle: Path, options: EmbedOptions | None = None) -> Path:
    """构建并将 `SolenSafariExtension.appex` 原子嵌入 `Solen.app/Contents/PlugIns/`。"""
    opts = options or EmbedOptions()
    if sys.platform != "darwin":
        msg = "embed_safari_appex 仅支持在 macOS 上运行"
        raise RuntimeError(msg)
    if not app_bundle.is_dir():
        msg = f"主应用包不存在：{app_bundle}"
        raise FileNotFoundError(msg)
    if not opts.swift_source.is_file():
        msg = f"缺少 Swift 桥接源码：{opts.swift_source}"
        raise FileNotFoundError(msg)

    lock = load_lock(opts.lock_path)
    ext_dir_override = opts.extension_dir
    if ext_dir_override is None and os.environ.get("SOLEN_EXTENSION_DIR"):
        ext_dir_override = Path(os.environ["SOLEN_EXTENSION_DIR"])
    zip_override = opts.safari_zip
    if zip_override is None and os.environ.get("SOLEN_SAFARI_EXT_ZIP"):
        zip_override = Path(os.environ["SOLEN_SAFARI_EXT_ZIP"])

    verified_zip = resolve_safari_zip(
        lock,
        cache_dir=opts.cache_dir,
        extension_dir=ext_dir_override,
        safari_zip=zip_override,
    )
    short_ver, bundle_ver, min_macos = read_host_app_versions(app_bundle)
    developer_dir = resolve_xcode_developer_dir()

    plugins_dir = app_bundle / "Contents" / "PlugIns"
    plugins_dir.mkdir(parents=True, exist_ok=True)
    target_appex = plugins_dir / APPEX_NAME

    staging_root = Path(tempfile.mkdtemp(prefix=".solen-appex-", dir=plugins_dir))
    try:
        staged_appex = staging_root / APPEX_NAME
        contents_dir = staged_appex / "Contents"
        macos_dir = contents_dir / "MacOS"
        resources_dir = contents_dir / "Resources"
        macos_dir.mkdir(parents=True, exist_ok=True)

        compile_appex_binary(
            opts.swift_source,
            macos_dir / APPEX_EXECUTABLE,
            arch=opts.arch,
            min_macos=min_macos,
            developer_dir=developer_dir,
        )
        extract_safari_resources(verified_zip, resources_dir)
        (contents_dir / "Info.plist").write_bytes(
            build_appex_info_plist(
                short_version=short_ver,
                bundle_version=bundle_ver,
                min_macos=min_macos,
            )
        )

        if target_appex.exists():
            shutil.rmtree(target_appex)
        staged_appex.replace(target_appex)
    finally:
        if staging_root.exists():
            shutil.rmtree(staging_root)
    return target_appex


def main(argv: list[str] | None = None) -> int:
    """命令行入口：`verify-lock`、`prepare` 或 `embed <Solen.app>`。"""
    parser = argparse.ArgumentParser(description="构建并嵌入 Solen macOS Safari Web Extension (.appex)")
    sub = parser.add_subparsers(dest="cmd", required=True)

    sub.add_parser("verify-lock", help="校验 lock.json 与 entitlements 结构合法性")

    prepare_p = sub.add_parser("prepare", help="提前拉取并按 SHA-256 强校验缓存 Safari 扩展静态资源包")
    prepare_p.add_argument("--extension-dir", type=Path, default=None, help="可选：本地 solen-app/extension 仓库路径")
    prepare_p.add_argument(
        "--safari-zip", type=Path, default=None, help="可选：已构建的 solen-extension-safari.zip 路径"
    )

    embed_p = sub.add_parser("embed", help="编译并嵌入 SolenSafariExtension.appex 到指定 .app 包")
    embed_p.add_argument("app", type=Path, help="目标 Solen.app 路径")
    embed_p.add_argument("--extension-dir", type=Path, default=None, help="可选：本地 solen-app/extension 仓库路径")
    embed_p.add_argument("--safari-zip", type=Path, default=None, help="可选：已构建的 solen-extension-safari.zip 路径")
    embed_p.add_argument("--arch", type=str, default=None, help="可选：目标架构（arm64 或 x86_64）")

    args = parser.parse_args(argv)
    if args.cmd == "verify-lock":
        lock = load_lock()
        if not ENTITLEMENTS_PATH.is_file():
            msg = f"缺少 entitlements 文件：{ENTITLEMENTS_PATH}"
            raise FileNotFoundError(msg)
        if not SWIFT_SOURCE.is_file():
            msg = f"缺少 Swift 源码：{SWIFT_SOURCE}"
            raise FileNotFoundError(msg)
        sys.stdout.write(
            json.dumps(
                {
                    "repo": lock.repo,
                    "version": lock.version,
                    "commit": lock.commit,
                    "safari_zip_sha256": lock.safari_zip_sha256,
                },
                ensure_ascii=False,
            )
            + "\n"
        )
        return 0
    if args.cmd == "prepare":
        lock = load_lock()
        cached = resolve_safari_zip(
            lock,
            extension_dir=args.extension_dir,
            safari_zip=args.safari_zip,
        )
        sys.stdout.write(f"macos_safari_appex: 已校验并缓存 {cached}\n")
        return 0
    if args.cmd == "embed":
        appex = embed_safari_appex(
            args.app,
            EmbedOptions(
                extension_dir=args.extension_dir,
                safari_zip=args.safari_zip,
                arch=args.arch,
            ),
        )
        sys.stdout.write(f"macos_safari_appex: 已嵌入 {appex}\n")
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
