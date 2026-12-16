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
- 私密/无痕窗口传递的 `Cookie` / `Authorization` 等敏感请求头仅在 Solen 内存用于当次传输与预览探测，严禁写入 `tasks.sqlite`（含 `batch` / `batch_item` / `task` 表及 WAL/SHM）、日志或事件；无痕窗口中关闭视频悬浮按钮仅留内存会话，绝不写入 `storage.local`。
- 右键「用 Solen 下载全部链接」（优先采集当前选区，否则采集整页有效 `http(s)` / `magnet:` 链接）按同站点/目标源严格隔离匹配 `Cookie`，绝不向跨站外链混发主页面 `Cookie`；2 条及以上进入 Solen 批量预览（默认标题为来源网页标题）。
- 弹窗区分「识别到媒体」与「能够下载」，支持可下载媒体多选批量提交（1 条走单任务，2 条及以上进批量预览），检测到 DRM（EME / `SAMPLE-AES` / MPD `ContentProtection`）时明确标记 `DRM` 并禁止勾选与下载。
- 页面可见且尺寸达标的 `<video>` 通过 Shadow DOM 隔离注入视频悬浮操作条，不污染宿主页面样式、不遮挡原生播放控制与全屏；支持一键「在此网站关闭」并在扩展弹窗随时重新开启。
