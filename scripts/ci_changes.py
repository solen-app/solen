"""根据 CI 变更文件列表输出路径分类结果，用于纯文档秒过与按需触发重型任务。

用法：
  python3 scripts/ci_changes.py --event pull_request < changed_files.txt
  python3 scripts/ci_changes.py --event push --truncated < changed_files.txt

所有无法判定或被截断的输入一律保守回退为全量检查（docs_only=false, run_fuzz=true, linux_packaging=true）。
"""

from __future__ import annotations

import argparse
import sys
from pathlib import PurePosixPath

# 纯文档/非代码资产：全部变更均命中此集合时启用快速通道
DOCS_ONLY_EXACT = frozenset(
    {
        ".github/pull_request_template.md",
        "LICENSE",
    }
)
DOCS_ONLY_PREFIXES = (
    "docs/",
    ".github/screenshots/",
    ".github/ISSUE_TEMPLATE/",
)
# apps/desktop/LICENSES 与 third_party/crate-licenses 参与打包与许可证校验，不算纯文档
NON_DOC_MD_PREFIXES = (
    "apps/desktop/LICENSES/",
    "third_party/",
)

# 模糊测试（fuzz/targets）覆盖的输入解析与核心边界路径
FUZZ_EXACT = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "Makefile",
        ".github/workflows/check.yml",
    }
)
FUZZ_PREFIXES = (
    "fuzz/",
    "crates/control/",
    "crates/app/",
    "crates/torrent/",
)

# Linux ARM64 完整 Release + .rpm / Flatpak + Fedora 容器安装触发路径
LINUX_PACKAGING_EXACT = frozenset(
    {
        "apps/desktop/Cargo.toml",
        "Cargo.toml",
        "Cargo.lock",
        "scripts/runtime.py",
        "scripts/player.py",
    }
)
LINUX_PACKAGING_PREFIXES = (
    "packaging/",
    "scripts/linux_",
    ".github/workflows/",
    ".github/actions/",
    "third_party/",
)


def _clean_path(raw: str) -> str:
    path = raw.strip().replace("\\", "/")
    while path.startswith("./"):
        path = path[2:]
    return path


def is_doc_only_path(path: str) -> bool:
    """判断单个路径是否属于纯文档/截图/Issue 模板资产。"""
    if path in DOCS_ONLY_EXACT:
        return True
    if any(path.startswith(prefix) for prefix in DOCS_ONLY_PREFIXES):
        return True
    if any(path.startswith(prefix) for prefix in NON_DOC_MD_PREFIXES):
        return False
    return PurePosixPath(path).suffix.lower() == ".md"


def matches_fuzz_path(path: str) -> bool:
    """判断单个路径是否触及模糊测试覆盖范围或工作流定义。"""
    return path in FUZZ_EXACT or any(path.startswith(prefix) for prefix in FUZZ_PREFIXES)


def matches_linux_packaging_path(path: str) -> bool:
    """判断单个路径是否触及 Linux ARM64 打包、依赖锁定或工作流定义。"""
    return path in LINUX_PACKAGING_EXACT or any(path.startswith(prefix) for prefix in LINUX_PACKAGING_PREFIXES)


def classify(event: str, paths: list[str], *, truncated: bool = False) -> dict[str, bool]:
    """根据事件类型与变更路径集合计算各 CI 路由开关。"""
    cleaned = [_clean_path(item) for item in paths if item.strip()]

    # 定时巡检与手动触发始终跑全量（含 fuzz 与 linux-arm64 打包）
    if event in {"schedule", "workflow_dispatch"}:
        return {
            "docs_only": False,
            "run_fuzz": True,
            "linux_packaging": True,
        }

    # 空列表或被上游截断时保守回退为全量检查，绝不静默跳过
    if truncated or not cleaned:
        return {
            "docs_only": False,
            "run_fuzz": True,
            "linux_packaging": True,
        }

    docs_only = all(is_doc_only_path(path) for path in cleaned)
    if docs_only:
        return {
            "docs_only": True,
            "run_fuzz": False,
            "linux_packaging": False,
        }

    return {
        "docs_only": False,
        "run_fuzz": any(matches_fuzz_path(path) for path in cleaned),
        "linux_packaging": any(matches_linux_packaging_path(path) for path in cleaned),
    }


def main(argv: list[str] | None = None) -> int:
    """从标准输入读取换行分隔的变更路径，向标准输出写出 key=true/false。"""
    parser = argparse.ArgumentParser(description="计算 CI 路径路由开关")
    parser.add_argument("--event", required=True, help="GitHub Actions 事件名（pull_request / push / schedule 等）")
    parser.add_argument("--truncated", action="store_true", help="变更列表可能不完整时强制保守全量运行")
    args = parser.parse_args(argv)

    paths = sys.stdin.read().splitlines()
    result = classify(str(args.event), paths, truncated=bool(args.truncated))
    for key, value in result.items():
        sys.stdout.write(f"{key}={'true' if value else 'false'}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
