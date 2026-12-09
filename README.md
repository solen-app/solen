<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="112" alt="Solen">
</p>

<h1 align="center">Solen</h1>

<p align="center">以视频为中心的原生桌面下载器：贴一个或多个地址，自动识别推进，只在需要你决定时停下。</p>

<p align="center">
  <a href="https://github.com/solen-app/solen/releases/latest"><img src="https://img.shields.io/github/v/release/solen-app/solen?style=flat-square&label=release" alt="Release"></a>
  <a href="https://github.com/solen-app/solen/actions/workflows/check.yml"><img src="https://img.shields.io/github/actions/workflow/status/solen-app/solen/check.yml?branch=main&style=flat-square&label=check" alt="check"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-555?style=flat-square" alt="macOS | Windows | Linux">
  <img src="https://img.shields.io/badge/Rust-GPUI-dea584?style=flat-square&logo=rust&logoColor=white" alt="Rust + GPUI">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT"></a>
</p>

<p align="center">
  <a href="#下载安装">下载安装</a> ·
  <a href="#功能">功能</a> ·
  <a href="#插件系统">插件系统</a> ·
  <a href="#外部控制">外部控制</a> ·
  <a href="#路线图">路线图</a> ·
  <a href="#技术栈与结构">技术栈与结构</a> ·
  <a href="#从源码构建">从源码构建</a> ·
  <a href="CHANGELOG.md">更新日志</a> ·
  <a href="CONTRIBUTING.md">参与开发</a>
</p>

