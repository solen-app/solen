.PHONY: acceptance acceptance_app check fuzz libtorrent libtorrent_present player player_present icons installer_bg licenses package \
	rs_check rs_fmt rs_lint rs_clippy rs_doc rs_test rs_test_cov rs_cov py_env py_check py_test

# 仓库里 Python 脚本的开发环境：uv 把开发工具装进 .venv
export UV_PYTHON ?= 3.12

check: rs_check py_check py_test

# Rust 的全部检查；CI 按平台调用其中的子目标（Linux 单次插桩完成测试与 80% 覆盖率校验）
rs_check: rs_fmt rs_lint rs_clippy rs_doc rs_test_cov

rs_fmt:
	cargo fmt --all --check

# 与平台无关的检查：依赖方向、压制属性与注释、依赖的安全公告与许可证、随安装包分发的声明是否最新
rs_lint: py_env
	scripts/check_deps.sh
	scripts/check_no_suppression.sh
	@cargo deny --version >/dev/null 2>&1 || { echo "缺少 cargo-deny，版本见 .github/workflows/check.yml"; exit 1; }
	cargo deny --locked check
	uv run --no-sync python scripts/licenses.py --check

# 依赖或 FFmpeg 版本变了之后重新生成随安装包分发的声明（apps/desktop/LICENSES）
licenses: py_env
	uv run --no-sync python scripts/licenses.py

# 桌面应用各尺寸的图标，由 apps/desktop/assets/icon.svg 渲出（要 librsvg 的 rsvg-convert）；改了 icon.svg 后运行。
# PNG 的文件名为点数，二倍屏的带 @2x（macOS 的 icns 按此认尺寸：32、128、256、512 点各有一倍与二倍）。icon.ico 是
# Windows 的（嵌进程序与安装程序，见 apps/desktop/build.rs），由 ICO_SIDES 各尺寸拼成，中间的 PNG 留在 target/icons
ICON_POINTS := 32 128 256 512
ICO_SIDES := 16 20 24 32 40 48 64 128 256
icons: py_env
	mkdir -p apps/desktop/assets/icons target/icons
	for points in $(ICON_POINTS); do \
		rsvg-convert -w $$points -h $$points apps/desktop/assets/icon.svg -o apps/desktop/assets/icons/$$points.png || exit 1; \
		rsvg-convert -w $$((points * 2)) -h $$((points * 2)) apps/desktop/assets/icon.svg \
			-o apps/desktop/assets/icons/$$points@2x.png || exit 1; \
	done
	for side in $(ICO_SIDES); do \
		rsvg-convert -w $$side -h $$side apps/desktop/assets/icon.svg -o target/icons/$$side.png || exit 1; \
	done
	uv run --no-sync python scripts/ico.py apps/desktop/assets/icons/icon.ico $(ICO_SIDES:%=target/icons/%.png)

# Windows Inno Setup 安装程序的日蚀背景图（994×720），由 crates/scene 的着色器渲染；改了着色器或配色后运行。
installer_bg:
	cargo run -p solen-scene --example installer_bg -- packaging/windows/installer-bg.png

# 桌面应用的安装包：macOS 出 .app 与 .dmg、Linux 出 .deb（cargo-packager，配置见 apps/desktop/Cargo.toml）以及
# .rpm（scripts/linux_rpm.py）与 .flatpak（scripts/linux_flatpak.py）；Windows 由 Inno Setup 7 编译
# packaging/windows/solen.iss（scripts/windows_installer.py，支持 x64 与 arm64）。产物放在 target/release。各平台的
# 格式与 .github/workflows/desktop.yml 的矩阵一致：Linux 不打 AppImage（它带上打包机器的 WebKitGTK，在别的发行版上
# 网页起不来；跨发行版分发改由 Flatpak 承载）。
# macOS 上设了 SOLEN_SIGN_IDENTITY（签名身份）时签名、按 SOLEN_NOTARY_PROFILE（notarytool 存进钥匙串的凭据名）公证
# 并钉上票据，见 scripts/macos_sign.py：.app 在打 dmg 之前（packager 的 before-each-package-command），dmg 在打完之后
ifeq ($(OS),Windows_NT)
package: libtorrent_present runtime_present player_present py_env
	uv run --no-sync python -X utf8 scripts/windows_installer.py
