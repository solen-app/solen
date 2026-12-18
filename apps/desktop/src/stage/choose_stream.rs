//! 选一条视频流：网页里找到几条流（HLS 播放列表或直链视频文件）。各条写地址的主机与路径末段、清晰度线索、格式标签与
//! 探测出的时长/清晰度或文件大小；可自动采用的排在最前，较小直链文件次之，没探测成的排在最后、写原因、不能选。

use hs_m3u8_core::{FileInfo, Url};
use solen_app::{Ask, StreamMedia, StreamOption, StreamSource};

use super::choose::{self, Choosing, Item, Options};
use super::{Act, Big, DISCARD, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

pub(super) fn scene(row: &Row, streams: &[StreamOption], picks: &Picks) -> Scene {
    let mut ranked: Vec<(u8, Item)> = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| {
            let rank = match &stream.probed {
                Ok(media) if media.auto_adoptable() => 0,
                Ok(_) => 1,
                Err(_) => 2,
            };
            let item = Item {
                at: index,
                title: match &stream.probed {
                    Ok(StreamMedia::Web(web)) => web.media.title.clone(),
                    _ => match &stream.label {
                        Some(label) => format!("{label} · {}", short(&stream.url)),
                        None => short(&stream.url),
                    },
                },
                detail: describe_stream(stream),
                tag: stream_tag(stream),
                selected: index == picks.tier,
                usable: stream.probed.is_ok(),
            };
            (rank, item)
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    let items: Vec<Item> = ranked.into_iter().map(|(_, item)| item).collect();
    let start_detail = streams.get(picks.tier).and_then(picked_detail);
    choose::waiting(
        Readout {
            state: tr!("选择视频", "選擇影片", "Choose video").into(),
            tone: tone(),
            big: Big::Figure {
                number: streams.len().to_string(),
                unit: Some(
                    if streams.len() == 1 {
                        tr!("条", "條", "stream")
                    } else {
                        tr!("条", "條", "streams")
                    }
                    .to_owned(),
                ),
            },
            line: tr!("视频来源", "影片來源", "Video sources").to_owned(),
        },
        steps::waiting(row, Ask::Stream, &[tr!("下载", "下載", "Download")]),
        Some(Choosing {
            options: Options::Streams(items),
            groups: Vec::new(),
        }),
        choose::headers(row)
            .filter(|_| streams.iter().all(|s| s.probed.is_err()))
            .into_iter()
            .chain([
                Act::FindPlugin,
                Act::OpenPage,
                DISCARD,
                Act::Start {
                    label: tr!("选择此视频", "選擇此影片", "Use video").to_owned(),
                    detail: start_detail,
                    ready: picks.stream_usable_in(streams),
                },
            ])
            .collect(),
    )
}

/// 一条流的详情说明：清晰度线索 + HLS 档数/时长 或 直链视频大小/续传能力，失败时写原因。
fn describe_stream(stream: &StreamOption) -> String {
    let mut parts = vec![match &stream.source {
        StreamSource::Page => tr!("内置网页", "內建網頁", "In-app browser").to_owned(),
        StreamSource::Browser | StreamSource::PrivateExpired => {
            tr!("浏览器", "瀏覽器", "Browser").to_owned()
        }
        StreamSource::Plugin(id) => id.clone(),
        StreamSource::PluginSearch(_) => tr!("插件", "外掛", "Plugin").to_owned(),
    }];
    match &stream.probed {
        Ok(StreamMedia::Web(web)) => parts.extend(web_quality(web)),
        Ok(StreamMedia::Hls(probe)) => {
            if let Some(master) = &probe.master
                && let [only] = master.variants.as_slice()
            {
                parts.push(format::variant(only));
            }
            parts.extend(format::describe(probe));
        }
        Ok(StreamMedia::File(info)) => {
            parts.push(info.length.map_or_else(
                || tr!("大小未知", "大小未知", "Unknown size").to_owned(),
                format::bytes,
            ));
            if !info.accepts_ranges {
                parts.push(tr!("不支持续传", "不支援續傳", "Cannot resume").to_owned());
            }
        }
        Err(reason) => parts.push(match stream.source {
            StreamSource::PrivateExpired => tr!(
                "请从私密窗口重新选片",
                "請從私密視窗重新選片",
                "Select videos again in the private window"
            )
            .to_owned(),
            StreamSource::PluginSearch(solen_app::FailureKind::Unsupported) => {
                tr!("未找到可用视频", "未找到可用影片", "No video available").to_owned()
            }
            StreamSource::PluginSearch(kind) => format::failure(kind).reason.to_owned(),
            _ => reason.clone(),
        }),
    }
    parts.join(" · ")
}

/// 选中流的按钮副标签：HLS 为清晰度档数，直链视频为清晰度线索与文件大小（或格式标签）。
fn picked_detail(stream: &StreamOption) -> Option<String> {
    match stream.probed.as_ref().ok()? {
        StreamMedia::Web(web) => web_quality(web),
        StreamMedia::Hls(probe) => {
            let tiers = probe
                .master
                .as_ref()
                .map_or(1, |master| master.variants.len());
            Some(quality_count(tiers))
        }
        StreamMedia::File(info) => {
            let mut parts = Vec::new();
            if let Some(label) = &stream.label {
                parts.push(label.clone());
            }
            if let Some(length) = info.length {
                parts.push(format::bytes(length));
            }
            if parts.is_empty() {
                Some(file_format_tag(info))
            } else {
                Some(parts.join(" · "))
            }
        }
    }
}

fn web_quality(web: &solen_app::Resolved) -> Option<String> {
    let mut videos = web
        .choices
        .iter()
        .filter(|c| c.video.is_some() && !c.is_generic_asset());
    let first = videos.next();
    let more = videos.count();
    if more != 0 {
        Some(quality_count(more + 1))
    } else {
        first
            .or_else(|| web.choices.get(web.preferred))
            .map(super::choose_quality::web_tier)
    }
}

fn quality_count(tiers: usize) -> String {
    tr_format!(
        "{tiers} 档清晰度",
        "{tiers} 檔解析度",
        "Quality options · {tiers}"
    )
}

/// 一条流右侧的格式标签（如 `HLS`、`MP4`、`WebM`）。
fn stream_tag(stream: &StreamOption) -> Option<String> {
    match &stream.probed {
        Ok(StreamMedia::Web(web)) => web
            .choices
            .first()
            .filter(|first| web.choices.iter().all(|c| c.ext == first.ext))
            .map(|c| c.ext.to_uppercase()),
        Ok(StreamMedia::Hls(_)) => Some(format::stream_kind(&stream.url).label().to_owned()),
        Ok(StreamMedia::File(info)) => Some(file_format_tag(info)),
        Err(_) => guess_url_tag(&stream.url).map(str::to_owned),
    }
}

fn file_format_tag(info: &FileInfo) -> String {
    let mime = info
        .content_type
        .as_deref()
        .and_then(|ct| ct.split(';').next())
        .map(|ct| ct.trim().to_ascii_lowercase());
    let from_mime = match mime.as_deref() {
        Some("video/mp4" | "application/mp4") => Some("MP4"),
        Some("video/webm") => Some("WebM"),
        Some("video/quicktime") => Some("MOV"),
        Some("video/x-m4v" | "video/m4v") => Some("M4V"),
        Some("video/x-flv") => Some("FLV"),
        Some("video/x-matroska") => Some("MKV"),
        Some("video/ogg") => Some("OGV"),
        Some("video/3gpp" | "video/3gpp2") => Some("3GP"),
        _ => None,
    };
    from_mime
        .or_else(|| info.file_name.as_deref().and_then(ext_tag))
        .or_else(|| guess_url_tag(&info.url))
        .unwrap_or(tr!("视频", "影片", "Video"))
        .to_owned()
}

fn guess_url_tag(url: &Url) -> Option<&'static str> {
    match format::stream_kind(url) {
        format::StreamKind::Dash => return Some("DASH"),
        format::StreamKind::Hls => return Some("HLS"),
        format::StreamKind::Generic => {}
    }
    let last = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))?;
    ext_tag(last)
}

