//! 下载中 · BT：校验磁盘上已有的、下载、下完收尾（存续传数据、转去做种）。盘里写百分比与已下 / 要下的；读数为下载
//! 与上传的速度、节点、在线的节点能凑齐多少；资源不足与 tracker、BT 代理的问题写在读数下面；内容区里有「诊断」。

use solen_app::TorrentPhase;
use solen_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, stats, steps, tone};
use crate::format;
use crate::tasks::Row;
use crate::widgets::Stat;

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let speed = row.rate.bytes_per_second(around.now);
    let Some(progress) = row.torrent_progress.as_ref() else {
        return Scene {
            stats: vec![stats::saved_to(row, around)],
            ..Scene::new(
                Readout {
                    state: tr!("下载中", "下載中", "Downloading").into(),
                    tone: tone(),
                    big: Big::none(),
                    line: tr!("加入 BT 会话", "加入 BT 會話", "Joining BT session").to_owned(),
                },
                Mode::Downloading {
                    progress: 0.,
                    speed,
                },
                steps::running(
                    row,
                    steps::sequence(
                        &[
                            tr!("下载", "下載", "Download"),
                            tr!("收尾", "收尾", "Finishing"),
                        ],
                        0,
                    ),
                ),
            )
        };
    };
    let fraction = if progress.wanted > 0 {
        (progress.done as f64 / progress.wanted as f64).min(1.) as f32
    } else {
        0.
    };
    let amount = format!(
        "{} / {}",
        format::bytes(progress.done),
        format::bytes(progress.wanted)
    );
    let reachable = (progress.peers > 0 && progress.pieces > 0)
        .then_some(progress.reachable as f32 / progress.pieces as f32);
    let (state, tone_now, big, line, shown, stages, at) = match progress.phase {
        TorrentPhase::Checking { progress: share } => (
            tr!("校验中", "驗證中", "Verifying"),
            tone(),
            Big::percent(share),
            tr!(
                "校验磁盘上已有的文件",
                "驗證磁碟上已有的檔案",
                "Verifying existing files"
            )
            .to_owned(),
            share,
            &[
                tr!("校验", "驗證", "Verify"),
                tr!("下载", "下載", "Download"),
                tr!("收尾", "收尾", "Finishing"),
            ][..],
            0,
        ),
        TorrentPhase::Downloading if progress.peers == 0 => (
            tr!("查找节点", "查找節點", "Finding peers"),
            tone(),
            Big::percent(fraction),
            format!(
                "{amount} · {}",
                if progress.tracker_error.is_some() {
                    tr!("tracker 报错", "tracker 報錯", "Tracker error")
                } else {
                    tr!("尚未连接节点", "尚未連接節點", "No connected peers")
                }
            ),
            fraction,
            &[
                tr!("下载", "下載", "Download"),
                tr!("收尾", "收尾", "Finishing"),
            ][..],
            0,
        ),
        TorrentPhase::Downloading if progress.scarce => (
            tr!("资源不足", "資源不足", "Incomplete"),
            crate::theme::warn(),
            Big::percent(fraction),
            amount,
            fraction,
            &[
                tr!("下载", "下載", "Download"),
                tr!("收尾", "收尾", "Finishing"),
            ][..],
            0,
        ),
        TorrentPhase::Downloading => (
            tr!("下载中", "下載中", "Downloading"),
            tone(),
            Big::percent(fraction),
            amount,
            fraction,
            &[
                tr!("下载", "下載", "Download"),
                tr!("收尾", "收尾", "Finishing"),
            ][..],
            0,
        ),
        // 做种在任务完成之后，那时不在这里画
        TorrentPhase::Finishing | TorrentPhase::Seeding => (
            tr!("收尾", "收尾", "Finishing"),
            tone(),
            Big::percent(1.),
            tr!("正在保存续传数据", "正在儲存續傳資料", "Saving resume data").to_owned(),
            1.,
            &[
                tr!("下载", "下載", "Download"),
                tr!("收尾", "收尾", "Finishing"),
            ][..],
            1,
        ),
    };
    let mut notes = Vec::new();
    if progress.scarce
        && let Some(share) = reachable
    {
        notes.push(Note::warn(tr_format!(
            "在线节点只有 {}% 的内容，需要等待更多节点上线",
            "線上節點只有 {}% 的內容，需要等待更多節點上線",
            "Online peers have only {}% of the content. Waiting for more peers.",
            (share * 100.).floor()
        )));
    }
    if let Some(error) = &progress.tracker_error {
        notes.push(Note::warn(tr_format!(
            "tracker 报错：{error}",
            "tracker 報錯：{error}",
            "Tracker error · {error}"
        )));
    }
    if let Some(problem) = &progress.proxy_problem {
        notes.push(Note::warn(tr_format!(
            "BT 代理：{problem}",
            "BT 代理：{problem}",
            "BT proxy · {problem}"
        )));
    }
    let stats = vec![
        stats::download_speed(row, around.now),
        stats::speed(
            tr!("上传", "上傳", "Upload"),
            progress.upload_rate as f64,
            None,
        ),
        Stat::new(tr!("节点", "節點", "Peers"), progress.peers.to_string()).unit(tr_format!(
            "做种 {}",
            "做種 {}",
            "Seeds {}",
            progress.seeds
        )),
        Stat::new(
            tr!("可下载", "可下載", "Availability"),
            reachable.map_or_else(
                || "—".to_owned(),
                |share| format!("{}", (share * 100.).floor()),
            ),
        )
        .unit(if reachable.is_some() { "%" } else { "" }),
    ];
    Scene {
        stats,
        notes,
        diagnose: true,
        ..Scene::new(
            Readout {
                state: state.into(),
                tone: tone_now,
                big,
                line,
            },
            Mode::Downloading {
                progress: shown,
                speed,
            },
            steps::running(row, steps::sequence(stages, at)),
        )
    }
}
