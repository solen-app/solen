//! 舞台：选中任务的样子。每个状态一个模块，给出同一个骨架要填的东西（[`Scene`]）：盘内读数、日冕代表的状态、步骤条、
//! 内容区与操作。各模块只读任务的一行，不碰窗口；骨架怎么排、操作接到哪里在 `crate::shell` 的 stage。

mod account_required;
mod acts;
mod choose;
mod choose_files;
mod choose_quality;
mod choose_stream;
mod components;
mod confirm;
mod disc;
mod done;
mod duplicate;
mod files;
mod live;
mod live_options;
mod page;
mod picks;
mod preparing;
mod queued;
mod record;
mod running_cloud;
mod running_file;
mod running_hls;
mod running_torrent;
mod running_web;
mod stats;
mod steps;
mod stopped;

use std::path::Path;
use std::time::Instant;

use gpui_kit::{Hsla, SharedString};
use solen_app::{Kind, Offer, Seeding, Stage, Status};
use solen_scene::Mode;

pub use self::acts::{Act, MoreItem, Rank};
use self::acts::{DISCARD, disk_access_acts, planned, push_more, source_acts};
pub use self::choose::{Choosing, FileItem, Group, GroupBody, Item, Options};
pub(crate) use self::choose_quality::{
    format_missing_required_warning, hls_audio_groups, hls_variant_detail, outputs,
    subtitle_groups, web_choice_detail, web_containers, web_subtitle_groups, web_tier,
};
pub use self::disc::{Big, Readout, corner_disc, disc, readout};
pub use self::done::recording_review;
pub use self::files::FileLine;
pub(crate) use self::live_options::{flv_groups as live_flv_groups, hls_groups as live_hls_groups};
pub use self::page::{Heading, heading};
pub use self::picks::{FolderSource, Pick, Picks, has_excludable_junk, has_video_files};
pub use self::record::record;
use crate::tasks::Row;
use crate::widgets::{Stat, Step};

/// 地址过期或文件内容不符时允许在原任务核对新地址。两者的失败原因保持独立。
pub fn can_replace_source(row: &Row) -> bool {
    solen_app::is_expired_download(&row.task)
        || (row.task.work_dir.is_some()
            && matches!(row.task.spec.kind, Kind::File(_))
            && matches!(&row.task.status, Status::Failed(f) if f.kind == solen_app::FailureKind::SourceChanged))
}

/// 一个状态的舞台要填的东西。
pub struct Scene {
    pub readout: Readout,
    /// 窗口背景的日冕代表的状态
    pub mode: Mode,
    /// 圆盘放在哪、多大
    pub disc: DiscAt,
    /// 步骤条：从粘贴到完成的各步
    pub steps: Vec<(SharedString, Step)>,
    /// 失败的原因，写在读数上面
    pub trouble: Option<Trouble>,
    /// 读数，一行放下
    pub stats: Vec<Stat>,
    /// 读数下面的几行说明
    pub notes: Vec<Note>,
    /// 云离线的文件
    pub files: Vec<FileLine>,
    /// 内容区里有 BT 的「诊断」
    pub diagnose: bool,
    /// 录制直播时圆盘外缘的细环：这一小时里断开的各处（0 到 1，0 为 12 点）；别的状态没有这一环
    pub gaps: Option<Vec<f32>>,
    /// 等用户选时可点的：各档、文件或流，与下面几组选项
    pub choosing: Option<Choosing>,
    /// 重名询问时的冲突详情（由舞台骨架渲染改名输入框）
    pub duplicate: Option<solen_app::DuplicateOffer>,
    /// 完成页是否显示单文件哈希与核对区域
    pub show_checksum: bool,
    /// 显示换源输入框与核对结果。
    pub source_recovery: bool,
    /// 操作一行，从左到右；主操作在最右
    pub acts: Vec<Act>,
}

/// 圆盘放在哪、多大。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DiscAt {
    /// 舞台的圆盘，半径为舞台给的乘以 `scale`：选清晰度时圆盘的大小即选中的那一档
    Stage { scale: f32 },
    /// 让到舞台左上、小一圈，右边放文件列表
    Aside,
}

