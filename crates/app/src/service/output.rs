//! 确认预览与正式下载共用默认名称、输出扩展名及重名检查。

use std::collections::HashSet;
use std::path::PathBuf;

use super::{format_batch_base, strip_ascii_suffix_ignore_case};
use crate::task::{Draft, DraftKind};
use crate::{Error, OutputKind, OutputSpec, TorrentInfo, naming};

/// 下载在保存目录下直接创建的项目，包含中间文件和任务目录。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputEntries {
    File,
    Directory,
    Both,
}

impl OutputEntries {
    pub(super) fn torrent(info: &TorrentInfo, wanted: &[i32]) -> Self {
        if info.single_file() {
            return Self::File;
        }
        // 选中和未选的内容共用分块时，libtorrent 在根目录旁写入 .parts 文件。
        let wanted: HashSet<_> = wanted.iter().copied().collect();
        let mut previous = None;
        for file in info.files.iter().filter(|file| file.size > 0) {
            let selected = wanted.contains(&file.index);
            if file.shares_previous_piece && previous != Some(selected) {
                return Self::Both;
            }
            previous = Some(selected);
        }
        Self::Directory
    }
}

/// 确认时的输出预览。预览不占用路径，开始下载时会按重名设置重新检查。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputPreview {
    /// 自动编号之前的主名。
    pub stem: String,
    /// 包含前导点的扩展名。目录和无扩展名文件为空。
    pub suffix: String,
    /// 有重名时为自动编号建议路径。
    pub path: PathBuf,
    /// 同时保存 MP4 和本地 HLS 时的 HLS 目录。
    pub secondary: Option<PathBuf>,
    pub conflict: bool,
    pub entries: OutputEntries,
}

pub(super) fn normalized_folder(draft: &Draft) -> Result<PathBuf, Error> {
    if !draft.folder.is_absolute() {
        return Err(Error::RelativeFolder(draft.folder.clone()));
    }
    // 规整成与核心算任务目录时相同的写法（去掉 `.` 与重复的分隔符），取名查的与插入时比较的才是同一个路径
    let folder = std::path::absolute(&draft.folder).map_err(|cause| Error::Io {
        action: crate::IoAction::Normalize,
        path: draft.folder.clone(),
        cause,
    })?;
    Ok(folder)
}

pub(super) fn draft_base(
    draft: &Draft,
    info: Option<&TorrentInfo>,
    batch_rule: Option<&crate::BatchTaskRule>,
) -> Result<String, Error> {
    if let DraftKind::Web(web) = &draft.kind {
        // 扩展名拼进输出与任务目录里各路的文件名
        let exts = [Some(web.ext.as_str())]
            .into_iter()
            .chain(
                [&web.video, &web.audio]
                    .into_iter()
                    .flatten()
                    .map(|key| key.ext.as_deref()),
            )
            .flatten();
        for ext in exts {
            if ext.is_empty() || ext.len() > 16 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(Error::InvalidInput(format!(
                    "扩展名只能是字母与数字：{ext:?}"
                )));
            }
        }
    }
    let base = if let Some(custom) = &draft.custom_name {
        match &draft.kind {
            DraftKind::Hls { .. } | DraftKind::FlvLive { .. } => {
                let cleaned = naming::clean_title(custom);
                if cleaned.is_empty() {
                    return Err(Error::InvalidInput("文件名不能为空".to_owned()));
                }
                cleaned
            }
            DraftKind::File { .. } => {
                let cleaned = naming::clean_file_name(custom);
                if cleaned.is_empty() {
                    return Err(Error::InvalidInput("文件名不能为空".to_owned()));
                }
                cleaned
            }
            DraftKind::Web(web) => {
                let suffix = format!(".{}", web.ext);
                let stem = strip_ascii_suffix_ignore_case(custom, &suffix);
                let cleaned = naming::clean_title(stem);
                if cleaned.is_empty() {
                    return Err(Error::InvalidInput("文件名不能为空".to_owned()));
                }
                format!("{cleaned}.{}", web.ext)
            }
            DraftKind::Torrent { .. } => {
                let single = info.is_some_and(TorrentInfo::single_file);
                let cleaned = if single {
                    naming::clean_file_name(custom)
                } else {
                    naming::clean_title(custom)
                };
                if cleaned.is_empty() {
                    return Err(Error::InvalidInput("文件名不能为空".to_owned()));
                }
                cleaned
            }
            DraftKind::Cloud { .. } => unreachable!("云离线已在上方返回"),
        }
    } else {
        match (&draft.kind, info) {
            (DraftKind::Hls { title, .. } | DraftKind::FlvLive { title, .. }, _) => {
                naming::task_title(&draft.url, title.as_deref())
            }
            (DraftKind::File { name, .. }, _) => naming::file_name(&draft.url, name.as_deref()),
            (DraftKind::Torrent { .. }, Some(info)) => info.name.clone(),
            (DraftKind::Torrent { .. }, None) => unreachable!("BT 的草稿上面已读出种子信息"),
            (DraftKind::Cloud { .. }, _) => unreachable!("云离线的草稿上面已交给 create_cloud"),
            (DraftKind::Web(web), _) => {
                let suffix = format!(".{}", web.ext);
                let title = strip_ascii_suffix_ignore_case(&web.title, &suffix);
                format!("{}{suffix}", naming::task_title(&draft.url, Some(title)))
            }
        }
    };
    let base = if draft.custom_name.is_none()
        && let Some(rule) = batch_rule
        && (rule.custom_name.is_some() || !rule.naming_template.trim().is_empty())
    {
        format_batch_base(&base, draft, info, rule)
    } else {
        base
    };
    Ok(match info {
        Some(info) => naming::root_name(&base, info.single_file(), &info.info_hash),
        None => base,
    })
}

