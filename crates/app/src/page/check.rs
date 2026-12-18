//! 探测网页里找到的一条流：照网页引擎里发往它的 Cookie 配好请求头，探测。

use std::time::Duration;

use hs_m3u8_core::{Engine, FileInfo, Proxy, Resource, Source, Url};

use super::found::{Check, StreamMedia};
use super::request::{Cookie, Stream, headers_for};
use crate::naming;

/// 等网页引擎回出 Cookie 最多多久：引擎卡住时不让探测一直挂着。
pub const COOKIE_TIMEOUT: Duration = Duration::from_secs(5);
/// 探测一条流最多多久，到时取消（连同核心在途的请求与重试）：源站不回应时不让后面的一直排着。核心默认连接超时 15
/// 秒、第一次重试前等约 0.5 秒，30 秒容得下一次连接超时后再试一次。
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// 主播放列表最多多少字节：几百档、几百条音轨与字幕的也不到 1 MB。
const PLAYLIST_LIMIT: u64 = 4 * 1024 * 1024;

/// 探测 `stream`，经代理 `proxy`：请求头照网页引擎里会发往它的 `cookies` 配（见 [`headers_for`]；没读出 Cookie 时为
/// 原因，不探测），任务自己的请求头 `own` 盖过配出的同名的。返回结果与没带上的 Cookie 个数。调用方须在 tokio 运行时里。
pub(crate) async fn check(
    engine: &Engine,
    proxy: Proxy,
    preference: hs_m3u8_core::hls::Preference,
    stream: &Stream,
    cookies: Result<Vec<Cookie>, String>,
    own: &[(String, String)],
) -> (Check, usize) {
    let made = match cookies.and_then(|cookies| headers_for(stream, &cookies)) {
        Ok(made) => made,
        Err(reason) => {
            return (
                Check::Failed {
                    reason,
                    headers: None,
                },
                0,
            );
        }
    };
    let headers = overridden(made.headers, own);
    (
        probe_video(engine, proxy, preference, &stream.url, headers).await,
        made.skipped,
    )
}

/// 每个候选只使用为该地址准备的请求头。
pub(crate) async fn probe_video(
    engine: &Engine,
    proxy: Proxy,
    preference: hs_m3u8_core::hls::Preference,
    url: &Url,
    headers: Vec<(String, String)>,
) -> Check {
    let mut source = Source::new(url.clone());
    source.preference = preference;
    source.http.headers.clone_from(&headers);
    source.http.proxy = proxy;
    let probing = async {
        match engine.identify(&source).await.map_err(|e| e.to_string())? {
            Resource::Playlist(probe) => {
                let parts = match &probe.master {
                    Some(_) => listed(engine, &source).await?,
                    None => Vec::new(),
                };
                Ok((StreamMedia::Hls(probe), parts))
            }
            Resource::File(info) => {
                let format = check_video_file(&info, url)?;
                let tracks = super::mp4::inspect(&source, &info).await;
                if tracks == Err(super::Inspection::Protected) {
                    return Err("不支持受保护的媒体".to_owned());
                }
                Ok((
                    StreamMedia::File(Box::new(super::MediaFile {
                        other_video: matches!(format, Some("webm" | "flv" | "mkv" | "ogv"))
                            && !audio_hint(&info, url),
                        info,
                        tracks,
                    })),
                    Vec::new(),
                ))
            }
            Resource::Page { content_type } => {
                Err(format!("返回的是网页（{content_type}），不是视频流"))
            }
        }
    };
    // 超时即丢弃探测，在途的请求随之取消
    match tokio::time::timeout(PROBE_TIMEOUT, probing).await {
        Ok(Ok((media, parts))) => Check::Ready {
            media,
            headers,
            parts,
        },
        Ok(Err(reason)) => Check::Failed {
            reason,
            headers: Some(headers),
        },
        Err(_) => Check::Failed {
            reason: format!("检测超过 {} 秒没有结果，已停止", PROBE_TIMEOUT.as_secs()),
            headers: Some(headers),
        },
    }
}

fn audio_hint(info: &FileInfo, original: &Url) -> bool {
    let m4a = |ext: &str| ext.eq_ignore_ascii_case("m4a");
    [original, &info.url]
        .into_iter()
        .any(|url| naming::url_extension(url).as_deref().is_some_and(m4a))
        || info
            .file_name
            .as_deref()
            .and_then(|n| naming::split_extension(n.trim()).1)
            .is_some_and(m4a)
        || info
            .content_type
            .as_deref()
            .is_some_and(|s| s.trim().to_ascii_lowercase().starts_with("audio/"))
}