impl DiscAt {
    pub const STAGE: DiscAt = DiscAt::Stage { scale: 1. };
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

/// 失败的原因与怎么办。
pub struct Trouble {
    pub reason: &'static str,
    pub advice: String,
    /// 重新检查后仍被拒绝时的警告说明（显示在说明下方，警告色）
    pub warning: Option<String>,
    /// 关联插件的跳转入口：`(插件编号, 是否直接定位到插件设置)`
    pub plugin: Option<(String, bool)>,
}

impl Scene {
    /// 圆盘在舞台上原样大小，内容区与操作为空。
    fn new(readout: Readout, mode: Mode, steps: Vec<(SharedString, Step)>) -> Scene {
        Scene {
            readout,
            mode,
            disc: DiscAt::STAGE,
            steps,
            trouble: None,
            stats: Vec::new(),
            notes: Vec::new(),
            files: Vec::new(),
            diagnose: false,
            gaps: None,
            choosing: None,
            duplicate: None,
            show_checksum: false,
            source_recovery: false,
            acts: Vec::new(),
        }
    }
}

/// 画舞台要的、任务的一行以外的东西。
pub struct Around<'a> {
    /// 算速度的时刻
    pub now: Instant,
    /// 此刻的 Unix 秒
    pub unix: i64,
    /// 用户的主目录：路径里的它缩写成 `~`
    pub home: Option<&'a Path>,
    /// 存在已就绪的云离线插件
    pub pikpak: bool,
    /// 当前已启用且声明 `provides.cloud` 的全部云离线插件及其账号就绪态
    pub cloud_plugins: Vec<solen_app::CloudPluginOption>,
    /// 定下的网页视频任务所需的插件此刻可安装或重装
    pub plugin_installable: bool,
    /// 定下的网页视频任务所需的插件已装、声明了 `browser-cookies` 权限且带有设置项
    pub plugin_cookie_settings: bool,
    /// 设置里的做种条件；读不出设置时为 None
    pub seeding: Option<Seeding>,
    /// 同时下载上限（1–10）
    pub max_concurrent: u8,
    /// 排队任务在队列里的位次（从 1 起）
    pub queue_rank: Option<u32>,
    /// 完成后是否启用了校验
    pub checksum_enabled: bool,
    /// 当前任务可重新解析的已装启用插件显示名（稿 R2 换源入口）
    pub replaceable_plugin: Option<String>,
    /// 当前设置（用于按类型分目录计算默认保存位置）
    pub settings: Option<&'a solen_app::Settings>,
    /// 其他等待同一插件与相同账号目标的任务数（`Ask::AccountRequired` 舞台提示 `K`）
    pub other_waiting_for_account: usize,
    /// 当前任务在 macOS「完全磁盘访问权限」引导中的状态快照（稿 `D3`）
    pub disk_access: crate::disk_access::TaskGuideState,
    /// 当前 `WebCookiesDenied` 任务关联的插件编号（供失败页「打开插件设置」）
    pub cookies_denied_plugin: Option<String>,
    /// 任务关联插件是否以 `multiplex` 常驻共享进程运行（共享全局代理，不开放单任务代理）
    pub plugin_multiplex: bool,
    /// 当前任务生效的代理是否为直连
    pub effective_proxy_direct: bool,
    /// 换源输入框中是否已有非空待核对内容
    pub has_replace_input: bool,
    /// 已连接支持 `site_cookies` 的浏览器扩展且当前任务为非无痕 HTTP(S) 任务
    pub site_cookie_extension: bool,
}

