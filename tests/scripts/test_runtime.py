"""验证 scripts/runtime.py 的多平台目标配置与 SHA-256 锁定。"""

from __future__ import annotations

import runtime

SHA256_HEX_LEN = 64


def test_runtime_targets_cover_all_five_release_platforms() -> None:
    expected = {
        "aarch64-apple-darwin",
        "aarch64-pc-windows-msvc",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
    }
    assert set(runtime.TARGETS) == expected
    for triple, target in runtime.TARGETS.items():
        assert len(target.python_sha256) == SHA256_HEX_LEN, f"{triple} python_sha256 长度无效"
        assert all(c in "0123456789abcdef" for c in target.python_sha256)
        assert len(target.quickjs_sha256) == SHA256_HEX_LEN, f"{triple} quickjs_sha256 长度无效"
        assert all(c in "0123456789abcdef" for c in target.quickjs_sha256)
        if triple == "aarch64-pc-windows-msvc":
            assert target.quickjs_asset is None
            assert target.quickjs_sha256 == runtime.QUICKJS_SOURCE_SHA256
        else:
            assert target.quickjs_asset is not None
