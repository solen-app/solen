"""给 macOS 的安装包嵌入 Safari Web Extension（`.appex`）、签名、公证并钉上票据，再核对。

- `hook <app>`：cargo-packager 每打一种格式之前调（`before-each-package-command`）。打 dmg 之前：
  1. 将锁定版本的 `SolenSafariExtension.appex` 编译并嵌入 `<app>/Contents/PlugIns/`；
  2. 设了 `SOLEN_SIGN_IDENTITY` 时，按 Apple 嵌套 Bundle 规范由里到外签名（先签非 `.appex` Mach-O，再带
     `SolenSafariExtension.entitlements` 签 `.appex` 内部与 `.appex` bundle，最后签外层 `.app`，全部开启
     hardened runtime 与安全时间戳）、公证并钉上票据；未设 `SOLEN_SIGN_IDENTITY` 时（本机开发包）使用
     ad-hoc 签名（`-`）保证嵌套 `.appex` 与外层 `.app` 的签名结构完整可通过 `codesign --verify --deep --strict`。
  这次打包的格式里没有 app 时失败（cargo-packager 会在打 dmg 时重建 .app，签的就不是装进去的那个）。别的格式、别的
  平台什么也不做。
- `dmg <目录>`：cargo-packager 打完之后调（Makefile 的 package）。设了 `SOLEN_SIGN_IDENTITY` 时给 `<目录>` 里最新的
  Solen_*.dmg 签名、公证并钉上票据，再核对里面的 .app（含嵌套 `.appex`）与 dmg 本身；未设时什么也不做。

SOLEN_SIGN_IDENTITY 为 codesign 认的签名身份（钥匙串里证书的名字或其中一段，如 `Developer ID Application`）。设了时
SOLEN_NOTARY_PROFILE 必须也设：为 `xcrun notarytool store-credentials` 存进钥匙串的凭据的名字；为 `none` 时只签名不公证
（本机试用：包只能在签名的这台机器与认得这个证书的机器上直接打开），不是发版的包。凭据存在临时钥匙串（如 CI）时另设
SOLEN_NOTARY_KEYCHAIN 为该钥匙串文件的路径。任何一步失败、超时即以非 0 退出。
"""

import argparse
import importlib.util
import json
import os
import plistlib
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, NoReturn, cast

ROOT = Path(__file__).resolve().parent.parent
SAFARI_APPEX_NAME = "SolenSafariExtension.appex"
SAFARI_ENTITLEMENTS_PATH = ROOT / "packaging" / "macos" / "safari-extension" / "SolenSafariExtension.entitlements"
SAFARI_APPEX_SCRIPT = Path(__file__).resolve().parent / "macos_safari_appex.py"
MPV_REL_PATH = Path("Contents") / "Resources" / "player" / "MacOS" / "mpv"
MPV_ENTITLEMENTS_PATH = ROOT / "packaging" / "macos" / "mpv.entitlements"
MPV_SMOKE_EXPECTED = "59998"

# 一条命令的时限（秒）：签名、核对、挂载都在几秒内
STEP_TIMEOUT = 300
# 等公证的时限：苹果的队列通常几分钟，积压时可到一两个小时
NOTARY_WAIT = "2h"
NOTARY_TIMEOUT = 2 * 3600 + STEP_TIMEOUT
# SOLEN_NOTARY_PROFILE 取这个值时只签名不公证
NO_NOTARY = "none"
AD_HOC_IDENTITY = "-"

# Mach-O 与通用二进制（fat）文件开头的四个字节，大小端两种写法
MACHO_MAGICS = {
    bytes.fromhex(magic) for magic in ("feedface", "feedfacf", "cefaedfe", "cffaedfe", "cafebabe", "bebafeca")
}

# `.appex` 必须具备的最小沙盒权限，以及 Developer ID 无 Profile 分发下严禁出现的受限/调试权限
REQUIRED_APPEX_ENTITLEMENTS = (
    "com.apple.security.app-sandbox",
    "com.apple.security.network.client",
)
FORBIDDEN_APPEX_ENTITLEMENTS = (
    "com.apple.security.get-task-allow",
    "com.apple.security.application-groups",
)
# 内置 mpv 链接 libluajit 运行 solen_osc.lua，在 Hardened Runtime 下必须声明最小 JIT 权限
REQUIRED_MPV_ENTITLEMENTS = (
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.allow-unsigned-executable-memory",
)


