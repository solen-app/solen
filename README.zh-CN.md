<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="76" alt="">
</p>

<h1 align="center">Solen</h1>

<p align="center">
  <strong>免费开源的桌面下载器</strong><br>
  保存网页视频和原音轨，录制直播，管理文件与 BT 下载。<br>
  macOS · Windows · Linux
</p>

<p align="center">
  <a href="https://solenapp.org/zh/download"><strong>下载</strong></a> ·
  <a href="https://solenapp.org/zh/guide">使用指南</a> ·
  <a href="https://solenapp.org/zh/plugins">插件</a> ·
  <a href="https://github.com/solen-app/solen/releases/latest">发布记录</a> ·
  <a href="README.md" lang="en">English</a>
</p>

[![Solen 在 macOS 上识别到《食既》的 720p 和 360p 两档画质，已选中 720p 和 MP4。](.github/screenshots/second-contact-zh.webp)](https://solenapp.org/zh/watch/second-contact/)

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

1. 把放映页地址粘贴到 Solen。如果地址仍在输入框里，按一次回车。
2. 在「等你处理」里打开任务。选择 **HLS** 一行的 `master.m3u8`，点「使用这条」。
3. 选择 **720p** 和 **MP4**，核对保存位置，点「开始下载」。打开成片，确认能离线播放完整的 8 秒。

> 从 0.7.6 起，全新安装默认对无歧义任务自动开始下载（默认画质上限 1080p，重名或存在多候选时停下确认），升级保留原来的选择。可在顶栏「下载设置」中切换为「先确认」，在开始前逐一核对文件名与保存目录。

## 下载安装

**任务库自动备份**：升级任务数据库表结构前，Solen 会在数据目录自动生成 `tasks.sqlite.bak-v*` 备份（保留最近 2 个旧结构版本）。旧版本程序无法直接打开升级后的任务库，如需回退可按提示从备份文件恢复。

- **[macOS · DMG](https://solenapp.org/dl/macos)**　适用于搭载 Apple 芯片、运行 macOS 11 及以上版本的 Mac。打开后将 Solen 拖入「应用程序」。应用已签名并通过 Apple 公证。
- **[Windows · 安装版](https://solenapp.org/dl/windows)**　适用于 Windows 10 / 11 x64。默认安装到当前用户目录，首次安装请为 Solen 选择专用的空文件夹。
- **[Windows · 便携版 ZIP](https://solenapp.org/dl/windows-portable)**　首次使用请解压到专用空文件夹。升级时保留原有的 `data` 目录，安装版与便携版分开放置。
- **[Linux · DEB](https://solenapp.org/dl/linux)**　在 Ubuntu 24.04 上构建，适用于 amd64。使用[下载页的 APT 命令](https://solenapp.org/zh/download)一并安装 GTK 3 和 WebKitGTK 4.1 等依赖。

<details>
<summary><strong>用 Homebrew 或 Scoop 安装</strong></summary>

**macOS**

```sh
brew install --cask solen-app/tap/solen
```

**Windows**

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

以后用同一个包管理器更新。

</details>

<details>
<summary><strong>验证安装包，或从 hs-dlx 升级</strong></summary>

[GitHub 发布页](https://github.com/solen-app/solen/releases/latest)提供 `SHA256SUMS` 和各平台安装包对应的 `.minisig` 文件。Windows 安装程序暂未使用 Authenticode 签名，运行前可核对[官方摘要与签名](https://solenapp.org/zh/download#signing)。

用 minisign 验签时，将安装包、同名签名文件和[公钥](apps/desktop/update.pub)放在同一目录，把 `PACKAGE` 替换为实际文件名。

```sh
minisign -Vm PACKAGE -p update.pub
```

从 hs-dlx 0.5.x 升级时，手动安装一次 Solen。首次启动会迁移任务和设置。在 macOS 上，读取浏览器登录信息的插件可能需要重新授权。

</details>

## 按任务选择下载方式

**保存视频或原音轨**

粘贴网页地址、HLS 播放列表（`.m3u8`）或 DASH 清单直链（`.mpd`）。Solen 会在支持的网页上查找视频。如果没有找到，可以在内置网页里点一次播放。找到后可选择音轨，保存为本地 HLS、无损封装为 MP4，或只提取原音轨。

**录制直播**

录制 HLS 或 DASH 直播时，时间线会标出录到的时段和缺失的片段。即使中途断网，也能把已经录到的部分导出。

**批量下载和续传**

一次最多粘贴 2,000 行。开始前可以核对重复项、给整批设置画质上限，再为个别视频单独调整。急用的文件可以移到队首，也能单独限速。链接过期时可换源，无法确认内容一致时可另存重下，保留原任务的进度。

**从种子里挑选文件**

粘贴磁力链接或打开 `.torrent`，选中需要的文件，跳过其他内容。也可以授权自己的 PikPak 账号，把磁力链接交给它离线下载，完成后再取回文件。

<details>
<summary><strong>支持的链接、画质偏好与文件校验</strong></summary>

- 除了网页和文件直链，也能粘贴磁力链接、种子地址、InfoHash 或浏览器的「复制为 cURL」命令。命令中可能包含登录凭据，请勿公开。
- 可以设置画质上限。如果所有选项都超过上限，Solen 会选最低的一档。可调整同时下载的任务数，设置全局或单项限速。限速不影响直播录制。
- 将发布者提供的 SHA-256 或 MD5 与成品比对。单独计算本地文件的哈希值，无法确认下载的是预期文件。
- 界面支持简体中文、繁体中文和英文，可切换[日蚀](.github/screenshots/second-contact-zh.webp)与[血月](.github/screenshots/blood-moon.jpg)主题。

</details>

## 浏览器与站点支持

- **[浏览器扩展](https://github.com/solen-app/extension)**　从 Chrome、Edge 或 Firefox 发送选中的媒体或整组链接。扩展已独立于 `solen-app/extension` 仓库维护与发布（可从 [solenapp.org](https://solenapp.org/zh) 或浏览器商店获取）。自动接管需扩展 0.7.1 及以上版本，按站点授权 Cookie 内存注入需 0.8.0 及以上版本；通过提交表单导出的报表，请保留在浏览器下载。
- **[插件](https://solenapp.org/zh/plugins)**　在插件页粘贴网址，查找支持该站点的插件。安装前请核对来源、权限和隔离状态。请求 `browser-cookies` 权限的插件会在文件系统沙盒外运行。

**隐私与联网**　任务记录保存在本机。桌面应用不发送使用统计，也不自动上传崩溃日志。下载会连接来源网站，插件和 BT 节点也会联网。详见[隐私与联网说明](https://solenapp.org/zh/privacy)。

请只下载有权保存的内容。Solen 不支持受 DRM 保护的媒体。

## 从源码构建

Solen 使用 Rust 编写。[GPUI](https://gpui.rs/) 绘制桌面界面，[hs-m3u8](https://github.com/x-haose/hs-m3u8) 负责流媒体和文件下载，[libtorrent](https://libtorrent.org/) 负责 BT 传输。应用自带用于转封装的 FFmpeg。

先按[开发环境说明](CONTRIBUTING.md#环境)准备 Rust、uv、CMake、Ninja、Perl 和平台依赖。在仓库根目录执行以下命令。

```sh
make libtorrent
make runtime
cargo run --locked -p solen
```

提交前运行 `make check`。离线构建、打包和测试工具见[参与开发](CONTRIBUTING.md)。

<details>
<summary><strong>项目结构、插件开发与本机控制</strong></summary>

- [桌面界面](apps/desktop)和[本机控制接口](crates/control/README.md)共用[应用层](crates/app)，任务状态与 SQLite 存储由应用层管理。[依赖检查](scripts/check_deps.sh)确保应用层不依赖界面框架。
- [插件协议](PLUGINS.md)涵盖网址认领、解析、下载、登录与浏览。程序自带 Python 和 QuickJS-NG。可从[示例插件](plugins/example)入手，或查看[默认插件仓库](https://github.com/solen-app/plugins)。
- 需要自动化时，启用「外部控制」或使用 `--control-port 0` 启动应用。接口通过 WebSocket 提供 JSON-RPC 2.0 服务，仅监听 `127.0.0.1`。请勿分享 `control.json` 中的令牌。

</details>

## 反馈与支持

在 GitHub 讨论区[提问](https://github.com/solen-app/solen/discussions/categories/q-a)或[提出功能建议](https://github.com/solen-app/solen/discussions/categories/ideas)。

[报告故障或更正文档](https://github.com/solen-app/solen/issues/new/choose)。报告故障时请写明系统、Solen 版本、操作步骤和实际提示。截图和公开示例可选。请隐去个人路径、私有链接和凭据。[安全漏洞请私密报告](SECURITY.md)。

遇到 Telegram（非官方）或默认仓库中其他插件的问题，请到[插件仓库反馈](https://github.com/solen-app/plugins/issues/new)，附上插件版本和出错步骤。请勿提供验证码或登录会话。

如果 Solen 帮你留住了想保存的内容，欢迎在 [GitHub 上点亮 Star](https://github.com/solen-app/solen)，或把[《食既》](https://solenapp.org/zh/watch/second-contact/)分享给朋友。

[官网](https://solenapp.org/zh/) · [更新日志](CHANGELOG.md) · [MIT 许可证](LICENSE) · [第三方声明](apps/desktop/LICENSES)
