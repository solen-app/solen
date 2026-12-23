"""随应用带的内置全格式播放器内核（官方 mpv 发布构建）。

下载并按 SHA-256 强校验官方 mpv 发布包，裁剪掉图标、文档、注册脚本与旧签名外壳，仅保留运行时所需可执行文件与动态库，
放到 third_party/player/dist/ 供桌面端开发态直接调用与各平台打包器随包分发：
- macOS（aarch64-apple-darwin）：提取官方 mpv.app 中的 MacOS/mpv、MacOS/lib/*.dylib、Frameworks/libMoltenVK.dylib 与
  Resources/vulkan/icd.d/MoltenVK_icd.json（不嵌套 .app bundle，由 scripts/macos_sign.py 自动逐个签名与公证）；
- Windows（x86_64-pc-windows-msvc、aarch64-pc-windows-msvc）：提取官方自包含的 mpv.exe 与 vulkan-1.dll，
  随安装包与便携 ZIP 落盘至 player/；
- Linux（x86_64-unknown-linux-gnu、aarch64-unknown-linux-gnu）：.deb / .rpm 软件包声明依赖或推荐发行版原生 mpv
  （匹配宿主图形、音频与硬件解码），dist/ 中仅写入标记文件供打包资源列表统一打包。

只备本机（rustc 的 host）这个目标。下载缓存放在 third_party/player/build/，随附许可证原文在
third_party/player/licenses/。
"""

from __future__ import annotations

import hashlib
import io
import os
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request
import zipfile
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
BUILD = ROOT / "third_party/player/build"
DIST = ROOT / "third_party/player/dist"
# 构建期校验标记单独存放在 meta/，绝不放入 dist/ 被打入三端安装包
META = ROOT / "third_party/player/meta"
MARKER = META / ".solen-player"

# 上游官方 mpv 发布版本（https://github.com/mpv-player/mpv/releases/tag/v0.42.0，2026-11-05）
MPV_VERSION = "0.42.0"
MPV_RELEASE_TAG = f"v{MPV_VERSION}"
# 下载失败重试次数
ATTEMPTS = 5


class Target(NamedTuple):
    """一个发布平台的播放器内核包信息。"""

    # bundled 为随包自带二进制；system 为由系统包管理器（如 Debian depends）提供
    mode: str
    asset: str | None
    sha256: str | None
    # 解开后相对于 dist 的可执行文件路径（system 模式为 None）
    executable: str | None


TARGETS: dict[str, Target] = {
    "aarch64-apple-darwin": Target(
        mode="bundled",
        asset=f"mpv-{MPV_RELEASE_TAG}-macos-15-arm.zip",
        sha256="be1b8d2445e6880860869c080b8710dee189721f1fa4689840db6a2c10d7be69",
        executable="MacOS/mpv",
    ),
    "x86_64-pc-windows-msvc": Target(
        mode="bundled",
        asset=f"mpv-{MPV_RELEASE_TAG}-x86_64-pc-windows-msvc.zip",
        sha256="8dd69cbab079086765fa5d873c09513b2834b85d146c1301718a757e8c0595ef",
        executable="mpv.exe",
    ),
    "aarch64-pc-windows-msvc": Target(
        mode="bundled",
        asset=f"mpv-{MPV_RELEASE_TAG}-aarch64-pc-windows-msvc.zip",
        sha256="8e7d12a532dea783d891ee97eeee2c3c052be71e5644abad6dffb615396c035d",
        executable="mpv.exe",
    ),
    "x86_64-unknown-linux-gnu": Target(
        mode="system",
        asset=None,
        sha256=None,
        executable=None,
    ),
    "aarch64-unknown-linux-gnu": Target(
        mode="system",
        asset=None,
        sha256=None,
        executable=None,
    ),
}

# Windows 包内保留的文件（剔除 mpv-register.bat / mpv-unregister.bat / mpv.com）
WINDOWS_KEEP = ("mpv.exe", "vulkan-1.dll")

# macOS mpv.app/Contents/ 下保留的条目（剔除图标、Assets.car、旧签名与 Info.plist 等外壳）
MACOS_KEEP_PREFIXES = (
    "mpv.app/Contents/MacOS/mpv",
    "mpv.app/Contents/MacOS/lib/",
    "mpv.app/Contents/Frameworks/libMoltenVK.dylib",
    "mpv.app/Contents/Resources/vulkan/icd.d/MoltenVK_icd.json",
)


