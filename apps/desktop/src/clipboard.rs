//! 剪贴板监听状态机、应用自写剪贴板摘要登记与可下载输入识别。
//!
//! 只在开启后处理新内容。手动粘贴、应用自写和编辑中的内容不自动提交。
//! 遮挡期间暂缓识别，未确认用途的网页仅提示。

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gpui_kit::ClipboardItem;
use hs_m3u8_core::Url;

/// 自动提交后抑制同内容手动粘贴重复建单的最短时间窗。
const AUTO_SUBMIT_DEDUP_WINDOW: Duration = Duration::from_secs(3);

/// 应用自身最近一次写入或框内显式消费的系统剪贴板文本摘要（跨视图共享）。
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
    if let Some(digest) = text_digest(text) {
        *OWN_CLIPBOARD_DIGEST.lock().expect("剪贴板摘要锁不应中毒") = Some(digest);
    }
}

/// 应用内写入系统剪贴板的统一入口：先登记自写文本摘要，再写入系统剪贴板，防止剪贴板监听自触发。
pub fn write_text(text: impl Into<String>, cx: &mut gpui_kit::App) {
    let text = text.into();
    mark_consumed(&text);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
}

/// 只对下一次读到的文本去重。此后由监听基线去重，外部重新复制同一地址仍能识别。
pub fn take_own_digest() -> Option<String> {
    OWN_CLIPBOARD_DIGEST
        .lock()
        .expect("剪贴板摘要锁不应中毒")
        .take()
}

/// 当前窗口对后台剪贴板监听的抑制形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardSuppression {
    /// 无抑制，可正常处理新剪贴板内容
    None,
    /// 应用内活跃输入框聚焦或处于换源舞台/插件登录态：推进已见基线，不自动建单
    ConsumedByInput,
    /// 临时覆层、弹出层、退出确认或内置网页遮挡：对未消费的外部新内容暂缓处理（不推进基线），待遮挡解除后由下一拍处理
    DeferredByCover,
}

/// 单次剪贴板轮询结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPollOutcome {
    /// 无变化、普通文本、已被框内抑制或已暂缓
    Ignore,
    /// 识别出可下载内容，自动提交新建任务（多行自动进入批量预览）
    Submit(String),
    /// 单条普通网页仅在窗口内提示，用户明确点击前不探测。
    Suggest(Url),
    /// 剪贴板是一条 `curl` 命令但包含不支持的选项（如 POST / `-d` 请求体），向用户明确提示原因
    InvalidCurl(solen_app::curl::CurlError),
}

