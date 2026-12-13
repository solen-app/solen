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
- Solen 启动时自动为本机已安装的 Chrome / Edge / Firefox 注册用户级 Native Messaging 清单，并在「设置 → 浏览器扩展」展示注册状态与扩展最近一次连接时刻。
- 仅自动接管幂等 `GET` 下载（`POST` 及非 `http(s)` 一律留给浏览器），按住 Option（Windows / Linux 为 Alt）可临时交给浏览器；仅在 Solen 确认建单后取消浏览器下载，防丢单与重复下载。
- 私密/无痕窗口传递的 `Cookie` / `Authorization` 等敏感请求头仅在 Solen 内存用于当次传输，严禁写入 `tasks.sqlite`、日志或事件。
- 弹窗区分「识别到媒体」与「能够下载」，检测到 DRM（EME / `SAMPLE-AES` / MPD `ContentProtection`）时明确标记 `DRM` 并禁用下载。
