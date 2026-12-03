//! 界面上数字与路径的写法。

use std::path::Path;
use std::time::Duration;

use crate::widgets::Step;
use hs_dlx_app::FailureKind;
use hs_dlx_app::ytdlp::{InstallProgress, Stage};
use hs_m3u8_core::{Probe, VariantInfo};

/// 在运行的任务数 `running` 与合计速度 `speed`（字节每秒）：「2 个进行中 · ↓ 18.4 MB/s」；没有在运行的任务时为 None。
pub fn activity(running: usize, speed: f64) -> Option<String> {
    (running > 0).then(|| format!("{running} 个进行中 · ↓ {}/s", bytes(speed as u64)))
}

/// 任务的来源：磁力链接、种子文件，其余为地址的主机。
pub fn source(url: &hs_m3u8_core::Url) -> String {
    match url.scheme() {
        "magnet" => "磁力链接".to_owned(),
        "file" => "种子文件".to_owned(),
        _ => url.host_str().unwrap_or_default().to_owned(),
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

/// 时长（剩余时间等）：向上取整到秒，只写最大的两级（`42 秒`、`3 分 10 秒`、`1 小时 2 分`）。
pub fn duration(duration: Duration) -> String {
    let total = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h} 小时 {m} 分")
    } else if m > 0 {
        format!("{m} 分 {s} 秒")
    } else {
        format!("{s} 秒")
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
    format!("至多约 {}", bytes(size))
}

/// 一档清晰度的简称：有分辨率时为高度（如 1080p），否则为码率，都没有时为它在主播放列表里的序号。
pub fn variant(v: &VariantInfo) -> String {
    match (v.resolution, v.bandwidth) {
        (Some(r), _) => format!("{}p", r.height),
        (None, Some(bw)) => bitrate(bw),
        (None, None) => format!("第 {} 档", v.index + 1),
    }
}

/// 路径：在主目录 `home` 下的写成 `~/…`。
pub fn path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// 网页视频组件安装的这一步在做什么，下载的带字节进度，如「下载 Python · 12 MB / 30 MB（40%）」；还没收到字节时为
/// 「正在连接」。
pub fn web_install(progress: &InstallProgress) -> String {
    let (doing, downloading) = match progress.stage {
        Stage::Preparing => ("准备", false),
        Stage::Waiting => ("等待正在进行的解析完成", false),
        Stage::Python => ("解压 Python", false),
        Stage::QuickJs => ("解压 QuickJS-NG", false),
        Stage::Resolving => ("查询 yt-dlp 的版本与依赖", false),
        Stage::YtDlp => ("下载 yt-dlp 与依赖", true),
        Stage::Setup => ("安装 yt-dlp", false),
        Stage::Checking => ("检查已安装的组件", false),
    };
    let amount = match progress.total {
        // 下载的还没收到字节：大小来自索引，先知道
        _ if downloading && progress.bytes == 0 => " · 正在连接…".to_owned(),
        Some(0) => String::new(),
        Some(total) => format!(
            " · {} / {}（{}%）",
            bytes(progress.bytes),
            bytes(total),
            progress.bytes.min(total) * 100 / total
        ),
        None if progress.bytes > 0 => format!(" · {}", bytes(progress.bytes)),
        None => "…".to_owned(),
    };
    format!("{doing}{amount}")
}

/// 网页视频组件安装的几步（解出随应用带的、下载 yt-dlp、安装、检查）各到了哪里：这一步之前的做完了、之后的还没做。
pub fn web_install_steps(progress: &InstallProgress) -> Vec<(gpui_kit::SharedString, Step)> {
    let at = match progress.stage {
        Stage::Preparing | Stage::Waiting => None,
        Stage::Python | Stage::QuickJs => Some(0),
        Stage::Resolving | Stage::YtDlp => Some(1),
        Stage::Setup => Some(2),
        Stage::Checking => Some(3),
    };
    [
        "解压 Python 与 QuickJS-NG",
        "下载 yt-dlp",
        "安装 yt-dlp",
        "检查",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, label)| {
        let step = match at {
            Some(at) if index < at => Step::Done,
            Some(at) if index == at => Step::Now,
            Some(_) | None => Step::Waiting,
        };
        (label.into(), step)
    })
    .collect()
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
                401 | 403 => (
                    "服务器拒绝了请求",
                    "可能缺少 Referer 或 Cookie。在浏览器的开发者工具中对该视频的请求选择「复制为 cURL」，再点\
                     「粘贴 curl 并重试」",
                ),
                404 | 410 => ("服务器上已没有这个地址", "链接可能已过期，请重新获取链接"),
                _ => ("服务器没有正常回应", "请稍后重试"),
            };
            return FailureText {
                short: code.to_string(),
                reason,
                advice: Some(advice),
            };
        }
        FailureKind::Network => (
            "网络",
            "无法连接服务器或传输中断",
            Some("请检查网络或代理后重试"),
        ),
        FailureKind::Certificate => ("证书", "服务器的证书不受信任", None),
        FailureKind::Disk => (
            "磁盘",
            "读写本机文件出错",
            Some("请检查可用空间、权限与磁盘是否连接，再重试"),
        ),
        FailureKind::OutputTaken => (
            "已存在",
            "保存位置已有同名的文件或文件夹",
            Some("移走或改名后重试"),
        ),
        FailureKind::SourceChanged => (
            "不符",
            "来源与已下载的内容接不上",
            Some("点播需要放弃后重新下载，直播可以写出已录的内容"),
        ),
        FailureKind::Malformed => (
            "内容",
            "取到的不是视频内容",
            Some("可能是错误页或登录页，通常需要补充 Cookie"),
        ),
        FailureKind::Stalled => (
            "停滞",
            "直播长时间没有新内容",
            Some("可以写出已录的内容，或继续录制"),
        ),
        FailureKind::Mp4Unsupported => (
            "不兼容",
            "内容无法写入 MP4",
            Some("可以改存本地 HLS，已下载的内容保留"),
        ),
        FailureKind::NotExpected => (
            "已变",
            "地址对应的文件已变更",
            Some("链接可能已过期或登录失效，请更新请求头，或重新获取链接"),
        ),
        FailureKind::NothingToWrite => ("无内容", "没有可写出的已录内容", Some("继续录制后再写出")),
        FailureKind::Unsupported => ("不支持", "不支持这个来源", None),
        FailureKind::Unrecoverable => ("失败", "任务无法继续", None),
        FailureKind::CloudLogin => ("登录", "PikPak 的登录已失效", Some("重新登录后重试")),
        FailureKind::CloudQuota => (
            "额度",
            "PikPak 的额度已用完",
            Some("离线次数、空间或流量恢复后重试，或改用本机 BT"),
        ),
        FailureKind::CloudFailed => ("云端", "PikPak 离线下载未完成", None),
        FailureKind::CloudApi => (
            "接口",
            "无法识别 PikPak 返回的内容",
            Some("请升级应用，或改用本机 BT"),
        ),
        FailureKind::Integrity => (
            "校验",
            "下载的文件未通过校验",
            Some("损坏的文件已删除，重试时重新下载"),
        ),
        FailureKind::WebLogin => (
            "登录",
            "网站要求登录",
            Some(
                "登录网站后把 Cookie 加入请求头，或在设置的「网页视频」中选择已登录的浏览器；使用代理时可更换节点",
            ),
        ),
        FailureKind::WebGeo => ("地区", "网站限制了访问地区", Some("更换代理节点后重试")),
        FailureKind::WebCookies => ("Cookie", "无法读取浏览器的登录信息", None),
        FailureKind::WebBlocked => (
            "拦截",
            "网站拦截了请求",
            Some("使用代理时请更换节点或改为直连；直连时可能需要登录，或在设置中更新 yt-dlp"),
        ),
        FailureKind::WebExtract => (
            "解析",
            "无法解析网页",
            Some("网站可能已改版，请在设置中更新 yt-dlp 后重试"),
        ),
        FailureKind::WebGone => (
            "不可用",
            "视频已不可用",
            Some("如网页仍可播放，请重新粘贴网页地址"),
        ),
        FailureKind::WebDenied => (
            "被拒",
            "网站拒绝了下载地址",
            Some("重试时重新解析；需要登录的视频请在请求头中补充 Cookie"),
        ),
        FailureKind::WebChanged => (
            "画质",
            "网站不再提供所选的画质",
            Some("请重试；仍然失败时重新粘贴网页地址"),
        ),
        FailureKind::WebComponents => (
            "组件",
            "网页视频的组件未安装或已损坏",
            Some("在设置中重新安装后重试"),
        ),
        FailureKind::Plugin => (
            "插件",
            "插件无法运行",
            Some("停用该插件或重新安装组件后重试"),
        ),
        FailureKind::Other => ("失败", "发生错误", None),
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
            parts.push(format!("{} 档清晰度", master.variants.len()));
            let audio = master.audio.iter().filter(|audio| audio.separate).count();
            if audio > 0 {
                parts.push(format!("{audio} 条音轨"));
            }
        }
        None => parts.push("单一清晰度".to_owned()),
    }
    if probe.live {
        parts.push("直播".to_owned());
    }
    parts
}

