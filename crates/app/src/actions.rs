//! 任务此刻能做什么、先做什么：按状态、失败的种类、是否直播、是否选了只写出已录的决定。界面、托盘与控制协议都照它
//! 给出操作（[`crate::Handle::actions`]）。

use std::path::{Component, Path, PathBuf};

use crate::stream::is_playable_media;
use crate::web::Container;
use crate::{CloudFile, FailureKind, Kind, OutputSpec, Status, Task, TorrentFile};

/// 对任务能做的一件事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 粘贴一条 curl 命令换掉请求头并重试：被拒、取到错误页的，多半缺浏览器里那次请求带的头
    PasteCurl,
    /// 手动改请求头（保存后要不要接着跑见 [`Plan::resume_after_headers`]）。停着的任务经
    /// [`crate::Handle::set_headers`]，要接着跑的再 [`crate::Handle::resume`]；等用户而手里有可选项的任务
    /// （[`Situation::offered`]，含停在网页上的）经 [`crate::Handle::choose`] 的 [`crate::Answer::Headers`]，换了即从头
    /// 准备
    EditHeaders,
    /// 不再续录，只把已录的写出来（不联网）
    WriteRecorded,
    /// 改存本地 HLS 再跑（点播续传，直播只写出）
    SwitchToHls,
    /// 网页视频合并改用 MKV 再跑（已下的各路照样用）
    SwitchToMatroska,
    /// 再跑一次：暂停的继续，失败的重试，选了只写出的改回续录；还没定下的从头准备
    Resume,
    /// 打开保存目录：占着输出路径的东西就在里面
    OpenFolder,
    /// 重新登录网盘（云离线的登录失效了）
    LogIn,
    /// 到网页里登录（[`crate::Handle::open_page`]）：定下的网页视频任务因网站要登录而失败之后
    OpenPage,
    /// 安装或重装解析它的插件后重试（[`crate::Handle::install_task_plugin`]）：定下的网页视频任务因插件未装或已损坏而失败之后
    InstallPlugin,
    /// 不用网盘了，把磁力链接交给本机的 BT（云离线的种种失败之后）：用同一条磁力另建一个任务
    LocalTorrent,
    /// 暂停
    Pause,
    /// 停止录制并写出已录的
    Stop,
    /// 放弃：连同已下的内容一起删；还没定下的任务没有本机数据，直接删记录
    Discard,
    /// 从列表移除，输出不动
    Forget,
    /// 连同成品文件与关联外挂字幕一起删除
    DeleteFiles,
    /// 让下完的 BT 任务做种
    Seed,
    /// 停止做种
    StopSeeding,
    /// 播放写出的音视频
    Play,
    /// 用系统默认关联程序打开单个非音视频成品文件（仅桌面 UI 用户显式点击，不经控制协议暴露）
    Open,
    /// 在文件管理器里显示输出
    Reveal,
    /// 排队中的任务绕过同时下载上限立即开始
    StartNow,
    /// 把排队中的任务移到队列最前
    MoveToFront,
    /// 用系统浏览器打开来源网页
    OpenSourcePage,
    /// 通过已连接的浏览器扩展（`>= v0.8.0`）按注册域授权读取普通窗口登录 Cookie（仅驻留内存）
    RequestExtensionCookies,
}

/// 任务此刻的操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// 最该先做的排第一，各不相同；任务正在放弃时为空
    pub actions: Vec<Action>,
    /// 改请求头保存后接着再跑。只保存的：只写出已录的（不联网），失败与请求头无关的（见
    /// [`FailureKind::headers_can_change_outcome`]），不是停着的任务
    pub resume_after_headers: bool,
}

/// 已完成任务在 `Task` 主记录之外的成品形态判定（用于 BT/云离线等多文件任务的唯一音视频文件与单文件识别）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DoneTarget {
    /// 未提供额外文件列表信息：仅依据 [`crate::TaskSpec`] 自身推导
    #[default]
    Auto,
    /// 存在唯一可播放音视频成品
    Playable,
    /// 单个非音视频常规文件（`risky` 为 true 表示高风险可执行程序或脚本，主按钮保持 [`Action::Reveal`]）
    SingleFile { risky: bool },
    /// 多文件目录或不可直接播放/打开的输出（仅 [`Action::Reveal`]）
    Directory,
}

/// 任务在存储之外的情况，操作要按它定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Situation {
    /// 是直播的录制：在运行的按此刻的阶段，停着的按任务目录里的内容
    pub recording: bool,
    /// 停下等用户的任务手里有可选项（或网页开着）；没有时要先再跑一次、重新准备
    pub offered: bool,
    /// 定下的任务正到网页里登录（[`crate::Handle::open_page`]）：排着网页的名额，或登录用的网页开着
    pub logging_in: bool,
    /// 注册了网页宿主：开得了内置网页
    pub pages: bool,
    /// 定下的网页视频任务所需的插件此刻可安装或重装（本机带了插件运行时且该插件未被主动停用）
    pub plugin_installable: bool,
    /// 已连接支持 `site_cookies` 的浏览器扩展且当前任务为非无痕 HTTP(S) 任务
    pub site_cookie_extension: bool,
    /// 已完成任务的成品形态（由磁盘核验或文件列表解析给出；非完成态忽略）
    pub done_target: DoneTarget,
}