/// 判断 `Engine::identify` 认出的文件 `info`（请求地址为 `original`）是不是可作为视频流处理的直链视频文件：
/// 拒绝空文件、媒体分片（`video/mp2t`、`video/iso.segment`）与图片/文本等非媒体响应；通用二进制流或未标类型时
/// 要求文件名或地址路径带视频扩展名。
/// 返回 MIME 明确标识的容器。仅有文件扩展名时允许用户手动选择。
fn check_video_file(info: &FileInfo, original: &Url) -> Result<Option<&'static str>, String> {
    if info.length == Some(0) {
        return Err("视频文件为空".to_owned());
    }
    let mime = info
        .content_type
        .as_deref()
        .and_then(|ct| ct.split(';').next())
        .map(|ct| ct.trim().to_ascii_lowercase());
    match mime.as_deref() {
        Some("video/mp2t" | "video/iso.segment") => {
            Err("这是媒体分片，不是完整的视频文件".to_owned())
        }
        Some(ct)
            if ct.starts_with("video/")
                || matches!(ct, "application/mp4" | "audio/mp4" | "audio/x-m4a") =>
        {
            Ok(naming::video_extension_for_mime(ct))
        }
        None | Some("application/octet-stream" | "binary/octet-stream") => {
            if has_video_extension(info, original) || audio_hint(info, original) {
                Ok(None)
            } else {
                Err("返回的内容不是已知的视频格式".to_owned())
            }
        }
        Some(other) => Err(format!("不是视频文件（{other}）")),
    }
}

/// `info` 的文件名、最终地址或原始地址 `original` 中是否带有常见直链视频扩展名。
fn has_video_extension(info: &FileInfo, original: &Url) -> bool {
    let name_ext = info
        .file_name
        .as_deref()
        .and_then(|name| naming::split_extension(name.trim()).1)
        .is_some_and(naming::is_video_extension);
    let url_ext = |url: &Url| {
        naming::url_extension(url)
            .as_deref()
            .is_some_and(naming::is_video_extension)
    };
    name_ext || url_ext(&info.url) || url_ext(original)
}

/// 主播放列表 `source` 列着的各播放列表的地址。核心的探测结果不含地址，所以再取一次；这一次没成的，下载时也取不到。
async fn listed(engine: &Engine, source: &Source) -> Result<Vec<Url>, String> {
    let fetched = engine
        .fetch(source, PLAYLIST_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&fetched.body);
    Ok(playlists(&text, &fetched.url))
}

/// 主播放列表 `text`（仅对 HLS 主播放列表解析；DASH MPD 为单文件清单，不含子播放列表地址）列着的各播放列表的
/// 地址，相对的按它自己的地址 `base` 解析：不以 `#` 起头的行是各档，`EXT-X-MEDIA` 的 `URI` 是独立的音频与字幕。
///
/// 简化：不替换变量（`EXT-X-DEFINE`），用了变量的认不出是它的一档，多列一条流。核心的探测结果给出地址后改用它的。
fn playlists(text: &str, base: &Url) -> Vec<Url> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    if !trimmed.starts_with("#EXTM3U") {
        return Vec::new();
    }
    text.lines()
        .map(str::trim)
        .filter_map(|line| {
            if let Some(attributes) = line.strip_prefix("#EXT-X-MEDIA:") {
                let (_, rest) = attributes.split_once("URI=\"")?;
                return rest.split_once('"').map(|(uri, _)| uri);
            }
            (!line.is_empty() && !line.starts_with('#')).then_some(line)
        })
        .filter_map(|uri| base.join(uri).ok())
        .collect()
}

/// 重新取打开的地址本身（网页引擎打开它不是网页）时带的请求头：任务自己的 `own`；它没有 Cookie 时补上网页引擎里会
/// 发往这个地址的 `cookies`（顶层导航，同站与否都带；放不进请求头的跳过）。
pub(crate) fn document_headers(
    own: &[(String, String)],
    cookies: &[Cookie],
) -> Vec<(String, String)> {
    let mut headers = own.to_vec();
    let has_cookie = own
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
    if !has_cookie {
        headers.extend(super::request::cookie_pairs(cookies));
    }
    headers
}

