//! 开始前确认：没有要选的（单个文件、只有一档的 HLS、单文件种子），设置里开了「开始前先停下确认」。盘里是识别出的是
//! 什么与大小；下面是输出（HLS）与保存到。

use hs_dlx_app::{Ask, Recognized};

use super::choose::{self, Choosing, Options};
use super::choose_quality::outputs;
use super::{Act, Around, Big, Note, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

pub(super) fn scene(
    row: &Row,
    recognized: &Recognized,
    picks: &Picks,
    around: &Around<'_>,
) -> Scene {
    let mut groups = Vec::new();
    let mut live = false;
    let (state, big, line) = match recognized {
        Recognized::File(info) => {
            let name = info
                .file_name
                .clone()
                .unwrap_or_else(|| row.task.spec.title.clone());
            let resume = if info.accepts_ranges {
                "可续传"
            } else {
                "不支持续传"
            };
            (
                "识别为文件",
                info.length.map_or_else(Big::none, Big::bytes),
                format!("{name} · {resume}"),
            )
        }
        Recognized::Hls(probe) => {
            live = probe.live;
            groups.push(outputs(picks.output));
            let big = if probe.live {
                Big::Phrase("直播".to_owned())
            } else {
                Big::Phrase(format::clock(format::probe_duration(probe)))
            };
            ("识别为 HLS", big, format::describe(probe).join(" · "))
        }
        Recognized::Torrent(info) => (
            "识别为种子",
            Big::bytes(info.files.iter().map(|file| file.size).sum()),
            info.name.clone(),
        ),
    };
    groups.push(choose::folder(picks, around));
    let mut scene = choose::waiting(
        Readout {
            state: state.into(),
            tone: tone(),
            big,
            line,
        },
        steps::waiting(row, Ask::Confirm, &["下载"]),
        Some(Choosing {
            options: Options::None,
            groups,
        }),
        choose::headers(row)
            .into_iter()
            .chain([
                Act::Discard { confirm: false },
                Act::Start {
                    label: if live { "开始录制" } else { "开始下载" }.to_owned(),
                    detail: None,
                    ready: true,
                },
            ])
            .collect(),
    );
    scene
        .notes
        .push(Note::plain("设置中已开启「开始前先停下确认」"));
    scene
}