def host() -> str:
    """取 rustc 的 host 目标。"""
    output = subprocess.run(["rustc", "-vV"], stdout=subprocess.PIPE, encoding="utf-8", check=True).stdout
    for line in output.splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ")
    message = "rustc -vV 里没有 host"
    raise RuntimeError(message)


def sha256(data: bytes) -> str:
    """算出 `data` 的 SHA-256，小写十六进制。"""
    return hashlib.sha256(data).hexdigest()


def download(url: str) -> bytes:
    """下载 `url`，失败时退避重试至多 `ATTEMPTS` 次。"""
    request = urllib.request.Request(url, headers={"User-Agent": "solen-build"})
    for attempt in range(1, ATTEMPTS):
        try:
            with urllib.request.urlopen(request, timeout=180) as response:
                return bytes(response.read())
        except OSError:
            time.sleep(attempt * 2)
    with urllib.request.urlopen(request, timeout=180) as response:
        return bytes(response.read())


def fetch(url: str, expected: str, path: Path) -> bytes:
    """下载 `url` 到 `path` 并强校验 SHA-256；本地缓存已存在且哈希一致时直接复用。"""
    if path.exists():
        data = path.read_bytes()
        if sha256(data) == expected:
            return data
    data = download(url)
    actual = sha256(data)
    if actual != expected:
        message = f"{url} 的 SHA-256 是 {actual}，锁定的是 {expected}"
        raise RuntimeError(message)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return data


def _keep_macos_entry(normalized: str) -> bool:
    return any(
        normalized == prefix or (prefix.endswith("/") and normalized.startswith(prefix))
        for prefix in MACOS_KEEP_PREFIXES
    )


def _extract_tar_member(tar: tarfile.TarFile, member: tarfile.TarInfo, target_path: Path) -> None:
    if member.isdir():
        target_path.mkdir(parents=True, exist_ok=True)
    elif member.issym():
        target_path.parent.mkdir(parents=True, exist_ok=True)
        if target_path.exists() or target_path.is_symlink():
            target_path.unlink()
        target_path.symlink_to(member.linkname)
    elif member.isfile():
        extracted = tar.extractfile(member)
        if extracted is not None:
            target_path.parent.mkdir(parents=True, exist_ok=True)
            target_path.write_bytes(extracted.read())
            # 保证所有提取出的文件具备用户可写位（如上游 libMoltenVK.dylib 原始权限为 0444），
            # 防止后续 codesign 重签或清理目录时触发 PermissionError。
            target_path.chmod((member.mode & 0o777) | 0o600)


def extract_macos(archive_bytes: bytes, dest: Path) -> None:
    """从官方 macOS zip 内的 mpv.tar.gz 仅提取运行必需的 Mach-O、动态库与 MoltenVK ICD。"""
    with zipfile.ZipFile(io.BytesIO(archive_bytes)) as outer:
        tar_bytes = outer.read("mpv.tar.gz")
    with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:gz") as tar:
        for member in tar.getmembers():
            normalized = member.name.lstrip("./")
            if not _keep_macos_entry(normalized):
                continue
            rel = normalized.removeprefix("mpv.app/Contents/")
            if not rel or rel.endswith(".gitkeep"):
                continue
            _extract_tar_member(tar, member, dest / rel)
    required = [
        dest / "MacOS/mpv",
        dest / "Frameworks/libMoltenVK.dylib",
        dest / "Resources/vulkan/icd.d/MoltenVK_icd.json",
    ]
    missing = [str(p.relative_to(dest)) for p in required if not p.is_file()]
    if missing:
        message = f"macOS 播放器包缺少必要文件：{', '.join(missing)}"
        raise RuntimeError(message)
    if not list((dest / "MacOS/lib").glob("*.dylib")):
        message = "macOS 播放器包缺少 MacOS/lib/*.dylib"
        raise RuntimeError(message)
    (dest / "MacOS/mpv").chmod(0o755)
    for dylib in dest.rglob("*.dylib"):
        if dylib.is_file() and not dylib.is_symlink():
            dylib.chmod(0o755)


