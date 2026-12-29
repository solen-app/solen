# Solen 插件协议（第 1、2、3 版）

插件是由 Solen 按需拉起的独立子进程，通过标准输入与标准输出按行收发 JSON 消息，为应用提供网页媒体解析、专有协议下载、账号授权、目录浏览、云离线转存、HLS 密钥与分片回调、资源搜索以及受控成品后处理能力。协议不绑定实现语言；当前桌面端随带 CPython 与 QuickJS-NG 运行时，可直接运行 Python 插件及纯 QuickJS（`.js` / `.mjs`）插件。

> 从零编写、调试、打包并提交插件到官方仓库的完整实操教程与脚手架说明，另见官网开发者文档：[solenapp.org/plugins/develop](https://solenapp.org/plugins/develop)。

---

## 1. 包结构与清单（`plugin.json`）

每个插件目录根部必须包含 UTF-8 编码的 `plugin.json`：

```json
{
  "protocol": 1,
  "id": "example",
  "name": "示例站点",
  "version": "1.0.0",
  "description": "解析示例站点的视频与重定向地址",
  "author": "example-author",
  "entry": "main.py",
  "ops": ["resolve", "claim", "options"],
  "runtimes": ["python"],
  "permissions": [],
  "requires": [],
  "channels": {
    "stable": { "prerelease": false }
  },
  "settings": [
    {
      "key": "line",
      "title": "默认线路",
      "type": "choice",
      "default": "main"
    }
  ],
  "claims": [
    {
      "hosts": ["example.test", "*.example.test"],
      "pattern": "^https?://(?:[a-z0-9-]+\\.)*example\\.test/v/[^/?#]+"
    }
  ]
}
```

### 清单字段约束

| 字段 | 必填 | 类型与取值范围 |
|---|---|---|
| `protocol` | 是 | 协议主版本号：`1`（无状态单请求模式）、`2`（原生交互界面 `ui`、账号管理与全双工多路复用常驻会话 `session`）或 `3`（按能力分层的 `provides` 契约体系与开放后处理流水线，要求 `min_solen_version >= "0.7.12"`） |
| `id` | 是 | 插件唯一编号：小写 ASCII 字母或数字开头，仅含 `[a-z0-9_-]`，长度 1–64；在插件仓库中须与目录名 `plugins/<id>/` 一致 |
| `min_solen_version` | 条件必填 | 最低 Solen 版本（含该版本），格式为 `主.次.修订` 三段非负整数（无前导零与后缀），不得低于 `0.7.0`。纯 0.6.x 兼容的协议 1 插件请省略此字段；使用了 `*_i18n` 译文字段、协议 2 或界面协议等 0.7.0 及以上能力的插件必须声明；使用协议 3、`provides` 或协议 3 契约操作时不得低于 `0.7.12`（使用 `provides.postprocess` 需 `0.8.1` 及以上宿主支持运行期流水线） |
| `name` | 是 | 显示名称，非空字符串 |
| `badge` | 否 | 简短字母/数字徽标，1–4 位 ASCII 字母或数字（用于原生「浏览」轨道栏与列表标识） |
| `icon` | 否 | 包内光栅图标相对路径（仅允许 `.png` / `.jpg` / `.jpeg` / `.webp`） |
| `version` | 是 | 插件版本号，仅含 `[A-Za-z0-9.+-_]`，长度 1–64 |
| `description` | 否 | 一句话说明，存在时不可为空白 |
| `author` | 否 | 作者名称，存在时不可为空白 |
| `entry` | 是 | 包内相对路径（`/` 分隔，禁止 `..`、`.`、反斜杠与绝对路径）；Python 插件须以 `.py` 结尾，纯 QuickJS 插件（`runtimes: ["quickjs"]`）须以 `.js` 或 `.mjs` 结尾 |
| `ops` | 是 | 非空数组，元素不重复。协议 1 支持：`resolve`、`download`、`claim`、`options`、`key`、`segment`、`search`；协议 2 另支持：`login`、`logout`、`browse`、`cleanup`（非 `scope: "account"` 插件若声明 `login` 则 `ops` 必须同时包含 `logout`）；协议 3 另支持：`claims.resolve_url`、`storage.roots`、`storage.list`、`storage.resolve`、`generic.search`、`generic.list`、`postprocess.run`、`cloud.offload`、`cloud.poll`、`cloud.files`、`cloud.link`、`cloud.cleanup` |
| `provides` | 否 | 仅允许 `protocol: 3` 声明；声明时至少包含 `claims`、`storage`、`generic`、`postprocess`、`cloud`、`video`、`torrent` 中的一项契约，见第 4.10 节 |
| `ui` | 条件必填 | 仅用于 `protocol: 2`。`ops` 含 `login` 或 `browse` 时必填。`version` 取 `1` 或 `2`。声明 `browse` 时，`entries` 必须包含 1–16 个入口，例如 `{"key":"media","op":"browse","label":"媒体"}`。入口支持 `label_i18n`，需要登录时加 `"requires_account":true` 并声明 `login` |
| `session` | 否 | 仅允许 `protocol >= 2` 声明：`{"mode": "stateless"}`（默认）或 `{"mode": "multiplex", "scope": "plugin" \| "account"}` |
| `runtimes` | 否 | 默认为 `["python"]`；支持 `["python"]`、`["python", "quickjs"]` 或纯 QuickJS 插件 `["quickjs"]`（纯 QuickJS 插件不得声明 `requires` 或 `follow`）。插件包内不得自带可执行二进制文件 |
| `network` | 否 | 允许纯 QuickJS 插件通过 `host.http` 访问的域名白名单（同 `HostPattern` 格式，如 `["api.example.com", "*.example.org"]`）。未声明 `"any-host"` 权限时，`host.http` 严格仅放行 `network` 白名单匹配的域名以及当前请求/插件设置中由用户亲自配置的实例主机，并默认拦截未显式授权的本机回环、私网与链路本地云元数据 SSRF 地址（如 `169.254.169.254`） |
| `permissions` | 否 | 数组，元素取 `"browser-cookies"` 或 `"any-host"`，不可重复 |
| `requires` | 否 | PyPI 依赖声明数组（PEP 508 写法）；有此项时发布包须带对应的 `requirements.lock.json` |
| `channels` | 否 | 渠道映射 `{ "<渠道名>": { "prerelease": bool } }`；省略时仅有默认稳定渠道 `stable` |
| `settings` | 否 | 插件设置项定义数组，见下表 |
| `claims` | 否 | 认领规则数组，或指向包内 JSON 文件的相对路径（如 `"claims.json"`，文件内容为同构数组）；省略时为空数组 |
| `build` | 否 | 插件仓库 CI 打包前运行的构建脚本相对路径（如 `"build.py"`）；从本地目录或 GitHub 标签安装时不执行构建脚本，生成物须已在目录中 |
| `follow` | 否 | `requires` 中某一个包的名称；声明后插件仓库定时 CI 会在该上游包发新版时自动更新锁定文件、重新构建并运行一致性检查 |

### 显示语言

宿主按当前语言读取同名的 `_i18n` 对象，缺少译文时使用原字段。译文键限 `zh-Hans`、`zh-Hant`、`en`，值为非空白、无控制字符的字符串。例子如下。

```json
{
  "value": "main",
  "label": "主线路",
  "label_i18n": {"zh-Hant": "主線路", "en": "Primary"}
}
```

- 清单和索引条目支持 `name_i18n` 与 `description_i18n`，索引的版本记录支持 `summary_i18n`。
- 设置项支持 `title_i18n`，固定和动态选项支持 `label_i18n`，动态选项的禁用原因支持 `reason_i18n`。
- 译文只影响显示。切换语言保持 `key`、`value`、权限与握手内容不变。协议仍为第 1 版，旧插件可以省略全部译文。需要兼容会拒绝未知清单字段的旧宿主时，发布包中应省略这些新增清单字段。

### 权限（`permissions`）

- `browser-cookies`：允许插件读取本机浏览器的数据目录与系统钥匙串/密钥环获取登录 Cookie。声明此权限的插件进程不做文件系统沙盒隔离，安装与权限变更时需用户明确确认。
- `any-host`：允许认领规则使用 `"any_host": true` 匹配不固定域名的自建实例。

### 设置项（`settings`）

每项包含 `key`（同标识符规则，插件内唯一）、`title`（显示标题）及按 `type` 区分的字段：

| `type` | 附加字段 | 传给 `hello.settings` 的 JSON 值 |
|---|---|---|
| `string` | `default?: string`（默认 `""`） | 字符串 |
| `secret` | 无（应用加密/受限存储，保存后界面不再回显明文） | 字符串（未填时为 `""`） |
| `bool` | `default?: bool`（默认 `false`） | 布尔值 |
| `enum` | `options: [{"value": string, "label": string}]`（非空），`default: string`（须在 `options` 中） | 字符串 |
| `choice` | `default?: string`（默认 `""`）；清单 `ops` 须同时声明 `"options"` | 字符串 |

用户在界面修改插件设置后，宿主会终止已有空闲进程并在下次请求时以新设置重新握手。

---

## 2. 声明式网址认领（`claims`）

宿主在粘贴或剪贴板检测时直接查询内存中的汇总索引决定网址归属，不启动插件进程逐个试探。

### 单条规则字段

```json
{
  "hosts": ["example.com", "*.example.com"],
  "pattern": "^https?://(?:[a-z0-9-]+\\.)*example\\.com/watch/\\d+",
  "refuse": "drm",
  "ask": true
}
```

- `hosts`：主机模式数组（`any_host` 为 `false` 时必填且非空）：
  - `"example.com"`：只精确匹配主机 `example.com`（不匹配 `www.example.com`，也不按公共后缀放宽）。
  - `"*.example.com"`：匹配 `example.com` 的各级严格子域（如 `www.example.com`、`a.b.example.com`），**不**匹配 `example.com` 自身；需要同时覆盖根域与子域时写 `["example.com", "*.example.com"]`。IP 地址不可使用 `*.`。
- `any_host`：布尔值，默认 `false`。为 `true` 时不可同时写 `hosts`，必须提供非空 `pattern`，且清单 `permissions` 必须包含 `"any-host"`。
- `pattern`：可选正则表达式，由宿主的 `fancy-regex` 引擎（支持前瞻、后顾与反向引用）编译并调用 `is_match` 搜索；需要锚定网址开头时显式写 `^` 或 `\A`。回溯超出引擎上限时按不匹配处理。省略时匹配 `hosts` 上的全部 `http` / `https` 网址。
- `refuse`：可选，当前仅支持 `"drm"`。命中后任务直接以不支持（DRM 保护）失败，无论该插件是否已安装；不含 `refuse` 的规则要求清单 `ops` 包含 `"resolve"`。
- `ask`：布尔值，默认 `false`。用于宿主侧正则引擎与插件内部判断无法完全对齐的规则（清单 `ops` 须包含 `"claim"`）：当网址落在该条目的主机（或 `any_host` 的 `pattern`）上时，若插件已安装则向其进程发一次 `claim` 请求（不联网）取得最终结论；若插件尚未安装则按认领处理。

### 汇总顺序与重合主机不变量

1. **同一插件内部**：按 `claims` 数组书写先后依次匹配，第一条命中的规则生效。
2. **跨插件汇总**：
   - 先在所有按 `hosts` 声明的规则中查找候选插件；
   - 若同一主机被两个及以上已启用插件按 `hosts` 认领（重合主机），应用在安装、更新或启用插件时要求用户指定该主机归哪个插件处理，记入 `site_plugin` 表（精确主机优先于由深到浅的 `*.父域` 记录）。**不变量**：任意被多个已启用插件按主机认领的主机，`site_plugin` 中必有一条有效记录指向其中之一；违反时粘贴直接报插件错误并指出该主机。
   - 没有任何插件在按主机阶段命中时，才按插件安装先后检查 `"any_host": true` 的规则（`any_host` 规则不参与重合主机选择）。

### 认领测试集（`claims.tests.json`）与一致性检查

插件包可附带 `claims.tests.json`，列出测试网址与预期结论（`"claim"`、`"drm"`、`"none"`）：

```json
[
  { "url": "https://example.test/v/42", "expect": "claim" },
  { "url": "https://drm.example.test/movie/1", "expect": "drm" },
  { "url": "https://example.test/about", "expect": "none" }
]
```

使用本仓库编译的 `plugin-check` 命令行工具核对清单、真实进程协议握手及全部测试网址：

```bash
cargo run -p solen-plugin --bin plugin-check -- <插件目录> [--max-ask 20]
```

---

## 3. 进程生命周期与消息信封

- **启动方式**：宿主在插件专属的 `data_dir` 工作目录下以 Python 隔离模式（`-I -X utf8`）启动入口脚本，等价于命令行参数 `<entry> serve`。模块搜索路径仅含 Python 标准库、随应用分发的 `solen_plugin` 辅助模块目录、插件包目录与该插件的 `site-packages` 目录（工作目录 `data_dir` 不加入 `sys.path`）。环境变量中的 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`、`NO_PROXY`（含小写）已由宿主清除，`TMPDIR` / `TEMP` / `TMP` 指向 `<cache_dir>/tmp`，网络请求一律只走请求体里的 `proxy` 字段。
- **进程沙盒隔离**：未声明 `browser-cookies` 权限的插件在支持的操作系统上（macOS：`responsibility_spawnattrs_setdisclaim` 脱离宿主 TCC 责任链 + Seatbelt；Linux：Landlock）运行于沙盒中——仅可只读访问声明的运行时、插件包与第三方依赖目录，仅可读写自身 `data_dir`、`cache_dir` 以及 `download` 操作显式传入的任务目录 `dir`（禁止执行可写目录中的文件或调用未声明的系统命令），允许出站 IP 网络连接与系统 DNS 解析，禁止监听本地端口或连接其他本地 Unix 域套接字。
- **流约定**：
  - `stdout` 专用于输出协议消息：每行一个 JSON 对象，仅含 ASCII 字符（非 ASCII 字符写成 `\uXXXX` 转义，禁止 `NaN` / `Infinity`），以 `\n` 结尾并立即 `flush`，单行上限 64 MiB（交互 `view` 响应单行上限 256 KiB）。第三方库往 `sys.stdout` 的打印必须重定向到 `sys.stderr`。
  - `stderr` 用于诊断日志；进程非预期退出或输出非法 JSON 时，宿主取 `stderr` 末尾 8192 字节附在崩溃原因中（**保密例外**：`login` 会话执行期间及失败时，宿主完全屏蔽该子进程的 `stderr`，绝不采集、入库或对外展示）。
  - `stdin` 读到 EOF 时进程必须立即退出（`multiplex` 模式可在 2 秒看门狗时限内完成会话库刷盘后退出）。
- **会话拓扑、隔离槽与优雅关停**：
  - **无状态模式（`protocol: 1` 或 `session.mode == "stateless"`）**：单个进程同一时刻只处理 1 条请求。宿主维护至多 2 个常驻 `resolve` 进程、1 个专跑 `claim` / `options` 的 `quick` 进程，每次 `download` 另起独占进程（无状态协议 2 插件运行 `login` / `browse` 时借出 1 个独占进程绑定至该 `flow` 结束）。
  - **全双工多路复用模式（`protocol: 2` 且 `session.mode == "multiplex"`）**：宿主拆分 `stdin` 与 `stdout`，按单调递增 `id` 全双工并发交错收发多条请求与通知，支持 `op: "cancel"`（请求级协作取消 `target_id`）、`op: "control"`（实时推送代理与进程级/单下载级限速）与 `op: "shutdown"`（3 秒优雅刷盘退出；所有 `protocol >= 2` 子进程在自检、空闲 300 秒回收、热换、退登、停用/卸载与应用退出时均先发送 `shutdown`）。
  - **账号级物理与沙盒隔离（`scope: "account"`）**：按最小权限原则划分为四类进程槽——账号槽 `accounts/<account_key>/`（`<account_key> = "acct-" + hex(sha256(account_id))[0..32]`，每账号至多 1 个常驻进程，跨 `Runner` 代际全局互斥确保新旧进程零重叠）、临时登录槽 `ephemeral/<flow>/`（登录成功后先 `shutdown` 释放文件锁再原子移交至正式账号目录，同号重登采用 `.bak` 三步崩溃安全替换）、匿名槽 `anonymous/` 与无网络快速查询槽 `shared/`。未声明 `browser-cookies` 时，操作系统沙盒仅向子进程开放其所属单槽的数据与缓存目录。
- **信封格式**：
  - 请求：`{"id": <无符号整数>, "op": "<操作名>", ...}`
  - 中间阶段通知（可选，0 条或多条）：`{"id": <同请求>, "stage": "<阶段名>"}`
  - 中间进度通知（可选，0 条或多条）：`{"id": <同请求>, "progress": {"bytes": <已下字节或 null>, "total": <总字节或 null>}}`
  - 最终成功响应：`{"id": <同请求>, "ok": { ... }}`
  - 最终失败响应：`{"id": <同请求>, "error": {"kind": "<错误种类>", "message": "<原因>", "reason"?: "<细类>"}}`

---

## 4. 操作规范

### 4.1 `hello`（启动握手与自检）

每个新进程启动后的第一条消息固定为 `id: 0` 的 `hello`（超时 60 秒）：

```json
{
  "id": 0,
  "op": "hello",
  "protocol": 1,
  "runtimes": {
    "python": "/path/to/python3",
    "quickjs": "/path/to/qjs"
  },
  "data_dir": "/path/to/data/example",
  "cache_dir": "/path/to/cache/example",
  "settings": {
    "line": "main"
  }
}
```

插件在回应前执行自检（导入依赖库、核对所声明的运行时可用）。自检通过后返回：

```json
{
  "id": 0,
  "ok": {
    "id": "example",
    "version": "1.0.0",
    "ops": ["resolve", "claim", "options"],
    "package_version": "2026.10.26"
  }
}
```

- `id`、`version` 必须与 `plugin.json` 完全一致，`ops` 必须覆盖 `plugin.json` 声明的全部操作。
- `package_version` 可选：声明了 `follow` 的插件用于报告当前环境中已安装的上游包规范化版本号。
- 自检不通过时返回 `{"id": 0, "error": {"kind": "other", "message": "..."}}` 并退出；宿主据此判定插件损坏或安装失败。

### 4.2 `resolve`（解析媒体、重定向或列表）

请求：

```json
{
  "id": 1,
  "op": "resolve",
  "url": "https://example.test/v/42",
  "proxy": "http://127.0.0.1:7890",
  "cookies": [
    {
      "domain": "example.test",
      "include_subdomains": true,
      "path": "/",
      "secure": true,
      "expires": 1800000000,
      "name": "sid",
      "value": "token"
    }
  ],
  "site": "example.test",
  "expected_id": null
}
```

- `proxy`：空字符串 `""` 表示直连；非空为 HTTP(S) 或 SOCKS5 代理 URL。
- `cookies`：应用传入的会话或登录 Cookie 数组（仅走管道内存，不落盘）。`expires` 为 Unix 秒，`null` 表示会话 Cookie。
- `site`：宿主按公共后缀表算出的请求网址可注册域名（如 `www.bbc.co.uk` 为 `bbc.co.uk`），无主机时为 `null`。
- `expected_id`：首次准备任务时为 `null`；已定下任务续传刷新直链时为期望的媒体 `id`。
- 声明了 `browser-cookies` 权限的插件在实际读取本机浏览器 Cookie / 系统钥匙串或密钥环之前应发送 `{"id": 1, "stage": "cookies"}`（宿主将等待时限放宽至 180 秒以供用户完成系统授权弹窗），读取完成、开始发起网络请求时发送 `{"id": 1, "stage": "resolving"}`（宿主切回常规解析时限）。未实际读取浏览器时无需发送 `"cookies"` 阶段。

成功响应 `ok` 必须**恰好包含以下三个顶层键之一**：

#### （1）单个媒体：`{"media": { ... }}`

| 字段 | 类型 | 说明 |
|---|---|---|
| `source` | `string?` | 多站点插件区分站点的标识（如 `"Youtube"`）；省略或空串时宿主填插件 `id` |
| `id` | `string` | 必填，媒体在 `source` 下的唯一编号（续传重新解析时按它核对是否同一视频） |
| `title` | `string` | 必填，标题 |
| `page_url` | `string?` | 规范化后的网页地址（如把短链接展开为正片页，便于后续携带同域 Cookie） |
| `duration` | `number?` | 时长（秒，非负有限数） |
| `thumbnail` | `string?` | 缩略图地址 |
| `live` | `string?` | `"none"`（默认）、`"live"`、`"upcoming"`、`"processing"`、`"recorded"` |
| `uploader` | `string?` | 作者或频道名称 |
| `formats` | `Format[]` | 格式数组（按清晰度/码率大致由低到高排列），字段见下表 |
| `has_drm` | `bool?` | 是否有格式因 DRM 被插件滤掉（默认 `false`） |
| `warnings` | `string[]?` | 诊断警告文本列表 |
| `incomplete` | `bool?` | 是否因站点改版或前端校验未过导致未能取全格式（宿主在开启自动更新时会尝试升级插件后重解析） |
| `cookies` | `Cookie[]?` | 解析后属于 `site` 及其子域的 Cookie，交回 `download` 时复用以避免重复触发系统钥匙串弹窗 |

`Format` 字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | `string` | 必填，同一媒体下的格式编号 |
| `url` | `string` | 必填，流地址 |
| `protocol` | `string` | 必填：`"http"`、`"hls"`、`"dash"` 或其他协议名（如 `"rtmp"`） |
| `ext` | `string?` | 容器扩展名（不带点号，1–16 位 ASCII 字母数字；可执行后缀与临时后缀会被宿主置空） |
| `video` | `string?` | 视频编码（如 `"avc1.640028"`）；明确无视频轨写 `"none"`，未知写 `null` 或省略。当 `video` 与 `audio` 均显式写为 `"none"` 时，宿主按单文件通用资产（如压缩归档、PDF 附件，保留拦截可执行后缀）生成 `Container::Original` 下载项 |
| `audio` | `string?` | 音频编码（如 `"mp4a.40.2"`、`"opus"`）；明确无音频轨写 `"none"`，未知写 `null` 或省略 |
| `width` / `height` | `number?` | 像素宽高 |
| `fps` | `number?` | 帧率 |
| `bitrate` | `number?` | 总码率（`kbit/s`） |
| `size` | `{"bytes": number, "exact": bool}?` | 字节大小及是否为精确值（省略 `exact` 时默认 `true`） |
| `note` | `string?` | 站点说明（如 `"1080p60"`） |
| `language` | `string?` | 音轨语言代码 |
| `language_preference` | `number?` | 音轨原声优先级（整数，数值越大越优先选作默认配音） |
| `dynamic_range` | `string?` | 动态范围（如 `"SDR"`、`"HDR10"`） |
| `headers` | `object?` | 请求该格式附加的 HTTP 头键值映射（其中的 `Cookie` 键会被宿主忽略，请用 `cookie` 字段） |
| `cookie` | `string?` | 发往 `url` 时的 `Cookie` 请求头值 |
| `chunk_size` | `number?` | 单次 HTTP 分段请求的最大字节数（对大段限速的站点使用） |
| `available_at` | `number?` | 最早允许开始下载的 Unix 秒时间戳 |
| `download` | `"auto" \| "plugin"` | 默认 `"auto"`（无回调的 `http` 与 `hls` 由宿主自身引擎下载，其余未标协议视为不支持）；宿主引擎无法处理的格式（如要求浏览器 TLS 指纹、DASH 分片、内联密钥等）须标为 `"plugin"` 交回插件的 `download` 操作（清单 `ops` 须同时包含 `"download"`） |
| `hooks` | `("key" \| "segment")[]?` | HLS 下载时需回调插件的钩子列表 |
| `segment_query` | `string?` | 宿主下载 HLS 时追加到每个分片地址上的查询参数串 |
| `key_query` | `string?` | 宿主下载 HLS 时追加到每个密钥地址上的查询参数串 |

#### （2）地址重定向：`{"redirect": {"url": "...", "headers": { ... }}}`

当插件只负责从分享页或跳转页提取真实资源地址（HLS 播放列表、直链文件或 `magnet:` 磁力链接）时返回此结构。目标 `url` 只允许 `http`、`https` 或 `magnet` 协议（拒绝 `file:` 等其他协议）；宿主合并 `headers` 后直接交由自身探测与下载流程处理（不再触发插件解析）。

#### （3）条目列表：`{"entries": [{"url": "...", "id": "...", "title": "...", "duration": 60.0, "size": 10485760}]}`

表示输入网址是一个播放列表或多条目合集（`size` 为可选字节数）。

### 4.3 `download`（插件代下单个格式）

当选定格式的 `download` 标为 `"plugin"` 时，宿主在沙盒已授权的每任务专属暂存目录 `dir = <proc_cache_dir>/staging/task-<task_id>` 下发送（协议第 2 版额外携带 `account_id`、`media_id` 与初始 `speed_limit`）：

```json
{
  "id": 1,
  "op": "download",
  "url": "https://example.test/v/42",
  "format": {
    "id": "137",
    "ext": "mp4",
    "video": "avc1.640028",
    "audio": "none",
    "height": 1080,
    "language": null,
    "size": 10485760
  },
  "dir": "/path/to/task.hsdl",
  "name": "video.mp4",
  "proxy": "",
  "cookies": [],
  "site": "example.test"
}
```

- 插件必须在 `dir` 目录下支持断点续传（如 `<name>.part` 或插件内部块缓存），传输完成并刷盘关闭后置于 `dir/<name>` 普通文件，并在返回 `ok` 前释放内部缓存目录中的重复硬链接（保持最终成品 `nlink == 1`）。宿主收到 `ok` 后立即将其同卷移入不在任何子进程沙盒白名单内的宿主私有 `verified/` 目录，并在同一打开句柄上核验普通文件、`nlink == 1` 与精确字节长度，通过后再崩溃安全落盘至最终用户目录。
- 下载期间定期发送 `{"id": 1, "progress": {"bytes": 1048576, "total": 10485760}}`（连续 300 秒无任何进度输出时宿主按卡死进入两阶段超时处置），完成后返回 `{"id": 1, "ok": {}}`。

### 4.4 `claim`（动态认领确认）

仅对 `claims` 中标有 `"ask": true` 的规则触发，插件**不得发起网络请求**：

- 请求：`{"id": 2, "op": "claim", "url": "https://..."}`
- 响应：`{"id": 2, "ok": {"claim": "claim" | "drm" | "none"}}`

### 4.5 `options`（动态设置可选项）

查询 `type: "choice"` 设置项在当前机器上的候选项：

- 请求：`{"id": 3, "op": "options", "key": "line"}`
- 响应：
  ```json
  {
    "id": 3,
    "ok": {
      "options": [
        { "value": "main", "label": "主线路", "enabled": true, "reason": null },
        { "value": "backup", "label": "备用线路", "enabled": false, "reason": "当前系统不可用" }
      ]
    }
  }
  ```

### 4.6 `key` 与 `segment`（HLS 密钥与分片回调）

当选中格式的 `hooks` 声明了 `"key"` 或 `"segment"` 时，宿主 HLS 引擎在下载期间回调插件：

- `key`：
  - 请求：`{"id": 4, "op": "key", "url": "<网页地址>", "key_url": "<密钥接口地址>", "raw": "<接口原始响应字节的 Base64，上限 64 KiB>", "iv": "<十六进制 IV 或 null>"}`
  - 响应：`{"id": 4, "ok": {"key": "<16 字节解密密钥的 Base64>"}}`
- `segment`：
  - 请求：`{"id": 5, "op": "segment", "url": "<网页地址>", "segment_url": "<分片地址>", "sequence": null, "init": false, "input": "/path/to/in.bin", "output": "/path/to/out.bin"}`（分片走任务目录专属临时子目录文件，不进 JSON；`sequence` 为分片序号或 `null`）
  - 响应：`{"id": 5, "ok": {}}`（插件将非空处理结果写入 `output` 普通文件）

### 4.7 `search`（关键词搜索）

> 说明：`search` 操作已在插件协议与清单层（`ops` 中的 `"search"` 及对应消息结构）提供定义；桌面端搜索界面与调用入口排在 `0.9.x`。

- 请求：`{"id": 6, "op": "search", "query": "关键词", "page": 1, "proxy": ""}`
- 响应：
  ```json
  {
    "id": 6,
    "ok": {
      "items": [
        {
          "title": "示例条目",
          "url": "https://example.test/v/42",
          "size": 104857600,
          "duration": 120.0,
          "uploader": "作者",
          "published_at": 1760000000
        }
      ],
      "has_more": false
    }
  }
  ```

### 4.8 协议第 2 版交互与控制操作（`login`、`logout`、`browse`、`cancel`、`control`、`cleanup`、`shutdown`）

- **协议 2 握手**额外携带 `"ui_versions": [1, 2]`、`"session": {"mode": "...", "scope": "...", "role": "account" | "login" | "anonymous" | "quick" | "worker", "account_id": "..." | null}` 以及初始 `"proxy"` 与 `"speed_limit"`。`HelloAck` 返回 `"protocol": 2`、`"ui_version": 1 | 2 | null` 与 `"session": "stateless" | "multiplex"`。`ui_version` 必须与清单 `ui.version` 一致且受宿主支持。清单未声明 `ui` 时返回 `null`。
- **原生界面**的两版 `view` 均包含 `rev`（首屏为 `1`，每次新视图加 `1`）、`title`、`blocks`（1–16 个块）和 `actions`（最多 4 个底部按钮，每项显式声明 `send` 输入键数组）。支持提示 `note`、表单 `form` 和单选列表 `list`。表单支持 `text`、`bool`、`enum`。仅 `login` 可用 `otp`、`password` 和最多一个由宿主离线编码的 `qr` 二维码。`otp` 与 `password` 禁止携带初值，提交后宿主立即清空输入。含二维码或可点击导航的视图可写 `"actions":[]`，其余视图至少提供一个底部按钮。
- **回车提交**。在 `text`、`otp` 或 `password` 输入框按回车时，桌面端优先提交 `actions` 中第一个由 `enum.on_change` 绑定且 `send` 包含当前输入框键的操作。没有匹配项时，仅当 `actions[0].send` 包含当前输入框键才提交首个操作。只有一个可见按钮提交多选列表时，桌面端会突出该按钮并显示已选数量。按钮的显示顺序不影响回车绑定。
- **`login` 与 `logout`**：
  - `login` 支持 `event: "open" | "submit" | "poll" | "cancel"`；`poll` 仅在含未过期 `qr` 块时由宿主按 `max(poll_ms, 1000)` 串行发起（可回 `{"pending": true}` 保持 `rev` 不变），全部验证完成并落盘会话后返回终态 `{"account": {"id": "...", "name": "...", "handle"?: "...", "detail"?: "...", "detail_i18n"?: {...}}}`（严禁携带令牌或密钥）。
  - `logout`：`{"id": M, "op": "logout", "account_id": "<id>", "proxy": "<url>"}`（5 秒尽最大努力吊销服务端会话，随后宿主关停进程并整目录清除本地会话与缓存）。
- **`browse`** 支持 `event: "open" | "submit" | "cancel"`。`open` 携带 `entry` 与当前默认 `account_id`。界面第 2 版还支持 `poll` 补齐首栏、`extend` 追加条目、`avatars` 更新可见头像。终态返回非空 `{"entries": [{"url": "https://...", "id"?: "...", "title"?: "...", "duration"?: ..., "size"?: ...}]}`。宿主对每条 URL 重新执行 `ClaimIndex` 归属核对，仅同插件认领的地址继承本次 `account_id`。
- **控制面与清理**：
  - `{"id": M, "op": "cancel", "target_id": N}`：置位在途请求 `N` 的取消信号并在 5 秒内回 `{"cancelled": true}`，`N` 结束底层传输后返回 `error.kind = "cancelled"`。取消或超时的请求属于登录或浏览会话时，仍可用的共享进程还会收到该 `flow` 的 `event: "cancel"`。插件按 `flow` 幂等释放状态，不能关闭其他会话。
  - `{"id": M, "op": "control", "proxy"?: "...", "speed_limit"?: ..., "downloads"?: {"<req_id>": ...}}`：动态更新代理与进程级/单下载级限速配额。
  - `{"id": M, "op": "cleanup", "url": "...", "account_id": ..., "media_id": "...", "format_id": "..."}`：放弃未完成任务后 5 秒限时清理插件内部残留缓存块。
  - `{"id": M, "op": "shutdown"}`：停止接收新请求、刷盘关闭内部数据库后返回 `{}` 并以退出码 `0` 结束。

### 4.9 浏览导航与多选（`ui.version = 2`）

仅 `browse` 支持 `navigation`、`multi_list`、内嵌头像和 `enum.on_change`。`login` 与界面第 1 版均拒绝这些扩展。仓库在 `index-v2.json` 中分别保留 `ui_version` 为 `1` 和 `2` 的兼容包，旧宿主按所支持的版本选包。

下面的 `ok` 载荷展示了一个可切换分组、打开相册、选择文件的视图。

```json
{
  "view": {
    "rev": 1,
    "title": "照片",
    "blocks": [
      {
        "type": "navigation", "key": "group", "label": "分组", "action": "switch_group",
        "items": [{"id":"all","title":"全部"},{"id":"starred","title":"收藏"}],
        "value": "all"
      },
      {
        "type": "navigation", "key": "album", "label": "相册", "action": "open_album",
        "items": [{"id":"spring","title":"春游","avatar_pending":true}],
        "value": "spring",
        "more": true,
        "tools": [{"id":"refresh","label":"刷新","send":[]}]
      },
      {
        "type": "form",
        "fields": [
          {"type":"text","key":"q","label":"关键词","value":""},
          {
            "type":"enum","key":"kind","label":"类型","value":"all","on_change":"filter",
            "options":[{"value":"all","label":"全部"},{"value":"photo","label":"照片"}]
          }
        ]
      },
      {
        "type": "multi_list", "key": "photos", "label": "选择照片",
        "items": [{"id":"a","title":"山谷.jpg","caption":"春游第一天\n清晨"},{"id":"b","title":"湖面.jpg"}],
        "value": [], "more": true
      }
    ],
    "actions": [
      {"id":"filter","label":"筛选","send":["q","kind"]},
      {"id":"import","label":"导入","send":["photos"]}
    ]
  }
}
```

宿主对下列操作发送 `event: "submit"`，请求中同时携带当前 `flow` 和 `rev`。

| 操作 | `action` | `values` | 成功响应 |
|---|---|---|---|
| 点击「收藏」 | `switch_group` | `{"group":"starred"}` | `view` |
| 点击「刷新」 | `refresh` | `{}` | `view` |
| 选择「照片」 | `filter` | `{"q":"","kind":"photo"}` | `view` |
| 在关键词框输入「山谷」后按回车 | `filter` | `{"q":"山谷","kind":"photo"}` | `view` |
| 勾选两张照片后点击「导入」 | `import` | `{"photos":["a","b"]}` | `view` 或 `entries` |

- 导航块连续放在 `blocks` 开头，最多 3 个。`items` 可为空，`value` 可省略，提供时须匹配一项。点击条目直接提交，只发送当前块的键和条目 ID。窄窗口中，点选当前分组返回列表、点选当前条目重新展开已有的交互内容时仅切换面板，保留尚未提交的输入。每块可附最多 3 个 `tools` 按钮，`send` 必须为 `[]`。导航和工具的成功响应只允许返回完整新视图，插件按 `flow` 保存各级选择，并在新视图中标明选中项。
- `navigation.action`、`tools[].id` 与 `actions[].id` 在同一视图中不能重复。底部按钮的 `send` 不能包含导航键。各列表和表单字段的 `key` 全局唯一，合计最多 32 个。动作 ID 和输入键均须匹配 `^[a-z0-9][a-z0-9_-]{0,63}$`。
- `enum.on_change` 必须引用 `view.actions` 中的操作，且该操作的 `send` 包含此枚举的键。切换选项立即提交，宿主隐藏对应按钮。绑定的操作只能返回新视图，禁止直接导入条目。插件须在新视图中用 `value` 标明已生效的选项。新视图到达前，宿主保留当前视图的选中项。上例即使将 `import` 排在 `filter` 前，关键词框按回车仍会触发 `filter`。
- `list` 和未声明 `more` 的 `multi_list` 必须提供非空 `items`。多选初值 `value` 为条目 ID 数组，`[]` 表示尚未选择。勾选只改变本地选择。操作的 `send` 包含该键时才提交，须选择 1–100 项，可跨批次选择。初值与提交值都只能包含本列表已加载的 ID，且不得重复。
- 仅 `multi_list` 条目支持多行附文 `caption`。提供时不可全为空白，最多 4096 个 UTF-8 字节，控制字符仅允许 `\n` 和 `\t`。
- 每个列表单次最多发送 100 项。条目 `id` 为列表内唯一的 1–128 字节字符串，`title` 与可选 `detail` 均为非空单行文本，每项最多 256 字节。可选 `avatar_jpeg` 仅接受标准 Base64 编码的 JPEG，解码后文件不超过 64 KiB，宽高各不超过 256 像素。无头像时省略该字段。编码、文件头或尺寸不合规会拒绝视图。JPEG 内容损坏时仅在对应条目标明头像错误，仍可选择该项。宿主不读取路径或远程图片，响应按整行计算，包含编码后的头像与换行符，总计不超过 256 KiB。

#### 补齐首栏

首个 `navigation` 块可声明 `"pending":true` 表示部分条目仍在同步。省略与 `false` 都表示同步完成。其余块禁止声明该字段。首栏同步期间，已有条目仍可点击。

宿主在当前 `flow` 和 `rev` 下串行发送轮询请求，例如 `{"id":7,"op":"browse","event":"poll","flow":"b1","rev":1}`。插件只读取本地同步快照，不发起网络请求或等待同步结束。每次请求限时 15 秒，成功响应的 `ok` 只能是以下两种对象之一。

| `ok` | 宿主处理 |
|---|---|
| `{"pending":true}` | 保留视图，继续等待 |
| `{"items":[{"id":"all","title":"全部"},{"id":"starred","title":"收藏"}]}` | 用完整列表替换首栏条目并结束轮询，`rev`、当前选择及其他输入保持不变 |

`items` 可以添加条目、重新排序，并更新 `detail` 和 `detail_i18n` 以区分同名条目。已有条目的 `id`、`title`、`title_i18n` 和 `avatar_jpeg` 必须原样保留，新增条目不可携带头像。轮询响应行和补齐后的视图（紧凑 JSON）分别受 256 KiB 上限约束。第二、三栏和连续多选列表的条目单独计量，不重复计入补齐后的视图大小。

#### 追加与复用导航列表

第二、三栏的 `navigation` 块可以设置 `"more":true`。宿主优先对最深的未完成栏发送 `extend`，携带当前视图版本、栏目的 `key` 和已接收的条目数 `offset`。每次追加请求限时 60 秒，成功响应的 `ok` 必须只包含 `items` 和布尔值 `more`。

```json
{"id":8,"op":"browse","event":"extend","flow":"b1","rev":1,"key":"album","offset":1}
```

```json
{"id":8,"ok":{"items":[{"id":"winter","title":"初雪"}],"more":false}}
```

- 每批最多 100 项，整行最多 256 KiB。每个 ID 在本栏所有批次中唯一。`more` 为 `true` 时，新增条目不能为空。追加时 `rev` 和选择不变，已有条目按原顺序保留，新增条目可带头像。第二、三栏合计最多 10,000 条，两栏 `items` 数组的紧凑 JSON 合计最多 32 MiB。
- 同一 `flow` 的下一版视图可以声明 `"items":[], "reuse":true`，沿用上一版同一位置的完整列表。要求本栏的 `key`、`action`、`more` 不变，且每个上级栏的 `key` 和选中值 `value` 均不变。本栏可以更换 `value`，但必须命中复用的条目。首次打开、切换上级分组或更换列表时须发送实际条目。
- `more`、`reuse` 省略时均为 `false`，首栏禁止声明这两个字段。插件须维护当前 `flow` 的列表顺序及已发送位置，复用后从已有条目总数继续追加。

#### 连续多选列表

`multi_list` 显式提供 `more` 布尔值即启用连续滚动，初始 `items` 可以为空。连续列表必须放在 `blocks` 末尾，最多搭配两个导航栏。`more` 为 `true` 时，宿主按需追加内容，与导航加载独立。每次限时 60 秒。

```json
{"id":9,"op":"browse","event":"extend","flow":"b1","rev":1,"key":"photos","offset":2,"progress":0}
```

```json
{"id":9,"ok":{"items":[],"more":true}}
```

- `offset` 是本列表已加载的条目数。`progress` 是同一版视图中已成功追加的批次数，从 0 开始，不含初始列表。上例表示本批没有符合条件的条目，但仍有后续内容。下一次请求使用 `offset: 2, progress: 1`。插件必须推进读取位置，失败重试时保持两个参数不变。
- `ok` 仅包含 `items` 与布尔值 `more`。每次最多追加 100 项，整行最多 256 KiB。宿主保留当前 `rev`、已有顺序与勾选，按顺序追加未出现过的条目。单个连续列表累计最多 10,000 项、32 MiB（`items` 数组紧凑 JSON），最多追加 10,000 批，达到批次上限时须返回 `more:false`。新视图重新计数，不复用旧列表。

#### 按需加载导航头像

仅第二、三栏的导航项可声明 `"avatar_pending":true`，可同时提供 `avatar_jpeg` 缩略图。宿主每次请求同一栏内 1–2 个可见且仍待更新的不同 ID。请求限时 15 秒。

```json
{"id":10,"op":"browse","event":"avatars","flow":"b1","rev":1,"key":"album","ids":["spring"]}
```

```json
{"id":10,"ok":{"items":[{"id":"spring","pending":true}]}}
```

`ok` 仅含 `items`，每个请求的 ID 必须恰好出现一次，顺序不限。条目除 `id` 外只接受可选的布尔值 `pending`、图片 `avatar_jpeg` 和单项失败说明 `error`。

- `pending:true` 表示尚未就绪，不得附图。宿主保留原图，允许稍后重试。
- 单张头像加载失败时返回 `{"id":"spring","error":"图片已失效"}`。`error` 须为非空单行文本，最多 256 个 UTF-8 字节，不得包含敏感信息，且不能同时返回 `pending` 或 `avatar_jpeg`。宿主结束该项加载，保留原图和当前会话内的错误提示，继续更新其他条目。
- 其余情况表示该项更新结束，有图则替换，无图则保留原图。图片遵守相同的 JPEG、单行和导航累计字节上限。尺寸合规但无法解码的 JPEG 仅标记该项失败，保留原图。头像更新不改变条目顺序、`rev` 和当前选择。

#### 后台加载失败

仅当 `browse` 的 `poll`、`extend` 或 `avatars` 明确返回 `error.kind` 为 `network`、`reset`、`unreachable`、`proxy`、`rate_limited` 或 `changed` 时，宿主保留当前视图并报告错误。插件须保留原 `flow`、`rev`、列表、选中项、偏移及批次进度，允许宿主重试相同请求或直接提交当前视图的操作。列表顺序变化、暂时无法续取时可返回 `changed`。

其他错误以及 `open`、`submit` 失败会结束会话。仍可用的共享进程会收到该 `flow` 的 `event: "cancel"`，携带宿主确认的最后一个 `rev`（尚未收到有效视图时为 `0`）。插件应按 `flow` 幂等清理，即使该会话已经释放也应确认取消。

### 4.10 协议第 3 版契约与沙盒后处理（`protocol: 3` 与 `provides`）

从 Solen `0.7.12` 起开放插件协议第 3 版：插件在 `plugin.json` 中声明 `"protocol": 3`、`"min_solen_version": "0.7.12"`（或更高）以及 `provides` 契约对象，由应用原生渲染「浏览」工作台、`⌘K` 统一浮层与「媒体处理」工作台，插件只按契约回答结构化数据或执行受控步骤，不描述自定义界面布局。协议第 2 版的 `ui` 仍保留用于账号登录与实例配置表单，旧宿主继续经 `index-v2.json` 获取兼容的协议第 1 / 2 版包。

- **握手协商**：`hello` 请求额外携带宿主当前运行期已开放的 `contracts` 版本表（`{"claims": [1], "storage": [1], "generic": [1], "postprocess": [1]}`），`HelloAck` 返回 `"protocol": 3` 及实际协商的 `contracts` 版本映射。
- **扩展与浏览器 Cookie 零落盘复用**：协议第 3 版插件在用户授权后可由宿主通过内存管道传入同域浏览器/扩展 Cookie，无需声明 `browser-cookies` 权限即可留在三端 OS 沙盒内运行。

#### （1）`provides.claims`（粘贴解析与容器引用）

清单示例：

```json
"provides": {
  "claims": {
    "version": 1,
    "hosts": ["example.org", "*.example.org"],
    "patterns": ["^https://example\\.org/items/[^?#]+"]
  }
}
```

- 声明后自动展开并入宿主 `ClaimIndex`（同样支持 `any_host`［需 `any-host` 权限］、`refuse: "drm"` 与 `ask: true`）。
- 对应操作 `claims.resolve_url` 的 `ok` 载荷须**恰好包含以下两者之一**：
  - `{"download": [{"id"?, "title"?, "url", "headers"?, "size"?, "duration"?, "expected_checksum"?}]}`（非空数组，支持 `http`/`https`，宿主自动核验并入队或进批量预览）；
  - `{"open": {"storage": {"account"?, "root", "path"}} | {"generic": {"account"?, "target"}} | {"video": {"instance"?, "work_id"}}}`（在 `⌘K` 浮层首层预览或直达原生功能区）。

#### （2）`provides.storage`（原生「浏览」存储源）

清单声明 `{"version": 1, "accounts": true | false}`，对应操作：

- `storage.roots`：返回 `{"roots": [{"id", "name", "kind": "folder" | "chat" | "group" | "topic", "thumb"?}]}`；
- `storage.list`：按 `root`、`path` 与可选游标 `cursor`（≤ 256 字节）返回 `{"entries": [{"name", "path", "dir": bool, "size"?, "mtime"?, "mime"?, "duration"?, "resolution"?, "thumb"?}], "next"?}`；支持整文件夹游标分批统计与保留目录层级批量下载；
- `storage.resolve`：返回 `{"url", "headers"?}`（直链过期时供宿主续传刷新）。
- 缩略图 `thumb` 支持 `https://`（经宿主代理拉取）或按账号物理隔离的本地 `cache://<相对路径>`（仅限当前账号缓存目录内常规光栅图，禁止路径穿越与符号链接）。

#### （3）`provides.generic`（通用列表、筛选与搜索）

清单声明 `{"version": 1, "search"?: {"filters": [...]}, "lists"?: [{"id", "title", "title_i18n"?, "requires_account"?}]}`（`lists` 最多 16 项，`filters` 最多 4 项，筛选类型限 `select` / `multi` / `toggle`），对应操作 `generic.search` 与 `generic.list`，返回统一 `Page` 结构：

- 支持 `title`、`header`（`description` 纯文本 ≤ 600 字）、`path` 面包屑、`tabs`（≤ 12 项）、`filters`（≤ 4 项）、`sort`、`view`（`"rows" | "grid" | "chips"`；`chips` 单项标题 > 6 字时宿主自动退回 `rows`）、`columns`（≤ 3 列）、`select`（`"none" | "multi"`）、`sections`、`next_cursor`（≤ 256 字节）。
- 条目 `Item` 包含 `id`、`title`、`subtitle`、`image`、`badges`（≤ 3 个，每个 ≤ 12 字）、`attrs`（15 个封闭词表键：`size`、`duration`、`updated_at`、`year`、`episodes`、`files`、`seeders`、`leechers`、`downloads`、`likes`、`stars`、`resolution`、`language`、`region`、`license`）、`identities` 及 `open`（`{"kind": "download"}` / `{"kind": "page", "target"}` / `{"kind": "expand", "target"}`）。

#### （4）`provides.postprocess`（沙盒成品后处理契约）

自 Solen `0.8.1` 起开放，允许任何插件向「媒体处理」工作台及下载完成后自动流水线注册后处理步骤，且运行在独立于网络下载并发名额的后台队列中。

清单声明（每插件 1–16 个 `actions`，每个动作 0–16 个 `params`）：

```json
"provides": {
  "postprocess": {
    "version": 1,
    "actions": [
      {
        "id": "normalize_audio",
        "title": "响度归一化",
        "title_i18n": { "zh-Hant": "響度正規化", "en": "Normalize loudness" },
        "description": "按 EBU R128 统一音频响度",
        "input_kinds": ["video", "audio"],
        "extensions": ["mp4", "mkv", "m4a"],
        "lossless": false,
        "output_ext": "mp4",
        "params": [
          { "type": "float", "key": "target_lufs", "label": "目标响度 (LUFS)", "default": -16.0, "min": -36.0, "max": -5.0, "step": 0.5 },
          { "type": "select", "key": "preset", "label": "模式", "default": "speech", "options": [{"value": "speech", "label": "人声"}, {"value": "music", "label": "音乐"}] },
          { "type": "bool", "key": "keep_chapters", "label": "保留章节", "default": true }
        ]
      }
    ]
  }
}
```

- `input_kinds` 取自 `video`、`audio`、`subtitle`、`any`（默认 `["video"]`）；`extensions` 与 `output_ext` 拒绝可执行或临时后缀；`params` 支持 `select`（1–32 项）、`bool`、`int`、`float`、`string`，宿主据此自动渲染步骤参数栏并在调用前做类型与上下界校验。
- **操作 `postprocess.run`**：
  - 请求：`{"id": N, "op": "postprocess.run", "action": "<action_id>", "input": "<规范化源文件路径>", "output_dir": "<专属临时输出目录>", "params": { ... }}`；
  - 进度通知（可选，无进度最长容忍 15 分钟）：`{"id": N, "stage": "<阶段名>", "progress": {"percent": 42.5, "detail": "..."}}`（或 `bytes` / `total`）；
  - 成功响应：`{"id": N, "ok": {"output": "<位于 output_dir 内的文件名或路径>", "warnings"?: ["..."], "summary"?: "..."}}`。
- **强沙盒隔离与原文件防篡改不变量**：
  - 宿主为每次调用启动独立 worker，在操作系统沙盒中**仅以只读方式暴露单个源输入文件**（绝不开放源下载目录写权限），并在插件缓存下创建专属临时目录 `<cache_dir>/postprocess/.solen-pp-tmp-<uuid>` 作为唯一允许写出的目标目录；
  - 执行前后宿主对源输入文件分别计算字节长度与 SHA-256 指纹双检，若检测到任何修改立即中止并丢弃临时目录；
  - 宿主校验 `output` 严格位于该 `.solen-pp-tmp-*` 目录内、非符号链接/重解析点、为非空常规文件且扩展名安全，通过后原子发布为新文件（**永不覆盖原文件**），租约释放、取消或失败时自动彻底删除 `.solen-pp-tmp-*`。

#### （5）`provides.cloud`（通用云离线契约）

自 Solen `0.9.0` 起开放通用云离线契约 `provides.cloud`（`version: 1`），内置 PikPak 已平滑迁出为独立云离线插件，任意实现了 `provides.cloud` 的已登录插件均可承接 `magnet:`、`ed2k://` 或 `.torrent` 云端离线转存与宿主高速多连接取回（并统一走宿主 `md5` / `sha1` / `sha256` / `gcid` 摘要核验层）。

清单示例：

```json
"provides": {
  "cloud": {
    "version": 1,
    "schemes": ["magnet", "ed2k", "torrent"],
    "accounts": true
  }
}
```

对应操作：

- `cloud.offload`：输入 `{"scheme": "magnet" | "ed2k" | "torrent", "uri"?, "torrent_base64"?, "name"?, "proxy"?}`，返回 `{"job_id": "<非空字符串>", "name"?}`；
- `cloud.poll`：输入 `{"job_id", "proxy"?}`，返回 `{"phase": "queued" | "running" | "paused" | "complete" | "failed" | "missing", "progress": 0..100, "file_ref"?, "message"?}`；
- `cloud.files`：输入 `{"job_id", "file_ref"?, "proxy"?}`，返回 `{"root_name"?, "is_folder"?: bool, "files": [{"id", "path", "size", "checksum"?: {"algorithm": "md5" | "sha1" | "sha256" | "gcid", "value": "<hex>"}, "complete"?: bool, "trashed"?: bool}]}`；
- `cloud.link`：输入 `{"job_id", "file_id", "proxy"?}`，返回 `{"url"?, "headers"?, "trashed"?: bool, "gone"?: bool}`（下载直链过期 401/403/410 时由宿主自动重取）；
- `cloud.cleanup`（可选）：全部文件取回并核验通过后调用，输入 `{"job_id", "file_ids": [...], "proxy"?}`，返回 `{"cleaned"?: bool}`，清理云端临时副本。

#### （6）QuickJS-NG 受控 `host.*` 宿主运行时（`runtimes: ["quickjs"]`）

纯 QuickJS 插件无需 Python 环境与 `requirements.lock.json`，由宿主内置 QuickJS-NG 引擎按以下方式启动：

```text
qjs --std --memory-limit <KiB> -I <solen_plugin_qjs.js> -m <entry.js|mjs> serve
```

- **双重纵深沙盒**：
  1. JS 引导层 `solen_plugin_qjs.js` 在 IIFE 闭包内捕获最小 `std.in` / `std.out` / `std.err` 与事件循环句柄后，**立即执行 `delete globalThis.std; delete globalThis.os; delete globalThis.bjson;`**，并将 `print` / `console` 重定向至 `stderr`；
  2. 操作系统层沙盒（macOS Seatbelt / Linux Landlock / Windows Job Object）对纯 QuickJS 进程进一步收紧：**禁止直接发起网络出站连接、禁止创建子进程（fork/exec）、不开放外部任意目录**，迫使所有网络访问必须经由宿主受控反向通道 `host.http` 完成核验与代理路由。
- **全双工 stdio 反向受控调用帧**：
  - 插件发出：`{"host_id": <u64>, "req_id": <u64|null>, "host_op": "<op>", "params": { ... }}`
  - 宿主回复：`{"host_id": <u64>, "ok": { ... }}` 或 `{"host_id": <u64>, "error": {"kind": "<kind>", "message": "<msg>"}}`
- **冻结 `globalThis.host` 异步 API（全部返回 `Promise`）**：
  - `host.http.request({ url, method?, headers?, body?, bodyBase64?, timeoutMs?, followRedirects?, responseType?: "text" | "json" | "bytes" })`（及便捷方法 `host.http.get` / `host.http.post`）：100% 在 Rust 宿主侧执行 `network` 白名单与用户实例主机核验、DNS 解析后 IP 二次校验与逐跳重定向 SSRF 防护（拦截 `169.254.169.254` 等元数据与未授权回环/私网地址）、复用代理配置、联动 `req_id` 请求级取消与报错凭据脱敏。
  - `host.crypto.digest(algorithm: "md5" | "sha1" | "sha256", data)` -> `Promise<string>`（小写 hex）；`host.crypto.hmac(algorithm: "sha1" | "sha256", key, data)` -> `Promise<{ hex, base64 }>`；`host.crypto.randomBytes(length)` -> `Promise<string>`（小写 hex）。
  - `host.kv.get(key)` / `host.kv.set(key, value)` / `host.kv.delete(key)` / `host.kv.list(prefix?)`：按当前进程槽 `data_dir` 隔离持久化 JSON 键值（单键 `<= 128B`、单值 `<= 256 KiB`、单槽总配额 `<= 16 MiB`）。

#### （7）冻结预留契约（`provides.video` 与 `provides.torrent`）

`provides.video`（影视多源实例与批量导入）与 `provides.torrent`（跨源种子搜索）的清单结构已在协议第 3 版中冻结，其桌面端原生功能区与运行期跨源调度分别计划在 `0.9.0` 与 `0.9.x` 开放。完整开发指引与官方插件实现示例见 [solenapp.org/plugins/develop](https://solenapp.org/plugins/develop)。

---

## 5. 错误种类（`error.kind`）

| `kind` | 含义与宿主处理 |
|---|---|
| `unsupported` | 插件不支持该网址（准备阶段转入内置网页抓流） |
| `login` | 站点要求网页 Cookie 登录或人机验证（协议 1 / 网页插件引导打开内置网页登录） |
| `account_required` | 协议 2 声明了 `login` 的插件要求原生账号登录或重登；可带 `"reason": "missing" \| "expired" \| "forbidden"` 与 `"account_id"`，任务转入跨重启保留的等待登录态并支持单飞合并授权 |
| `cancelled` | 请求响应 `op: "cancel"` 协作取消退出 |
| `cookies` | 读取本机浏览器 Cookie 失败；可带 `reason`：`missing`、`denied`、`encrypted`、`locked`、`keychain`、`keyring`、`other` |
| `geo` | 地区限制 |
| `blocked` | 出口 IP 被站点风控拦截（403 / 412 等） |
| `rate_limited` | 请求过于频繁（429） |
| `unavailable` | 视频已删除、设为私密或尚未开播 |
| `drm` | 内容受 DRM 加密保护，不可下载 |
| `network` | 一般网络、超时或 TLS 错误（可重试） |
| `reset` | 连接建立后在握手或传输阶段被对端重置（宿主结合直连/代理状态给出排障提示） |
| `unreachable` | 建立连接超时（同上） |
| `proxy` | 代理服务器不可达、建隧道失败或要求认证（407） |
| `changed` | `download` 重新解析时未找到目标 `FormatKey`，或浏览时列表发生变化 |
| `disk` | 本地文件读写失败 |
| `other` | 其余未预期错误（多为目标网站改版、需要更新插件） |

---

## 6. Python 辅助模块（`solen_plugin`）

应用运行时自动注入 `solen_plugin` 模块，同时支持协议第 1 版与第 2 版，封装了 `stdout` 重定向、全局线程安全输出写锁、`multiplex` 控制面高优分发与工作线程池/`async def` 协程适配、`Context.throttle(num_bytes)` 双层令牌桶动态限速、`ctx.is_cancelled` / `ctx.check_cancelled()` / `ctx.on_cancel(cb)`、2 秒 `stdin` EOF 看门狗与 `login` 异常参数脱敏。最小完整插件（参见仓库 `plugins/example/`）：

```python
from collections.abc import Mapping
from pathlib import Path
from solen_plugin import Context, Plugin, fail

plugin = Plugin.from_manifest(Path(__file__).with_name("plugin.json"))


@plugin.on_hello
def check(_ctx: Context) -> str | None:
    return None


@plugin.on("resolve")
def resolve(_ctx: Context, req: Mapping[str, object]) -> Mapping[str, object]:
    url = str(req.get("url") or "")
    if not url.startswith("https://example.test/v/"):
        fail("unsupported", "不支持该地址")
    return {
        "media": {
            "id": url.rsplit("/", 1)[-1],
            "title": "示例视频",
            "formats": [
                {
                    "id": "mp4-720",
                    "url": "https://cdn.example.test/720.mp4",
                    "protocol": "http",
                    "ext": "mp4",
                    "video": "avc1.4d401f",
                    "audio": "mp4a.40.2",
                    "height": 720,
                }
            ],
        }
    }


if __name__ == "__main__":
    plugin.run()
```

---

## 7. 插件仓库、锁定文件、打包与索引规范

公开插件仓库（官方默认仓库为 `solen-app/plugins`）与主仓库分离，采用统一目录结构，应用与仓库 CI 不区分官方维护与社区贡献的插件：

```text
plugins/
  <id>/
    plugin.json
    main.py
    README.md
    CHANGELOG.md            # 可选：版本记录（`## [<version>] - YYYY-MM-DD` 加一句话摘要）
    build.py                # 可选：打包前在装好依赖的环境中运行，生成 claims.json 与 claims.tests.json
    locks/
      stable.json           # 可选：各渠道的跨平台 wheel 锁定表，打包时写入包内 requirements.lock.json
      nightly.json
```

### 7.1 依赖锁定文件（`requirements.lock.json`）的生成与核对

有第三方依赖的插件按应用发布目标平台锁定全部预编译 wheel 的下载地址、字节数与 SHA-256（跨平台共用的纯 Python wheel 归入 `"any"`，平台专用 wheel 归入对应目标三元组 `"aarch64-apple-darwin"`、`"x86_64-unknown-linux-gnu"`、`"x86_64-pc-windows-msvc"`）：

```json
{
  "any": [
    {
      "name": "urllib3",
      "version": "2.6.0",
      "filename": "urllib3-2.6.0-py3-none-any.whl",
      "url": "https://files.pythonhosted.org/packages/.../urllib3-2.6.0-py3-none-any.whl",
      "size": 128512,
      "sha256": "..."
    }
  ],
  "aarch64-apple-darwin": [],
  "x86_64-unknown-linux-gnu": [],
  "x86_64-pc-windows-msvc": []
}
```

使用 `solen_plugin.py` 按清单的 `requires` 与 `channels` 生成并核对锁定文件：

```bash
# 为清单声明的全部渠道生成 locks/<渠道>.json（或加 --channel stable --output requirements.lock.json）
python solen_plugin.py lock plugins/<id>

# 核对来源白名单（仅限 files.pythonhosted.org 的 .whl）、PyPI SHA-256、三平台 PEP 425 标签与依赖闭合性
python solen_plugin.py verify-lock plugins/<id> --channel stable
```

应用安装插件时只下载 `"any"` 与当前平台的条目，逐个核对大小与 SHA-256 后以 `pip install --no-index --no-deps --target` 离线解包到插件私有目录，随后执行 `hello` 自检；任一步骤失败即整体清理，不触碰已有版本。

### 7.2 构建（`build`）、跟随上游发版（`follow`）与确定性打包

- **构建脚本（`build`）**：若清单声明了 `"build": "build.py"`，仓库 CI 在打包该渠道前先将插件目录复制到隔离暂存目录并离线装好该渠道依赖，再在暂存目录中以随带 Python 执行该脚本（通过环境变量提供 `SOLEN_PLUGIN_CHECK`、`SOLEN_RUNTIME_PYTHON`、`SOLEN_RUNTIME_QUICKJS`、`SOLEN_SITE_PACKAGES` 与 `SOLEN_CLAIMS_TESTS_OUT`），生成包内运行文件（如 `claims.json`）与校验测试集（`claims.tests.json`）；生成物不提交进 Git 仓库。从本地目录或 GitHub 标签直接安装的插件不运行构建脚本，生成物须已在目录中。
- **跟随上游发版（`follow`）**：若清单声明了 `"follow": "<包名>"`（须在 `requires` 中），插件仓库定时 CI 对各渠道重新解析依赖；当该上游包版本变化时，自动更新 `locks/<渠道>.json`、执行构建与全套一致性检查，通过后自动提交并以 `<清单 version>+<上游包版本>`（如 `1.0.0+2026.12.6`）上架；检查未通过时自动创建告警 Issue，该渠道保留上一版。新增或修改 `follow` 的 PR 会在检查报告中显著标出。
- **确定性 `.zip` 包**：每个渠道独立打包。包内剔除 `locks/`、`tests/`、`claims.tests.json`、`__pycache__/` 与隐藏文件；若存在 `locks/<渠道>.json` 则写入包内根部 `requirements.lock.json`；包内 `plugin.json` 的 `version` 写为实际上架版本号；所有条目按 POSIX 相对路径字典序排列、时间戳与权限固定，同一提交连续打包两次产出的字节与 SHA-256 完全一致。

### 7.3 仓库索引（`index.json` 与 `index-v2.json`）

合并入主干或 `follow` 自动更新后，仓库 CI 将各渠道 `.zip` 上传至 GitHub Release，并在固定标签 `index` 的 Release 下同时维护两份索引：

- `index.json`（格式版本 `1`，直链 `https://github.com/<owner>/<repo>/releases/download/index/index.json`）：供 0.6.x 旧版宿主使用，只列出旧客户端可解析、可安装的协议 1 兼容包（不含 `min_solen_version`、`*_i18n` 等 0.7.0 新增清单字段）。
- `index-v2.json`（格式版本 `2`，直链 `https://github.com/<owner>/<repo>/releases/download/index/index-v2.json`）：供 0.7.0 及以上宿主使用，每条渠道按发布先后从新到旧保留多个可安装版本（按 `(protocol, min_solen_version, ui_version)` 兼容基线各保留最新一版），每版独立记录兼容要求、操作、`provides` 契约、运行时、权限、认领规则、包地址、大小、SHA-256、依赖信息与 README 地址。新宿主优先拉取 `index-v2.json`（仅在 HTTP 404 时回退 `index.json`），按当前渠道筛选最新兼容版并核对包内清单。
- **双索引 `minisign` 离线验签**：插件仓库可在根目录提交 `registry.pub` 并在 CI 配置 `MINISIGN_SECRET_KEY`，`publish.yml` 会在发布 `index.json` 与 `index-v2.json` 时同步生成并核验对应的 `index.json.minisig` 与 `index-v2.json.minisig` 签名文件供宿主离线验签。

`index.json`（version 1）示例：

```json
{
  "version": 1,
  "repository": "solen-app/plugins",
  "generated_at": 1796616000,
  "plugins": [
    {
      "id": "yt-dlp",
      "name": "yt-dlp",
      "author": "solen",
      "description": "解析视频与音频网站的多档格式、直播流与登录状态",
      "ops": ["resolve", "download", "claim", "options"],
      "runtimes": ["python", "quickjs"],
      "permissions": ["browser-cookies", "any-host"],
      "follow": "yt-dlp",
      "has_settings": true,
      "default_channel": "stable",
      "claims": [],
      "readme_url": "https://raw.githubusercontent.com/solen-app/plugins/<commit>/plugins/yt-dlp/README.md",
      "channels": {
        "stable": {
          "version": "1.0.0+2026.12.6",
          "package_version": "2026.12.6",
          "prerelease": false,
          "commit": "<40位提交哈希>",
          "url": "https://github.com/solen-app/plugins/releases/download/.../yt-dlp-stable-1.0.0--2026.12.6.zip",
          "size": 52400,
          "sha256": "<64位小写十六进制>",
          "wheels": {
            "aarch64-apple-darwin": { "count": 12, "size": 14800000 },
            "x86_64-unknown-linux-gnu": { "count": 16, "size": 19200000 },
            "x86_64-pc-windows-msvc": { "count": 12, "size": 15100000 }
          },
          "updated_at": 1796616000
        }
      },
      "history": [
        {
          "version": "1.0.0+2026.12.6",
          "channel": "stable",
          "published_at": 1796616000,
          "summary": "跟随 yt-dlp 2026.12.6 发布"
        }
      ]
    }
  ]
}
```

### 7.4 自建插件仓库与复用官方 CI 工作流

任何遵循上述目录结构的公开 GitHub 仓库均可作为第三方插件仓库在应用中添加，并可直接引用 `solen-app/plugins` 的可复用工作流而无需维护构建脚本：

- **PR 与只读校验（`.github/workflows/verify.yml`）**：无需任何密钥，校验清单、锁定文件与 PyPI 哈希，在 macOS（Seatbelt + disclaim）与 Linux（Landlock）真实沙盒隔离下运行 `plugin-check`、双打确定性 `.zip` 并在 PR 中输出包文件差异：
  ```yaml
  name: verify
  on: [pull_request]
  permissions:
    contents: read
    pull-requests: write
  jobs:
    verify:
      uses: solen-app/plugins/.github/workflows/verify.yml@main
  ```
- **合并发布与索引更新（`.github/workflows/publish.yml`）**：推送 `main` 时上传版本 `.zip` 并更新固定 `index` Release 下的 `index.json`：
  ```yaml
  name: publish
  on:
    push:
      branches: [main]
  permissions:
    contents: write
  jobs:
    publish:
      uses: solen-app/plugins/.github/workflows/publish.yml@main
  ```
- **定时跟随上游发版（`.github/workflows/follow.yml`）**：对声明了 `follow` 的插件定时重解依赖、校验通过后自动提交并触发上架，失败时自动开 Issue：
  ```yaml
  name: follow
  on:
    schedule:
      - cron: "17 */6 * * *"
    workflow_dispatch:
  permissions:
    contents: write
    issues: write
  jobs:
    follow:
      uses: solen-app/plugins/.github/workflows/follow.yml@main
  ```
