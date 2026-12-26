//! 步骤条的各步：准备时走过的（这次打开应用以来记下的 [`Row::trail`]；没记下时按任务的种类写它必经的一步），加上
//! 这种任务下载的各步。

use gpui_kit::SharedString;
use solen_app::{Ask, FailureKind, Kind, OutputSpec, PageAsk, Status};

use crate::tasks::{Disk, Row, Walked};
use crate::widgets::Step;

/// 步骤条上的一步。
pub type Item = (SharedString, Step);

/// 准备时走过的一步叫什么。
fn label(walked: Walked) -> &'static str {
    match walked {
        Walked::Identify => tr!("识别地址", "識別位址", "Check link"),
        Walked::Resolve => tr!("解析网页", "解析網頁", "Resolving page"),
        Walked::Install => tr!("安装插件", "安裝外掛", "Install plugin"),
        Walked::Metadata => tr!("获取种子信息", "獲取種子資訊", "Get metadata"),
        Walked::PageQueue => tr!("等待网页", "等待網頁", "Waiting for browser"),
        Walked::Page => tr!("查找视频流", "查找影音串流", "Find streams"),
        Walked::Probe => tr!("检测", "檢測", "Check"),
        Walked::Ask(ask) => match ask {
            Ask::Quality => tr!("选画质", "選畫質", "Choose quality"),
            Ask::Files => tr!("选文件", "選檔案", "Choose files"),
            Ask::Stream => tr!("选择视频", "選擇影片", "Choose video"),
            Ask::Confirm => tr!("确认", "確認", "Confirm"),
            Ask::Components => tr!("确认安装", "確認安裝", "Confirm install"),
            Ask::Duplicate => tr!("重名处理", "重名處理", "File exists"),
            Ask::AccountRequired => tr!("需要登录", "需要登入", "Sign-in required"),
            Ask::Page(PageAsk::Challenge) => tr!("人机验证", "人機驗證", "Verification"),
            Ask::Page(PageAsk::Login) => tr!("登录", "登入", "Sign in"),
            Ask::Page(PageAsk::Play) => tr!("播放视频", "播放影片", "Play video"),
        },
    }
}

/// 准备时走过的各步；没记下时为这条任务必经的一步：磁力链接取种子信息、种子文件读种子、别的认地址。
fn walked(row: &Row) -> Vec<&'static str> {
    if !row.trail.is_empty() {
        return row.trail.iter().map(|walked| label(*walked)).collect();
    }
    vec![match row.task.spec.url.scheme() {
        "magnet" => tr!("获取种子信息", "獲取種子資訊", "Get metadata"),
        "file" => tr!("读取种子", "讀取種子", "Read torrent"),
        _ => tr!("识别地址", "識別位址", "Check link"),
    }]
}

/// 准备中的任务在做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Doing {
    /// 在走这一步（准备的每一步都记进了 [`Row::trail`]）
    At(Walked),
    /// 都定了，在取名、建任务目录，随即开始下载
    Starting,
    /// 服务还没报来走到哪
    Unknown,
}

/// 准备中：走过的为已走，正在走的那一步之后记着的为还没到（暂停后从头准备，重走一遍）；最后是「下载」，取名、建
/// 任务目录时它正在走。不知道走到哪时最后走到的一步正在走。
pub fn preparing(row: &Row, doing: Doing) -> Vec<Item> {
    let labels = walked(row);
    let at = match doing {
        Doing::At(now) => row.trail.iter().position(|walked| *walked == now),
        Doing::Unknown => labels.len().checked_sub(1),
        Doing::Starting => None,
    };
    let mut items: Vec<Item> = labels
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let step = match at {
                Some(at) if index == at => Step::Now,
                Some(at) if index > at => Step::Waiting,
                _ => Step::Done,
            };
            (text.into(), step)
        })
        .collect();
    let download = if doing == Doing::Starting {
        Step::Now
    } else {
        Step::Waiting
    };
    items.push((tr!("下载", "下載", "Download").into(), download));
    items
}

/// 在下：走过的都已走，后面是这种任务下载的各步 `stages`（名字与走到哪）。
pub fn running(row: &Row, stages: impl IntoIterator<Item = (&'static str, Step)>) -> Vec<Item> {
    walked(row)
        .into_iter()
        .map(|text| (text.into(), Step::Done))
        .chain(
            stages
                .into_iter()
                .map(|(text, step)| (SharedString::from(text), step)),
        )
        .collect()
}

/// 定下的任务 `row` 下载的各步。
pub fn stages(row: &Row) -> Vec<&'static str> {
    match &row.task.spec.kind {
        Kind::Pending(_) => vec![tr!("下载", "下載", "Download")],
        Kind::Hls(hls) => vec![
            if row.recording() || row.task.write_only {
                tr!("录制", "錄製", "Record")
            } else {
                tr!("下载", "下載", "Download")
            },
            match hls.output {
                OutputSpec::Hls(_) => tr!("写出本地 HLS", "輸出本地 HLS", "Save local HLS"),
                OutputSpec::Matroska(_) if hls.audio_only => {
                    tr!("写出 MKA", "輸出 MKA", "Save MKA")
                }
                OutputSpec::Matroska(_) => tr!("写出 MKV", "輸出 MKV", "Save MKV"),
                OutputSpec::Mp4(_) | OutputSpec::Both { .. } if hls.audio_only => {
                    tr!("写出 M4A", "輸出 M4A", "Save M4A")
                }
                OutputSpec::Mp4(_) | OutputSpec::Both { .. } => {
                    tr!("写出 MP4", "輸出 MP4", "Save MP4")
                }
            },
        ],
        Kind::FlvLive(flv) => vec![
            tr!("录制", "錄製", "Record"),
            match flv.container {
                solen_app::FlvLiveContainer::Mp4 => tr!("写出 MP4", "輸出 MP4", "Save MP4"),
                solen_app::FlvLiveContainer::Matroska => tr!("写出 MKV", "輸出 MKV", "Save MKV"),
            },
        ],
        Kind::File(_) => vec![
            tr!("下载", "下載", "Download"),
            tr!("写入文件", "寫入檔案", "Saving file"),
        ],
        Kind::Torrent(_) => vec![
            tr!("下载", "下載", "Download"),
            tr!("收尾", "收尾", "Finishing"),
        ],
        Kind::Cloud(_) => super::running_cloud::stages().to_vec(),
        Kind::Web(_) => vec![
            tr!("下载", "下載", "Download"),
            tr!("合并", "合併", "Merge"),
        ],
    }
}

