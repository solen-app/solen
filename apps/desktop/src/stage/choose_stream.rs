//! 选一条视频流：网页里找到几条流。各条写地址的主机与路径末段、几档清晰度、时长或直播；没探测成的
//! 排在后面，写原因、不能选。

use hs_dlx_app::{Ask, StreamOption};
use hs_m3u8_core::Url;

use super::choose::{self, Choosing, Item, Options};
use super::{Act, Big, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

pub(super) fn scene(row: &Row, streams: &[StreamOption], picks: &Picks) -> Scene {
    let mut items: Vec<Item> = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| Item {
            at: index,
            title: short(&stream.url),
            detail: match &stream.probed {
                Ok(probe) => format::describe(probe).join(" · "),
                Err(reason) => reason.clone(),
            },
            tag: Some("HLS".to_owned()),
            selected: index == picks.tier,
            usable: stream.probed.is_ok(),
        })
        .collect();
    items.sort_by_key(|item| !item.usable);
    let tiers = streams
        .get(picks.tier)
        .and_then(|stream| stream.probed.as_ref().ok())
        .map(|probe| {
            probe
                .master
                .as_ref()
                .map_or(1, |master| master.variants.len())
        });
    choose::waiting(
        Readout {
            state: "选择视频流".into(),
            tone: tone(),
            big: Big::Figure {
                number: streams.len().to_string(),
                unit: Some("条".to_owned()),
            },
            line: "在网页中找到".to_owned(),
        },
        steps::waiting(row, Ask::Stream, &["下载"]),
        Some(Choosing {
            options: Options::Streams(items),
            groups: Vec::new(),
        }),
        choose::headers(row)
            .into_iter()
            .chain([
                Act::OpenPage,
                Act::Discard { confirm: false },
                Act::Start {
                    label: "使用这条".to_owned(),
                    detail: tiers.map(|tiers| format!("{tiers} 档清晰度")),
                    ready: picks.stream_usable_in(streams),
                },
            ])
            .collect(),
    )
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
}