/// `made` 里与 `own` 同名（不分大小写）的换成 `own` 的，`own` 里其余的接在后面。
pub(crate) fn overridden(
    made: Vec<(String, String)>,
    own: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = made
        .into_iter()
        .filter(|(name, _)| !own.iter().any(|(mine, _)| mine.eq_ignore_ascii_case(name)))
        .collect();
    headers.extend(own.iter().cloned());
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    #[test]
    fn a_master_playlist_lists_its_variants_and_renditions() {
        let text = "#EXTM3U\r\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"x\",URI=\"audio/index.m3u8?t=1\"\r\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"muxed\"\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1\r\n\
            \r\n\
            https://cdn.example/720.m3u8\r\n";
        let base = Url::parse("https://a.example/v/master.m3u8?k=1").unwrap();
        let listed: Vec<String> = playlists(text, &base)
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            listed,
            [
                "https://a.example/v/audio/index.m3u8?t=1",
                "https://cdn.example/720.m3u8",
            ]
        );
    }

    #[test]
    fn the_task_s_own_headers_win_over_the_page_s() {
        let made = vec![
            pair("Referer", "https://a.example/"),
            pair("User-Agent", "UA"),
            pair("Cookie", "sid=1"),
        ];
        let own = [pair("cookie", "sid=2"), pair("Authorization", "Bearer x")];
        assert_eq!(
            overridden(made, &own),
            [
                pair("Referer", "https://a.example/"),
                pair("User-Agent", "UA"),
                pair("cookie", "sid=2"),
                pair("Authorization", "Bearer x"),
            ]
        );
    }

    #[test]
    fn a_document_gets_the_page_s_cookies_unless_the_task_has_its_own() {
        let cookies = [
            Cookie {
                name: "sid".into(),
                value: "1".into(),
                cross_site: false,
            },
            Cookie {
                name: String::new(),
                value: "x".into(),
                cross_site: true,
            },
        ];
        assert_eq!(
            document_headers(&[pair("Referer", "https://a.example/")], &cookies),
            [
                pair("Referer", "https://a.example/"),
                pair("Cookie", "sid=1")
            ]
        );
        assert_eq!(
            document_headers(&[pair("Cookie", "mine=1")], &cookies),
            [pair("Cookie", "mine=1")]
        );
        assert_eq!(document_headers(&[], &[]), []);
    }

    #[test]
    fn video_file_check_accepts_video_and_rejects_segments_or_non_video() {
        let file =
            |url: &str, ct: Option<&str>, file_name: Option<&str>, length: Option<u64>| FileInfo {
                url: Url::parse(url).unwrap(),
                length,
                accepts_ranges: true,
                etag: None,
                last_modified: None,
                content_type: ct.map(str::to_owned),
                file_name: file_name.map(str::to_owned),
            };
        let orig = Url::parse("https://site.example/play?id=1").unwrap();
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/stream",
                    Some("video/mp4"),
                    None,
                    Some(1024)
                ),
                &orig
            )
            .is_ok()
        );
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/v.webm",
                    Some("application/octet-stream"),
                    None,
                    Some(1024)
                ),
                &orig
            )
            .is_ok()
        );
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/raw",
                    None,
                    Some("clip.mov"),
                    Some(1024)
                ),
                &orig
            )
            .is_ok()
        );
        // 零字节、分片、非视频 MIME、无视频扩展名的通用二进制均拒绝
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/a.mp4",
                    Some("video/mp4"),
                    None,
                    Some(0)
                ),
                &orig
            )
            .is_err()
        );
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/seg.ts",
                    Some("video/mp2t"),
                    None,
                    Some(1024)
                ),
                &orig
            )
            .is_err()
        );
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/seg.m4s",
                    Some("video/iso.segment"),
                    None,
                    Some(1024)
                ),
                &orig
            )
            .is_err()
        );
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/fake.mp4",
                    Some("image/png"),
                    None,
                    Some(1024)
                ),
                &orig
            )
            .is_err()
        );
        assert!(
            check_video_file(
                &file(
                    "https://cdn.example/blob.bin",
                    Some("application/octet-stream"),
                    None,
                    Some(1024)
                ),
                &orig
            )
            .is_err()
        );
    }
}