def extract_windows(archive_bytes: bytes, dest: Path) -> None:
    """从官方 Windows MSVC zip 仅提取 mpv.exe 与 vulkan-1.dll。"""
    dest.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(io.BytesIO(archive_bytes)) as archive:
        names = set(archive.namelist())
        missing = [name for name in WINDOWS_KEEP if name not in names]
        if missing:
            message = f"Windows 播放器包缺少必要文件：{', '.join(missing)}"
            raise RuntimeError(message)
        for name in WINDOWS_KEEP:
            out_path = dest / name
            out_path.write_bytes(archive.read(name))


def smoke_mpv(executable: Path) -> None:
    """验证提取出的 mpv 能正常输出版本号。"""
    completed = subprocess.run(
        [str(executable), "--version"],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    )
    banner = completed.stdout.splitlines()[0] if completed.stdout else ""
    if f"mpv {MPV_RELEASE_TAG}" not in banner:
        message = f"{executable} 输出版本 {banner!r}，期望包含 'mpv {MPV_RELEASE_TAG}'"
        raise RuntimeError(message)


def dir_size_bytes(directory: Path) -> int:
    """递归计算目录下所有普通文件总字节数。"""
    return sum(path.stat().st_size for path in directory.rglob("*") if path.is_file() and not path.is_symlink())


def present(triple: str) -> bool:
    """`triple` 用得上的播放器 dist 已备好：非发布平台直接视为就绪，发布平台核对标记与目标文件。"""
    target = TARGETS.get(triple)
    if target is None:
        return True
    env = META / "bundle.env"
    if not (
        MARKER.exists()
        and MARKER.read_bytes() == Path(__file__).read_bytes()
        and env.exists()
        and f"TARGET={triple}" in env.read_text(encoding="utf-8").splitlines()
    ):
        return False
    if target.executable is not None:
        return (DIST / target.executable).is_file()
    return DIST.is_dir()


def main() -> None:
    """为本机目标备好 third_party/player/dist；`--present` 时仅检查是否已备好。"""
    triple = host()
    if sys.argv[1:] == ["--present"]:
        if not present(triple):
            sys.stderr.write(f"{DIST} is not prepared by this {Path(__file__).name} for {triple}: run make player\n")
            raise SystemExit(1)
        return

    target = TARGETS.get(triple)
    if target is None:
        message = f"{triple} 不是应用发布的平台，没有随应用带的播放器内核"
        raise SystemExit(message)

    shutil.rmtree(DIST, ignore_errors=True)
    shutil.rmtree(META, ignore_errors=True)
    DIST.mkdir(parents=True)
    META.mkdir(parents=True)

    if target.mode == "bundled":
        if target.asset is None or target.sha256 is None or target.executable is None:
            message = f"{triple} 的 bundled 配置不完整"
            raise RuntimeError(message)
        url = f"https://github.com/mpv-player/mpv/releases/download/{MPV_RELEASE_TAG}/{target.asset}"
        archive_bytes = fetch(url, target.sha256, BUILD / target.asset)
        if triple == "aarch64-apple-darwin":
            extract_macos(archive_bytes, DIST)
        elif triple in {"x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"}:
            extract_windows(archive_bytes, DIST)
        else:
            message = f"未实现的打包提取逻辑：{triple}"
            raise RuntimeError(message)
        smoke_mpv(DIST / target.executable)
        size_mb = dir_size_bytes(DIST) / 1e6
    else:
        # Linux .deb 声明系统依赖 mpv，不随包附带二进制；保留极简说明文件供 cargo-packager 资源条目打包
        (DIST / "README.txt").write_text(
            "On Linux, Solen uses the system mpv package declared in the .deb dependencies.\n",
            encoding="utf-8",
        )
        size_mb = 0.0

    lines = [
        f"TARGET={triple}",
        f"MODE={target.mode}",
        f"MPV_VERSION={MPV_VERSION}",
        f"MPV_EXECUTABLE={target.executable or ''}",
    ]
    (META / "bundle.env").write_text("\n".join(lines) + "\n", encoding="utf-8")
    shutil.copyfile(Path(__file__), MARKER)
    # 仅输出 ASCII，避免 Windows 管道 ANSI 编码异常
    mode_desc = f"{size_mb:.1f} MB" if target.mode == "bundled" else "system-package (deb depends: mpv)"
    sys.stdout.write(f"{triple}: mpv {MPV_VERSION} ({mode_desc}){os.linesep}")


if __name__ == "__main__":
    main()
