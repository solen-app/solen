"""scripts/check_coverage.py：按 crate 汇总并断言 cargo-llvm-cov JSON 摘要行覆盖率。"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

from check_coverage import check_report, summarize_crates


def _make_report(entries: list[tuple[str, int, int]]) -> dict[str, object]:
    return {
        "data": [
            {
                "files": [
                    {
                        "filename": filename,
                        "summary": {"lines": {"covered": covered, "count": total}},
                    }
                    for filename, covered, total in entries
                ]
            }
        ]
    }


def test_summarize_and_check_passes_for_all_crates(tmp_path: Path) -> None:
    report = _make_report(
        [
            (f"{tmp_path.as_posix()}/crates/app/src/lib.rs", 85, 100),
            (f"{tmp_path.as_posix()}/crates/app/src/store.rs", 80, 100),
            (f"{tmp_path.as_posix()}/crates/app/tests/it.rs", 0, 100),
            # 同名嵌套子目录与仓库外依赖路径不得误计入 crates/app
            (f"{tmp_path.as_posix()}/crates/other/src/crates/app/src/mock.rs", 0, 100),
            ("/home/runner/.cargo/registry/src/crates/app/src/external.rs", 0, 100),
            ("crates/cloud/src/client.rs", 40, 50),
            ("./crates/plugin/src/host.rs", 90, 100),
        ]
    )
    crates = ["crates/app", "crates/cloud", "crates/plugin"]
    summaries = summarize_crates(report, crates, repo_root=tmp_path)
    assert summaries == {
        "crates/app": (2, 165, 200),
        "crates/cloud": (1, 40, 50),
        "crates/plugin": (1, 90, 100),
    }
    lines = check_report(report, crates, 80.0, repo_root=tmp_path)
    assert len(lines) == len(crates)
    assert all(line.startswith("OK  ") for line in lines)


def test_windows_drive_case_normalization() -> None:
    report = _make_report(
        [
            (r"c:\work\solen\crates\plugin\src\host.rs", 88, 100),
            (r"D:\other\crates\plugin\src\outside.rs", 0, 100),
        ]
    )
    summaries = summarize_crates(report, ["crates/plugin"], repo_root=Path(r"C:\work\solen"))
    assert summaries == {"crates/plugin": (1, 88, 100)}


def test_check_fails_when_one_crate_is_below_threshold(tmp_path: Path) -> None:
    report = _make_report(
        [
            ("crates/app/src/lib.rs", 95, 100),
            ("crates/cloud/src/lib.rs", 79, 100),
            ("crates/plugin/src/lib.rs", 90, 100),
        ]
    )
    with pytest.raises(SystemExit, match=r"crates/cloud: 行覆盖率 79\.00% 低于要求 80\.00%"):
        check_report(report, ["crates/app", "crates/cloud", "crates/plugin"], 80.0, repo_root=tmp_path)


def test_check_fails_when_crate_has_no_matched_files(tmp_path: Path) -> None:
    report = _make_report([("crates/app/src/lib.rs", 95, 100)])
    with pytest.raises(SystemExit, match=r"crates/cloud: 未匹配到任何源码行"):
        check_report(report, ["crates/app", "crates/cloud"], 80.0, repo_root=tmp_path)


def test_cli_entry_exits_zero_and_prints_summary(tmp_path: Path) -> None:
    summary_file = tmp_path / "summary.json"
    summary_file.write_text(
        json.dumps(_make_report([("crates/app/src/lib.rs", 82, 100)])),
        encoding="utf-8",
    )
    proc = subprocess.run(
        [sys.executable, "scripts/check_coverage.py", str(summary_file), "--min-lines", "80", "crates/app"],
        check=False,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0
    assert "crates/app" in proc.stdout
    assert "82.00%" in proc.stdout
