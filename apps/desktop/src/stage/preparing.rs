//! 准备中：认地址、解析网页、装组件、取种子信息、排队等网页、在网页里找流。盘里写这一步与准备了多久；取种子信息时
//! 内容区是节点数与 tracker、公共 tracker 列表、BT 代理的问题。

use std::time::Duration;

use hs_dlx_app::{MetadataProgress, Stage, Step};
use hs_dlx_scene::Mode;

use super::steps::{self, Doing};
use super::{Act, Around, Big, Note, Readout, Scene, tone};
use crate::format;
use crate::tasks::{Row, Walked};
use crate::widgets::Stat;

/// 取种子信息多久还没连上节点，就提示去网络检测看看。
const NO_PEERS_HINT: Duration = Duration::from_secs(60);

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let step = match &row.preparation {
        Some(Stage::Working(step)) => Some(step),
        Some(Stage::Asking(_)) | None => None,
    };
    // 系统时钟被往回调过时按刚开始算
    let elapsed =
        Duration::from_secs(u64::try_from(around.unix - row.task.created_at).unwrap_or(0));
    let (big, detail) = match step {
        None => ("准备中", None),
        Some(Step::Identifying) => ("认地址", None),
        Some(Step::Resolving { .. }) => ("解析网页", None),
        Some(Step::Installing(progress)) => ("安装 yt-dlp", Some(format::web_install(progress))),
        Some(Step::Metadata(progress)) => {
            ("取种子信息", Some(format!("{} 个节点", progress.peers)))
        }
        Some(Step::PageQueued { away: true, .. }) => {
            ("排队等网页", Some("主窗口打开时才轮得到".to_owned()))
        }
        Some(Step::PageQueued { ahead: 0, .. }) => ("排队等网页", None),
        Some(Step::PageQueued { ahead, .. }) => ("排队等网页", Some(format!("前面 {ahead} 个"))),
        Some(Step::Page { found: 0 }) => ("在网页里找流", None),
        Some(Step::Page { found }) => ("在网页里找流", Some(format!("找到 {found} 条"))),
        Some(Step::Probing) => ("探测找到的流", None),
        Some(Step::Starting) => ("开始下载", None),
    };
    let line = [detail, Some(format!("已过 {}", format::duration(elapsed)))]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let doing = match step {
        Some(Step::Starting) => Doing::Starting,
        Some(step) => Doing::At(walked(step)),
        None => Doing::Unknown,
    };
    let (stats, notes) = match step {
        Some(Step::Metadata(progress)) if row.task.spec.url.scheme() == "magnet" => {
            metadata(progress, elapsed)
        }
        _ => (Vec::new(), Vec::new()),
    };
    let mut acts = vec![Act::Discard { confirm: false }, Act::Pause];
    if row.task.spec.url.scheme() == "magnet" && around.pikpak {
        acts.push(Act::Offload);
    }
    Scene {
        readout: Readout {
            state: "准备中".into(),
            tone: tone(),
            big: Big::Phrase(big.to_owned()),
            line,
        },
        mode: Mode::Preparing,
        steps: steps::preparing(row, doing),
        stats,
        notes,
        diagnose: false,
        disc: super::DiscAt::STAGE,
        choosing: None,
        acts,
    }
}

/// 准备的一步（取名、建任务目录之外的）是走过的哪一种。
fn walked(step: &Step) -> Walked {
    match step {
        Step::Identifying => Walked::Identify,
        Step::Resolving { .. } => Walked::Resolve,
        Step::Installing(_) => Walked::Install,
        Step::Metadata(_) => Walked::Metadata,
        Step::PageQueued { .. } => Walked::PageQueue,
        Step::Page { .. } => Walked::Page,
        Step::Probing => Walked::Probe,
        Step::Starting => unreachable!("取名、建任务目录不算一步，调用方已分开"),
    }
}

/// 磁力链接取种子信息时：节点数；tracker、公共 tracker 列表与 BT 代理的问题；准备了 `elapsed` 还没连上节点时提示去
/// 网络检测。
fn metadata(progress: &MetadataProgress, elapsed: Duration) -> (Vec<Stat>, Vec<Note>) {
    let mut notes = Vec::new();
    if let Some(error) = &progress.tracker_error {
        notes.push(Note::warn(format!("tracker 报错：{error}")));
    }
    if let Some(error) = &progress.public_trackers_error {
        notes.push(Note::warn(format!(
            "公共 tracker 列表没取到，隔一阵再取：{error}"
        )));
    }
    if let Some(problem) = &progress.proxy_problem {
        notes.push(Note::warn(format!("BT 代理：{problem}")));
    }
    if progress.peers == 0 && elapsed >= NO_PEERS_HINT {
        notes.push(Note::plain(
            "一直找不到节点时，可到设置里的「网络检测」看是哪里不通",
        ));
    } else {
        notes.push(Note::plain("没有节点有这个种子时会一直找"));
    }
    (vec![Stat::new("节点", progress.peers.to_string())], notes)
}
