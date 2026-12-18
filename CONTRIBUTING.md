# 参与开发

## 反馈问题

[提交故障或文档问题](https://github.com/solen-app/solen/issues/new/choose)前，请先[搜索已打开和已关闭的问题](https://github.com/solen-app/solen/issues?q=is%3Aissue)。同一现象可在原帖补充版本、复现步骤和不同的结果。每个独立问题单独提交，中英文均可。

- 使用方法到[问答区](https://github.com/solen-app/solen/discussions/categories/q-a)，功能建议到[想法区](https://github.com/solen-app/solen/discussions/categories/ideas)。确定要实现后可开 Issue 跟踪并关联原讨论。
- 仅一个默认仓库插件出错时，到[插件仓库](https://github.com/solen-app/plugins/issues/new)附上插件名称、版本和失败步骤。多个插件都无法安装或应用本身异常时，在主仓反馈。
- 安全漏洞请[私密报告](SECURITY.md)。公开反馈前请检查截图和诊断内容，移除账号、个人路径、私有链接、Cookie、授权头和令牌。无需上传完整日志或诊断包。

## 维护者处理流程

按报告者使用的语言回复。先确认受影响的操作和范围，优先处理数据丢失、无法启动、无法下载等阻断问题。有安全风险时请对方转到私密渠道，不在公开回复中复述敏感内容。

| 进展 | 处理方式 |
|---|---|
| 收到报告 | 核对 `bug`、`documentation` 等分类，搜索重复问题。先用现有材料复现，有安全的临时办法就给出具体操作。 |
| 还缺关键信息 | 加 `needs-info`，一次只问能区分原因的问题。收到补充或自行复现后移除。不要要求对方重新填表。 |
| 已复现 | 加 `confirmed`，记录版本、系统、最少步骤和验证结果。区分已复现的现象与对报告者环境的推测。 |
| 修复合入 `dev` | 用 `pending-release` 替换 `confirmed`，关联修复 PR，说明尚未发布。提交和 PR 用 `Refs #编号`，避免发版前自动关闭。 |
| 修复已可用 | 核对公开版本和下载入口，回复版本链接与复测步骤，移除进度标签，按已完成关闭。文档问题在更正上线后贴出链接即可关闭。复测仍失败时继续排查，必要时重新打开。 |

重复报告先解释重合之处并链接原帖，再标记 `duplicate` 并按重复关闭。决定不采纳时说明原因和可行替代办法，按不计划处理关闭。仅凭一次未复现或一段时间无人回复，无法判断问题已解决。

### 回复示例

按实际情况改写，将方括号内的内容替换为可点击的 PR 或发布链接。

**需要补充信息**

> 谢谢截图。能否在这个文件夹里手动新建一个文件？如果可以，请在当前任务点「更改 · 仅本次」，选一个新建的文件夹，告诉我们提示是否还在。无需提供完整路径或下载链接。

**已合入，等待发布**

> 我们在 Windows 11 上复现了这个问题。修复已通过 [PR 编号] 合入开发分支，当前安装包还不包含它。发布后会在这里补上下载链接。

**已发布**

> 感谢帮忙定位！[版本号] 已包含修复。升级后请选回原文件夹，确认能否点击「开始下载」。如果仍然无法开始下载，请在这里补充新提示和系统版本。

## 环境

- Rust：版本与组件由 `rust-toolchain.toml` 固定。
- [uv](https://docs.astral.sh/uv/)：版本见 `pyproject.toml` 的 `required-version`，运行仓库里的 Python 脚本（第三方声明、图标、运行时、发版）。
- Linux：WebKitGTK 4.1、GTK 3、xkbcommon 与 fontconfig 的开发包，包名见 `.github/workflows/check.yml`。
- 编译 libtorrent 与 OpenSSL：CMake、Ninja、Perl。
- Windows：带 VC 工具的 Visual Studio 与 MSYS2（编译 libtorrent 用），OpenSSL 的配置要 Windows 原生的
  Perl（Strawberry Perl），做法见 `.github/actions/msvc-env` 与 `.github/workflows/check.yml`。
- `make check` 另要 cargo-deny 与 cargo-llvm-cov，`make fuzz` 另要 cargo-fuzz，`make package` 在 macOS / Linux 上另要 cargo-packager、在 Windows 上另要 Inno Setup 7.1+；版本分别见 `check.yml` 与 `desktop.yml`。

下载核心来自 crates.io，版本由 `Cargo.lock` 固定。macOS arm64、Windows x64 MSVC 和 Linux x64 / arm64 glibc
构建时，`hs-m3u8-ffmpeg-sys` 从 GitHub Release 下载 FFmpeg 静态库并校验 SHA-256，使用随包提供的绑定。

- 默认缓存位于用户缓存目录的 `hs-m3u8-ffmpeg` 下，可用 `HS_M3U8_FFMPEG_CACHE_DIR` 指定绝对路径。
- 支持 `HTTPS_PROXY`、`ALL_PROXY` 等代理变量。`HS_M3U8_FFMPEG_MIRROR` 可替换下载地址的
  `https://github.com/x-haose/hs-m3u8/releases/download` 前缀，镜像须保留标签、文件名和原始内容。
- 离线构建前先备齐下面两项依赖并联网运行一次 `cargo build --locked -p solen`。离线时设
  `CARGO_NET_OFFLINE=true` 后运行同一命令。单独传 `--offline` 无法约束构建脚本，环境变量会让缓存缺失或损坏时直接报错。
- 自行编译时按 [第三方声明](apps/desktop/LICENSES/NOTICE.txt) 中的版本与参数构建，设置 `FFMPEG_DIR` 指向
  含 `lib` 和 `include` 的安装目录。库版本必须与绑定一致。

BT 引擎（`crates/torrent`）用的 libtorrent、OpenSSL 静态库与 Boost 的头文件由 `third_party/libtorrent/build.sh` 编译，装到
`third_party/libtorrent/dist`（十几分钟）。第一次与改了这个脚本之后运行 `make libtorrent`，构建前会核对脚本版本。

网页视频要的 Python（python-build-standalone）与 QuickJS-NG 由 `scripts/runtime.py` 下载、核对、裁剪后放到
`third_party/runtime/dist`，桌面应用构建时编进程序。第一次与改了这个脚本之后运行 `make runtime`，构建前会核对脚本版本。

## 检查

```sh
make check
```

| 目标 | 内容 |
|---|---|
| `rs_fmt` | `cargo fmt --check` |
| `rs_lint` | 依赖方向（`scripts/check_deps.sh`）、不许用属性或注释压掉检查（`scripts/check_no_suppression.sh`）、cargo-deny（安全公告、许可证、来源）、随安装包分发的第三方声明是否最新 |
| `rs_clippy` | 全部目标，告警即失败 |
| `rs_doc` | 文档注释里的链接都能解析，告警即失败 |
| `rs_test` | 全部测试 |
| `rs_cov` | `crates/app`（任务存储与生命周期）、`crates/cloud`（网盘接口）与 `crates/plugin`（插件协议、安装与进程）行覆盖各不低于 80% |
| `py_check`、`py_test` | 仓库里 Python 脚本的格式、ruff、mypy、basedpyright 与测试 |

`make fuzz` 模糊测试控制协议的请求与粘贴的文字，CI 在 Linux 上短跑。发版前另跑要联网的验收：`make acceptance` 直接
调业务层，`make acceptance_app` 起打包好的应用、经控制协议（`crates/control/README.md`）操作。

CI 在 macOS、Windows、Linux 上跑格式、clippy、文档与测试；与平台无关的几项只在 Linux 上跑。

依赖或 FFmpeg 版本变了之后运行 `make licenses` 重新生成 `apps/desktop/LICENSES`。

## 分支

- `dev` 是日常开发分支。从最新的 `dev` 拉分支，提 PR 回 `dev`。推送到 `dev` 与提交 PR 都会运行检查。
- `main`：发布线，只接受来自 `dev` 的 PR。分支保护要求走 PR、三个平台的检查都通过，管理员也不能直接推送。仓库只
  开了 merge commit 一种合并方式：`main` 与 `dev` 的历史保持一致，下一次从 `dev` 提 PR 时不会出现重复的提交。

提交信息写成 `<type>: <描述>`，type 为 `feat`、`fix`、`refactor`、`docs`、`test`、`chore`、`perf`、`ci`。
提交信息（含正文）里不要出现 `[skip ci]`、`[ci skip]`、`[no ci]`、`[skip actions]`、`[actions skip]`：GitHub 见到就不为
这次推送与 PR 跑工作流，PR 上没有检查、合并不了，推到 main 上的也不会发版。

## 发版

版本号只写在 `Cargo.toml` 的 `[workspace.package] version` 一处，形如 `X.Y.Z`；每个版本的说明写在 `CHANGELOG.md`。

1. 平时把面向使用者的变更写进 `CHANGELOG.md` 的 `## [Unreleased]`。
2. 发版时在 `dev` 上：把 `[Unreleased]` 下的内容移到新的一节 `## [X.Y.Z] - YYYY-MM-DD`（写给用户看，这一节原样成为
   GitHub Release 的描述）；改版本号并运行 `cargo update --workspace` 让 `Cargo.lock` 跟上（打包用 `--locked` 构建）；
   提交 `chore: 发版 vX.Y.Z`。版本号改了而更新日志里没有这一节时，检查里的测试就会失败。
3. 从 `dev` 向 `main` 提 PR，标题写 `release: vX.Y.Z <一句话概括>`。检查通过后合并。
4. `main` 收到推送后 `.github/workflows/release.yml` 接手：
   - 这个版本号已被 `main` 上后来的推送改掉（含重跑一次旧的运行）时不发，免得发出旧版本并标成最新。
   - 核对版本号：`vX.Y.Z` 标签已有对应的公开 Release 时到此为止，不发版；标签在而没有公开的 Release 时失败，要人看。
   - 确认更新日志里有这个版本的一节，再由 `desktop.yml` 在三个平台上打安装包：`.dmg`（Apple 芯片）、`-setup.exe`
     （x64）、`.deb`（amd64）。
   - 全部成功后建 Release：先建草稿，用仓库的 Secret `MINISIGN_SECRET_KEY`（minisign 私钥文件的全文，私钥用
     `minisign -G -W` 生成、不带口令）给每个安装包
     签名并用 `apps/desktop/update.pub` 验一遍，再上传安装包、签名（`.minisig`）与 `SHA256SUMS`，最后公开；公开时
     GitHub 在这个提交上打 `vX.Y.Z` 标签。应用的自动更新按这些签名验安装包，私钥丢了已装的版本就验不了之后的更新。
5. 任一步失败时没有公开的 Release、也没有标签：
   - 外部原因（网络、GitHub 故障）：在 Actions 里对这次运行点「Re-run failed jobs」，上一次留下的草稿会先删掉。
   - 要改代码或更新日志：在 `dev` 上修好，再提一个 PR 合并。新的推送读到的版本号仍没有标签，照常发版，说明取自
     那次提交里的 `CHANGELOG.md`。

没改版本号的 PR 合并进 `main` 时，标签已在，不发版。

macOS 安装包在 `desktop.yml` 中由 Apple `Developer ID` 签名、公证并钉上票据（凭据经 `APPLE_*` Secrets 注入，见 `scripts/macos_sign.py`）；Windows 与 Linux 安装包暂未代码签名。所有平台的应用内更新均额外校验上面的 minisign 发布签名。

## 手动打包

想在发版之外拿到安装包：Actions → desktop → Run workflow，选分支后运行，安装包在这次运行的产物里。本机打包用
`make package`，产物在 `target/release`。