/// 剪贴板监听状态机（与 GPUI 窗口解耦，便于独立单元测试全部边界）。
#[derive(Debug, Default)]
pub struct ClipboardMonitor {
    enabled: bool,
    last_seen_digest: Option<String>,
    /// 上次识别为普通网页。关窗后只保留摘要，重开时与剪贴板现值核对。
    suggested_page: bool,
    last_auto_submitted: Option<(String, Instant)>,
    /// 最近一次自动提交后未手动确认的摘要。超过 3 秒后首次手动提交相同内容仍去重。
    unacknowledged_auto_digest: Option<String>,
    /// 上次轮询是否处于输入态：退出输入态时推进基线，避免关闭任意输入框的瞬间误建单。
    was_consumed_by_input: bool,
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
        self.suggested_page = false;
        self.unacknowledged_auto_digest = None;
        self.was_consumed_by_input = false;
    }

    /// 关闭剪贴板监听并清空基线。
    pub fn disable(&mut self) {
        self.enabled = false;
        self.last_seen_digest = None;
        self.suggested_page = false;
        self.last_auto_submitted = None;
        self.unacknowledged_auto_digest = None;
        self.was_consumed_by_input = false;
    }

    /// 结束编辑时只登记系统剪贴板的现值，用户改写的草稿不能代替粘贴原文。
    pub fn note_consumed(&mut self, text: &str) {
        if let Some(digest) = text_digest(text) {
            self.last_seen_digest = Some(digest);
            self.suggested_page = false;
        }
    }

    pub fn is_suggested_page(&self, text: &str) -> bool {
        self.suggested_page && text_digest(text) == self.last_seen_digest
    }

    /// 仅在窗口已打开、服务已接收请求时开始去重。
    pub fn submission_started(&mut self, text: &str, now: Instant) {
        let digest = text_digest(text).expect("自动提交的下载内容不能为空");
        self.last_auto_submitted = Some((digest.clone(), now));
        self.unacknowledged_auto_digest = Some(digest);
    }

    /// 提交失败后允许手动重试。较早的失败不能撤销另一条链接的去重状态。
    pub fn submission_failed(&mut self, text: &str) {
        if let Some(digest) = text_digest(text)
            && self
                .last_auto_submitted
                .as_ref()
                .is_some_and(|(last, _)| *last == digest)
        {
            self.last_auto_submitted = None;
            self.unacknowledged_auto_digest = None;
        }
    }

    /// 检查 `text` 是否已被后台剪贴板监听自动提交过（包含 3 秒短窗防抖以及首次切回窗口手动按 `Cmd+V` 的单次去重确认）。
    pub fn consume_auto_submitted_duplicate(&mut self, text: &str, now: Instant) -> bool {
        let Some(digest) = text_digest(text) else {
            return false;
        };
        if self.unacknowledged_auto_digest.as_deref() == Some(digest.as_str()) {
            self.unacknowledged_auto_digest = None;
            return true;
        }
        self.last_auto_submitted.as_ref().is_some_and(|(last, at)| {
            *last == digest && now.saturating_duration_since(*at) <= AUTO_SUBMIT_DEDUP_WINDOW
        })
    }

    /// 处理一次剪贴板轮询快照：
    /// - 未开启时始终返回 [`ClipboardPollOutcome::Ignore`]；
    /// - 摘要未变化或等于应用自写/已消费摘要 `own_clipboard_digest` 时推进 `last_seen_digest` 并返回 `Ignore`；
    /// - `ConsumedByInput` 时推进 `last_seen_digest` 并返回 `Ignore`；
    /// - `DeferredByCover` 时保持 `last_seen_digest` 不变、暂缓返回 `Ignore`，待遮挡解除后继续识别；
    /// - `curl` 命令语法或方法不支持时返回 [`ClipboardPollOutcome::InvalidCurl`] 明确报错；
    /// - 可下载内容交给窗口提交，单条普通网页只提示。
    pub fn poll(
        &mut self,
        current_text: Option<&str>,
        own_clipboard_digest: Option<&str>,
        suppression: ClipboardSuppression,
        is_claimed: impl Fn(&Url) -> bool,
    ) -> ClipboardPollOutcome {
        if !self.enabled {
            return ClipboardPollOutcome::Ignore;
        }
        let leaving_input =
            self.was_consumed_by_input && suppression != ClipboardSuppression::ConsumedByInput;
        self.was_consumed_by_input = suppression == ClipboardSuppression::ConsumedByInput;
        let Some(raw) = current_text else {
            return ClipboardPollOutcome::Ignore;
        };
        let Some(digest) = text_digest(raw) else {
            return ClipboardPollOutcome::Ignore;
        };
        if self.last_seen_digest.as_deref() == Some(digest.as_str()) {
            return ClipboardPollOutcome::Ignore;
        }
        let consumed = own_clipboard_digest == Some(digest.as_str())
            || suppression == ClipboardSuppression::ConsumedByInput
            || leaving_input;
        if !consumed && suppression == ClipboardSuppression::DeferredByCover {
            return ClipboardPollOutcome::Ignore;
        }
        self.last_seen_digest = Some(digest);
        self.unacknowledged_auto_digest = None;
        let outcome = if consumed {
            ClipboardPollOutcome::Ignore
        } else {
            classify_clipboard_text(raw, is_claimed)
        };
        self.suggested_page = matches!(outcome, ClipboardPollOutcome::Suggest(_));
        outcome
    }
}

