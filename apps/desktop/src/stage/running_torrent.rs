//! 下载中 · BT：校验磁盘上已有的、下载、下完收尾（存续传数据、转去做种）。盘里写百分比与已下 / 要下的；读数为下载
//! 与上传的速度、节点、在线的节点能凑齐多少；资源不足与 tracker、BT 代理的问题写在读数下面；内容区里有「诊断」。

use hs_dlx_app::TorrentPhase;
use hs_dlx_scene::Mode;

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
                    state: "下载中".into(),
                    tone: tone(),
                    big: Big::none(),
                    line: "加入 BT 会话".to_owned(),
                },
                Mode::Downloading {
                    progress: 0.,
                    speed,
                },
                steps::running(row, steps::sequence(&["下载", "收尾"], 0)),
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
    let reachable =
        (progress.pieces > 0).then(|| progress.reachable as f32 / progress.pieces as f32);
    let (state, tone_now, big, line, shown, stages, at) = match progress.phase {
        TorrentPhase::Checking { progress: share } => (
            "校验中",
            tone(),
            Big::percent(share),
            "校验磁盘上已有的文件".to_owned(),
            share,
            &["校验", "下载", "收尾"][..],
            0,
        ),
        TorrentPhase::Downloading if progress.peers == 0 => (
            "查找节点",
            tone(),
            Big::percent(fraction),
            format!(
                "{amount} · {}",
                if progress.tracker_error.is_some() {
                    "tracker 报错"
                } else {
                    "尚未连接节点"
                }
            ),
            fraction,
            &["下载", "收尾"][..],
            0,
        ),
        TorrentPhase::Downloading if progress.scarce => (
            "资源不足",
            crate::theme::warn(),
            Big::percent(fraction),
            amount,
            fraction,
            &["下载", "收尾"][..],
            0,
        ),
        TorrentPhase::Downloading => (
            "下载中",
            tone(),
            Big::percent(fraction),
            amount,
            fraction,
            &["下载", "收尾"][..],
            0,
        ),
        // 做种在任务完成之后，那时不在这里画
        TorrentPhase::Finishing | TorrentPhase::Seeding => (
            "收尾",
            tone(),
            Big::percent(1.),
            "正在保存续传数据".to_owned(),
            1.,
            &["下载", "收尾"][..],
            1,
        ),
    };
    let mut notes = Vec::new();
    if progress.scarce
        && let Some(share) = reachable
    {
        notes.push(Note::warn(format!(
            "在线节点只有 {}% 的内容，需要等待更多节点上线",
            (share * 100.).floor()
        )));
    }
    if let Some(error) = &progress.tracker_error {
        notes.push(Note::warn(format!("tracker 报错：{error}")));
    }
    if let Some(problem) = &progress.proxy_problem {
        notes.push(Note::warn(format!("BT 代理：{problem}")));
    }
    let stats = vec![
        stats::download_speed(row, around.now),
        stats::speed("上传", progress.upload_rate as f64, None),
        Stat::new("节点", progress.peers.to_string()).unit(format!("做种 {}", progress.seeds)),
        Stat::new(
            "可下载",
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