/// 第 0 条轨（所选变体或来源本身）的时长；直播为当前窗口的。
pub fn probe_duration(probe: &Probe) -> Duration {
    probe.tracks.first().map_or(Duration::ZERO, |t| t.duration)
}

/// 输出种类的写法。
pub fn output(kind: hs_dlx_app::OutputKind) -> &'static str {
    match kind {
        hs_dlx_app::OutputKind::Mp4 => "MP4",
        hs_dlx_app::OutputKind::Hls => "本地 HLS",
        hs_dlx_app::OutputKind::Both => "两者",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn web_install_says_what_it_is_doing_and_where_it_is() {
        let at = |stage, bytes, total| InstallProgress {
            stage,
            bytes,
            total,
        };
        assert_eq!(
            web_install(&at(Stage::YtDlp, 0, Some(12 << 20))),
            "下载 yt-dlp 与依赖 · 正在连接…"
        );
        assert_eq!(web_install(&at(Stage::Python, 0, None)), "解压 Python…");
        assert_eq!(
            web_install(&at(Stage::YtDlp, 3 << 20, Some(12 << 20))),
            format!(
                "下载 yt-dlp 与依赖 · {} / {}（25%）",
                bytes(3 << 20),
                bytes(12 << 20)
            )
        );
        assert_eq!(web_install(&at(Stage::Setup, 0, None)), "安装 yt-dlp…");
        let marks: Vec<Step> = web_install_steps(&at(Stage::Resolving, 0, None))
            .into_iter()
            .map(|(_, step)| step)
            .collect();
        assert!(marks == [Step::Done, Step::Now, Step::Waiting, Step::Waiting]);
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
        let home = Path::new("/Users/a");
        assert_eq!(path(Path::new("/Users/a/Movies"), Some(home)), "~/Movies");
        assert_eq!(path(Path::new("/Users/a"), Some(home)), "~");
        assert_eq!(path(Path::new("/Volumes/x"), Some(home)), "/Volumes/x");
        assert_eq!(path(Path::new("/Users/a/Movies"), None), "/Users/a/Movies");
    }
}
