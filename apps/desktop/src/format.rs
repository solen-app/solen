//! 界面上数字与路径的写法。

use std::path::Path;
use std::time::Duration;

use hs_m3u8_core::{Probe, VariantInfo};
use solen_app::FailureKind;
use solen_app::plugin::{InstallProgress, InstallStage};

/// 在运行的任务数 `running` 与合计速度 `speed`（字节每秒）：「2 个进行中 · ↓ 18.4 MB/s」；没有在运行的任务时为 None。
pub fn activity(running: usize, speed: f64) -> Option<String> {
    (running > 0).then(|| {
        tr_format!(
            "{running} 个进行中 · ↓ {}/s",
            "{running} 個進行中 · ↓ {}/s",
            "{running} active · ↓ {}/s",
            bytes(speed as u64)
        )
    })
}

/// 限速值的紧凑写法（1000 进制，整数时不写 `.0`）：`512 KB/s`、`8 MB/s`、`1.5 MB/s`。
pub fn speed_limit(bytes_per_second: u64) -> String {
    if bytes_per_second >= 1_000_000 {
        let mb = bytes_per_second as f64 / 1_000_000.0;
        if (mb - mb.round()).abs() < 0.05 {
            format!("{:.0} MB/s", mb.round())
        } else {
            format!("{mb:.1} MB/s")
        }
    } else if bytes_per_second >= 1_000 {
        let kb = bytes_per_second as f64 / 1_000.0;
        if (kb - kb.round()).abs() < 0.05 {
            format!("{:.0} KB/s", kb.round())
        } else {
            format!("{kb:.1} KB/s")
        }
    } else {
        format!("{bytes_per_second} B/s")
    }
}

/// 校验值的中间省略写法：`9f2c81aa 3be0…07e4e41a`。短于 20 位时原样返回。
pub fn checksum_short(hex: &str) -> String {
    if hex.len() <= 20 || !hex.is_ascii() {
        return hex.to_owned();
    }
    format!("{} {}…{}", &hex[..8], &hex[8..12], &hex[hex.len() - 8..])
}

/// 任务的来源：磁力链接、种子文件，其余为地址的主机。
pub fn source(url: &hs_m3u8_core::Url) -> String {
    match url.scheme() {
        "magnet" => tr!("磁力链接", "磁力連結", "Magnet link").to_owned(),
        "file" => tr!("种子文件", "種子檔案", "Torrent file").to_owned(),
        _ => url.host_str().unwrap_or_default().to_owned(),
    }
}

/// 优先显示来源页的主机，避免将媒体 CDN 当作来源网站。扩展交接的任务另标明浏览器。
pub fn task_source(spec: &solen_app::TaskSpec) -> String {
    let host = spec
        .source_page
        .as_ref()
        .and_then(|u| u.host_str())
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| source(&spec.url));
    match spec.source_browser {
        Some(browser) if !host.is_empty() => format!("{} · {host}", browser.display_name()),
        Some(browser) => browser.display_name().to_owned(),
        None => host,
    }
}

/// 从流媒体地址可辨认的清单种类；无法仅凭地址确认时为 [`StreamKind::Generic`]，避免把无 `.mpd` 扩展名的
/// DASH 误标为 HLS。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Dash,
    Hls,
    Generic,
}

impl StreamKind {
    /// 列表、详情与流选项中的简短种类标签。
    pub fn label(self) -> &'static str {
        match self {
            StreamKind::Dash => "DASH",
            StreamKind::Hls => "HLS",
            StreamKind::Generic => tr!("视频流", "影音串流", "Stream"),
        }
    }
}

/// 由流媒体地址判断清单种类（`.mpd` 或含 `format=mpd` 为 DASH，`.m3u8` 或含 `format=m3u8` 为 HLS，其余为通用流媒体）。
pub fn stream_kind(url: &hs_m3u8_core::Url) -> StreamKind {
    let Some(last) = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
    else {
        return StreamKind::Generic;
    };
    let lower = last.to_ascii_lowercase();
    if lower.ends_with(".mpd") || lower.contains("format=mpd") {
        StreamKind::Dash
    } else if lower.ends_with(".m3u8") || lower.contains("format=m3u8") {
        StreamKind::Hls
    } else {
        StreamKind::Generic
    }
}

/// 字节数：1000 进制，保留一位小数（`812 B`、`1.9 GB`）；四舍五入后到 1000 的进到下一级。
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    while unit < UNITS.len() - 1 && (value * 10.0).round() / 10.0 >= 1000.0 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 时长：不足一小时写 `分:秒`，否则 `时:分:秒`。
pub fn clock(duration: Duration) -> String {
    let total = duration.as_secs();
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// 毫秒时刻（用于关键帧精确裁切区间）：`HH:MM:SS.mmm`（不足一小时写 `MM:SS.mmm`）。
pub fn clock_ms(ms: u64) -> String {
    let frac = ms % 1000;
    let total_secs = ms / 1000;
    let (h, m, s) = (total_secs / 3600, total_secs / 60 % 60, total_secs % 60);
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}.{frac:03}")
    } else {
        format!("{m:02}:{s:02}.{frac:03}")
    }
}

