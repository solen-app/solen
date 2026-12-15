<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="112" alt="Solen">
</p>

<h1 align="center">Solen</h1>

<p align="center">A video-first native desktop downloader: paste one or more links, let it identify and move forward automatically, and only pause when you need to decide.</p>

<p align="center">
  <a href="https://github.com/solen-app/solen/releases/latest"><img src="https://img.shields.io/github/v/release/solen-app/solen?style=flat-square&label=release" alt="Release"></a>
  <a href="https://github.com/solen-app/solen/actions/workflows/check.yml"><img src="https://img.shields.io/github/actions/workflow/status/solen-app/solen/check.yml?branch=main&style=flat-square&label=check" alt="check"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-555?style=flat-square" alt="macOS | Windows | Linux">
  <img src="https://img.shields.io/badge/Rust-GPUI-dea584?style=flat-square&logo=rust&logoColor=white" alt="Rust + GPUI">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT"></a>
</p>

<p align="center">
  <strong>English</strong> ·
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="https://solenapp.org">solenapp.org</a>
</p>

<p align="center">
  <a href="#installation">Installation</a> ·
  <a href="#features">Features</a> ·
  <a href="#browser-extension">Browser Extension</a> ·
  <a href="#plugin-system">Plugin System</a> ·
  <a href="#external-control">External Control</a> ·
  <a href="#roadmap">Roadmap</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#build-from-source">Build from Source</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