/// 任务 `task` 此刻的操作。
///
/// - 准备中：暂停、放弃。在下载：暂停、放弃；在录的直播先是停止并写出。
/// - 等用户：选择本身不在这里（经 [`crate::Handle::choose`]）；能加请求头、放弃。可选项不在了（重开应用后）先再跑
///   一次。
/// - 暂停或失败：
///   - 再跑一次：选了只写出的写出，其余续传续录；没有可写出的改为续录。
///   - 被拒或取到错误页的，先粘贴 curl 或改请求头；放不进 MP4 的，先改存本地 HLS（网页视频改用 MKV），此前再跑只会
///     同样失败。
///   - 直播接不上之前录的、来源已没有（404/410）或停滞的，先写出已录的：续录多半不成。
///   - 再试也一样的不给再跑；改了请求头可能不一样的（[`FailureKind::headers_can_change_outcome`]），保存后接着跑。
///   - 直播停着时都能写出已录的，选了只写出的也能改回续录；有请求头的任务都能改请求头。
///   - 云离线登录失效的先重新登录；网盘那边的失败（登录、额度、云端下载、接口变了）都能改用本机 BT。
///   - 定下的网页视频任务因网站要登录而失败的，开得了内置网页时先到网页里登录；正到网页里登录的（登录好了、不
///     登录了经 [`crate::Handle::choose`]）可以暂停（关掉网页，任务照旧是失败）与放弃。
///   - 没有自己的任务目录的（见 [`Task::work_dir`]）只能从列表移除；其余最后都是放弃。
/// - 已完成：播放（有视频的）、在文件管理器里显示、从列表移除；BT 另有做种或停止做种。
/// - 放弃没做完：再放弃。
pub fn plan(task: &Task, situation: Situation) -> Plan {
    let only = |actions: &[Action]| Plan {
        actions: actions.to_vec(),
        resume_after_headers: false,
    };
    let headers = task.can_edit_headers();
    match &task.status {
        Status::Preparing => only(&[Action::Pause, Action::Discard]),
        Status::Waiting(ask) => {
            let mut actions = Vec::new();
            if situation.offered && matches!(ask, crate::Ask::Page(_)) {
                actions.push(Action::Pause);
            }
            if !situation.offered || *ask == crate::Ask::AccountRequired {
                actions.push(Action::Resume);
            }
            if situation.site_cookie_extension && *ask == crate::Ask::Page(crate::PageAsk::Login) {
                actions.push(Action::RequestExtensionCookies);
            }
            if headers {
                actions.push(Action::EditHeaders);
            }
            actions.push(Action::Discard);
            Plan {
                actions,
                // 换请求头即从头准备
                resume_after_headers: true,
            }
        }
        Status::Running if situation.recording => {
            only(&[Action::Stop, Action::Pause, Action::Discard])
        }
        Status::Running => only(&[Action::Pause, Action::Discard]),
        Status::Queued => only(&[
            Action::StartNow,
            Action::MoveToFront,
            Action::Pause,
            Action::Discard,
        ]),
        Status::Paused | Status::Failed(_) if unresumable(task) => only(&[Action::Forget]),
        Status::Paused | Status::Failed(_) if situation.logging_in => {
            if situation.site_cookie_extension {
                only(&[
                    Action::RequestExtensionCookies,
                    Action::Pause,
                    Action::Discard,
                ])
            } else {
                only(&[Action::Pause, Action::Discard])
            }
        }
        Status::Paused => stopped(task, None, situation, headers),
        Status::Failed(failure) => stopped(task, Some(failure.kind), situation, headers),
        Status::Done => {
            let mut actions = Vec::new();
            if task.seeding {
                actions.push(Action::StopSeeding);
            }
            match effective_done_target(task, situation.done_target) {
                DoneTarget::Playable => {
                    actions.push(Action::Play);
                    actions.push(Action::Reveal);
                }
                DoneTarget::SingleFile { risky: false } => {
                    actions.push(Action::Open);
                    actions.push(Action::Reveal);
                }
                DoneTarget::SingleFile { risky: true } => {
                    actions.push(Action::Reveal);
                    actions.push(Action::Open);
                }
                DoneTarget::Directory | DoneTarget::Auto => {
                    actions.push(Action::Reveal);
                }
            }
            if task.spec.torrent().is_some() && !task.seeding {
                actions.push(Action::Seed);
            }
            if task.spec.openable_source_page().is_some() {
                actions.push(Action::OpenSourcePage);
            }
            actions.push(Action::Forget);
            actions.push(Action::DeleteFiles);
            only(&actions)
        }
        Status::DiscardUnfinished => only(&[Action::Discard]),
    }
}

/// 定下了的任务没有自己的任务目录（见 [`Task::work_dir`]；BT 本就没有，云离线列出文件之前也没有，不算）：不能继续，
/// 只能从列表移除。
fn unresumable(task: &Task) -> bool {
    match task.spec.kind {
        Kind::Hls(_) | Kind::FlvLive(_) | Kind::File(_) | Kind::Web(_) => task.work_dir.is_none(),
        Kind::Pending(_) | Kind::Torrent(_) | Kind::Cloud(_) => false,
    }
}

/// 高风险可执行程序、安装器、磁盘映像与脚本扩展名（小写、不含点）：打开操作退居次按钮，主按钮保持在文件管理器中显示。
const EXECUTABLE_EXTS: &[&str] = &[
    "exe",
    "msi",
    "msp",
    "bat",
    "cmd",
    "com",
    "scr",
    "pif",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "ps1",
    "psm1",
    "reg",
    "hta",
    "cpl",
    "jar",
    "sh",
    "command",
    "run",
    "appimage",
    "bin",
    "apk",
    "pkg",
    "deb",
    "rpm",
    "flatpak",
    "dmg",
    "iso",
    "img",
    "sparseimage",
    "vhd",
    "vhdx",
];

