# yt-dlp 插件（`yt-dlp`）

基于 `yt-dlp` 与 `yt-dlp-ejs` 实现 `hs-dlx` 插件协议第 1 版，支持上千个视频与音频网站的多档清晰度选择、直播流地址提取、专有分片协议代下以及本机浏览器登录态读取。

## 设置项

- **从浏览器读取登录信息（`browser`）**：选择本机已安装的浏览器与具体用户资料读取登录 Cookie。启用该能力依赖清单声明的 `browser-cookies` 权限；在 macOS 上读取受保护的浏览器目录需在「系统设置 → 隐私与安全性 → 完全磁盘访问权限」中授权。

## 扩展插件（`yt_dlp_plugins`）

本插件不会扫描系统全局或用户主目录下的 `yt-dlp` 插件目录。如需加载第三方 `yt_dlp_plugins` 扩展包，请将其放入本插件专属数据目录下的 `plugins/` 子目录（例如 `<数据目录>/plugins/<包名>/yt_dlp_plugins/extractor/...`）。

## 生成与核对认领规则

发布或升级 `yt-dlp` 版本时运行 `build.py`，自动从启用的解析器生成 `claims.json` 并用 `plugin-check` 对全部解析器的 `_TESTS` 网址逐条核对：

```bash
cargo build -p hs-dlx-plugin --bin plugin-check
uv run --no-sync python plugins/yt-dlp/build.py --plugin-check target/debug/plugin-check
```