/// 任务 `row` 此刻的舞台。`picks` 为它在等用户时舞台上的选择，没选过（或已作废，见
/// [`Picks::since`]）时按可选项的默认。
pub fn scene(row: &Row, around: &Around<'_>, picks: Option<&Picks>) -> Scene {
    let mut scene = match &row.task.status {
        Status::Preparing => preparing::scene(row, around),
        Status::Queued => queued::scene(row, around),
        Status::Waiting(_) => match offer(row) {
            Some(offer) => {
                let picks = picks
                    .filter(|picks| picks.since == row.since)
                    .cloned()
                    .unwrap_or_else(|| default_picks(row, offer, around.settings));
                choose::scene(row, offer, &picks, around)
            }
            None => choose::stale(row),
        },
        Status::Running if row.recording() => live::scene(row, around),
        Status::Running => match &row.task.spec.kind {
            Kind::File(_) => running_file::scene(row, around),
            Kind::Hls(_) => running_hls::scene(row, around),
            Kind::FlvLive(_) => live::scene(row, around),
            Kind::Web(_) => running_web::scene(row, around),
            Kind::Torrent(_) => running_torrent::scene(row, around),
            Kind::Cloud(_) => running_cloud::scene(row, around),
            Kind::Pending(_) => {
                unreachable!("还没定下的任务只在准备、等用户、暂停与失败里，定下了才运行")
            }
        },
        Status::Paused | Status::Failed(_) if row.logging_in() => match &row.preparation {
            Some(Stage::Asking(offer @ (Offer::Page(_) | Offer::Browsing(_)))) => {
                page::folded(row, offer)
            }
            Some(Stage::Working(step)) => page::logging_in(row, Some(step)),
            Some(Stage::Asking(_)) | None => page::logging_in(row, None),
        },
        Status::Paused | Status::Failed(_) | Status::DiscardUnfinished => {
            stopped::scene(row, around)
        }
        Status::Done if row.task.seeding => done::seeding(row, around),
        Status::Done => done::scene(row, around),
    };
    if !matches!(row.task.status, Status::Preparing | Status::Waiting(_)) && offer(row).is_none() {
        let macos_cookies_denied = cfg!(target_os = "macos")
            && !row.logging_in()
            && matches!(
                &row.task.status,
                Status::Failed(failure) if failure.kind == solen_app::FailureKind::WebCookiesDenied
            );
        scene.acts = if scene.source_recovery {
            source_acts(row, around)
        } else if macos_cookies_denied {
            disk_access_acts(
                &around.disk_access,
                around.cookies_denied_plugin.clone(),
                around.site_cookie_extension,
            )
        } else {
            planned(row, around)
        };
    } else if matches!(row.task.status, Status::Waiting(_)) && row.idle() && !row.logging_in() {
        let can_headers = !matches!(row.task.spec.url.scheme(), "magnet" | "file");
        let headers_in_bar = scene
            .acts
            .iter()
            .any(|act| matches!(act, Act::Do(solen_app::Action::EditHeaders, _)));
        if can_headers
            && !headers_in_bar
            && matches!(
                offer(row),
                Some(Offer::Quality(_) | Offer::WebQuality(_) | Offer::Confirm(_))
            )
        {
            push_more(
                &mut scene.acts,
                MoreItem::Action(solen_app::Action::EditHeaders),
            );
        }
        if matches!(offer(row), Some(Offer::Streams(_))) {
            push_more(&mut scene.acts, MoreItem::FindPlugin);
        }
        if row.task.can_set_proxy() && !around.plugin_multiplex {
            push_more(&mut scene.acts, MoreItem::EditTaskProxy);
        }
    }
    if let Some((plugin_id, settings)) = scene.trouble.as_ref().and_then(|t| t.plugin.clone()) {
        let already_in_bar = scene.acts.iter().any(|act| match act {
            Act::ViewPlugin { id, .. } => id == &plugin_id,
            Act::Do(solen_app::Action::InstallPlugin, _) => true,
            Act::More(items) => items.iter().any(|item| {
                matches!(item, MoreItem::ViewPlugin { id, .. } if id == &plugin_id)
                    || matches!(item, MoreItem::Action(solen_app::Action::InstallPlugin))
            }),
            _ => false,
        });
        if !already_in_bar {
            push_more(
                &mut scene.acts,
                MoreItem::ViewPlugin {
                    id: plugin_id,
                    settings,
                },
            );
        }
    }
    if row.idle()
        && !row.logging_in()
        && row.task.can_redownload()
        && !scene.acts.iter().any(|act| {
            matches!(
                act,
                Act::Redownload | Act::ReplaceRedownload | Act::ReconfigureClip { .. }
            )
        })
    {
        push_more(&mut scene.acts, MoreItem::Redownload);
    }
    if row.task.spec.copyable_download_url().is_some() {
        push_more(&mut scene.acts, MoreItem::CopyDownloadLink);
    }
    if row.task.spec.copyable_source_page_url().is_some() {
        push_more(&mut scene.acts, MoreItem::CopySourcePageLink);
    }
    if row.discarding {
        scene.readout.state = tr!("放弃中", "放棄中", "Discarding").into();
        scene.readout.line = if row.task.spec.pending().is_some() {
            tr!("正在删除任务", "正在刪除任務", "Deleting task").to_owned()
        } else {
            tr!(
                "正在停止并删除已下载的内容",
                "正在停止並刪除已下載的內容",
                "Stopping and deleting downloaded data"
            )
            .to_owned()
        };
        scene.trouble = None;
        scene.gaps = None;
        scene.mode = Mode::Paused {
            progress: progress_of(scene.mode),
        };
    }
    if !row.idle() {
        scene.acts.clear();
    }
    scene
}

/// 停下等用户的任务的可选项；不在等用户、或可选项已不在（重开应用后、网页被关掉）时为 None。定下的任务到网页里
/// 登录、登录用的网页开着时（状态是失败）也有。
pub fn offer(row: &Row) -> Option<&Offer> {
    match (&row.task.status, &row.preparation) {
        (Status::Waiting(_), Some(Stage::Asking(offer))) => Some(offer),
        (Status::Paused | Status::Failed(_), Some(Stage::Asking(offer))) if row.logging_in() => {
            Some(offer)
        }
        _ => None,
    }
}