/// 判断文件路径是否属于高风险可执行文件、安装器或脚本（不区分大小写）。
pub fn is_executable_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| EXECUTABLE_EXTS.contains(&ext.as_str()))
}

/// 将相对路径安全拼接到基准目录下；拒绝绝对路径、前缀与 `..` 穿越。
fn safe_relative_join(base: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    let mut out = base.to_path_buf();
    let mut pushed = false;
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                out.push(part);
                pushed = true;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    pushed.then_some(out)
}

/// 根据 BT 任务根目录与文件列表推导完成态成品形态及唯一可播放媒体文件路径。
/// - 已选定文件中恰好只有 1 个音视频文件时返回 `(DoneTarget::Playable, Some(media_path))`；
/// - 含 2 个及以上音视频文件时不猜测单集，返回 `(DoneTarget::Directory, None)`；
/// - 单文件非音视频种子返回 `(DoneTarget::SingleFile { risky }, None)`。
pub fn done_target_for_torrent(
    root: &Path,
    files: &[TorrentFile],
) -> (DoneTarget, Option<PathBuf>) {
    let Some(save_dir) = root.parent() else {
        return (DoneTarget::Directory, None);
    };
    if files.is_empty() {
        return if is_playable_media(root) {
            (DoneTarget::Playable, Some(root.to_path_buf()))
        } else {
            (DoneTarget::Directory, None)
        };
    }
    let wanted: Vec<&TorrentFile> = files.iter().filter(|f| f.wanted).collect();
    let mut media_paths = wanted
        .iter()
        .filter(|f| is_playable_media(Path::new(&f.path)))
        .filter_map(|f| {
            let candidate = safe_relative_join(save_dir, &f.path)?;
            (candidate == root || candidate.starts_with(root)).then_some(candidate)
        });
    if let Some(first) = media_paths.next() {
        if media_paths.next().is_none() {
            return (DoneTarget::Playable, Some(first));
        }
        return (DoneTarget::Directory, None);
    }
    if files.len() == 1 && wanted.len() == 1 {
        let is_single_root = safe_relative_join(save_dir, &wanted[0].path)
            .is_some_and(|candidate| candidate == root);
        if is_single_root {
            return (
                DoneTarget::SingleFile {
                    risky: is_executable_file(root),
                },
                None,
            );
        }
    }
    (DoneTarget::Directory, None)
}

/// 根据云离线任务根目录与文件列表推导完成态成品形态及唯一可播放媒体文件路径。
/// - 未跳过文件中恰好只有 1 个音视频文件时返回 `(DoneTarget::Playable, Some(media_path))`；
/// - 含 2 个及以上音视频文件时不猜测单集，返回 `(DoneTarget::Directory, None)`；
/// - 单文件非音视频任务（`path` 为空串）返回 `(DoneTarget::SingleFile { risky }, None)`。
pub fn done_target_for_cloud(root: &Path, files: &[CloudFile]) -> (DoneTarget, Option<PathBuf>) {
    let active: Vec<&CloudFile> = files.iter().filter(|f| !f.skipped).collect();
    if active.is_empty() {
        return if is_playable_media(root) {
            (DoneTarget::Playable, Some(root.to_path_buf()))
        } else {
            (DoneTarget::Directory, None)
        };
    }
    let resolve = |f: &CloudFile| -> Option<PathBuf> {
        if f.path.is_empty() {
            Some(root.to_path_buf())
        } else {
            safe_relative_join(root, &f.path)
        }
    };
    let mut media_paths = active
        .iter()
        .filter_map(|f| resolve(f))
        .filter(|p| is_playable_media(p));
    if let Some(first) = media_paths.next() {
        if media_paths.next().is_none() {
            return (DoneTarget::Playable, Some(first));
        }
        return (DoneTarget::Directory, None);
    }
    if active.len() == 1 && active[0].path.is_empty() {
        return (
            DoneTarget::SingleFile {
                risky: is_executable_file(root),
            },
            None,
        );
    }
    (DoneTarget::Directory, None)
}

/// 结合任务自身规格与外部提供的 [`DoneTarget`]，确定完成态成品形态。
fn effective_done_target(task: &Task, hint: DoneTarget) -> DoneTarget {
    if hint != DoneTarget::Auto {
        return hint;
    }
    match &task.spec.kind {
        Kind::Hls(_) | Kind::FlvLive(_) => DoneTarget::Playable,
        Kind::Web(web) => {
            let has_media = web
                .video
                .as_ref()
                .is_some_and(|key| key.video.maybe() || key.audio.maybe())
                || web.audio.as_ref().is_some_and(|key| key.audio.maybe());
            if has_media {
                DoneTarget::Playable
            } else {
                DoneTarget::SingleFile {
                    risky: is_executable_file(&web.path),
                }
            }
        }
        Kind::File(file) => {
            if is_playable_media(&file.path) {
                DoneTarget::Playable
            } else {
                DoneTarget::SingleFile {
                    risky: is_executable_file(&file.path),
                }
            }
        }
        Kind::Torrent(torrent) => {
            if is_playable_media(&torrent.root) {
                DoneTarget::Playable
            } else {
                DoneTarget::Directory
            }
        }
        Kind::Cloud(cloud) => {
            if cloud.root.as_deref().is_some_and(is_playable_media) {
                DoneTarget::Playable
            } else {
                DoneTarget::Directory
            }
        }
        Kind::Pending(_) => DoneTarget::Directory,
    }
}

