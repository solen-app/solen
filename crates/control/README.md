# 控制协议

本机的其他程序经它添加和管理 Solen 的任务。信封为 [JSON-RPC 2.0](https://www.jsonrpc.org/specification)，每条消息是 WebSocket 的一条文字消息，不支持批量请求。

## 开启与连接

默认关闭。在「设置 → 外部控制」中开启，或用启动参数只对一次运行开启：

```sh
solen --control-port 0    # 0 为由系统分配端口
```

开启期间，应用数据根目录下的 `control.json` 写着 `port`、`token` 与 `pid`，仅本人可读写，关闭时删除。数据根目录：macOS 为 `~/Library/Application Support/solen`，Linux 为 `~/.local/share/solen`，Windows 在程序旁存在 `data/` 时为 `<安装目录>\data`（安装包默认创建），否则为 `%LOCALAPPDATA%\solen`。

1. 连接 `ws://127.0.0.1:<port>/v1`。带 `Origin` 头的连接（网页发起的）一律拒绝（403）。
2. 服务端发通知 `hello`：`{ "protocol": 1, "version": "0.6.0" }`。`protocol` 只在不兼容时加一；字段与通知可能增加，认不出的应忽略。
3. 10 秒内发第一条请求 `auth`：`{ "token": "…" }`。没通过时答复错误并断开。

```json
{ "jsonrpc": "2.0", "id": 1, "method": "auth", "params": { "token": "…" } }
```

限制：同时最多 8 个连接（超过时 `auth` 答复 `too-many-connections` 并断开）；一条消息最多 1 MiB；待发的通知最多 1024 条，客户端收得太慢、超过时断开，重连后用 `tasks.list` 重新取。

## 方法

参数都是对象，有认不出的字段时整条不收。没写结果的答复 `{}`。

| 方法 | 参数 | 结果 |
|---|---|---|
| `tasks.list` | | `{ tasks }` |
| `tasks.get` | `id` | `{ task }` |
| `tasks.paste` | `text`，`folder?`，`proxy?`，`postprocess_preset?`（`"auto"` \| `"none"` \| 预设编号），`postprocess?`（显式步骤数组） | `{ lines }`：各行为 `{ id }` 或 `{ text, error }` |
| `tasks.add` | `url`，`headers?`，`folder?`，`proxy?`，`filename?`，`postprocess_preset?`，`postprocess?` | `{ task }`：新建的单任务快照 |
| `tasks.setPostprocess` | `id`，`postprocess_preset?`，`postprocess?` | 为任务更新下载完成后处理绑定策略 |
| `tasks.choose` | `id`，`answer` | |
| `tasks.act` | `id`，`action` | `discard` 为 `{ leftovers }`，其余为 `{}` |
| `tasks.setHeaders` | `id`，`headers`：`[[名, 值], …]` | |
| `tasks.setExpectedChecksum` | `id`，`expectedChecksum`（如 `"sha256:…"` / `"md5:…"`，传 `null` 清除） | |
| `tasks.replaceSource` | `id`，`source`：`{ kind: "source-page" }` \| `{ kind: "plugin" }` \| `{ kind: "paste", text }`，`strictFull?` | `{ outcome: "resumed" \| "opening-page" \| "unconfirmed", unconfirmedSource? }` |
| `tasks.redownloadUnconfirmed` | `id` | `{ id }`：保持原任务已下数据不动，自动编号另存新建的任务编号 |
| `tasks.dismissUnconfirmed` | `id` | 清除未确认换源状态，返回 `{}` |
| `tasks.reorder` | `id`，`before?`（任务编号，省略或 null 移到末尾） | |
| `tasks.setProxy` | `id`，`proxy`（暂停、失败、排队或等待选片、画质、确认的 HTTP 任务） | |
| `tasks.setSpeedLimit` | `id`，`limit`（字节每秒，null 为不限；必填，对直播或超过 `i64::MAX` 报 `invalid-input`） | |
| `tasks.setSchedule` | `id`，`startAt`（预约开始的 Unix 秒数，省略或 `null` 清除定时；仅暂停或排队中的任务可设） | `{ task }` |
| `schedule.status` | | `{ effective, liveThrottlingNormal, afterQueue }`：当前生效的分时段并发/限速、直播占满总限速提示与全部完成后动作状态 |
| `schedule.setAfterQueue` | `action`（`"none"` \| `"sleep"` \| `"shutdown"`，仅当前会话生效，不持久化） | `{ afterQueue }` |
| `schedule.cancelAfterQueue` | | `{ afterQueue }`：取消正在进行的睡眠/关机倒计时并复位 |
| `tasks.diagnose` | `id` | `{ checks }`：按 `bad → warn → ok` 排序的 BT 诊断项（`{ item, level, text }`） |
| `tasks.torrentFiles` | `id` | `{ files }`：BT 任务各文件列表（`index`、`path`、`size`、`done`、`wanted`、`sharesPreviousPiece`） |
| `tasks.setTorrentFiles` | `id`，`wanted`（非空文件序号数组） | `{ task }`：动态增删 BT 任务所选文件（维护 `.parts` 边界块、已校验分片零重复拉取） |
| `tasks.setTorrentOptions` | `id`，`sequential?`，`prioritizeFirstLast?` | `{ task }`：切换 BT 任务顺序下载与首尾块优先（运行中即时生效） |
| `tasks.streamUrl` | `id`，`fileIndex?` | `{ url, mime, totalBytes, filename }`：签发仅绑定 `127.0.0.1` 带随机令牌的本地 HTTP Range 边下边播流地址 |
| `tasks.listAppendableSubtitles` | `id` | `{ tracks }`：仅探测已完成点播视频的来源主清单可用字幕轨（0 字节音视频分片请求，标注 `alreadyDownloaded`、`supported` 与 `formatLabel`） |
| `bt.checkNetwork` | | `{ checks, verdict }`：BT 网络检测报告 |
| `settings.get` | | 设置 |
| `settings.set` | 要改的几项；有一项不对时都不改 | |
| `plugins.list` | | `{ plugins, sites }`（每项插件含 `protocol`、`uiEntries`、`provides`［协议第 3 版契约声明或 `null`］及只读非敏感 `accounts` 元数据列表：`{ accountId, name, handle, detail, detail_i18n, isDefault, state, loggedInAt }`） |
| `plugins.repos` | | `{ repos }`：已配置的插件仓库列表（默认仓库及第三方仓库） |
| `plugins.addRepo` | `repository` | `{ repo, index }`：拉取校验索引后添加第三方 GitHub 插件仓库 |
| `plugins.removeRepo` | `repository` | 移除第三方插件仓库（默认仓库不可移除） |
| `plugins.index` | `refresh?`，`repository?` | 指定插件仓库索引（优先 `index-v2.json`，404 时回退 `index.json`；`channels.<渠道>` 为当前宿主选中的兼容版对象、无兼容版时省略，`channelReleases.<渠道>` 按新到旧返回候选版本数组及兼容标记；省略 `repository` 为默认仓库） |
| `plugins.indexes` | `refresh?` | `{ repos }`：全部已配置插件仓库各自的索引或错误信息 |
| `plugins.inspect` | `kind: "repo" \| "github" \| "local"` 及来源参数（`repo` 可选 `repository`） | 安装前需确认的清单、权限、依赖大小与重合主机 |
| `plugins.install` | `id`，`from`，`permissions?`，`sites?` | |
| `plugins.update` | `id`，`permissions?`，`sites?` | |
| `plugins.rollback` | `id` | |
| `plugins.cancel` | `id` | |
| `plugins.setEnabled` | `id`，`enabled`，`sites?` | |
| `plugins.uninstall` | `id` | |
| `plugins.setChannel` | `id`，`channel` | |
| `plugins.setAutoUpdate` | `id`，`autoUpdate` | |
| `plugins.options` | `id`，`key` | `{ options }`：`choice` 设置项的可选项 |
| `plugins.setSetting` | `id`，`key`，`value` | |
| `plugins.setSite` | `host`，`plugin` | |
| `plugins.setDefaultAccount` | `id`，`accountId` | 将已登录账号设为该插件的默认账号（仅作用于此后新打开的 `browse` 与新建未绑定任务） |
| `plugins.logout` | `id`，`accountId` | 退出登录并清除该账号的本地会话目录（正在使用该账号的任务停入 `account-required` 并清零未核验暂存进度） |
| `browser.status` | | `{ minExtensionVersion, authorizedMemorySites, browsers }`：已安装浏览器的 Native Messaging 注册与扩展连接状态（含 `protocolVersion` / `siteCookies`）及当前会话内存登录站点 |
| `browser.register` | `browser?`（`chrome` \| `edge` \| `firefox`，省略则全部重新注册） | `{ minExtensionVersion, authorizedMemorySites, browsers }` |
| `browser.clearCookies` | `site?`（省略则清除全部会话内存扩展 Cookie） | `{ minExtensionVersion, authorizedMemorySites, browsers }` |
| `batches.list` | | `{ batches }`：全部批次（预览中与已开始） |
| `batches.get` | `id` | `{ batch }` |
| `batches.paste` | `text`，`title?`，`folder?`，`previewMixed?` | 默认按有效链接数分流，≤ 1 条时为 `{ kind: "single", lines }`，≥ 2 条时进入批量预览 `{ kind: "batch", batch }` |
| `batches.importPaths` | `paths`，`title?`，`folder?`，`previewMixed?` | 导入 `.txt` 或多个 `.torrent` 文件，分流规则与结果同 `batches.paste` |
| `batches.rename` | `id`，`title` | `{ batch }` |
| `batches.setPreferences` | `id`，`maxHeight?`，`webPreference?`，`audioOnly?`，`folder?`，`autoCategorize?`，`namingTemplate?` | `{ batch }`（仅限 `"previewing"` 阶段） |
| `batches.setChecked` | `id`，`itemIds`，`checked` | `{ batch }`（仅限 `"previewing"` 阶段） |
| `batches.setItemOverride` | `id`，`itemId`，`maxHeight?`（正整数、`null` 或 `"inherit"`），`audioOnly?`，`customName?`，`subfolder?` | `{ batch }`（仅限 `"previewing"` 阶段） |
| `batches.previewPlan` | `id` | `{ preview }`：提交前预览汇总（命中数、排除数、冲突数及每条目的排除原因、命中规则、最终落盘路径与同名冲突） |
| `batches.start` | `id` | `{ batch }`（仅限 `"previewing"` 阶段）：按预览顺序将已勾选项连续排入队列并套用单条覆盖、批次偏好与已保存规则 |
| `batches.act` | `id`，`action`，`failureKind?`（同 `status.reason`，如 `"network"` 或 `"status:403"`），`curl?` | `discard` 为 `{ leftovers }`，其余（`pause` / `resume` / `move-to-front` / `retry-failed` / `install-plugin` / `apply-curl` / `discard-failed-group`）为 `{ count }` |
| `batchRules.list` | | `{ rules }`：全部已保存的按站点/文件类型/扩展名批量规则 |
| `batchRules.save` | `id?`，`name`，`host?`，`mediaKind?`，`extension?`，`maxHeight?`，`webPreference?`，`audioOnly?`，`subfolder?`，`autoCategorize?`，`namingTemplate?` | `{ rule }`：新建或更新批量规则（`host` / `mediaKind` / `extension` 至少填一项） |
| `batchRules.delete` | `id` | 删除指定批量规则 |
| `diagnostics.export` | `path?`（输出 `.zip` 的绝对路径；省略时写入默认保存目录下的 `solen-diagnostics-<UTC时间戳>.zip`） | `{ path, bytes, entries, crashLogs, failedTasks }`：脱敏后的诊断包归档摘要（绝不包含插件会话数据、原始数据库、凭据或令牌） |
| `workspace.capabilities` | | `{ hasVideo, hasPlaces, hasSearch, showSectionSwitcher }`：顶层功能区能力汇总（主导航分段切换器由主程序常驻呈现，`showSectionSwitcher` 恒为 `true`） |
| `paste.inspect` | `text`，`pluginId?` | 统一粘贴解析结果（`kind` 为 `"plain"` \| `"drm"` \| `"ambiguous"` \| `"direct-download"` \| `"download-batch"` \| `"open-container"` \| `"legacy-plugin"`；容器结果附带首层预览数据；下载项中的敏感鉴权头会剥离并附 `hasSensitiveHeaders` 标记） |
| `places.sidebar` | | `{ pinned, accounts, recent }`：位置左栏三组状态（常用、按插件多账号分行展开的账户、7 天自动清理的最近打开） |
| `places.pin` | `pluginId`，`accountId?`，`targetKind`（`"storage"` \| `"generic"`），`root?`，`pathOrTarget`，`title`，`subtitle?`，`iconKind?` | `{ place }`：新增或更新一条「常用」固定位置 |
| `places.unpin` | `id` | 取消固定指定编号的「常用」位置 |
| `places.recordRecent` | `pluginId`，`targetKind`，`root?`，`pathOrTarget`，`title`，`subtitle?`，`iconKind?` | `{ place }`：记录非账户「最近打开」（重复打开刷新时间戳，自动清理超过 7 天的条目） |
| `places.pinRecent` | `id` | `{ place }`：将指定「最近打开」条目一键固定至「常用」 |
| `places.storageRoots` | `pluginId`，`accountId?` | `{ roots }`：调用协议第 3 版 `storage.roots` |
| `places.storageList` | `pluginId`，`accountId?`，`root`，`path`，`cursor?` | `{ entries, next }`：调用协议第 3 版 `storage.list` |
| `places.storageResolve` | `pluginId`，`accountId?`，`root`，`path` | `{ url, headers, hasSensitiveHeaders }`：调用协议第 3 版 `storage.resolve`（已剥离敏感鉴权头，仅保留非敏感头与是否含敏感头标记） |
| `places.genericList` | `pluginId`，`accountId?`，`target`，`tab?`，`filters?`，`sort?`，`cursor?` | `{ page }`：调用协议第 3 版 `generic.list`（下载条目中的敏感鉴权头已剥离并附 `hasSensitiveHeaders`） |
| `places.genericSearch` | `pluginId`，`accountId?`，`q`，`filters?`，`cursor?` | `{ page }`：调用协议第 3 版 `generic.search`（下载条目中的敏感鉴权头已剥离并附 `hasSensitiveHeaders`） |
| `places.bulkPrepare` | `source`（`kind`: `"storage-folder"` \| `"generic-target"` \| `"generic-search"` 及对应定位参数） | `{ plan }`：阶段一游标统计结果（`planId`、`sourceTitle`、`fileCount`、`totalBytes`、`hasUnknownSizes`、`truncatedByLimit`），确认前不写任务库 |
| `places.bulkConfirm` | `planId`，`folder?` | `{ planId, taskIds, enqueuedCount, cancelled }`：阶段二确认后按批保留子目录层级入队 |
| `places.bulkCancel` | `planId` | `{ cancelled }`：取消统计中或待确认的整文件夹/筛选结果下载计划 |
| `toolbox.probe` | `path`（本地常规媒体文件绝对路径） | `{ probe }`：离线探测容器、时长、章节、封面、全局元数据与全部音视频/软字幕轨道明细 |
| `toolbox.keyframe` | `path`，`startMs`（毫秒） | `{ align }`：离线扫描并对齐不晚于 `startMs` 的最近关键帧时刻（`alignedUs`） |
| `toolbox.check` | `request`（`RemuxRequest`） | `{ report }`：容器与编码兼容性预检报告（含不兼容原因、字幕转换提示与推荐容器） |
| `toolbox.start` | `request`（`kind: "remux" \| "extract-audio" \| "concat"` 及参数） | `{ job }`：在后台离线启动无损处理作业（零网络流量、不占下载并发名额、永不覆盖原文件） |
| `toolbox.cancel` | `id` | `{ cancelled }`：取消进行中的无损工具箱作业并自动删除临时文件 |
| `toolbox.get` | `id` | `{ job }`：查询指定离线无损工具箱作业快照（不存在时为 `null`） |
| `toolbox.list` | | `{ jobs }`：列出当前会话内的离线无损工具箱作业列表 |
| `liveReservation.create` | `request`（`NewLiveReservation`） | `{ reservation }`：新建直播预约（等待开播监测、自动开录、定时分段与完成后处理预设绑定） |
| `liveReservation.probeNow` | `id` | `{ reservation }`：立即对等待中、轮询中或已失败的直播预约发起一次开播探测（检测到开播立即自动建单开录） |
| `liveReservation.cancel` | `id` | `{ reservation }`：取消直播预约并停止关联探活/正在录制的分段任务 |
| `liveReservation.remove` | `id` | `{ removed }`：移除指定直播预约记录 |
| `liveReservation.get` | `id` | `{ reservation }`：查询指定直播预约快照 |
| `liveReservation.list` | | `{ reservations }`：列出直播预约列表 |
| `postprocess.presets` | | `{ presets, catalog }`：列出已保存的全部流水线预设及动态聚合的内置无损、硬件编码与已装 `provides.postprocess` 插件步骤目录 |
| `postprocess.savePreset` | `preset`（`{ id?, name, autoTrigger, steps }`） | `{ preset }`：新建或更新统一流水线预设并同步自动触发规则 |
| `postprocess.deletePreset` | `id` | `{ deleted }`：删除指定流水线预设 |
| `postprocess.enqueue` | `taskId?` \| `sourcePath?`，`presetId?` \| `steps?`，`presetName?`，`outputDir?`，`conflict?` | `{ job }`：对已完成下载任务或受控本地媒体文件提交多步流水线至独立后台处理队列（不占下载名额、原文件只读保留） |
| `postprocess.cancel` | `id` | `{ cancelled }`：取消排队或运行中的流水线作业（不影响原文件） |
| `postprocess.retry` | `id` | `{ job }`：对已失败/已取消的流水线作业从本地原文件零流量重试 |
| `postprocess.remove` | `id` | `{ removed }`：删除已结束的流水线作业记录 |
| `postprocess.get` | `id` | `{ job }`：查询指定多步流水线作业快照 |
| `postprocess.list` | | `{ jobs }`：列出所有多步流水线作业 |
| `postprocess.clearFinished` | | `{ cleared }`：清除全部已结束的多步流水线作业记录 |
| `app.info` | | `{ protocol, version, pid, managedBy }`（`managedBy` 为 `.solen-managed-by` 标识或 `null`） |
| `app.quit` | `force?` | `{ quitting }`；没有退出时另有 `reason` |
| `app.diskAccessGuide` | `action?`（`status` \| `open` \| `close` \| `recheck` \| `switch-to-login` \| `relaunch`），`taskId?`，`openSystemSettings?` | `{ supported, open, taskId, needsRelaunch, deniedReason, draggableAppPath, openedSystemSettings, windowNumber }` |
| `app.navigate` | `section?`（`"download"` \| `"browse"` \| `"places"`），`pluginId?`，`accountId?`，`cmdkOpen?`，`cmdkQuery?`，`pluginsOpen?`，`placesCategory?`，`toolboxOpen?`，`toolboxPath?`，`taskId?`，`liveReservationId?`，`home?`，`popover?`（`"none"` \| `"home-download"` \| `"standby-postprocess"` \| `"live-reservation"` \| `"live-poll-interval"` \| `"live-segment"` \| `"live-postprocess"` \| `"live-window"` \| `"done-media-process"` \| `"kind-filter"` \| `"global-speed"`），`clipOpen?`，`clipStart?`，`clipEnd?`，`appendSubtitlesOpen?`，`width?`，`height?` | `{ supported, section, cmdkOpen, overlay }`：查询或切换主窗口当前功能区（`"browse"` 与 `"places"` 等价，不传 `pluginId` 时停在「浏览」平铺总览页，传 `pluginId` 时直达单插件专属页）、新建下载首页（含「立即下载 / 直播预约」同框双模切换）、`等待开播` 舞台、浮动下拉弹层、`⌘K` 统一浮层、插件管理覆层、媒体处理工作台、指定任务舞台（含裁切与补字幕面板状态）及视口尺寸 |

- `settings.get` 的 `language` 为 `system`（默认，跟随系统）、`zh-Hans`、`zh-Hant` 或 `en`，`effectiveLanguage` 为实际语言。用 `settings.set` 写入 `language`，省略时保留原值，其他值（包括 null）使整次请求失败。`webPreference`（`compatible` / `quality`）与 `maxHeight`（画质短边像素上限，`null` 为不限）同时作用于直链 HLS / DASH 与网页视频；设定 `maxHeight` 且未开启开始前确认时，自动选短边不高于上限的最优档，所有标明分辨率的候选均高于上限时自动回退选短边最小的最低档直接下载。
- `settings.get` / `settings.set` 同时包含队列、文件、剪贴板监听、后台通知、BT 与浏览器扩展设置：`maxConcurrent`（1–10，默认 3；越界报 `out-of-range`）、`downloadLimit`（全局下载限速，字节每秒或 `null`；超过 `i64::MAX` 报 `invalid-input`）、`categorize`（按类型分目录开关）、`categories`（`video` / `audio` / `archive` / `document` / `program` / `torrent` / `other` 各自的 `extensions` 与 `folder`）、`onDuplicate`（`auto-number` 或 `ask`）、`checksum`（`sha256`、`sha256-md5` 或 `off`）、`clipboardMonitor`（是否监听系统剪贴板可下载链接，默认 `false`）、`systemNotifications`（是否开启后台系统原生通知，默认 `true`）、`torrentPort`（BT 监听端口 1024–65535 或 `null` 随机；越界报 `out-of-range`，端口被占用报 `torrent` + `reason: "port-in-use"`）、`dhtBootstrapNodes`（自定义 DHT 引导节点字符串数组，空数组恢复内置多组引导节点）、`browser`（`{ autoTakeover, minSizeBytes, extensions, excludedSites }`）、`aria2Enabled`（是否开启本机 aria2 JSON-RPC 2.0 兼容层，默认 `false`）、`aria2Port`（兼容层监听端口，1024–65535，默认 `6800`；密钥仅存本机设置且不经 `settings.get` 透出）、`mcpEnabled`（是否开启默认关闭的分权本机 MCP Server，默认 `false`）、`mcpPort`（MCP 监听端口，1024–65535，默认 `27681`；独立 MCP Bearer 令牌绝不经 `settings.get` 透出）、`mcpAllowQuery` / `mcpAllowSearch` / `mcpAllowCreate`（三级独立分权开关，均默认 `false`）、`streamPlayer`（边下边播播放器偏好：`"builtin"` 内置播放器［默认］或 `"external"` 本机外部播放器）、`requiredAudioLanguages`（必选音轨语言 BCP 47 标签数组，缺失时停在选轨界面提示而不静默替换）与 `requiredSubtitleLanguages`（必选字幕语言 BCP 47 标签数组）。
- 任务的 `status.kind` 除已有取值外新增 `queued`（排队中）；任务对象包含 `expired`（是否因下载地址过期或上游返回网页而停在待换源恢复态）、`sourceBrowser`（来源浏览器 `chrome` / `edge` / `firefox` 或 `null`）、`queuePos`（队列顺序值）、`speedLimit`（单任务限速，字节每秒或 `null`）、`checksums`（`{ sha256, md5 }`，未算完或未开启时各键为 `null`）、`expectedChecksum`（期望校验值或 `null`）、`overwrite`（是否覆盖已有输出）与 `renamedFrom`（自动编号避开重名时的原文件名或 `null`）、`pluginAccount`（绑定的插件账号编号或 `null`）、`webSavedBytes`（网页任务低频持久化已下字节数）及 `batchId`（所属批次编号或 `null`）。`tasks.list` 与 `tasks.get` 返回的任务快照另含 `unconfirmedSource`（换源核对未通过时的 `{ reasons: [{ code, text }], downloadedBytes, suggestedSaveAs }` 或 `null`）与 `replaceablePlugin`（可重新解析该任务的插件 `{ id, name, name_i18n }` 或 `null`）。
- 任务的 `proxy` 可指定 `inherit`（跟随应用，默认）、`direct`、`system` 或完整代理 URL。粘贴时指定，从首次识别起生效。`tasks.setProxy` 只修改该任务，下次开始时生效。选片时若全部探测失败，修改代理会重新探测。任务失败后用 `tasks.act` 的 `resume` 重试。任务快照和事件将代理 URL 表示为 `custom`，不返回地址与口令。共享进程的常驻插件仅支持跟随应用。
- `tasks.paste` 与 `batches.paste` 的 `text` 每行一条链接（可混合单行 cURL 命令），一次最多 2000 行。`folder` 为绝对路径，不写时为设置里的保存目录（并遵循按类型分目录设置）。`tasks.paste` 逐行新建单任务。
- `batches.paste` 和 `batches.importPaths` 默认在有效项达到 2 条时先预览。传入 `"previewMixed": true` 时与桌面端一致，至少有 2 项输入就先预览，无效项显示为「无法下载」，不参与下载。空行忽略，整段粘贴的一条多行 cURL 算 1 项。仅有 1 项输入时仍走单任务流程。批次预览中的无效输入只保留原因和位置，`rawText`、`mergedLines` 中的 `#3` 表示原文第 3 行，`#2:3` 表示第 2 个文件的第 3 行。
- 批次对象 `batch` 包含 `id`、`title`、`source`（`kind: "paste" \| "text-file" \| "torrents" \| "plugin" \| "extension"`，其中 `plugin` 含 `pluginId`、`sourceName`、`accountId`［可为 `null`，仅为非敏感账号标识］，`extension` 含 `browser`、`pageTitle`、`pageUrl`）、`phase`（`"previewing"` 或 `"active"`）、`originalCount`、`mergedDuplicateCount`、`showsVideoPreferences`、`previewFirstFileName`、`createdAt`、`startedAt`、`preferences` 与 `items`。插件 `browse` 返回的非空 `entries`（含单条与多条）均经 `source.kind == "plugin"` 进入批量预览确认，确认开始时仅对仍由同一插件认领的条目继承 `accountId`。每个条目 `items[]` 包含 `id`、`ordinal`、`title`、`rawText`、`mergedLines`、`mergedBasis`、`url`、`headers`、`checked`、`canCheck`、`mediaKind`（`"unknown" \| "file" \| "hls" \| "dash" \| "web-video" \| "web-page" \| "torrent" \| "cloud"`）、`probeState`（`state` 为 `"probing"`、`"ready"`、`"needs-attention"` 或 `"unusable"`）、`meta`（含 `exactSize`、`duration` 毫秒、`selectedVideoKey`、`hasVideo`、`contentId` 等 camelCase 字段）、`duplicate`（`kind` 为 `"none"`、`"existing-task"` 或 `"suspected"`）、`overrides`（`maxHeight` 为 `"inherit"`、`null` 或正整数，另有 `audioOnly`、`customName`）、`hasOverrides` 与 `taskId`（开始下载后指向对应的子任务编号）。找不到批次时与找不到任务共用错误码 `4`（`"not-found"`，`parameters` 携带 `batch`）。
- 答复只说明请求收下了，任务随后怎样以通知报来。
- `app.quit` 在有任务运行时不退出（`reason` 为 `busy`，`tasks` 为个数，`recording` 为其中有直播在录制）；`force` 为 `true` 时暂停它们再退出，下次打开后可以继续。`reason` 为 `asking` 时应用正在询问用户，由用户决定；为 `unsaved` 时有任务的状态未能保存。

`action`：`pause`、`resume`、`start-now`（排队中的任务绕过并发上限立即开始）、`move-to-front`（移到队列最前）、`reannounce`（刷新正在下载或做种的 BT 任务的节点，遵守 tracker `min_interval`）、`install-plugin`（定下的网页视频任务因插件未安装或损坏失败后，安装插件并重试）、`stop`（停止录制并写出）、`discard`（连同已下载的内容删除）、`forget`（只从列表移除，保留本地文件）、`delete-files`（已完成任务连同受管输出文件与关联外挂 `.srt` 字幕一起删除）、`seed`、`stop-seeding`、`write-recorded`、`switch-to-hls`、`switch-to-matroska`（HLS/DASH 或网页视频无损改存为 MKV/MKA，保留任务目录零网络重下）、`request-extension-cookies`（向已连接浏览器扩展请求当前任务站点的普通窗口授权 Cookie）、`offload`（把磁力链接交给 PikPak）、`open-page`（到应用的网页中登录）。`switch-to-hls` 与 `switch-to-matroska` 只改输出，再用 `resume`（直播用 `write-recorded`）继续。

`open-page` 用于因网站要求登录而失败（`status.reason` 为 `web-login`）的网页视频任务：应用打开网页显示给用户，任务的 `status` 不变，网页排队与打开由 `task.stage` 报来；用户登录后用 `tasks.choose` 回答 `{ kind: "logged-in" }`，任务带上网页中的 Cookie 继续，回答 `{ kind: "skip-login" }` 或用 `pause` 则关闭网页、任务不变。网页关闭时 `task.stage` 为 `null`。

### 选择

任务的 `status` 为 `{ "kind": "waiting" }` 时停下等选择（`open-page` 打开的登录网页除外，见上），可选项在 `stage.offer`，用 `tasks.choose` 回答：

| `offer.kind` | `answer` |
|---|---|
| `quality`、`confirm`（有 `hls`） | `{ kind: "hls", variant?, audio?, audios?, subtitle?, subtitles?, subtitleDelivery?: "embed" \| "srt" \| "both", output?: "mp4" \| "mkv" \| "hls" \| "both", audioOnly?, clipStartMs?, clipEndMs?, liveStart?: "live-edge" \| "window-start" \| "from-end", liveFromEndSecs?, liveMaxDurationSecs?, folder?, name? }` |
| `confirm`（有 `flvLive`） | `{ kind: "flv-live", container?: "mp4" \| "mkv", maxDurationSecs?, folder?, name? }` |
| `web-quality` | `{ kind: "web", choice, container?: "original" \| "mp4" \| "mkv", folder?, name? }`：`choices` 的下标 |
| `files`、`confirm`（有 `torrent`） | `{ kind: "files", wanted: [index, …], folder?, name? }` |
| `confirm`（有 `file`） | `{ kind: "file", folder?, name? }`；配对合并流另支持 `{ kind: "paired", container?: "mp4" \| "mkv", folder?, name? }` |
| `streams` | `{ kind: "stream", index }`、`{ kind: "open-page" }` 或 `{ kind: "find-plugin" }` |
| `browsing` | `{ kind: "found" }` |
| `components` | `{ kind: "install" }`，或 `{ kind: "skip-install" }`：不安装，已有候选时返回选片，否则在应用的网页中找视频流 |
| `page`（`for` 为 `page-login`） | 用户在应用的网页中登录后 `{ kind: "logged-in" }`，或 `{ kind: "skip-login" }`。已有视频候选时跳过登录会返回选片，否则任务失败 |
| `page`（其余） | 在应用的网页中操作，不用回答 |
| `duplicate` | `{ kind: "duplicate", mode: "auto-number" \| "overwrite" \| "rename", name? }`（`offer` 含 `folder`、`name`、`suggested`、`canOverwrite`；`mode: "rename"` 时 `name` 必填） |
| `account-required` | 在桌面应用的插件原生登录界面完成授权，不经 `tasks.choose` 提交认证输入（`offer` 仅含非敏感插件与等待目标摘要 `{ plugin, name, name_i18n, version, reason, target, message, notice }`，不广播 `login` 交互视图或二维码原文） |

选片时 tracks 标明实测的 video（宽高或 null）、audio（是否含音轨）、duration（毫秒，可空）和 single（单轨）。无法识别时 tracks 为 null。previous 标记上次选择，pairedAudio 为播放器明确关联的默认音轨下标。stream 使用该默认值。用 `{ kind: "tracks", index, audio? }` 指定独立音轨，省略 audio 时只保存所选条目。合并确认以 file.paired 标明。

每个视频候选包含 `source`（`browser`、`page`、`plugin`）、`plugin`（插件编号或 null）、`url`（仅源站和路径）、`label`（标题或画质线索）和 `kind`。详情位于同名字段 `hls`、`file`（url、name、length、acceptsRanges、contentType）或 `web`（title、choices、preferred）。探测失败时 kind 为 null，reason 为 unavailable，不能选用。

`find-plugin` 查询来源页的插件，安装与登录仍需单独回答。`web-quality` 也可回答 `open-page`。补充来源时 `found` 将结果追加到原任务，按列表下标明确选用。在浏览、账号授权、画质或下载确认阶段有原候选时可回答 `back-to-streams`。普通窗口交接的待选任务重启后重新探测勾选的视频。私密窗口的候选仅在本次运行中有效，重启后返回不可选项，`reason` 为 `private-expired`。

`variant`、`audio` 与 `subtitle` 为可选项里的 `index`，不写时取按偏好选中的变体（`selectedVariant`）、默认音轨与不下载字幕；`subtitleDelivery` 控制单条基础字幕输出方式（`embed` 内封、`srt` 外挂 `.srt`、`both` 两者，仅本地 HLS 不支持外挂 `.srt`）；`audioOnly` 为 `true` 时无损提取原音轨为 `.m4a` 或 `.mka`（不能与 `hls` / `both` 同用，`output` 可省略）。指定的音轨与字幕须属于所选画质的对应组。画质的 `frameRate` 以千分之一帧每秒计，音轨的 `bandwidth` 以 bit/s 计，均可为空。`alternate` 为同一音轨的较低码率版本，`separate` 表示有独立的媒体播放列表。`web-quality` 另有 `preferred` 为推荐下标，每档另有 `width`、`allowedContainers` 与 `mp4IncompatibleReason`。`task` 另有 `audioOnly` 表示该播放列表任务是否只要音频，`result.media` 记录实际产出的封装格式、视频/音频/字幕轨道状态、未保留项与关联外挂字幕路径。

文件、播放列表、网页和种子任务可在确认时用 `folder` 指定本次保存的绝对目录，省略时沿用添加任务时的目录与分目录设置。`name` 是文件主名或多文件种子的根目录名，最长 200 字节，不能包含路径。输出扩展名由来源和所选格式决定，也可在名称中带上相同的后缀。重名仍按设置处理。例如 `{"kind":"file","name":"讲义","folder":"/tmp/course"}` 会将 PDF 保存为 `/tmp/course/讲义.pdf`。

桌面应用（`Store::open_for_desktop`）首次建库默认开启无歧义自动开始（`confirmBeforeStart: false`、默认画质上限 `1080`、重名策略 `ask`），升级保留已有设置；库入口 `Store::open` 维持 `confirmBeforeStart: true`。客户端可通过 `settings.set` 随时切换 `confirmBeforeStart`。单档播放列表有多个独立音轨时也会停在 `quality`。

## 通知

| 通知 | 内容 |
|---|---|
| `task.added`、`task.changed` | `task`（没有 `stage` 与 `actions`） |
| `task.stage` | `id`，`stage`：准备到哪一步，或可选项；`null` 为可选项已失效，用 `resume` 重新准备（`open-page` 打开的网页关闭时也是 `null`，任务照 `status`） |
| `task.progress` | `id`，`progress`：没发出的只留最新一条；完成后校验进度为 `{ kind: "checksum", done, total }`（`done: 0, total: 0` 表示清除校验进度） |
| `task.ended` | `id`，`status`，`leftovers`（未能删除的内容），`unsaved`（状态未能保存的原因） |
| `task.sourceReplaced` | `id`：换源身份核对一致，已切换为新来源继续下载 |
| `task.sourceUnconfirmed` | `id`，`unconfirmedSource`：换源身份核对未通过的差异详情，清除未确认状态时为 `null` |
| `task.removed` | `id` |
| `settings.changed` | 用 `settings.get` 取新的 |
| `plugin.changed` | `id`：插件的状态、设置或记录变了，用 `plugins.list` 取新的 |
| `plugin.reposChanged` | 插件仓库列表发生了增删，用 `plugins.repos` / `plugins.indexes` 取新的 |
| `browser.changed` | 浏览器扩展注册状态、最近连接状态或会话内存站点 Cookie 变了，用 `browser.status` 取新的 |
| `toolbox.changed` | `{ job }`：离线无损工具箱作业进度或终态（完成/失败/取消）更新 |
| `transcode.changed` | `{ job }`：独立后台有损转码队列作业进度、编码器选择或终态更新 |
| `transcode.configChanged` | `{ config }`：后台有损转码引擎策略、自定义 FFmpeg 或并发/磁盘预留配置更新 |
| `liveReservation.changed` | `{ reservation }`：直播预约状态（等待开播/探活中/录制中/完成/失败/取消）或分段任务列表更新 |
| `liveReservation.probing` | `{ id, probing }`：直播预约在途开播探测状态切换（`true` 开始探活，`false` 探活结束） |
| `liveReservation.removed` | `{ id }`：直播预约记录已被移除 |
| `postprocess.changed` | `{ job }`：独立后台多步媒体后处理流水线作业步骤进度或终态更新 |
| `postprocess.presetsChanged` | `{}`：统一流水线预设列表或自动触发规则变更，用 `postprocess.presets` 取最新列表 |
| `browser.extensionCookies` | `id`、`status`（`requested` \| `awaiting-approval` \| `applied` \| `empty` \| `denied`）、`site` 等：任务通过扩展按站点授权获取普通窗口 Cookie 的进展 |
| `batch.added`、`batch.changed` | `batch`：批次创建、后台探测更新、偏好变更或开始下载后的完整批次对象 |
| `schedule.changed` | `{}`：分时段规则生效边界切换或直播占满总限速提示状态变化，用 `schedule.status` 取最新状态 |
| `schedule.afterQueueChanged` | `afterQueue`：全部完成后睡眠/关机动作、倒计时剩余秒数或被拦截原因（存在失败/待确认/直播/校验时自动取消）变化 |
| `schedule.afterQueueTriggered` | `action`（`"sleep"` \| `"shutdown"`）：倒计时归零且复核安全门禁通过时发出 |
| `batch.removed` | `id`：批次被放弃或其全部子任务均已移除 |
| `notice` | `task`（可为 `null`），`text`：要用户知道的事 |

HLS 进度中的 `segments` 与 `bytes` 只合计视频和音频。`tracks` 按轨号列出各轨的种类、分片数、字节数和直播字幕是否中断（`unrecordedTail`）。`refreshErrors` 按轨号列出直播清单最近一次刷新的错误，刷新成功后清空。录制内容无法按当前格式合并时，`mergeUnsupported` 给出原因，录制仍会继续。HTTP-FLV 直播任务通过 `kind: "flv-live"` 报告实时阶段（`connecting` / `recording` / `reconnecting` / `finalizing`）、累计时长、字节、当前分段号、已封尾分段数、重连次数与断流原因；任务快照同时暴露 `live`、`liveOptions`（`start`、`fromEndSecs`、`maxDurationSecs`）、`flvSegments`（已安全封尾的分段列表）以及 `result.media.live_tails`（分轨字幕中断明细：`session`、`track`、`at_ms`、`cause`）与 `result.media.live_segments`（最终全部分段输出列表）。

同一任务或同一批次的通知按发生的先后到。`tasks.list`、`tasks.get`、`batches.list` 与 `batches.get` 的结果恰好包含此前已收到的通知，之后的通知都发生在它之后。

## 本地化

插件的 `name`、`description`、设置项 `title`、选项 `label`、禁用原因 `reason` 和版本摘要 `summary` 可附带同名的 `_i18n` 对象。按 `effectiveLanguage` 取值，缺少对应键时使用原字段。隔离方式见 `isolation.isolated` 与 `isolation.detail`：已隔离时给出 `backend`（`macOS Seatbelt`、`Linux Landlock ABI v<N>`、`Windows Restricted Token + Job Object`）；未隔离时给出 `reason`（`browser-cookies`、`missing-symbol`、`missing-helper`、`kernel-unsupported`、`kernel-disabled`、`token-unavailable`、`filesystem-lacks-acls`、`unsupported-platform`）及相关的 `symbol`、`path`。

## 错误

客户端使用 `error.message` 和 `error.data.parameters` 对象生成提示。参数按错误类型包含任务编号 `task`、插件编号 `plugin`、未确认权限 `missing`、路径 `path` 或超时秒数 `seconds` 等。文件操作和超时的 `action` 为语言无关的标识（例如 `read`、`set-permissions`、`check-folder`）。仓库输入错误给出 `reason: "repository"` 和 `cause`，内置网页数量或同时下载数（`maxConcurrent`）越界给出 `reason: "out-of-range"`、`field`、`value`、`min` 和 `max`。粘贴超过行数上限时，`invalid-input` 携带 `{"reason":"too-many-lines","count":2001,"limit":2000}`。cURL 与专用链接解析失败时，`reason` 为 `invalid-curl` 或 `invalid-link`，`cause` 区分具体原因，例如 `{"reason":"invalid-curl","cause":"missing-value","option":"-H"}`。任务失败时 `status.reason` 保持原有写法，`status.parameters.status` 为 HTTP 状态码（如有），浏览器 Cookie 读取失败时 `status.parameters.cause` 给出插件报告的细类（旧记录可能没有），`status.retryHelps` 表示处理故障后重试是否可能成功。诊断原文不参与程序判断。

`error.code` 与 `error.message`（固定的英文名）供程序判断，`error.data.text` 为说明，`error.data.task` 为有关的任务。信封与参数的错误用 JSON-RPC 的标准码，没通过鉴权为 -32001，连接数已满为 -32002，应用的错误从 1 起，见 [`src/rpc.rs`](src/rpc.rs)。

## 本机 aria2 JSON-RPC 2.0 兼容层

为方便既有下载脚本、CLI 工具与第三方浏览器扩展迁移，Solen 额外提供默认关闭的本机 `aria2` JSON-RPC 2.0 兼容服务。在「设置 → 外部控制」中开启后，仅绑定 `127.0.0.1:<port>`（默认 `6800`），接受 `POST /jsonrpc` 请求（拒绝带非本机 `Origin` 的浏览器跨域调用，且强制校验 `token:<secret>`，缺省或错误一律返回 `Unauthorized`）。

支持的方法：

- `aria2.addUri`：添加 `http://`、`https://` 或 `magnet:` 任务（拒绝 `file://` 等非安全协议；`dir` 必须为存在的绝对目录，`out` 仅允许单级安全文件名，严禁路径分隔符与 `..` 穿越；可透传 `header`、`referer`、`user-agent`、`all-proxy`、`max-download-limit`、`pause`）。
- `aria2.addTorrent`：添加 Base64 编码的 `.torrent` 种子任务（同样校验 `dir` / `pause` / `max-download-limit`）。
- `aria2.tellActive` / `aria2.tellWaiting` / `aria2.tellStopped` / `aria2.tellStatus`：查询活跃、排队/暂停、已完成/失败任务及单任务详情（`gid` 为 16 位十六进制无符号任务编号）。
- `aria2.pause` / `aria2.forcePause` / `aria2.unpause` / `aria2.remove` / `aria2.forceRemove` / `aria2.removeDownloadResult`：暂停、继续、移除任务或记录。
- `aria2.getVersion`：返回版本信息与已启用特性列表。
- `system.multicall`：批量执行多条兼容方法（每条子调用均独立执行 `token:<secret>` 鉴权，并支持嵌套批量调用拦截与单请求上限限制）。

## 本机分权 MCP Server（Model Context Protocol）

Solen 另提供默认关闭、按最小权限拆分、严格仅绑定 `127.0.0.1:<port>`（默认 `27681`）的本机 MCP（JSON-RPC 2.0）服务端，支持两种本机接入通道：

1. **Streamable HTTP（`POST /mcp`）**：必须携带独立高熵 MCP Bearer 令牌（`Authorization: Bearer <mcp_token>`，绝不复用主控制协议令牌）；严格校验 `Host` 与 `Origin` 为本机回环地址以防御 DNS Rebinding 与跨站网页窃权。开启期间连接信息原子写入应用数据目录下的 `mcp.json`（`0o600` + 当前用户 ACL），关闭时自动删除。
2. **标准输入输出桥接（`solen --mcp-stdio`）**：桌面可执行文件内置的轻量桥接入口，逐行读取 `stdin` JSON-RPC 2.0 请求并读取本机 `mcp.json` 转发至运行中的桌面宿主，适用于 Claude Desktop / Cursor / Antigravity 直接配置（完整指南见仓库根目录 `skills/solen/SKILL.md`）。

支持标准 MCP 方法 `initialize`、`notifications/initialized`、`ping`、`tools/list`、`tools/call`，并受三项独立开关实时门控：

- `mcpAllowQuery`：`solen_summary`、`solen_list_tasks`、`solen_get_task`（返回数据全程经 `redact` 剥离 Cookie、`Authorization`、Token 与签名参数）。
- `mcpAllowSearch`：`solen_search`、`solen_list`、`solen_detail`、`solen_resolve_url`（强制排除所有标记 `adult` 的插件或实例，聚合搜索单源超时不阻塞）。
- `mcpAllowCreate`：`solen_create_download`（支持 `idempotency_key` 与同归一化 URL 在途查重，客户端超时重试时直接返回原 `taskId` 防重复建单重下）。
- **高危越权硬拒绝**：删除本地文件、安装/卸载/升级插件、修改安全设置、读取或授予插件账号凭据等操作绝不经 MCP 自动执行，任何越权请求一律返回 JSON-RPC `-32003`。