else
ifeq ($(shell uname -s),Darwin)
PACKAGE_FORMATS := app,dmg
PACKAGE_SIGN := uv run --no-project --python 3.12 python -I scripts/macos_sign.py dmg target/release
PACKAGE_EXTRA :=
else
PACKAGE_FORMATS := deb
PACKAGE_SIGN :=
PACKAGE_EXTRA := uv run --no-sync python scripts/linux_rpm.py --skip-build && uv run --no-sync python scripts/linux_flatpak.py bundle --skip-build
endif
package: libtorrent_present runtime_present player_present py_env
	@cargo packager --version >/dev/null 2>&1 || { echo "缺少 cargo-packager，版本见 .github/workflows/desktop.yml"; exit 1; }
	cd apps/desktop && cargo packager --release --formats $(PACKAGE_FORMATS)
	$(PACKAGE_SIGN)
	$(PACKAGE_EXTRA)
endif

rs_clippy: libtorrent_present runtime_present
	cargo clippy --workspace --all-targets -- -D warnings

# 文档注释里的链接须都能解析（含私有项）：改名、删除后留下的断链在这里失败
rs_doc: libtorrent_present runtime_present
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items

# 有 cargo-nextest 时走并行进程隔离执行并补跑 doctest，本机未安装时自动回退 cargo test
rs_test: libtorrent_present runtime_present
	@if cargo nextest --version >/dev/null 2>&1; then \
		cargo nextest run --workspace && cargo test --workspace --doc; \
	else \
		cargo test --workspace; \
	fi

# 发版前的验收（crates/app/tests/acceptance.rs）：对真实网站、PyPI、BT 网络与 PikPak 跑，要联网；只填端口的代理一项要
# 环境变量 SOLEN_ACCEPT_PROXY_PORT（本机代理的端口），PikPak 一项要在浏览器里确认登录。逐个串行跑、打出过程；
# ONLY 为测试名里的一段时只跑匹配的（如 make acceptance ONLY=youtube）
acceptance: libtorrent_present runtime_present
	cargo test -p solen-app --test acceptance -- --ignored --test-threads=1 --nocapture $(ONLY)

# 发版前的验收（crates/control/tests/app.rs）：在空的主目录下起打包好的应用，经控制协议对真实网站跑，要联网、会打开窗口。
# 先 make package；Windows 上没有（应用数据目录隔离不了）
ifeq ($(shell uname -s),Darwin)
PACKAGED_APP := target/release/Solen.app/Contents/MacOS/solen
else
PACKAGED_APP := target/release/solen
endif
acceptance_app: libtorrent_present
	@test -x $(PACKAGED_APP) || { echo "缺少 $(PACKAGED_APP)，先运行 make package"; exit 1; }
	SOLEN_APP=$(abspath $(PACKAGED_APP)) cargo test -p solen-control --test app -- --ignored --test-threads=1 --nocapture

# 模糊测试外面来的输入（fuzz/targets），每个目标跑 FUZZ_SECONDS 秒；崩溃的输入留在 fuzz/artifacts。不加 sanitizer：
# 被测的是没有 unsafe 的 Rust，加了要用 nightly
FUZZ_SECONDS ?= 60
FUZZ_TARGETS := control intake curl special_link torrent
fuzz: libtorrent_present
	@cargo fuzz --version >/dev/null 2>&1 || { echo "缺少 cargo-fuzz，版本见 .github/workflows/check.yml"; exit 1; }
	host=$$(rustc -vV | sed -n 's/^host: //p') && test -n "$$host" && \
		for target in $(FUZZ_TARGETS); do \
			cargo fuzz run --target "$$host" -s none --features targets "$$target" -- -max_total_time=$(FUZZ_SECONDS) || exit 1; \
		done

