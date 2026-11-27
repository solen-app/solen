//! 选文件（稿 C6）：种子里有两个以上文件。圆盘让到左边，盘里是选了的总大小；文件列表在它右边。下面两组：下载方式
//! （本机 BT 或交给 PikPak 云离线，来源是磁力链接、登录了 PikPak 时才有）与保存到。

use hs_dlx_app::{Ask, TorrentInfo};

use super::choose::{self, Chip, Choosing, FileItem, Group, GroupBody, Options};
use super::{Act, Around, Big, DiscAt, Note, Pick, Picks, Readout, Scene, steps, tone};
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
            caption: "下载方式",
            body: GroupBody::Chips(vec![
                Chip {
                    label: "本机 BT".to_owned(),
                    selected: !cloud,
                    pick: Pick::Cloud(false),
                },
                Chip {
                    label: "PikPak 云离线".to_owned(),
                    selected: cloud,
                    pick: Pick::Cloud(true),
                },
            ]),
        });
    }
    groups.push(choose::folder(picks, around));
    let start = if cloud {
        Act::Start {
            label: "交给 PikPak 云离线".to_owned(),
            detail: None,
            ready: true,
        }
    } else {
        Act::Start {
            label: format!("开始下载 · {count} 个文件"),
            detail: Some(format::bytes(bytes)),
            ready: count > 0,
        }
    };
    let mut scene = choose::waiting(
        Readout {
            state: "选择文件".into(),
            tone: tone(),
            big: Big::bytes(bytes),
            line: format!("{} 个文件中已选 {count} 个", info.files.len()),
        },
        steps::waiting(row, Ask::Files, &["下载", "做种"]),
        Some(Choosing {
            options: Options::Files(items),
            groups,
        }),
        vec![Act::Discard { confirm: false }, start],
    );
    if cloud {
        scene
            .notes
            .push(Note::plain("云离线下载整个种子，不按所选文件"));
    }
    scene.disc = DiscAt::Aside;
    scene
}
