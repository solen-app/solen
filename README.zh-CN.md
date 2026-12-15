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
  <a href="README.md">English</a> ·
  <strong>简体中文</strong> ·
  <a href="https://solenapp.org/zh">solenapp.org</a>
</p>

<p align="center">
  <a href="#下载安装">下载安装</a> ·
  <a href="#功能">功能</a> ·
  <a href="#浏览器扩展">浏览器扩展</a> ·
  <a href="#插件系统">插件系统</a> ·
  <a href="#外部控制">外部控制</a> ·
  <a href="#路线图">路线图</a> ·
  <a href="#技术栈与结构">技术栈与结构</a> ·
  <a href="#从源码构建">从源码构建</a> ·
  <a href="CHANGELOG.md">更新日志</a> ·
  <a href="CONTRIBUTING.md">参与开发</a>
</p>

Solen 是用 Rust 写的原生桌面应用，界面由 GPUI 与 wgpu 直接绘制，不是 Electron，也不是套在网页里的壳。它以任务为中心：一条链接从粘贴起就是列表里的一个任务，自动走完识别、插件解析或在内置网页里抓流、下载与封装，仅在需要你做决定（选清晰度、选文件、选流、过人机验证或登录）时停下。支持简体中文、繁体中文与英文三语界面，覆盖 HLS（m3u8）点播与直播录制、直链 DASH（`.mpd`）、无损原音轨提取、内置网页找流（HLS 与 MP4 / WebM 等直链视频）、多连接分段文件下载、下载队列与动态限速、批量预览与三层去重、过期链接换源恢复、磁力链接与种子文件（含做种、监听端口、DHT 与连接自愈）、PikPak 云离线、Chrome / Edge / Firefox 浏览器扩展、三端沙盒隔离的通用插件系统（协议第 1 版与第 2 版），以及本机 WebSocket JSON-RPC 控制协议。HLS、DASH 与文件下载由 [hs-m3u8](https://github.com/x-haose/hs-m3u8) 核心库驱动，BT 使用静态链接的 libtorrent。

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

可前往官网 [solenapp.org/zh](https://solenapp.org/zh)、使用包管理器，或在 GitHub Releases 下载安装包。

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

- **macOS**：安装包已由 Apple `Developer ID` 签名与公证，把应用拖进「应用程序」即可直接打开。从 `0.5.x` 升级时，首次启动会自动将 `~/Library/Application Support/hs-dlx` 迁入 `solen`。若所装插件需要读取本机浏览器登录信息（`browser-cookies`），应用提供贴靠在「系统设置 → 隐私与安全性 → 完全磁盘访问权限」旁的原生悬浮引导窗，可直接拖入 `Solen.app` 完成授权并恢复任务。
- **Windows**：安装包暂未代码签名，SmartScreen 拦下时点「更多信息 → 仍要运行」。从旧版升级时，首次启动会自动将 `%APPDATA%\solen` 或 `%APPDATA%\hs-dlx` 下的旧数据迁入安装目录的 `data` 文件夹。
- **Linux**：`sudo apt install ./solen_<版本>_amd64.deb`（从 `0.5.x` 升级时首次启动自动将 `~/.local/share/hs-dlx` 迁入 `solen`）。托盘图标走 StatusNotifierItem，纯 GNOME 需安装 AppIndicator 扩展。

每个版本附 `SHA256SUMS` 与 `.minisig` 发布签名（公钥在 `apps/desktop/update.pub`），下载后可校验：

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
```

## 功能

**以任务为中心、单一入口与批量下载**

- 粘贴任何支持的链接——HLS（`.m3u8`）、直链 DASH（`.mpd`）、网页、直链文件、磁力链接、纯 40 位十六进制 / 32 位 Base32 InfoHash、`.torrent` 网址、迅雷 `thunder://` / QQ 旋风 `qqdl://` / 快车 `flashget://`，以及浏览器开发者工具「复制为 cURL」的整条命令——单次最多 2,000 行。
- 粘贴或提交两条及以上链接时自动进入**批量预览**舞台，后台并发探测标题、大小与可选项，提供草稿内合并、与已有任务查重及目标路径冲突三层去重，批内失败项支持一键重试。
- 没有可选项的任务（单个文件、单档流媒体、直播、单文件种子）默认直接开始，也可在「设置 → 下载」中开启「开始前先停下确认」。
- 左侧任务列表按「等你处理 / 进行中 / 排队中 / 已完成」分组，支持搜索、类型筛选与多选批量操作。

**队列管理、动态限速、分目录与完成后校验**

- 支持配置同时下载上限（1–10，默认 3）、拖拽调序、置顶与「立即开始」；准备中、做种与直播录制不占并发名额。
- 支持全局与单任务动态下载限速，覆盖文件、点播、BT 与插件代下（直播录制例外）。
- 支持按文件类型自动分目录（可自定义扩展名与子目录）、重名策略（自动编号或停下询问）、打开来源页、定位文件，以及完成后单文件 **SHA-256 / MD5** 哈希计算与实时比对（默认开启 SHA-256）。

**下载 HLS、直链 DASH 与无损提取原音轨**

- 支持 HLS（`.m3u8`）点播与直播录制及直链 DASH（`.mpd`）：自动探测多档清晰度与码率、音轨、时长与预估大小；同心环支持 `↑` `↓` 键盘切档，回车开始。
- 支持 TS 与 fMP4 分片、AES-128 加密、独立音轨；无损转封装为 MP4 或可直接播放的本地 HLS（或两者都要），并支持无损提取原始音轨（`.m4a` / `.opus` / `.mka`）与断点续传。
- 支持设置「画质上限」（按短边限制）与兼容 / 画质取向；当所有候选清晰度均高于上限时，自动选取最接近上限的最低档直接下载，不额外暂停询问。
- 直播录制按小时显示已录时段与缺片位置；随时停止并写出已录部分，离线也可写出。

**内置网页找流（HLS 与直链视频）**

- 没有插件认领的网页，或被 `403` / `503` 拒绝非浏览器请求的地址，自动在后台内置网页打开并寻找视频流（支持多任务并发名额与排队）。
- 同时识别 HLS 播放列表与 `MP4` / `WebM` / `MOV` / `M4V` 等直链视频，提取清晰度线索并自动过滤媒体分片与广告短片（小于 5 MiB 或未知大小的直链不自动采用，留待用户确认）。
- 遇到人机验证、需要登录或超时未抓到流时停在「等你处理」，切到该任务即可直接在舞台里操作网页；验证通过后自动收起网页并继续，按同站与 `SameSite` 规则继承网页 Cookie、Referer 与 User-Agent。

**下载文件、过期链接换源与可选剪贴板监听**

- 支持多连接动态分段并行下载与断点续传，服务器限制连接数时自动降档，下载与续传全程核对响应身份，拒绝将 HTML 登录页或错误页当作成品写盘。
- **过期链接换源恢复**：文件、HLS / DASH 点播与网页视频因地址过期或鉴权失效失败后保留全部已下载进度，支持从来源页重新取址、交由认领插件重新解析或粘贴新链接 / cURL 换源；复用进度前核对非 HTML、大小、校验头、轨道与分片计划及已下首段字节，无法确认时保留原进度并提供「重新下载 · 另存」。
- 设置「下载」组提供显式**监听剪贴板**开关（默认关闭，关闭时零读取；自动忽略无显式 `magnet:` 前缀的裸十六进制或 Base32 字符串）。

**磁力、种子与云离线（PikPak）**

- 粘贴磁力链接、裸 InfoHash、`.torrent` 网址或打开本地种子；多文件种子支持「全选 / 仅视频 / 排除小杂项」快捷筛选。
- 支持自定义 BT 监听端口（1024–65535，首次随机持久化，关闭静默漂移并在占用时明确报错）、自定义 DHT 引导节点与路由表持久化、多源合并缓存的公共 tracker（支持 BT 代理回退），并严格遵守私有种子限制（`priv=1` 禁 DHT / PEX / LSD 且绝不补公共 tracker）。
- 连接自愈：BT 代理不转发 UDP 时自动关闭出站 uTP；活跃下载 0 节点按退避自动重刷，切换代理后即时重刷；诊断面板按异常优先排序置顶并支持带冷却的手动「刷新节点」；Windows 自动隐藏 `.parts` 文件。
- 可选 **PikPak** 云离线：经系统浏览器设备授权登录个人账号（应用不经手密码），云端完成后多连接取回本机并按 GCID 校验；采用非官方接口，存在违反服务条款或封号风险，放弃任务仅删本机文件。

**三语界面、主题、诊断包与桌面集成**

- 原生支持**简体中文、繁体中文与英文**（默认跟随系统语言，可在设置中即时切换）。
- **日蚀**（青蓝）与**血月**（火红）两套单光源主题，GPU 实时渲染动态日冕背景，随下载状态与速度变化；系统开启减弱动态效果时自动静止。

<p align="center">
  <img src=".github/screenshots/blood-moon.jpg" width="82%" alt="血月外观：下载中的动态日冕圆盘与分组任务列表">
</p>

- 关窗后在托盘继续下载，退出前若有未停任务先弹出窗口内确认面板；支持单实例链接转交、顶栏磁盘余量、设置页打开数据目录与第三方声明，以及一键导出**脱敏诊断包**（ZIP，自动脱敏 Cookie / 令牌 / 凭据 / 敏感路径并物理排除插件会话目录与任务数据库）。
- macOS 与 Windows 支持自动检查更新、验证 minisign 发布签名并原地升级重启；通过包管理器或便携版安装时自动识别安装来源并提示对应升级命令。

**不支持**

- DRM 保护的内容（Widevine、PlayReady、FairPlay、`SAMPLE-AES` / `ContentProtection`）：命中即明确拦截报错，不尝试绕过。

## 浏览器扩展

Solen 提供开源的 **Chrome**、**Edge** 与 **Firefox** 浏览器扩展（源码位于 [`extensions/browser/`](extensions/browser/README.md)），内置简繁英三语：

- **三端 Native Messaging 自动注册**：自动写入宿主清单并在「设置 → 浏览器扩展」展示实时连接状态。
- **安全下载接管**：按站点、文件类型与最小大小自动接管幂等 `GET` 下载，按住 `Alt` / `Option` 可临时放行；交接失败自动保留浏览器下载，绝不丢单。
- **页面媒体与批量交接**：支持右键「用 Solen 下载全部链接」、扩展弹窗本页媒体多选批量提交，以及可按站点关闭的封闭 Shadow DOM 视频悬浮操作条。
- **无痕与 DRM 边界**：无痕 / 私密窗口交接的敏感请求头（`Cookie`、`Authorization`）仅驻留内存、绝不写入数据库；DRM 保护内容在扩展与宿主多层明确拦截。

## 插件系统

Solen 内置通用插件机制，主应用本身不包含任何特定站点解析器或特定插件的特例代码：

- **独立插件页**：通过顶栏插件按钮浏览、搜索或粘贴网址查找支持的插件；查看作者、权限、隔离方式、支持的网站、安全渲染的 README、版本记录与账号状态。
- **插件仓库与兼容选包**：默认接入官方合规仓库 [solen-app/plugins](https://github.com/solen-app/plugins)（收录如 `yt-dlp`、示例插件等公开合规插件），支持添加自定义第三方 GitHub 插件仓库，也可从 GitHub 仓库标签或本地目录安装。依托 `min_solen_version` 与多基线 `index-v2.json`（保留旧版 `index.json` 兼容 `0.6.x`），按渠道选取最新兼容版本并禁止跨渠道跳转或自动降级。
- **按需依赖锁定与离线安装**：随应用内置 Python 3.13 与 QuickJS-NG；插件的 PyPI 依赖由锁定文件按平台核对字节数与 SHA-256 后离线安装至独立版本目录，支持多更新渠道、自动更新与一键回退上一版本。
- **插件协议第 2 版与声明式原生界面**：在协议第 1 版（`resolve`、`download`、`key`、`segment`）基础上，协议第 2 版新增声明式原生交互界面（`login`、`browse`、`requires_account`，原生渲染表单、列表、本地离线二维码与提交即擦除的 `otp` / `password` 字段）、多路复用按账号隔离常驻进程（`session: { mode: "multiplex", scope: "account" }`）及 `staging/` → 宿主私有 `verified/` 同句柄防篡改落盘核验；插件 `browse` 返回条目统一进入批量预览去重确认后建任务（`search` 操作已在协议层定义，桌面端搜索界面排在 `0.9.x`）。完整规范见 [PLUGINS.md](PLUGINS.md)。
- **三端进程沙盒隔离**：未声明 `browser-cookies` 权限的插件在三大桌面平台全部以沙盒隔离运行——**macOS**（Seatbelt + TCC `disclaim`）、**Linux**（Landlock）与 **Windows**（受限主令牌 + 按路径确定性隔离 SID 双重 DACL + 低完整性级别 Low IL + W^X 无执行位继承 + 显式句柄继承白名单 + Job Object 进程树原子回收）。

## 外部控制

在「设置 → 外部控制」中开启（或启动时传入 `--control-port 0`）后，应用仅在 `127.0.0.1` 开放基于 WebSocket 的 JSON-RPC 2.0 控制服务，拒绝带 `Origin` 头的浏览器跨站连接，采用随机令牌鉴权，运行信息写入数据根目录的 `control.json`。外部脚本与自动化工具可经协议提交链接、管理队列与批次、修改设置、导出诊断包与管理插件，完整协议文档见 [crates/control/README.md](crates/control/README.md)。

## 路线图

围绕视频做深：找得到、下得完、马上能看；普通文件、磁力与云离线也在同一个原生应用里完成。

| 版本 | 状态 | 内容 |
|---|---|---|
| `0.6.0` | 已发布 | 以任务为中心与单一入口、日蚀 / 血月视觉语言、内置网页直链找流、通用插件系统与沙盒隔离、本机 WebSocket 控制协议、macOS Developer ID 签名公证、Windows Inno Setup 深色安装程序与便携 `data/` 目录 |
| `0.6.1` | 已发布 | Windows 随带 MSVC 运行库与便携压缩包、通用安装来源识别（`.solen-managed-by`）、包管理器同步工作流、脱敏崩溃日志与软件渲染静态背景降级 |
| `0.7.0` | 已发布 | 简繁英三语界面、直链 DASH 与无损原音轨提取、画质上限、下载队列与动态限速、按类型分目录与重名策略、SHA-256 / MD5 校验、批量预览与三层去重、过期换源与可选剪贴板监听、BT 监听端口 / DHT 与连接自愈、Chrome / Edge / Firefox 浏览器扩展、插件兼容选包 `min_solen_version` / `index-v2.json`、插件协议第 2 版（`login` / `browse` 与账号会话隔离）、Windows 插件进程沙盒隔离、macOS 完全磁盘访问原生悬浮引导、脱敏诊断包与模糊测试、底层升级 `hs-m3u8-core 0.3.1` |
| `0.7.x` | 规划中 | Safari 扩展、兼容 aria2 的 JSON-RPC、计划任务、POST 下载、地址模板、BT 进阶能力、基础字幕与 MKV 输出、Linux 分发完善与官方插件扩充 |
| `0.8.0` | 规划中 | 视频深度：网页预览与统一选轨、网页 DASH、多音轨与字幕、片段下载、直播回看与时长限制、HTTP-FLV 直播录制 |
| `0.8.x` | 规划中 | 本地边下边播、直播预约与断流恢复、插件权限与仓库校验完善 |
| `0.9.0` | 规划中 | 插件扩展：复用协议第 2 版支持网盘分享、云离线与只读文件树，PikPak 迁出为独立插件，JS 运行时、TypeScript SDK 与协议校验工具 |
| `0.9.x` | 规划中 | **搜索插件界面**（`search`）、S3 / WebDAV / OpenList 只读下载插件、插件开发与维护工具 |
| `0.10.0` | 规划中 | 远程下载与播放：局域网 Web、手机提交与控制、无界面运行、Docker / NAS 部署与远程串流 |
| `0.11.0` | 规划中 | 订阅与自动归档：频道与播放列表增量下载、归档记录、命名与调度规则 |
| `1.0.0` | 规划中 | 稳定性与兼容性：三端回归、长期运行、性能、无障碍、存储升级、插件兼容与维护文档 |

## 技术栈与结构

| 层 | 用的什么 |
|---|---|
| 界面 | [GPUI](https://gpui.rs/)（经 `gpui-kit`）+ wgpu 日冕背景，GPU 直接绘制 |
| 嵌入网页 | [wry](https://github.com/tauri-apps/wry)：macOS 用 WKWebView，Windows 用 WebView2，Linux 用 WebKitGTK |
| 下载引擎 | [hs-m3u8](https://github.com/x-haose/hs-m3u8)（`hs-m3u8-core`，Rust / tokio）驱动 HLS、DASH 与文件下载；BT 为静态链接的 [libtorrent](https://libtorrent.org) |
| 合并封装 | 静态链接的精简 FFmpeg，只做无损转封装，不需要另装 |
| 浏览器扩展 | WebExtension MV3（`extensions/browser/`），覆盖 Chrome、Edge 与 Firefox，经 Native Messaging 通信 |
| 插件运行时 | 随应用内置 Python 3.13（`python-build-standalone`）与 QuickJS-NG；依赖库按锁定文件离线安装 |
| 进程隔离 | macOS Seatbelt + TCC `disclaim`、Linux Landlock、Windows 受限主令牌 + Low IL + W^X + Job Object |
| 存储 | SQLite（随应用编译，Windows 支持程序旁 `data/` 便携模式） |
| 打包 | macOS `.dmg` 与 Linux `.deb` 使用 `cargo-packager`；Windows 使用 [Inno Setup](https://jrsoftware.org/isinfo.php) 7 |

```mermaid
flowchart TD
    desktop["apps/desktop<br/>GPUI 界面与 Native Messaging 宿主"]
    control["crates/control<br/>本地 WebSocket 控制协议"]
    app["crates/app<br/>任务存储、生命周期与数据目录，不依赖界面"]
    webview["crates/webview<br/>嵌入网页与 Cookie"]
    relay["crates/relay<br/>本地代理中转与限速令牌桶"]
    instance["crates/instance<br/>单实例与链接转交"]
    macos["crates/macos<br/>macOS 应用钩子与完全磁盘访问引导"]
    scene["crates/scene<br/>日冕动态背景（wgpu）"]
    core["hs-m3u8-core<br/>HLS、DASH 与文件引擎"]
    torrent["crates/torrent<br/>libtorrent 绑定"]
    cloud["crates/cloud<br/>网盘（PikPak）接口"]
    plugin["crates/plugin<br/>插件清单、认领、协议第 1/2 版与进程管理"]
    sandbox["crates/sandbox<br/>三端进程沙盒、路径权限收紧与文件核验"]
    desktop --> control
    desktop --> app
    desktop --> core
    desktop --> webview
    desktop --> relay
    desktop --> instance
    desktop --> macos
    desktop --> scene
    control --> app
    control --> core
    control --> sandbox
    instance --> sandbox
    app --> core
    app --> torrent
    app --> cloud
    app --> plugin
    app --> relay
    plugin --> sandbox
    cloud --> core
```

依赖只朝箭头方向：`crates/app` 不认识任何界面框架，`crates/plugin` 不依赖下载核心与业务层，各平台 crate 互不依赖、只由桌面端组合。这些规则由 `scripts/check_deps.sh` 在检查里强制执行。

## 从源码构建

需要 Rust（版本见 `rust-toolchain.toml`）、[uv](https://docs.astral.sh/uv/)、CMake、Ninja 与 Perl；Linux 另需 WebKitGTK 4.1、GTK 3、xkbcommon 与 fontconfig 开发包；Windows 打包另需 Inno Setup 7.1+。

```sh
make libtorrent      # 编译 BT 引擎用的 libtorrent 与 OpenSSL（只需一次，需 CMake、Ninja、Perl）
make runtime         # 备好随应用带的 Python 与 QuickJS-NG（只需一次）
cargo run -p solen   # 运行
make check           # 全部检查（含格式、依赖方向、抑制检查、deny、许可证、clippy、doc、测试、覆盖率与 Python 检查）
make package         # 构建本机平台的安装包
```

首次构建由下载核心获取并校验对应平台的 FFmpeg 静态库。缓存、离线构建、各平台的环境准备、检查项、模糊测试、分支与发版流程见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 使用须知

请只下载你有权下载的内容，并遵守所在地的法律与网站的服务条款。Solen 不提供任何资源，也不内置资源搜索。云离线以第三方客户端的方式接入（用 PikPak 安卓客户端的公开参数调它的接口），使用的是你自己的账号，与这些服务没有关联。插件为按需安装的外部代码（默认官方仓库仅收录公开合规插件，第三方仓库由各自维护者负责）；使用个人账号或浏览器登录信息下载受限视频时，账号可能面临被限制或封禁的风险。

## 许可证

[MIT](LICENSE)。安装包内静态链接与随带的第三方软件（含 LGPL-2.1 的 FFmpeg、Python、QuickJS-NG、libtorrent、OpenSSL 与 Boost 等）的完整声明见 [apps/desktop/LICENSES](apps/desktop/LICENSES)，安装后也可在「设置 → 更新与关于 → 第三方声明」中直接打开。
