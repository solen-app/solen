<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="76" alt="">
</p>

<h1 align="center">Solen</h1>

<p align="center">
  <strong>免费开源的原生桌面下载器</strong><br>
  保存多音轨网页视频与字幕，录制和预约直播，离线处理媒体，管理文件、BT 与插件来源。<br>
  macOS · Windows · Linux
</p>

<p align="center">
  <a href="https://solenapp.org/zh/download"><strong>下载</strong></a> ·
  <a href="https://solenapp.org/zh/guide">使用指南</a> ·
  <a href="https://solenapp.org/zh/plugins">插件</a> ·
  <a href="https://github.com/solen-app/solen/releases/latest">发布记录</a> ·
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-TW.md" lang="zh-Hant">繁體中文</a>
</p>

[![Solen 在 macOS 上展示《食既》的统一视频选轨预览舞台，已选中 720p 和 MP4。](.github/screenshots/second-contact-zh.webp)](https://solenapp.org/zh/watch/second-contact/)

<p align="center">
  <a href="https://solenapp.org/zh/guide#tour">看图上手</a> ·
  <a href="https://solenapp.org/zh/guide#live">录制直播</a> ·
  <a href="https://solenapp.org/zh/guide#batch">批量下载</a> ·
  <a href="crates/control/README.md">脚本控制</a>
</p>

## 第一次下载，保存一场日食

[《食既》](https://solenapp.org/zh/watch/second-contact/)是一段八秒的无声日食短片。[装好 Solen](https://solenapp.org/zh/download) 就能试，无需注册或安装插件。

```text
https://solenapp.org/zh/watch/second-contact/
```

1. 把放映页地址粘贴到 Solen，按回车提交。
2. 在「等你处理」里打开任务（**选择媒体**），保持选中多画质 HLS 候选并点「开始下载」（无音轨短片显示「下载画面」）。全新安装默认对无歧义任务按画质上限（默认 1080p）自动开始下载并保存成片 MP4。
3. 如需在下载前预览和挑选轨道，在顶栏「下载设置」切换为「全部先确认」，点「下一步 · 选轨」进入统一视频选轨预览舞台——选择 **720p** 与 **MP4**（或 MKV / HLS、多音轨/字幕及关键帧裁切区间），核对保存位置后点「开始下载」。

## 下载安装

**任务库自动备份**：升级任务数据库表结构前，Solen 会在数据目录自动生成 `tasks.sqlite.bak-v*` 备份（保留最近 2 个旧结构版本）。旧版本程序无法直接打开升级后的任务库，如需回退可按提示从备份文件恢复。

- **[macOS · DMG](https://solenapp.org/dl/macos)**　适用于搭载 Apple 芯片、运行 macOS 11 及以上版本的 Mac。打开后将 Solen 拖入「应用程序」。应用已通过 Apple Developer ID 签名与公证，并随包内置官方 Safari 扩展（`.appex`）。
- **Windows · 安装版与便携版 ZIP（x64 与 ARM64）**　适用于 Windows 10 / 11。x64 官网直链：**[安装版](https://solenapp.org/dl/windows)**、**[便携版 ZIP](https://solenapp.org/dl/windows-portable)**；ARM64 安装版与便携包见 [GitHub 发布页](https://github.com/solen-app/solen/releases/latest)。首次安装请选用专用的空文件夹，便携版升级时保留 `data/` 目录，安装版与便携版分开放置。
- **Linux · `.deb`、`.rpm` 与 Flatpak（x64 与 ARM64）**　amd64 Debian/Ubuntu 直链：**[Linux · DEB](https://solenapp.org/dl/linux)**（按[下载页的 APT 命令](https://solenapp.org/zh/download)一并安装 GTK 3 与 WebKitGTK 4.1 依赖）；ARM64 `.deb`、x86_64 / aarch64 `.rpm` 与离线 `.flatpak` 单文件包见 [GitHub 发布页](https://github.com/solen-app/solen/releases/latest)。

<details>
<summary><strong>用 Homebrew、Scoop 或 Winget 安装</strong></summary>

**macOS（Homebrew）**

```sh
brew install --cask solen-app/tap/solen
```

**Windows（Scoop）**

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

**Windows（Winget）**

```powershell
winget install Solen.Solen
```

Winget 清单随每次发版自动同步至 `microsoft/winget-pkgs`。以后使用同一个包管理器更新即可。

</details>

<details>
<summary><strong>验证安装包，或从 hs-dlx 升级</strong></summary>

[GitHub 发布页](https://github.com/solen-app/solen/releases/latest)提供 `SHA256SUMS` 和各平台安装包对应的 `.minisig` 签名文件。Windows 安装程序暂未使用 Authenticode 签名，运行前可核对[官方摘要与签名](https://solenapp.org/zh/download#signing)。

用 minisign 验签时，将安装包、同名 `.minisig` 签名文件和[公钥](apps/desktop/update.pub)放在同一目录，把 `PACKAGE` 替换为实际文件名：

```sh
minisign -Vm PACKAGE -p update.pub
```

从 hs-dlx 0.5.x 升级时，手动安装一次 Solen。首次启动会迁移任务和设置。在 macOS 上，读取浏览器登录信息的插件可能需要重新授权。

</details>

## 核心能力

**多音轨视频与网页多语字幕**

粘贴网页地址、HLS 播放列表（`.m3u8`）或非 DRM 网页 DASH 清单（`.mpd`），由宿主 Rust 引擎高速并发拉取并混流。统一视频选轨预览舞台支持多音轨与网页视频多语字幕组合（软封装或外挂 `.srt`）、基于关键帧的精确时间段裁切，并支持对已完成视频在零视频流量下按需补字幕。

**直播滑窗回看与直播预约**

录制 HLS 或 DASH 直播时，可从当前时刻、滑窗最早起点或指定回看时长开录，时间线清晰标注缺口并支持断网离线导出；HTTP-FLV 原生支持断流自动重连与分段安全落盘。在新建首页切换到「直播预约」模式即可加入「等待开播」分组，无人值守监测开播并自动定时分段录制。

**文件批量、BT 控制与边下边播**

一次最多粘贴 2,000 行，支持 `[001-100]` 地址展开模板、按站点/文件类型/扩展名持久化批量规则与拖拽投递。BT 支持下载中动态增删文件、顺序下载与视频首尾块优先、做种上限以及 TCP/UDP 与 CGNAT 网络诊断。顺序 BT、直链视频与 HLS/DASH 均支持随包内置的双主题全格式边下边播窗口（可随时切往外部播放器）。磁力链接也可授权自己的 PikPak 账号离线取回。

**「媒体处理」统一工作台**

全宽工作台整合多轨时间线、横向模块化组装流水线与常用预设：
- **本地离线无损工具箱**（内置静态 FFmpeg）：MKV ↔ MP4 转封装、无损提取原音轨、混流外挂音轨与软字幕、关键帧无损截取与兼容片段无损拼接，完整保留章节与封面；
- **硬件加速有损转码**：按需验签下载转码组件或复用本机 FFmpeg，优先调用 VideoToolbox / NVENC / QSV / AMF 硬件编码器；
- **开放沙盒后处理插件**（`provides.postprocess`）：可为新下载配置自动后处理流水线，运行在独立队列中，不占用网络下载并发名额，且永不覆盖原始成品文件。

**原生「浏览」、`⌘K` 统一浮层与调度控制**

顶栏常驻「浏览」工作台与 `⌘K` 统一搜索/粘贴解析浮层，支持整目录游标分批下载、按账号隔离的 `cache://` 高清缩略图，以及零落盘纯内存复用浏览器/扩展 Cookie。支持单任务定时开始、分时段并发与全局限速调度，以及队列全部完成后的安全睡眠或关机。

<details>
<summary><strong>支持的输入、实时更新、自动化与隐私</strong></summary>

- 支持文件直链、网页地址、磁力链接、`.torrent` 种子、InfoHash 与浏览器的「复制为 cURL」命令（含显式 `POST` cURL，敏感头与请求体仅驻留内存不落盘）。
- 自动比对发布者提供的 SHA-256 或 MD5 校验值。
- **前台零轮询实时更新**：窗口在前台时订阅匿名只读更新广播（`wss://solenapp.org/updates/live`，收起至托盘或睡眠自动断开），经边缘加速下载（回退 GitHub Releases）并强制使用内置公钥离线 `minisign` 验签。
- **本机自动化**：支持默认关闭的本机 `aria2` JSON-RPC 2.0 兼容层与原生 WebSocket [控制协议](crates/control/README.md)（`--control-port 0`），均仅监听 `127.0.0.1` 并强制校验令牌。
- 界面支持简体中文、繁体中文和英文，可切换[日蚀](.github/screenshots/second-contact-zh.webp)与[血月](.github/screenshots/blood-moon.jpg)主题。

</details>

## 浏览器扩展与插件

- **[浏览器扩展](https://github.com/solen-app/extension)**　四大官方渠道齐全：**[Chrome Web Store](https://chromewebstore.google.com/detail/solen-browser-extension/coiiepkdgdmgpcjhcnlicfaankpkonli)**、**[Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/ohlknknbajjhbgeinagempjhnpmbpblb)**、**[Firefox Add-ons (AMO 正式版)](https://addons.mozilla.org/firefox/addon/46c3d07172764ce0bb5a/)** 以及随 macOS `Solen.app` 内置的 **Safari Web Extension**。自动接管需扩展 `>= 0.7.1`，按站点授权普通窗口 Cookie 纯内存注入需扩展 `>= 0.8.0`（免 macOS 完全磁盘访问权限，插件留在 OS 沙盒内运行）。
- **[插件](https://solenapp.org/zh/plugins)**　可在官网插件目录浏览，或在应用内直接安装[官方合规插件仓库](https://github.com/solen-app/plugins)（含 `yt-dlp`、`Telegram`、`GitHub`、`Hugging Face`、`WebDAV / OpenList` 与 `图文与播客合集`）及第三方插件仓。双索引支持 `minisign` 验签，未声明 `browser-cookies` 的插件全程运行于三端 OS 沙盒中。开发指南见[插件开发者文档](https://solenapp.org/zh/plugins/develop)与 [PLUGINS.md](PLUGINS.md)。

**隐私与联网**　任务记录保存在本机。桌面应用不发送使用统计，也不自动上传崩溃日志。下载会连接来源网站，插件和 BT 节点也会联网。详见[隐私与联网说明](https://solenapp.org/zh/privacy)。

请只下载有权保存的内容。Solen 不支持受 DRM 保护的媒体。

## 从源码构建

Solen 使用 Rust 编写。[GPUI](https://gpui.rs/) 绘制桌面界面，[hs-m3u8](https://github.com/x-haose/hs-m3u8) 负责流媒体和文件下载，[libtorrent](https://libtorrent.org/) 负责 BT 传输。应用自带用于转封装与无损处理的 FFmpeg。

先按[开发环境说明](CONTRIBUTING.md#环境)准备 Rust、uv、CMake、Ninja、Perl 和平台依赖，在仓库根目录执行：

```sh
make libtorrent
make runtime
cargo run --locked -p solen
```

提交前运行 `make check`。离线构建、打包和测试工具见[参与开发](CONTRIBUTING.md)。

<details>
<summary><strong>项目结构、插件开发与本机控制</strong></summary>

- [桌面界面](apps/desktop)和[本机控制接口](crates/control/README.md)共用[应用层](crates/app)，任务状态与 SQLite 存储由应用层管理。[依赖检查](scripts/check_deps.sh)确保应用层不依赖界面框架。
- [插件协议](PLUGINS.md)覆盖第 1–3 版（`provides.{claims,storage,generic,postprocess}`）、声明式原生界面、账号级多路复用与三端 OS 沙盒。程序自带 CPython 和 QuickJS-NG，可从[官网开发者文档](https://solenapp.org/zh/plugins/develop)、[示例插件](plugins/example)或[官方插件仓库](https://github.com/solen-app/plugins)入手。
- 需要自动化时，启用「外部控制」（原生 WebSocket 或 `aria2` JSON-RPC 2.0）或使用 `--control-port 0` 启动应用。请勿分享 `control.json` 中的令牌。

</details>

## 反馈与支持

在 GitHub 讨论区[提问](https://github.com/solen-app/solen/discussions/categories/q-a)或[提出功能建议](https://github.com/solen-app/solen/discussions/categories/ideas)。

[报告故障或更正文档](https://github.com/solen-app/solen/issues/new/choose)。报告故障时请写明系统、Solen 版本、操作步骤和实际提示，隐去个人路径、私有链接和凭据。[安全漏洞请私密报告](SECURITY.md)。

遇到官方仓库中插件的问题，请到[插件仓库反馈](https://github.com/solen-app/plugins/issues/new)，附上插件版本和出错步骤，切勿提供验证码或登录会话。

如果 Solen 帮你留住了想保存的内容，欢迎在 [GitHub 上点亮 Star](https://github.com/solen-app/solen)，或把[《食既》](https://solenapp.org/zh/watch/second-contact/)分享给朋友。

[官网](https://solenapp.org/zh/) · [更新日志](CHANGELOG.md) · [MIT 许可证](LICENSE) · [第三方声明](apps/desktop/LICENSES)
