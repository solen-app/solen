//! 准备中：认地址、解析网页、装组件、取种子信息、排队等网页、在网页里找流。盘里写这一步与准备了多久；取种子信息时
//! 内容区是节点数与 tracker、公共 tracker 列表、BT 代理的问题。

use std::time::Duration;

use solen_app::{Action, MetadataProgress, Stage, Step};
use solen_scene::Mode;

use super::steps::{self, Doing};
use super::{Act, Around, Big, DISCARD, Note, Rank, Readout, Scene, tone};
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
    let (big, detail): (String, Option<String>) = match step {
        None => (tr!("准备中", "準備中", "Preparing").to_owned(), None),
        Some(Step::Identifying) => (tr!("识别地址", "識別位址", "Check link").to_owned(), None),
        Some(Step::Resolving { .. }) => (
            tr!("解析网页", "解析網頁", "Resolving page").to_owned(),
            None,
        ),
        Some(Step::Installing {
            name,
            name_i18n,
            progress,
            ..
        }) => {
            let name = crate::i18n::plugin(name, name_i18n);
            (
                tr_format!("安装 {name}", "安裝 {name}", "Install {name}"),
                Some(format::plugin_install(progress)),
            )
        }
        Some(Step::Metadata(progress)) => (
            tr!("获取种子信息", "獲取種子資訊", "Get metadata").to_owned(),
            Some(tr_format!(
                "{} 个节点",
                "{} 個節點",
                "Peers · {}",
                progress.peers
            )),
        ),
        Some(Step::PageQueued { away: true, .. }) => (
            tr!("等待网页", "等待網頁", "Waiting for browser").to_owned(),
            Some(
                tr!(
                    "打开主窗口后继续",
                    "開啟主視窗後繼續",
                    "Open the main window to resume"
                )
                .to_owned(),
            ),
        ),
        Some(Step::PageQueued { ahead: 0, .. }) => (
            tr!("等待网页", "等待網頁", "Waiting for browser").to_owned(),
            None,
        ),
        Some(Step::PageQueued { ahead, .. }) => (
            tr!("等待网页", "等待網頁", "Waiting for browser").to_owned(),
            Some(tr_format!(
                "前面 {ahead} 个",
                "前面 {ahead} 個",
                "{ahead} ahead"
            )),
        ),
        Some(Step::Page { found: 0 }) => (
            tr!("查找视频流", "查找影音串流", "Find streams").to_owned(),
            None,
        ),
        Some(Step::Page { found }) => (
            tr!("查找视频流", "查找影音串流", "Find streams").to_owned(),
            Some(tr_format!(
                "找到 {found} 条",
                "找到 {found} 條",
                "{found} found"
            )),
        ),
        Some(Step::Probing) => (
            tr!("检测视频流", "檢測影音串流", "Check streams").to_owned(),
            None,
        ),
        Some(Step::Starting) => (
            tr!("开始下载", "開始下載", "Start download").to_owned(),
            None,
        ),
    };
    let line = [
        detail,
        Some(tr_format!(
            "已过 {}",
            "已過 {}",
            "Elapsed {}",
            format::duration(elapsed)
        )),
    ]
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
    let mut acts = vec![DISCARD, Act::Do(Action::Pause, Rank::Secondary)];
    if row.task.spec.url.scheme() == "magnet" && around.pikpak {
        acts.push(Act::Offload);
    }
    Scene {
        stats,
        notes,
        acts,
        ..Scene::new(
            Readout {
                state: tr!("准备中", "準備中", "Preparing").into(),
                tone: tone(),
                big: Big::Phrase(big),
                line,
            },
            Mode::Preparing,
            steps::preparing(row, doing),
        )
    }
}

/// 准备的一步（取名、建任务目录之外的）是走过的哪一种。
fn walked(step: &Step) -> Walked {
    match step {
        Step::Identifying => Walked::Identify,
        Step::Resolving { .. } => Walked::Resolve,
        Step::Installing { .. } => Walked::Install,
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
        notes.push(Note::warn(tr_format!(
            "tracker 报错：{error}",
            "tracker 報錯：{error}",
            "Tracker error · {error}"
        )));
    }
    if let Some(error) = &progress.public_trackers_error {
        notes.push(Note::warn(tr_format!(
            "公共 tracker 列表获取失败，稍后重试：{error}",
            "公共 tracker 清單獲取失敗，稍後重試：{error}",
            "Could not fetch public trackers. Retrying later. {error}"
        )));
    }
    if let Some(problem) = &progress.proxy_problem {
        notes.push(Note::warn(tr_format!(
            "BT 代理：{problem}",
            "BT 代理：{problem}",
            "BT proxy · {problem}"
        )));
    }
    if progress.peers == 0 && elapsed >= NO_PEERS_HINT {
        notes.push(Note::plain(tr!(
            "长时间没有节点时，可在设置中运行「网络检测」",
            "長時間沒有節點時，可在設定中執行「網路檢測」",
            "If no peers appear, run Network check in Settings."
        )));
    } else {
        notes.push(Note::plain(tr!(
            "没有节点提供该种子时会持续查找",
            "沒有節點提供該種子時會持續查找",
            "Searching until a peer provides the metadata."
        )));
    }
    (
        vec![Stat::new(
            tr!("节点", "節點", "Peers"),
            progress.peers.to_string(),
        )],
        notes,
    )
}
