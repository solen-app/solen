<p align="center">
  <img src="apps/desktop/assets/icons/128@2x.png" width="76" alt="">
</p>

<h1 align="center">Solen</h1>

<p align="center">
  <strong>免費開源的原生桌面下載器</strong><br>
  儲存多音軌網頁影片與字幕，錄製及預約直播，離線處理媒體，管理檔案、BT 與外掛來源。<br>
  macOS · Windows · Linux
</p>

<p align="center">
  <a href="https://solenapp.org/zh-hant/download"><strong>下載</strong></a> ·
  <a href="https://solenapp.org/zh-hant/guide">使用指南</a> ·
  <a href="https://solenapp.org/zh-hant/plugins">外掛</a> ·
  <a href="https://github.com/solen-app/solen/releases/latest">發行紀錄</a> ·
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-CN.md" lang="zh-Hans">简体中文</a>
</p>

[![Solen 在 macOS 上呈現《食既》的統一影片選軌預覽舞台，已選取 720p 與 MP4。](.github/screenshots/second-contact-zh.webp)](https://solenapp.org/zh-hant/watch/second-contact/)

<p align="center">
  <a href="https://solenapp.org/zh-hant/guide#tour">看圖上手</a> ·
  <a href="https://solenapp.org/zh-hant/guide#live">錄製直播</a> ·
  <a href="https://solenapp.org/zh-hant/guide#batch">批次下載</a> ·
  <a href="crates/control/README.md">腳本控制</a>
</p>

## 第一次下載，儲存一場日食

[《食既》](https://solenapp.org/zh-hant/watch/second-contact/)是一段八秒的無聲日食短片。[裝好 Solen](https://solenapp.org/zh-hant/download) 即可試用，無須註冊或安裝外掛。

```text
https://solenapp.org/zh-hant/watch/second-contact/
```

1. 將放映頁網址貼上至 Solen，按下 Enter 提交。
2. 在「待你處理」中開啟任務（**選擇媒體**），維持選取多畫質 HLS 候選並點擊「開始下載」（無音軌短片顯示「下載畫面」）。全新安裝預設會對無歧義任務依畫質上限（預設 1080p）自動開始下載並儲存成片 MP4。
3. 若想在下載前預覽並挑選軌道，於頂欄「下載設定」切換為「全部先確認」，點擊「下一步 · 選軌」進入統一影片選軌預覽舞台——選擇 **720p** 與 **MP4**（或 MKV / HLS、多音軌／字幕及關鍵影格裁切區間），核對儲存位置後點擊「開始下載」。

## 下載安裝

**任務資料庫自動備份**：升級任務資料庫結構前，Solen 會在資料目錄自動建立 `tasks.sqlite.bak-v*` 備份（保留最近 2 個舊結構版本）。舊版程式無法直接開啟升級後的任務庫，如需回退可依提示從備份檔還原。

- **[macOS · DMG](https://solenapp.org/dl/macos)**　適用於搭載 Apple 晶片、執行 macOS 11 以上版本的 Mac。開啟後將 Solen 拖曳至「應用程式」。應用已通過 Apple Developer ID 簽章與公證，並隨套件內建官方 Safari 擴充功能（`.appex`）。
- **Windows · 安裝版與可攜版 ZIP（x64 與 ARM64）**　適用於 Windows 10 / 11。x64 官網直連：**[安裝版](https://solenapp.org/dl/windows)**、**[可攜版 ZIP](https://solenapp.org/dl/windows-portable)**；ARM64 安裝版與可攜包見 [GitHub 發行頁](https://github.com/solen-app/solen/releases/latest)。首次安裝請選用專用空資料夾，可攜版升級時請保留 `data/` 目錄，安裝版與可攜版請分開存放。
- **Linux · `.deb`、`.rpm` 與 Flatpak（x64 與 ARM64）**　amd64 Debian/Ubuntu 直連：**[Linux · DEB](https://solenapp.org/dl/linux)**（依[下載頁的 APT 指令](https://solenapp.org/zh-hant/download)一併安裝 GTK 3 與 WebKitGTK 4.1 相依套件）；ARM64 `.deb`、x86_64 / aarch64 `.rpm` 與離線 `.flatpak` 單檔包見 [GitHub 發行頁](https://github.com/solen-app/solen/releases/latest)。

<details>
<summary><strong>使用 Homebrew、Scoop 或 Winget 安裝</strong></summary>

**macOS（Homebrew）**

```sh
brew install --cask solen-app/tap/solen
```

**Windows（Scoop）**

```powershell
scoop bucket add solen https://github.com/solen-app/scoop-bucket
scoop install solen/solen
```

**Windows（Winget）**

```powershell
winget install Solen.Solen
```

Winget 清單隨每次發版自動同步至 `microsoft/winget-pkgs`。日後使用同一個套件管理工具更新即可。

</details>

<details>
<summary><strong>驗證安裝檔，或從 hs-dlx 升級</strong></summary>

[GitHub 發行頁](https://github.com/solen-app/solen/releases/latest)提供 `SHA256SUMS` 與各平台安裝檔對應的 `.minisig` 簽章檔。Windows 安裝程式目前尚無 Authenticode 簽章，執行前可核對[官方雜湊與簽章](https://solenapp.org/zh-hant/download#signing)。

使用 minisign 驗簽時，將安裝檔、同名 `.minisig` 簽章檔與[公鑰](apps/desktop/update.pub)置於同一目錄，並將 `PACKAGE` 換為實際檔名：

```sh
minisign -Vm PACKAGE -p update.pub
```

從 hs-dlx 0.5.x 升級時，手動安裝一次 Solen。首次啟動會自動移轉原有任務與設定。在 macOS 上，讀取瀏覽器登入資訊的外掛可能需要重新授權。

</details>

## 核心功能

**多音軌影片與網頁多語字幕**

貼上網頁網址、HLS 播放清單（`.m3u8`）或非 DRM 網頁 DASH 清單（`.mpd`），由宿主 Rust 引擎高速並發擷取與混流。統一影片選軌預覽舞台支援多音軌與網頁影片多語字幕組合（內封軟字幕或外掛 `.srt`）、依關鍵影格精確裁切區間，並支援對已完成影片於零影片流量下按需補齊字幕。

**直播滑窗回看與直播預約**

錄製 HLS 或 DASH 直播時，可從即時進度、滑窗最早起點或指定回看時長開始錄製，時間軸清楚標示缺口並支援斷網離線匯出；HTTP-FLV 原生支援斷線自動重連與分段安全落盤。於新建首頁切換至「直播預約」模式即可加入「等待開播」分組，無人值守偵測開播並自動定時分段錄製。

**檔案批次、BT 控制與邊下邊播**

單次最多貼上 2,000 行，支援 `[001-100]` 網址展開範本、依站點／檔案類型／副檔名持久化批次規則與拖曳投遞。BT 支援下載中動態增刪檔案、順序下載與影片首尾區塊優先、做種上限以及 TCP/UDP 與 CGNAT 網路診斷。順序 BT、直連影片與 HLS/DASH 均支援隨套件內建的雙主題全格式邊下邊播視窗（可隨時切換外部播放器）。磁力連結亦可授權個人 PikPak 帳號離線取回。

**「媒體處理」統一工作台**

全寬工作台整合多軌時間軸、橫向模組化組裝流水線與常用預設：
- **本機離線無損工具箱**（內建靜態 FFmpeg）：MKV ↔ MP4 轉封裝、無損擷取原音軌、混流外掛音軌與軟字幕、關鍵影格無損擷取與相容片段無損拼接，完整保留章節與封面；
- **硬體加速有損轉碼**：按需驗簽下載轉碼元件或複用本機 FFmpeg，優先呼叫 VideoToolbox / NVENC / QSV / AMF 硬體編碼器；
- **開放沙盒後處理外掛**（`provides.postprocess`）：可為新下載設定自動後處理流水線，於獨立佇列執行，不佔用網路下載並發名額，且絕不覆寫原始成品檔案。

**原生「瀏覽」、`⌘K` 統一浮層與排程控制**

頂欄常駐「瀏覽」工作台與 `⌘K` 統一搜尋／貼上解析浮層，支援整資料夾游標分批下載、依帳號隔離的 `cache://` 高清縮圖，以及零落盤純記憶體複用瀏覽器／擴充功能 Cookie。支援單任務定時開始、分時段並發與全域限速排程，以及佇列全部完成後的安全睡眠或關機。

<details>
<summary><strong>支援輸入、即時更新、自動化與隱私</strong></summary>

- 支援檔案直連、網頁網址、磁力連結、`.torrent` 種子、InfoHash 與瀏覽器的「複製為 cURL」指令（含顯式 `POST` cURL，敏感標頭與請求本體僅駐留記憶體不落盤）。
- 自動比對發布者提供的 SHA-256 或 MD5 校驗值。
- **前景零輪詢即時更新**：視窗在前景時訂閱匿名唯讀更新廣播（`wss://solenapp.org/updates/live`，收至系統列或睡眠自動中斷），經邊緣加速下載（回退 GitHub Releases）並強制以內建公鑰離線 `minisign` 驗簽。
- **本機自動化**：支援預設關閉的本機 `aria2` JSON-RPC 2.0 相容層與原生 WebSocket [控制協議](crates/control/README.md)（`--control-port 0`），皆僅監聽 `127.0.0.1` 並強制驗證權杖。
- 介面支援繁體中文、簡體中文與英文，可切換[日蝕](.github/screenshots/second-contact-zh.webp)與[血月](.github/screenshots/blood-moon.jpg)主題。

</details>

## 瀏覽器擴充功能與外掛

- **[瀏覽器擴充功能](https://github.com/solen-app/extension)**　四大官方管道齊備：**[Chrome Web Store](https://chromewebstore.google.com/detail/solen-browser-extension/coiiepkdgdmgpcjhcnlicfaankpkonli)**、**[Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/ohlknknbajjhbgeinagempjhnpmbpblb)**、**[Firefox Add-ons (AMO 正式版)](https://addons.mozilla.org/firefox/addon/46c3d07172764ce0bb5a/)** 以及隨 macOS `Solen.app` 內建的 **Safari Web Extension**。自動接管需擴充功能 `>= 0.7.1`，依站點授權一般視窗 Cookie 純記憶體注入需 `>= 0.8.0`（免 macOS 完全磁碟存取權限，外掛持續留於 OS 沙盒內執行）。
- **[外掛](https://solenapp.org/zh-hant/plugins)**　可於官網外掛目錄瀏覽，或在應用內直接安裝[官方合規外掛倉庫](https://github.com/solen-app/plugins)（含 `yt-dlp`、`Telegram`、`GitHub`、`Hugging Face`、`WebDAV / OpenList` 與 `圖文與播客合集`）及第三方外掛倉。雙索引支援 `minisign` 驗簽，未聲明 `browser-cookies` 的外掛全程執行於三端 OS 沙盒中。開發規範見[外掛開發者文件](https://solenapp.org/zh-hant/plugins/develop)與 [PLUGINS.md](PLUGINS.md)。

**隱私與連線**　任務紀錄僅存於本機。桌面應用不傳送使用統計，也不自動上傳當機日誌。下載會連線至來源網站，外掛與 BT 節點亦會連線。詳見[隱私與連線說明](https://solenapp.org/zh-hant/privacy)。

請僅下載您有權儲存的內容。Solen 不支援受 DRM 保護的媒體。

## 從原始碼建置

Solen 使用 Rust 撰寫。[GPUI](https://gpui.rs/) 繪製桌面介面，[hs-m3u8](https://github.com/x-haose/hs-m3u8) 負責串流與檔案下載，[libtorrent](https://libtorrent.org/) 負責 BT 傳輸。應用隨附用於轉封裝與無損處理的 FFmpeg。

先依[開發環境說明](CONTRIBUTING.md#环境)準備 Rust、uv、CMake、Ninja、Perl 與平台相依套件，於倉庫根目錄執行：

```sh
make libtorrent
make runtime
cargo run --locked -p solen
```

提交前請執行 `make check`。離線建置、打包與測試工具見[參與開發](CONTRIBUTING.md)。

<details>
<summary><strong>專案結構、外掛開發與本機控制</strong></summary>

- [桌面介面](apps/desktop)與[本機控制介面](crates/control/README.md)共用[應用層](crates/app)，任務狀態與 SQLite 儲存皆由應用層管理。[相依檢查](scripts/check_deps.sh)確保應用層不依賴介面框架。
- [外掛協議](PLUGINS.md)涵蓋第 1–3 版（`provides.{claims,storage,generic,postprocess}`）、宣告式原生介面、帳號級多工會話與三端 OS 沙盒。程式內建 CPython 與 QuickJS-NG，可從[官網開發者文件](https://solenapp.org/zh-hant/plugins/develop)、[範例外掛](plugins/example)或[官方外掛倉庫](https://github.com/solen-app/plugins)著手。
- 需要自動化時，請啟用「外部控制」（原生 WebSocket 或 `aria2` JSON-RPC 2.0）或以 `--control-port 0` 啟動應用。切勿外洩 `control.json` 中的權杖。

</details>

## 回饋與支援

於 GitHub 討論區[提問](https://github.com/solen-app/solen/discussions/categories/q-a)或[提出功能建議](https://github.com/solen-app/solen/discussions/categories/ideas)。

[回報錯誤或更正文件](https://github.com/solen-app/solen/issues/new/choose)。回報錯誤時請註明作業系統、Solen 版本、重現步驟與實際提示，並隱去個人路徑、私有網址與憑證。[安全性漏洞請私密回報](SECURITY.md)。

遇到官方倉庫外掛的問題，請至[外掛倉庫回報](https://github.com/solen-app/plugins/issues/new)，附上外掛版本與錯誤步驟，切勿附上驗證碼或登入階段資料。

如果 Solen 幫你留住了想保存的內容，歡迎在 [GitHub 上點亮 Star](https://github.com/solen-app/solen)，或將[《食既》](https://solenapp.org/zh-hant/watch/second-contact/)分享給朋友。

[官網](https://solenapp.org/zh-hant/) · [更新日誌](CHANGELOG.md) · [MIT 授權條款](LICENSE) · [第三方聲明](apps/desktop/LICENSES)