/// 等用户的任务 `row` 对可选项 `offer` 的默认选择：开启按类型分目录且未显式指定目录时预填归入后的目录。
/// 已定稿任务（如 `Kind::Web` 因账号失效进入 `Ask::AccountRequired`）直接沿用任务自身的保存目录。
pub fn default_picks(row: &Row, offer: &Offer, settings: Option<&solen_app::Settings>) -> Picks {
    let mut picks = Picks::new_with_settings(
        offer,
        row.since,
        crate::tasks::folder(&row.task.spec),
        settings,
    );
    refresh_folder(row, offer, settings, &mut picks);
    picks
}

pub fn refresh_folder(
    row: &Row,
    offer: &Offer,
    settings: Option<&solen_app::Settings>,
    picks: &mut Picks,
) {
    let Some(pending) = row.task.spec.pending() else {
        return;
    };
    refresh_folder_with_base(
        &pending.folder,
        pending.auto_categorize,
        &row.task.spec.title,
        offer,
        settings,
        picks,
    );
}

pub fn refresh_folder_with_base(
    base_folder: &Path,
    auto_categorize: bool,
    title: &str,
    offer: &Offer,
    settings: Option<&solen_app::Settings>,
    picks: &mut Picks,
) {
    if picks.folder_source == FolderSource::Manual {
        return;
    }
    picks.folder_source = FolderSource::Default;
    picks.folder = base_folder.to_path_buf();
    let Some(settings) = settings.filter(|s| s.categorize && auto_categorize) else {
        return;
    };
    let category = match offer {
        Offer::Quality(_) | Offer::Confirm(solen_app::Recognized::Hls(_)) => {
            if picks.audio_only {
                solen_app::Category::Audio
            } else {
                solen_app::Category::Video
            }
        }
        Offer::WebQuality(resolved) => settings
            .categories
            .classify_web(&resolved.choices[picks.tier]),
        Offer::Files { .. } | Offer::Confirm(solen_app::Recognized::Torrent(_)) => {
            solen_app::Category::Torrent
        }
        Offer::Confirm(
            solen_app::Recognized::Paired { .. } | solen_app::Recognized::FlvLive(_),
        ) => solen_app::Category::Video,
        Offer::Confirm(solen_app::Recognized::File(_)) => settings.categories.classify_file(title),
        _ => return,
    };
    picks.folder = settings.resolve_folder(base_folder, true, category);
    if settings.categories.get(category).folder.is_none() && picks.folder != base_folder {
        picks.folder_source = FolderSource::CategorySubdir;
    }
}

/// 日冕点亮到哪（0 到 1）。
fn progress_of(mode: Mode) -> f32 {
    match mode {
        Mode::Downloading { progress, .. }
        | Mode::Paused { progress }
        | Mode::Queued { progress } => progress,
        Mode::Recording { hour, .. } => hour,
        Mode::Failed { progress } => progress.unwrap_or(1.),
        Mode::Preparing => 0.,
        Mode::Standby
        | Mode::Choosing
        | Mode::Asking
        | Mode::Done
        | Mode::Seeding { .. }
        | Mode::Settings => 1.,
    }
}

/// 读数与步骤条里「正在走」的颜色。
fn tone() -> Hsla {
    crate::theme::accent()
}

/// 供舞台紧凑登录面板（`L4`）生成底部的步骤条。
pub fn steps_for_account_required(row: &Row) -> Vec<(SharedString, Step)> {
    steps::waiting(row, solen_app::Ask::AccountRequired, &steps::stages(row))
}

/// 各状态的测试共用的。
#[cfg(test)]
mod testing {
    use super::*;

