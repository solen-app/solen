//! 剪贴板监听状态机、应用自写剪贴板摘要登记与可下载输入识别。
//!
//! 严格遵守四条铁律：
//! 1. 开关关闭时不轮询、不读取系统剪贴板；
//! 2. 开启瞬间或启动时已开启，仅记录当前剪贴板摘要基线，不自动提交开启前的陈旧内容；
//! 3. 应用自身写入剪贴板时同步登记摘要，轮询遇到自写摘要只更新基线、绝不自触发；
//! 4. 应用内输入框聚焦编辑或用户手动粘贴时推进已见摘要并去重，避免监听与框内粘贴重复触发。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gpui_kit::ClipboardItem;
use hs_m3u8_core::Url;

/// 自动提交后抑制同内容手动粘贴重复建单的时间窗。
const AUTO_SUBMIT_DEDUP_WINDOW: Duration = Duration::from_secs(3);

/// 应用自身最近一次写入系统剪贴板的文本摘要（跨视图共享）。
static OWN_CLIPBOARD_DIGEST: Mutex<Option<String>> = Mutex::new(None);

/// 计算剪贴板文本归一化（去掉首尾空白）后的 SHA-256 摘要；空文本返回 `None`。
pub fn text_digest(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(solen_app::sha256_hex(trimmed.as_bytes()))
}

/// 登记一段已在应用内输入框粘贴或提交消费的剪贴板文本摘要，防止面板/覆层关闭后轮询误触发自动建单。
pub fn mark_consumed(text: &str) {
    if let Some(digest) = text_digest(text)
        && let Ok(mut guard) = OWN_CLIPBOARD_DIGEST.lock()
    {
        *guard = Some(digest);
    }
}

/// 应用内写入系统剪贴板的统一入口：先登记自写文本摘要，再写入系统剪贴板，防止剪贴板监听自触发。
pub fn write_text(text: impl Into<String>, cx: &mut gpui_kit::App) {
    let text = text.into();
    mark_consumed(&text);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
}

/// 读取最近一次应用自写剪贴板的摘要。
pub fn own_digest() -> Option<String> {
    OWN_CLIPBOARD_DIGEST
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// 剪贴板监听状态机（与 GPUI 窗口解耦，便于独立单元测试全部边界）。
#[derive(Debug, Default)]
pub struct ClipboardMonitor {
    enabled: bool,
    last_seen_digest: Option<String>,
    last_auto_submitted: Option<(String, Instant)>,
}

impl ClipboardMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 开启剪贴板监听，并以开启瞬间的当前剪贴板内容作为基线摘要（不触发下载）。
    pub fn enable_with_baseline(&mut self, current_text: Option<&str>) {
        self.enabled = true;
        self.last_seen_digest = current_text.and_then(text_digest);
    }

    /// 关闭剪贴板监听并清空基线。
    pub fn disable(&mut self) {
        self.enabled = false;
        self.last_seen_digest = None;
        self.last_auto_submitted = None;
    }

    /// 用户在应用内执行了手动粘贴（`Cmd+V` / `Ctrl+V` 或菜单粘贴）：同步推进已见基线，避免随后轮询重复建单。
    pub fn note_manual_paste(&mut self, text: &str) {
        if let Some(digest) = text_digest(text) {
            self.last_seen_digest = Some(digest);
        }
    }

    /// 检查 `text` 是否刚刚已被剪贴板监听在短时间窗内自动提交过（防止用户在自动建单瞬间又按粘贴键重复建单）。
    pub fn was_recently_auto_submitted(&self, text: &str, now: Instant) -> bool {
        let Some(digest) = text_digest(text) else {
            return false;
        };
        self.last_auto_submitted.as_ref().is_some_and(|(last, at)| {
            *last == digest && now.saturating_duration_since(*at) <= AUTO_SUBMIT_DEDUP_WINDOW
        })
    }

    /// 处理一次剪贴板轮询快照：
    /// - 未开启时始终返回 `None`；
    /// - 摘要未变化、等于应用自写摘要 `own_clipboard_digest`、或当前有应用内输入框聚焦抑制（`suppressed_by_input`）时，
    ///   仅更新 `last_seen_digest`，返回 `None`；
    /// - 新内容属于可下载链接/命令时记录自动提交摘要并返回待提交原文，普通文本静默忽略。
    pub fn poll(
        &mut self,
        current_text: Option<&str>,
        own_clipboard_digest: Option<&str>,
        suppressed_by_input: bool,
        now: Instant,
        is_claimed: impl Fn(&Url) -> bool,
    ) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let raw = current_text?;
        let digest = text_digest(raw)?;
        if self.last_seen_digest.as_deref() == Some(digest.as_str()) {
            return None;
        }
        self.last_seen_digest = Some(digest.clone());
        if own_clipboard_digest == Some(digest.as_str()) || suppressed_by_input {
            return None;
        }
        let downloadable = extract_downloadable_clipboard(raw, is_claimed)?;
        self.last_auto_submitted = Some((digest, now));
        Some(downloadable)
    }
}

