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
            Note::warn(format!("上次安装 {} 失败：{reason}", offer.name)),
            false,
        ),
        OfferState::Broken(reason) => (
            Note::warn(format!("{} 无法运行，需要重新安装：{reason}", offer.name)),
            true,
        ),
        OfferState::Missing => (
            Note::plain(if offer.repository.is_some() {
                format!("插件仓库中的 {} 支持这个网站，尚未安装", offer.name)
            } else {
                format!("插件 {} 支持这个网站，尚未安装", offer.name)
            }),
            false,
        ),
    };
    let line = match (offer.size, &offer.version) {
        (Some(bytes), _) => format!("约 {}", format::bytes(bytes)),
        (None, Some(version)) => format!("v{version}"),
        (None, None) => String::new(),
    };
    let mut notes = vec![lead];
    match (&offer.repository, &offer.version) {
        (Some(repo), Some(version)) => {
            notes.push(Note::plain(format!("来源：{repo} · {version}")));
        }
        (Some(repo), None) => {
            notes.push(Note::plain(format!("来源：{repo}")));
        }
        (None, Some(version)) => {
            notes.push(Note::plain(format!("版本：{version}")));
        }
        (None, None) => {}
    }
    if let Some(pkg) = &offer.follow {
        notes.push(Note::warn(format!(
            "跟随上游包 {pkg} 自动发版，新版本不经仓库维护者逐版审阅"
        )));
    }
    let perms = if offer.permissions.is_empty() {
        "未申请额外权限".to_owned()
    } else {
        offer
            .permissions
            .iter()
            .map(|p| permission_label(*p))
            .collect::<Vec<_>>()
            .join("、")
    };
    notes.push(Note::plain(format!(
        "权限：{perms}（运行方式：{}）",
        offer.isolation
    )));
    let mut scene = choose::waiting(
        Readout {
            state: "需要安装插件".into(),
            tone: tone(),
            big: Big::Phrase(offer.name.clone()),
            line,
        },
        steps::waiting(row, Ask::Components, &["解析", "下载"]),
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
    scene.notes.extend(notes);
    scene
}

fn permission_label(permission: Permission) -> &'static str {
    match permission {
        Permission::BrowserCookies => "读取本机浏览器的登录信息（browser-cookies）",
        Permission::AnyHost => "匹配不限主机的网址规则（any-host）",
    }
}
