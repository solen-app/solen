#!/usr/bin/env bash
# 依赖方向检查：各 crate 的正常依赖与构建依赖（全部目标平台）中不得出现
# 所列的包。测试依赖不在此列。命中时打印依赖路径并以 1 退出。
set -euo pipefail

# 每行：<包> <不得依赖的包>...，含传递依赖
rules=(
  "solen-app gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-control"
  # 控制协议建在业务层上，不知道界面
  "solen-control gpui-kit gpui-pre wry solen-webview solen-instance solen-macos"
  # 桌面应用的平台 crate 互不依赖，只由 solen 组合
  "solen-webview hs-m3u8-core solen-app solen-instance solen-macos solen-relay solen-torrent"
  "solen-instance hs-m3u8-core solen-app gpui-kit gpui-pre wry solen-webview solen-macos solen-relay solen-torrent"
  "solen-macos hs-m3u8-core solen-app gpui-kit gpui-pre wry solen-webview solen-instance solen-relay solen-torrent"
  "solen-relay hs-m3u8-core solen-app gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-torrent"
  # BT 引擎只包一层 libtorrent，不知道任务、界面与 HLS
  "solen-torrent hs-m3u8-core solen-app gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-relay"
  # 离线无损工具箱只封装静态 FFmpeg 与本地媒体读写，不知道任务、存储、插件、网络与界面
  "solen-toolbox hs-m3u8-core solen-app solen-plugin solen-control gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-relay solen-torrent solen-cloud rusqlite reqwest"
  # 云离线只管与网盘的接口（经 core 发请求），不知道任务、存储、插件与界面
  "solen-cloud solen-app solen-plugin gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-relay solen-torrent rusqlite"
  # 子进程隔离只封装操作系统沙盒原语，不知道任何业务、下载核心与界面
  "solen-sandbox hs-m3u8-core solen-app solen-plugin solen-control gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-relay solen-torrent solen-cloud rusqlite"
  # 插件只管清单、认领、协议、安装校验与进程，不知道下载核心、任务、存储、控制协议与界面
  "solen-plugin hs-m3u8-core hs-m3u8-hls hs-m3u8-dash hs-m3u8-remux hs-m3u8-subtitle hs-m3u8-sysproxy hs-m3u8-ffmpeg-sys solen-app solen-control gpui-kit gpui-pre wry solen-webview solen-instance solen-macos solen-relay solen-torrent solen-cloud rusqlite"
)

# 每行：<包> <不得直接依赖的包>...：只经由 core 的再导出（core::hls、core::remux）使用
direct_rules=(
  "solen-app hs-m3u8-hls hs-m3u8-dash hs-m3u8-remux hs-m3u8-subtitle hs-m3u8-sysproxy hs-m3u8-ffmpeg-sys"
  "solen hs-m3u8-hls hs-m3u8-dash hs-m3u8-remux hs-m3u8-subtitle hs-m3u8-sysproxy hs-m3u8-ffmpeg-sys"
)

tree() {
  cargo tree --locked -e normal,build --target all "$@"
}

status=0
for rule in "${rules[@]}"; do
  read -r -a words <<< "$rule"
  package=${words[0]}
  deps=$(tree -p "$package" --prefix none --format '{p}' | awk '{print $1}' | sort -u)
  for name in "${words[@]:1}"; do
    if grep -qx -- "$name" <<< "$deps"; then
      echo "${package} 不得依赖 ${name}，依赖路径：" >&2
      tree -p "$package" -i "$name" >&2
      status=1
    fi
  done
done
for rule in "${direct_rules[@]}"; do
  read -r -a words <<< "$rule"
  package=${words[0]}
  deps=$(tree -p "$package" --depth 1 --prefix none --format '{p}' | awk '{print $1}' | sort -u)
  for name in "${words[@]:1}"; do
    if grep -qx -- "$name" <<< "$deps"; then
      echo "${package} 不得直接依赖 ${name}，经由 hs-m3u8-core 的再导出使用" >&2
      status=1
    fi
  done
done

# 主应用与子 crate 只提供通用插件机制，除 0.5.x 旧版本数据迁移及其测试外不得出现特定插件（yt-dlp）的分支、标识或路径
while IFS= read -r -d '' file; do
  if grep -q -i -E 'yt-dlp|ytdlp|yt_dlp' -- "$file"; then
    case "$file" in
      crates/app/src/legacy.rs|crates/app/src/store.rs|crates/app/tests/plugins.rs) ;;
      *)
        echo "${file} 不得出现特定插件（yt-dlp）的引用，仅旧版本数据迁移允许：" >&2
        grep -n -i -E 'yt-dlp|ytdlp|yt_dlp' -- "$file" >&2
        status=1
        ;;
    esac
  fi
done < <(git ls-files -z -co --exclude-standard -- crates/ apps/)

# 插件仓库 CI 单独编译 plugin-check（不带 --workspace 与 dev-dependencies），防止依赖工作区特性合并才编得过
cargo check --locked -p solen-plugin --bins
exit "$status"
