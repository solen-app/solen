"""scripts/ci_changes.py：CI 变更路径路由分类与保守回退测试。"""

from __future__ import annotations

import subprocess
import sys

from ci_changes import classify


def test_pure_docs_and_screenshots_enable_fast_track() -> None:
    result = classify(
        "pull_request",
        [
            "README.md",
            "README.zh-CN.md",
            "PLUGINS.md",
            "CHANGELOG.md",
            "docs/design/0.7.0.md",
            ".github/screenshots/second-contact-zh.webp",
            ".github/ISSUE_TEMPLATE/01-bug.yml",
        ],
    )
    assert result == {"docs_only": True, "run_fuzz": False, "linux_packaging": False}


def test_third_party_markdown_is_not_docs_only() -> None:
    result = classify("pull_request", ["third_party/crate-licenses/README.md"])
    assert result == {"docs_only": False, "run_fuzz": False, "linux_packaging": True}


def test_desktop_ui_change_skips_fuzz_and_linux_packaging() -> None:
    result = classify("pull_request", ["apps/desktop/src/main.rs", "crates/scene/src/lib.rs"])
    assert result == {"docs_only": False, "run_fuzz": False, "linux_packaging": False}


def test_parser_or_control_change_enables_fuzz_only() -> None:
    result = classify("pull_request", ["crates/control/src/protocol.rs"])
    assert result == {"docs_only": False, "run_fuzz": True, "linux_packaging": False}


def test_packaging_change_enables_linux_packaging_only() -> None:
    result = classify("pull_request", ["packaging/linux/solen.spec", "scripts/linux_rpm.py"])
    assert result == {"docs_only": False, "run_fuzz": False, "linux_packaging": True}


def test_action_change_enables_linux_packaging() -> None:
    result = classify("pull_request", [".github/actions/libtorrent/action.yml"])
    assert result == {"docs_only": False, "run_fuzz": False, "linux_packaging": True}


def test_cargo_lock_enables_both_fuzz_and_linux_packaging() -> None:
    result = classify("pull_request", ["Cargo.lock"])
    assert result == {"docs_only": False, "run_fuzz": True, "linux_packaging": True}


def test_schedule_dispatch_empty_or_truncated_fail_safe_to_full() -> None:
    full = {"docs_only": False, "run_fuzz": True, "linux_packaging": True}
    assert classify("schedule", ["README.md"]) == full
    assert classify("workflow_dispatch", ["README.md"]) == full
    assert classify("pull_request", []) == full
    assert classify("push", ["README.md"], truncated=True) == full


def test_cli_outputs_github_output_pairs() -> None:
    proc = subprocess.run(
        [sys.executable, "scripts/ci_changes.py", "--event", "pull_request"],
        input="README.md\n.github/screenshots/blood-moon.jpg\n",
        check=False,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0
    assert proc.stdout.splitlines() == [
        "docs_only=true",
        "run_fuzz=false",
        "linux_packaging=false",
    ]