/// 内容放不进 MP4 时能改成什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Instead {
    /// HLS 任务：优先改存 MKV（零重下复用分片），次选改存本地 HLS
    MatroskaAndHls,
    /// HLS 跨组参数或流结构不可合并（MP4 与 MKV 均不支持）：直接改存本地 HLS
    HlsOnly,
    /// 合并或转封装成 MP4 的网页视频任务或仅音频 HLS：改用 MKV
    Matroska,
    /// 别的任务（保持原样的网页视频或已是 MKV / 本地 HLS）：没有
    Nothing,
}

/// 跨组变参、布局或时间戳不可合并类错误在 MKV 中同样无法封装，避免向用户提供无效的「改用 MKV」按钮。
fn merge_failure_blocks_matroska(task: &Task) -> bool {
    let Status::Failed(failure) = &task.status else {
        return false;
    };
    let Some(crate::FailureDetail::UnsupportedMerge { detail }) = failure.detail.as_deref() else {
        return false;
    };
    matches!(
        detail.as_str(),
        "params-changed"
            | "layout-changed"
            | "config-changed"
            | "params-unknown"
            | "stream-changed"
            | "params-changed-in-group"
            | "format-changed-in-group"
            | "dts-not-increasing"
            | "timestamp-jump"
            | "no-keyframe"
            | "untimed-packed-audio"
            | "no-streams"
    )
}

/// 暂停（`failure` 为 None）或失败的任务 `task` 的操作；`headers` 为任务有请求头。
fn stopped(task: &Task, failure: Option<FailureKind>, situation: Situation, headers: bool) -> Plan {
    let live = situation.recording;
    let instead = match &task.spec.kind {
        Kind::Hls(hls) if matches!(hls.output, OutputSpec::Mp4(_) | OutputSpec::Both { .. }) => {
            if hls.audio_only {
                if merge_failure_blocks_matroska(task) {
                    Instead::Nothing
                } else {
                    Instead::Matroska
                }
            } else if merge_failure_blocks_matroska(task) {
                Instead::HlsOnly
            } else {
                Instead::MatroskaAndHls
            }
        }
        Kind::Web(web) if web.container == Container::Mp4 => Instead::Matroska,
        Kind::Pending(_)
        | Kind::Hls(_)
        | Kind::FlvLive(_)
        | Kind::File(_)
        | Kind::Torrent(_)
        | Kind::Cloud(_)
        | Kind::Web(_) => Instead::Nothing,
    };
    let mut plan = stopped_plan(failure, live, task.write_only, headers, instead);
    if let Status::Failed(f) = &task.status
        && crate::live_offline_state(f).is_some()
        && !plan.actions.contains(&Action::Resume)
    {
        if live {
            if let Some(pos) = plan
                .actions
                .iter()
                .position(|action| *action == Action::WriteRecorded)
            {
                plan.actions.insert(pos + 1, Action::Resume);
            } else {
                plan.actions.insert(0, Action::Resume);
            }
        } else {
            plan.actions.insert(0, Action::Resume);
        }
    }
    let login = situation.pages
        && ((failure == Some(FailureKind::WebLogin) && matches!(task.spec.kind, Kind::Web(_)))
            || (failure == Some(FailureKind::WebCookiesDenied)
                && matches!(task.spec.kind, Kind::Web(_) | Kind::Pending(_))));
    if login {
        if failure == Some(FailureKind::WebLogin) {
            plan.actions.insert(0, Action::OpenPage);
        } else if !plan.actions.contains(&Action::OpenPage) {
            plan.actions.push(Action::OpenPage);
        }
    }
    if situation.site_cookie_extension
        && matches!(
            failure,
            Some(
                FailureKind::WebLogin
                    | FailureKind::WebCookiesDenied
                    | FailureKind::WebCookies(_)
                    | FailureKind::WebDenied
                    | FailureKind::Status(401 | 403)
            )
        )
        && !plan.actions.contains(&Action::RequestExtensionCookies)
    {
        let pos = match failure {
            Some(
                FailureKind::WebLogin | FailureKind::WebCookiesDenied | FailureKind::WebCookies(_),
            ) => 0,
            _ => plan
                .actions
                .iter()
                .position(|a| *a == Action::PasteCurl)
                .map_or(0, |idx| idx + 1),
        };
        plan.actions.insert(pos, Action::RequestExtensionCookies);
    }
    let install_plugin = failure == Some(FailureKind::Plugin)
        && situation.plugin_installable
        && matches!(task.spec.kind, Kind::Web(_));
    if install_plugin {
        plan.actions.insert(0, Action::InstallPlugin);
    }
    if failure.is_some() && task.spec.openable_source_page().is_some() {
        plan.actions.push(Action::OpenSourcePage);
    }
    plan.actions.push(Action::Discard);
    plan
}

