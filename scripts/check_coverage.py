"""校验 cargo-llvm-cov --json --summary-only 输出中各核心 crate 的行覆盖率下限。

用法：
  python scripts/check_coverage.py <summary.json> --min-lines 80 crates/app crates/cloud crates/plugin

单次全工作区插桩运行后按目录前缀统计每个 crate 源码目录（`<crate>/src/`）的覆盖率，
既避免对每个 crate 单独重编重跑，也保证各核心 crate 独立满足阈值、不相互拉平。
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path, PurePosixPath
from typing import cast

ROOT = Path(__file__).resolve().parent.parent
_DRIVE_RE = re.compile(r"^([A-Za-z]):/")


def _canonical_posix(raw_path: str) -> str:
    """统一路径分隔符为正斜杠，并规整 Windows 盘符大小写以便前缀比对。"""
    normalized = raw_path.replace("\\", "/")
    match = _DRIVE_RE.match(normalized)
    if match:
        return f"{match.group(1).lower()}:/{normalized[3:]}"
    return normalized


def _is_absolute_posix(path: str) -> bool:
    return path.startswith("/") or bool(_DRIVE_RE.match(path))


def _normalize_repo_path(raw_path: str, repo_root: Path) -> str | None:
    """将仓库内文件路径规整为相对仓库根的 POSIX 路径；仓库外绝对路径返回 None。"""
    normalized = _canonical_posix(raw_path)
    root_posix = _canonical_posix(repo_root.as_posix()).rstrip("/")
    if normalized.startswith(f"{root_posix}/"):
        return normalized[len(root_posix) + 1 :]
    resolved_posix = _canonical_posix(repo_root.resolve().as_posix()).rstrip("/")
    if normalized.startswith(f"{resolved_posix}/"):
        return normalized[len(resolved_posix) + 1 :]
    if _is_absolute_posix(normalized):
        return None
    while normalized.startswith("./"):
        normalized = normalized[2:]
    return normalized


def _matches_crate_src(rel_path: str, crate_dir: str) -> bool:
    """判断仓库相对路径是否严格位于指定 crate 的 src/ 源码目录内。"""
    prefix = f"{PurePosixPath(crate_dir.strip('/')).as_posix()}/src/"
    return rel_path.startswith(prefix)


def _extract_file_lines(entry: object) -> tuple[str, int, int] | None:
    """从单个 llvm-cov 文件条目提取 (filename, covered, count)。"""
    if not isinstance(entry, dict):
        return None
    entry_dict = cast("dict[str, object]", entry)
    filename = entry_dict.get("filename")
    summary = entry_dict.get("summary")
    if not isinstance(filename, str) or not isinstance(summary, dict):
        return None
    lines = cast("dict[str, object]", summary).get("lines")
    if not isinstance(lines, dict):
        return None
    lines_dict = cast("dict[str, object]", lines)
    covered = lines_dict.get("covered")
    count = lines_dict.get("count")
    if isinstance(covered, int) and isinstance(count, int):
        return (filename, covered, count)
    return None


def summarize_crates(
    report: dict[str, object],
    crate_dirs: list[str],
    repo_root: Path = ROOT,
) -> dict[str, tuple[int, int, int]]:
    """按 crate 汇总 (matched_files, covered_lines, total_lines)。"""
    data_obj = report.get("data")
    if not isinstance(data_obj, list) or not data_obj or not isinstance(data_obj[0], dict):
        msg = "覆盖率报告缺少有效的 data[0] 节点"
        raise SystemExit(msg)

    files_obj = cast("dict[str, object]", data_obj[0]).get("files")
    if not isinstance(files_obj, list):
        msg = "覆盖率报告缺少 files 列表"
        raise SystemExit(msg)

    totals: dict[str, list[int]] = {crate: [0, 0, 0] for crate in crate_dirs}
    for entry in cast("list[object]", files_obj):
        parsed = _extract_file_lines(entry)
        if parsed is None:
            continue
        filename, covered, count = parsed
        rel_path = _normalize_repo_path(filename, repo_root)
        if rel_path is None:
            continue
        for crate in crate_dirs:
            if _matches_crate_src(rel_path, crate):
                totals[crate][0] += 1
                totals[crate][1] += covered
                totals[crate][2] += count

    return {crate: (vals[0], vals[1], vals[2]) for crate, vals in totals.items()}


def check_report(
    report: dict[str, object],
    crate_dirs: list[str],
    min_lines: float,
    repo_root: Path = ROOT,
) -> list[str]:
    """核对各 crate 覆盖率并返回汇总行；任一 crate 未达标或无文件命中时抛出 SystemExit。"""
    summaries = summarize_crates(report, crate_dirs, repo_root=repo_root)
    output_lines: list[str] = []
    failures: list[str] = []

    for crate in crate_dirs:
        file_count, covered, total = summaries[crate]
        if file_count == 0 or total == 0:
            failures.append(f"{crate}: 未匹配到任何源码行（files={file_count}, lines={total}）")
            output_lines.append(f"FAIL  {crate:<16} 0.00% (0/0 lines, 0 files)")
            continue
        percent = (covered / total) * 100.0
        status = "OK  " if percent >= min_lines else "FAIL"
        output_lines.append(f"{status}  {crate:<16} {percent:6.2f}% ({covered}/{total} lines, {file_count} files)")
        if percent < min_lines:
            failures.append(f"{crate}: 行覆盖率 {percent:.2f}% 低于要求 {min_lines:.2f}%（{covered}/{total}）")

    if failures:
        summary_block = "\n".join(output_lines)
        failure_block = "\n".join(failures)
        msg = f"{summary_block}\n\n覆盖率未达标：\n{failure_block}"
        raise SystemExit(msg)

    return output_lines


def main(argv: list[str] | None = None) -> int:
    """命令行入口。"""
    parser = argparse.ArgumentParser(description="校验 cargo-llvm-cov JSON 摘要中各 crate 的行覆盖率下限")
    parser.add_argument("summary_json", type=Path, help="cargo llvm-cov report --json --summary-only 生成的 JSON 文件")
    parser.add_argument("--min-lines", type=float, default=80.0, help="每个 crate 必须满足的最低行覆盖率百分比")
    parser.add_argument("--repo-root", type=Path, default=ROOT, help="仓库根目录（用于剥离报告中的绝对路径前缀）")
    parser.add_argument("crates", nargs="+", help="需要校验的 crate 目录（如 crates/app）")
    args = parser.parse_args(argv)

    raw_text = args.summary_json.read_text(encoding="utf-8")
    parsed: object = json.loads(raw_text)
    if not isinstance(parsed, dict):
        msg = f"{args.summary_json} 根节点不是 JSON 对象"
        raise SystemExit(msg)

    lines = check_report(
        cast("dict[str, object]", parsed),
        list(args.crates),
        float(args.min_lines),
        repo_root=args.repo_root,
    )
    sys.stdout.write("\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
