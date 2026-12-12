//! 安装插件：网址由某个插件支持，该插件尚未安装、上次安装失败或已损坏。列出来源、申请的权限、运行隔离方式与跟随上游
//! 声明，点「安装并继续」即确认并回到准备中，安装的进度在准备中的舞台上。

use solen_app::plugin::Permission;
use solen_app::{Ask, OfferState, PluginOffer};

use super::choose;
use super::{Act, Big, DISCARD, Note, Readout, Scene, steps, tone};
use crate::format;
use crate::tasks::Row;

pub(super) fn scene(row: &Row, offer: &PluginOffer) -> Scene {
    let (lead, again) = match &offer.state {
        OfferState::Failed(reason) => (
            Note::warn(tr_format!(
                "上次安装 {} 失败：{reason}",
                "上次安裝 {} 失敗：{reason}",
                "Failed to install {}. {reason}",
                crate::i18n::plugin(&offer.name, &offer.name_i18n)
            )),
            false,
        ),
        OfferState::Broken(reason) => (
            Note::warn(tr_format!(
                "{} 无法运行，需要重新安装：{reason}",
                "{} 無法執行，需要重新安裝：{reason}",
                "{} cannot run. Reinstall it. {reason}",
                crate::i18n::plugin(&offer.name, &offer.name_i18n)
            )),
            true,
        ),
        OfferState::Missing => (
            Note::plain(if offer.repository.is_some() {
                tr_format!(
                    "插件仓库中的 {} 支持这个网站，尚未安装",
                    "外掛儲存庫中的 {} 支援這個網站，尚未安裝",
                    "{} in the repository supports this site. Install it to continue.",
                    crate::i18n::plugin(&offer.name, &offer.name_i18n)
                )
            } else {
                tr_format!(
                    "插件 {} 支持这个网站，尚未安装",
                    "外掛 {} 支援這個網站，尚未安裝",
                    "{} supports this site and is not installed.",
                    crate::i18n::plugin(&offer.name, &offer.name_i18n)
                )
            }),
            false,
        ),
    };
    let line = match (offer.size, &offer.version) {
        (Some(bytes), _) => tr_format!("约 {}", "約 {}", "About {}", format::bytes(bytes)),
        (None, Some(version)) => format!("v{version}"),
        (None, None) => String::new(),
    };
    let mut notes = vec![lead];
    match (&offer.repository, &offer.version) {
        (Some(repo), Some(version)) => {
            notes.push(Note::plain(tr_format!(
                "来源：{repo} · {version}",
                "來源：{repo} · {version}",
                "Source · {repo} · {version}"
            )));
        }
        (Some(repo), None) => {
            notes.push(Note::plain(tr_format!(
                "来源：{repo}",
                "來源：{repo}",
                "Source · {repo}"
            )));
        }
        (None, Some(version)) => {
            notes.push(Note::plain(tr_format!(
                "版本：{version}",
                "版本：{version}",
                "Version · {version}"
            )));
        }
        (None, None) => {}
    }
    if let Some(pkg) = &offer.follow {
        notes.push(Note::warn(tr_format!(
            "跟随上游包 {pkg} 自动发版，新版本不经仓库维护者逐版审阅",
            "跟隨上游包 {pkg} 自動發版，新版本不經儲存庫維護者逐版審閱",
            "New versions of {pkg} are published automatically without individual review."
        )));
    }
    let perms = if offer.permissions.is_empty() {
        tr!(
            "未申请额外权限",
            "未申請額外權限",
            "No additional permissions"
        )
        .to_owned()
    } else {
        offer
            .permissions
            .iter()
            .map(|p| permission_label(*p))
            .collect::<Vec<_>>()
            .join(tr!("、", "、", ", "))
    };
    notes.push(Note::plain(tr_format!(
        "权限：{perms}（运行方式：{}）",
        "權限：{perms}（執行方式：{}）",
        "Permissions · {perms} ({})",
        crate::i18n::isolation(offer.isolation)
    )));
    let mut scene = choose::waiting(
        Readout {
            state: tr!("需要安装插件", "需要安裝外掛", "Plugin required").into(),
            tone: tone(),
            big: Big::Phrase(crate::i18n::plugin(&offer.name, &offer.name_i18n).to_owned()),
            line,
        },
        steps::waiting(
            row,
            Ask::Components,
            &[
                tr!("解析", "解析", "Resolve"),
                tr!("下载", "下載", "Download"),
            ],
        ),
        None,
        vec![
            DISCARD,
            Act::ViewPlugin {
                id: offer.id.clone(),
                settings: false,
            },
            Act::SkipInstall,
            Act::Start {
                label: if again {
                    tr!("重新安装并继续", "重新安裝並繼續", "Reinstall and continue")
                } else {
                    tr!("安装并继续", "安裝並繼續", "Install and continue")
                }
                .to_owned(),
                detail: None,
                ready: true,
            },
        ],
    );
    scene.notes.extend(notes);
    scene
}

fn permission_label(permission: Permission) -> &'static str {
    match permission {
        Permission::BrowserCookies => tr!(
            "读取本机浏览器的登录信息（browser-cookies）",
            "讀取本機瀏覽器的登入資訊（browser-cookies）",
            "Read browser sign-in data (browser-cookies)"
        ),
        Permission::AnyHost => tr!(
            "匹配不限主机的网址规则（any-host）",
            "匹配不限主機的網址規則（any-host）",
            "Match URLs on any host (any-host)"
        ),
    }
}
