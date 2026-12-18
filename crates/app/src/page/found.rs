//! 网页里找到的一条流与它在后台探测到哪一步。

use super::MediaFile;
use hs_m3u8_core::{Probe, Url};

use super::Stream;

/// 单条直链视频文件允许自动采用的最小字节数（5 MiB）：更小的多为广告、动效或预览短片，不自动采用。
pub const MIN_AUTO_ADOPT_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// 网页里找到并探测成功的视频流内容。
#[derive(Debug, Clone, PartialEq)]
pub enum StreamMedia {
    /// HLS 播放列表
    Hls(Box<Probe>),
    /// 视频直链文件
    File(Box<MediaFile>),
    /// 同一插件媒体的格式集合，保留解析时的来源与账号。
    Web(std::sync::Arc<crate::Resolved>),
}

impl StreamMedia {
    /// 只有这一条流时是否允许自动采用：HLS 播放列表总是允许；直链视频文件须确知不少于
    /// [`MIN_AUTO_ADOPT_FILE_BYTES`]，避免把网页里的广告、动效或预览短片误当作正片。
    pub fn auto_adoptable(&self) -> bool {
        match self {
            StreamMedia::Hls(_) => true,
            StreamMedia::Web(_) => false,
            StreamMedia::File(info) => {
                info.tracks
                    .map_or(info.other_video, |t| t.video.is_some() && t.audio)
                    && info
                        .length
                        .is_some_and(|length| length >= MIN_AUTO_ADOPT_FILE_BYTES)
            }
        }
    }
}

/// 一条流在后台探测到哪一步。
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    Waiting,
    Running,
    /// 探测成了：内容与探测时带的请求头；`parts` 为它是 HLS 主播放列表时列着的各播放列表（各档、独立的音频与字幕）：
    /// 播放器也会去取它们，报来的不另算一条流；直链文件为空
    Ready {
        media: StreamMedia,
        headers: Vec<(String, String)>,
        parts: Vec<Url>,
    },
    /// 没成：原因与探测时带的请求头；没配出请求头（读不出 Cookie）时为 None
    Failed {
        reason: String,
        headers: Option<Vec<(String, String)>>,
    },
}

/// 找到的一条流。
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// 去掉低延迟直播的刷新参数与片段的地址：同一个框架报来的、它相同的算一条流
    pub key: String,
    /// 最近一次报来的地址；探测中与探测成了的不再换
    pub url: Url,
    /// 报它的框架的地址，网页引擎给的；认不出是哪个框架（Linux）或不是 http(s) 时为 None
    pub frame: Option<Url>,
    /// 报它时已显示的顶层页面的地址，网页引擎给的；不是 http(s) 时为 None
    pub top: Option<Url>,
    /// 网页的 User-Agent
    pub agent: String,
    /// 脚本采集到的清晰度或名称线索（如 `1080p`、`HD`）；没有时为 None
    pub label: Option<String>,
    pub check: Check,
    // 原请求与最终响应都被探测且同一框架、响应和请求头一致时，播放器可能上报后者。
    reported_final: Option<Url>,
    companion: Option<Url>,
    conflicting: bool,
    /// 配请求头时没带上的、放不进请求头的 Cookie 个数
    pub skipped: usize,
}

impl Found {
    pub fn new(stream: Stream) -> Found {
        let Stream {
            url,
            frame,
            top,
            agent,
            label,
        } = stream;
        let label = label
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        Found {
            key: key(&url),
            url,
            frame,
            top,
            agent,
            label,
            check: Check::Waiting,
            reported_final: None,
            companion: None,
            conflicting: false,
            skipped: 0,
        }
    }

    /// 探测它时要知道的：地址与来历。
    pub fn stream(&self) -> Stream {
        Stream {
            url: self.url.clone(),
            frame: self.frame.clone(),
            top: self.top.clone(),
            agent: self.agent.clone(),
            label: self.label.clone(),
        }
    }

    /// `other` 与它是同一条流：同一个框架报的（网页引擎认不出框架时都算同一个），地址只差低延迟直播的刷新参数。别的
    /// 框架报的另算一条，不能顶替这一条。
    pub fn same(&self, other: &Found) -> bool {
        self.key == other.key && self.frame == other.frame && self.top == other.top
    }

