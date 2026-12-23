"""验证 Linux .rpm 与 Flatpak 打包脚本、spec 依赖契约与 AppStream 元数据。"""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

import linux_flatpak as lf
import linux_rpm as lr

if TYPE_CHECKING:
    from pathlib import Path


def test_expected_linux_package_names() -> None:
    assert lr.expected_rpm_name("0.7.10", "x86_64") == "solen_0.7.10_x86_64.rpm"
    assert lr.expected_rpm_name("0.7.10", "aarch64") == "solen_0.7.10_aarch64.rpm"
    assert lf.expected_flatpak_name("0.7.10", "x86_64") == "solen_0.7.10_x86_64.flatpak"
    assert lf.expected_flatpak_name("0.7.10", "aarch64") == "solen_0.7.10_aarch64.flatpak"
    with pytest.raises(SystemExit):
        lr.expected_rpm_name("0.7.10", "riscv64")


def test_rpm_spec_declares_fedora_runtime_dependencies_without_hard_rpmfusion_lock() -> None:
    spec = lr.SPEC.read_text(encoding="utf-8")
    for required in [
        "Requires:       webkit2gtk4.1",
        "Requires:       gtk3",
        "Requires:       libxkbcommon-x11",
        "Requires:       fontconfig",
        "Recommends:     mpv",
        "%global debug_package %{nil}",
        "/usr/bin/solen",
        "/usr/lib/solen",
        "/usr/share/applications/org.solenapp.Solen.desktop",
        "/usr/share/metainfo/org.solenapp.Solen.metainfo.xml",
    ]:
        assert required in spec, f"solen.spec 缺少必要声明：{required}"
    assert "Requires:       mpv" not in spec, "Fedora 默认源不含 mpv，不得写成硬 Requires 阻断纯净容器安装"


def test_stage_tree_builds_complete_layout(tmp_path: Path) -> None:
    binary = tmp_path / "solen"
    binary.write_bytes(b"\x7fELF-fake")
    licenses = tmp_path / "LICENSES"
    licenses.mkdir()
    (licenses / "NOTICE.txt").write_text("notice", encoding="utf-8")
    player = tmp_path / "player"
    player.mkdir()
    (player / "README.txt").write_text("system mpv", encoding="utf-8")

    stage = tmp_path / "stage"
    lr.stage_tree(
        stage,
        lr.StageSpec(
            binary=binary,
            licenses_dir=licenses,
            player_dir=player,
            prefix="usr",
            managed_by="rpm",
            version="0.7.10",
        ),
    )

    assert (stage / "usr/bin/solen").is_file()
    assert (stage / "usr/lib/solen/LICENSES/NOTICE.txt").is_file()
    assert (stage / "usr/lib/solen/player/README.txt").is_file()
    assert (stage / "usr/lib/solen/.solen-managed-by").read_text(encoding="utf-8") == "rpm\n"
    desktop = (stage / "usr/share/applications/org.solenapp.Solen.desktop").read_text(encoding="utf-8")
    assert "Exec=solen %u" in desktop
    assert "Icon=org.solenapp.Solen" in desktop
    assert "{{" not in desktop
    metainfo = (stage / "usr/share/metainfo/org.solenapp.Solen.metainfo.xml").read_text(encoding="utf-8")
    assert 'version="0.7.10"' in metainfo
    for _, size_dir in lr.ICON_MAP:
        assert (stage / f"usr/share/icons/hicolor/{size_dir}/apps/org.solenapp.Solen.png").is_file()
    assert (stage / "usr/share/icons/hicolor/scalable/apps/org.solenapp.Solen.svg").is_file()


def test_flatpak_manifest_and_metadata_validate() -> None:
    manifest = lf.validate_manifest_and_metadata(strict_tools=False)
    assert manifest.app_id == "org.solenapp.Solen"
    assert manifest.runtime == "org.gnome.Platform"
    assert "--socket=x11" in manifest.finish_args
    assert "--socket=wayland" in manifest.finish_args
    assert "--device=dri" in manifest.finish_args

    meta = lf.render_flatpak_metadata(manifest, "aarch64")
    assert "name=org.solenapp.Solen\n" in meta
    assert "runtime=org.gnome.Platform/aarch64/47\n" in meta