/// 统一判定剪贴板文本是否应展示单条下载提示条，并返回可供展示主机名的 URL。
/// 复用 [`classify_clipboard_text`]，保证开启剪贴板监听前后的识别口径一致。
pub fn hint_url_for_clipboard(text: &str, is_claimed: impl Fn(&Url) -> bool) -> Option<Url> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !matches!(
        classify_clipboard_text(trimmed, &is_claimed),
        ClipboardPollOutcome::Submit(_)
    ) {
        return None;
    }
    if solen_app::curl::is_command(trimmed) {
        return solen_app::curl::parse(trimmed).ok().map(|req| req.url);
    }
    if trimmed.lines().count() != 1 {
        return None;
    }
    let unwrapped = match solen_app::special_link::unwrap(trimmed) {
        Some(Ok(inner)) => inner,
        Some(Err(_)) => return None,
        None => trimmed.to_owned(),
    };
    Url::parse(unwrapped.trim()).ok()
}

/// 判定剪贴板文本是否为可自动新建任务的下载输入（普通聊天文字、未认领普通网页及无协议前缀的裸哈希/密钥静默返回 `None`）：
/// - 单行、续行多行或多条单行 `curl` 命令（含单行 `curl` 与其他下载链接混排）；
/// - 带显式 `magnet:` 前缀的磁力链接（严禁在后台监听中将裸 40 位 hex［Git SHA-1］或 32 位 Base32［2FA TOTP 种子］补全为磁力链接）；
/// - `thunder://`、`flashget://`、`qqdl://` 专用下载链接；
/// - 本地 `.torrent` 文件 URL；
/// - `.m3u8` / `.mpd` / Smooth Streaming 流媒体清单；
/// - 受已安装启用插件认领的网页链接；
/// - 常见直链下载文件 `http(s)://`（或多行上述可下载链接的组合）。
#[cfg(test)]
pub fn extract_downloadable_clipboard(
    text: &str,
    is_claimed: impl Fn(&Url) -> bool,
) -> Option<String> {
    match classify_clipboard_text(text, is_claimed) {
        ClipboardPollOutcome::Submit(out) => Some(out),
        ClipboardPollOutcome::Suggest(_)
        | ClipboardPollOutcome::InvalidCurl(_)
        | ClipboardPollOutcome::Ignore => None,
    }
}