# 单次全工作区插桩运行测试并按 crate 断言核心模块行覆盖率不低于 80%（doctest 由独立的 make rs_test 及 CI 的 macOS/Windows/Linux ARM64 检查执行，避免重复编译整仓 target/debug）
rs_test_cov: libtorrent_present runtime_present py_env
	@cargo llvm-cov --version >/dev/null 2>&1 || { echo "缺少 cargo-llvm-cov，版本见 .github/workflows/check.yml"; exit 1; }
	mkdir -p target/llvm-cov
	cargo llvm-cov clean --workspace
	@if cargo nextest --version >/dev/null 2>&1; then \
		cargo llvm-cov nextest --workspace --no-report; \
	else \
		cargo llvm-cov test --workspace --no-report; \
	fi
	cargo llvm-cov report --json --summary-only --output-path target/llvm-cov/summary.json
	uv run --no-sync python scripts/check_coverage.py target/llvm-cov/summary.json --min-lines 80 crates/app crates/cloud crates/plugin

# 单独核验三个核心 crate（app、cloud、plugin）行覆盖各不低于 80%
rs_cov: libtorrent_present runtime_present py_env
	@cargo llvm-cov --version >/dev/null 2>&1 || { echo "缺少 cargo-llvm-cov，版本见 .github/workflows/check.yml"; exit 1; }
	mkdir -p target/llvm-cov
	cargo llvm-cov clean --workspace
	@if cargo nextest --version >/dev/null 2>&1; then \
		cargo llvm-cov nextest -p solen-app -p solen-cloud -p solen-plugin --no-report; \
	else \
		cargo llvm-cov test -p solen-app -p solen-cloud -p solen-plugin --no-report; \
	fi
	cargo llvm-cov report --json --summary-only --output-path target/llvm-cov/summary.json
	uv run --no-sync python scripts/check_coverage.py target/llvm-cov/summary.json --min-lines 80 crates/app crates/cloud crates/plugin

# BT 引擎（crates/torrent）静态链接的 libtorrent、OpenSSL 与 Boost 的头文件，由 third_party/libtorrent/build.sh 编译；
# 装好的须是当前那份脚本装的（标记文件是脚本的副本）：改了脚本而本地没重新构建时在这里失败
LIBTORRENT_DIST := third_party/libtorrent/dist
LIBTORRENT_SCRIPT := third_party/libtorrent/build.sh

libtorrent_present:
	@test -d $(LIBTORRENT_DIST)/include || { echo "缺少 $(LIBTORRENT_DIST)，先运行 make libtorrent"; exit 1; }
	@cmp -s $(LIBTORRENT_DIST)/.solen-libtorrent $(LIBTORRENT_SCRIPT) || \
		{ echo "$(LIBTORRENT_DIST) 不是当前的 $(LIBTORRENT_SCRIPT) 装的，先运行 make libtorrent"; exit 1; }

libtorrent:
	bash $(LIBTORRENT_SCRIPT)

# 随应用带的 Python 与 QuickJS-NG（网页视频用），由 scripts/runtime.py 下载、核对、裁剪、压缩，桌面应用编进程序；备好
# 的须是当前那份脚本备的（标记文件是脚本的副本）：换了版本或裁剪而本地没重新备时在这里失败
RUNTIME_DIST := third_party/runtime/dist
RUNTIME_SCRIPT := scripts/runtime.py

# 不是发布的平台（没有随带的运行时）时算备好了
runtime_present: py_env
	@uv run --no-sync python -I $(RUNTIME_SCRIPT) --present

runtime: py_env
	uv run --no-sync python -I $(RUNTIME_SCRIPT)

# 随应用带的内置播放器内核（官方 mpv 发布），由 scripts/player.py 下载、核对与裁剪到 third_party/player/dist
PLAYER_SCRIPT := scripts/player.py

player_present: py_env
	@uv run --no-sync python -I $(PLAYER_SCRIPT) --present

player: py_env
	uv run --no-sync python -I $(PLAYER_SCRIPT)

py_env:
	uv sync --locked

# 仓库里 Python 脚本与插件的格式、检查与类型检查
py_check: py_env
	uv run --no-sync ruff format --check scripts tests crates/plugin/src plugins
	uv run --no-sync ruff check scripts tests crates/plugin/src plugins
	uv run --no-sync mypy
	uv run --no-sync mypy --config-file pyproject.toml plugins/example/main.py
	uv run --no-sync basedpyright

py_test: py_env
	uv run --no-sync pytest