fn stopped_plan(
    failure: Option<FailureKind>,
    live: bool,
    write_only: bool,
    headers: bool,
    instead: Instead,
) -> Plan {
    let mp4 = failure == Some(FailureKind::Mp4Unsupported);
    let rerun = if write_only && failure != Some(FailureKind::NothingToWrite) {
        Action::WriteRecorded
    } else {
        Action::Resume
    };
    let headers_first = failure.is_some_and(FailureKind::headers_likely_missing);
    let live_over = live
        && matches!(
            failure,
            Some(
                FailureKind::SourceChanged | FailureKind::Status(404 | 410) | FailureKind::Stalled
            )
        );
    let mut actions = Vec::new();
    let mut add = |action| {
        if !actions.contains(&action) {
            actions.push(action);
        }
    };
    if headers_first && headers {
        add(Action::PasteCurl);
        add(Action::EditHeaders);
    }
    if failure == Some(FailureKind::CloudLogin) {
        add(Action::LogIn);
    }
    if mp4 {
        match instead {
            Instead::MatroskaAndHls => {
                add(Action::SwitchToMatroska);
                add(Action::SwitchToHls);
            }
            Instead::HlsOnly => add(Action::SwitchToHls),
            Instead::Matroska => add(Action::SwitchToMatroska),
            Instead::Nothing => {}
        }
    }
    if live_over {
        add(Action::WriteRecorded);
    }
    let manual_retry = matches!(
        failure,
        Some(FailureKind::NothingToWrite | FailureKind::Certificate)
    ) || matches!(failure, Some(FailureKind::Status(_)) if !live_over);
    if !mp4 && (failure.is_none_or(FailureKind::retry_helps) || manual_retry) {
        add(rerun);
    }
    if live && !mp4 && failure != Some(FailureKind::NothingToWrite) {
        add(Action::WriteRecorded);
        if write_only {
            add(Action::Resume);
        }
    }
    if failure == Some(FailureKind::OutputTaken) {
        add(Action::OpenFolder);
    }
    if headers {
        add(Action::EditHeaders);
    }
    if matches!(
        failure,
        Some(
            FailureKind::CloudLogin
                | FailureKind::CloudQuota
                | FailureKind::CloudFailed
                | FailureKind::CloudApi
        )
    ) {
        add(Action::LocalTorrent);
    }
    Plan {
        actions,
        resume_after_headers: failure.is_none_or(FailureKind::headers_can_change_outcome)
            && rerun == Action::Resume,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use hs_m3u8_core::hls::Preference;

    use super::Action::*;
    use super::*;
    use crate::SubtitleDelivery;
    use crate::{
        Ask, CloudProvider, CloudSpec, Failure, HlsSpec, PendingSpec, StoredPreference, TaskId,
        TaskSpec, TorrentSpec,
    };

    fn actions(failure: Option<FailureKind>, live: bool, write_only: bool) -> Vec<Action> {
        stopped_plan(failure, live, write_only, true, Instead::MatroskaAndHls).actions
    }

    #[test]
    fn the_first_action_fits_the_failure() {
        // 暂停的点播：继续，旁边能改请求头
        assert_eq!(actions(None, false, false), [Resume, EditHeaders]);
        // 403 / 401：先粘贴 curl，其次手动改请求头，保存后重试
        let forbidden = stopped_plan(
            Some(FailureKind::Status(403)),
            false,
            false,
            true,
            Instead::MatroskaAndHls,
        );
        assert_eq!(forbidden.actions, [PasteCurl, EditHeaders, Resume]);
        assert!(forbidden.resume_after_headers);
        let unauthorized = stopped_plan(
            Some(FailureKind::Status(401)),
            false,
            false,
            true,
            Instead::MatroskaAndHls,
        );
        assert_eq!(unauthorized.actions, [PasteCurl, EditHeaders, Resume]);
        assert!(unauthorized.resume_after_headers);
        // 404 / 410 点播：支持手动重试（自动重试策略 retry_helps 仍为 false）
        assert_eq!(
            actions(Some(FailureKind::Status(404)), false, false),
            [Resume, EditHeaders]
        );
        assert_eq!(
            actions(Some(FailureKind::Status(410)), false, false),
            [Resume, EditHeaders]
        );
        // 放不进 MP4：先改存 MKV，次选本地 HLS，此前写出、重试都会同样失败
        let mp4 = stopped_plan(
            Some(FailureKind::Mp4Unsupported),
            true,
            false,
            true,
            Instead::MatroskaAndHls,
        );
        assert_eq!(mp4.actions, [SwitchToMatroska, SwitchToHls, EditHeaders]);
        assert!(!mp4.resume_after_headers);
        // 跨组参数变化（MP4 与 MKV 均不可合并）：直接引导改存本地 HLS，不给无效的改用 MKV 按钮
        let hls_only = stopped_plan(
            Some(FailureKind::Mp4Unsupported),
            false,
            false,
            true,
            Instead::HlsOnly,
        );
        assert_eq!(hls_only.actions, [SwitchToHls, EditHeaders]);
        // 网页视频合并放不进 MP4：改用 MKV；只有一路的没有可改的
        let web = |instead| {
            stopped_plan(
                Some(FailureKind::Mp4Unsupported),
                false,
                false,
                true,
                instead,
            )
            .actions
        };
        assert_eq!(web(Instead::Matroska), [SwitchToMatroska, EditHeaders]);
        assert_eq!(web(Instead::Nothing), [EditHeaders]);
        // 直播来源没了：先写出已录的，不给重试
        assert_eq!(
            actions(Some(FailureKind::Status(404)), true, false),
            [WriteRecorded, EditHeaders]
        );
        // 输出路径被占：重试，其次打开保存目录
        assert_eq!(
            actions(Some(FailureKind::OutputTaken), false, false),
            [Resume, OpenFolder, EditHeaders]
        );
        // 再试也一样的点播：只剩改请求头（放弃另给），改了请求头也只保存
        let stuck = stopped_plan(
            Some(FailureKind::Unrecoverable),
            false,
            false,
            true,
            Instead::MatroskaAndHls,
        );
        assert_eq!(stuck.actions, [EditHeaders]);
        assert!(!stuck.resume_after_headers);
        // 没有请求头的（BT）：只有继续，写盘出错时也是
        let torrent =
            |failure| stopped_plan(failure, false, false, false, Instead::Nothing).actions;
        assert_eq!(torrent(None), [Resume]);
        assert_eq!(torrent(Some(FailureKind::Disk)), [Resume]);
        // 云离线（也没有请求头）：登录失效先登录；网盘那边的失败能改用本机 BT；接口变了不给重试；校验不符只重试
        let cloud = torrent;
        assert_eq!(
            cloud(Some(FailureKind::CloudLogin)),
            [LogIn, Resume, LocalTorrent]
        );
        assert_eq!(cloud(Some(FailureKind::CloudQuota)), [Resume, LocalTorrent]);
        assert_eq!(cloud(Some(FailureKind::CloudApi)), [LocalTorrent]);
        assert_eq!(cloud(Some(FailureKind::Integrity)), [Resume]);
    }

    #[test]
    fn writing_only_reruns_as_writing_until_there_is_nothing_to_write() {
        // 只写出时盘满：腾出空间后再跑也只写出，也能改回续录；改了请求头只保存
        let disk = stopped_plan(
            Some(FailureKind::Disk),
            true,
            true,
            true,
            Instead::MatroskaAndHls,
        );
        assert_eq!(disk.actions, [WriteRecorded, Resume, EditHeaders]);
        assert!(!disk.resume_after_headers);
        // 证书不受信任：改请求头也没用，只保存
        let certificate = stopped_plan(
            Some(FailureKind::Certificate),
            false,
            false,
            true,
            Instead::MatroskaAndHls,
        );
        assert!(!certificate.resume_after_headers);
        // 没有可写出的：改为续录，不再给写出
        let nothing = stopped_plan(
            Some(FailureKind::NothingToWrite),
            true,
            true,
            true,
            Instead::MatroskaAndHls,
        );
        assert_eq!(nothing.actions, [Resume, EditHeaders]);
        assert!(nothing.resume_after_headers);
    }

    fn task(kind: Kind, url: &str, status: Status) -> Task {
        let settled = !matches!(kind, Kind::Pending(_));
        Task {
            id: TaskId(1),
            spec: TaskSpec {
                title: "talk".into(),
                url: url.parse().unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind,
            },
            status,
            work_dir: settled.then(|| PathBuf::from("/m/talk.hsdl")),
            created_at: 0,
            total: None,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: Duration::ZERO,
            queue_pos: 1024,
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: crate::Checksums::default(),
            expected_checksum: None,
            batch_id: None,
            plugin_account: None,
            account_wait: None,
            proxy: Default::default(),
            web_saved_bytes: 0,
            recording: Default::default(),
            flv_segments: Vec::new(),
            scheduled_at: None,
        }
    }

    fn hls(status: Status) -> Task {
        let kind = Kind::Hls(HlsSpec {
            preference: StoredPreference::try_from(&Preference::default()).unwrap(),
            output: OutputSpec::Mp4("/m/talk.mp4".into()),
            live: true,
            audio_only: false,
            subtitles: SubtitleDelivery::default(),
            clip: None,
            live_options: crate::LiveRecordOptions::default(),
        });
        task(kind, "https://a.example/talk.m3u8", status)
    }

    fn pending(url: &str, status: Status) -> Task {
        let kind = Kind::Pending(PendingSpec {
            folder: "/m".into(),
            auto_categorize: true,
            torrent_info_hash: None,
        });
        task(kind, url, status)
    }

    fn of(task: &Task, recording: bool, offered: bool) -> Vec<Action> {
        let situation = Situation {
            recording,
            offered,
            logging_in: false,
            pages: true,
            plugin_installable: false,
            site_cookie_extension: false,
            done_target: DoneTarget::Auto,
        };
        plan(task, situation).actions
    }

    #[test]
    fn every_status_has_its_actions() {
        // 在录的直播先是停止并写出；点播只能暂停
        assert_eq!(
            of(&hls(Status::Running), true, false),
            [Stop, Pause, Discard]
        );
        assert_eq!(of(&hls(Status::Running), false, false), [Pause, Discard]);
        // 停着的最后都是放弃
        assert_eq!(
            of(&hls(Status::Paused), false, false),
            [Resume, EditHeaders, Discard]
        );
        // 没有自己的任务目录的只能移除
        let mut bare = hls(Status::Paused);
        bare.work_dir = None;
        assert_eq!(of(&bare, false, false), [Forget]);
        // 完成：有视频的先播放（含输出为本地 HLS 目录的完成任务）
        assert_eq!(
            of(&hls(Status::Done), false, false),
            [Play, Reveal, Forget, DeleteFiles]
        );
        let local_hls = task(
            Kind::Hls(HlsSpec {
                preference: StoredPreference::try_from(&Preference::default()).unwrap(),
                output: OutputSpec::Hls("/m/talk".into()),
                live: false,
                audio_only: false,
                subtitles: SubtitleDelivery::default(),
                clip: None,
                live_options: crate::LiveRecordOptions::default(),
            }),
            "https://a.example/talk.m3u8",
            Status::Done,
        );
        assert_eq!(
            of(&local_hls, false, false),
            [Play, Reveal, Forget, DeleteFiles]
        );
        assert_eq!(of(&hls(Status::DiscardUnfinished), false, false), [Discard]);
        // BT 下完：做种或停止做种
        let torrent = |seeding| {
            let kind = Kind::Torrent(TorrentSpec {
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                root: "/m/iso".into(),
                sequential: false,
                prioritize_first_last: false,
            });
            let mut task = task(kind, "magnet:?xt=urn:btih:0123", Status::Done);
            task.work_dir = None;
            task.seeding = seeding;
            task
        };
        assert_eq!(
            of(&torrent(false), false, false),
            [Reveal, Seed, Forget, DeleteFiles]
        );
        assert_eq!(
            of(&torrent(true), false, false),
            [StopSeeding, Reveal, Forget, DeleteFiles]
        );
        // 云离线还没定下内容的根时没有任务目录，照样能继续
        let cloud = Kind::Cloud(CloudSpec {
            provider: CloudProvider::PikPak,
            plugin: None,
            user: "u".into(),
            job: None,
            before: None,
            folder: "/m".into(),
            root: None,
        });
        let mut cloud = task(cloud, "magnet:?xt=urn:btih:0123", Status::Paused);
        cloud.work_dir = None;
        assert_eq!(of(&cloud, false, false), [Resume, Discard]);
    }

    #[test]
    fn unsettled_tasks_resume_from_scratch_or_wait_for_a_choice() {
        let page = "https://a.example/watch";
        assert_eq!(
            of(&pending(page, Status::Preparing), false, false),
            [Pause, Discard]
        );
        // 等用户：有可选项时选择不在这里；可选项不在了先再跑一次
        let waiting = pending(page, Status::Waiting(Ask::Quality));
        assert_eq!(of(&waiting, false, true), [EditHeaders, Discard]);
        assert_eq!(of(&waiting, false, false), [Resume, EditHeaders, Discard]);
        // 来源是磁力链接的没有请求头
        let magnet = pending("magnet:?xt=urn:btih:0123", Status::Waiting(Ask::Files));
        assert_eq!(of(&magnet, false, true), [Discard]);
        // 失败的照种类：被拒的先粘贴 curl，不支持的只能放弃
        let failed = |kind| {
            pending(
                page,
                Status::Failed(Failure {
                    kind,
                    message: String::new(),
                    detail: None,
                }),
            )
        };
        assert_eq!(
            of(&failed(FailureKind::Status(403)), false, false),
            [PasteCurl, EditHeaders, Resume, Discard]
        );
        assert_eq!(
            of(&failed(FailureKind::Status(404)), false, false),
            [Resume, EditHeaders, Discard]
        );
        assert_eq!(
            of(&failed(FailureKind::Unsupported), false, false),
            [EditHeaders, Discard]
        );
        assert_eq!(
            of(&failed(FailureKind::Network), false, false),
            [Resume, EditHeaders, Discard]
        );
        assert_eq!(
            of(&failed(FailureKind::WebCookiesDenied), false, false),
            [Resume, EditHeaders, OpenPage, Discard]
        );

        let web_failed = task(
            Kind::Web(crate::WebSpec {
                extractor: "Example".into(),
                video_id: "1".into(),
                video: Some(solen_plugin::FormatKey {
                    id: "v".into(),
                    ext: Some("mp4".into()),
                    video: solen_plugin::Track::Unknown,
                    audio: solen_plugin::Track::Unknown,
                    height: None,
                    language: None,
                    size: None,
                }),
                audio: None,
                container: Container::Mp4,
                path: "/m/v.mp4".into(),
                plugin: "example".into(),
                subtitles: Vec::new(),
                subtitle_delivery: crate::SubtitleDelivery::Embed,
            }),
            page,
            Status::Failed(Failure {
                kind: FailureKind::Plugin,
                message: "未安装".into(),
                detail: None,
            }),
        );
        let installable = Situation {
            recording: false,
            offered: false,
            logging_in: false,
            pages: true,
            plugin_installable: true,
            site_cookie_extension: false,
            done_target: DoneTarget::Auto,
        };
        assert_eq!(
            plan(&web_failed, installable).actions,
            [InstallPlugin, Resume, EditHeaders, OpenSourcePage, Discard]
        );
        let with_ext = Situation {
            recording: false,
            offered: false,
            logging_in: false,
            pages: true,
            plugin_installable: false,
            site_cookie_extension: true,
            done_target: DoneTarget::Auto,
        };
        assert_eq!(
            plan(&failed(FailureKind::WebCookiesDenied), with_ext).actions,
            [
                RequestExtensionCookies,
                Resume,
                EditHeaders,
                OpenPage,
                Discard
            ]
        );
        assert_eq!(
            plan(&failed(FailureKind::Status(403)), with_ext).actions,
            [
                PasteCurl,
                RequestExtensionCookies,
                EditHeaders,
                Resume,
                Discard
            ]
        );

        // 直播未开播 / 预约中允许手动重试；已定稿直播且可能已有录下分片时优先保留写出已录内容
        let pending_offline = pending(
            page,
            Status::Failed(Failure {
                kind: FailureKind::WebGone,
                message: "[tiktok:live] demo: The channel is not currently live".to_owned(),
                detail: None,
            }),
        );
        assert_eq!(
            of(&pending_offline, false, false),
            [Resume, EditHeaders, Discard]
        );
        let live_offline = hls(Status::Failed(Failure {
            kind: FailureKind::WebGone,
            message: "主播当前未开播或直播已结束".to_owned(),
            detail: None,
        }));
        assert_eq!(
            of(&live_offline, true, false),
            [WriteRecorded, Resume, EditHeaders, Discard]
        );
    }

    #[test]
    fn done_file_tasks_distinguish_media_safe_single_file_and_executable() {
        let file_task = |path: &str| {
            task(
                Kind::File(crate::FileSpec {
                    path: PathBuf::from(path),
                    expected: crate::Expected::default(),
                    chunk_size: None,
                }),
                "https://a.example/download",
                Status::Done,
            )
        };
        // 直链音视频（不区分大小写）主按钮为 Play，次按钮为 Reveal
        assert_eq!(
            of(&file_task("/m/video.MP4"), false, false),
            [Play, Reveal, Forget, DeleteFiles]
        );
        assert_eq!(
            of(&file_task("/m/track.flac"), false, false),
            [Play, Reveal, Forget, DeleteFiles]
        );
        assert_eq!(
            of(&file_task("/m/clip.opus"), false, false),
            [Play, Reveal, Forget, DeleteFiles]
        );
        // 普通非可执行单文件：主按钮为 Open，次按钮为 Reveal
        for safe in ["/m/manual.pdf", "/m/archive.zip", "/m/photo.PNG"] {
            assert_eq!(
                of(&file_task(safe), false, false),
                [Open, Reveal, Forget, DeleteFiles],
                "expected Open first for {safe}"
            );
        }
        // 高风险可执行文件、磁盘映像与脚本：主按钮保持 Reveal，Open 退为次按钮防止误触挂载或执行
        for risky in [
            "/m/setup.EXE",
            "/m/install.msi",
            "/m/run.bat",
            "/m/script.ps1",
            "/m/deploy.sh",
            "/m/app.AppImage",
            "/m/pkg.apk",
            "/m/mac.pkg",
            "/m/tool.jar",
            "/m/installer.dmg",
            "/m/Solen-0.8.1.DMG",
            "/m/ubuntu.iso",
            "/m/system.img",
            "/m/vault.sparseimage",
            "/m/disk.vhd",
            "/m/disk.vhdx",
        ] {
            assert_eq!(
                of(&file_task(risky), false, false),
                [Reveal, Open, Forget, DeleteFiles],
                "expected Reveal first for {risky}"
            );
        }
    }

    #[test]
    fn done_target_for_torrent_and_cloud_resolves_unique_media_and_single_files() {
        let root_dir = Path::new("/m/MovieDir");
        let tf = |index, path: &str, wanted| TorrentFile {
            index,
            path: path.into(),
            size: 100,
            done: 100,
            wanted,
            shares_previous_piece: false,
        };
        // 经典「1 个视频正片 + 字幕 + nfo」种子：定位唯一视频文件
        let single_video_with_subs = vec![
            tf(0, "MovieDir/movie.mkv", true),
            tf(1, "MovieDir/movie.srt", true),
            tf(2, "MovieDir/info.nfo", true),
        ];
        assert_eq!(
            done_target_for_torrent(root_dir, &single_video_with_subs),
            (
                DoneTarget::Playable,
                Some(PathBuf::from("/m/MovieDir/movie.mkv"))
            )
        );

        // 多集视频种子：2 个及以上已选音视频文件不猜测单集
        let multi_episode = vec![
            tf(0, "MovieDir/ep01.mp4", true),
            tf(1, "MovieDir/ep02.mp4", true),
            tf(2, "MovieDir/ep01.srt", true),
        ];
        assert_eq!(
            done_target_for_torrent(root_dir, &multi_episode),
            (DoneTarget::Directory, None)
        );

        // 多集种子中用户仅勾选 1 集：恰好 1 个已选音视频文件可播放
        let one_wanted_episode = vec![
            tf(0, "MovieDir/ep01.mp4", true),
            tf(1, "MovieDir/ep02.mp4", false),
        ];
        assert_eq!(
            done_target_for_torrent(root_dir, &one_wanted_episode),
            (
                DoneTarget::Playable,
                Some(PathBuf::from("/m/MovieDir/ep01.mp4"))
            )
        );

        // 单文件非音视频种子（普通文档 vs 可执行安装器）
        assert_eq!(
            done_target_for_torrent(Path::new("/m/guide.pdf"), &[tf(0, "guide.pdf", true)]),
            (DoneTarget::SingleFile { risky: false }, None)
        );
        assert_eq!(
            done_target_for_torrent(Path::new("/m/setup.exe"), &[tf(0, "setup.exe", true)]),
            (DoneTarget::SingleFile { risky: true }, None)
        );

        // 云离线：单视频 + 字幕文件夹、双集视频、单文件非音视频
        let cf = |id: &str, path: &str, skipped: bool| CloudFile {
            id: id.into(),
            path: path.into(),
            size: 100,
            checksum_algo: Some(crate::ChecksumAlgorithm::Gcid),
            gcid: "0".repeat(40),
            fetched: !skipped,
            done: !skipped,
            skipped,
        };
        assert_eq!(
            done_target_for_cloud(
                root_dir,
                &[
                    cf("1", "film.mp4", false),
                    cf("2", "film.srt", false),
                    cf("3", "extra.mkv", true),
                ]
            ),
            (
                DoneTarget::Playable,
                Some(PathBuf::from("/m/MovieDir/film.mp4"))
            )
        );
        assert_eq!(
            done_target_for_cloud(
                root_dir,
                &[cf("1", "ep01.mp4", false), cf("2", "ep02.mp4", false)]
            ),
            (DoneTarget::Directory, None)
        );
        assert_eq!(
            done_target_for_cloud(Path::new("/m/pack.zip"), &[cf("1", "", false)]),
            (DoneTarget::SingleFile { risky: false }, None)
        );
        assert_eq!(
            done_target_for_cloud(Path::new("/m/run.sh"), &[cf("1", "", false)]),
            (DoneTarget::SingleFile { risky: true }, None)
        );
        // 拒绝相对路径穿越
        assert_eq!(
            done_target_for_torrent(root_dir, &[tf(0, "../escape.mp4", true)]),
            (DoneTarget::Directory, None)
        );
        assert_eq!(
            done_target_for_cloud(root_dir, &[cf("1", "../escape.mp4", false)]),
            (DoneTarget::Directory, None)
        );
    }
}