/// 紧凑毫秒时刻（用于主按钮副文等空间紧凑处）：整秒省略 `.000`，非整秒保留毫秒。
pub fn clock_ms_compact(ms: u64) -> String {
    if ms.is_multiple_of(1000) {
        clock(Duration::from_millis(ms))
    } else {
        clock_ms(ms)
    }
}

/// 千分之一帧每秒精度格式化（保留至多三位小数并去除尾随零，如 `23976` → `23.976 fps`、`25000` → `25 fps`、`29970` → `29.97 fps`）。
pub fn frame_rate_milli(milli: u32) -> String {
    let whole = milli / 1000;
    let rem = milli % 1000;
    if rem == 0 {
        format!("{whole} fps")
    } else if rem.is_multiple_of(100) {
        format!("{whole}.{} fps", rem / 100)
    } else if rem.is_multiple_of(10) {
        format!("{whole}.{:02} fps", rem / 10)
    } else {
        format!("{whole}.{rem:03} fps")
    }
}

/// 浮点帧率按千分之一 fps 精度格式化。
pub fn frame_rate_f64(fps: f64) -> Option<String> {
    if !fps.is_finite() || fps <= 0.0 {
        return None;
    }
    let milli = (fps * 1000.0).round();
    if !(1.0..=1_000_000.0).contains(&milli) {
        return None;
    }
    Some(frame_rate_milli(milli as u32))
}

/// 视频色彩动态范围显式标签（`None` 或 `"SDR"` 显式标为 `"SDR"`，HDR 标明具体制式如 `"HDR10 (PQ)"`、`"HLG"`、`"Dolby Vision"`）。
pub fn video_range_label(range: Option<&str>) -> String {
    let Some(raw) = range.map(str::trim).filter(|s| !s.is_empty()) else {
        return "SDR".to_owned();
    };
    if raw.eq_ignore_ascii_case("sdr") {
        "SDR".to_owned()
    } else if raw.eq_ignore_ascii_case("pq") {
        "HDR10 (PQ)".to_owned()
    } else if raw.eq_ignore_ascii_case("hlg") {
        "HLG".to_owned()
    } else if raw.eq_ignore_ascii_case("dovi") || raw.eq_ignore_ascii_case("dolby vision") {
        "Dolby Vision".to_owned()
    } else {
        raw.to_uppercase()
    }
}

/// 时长（剩余时间等）：向上取整到秒，只写最大的两级（`42 秒`、`3 分 10 秒`、`1 小时 2 分`）。
pub fn duration(duration: Duration) -> String {
    let total = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        tr_format!("{h} 小时 {m} 分", "{h} 小時 {m} 分", "{h} h {m} min")
    } else if m > 0 {
        tr_format!("{m} 分 {s} 秒", "{m} 分 {s} 秒", "{m} min {s} s")
    } else {
        tr_format!("{s} 秒", "{s} 秒", "{s} s")
    }
}

/// 码率：bit/s 写成 Mbps（一位小数）或 kbps（整数）；四舍五入后到 1000 kbps 的写成 Mbps。
pub fn bitrate(bits_per_second: u64) -> String {
    let kbps = (bits_per_second as f64 / 1e3).round();
    if kbps >= 1000.0 {
        format!("{:.1} Mbps", bits_per_second as f64 / 1e6)
    } else {
        format!("{kbps:.0} kbps")
    }
}

/// 照变体的码率（BANDWIDTH，播放列表里写的峰值）与时长估的大小的上限：`至多约 1.9 GB`。
pub fn size_bound(bits_per_second: u64, duration: Duration) -> String {
    let size = (bits_per_second as f64 * duration.as_secs_f64() / 8.0) as u64;
    tr_format!("至多约 {}", "至多約 {}", "Up to about {}", bytes(size))
}

/// 一档清晰度的实际画质简称：有分辨率时按短边写（如 `1080p`、`1080p60`、`2160p HLG`），否则为码率，都没有时为序
/// 号。
pub fn variant(v: &VariantInfo) -> String {
    let base = match (v.resolution, v.bandwidth) {
        (Some(r), _) => {
            let side = r.width.min(r.height);
            let fps = v
                .frame_rate
                .filter(|&rate| rate > 30_500)
                .map_or_else(String::new, |rate| format!("{}", (rate + 500) / 1000));
            format!("{side}p{fps}")
        }
        (None, Some(bw)) => bitrate(bw),
        (None, None) => tr_format!("第 {} 档", "第 {} 檔", "Quality {}", v.index + 1),
    };
    match v
        .video_range
        .as_deref()
        .filter(|range| !range.eq_ignore_ascii_case("SDR"))
    {
        Some(range) => format!("{base} {range}"),
        None => base,
    }
}

