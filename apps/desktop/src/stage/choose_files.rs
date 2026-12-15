//! 选文件（稿 C6）：种子里有两个以上文件。圆盘让到左边，盘里是选了的总大小；文件列表在它右边。下面两组：下载方式
//! （本机 BT 或交给 PikPak 云离线，来源是磁力链接、登录了 PikPak 时才有）与保存到。

use solen_app::{Ask, TorrentInfo};

use super::choose::{self, Chip, Choosing, FileItem, Group, GroupBody, Options};
use super::{Act, Around, Big, DISCARD, DiscAt, Note, Pick, Picks, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

/// `pikpak` 为来源是磁力链接、登录了 PikPak：可以改交给云离线。
pub(super) fn scene(
    row: &Row,
    info: &TorrentInfo,
    pikpak: bool,
    picks: &Picks,
    around: &Around<'_>,
) -> Scene {
    let (count, bytes) = info
        .files
        .iter()
        .zip(&picks.wanted)
        .filter(|(_, wanted)| **wanted)
        .fold((0, 0), |(count, bytes), (file, _)| {
            (count + 1, bytes + file.size)
        });
    let items = info
        .files
        .iter()
        .zip(&picks.wanted)
        .enumerate()
        .map(|(at, (file, wanted))| FileItem {
            at,
            // 多文件的种子各路径以种子名的目录开头，标题已写着种子名
            path: file
                .path
                .strip_prefix(&info.name)
                .and_then(|rest| rest.strip_prefix(std::path::MAIN_SEPARATOR))
                .unwrap_or(&file.path)
                .to_owned(),
            size: format::bytes(file.size),
            wanted: *wanted,
        })
        .collect();
    let cloud = pikpak && picks.cloud;
    let mut groups = Vec::new();
    if pikpak {
        groups.push(Group {
            caption: tr!("下载方式", "下載方式", "Method"),
            body: GroupBody::Chips(vec![
                Chip {
                    label: tr!("本机 BT", "本機 BT", "Local BT").to_owned(),
                    selected: !cloud,
                    pick: Pick::Cloud(false),
                },
                Chip {
                    label: tr!("PikPak 云离线", "PikPak 雲離線", "PikPak cloud download")
                        .to_owned(),
                    selected: cloud,
                    pick: Pick::Cloud(true),
                },
            ]),
        });
    }
    groups.push(choose::folder(picks, around));
    let start = if cloud {
        Act::Start {
            label: tr!("交给 PikPak 云离线", "交給 PikPak 雲離線", "Send to PikPak").to_owned(),
            detail: None,
            ready: true,
        }
    } else {
        Act::Start {
            label: tr_format!(
                "开始下载 · {count} 个文件",
                "開始下載 · {count} 個檔案",
                "Download · Files {count}"
            ),
            detail: Some(format::bytes(bytes)),
            ready: count > 0,
        }
    };
    let mut scene = choose::waiting(
        Readout {
            state: tr!("选择文件", "選擇檔案", "Choose files").into(),
            tone: tone(),
            big: Big::bytes(bytes),
            line: tr_format!(
                "{} 个文件中已选 {count} 个",
                "{} 個檔案中已選 {count} 個",
                "{count} of {} files selected",
                info.files.len()
            ),
        },
        steps::waiting(
            row,
            Ask::Files,
            &[tr!("下载", "下載", "Download"), tr!("做种", "做種", "Seed")],
        ),
        Some(Choosing {
            options: Options::Files(items),
            groups,
        }),
        vec![DISCARD, start],
    );
    if cloud {
        scene.notes.push(Note::plain(tr!(
            "云离线下载整个种子，不按所选文件",
            "雲離線下載整個種子，不按所選檔案",
            "Cloud downloads include the entire torrent regardless of selection."
        )));
    }
    scene.disc = DiscAt::Aside;
    scene
}
