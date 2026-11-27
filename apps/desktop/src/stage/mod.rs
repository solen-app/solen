//! 舞台：选中任务的样子。每个状态一个模块，给出同一个骨架要填的东西（[`Scene`]）：盘内读数、日冕代表的状态、步骤条、
//! 内容区与操作。各模块只读任务的一行，不碰窗口；骨架怎么排、操作接到哪里在 `crate::shell` 的 stage。
//!
//! 接了准备中与下载中（直播录制与只写出已录的除外）；其余状态（等用户、暂停、失败、完成、做种、直播）[`scene`] 为
//! None，仍画旧任务页。

mod disc;
mod preparing;
mod record;
mod running_cloud;
mod running_file;
mod running_hls;
mod running_torrent;
mod running_web;
mod stats;
mod steps;

use std::path::Path;
use std::time::Instant;

use gpui_kit::{Hsla, SharedString};
use hs_dlx_app::{Kind, Status};
use hs_dlx_scene::Mode;

pub use self::disc::{Big, Readout, disc, readout};
pub use self::record::record;
use crate::tasks::Row;
use crate::widgets::{Stat, Step};

/// 一个状态的舞台要填的东西。
pub struct Scene {
    pub readout: Readout,
    /// 窗口背景的日冕代表的状态
    pub mode: Mode,
    /// 步骤条：从粘贴到完成的各步
    pub steps: Vec<(SharedString, Step)>,
    /// 读数，一行放下
    pub stats: Vec<Stat>,
    /// 读数下面的几行说明
    pub notes: Vec<Note>,
    /// 内容区里有 BT 的「诊断」
    pub diagnose: bool,
    /// 操作一行，从左到右
    pub acts: Vec<Act>,
}

/// 内容区里的一行说明。
pub struct Note {
    pub text: String,
    /// 要留意（警告色）
    pub warn: bool,
}

impl Note {
    pub fn plain(text: impl Into<String>) -> Note {
        Note {
            text: text.into(),
            warn: false,
        }
    }

    pub fn warn(text: impl Into<String>) -> Note {
        Note {
            text: text.into(),
            warn: true,
        }
    }
}

/// 舞台上的一个操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// 放弃任务；`confirm` 时第一次点只要求确认（要删已下的内容），没定下的任务没有本机数据、一次即删
    Discard {
        confirm: bool,
    },
    Pause,
    /// 把还没定下的磁力任务交给 PikPak 云离线
    Offload,
}

/// 画舞台要的、任务的一行以外的东西。
pub struct Around<'a> {
    /// 算速度的时刻
    pub now: Instant,
    /// 此刻的 Unix 秒
    pub unix: i64,
    /// 用户的主目录：路径里的它缩写成 `~`
    pub home: Option<&'a Path>,
    /// PikPak 登录着
    pub pikpak: bool,
}

/// 任务 `row` 此刻的舞台；还是旧任务页画的状态为 None。
pub fn scene(row: &Row, around: &Around<'_>) -> Option<Scene> {
    let mut scene = match &row.task.status {
        Status::Preparing => preparing::scene(row, around),
        Status::Running if row.recording() || row.task.write_only => return None,
        Status::Running => match &row.task.spec.kind {
            Kind::File(_) => running_file::scene(row, around),
            Kind::Hls(_) => running_hls::scene(row, around),
            Kind::Web(_) => running_web::scene(row, around),
            Kind::Torrent(_) => running_torrent::scene(row, around),
            Kind::Cloud(_) => running_cloud::scene(row, around),
            Kind::Pending(_) => {
                unreachable!("还没定下的任务只在准备、等用户、暂停与失败里，定下了才运行")
            }
        },
        Status::Waiting(_)
        | Status::Paused
        | Status::Failed(_)
        | Status::DiscardUnfinished
        | Status::Done => return None,
    };
    if row.discarding {
        scene.readout.state = "放弃中".into();
        scene.readout.line = if row.task.spec.pending().is_some() {
            "删掉这条任务".to_owned()
        } else {
            "停下并删除已下的内容".to_owned()
        };
        scene.mode = Mode::Paused {
            progress: progress_of(scene.mode),
        };
    }
    if !row.idle() {
        scene.acts.clear();
    }
    Some(scene)
}

/// 日冕点亮到哪（0 到 1）。
fn progress_of(mode: Mode) -> f32 {
    match mode {
        Mode::Downloading { progress, .. } | Mode::Paused { progress } => progress,
        Mode::Recording { hour, .. } => hour,
        Mode::Failed { progress } => progress.unwrap_or(1.),
        Mode::Preparing => 0.,
        Mode::Standby | Mode::Choosing | Mode::Asking | Mode::Done | Mode::Seeding { .. } => 1.,
    }
}

/// 在下的任务的操作：放弃（要确认）与暂停。
fn running_acts() -> Vec<Act> {
    vec![Act::Discard { confirm: true }, Act::Pause]
}

/// 读数与步骤条里「正在走」的颜色。
fn tone() -> Hsla {
    crate::theme::accent()
}