fn classify_clipboard_text(text: &str, is_claimed: impl Fn(&Url) -> bool) -> ClipboardPollOutcome {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ClipboardPollOutcome::Ignore;
    }
    let raw_lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if raw_lines.is_empty() {
        return ClipboardPollOutcome::Ignore;
    }
    if solen_app::curl::is_command(trimmed) {
        match solen_app::curl::parse(trimmed) {
            // 显式 POST 命令可能携带副作用请求体，后台剪贴板监听绝不自动提交，须由用户显式粘贴触发
            Ok(parsed) if parsed.method == solen_app::curl::HttpMethod::Post => {
                return ClipboardPollOutcome::Ignore;
            }
            Ok(parsed) if matches!(parsed.url.scheme(), "http" | "https") => {
                return ClipboardPollOutcome::Submit(trimmed.to_owned());
            }
            Ok(_) => return ClipboardPollOutcome::Ignore,
            // 多行混排（多条单行 curl，或首行单行 curl 紧跟其他链接）时退回按行拆解，与 `intake::split` 保持一致
            Err(solen_app::curl::CurlError::MultipleCommands) if raw_lines.len() > 1 => {}
            Err(err) => return ClipboardPollOutcome::InvalidCurl(err),
        }
    }

    for &raw_line in &raw_lines {
        if solen_app::curl::is_command(raw_line) {
            match solen_app::curl::parse(raw_line) {
                Ok(parsed) if parsed.method == solen_app::curl::HttpMethod::Post => {
                    return ClipboardPollOutcome::Ignore;
                }
                Ok(_) => {}
                Err(err) => return ClipboardPollOutcome::InvalidCurl(err),
            }
        }
    }

    let Ok(parsed_lines) = solen_app::intake::split(trimmed, Path::new("/")) else {
        return ClipboardPollOutcome::Ignore;
    };
    if parsed_lines.len() != raw_lines.len() {
        return ClipboardPollOutcome::Ignore;
    }
    let single = raw_lines.len() == 1;
    for (raw_line, item) in raw_lines.into_iter().zip(parsed_lines) {
        let Ok(intake) = item else {
            return ClipboardPollOutcome::Ignore;
        };
        if solen_app::curl::is_command(raw_line) {
            if !matches!(intake.url.scheme(), "http" | "https") {
                return ClipboardPollOutcome::Ignore;
            }
            continue;
        }
        let unwrapped_special = match solen_app::special_link::unwrap(raw_line) {
            Some(Ok(inner)) => Some(inner),
            Some(Err(_)) => return ClipboardPollOutcome::Ignore,
            None => None,
        };
        let from_special = unwrapped_special.is_some();
        if intake.url.scheme() == "magnet" {
            let effective_raw = unwrapped_special
                .as_deref()
                .map(str::trim)
                .unwrap_or(raw_line);
            let has_explicit_magnet_prefix = effective_raw
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:"));
            if !has_explicit_magnet_prefix {
                return ClipboardPollOutcome::Ignore;
            }
        }
        if !is_downloadable_url(&intake.url, from_special, &is_claimed) {
            if single
                && matches!(intake.url.scheme(), "http" | "https")
                && intake.url.username().is_empty()
                && intake.url.password().is_none()
                && !raw_line.contains(char::is_whitespace)
            {
                return ClipboardPollOutcome::Suggest(intake.url);
            }
            return ClipboardPollOutcome::Ignore;
        }
    }
    ClipboardPollOutcome::Submit(trimmed.to_owned())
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
        let none = |_: &Url| false;
        let mut monitor = ClipboardMonitor::new();
        assert!(!monitor.is_enabled());
        assert_eq!(
            monitor.poll(
                Some("https://cdn.example.com/release.zip"),
                None,
                ClipboardSuppression::None,
                none,
            ),
            ClipboardPollOutcome::Ignore
        );

        // 开启前剪贴板里已有陈旧下载链接：开启瞬间只记基线，绝不自动提交
        monitor.enable_with_baseline(Some("https://cdn.example.com/stale.zip"));
        assert!(monitor.is_enabled());
        assert_eq!(
            monitor.poll(
                Some("https://cdn.example.com/stale.zip"),
                None,
                ClipboardSuppression::None,
                none,
            ),
            ClipboardPollOutcome::Ignore
        );

        // 开启后新复制的可下载链接触发一次，且同一内容后续轮询不重复触发
        assert_eq!(
            monitor.poll(
                Some("https://cdn.example.com/fresh.zip"),
                None,
                ClipboardSuppression::None,
                none,
            ),
            ClipboardPollOutcome::Submit("https://cdn.example.com/fresh.zip".to_owned())
        );
        assert_eq!(
            monitor.poll(
                Some("  https://cdn.example.com/fresh.zip \n"),
                None,
                ClipboardSuppression::None,
                none,
            ),
            ClipboardPollOutcome::Ignore
        );
    }

    #[test]
    fn own_writes_focused_inputs_deferred_covers_and_late_cmd_v_behave_deterministically() {
        let now = Instant::now();
        let none = |_: &Url| false;
        let mut monitor = ClipboardMonitor::new();
        monitor.enable_with_baseline(None);

        // 应用自写剪贴板（如复制链接或 SHA-256 哈希）：只推进基线，绝不自触发
        let own_link = "https://cdn.example.com/copied-from-app.mp4";
        let own = text_digest(own_link);
        assert_eq!(
            monitor.poll(
                Some(own_link),
                own.as_deref(),
                ClipboardSuppression::None,
                none
            ),
            ClipboardPollOutcome::Ignore
        );
        assert_eq!(
            monitor.poll(Some(own_link), None, ClipboardSuppression::None, none),
            ClipboardPollOutcome::Ignore
        );

        // 应用内活跃输入框（换源框、cURL 面板、舞台插件登录框等）聚焦时：推进基线不建单，失焦后也不回放
        let for_replace = "https://cdn2.example.com/new-signed.bin?token=2";
        assert_eq!(
            monitor.poll(
                Some(for_replace),
                None,
                ClipboardSuppression::ConsumedByInput,
                none
            ),
            ClipboardPollOutcome::Ignore
        );
        assert_eq!(
            monitor.poll(Some(for_replace), None, ClipboardSuppression::None, none),
            ClipboardPollOutcome::Ignore
        );

        // 打开设置页或限速弹出层遮挡期间（DeferredByCover）：外部新复制的未消费下载链接暂缓而不被吞掉，
        // 关闭遮挡回到主界面后下一拍正常捕获建单
        let while_settings_open = "https://cdn.example.com/copied-while-settings-open.dmg";
        assert_eq!(
            monitor.poll(
                Some(while_settings_open),
                None,
                ClipboardSuppression::DeferredByCover,
                none
            ),
            ClipboardPollOutcome::Ignore
        );
        assert_eq!(
            monitor.poll(
                Some(while_settings_open),
                None,
                ClipboardSuppression::None,
                none
            ),
            ClipboardPollOutcome::Submit(while_settings_open.to_owned())
        );

        monitor.submission_started(while_settings_open, now);
        // 超过 3 秒后首次手动提交相同内容仍去重。
        assert!(
            monitor.consume_auto_submitted_duplicate(
                while_settings_open,
                now + Duration::from_secs(12)
            )
        );
        assert!(
            !monitor.consume_auto_submitted_duplicate(
                while_settings_open,
                now + Duration::from_secs(13)
            )
        );

        // 显式 POST cURL 不得在后台剪贴板监听自动提交；PUT 等不支持的 HTTP 方法须明确返回 InvalidCurl
        let post_curl = "curl -X POST 'https://a.example/download' -d 'id=1'";
        assert_eq!(
            monitor.poll(Some(post_curl), None, ClipboardSuppression::None, none),
            ClipboardPollOutcome::Ignore
        );
        let put_curl = "curl -X PUT 'https://a.example/upload' -d 'id=1'";
        assert!(matches!(
            monitor.poll(Some(put_curl), None, ClipboardSuppression::None, none),
            ClipboardPollOutcome::InvalidCurl(solen_app::curl::CurlError::Method(_))
        ));
    }

    #[test]
    fn failed_automatic_submissions_can_be_retried_without_losing_later_deduplication() {
        let now = Instant::now();
        let mut monitor = ClipboardMonitor::new();
        monitor.enable_with_baseline(None);
        let first = "https://example.org/a.zip";
        let second = "https://example.org/b.zip";
        for text in [first, second] {
            assert!(matches!(
                monitor.poll(Some(text), None, ClipboardSuppression::None, |_| false),
                ClipboardPollOutcome::Submit(_)
            ));
            assert!(!monitor.consume_auto_submitted_duplicate(text, now));
            monitor.submission_started(text, now);
        }
        monitor.submission_failed(first);
        assert!(monitor.consume_auto_submitted_duplicate(second, now));
        monitor.submission_failed(second);
        assert!(!monitor.consume_auto_submitted_duplicate(second, now));
    }

    #[test]
    fn a_single_web_page_only_offers_a_choice_and_does_not_consume_manual_submission() {
        let now = Instant::now();
        let mut monitor = ClipboardMonitor::new();
        monitor.enable_with_baseline(None);
        let page = "https://example.org/watch?v=42";
        let poll = |monitor: &mut ClipboardMonitor, text| {
            monitor.poll(Some(text), None, ClipboardSuppression::None, |_| false)
        };
        assert_eq!(
            poll(&mut monitor, page),
            ClipboardPollOutcome::Suggest(Url::parse(page).unwrap())
        );
        assert_eq!(poll(&mut monitor, page), ClipboardPollOutcome::Ignore);
        assert!(monitor.is_suggested_page(page));
        assert!(!monitor.is_suggested_page("https://other.example/"));
        assert!(!monitor.consume_auto_submitted_duplicate(page, now));
        for text in [
            "https://example.org/watch?v=42\nhttps://cdn.example/file.zip",
            "https://example.org/watch more",
            "https://user:password@example.org/watch",
        ] {
            assert_eq!(poll(&mut monitor, text), ClipboardPollOutcome::Ignore);
            assert!(!monitor.is_suggested_page(page));
        }
    }

    #[test]
    fn rejects_bare_40_hex_sha1_and_32_base32_totp_seeds_while_accepting_explicit_magnet() {
        let only_video = |url: &Url| url.host_str() == Some("video.example");

        // 高 1 安全红线：裸 40 位 hex（Git Commit SHA-1 / 令牌）与 32 位 Base32（2FA TOTP 种子密钥）严禁在后台监听中补全为 magnet:
        assert_eq!(
            extract_downloadable_clipboard("0d9551382c37a77832db1adf6de9db10247249a3", only_video),
            None
        );
        assert_eq!(
            extract_downloadable_clipboard("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP", only_video),
            None
        );
        assert_eq!(
            extract_downloadable_clipboard(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\n0d9551382c37a77832db1adf6de9db10247249a3",
                only_video
            ),
            None
        );

        // 显式 magnet:、.torrent、直链、受认领网页、HLS/DASH、专用链接、cURL 与多行有效链接均正常放行
        assert!(
            extract_downloadable_clipboard(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                only_video
            )
            .is_some()
        );
        assert!(
            extract_downloadable_clipboard("file:///tmp/ubuntu-24.04.torrent", only_video)
                .is_some()
        );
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
        // 多条单行 curl 命令，以及单行 curl 与直链混排均可正常进入批量预览，不被 MultipleCommands 误拦
        let two_curls = "curl 'https://a.example/api?id=1' -H 'Cookie: sid=1'\ncurl 'https://a.example/api?id=2' -H 'Cookie: sid=1'";
        assert_eq!(
            extract_downloadable_clipboard(two_curls, only_video).as_deref(),
            Some(two_curls)
        );
        let mut mon = ClipboardMonitor::new();
        mon.enable_with_baseline(None);
        assert_eq!(
            mon.poll(
                Some(two_curls),
                None,
                ClipboardSuppression::None,
                only_video
            ),
            ClipboardPollOutcome::Submit(two_curls.to_owned())
        );
        assert!(
            extract_downloadable_clipboard(
                "curl 'https://a.example/api?id=1' -H 'Cookie: sid=1'\nhttps://a.example/part2.zip",
                only_video
            )
            .is_some()
        );
        // 多行混排中若包含裸 40 位 hex Git SHA-1 或显式 POST curl 均不自动提交；包含非法 PUT curl 时明确报 InvalidCurl
        assert!(
            extract_downloadable_clipboard(
                "curl 'https://a.example/api?id=1'\n0d9551382c37a77832db1adf6de9db10247249a3",
                only_video
            )
            .is_none()
        );
        assert_eq!(
            mon.poll(
                Some("https://a.example/part1.zip\ncurl -X POST 'https://a.example/api'"),
                None,
                ClipboardSuppression::None,
                only_video
            ),
            ClipboardPollOutcome::Ignore
        );
        assert!(matches!(
            mon.poll(
                Some("https://a.example/part1.zip\ncurl -X PUT 'https://a.example/api'"),
                None,
                ClipboardSuppression::None,
                only_video
            ),
            ClipboardPollOutcome::InvalidCurl(solen_app::curl::CurlError::Method(_))
        ));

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

    #[test]
    fn consumed_by_input_advances_baseline_on_exit() {
        let mut mon = ClipboardMonitor::new();
        mon.enable_with_baseline(None);
        let url = "https://a.example/file.zip";
        // 输入框聚焦期间复制：被抑制，不提交
        assert_eq!(
            mon.poll(
                Some(url),
                None,
                ClipboardSuppression::ConsumedByInput,
                |_| { false }
            ),
            ClipboardPollOutcome::Ignore
        );
        // 失焦恢复后：同一剪贴板内容自动作为新基线，不再重复自动提交
        assert_eq!(
            mon.poll(Some(url), None, ClipboardSuppression::None, |_| false),
            ClipboardPollOutcome::Ignore
        );
        // 之后用户复制新的下载链接：正常提交
        let next = "https://a.example/next.zip";
        assert_eq!(
            mon.poll(Some(next), None, ClipboardSuppression::None, |_| false),
            ClipboardPollOutcome::Submit(next.to_owned())
        );
    }
}
