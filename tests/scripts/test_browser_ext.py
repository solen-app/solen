"""验证主仓库浏览器扩展宿主协议常量与 solen-app/extension/contract.json 跨仓契约的一致性。"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import pytest

import browser_ext

if TYPE_CHECKING:
    from pathlib import Path


def test_verify_host_contract_matches_locked_baseline() -> None:
    info = browser_ext.verify_host_contract()
    assert info["native_host_name"] == "org.solenapp.solen"
    assert info["chromium_extension_id"] == "pmollacndcnpihhfnhlmakahlehhinhg"
    assert info["firefox_extension_id"] == "browser-extension@solenapp.org"
    assert info["min_extension_version"] == "0.7.1"
    assert info["max_batch_items"] == browser_ext.EXPECTED_CONTRACT["max_batch_items"]


def test_verify_host_contract_accepts_matching_external_contract(tmp_path: Path) -> None:
    contract_file = tmp_path / "contract.json"
    contract_file.write_text(
        json.dumps(browser_ext.EXPECTED_CONTRACT, ensure_ascii=False, indent=2),
        encoding="utf-8",
    )
    info = browser_ext.verify_host_contract(contract_path=contract_file)
    assert info == browser_ext.EXPECTED_CONTRACT


def test_verify_host_contract_rejects_drift(tmp_path: Path) -> None:
    drifted = dict(browser_ext.EXPECTED_CONTRACT)
    drifted["max_batch_items"] = 500
    contract_file = tmp_path / "contract.json"
    contract_file.write_text(json.dumps(drifted), encoding="utf-8")
    with pytest.raises(ValueError, match="max_batch_items"):
        browser_ext.verify_host_contract(contract_path=contract_file)
