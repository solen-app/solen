"""Solen 浏览器扩展校验与打包工具（Chrome / Edge 与 Firefox 共用 MV3 核心源码）。

用法：
- `python scripts/browser_ext.py verify`：核对双端清单、固定扩展 ID 与 Rust 常量一致、
  三语 `_locales` 键集对齐、图标与 JS 语法；
- `python scripts/browser_ext.py build --out target/browser-ext`：生成 `chromium/`、`firefox/` 目录与确定性 `.zip` 包。
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path
from typing import Any, cast

REPO_ROOT = Path(__file__).resolve().parent.parent
EXT_SRC = REPO_ROOT / "extensions" / "browser" / "src"
RUST_BROWSER_RS = REPO_ROOT / "crates" / "app" / "src" / "browser.rs"
RUST_INTAKE_RS = REPO_ROOT / "crates" / "app" / "src" / "intake.rs"

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
REQUIRED_LOCALES = ("zh_CN", "zh_TW", "en")
REQUIRED_ICONS = ("16.png", "32.png", "48.png", "128.png")
REQUIRED_SHARED_MODULES = ("constants.js", "rules.js", "media.js", "native.js", "batch.js", "overlay.js")
REQUIRED_PERMISSIONS = (
    "alarms",
    "contextMenus",
    "cookies",
    "downloads",
    "nativeMessaging",
    "storage",
    "tabs",
    "webRequest",
)
ZIP_FIXED_TIME = (2026, 1, 1, 0, 0, 0)
MANIFEST_V3 = 3
TARGETS = ("chromium", "firefox")


def chromium_extension_id_from_key(pub_key_b64: str) -> str:
    """按 Chromium 规范由 manifest `"key"`（SubjectPublicKeyInfo DER base64）计算 32 位 `a`–`p` 扩展 ID。"""
    der = base64.b64decode(pub_key_b64, validate=True)
    digest = hashlib.sha256(der).digest()[:16]
    chars: list[str] = []
    for byte in digest:
        chars.append(chr(ord("a") + (byte >> 4)))
        chars.append(chr(ord("a") + (byte & 0x0F)))
    return "".join(chars)


def read_rust_constants(browser_rs: Path = RUST_BROWSER_RS) -> dict[str, str]:
    """从 `crates/app/src/browser.rs` 提取扩展相关的固定常量供跨语言一致性核对。"""
    text = browser_rs.read_text(encoding="utf-8")
    wanted = (
        "NATIVE_HOST_NAME",
        "CHROMIUM_EXTENSION_ID",
        "FIREFOX_EXTENSION_ID",
        "MIN_EXTENSION_VERSION",
    )
    found: dict[str, str] = {}
    for name in wanted:
        match = re.search(rf'pub const {name}:\s*&str\s*=\s*"([^"]+)"\s*;', text)
        if not match:
            msg = f"{browser_rs} 中缺少常量 {name}"
            raise ValueError(msg)
        found[name] = match.group(1)
    return found


def read_js_constants(constants_js: Path) -> dict[str, str]:
    """从 `extensions/browser/src/shared/constants.js` 提取宿主名、版本与批量上限常量。"""
    text = constants_js.read_text(encoding="utf-8")
    wanted = ("NATIVE_HOST_NAME", "EXTENSION_VERSION", "MIN_EXTENSION_VERSION")
    found: dict[str, str] = {}
    for name in wanted:
        match = re.search(rf'export const {name}\s*=\s*"([^"]+)"\s*;', text)
        if not match:
            msg = f"{constants_js} 中缺少常量 {name}"
            raise ValueError(msg)
        found[name] = match.group(1)
    max_match = re.search(r"export const MAX_BATCH_ITEMS\s*=\s*(\d+)\s*;", text)
    if not max_match:
        msg = f"{constants_js} 中缺少常量 MAX_BATCH_ITEMS"
        raise ValueError(msg)
    found["MAX_BATCH_ITEMS"] = max_match.group(1)
    return found


def read_rust_max_batch_lines(intake_rs: Path = RUST_INTAKE_RS) -> str:
    """从 `crates/app/src/intake.rs` 提取 `MAX_LINES` 以确保扩展批量上限与宿主一致。"""
    text = intake_rs.read_text(encoding="utf-8")
    match = re.search(r"pub const MAX_LINES:\s*usize\s*=\s*(\d+)\s*;", text)
    if not match:
        msg = f"{intake_rs} 中缺少常量 MAX_LINES"
        raise ValueError(msg)
    return match.group(1)


def _load_json_dict(path: Path) -> dict[str, Any]:
    raw: Any = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        msg = f"{path} 顶层必须是 JSON 对象"
        raise TypeError(msg)
    return cast("dict[str, Any]", raw)


def _load_locale_keys(msg_file: Path) -> set[str]:
    if not msg_file.is_file():
        msg = f"缺少语言包：{msg_file}"
        raise ValueError(msg)
    data = _load_json_dict(msg_file)
    keys: set[str] = set()
    for key, entry in data.items():
        if not isinstance(entry, dict):
            msg = f"{msg_file} 中键 {key} 不是对象"
            raise TypeError(msg)
        entry_map = cast("dict[str, Any]", entry)
        message_val = entry_map.get("message")
        if not isinstance(message_val, str):
            msg = f"{msg_file} 中键 {key} 缺少字符串 message 字段"
            raise TypeError(msg)
        if not message_val.strip():
            msg = f"{msg_file} 中键 {key} 的译文为空"
            raise ValueError(msg)
        keys.add(key)
    return keys


def _check_locales(src: Path, manifests: list[dict[str, Any]]) -> None:
    locale_keys = {
        locale: _load_locale_keys(src / "_locales" / locale / "messages.json") for locale in REQUIRED_LOCALES
    }
    baseline = locale_keys[REQUIRED_LOCALES[0]]
    for locale in REQUIRED_LOCALES[1:]:
        diff_missing = baseline - locale_keys[locale]
        diff_extra = locale_keys[locale] - baseline
        if diff_missing or diff_extra:
            msg = (
                f"语言包 {locale} 与 {REQUIRED_LOCALES[0]} 键集不一致："
                f"缺 {sorted(diff_missing)}，多 {sorted(diff_extra)}"
            )
            raise ValueError(msg)

    msg_re = re.compile(r"__MSG_([A-Za-z0-9_]+)__")
    for manifest in manifests:
        serialized = json.dumps(manifest, ensure_ascii=False)
        for key in msg_re.findall(serialized):
            if key not in baseline:
                msg = f"manifest 引用了未定义的国际化键：__MSG_{key}__"
                raise ValueError(msg)


def _check_icons(src: Path) -> None:
    for icon in REQUIRED_ICONS:
        path = src / "icons" / icon
        if not path.is_file():
            msg = f"缺少扩展图标：{path}"
            raise ValueError(msg)
        if not path.read_bytes().startswith(PNG_SIGNATURE):
            msg = f"扩展图标不是合法 PNG：{path}"
            raise ValueError(msg)


def _check_js_syntax(src: Path) -> None:
    node = shutil.which("node")
    if not node:
        return
    for js_file in sorted(src.rglob("*.js")):
        result = subprocess.run(
            [node, "--check", str(js_file)],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            msg = f"JS 语法检查失败（{js_file}）：{result.stderr.strip()}"
            raise ValueError(msg)


def _check_shared_modules(src: Path) -> None:
    for mod in REQUIRED_SHARED_MODULES:
        path = src / "shared" / mod
        if not path.is_file():
            msg = f"缺少共享 JS 模块：{path}"
            raise ValueError(msg)


def _check_permissions(name: str, manifest: dict[str, Any]) -> None:
    perms: object = manifest.get("permissions")
    if not isinstance(perms, list):
        msg = f"{name} 缺少 permissions 数组"
        raise TypeError(msg)
    perm_set: set[str] = {p for p in cast("list[object]", perms) if isinstance(p, str)}
    missing = [p for p in REQUIRED_PERMISSIONS if p not in perm_set]
    if missing:
        msg = f"{name} 缺少必需权限：{missing}"
        raise ValueError(msg)


def verify_extension(
    src: Path = EXT_SRC,
    browser_rs: Path = RUST_BROWSER_RS,
    intake_rs: Path = RUST_INTAKE_RS,
) -> dict[str, str]:
    """校验浏览器扩展源码、清单、三语键集、图标与 Rust 宿主常量的一致性。"""
    rust_consts = read_rust_constants(browser_rs)
    rust_max_lines = read_rust_max_batch_lines(intake_rs)
    js_consts = read_js_constants(src / "shared" / "constants.js")

    chromium = _load_json_dict(src / "manifest.chromium.json")
    firefox = _load_json_dict(src / "manifest.firefox.json")

    if chromium.get("manifest_version") != MANIFEST_V3 or firefox.get("manifest_version") != MANIFEST_V3:
        msg = "Chromium 与 Firefox 清单均须为 manifest_version 3"
        raise ValueError(msg)

    _check_permissions("manifest.chromium.json", chromium)
    _check_permissions("manifest.firefox.json", firefox)
    _check_shared_modules(src)

    ver_c = chromium.get("version")
    ver_f = firefox.get("version")
    if not isinstance(ver_c, str) or ver_c != ver_f or ver_c != js_consts["EXTENSION_VERSION"]:
        msg = f"扩展版本号不一致：chromium={ver_c!r}, firefox={ver_f!r}, js={js_consts['EXTENSION_VERSION']!r}"
        raise ValueError(msg)

    if js_consts["NATIVE_HOST_NAME"] != rust_consts["NATIVE_HOST_NAME"]:
        msg = "JS 与 Rust 的 NATIVE_HOST_NAME 不一致"
        raise ValueError(msg)

    if js_consts["MIN_EXTENSION_VERSION"] != rust_consts["MIN_EXTENSION_VERSION"]:
        msg = "JS 与 Rust 的 MIN_EXTENSION_VERSION 不一致"
        raise ValueError(msg)

    if js_consts["MAX_BATCH_ITEMS"] != rust_max_lines:
        msg = f"JS MAX_BATCH_ITEMS ({js_consts['MAX_BATCH_ITEMS']}) 与 Rust intake::MAX_LINES ({rust_max_lines}) 不一致"
        raise ValueError(msg)

    pub_key = chromium.get("key")
    if not isinstance(pub_key, str) or not pub_key:
        msg = "manifest.chromium.json 缺少固定扩展 ID 所需的 RSA 公钥 key"
        raise ValueError(msg)
    computed_id = chromium_extension_id_from_key(pub_key)
    if computed_id != rust_consts["CHROMIUM_EXTENSION_ID"]:
        msg = (
            f"Chromium 扩展 ID 不一致：manifest 公钥算出 {computed_id}，Rust 为 {rust_consts['CHROMIUM_EXTENSION_ID']}"
        )
        raise ValueError(msg)

    bss_raw = firefox.get("browser_specific_settings")
    bss = cast("dict[str, Any]", bss_raw) if isinstance(bss_raw, dict) else {}
    gecko_raw = bss.get("gecko")
    gecko = cast("dict[str, Any]", gecko_raw) if isinstance(gecko_raw, dict) else {}
    gecko_id_raw = gecko.get("id")
    if not isinstance(gecko_id_raw, str) or gecko_id_raw != rust_consts["FIREFOX_EXTENSION_ID"]:
        msg = f"Firefox 扩展 ID 不一致：manifest 为 {gecko_id_raw!r}，Rust 为 {rust_consts['FIREFOX_EXTENSION_ID']!r}"
        raise ValueError(msg)

    _check_locales(src, [chromium, firefox])
    _check_icons(src)
    _check_js_syntax(src)

    return {
        "version": ver_c,
        "chromium_id": computed_id,
        "firefox_id": gecko_id_raw,
        "native_host": rust_consts["NATIVE_HOST_NAME"],
    }


def build_extension(out_dir: Path, src: Path = EXT_SRC) -> dict[str, Path]:
    """按目标浏览器生成 `chromium/`、`firefox/` 目录与确定性 `.zip` 包。"""
    verify_extension(src)
    out_dir.mkdir(parents=True, exist_ok=True)
    artifacts: dict[str, Path] = {}

    for target in TARGETS:
        target_dir = out_dir / target
        if target_dir.exists():
            shutil.rmtree(target_dir)
        target_dir.mkdir(parents=True)

        for item in sorted(src.rglob("*")):
            rel = item.relative_to(src)
            if rel.name in ("manifest.chromium.json", "manifest.firefox.json"):
                continue
            dest = target_dir / rel
            if item.is_dir():
                dest.mkdir(parents=True, exist_ok=True)
            else:
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(item, dest)

        manifest_src = src / f"manifest.{target}.json"
        shutil.copy2(manifest_src, target_dir / "manifest.json")

        zip_path = out_dir / f"solen-extension-{target}.zip"
        with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
            for file_path in sorted(target_dir.rglob("*")):
                if file_path.is_dir():
                    continue
                rel_posix = file_path.relative_to(target_dir).as_posix()
                info = zipfile.ZipInfo(rel_posix, date_time=ZIP_FIXED_TIME)
                info.compress_type = zipfile.ZIP_DEFLATED
                info.external_attr = 0o644 << 16
                zf.writestr(info, file_path.read_bytes())

        artifacts[target] = zip_path
    return artifacts


def main(argv: list[str] | None = None) -> int:
    """命令行入口：`verify` 与 `build`。"""
    parser = argparse.ArgumentParser(description="Solen 浏览器扩展校验与打包工具")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("verify", help="校验扩展清单、ID、三语与语法")
    build_p = sub.add_parser("build", help="构建 Chrome/Edge 与 Firefox 扩展包")
    build_p.add_argument(
        "--out",
        type=Path,
        default=REPO_ROOT / "target" / "browser-ext",
        help="输出目录（默认 target/browser-ext）",
    )
    args = parser.parse_args(argv)

    if args.cmd == "verify":
        info = verify_extension()
        sys.stdout.write(json.dumps(info, ensure_ascii=False) + "\n")
        return 0
    if args.cmd == "build":
        artifacts = build_extension(args.out)
        sys.stdout.write(
            json.dumps({k: str(v) for k, v in artifacts.items()}, ensure_ascii=False) + "\n",
        )
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