Solen 是用 Rust 写的原生桌面应用，界面由 GPUI 与 wgpu 直接绘制，不是 Electron，也不是套在网页里的壳。它以任务为中心：
一条链接从粘贴起就是列表里的一个任务，自动走完识别、插件解析或在内置网页里抓流、下载与封装，仅在需要你做决定（选清晰度、
选文件、选流、过人机验证或登录）时停下。支持 HLS（m3u8）点播与直播录制、内置网页找流（HLS 与 MP4 / WebM 等直链视频）、
多连接分段文件下载、磁力链接与种子文件（含做种、诊断与网络检测）、PikPak 云离线、可自由增减与沙盒隔离的插件系统，以及
本机 WebSocket JSON-RPC 控制协议。HLS 与文件下载由 [hs-m3u8](https://github.com/x-haose/hs-m3u8) 核心库驱动，BT 使用
静态链接的 libtorrent。

<p align="center">
  <img src=".github/screenshots/downloading.jpg" alt="下载中：左侧按状态分组的任务列表，右侧日蚀日冕进度圆盘、实时速度与信号">
</p>

<table>
  <tr>
    <td width="50%"><img src=".github/screenshots/choosing.jpg" alt="等你处理：四档清晰度同心环、音轨与输出格式选择"></td>
    <td width="50%"><img src=".github/screenshots/finished.jpg" alt="下载完成：时长、大小、画面尺寸、用时与操作"></td>
  </tr>
  <tr>
    <td align="center">选择清晰度与音轨</td>
    <td align="center">下载完成</td>
  </tr>
</table>

## 下载安装

### 通过 Homebrew 安装（macOS）

```sh
brew install --cask solen-app/tap/solen
```

### 通过 Scoop 安装（Windows）

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

### 下载安装包

到 [Releases](https://github.com/solen-app/solen/releases/latest) 下载对应平台的安装包：

| 平台 | 安装包 | 要求与说明 |
|---|---|---|
| macOS | `Solen_<版本>_aarch64.dmg` | macOS 11 及以上，Apple 芯片；已由 Apple `Developer ID` 签名与公证 |
| Windows（安装版） | `solen_<版本>_x64-setup.exe` | Windows 10 / 11 x64（Inno Setup 7 深色安装向导，随带 MSVC 运行库）；装在当前用户下（默认 `%USERPROFILE%\Solen`，无需管理员），数据保存在安装目录的 `data` 文件夹中 |
| Windows（便携版） | `solen_<版本>_x64.zip` | 解压即用（自带 `data` 目录与 MSVC 运行库），不写注册表，升级时下载新版替换程序文件并保留 `data` 目录即可 |
| Linux | `solen_<版本>_amd64.deb` | 在 Ubuntu 24.04 上构建；依赖 WebKitGTK 4.1、GTK 3 |

第一次打开与从旧版升级时：

- **macOS**：安装包已由 Apple `Developer ID` 签名与公证，把应用拖进「应用程序」即可直接打开。从 `0.5.x` 升级时，首次启动会自动将 `~/Library/Application Support/hs-dlx` 迁入 `solen`。若所装插件需要读取本机浏览器登录信息，须在「系统设置 → 隐私与
  安全性 → 完全磁盘访问权限」里打开 Solen（从无正式签名的 `0.5.x` 升级时需重新开启一次，此后的版本升级不再丢失该授权）。
- **Windows**：安装包暂未代码签名，SmartScreen 拦下时点「更多信息 → 仍要运行」。从旧版升级时，首次启动会自动将 `%APPDATA%\solen` 或
  `%APPDATA%\hs-dlx` 下的旧数据迁入安装目录的 `data` 文件夹。
- **Linux**：`sudo apt install ./solen_<版本>_amd64.deb`（从 `0.5.x` 升级时首次启动自动将 `~/.local/share/hs-dlx` 迁入 `solen`）。托盘图标走 StatusNotifierItem，纯 GNOME 需安装 AppIndicator
  扩展。

每个版本附 `SHA256SUMS` 与 `.minisig` 发布签名，下载后可校验：`shasum -a 256 -c SHA256SUMS --ignore-missing`。

## 功能

**以任务为中心与单一入口**

- 粘贴任何链接（m3u8、网页、直链文件、磁力链接、`.torrent` 链接、迅雷 `thunder://` / QQ 旋风 `qqdl://` / 快车 `flashget://`，
  以及浏览器开发者工具「复制为 cURL」的整条命令）即成为一个任务并自动推进；支持一次粘贴多行（最多 50 条），分别独立推进。
- 没有可选项的任务（单个文件、单档 HLS、直播、单文件种子）默认直接开始，也可在设置里打开「开始前先停下确认」。
- 左侧任务列表按「等你处理 / 进行中 / 已完成」分组，右侧舞台聚焦当前选中任务；不需要你手动判断该走解析还是去网页抓流。

**下载 HLS（点播与直播）**

- 自动探测多档清晰度与码率、音轨、时长与预估大小；同心环支持 ↑ ↓ 键盘切档，回车开始。
- 支持 TS 与 fMP4 分片、AES-128 加密、独立音轨；无损转封装为 MP4，也可输出可直接播放的本地 HLS 或两者都要。
- 断点续传：暂停、退出应用或断网后只补缺失分片。
- 直播录制按小时显示已录时段与缺片位置；随时停止并写出已录部分，离线也可写出。

**内置网页找流（HLS 与直链视频）**

- 没有插件认领的网页，或被 403 / 503 拒绝非浏览器请求的地址，自动在后台内置网页打开并寻找视频流（支持多任务并发名额与排队）。
- 同时识别 HLS 播放列表与 MP4 / WebM / MOV / M4V 等直链视频，提取清晰度线索并自动过滤媒体分片与广告短片（小于 5 MiB 的直链不自动采用，留给用户确认）。
- 遇到人机验证、需要登录或超时未抓到流时，任务停在「等你处理」，切到该任务即可直接在舞台里操作网页；验证通过后自动收起网页并继续。
- 下载自动继承网页的 Cookie、Referer 与 User-Agent，按同站与 SameSite 规则控制发送范围。

**下载文件**

- 支持多连接动态分段并行下载与断点续传，服务器限制连接数时自动降档。
- 首次请求核对文件身份，链接过期或登录失效后被换成的错误页不会被当成文件下完。

**磁力与种子**

- 粘贴磁力链接、`.torrent` 网址或点击粘贴栏「种子文件」打开本地种子；多文件种子可勾选要下的文件再开始。
- 自动补充公共 tracker（[ngosang/trackerslist](https://github.com/ngosang/trackerslist)，私有种子不补）；节点凑不齐全部内容时标「资源不足」并显示可凑齐比例。
- 异常退出后继续会先校验已下载分片；下载完成后可按分享率或时长自动做种并限制上传速度。
- 内置 BT 任务一键诊断与设置页网络检测（检查直连与经 SOCKS5 代理的 DHT、UDP tracker、IPv6、端口映射与 CGNAT）。

**云离线（PikPak）**

- 设置页通过设备授权登录你自己的 PikPak 账号（系统浏览器确认，应用不经手密码）。
- 磁力任务在取种子信息或选文件阶段均可一键转交 PikPak 云离线，云端完成后多连接分段取回本机并按 GCID 校验。
- 采用非官方接口，存在违反服务条款或封号风险；放弃任务仅删除本机文件，不改动网盘内容。

**网络、外观与桌面集成**

- 代理支持跟随系统、直连与指定代理（只填端口即可自动识别 SOCKS5 / HTTP），内置网页与插件共享同一网络出口；请求头可随时修改或重新粘贴 cURL 命令重试。
- 日蚀（青蓝）与血月（火红）两套单光源主题，GPU 实时渲染动态日冕背景，随下载状态与速度变化；系统开启减少动态效果时自动静止。

<p align="center">
  <img src=".github/screenshots/blood-moon.jpg" width="82%" alt="血月外观：下载中的动态日冕圆盘与分组任务列表">
</p>

- 关窗后在托盘继续下载，退出前若有未停任务先弹出窗口内确认面板；支持单实例链接转交、顶栏磁盘余量、设置页直接打开数据目录与第三方声明。
- macOS 与 Windows 支持自动检查更新、验证 minisign 发布签名并原地静默升级重启；Linux 提示前往下载页。

**不支持**

- DRM 保护的内容（Widevine、PlayReady、FairPlay 等）：命中即明确报错，不尝试绕过。

## 插件系统

Solen 内置通用插件机制，主应用本身不包含任何特定站点解析器的特例代码：

- **独立插件页**：通过顶栏插件按钮浏览、搜索或直接粘贴网址查找支持的插件；查看作者、权限、隔离方式、支持的网站、README 与版本记录。
- **插件仓库与外部来源**：默认接入官方合规仓库 [solen-app/plugins](https://github.com/solen-app/plugins)（收录如 `yt-dlp`、示例插件等公开合规插件），支持在插件页添加自定义第三方 GitHub 插件仓库，也可从 GitHub 仓库地址或本地目录安装。
- **按需依赖锁定与离线安装**：随应用内置 Python 3.13 与 QuickJS-NG；插件的 PyPI 依赖由锁定文件按平台校验 SHA-256 后离线安装到独立目录，互不干扰。支持多更新渠道（如稳定版 / 每日构建）、自动更新与一键换回上一版。
- **进程沙盒隔离**：未声明 `browser-cookies` 权限的插件在 macOS（Seatbelt + TCC `disclaim`）与 Linux（Landlock）上自动在沙盒中隔离运行，仅可读写自身数据与缓存目录并访问外网；Windows 插件隔离列在后续版本，安装确认页与详情页如实标明。
- **协议能力**：插件协议第 1 版覆盖解析（`resolve`）、下载（`download`）、HLS 密钥与分片回调（`key` / `segment`）及搜索（`search`，界面排在 0.10），编写与上架规范见 [PLUGINS.md](PLUGINS.md)。

## 外部控制

在「设置 → 外部控制」中开启（或启动时传入 `--control-port 0`）后，应用仅在 `127.0.0.1` 开放基于 WebSocket 的 JSON-RPC 2.0
控制服务，拒绝带 `Origin` 头的浏览器跨站连接，采用随机令牌鉴权，运行信息写入数据根目录的 `control.json`。外部脚本与自动化工具
可经协议粘贴链接、做选择、管理任务、修改设置与管理插件，完整协议文档见 [crates/control/README.md](crates/control/README.md)。

## 路线图

围绕视频做深：找得到、下得完、马上能看；普通文件、磁力与云离线也在同一个应用里下。

| 版本 | 状态 | 内容 |
|---|---|---|
| 0.6 | 已发布 | **以任务为中心、插件系统与控制协议**：单入口自动推进与多行粘贴、日蚀 / 血月新视觉语言、内置网页直链找流、通用插件系统与沙盒隔离、本机 WebSocket 控制协议、macOS Developer ID 签名与公证、Windows Inno Setup 安装程序与数据跟着安装目录走 |
| 0.7 | 规划中 | **浏览器扩展**（接管下载、媒体嗅探）、兼容 aria2 的 JSON-RPC；**批量下载**（导入列表、地址模板、播放列表与频道整批下）；下载队列、全局限速、计划任务、按类型分目录、Windows 插件隔离 |
| 0.8 | 规划中 | **边下边播与远程**：边下边播；局域网 Web 端控制与串流；无界面运行（NAS、Docker） |
| 0.9 | 规划中 | **视频深度**：DASH（点播与直播）、多音轨与字幕、HLS 输出 MKV、只下一段、直播回看、去广告、HTTP-FLV 直播录制 |
| 0.10 | 规划中 | **搜索插件**：插件提供视频与磁力搜索界面，搜到即下或边下边播（由独立第三方仓库承载，主应用不带资源） |

穿插在各版之间：Windows 代码签名、115 / 迅雷云离线、英文界面、HLS 与文件的无损提取纯音频。

## 技术栈与结构

| 层 | 用的什么 |
|---|---|
| 界面 | [GPUI](https://gpui.rs/)（经 gpui-kit）+ wgpu 日冕背景，GPU 直接绘制 |
| 嵌入网页 | [wry](https://github.com/tauri-apps/wry)：macOS 用 WKWebView，Windows 用 WebView2，Linux 用 WebKitGTK |
| 下载引擎 | [hs-m3u8](https://github.com/x-haose/hs-m3u8) 核心库（Rust、tokio）；BT 为静态链接的 [libtorrent](https://libtorrent.org) |
| 合并封装 | 静态链接的精简 FFmpeg，只做无损转封装，不需要另装 |
| 插件运行时 | 随应用内置 Python 3.13（python-build-standalone）与 QuickJS-NG；依赖库按锁定文件离线安装 |
| 进程隔离 | macOS Seatbelt + `disclaim`、Linux Landlock |
| 存储 | SQLite（随应用编译，Windows 支持程序旁 `data/` 便携模式） |
| 打包 | macOS `.dmg` 与 Linux `.deb` 使用 cargo-packager；Windows 使用 [Inno Setup](https://jrsoftware.org/isinfo.php) 7 |

```mermaid
flowchart TD
    desktop["apps/desktop<br/>GPUI 界面"]
    control["crates/control<br/>本地 WebSocket 控制协议"]
    app["crates/app<br/>任务存储、生命周期与数据目录，不依赖界面"]
    webview["crates/webview<br/>嵌入网页与 Cookie"]
    relay["crates/relay<br/>网页的本地代理中转"]
    instance["crates/instance<br/>单实例与链接转交"]
    macos["crates/macos<br/>macOS 应用钩子"]
    scene["crates/scene<br/>日冕动态背景（wgpu）"]
    core["hs-m3u8-core<br/>HLS 与文件引擎"]
    torrent["crates/torrent<br/>libtorrent 绑定"]
    cloud["crates/cloud<br/>网盘（PikPak）接口"]
    plugin["crates/plugin<br/>插件清单、认领、安装与进程"]
    sandbox["crates/sandbox<br/>插件子进程沙盒隔离"]
    desktop --> control
    desktop --> app
    desktop --> webview
    desktop --> relay
    desktop --> instance
    desktop --> macos
    desktop --> scene
    control --> app
    app --> core
    app --> torrent
    app --> cloud
    app --> plugin
    plugin --> sandbox
    cloud --> core
```

依赖只朝箭头方向：`crates/app` 不认识任何界面框架，`crates/plugin` 不依赖下载核心与业务层，各平台 crate 互不依赖、只由桌面端组合。
这些规则由 `scripts/check_deps.sh` 在检查里强制执行。

## 从源码构建

需要 Rust（版本见 `rust-toolchain.toml`）、[uv](https://docs.astral.sh/uv/)、CMake、Ninja 与 Perl；Linux 另需
WebKitGTK 4.1、GTK 3、xkbcommon 与 fontconfig 开发包；Windows 打包另需 Inno Setup 7.1+。

```sh
make ffmpeg          # 编译静态链接的精简 FFmpeg（只需一次）
make libtorrent      # 编译 BT 引擎用的 libtorrent 与 OpenSSL（只需一次，需 CMake、Ninja、Perl）
make runtime         # 备好随应用带的 Python 与 QuickJS-NG（只需一次）
cargo run -p solen   # 运行
make check           # 全部检查（含格式、依赖方向、抑制检查、deny、许可证、clippy、doc、测试与覆盖率）
make package         # 构建本机平台的安装包
```

各平台的环境准备、检查项、分支与发版流程见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 使用须知

请只下载你有权下载的内容，并遵守所在地的法律与网站的服务条款。Solen 不提供任何资源，也不内置资源搜索。云离线以第三方
客户端的方式接入（用 PikPak 安卓客户端的公开参数调它的接口），使用的是你自己的账号，与这些服务没有关联。插件为按需安装
的外部代码（默认官方仓库仅收录公开合规插件，第三方仓库由各自维护者负责）；使用个人账号或浏览器登录信息下载受限视频时，
账号可能面临被限制或封禁的风险。

## 许可证

[MIT](LICENSE)。安装包内静态链接与随带的第三方软件（含 LGPL-2.1 的 FFmpeg、Python 与 QuickJS-NG 等）的完整声明见
[apps/desktop/LICENSES](apps/desktop/LICENSES)，安装后也可在「设置 → 更新与关于 → 第三方声明」中直接打开。
