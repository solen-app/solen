# Solen Linux RPM 打包规范（适配 Fedora / RHEL / openSUSE）
#
# 由 scripts/linux_rpm.py 注入 _topdir、solen_version、solen_arch、solen_stage_dir 后调用 rpmbuild -bb 编译。
# 禁用 debuginfo 子包与 build-id 链接，确保在 Ubuntu/Fedora 构建机上均可产出结构一致、无冲突的二进制包。

%global debug_package %{nil}
%define _build_id_links none

Name:           solen
Version:        %{solen_version}
Release:        1
Summary:        Video-first native desktop downloader built with Rust and GPUI
License:        MIT
URL:            https://github.com/solen-app/solen
BuildArch:      %{solen_arch}

# 禁用跨发行版差异较大的自动 soname 扫描，显式声明 RPM 生态标准运行时包依赖
AutoReqProv:    no

Requires:       webkit2gtk4.1
Requires:       gtk3
Requires:       libxkbcommon-x11
Requires:       fontconfig
# Fedora 默认软件源未包含 mpv（位于 RPM Fusion Free）；使用 Recommends 既能在启用 RPM Fusion 时自动推荐，
# 也不阻断纯净 Fedora 环境的 dnf install 安装与主程序运行。
Recommends:     mpv
Recommends:     google-noto-sans-cjk-fonts

%description
Solen is a cross-platform native desktop downloader supporting HLS/DASH streams,
BitTorrent/magnet links, multi-connection HTTP downloads, and sandboxed plugins.

%install
rm -rf %{buildroot}
cp -a %{solen_stage_dir}/. %{buildroot}/

%files
%attr(0755, root, root) /usr/bin/solen
/usr/lib/solen
/usr/share/applications/org.solenapp.Solen.desktop
/usr/share/metainfo/org.solenapp.Solen.metainfo.xml
/usr/share/icons/hicolor/32x32/apps/org.solenapp.Solen.png
/usr/share/icons/hicolor/64x64/apps/org.solenapp.Solen.png
/usr/share/icons/hicolor/128x128/apps/org.solenapp.Solen.png
/usr/share/icons/hicolor/256x256/apps/org.solenapp.Solen.png
/usr/share/icons/hicolor/512x512/apps/org.solenapp.Solen.png
/usr/share/icons/hicolor/scalable/apps/org.solenapp.Solen.svg

%changelog
* Wed Dec 23 2026 Solen Maintainers <haose.xh@gmail.com> - %{solen_version}-1
- Package Solen %{solen_version} for %{solen_arch}