def fail(message: str) -> NoReturn:
    """报错退出。"""
    sys.stderr.write(f"macos_sign: {message}\n")
    sys.exit(1)


def run(
    *args: str,
    timeout: int = STEP_TIMEOUT,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    """跑 `args`（`timeout` 秒为限）；退出码不为 0 或超时时带上它的输出报错退出。"""
    try:
        done = subprocess.run(args, capture_output=True, text=True, check=False, timeout=timeout, env=env)
    except subprocess.TimeoutExpired:
        fail(f"{' '.join(args)} 超过 {timeout} 秒没完成")
    if done.returncode != 0:
        fail(f"{' '.join(args)} 失败（{done.returncode}）：{done.stderr.strip() or done.stdout.strip()}")
    return done


def said(*args: str) -> str:
    """跑 `args`，返回它说的（标准输出与标准错误：codesign、spctl 的结果写在标准错误上）。"""
    done = run(*args)
    return done.stdout + done.stderr


def sign(
    path: Path,
    identity: str,
    *,
    runtime: bool,
    entitlements: Path | None = None,
) -> None:
    """用 `identity` 签 `path`；非 ad-hoc 时带时间戳，`runtime` 开 hardened runtime，`entitlements` 绑权限表。"""
    args = ["codesign", "--force", "--sign", identity]
    if identity != AD_HOC_IDENTITY:
        args.append("--timestamp")
    if runtime:
        args += ["--options", "runtime"]
    if entitlements is not None:
        args += ["--entitlements", str(entitlements)]
    run(*args, str(path))


def nested_appex_bundles(app: Path) -> list[Path]:
    """返回 `app/Contents/PlugIns/` 下全部嵌套 `.appex` 目录，深的在前。"""
    plugins = app / "Contents" / "PlugIns"
    if not plugins.is_dir():
        return []
    found = [p for p in plugins.rglob("*.appex") if p.is_dir() and not p.is_symlink()]
    return sorted(found, key=lambda path: len(path.parts), reverse=True)


def _is_inside_any(path: Path, parents: list[Path]) -> bool:
    return any(path == parent or parent in path.parents for parent in parents)


def machos(root: Path, *, exclude_dirs: list[Path] | None = None) -> list[Path]:
    """`root` 里的 Mach-O 文件，深的在前（由里到外签）；可排除已单独作为嵌套 bundle 签名的目录。"""
    excluded = exclude_dirs or []
    found: list[Path] = []
    for path in root.rglob("*"):
        if path.is_file() and not path.is_symlink():
            if _is_inside_any(path, excluded):
                continue
            with path.open("rb") as file:
                if file.read(4) in MACHO_MAGICS:
                    found.append(path)
    return sorted(found, key=lambda path: len(path.parts), reverse=True)


def entitlements_for_appex(appex: Path) -> Path | None:
    """返回指定 `.appex` 对应的 entitlements 文件路径。"""
    if appex.name == SAFARI_APPEX_NAME:
        ent = SAFARI_ENTITLEMENTS_PATH
        if not ent.is_file():
            fail(f"缺少 {appex.name} 的 entitlements 文件：{ent}")
        return ent
    return None


def _embed_safari_appex(app: Path) -> Path:
    """在 `python -I` 隔离模式下按绝对路径加载同级 `macos_safari_appex.py` 并嵌入 `.appex`。"""
    spec = importlib.util.spec_from_file_location("macos_safari_appex", SAFARI_APPEX_SCRIPT)
    if spec is None or spec.loader is None:
        fail(f"无法加载 {SAFARI_APPEX_SCRIPT}")
    module = importlib.util.module_from_spec(spec)
    sys.modules.setdefault("macos_safari_appex", module)
    spec.loader.exec_module(module)
    embed_fn = getattr(module, "embed_safari_appex", None)
    if not callable(embed_fn):
        fail(f"{SAFARI_APPEX_SCRIPT} 缺少 embed_safari_appex")
    result = embed_fn(app)
    if not isinstance(result, Path):
        fail("embed_safari_appex 返回值不是 Path")
    return result


def entitlements_for_mpv() -> Path:
    """返回内置 mpv 对应的 entitlements 文件路径。"""
    if not MPV_ENTITLEMENTS_PATH.is_file():
        fail(f"缺少内置 mpv 的 entitlements 文件：{MPV_ENTITLEMENTS_PATH}")
    return MPV_ENTITLEMENTS_PATH


def _ensure_user_writable(path: Path) -> None:
    """确保 Mach-O 文件具备用户写权限，避免上游 0444 动态库导致 codesign 失败。"""
    if path.is_file() and not path.is_symlink():
        mode = path.stat().st_mode & 0o777
        if not (mode & 0o200):
            path.chmod(mode | 0o200)


def sign_app_bundle(app: Path, identity: str, *, runtime: bool) -> None:
    """严格按 Apple 嵌套 Bundle 规范由里到外签名 `app`（含 `Contents/PlugIns/*.appex`）。"""
    appexes = nested_appex_bundles(app)
    # 1. 签主包内除 `.appex` 外的 Mach-O（深度降序），跳过外层主可执行文件以免重复封签或与 bundle 签名冲突
    main_exe = app / "Contents" / "MacOS" / "solen"
    mpv_exe = app / MPV_REL_PATH
    for path in machos(app, exclude_dirs=appexes):
        if path == main_exe:
            continue
        _ensure_user_writable(path)
        ent = entitlements_for_mpv() if path == mpv_exe else None
        sign(path, identity, runtime=runtime, entitlements=ent)

    # 2. 由里到外签每个嵌套 `.appex`：先签其内部辅助 Mach-O，再用独立 entitlements 签 `.appex` bundle 本身
    for appex in appexes:
        appex_main = appex / "Contents" / "MacOS" / appex.stem
        for inner_macho in machos(appex):
            if inner_macho == appex_main:
                continue
            sign(inner_macho, identity, runtime=runtime)
        sign(appex, identity, runtime=runtime, entitlements=entitlements_for_appex(appex))

    # 3. 最后签外层 `.app` bundle（不加 --deep，避免冲掉内层 `.appex` 独立 entitlements）
    sign(app, identity, runtime=runtime)


def _check_entitlements(
    target: Path,
    *,
    required: tuple[str, ...],
    forbidden: tuple[str, ...] = (),
) -> None:
    raw_xml = run("codesign", "--display", "--entitlements", "-", "--xml", str(target)).stdout
    if not raw_xml.strip():
        fail(f"{target.name} 缺少嵌入的 entitlements")
    try:
        parsed: Any = plistlib.loads(raw_xml.encode("utf-8"))
    except (plistlib.InvalidFileException, ValueError, TypeError) as error:
        fail(f"解析 {target.name} entitlements 失败：{error}")
    if not isinstance(parsed, dict):
        fail(f"{target.name} entitlements 顶层必须是字典")
    ent_map = cast("dict[str, Any]", parsed)
    for key in required:
        if ent_map.get(key) is not True:
            fail(f"{target.name} 缺少必需 entitlement {key}=true")
    for key in forbidden:
        if key in ent_map:
            fail(f"{target.name} 包含禁止的 entitlement {key}（会导致公证或 amfid 失败）")


def _check_appex_entitlements(appex: Path) -> None:
    _check_entitlements(
        appex,
        required=REQUIRED_APPEX_ENTITLEMENTS,
        forbidden=FORBIDDEN_APPEX_ENTITLEMENTS,
    )


def _smoke_test_mpv(app: Path) -> None:
    """签后真实运行内置 mpv 并加载 LuaJIT 脚本，捕获 Hardened Runtime / 动态库签名失效导致的崩溃。"""
    mpv_exe = app / MPV_REL_PATH
    with tempfile.TemporaryDirectory() as scratch:
        scratch_dir = Path(scratch)
        sentinel = scratch_dir / "smoke.out"
        lua_script = scratch_dir / "smoke.lua"
        # 哨兵路径经环境变量传递，避免非 ASCII TMPDIR 下 JSON \uXXXX 转义与 LuaJIT（Lua 5.1）语法不兼容
        lua_script.write_text(
            'local mp = require("mp")\n'
            "local acc = 0\n"
            "for i = 1, 20000 do acc = acc + (i % 7) end\n"
            'local f = assert(io.open(assert(os.getenv("SOLEN_MPV_SMOKE_OUT")), "w"))\n'
            "f:write(tostring(acc))\n"
            "f:close()\n"
            'mp.command("quit 0")\n',
            encoding="utf-8",
        )
        smoke_env = {**os.environ, "SOLEN_MPV_SMOKE_OUT": str(sentinel)}
        run(
            str(mpv_exe),
            "--no-config",
            "--load-scripts=no",
            "--osc=no",
            "--ytdl=no",
            "--no-terminal",
            "--vo=null",
            "--ao=null",
            "--idle=yes",
            "--force-window=no",
            f"--script={lua_script}",
            timeout=STEP_TIMEOUT,
            env=smoke_env,
        )
        if not sentinel.is_file() or sentinel.read_text(encoding="utf-8").strip() != MPV_SMOKE_EXPECTED:
            fail(f"{mpv_exe} 签后冒烟未按预期执行 LuaJIT 脚本")


def notarize(path: Path, profile: str, keychain: str | None) -> None:
    """把 `path`（.app 或 .dmg）交给苹果公证、等结果，通过了即钉上票据；没通过时带上苹果的日志报错退出。"""
    keychain_args = ("--keychain", keychain) if keychain else ()
    with tempfile.TemporaryDirectory() as scratch:
        submitted = path
        if path.suffix == ".app":
            # .app 是目录，要先压成 zip；ditto 保留扩展属性与符号链接，同 Finder 的压缩
            submitted = Path(scratch) / f"{path.stem}.zip"
            run("ditto", "-c", "-k", "--keepParent", str(path), str(submitted))
        reply = run(
            "xcrun",
            "notarytool",
            "submit",
            str(submitted),
            "--keychain-profile",
            profile,
            *keychain_args,
            "--wait",
            "--timeout",
            NOTARY_WAIT,
            "--output-format",
            "json",
            timeout=NOTARY_TIMEOUT,
        ).stdout
    try:
        result = json.loads(reply)
    except json.JSONDecodeError:
        fail(f"notarytool 的回应不是 JSON：{reply}")
    status, submission = result.get("status"), result.get("id")
    if status == "In Progress":
        # 等到时限还没结论：苹果那边照样在做，还没有日志
        fail(f"{path.name} 等了 {NOTARY_WAIT} 还没公证完（提交 {submission}），稍后用 notarytool info 查")
    if status != "Accepted":
        log = said("xcrun", "notarytool", "log", str(submission), "--keychain-profile", profile, *keychain_args)
        fail(f"{path.name} 没通过公证（{status}）：{log}")
    run("xcrun", "stapler", "staple", str(path))


def _check_mpv(app: Path, *, require_runtime: bool) -> None:
    """核对内置 mpv 的签名、Hardened Runtime、JIT entitlements 及签后运行冒烟。"""
    mpv_exe = app / MPV_REL_PATH
    if not mpv_exe.is_file():
        fail(f"{app.name} 缺少内置播放器：{mpv_exe}")
    run("codesign", "--verify", "--strict", str(mpv_exe))
    if require_runtime:
        mpv_shown = said("codesign", "--display", "--verbose=2", str(mpv_exe))
        if "(runtime)" not in mpv_shown:
            fail(f"{mpv_exe.name} 没开 hardened runtime：{mpv_shown}")
    _check_entitlements(mpv_exe, required=REQUIRED_MPV_ENTITLEMENTS)
    _smoke_test_mpv(app)


def check_app(app: Path, *, notarized: bool, require_runtime: bool = True) -> None:
    """核对 `app` 与嵌套 `.appex`：签名完整、开了 hardened runtime、`notarized` 时另核对票据与 Gatekeeper。"""
    run("codesign", "--verify", "--strict", "--deep", str(app))
    if require_runtime:
        shown = said("codesign", "--display", "--verbose=2", str(app))
        if "(runtime)" not in shown:
            fail(f"{app.name} 没开 hardened runtime：{shown}")
    safari_appex = app / "Contents" / "PlugIns" / SAFARI_APPEX_NAME
    if not safari_appex.is_dir():
        fail(f"{app.name} 缺少内置 Safari 扩展：{safari_appex}")
    run("codesign", "--verify", "--strict", str(safari_appex))
    if require_runtime:
        appex_shown = said("codesign", "--display", "--verbose=2", str(safari_appex))
        if "(runtime)" not in appex_shown:
            fail(f"{safari_appex.name} 没开 hardened runtime：{appex_shown}")
    _check_appex_entitlements(safari_appex)
    _check_mpv(app, require_runtime=require_runtime)
    if notarized:
        run("xcrun", "stapler", "validate", str(app))
        assessed = said("spctl", "--assess", "--type", "execute", "--verbose=2", str(app))
        if "Notarized Developer ID" not in assessed:
            fail(f"Gatekeeper 不认 {app.name} 是公证过的：{assessed}")


def hook(app: Path, identity: str | None, profile: str | None, keychain: str | None) -> None:
    """见模块说明的 `hook`。"""
    if os.environ.get("CARGO_PACKAGER_FORMAT") != "dmg" or sys.platform != "darwin":
        return
    if "app" not in os.environ.get("CARGO_PACKAGER_FORMATS", "").split(","):
        fail("打 dmg 时格式里要有 app（--formats app,dmg）：不然 dmg 装的是打 dmg 时重建的、没签名的 .app")
    if not app.is_dir():
        fail(f"没有要签的 {app}：dmg 之前应已打好 .app")
    _embed_safari_appex(app)
    if not identity:
        sign_app_bundle(app, AD_HOC_IDENTITY, runtime=False)
        check_app(app, notarized=False, require_runtime=False)
        return
    sign_app_bundle(app, identity, runtime=True)
    if profile:
        notarize(app, profile, keychain)
    check_app(app, notarized=bool(profile), require_runtime=True)


def dmg(out: Path, identity: str, profile: str | None, keychain: str | None) -> None:
    """见模块说明的 `dmg`。"""
    dmgs = sorted(out.glob("Solen_*.dmg"), key=lambda path: path.stat().st_mtime)
    if not dmgs:
        fail(f"{out} 里没有 Solen_*.dmg")
    image = dmgs[-1]
    sign(image, identity, runtime=False)
    if profile:
        notarize(image, profile, keychain)
        run("xcrun", "stapler", "validate", str(image))
        assessed = said(
            "spctl", "--assess", "--type", "open", "--context", "context:primary-signature", "--verbose=2", str(image)
        )
        if "Notarized Developer ID" not in assessed:
            fail(f"Gatekeeper 不认 {image.name} 是公证过的：{assessed}")
    with tempfile.TemporaryDirectory() as mount:
        run("hdiutil", "attach", "-nobrowse", "-readonly", "-mountpoint", mount, str(image))
        try:
            check_app(Path(mount) / "Solen.app", notarized=bool(profile))
        finally:
            run("hdiutil", "detach", mount)
    sys.stdout.write(f"macos_sign: {image.name} 已签名{'、公证' if profile else '（没公证）'}\n")


def main() -> None:
    """按命令行做 `hook` 或 `dmg`。"""
    parser = argparse.ArgumentParser(description="给 macOS 的安装包嵌入 Safari 扩展、签名、公证并核对")
    parser.add_argument("step", choices=["hook", "dmg"])
    parser.add_argument("target", type=Path, help="hook 时为 .app，dmg 时为放 dmg 的目录")
    args = parser.parse_args()
    identity = os.environ.get("SOLEN_SIGN_IDENTITY") or None
    if not identity:
        if args.step == "hook":
            hook(args.target, None, None, None)
        return
    profile = os.environ.get("SOLEN_NOTARY_PROFILE")
    if not profile:
        fail(f"设了 SOLEN_SIGN_IDENTITY 就要设 SOLEN_NOTARY_PROFILE（只签名不公证时设为 {NO_NOTARY}）")
    if profile == NO_NOTARY:
        profile = None
    keychain = os.environ.get("SOLEN_NOTARY_KEYCHAIN") or None
    if args.step == "hook":
        hook(args.target, identity, profile, keychain)
    else:
        dmg(args.target, identity, profile, keychain)


if __name__ == "__main__":
    main()
