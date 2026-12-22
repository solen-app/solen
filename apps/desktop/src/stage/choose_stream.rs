//! 先显示轨道和时长。独立音轨只有播放器能确认归属时才预选。

use hs_m3u8_core::{FileInfo, Url};
use solen_app::{Ask, StreamMedia, StreamOption, StreamSource};

use super::choose::{self, Chip, Choosing, Group, GroupBody, Item, Options};
use super::{Act, Big, DISCARD, Pick, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

pub(super) fn scene(row: &Row, streams: &[StreamOption], picks: &Picks) -> Scene {
    let mut items: Vec<_> = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| Item {
            at: index,
            title: title(stream, index, streams),
            detail: describe_stream(stream),
            tag: stream_tag(stream),
            selected: index == picks.tier,
            usable: stream.probed.is_ok(),
        })
        .collect();
    items.sort_by_key(|item| rank(&streams[item.at]));
    let current = streams.get(picks.tier);
    let start_detail = current.and_then(picked_detail);
    let tracks = current.and_then(StreamOption::tracks);
    let is_direct_file = current.is_some_and(|s| s.file().is_some());
    let action = if picks.audio.is_some() {
        tr!("合并音画", "合併影音", "Combine tracks")
    } else if tracks.is_some_and(|t| t.video_only()) && !is_direct_file {
        tr!("仅保存画面", "僅儲存畫面", "Video only")
    } else if tracks.is_some_and(|t| t.audio_only()) {
        tr!("仅保存音频", "僅儲存音訊", "Audio only")
    } else {
        tr!("选择视频", "選擇影片", "Choose video")
    };
    choose::waiting(
        Readout {
            state: tr!("选择视频", "選擇影片", "Choose video").into(),
            tone: tone(),
            big: Big::Figure {
                number: streams.len().to_string(),
                unit: Some(
                    if streams.len() == 1 {
                        tr!("个来源", "個來源", "source")
                    } else {
                        tr!("个来源", "個來源", "sources")
                    }
                    .to_owned(),
                ),
            },
            line: tr!(
                "选择要下载的视频来源",
                "選擇要下載的影片來源",
                "Select a video source"
            )
            .to_owned(),
        },
        steps::waiting(row, Ask::Stream, &[tr!("下载", "下載", "Download")]),
        Some(Choosing {
            options: Options::Streams(items),
            groups: sounds(streams, picks).into_iter().collect(),
        }),
        choose::headers(row)
            .filter(|_| streams.iter().all(|s| s.probed.is_err()))
            .into_iter()
            .chain([
                Act::OpenPage,
                DISCARD,
                Act::Start {
                    label: action.to_owned(),
                    detail: if picks.audio.is_some() {
                        None
                    } else {
                        start_detail
                    },
                    ready: picks.stream_usable_in(streams),
                },
            ])
            .collect(),
    )
}

pub(super) fn rank(stream: &StreamOption) -> (u8, std::cmp::Reverse<u64>) {
    let tracks = stream.tracks();
    let rank = match &stream.probed {
        Err(_) => 5,
        Ok(StreamMedia::Hls(_) | StreamMedia::Web(_)) => 1,
        Ok(_) if stream.paired_audio.is_some() => 0,
        Ok(_) if tracks.is_some_and(|t| t.video.is_none()) => 4,
        Ok(_) if tracks.is_some() => 2,
        Ok(_) => 3,
    };
    (
        rank,
        std::cmp::Reverse(tracks.and_then(|t| t.duration_ms).unwrap_or(0)),
    )
}

fn time(ms: u64) -> String {
    format::clock(std::time::Duration::from_secs(((ms + 500) / 1000).max(1)))
}

