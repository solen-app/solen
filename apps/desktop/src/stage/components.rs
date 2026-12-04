//! 安装插件：网页要交给 yt-dlp 解析，yt-dlp 没装好（没装、上次没装成、装坏了）。点了安装即回到准备中，安装的进度在
//! 准备中的舞台上。

use hs_dlx_app::{Ask, WebState};

use super::choose;
use super::{Act, Big, DISCARD, Note, Readout, Scene, steps, tone};
use crate::tasks::Row;

pub(super) fn scene(row: &Row, state: &WebState) -> Scene {
    let (note, again) = match state {
        WebState::Failed(reason) => (Note::warn(format!("上次安装失败：{reason}")), false),
        WebState::Broken(reason) => (
            Note::warn(format!("yt-dlp 无法运行，需要重新安装：{reason}")),
            true,
        ),
        WebState::Missing
        | WebState::Unavailable
        | WebState::Installing(_)
        | WebState::Ready(_)
        | WebState::Updating { .. }
        | WebState::UpdateFailed { .. } => (
            Note::plain("网页需要先由 yt-dlp 解析，yt-dlp 尚未安装"),
            false,
        ),
    };
    let mut scene = choose::waiting(
        Readout {
            state: "需要安装插件".into(),
            tone: tone(),
            big: Big::Phrase("yt-dlp".to_owned()),
            line: "约 11 MB".to_owned(),
        },
        steps::waiting(row, Ask::Components, &["解析", "下载"]),
        None,
        vec![
            DISCARD,
            Act::SkipInstall,
            Act::Start {
                label: if again {
                    "重新安装并继续"
                } else {
                    "安装并继续"
                }
                .to_owned(),
                detail: None,
                ready: true,
            },
        ],
    );
    scene.notes.push(note);
    scene
}
