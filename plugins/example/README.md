# 示例站点插件（`example`）

用于演示与验证 `hs-dlx` 插件协议第 1 版的最小完整插件，无第三方依赖。

## 覆盖的能力

- **声明式认领（`claims`）**：覆盖精确主机与 `*.example.test` 多级子域、`drm.example.test` 的 DRM 直接拒绝、以及 `ask.example.test` 经进程 `claim` 操作二次确认。
- **解析（`resolve`）**：
  - `/v/<id>`：返回单文件格式（带 `?by=plugin` 时标记 `download: "plugin"` 交回插件下载，带 `?login=1` 时校验传入的 `sid` Cookie）。
  - `/live/<id>`：返回直播 HLS 格式。
  - `/jump/<id>?to=<url>`：返回 `redirect` 重定向地址与附加请求头。
  - `/list/<id>`：返回 `entries` 列表。
- **下载（`download`）**：对标有 `download: "plugin"` 的格式支持 `.part` 续传与进度上报。
- **动态设置项（`options`）**：为 `choice` 类型的 `line` 设置项返回线路列表。
