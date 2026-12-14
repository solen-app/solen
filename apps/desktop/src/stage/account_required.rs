//! 任务因协议 2 `account_required` 暂停等待插件账号登录时的舞台引导视图（未展开交互面板前）。

use solen_app::{AccountOffer, Ask};
use solen_scene::Mode;

use super::{Act, Around, Big, DISCARD, Note, Readout, Scene, choose, steps};
use crate::plugins::text as plugin_text;
use crate::tasks::Row;
use crate::theme;

pub(super) fn scene(row: &Row, offer: &AccountOffer, around: &Around<'_>) -> Scene {
    let lang = crate::i18n::current();
    let plugin_name = crate::i18n::plugin(&offer.name, &offer.name_i18n);
    let mut notes = Vec::new();
    let message = offer
        .prompt
        .map_or(offer.message.as_str(), |p| p.text(lang));
    if !message.trim().is_empty() {
        notes.push(Note::plain(message.to_owned()));
    }
    let notice = offer
        .mismatch
        .as_ref()
        .map(|m| m.format(lang))
        .or_else(|| offer.notice.clone());
    if let Some(notice) = notice {
        notes.push(Note::warn(notice));
    }

    let mut source_parts = Vec::new();
    if let Some(ver) = &offer.version {
        source_parts.push(format!("{plugin_name} v{ver}"));
    } else {
        source_parts.push(plugin_name.to_owned());
    }
    if let Some(src) = &offer.source {
        source_parts.push(plugin_text::source_label(src));
    }
    if let Some(commit) = offer.commit.as_deref().filter(|s| !s.is_empty()) {
        source_parts.push(plugin_text::short_commit(commit).to_owned());
    }
    notes.push(Note::plain(tr_format!(
        "插件来源：{}",
        "外掛來源：{}",
        "Plugin · {}",
        source_parts.join(" · ")
    )));

    if around.other_waiting_for_account > 0 {
        let k = around.other_waiting_for_account;
        notes.push(Note::plain(tr_format!(
            "另有 {k} 个任务等待这个账号，登录后一起继续。",
            "另有 {k} 個任務等待這個帳號，登入後一起繼續。",
            "{k} other tasks are waiting for this account and will resume together."
        )));
    }

    let mut scene = Scene {
        mode: Mode::Asking,
        ..choose::waiting(
            Readout {
                state: tr!("等你处理", "等你處理", "Needs attention").into(),
                tone: theme::warn(),
                big: Big::Phrase(tr!("需要登录", "需要登入", "Sign-in required").to_owned()),
                line: plugin_name.to_owned(),
            },
            steps::waiting(row, Ask::AccountRequired, &steps::stages(row)),
            None,
            vec![
                DISCARD,
                Act::ViewPlugin {
                    id: offer.plugin.clone(),
                    settings: false,
                },
                Act::PluginLogin {
                    plugin: offer.plugin.clone(),
                },
            ],
        )
    };
    scene.notes.extend(notes);
    scene
}