fn parts<'a>(kind: &DraftKind, base: &'a str, single: bool) -> (&'a str, &'a str) {
    match kind {
        DraftKind::Hls {
            output: OutputKind::Hls,
            ..
        } => (base, ""),
        DraftKind::Hls {
            output: OutputKind::Matroska,
            audio_only: true,
            ..
        } => (base, ".mka"),
        DraftKind::Hls {
            output: OutputKind::Matroska,
            audio_only: false,
            ..
        } => (base, ".mkv"),
        DraftKind::Hls {
            audio_only: true, ..
        } => (base, ".m4a"),
        DraftKind::Hls { .. } => (base, ".mp4"),
        DraftKind::FlvLive {
            container: crate::FlvLiveContainer::Matroska,
            ..
        } => (base, ".mkv"),
        DraftKind::FlvLive { .. } => (base, ".mp4"),
        DraftKind::Torrent { .. } if !single => (base, ""),
        _ => {
            let stem = naming::split_output_name(base).0;
            (stem, &base[stem.len()..])
        }
    }
}

pub(super) fn set_name(
    draft: &mut Draft,
    info: Option<&TorrentInfo>,
    name: &str,
) -> Result<(), Error> {
    let default = draft_base(draft, info, None)?;
    let (_, suffix) = parts(
        &draft.kind,
        &default,
        info.is_some_and(TorrentInfo::single_file),
    );
    let stem = strip_ascii_suffix_ignore_case(name, suffix);
    if stem.is_empty() || naming::clean_title(stem) != stem {
        return Err(Error::InvalidInput(
            "请输入有效的文件名，不能含路径、保留字符或超过 200 字节".to_owned(),
        ));
    }
    // HLS / HTTP-FLV 草稿与另存重下都只存主名。只有当前输出的固定后缀可省略，其他点号属于名称。
    draft.custom_name = Some(
        if matches!(
            draft.kind,
            DraftKind::Hls { .. } | DraftKind::FlvLive { .. }
        ) {
            stem.to_owned()
        } else {
            let full = format!("{stem}{suffix}");
            if naming::clean_file_name(&full) != full {
                return Err(Error::InvalidInput("文件名无效或过长".to_owned()));
            }
            full
        },
    );
    Ok(())
}

pub(super) fn preview(
    draft: &Draft,
    base: &str,
    torrent: Option<(OutputEntries, String)>,
    taken: &HashSet<String>,
) -> Result<OutputPreview, Error> {
    let folder = normalized_folder(draft)?;
    let single = matches!(torrent, Some((OutputEntries::File, _)));
    let (stem, suffix) = parts(&draft.kind, base, single);
    let (numbered, path, secondary, entries) = match &draft.kind {
        DraftKind::Hls {
            output, audio_only, ..
        } => {
            let (title, spec) = naming::output_for(&folder, base, *output, *audio_only, taken)?;
            match spec {
                OutputSpec::Mp4(path) | OutputSpec::Matroska(path) => {
                    (title, path, None, OutputEntries::Both)
                }
                OutputSpec::Hls(path) => (title, path, None, OutputEntries::Directory),
                OutputSpec::Both { mp4, hls } => (title, mp4, Some(hls), OutputEntries::Both),
            }
        }
        DraftKind::FlvLive { container, .. } => {
            let out_kind = match container {
                crate::FlvLiveContainer::Mp4 => OutputKind::Mp4,
                crate::FlvLiveContainer::Matroska => OutputKind::Matroska,
            };
            let (title, spec) = naming::output_for(&folder, base, out_kind, false, taken)?;
            match spec {
                OutputSpec::Mp4(path) | OutputSpec::Matroska(path) => {
                    (title, path, None, OutputEntries::Both)
                }
                _ => unreachable!("HTTP-FLV 仅支持 MP4 或 MKV 输出"),
            }
        }
        DraftKind::File { .. } | DraftKind::Web(_) => {
            let (name, path) = naming::file_output_for(&folder, base, taken)?;
            (name, path, None, OutputEntries::Both)
        }
        DraftKind::Torrent { .. } => {
            let (entries, hash) = torrent.expect("种子任务已核对过种子信息");
            let (name, path) = naming::torrent_root_for(&folder, base, single, &hash, taken)?;
            (name, path, None, entries)
        }
        DraftKind::Cloud { .. } => unreachable!("网盘离线没有本地输出选项"),
    };
    Ok(OutputPreview {
        stem: stem.to_owned(),
        suffix: suffix.to_owned(),
        path,
        secondary,
        conflict: numbered != base,
        entries,
    })
}