/// 停着：停在的一步为 `step`（[`Step::Paused`] 或 [`Step::Stopped`]），之前的都已走。
pub fn halted(row: &Row, step: Step) -> Vec<Item> {
    let mut labels = walked(row);
    let at = if row.task.spec.pending().is_some() {
        labels.len() - 1
    } else {
        labels.len() + halted_stage(row)
    };
    labels.extend(stages(row));
    let why = if step == Step::Paused {
        tr!("已暂停", "已暫停", "Paused")
    } else {
        tr!("未完成", "未完成", "Incomplete")
    };
    labels
        .into_iter()
        .enumerate()
        .map(|(index, text)| match index.cmp(&at) {
            std::cmp::Ordering::Less => (text.into(), Step::Done),
            std::cmp::Ordering::Equal => (format!("{text} · {why}").into(), step),
            std::cmp::Ordering::Greater => (text.into(), Step::Waiting),
        })
        .collect()
}

/// 停着的任务停在 [`stages`] 的第几步。
fn halted_stage(row: &Row) -> usize {
    let mp4 = matches!(
        &row.task.status,
        Status::Failed(failure) if failure.kind == FailureKind::Mp4Unsupported
    );
    match &row.task.spec.kind {
        // 写出、合并时才知道放不进 MP4
        Kind::Hls(_) | Kind::FlvLive(_) | Kind::Web(_) => usize::from(mp4 || row.task.write_only),
        // 网盘下完、列出文件之后才取回
        Kind::Cloud(cloud) => match &row.disk {
            Disk::Cloud(files) if !files.is_empty() => 3,
            _ => usize::from(cloud.job.is_some()),
        },
        Kind::Pending(_) | Kind::File(_) | Kind::Torrent(_) => 0,
    }
}

/// 完成：各步都已走，后面是 `after`。
pub fn finished(row: &Row, after: &[(&'static str, Step)]) -> Vec<Item> {
    let done = stages(row).into_iter().map(|text| (text, Step::Done));
    running(row, done.chain(after.iter().copied()))
}

/// 停下等用户做 `ask`：走过的都已走，停在这一步（警告色），后面是这种任务还要走的各步 `after`。
pub fn waiting(row: &Row, ask: Ask, after: &[&'static str]) -> Vec<Item> {
    let stop = label(Walked::Ask(ask));
    let mut items: Vec<Item> = walked(row)
        .into_iter()
        .filter(|text| *text != stop)
        .map(|text| (text.into(), Step::Done))
        .collect();
    items.push((stop.into(), Step::Stopped));
    items.extend(
        after
            .iter()
            .map(|text| (SharedString::from(*text), Step::Waiting)),
    );
    items
}

/// 一串先后的步，第 `at` 步正在走：之前的已走，之后的还没到。
pub fn sequence(names: &[&'static str], at: usize) -> Vec<(&'static str, Step)> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let step = match index.cmp(&at) {
                std::cmp::Ordering::Less => Step::Done,
                std::cmp::Ordering::Equal => Step::Now,
                std::cmp::Ordering::Greater => Step::Waiting,
            };
            (*name, step)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use solen_app::Status;

    use super::*;
    use crate::tasks::sample;

    fn names(items: &[Item]) -> Vec<(String, Step)> {
        items
            .iter()
            .map(|(text, step)| (text.to_string(), *step))
            .collect()
    }

    /// 步骤条写这条任务实际走过的分支；暂停后从头准备时，重走的一步为正在走、它之后记着的为还没到。
    #[test]
    fn steps_follow_the_branch_the_task_walked() {
        let mut row = sample::row(Status::Preparing, false, None);
        row.trail = vec![
            Walked::Identify,
            Walked::PageQueue,
            Walked::Page,
            Walked::Ask(Ask::Quality),
        ];
        assert_eq!(
            names(&preparing(&row, Doing::Starting)),
            [
                ("识别地址", Step::Done),
                ("等待网页", Step::Done),
                ("查找视频流", Step::Done),
                ("选画质", Step::Done),
                ("下载", Step::Now),
            ]
            .map(|(text, step)| (text.to_owned(), step))
        );
        assert_eq!(
            names(&preparing(&row, Doing::At(Walked::PageQueue)))[..3],
            [
                ("识别地址", Step::Done),
                ("等待网页", Step::Now),
                ("查找视频流", Step::Waiting),
            ]
            .map(|(text, step)| (text.to_owned(), step))
        );
        // 重开应用后没记下走过的：按种类写必经的一步
        row.trail.clear();
        assert_eq!(
            names(&running(&row, sequence(&["下载", "写出 MP4"], 1))),
            [
                ("识别地址", Step::Done),
                ("下载", Step::Done),
                ("写出 MP4", Step::Now),
            ]
            .map(|(text, step)| (text.to_owned(), step))
        );
    }
}