fn ext_tag(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "m3u8" => Some("HLS"),
        "mpd" => Some("DASH"),
        "mp4" => Some("MP4"),
        "webm" => Some("WebM"),
        "mov" => Some("MOV"),
        "m4v" => Some("M4V"),
        "flv" => Some("FLV"),
        "mkv" => Some("MKV"),
        "ogv" => Some("OGV"),
        "3gp" => Some("3GP"),
        _ => None,
    }
}

/// 流的地址的简写：主机与路径的最后一段（中间的写成「…」），不带查询参数。
fn short(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    match segments.as_slice() {
        [] => host.to_owned(),
        [only] => format!("{host}/{only}"),
        [.., last] => format!("{host}/…/{last}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_addresses_keep_the_host_and_the_last_segment() {
        let short = |text| short(&Url::parse(text).unwrap());
        assert_eq!(
            short("https://cdn.example.com/a/b/master.m3u8?token=1"),
            "cdn.example.com/…/master.m3u8"
        );
        assert_eq!(
            short("https://cdn.example.com/index.m3u8"),
            "cdn.example.com/index.m3u8"
        );
        assert_eq!(short("https://cdn.example.com/"), "cdn.example.com");
    }

    #[test]
    fn stream_file_tags_and_details_show_format_size_and_label() {
        let info = FileInfo {
            url: Url::parse("https://cdn.example.com/media/clip.webm").unwrap(),
            length: Some(12_500_000),
            accepts_ranges: true,
            etag: None,
            last_modified: None,
            content_type: Some("video/webm; codecs=\"vp9\"".to_owned()),
            file_name: None,
        };
        let option = StreamOption {
            source: StreamSource::Page,
            url: info.url.clone(),
            label: Some("1080p".to_owned()),
            probed: Ok(StreamMedia::File(Box::new(info))),
        };
        assert_eq!(stream_tag(&option).as_deref(), Some("WebM"));
        assert_eq!(describe_stream(&option), "内置网页 · 12.5 MB");
        assert_eq!(picked_detail(&option).as_deref(), Some("1080p · 12.5 MB"));
    }
}
