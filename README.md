<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="76" alt="">
</p>

<h1 align="center">Solen</h1>

<p align="center">
  <strong>A free, open-source native desktop download manager</strong><br>
  Save multi-track web videos and subtitles, record or schedule live streams, process media, and queue files, torrents, and plugins.<br>
  macOS · Windows · Linux
</p>

<p align="center">
  <a href="https://solenapp.org/download"><strong>Download</strong></a> ·
  <a href="https://solenapp.org/guide">Guide</a> ·
  <a href="https://solenapp.org/plugins">Plugins</a> ·
  <a href="https://github.com/solen-app/solen/releases/latest">Releases</a> ·
  <a href="README.zh-CN.md" lang="zh-Hans">简体中文</a> ·
  <a href="README.zh-TW.md" lang="zh-Hant">繁體中文</a>
</p>

[![Solen on macOS showing the unified track-selection preview stage for Second Contact with 720p and MP4 selected.](.github/screenshots/second-contact-en.webp)](https://solenapp.org/watch/second-contact/)

<p align="center">
  <a href="https://solenapp.org/guide#tour">Walkthrough</a> ·
  <a href="https://solenapp.org/guide#live">Live recording</a> ·
  <a href="https://solenapp.org/guide#batch">Batch downloads</a> ·
  <a href="crates/control/README.md">Automation</a>
</p>

## Save an eclipse in one paste

[Second Contact](https://solenapp.org/watch/second-contact/) is a silent, eight-second film of a solar eclipse. All you need is [Solen](https://solenapp.org/download). No account or plugin required.

```text
https://solenapp.org/watch/second-contact/
```

1. Paste the page link into Solen and press Enter.
2. Open the task under **Needs attention** (**Select media**), keep the multi-quality HLS option selected, and click **Start download** (or **Download video** for silent clips). On a fresh installation, unambiguous downloads start automatically using your quality cap (1080p by default) and save the MP4 directly.
3. Want to inspect tracks before downloading? Switch **Download settings** in the title bar to **Always confirm**, then click **Next · Select tracks** to open the unified video track-selection preview stage — pick **720p** and **MP4** (or MKV / HLS, audio/subtitle tracks, or a keyframe clip range), check the destination, and click **Start download**.

<a id="下载安装"></a>

## Installation

**Task database backups:** Before upgrading the SQLite task database to a newer schema, Solen automatically saves a rolling backup (`tasks.sqlite.bak-v*`, keeping the 2 most recent schema versions) in your data folder. Older versions of Solen cannot open an upgraded database directly.

- **[macOS · DMG](https://solenapp.org/dl/macos)** — Apple Silicon, macOS 11 or later. Drag Solen to Applications. Signed with Apple Developer ID, notarized by Apple, and bundles the official Safari Web Extension (`.appex`).
- **Windows · Installer & Portable ZIP (x64 & ARM64)** — Windows 10 or 11. Direct x64 downloads: **[Installer](https://solenapp.org/dl/windows)** and **[Portable ZIP](https://solenapp.org/dl/windows-portable)**; ARM64 installers and portable archives are published on [GitHub Releases](https://github.com/solen-app/solen/releases/latest). Choose a dedicated empty folder for a fresh install, keep `data/` when updating portable copies, and separate installed and portable folders.
- **Linux · `.deb`, `.rpm` & Flatpak (x64 & ARM64)** — Direct amd64 Debian/Ubuntu package: **[Linux · DEB](https://solenapp.org/dl/linux)** (use [the APT command](https://solenapp.org/download) to install GTK 3 and WebKitGTK 4.1 dependencies). ARM64 `.deb`, x86_64/aarch64 `.rpm`, and offline `.flatpak` bundles are published on [GitHub Releases](https://github.com/solen-app/solen/releases/latest).

<details>
<summary><strong>Install with Homebrew, Scoop or Winget</strong></summary>

**macOS (Homebrew)**

```sh
brew install --cask solen-app/tap/solen
```

**Windows (Scoop)**

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

**Windows (Winget)**

```powershell
winget install Solen.Solen
```

Winget manifests are synchronized automatically with `microsoft/winget-pkgs` on each release. Use the same package manager for updates.

</details>

<details>
<summary><strong>Verify a package or upgrade from hs-dlx</strong></summary>

[GitHub Releases](https://github.com/solen-app/solen/releases/latest) includes `SHA256SUMS` and a detached `.minisig` for every package. The Windows installer currently has no Authenticode signature. Check the [published hashes and signatures](https://solenapp.org/download#signing) before running it.

To verify with minisign, download the package, its matching `.minisig` file and the [public key](apps/desktop/update.pub) into one directory. Replace `PACKAGE` with the downloaded filename.

```sh
minisign -Vm PACKAGE -p update.pub
```

Upgrading from hs-dlx 0.5.x? Install Solen manually once. The first launch migrates your tasks and settings. On macOS, a plugin that reads browser sign-ins may need new system permissions.

</details>

## What Solen does

**Multi-track video, audio and subtitles**

Paste a web page URL, HLS playlist (`.m3u8`), or non-DRM DASH manifest (`.mpd`). Solen's Rust engine takes over non-DRM web DASH streams directly alongside HLS, and the unified track-selection preview stage lets you combine multiple audio tracks and multilingual web video subtitles (soft-embedded or external `.srt`), trim clips precisely on keyframes, and backfill subtitles for already finished videos with zero video traffic.

**Live recording and scheduled reservations**

Record HLS or DASH streams from the live edge, the start of the sliding DVR window, or a chosen lookback duration, with per-track gap timelines and offline export. HTTP-FLV live recording automatically reconnects on drops and writes safe segments. Switch the new-download home screen to **Live reservation** to wait for a channel to go live unattended and start segmented recording automatically.

**Files, batches, torrents and stream-while-downloading**

Paste up to 2,000 lines at once, expand `[001-100]` URL ranges, apply persistent per-site/type/extension batch rules, or drag links and `.torrent` files onto the window. For BitTorrent, dynamically toggle files mid-download, enable sequential mode with first/last piece priority, configure seeding limits, and run built-in TCP/UDP & CGNAT diagnostics. Play in-progress sequential torrents, direct videos, and HLS/DASH streams inside Solen's built-in dual-theme player (with one-click switch to external players like IINA, PotPlayer, or VLC). Magnets can also be offloaded to your own PikPak account.

**Media Processing workbench**

Open the full-width **Media Processing** workbench for a multi-track timeline, horizontal modular pipeline builder, and reusable presets:
- **Offline lossless toolbox** (bundled static FFmpeg): MKV ↔ MP4 remux, original audio extraction, external audio/subtitle muxing, keyframe trim, and lossless concat while preserving chapters and cover art.
- **Hardware-accelerated transcoding**: on-demand signature-verified encoder download or local FFmpeg, preferring VideoToolbox, NVENC, QSV, or AMF with built-in presets.
- **Sandboxed post-process plugins** (`provides.postprocess`): attach protocol v3 post-process steps to run automatically after new downloads finish — running in an independent queue that never occupies download concurrency slots and never overwrites original files.

**Native Browse, `⌘K` unified overlay and scheduling**

Use the persistent **Browse** workspace and `⌘K` search/paste overlay to navigate storage and generic plugin sources with cursor-based whole-folder batch downloads, account-isolated `cache://` thumbnails, and zero-disk in-memory reuse of browser or extension cookies. Schedule individual start times, time-of-day speed and concurrency rules, and safe sleep/shutdown after the queue completes.

<details>
<summary><strong>Supported inputs, updates, automation and privacy</strong></summary>

- Paste direct file links, page URLs, magnet links, `.torrent` files, InfoHashes, or a browser's **Copy as cURL** command (including explicit `POST` cURL, kept strictly in memory).
- Compare publisher SHA-256 or MD5 checksums automatically against finished files.
- **Zero-polling live updates**: when open in the foreground, Solen subscribes to the anonymous read-only update broadcast (`wss://solenapp.org/updates/live`, disconnecting automatically when minimized or asleep), downloads via edge mirror with GitHub fallback, and verifies every update offline against the embedded `minisign` public key.
- **Local automation**: enable the built-in `aria2` JSON-RPC 2.0 compatibility subset or Solen's native WebSocket JSON-RPC 2.0 [control protocol](crates/control/README.md) (`--control-port 0`); both bind exclusively to `127.0.0.1` with constant-time token verification.
- Choose English, Simplified Chinese, or Traditional Chinese, and switch between the [Eclipse](.github/screenshots/second-contact-en.webp) and [Blood Moon](.github/screenshots/blood-moon.jpg) themes.

</details>

## Browser extensions and plugins

- **[Browser extension](https://github.com/solen-app/extension)** — Official extensions for **[Chrome Web Store](https://chromewebstore.google.com/detail/solen-browser-extension/coiiepkdgdmgpcjhcnlicfaankpkonli)**, **[Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/ohlknknbajjhbgeinagempjhnpmbpblb)**, **[Firefox Add-ons (AMO)](https://addons.mozilla.org/firefox/addon/46c3d07172764ce0bb5a/)**, and the **built-in macOS Safari Web Extension** bundled inside `Solen.app`. Automatic handoff requires extension `>= 0.7.1`; per-site authorized in-memory Cookie sharing requires `>= 0.8.0` and keeps plugins inside the OS sandbox without granting macOS Full Disk Access.
- **[Plugins](https://solenapp.org/plugins)** — Browse the online directory or paste a URL in Solen to match plugins from the [official compliant repository](https://github.com/solen-app/plugins) (`yt-dlp`, `Telegram`, `GitHub`, `Hugging Face`, `WebDAV / OpenList`, `Galleries & Podcasts`) or add third-party repositories. Indexes are verified with `minisign`, and plugins run inside OS sandboxes unless you explicitly approve `browser-cookies`. See the [plugin developer docs](https://solenapp.org/plugins/develop) and [PLUGINS.md](PLUGINS.md).

**Privacy and network access** — Your task history stays on your computer. Solen sends no usage analytics or automatic crash reports. Sites you download from, plugins, and torrent peers make their own network connections. [Privacy and network details](https://solenapp.org/privacy)

Download only material you have permission to save. Solen does not support DRM-protected media.

## Build from source

Solen is written in Rust. [GPUI](https://gpui.rs/) renders the desktop interface, [hs-m3u8](https://github.com/x-haose/hs-m3u8) handles streams and files, and [libtorrent](https://libtorrent.org/) powers BitTorrent. FFmpeg is bundled for remuxing and lossless processing.

Install the [platform prerequisites](CONTRIBUTING.md#环境), including Rust, uv, CMake, Ninja and Perl, then run from the repository root:

```sh
make libtorrent
make runtime
cargo run --locked -p solen
```

Run `make check` before submitting a change. For offline builds, packaging and test tools, see [Contributing](CONTRIBUTING.md) (Chinese).

<details>
<summary><strong>Architecture, plugins and automation</strong></summary>

- [Desktop UI](apps/desktop) and [local control](crates/control/README.md) share the same [application layer](crates/app), which owns task state and SQLite storage. [Dependency checks](scripts/check_deps.sh) keep UI dependencies out of it.
- The [plugin protocol](PLUGINS.md) covers protocol v1–v3 (`provides.{claims,storage,generic,postprocess}`), declarative UI, account-scoped multiplexing, and OS sandboxing. The app bundles CPython and QuickJS-NG. Start with the [plugin developer portal](https://solenapp.org/plugins/develop), the [example plugin](plugins/example), or the [official plugin repository](https://github.com/solen-app/plugins).
- For local automation, enable **External Control** (native WebSocket or `aria2` JSON-RPC 2.0) or launch with `--control-port 0`. Keep the token in `control.json` private.

</details>

## Help and feedback

[Ask a question](https://github.com/solen-app/solen/discussions/categories/q-a) or [suggest a feature](https://github.com/solen-app/solen/discussions/categories/ideas) in GitHub Discussions.

[Report a bug or documentation issue](https://github.com/solen-app/solen/issues/new/choose). For bugs, include your OS, Solen version, steps and exact error. Remove personal paths, private URLs and credentials. [Report security vulnerabilities privately](SECURITY.md).

For plugins in the official repository, [report the issue in the plugin repository](https://github.com/solen-app/plugins/issues/new) with the plugin version and steps (omit login codes and session data).

If Solen helped you save something worth keeping, [star Solen on GitHub](https://github.com/solen-app/solen) or share [Second Contact](https://solenapp.org/watch/second-contact/) with a friend.

[Website](https://solenapp.org/) · [Changelog](CHANGELOG.md) · [License (MIT)](LICENSE) · [Third-party notices](apps/desktop/LICENSES)
