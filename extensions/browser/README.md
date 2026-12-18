# Solen 浏览器扩展（Chrome / Edge / Firefox）

共用一套 Manifest V3 核心源码，按目标浏览器生成对应包：

- **Chromium（Chrome / Edge）**：固定扩展 ID `pmollacndcnpihhfnhlmakahlehhinhg`（由 `src/manifest.chromium.json` 中的确定性 RSA 公钥 `"key"` 计算），使用 `service_worker` 模块。
- **Firefox**：固定扩展 ID `browser-extension@solenapp.org`（`browser_specific_settings.gecko.id`），使用 MV3 `background.scripts` 模块。
- **简繁英三语**：`src/_locales/{zh_CN,zh_TW,en}/messages.json`，自动跟随浏览器界面语言。

## 构建与校验

```bash
uv run --no-sync python scripts/browser_ext.py verify
uv run --no-sync python scripts/browser_ext.py build --out target/browser-ext
```

构建产物位于 `target/browser-ext/`：
- `chromium/` 与 `solen-extension-chromium.zip`
- `firefox/` 与 `solen-extension-firefox.zip`

## Native Messaging 通信与安全边界

- Native Messaging 宿主名固定为 `org.solenapp.solen`，清单 `"path"` 直接指向 `solen` 主程序二进制（不附带任何命令行参数）。
- 在「设置 → 浏览器扩展」查看注册状态与最近连接时间。Windows 便携版需要在此手动注册浏览器，注册后该浏览器将连接到便携版。其他版本在启动时为已安装的 Chrome / Edge / Firefox 自动注册。
- 自动接管需要扩展 0.7.1 或更高版本。只有下载项能唯一对应到全程为 GET 的 HTTP(S) 请求，且 Solen 已确认建单，扩展才会取消浏览器下载。表单 POST、请求来源不明或按住 Option（Windows / Linux 为 Alt）时，下载由浏览器完成。
- 0.7.5 的自动接管结果显示在来源页，最近一次结果也可在扩展弹窗中查看。提示中的文件名不含目录和查询参数，私密窗口省略文件名。若交接结果未知，请先查看 Solen 和浏览器的下载列表。
- 每次自动交接前向桌面端读取当前规则。来源页或重定向链中的任一站点被排除、规则读取失败或应用无响应时，由浏览器继续下载。通信结束后关闭本次连接。
- 根据链接、来源页和浏览器权限，扩展可附带 `Referer`、`User-Agent` 和与目标地址匹配的 `Cookie`。扩展不读取 `Authorization`。
- 私密窗口提交的 `Cookie` 仅在内存中用于预览和传输。下载记录和来源地址仍保存在本机。私密窗口关闭悬浮按钮的选择只在当前会话生效。
- 右键「用 Solen 下载全部链接」（优先采集当前选区，否则采集整页有效 `http(s)` / `magnet:` 链接）按同站点/目标源严格隔离匹配 `Cookie`，绝不向跨站外链混发主页面 `Cookie`；2 条及以上进入 Solen 批量预览（默认标题为来源网页标题）。
- 「在 Solen 选片」将勾选的视频交给同一任务，供用户选择视频及画质。需要桌面端 0.7.5 或更高版本。
- 弹窗区分「识别到媒体」与「能够下载」，支持可下载媒体多选批量提交（1 条走单任务，2 条及以上进批量预览），检测到 DRM（EME / `SAMPLE-AES` / MPD `ContentProtection`）时明确标记 `DRM` 并禁止勾选与下载。
- 页面可见且尺寸达标的 `<video>` 通过 Shadow DOM 隔离注入视频悬浮操作条，不污染宿主页面样式、不遮挡原生播放控制与全屏；支持一键「在此网站关闭」并在扩展弹窗随时重新开启。