    pub fn around() -> Around<'static> {
        Around {
            now: Instant::now(),
            unix: 0,
            home: None,
            pikpak: false,
            cloud_plugins: Vec::new(),
            plugin_installable: false,
            plugin_cookie_settings: false,
            seeding: Some(Seeding::default()),
            max_concurrent: solen_app::Settings::default().max_concurrent,
            queue_rank: None,
            checksum_enabled: true,
            replaceable_plugin: None,
            settings: None,
            other_waiting_for_account: 0,
            disk_access: crate::disk_access::TaskGuideState::default(),
            cookies_denied_plugin: None,
            plugin_multiplex: false,
            effective_proxy_direct: false,
            has_replace_input: false,
            site_cookie_extension: false,
        }
    }

    /// 盘里的数。
    pub fn number(scene: &Scene) -> &str {
        match &scene.readout.big {
            Big::Figure { number, .. } => number,
            Big::Phrase(text) => panic!("盘里是一句话：{text}"),
        }
    }

    fn more_items(scene: &Scene) -> Vec<MoreItem> {
        scene
            .acts
            .iter()
            .find_map(|act| match act {
                Act::More(items) => Some(items.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn scene_exposes_copy_links_in_more_menu_across_statuses() {
        let a = around();
        for status in [
            Status::Preparing,
            Status::Queued,
            Status::Running,
            Status::Paused,
            Status::Done,
            Status::Waiting(solen_app::Ask::Confirm),
            Status::Failed(solen_app::Failure {
                kind: solen_app::FailureKind::Network,
                message: String::new(),
                detail: None,
            }),
        ] {
            let mut r = crate::tasks::sample::row(status, false, None);
            if matches!(r.task.status, Status::Preparing | Status::Waiting(_)) {
                r.task.spec.kind = Kind::Pending(solen_app::PendingSpec {
                    folder: std::path::PathBuf::from("/tmp"),
                    auto_categorize: false,
                    torrent_info_hash: None,
                });
            }
            let items = more_items(&scene(&r, &a, None));
            assert!(
                items.contains(&MoreItem::CopyDownloadLink),
                "status {:?} should include CopyDownloadLink",
                r.task.status
            );
            assert!(!items.contains(&MoreItem::CopySourcePageLink));

            r.task.spec.source_page =
                Some(hs_m3u8_core::Url::parse("https://origin.example/page").unwrap());
            let items = more_items(&scene(&r, &a, None));
            assert!(items.contains(&MoreItem::CopyDownloadLink));
            assert!(items.contains(&MoreItem::CopySourcePageLink));
        }

        // 本机 .torrent 文件无 info_hash 时不提供无效的复制下载链接
        let mut local_unknown = crate::tasks::sample::row(Status::Preparing, false, None);
        local_unknown.task.spec.url = hs_m3u8_core::Url::parse("file:///tmp/demo.torrent").unwrap();
        local_unknown.task.spec.kind = Kind::Pending(solen_app::PendingSpec {
            folder: std::path::PathBuf::from("/tmp"),
            auto_categorize: false,
            torrent_info_hash: None,
        });
        let items = more_items(&scene(&local_unknown, &a, None));
        assert!(!items.contains(&MoreItem::CopyDownloadLink));
    }

    #[test]
    fn scene_exposes_redownload_in_bar_for_missing_done_and_in_more_for_stopped_tasks() {
        let a = around();
        // 已完成且文件仍在：在「更多」菜单中提供重新下载，底栏不重复放按钮
        let mut done_present = crate::tasks::sample::row(Status::Done, false, None);
        done_present.present = Some(crate::tasks::Present {
            playable: false,
            playable_path: None,
            openable: false,
            open_risky: false,
            issue: None,
            shown: Some(std::path::PathBuf::from("/tmp/demo.mp4")),
            has_sidecars: false,
        });
        let s = scene(&done_present, &a, None);
        assert!(!s.acts.contains(&Act::Redownload));
        assert!(more_items(&s).contains(&MoreItem::Redownload));

        // 已完成但文件不在原处：底栏直接放出「重新下载」，「更多」菜单不重复
        let mut done_missing = crate::tasks::sample::row(Status::Done, false, None);
        done_missing.present = Some(crate::tasks::Present {
            playable: false,
            playable_path: None,
            openable: false,
            open_risky: false,
            issue: None,
            shown: None,
            has_sidecars: false,
        });
        let s = scene(&done_missing, &a, None);
        assert!(s.acts.contains(&Act::Redownload));
        assert!(!more_items(&s).contains(&MoreItem::Redownload));

        // 失败与已暂停（空闲、非登录中）：在「更多」菜单中提供重新下载
        for status in [
            Status::Paused,
            Status::Failed(solen_app::Failure {
                kind: solen_app::FailureKind::Network,
                message: String::new(),
                detail: None,
            }),
        ] {
            let r = crate::tasks::sample::row(status, false, None);
            assert!(more_items(&scene(&r, &a, None)).contains(&MoreItem::Redownload));
        }

        // 运行中与排队中不提供重新下载
        for status in [Status::Running, Status::Queued] {
            let r = crate::tasks::sample::row(status, false, None);
            assert!(!more_items(&scene(&r, &a, None)).contains(&MoreItem::Redownload));
        }
    }
}