fn title(stream: &StreamOption, index: usize, streams: &[StreamOption]) -> String {
    let mut parts = Vec::new();
    if stream.previous {
        parts.push(tr!("上次选择", "上次選擇", "Previous").to_owned());
    }
    if let Some(t) = stream.tracks() {
        parts.push(match (t.video, t.audio) {
            (Some(_), true) => match &stream.probed {
                Ok(StreamMedia::File(_)) => tr!("保存原片", "儲存原片", "Save original").to_owned(),
                Ok(StreamMedia::Hls(probe)) if probe.live => {
                    tr!("直播流", "直播串流", "Live stream").to_owned()
                }
                Ok(StreamMedia::Hls(probe))
                    if probe
                        .master
                        .as_ref()
                        .is_some_and(|master| master.variants.len() > 1) =>
                {
                    tr!("可选画质", "可選畫質", "Choose quality").to_owned()
                }
                _ => tr!("有声视频", "有聲影片", "Video with audio").to_owned(),
            },
            (Some(_), false) if stream.paired_audio.is_some() => tr!(
                "视频 + 独立音轨",
                "影片 + 獨立音軌",
                "Video + separate audio"
            )
            .to_owned(),
            (Some(_), false) if stream.file().is_some() => tr!(
                "保存原片 · 无声",
                "儲存原片 · 無聲",
                "Save original · Silent"
            )
            .to_owned(),
            (Some(_), false) => tr!("仅画面", "僅畫面", "Video only").to_owned(),
            (None, _) if t.single => audio_label(streams, index),
            (None, _) => tr!("多音轨音频", "多音軌音訊", "Multiple audio tracks").to_owned(),
        });
        if let Some((w, h)) = t.video {
            parts.push(format!("{w} × {h}"));
        }
        parts.extend(t.duration_ms.map(time));
    } else {
        match &stream.probed {
            Ok(StreamMedia::Web(web)) => parts.push(web.media.title.clone()),
            Ok(StreamMedia::Hls(probe)) => {
                if probe.live {
                    parts.push(tr!("直播流", "直播串流", "Live stream").to_owned());
                } else if let Some(master) = &probe.master
                    && master.variants.len() > 1
                {
                    let count = master.variants.len();
                    parts.push(tr_format!(
                        "可选画质 · {count} 档",
                        "可選畫質 · {count} 檔",
                        "Choose quality · {count} options"
                    ));
                } else if let Some(master) = &probe.master
                    && let [only] = master.variants.as_slice()
                {
                    parts.push(tr!("视频流", "影音串流", "Video stream").to_owned());
                    parts.push(format::variant(only));
                } else {
                    parts.push(tr!("视频流", "影音串流", "Video stream").to_owned());
                }
            }
            Ok(StreamMedia::File(f)) => match f.tracks {
                Err(solen_app::page::Inspection::Protected) => {
                    parts.push(tr!("受保护的媒体", "受保護的媒體", "Protected media").to_owned())
                }
                _ => {
                    parts.push(tr!("保存原片", "儲存原片", "Save original").to_owned());
                    parts.push(file_format_tag(f));
                    if let Some(len) = f.length {
                        parts.push(format::bytes(len));
                    }
                }
            },
            Err(_) => {
                parts.push(stream.label.clone().unwrap_or_else(|| {
                    tr!("无法解析的来源", "無法解析的來源", "Unreadable source").to_owned()
                }));
            }
        }
    }
    parts.join(" · ")
}

fn audio_label(streams: &[StreamOption], index: usize) -> String {
    let n = streams[..=index]
        .iter()
        .filter(|s| s.tracks().is_some_and(|t| t.audio_only()))
        .count();
    tr_format!("仅音频 {n}", "僅音訊 {n}", "Audio only {n}")
}

fn sounds(streams: &[StreamOption], picks: &Picks) -> Option<Group> {
    let selected = streams.get(picks.tier)?;
    let video = selected.tracks().filter(|t| t.video_only())?;
    let paired = selected.paired_audio;
    let mut chips = vec![Chip::new(
        tr!("不合并", "不合併", "None").to_owned(),
        picks.audio.is_none(),
        Pick::Sound(None),
    )];
    for (i, s) in streams.iter().enumerate() {
        let Some(audio) = s.tracks().filter(|t| t.audio_only()) else {
            continue;
        };
        let n = chips.len();
        let mut label = vec![tr_format!("音轨 {n}", "音軌 {n}", "Track {n}")];
        label.extend(audio.duration_ms.map(time));
        if paired == Some(i) {
            label.push(tr!("播放器匹配", "播放器配對", "Player match").to_owned());
        } else if paired.is_none() && video.close_to(audio) {
            label.push(tr!("时长接近", "時長接近", "Similar duration").to_owned());
        }
        chips.push(Chip::new(
            label.join(" · "),
            picks.audio == Some(i),
            Pick::Sound(Some(i)),
        ));
    }
    (chips.len() > 1).then_some(Group {
        caption: tr!("搭配音轨", "搭配音軌", "Audio"),
        body: GroupBody::Chips(chips),
    })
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
            if let Some(label) = &stream.label
                && !label
                    .strip_suffix(['p', 'P'])
                    .is_some_and(|n| n.parse::<u32>().is_ok())
                && !label.contains("://")
            {
                parts.push(label.clone());
            }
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
    if stream.file().is_some() || matches!(stream.probed, Ok(StreamMedia::Hls(_)) | Err(_)) {
        parts.push(short(&stream.url));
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
            if stream.tracks().is_none()
                && let Some(label) = &stream.label
            {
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
    tr_format!("{tiers} 档画质", "{tiers} 檔畫質", "{tiers} options")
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
        Some("audio/mp4" | "video/mp4" | "application/mp4") => Some("MP4"),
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
            paired_audio: None,
            previous: false,
            url: info.url.clone(),
            label: Some("1080p".to_owned()),
            probed: Ok(StreamMedia::File(Box::new(solen_app::page::MediaFile {
                info,
                other_video: false,
                tracks: Err(solen_app::page::Inspection::Unknown),
            }))),
        };
        assert_eq!(stream_tag(&option).as_deref(), Some("WebM"));
        assert_eq!(
            describe_stream(&option),
            "内置网页 · 12.5 MB · cdn.example.com/…/clip.webm"
        );
        assert_eq!(picked_detail(&option).as_deref(), Some("1080p · 12.5 MB"));
    }
}