/// 变体 `CODECS` 中识别出的视频编码简称。
pub fn variant_codec(v: &VariantInfo) -> Option<&'static str> {
    v.codecs.iter().find_map(|codec| {
        let family = codec.split('.').next().unwrap_or("");
        if family.eq_ignore_ascii_case("avc1") || family.eq_ignore_ascii_case("avc3") {
            Some("H.264")
        } else if family.eq_ignore_ascii_case("hvc1") || family.eq_ignore_ascii_case("hev1") {
            Some("HEVC")
        } else if family.eq_ignore_ascii_case("vp09") || family.eq_ignore_ascii_case("vp9") {
            Some("VP9")
        } else if family.eq_ignore_ascii_case("av01") {
            Some("AV1")
        } else {
            None
        }
    })
}

/// 路径：在 Unix 上把主目录 `home` 下的子路径写成 `~/…`，但恰好等于主目录本身时直接显示可读完整路径
/// （避免只露出孤立的 `~`），Windows 上保留完整原生路径。
pub fn path(path: &Path, home: Option<&Path>) -> String {
    if cfg!(windows) {
        return path.display().to_string();
    }
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => path.display().to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// 展示包含文件名的路径：保留完整文件名，只在父目录较长时对父目录做中间省略。
pub fn path_keep_filename(file_path: &Path, home: Option<&Path>, max_dir_chars: usize) -> String {
    let full = path(file_path, home);
    let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
        return full;
    };
    let Some(parent) = file_path.parent() else {
        return full;
    };
    if parent.as_os_str().is_empty() {
        return full;
    }
    let dir_display = path(parent, home);
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let dir_trimmed = dir_display.trim_end_matches(['/', '\\']);
    let dir_chars: Vec<char> = dir_trimmed.chars().collect();
    if dir_chars.len() <= max_dir_chars || max_dir_chars < 8 {
        if dir_trimmed.is_empty() {
            return format!("{sep}{file_name}");
        }
        return format!("{dir_trimmed}{sep}{file_name}");
    }
    let head = max_dir_chars / 2;
    let tail = max_dir_chars.saturating_sub(head + 1);
    let prefix: String = dir_chars[..head].iter().collect();
    let suffix: String = dir_chars[dir_chars.len().saturating_sub(tail)..]
        .iter()
        .collect();
    format!("{prefix}…{suffix}{sep}{file_name}")
}

