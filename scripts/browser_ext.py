"""Solen 浏览器扩展跨仓宿主协议常量契约校验工具。

浏览器扩展源码已迁移至独立仓库 `solen-app/extension` 维护与发布；本脚本在主仓库中仅保留
Native Messaging 宿主常量（`crates/app/src/browser.rs` 与 `crates/app/src/intake.rs`）与
`solen-app/extension/contract.json` 跨仓契约的一致性核对。

用法：
- `python scripts/browser_ext.py verify`：核对主仓 Rust 常量与锁定契约一致；
- `python scripts/browser_ext.py verify --contract ../solen-extension/contract.json`：核对外部契约文件。
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any, cast

REPO_ROOT = Path(__file__).resolve().parent.parent
RUST_BROWSER_RS = REPO_ROOT / "crates" / "app" / "src" / "browser.rs"
RUST_INTAKE_RS = REPO_ROOT / "crates" / "app" / "src" / "intake.rs"

# 与独立仓库 solen-app/extension/contract.json 严格对齐的跨仓宿主协议契约基线。
EXPECTED_CONTRACT: dict[str, str | int] = {
    "native_host_name": "org.solenapp.solen",
    "chromium_extension_id": "pmollacndcnpihhfnhlmakahlehhinhg",
    "firefox_extension_id": "browser-extension@solenapp.org",
    "min_extension_version": "0.7.1",
    "max_batch_items": 2000,
}

CHROMIUM_ID_RE = re.compile(r"^[a-p]{32}$")
SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+$")


def read_rust_constants(browser_rs: Path = RUST_BROWSER_RS) -> dict[str, str]:
    """从 `crates/app/src/browser.rs` 提取扩展相关的固定常量供跨仓一致性核对。"""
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


def read_rust_max_batch_lines(intake_rs: Path = RUST_INTAKE_RS) -> int:
    """从 `crates/app/src/intake.rs` 提取 `MAX_LINES` 以确保扩展批量上限与宿主一致。"""
    text = intake_rs.read_text(encoding="utf-8")
    match = re.search(r"pub const MAX_LINES:\s*usize\s*=\s*(\d+)\s*;", text)
    if not match:
        msg = f"{intake_rs} 中缺少常量 MAX_LINES"
        raise ValueError(msg)
    return int(match.group(1))


def load_contract(contract_path: Path | None = None) -> dict[str, str | int]:
    """读取外部 `contract.json`（省略时返回主仓锁定的跨仓基线契约）。"""
    if contract_path is None:
        return dict(EXPECTED_CONTRACT)
    raw: Any = json.loads(contract_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        msg = f"{contract_path} 顶层必须是 JSON 对象"
        raise TypeError(msg)
    data = cast("dict[str, Any]", raw)
    required_str = (
        "native_host_name",
        "chromium_extension_id",
        "firefox_extension_id",
        "min_extension_version",
    )
    parsed: dict[str, str | int] = {}
    for key in required_str:
        val = data.get(key)
        if not isinstance(val, str) or not val.strip():
            msg = f"{contract_path} 缺少非空字符串字段 {key}"
            raise ValueError(msg)
        parsed[key] = val
    max_items = data.get("max_batch_items")
    if isinstance(max_items, bool) or not isinstance(max_items, int) or max_items <= 0:
        msg = f"{contract_path} 缺少正整数字段 max_batch_items"
        raise ValueError(msg)
    parsed["max_batch_items"] = max_items
    return parsed


def verify_host_contract(
    browser_rs: Path = RUST_BROWSER_RS,
    intake_rs: Path = RUST_INTAKE_RS,
    contract_path: Path | None = None,
) -> dict[str, str | int]:
    """校验主仓 Rust 宿主常量与跨仓浏览器扩展契约完全一致。"""
    contract = load_contract(contract_path)
    rust_consts = read_rust_constants(browser_rs)
    rust_max_lines = read_rust_max_batch_lines(intake_rs)

    chromium_id = rust_consts["CHROMIUM_EXTENSION_ID"]
    if not CHROMIUM_ID_RE.match(chromium_id):
        msg = f"CHROMIUM_EXTENSION_ID 格式无效（须为 32 位 a-p）：{chromium_id!r}"
        raise ValueError(msg)

    min_ver = rust_consts["MIN_EXTENSION_VERSION"]
    if not SEMVER_RE.match(min_ver):
        msg = f"MIN_EXTENSION_VERSION 须为三段语义化版本：{min_ver!r}"
        raise ValueError(msg)

    actual: dict[str, str | int] = {
        "native_host_name": rust_consts["NATIVE_HOST_NAME"],
        "chromium_extension_id": chromium_id,
        "firefox_extension_id": rust_consts["FIREFOX_EXTENSION_ID"],
        "min_extension_version": min_ver,
        "max_batch_items": rust_max_lines,
    }
    for key, expected_val in contract.items():
        if actual[key] != expected_val:
            msg = f"宿主常量 {key} 与扩展契约不一致：Rust 为 {actual[key]!r}，契约为 {expected_val!r}"
            raise ValueError(msg)

    return actual


def main(argv: list[str] | None = None) -> int:
    """命令行入口：校验主仓浏览器扩展宿主协议常量与跨仓契约。"""
    parser = argparse.ArgumentParser(description="Solen 浏览器扩展跨仓宿主协议契约校验工具")
    sub = parser.add_subparsers(dest="cmd", required=True)
    verify_cmd = sub.add_parser("verify", help="核对主仓 Rust 常量与扩展跨仓契约一致")
    verify_cmd.add_argument(
        "--contract",
        type=Path,
        default=None,
        help="可选的外部 solen-app/extension/contract.json 路径",
    )

    args = parser.parse_args(argv)
    if args.cmd == "verify":
        info = verify_host_contract(contract_path=args.contract)
        sys.stdout.write(
            f"OK host={info['native_host_name']} min_ext={info['min_extension_version']} "
            f"chromium={info['chromium_extension_id']} firefox={info['firefox_extension_id']} "
            f"max_batch={info['max_batch_items']}\n"
        )
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
