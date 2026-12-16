<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="76" alt="">
</p>

<h1 align="center">Solen</h1>

<p align="center">
  <strong>Save videos, audio and live streams.</strong><br>
  macOS · Windows · Linux
</p>

<p align="center">
  <a href="https://solenapp.org/download"><strong>Download</strong></a> ·
  <a href="https://solenapp.org/guide">Guide</a> ·
  <a href="https://github.com/solen-app/solen/releases/latest">Releases</a> ·
  <a href="README.zh-CN.md" lang="zh-Hans">简体中文</a>
</p>

[![Solen on macOS showing the two qualities available for Second Contact. 720p and MP4 are selected.](.github/screenshots/second-contact-en.webp)](https://solenapp.org/watch/second-contact/)

## Try your first download

[Second Contact](https://solenapp.org/watch/second-contact/) is a silent, eight-second film of a solar eclipse. All you need is [Solen](https://solenapp.org/download). No account or plugin required.

```text
https://solenapp.org/watch/second-contact/
```

1. Copy the link above and paste it into Solen.
2. Select **HLS** and click **Use stream**.
3. Choose **720p** and **MP4**, then click **Start download**. Open the file to watch the eclipse offline.

<a id="下载安装"></a>

## Installation

- **[macOS · DMG](https://solenapp.org/dl/macos)** — Apple Silicon, macOS 11 or later. Drag Solen to Applications. Signed with Developer ID and notarized by Apple.
- **[Windows · Installer](https://solenapp.org/dl/windows)** — Windows 10 or 11, x64. Installs for your user account. Choose a folder just for Solen.
- **[Windows · Portable ZIP](https://solenapp.org/dl/windows-portable)** — Extract into a new, empty folder. Keep the `data` folder when updating and use separate folders for the portable and installed versions.
- **[Linux · DEB](https://solenapp.org/dl/linux)** — Built on Ubuntu 24.04 for amd64. Use [the APT command for this release](https://solenapp.org/download) to install GTK 3 and WebKitGTK 4.1 dependencies.

<details>
<summary><strong>Install with Homebrew or Scoop</strong></summary>

**macOS**

```sh
brew install --cask solen-app/tap/solen
```

**Windows**

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

Use the same package manager for updates.

</details>

<details>
<summary><strong>Verify a package or upgrade from hs-dlx</strong></summary>

[GitHub Releases](https://github.com/solen-app/solen/releases/latest) includes `SHA256SUMS` and a detached `.minisig` for each package. The Windows installer currently has no Authenticode signature. Check the [published hashes and signatures](https://solenapp.org/download#signing) before running it.

To verify with minisign, download the package, its matching signature and the [public key](apps/desktop/update.pub) into one directory. Replace `PACKAGE` with the downloaded filename.

```sh
minisign -Vm PACKAGE -p update.pub
```

Upgrading from hs-dlx 0.5.x? Install Solen manually once. The first launch migrates your tasks and settings. On macOS, a plugin that reads browser sign-ins may need new system permissions.

</details>

## What you can download

**Video and audio**

Paste a page link, an HLS playlist (`.m3u8`) or a direct DASH manifest (`.mpd`). On supported pages, Solen looks for video in its built-in browser. If the list is empty, start playback there. Choose an available audio track, keep a local HLS copy or save an MP4 without re-encoding. Audio-only output keeps the original track.

**Live streams**

Record HLS or DASH as it plays. If your connection drops, the timeline shows which parts you received and where the gaps are. You can export the recorded parts while offline.

**Files and batches**

Paste up to 2,000 lines at once. Review duplicates, set a quality limit for the batch and change it for individual items. Move an urgent file to the front or limit its speed. If a link expires, supply a fresh one. When Solen can't confirm a match, download to a new file and keep the old progress.

**Torrents and cloud downloads**

Open a magnet or a `.torrent`, select the files you want and skip the extras. You can also send a magnet to your own PikPak account and retrieve the files after the cloud download finishes.

<details>
<summary><strong>Supported links, quality settings and checksums</strong></summary>

- Paste direct file links, page URLs, magnet links, torrent URLs, InfoHashes or a browser’s **Copy as cURL** command. A cURL command can contain login credentials. Keep it private.
- Set a preferred maximum resolution. If every option exceeds it, Solen picks the lowest available quality. Limit concurrent downloads and set global or per-task speed limits. Speed limits exclude live recording.
- Compare a publisher’s SHA-256 or MD5 against the finished file. A locally calculated hash alone cannot tell you whether you got the intended file.
- Choose English, Simplified Chinese or Traditional Chinese. Switch between the [Eclipse](.github/screenshots/second-contact-en.webp) and [Blood Moon](.github/screenshots/blood-moon.jpg) themes.

</details>

## Browser and site support

- **[Browser extension](extensions/browser/README.md)** — Send selected media or a list of links from Chrome, Edge or Firefox. The extension is built separately from the desktop app. Keep form submissions in your browser. To use automatic handoff, update the extension to 0.7.1 or later alongside the desktop app.
- **[Plugins](https://solenapp.org/plugins)** — Paste a page URL in the Plugins view to find a matching resolver. Review the publisher, permissions and isolation status before installing. Plugins that request `browser-cookies` run without the file system sandbox.

Solen is a free, open-source download manager. Your task history stays on your computer. It sends no usage analytics or automatic crash reports. Sites you download from, plugins and torrent peers have their own network connections. [Privacy and network details](https://solenapp.org/privacy)

Download only material you have permission to save. Solen does not support DRM-protected media.

## Build from source

Solen is written in Rust. [GPUI](https://gpui.rs/) draws the desktop interface, [hs-m3u8](https://github.com/x-haose/hs-m3u8) handles streams and files, and [libtorrent](https://libtorrent.org/) powers BitTorrent. FFmpeg is bundled for remuxing.

Install the [platform prerequisites](CONTRIBUTING.md#环境), including Rust, uv, CMake, Ninja and Perl. Run these commands from the repository root.

```sh
make libtorrent
make runtime
cargo run --locked -p solen
```

Run `make check` before submitting a change. For offline builds, packaging and test tools, see [Contributing](CONTRIBUTING.md) (Chinese).

<details>
<summary><strong>Architecture, plugins and automation</strong></summary>

- [Desktop UI](apps/desktop) and [local control](crates/control/README.md) share the same [application layer](crates/app). The application layer owns task state and SQLite storage. [Dependency checks](scripts/check_deps.sh) keep UI dependencies out of it.
- The [plugin protocol](PLUGINS.md) covers URL matching, downloads, login and browsing. The app bundles Python and QuickJS-NG. Start with the [example plugin](plugins/example) or browse the [default repository](https://github.com/solen-app/plugins).
- For local automation, enable **External Control** or launch with `--control-port 0`. Connect to `127.0.0.1` over WebSocket using JSON-RPC 2.0. Keep the token in `control.json` private.

</details>

## Help and feedback

If a download fails, include your OS, Solen version, steps to reproduce and a public example in [an issue](https://github.com/solen-app/solen/issues/new). Review any exported diagnostics before sharing. Omit cookies, private links and authorization headers.

[Website](https://solenapp.org/) · [Changelog](CHANGELOG.md) · [License (MIT)](LICENSE) · [Third-party notices](apps/desktop/LICENSES)
