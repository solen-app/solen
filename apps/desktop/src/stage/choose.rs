//! 停下等用户选的舞台共用的：可点的各档、文件或流与下面几组选项（[`Choosing`]）；按可选项分到各状态的模块；可选项
//! 已不在（重开应用后）时的样子。

use solen_app::{Action, Ask, Offer, PageAsk, Status};
use solen_scene::Mode;

use super::{
    Act, Around, Big, DISCARD, Pick, Picks, Rank, Readout, Scene, account_required, choose_files,
    choose_quality, choose_stream, components, confirm, duplicate, page, steps,
};
use crate::tasks::Row;
use crate::{format, theme};

/// 等用户选时舞台上可点的东西。
pub struct Choosing {
    pub options: Options,
    /// 内容区里的几组选项，横排
    pub groups: Vec<Group>,
    /// 点播 HLS / DASH 是否支持时间段关键帧裁切控件
    pub can_clip: bool,
    /// 源流缺失的预设必选音轨/字幕语言提示
    pub missing_required: Option<solen_app::RequiredTracksCheck>,
}

impl Choosing {
    pub fn new(options: Options, groups: Vec<Group>) -> Self {
        Self {
            options,
            groups,
            can_clip: false,
            missing_required: None,
        }
    }
}

/// 主要的那一列选择。
pub enum Options {
    None,
    /// 几档清晰度或画质，列在圆盘右边，高的在上。`rings` 为 HLS 各档的环：档的下标与环的半径对舞台圆盘半径之比；选中
    /// 的那一档即圆盘（[`super::DiscAt::Stage`] 的 `scale`），不另画环
    Tiers {
        items: Vec<Item>,
        rings: Vec<(usize, f32)>,
    },
    /// 种子里的文件：圆盘让到左边（[`super::DiscAt::Aside`]），列表在它右边
    Files(Vec<FileItem>),
    /// 网页里找到的流：列在内容区
    Streams(Vec<Item>),
}

/// 一档或一条流。
pub struct Item {
    /// 点它时的选择（[`Pick::Tier`] 的下标）
    pub at: usize,
    pub title: String,
    pub detail: String,
    /// 右边的小字（流的种类）
    pub tag: Option<String>,
    /// 悬停时展示的技术地址或完整信息（默认不在主列表行露出冗长 URL）
    pub tooltip: Option<String>,
    pub selected: bool,
    /// 能选；没探测成的流不能
    pub usable: bool,
}

/// 种子里的一个文件。
pub struct FileItem {
    /// 在 `TorrentInfo::files` 里的位置（[`Pick::File`]）
    pub at: usize,
    pub path: String,
    pub size: String,
    pub wanted: bool,
}

/// 一组选项：小标题与内容。
pub struct Group {
    pub caption: &'static str,
    pub body: GroupBody,
}

pub enum GroupBody {
    Chips(Vec<Chip>),
    /// 保存目录（短写法），旁边是「更改」
    Folder(String),
}

/// 一组里的一项。`pick` 为 None 时表示不可选的弱化提示项。
pub struct Chip {
    pub label: String,
    pub selected: bool,
    pub pick: Option<Pick>,
}

impl Chip {
    pub fn new(label: String, selected: bool, pick: Pick) -> Self {
        Self {
            label,
            selected,
            pick: Some(pick),
        }
    }

    pub fn disabled(label: String) -> Self {
        Self {
            label,
            selected: false,
            pick: None,
        }
    }
}

/// 等用户选的任务 `row` 对可选项 `offer`、选择为 `picks` 时的舞台。
pub(super) fn scene(row: &Row, offer: &Offer, picks: &Picks, around: &Around<'_>) -> Scene {
    match offer {
        Offer::Quality(probe) => choose_quality::hls(row, probe, picks, around),
        Offer::WebQuality(resolved) => choose_quality::web(row, resolved, picks, around),
        // 登录了 PikPak 时，来源是磁力链接的才能交给云离线
        Offer::Files { info, pikpak } => {
            let cloud = *pikpak && row.task.spec.url.scheme() == "magnet";
            choose_files::scene(row, info, cloud, picks, around)
        }
        Offer::Streams(streams) => choose_stream::scene(row, streams, picks),
        Offer::Confirm(recognized) => confirm::scene(row, recognized, picks, around),
        Offer::Components(offer) => components::scene(row, offer),
        Offer::Duplicate(offer) => duplicate::scene(row, offer),
        Offer::AccountRequired(offer) => account_required::scene(row, offer, around),
        Offer::Page(_) | Offer::Browsing(_) => page::folded(row, offer),
    }
}

/// 等用户而可选项已不在（重开应用后）：要重新检测才看得到可选项。
pub(super) fn stale(row: &Row) -> Scene {
    let Status::Waiting(ask) = row.task.status else {
        unreachable!("只对等用户的任务调用")
    };
    let what = match ask {
        Ask::Quality => tr!("选择清晰度", "選擇解析度", "Select quality"),
        Ask::Files => tr!("选择文件", "選擇檔案", "Choose files"),
        Ask::Stream => tr!("选择视频", "選擇影片", "Choose video"),
        Ask::Confirm => tr!("开始前确认", "開始前確認", "Confirm before starting"),
        Ask::Components => tr!("安装插件", "安裝外掛", "Install plugin"),
        Ask::Duplicate => tr!("重名处理", "重名處理", "File exists"),
        Ask::AccountRequired => tr!("需要登录", "需要登入", "Sign-in required"),
        Ask::Page(PageAsk::Challenge) => tr!("人机验证", "人機驗證", "Verification"),
        Ask::Page(PageAsk::Login) => tr!("登录网站", "登入網站", "Sign in to site"),
        Ask::Page(PageAsk::Play) => tr!("播放视频", "播放影片", "Play video"),
    };
    waiting(
        Readout {
            state: tr!("等你处理", "等你處理", "Needs attention").into(),
            tone: theme::warn(),
            big: Big::Phrase(what.to_owned()),
            line: match ask {
                Ask::Page(_) => tr!("网页已关闭", "網頁已關閉", "Page closed"),
                _ => tr!(
                    "可选项需要重新检测",
                    "可選項需要重新檢測",
                    "Options must be checked again"
                ),
            }
            .to_owned(),
        },
        steps::waiting(row, ask, &[tr!("下载", "下載", "Download")]),
        None,
        vec![DISCARD, Act::Do(Action::Resume, Rank::Primary)],
    )
}

/// 等用户的舞台：日冕为等用户选，圆盘在舞台上原样大小，没有读数与说明。
pub(super) fn waiting(
    readout: Readout,
    steps: Vec<steps::Item>,
    choosing: Option<Choosing>,
    acts: Vec<Act>,
) -> Scene {
    Scene {
        choosing,
        acts,
        ..Scene::new(readout, Mode::Choosing, steps)
    }
}

/// 「保存到」一组。
pub(super) fn folder(picks: &Picks, around: &Around<'_>) -> Group {
    Group {
        caption: tr!("保存到", "儲存到", "Save to"),
        body: GroupBody::Folder(format::path(&picks.folder, around.home)),
    }
}

/// 改请求头的操作：来源是磁力链接或种子文件的任务没有请求头。
pub(super) fn headers(row: &Row) -> Option<Act> {
    (!matches!(row.task.spec.url.scheme(), "magnet" | "file"))
        .then_some(Act::Do(Action::EditHeaders, Rank::Minor))
}