/// 判定剪贴板文本是否为可自动新建任务的下载输入（与粘贴栏支持范围对齐，普通聊天文字与未认领普通网页静默返回 `None`）：
/// - 单行或多行 `curl` 命令；
/// - `magnet:` 链接、40 位十六进制 InfoHash、32 位 Base32 InfoHash；
/// - `thunder://`、`flashget://`、`qqdl://` 专用下载链接；
/// - 本地 `.torrent` 文件 URL；
/// - `.m3u8` / `.mpd` / Smooth Streaming 流媒体清单；
/// - 受已安装启用插件认领的网页链接；
/// - 常见直链下载文件 `http(s)://`（或多行上述可下载链接的组合）。
pub fn extract_downloadable_clipboard(
    text: &str,
    is_claimed: impl Fn(&Url) -> bool,
) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if solen_app::curl::is_command(trimmed) {
        let parsed = solen_app::curl::parse(trimmed).ok()?;
        if matches!(parsed.url.scheme(), "http" | "https") {
            return Some(trimmed.to_owned());
        }
        return None;
    }

    let raw_lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if raw_lines.is_empty() {
        return None;
    }
    let parsed_lines = solen_app::intake::split(trimmed, Path::new("/")).ok()?;
    if parsed_lines.len() != raw_lines.len() {
        return None;
    }
    for (raw_line, item) in raw_lines.into_iter().zip(parsed_lines) {
        let Ok(intake) = item else {
            return None;
        };
        let from_special = matches!(solen_app::special_link::unwrap(raw_line), Some(Ok(_)));
        if !is_downloadable_url(&intake.url, from_special, &is_claimed) {
            return None;
        }
    }
    Some(trimmed.to_owned())
}

fn is_downloadable_url(
    url: &Url,
    from_special_link: bool,
    is_claimed: &impl Fn(&Url) -> bool,
) -> bool {
    match url.scheme() {
        "magnet" => url.query_pairs().any(|(name, _)| name == "xt"),
        "file" => url
            .path()
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("torrent")),
        "http" | "https" => {
            from_special_link
                || crate::format::stream_kind(url) != crate::format::StreamKind::Generic
                || is_claimed(url)
                || is_direct_file_url(url)
        }
        _ => false,
    }
}

