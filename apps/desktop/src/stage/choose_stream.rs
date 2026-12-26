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
            tooltip: Some(hs_m3u8_core::bare_url(&stream.url)),
            selected: index == picks.tier,
            usable: stream.probed.is_ok(),
        })
        .collect();
    disambiguate_colliding_items(&mut items, streams);
    items.sort_by_key(|item| rank(&streams[item.at]));
    let current = streams.get(picks.tier);
    let start_detail = current.and_then(picked_detail);
    let tracks = current.and_then(StreamOption::tracks);
    let is_direct_file = current.is_some_and(|s| s.file().is_some());
    let is_live = current.is_some_and(|s| matches!(&s.probed, Ok(StreamMedia::Hls(p)) if p.live));
    let needs_track_step = current.is_some_and(|s| match &s.probed {
        Ok(StreamMedia::Hls(p)) => p.master.as_ref().is_some_and(|m| {
            m.variants.len() > 1
                || m.audio.iter().filter(|a| !a.alternate).nth(1).is_some()
                || !m.subtitles.is_empty()
        }),
        Ok(StreamMedia::Web(w)) => w.choices.len() > 1,
        _ => false,
    });
    let action = if picks.paired_sound.is_some() {
        tr!("合并音画", "合併影音", "Combine tracks")
    } else if is_live {
        tr!("开始录制", "開始錄製", "Start recording")
    } else if needs_track_step {
        tr!("下一步 · 选轨", "下一步 · 選軌", "Next · Select tracks")
    } else if tracks.is_some_and(|t| t.video_only()) && !is_direct_file {
        tr!("下载画面", "下載畫面", "Download video")
    } else if tracks.is_some_and(|t| t.audio_only()) {
        tr!("下载音频", "下載音訊", "Download audio")
    } else {
        tr!("开始下载", "開始下載", "Start download")
    };
    choose::waiting(
        Readout {
            state: tr!("选择媒体", "選擇媒體", "Select media").into(),
            tone: tone(),
            big: Big::Figure {
                number: streams.len().to_string(),
                unit: Some(
                    if streams.len() == 1 {
                        tr!("个候选", "個候選", "candidate")
                    } else {
                        tr!("个候选", "個候選", "candidates")
                    }
                    .to_owned(),
                ),
            },
            line: tr!(
                "检测到多个媒体内容，请选择要下载的一项",
                "偵測到多個媒體內容，請選擇要下載的一項",
                "Multiple media items detected. Select one to continue."
            )
            .to_owned(),
        },
        steps::waiting(row, Ask::Stream, &[tr!("下载", "下載", "Download")]),
        Some(Choosing::new(
            Options::Streams(items),
            sounds(streams, picks).into_iter().collect(),
        )),
        choose::headers(row)
            .filter(|_| streams.iter().all(|s| s.probed.is_err()))
            .into_iter()
            .chain([
                Act::OpenPage,
                DISCARD,
                Act::Start {
                    label: action.to_owned(),
                    detail: if picks.paired_sound.is_some() {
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

fn best_hls_tier_label(probe: &hs_m3u8_core::Probe) -> Option<String> {
    let master = probe.master.as_ref()?;
    let best = master.variants.iter().max_by_key(|v| {
        let pixels = v
            .resolution
            .map_or(0, |r| u64::from(r.width) * u64::from(r.height));
        (pixels, v.bandwidth.unwrap_or(0))
    })?;
    Some(format::variant(best))
}

fn title(stream: &StreamOption, index: usize, streams: &[StreamOption]) -> String {
    let mut parts = Vec::new();
    if stream.previous {
        parts.push(tr!("上次选择", "上次選擇", "Previous").to_owned());
    }
    if let Some(t) = stream.tracks() {
        match (t.video, t.audio) {
            (Some((w, h)), true) => {
                if matches!(&stream.probed, Ok(StreamMedia::Hls(probe)) if probe.live) {
                    parts.push(tr!("直播流", "直播串流", "Live stream").to_owned());
                    parts.push(format!("{w} × {h}"));
                } else if let Ok(StreamMedia::Hls(probe)) = &stream.probed
                    && let Some(master) = &probe.master
                    && master.variants.len() > 1
                {
                    let count = master.variants.len();
                    parts.push(tr_format!(
                        "{count} 档画质",
                        "{count} 檔畫質",
                        "{count} qualities"
                    ));
                    parts.push(format!("{w} × {h}"));
                } else {
                    parts.push(format!("{w} × {h}"));
                }
            }
            (None, true) => {
                if t.single {
                    parts.push(audio_label(streams, index));
                } else {
                    parts.push(tr!("多音轨音频", "多音軌音訊", "Multi-track audio").to_owned());
                }
            }
            (Some((w, h)), false) if stream.paired_audio.is_some() => {
                parts.push(format!("{w} × {h}"));
                parts.push(tr!("含独立音轨", "含獨立音軌", "With separate audio").to_owned());
            }
            (Some((w, h)), false) => {
                parts.push(format!("{w} × {h}"));
                parts.push(tr!("无声画面", "無聲畫面", "Muted video").to_owned());
            }
            (None, false) => {
                parts.push(audio_label(streams, index));
            }
        }
        parts.extend(t.duration_ms.map(time));
    } else {
        match &stream.probed {
            Ok(StreamMedia::Web(web)) => parts.push(web.media.title.clone()),
            Ok(StreamMedia::Hls(probe)) => {
                if probe.live {
                    parts.push(tr!("直播流", "直播串流", "Live stream").to_owned());
                    if let Some(best) = best_hls_tier_label(probe) {
                        parts.push(best);
                    }
                } else if let Some(master) = &probe.master
                    && master.variants.len() > 1
                {
                    let count = master.variants.len();
                    parts.push(tr_format!(
                        "{count} 档画质",
                        "{count} 檔畫質",
                        "{count} qualities"
                    ));
                    if let Some(best) = best_hls_tier_label(probe) {
                        parts.push(tr_format!("最高 {best}", "最高 {best}", "Up to {best}"));
                    }
                } else if let Some(master) = &probe.master
                    && let [only] = master.variants.as_slice()
                {
                    parts.push(format::variant(only));
                } else {
                    let dur = format::probe_duration(probe);
                    if !dur.is_zero() {
                        parts.push(tr_format!(
                            "视频流 · {}",
                            "影音串流 · {}",
                            "Video stream · {}",
                            format::clock(dur)
                        ));
                    } else {
                        parts.push(tr!("视频流", "影音串流", "Video stream").to_owned());
                    }
                }
            }
            Ok(StreamMedia::File(f)) => match f.tracks {
                Err(solen_app::page::Inspection::Protected) => {
                    parts.push(tr!("受保护的媒体", "受保護的媒體", "Protected media").to_owned())
                }
                _ => {
                    if let Some(label) = stream
                        .label
                        .as_deref()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && !l.contains("://"))
                    {
                        parts.push(label.to_owned());
                    } else {
                        parts.push(file_format_tag(f));
                    }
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
    tr_format!("音频轨 {n}", "音訊軌 {n}", "Audio track {n}")
}

fn sounds(streams: &[StreamOption], picks: &Picks) -> Option<Group> {
    let selected = streams.get(picks.tier)?;
    let video = selected.tracks().filter(|t| t.video_only())?;
    let paired = selected.paired_audio;
    let mut chips = vec![Chip::new(
        tr!("不合并", "不合併", "None").to_owned(),
        picks.paired_sound.is_none(),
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
            picks.paired_sound == Some(i),
            Pick::Sound(Some(i)),
        ));
    }
    (chips.len() > 1).then_some(Group {
        caption: tr!("搭配音轨", "搭配音軌", "Audio"),
        body: GroupBody::Chips(chips),
    })
}

/// 一条流的详情说明：来源渠道 + 媒体参数（档数/时长/编码/体积/续传能力），默认不拼入冗长的技术 URL。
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
                && let Some(codec) = format::variant_codec(only)
            {
                parts.push(codec.to_owned());
            }
            parts.extend(format::describe(probe));
        }
        Ok(StreamMedia::File(info)) => {
            if let Some(name) = info
                .file_name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                parts.push(name.to_owned());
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
            _ => solen_app::translate_stream_probe_reason(reason, crate::i18n::current()),
        }),
    }
    parts.join(" · ")
}

/// 仅当多条候选的 `(title, detail, tag)` 完全相同时，向发生碰撞的行追加最短可区分 URL 路径，日常保持列表降噪。
fn disambiguate_colliding_items(items: &mut [Item], streams: &[StreamOption]) {
    let mut groups: std::collections::HashMap<(String, String, Option<String>), Vec<usize>> =
        std::collections::HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        groups
            .entry((item.title.clone(), item.detail.clone(), item.tag.clone()))
            .or_default()
            .push(idx);
    }
    for indices in groups.into_values() {
        if indices.len() < 2 {
            continue;
        }
        let urls: Vec<&Url> = indices.iter().map(|&i| &streams[items[i].at].url).collect();
        let all_same_host = urls
            .first()
            .and_then(|u| u.host_str())
            .is_some_and(|h0| urls.iter().all(|u| u.host_str() == Some(h0)));
        for (pos, &item_idx) in indices.iter().enumerate() {
            let url = urls[pos];
            let hint = if !all_same_host {
                short(url)
            } else {
                differentiating_path_hint(url, &urls)
            };
            if !hint.is_empty() {
                items[item_idx].detail = format!("{} · {hint}", items[item_idx].detail);
            }
        }
    }
}

fn differentiating_path_hint(target: &Url, peers: &[&Url]) -> String {
    let segs: Vec<&str> = target
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    if segs.is_empty() {
        return short(target);
    }
    // 找首个与任一同伴不同的路径段位置，展示从该差异段至末尾的紧凑路径
    for idx in 0..segs.len() {
        let differs = peers.iter().any(|other| {
            let other_segs: Vec<&str> = other
                .path_segments()
                .map(|s| s.filter(|p| !p.is_empty()).collect())
                .unwrap_or_default();
            other_segs.get(idx) != Some(&segs[idx])
        });
        if differs {
            let tail = &segs[idx..];
            let joined = if tail.len() <= 2 {
                tail.join("/")
            } else {
                format!("{}/…/{}", tail[0], tail[tail.len() - 1])
            };
            return if idx > 0 {
                format!("…/{joined}")
            } else {
                format!("/{joined}")
            };
        }
    }
    short(target)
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
    fn stream_file_tags_and_details_describe_entity_without_raw_url_noise_or_action_verbs() {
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
        let streams = [option.clone()];
        let row_title = title(&option, 0, &streams);
        assert_eq!(row_title, "1080p · 12.5 MB");
        assert!(!row_title.contains("保存原片"));
        assert_eq!(stream_tag(&option).as_deref(), Some("WebM"));
        // 日常无碰撞时副标题不露出 cdn.example.com/…/clip.webm
        assert_eq!(describe_stream(&option), "内置网页 · 12.5 MB");
        assert_eq!(picked_detail(&option).as_deref(), Some("1080p · 12.5 MB"));

        // 多条同名同参数候选碰撞时自动追加最短差异路径消歧
        let mut second = option.clone();
        second.url = Url::parse("https://cdn.example.com/trailer/clip.webm").unwrap();
        if let Ok(StreamMedia::File(ref mut f)) = second.probed {
            f.info.url = second.url.clone();
        }
        let pair = [option, second];
        let mut items: Vec<Item> = pair
            .iter()
            .enumerate()
            .map(|(idx, s)| Item {
                at: idx,
                title: title(s, idx, &pair),
                detail: describe_stream(s),
                tag: stream_tag(s),
                tooltip: Some(hs_m3u8_core::bare_url(&s.url)),
                selected: idx == 0,
                usable: true,
            })
            .collect();
        disambiguate_colliding_items(&mut items, &pair);
        assert!(
            items[0].detail.contains("/media/clip.webm"),
            "{}",
            items[0].detail
        );
        assert!(
            items[1].detail.contains("/trailer/clip.webm"),
            "{}",
            items[1].detail
        );
    }
}