    pub(crate) fn reported(&self, url: &Url) -> bool {
        self.url == *url || self.reported_final.as_ref() == Some(url)
    }

    pub(crate) fn associate(&mut self, partner: &Url) {
        self.conflicting |= self.companion.as_ref().is_some_and(|p| p != partner);
        self.companion = Some(partner.clone());
    }

    /// 只在这一次探测的同一框架内确认双向关联。合并其他来源后不按 URL 重新匹配。
    pub(crate) fn paired_audio(&self, found: &[Self]) -> Option<usize> {
        let tracks = |item: &Self| match &item.check {
            Check::Ready {
                media: StreamMedia::File(file),
                ..
            } if !item.conflicting => file.tracks.ok(),
            _ => None,
        };
        let video = tracks(self).filter(|t| t.video_only())?;
        let url = self.companion.as_ref()?;
        let mut matches = found.iter().enumerate().filter(|(_, o)| {
            o.frame == self.frame
                && o.top == self.top
                && o.reported(url)
                && o.companion.as_ref().is_some_and(|u| self.reported(u))
        });
        let (index, other) = matches.next()?;
        let sound = tracks(other).filter(|t| t.audio_only())?;
        if matches.next().is_some()
            || (video.duration_ms.is_some()
                && sound.duration_ms.is_some()
                && !video.close_to(sound))
        {
            return None;
        }
        Some(index)
    }

    /// 同一文档、同一框架内，只有清单明确列出的地址才是它的一档。签名变化与内容编号变化无法区分。
    fn lists(&self, other: &Found) -> bool {
        let Check::Ready {
            media: StreamMedia::Hls(_),
            parts,
            headers,
        } = &self.check
        else {
            return false;
        };
        self.frame == other.frame
            && self.top == other.top
            && match &other.check {
                Check::Ready {
                    media: StreamMedia::Hls(probe),
                    headers: other_headers,
                    ..
                } => probe.master.is_none() && other_headers == headers,
                Check::Failed { .. } => true,
                _ => false,
            }
            && parts
                .iter()
                .any(|part| key(part) == other.key && self.key != other.key)
    }

    /// 同一条流（[`Found::same`]）又报来了：还没探测或没成的换成新报来的地址与来历，没成的重新排队；探测中与探测成了
    /// 的不动地址，但若之前没有清晰度线索、新报来的带着则补上。
    pub fn renew(&mut self, other: Found) {
        if self.label.is_none() && other.label.is_some() {
            self.label = other.label;
        }
        match self.check {
            Check::Waiting => {}
            Check::Failed { .. } if self.url != other.url => self.check = Check::Waiting,
            Check::Failed { .. } | Check::Running | Check::Ready { .. } => return,
        }
        self.url = other.url;
        self.frame = other.frame;
        self.top = other.top;
        self.agent = other.agent;
    }
}

/// 去掉 `found` 里是另一条所列的播放列表的（见 [`Found::lists`]），并合并同一框架下重定向到同一最终地址的直链视频
/// 文件（保留先到的一条，补上后一条的清晰度线索）。
pub(crate) fn drop_parts(found: &mut Vec<Found>) {
    let part: Vec<bool> = found
        .iter()
        .map(|one| found.iter().any(|all| all.lists(one)))
        .collect();
    let mut part = part.into_iter();
    found.retain(|_| !part.next().expect("与 found 一一对应"));

    let mut duplicate = vec![false; found.len()];
    for later in 1..found.len() {
        let Check::Ready {
            media: StreamMedia::File(later_info),
            headers: later_headers,
            ..
        } = &found[later].check
        else {
            continue;
        };
        let later_frame = found[later].frame.clone();
        if let Some(earlier) = (0..later).find(|&idx| {
            !duplicate[idx]
                && found[idx].frame == later_frame
                && found[idx].top == found[later].top
                && matches!(
                    &found[idx].check,
                    Check::Ready {
                        media: StreamMedia::File(info),
                        headers,
                        ..
                    } if info == later_info && headers == later_headers
                )
        }) {
            if found[earlier].label.is_none() {
                found[earlier].label = found[later].label.take();
            }
            let (before, rest) = found.split_at_mut(later);
            let kept = &mut before[earlier];
            let removed = &rest[0];
            if let Check::Ready {
                media: StreamMedia::File(file),
                ..
            } = &removed.check
                && file.url == removed.url
            {
                kept.reported_final = Some(removed.url.clone());
            }
            if let Some(url) = &removed.companion {
                kept.associate(url);
                kept.conflicting |= removed.conflicting;
            }
            duplicate[later] = true;
        }
    }
    let mut duplicate = duplicate.into_iter();
    found.retain(|_| !duplicate.next().expect("与 found 一一对应"));
}