/// 判断未受插件认领的 `http(s)://` URL 是否为直链文件下载地址（而非普通浏览网页）。
fn is_direct_file_url(url: &Url) -> bool {
    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("response-content-disposition")
            || key.eq_ignore_ascii_case("content-disposition")
            || (key.eq_ignore_ascii_case("download")
                && (value.is_empty()
                    || value == "1"
                    || value.eq_ignore_ascii_case("true")
                    || value.contains('.')))
        {
            return true;
        }
    }
    let path = url.path();
    if path.ends_with('/') {
        return false;
    }
    let Some(last_segment) = path.rsplit('/').next().filter(|seg| !seg.is_empty()) else {
        return false;
    };
    let Some((stem, ext)) = last_segment.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        // 压缩包与归档
        "zip"
            | "7z"
            | "rar"
            | "tar"
            | "gz"
            | "tgz"
            | "bz2"
            | "tbz2"
            | "xz"
            | "txz"
            | "zst"
            | "tzst"
            | "lz4"
            | "cab"
            | "arj"
            // 系统镜像、安装包与可执行程序
            | "iso"
            | "img"
            | "dmg"
            | "pkg"
            | "msi"
            | "exe"
            | "deb"
            | "rpm"
            | "apk"
            | "aab"
            | "ipa"
            | "appimage"
            | "flatpak"
            | "snap"
            | "whl"
            | "jar"
            | "war"
            | "vsix"
            | "crx"
            | "xpi"
            // 视频、音频与字幕
            | "mp4"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "flv"
            | "wmv"
            | "ts"
            | "m2ts"
            | "m4v"
            | "3gp"
            | "ogv"
            | "mp3"
            | "m4a"
            | "aac"
            | "flac"
            | "wav"
            | "ogg"
            | "oga"
            | "opus"
            | "wma"
            | "ape"
            | "alac"
            | "aiff"
            | "srt"
            | "ass"
            | "ssa"
            | "vtt"
            // 文档、电子书与数据/模型文件
            | "pdf"
            | "epub"
            | "mobi"
            | "azw3"
            | "djvu"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "rtf"
            | "csv"
            | "tsv"
            | "parquet"
            | "sqlite"
            | "db"
            | "sql"
            | "bak"
            | "bin"
            | "dat"
            | "pak"
            | "rom"
            | "qcow2"
            | "vmdk"
            | "vdi"
            | "ova"
            | "gguf"
            | "safetensors"
            | "onnx"
            | "pt"
            | "pth"
            | "ckpt"
            | "torrent"
            // 图片、设计稿与字体包
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "avif"
            | "bmp"
            | "tiff"
            | "tif"
            | "svg"
            | "ico"
            | "psd"
            | "ai"
            | "eps"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_monitor_never_emits_and_enable_records_stale_baseline_without_triggering() {
        let now = Instant::now();
        let none = |_: &Url| false;
        let mut monitor = ClipboardMonitor::new();
        assert!(!monitor.is_enabled());
        assert_eq!(
            monitor.poll(
                Some("https://cdn.example.com/release.zip"),
                None,
                false,
                now,
                none,
            ),
            None
        );

        // 开启前剪贴板里已有陈旧下载链接：开启瞬间只记基线，绝不自动提交
        monitor.enable_with_baseline(Some("https://cdn.example.com/stale.zip"));
        assert!(monitor.is_enabled());
        assert_eq!(
            monitor.poll(
                Some("https://cdn.example.com/stale.zip"),
                None,
                false,
                now,
                none,
            ),
            None
        );

        // 开启后新复制的可下载链接触发一次，且同一内容后续轮询不重复触发
        assert_eq!(
            monitor.poll(
                Some("https://cdn.example.com/fresh.zip"),
                None,
                false,
                now,
                none,
            ),
            Some("https://cdn.example.com/fresh.zip".to_owned())
        );
        assert_eq!(
            monitor.poll(
                Some("  https://cdn.example.com/fresh.zip \n"),
                None,
                false,
                now + Duration::from_secs(1),
                none,
            ),
            None
        );
    }

    #[test]
    fn own_clipboard_writes_and_focused_inputs_do_not_self_trigger() {
        let now = Instant::now();
        let none = |_: &Url| false;
        let mut monitor = ClipboardMonitor::new();
        monitor.enable_with_baseline(None);

        // 应用自写剪贴板（如复制链接或 SHA-256 哈希）：有自写摘要匹配时只推进基线，绝不触发
        let own_link = "https://cdn.example.com/copied-from-app.mp4";
        let own = text_digest(own_link);
        assert_eq!(
            monitor.poll(Some(own_link), own.as_deref(), false, now, none),
            None
        );
        // 下一轮即便不再传 own_digest，因已记入 last_seen_digest 也绝不补触发
        assert_eq!(monitor.poll(Some(own_link), None, false, now, none), None);

        // 应用内辅助输入框（换源框、cURL 框、哈希框、搜索框等）聚焦时：suppressed_by_input=true 抑制自动建任务
        let for_replace = "https://cdn2.example.com/new-signed.bin?token=2";
        assert_eq!(monitor.poll(Some(for_replace), None, true, now, none), None);
        // 失焦后同一剪贴板内容不会再回放触发
        assert_eq!(
            monitor.poll(Some(for_replace), None, false, now, none),
            None
        );

        // 用户手动按粘贴键提交后，轮询也不重复触发
        let manual = "https://cdn.example.com/manual.iso";
        monitor.note_manual_paste(manual);
        assert_eq!(monitor.poll(Some(manual), None, false, now, none), None);

        // 在辅助编辑框粘贴后 <750ms 立即关闭面板：mark_consumed 登记摘要后下一拍轮询不触发重复建单
        let quick_paste = "https://cdn.example.com/quick-header-paste.zip";
        mark_consumed(quick_paste);
        assert_eq!(
            monitor.poll(Some(quick_paste), own_digest().as_deref(), false, now, none),
            None
        );

        // 自动提交后 3 秒内，was_recently_auto_submitted 为真以阻止粘贴栏重复建单
        let auto_url = "https://cdn.example.com/auto.dmg";
        assert!(
            monitor
                .poll(Some(auto_url), None, false, now, none)
                .is_some()
        );
        assert!(monitor.was_recently_auto_submitted(auto_url, now + Duration::from_secs(1)));
        assert!(!monitor.was_recently_auto_submitted(auto_url, now + Duration::from_secs(5)));
    }

    #[test]
    fn recognizes_all_downloadable_clipboard_types_and_ignores_plain_text_or_unclaimed_pages() {
        let only_video = |url: &Url| url.host_str() == Some("video.example");

        // 直链、受认领网页、HLS/DASH、magnet、40 位 hex / 32 位 Base32 InfoHash、专用链接、curl、多行链接
        assert!(
            extract_downloadable_clipboard("https://a.example/archive.tar.gz?sig=1", only_video)
                .is_some()
        );
        assert!(
            extract_downloadable_clipboard(
                "https://s3.example/object?response-content-disposition=attachment",
                only_video
            )
            .is_some()
        );
        assert!(
            extract_downloadable_clipboard("https://video.example/watch?v=42", only_video)
                .is_some()
        );
        assert!(
            extract_downloadable_clipboard("https://a.example/live/index.m3u8", only_video)
                .is_some()
        );
        assert!(
            extract_downloadable_clipboard("https://a.example/dash/manifest.mpd", only_video)
                .is_some()
        );
        assert!(
            extract_downloadable_clipboard(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                only_video
            )
            .is_some()
        );
        assert!(
            extract_downloadable_clipboard("0123456789abcdef0123456789abcdef01234567", only_video)
                .is_some()
        );
        assert!(
            extract_downloadable_clipboard("ABCDEFGHIJKLMNOPQRSTUVWX23456723", only_video)
                .is_some()
        );
        assert!(
            extract_downloadable_clipboard(
                "thunder://QUFodHRwczovL2EuZXhhbXBsZS9wYWdlP2lkPTFaWg==",
                only_video
            )
            .is_some()
        );
        assert!(
            extract_downloadable_clipboard(
                "curl 'https://a.example/api/download' \\\n  -H 'Cookie: sid=1'",
                only_video
            )
            .is_some()
        );
        assert!(
            extract_downloadable_clipboard(
                "https://a.example/part1.zip\nhttps://a.example/part2.zip",
                only_video
            )
            .is_some()
        );

        // 普通文本、64 位 SHA-256 哈希串、未认领普通网页、混有普通文字的多行内容均静默忽略
        assert!(extract_downloadable_clipboard("hello world", only_video).is_none());
        assert!(
            extract_downloadable_clipboard(
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                only_video
            )
            .is_none()
        );
        assert!(
            extract_downloadable_clipboard("https://news.example/article/123", only_video)
                .is_none()
        );
        assert!(
            extract_downloadable_clipboard("https://news.example/index.html", only_video).is_none()
        );
        assert!(
            extract_downloadable_clipboard("请下载这个：\nhttps://a.example/file.zip", only_video)
                .is_none()
        );
    }
}
