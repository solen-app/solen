//! 云离线任务的文件：取回到哪了。

use solen_app::{CloudFile, CloudProgress, Status};

use crate::format;
use crate::tasks::{Disk, Row};

/// 一个文件一行。
pub struct FileLine {
    pub name: String,
    pub size: String,
    pub state: String,
    /// 正在取回或校验
    pub active: bool,
    /// 已从网盘删除，不取回
    pub skipped: bool,
}

/// 云离线任务 `row` 的文件；别的任务与还没列出文件的为空。
pub(super) fn lines(row: &Row) -> Vec<FileLine> {
    let Disk::Cloud(files) = &row.disk else {
        return Vec::new();
    };
    let progress = row
        .cloud_progress
        .as_ref()
        .filter(|_| row.task.status == Status::Running);
    files
        .iter()
        .enumerate()
        .map(|(index, file)| line(row, index, file, progress))
        .collect()
}

fn line(row: &Row, index: usize, file: &CloudFile, progress: Option<&CloudProgress>) -> FileLine {
    let percent = |done: u64| format!("{}%", done.min(file.size) * 100 / file.size.max(1));
    let now = match progress {
        Some(CloudProgress::Fetching {
            index: at, file, ..
        }) if *at == index => Some(tr_format!(
            "取回中 · {}",
            "取回中 · {}",
            "Fetching · {}",
            percent(file.bytes)
        )),
        Some(CloudProgress::Verifying {
            index: at, checked, ..
        }) if *at == index => Some(tr_format!(
            "校验中 · {}",
            "驗證中 · {}",
            "Verifying · {}",
            percent(*checked)
        )),
        _ => None,
    };
    let active = now.is_some();
    let state = now.unwrap_or_else(|| {
        if file.done {
            tr!("已校验", "已驗證", "Verified")
        } else if file.skipped {
            tr!("已从网盘删除", "已從雲端硬碟刪除", "Removed from cloud")
        } else if file.fetched {
            tr!("待校验", "待驗證", "Awaiting verification")
        } else {
            tr!("等待", "等待", "Waiting")
        }
        .to_owned()
    });
    FileLine {
        // 内容的根就是这个文件时没有相对路径
        name: if file.path.is_empty() {
            row.task.spec.title.clone()
        } else {
            file.path.clone()
        },
        size: format::bytes(file.size),
        state,
        active,
        skipped: file.skipped,
    }
}