/// 地址去掉低延迟直播的刷新参数、片段；协议、主机、端口、路径与别的参数都留着（同一个
/// 接口常只靠参数区分不同的视频）。
fn key(url: &Url) -> String {
    let mut key = url.clone();
    key.set_fragment(None);
    if let Some(query) = url.query() {
        let kept = query
            .split('&')
            .filter(|pair| {
                !matches!(
                    pair.split('=').next(),
                    Some("_HLS_msn" | "_HLS_part" | "_HLS_skip")
                )
            })
            .collect::<Vec<_>>();
        key.set_query((!kept.is_empty()).then(|| kept.join("&")).as_deref());
    }
    key.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hs_m3u8_core::FileInfo;

    fn file(info: FileInfo) -> StreamMedia {
        StreamMedia::File(Box::new(MediaFile {
            info,
            other_video: false,
            tracks: Ok(crate::page::Tracks {
                video: Some((1280, 720)),
                audio: true,
                duration_ms: Some(8000),
                single: false,
            }),
        }))
    }

    fn found(text: &str) -> Found {
        Found::new(Stream {
            url: Url::parse(text).unwrap(),
            frame: None,
            top: None,
            agent: String::new(),
            label: None,
        })
    }

    /// 播放器取了主播放列表之后再取选中的那一档：只算一条流。签名不一致、跨框架或没探测完的不去掉。
    #[test]
    fn playlists_listed_by_a_master_are_part_of_it() {
        let ready = |text, parts: &[&str]| {
            let mut found = found(text);
            found.check = Check::Ready {
                media: StreamMedia::Hls(Box::new(Probe {
                    master: None,
                    tracks: Vec::new(),
                    live: false,
                })),
                headers: Vec::new(),
                parts: parts.iter().map(|part| Url::parse(part).unwrap()).collect(),
            };
            found
        };
        let master = ready(
            "https://cdn.example/v/master.m3u8",
            &["https://cdn.example/v/720.m3u8?sign=1"],
        );
        let part = ready("https://cdn.example/v/720.m3u8?sign=1", &[]);
        let mut framed = part.clone();
        framed.frame = Some(Url::parse("https://embed.example/").unwrap());
        let another = ready("https://cdn.example/v/720.m3u8?sign=2", &[]);
        let waiting = found("https://cdn.example/v/720.m3u8?sign=2");
        let other = ready("https://cdn.example/w/720.m3u8", &[]);
        let mut all = vec![
            part,
            master.clone(),
            waiting.clone(),
            other.clone(),
            framed.clone(),
            another.clone(),
        ];
        drop_parts(&mut all);
        assert_eq!(all, [master, waiting, other, framed, another]);

        // 同一个接口靠参数区分视频：另一个视频不是它的一档
        let master = ready(
            "https://cdn.example/master.php?id=1",
            &["https://cdn.example/media.php?id=1&res=720&sign=1"],
        );
        let part = ready("https://cdn.example/media.php?id=1&res=720&sign=1", &[]);
        let other = ready("https://cdn.example/media.php?id=2&res=720&sign=3", &[]);
        let mut all = vec![master.clone(), part, other.clone()];
        drop_parts(&mut all);
        assert_eq!(all, [master, other]);
    }

    #[test]
    fn a_stream_is_one_frame_s_address_without_refresh_parameters() {
        let mut first = found("https://cdn.example/live/index.m3u8?id=7&_HLS_msn=1");
        let again = found("https://cdn.example/live/index.m3u8?id=7&_HLS_msn=2&_HLS_part=0");
        assert!(first.same(&again));
        // 只靠参数区分的另一个视频、别的端口或协议、别的框架报的，都是另一条
        assert!(!first.same(&found("https://cdn.example/live/index.m3u8?id=8")));
        assert!(!first.same(&found("https://cdn.example:8443/live/index.m3u8?id=7")));
        assert!(!first.same(&found("http://cdn.example/live/index.m3u8?id=7")));
        let mut framed = found("https://cdn.example/live/index.m3u8?id=7");
        framed.frame = Some(Url::parse("https://ads.example/").unwrap());
        assert!(!first.same(&framed));
        // 还没探测的换成新地址
        first.renew(again);
        assert_eq!(first.url.query(), Some("id=7&_HLS_msn=2&_HLS_part=0"));
        // 没成的换地址并重新排队
        first.check = Check::Failed {
            reason: "403".into(),
            headers: None,
        };
        first.renew(found("https://cdn.example/live/index.m3u8?id=7&_HLS_msn=3"));
        assert!(matches!(first.check, Check::Waiting));
        // 探测中的不动地址，但后续补充的清晰度线索会合并进来
        first.check = Check::Running;
        let mut with_label = found("https://cdn.example/live/index.m3u8?id=7&_HLS_msn=4");
        with_label.label = Some("1080p".to_owned());
        first.renew(with_label);
        assert_eq!(first.url.query(), Some("id=7&_HLS_msn=3"));
        assert_eq!(first.label.as_deref(), Some("1080p"));
    }

    #[test]
    fn direct_files_redirecting_to_the_same_final_url_in_one_frame_dedup_and_keep_label() {
        let ready_file = |raw: &str, final_url: &str, label: Option<&str>, length: Option<u64>| {
            let mut item = Found::new(Stream {
                url: Url::parse(raw).unwrap(),
                frame: Some(Url::parse("https://site.example/watch").unwrap()),
                top: Some(Url::parse("https://site.example/watch").unwrap()),
                agent: String::new(),
                label: label.map(str::to_owned),
            });
            item.check = Check::Ready {
                media: file(FileInfo {
                    url: Url::parse(final_url).unwrap(),
                    length,
                    accepts_ranges: true,
                    etag: None,
                    last_modified: None,
                    content_type: Some("video/mp4".to_owned()),
                    file_name: None,
                }),
                headers: Vec::new(),
                parts: Vec::new(),
            };
            item
        };
        let a = ready_file(
            "https://site.example/play?id=1",
            "https://cdn.example/v/1080.mp4",
            None,
            Some(MIN_AUTO_ADOPT_FILE_BYTES),
        );
        let b = ready_file(
            "https://cdn.example/v/1080.mp4",
            "https://cdn.example/v/1080.mp4",
            Some("1080p"),
            Some(MIN_AUTO_ADOPT_FILE_BYTES),
        );
        let mut all = vec![a, b];
        drop_parts(&mut all);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].label.as_deref(), Some("1080p"));

        // 自动采用阈值边界
        let small = file(FileInfo {
            url: Url::parse("https://cdn.example/ad.mp4").unwrap(),
            length: Some(MIN_AUTO_ADOPT_FILE_BYTES - 1),
            accepts_ranges: true,
            etag: None,
            last_modified: None,
            content_type: Some("video/mp4".to_owned()),
            file_name: None,
        });
        let unknown = file(FileInfo {
            url: Url::parse("https://cdn.example/unknown.mp4").unwrap(),
            length: None,
            accepts_ranges: false,
            etag: None,
            last_modified: None,
            content_type: Some("video/mp4".to_owned()),
            file_name: None,
        });
        let big = file(FileInfo {
            url: Url::parse("https://cdn.example/main.mp4").unwrap(),
            length: Some(MIN_AUTO_ADOPT_FILE_BYTES),
            accepts_ranges: true,
            etag: None,
            last_modified: None,
            content_type: Some("video/mp4".to_owned()),
            file_name: None,
        });
        assert!(!small.auto_adoptable());
        assert!(!unknown.auto_adoptable());
        assert!(big.auto_adoptable());
        let mut unreadable = big;
        if let StreamMedia::File(file) = &mut unreadable {
            file.tracks = Err(crate::page::Inspection::Unknown);
        }
        assert!(!unreadable.auto_adoptable());
    }
}
