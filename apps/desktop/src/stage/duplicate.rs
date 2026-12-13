//! 重名询问（2.9）：设置「重名时」选了「询问」且目标路径已存在时停下，让用户选择另存、覆盖或改名。

use solen_app::{Ask, DuplicateOffer};

use super::choose;
use super::{Act, Big, DISCARD, Note, Readout, Scene, steps};
use crate::tasks::Row;
use crate::theme;

pub(super) fn scene(row: &Row, offer: &DuplicateOffer) -> Scene {
    let existing_name = offer.name.clone();
    let mut notes = vec![Note::plain(tr_format!(
        "目标目录中已存在同名文件「{existing_name}」。可自动编号另存、覆盖原文件或输入新文件名。",
        "目標目錄中已存在同名檔案「{existing_name}」。可自動編號另存、覆蓋原檔案或輸入新檔案名稱。",
        "“{existing_name}” already exists in this folder. Save with a new number, overwrite, or rename."
    ))];
    if !offer.can_overwrite {
        notes.push(Note::warn(tr!(
            "有其他未完成的任务正在使用该路径，当前不可覆盖",
            "有其他未完成的任務正在使用該路徑，目前不可覆蓋",
            "Another active task uses this path, so overwriting is unavailable."
        )));
    }
    let mut scene = choose::waiting(
        Readout {
            state: tr!("需要处理", "需要處理", "Needs attention").into(),
            tone: theme::warn(),
            big: Big::Phrase(tr!("已有同名文件", "已有同名檔案", "File already exists").to_owned()),
            line: existing_name,
        },
        steps::waiting(row, Ask::Duplicate, &[tr!("下载", "下載", "Download")]),
        None,
        vec![
            DISCARD,
            Act::DuplicateOverwrite {
                allowed: offer.can_overwrite,
            },
            Act::DuplicateRename,
            Act::DuplicateAutoNumber(offer.suggested.clone()),
        ],
    );
    scene.notes = notes;
    scene.duplicate = Some(offer.clone());
    scene
}