Solen is a native desktop application written in Rust and rendered directly on the GPU with GPUI and wgpu—no Electron, no web shell. It is built around tasks: every pasted link enters the list as a task and advances automatically through recognition, plugin resolution, or embedded web stream capture, stopping only when your input is needed (choosing quality, selecting files or streams, solving a verification, or signing in). Solen supports HLS (m3u8) VOD and live recording, direct DASH (`.mpd`), lossless original audio extraction, embedded web stream capture (HLS and direct MP4 / WebM video), multi-connection segmented file downloads, queues, rate limits, batch preview with deduplication, expired-link recovery, BitTorrent (with seeding, port & DHT settings, and connection self-healing), PikPak cloud offline, browser extensions for Chrome / Edge / Firefox, a cross-platform sandboxed plugin system (Protocol v1 & v2), and a local WebSocket JSON-RPC control protocol. HLS, DASH, and file downloads are powered by [hs-m3u8](https://github.com/x-haose/hs-m3u8), and BitTorrent uses statically linked libtorrent.

<p align="center">
  <img src=".github/screenshots/downloading.jpg" alt="Downloading: grouped task list on the left, Eclipse corona progress dial, live speed, and signals on the right">
</p>

<table>
  <tr>
    <td width="50%"><img src=".github/screenshots/choosing.jpg" alt="Needs attention: concentric quality selector, audio track, and output format"></td>
    <td width="50%"><img src=".github/screenshots/finished.jpg" alt="Completed: duration, file size, resolution, elapsed time, and actions"></td>
  </tr>
  <tr>
    <td align="center">Quality &amp; audio selection</td>
    <td align="center">Completed task</td>
  </tr>
</table>

<a id="下载安装"></a>

## Installation

Visit [solenapp.org](https://solenapp.org) or install via a package manager or GitHub Releases.

### Homebrew (macOS)

```sh
brew install --cask solen-app/tap/solen
```

### Scoop (Windows)

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

### Installers & Portable Archive

Download the package for your platform from [Releases](https://github.com/solen-app/solen/releases/latest):

| Platform | Package | Requirements & Notes |
|---|---|---|
| macOS | `Solen_<version>_aarch64.dmg` | macOS 11 or later, Apple Silicon; signed and notarized with Apple `Developer ID` |
| Windows (Installer) | `solen_<version>_x64-setup.exe` | Windows 10 / 11 x64 (Inno Setup 7 dark wizard with bundled MSVC runtime); installs per-user by default (`%USERPROFILE%\Solen`, no admin required) with app data stored in `data/` next to the executable |
| Windows (Portable) | `solen_<version>_x64.zip` | Extract and run (includes `data/` directory and MSVC runtime), no registry writes; upgrade by replacing binaries while keeping `data/` |
| Linux | `solen_<version>_amd64.deb` | Built on Ubuntu 24.04; requires WebKitGTK 4.1 and GTK 3 |

First launch & upgrading from older versions:

- **macOS**: Drag `Solen.app` into Applications and open it directly. When upgrading from `0.5.x`, first launch migrates `~/Library/Application Support/hs-dlx` to `solen`. If an installed plugin reads local browser cookies (`browser-cookies`), Solen provides a native floating drag-and-drop guide alongside **System Settings → Privacy & Security → Full Disk Access** to complete authorization and resume.
- **Windows**: Installers are not yet Authenticode-signed; if SmartScreen prompts, select **More info → Run anyway**. On first launch after upgrading from older versions, Solen automatically migrates legacy Roaming data from `%APPDATA%\solen` or `%APPDATA%\hs-dlx` into the `data/` folder alongside the executable.
- **Linux**: `sudo apt install ./solen_<version>_amd64.deb` (when upgrading from `0.5.x`, first launch migrates `~/.local/share/hs-dlx` to `solen`). Tray icons use StatusNotifierItem (plain GNOME requires an AppIndicator extension).

Every release includes `SHA256SUMS` and `.minisig` signatures (`apps/desktop/update.pub`). Verify checksums with:

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
```

## Features

**Task-Centered Single Entry & Batch Downloads**

- Paste any supported link—HLS (`.m3u8`), direct DASH (`.mpd`), web pages, direct files, magnet links, raw 40-char hex / 32-char Base32 InfoHashes, `.torrent` URLs, `thunder://` / `qqdl://` / `flashget://` links, or a full "Copy as cURL" command—up to 2,000 lines at once.
- Pasting or submitting two or more links opens the **Batch Preview** stage automatically, probing titles, sizes, and options in the background with three-layer deduplication (within-draft merge, existing-task match, and target-path conflict detection) and one-click retry for failed items.
- Tasks with no choices to make (single file, single-variant stream, live stream, single-file torrent) start immediately by default, or can pause for confirmation when configured in **Settings → Downloads**.
- Task list groups items into **Needs Attention**, **Active**, **Queued**, and **Completed**, with search, type filters, and multi-select bulk actions.

**Queue, Rate Limits, File Rules & Checksums**

- Configurable concurrent download limit (1–10, default 3) with drag-and-drop reordering, move-to-front, and **Start Now** bypass; preparing, seeding, and live recording do not consume download slots.
- Dynamic global and per-task download speed limits across files, VOD streams, BitTorrent, and plugin downloads (live recording excluded).
- Automatic folder categorization by file type (editable extensions and subdirectories), configurable duplicate handling (auto-number or prompt), open source page, reveal file, and post-download single-file **SHA-256 / MD5** hashing with live expected-hash comparison (SHA-256 enabled by default).

**HLS, Direct DASH & Lossless Original Audio**

- Full support for HLS (`.m3u8`) VOD and live recording as well as direct DASH (`.mpd`) streams: probes variants, bitrates, audio tracks, duration, and estimated size; concentric quality dial supports `↑`/`↓` selection and `Enter` to start.
- Supports TS and fMP4 segments, AES-128 encryption, and separate audio tracks; lossless remux to MP4 or playable local HLS (or both), plus lossless original audio extraction (`.m4a` / `.opus` / `.mka`) with persistent resume.
- Configurable **Max Quality** cap (short edge) and compatibility/quality preference: if every candidate exceeds the cap, Solen automatically picks the closest lowest variant and starts directly without interrupting.
- Live recording displays an hourly coverage dial showing recorded intervals and gaps, and can stop and export recorded content at any time (even offline).

**Embedded Web Stream Capture**

- Unclaimed web pages or URLs returning `403`/`503` to non-browser clients open automatically in an embedded WebView with bounded concurrency and queuing.
- Captures both HLS playlists and direct video streams (`MP4`, `WebM`, `MOV`, `M4V`), extracting resolution hints and filtering media segments and short ads (direct streams under 5 MiB or of unknown size pause for confirmation).
- Pauses cleanly in **Needs Attention** when CAPTCHA, login, or manual playback is required; resumes and collapses automatically once resolved, inheriting cookies, Referer, and User-Agent under same-site and `SameSite` rules.

**Files, Expired-Link Recovery & Optional Clipboard Monitor**

- Multi-connection segmented file downloads with automatic connection backoff, resumable progress, and response identity verification so HTML login or error pages are never saved as finished files.
- **Expired-Link Recovery**: when a file, HLS/DASH VOD, or web video task fails due to an expired URL or auth error, all downloaded bytes remain intact. Refresh the source from the source page, re-resolve via the claiming plugin, or paste a new URL / cURL command. Before reusing local progress, Solen verifies non-HTML content, size, validators, track/segment plan, and leading downloaded bytes; if identity cannot be confirmed, it preserves original progress and offers **Redownload (Save As)**.
- Optional **Clipboard Monitor** in **Settings → Downloads** (off by default with zero clipboard reads while disabled; ignores bare hex/Base32 strings without an explicit `magnet:` prefix).

**BitTorrent & Cloud Offline (PikPak)**

- Paste magnet links, bare InfoHashes, `.torrent` URLs, or open local `.torrent` files; multi-file torrents include quick filters (**Select All**, **Videos Only**, **Exclude Small Extras**).
- Configurable listening port (`1024–65535`, randomized once and persisted, with strict conflict reporting and no silent port drift), custom DHT bootstrap nodes with persisted routing table, multi-source cached public trackers with BT proxy fallback, and strict private-torrent isolation (`priv=1` disables DHT/PEX/LSD and never appends public trackers).
- Connection self-healing: automatically disables outgoing uTP when the BT proxy does not forward UDP, backs off and re-announces when peers stay at zero, re-announces immediately on proxy change, ranks issues first in task diagnostics with a cooldown-protected **Refresh Peers** action, and hides `.parts` files on Windows.
- Optional **PikPak** cloud offline via device authorization (confirmed in your system browser; Solen never handles your password), fetching completed files via multi-connection downloads verified against cloud GCID hashes.

**Multilingual UI, Themes, Diagnostics & Updates**

- Native UI in **Simplified Chinese**, **Traditional Chinese**, and **English** (follows system language by default, switchable at runtime).
- **Eclipse** (cyan-blue) and **Blood Moon** (crimson) single-light-source themes with a live GPU corona backdrop that responds to download state and speed, automatically freezing when the system enables Reduce Motion.

<p align="center">
  <img src=".github/screenshots/blood-moon.jpg" width="82%" alt="Blood Moon theme: live corona dial and grouped task list during download">
</p>

- Tray background downloads, in-window quit confirmation when tasks are active, single-instance handoff, top-bar free disk space indicator, and one-click **Export Diagnostics** (ZIP with automatic secret/cookie/token/path redaction and physical exclusion of plugin session directories and task databases).
- Signed in-app updates (minisign verified) on macOS and Windows; package-manager installations (Homebrew / Scoop / portable) detect their install source and show the matching upgrade command instead of overwriting in place.

**Unsupported**

- DRM-protected content (Widevine, PlayReady, FairPlay, `SAMPLE-AES` / `ContentProtection`): detected and rejected explicitly; Solen never attempts to bypass DRM.

## Browser Extension

Solen ships an open-source browser extension for **Chrome**, **Edge**, and **Firefox** (source in [`extensions/browser/`](extensions/browser/README.md)) in Simplified Chinese, Traditional Chinese, and English:

- **Automatic Native Messaging Registration**: registers manifests across macOS, Windows, and Linux and reports live connection status in **Settings → Browser Extension**.
- **Safe Download Interception**: intercepts idempotent `GET` downloads by site, file type, and minimum size with `Alt`/`Option` temporary bypass; falls back cleanly to the browser if handoff fails so no download is ever lost.
- **Page Media & Batch Handoff**: right-click **Download all links with Solen**, multi-select captured media in the popup, or use the per-site dismissible Shadow DOM video overlay button to send single tasks or batch previews directly to Solen.
- **Incognito & DRM Boundaries**: sensitive headers (`Cookie`, `Authorization`) from private/incognito windows stay strictly in memory and are never written to SQLite; DRM-protected streams are blocked across all layers.

## Plugin System

Solen provides a general-purpose plugin architecture with zero site-specific or plugin-specific special cases in the host application:

- **Dedicated Plugins View**: browse, search, or paste a URL to find matching plugins; inspect permissions, isolation mode, supported sites, sanitized READMEs, version history, and per-plugin accounts.
- **Repositories & Compatibility Selection**: connects to the default compliant repository [solen-app/plugins](https://github.com/solen-app/plugins) (hosting public compliant plugins such as `yt-dlp` and `example`) and supports custom third-party GitHub plugin repositories, GitHub tags, or local directories. Uses `min_solen_version` and multi-baseline `index-v2.json` (while preserving `index.json` for `0.6.x`) to select the latest compatible release per channel without cross-channel jumps or silent downgrades.
- **Locked Offline Dependencies**: bundles Python 3.13 and QuickJS-NG; plugin PyPI wheels are verified by byte size and SHA-256 against per-platform lockfiles and installed offline into isolated per-version directories, with multi-channel updates, auto-update, and one-click rollback.
- **Plugin Protocol v2 & Declarative Native UI**: in addition to Protocol v1 (`resolve`, `download`, `key`, `segment`), Protocol v2 adds declarative native UI (`login`, `browse`, `requires_account` with forms, lists, local offline QR code rendering, and zero-on-submit `otp`/`password` fields), multiplexed per-account long-lived processes (`session: { mode: "multiplex", scope: "account" }`), and TOCTOU-resistant `staging/` → host-private `verified/` same-handle file verification. Plugin `browse` results flow into Batch Preview for deduplication and confirmation. (`search` is defined at the protocol layer; desktop search UI is scheduled for `0.9.x`.) Full specification in [PLUGINS.md](PLUGINS.md).
- **Cross-Platform Process Sandboxing**: plugins that do not declare `browser-cookies` run sandboxed on all three desktop platforms—**macOS** (Seatbelt + TCC `disclaim`), **Linux** (Landlock), and **Windows** (Restricted Token + per-path isolation SID dual DACL + Low Integrity Level + W^X no-execute inheritance + explicit handle allowlist + Job Object `KILL_ON_JOB_CLOSE`).

## External Control

Enable in **Settings → External Control** (or launch with `--control-port 0`) to expose a WebSocket JSON-RPC 2.0 control server bound strictly to `127.0.0.1`. It rejects cross-origin browser requests carrying an `Origin` header, requires a random bearer token, and writes connection info to `control.json` in the data root. External scripts and automation tools can submit links, manage queues and batches, configure settings, export redacted diagnostics, and manage plugins. See [crates/control/README.md](crates/control/README.md).

## Roadmap

Built to go deep on video—find it, finish it, watch it right away—while handling regular files, torrents, and cloud offline in the same native app.

| Version | Status | Scope |
|---|---|---|
| `0.6.0` | Released | Task-centered single entry, Eclipse / Blood Moon visual language, embedded web direct-video capture, general plugin system & sandbox, local WebSocket control protocol, macOS Developer ID signing & notarization, Windows Inno Setup dark installer & portable `data/` directory |
| `0.6.1` | Released | Bundled Windows MSVC runtime & portable `.zip`, install-source detection (`.solen-managed-by`), package manager sync workflows, redacted crash logs, software-renderer static fallback |
| `0.7.0` | Released | Simplified/Traditional Chinese & English UI, direct DASH & lossless original audio extraction, quality cap, download queue, global/per-task rate limits, categorization & duplicate policies, SHA-256 / MD5 checksums, batch preview & deduplication, expired-link recovery & optional clipboard monitor, BT port/DHT/self-healing, Chrome/Edge/Firefox browser extension, plugin `min_solen_version` / `index-v2.json`, Plugin Protocol v2 (`login` / `browse` / account isolation), Windows plugin process sandbox, macOS Full Disk Access floating guide, redacted diagnostic bundle & fuzz targets, `hs-m3u8-core 0.3.1` |
| `0.7.x` | Planned | Safari extension, aria2-compatible JSON-RPC, scheduled tasks, POST downloads, URL templates, additional BT controls, basic subtitles & MKV output, expanded Linux packaging, additional official plugins |
| `0.8.0` | Planned | Video depth: in-page preview & unified track selection, web DASH capture, multi-audio & subtitles, clip range download, live timeshift & duration limit, HTTP-FLV live recording |
| `0.8.x` | Planned | Local play-while-downloading, scheduled live recording & outage recovery, enhanced plugin permission and repository verification |
| `0.9.0` | Planned | Plugin ecosystem expansion: cloud-drive sharing, cloud offline & read-only file trees on Protocol v2, PikPak migration to plugin, JS runtime & TypeScript SDK, protocol conformance tooling |
| `0.9.x` | Planned | **Search plugin UI** (`search`), S3 / WebDAV / OpenList read-only plugins, plugin developer & maintenance tooling |
| `0.10.0` | Planned | Remote downloads & streaming: LAN Web UI, mobile submission & control, headless mode, Docker / NAS deployment, remote streaming |
| `0.11.0` | Planned | Subscriptions & auto-archiving: incremental channel/playlist downloads, archive ledger, naming & scheduling rules |
| `1.0.0` | Planned | Stability & compatibility milestone: three-platform regression, long-running soak tests, performance, accessibility, storage migration, plugin compatibility, and maintenance documentation |

## Architecture

| Layer | Technology |
|---|---|
| UI | [GPUI](https://gpui.rs/) (via `gpui-kit`) + wgpu corona backdrop, rendered directly on GPU |
| Embedded Web | [wry](https://github.com/tauri-apps/wry): WKWebView on macOS, WebView2 on Windows, WebKitGTK on Linux |
| Download Engine | [hs-m3u8](https://github.com/x-haose/hs-m3u8) (`hs-m3u8-core`, Rust / tokio) for HLS, DASH, and files; statically linked [libtorrent](https://libtorrent.org) for BitTorrent |
| Remuxing | Statically linked slim FFmpeg (lossless remux only, no external install required) |
| Browser Extension | WebExtension MV3 (`extensions/browser/`) for Chrome, Edge, and Firefox over Native Messaging |
| Plugin Runtime | Bundled Python 3.13 (`python-build-standalone`) and QuickJS-NG with SHA-256 locked offline dependencies |
| Process Sandbox | macOS Seatbelt + TCC `disclaim`, Linux Landlock, Windows Restricted Token + Low IL + W^X + Job Object |
| Storage | SQLite (bundled; supports portable `data/` directory on Windows) |
| Packaging | `cargo-packager` for macOS `.dmg` and Linux `.deb`; [Inno Setup](https://jrsoftware.org/isinfo.php) 7 for Windows |

```mermaid
flowchart TD
    desktop["apps/desktop<br/>GPUI UI &amp; Native Messaging host"]
    control["crates/control<br/>Local WebSocket JSON-RPC"]
    app["crates/app<br/>Task storage, lifecycle &amp; data dir (UI-free)"]
    webview["crates/webview<br/>Embedded WebView &amp; cookies"]
    relay["crates/relay<br/>Local proxy relay &amp; rate limiter"]
    instance["crates/instance<br/>Single instance &amp; link handoff"]
    macos["crates/macos<br/>macOS hooks &amp; FDA floating guide"]
    scene["crates/scene<br/>Corona GPU backdrop (wgpu)"]
    core["hs-m3u8-core<br/>HLS, DASH &amp; file engine"]
    torrent["crates/torrent<br/>libtorrent FFI"]
    cloud["crates/cloud<br/>Cloud offline (PikPak)"]
    plugin["crates/plugin<br/>Plugin manifest, claims, protocol v1/v2 &amp; runner"]
    sandbox["crates/sandbox<br/>Cross-platform process sandbox, path hardening &amp; file verification"]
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

Dependencies flow strictly in one direction: `crates/app` never depends on any UI framework, `crates/plugin` never depends on the download engine or business layer, and platform crates stay decoupled and are composed only by `apps/desktop`. Enforced automatically by `scripts/check_deps.sh`.

## Build from Source

Requires Rust (pinned in `rust-toolchain.toml`), [uv](https://docs.astral.sh/uv/), CMake, Ninja, and Perl. Linux also requires WebKitGTK 4.1, GTK 3, xkbcommon, and fontconfig development packages; Windows packaging requires Inno Setup 7.1+.

```sh
make libtorrent      # Build libtorrent & OpenSSL for BT (once; requires CMake, Ninja, Perl)
make runtime         # Prepare bundled Python & QuickJS-NG runtimes (once)
cargo run -p solen   # Run the desktop application
make check           # Full quality gate (fmt, deps, suppressions, deny, licenses, clippy, doc, tests, coverage, Python checks)
make package         # Build the native installer for the current platform
```

First build downloads and SHA-256-verifies prebuilt FFmpeg static libraries. See [CONTRIBUTING.md](CONTRIBUTING.md) for cache/offline builds, platform prerequisites, fuzzing, and release workflows.

## Disclaimer

Download only content you have the right to download, and comply with applicable laws and website terms of service. Solen provides no content and ships no built-in resource search. Cloud offline integrates as a third-party client using your own account and is not affiliated with those services. Plugins are opt-in external code (the default official repository only lists public compliant plugins; third-party repositories are maintained independently). Using personal accounts or browser cookies to download restricted content may carry a risk of account limitation or suspension.

## License

[MIT](LICENSE). Full notices for statically linked and bundled third-party software (including LGPL-2.1 FFmpeg, Python, QuickJS-NG, libtorrent, OpenSSL, and Boost) are in [apps/desktop/LICENSES](apps/desktop/LICENSES) and accessible in-app via **Settings → Updates & About → Third-Party Notices**.