/// 对过长的文件名或动态名称做中间省略，保留开头辨识字与尾部编号/扩展名。
pub fn middle_ellipsis(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return text.to_owned();
    }
    let tail = (max_chars / 2).min(12);
    let head = max_chars.saturating_sub(tail + 1);
    let prefix: String = chars[..head].iter().collect();
    let suffix: String = chars[chars.len().saturating_sub(tail)..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// 插件安装的这一步在做什么，下载的带字节进度，如「下载依赖库 · 12 MB / 30 MB（40%）」；还没收到字节时为
/// 「正在连接」。
pub fn plugin_install(progress: &InstallProgress) -> String {
    let (doing, downloading) = match progress.stage {
        InstallStage::Preparing => (tr!("准备", "準備", "Preparing"), false),
        InstallStage::Runtime => (
            tr!(
                "解压插件运行时",
                "解壓外掛執行環境",
                "Unpacking plugin runtime"
            ),
            false,
        ),
        InstallStage::Package => (tr!("下载插件包", "下載外掛包", "Downloading plugin"), true),
        InstallStage::Dependencies => (
            tr!("下载依赖库", "下載相依套件", "Downloading dependencies"),
            true,
        ),
        InstallStage::Setup => (
            tr!("安装依赖库", "安裝相依套件", "Installing dependencies"),
            false,
        ),
        InstallStage::Checking => (tr!("检查插件", "檢查外掛", "Checking plugin"), false),
    };
    let amount = match progress.total {
        // 下载的还没收到字节：大小来自索引或锁文件，先知道
        _ if downloading && progress.bytes == 0 => {
            tr!(" · 正在连接…", " · 正在連接…", " · Connecting…").to_owned()
        }
        Some(0) => String::new(),
        Some(total) => tr_format!(
            " · {} / {}（{}%）",
            " · {} / {}（{}%）",
            " · {} / {} ({}%)",
            bytes(progress.bytes),
            bytes(total),
            progress.bytes.min(total) * 100 / total
        ),
        None if progress.bytes > 0 => format!(" · {}", bytes(progress.bytes)),
        None => "…".to_owned(),
    };
    format!("{doing}{amount}")
}

/// 一类失败怎么写。
pub struct FailureText {
    /// 简写：状态码或种类，圆盘里的大字
    pub short: String,
    /// 原因，一句话
    pub reason: &'static str,
    /// 怎么办；原因要看错误原文的为 None
    pub advice: Option<&'static str>,
}

pub fn failure(kind: FailureKind) -> FailureText {
    let (short, reason, advice) = match kind {
        FailureKind::Status(code) => {
            let (reason, advice) = match code {
                403 => (
                    tr!(
                        "服务器拒绝了请求",
                        "伺服器拒絕了請求",
                        "The server rejected the request"
                    ),
                    tr!(
                        "请检查此任务的代理设置，或补充 Referer、Cookie 后重试",
                        "請檢查此任務的代理設定，或補上 Referer、Cookie 後重試",
                        "Check this task’s proxy or supply the Referer or Cookie header and retry."
                    ),
                ),
                401 => (
                    tr!(
                        "服务器拒绝了请求",
                        "伺服器拒絕了請求",
                        "The server rejected the request"
                    ),
                    tr!(
                        "可能缺少 Referer 或 Cookie。在浏览器的开发者工具中对该视频的请求选择「复制为 cURL」，再点「粘贴 curl 并重试」",
                        "可能缺少 Referer 或 Cookie。在瀏覽器的開發者工具中對該影片的請求選擇「複製為 cURL」，再點「貼上 curl 並重試」",
                        "The Referer or Cookie header may be missing. In your browser’s developer tools, choose “Copy as cURL” for the video request, then select “Paste cURL and retry”."
                    ),
                ),
                404 => (
                    tr!("未找到该地址", "找不到該位址", "Resource not found"),
                    tr!(
                        "请检查链接是否正确，或稍后重试。",
                        "請檢查連結是否正確，或稍後重試。",
                        "Check the link or try again later."
                    ),
                ),
                410 => (
                    tr!(
                        "服务器上已没有这个地址",
                        "伺服器上已沒有這個位址",
                        "The address is no longer available"
                    ),
                    tr!(
                        "链接可能已过期，请重新获取链接",
                        "連結可能已過期，請重新獲取連結",
                        "The link may have expired. Get a new link and try again."
                    ),
                ),
                _ => (
                    tr!(
                        "服务器没有正常回应",
                        "伺服器沒有正常回應",
                        "Unexpected server response"
                    ),
                    tr!("请稍后重试", "請稍後重試", "Try again later."),
                ),
            };
            return FailureText {
                short: code.to_string(),
                reason,
                advice: Some(advice),
            };
        }
        FailureKind::Network => (
            tr!("网络", "網路", "Network"),
            tr!(
                "无法连接服务器或传输中断",
                "無法連接伺服器或傳輸中斷",
                "Could not connect or the transfer was interrupted"
            ),
            Some(tr!(
                "请检查网络或代理后重试",
                "請檢查網路或代理後重試",
                "Check your network or proxy and try again."
            )),
        ),
        FailureKind::Certificate => (
            tr!("证书", "憑證", "Certificate"),
            tr!(
                "服务器的证书不受信任",
                "伺服器的憑證不受信任",
                "The server certificate is untrusted"
            ),
            None,
        ),
        FailureKind::Disk => (
            tr!("磁盘", "磁碟", "Disk"),
            tr!(
                "读写本机文件出错",
                "讀寫本機檔案出錯",
                "Could not read or write a local file"
            ),
            Some(tr!(
                "请检查可用空间、权限与磁盘是否连接，再重试",
                "請檢查可用空間、權限與磁碟是否連接，再重試",
                "Check free space, permissions and the drive connection, then retry."
            )),
        ),
        FailureKind::OutputTaken => (
            tr!("已存在", "已存在", "Exists"),
            tr!(
                "保存位置已有同名的文件或文件夹",
                "儲存位置已有同名的檔案或資料夾",
                "A file or folder with this name already exists"
            ),
            Some(tr!(
                "移走或改名后重试",
                "移走或改名後重試",
                "Move or rename it and try again."
            )),
        ),
        FailureKind::SourceChanged => (
            tr!("不符", "不符", "Mismatch"),
            tr!(
                "来源与已下载的内容接不上",
                "來源與已下載的內容不符",
                "The source no longer matches the downloaded data"
            ),
            Some(tr!(
                "点播需要放弃后重新下载，直播可以写出已录的内容",
                "點播需要放棄後重新下載，直播可以輸出已錄的內容",
                "Discard and restart on-demand downloads. For live streams, you can save the recording so far."
            )),
        ),
        FailureKind::Malformed => (
            tr!("内容", "內容", "Content"),
            tr!(
                "取到的不是视频内容",
                "取到的不是影片內容",
                "The response did not contain video"
            ),
            Some(tr!(
                "可能是错误页或登录页，通常需要补充 Cookie",
                "可能是錯誤頁或登入頁，通常需要補充 Cookie",
                "This may be a login or error page. Try adding a Cookie header."
            )),
        ),
        FailureKind::Stalled => (
            tr!("停滞", "停滯", "Stalled"),
            tr!(
                "直播长时间没有新内容",
                "直播長時間沒有新內容",
                "No new content from the live stream"
            ),
            Some(tr!(
                "可以写出已录的内容，或继续录制",
                "可以輸出已錄的內容，或繼續錄製",
                "Save the recording so far or resume recording."
            )),
        ),
        FailureKind::Mp4Unsupported => (
            tr!("不兼容", "不相容", "Format"),
            tr!(
                "内容无法写入 MP4",
                "內容無法寫入 MP4",
                "This content cannot be saved as MP4"
            ),
            Some(tr!(
                "可以改存本地 HLS，已下载的内容保留",
                "可以改存本地 HLS，已下載的內容保留",
                "Switch to local HLS to keep your downloaded data."
            )),
        ),
        FailureKind::NotExpected => (
            tr!("已变", "已變", "Changed"),
            tr!(
                "地址对应的文件已变更",
                "位址對應的檔案已變更",
                "The file at this address has changed"
            ),
            Some(tr!(
                "链接可能已过期或登录失效，请更新请求头，或重新获取链接",
                "連結可能已過期或登入失效，請更新請求標頭，或重新獲取連結",
                "The link or login may have expired. Update the headers or get a new link."
            )),
        ),
        FailureKind::NothingToWrite => (
            tr!("无内容", "無內容", "Empty"),
            tr!(
                "没有可写出的已录内容",
                "沒有可輸出的已錄內容",
                "No recording to save"
            ),
            Some(tr!(
                "继续录制后再写出",
                "繼續錄製後再輸出",
                "Resume recording before saving."
            )),
        ),
        FailureKind::Unsupported => (
            tr!("不支持", "不支援", "Unsupported"),
            tr!(
                "不支持这个来源",
                "不支援這個來源",
                "This source is unsupported"
            ),
            None,
        ),
        FailureKind::Unrecoverable => (
            tr!("失败", "失敗", "Failed"),
            tr!("任务无法继续", "任務無法繼續", "This task cannot resume"),
            None,
        ),
        FailureKind::CloudLogin => (
            tr!("登录", "登入", "Sign in"),
            tr!(
                "云离线插件尚未绑定或登录已失效",
                "雲離線外掛尚未綁定或登入已失效",
                "Cloud plugin not bound or session expired"
            ),
            Some(tr!(
                "绑定已登录的云离线插件或重新登录后继续",
                "綁定已登入的雲離線外掛或重新登入後繼續",
                "Bind a signed-in cloud plugin or sign in again to resume."
            )),
        ),
        FailureKind::CloudQuota => (
            tr!("额度", "額度", "Quota"),
            tr!(
                "云离线账号额度已用完",
                "雲離線帳號額度已用完",
                "Cloud offload quota exhausted"
            ),
            Some(tr!(
                "离线次数、空间或流量恢复后重试，或改用本机 BT",
                "離線次數、空間或流量恢復後重試，或改用本機 BT",
                "Retry when your quota, storage or bandwidth resets, or use local BitTorrent."
            )),
        ),
        FailureKind::CloudFailed => (
            tr!("云端", "雲端", "Cloud"),
            tr!(
                "云端离线下载未完成",
                "雲端離線下載未完成",
                "Cloud offload did not finish"
            ),
            None,
        ),
        FailureKind::CloudApi => (
            tr!("接口", "介面", "API"),
            tr!(
                "无法识别云离线服务返回的内容",
                "無法識別雲離線服務回傳的內容",
                "Unexpected response from cloud service"
            ),
            Some(tr!(
                "请更新云离线插件，或改用本机 BT",
                "請更新雲離線外掛，或改用本機 BT",
                "Update the cloud plugin or use local BitTorrent."
            )),
        ),
        FailureKind::Integrity => (
            tr!("校验", "驗證", "Verify"),
            tr!(
                "下载的文件未通过校验",
                "下載的檔案未通過驗證",
                "File verification failed"
            ),
            Some(tr!(
                "损坏的文件已删除，重试时重新下载",
                "損壞的檔案已刪除，重試時重新下載",
                "The damaged file was deleted. Retry to download it again."
            )),
        ),
        FailureKind::WebLogin => (
            tr!("登录", "登入", "Sign in"),
            tr!("网站要求登录", "網站要求登入", "This site requires sign-in"),
            Some(tr!(
                "登录网站后把 Cookie 加入请求头，或在插件设置中选择已登录的浏览器；使用代理时可更换节点",
                "登入網站後把 Cookie 加入請求標頭，或在外掛設定中選擇已登入的瀏覽器；使用代理時可更換節點",
                "Sign in and add a Cookie header or select a signed-in browser in plugin settings. If using a proxy, try another server."
            )),
        ),
        FailureKind::WebGeo => (
            tr!("地区", "地區", "Region"),
            tr!(
                "网站限制了访问地区",
                "網站限制了訪問地區",
                "Access is restricted in your region"
            ),
            Some(tr!(
                "更换代理节点后重试",
                "更換代理節點後重試",
                "Switch proxy servers and retry."
            )),
        ),
        FailureKind::WebCookies(_) => (
            "Cookie",
            tr!(
                "无法读取浏览器的登录信息",
                "無法讀取瀏覽器的登入資訊",
                "Could not read browser sign-in data"
            ),
            None,
        ),
        FailureKind::WebCookiesDenied => (
            tr!("权限", "權限", "Access"),
            tr!(
                "没有权限读取浏览器的登录信息",
                "沒有權限讀取瀏覽器的登入資訊",
                "Permission to read browser sign-in data was denied"
            ),
            None,
        ),
        FailureKind::WebBlocked => (
            tr!("拦截", "攔截", "Blocked"),
            tr!(
                "网站拦截了请求",
                "網站攔截了請求",
                "The site blocked the request"
            ),
            Some(tr!(
                "使用代理时请更换节点或改为直连；直连时可能需要登录，或更新解析插件后重试",
                "使用代理時請更換節點或改為直接連線；直接連線時可能需要登入，或更新解析外掛後重試",
                "Try another proxy server or a direct connection. If already connected directly, sign in or update the resolver plugin."
            )),
        ),
        FailureKind::WebExtract => (
            tr!("解析", "解析", "Resolve"),
            tr!("无法解析网页", "無法解析網頁", "Could not resolve the page"),
            Some(tr!(
                "网站可能已改版，请更新解析插件后重试",
                "網站可能已改版，請更新解析外掛後重試",
                "The site may have changed. Update the resolver plugin and retry."
            )),
        ),
        FailureKind::WebGone => (
            tr!("不可用", "不可用", "Unavailable"),
            tr!("视频已不可用", "影片已不可用", "The video is unavailable"),
            Some(tr!(
                "如网页仍可播放，请重新粘贴网页地址",
                "如網頁仍可播放，請重新貼上網頁位址",
                "If it still plays in your browser, paste the page URL again."
            )),
        ),
        FailureKind::WebDenied => (
            tr!("被拒", "被拒", "Denied"),
            tr!(
                "网站拒绝了下载地址",
                "網站拒絕了下載位址",
                "The site rejected the download URL"
            ),
            Some(tr!(
                "重试时重新解析；需要登录的视频请在请求头中补充 Cookie",
                "重試時重新解析；需要登入的影片請在請求標頭中補充 Cookie",
                "Retry to get a new URL. For private videos, add a Cookie header."
            )),
        ),
        FailureKind::WebChanged => (
            tr!("画质", "畫質", "Quality"),
            tr!(
                "网站不再提供所选的画质",
                "網站不再提供所選的畫質",
                "The selected quality is no longer available"
            ),
            Some(tr!(
                "请重试；仍然失败时重新粘贴网页地址",
                "請重試；仍然失敗時重新貼上網頁位址",
                "Retry or paste the page URL again."
            )),
        ),
        FailureKind::Plugin => (
            tr!("插件", "外掛", "Plugin"),
            tr!(
                "所需插件未就绪或无法运行",
                "所需外掛未就緒或無法執行",
                "The required plugin is unavailable or cannot run"
            ),
            None,
        ),
        FailureKind::Other => (
            tr!("失败", "失敗", "Failed"),
            tr!("发生错误", "發生錯誤", "An error occurred"),
            None,
        ),
    };
    FailureText {
        short: short.to_owned(),
        reason,
        advice,
    }
}

/// 分享率（累计上传与选了的文件的字节数之比），两位小数；要下的为 0 时为「—」。
pub fn ratio(uploaded: u64, wanted: u64) -> String {
    if wanted == 0 {
        "—".to_owned()
    } else {
        format!("{:.2}", uploaded as f64 / wanted as f64)
    }
}

/// 探测结果的说明（不含主机）：时长（直播不写）、几档清晰度、几条另外的音轨、是否直播。
pub fn describe(probe: &Probe) -> Vec<String> {
    let mut parts = Vec::new();
    if !probe.live {
        parts.push(clock(probe_duration(probe)));
    }
    match &probe.master {
        Some(master) => {
            parts.push(tr_format!(
                "{} 档清晰度",
                "{} 檔解析度",
                "Quality options · {}",
                master.variants.len()
            ));
            let audio = master
                .audio
                .iter()
                .filter(|audio| audio.separate && !audio.alternate)
                .count();
            if audio > 0 {
                parts.push(tr_format!(
                    "{audio} 条音轨",
                    "{audio} 條音軌",
                    "Audio tracks · {audio}"
                ));
            }
        }
        None => parts.push(tr!("单一清晰度", "單一解析度", "Single quality").to_owned()),
    }
    if probe.live {
        parts.push(tr!("直播", "直播", "Live").to_owned());
    }
    parts
}

/// 第 0 条轨（所选变体或来源本身）的时长；直播为当前窗口的。
pub fn probe_duration(probe: &Probe) -> Duration {
    probe.tracks.first().map_or(Duration::ZERO, |t| t.duration)
}

/// 输出种类的写法。
pub fn output(kind: solen_app::OutputKind) -> &'static str {
    match kind {
        solen_app::OutputKind::Mp4 => "MP4",
        solen_app::OutputKind::Matroska => "MKV",
        solen_app::OutputKind::Hls => {
            tr!(
                "原格式 (本地 HLS)",
                "原格式 (本地 HLS)",
                "Original (Local HLS)"
            )
        }
        solen_app::OutputKind::Both => tr!("两者", "兩者", "Both"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plugin_install_says_what_it_is_doing_and_where_it_is() {
        let at = |stage, bytes, total| InstallProgress {
            stage,
            bytes,
            total,
        };
        assert_eq!(
            plugin_install(&at(InstallStage::Dependencies, 0, Some(12 << 20))),
            "下载依赖库 · 正在连接…"
        );
        assert_eq!(
            plugin_install(&at(InstallStage::Runtime, 0, None)),
            "解压插件运行时…"
        );
        assert_eq!(
            plugin_install(&at(InstallStage::Dependencies, 3 << 20, Some(12 << 20))),
            format!(
                "下载依赖库 · {} / {}（25%）",
                bytes(3 << 20),
                bytes(12 << 20)
            )
        );
        assert_eq!(
            plugin_install(&at(InstallStage::Setup, 0, None)),
            "安装依赖库…"
        );
    }

    use super::*;

    #[test]
    fn numbers_are_written_for_people() {
        assert_eq!(bytes(812), "812 B");
        assert_eq!(bytes(1_940_000_000), "1.9 GB");
        assert_eq!(bytes(999_949), "999.9 KB");
        assert_eq!(bytes(999_999), "1.0 MB");
        assert_eq!(clock(Duration::from_secs(48 * 60 + 12)), "48:12");
        assert_eq!(clock(Duration::from_secs(3600 + 12 * 60 + 34)), "1:12:34");
        assert_eq!(duration(Duration::from_secs(42)), "42 秒");
        assert_eq!(duration(Duration::from_secs(190)), "3 分 10 秒");
        assert_eq!(duration(Duration::from_secs(3720)), "1 小时 2 分");
        assert_eq!(duration(Duration::from_millis(600)), "1 秒");
        assert_eq!(bitrate(6_300_000), "6.3 Mbps");
        assert_eq!(bitrate(128_000), "128 kbps");
        assert_eq!(bitrate(999_499), "999 kbps");
        assert_eq!(bitrate(999_999), "1.0 Mbps");
        assert_eq!(
            size_bound(8_000_000, Duration::from_secs(10)),
            "至多约 10.0 MB"
        );
    }

    #[test]
    fn paths_under_home_are_shortened() {
        if cfg!(windows) {
            let home = Path::new(r"C:\Users\a");
            assert_eq!(
                path(Path::new(r"C:\Users\a\Solen\data"), Some(home)),
                r"C:\Users\a\Solen\data"
            );
            assert_eq!(path(Path::new(r"D:\Videos"), Some(home)), r"D:\Videos");
        } else {
            let home = Path::new("/Users/a");
            assert_eq!(path(Path::new("/Users/a/Movies"), Some(home)), "~/Movies");
            assert_eq!(path(Path::new("/Users/a"), Some(home)), "/Users/a");
            assert_eq!(path(Path::new("/Volumes/x"), Some(home)), "/Volumes/x");
            assert_eq!(path(Path::new("/Users/a/Movies"), None), "/Users/a/Movies");
            assert_eq!(
                path_keep_filename(
                    Path::new("/Users/a/very/long/nested/media/archive/Second Contact — Solen.mp4"),
                    Some(home),
                    18
                ),
                "~/very/lo…/archive/Second Contact — Solen.mp4"
            );
            assert_eq!(
                path_keep_filename(
                    Path::new("/Users/a/Second Contact — Solen.mp4"),
                    Some(home),
                    24
                ),
                "/Users/a/Second Contact — Solen.mp4"
            );
        }
    }

    #[test]
    fn variant_shows_short_side_high_frame_rate_hdr_and_codec() {
        let make = |width, height, fps, range: Option<&str>, codecs: &[&str]| VariantInfo {
            name: None,
            roles: Vec::new(),
            index: 0,
            bandwidth: Some(4_000_000),
            resolution: Some(hs_m3u8_core::hls::Resolution { width, height }),
            frame_rate: fps,
            codecs: codecs.iter().map(|s| (*s).to_owned()).collect(),
            video_range: range.map(str::to_owned),
            audio_group: None,
            subtitle_group: None,
            key: hs_m3u8_core::hls::VariantKey::Stable {
                id: "v0".to_owned(),
                audio_group: None,
                occurrence: 0,
            },
        };
        assert_eq!(
            variant(&make(
                1920,
                1080,
                Some(29_970),
                Some("SDR"),
                &["avc1.640028"]
            )),
            "1080p"
        );
        assert_eq!(
            variant(&make(
                1080,
                1920,
                Some(60_000),
                Some("PQ"),
                &["hvc1.2.4.L150"]
            )),
            "1080p60 PQ"
        );
        assert_eq!(
            variant_codec(&make(1920, 1080, None, None, &["avc1.640028", "mp4a.40.2"])),
            Some("H.264")
        );
        assert_eq!(
            variant_codec(&make(1920, 1080, None, None, &["av01.0.08M.08"])),
            Some("AV1")
        );
        assert_eq!(
            variant_codec(&make(1920, 1080, None, None, &["vp09.00.41.08"])),
            Some("VP9")
        );
        assert_eq!(frame_rate_milli(23_976), "23.976 fps");
        assert_eq!(frame_rate_milli(25_000), "25 fps");
        assert_eq!(frame_rate_milli(29_970), "29.97 fps");
        assert_eq!(frame_rate_milli(59_940), "59.94 fps");
        assert_eq!(frame_rate_f64(23.976).as_deref(), Some("23.976 fps"));
        assert_eq!(video_range_label(None), "SDR");
        assert_eq!(video_range_label(Some("sdr")), "SDR");
        assert_eq!(video_range_label(Some("PQ")), "HDR10 (PQ)");
        assert_eq!(video_range_label(Some("HLG")), "HLG");
        assert_eq!(clock_ms(3_040), "00:03.040");
        assert_eq!(clock_ms(3_661_500), "01:01:01.500");
    }

    #[test]
    fn stream_kind_detects_mpd_ams_manifest_m3u8_and_avoids_guessing_hls() {
        let parse = |s: &str| hs_m3u8_core::Url::parse(s).unwrap();
        assert_eq!(
            stream_kind(&parse("https://a.example/v/manifest.mpd?t=1")),
            StreamKind::Dash
        );
        assert_eq!(
            stream_kind(&parse(
                "https://a.example/video.ism/manifest(format=mpd-time-csf)"
            )),
            StreamKind::Dash
        );
        assert_eq!(
            stream_kind(&parse("https://a.example/v/master.m3u8")),
            StreamKind::Hls
        );
        assert_eq!(
            stream_kind(&parse(
                "https://a.example/video.ism/manifest(format=m3u8-cmaf)"
            )),
            StreamKind::Hls
        );
        assert_eq!(
            stream_kind(&parse("https://a.example/live/12345")),
            StreamKind::Generic
        );
    }

    #[test]
    fn middle_ellipsis_preserves_head_and_suffix_for_long_names() {
        assert_eq!(middle_ellipsis("short 2.mp4", 24), "short 2.mp4");
        let long = "Syntax - Morphosyntax_ Crash Course Linguistics #3 2.mp4";
        let shortened = middle_ellipsis(long, 24);
        assert_eq!(shortened.chars().count(), 24);
        assert!(shortened.starts_with("Syntax - Mo"));
        assert!(shortened.ends_with("cs #3 2.mp4"));
        assert!(shortened.contains('…'));

        let cjk = "十分钟速成课语言学句法形态学第三集高清完整版 2.mp4";
        let cjk_short = middle_ellipsis(cjk, 18);
        assert_eq!(cjk_short.chars().count(), 18);
        assert!(cjk_short.ends_with("2.mp4"));
    }

    #[test]
    fn http_404_and_410_failure_messages_are_distinct() {
        let not_found = failure(FailureKind::Status(404));
        let gone = failure(FailureKind::Status(410));
        assert_eq!(not_found.short, "404");
        assert_eq!(gone.short, "410");
        assert_ne!(not_found.reason, gone.reason);
        assert_ne!(not_found.advice, gone.advice);
        assert_eq!(not_found.reason, "未找到该地址");
        assert_eq!(not_found.advice, Some("请检查链接是否正确，或稍后重试。"));
        assert_eq!(gone.reason, "服务器上已没有这个地址");
    }
}
