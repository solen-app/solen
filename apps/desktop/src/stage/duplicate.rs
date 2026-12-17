//! 重名询问（2.9）：设置「重名时」选了「询问」且目标路径已存在时停下，让用户选择另存、覆盖或改名。

use solen_app::{Ask, DuplicateOffer};

use super::choose;
use super::{Act, Big, DISCARD, Note, Readout, Scene, steps};
use crate::tasks::Row;
use crate::theme;

pub(super) fn scene(row: &Row, offer: &DuplicateOffer) -> Scene {
    let existing_name = offer.name.clone();
    let suggested = &offer.suggested;
    let message = if offer.can_overwrite {
        tr_format!(
            "覆盖会替换原文件。要保留原文件，可另存为「{suggested}」。",
            "覆寫會取代原檔案。若要保留原檔案，可另存為「{suggested}」。",
            "Overwrite replaces the original. Save as “{suggested}” to keep both."
        )
    } else {
        tr_format!(
            "可另存为「{suggested}」或输入新名称。",
            "可另存為「{suggested}」或輸入新名稱。",
            "Save as “{suggested}” or enter a different name."
        )
    };
    let mut scene = choose::waiting(
        Readout {
            state: tr!("需要处理", "需要處理", "Needs attention").into(),
            tone: theme::warn(),
            big: Big::Phrase(tr!("名称已占用", "名稱已使用", "Name in use").to_owned()),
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
    scene.notes = vec![Note::plain(message)];
    scene.duplicate = Some(offer.clone());
    scene
}
