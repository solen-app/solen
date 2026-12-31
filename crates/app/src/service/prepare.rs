//! 还没定下的任务的准备：认地址、解析网页、取种子信息，到要用户决定的一步停下等，定下是哪种任务后接着下载。
//!
//! 准备按「轮」走：每一轮是运行时里的一个任务，与下载一样登记在运行表里（暂停、放弃、关闭经同一个登记找到它）。一轮
//! 以四种方式之一结束：定下（登记换成下载的）、停下等用户（[`Status::Waiting`]，可选项记在内存里）、失败、被取消
//! （暂停）。用户的选择、继续、交给网盘各开新的一轮。
//!
//! 例外：开着网页的一轮（在网页里找流，见 `in_page`；插件说要登录，见 `login`）停下等用户在网页里动手（[`Ask::Page`]）
//! 时不结束，照旧登记着、占着网页的名额，用户弄好了它自己把状态改回准备中接着走。所以等用户的任务里只有这一种在运行
//! 表里：暂停它即关掉网页，换请求头（[`Answer::Headers`]）顶掉它。
//!
//! http(s) 地址从头准备的次序：先查认领（[`Claim`]）——标为 DRM 的以不支持失败，已装的插件认领的交给它解析；没有已装
//! 插件认领的再查插件仓库索引（[`Suggest`]），索引里有插件认领的停下询问是否安装；没人认领或没查成的自己取一次这个地址，
//! 是播放列表、文件的照它定（文件是种子文件的转去取种子信息），是网页、被拒或认不出的到内置网页里找流。插件解析：给出
//! 格式的选画质，是直播的取它的 HLS 格式交给自己的引擎录；要登录的开登录用的网页；它不支持这个网址、给的是播放列表或没有
//! 能下的格式时到网页里找流；装坏了时停下等用户重装。

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use hs_m3u8_core::hls::{Preference, RenditionChoice, Renditions, VariantChoice};
use hs_m3u8_core::{
    CancellationToken, Error as CoreError, FileInfo, Probe, Proxy, Resource, Source, Url,
    check_option_header,
};
use rusqlite::Transaction;
use solen_plugin::{Format, InstallProgress, InstallStage, Live, PluginError, Protocol, Redirect};
use tokio::sync::mpsc;

use super::plugins::{Claim, Suggest};
use super::resolve::{PluginResolved, Resolved};
use super::{Control, Ending, Event, OutputPreview, Run, RunningGuard, Shared, lock, output};
use crate::intake::{self, Intake};
use crate::page::{Check, Found, StreamMedia};
use crate::store::{self, NewPending};
use crate::task::{Draft, DraftKind, WebDraft};
use crate::web::{Route, no_choice_reason, route};
use crate::{
    Accept, AccountOffer, AccountWait, AccountWaitTarget, Ask, CloudProvider, Error, Expected,
    Failure, FailureKind, MetadataProgress, OfferState, OutputKind, PageAsk, PluginAccountState,
    PluginOffer, PluginState, Settings, Status, Task, TaskId, TorrentInfo, maybe_a_page, naming,
    torrent,
};

/// 种子文件的链接最多取回多少字节：再大的不当种子，按普通文件下。
const TORRENT_LIMIT: u64 = 16 * 1024 * 1024;

/// 准备中的任务此刻在做哪一步。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// 认地址：查有没有插件认领，没有时发一次请求，看它是播放列表、文件还是网页
    Identifying,
    /// 插件 `plugin`（插件编号）在解析网页
    Resolving { plugin: String },
    /// 在安装或重装插件 `plugin`（显示名为 `name`）
    Installing {
        plugin: String,
        name: String,
        name_i18n: solen_plugin::Translations,
        progress: InstallProgress,
    },
    /// 磁力链接在取种子信息
    Metadata(MetadataProgress),
    /// 要开内置网页（找流，或登录），在等网页的名额：前面还有 `ahead` 个任务；`away` 为宿主此刻开不了网页（桌面
    /// 应用的主窗口关着），要等它又能开了才轮得到
    PageQueued { ahead: usize, away: bool },
    /// 网页开着（占着一个名额），在后台找流、逐条探测：已找到 `found` 条
    Page { found: usize },
    /// 在探测一条流（不占网页名额）：网页里找到的，重新取网页引擎打开后发现不是网页的地址，或插件解析出的直播的
    /// HLS 格式
    Probing,
    /// 都定了：在取名、建任务目录，随即开始下载；定下的任务在登录用的网页里登录好了、随即继续时也是它
    Starting,
}

/// 任务此刻准备到哪了（[`crate::Handle::stage`]）：还没定下的任务的，与定下的任务开着登录用的网页时的。
#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    /// 服务在往下走
    Working(Step),
    /// 停下等用户：可选项
    Asking(Offer),
}

/// 重名文件询问时的可选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateOffer {
    /// 目标保存目录
    pub folder: PathBuf,
    /// 发生重名的原文件名/主名
    pub name: String,
    /// 自动编号后的建议文件名/主名
    pub suggested: String,
    /// 能否覆盖本次要写出的目标。未完成任务占用时不允许覆盖。
    pub can_overwrite: bool,
}

/// 用户对重名询问的决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicateChoice {
    /// 自动编号另存为（如 `a 2.mp4`）
    AutoNumber,
    /// 覆盖目标位置已有文件
    Overwrite,
    /// 改名为指定的新名称（文件名或主名）
    Rename(String),
}

/// 停下等用户时给出的可选项；在等什么（[`Ask`]）由它得出。
#[derive(Debug, Clone, PartialEq)]
pub enum Offer {
    /// HLS / DASH 有可选画质或音轨：各档变体、音轨、时长、是否直播
    Quality(Box<Probe>),
    /// 网页视频解析出的各档画质
    WebQuality(Box<Resolved>),
    /// 种子里有两个以上文件
    Files {
        info: Box<TorrentInfo>,
        /// 登录了 PikPak：来源是磁力链接时可以改交给它（[`crate::Handle::offload`]）
        pikpak: bool,
    },
    /// 没有要选的，开始前确认：认出的是什么
    Confirm(Recognized),
    /// 支持该网站的插件尚未安装、上次安装失败或已损坏：要用户确认的插件详情与状态
    Components(PluginOffer),
    /// 网页里找到几条探测成功的流，选一条；或找到的都没探测成（各自的原因在里面，可以换请求头再来）
    Streams(Vec<StreamOption>),
    /// 要用户在网页里动手：网页由宿主显示着。过了人机验证、点了播放找到流之后任务自己接着走，不用回答；登录
    /// （[`PageAsk::Login`]）由用户说登录好了（[`Answer::LoggedIn`]）或不登录了（[`Answer::SkipLogin`]）
    Page(PageAsk),
    /// 用户自己打开了网页（[`Answer::OpenPage`]）：网页由宿主显示着，找到的流随时列在里面；任务不自己往下走，等用户说
    /// 找好了（[`Answer::Found`]）
    Browsing(Vec<StreamOption>),
    /// 名称已占用（设置「重名时 = 询问」），等待选择另存、覆盖或改名
    Duplicate(DuplicateOffer),
    /// 插件要求登录或重登账号后才能继续访问（仅含非敏感插件与等待目标摘要，不含交互表单或二维码）
    AccountRequired(AccountOffer),
}

mod videos;

/// 浏览器从同一个标签页中交来的候选。请求头只用于探测和下载这一条。
#[derive(Clone)]
pub struct BrowserVideo {
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub label: Option<String>,
    pub frame_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamSource {
    Page,
    Browser,
    Plugin(String),
    PluginSearch(FailureKind),
    PrivateExpired,
}

/// 原任务中可供比较的视频。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamOption {
    pub source: StreamSource,
    /// 同次探测、同一框架确认的独立音轨在候选列表中的下标。
    pub paired_audio: Option<usize>,
    pub previous: bool,
    pub url: Url,
    /// 脚本采集到的清晰度或名称线索（如 `1080p`、`HD`）；没有时为 None
    pub label: Option<String>,
    /// 探测的结果（HLS 播放列表或视频直链文件）；没成（或采用别的流时还没轮到它）时为原因，这样的不能选
    pub probed: Result<StreamMedia, String>,
}

/// 没有要选的任务认出的是什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recognized {
    Paired {
        bytes: Option<u64>,
    },
    /// 单个文件
    File(Box<FileInfo>),
    /// 只有一档的 HLS（含直播）
    Hls(Box<Probe>),
    /// HTTP-FLV 实时直播流
    FlvLive(Box<crate::flv_live::FlvProbeInfo>),
    /// 只有一个文件的种子
    Torrent(Box<TorrentInfo>),
}

/// 针对必选音轨/字幕语言偏好对来源流轨道的匹配与缺失核对结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequiredTracksCheck {
    /// 命中必选音轨语言的 `MasterInfo::audio` 下标列表（保序去重）
    pub matched_audio_indices: Vec<usize>,
    /// 命中必选字幕语言的受支持 `MasterInfo::subtitles` 下标列表（保序去重）
    pub matched_subtitle_indices: Vec<usize>,
    /// 来源中缺失的必选音轨语言标签
    pub missing_audio_languages: Vec<String>,
    /// 来源中缺失的必选字幕语言标签
    pub missing_subtitle_languages: Vec<String>,
}

impl RequiredTracksCheck {
    pub fn has_missing(&self) -> bool {
        !self.missing_audio_languages.is_empty() || !self.missing_subtitle_languages.is_empty()
    }
}

/// 核对 HLS / DASH 探测结果在所选画质（`None` 取 `master.selected.variant`）下是否满足设置的必选音轨与字幕语言。
pub fn resolve_required_hls_tracks(
    probe: &Probe,
    variant_idx: Option<usize>,
    required_audio: &[String],
    required_subs: &[String],
) -> RequiredTracksCheck {
    let mut out = RequiredTracksCheck::default();
    if required_audio.is_empty() && required_subs.is_empty() {
        return out;
    }
    let Some(master) = &probe.master else {
        out.missing_audio_languages
            .extend_from_slice(required_audio);
        out.missing_subtitle_languages
            .extend_from_slice(required_subs);
        return out;
    };
    let selected = variant_idx
        .and_then(|i| master.variants.get(i))
        .unwrap_or(&master.selected.variant);

    for req_lang in required_audio {
        let mut found_idx = None;
        if let Some(group) = selected.audio_group.as_ref() {
            // 优先匹配同语言主音轨（非 alternate），其次备选音轨
            found_idx = master
                .audio
                .iter()
                .find(|a| {
                    &a.group == group
                        && !a.alternate
                        && crate::settings::track_language_matches(req_lang, a.language.as_deref())
                })
                .or_else(|| {
                    master.audio.iter().find(|a| {
                        &a.group == group
                            && crate::settings::track_language_matches(
                                req_lang,
                                a.language.as_deref(),
                            )
                    })
                })
                .map(|a| a.index);
        }
        if let Some(idx) = found_idx {
            if !out.matched_audio_indices.contains(&idx) {
                out.matched_audio_indices.push(idx);
            }
        } else {
            let embedded_hit = selected.audio_group.is_none()
                && master.embedded_audio.iter().any(|&idx| {
                    master.audio.get(idx).is_some_and(|a| {
                        crate::settings::track_language_matches(req_lang, a.language.as_deref())
                    })
                });
            if !embedded_hit {
                out.missing_audio_languages.push(req_lang.clone());
            }
        }
    }

    for req_sub in required_subs {
        let found_idx = selected.subtitle_group.as_ref().and_then(|group| {
            // 优先完整非 forced 字幕，其次 forced 字幕
            master
                .subtitles
                .iter()
                .find(|s| {
                    &s.group == group
                        && matches!(s.support, hs_m3u8_core::SubtitleSupport::Supported)
                        && !s.forced
                        && crate::settings::track_language_matches(req_sub, s.language.as_deref())
                })
                .or_else(|| {
                    master.subtitles.iter().find(|s| {
                        &s.group == group
                            && matches!(s.support, hs_m3u8_core::SubtitleSupport::Supported)
                            && crate::settings::track_language_matches(
                                req_sub,
                                s.language.as_deref(),
                            )
                    })
                })
                .map(|s| s.index)
        });
        if let Some(idx) = found_idx {
            if !out.matched_subtitle_indices.contains(&idx) {
                out.matched_subtitle_indices.push(idx);
            }
        } else {
            out.missing_subtitle_languages.push(req_sub.clone());
        }
    }

    out
}

/// 核对网页视频解析结果在所选画质档位下是否满足必选音轨与字幕语言。
pub fn resolve_required_web_tracks(
    resolved: &Resolved,
    choice_idx: usize,
    required_audio: &[String],
    required_subs: &[String],
) -> RequiredTracksCheck {
    let mut out = RequiredTracksCheck::default();
    if required_audio.is_empty() && required_subs.is_empty() {
        return out;
    }
    let choice_audio_lang = resolved.choices.get(choice_idx).and_then(|c| {
        c.audio
            .as_ref()
            .and_then(|k| k.language.as_deref())
            .or_else(|| c.video.as_ref().and_then(|k| k.language.as_deref()))
    });
    for req_lang in required_audio {
        if !crate::settings::track_language_matches(req_lang, choice_audio_lang) {
            out.missing_audio_languages.push(req_lang.clone());
        }
    }
    let can_have_subtitles = resolved
        .choices
        .get(choice_idx)
        .is_some_and(|c| c.video.is_some() && !c.is_generic_asset());
    if can_have_subtitles {
        for req_sub in required_subs {
            let found_idx = resolved
                .media
                .subtitles
                .iter()
                .enumerate()
                .find(|(_, s)| {
                    !s.auto && crate::settings::track_language_matches(req_sub, Some(&s.language))
                })
                .or_else(|| {
                    resolved.media.subtitles.iter().enumerate().find(|(_, s)| {
                        crate::settings::track_language_matches(req_sub, Some(&s.language))
                    })
                })
                .map(|(idx, _)| idx);
            if let Some(idx) = found_idx {
                if !out.matched_subtitle_indices.contains(&idx) {
                    out.matched_subtitle_indices.push(idx);
                }
            } else {
                out.missing_subtitle_languages.push(req_sub.clone());
            }
        }
    }
    out
}

/// 为网页视频画质计算默认选中的字幕轨下标列表（供自动直下与选轨预览界面共用）。
///
/// - 纯音频或无音视频轨通用资产不默认附加字幕；
/// - 若设置了必选字幕语言，仅返回命中的必选字幕下标；
/// - 否则优先按界面语言匹配人工字幕，其次选首条人工字幕，再其次选首条原始自动字幕。
pub fn default_web_subtitles(
    resolved: &Resolved,
    choice_idx: usize,
    ui_lang: crate::Language,
    required_subs: &[String],
) -> Vec<usize> {
    let Some(option) = resolved.choices.get(choice_idx) else {
        return Vec::new();
    };
    if option.video.is_none() || option.is_generic_asset() || resolved.media.subtitles.is_empty() {
        return Vec::new();
    }
    if !required_subs.is_empty() {
        return resolve_required_web_tracks(resolved, choice_idx, &[], required_subs)
            .matched_subtitle_indices;
    }
    let preferred_tag = ui_lang.tag();
    let picked = resolved
        .media
        .subtitles
        .iter()
        .enumerate()
        .find(|(_, s)| {
            !s.auto && crate::settings::track_language_matches(preferred_tag, Some(&s.language))
        })
        .or_else(|| {
            resolved
                .media
                .subtitles
                .iter()
                .enumerate()
                .find(|(_, s)| !s.auto)
        })
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    vec![picked]
}

fn web_subtitle_specs(
    resolved: &Resolved,
    indices: &[usize],
) -> Result<Vec<crate::WebSubtitleSpec>, Error> {
    let mut specs = Vec::with_capacity(indices.len());
    let mut seen = std::collections::HashSet::with_capacity(indices.len());
    for &idx in indices {
        if !seen.insert(idx) {
            return Err(Error::InvalidInput("不能重复选择同一条字幕轨".to_owned()));
        }
        let track = resolved.media.subtitles.get(idx).ok_or_else(|| {
            Error::InvalidInput(format!(
                "没有第 {idx} 条字幕：只有 {} 条",
                resolved.media.subtitles.len()
            ))
        })?;
        specs.push(crate::WebSubtitleSpec {
            language: track.language.clone(),
            name: track.name.clone(),
            auto: track.auto,
        });
    }
    Ok(specs)
}

fn web_embed_supported(container: crate::web::Container, ext: &str) -> bool {
    match container {
        crate::web::Container::Mp4 | crate::web::Container::Matroska => true,
        crate::web::Container::Original => matches!(
            ext.to_ascii_lowercase().as_str(),
            "mp4" | "m4v" | "mov" | "mkv"
        ),
    }
}

/// `⌘K` 粘贴单条链接经纯内存探测（零写库）得到的视频/媒体选轨预览上下文。
#[derive(Debug, Clone, PartialEq)]
pub struct PasteVideoPreview {
    /// 原始粘贴的 HTTP(S) 网址。
    pub url: Url,
    /// 实际拉取媒体的地址（若经过插件 `Redirect` 可能与 `url` 不同）。
    pub media_url: Url,
    /// 探测时合并得到的请求头（仅驻留内存，入队前绝不落盘）。
    pub headers: Vec<(String, String)>,
    /// 媒体展示标题。
    pub title: String,
    /// 可选的 `https://` 封面缩略图地址（经宿主受控代理加载）。
    pub thumbnail: Option<String>,
    /// 上传者或来源名称。
    pub uploader: Option<String>,
    /// 认领并解析的插件编号（普通链接直连探测时为 `None`）。
    pub plugin_id: Option<String>,
    /// 插件解析验证通过的账号编号。
    pub account_id: Option<String>,
    /// 插件提供的期望校验值。
    pub expected_checksum: Option<String>,
    /// 与下载舞台完全同源的可选项（`Quality`、`WebQuality` 或 `Confirm(Hls | File)`）。
    pub offer: Offer,
}

/// `⌘K` 纯内存视频探测结论。
#[derive(Debug, Clone, PartialEq)]
pub enum PasteVideoProbe {
    /// 可直接在 `⌘K` 浮层中内嵌渲染统一视频选轨预览组件。
    Ready(Box<PasteVideoPreview>),
    /// 需转入下载舞台继续复杂流程（多条目合集、内置网页找流/登录、种子文件、未装推荐插件或直播）。
    NeedsStage,
}

impl Offer {
    /// 给出这些可选项时任务在等什么。
    pub fn ask(&self) -> Ask {
        match self {
            Offer::Quality(_) | Offer::WebQuality(_) => Ask::Quality,
            Offer::Files { .. } => Ask::Files,
            Offer::Confirm(_) => Ask::Confirm,
            Offer::Components(_) => Ask::Components,
            Offer::Streams(_) => Ask::Stream,
            Offer::Page(ask) => Ask::Page(*ask),
            Offer::Browsing(_) => Ask::Page(PageAsk::Play),
            Offer::Duplicate(_) => Ask::Duplicate,
            Offer::AccountRequired(_) => Ask::AccountRequired,
        }
    }
}

/// 用户对可选项的选择（[`crate::Handle::choose`]）。保存目录都须是绝对路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// HLS / DASH（[`Offer::Quality`] 与认出播放列表的 [`Offer::Confirm`]）：选轨（变体须是可选项里的或最高画质，不能按
    /// 下标）、输出种类、字幕输出方式、是否只要音频、可选点播裁切区间、直播录制选项与保存目录
    Hls {
        preference: Preference,
        output: OutputKind,
        subtitles: crate::SubtitleDelivery,
        audio_only: bool,
        clip: Option<crate::ClipRange>,
        live_options: crate::LiveRecordOptions,
        folder: PathBuf,
    },
    /// HTTP-FLV 直播流确认（认出 FLV 直播的 [`Offer::Confirm`]）：输出容器、可选最大录制时长与保存目录
    FlvLive {
        container: crate::FlvLiveContainer,
        max_duration_secs: Option<u64>,
        folder: PathBuf,
    },
    /// 网页视频（[`Offer::WebQuality`]）：画质在可选项里的下标、可选封装容器覆盖、选中的字幕下标、字幕交付方式与保存目录
    Web {
        choice: usize,
        container: Option<crate::web::Container>,
        subtitles: Vec<usize>,
        subtitle_delivery: crate::SubtitleDelivery,
        folder: PathBuf,
    },
    /// 浏览器配对音视频流（认出配对流的 [`Offer::Confirm`]）：输出容器（MP4 或 MKV）与保存目录
    Paired {
        container: crate::web::Container,
        folder: PathBuf,
    },
    /// 种子（[`Offer::Files`] 与认出种子的 [`Offer::Confirm`]）：要下的文件（[`crate::TorrentFile::index`]，至少一个）
    /// 与保存目录，由本机 BT 下
    Files { wanted: Vec<i32>, folder: PathBuf },
    /// 单个文件（认出文件的 [`Offer::Confirm`]）：保存目录
    File { folder: PathBuf },
    /// 网页里找到的流（[`Offer::Streams`]）：采用探测成功的第几条，接着按流的类型和设置决定是否等待选择
    Stream(usize),
    /// 只保存所选文件，或合并指定的独立音轨。None 明确表示不附加音轨。
    Tracks {
        index: usize,
        audio: Option<usize>,
        folder: Option<PathBuf>,
        name: Option<String>,
    },
    /// 查找支持来源页的插件。安装与授权各自单独确认。
    FindPlugin,
    /// 放弃补充来源，返回已有候选。
    BackToStreams,
    /// 打开网页、由用户在里面找（[`Offer::Streams`]）：要的不在找到的流里，或要先登录、换一集、点播放
    OpenPage,
    /// 在内置网页找到可用视频后关闭网页，将结果追加到原候选列表。
    Found,
    /// 安装或重装插件并接着解析（[`Offer::Components`]）。插件是各任务共用的：之后暂停或放弃这个任务不停掉安装
    Install,
    /// 不安装插件（[`Offer::Components`]）：不交给插件，自己取这个地址，是网页的到内置网页里找流
    SkipInstall,
    /// 在登录用的网页里登录好了（[`Offer::Page`] 的 [`PageAsk::Login`]）：开着网页的那一轮读出网页引擎里发往任务
    /// 网址的 Cookie、并进任务的请求头（同名的换成新的），关掉网页，接着解析（定下的任务为继续）
    LoggedIn,
    /// 不登录了（同上）：关掉网页，任务以要登录失败（定下的任务照旧是失败）
    SkipLogin,
    /// 换掉任务的请求头并从头准备；对哪种可选项都可以，来源是磁力链接或种子文件的任务没有请求头
    Headers(Vec<(String, String)>),
    /// 重名询问的决定（[`Offer::Duplicate`]）
    Duplicate(DuplicateChoice),
}

/// 未定稿任务在准备期绑定的启动约束（仅存内存，随定稿或放弃清理），防止暂停/失败后 `resume` 退回 [`Entry::Fresh`]。
#[derive(Debug, Clone)]
pub(super) enum PendingEntryMode {
    Unclaimed,
    PreferredPlugin(String),
    ContractResolved {
        source_plugin: Option<String>,
        allow_same_plugin_resolve: bool,
    },
}

impl PendingEntryMode {
    pub(super) fn into_entry(self) -> Entry {
        match self {
            Self::Unclaimed => Entry::Unclaimed,
            Self::PreferredPlugin(pid) => Entry::PreferredPlugin(pid),
            Self::ContractResolved {
                source_plugin,
                allow_same_plugin_resolve,
            } => Entry::ContractResolved {
                source_plugin,
                allow_same_plugin_resolve,
            },
        }
    }
}

/// 一轮准备从哪里走起。
pub(super) enum Entry {
    /// 从头：认地址（磁力链接、种子文件为取种子信息）
    Fresh,
    Browser(Vec<BrowserVideo>),
    FindPlugin,
    Authorized(String),
    /// 粘贴浮层在多插件重叠认领中由用户显式选定的候选插件
    PreferredPlugin(String),
    /// 位置与契约下载项入队：已完成契约解析（或带私有头），仅允许在不含外部 HTTP 敏感头且运行时唯一胜出者仍为同一 `source_plugin` 时回交该插件，绝不跨插件转发 Cookie 或 `account_id`
    ContractResolved {
        source_plugin: Option<String>,
        allow_same_plugin_resolve: bool,
    },
    Headers,
    Return(Box<Asked>),
    /// 先装或重装这个插件，再从头
    Install(Box<PluginOffer>),
    /// 不装插件：不查认领，从自己取这个地址走起
    Unclaimed,
    /// 采用网页里找到的流，按类型进入确认或下载
    Stream(Box<Adopted>),
    /// 打开网页、由用户在里面找
    Page,
    /// 用户在自己打开的网页里找好了：找到的各条流（[`Asked::streams`]）
    Found(Box<Asked>),
    /// 都定了：照它取名、定下并开始
    Settle(Box<Draft>),
}

/// 停下等用户时记在内存里的：给用户的可选项，与照选择定下任务时要用、不给用户看的来历。
#[derive(Clone)]
pub(super) struct Asked {
    pub offer: Offer,
    /// 可选项里的 HLS 或文件不是照任务自己的地址与请求头取的（网页里找到的流、带着网页引擎的 Cookie 重新取的地址）
    /// 时：取它的地址与请求头
    origin: Option<Origin>,
    /// [`Offer::Streams`]、[`Offer::Browsing`] 各条流的来历，与可选项一一对应；没探测成的为 None
    streams: Vec<Option<Origin>>,
    /// 与候选一一对应，区分不同页面上的同一嵌入播放器。
    frames: Vec<StreamFrame>,
    /// 登录用的网页开着（[`PageAsk::Login`]）时：用户的回答经它交给开着网页的那一轮
    pub login: Option<mpsc::UnboundedSender<LoginAnswer>>,
    /// [`Offer::Duplicate`] 时保留已准备好的草稿，用户决定后直接按该草稿定下
    pending_draft: Option<Box<Draft>>,
    /// [`Offer::AccountRequired`] 时随状态落盘持久化的等待插件与目标条件
    pub account_wait: Option<AccountWait>,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct StreamFrame {
    top: Option<Url>,
    frame: Option<Url>,
}

/// 用户对登录用的网页的回答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoginAnswer {
    /// 登录好了
    Done,
    /// 不登录了
    GaveUp,
}

/// 一个 HLS 或文件是从哪取的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    pub url: Url,
    /// 探测时带的请求头，下载照它带
    pub headers: Vec<(String, String)>,
    /// 所在网页的标题，任务照它取名；None 时由地址得出
    pub title: Option<String>,
    /// 主清单探测时的画质取向与上限。用户在选片期间可以修改设置。
    pub quality: Option<(crate::web::Preference, Option<std::num::NonZeroU32>)>,
}

/// 网页里找到、要用的一条流：探测结果与来历。
pub(super) struct Adopted {
    index: usize,
    pair: Option<(usize, Draft)>,
    pub media: StreamMedia,
    pub origin: Origin,
    folder: Option<PathBuf>,
    name: Option<String>,
}

impl Asked {
    /// 照任务自己的地址与请求头给出的可选项。
    pub fn plain(offer: Offer) -> Asked {
        Asked {
            offer,
            origin: None,
            streams: Vec::new(),
            frames: Vec::new(),
            login: None,
            pending_draft: None,
            account_wait: None,
        }
    }

    /// 停在插件账号登录等待态的可选项与等待目标。
    pub fn account_required(offer: Offer, wait: AccountWait) -> Asked {
        Asked {
            account_wait: Some(wait),
            ..Asked::plain(offer)
        }
    }

    /// 登录用的网页开着：用户的回答经 `answers` 交给开着它的那一轮。
    pub fn login(answers: mpsc::UnboundedSender<LoginAnswer>) -> Asked {
        Asked {
            login: Some(answers),
            ..Asked::plain(Offer::Page(PageAsk::Login))
        }
    }

    /// 同 [`Asked::streams`]，用户还在自己打开的网页里找。
    pub fn browsing(found: Vec<Found>, title: Option<&str>, settings: &Settings) -> Asked {
        let mut asked = Asked::streams(found, title, settings);
        if let Offer::Streams(options) = asked.offer {
            asked.offer = Offer::Browsing(options);
        }
        asked
    }

    /// 网页里找到的几条流 `found`，所在网页的标题为 `title`。
    pub fn streams(found: Vec<Found>, title: Option<&str>, settings: &Settings) -> Asked {
        let mut frames = Vec::with_capacity(found.len());
        let mut options = Vec::with_capacity(found.len());
        let mut streams = Vec::with_capacity(found.len());
        let pairs: Vec<_> = found.iter().map(|item| item.paired_audio(&found)).collect();
        for (found, paired_audio) in found.into_iter().zip(pairs) {
            let (probed, origin) = match found.check {
                Check::Ready { media, headers, .. } => (
                    Ok(media),
                    Some(Origin {
                        url: found.url.clone(),
                        headers,
                        title: title.map(str::to_owned),
                        quality: Some((settings.web_preference, settings.max_height)),
                    }),
                ),
                Check::Failed { reason, .. } => (Err(reason), None),
                Check::Waiting | Check::Running => (Err("还没轮到探测它".to_owned()), None),
            };
            // 播放器当前的分辨率只对应正在播放的一档，不能作为主播放列表的名称。
            let label = found.label.filter(|text| {
                !matches!(&probed, Ok(StreamMedia::Hls(probe)) if probe.master.is_some())
                    || !text
                        .strip_suffix(['p', 'P'])
                        .is_some_and(|height| height.parse::<u32>().is_ok())
            });
            frames.push(StreamFrame {
                top: found.top,
                frame: found.frame,
            });
            options.push(StreamOption {
                source: StreamSource::Page,
                previous: false,
                paired_audio,
                url: found.url,
                label,
                probed,
            });
            streams.push(origin);
        }
        Asked {
            offer: Offer::Streams(options),
            origin: None,
            streams,
            frames,
            login: None,
            pending_draft: None,
            account_wait: None,
        }
    }
}

/// 一轮准备往下走到的结论。
pub(super) enum Next {
    Ask(Box<Asked>),
    Settle(Box<Draft>),
    /// 插件解析返回非空 `Entries` 列表：原子移除原占位单任务并转化为预览态批次。
    ExpandToBatch(Box<crate::BatchDraft>),
}

impl Next {
    pub(super) fn ask(asked: Asked) -> Next {
        Next::Ask(Box::new(asked))
    }
}

/// 一轮准备没走到结论。
pub(super) enum Stop {
    /// 被取消：暂停、放弃、关闭，或被另一轮顶掉
    Cancelled,
    Failed(Failure),
    /// 任务正停在网页上等用户，而网页没了（宿主关掉了它）：状态照旧是等用户，可选项作废，与重开应用后一样要继续、
    /// 重新准备
    Lapsed,
}

impl Stop {
    pub(super) fn failed(kind: FailureKind, message: impl Into<String>) -> Stop {
        Stop::Failed(Failure {
            kind,
            message: message.into(),
            detail: None,
        })
    }

    /// 服务自己的错误 `error`（读写存储、取名、建会话等）对应的失败。
    pub(super) fn of(error: &Error) -> Stop {
        let kind = match error {
            Error::Core(error) => return Stop::Failed(Failure::of(error)),
            // 种子已在别的任务里：再试也一样
            Error::Intake(_)
            | Error::InvalidInput(_)
            | Error::RelativeFolder(_)
            | Error::Repository(_)
            | Error::WebPages(_)
            | Error::Corrupt(_)
            | Error::TorrentTaken(_) => FailureKind::Unrecoverable,
            Error::Io { .. } | Error::TimedOut { .. } => FailureKind::Disk,
            Error::PathTaken(_) => FailureKind::OutputTaken,
            Error::NotLoggedIn => FailureKind::CloudLogin,
            Error::PluginUnavailable
            | Error::PluginNotFound(_)
            | Error::PluginBusy(_)
            | Error::PluginIndex(_)
            | Error::Permissions { .. }
            | Error::Install(_)
            | Error::SitePlugin(_) => FailureKind::Plugin,
            _ => FailureKind::Other,
        };
        Stop::failed(kind, error.to_string())
    }
}

/// 一轮准备：它在运行表里的登记与取消的信号。
pub(super) struct Flow {
    pub id: TaskId,
    pub cancel: CancellationToken,
    pub guard: RunningGuard,
}

/// 地址回的是网页而没有解析器认得它时的失败。
fn not_media() -> Failure {
    Failure::with_detail(
        FailureKind::Malformed,
        crate::FailureDetail::ExpectedMediaGotPage,
    )
}

/// 经设置里的代理 `proxy` 取 `url` 时是不是直连：跟随系统的照此刻的系统代理设置。只用来写连接失败的说明；系统
/// 代理读不出时取地址已先报读不出，到不了连接失败，这里按直连算。
fn direct(proxy: &Proxy, url: &Url) -> bool {
    match proxy {
        Proxy::Direct => true,
        Proxy::Url(_) => false,
        Proxy::System => hs_m3u8_core::system_proxy()
            .ok()
            .flatten()
            .is_none_or(|system| system.proxy_for(url).is_none()),
    }
}

/// 认出的文件 `info` 可能是种子文件：类型为 `application/x-bittorrent` 或文件名以 `.torrent` 结尾，且给出的长度不
/// 超过 [`TORRENT_LIMIT`]（没给长度的取回时再限）。
fn maybe_torrent(info: &FileInfo) -> bool {
    let typed = info.content_type.as_deref().is_some_and(|kind| {
        kind.split(';')
            .next()
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/x-bittorrent"))
    });
    let named = naming::file_name(&info.url, info.file_name.as_deref())
        .to_ascii_lowercase()
        .ends_with(".torrent");
    (typed || named) && info.length.is_none_or(|length| length <= TORRENT_LIMIT)
}

/// 经引擎探测可用的直播流候选。
pub(super) struct ProbedLiveStream {
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub probe: Probe,
}

/// 探测直播候选列表全部失败时的归因。
pub(super) enum LiveProbeError {
    /// 本次探测被取消
    Cancelled,
    /// 没有候选能通过探测，首因来自引擎网络或清单错误
    Core(CoreError),
    /// 候选请求头不合法（归因插件故障）
    InvalidHeaders(String),
    /// 所有探测成功的候选均为非直播清单（如直播已结束的静态垫片或回放）
    NotLive,
    /// 候选列表为空
    Empty,
}

/// 格式能否直接交由宿主核心（`hs-m3u8-core`）录制直播：无插件回调与附加查询参数的 HTTP(S) HLS 或自动下载 DASH 清单，且可能包含视频。
fn is_engine_live_format(format: &Format) -> bool {
    let url_ok = Url::parse(&format.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    if !url_ok
        || !format.hooks.is_empty()
        || format.segment_query.is_some()
        || format.key_query.is_some()
        || !format.video.maybe()
    {
        return false;
    }
    match format.protocol {
        Protocol::Hls => route(format) == Route::Own,
        Protocol::Dash => format.download == solen_plugin::DownloadBy::Auto,
        Protocol::Http | Protocol::Other(_) => false,
    }
}

fn live_short_side(format: &Format) -> Option<u32> {
    match (format.width, format.height) {
        (Some(w), Some(h)) => Some(w.min(h)),
        (_, h) => h,
    }
}

/// 比较两个直播格式在目标画质上限 `max_height` 下的优先级（值更大者优先）。
fn compare_live_format(
    a: &Format,
    b: &Format,
    max_height: Option<NonZeroU32>,
) -> std::cmp::Ordering {
    let rank_height = |f: &Format| -> (u8, u32, u32) {
        let side = live_short_side(f);
        match (max_height.map(NonZeroU32::get), side) {
            // 有上限且不超过上限：短边越大越优先
            (Some(limit), Some(s)) if s <= limit => (3, s, 0),
            // 有上限但全部超上限：短边越接近上限（越小）越优先
            (Some(_), Some(s)) => (2, 0, u32::MAX - s),
            // 未设上限：短边越大越优先
            (None, Some(s)) => (3, s, 0),
            // 未标明分辨率：排在明确分辨率之后，按码率比较
            (_, None) => (1, 0, 0),
        }
    };
    let proto_rank = |f: &Format| -> u8 {
        match f.protocol {
            Protocol::Hls => 2,
            Protocol::Dash => 1,
            _ => 0,
        }
    };
    rank_height(a)
        .cmp(&rank_height(b))
        .then_with(|| {
            a.bitrate
                .unwrap_or(0.0)
                .total_cmp(&b.bitrate.unwrap_or(0.0))
        })
        .then_with(|| proto_rank(a).cmp(&proto_rank(b)))
}

/// 按画质偏好与可用性排序并按 URL 去重后的直播清单候选列表（HLS 与宿主原生支持的 DASH）。
pub(super) fn live_candidates(formats: &[Format], max_height: Option<NonZeroU32>) -> Vec<&Format> {
    let mut ranked: Vec<&Format> = formats
        .iter()
        .filter(|format| is_engine_live_format(format))
        .collect();
    ranked.sort_by(|a, b| compare_live_format(b, a, max_height));
    let mut seen = BTreeSet::new();
    ranked.retain(|format| seen.insert(format.url.as_str()));
    ranked
}

/// 按画质偏好与可用性排序并按 URL 去重后的 HTTP-FLV 直播候选列表。
pub(super) fn flv_live_candidates(
    formats: &[Format],
    max_height: Option<NonZeroU32>,
) -> Vec<&Format> {
    let mut ranked: Vec<&Format> = formats
        .iter()
        .filter(|format| crate::flv_live::is_plugin_flv_live_format(format))
        .collect();
    ranked.sort_by(|a, b| compare_live_format(b, a, max_height));
    let mut seen = BTreeSet::new();
    ranked.retain(|format| seen.insert(format.url.as_str()));
    ranked
}

/// 种子文件取文件主名，其余由地址得出。磁力链接在校验时取显示名或信息哈希。
pub(super) fn pending_title(url: &Url) -> String {
    match url.scheme() {
        "file" => url
            .to_file_path()
            .ok()
            .and_then(|path| {
                path.file_stem()
                    .map(|stem| naming::clean_title(&stem.to_string_lossy()))
            })
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| "torrent".to_owned()),
        _ => naming::task_title(url, None),
    }
}

/// 没让用户选轨时 HLS / DASH 的选轨：多变体时锁定探测按偏好选出的变体及其默认独立音轨（按身份）；
/// 单变体或媒体播放列表时用 `VariantChoice::Best`，避免单变体直播主清单的实时码率（BANDWIDTH）小幅波动导致重连报变体缺失。
pub(super) fn default_preference(probe: &Probe) -> Preference {
    let Some(master) = &probe.master else {
        return Preference::default();
    };
    let audio = match master.selected.audio.as_slice() {
        [] => Renditions::Default,
        [audio] => Renditions::These(vec![audio.choice()]),
        _ => unreachable!("来源默认最多选中一条独立音轨"),
    };
    let variant = if master.variants.len() <= 1 {
        VariantChoice::Best
    } else {
        master.selected.variant.choice()
    };
    Preference {
        variant,
        audio,
        ..Preference::default()
    }
}

/// 只接受本次探测提供的画质、所属多音轨（含 `alternate` 与 TS 内声明式多音轨）与多条受支持字幕轨。未指定画质时按探测的默认画质核对音频组与字幕组。
pub(super) fn offered(probe: &Probe, preference: &Preference) -> bool {
    let variant = if preference.variant == VariantChoice::Best {
        probe.master.as_ref().map(|master| &master.selected.variant)
    } else {
        let Some(variant) = probe
            .master
            .iter()
            .flat_map(|master| &master.variants)
            .find(|variant| variant.choice() == preference.variant)
        else {
            return false;
        };
        Some(variant)
    };
    let audio_ok = match &preference.audio {
        Renditions::Default | Renditions::None | Renditions::All | Renditions::Muxed(_) => true,
        Renditions::Languages(langs) | Renditions::FirstLanguage(langs) => {
            !langs.is_empty() && !langs.iter().any(|l| l.contains(['\n', '\r']))
        }
        Renditions::These(choices) => {
            if choices.is_empty() {
                return false;
            }
            let Some(group) = variant.and_then(|v| v.audio_group.as_ref()) else {
                // 混合音轨没有可核对的语言或轨道标识。
                return false;
            };
            let mut matched_indices = Vec::with_capacity(choices.len());
            choices.iter().all(|choice| {
                let found = probe
                    .master
                    .iter()
                    .flat_map(|master| &master.audio)
                    .find(|audio| {
                        &audio.group == group
                            && match choice {
                                RenditionChoice::Language(language) => {
                                    !audio.alternate
                                        && audio.language.as_ref().is_some_and(|found| {
                                            found.eq_ignore_ascii_case(language)
                                        })
                                }
                                _ => audio.choice() == *choice,
                            }
                    });
                let Some(found) = found else {
                    return false;
                };
                if matched_indices.contains(&found.index) {
                    return false;
                }
                matched_indices.push(found.index);
                true
            })
        }
    };
    if !audio_ok {
        return false;
    }
    match &preference.subtitles {
        Renditions::None | Renditions::Default | Renditions::All => true,
        Renditions::Muxed(_) => false,
        Renditions::Languages(langs) | Renditions::FirstLanguage(langs) => {
            !langs.is_empty() && !langs.iter().any(|l| l.contains(['\n', '\r']))
        }
        Renditions::These(choices) => {
            if choices.is_empty() {
                return false;
            }
            let Some(group) = variant.and_then(|v| v.subtitle_group.as_ref()) else {
                return false;
            };
            let mut matched_indices = Vec::with_capacity(choices.len());
            choices.iter().all(|choice| {
                let found = probe
                    .master
                    .iter()
                    .flat_map(|master| &master.subtitles)
                    .find(|sub| {
                        &sub.group == group
                            && matches!(sub.support, hs_m3u8_core::SubtitleSupport::Supported)
                            && match choice {
                                RenditionChoice::Language(language) => sub
                                    .language
                                    .as_ref()
                                    .is_some_and(|found| found.eq_ignore_ascii_case(language)),
                                _ => sub.choice() == *choice,
                            }
                    });
                let Some(found) = found else {
                    return false;
                };
                if matched_indices.contains(&found.index) {
                    return false;
                }
                matched_indices.push(found.index);
                true
            })
        }
    }
}

fn absolute(folder: &Path) -> Result<(), Error> {
    if folder.is_absolute() {
        Ok(())
    } else {
        Err(Error::RelativeFolder(folder.to_owned()))
    }
}

/// 从来源网页（如网页找流、插件重定向）保留可打开的来源页地址。
fn source_page_of(task: &Task, origin: Option<&Origin>) -> Option<Url> {
    if let Some(page) = &task.spec.source_page {
        return Some(page.clone());
    }
    if let Some(origin) = origin
        && origin.url != task.spec.url
        && matches!(task.spec.url.scheme(), "http" | "https")
    {
        return Some(task.spec.url.clone());
    }
    None
}

/// 按设置「按类型分目录」决定自动定下时的实际目录。
fn categorized(
    task: &Task,
    fallback: PathBuf,
    settings: &Settings,
    cat: crate::Category,
) -> PathBuf {
    let auto = task.spec.pending().is_some_and(|p| p.auto_categorize);
    settings.resolve_folder(&fallback, auto, cat)
}

struct HlsDraftMode {
    output: OutputKind,
    subtitles: crate::SubtitleDelivery,
    audio_only: bool,
    clip: Option<crate::ClipRange>,
    live_options: crate::LiveRecordOptions,
}

/// 去除建议文件名末尾已有的常见容器/播放列表扩展名，避免拼装 HLS 输出路径时产生双扩展名（如 `.mp4.mp4`）。
fn strip_hls_suggested_ext(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    for ext in [".mp4", ".mkv", ".m4a", ".mka", ".m3u8", ".mpd", ".ts"] {
        if lower.ends_with(ext) && trimmed.len() > ext.len() {
            return trimmed[..trimmed.len() - ext.len()].trim_end().to_owned();
        }
    }
    trimmed.to_owned()
}

/// 把还没定下的任务 `task` 定下为 HLS 任务的草稿：地址、请求头照 `origin`（网页里找到的流；任务照网页的标题取名），
/// 没有时照任务自己的；若任务附带 `suggested_title`（如影视/位置静默入队的作品分集标题）则在无网页标题时沿用。
fn hls_draft(
    task: &Task,
    probe: &Probe,
    preference: Preference,
    mode: HlsDraftMode,
    folder: PathBuf,
    origin: Option<&Origin>,
    suggested_title: Option<&str>,
) -> Draft {
    Draft {
        url: origin.map_or_else(|| task.spec.url.clone(), |origin| origin.url.clone()),
        headers: origin.map_or_else(
            || task.spec.headers.clone(),
            |origin| origin.headers.clone(),
        ),
        folder,
        source_page: source_page_of(task, origin),
        source_browser: task.spec.source_browser,
        overwrite: false,
        auto_number: false,
        ask_duplicate: false,
        custom_name: None,
        plugin_account: None,
        kind: DraftKind::Hls {
            title: origin
                .and_then(|origin| origin.title.clone())
                .or_else(|| suggested_title.map(strip_hls_suggested_ext)),
            preference,
            output: mode.output,
            subtitles: mode.subtitles,
            live: probe.live,
            audio_only: mode.audio_only,
            clip: mode.clip,
            live_options: if probe.live {
                mode.live_options
            } else {
                crate::LiveRecordOptions::default()
            },
        },
    }
}

/// 把还没定下的任务 `task` 定下为 HTTP-FLV 直播录制草稿。
fn flv_live_draft(
    task: &Task,
    probe: &crate::flv_live::FlvProbeInfo,
    container: crate::FlvLiveContainer,
    max_duration_secs: Option<u64>,
    folder: PathBuf,
    origin: Option<&Origin>,
) -> Draft {
    let title = origin
        .and_then(|o| o.title.clone())
        .or_else(|| probe.title.clone());
    Draft {
        url: origin.map_or_else(|| task.spec.url.clone(), |origin| origin.url.clone()),
        headers: origin.map_or_else(
            || task.spec.headers.clone(),
            |origin| origin.headers.clone(),
        ),
        folder,
        source_page: source_page_of(task, origin),
        source_browser: task.spec.source_browser,
        overwrite: false,
        auto_number: false,
        ask_duplicate: false,
        custom_name: None,
        plugin_account: None,
        kind: DraftKind::FlvLive {
            title,
            container,
            max_duration_secs,
        },
    }
}

/// 同一音轨的低码率备选不算独立选项。只看当前画质引用的音频组。
fn multiple_audio(probe: &Probe) -> bool {
    probe.master.as_ref().is_some_and(|master| {
        let group = master.selected.variant.audio_group.as_ref();
        master
            .audio
            .iter()
            .filter(|track| track.separate && !track.alternate && Some(&track.group) == group)
            .nth(1)
            .is_some()
    })
}

/// 当前画质引用的字幕组里是否有可选字幕轨。
fn has_subtitles(probe: &Probe) -> bool {
    probe.master.as_ref().is_some_and(|master| {
        let group = master.selected.variant.subtitle_group.as_ref();
        group.is_some()
            && master
                .subtitles
                .iter()
                .any(|track| Some(&track.group) == group)
    })
}

/// 批次按统一规则开始。单任务的画质上限只决定推荐画质，不代替开始前确认或音轨选择。
fn hls_next_with_rule(
    task: &Task,
    probe: Box<Probe>,
    origin: Option<Origin>,
    folder: PathBuf,
    settings: &Settings,
    batch_rule: Option<&crate::BatchTaskRule>,
    suggested_title: Option<&str>,
) -> Next {
    if let Some(rule) = batch_rule {
        let preference = default_preference(&probe);
        let cat = if rule.audio_only {
            crate::Category::Audio
        } else {
            crate::Category::Video
        };
        let folder = categorized(task, folder, settings, cat);
        return Next::Settle(Box::new(hls_draft(
            task,
            &probe,
            preference,
            HlsDraftMode {
                output: OutputKind::Mp4,
                subtitles: crate::SubtitleDelivery::default(),
                audio_only: rule.audio_only,
                clip: None,
                live_options: crate::LiveRecordOptions::default(),
            },
            folder,
            origin.as_ref(),
            suggested_title,
        )));
    }
    let req_check = if probe.live {
        RequiredTracksCheck::default()
    } else {
        resolve_required_hls_tracks(
            &probe,
            None,
            &settings.required_audio_languages,
            &settings.required_subtitle_languages,
        )
    };
    if req_check.has_missing() {
        let offer = if probe.master.is_some() {
            Offer::Quality(probe)
        } else {
            Offer::Confirm(Recognized::Hls(probe))
        };
        return Next::ask(Asked {
            origin,
            ..Asked::plain(offer)
        });
    }
    let choose_quality = probe.master.as_ref().is_some_and(|master| {
        let auto_select = !settings.confirm_before_start
            && settings.max_height.is_some()
            && master.variants.iter().any(|v| v.resolution.is_some());
        master.variants.len() >= 2 && !auto_select
    });
    let need_manual_audio =
        multiple_audio(&probe) && (probe.live || settings.required_audio_languages.is_empty());
    let need_manual_subs =
        has_subtitles(&probe) && (probe.live || settings.required_subtitle_languages.is_empty());
    let offer = if choose_quality || need_manual_audio || need_manual_subs {
        Offer::Quality(probe)
    } else if settings.confirm_before_start {
        Offer::Confirm(Recognized::Hls(probe))
    } else {
        let preference = if !probe.live
            && (!req_check.matched_audio_indices.is_empty()
                || !req_check.matched_subtitle_indices.is_empty())
        {
            let audios = (!req_check.matched_audio_indices.is_empty())
                .then_some(req_check.matched_audio_indices.as_slice());
            let subs = (!req_check.matched_subtitle_indices.is_empty())
                .then_some(req_check.matched_subtitle_indices.as_slice());
            crate::preference::track_preference_multi(&probe, None, audios, subs)
                .unwrap_or_else(|_| default_preference(&probe))
        } else {
            default_preference(&probe)
        };
        let folder = categorized(task, folder, settings, crate::Category::Video);
        return Next::Settle(Box::new(hls_draft(
            task,
            &probe,
            preference,
            HlsDraftMode {
                output: OutputKind::Mp4,
                subtitles: crate::SubtitleDelivery::default(),
                audio_only: false,
                clip: None,
                live_options: crate::LiveRecordOptions::default(),
            },
            folder,
            origin.as_ref(),
            suggested_title,
        )));
    };
    Next::ask(Asked {
        origin,
        ..Asked::plain(offer)
    })
}

/// 文件任务的文件名：来自网页找流且有网页标题时以网页标题为主名并补齐视频扩展名；否则优先取服务器给的、浏览器建议名或最终地址里的。
fn resolved_file_name(info: &FileInfo, origin: Option<&Origin>, suggested: Option<&str>) -> String {
    if let Some(name) = origin
        .and_then(|o| o.title.as_deref())
        .map(naming::clean_title)
        .filter(|title| !title.is_empty())
        .and_then(|title| {
            naming::titled_file_name(
                &title,
                &info.url,
                info.file_name.as_deref(),
                info.content_type.as_deref(),
            )
        })
    {
        return name;
    }
    let preferred = info
        .file_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| suggested.filter(|s| !s.trim().is_empty()));
    naming::file_name(&info.url, preferred)
}

/// 把还没定下的任务 `task` 定下为文件任务的草稿：地址与请求头照 `origin`（网页里找到的流、插件重定向到的地址，
/// 或带着网页引擎 Cookie 取到的地址），没有时照任务自己的；文件名见 [`resolved_file_name`]。
fn file_draft(
    task: &Task,
    info: &FileInfo,
    folder: PathBuf,
    origin: Option<&Origin>,
    suggested: Option<&str>,
) -> Draft {
    Draft {
        url: origin.map_or_else(|| task.spec.url.clone(), |origin| origin.url.clone()),
        headers: origin.map_or_else(
            || task.spec.headers.clone(),
            |origin| origin.headers.clone(),
        ),
        folder,
        source_page: source_page_of(task, origin),
        source_browser: task.spec.source_browser,
        overwrite: false,
        auto_number: false,
        ask_duplicate: false,
        custom_name: None,
        plugin_account: None,
        kind: DraftKind::File {
            name: Some(resolved_file_name(info, origin, suggested)),
            expected: Expected::from(info),
            chunk_size: None,
        },
    }
}

/// 把还没定下的任务 `task` 定下为网页视频任务的草稿，画质为 `resolved` 里的第 `choice` 个（调用方已核对有）：地址用
/// 插件整理过的网页地址（短链接换成视频页：Cookie 按它的域名带，重新解析也不依赖短链接还在），请求头只带 Cookie。
fn web_draft(task: &Task, resolved: &Resolved, choice: usize, folder: PathBuf) -> Draft {
    let option = &resolved.choices[choice];
    let url = resolved
        .media
        .page_url
        .as_deref()
        .and_then(|page| hs_m3u8_core::Url::parse(page).ok())
        .filter(|page| matches!(page.scheme(), "http" | "https"))
        .unwrap_or_else(|| task.spec.url.clone());
    let source_page = task.spec.source_page.clone().or_else(|| Some(url.clone()));
    Draft {
        url,
        headers: task
            .spec
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .cloned()
            .collect(),
        folder,
        source_page,
        source_browser: task.spec.source_browser,
        overwrite: false,
        auto_number: false,
        ask_duplicate: false,
        custom_name: None,
        plugin_account: resolved.account_id.clone(),
        kind: DraftKind::Web(Box::new(WebDraft {
            plugin: resolved.plugin.clone(),
            title: resolved.media.title.clone(),
            extractor: resolved.media.source.clone(),
            video_id: resolved.media.id.clone(),
            video: option.video.clone(),
            audio: option.audio.clone(),
            container: option.container,
            ext: option.ext.clone(),
            subtitles: Vec::new(),
            subtitle_delivery: crate::SubtitleDelivery::Embed,
        })),
    }
}

fn apply_web_subtitles(
    draft: &mut Draft,
    subtitles: Vec<crate::WebSubtitleSpec>,
    delivery: crate::SubtitleDelivery,
    fallback_sidecar_if_unsupported: bool,
) -> Result<(), Error> {
    if subtitles.is_empty() {
        return Ok(());
    }
    if let DraftKind::Web(web) = &mut draft.kind {
        let wants_embed = matches!(
            delivery,
            crate::SubtitleDelivery::Embed | crate::SubtitleDelivery::Both
        );
        let mut effective_delivery = delivery;
        if wants_embed && !web_embed_supported(web.container, &web.ext) {
            if fallback_sidecar_if_unsupported {
                effective_delivery = crate::SubtitleDelivery::SidecarSrt;
            } else {
                return Err(Error::InvalidInput(
                    "当前原格式容器不支持内封软字幕，请改选 MP4 / MKV 或外挂 .srt".to_owned(),
                ));
            }
        }
        web.subtitles = subtitles;
        web.subtitle_delivery = effective_delivery;
    }
    Ok(())
}

/// 把还没定下的任务 `task` 定下为 BT 任务的草稿：下种子（续传数据 `resume`）里的 `wanted`。
fn torrent_draft(task: &Task, resume: Vec<u8>, wanted: Vec<i32>, folder: PathBuf) -> Draft {
    Draft {
        url: task.spec.url.clone(),
        headers: Vec::new(),
        folder,
        source_page: task.spec.source_page.clone(),
        source_browser: task.spec.source_browser,
        overwrite: false,
        auto_number: false,
        ask_duplicate: false,
        custom_name: None,
        plugin_account: None,
        kind: DraftKind::Torrent { resume, wanted },
    }
}

/// 内部建任务时的来源与隐私元数据。
pub(super) struct ExplicitPostStart {
    url: Url,
    full_headers: Vec<(String, String)>,
    body: Vec<u8>,
    folder: PathBuf,
    created_at: i64,
    task_proxy: crate::TaskProxy,
    suggested_filename: Option<String>,
}

/// `⌘K` 纯内存视频探测异步句柄：丢弃时触发协作取消令牌，使常驻多路复用插件子进程收到 `cancel` 控制帧并释放并发槽位。
pub struct PasteProbeHandle {
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<Result<PasteVideoProbe, Error>>,
}

impl Drop for PasteProbeHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl std::future::Future for PasteProbeHandle {
    type Output = Result<Result<PasteVideoProbe, Error>, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.join).poll(cx)
    }
}

/// 准备任务时带的附加信息。
pub(super) struct AddMeta {
    pub expires_at: Option<std::time::SystemTime>,
    pub auto_categorize: bool,
    pub source_page: Option<Url>,
    pub source_browser: Option<crate::BrowserKind>,
    pub suggested_filename: Option<String>,
    pub incognito: bool,
    /// 预绑定的 `(owner_plugin_id, account_id)`，编译期确保所有预绑定调用方显式指明真实源插件
    pub plugin_account: Option<(String, String)>,
    pub expected_checksum: Option<String>,
    pub proxy: crate::TaskProxy,
    pub speed_limit: Option<std::num::NonZeroU64>,
    pub start_paused: bool,
    pub redownload_preset: Option<super::replace::RedownloadPreset>,
    pub postprocess: Option<crate::TaskPostprocessBinding>,
    pub scoped_cookies: Vec<solen_plugin::Cookie>,
}

fn apply_preset(draft: &mut Draft, preset: super::replace::RedownloadPreset) {
    match preset.duplicate {
        super::replace::RedownloadDuplicate::FollowSetting => {
            draft.auto_number = false;
            draft.overwrite = false;
            draft.ask_duplicate = false;
        }
        super::replace::RedownloadDuplicate::ForceAutoNumber => {
            draft.auto_number = true;
            draft.overwrite = false;
            draft.ask_duplicate = false;
        }
        super::replace::RedownloadDuplicate::ForceAsk => {
            draft.auto_number = false;
            draft.overwrite = false;
            draft.ask_duplicate = true;
        }
    }
    if let DraftKind::File { chunk_size, .. } = &mut draft.kind
        && let Some(size) = preset.chunk_size
    {
        *chunk_size = Some(size);
    }
    if draft.custom_name.is_none() {
        draft.custom_name = Some(preset.custom_name);
    }
    if let (
        Some((preset_out, preset_ao, preset_clip)),
        DraftKind::Hls {
            output,
            audio_only,
            live,
            clip,
            ..
        },
    ) = (preset.hls_mode, &mut draft.kind)
    {
        if preset_ao {
            *audio_only = true;
            *output = if preset_out == OutputKind::Matroska {
                OutputKind::Matroska
            } else {
                OutputKind::Mp4
            };
        } else if !*audio_only {
            *output = preset_out;
        }
        if !*live && clip.is_none() {
            *clip = preset_clip;
        }
    }
    if let (Some((_, want_container)), DraftKind::Web(web)) = (preset.web_mode, &mut draft.kind)
        && want_container == crate::web::Container::Matroska
        && web.container == crate::web::Container::Mp4
    {
        web.container = crate::web::Container::Matroska;
        web.ext = if web.video.is_none() {
            "mka".to_owned()
        } else {
            "mkv".to_owned()
        };
    }
}

impl Offer {
    fn torrent_info(&self) -> Option<&TorrentInfo> {
        match self {
            Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)) => Some(info),
            _ => None,
        }
    }
}

impl super::Handle {
    /// 预览确认后的输出路径。只读取任务与目录，不创建文件、不预留名称。
    /// 目标可能在网络盘上，界面应从后台线程调用。
    pub fn preview_output(
        &self,
        id: TaskId,
        answer: &Answer,
        name: Option<&str>,
    ) -> Result<OutputPreview, Error> {
        let (draft, base, torrent, taken) = {
            let mut store = lock(&self.shared.store);
            if self.shared.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.shared.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            let tx = store.transaction()?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            let offers = lock(&self.shared.offers);
            let asked = offers
                .get(&id)
                .ok_or_else(|| Error::InvalidInput(format!("{id}没有在等选择")))?;
            let draft = self
                .shared
                .output_draft(&tx, &task, asked, answer.clone(), name)?;
            let info = asked.offer.torrent_info();
            let rule = if task.batch_id.is_some() {
                crate::batch_store::task_rule(&tx, id)?
            } else {
                None
            };
            let base = output::draft_base(&draft, info, rule.as_ref())?;
            let torrent = match &draft.kind {
                DraftKind::Torrent { wanted, .. } => {
                    let info = info.expect("BT 草稿来自已解析的种子");
                    Some((
                        output::OutputEntries::torrent(info, wanted),
                        info.info_hash.clone(),
                    ))
                }
                _ => None,
            };
            (draft, base, torrent, store::taken_paths(&tx)?)
        };
        output::preview(&draft, &base, torrent, &taken)
    }

    /// 在 `⌘K` 粘贴浮层中对单条网址执行零写库纯内存探测（取消或关闭浮层释放句柄即触发协作取消，数据库零残留）。
    pub fn probe_paste_video(
        &self,
        raw_url: &str,
        preferred_plugin: Option<String>,
    ) -> PasteProbeHandle {
        let shared = self.shared.clone();
        let raw_url = raw_url.trim().to_owned();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let join = self.runtime().spawn(async move {
            shared
                .probe_paste_video(&raw_url, preferred_plugin, task_cancel)
                .await
        });
        PasteProbeHandle { cancel, join }
    }

    /// 预览 `⌘K` 纯内存选轨结果的输出路径与重名状态（复用与主下载舞台一致的草稿规则，零写库）。
    pub fn preview_probed_output(
        &self,
        preview: &PasteVideoPreview,
        answer: &Answer,
        name: Option<&str>,
    ) -> Result<OutputPreview, Error> {
        let (draft, base, taken) = {
            let mut store = lock(&self.shared.store);
            if self.shared.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let tx = store.transaction()?;
            let draft = self
                .shared
                .probed_video_draft(&tx, preview, answer.clone(), name)?;
            let base = output::draft_base(&draft, None, None)?;
            (draft, base, store::taken_paths(&tx)?)
        };
        output::preview(&draft, &base, None, &taken)
    }

    /// 将 `⌘K` 纯内存选轨结果按用户选定的 `Answer` 原子建任务并直接定稿入队（免二次网络探测）。
    pub fn enqueue_probed_video(
        &self,
        preview: PasteVideoPreview,
        answer: Answer,
        name: Option<String>,
        created_at: i64,
    ) -> tokio::task::JoinHandle<Result<Task, Error>> {
        let shared = self.shared.clone();
        self.runtime().spawn(async move {
            shared
                .enqueue_probed_video(preview, answer, name, created_at)
                .await
        })
    }
}

impl Shared {
    /// 按拆好的一条 `intake` 建还没定下的任务并开始准备（见 [`crate::Handle::add`]）；调用方须在运行时里。
    pub(super) async fn add(
        self: &Arc<Self>,
        intake: Intake,
        created_at: i64,
    ) -> Result<Task, Error> {
        self.add_with_categorize(intake, created_at, true, Default::default())
            .await
    }

    pub(super) async fn add_with_options(
        self: &Arc<Self>,
        intake: Intake,
        options: super::AddOptions,
        created_at: i64,
    ) -> Result<Task, Error> {
        let suggested_filename = options
            .suggested_filename
            .map(|name| naming::clean_file_name(&name))
            .filter(|name| !name.is_empty());
        self.add_internal(
            intake,
            created_at,
            AddMeta {
                expires_at: None,
                auto_categorize: false,
                source_page: None,
                source_browser: None,
                suggested_filename,
                incognito: false,
                proxy: options.proxy,
                speed_limit: options.speed_limit,
                start_paused: options.start_paused,
                plugin_account: None,
                expected_checksum: None,
                redownload_preset: None,
                postprocess: options.postprocess,
                scoped_cookies: Vec::new(),
            },
        )
        .await
    }

    pub(super) async fn add_with_categorize(
        self: &Arc<Self>,
        intake: Intake,
        created_at: i64,
        auto_categorize: bool,
        proxy: crate::TaskProxy,
    ) -> Result<Task, Error> {
        self.add_with_categorize_and_postprocess(intake, created_at, auto_categorize, proxy, None)
            .await
    }

    pub(super) async fn add_with_categorize_and_postprocess(
        self: &Arc<Self>,
        intake: Intake,
        created_at: i64,
        auto_categorize: bool,
        proxy: crate::TaskProxy,
        postprocess: Option<crate::TaskPostprocessBinding>,
    ) -> Result<Task, Error> {
        self.add_internal(
            intake,
            created_at,
            AddMeta {
                expires_at: None,
                auto_categorize,
                source_page: None,
                source_browser: None,
                suggested_filename: None,
                incognito: false,
                proxy,
                speed_limit: None,
                start_paused: false,
                plugin_account: None,
                expected_checksum: None,
                redownload_preset: None,
                postprocess,
                scoped_cookies: Vec::new(),
            },
        )
        .await
    }

    pub(super) async fn add_with_paste_choice(
        self: &Arc<Self>,
        intake: Intake,
        created_at: i64,
        auto_categorize: bool,
        preferred_plugin: Option<String>,
    ) -> Result<Task, Error> {
        let entry = match preferred_plugin {
            Some(plugin_id) => Entry::PreferredPlugin(plugin_id),
            None => Entry::Unclaimed,
        };
        self.add_starting(
            intake,
            created_at,
            AddMeta {
                expires_at: None,
                auto_categorize,
                source_page: None,
                source_browser: None,
                suggested_filename: None,
                incognito: false,
                proxy: Default::default(),
                speed_limit: None,
                start_paused: false,
                plugin_account: None,
                expected_checksum: None,
                redownload_preset: None,
                postprocess: None,
                scoped_cookies: Vec::new(),
            },
            entry,
        )
        .await
    }

    pub(super) async fn add_from_browser(
        self: &Arc<Self>,
        submission: crate::BrowserSubmission,
        created_at: i64,
        expires_at: Option<std::time::SystemTime>,
    ) -> Result<Task, Error> {
        let source_page = submission
            .source_page
            .filter(|url| matches!(url.scheme(), "http" | "https"));
        let suggested_filename = submission
            .filename
            .map(|name| naming::clean_file_name(&name))
            .filter(|name| !name.is_empty());
        let intake = Intake {
            url: submission.url,
            headers: submission.headers,
            post_body: None,
            folder: submission.folder,
        };
        self.add_internal(
            intake,
            created_at,
            AddMeta {
                expires_at,
                auto_categorize: submission.auto_categorize,
                source_page,
                source_browser: Some(submission.browser),
                suggested_filename,
                incognito: submission.incognito,
                proxy: Default::default(),
                speed_limit: None,
                start_paused: false,
                plugin_account: None,
                expected_checksum: None,
                redownload_preset: None,
                postprocess: None,
                scoped_cookies: submission.cookies,
            },
        )
        .await
    }

    /// 执行单连接显式 POST 下载：
    /// - 敏感请求头与 POST 请求体仅驻留内存，绝不写入 SQLite、日志或诊断包；
    /// - 不走多连接分段、不假设服务端支持 Range、不自动重放。
    fn start_explicit_post(self: &Arc<Self>, req: ExplicitPostStart) -> Result<Task, Error> {
        let ExplicitPostStart {
            url,
            full_headers,
            body,
            folder,
            created_at,
            task_proxy,
            suggested_filename,
        } = req;
        let fallback_name = suggested_filename.unwrap_or_else(|| crate::file_name(&url, None));
        let initial_path = folder.join(&fallback_name);
        // 显式 POST 绝不自动重放，所有请求头仅驻留本次内存请求，一律不写入 SQLite
        let spec = crate::TaskSpec {
            title: fallback_name.clone(),
            url: url.clone(),
            headers: Vec::new(),
            source_page: None,
            source_browser: None,
            kind: crate::Kind::File(crate::FileSpec {
                path: initial_path.clone(),
                expected: crate::Expected::default(),
                chunk_size: None,
            }),
        };

        let (task, resolved_proxy, speed_limit_init) = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let settings = store::settings(&tx)?;
            let id = store::insert_pending(
                &tx,
                &NewPending {
                    title: &fallback_name,
                    url: &url,
                    headers: &spec.headers,
                    folder: &folder,
                    auto_categorize: false,
                    source_page: None,
                    source_browser: None,
                    torrent: None,
                    plugin_account: None,
                },
                created_at,
            )?;
            if let Some(value) = &task_proxy.0 {
                super::Setting::Proxy(value.clone()).check()?;
                store::set_task_proxy(&tx, id, Some(value))?;
            }
            store::settle_with(
                &tx,
                id,
                &spec,
                None,
                None,
                store::SettleOptions {
                    queued: false,
                    overwrite: true,
                    renamed_from: None,
                    plugin_account: None,
                },
            )?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            self.commit(tx, applied)?;
            let resolved_proxy = task_proxy.0.unwrap_or_else(|| settings.proxy.clone());
            let speed_limit_init = task.speed_limit;
            (task, resolved_proxy, speed_limit_init)
        };

        let id = task.id;
        let cancel = CancellationToken::new();
        let (limit_tx, limit_rx) = tokio::sync::watch::channel(speed_limit_init);
        let guard = self.register(
            id,
            super::Control::File {
                cancel: cancel.clone(),
                speed_limit: limit_tx,
            },
            true,
        );
        self.events.send(Event::Added {
            task: Box::new(task.clone()),
        });

        let shared = self.clone();
        let global_limit = self.speed.plugin_global();
        self.tracker.spawn(async move {
            let _relay_guard = shared.speed.enter_relay();
            let result = super::post_download::run_post_download(
                super::post_download::PostRequest {
                    task_id: id,
                    url,
                    headers: full_headers,
                    body,
                    folder,
                    fallback_name,
                    proxy: resolved_proxy,
                },
                global_limit,
                limit_rx,
                cancel.clone(),
                |progress, delta| {
                    shared.speed.record_core_bytes(delta);
                    shared.events.send(Event::FileProgress {
                        id,
                        progress: Box::new(progress),
                    });
                },
            )
            .await;

            let (status, finished, output_update) = match result {
                Ok(mut outcome) => {
                    if crate::is_playable_media(&outcome.path) {
                        let path_for_probe = outcome.path.clone();
                        let bytes = outcome.finished.bytes;
                        outcome.finished = tokio::task::spawn_blocking(move || {
                            super::probe_playable_file_finished(&path_for_probe, bytes)
                        })
                        .await
                        .unwrap_or(outcome.finished);
                    }
                    (
                        Status::Done,
                        Some(outcome.finished),
                        Some((outcome.path, outcome.renamed_from)),
                    )
                }
                Err(_) if cancel.is_cancelled() => (
                    Status::Failed(crate::Failure::with_detail(
                        crate::FailureKind::Unrecoverable,
                        crate::FailureDetail::PostCancelled,
                    )),
                    None,
                    None,
                ),
                Err(failure) => (Status::Failed(failure), None, None),
            };

            if let Some((ref final_path, ref renamed_from)) = output_update
                && *final_path != initial_path
            {
                let new_title = final_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("download")
                    .to_owned();
                let mut store = lock(&shared.store);
                let _ = shared.write_in(&mut store, |tx| {
                    store::update_file_output(
                        tx,
                        id,
                        &new_title,
                        final_path,
                        renamed_from.as_deref(),
                    )
                });
            }

            let mut ending = super::Ending::of(status);
            ending.result = finished;
            shared.conclude(id, ending, Vec::new(), guard);
        });

        Ok(task)
    }

    pub(super) async fn add_internal(
        self: &Arc<Self>,
        intake: Intake,
        created_at: i64,
        meta: AddMeta,
    ) -> Result<Task, Error> {
        self.add_starting(intake, created_at, meta, Entry::Fresh)
            .await
    }

    async fn add_starting(
        self: &Arc<Self>,
        intake: Intake,
        created_at: i64,
        meta: AddMeta,
        entry: Entry,
    ) -> Result<Task, Error> {
        let Intake {
            url,
            headers,
            post_body,
            folder,
        } = intake;
        let AddMeta {
            expires_at,
            auto_categorize,
            source_page,
            source_browser,
            suggested_filename,
            incognito,
            plugin_account,
            expected_checksum,
            redownload_preset,
            proxy,
            speed_limit,
            start_paused,
            postprocess,
            scoped_cookies,
        } = meta;
        for (name, value) in &headers {
            check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        absolute(&folder)?;
        if let Some(body) = post_body {
            if !matches!(url.scheme(), "http" | "https") {
                return Err(Error::InvalidInput(
                    "显式 POST 下载仅支持 http 或 https 链接".to_owned(),
                ));
            }
            return self.start_explicit_post(ExplicitPostStart {
                url,
                full_headers: headers,
                body,
                folder,
                created_at,
                task_proxy: proxy,
                suggested_filename,
            });
        }
        if !matches!(url.scheme(), "http" | "https" | "ed2k") && !intake::torrent_source(&url) {
            return Err(Error::InvalidInput(format!(
                "要 http 或 https 的地址、磁力链接、eD2k 链接或种子文件的地址：{url}"
            )));
        }
        if url.scheme() == "ed2k" && !headers.is_empty() {
            return Err(Error::InvalidInput("eD2k 链接没有请求头".to_owned()));
        }
        // 规整成与核心算任务目录时相同的写法（去掉 `.` 与重复的分隔符）
        let folder = std::path::absolute(&folder).map_err(|cause| Error::Io {
            action: crate::IoAction::Normalize,
            path: folder.clone(),
            cause,
        })?;
        let torrent = if intake::torrent_source(&url) {
            if !headers.is_empty() {
                return Err(Error::InvalidInput(
                    "磁力链接与种子文件没有请求头".to_owned(),
                ));
            }
            Some(match url.scheme() {
                "magnet" => {
                    let id = solen_torrent::magnet_id(url.as_str())
                        .map_err(|error| Error::InvalidInput(format!("磁力链接无效：{error}")))?;
                    (id.as_str().to_owned(), None)
                }
                _ => {
                    let path = url.to_file_path().map_err(|()| {
                        Error::InvalidInput(format!("种子文件的地址不是本机的路径：{url}"))
                    })?;
                    // 大种子有几 MB，在阻塞线程上读与解析
                    let (resume, info) = tokio::task::spawn_blocking(move || {
                        let bytes = std::fs::read(&path).map_err(|cause| Error::Io {
                            action: crate::IoAction::Read,
                            path,
                            cause,
                        })?;
                        let resume = torrent::torrent_from_file(&bytes)?;
                        let info = TorrentInfo::of(&resume)?;
                        Ok::<_, Error>((resume, info))
                    })
                    .await
                    .expect("读种子文件不会 panic，运行时关闭时本任务也一起丢弃")?;
                    (info.info_hash, Some(resume))
                }
            })
        } else {
            None
        };
        let title = match (&torrent, suggested_filename.as_deref()) {
            (Some((info_hash, None)), _) => url
                .query_pairs()
                .find(|(key, _)| key == "dn")
                .map(|(_, name)| naming::clean_title(&name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| info_hash.clone()),
            (None, Some(name)) => name.to_owned(),
            _ => pending_title(&url),
        };
        // 私密窗口交接：将敏感请求头剥离到纯内存表，严禁写入 SQLite、事件或日志
        let (stored_headers, ephemeral_secret) = if incognito {
            let (safe, secret) = crate::browser::split_sensitive_headers(&headers);
            (safe, Some(secret))
        } else {
            (headers, None)
        };
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let id = store::insert_pending(
            &tx,
            &NewPending {
                title: &title,
                url: &url,
                headers: &stored_headers,
                folder: &folder,
                auto_categorize,
                source_page: source_page.as_ref(),
                source_browser,
                torrent: torrent
                    .as_ref()
                    .map(|(info_hash, resume)| (info_hash.as_str(), resume.as_deref())),
                plugin_account: plugin_account.as_ref().map(|(_, acc)| acc.as_str()),
            },
            created_at,
        )?;
        if let Some(value) = &proxy.0 {
            if torrent.is_some() {
                return Err(Error::InvalidInput("BT 使用独立的代理设置".into()));
            }
            super::Setting::Proxy(value.clone()).check()?;
            store::set_task_proxy(&tx, id, Some(value))?;
        }
        if let Some(limit) = speed_limit {
            if limit.get() > i64::MAX as u64 {
                return Err(Error::InvalidInput("单任务限速超出允许范围".into()));
            }
            store::set_task_speed_limit(&tx, id, Some(limit))?;
        }
        // 写事务可能等待其他写入。此时退出会回滚新行，也不会发布任务或保留私密请求头。
        if expires_at.is_some_and(|deadline| std::time::SystemTime::now() >= deadline) {
            return Err(Error::HandoffExpired);
        }
        if incognito {
            store::mark_private(&tx, id)?;
        }
        if let Some(ref expected) = expected_checksum {
            store::set_expected_checksum(&tx, id, Some(expected))?;
        }
        let committed_postprocess = if let Some(mut binding) = postprocess {
            if let crate::TaskPostprocessBinding::Steps { steps } = &mut binding {
                crate::normalize_step_uids(steps);
            }
            binding.validate()?;
            if let crate::TaskPostprocessBinding::Preset { preset_id } = &binding
                && crate::postprocess_store::get_preset(&tx, preset_id)?.is_none()
            {
                return Err(Error::InvalidInput(format!(
                    "未找到流水线预设：{preset_id}"
                )));
            }
            crate::postprocess_store::set_task_binding(&tx, id, &binding)?;
            Some(binding)
        } else {
            None
        };
        if start_paused {
            store::set_status(&tx, id, &Status::Paused)?;
        }
        let task = store::get(&tx, id)?.expect("同一事务里刚插入的行读得到");
        if let Entry::Browser(videos) = &entry {
            store::set_browser_videos(&tx, id, if incognito { &[] } else { videos })?;
            if incognito {
                lock(&self.private_videos).insert(id, videos.clone());
            }
        }
        if let Some(secret) = ephemeral_secret {
            lock(&self.ephemeral_headers).insert(id, secret);
        }
        if !scoped_cookies.is_empty()
            && let Some(site) = crate::browser::cookie_auth_site_label(&task.spec.url)
        {
            lock(&self.scoped_cookies).insert(
                id,
                super::ExtensionTaskCookies {
                    site,
                    authorized_https: task.spec.url.scheme() == "https",
                    cookies: scoped_cookies,
                },
            );
        }
        if let Some(name) = suggested_filename {
            lock(&self.ephemeral_filenames).insert(id, name);
        }
        if let Some(preset) = redownload_preset {
            lock(&self.redownload_presets).insert(id, preset);
        }
        self.sync_pending_entry_mode(id, &entry);
        if let Some((owner_pid, _)) = plugin_account {
            lock(&self.pending_account_owners).insert(id, owner_pid);
        }
        if start_paused {
            self.commit(tx, applied)?;
            if let Some(binding) = committed_postprocess {
                self.postprocess.set_task_binding(id, binding);
            }
            self.events.send(Event::Added {
                task: Box::new(task.clone()),
            });
            return Ok(task);
        }
        match self.begin_flow(tx, applied, task, entry, true) {
            Ok(task) => {
                if let Some(binding) = committed_postprocess {
                    self.postprocess.set_task_binding(id, binding);
                }
                Ok(task)
            }
            Err(error) => {
                self.clear_ephemeral(id);
                Err(error)
            }
        }
    }

    /// 给还没定下的任务 `task` 开一轮准备，从 `entry` 走起：状态记为准备中（从头走的、来源是 http(s) 地址的，之前从
    /// 这个地址取回的种子随之作废），提交 `tx`（连同补写了的 `applied`），登记、
    /// 起这一轮，发 [`Event::Added`]（`added` 时）或 [`Event::Changed`]。这个任务在跑的那一轮（交给网盘时顶掉取种子
    /// 信息的，换请求头时顶掉停在网页上等用户的）随之作废；它占着的网页名额留到它停下、网页关掉之后才让出（见
    /// [`Shared::register_with`]）。返回准备中的任务；提交不了时什么也没开始。调用方持着 `store` 锁、核对过服务没关闭，且在
    /// 运行时里。
    pub(super) fn begin_flow(
        self: &Arc<Self>,
        tx: Transaction<'_>,
        applied: super::AppliedUnsaved,
        mut task: Task,
        entry: Entry,
        added: bool,
    ) -> Result<Task, Error> {
        let id = task.id;
        let restore = if matches!(entry, Entry::Fresh | Entry::Headers)
            && task.spec.source_browser.is_some()
        {
            store::browser_videos(&tx, id)?
        } else {
            None
        };
        let reopen_page = matches!(entry, Entry::Fresh | Entry::Headers)
            && restore.is_none()
            && store::reselect_page(&tx, id)?;
        if matches!(entry, Entry::FindPlugin) && task.plugin_account.take().is_some() {
            store::set_task_plugin_account(&tx, id, None)?;
            lock(&self.pending_account_owners).remove(&id);
        }
        task.status = Status::Preparing;
        store::set_status(&tx, id, &task.status)?;
        let refetch = matches!(
            entry,
            Entry::Fresh
                | Entry::Headers
                | Entry::Install(_)
                | Entry::Unclaimed
                | Entry::ContractResolved { .. }
        ) && !intake::torrent_source(&task.spec.url);
        if refetch {
            // 之前从这个地址取回的种子作废：这一轮重新取，照取到的再记
            store::drop_fetched_torrent(&tx, id)?;
        }
        self.commit(tx, applied)?;
        let mut previous = lock(&self.offers).remove(&id);
        let restore = restore.map(|videos| {
            if videos.is_empty() {
                lock(&self.private_videos)
                    .get(&id)
                    .cloned()
                    .unwrap_or_default()
            } else {
                videos
            }
        });
        let saved_mode = lock(&self.pending_entries).get(&id).cloned();
        let restart = || {
            if reopen_page {
                Entry::Page
            } else if let Some(videos) = restore {
                Entry::Browser(videos)
            } else if let Some(mode) = saved_mode {
                mode.into_entry()
            } else {
                Entry::Fresh
            }
        };
        let entry = if matches!(entry, Entry::Headers) {
            previous = None;
            lock(&self.video_choices).remove(&id);
            restart()
        } else if matches!(entry, Entry::Fresh)
            && let Some(wait) = previous
                .as_ref()
                .and_then(|asked| asked.account_wait.as_ref())
            && task.plugin_account.is_some()
            && lock(&self.video_choices).contains_key(&id)
        {
            Entry::Authorized(wait.plugin.clone())
        } else if matches!(entry, Entry::Fresh)
            && previous
                .as_ref()
                .is_some_and(|a| matches!(&a.offer, Offer::Streams(_)))
        {
            Entry::Return(Box::new(previous.take().expect("原选片列表仍在")))
        } else if matches!(entry, Entry::Fresh) && !lock(&self.video_choices).contains_key(&id) {
            restart()
        } else {
            entry
        };
        self.sync_pending_entry_mode(id, &entry);
        if matches!(entry, Entry::Page) {
            lock(&self.browsing_pages).insert(id);
        } else {
            lock(&self.browsing_pages).remove(&id);
        }
        if matches!(entry, Entry::FindPlugin | Entry::Page | Entry::Stream(_))
            && let Some(mut choices) = previous.and_then(|asked| asked.into_videos(&task, self))
        {
            if let Entry::Stream(adopted) = &entry
                && let Offer::Streams(options) = &mut choices.offer
            {
                for (i, option) in options.iter_mut().enumerate() {
                    option.previous = i == adopted.index
                        || adopted.pair.as_ref().is_some_and(|(audio, _)| *audio == i);
                }
            }
            lock(&self.video_choices).entry(id).or_insert(choices);
        }
        let step = match &entry {
            Entry::Browser(_) | Entry::Return(_) => Step::Probing,
            Entry::FindPlugin
            | Entry::Authorized(_)
            | Entry::PreferredPlugin(_)
            | Entry::ContractResolved { .. }
            | Entry::Headers => Step::Identifying,
            Entry::Fresh if intake::torrent_source(&task.spec.url) => {
                Step::Metadata(MetadataProgress::default())
            }
            Entry::Fresh | Entry::Unclaimed => Step::Identifying,
            Entry::Install(offer) => Step::Installing {
                plugin: offer.id.clone(),
                name: offer.name.clone(),
                name_i18n: offer.name_i18n.clone(),
                progress: InstallProgress::at(InstallStage::Preparing),
            },
            Entry::Page => Step::PageQueued {
                ahead: 0,
                away: false,
            },
            Entry::Found(_) => Step::Probing,
            Entry::Stream(_) | Entry::Settle(_) => Step::Starting,
        };
        if let Some(superseded) = lock(&self.running).get(&id) {
            superseded.control.cancel();
        }
        let cancel = CancellationToken::new();
        let guard = self.register_with(id, Control::Prepare(cancel.clone()), Some(step.clone()));
        let boxed = Box::new(task.clone());
        self.events.send(if added {
            Event::Added { task: boxed }
        } else {
            Event::Changed { task: boxed }
        });
        self.events.send(Event::Stage {
            id,
            stage: Some(Box::new(Stage::Working(step))),
        });
        let shared = self.clone();
        self.tracker
            .spawn(async move { shared.run_flow(Flow { id, cancel, guard }, entry).await });
        Ok(task)
    }

    /// 见 [`crate::Handle::choose`]；调用方须在运行时里。
    pub(super) fn choose(
        self: &Arc<Self>,
        id: TaskId,
        answer: Answer,
        name: Option<&str>,
    ) -> Result<Task, Error> {
        if name.is_some()
            && !matches!(
                answer,
                Answer::Hls { .. }
                    | Answer::FlvLive { .. }
                    | Answer::Web { .. }
                    | Answer::Paired { .. }
                    | Answer::Files { .. }
                    | Answer::File { .. }
            )
        {
            return Err(Error::InvalidInput("当前步骤不能指定输出名称".to_owned()));
        }
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        if lock(&self.discarding).contains(&id) {
            return Err(Error::Discarding(id));
        }
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        // 等用户的任务里只有停在网页上的那种在运行表里（见模块说明）：新的一轮顶掉它
        let mut task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        let previous = self.saved_videos(id);
        let entry = {
            let offers = lock(&self.offers);
            let asked = offers.get(&id);
            // 登录用的网页开着：回答交给开着它的那一轮，任务此刻照旧（定下的任务状态仍是失败）
            if let Some(answers) = asked.and_then(|asked| asked.login.as_ref()) {
                let login = match answer {
                    Answer::LoggedIn => Some(LoginAnswer::Done),
                    Answer::SkipLogin if previous.is_none() => Some(LoginAnswer::GaveUp),
                    _ => None,
                };
                if let Some(login) = login {
                    answers
                        .send(login)
                        .map_err(|_| Error::InvalidInput(format!("{id}的登录用的网页已不在")))?;
                    return Ok(task);
                }
                // 失败态任务到网页里登录：这一轮在运行表里，别的回答同别的操作一样报在运行
                if !matches!(task.status, Status::Waiting(_)) {
                    return Err(Error::Running(id));
                }
            }
            if !matches!(task.status, Status::Waiting(_)) {
                return Err(Error::InvalidInput(format!("{id}没有在等选择")));
            }
            let asked = asked.ok_or_else(|| {
                Error::InvalidInput(format!("{id}的可选项已不在，要先继续、重新准备"))
            })?;
            if task.spec.pending().is_none() {
                match (&asked.offer, answer) {
                    (Offer::AccountRequired(_), Answer::Headers(headers)) => {
                        for (name, value) in &headers {
                            check_option_header(name, value).map_err(Error::InvalidInput)?;
                        }
                        if task.spec.web().is_some() {
                            super::web_task::check_headers(&headers)?;
                        }
                        if headers
                            .iter()
                            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                        {
                            self.remove_extension_cookies(id);
                        }
                        let _ = self.persist_headers_respecting_ephemeral(&tx, id, headers)?;
                        self.commit(tx, applied)?;
                        lock(&self.scoped_cookies).remove(&id);
                        drop(offers);
                        if lock(&self.offers).remove(&id).is_some() {
                            self.events.send(Event::Stage { id, stage: None });
                        }
                        return self.resume_in(&mut store, id, Run::Resume, false);
                    }
                    (Offer::AccountRequired(_), _) => {
                        return Err(Error::InvalidInput(
                            "请通过插件原生登录入口完成账号授权".to_owned(),
                        ));
                    }
                    _ => {
                        return Err(Error::InvalidInput(format!("{id}没有在等准备选择")));
                    }
                }
            }
            match (&asked.offer, answer, previous) {
                (Offer::Page(PageAsk::Login), Answer::SkipLogin, Some(previous))
                | (Offer::Components(_), Answer::SkipInstall, Some(previous))
                | (
                    Offer::AccountRequired(_)
                    | Offer::Page(PageAsk::Login)
                    | Offer::Components(_)
                    | Offer::Browsing(_)
                    | Offer::Quality(_)
                    | Offer::WebQuality(_)
                    | Offer::Confirm(_),
                    Answer::BackToStreams,
                    Some(previous),
                ) => Entry::Return(Box::new(previous)),
                (_, answer, _) => self.entry_for(&tx, &mut task, asked, answer, name)?,
            }
        };
        self.begin_flow(tx, applied, task, entry, false)
    }

    /// 见 [`crate::Handle::offload`] 与 [`crate::Handle::offload_with_plugin`]；调用方须在运行时里。
    pub(super) fn offload(
        self: &Arc<Self>,
        id: TaskId,
        _provider: CloudProvider,
        preferred_plugin: Option<&str>,
        preferred_account: Option<&str>,
    ) -> Result<Task, Error> {
        // 先在短锁内探测是否为本地 .torrent 文件，将磁盘读写彻底移出 store 全局锁与 SQLite 事务。
        let torrent_source: Option<PathBuf> = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            let tx = store.transaction()?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            if task.spec.pending().is_none() {
                return Err(Error::InvalidInput(format!(
                    "{id}已定下是哪种任务，不能再交给云离线"
                )));
            }
            if task.spec.url.scheme() == "file" && store::pending_torrent(&tx, id)?.is_some() {
                let path = task.spec.url.to_file_path().map_err(|()| {
                    Error::InvalidInput("无法解析本地 .torrent 文件路径".to_owned())
                })?;
                Some(path)
            } else {
                None
            }
        };

        // 锁外写入本次调用独享的唯一临时文件，防止双并发 offload(id) 竞争时失败方误删成功方的共享缓存。
        static TORRENT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let staged_torrent = if let Some(path) = torrent_source {
            let meta = std::fs::metadata(&path).map_err(|cause| Error::Io {
                action: crate::IoAction::Read,
                path: path.clone(),
                cause,
            })?;
            if meta.len() > super::cloud::MAX_CLOUD_TORRENT_BYTES {
                return Err(Error::InvalidInput(format!(
                    "种子文件超过 {} MiB 上限，无法转交云离线",
                    super::cloud::MAX_CLOUD_TORRENT_BYTES / (1024 * 1024)
                )));
            }
            let bytes = std::fs::read(&path).map_err(|cause| Error::Io {
                action: crate::IoAction::Read,
                path: path.clone(),
                cause,
            })?;
            let final_path = super::cloud::cloud_torrent_cache_path(&self.data_dir, id);
            if let Some(parent) = final_path.parent() {
                std::fs::create_dir_all(parent).map_err(|cause| Error::Io {
                    action: crate::IoAction::Create,
                    path: parent.to_path_buf(),
                    cause,
                })?;
            }
            let seq = TORRENT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path =
                final_path.with_extension(format!("torrent.tmp.{}.{}", std::process::id(), seq));
            std::fs::write(&tmp_path, bytes).map_err(|cause| Error::Io {
                action: crate::IoAction::Create,
                path: tmp_path.clone(),
                cause,
            })?;
            Some((tmp_path, final_path))
        } else {
            None
        };

        let mut promoted = false;
        let result = (|| {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            if lock(&self.discarding).contains(&id) {
                return Err(Error::Discarding(id));
            }
            let tx = store.transaction()?;
            let applied = self.apply_unsaved(&tx)?;
            let task = store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
            let Some(pending) = task.spec.pending() else {
                return Err(Error::InvalidInput(format!(
                    "{id}已定下是哪种任务，不能再交给云离线"
                )));
            };
            let scheme = match task.spec.url.scheme() {
                "magnet" => solen_plugin::CloudScheme::Magnet,
                "ed2k" => solen_plugin::CloudScheme::Ed2k,
                "file" if store::pending_torrent(&tx, id)?.is_some() => {
                    solen_plugin::CloudScheme::Torrent
                }
                _ => {
                    return Err(Error::InvalidInput(
                        "云离线仅支持 magnet、ed2k 链接或 .torrent 种子".to_owned(),
                    ));
                }
            };
            let (plugin_id, account_id) = self.resolve_ready_cloud_plugin_in(
                &tx,
                preferred_plugin,
                preferred_account,
                scheme,
            )?;
            let user = account_id
                .clone()
                .unwrap_or_else(|| format!("plugin:{plugin_id}"));
            let settings = store::settings(&tx)?;
            let folder = categorized(
                &task,
                pending.folder.clone(),
                &settings,
                crate::Category::Torrent,
            );
            if let Some((ref tmp_path, ref final_path)) = staged_torrent {
                std::fs::rename(tmp_path, final_path).map_err(|cause| Error::Io {
                    action: crate::IoAction::Create,
                    path: final_path.clone(),
                    cause,
                })?;
                promoted = true;
            }
            let draft = Draft {
                url: task.spec.url.clone(),
                headers: Vec::new(),
                folder,
                source_page: task.spec.source_page.clone(),
                source_browser: task.spec.source_browser,
                overwrite: false,
                auto_number: false,
                ask_duplicate: false,
                custom_name: None,
                plugin_account: account_id,
                kind: DraftKind::Cloud {
                    provider: CloudProvider::Plugin,
                    plugin: Some(plugin_id),
                    user,
                },
            };
            self.begin_flow(tx, applied, task, Entry::Settle(Box::new(draft)), false)
        })();
        if result.is_err()
            && let Some((tmp_path, final_path)) = staged_torrent
        {
            if promoted {
                let _ = std::fs::remove_file(final_path);
            } else {
                let _ = std::fs::remove_file(tmp_path);
            }
        }
        result
    }

    /// 见 [`crate::Handle::stage`]。
    pub(super) fn stage(&self, id: TaskId) -> Result<Option<Stage>, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        store::get(&tx, id)?.ok_or(Error::NotFound(id))?;
        Ok(self.stage_of(id))
    }

    /// 同 [`Shared::stage`]，没有这个任务时为 None；调用方持着 `store` 锁。
    pub(super) fn stage_of(&self, id: TaskId) -> Option<Stage> {
        let step = lock(&self.running)
            .get(&id)
            .and_then(|running| running.step.clone());
        match step {
            Some(step) => Some(Stage::Working(step)),
            None => lock(&self.offers)
                .get(&id)
                .map(|asked| Stage::Asking(asked.offer.clone())),
        }
    }

    /// 启动时：在等选文件的任务（[`Ask::Files`]）存着种子的续传数据、在等插件账号登录的任务（[`Ask::AccountRequired`]）
    /// 存着等待目标，各由存储恢复可选项并发一次 [`Event::Stage`]。读不出的照没有可选项处理。
    pub(super) fn restore_offers(self: &Arc<Self>) {
        let shared = self.clone();
        let _entered = self.runtime.enter();
        self.tracker.spawn(async move {
            let has_cloud_plugin = shared
                .cloud_plugins()
                .iter()
                .any(|p| p.ready && p.schemes.contains(&solen_plugin::CloudScheme::Magnet));
            let stored = shared.write(|tx| {
                let mut resumes = Vec::new();
                for id in store::waiting_for(tx, Ask::Files)? {
                    if let Some(resume) = store::pending_torrent(tx, id)? {
                        resumes.push((id, resume));
                    }
                }
                let mut account_waits = Vec::new();
                for id in store::waiting_for(tx, Ask::AccountRequired)? {
                    if let Some(task) = store::get(tx, id)?
                        && let Some(wait) = task.account_wait
                    {
                        account_waits.push((id, wait));
                    }
                }
                Ok((has_cloud_plugin, resumes, account_waits))
            });
            let Ok((pikpak, resumes, account_waits)) = stored else {
                return;
            };
            for (id, wait) in account_waits {
                let offer = Offer::AccountRequired(shared.build_account_offer(&wait, None));
                let mut store = lock(&shared.store);
                let waiting = store
                    .transaction()
                    .and_then(|tx| store::get(&tx, id))
                    .is_ok_and(|task| {
                        task.is_some_and(|t| t.status == Status::Waiting(Ask::AccountRequired))
                    });
                if !waiting || lock(&shared.running).contains_key(&id) {
                    continue;
                }
                lock(&shared.offers).insert(
                    id,
                    Asked {
                        account_wait: Some(wait),
                        ..Asked::plain(offer.clone())
                    },
                );
                shared.events.send(Event::Stage {
                    id,
                    stage: Some(Box::new(Stage::Asking(offer))),
                });
            }
            for (id, resume) in resumes {
                let info = tokio::task::spawn_blocking(move || TorrentInfo::of(&resume))
                    .await
                    .expect("读种子信息不会 panic，运行时关闭时本任务也一起丢弃");
                let Ok(info) = info else {
                    continue;
                };
                let offer = Offer::Files {
                    info: Box::new(info),
                    pikpak,
                };
                {
                    // 这期间任务可能已继续或放弃
                    let mut store = lock(&shared.store);
                    let waiting = store
                        .transaction()
                        .and_then(|tx| store::get(&tx, id))
                        .is_ok_and(|task| {
                            task.is_some_and(|task| task.status == Status::Waiting(Ask::Files))
                        });
                    if !waiting || lock(&shared.running).contains_key(&id) {
                        continue;
                    }
                    lock(&shared.offers).insert(id, Asked::plain(offer.clone()));
                    shared.events.send(Event::Stage {
                        id,
                        stage: Some(Box::new(Stage::Asking(offer))),
                    });
                }
            }
        });
    }

    /// 跑一轮准备到结束：定下并开始（登记换成下载的），或把停下的状态写进存储（见 [`Shared::finish_flow`]）。
    pub(super) async fn run_flow(self: Arc<Self>, flow: Flow, entry: Entry) {
        let supplemental = match &entry {
            Entry::FindPlugin | Entry::Authorized(_) | Entry::Install(_) => Some(true),
            Entry::Page | Entry::Found(_) => Some(false),
            _ => None,
        };
        let walked = flow
            .cancel
            .run_until_cancelled(self.walk(&flow, entry))
            .await
            .unwrap_or(Err(Stop::Cancelled));
        let walked = match (walked, supplemental) {
            (Err(Stop::Failed(failure)), Some(plugin))
                if matches!(
                    failure.kind,
                    FailureKind::Plugin
                        | FailureKind::Status(_)
                        | FailureKind::Certificate
                        | FailureKind::Malformed
                        | FailureKind::Network
                        | FailureKind::WebGone
                        | FailureKind::WebExtract
                        | FailureKind::WebLogin
                        | FailureKind::WebGeo
                        | FailureKind::WebDenied
                        | FailureKind::WebBlocked
                        | FailureKind::WebChanged
                        | FailureKind::WebCookies(_)
                        | FailureKind::WebCookiesDenied
                        | FailureKind::Unsupported
                ) =>
            {
                let source = if plugin {
                    StreamSource::PluginSearch(failure.kind)
                } else {
                    StreamSource::Page
                };
                self.video_failure(flow.id, source, failure)
            }
            (other, _) => other,
        };
        let ended = match walked {
            Ok(Next::Ask(asked)) => Ok(*asked),
            Ok(Next::Settle(draft)) => {
                let settled = flow
                    .cancel
                    .run_until_cancelled(self.settle(&flow, *draft))
                    .await
                    .unwrap_or(Err(Stop::Cancelled));
                match settled {
                    // 登记已换成下载的或任务已定下进入排队：这一轮结束
                    Ok(None) => return,
                    // 重名询问：停在 Waiting(Ask::Duplicate)
                    Ok(Some(asked)) => Ok(asked),
                    Err(stop) => Err(stop),
                }
            }
            Ok(Next::ExpandToBatch(draft)) => match self.expand_to_batch(flow, *draft) {
                Ok(()) => return,
                Err((flow, stop)) => {
                    self.finish_flow(flow, Err(stop));
                    return;
                }
            },
            Err(stop) => Err(stop),
        };
        self.finish_flow(flow, ended);
    }

    /// 一轮准备没定下就结束了：停下等用户（`ended` 为可选项）、失败、被取消，或停在网页上等用户时网页没了。在
    /// `store` 锁内核对这一轮没被顶掉（顶掉了的什么也不做），把状态写进存储（写不进时记为待补写）、换掉记着的可选项、
    /// 发 [`Event::Changed`]、[`Event::Stage`]（有可选项时）与 [`Event::Ended`]，最后去掉登记（它占着的网页名额随之
    /// 归还）：都在锁内，别的操作与下一个轮到名额的任务的事件排不到这之前。结论出来之后才到的取消（暂停）照暂停算。
    ///
    /// 停在网页上等用户的一轮被关闭服务取消（用户没先暂停它）、或网页没了（[`Stop::Lapsed`]）时状态不动（照旧等用户，重开应用后与别的
    /// 等用户的任务一样），只作废可选项：发可选项没有了的 [`Event::Stage`] 与 [`Event::Ended`]。
    fn finish_flow(&self, flow: Flow, ended: Result<Asked, Stop>) {
        let Flow { id, cancel, guard } = flow;
        let mut store = lock(&self.store);
        if !self.current(id, &guard) {
            // 被顶掉时它占着的网页名额留到这里（它的网页已关掉）才让出
            let seat = lock(&self.retired).remove(&guard.serial);
            drop(seat);
            return;
        }
        let ended = match ended {
            _ if cancel.is_cancelled() => Err(Stop::Cancelled),
            ended => ended,
        };
        let lapsed = match &ended {
            Err(Stop::Lapsed) => true,
            Err(Stop::Cancelled) => {
                // 是关闭服务取消的（用户先暂停了的照暂停算）
                let closing = lock(&self.running)
                    .get(&id)
                    .is_some_and(|running| running.closing);
                closing
                    && self
                        .task_in(&mut store, id)
                        .is_ok_and(|task| matches!(task.status, Status::Waiting(Ask::Page(_))))
            }
            Ok(_) | Err(Stop::Failed(_)) => false,
        };
        lock(&self.offers).remove(&id);
        if lapsed {
            self.events.send(Event::Stage { id, stage: None });
            // 读不出时不报这一轮停下：存储出了错，状态照它里面的
            if let Ok(task) = self.task_in(&mut store, id) {
                self.events.send(Event::Ended {
                    id,
                    status: task.status,
                    result: None,
                    total: None,
                    recording: None,
                    leftovers: Vec::new(),
                    unsaved: None,
                });
            }
            drop(guard);
            return;
        }
        if matches!(
            &ended,
            Ok(Asked {
                offer: Offer::Streams(_),
                ..
            })
        ) {
            lock(&self.video_choices).remove(&id);
        }
        let (status, asked) = match ended {
            Ok(asked) => (Status::Waiting(asked.offer.ask()), Some(asked)),
            Err(Stop::Failed(failure)) => (Status::Failed(failure), None),
            Err(Stop::Cancelled | Stop::Lapsed) => (Status::Paused, None),
        };
        let mut ending = Ending::of(status);
        ending.account_wait = asked.as_ref().and_then(|a| a.account_wait.clone());
        let saved = self.save_in(&mut store, id, &ending);
        let offer = asked.map(|asked| {
            let offer = asked.offer.clone();
            lock(&self.offers).insert(id, asked);
            offer
        });
        drop(guard);
        self.announce_in(&mut store, id, ending, offer, Vec::new(), saved);
    }

    /// 将正在准备的占位 `Pending` 单任务在单事务内原子替换为预览态批次，释放运行表与网页名额，
    /// 先发出带 `replaced_task` 的 [`Event::BatchAdded`] 再发出 [`Event::Removed`]，最后启动后台探测。
    fn expand_to_batch(
        self: &Arc<Self>,
        flow: Flow,
        draft: crate::BatchDraft,
    ) -> Result<(), (Flow, Stop)> {
        let prepared = match self.prepare_batch_draft(draft) {
            Ok(prepared) => prepared,
            Err(error) => return Err((flow, Stop::of(&error))),
        };
        let incognito = prepared.incognito;
        let id = flow.id;
        let batch = {
            let mut store = lock(&self.store);
            if !self.current(id, &flow.guard) {
                let seat = lock(&self.retired).remove(&flow.guard.serial);
                drop(seat);
                return Ok(());
            }
            if flow.cancel.is_cancelled()
                || self.closed.load(Ordering::Relaxed)
                || lock(&self.discarding).contains(&id)
            {
                return Err((flow, Stop::Cancelled));
            }
            let tasks = match self.tasks_in(&mut store) {
                Ok(tasks) => tasks,
                Err(error) => return Err((flow, Stop::of(&error))),
            };
            let Some(current) = tasks.iter().find(|t| t.id == id) else {
                return Err((flow, Stop::Cancelled));
            };
            if current.spec.pending().is_none() || current.batch_id.is_some() {
                return Err((flow, Stop::Cancelled));
            }
            let remaining_tasks: Vec<Task> = tasks.into_iter().filter(|t| t.id != id).collect();
            let discarding = lock(&self.discarding).clone();
            let committed = (|| -> Result<(super::batches::InsertedBatch, store::TaskDeleteBatchEffects), Error> {
                let tx = store.transaction()?;
                let applied = self.apply_unsaved(&tx)?;
                let effects = self.delete_task_with_batch_cleanup_in_tx(&tx, id, &discarding)?;
                let inserted = self.insert_prepared_batch_in_tx(
                    &tx,
                    &remaining_tasks,
                    &discarding,
                    prepared,
                )?;
                self.commit(tx, applied)?;
                Ok((inserted, effects))
            })();
            let (inserted, effects) = match committed {
                Ok(ok) => ok,
                Err(error) => return Err((flow, Stop::of(&error))),
            };
            if incognito {
                self.record_incognito_batch_in_lock(&inserted);
            }
            let batch = inserted.batch;
            let Flow { guard, .. } = flow;
            drop(guard);
            self.events.send(Event::BatchAdded {
                batch: Box::new(batch.clone()),
                replaced_task: Some(id),
            });
            self.emit_task_deleted(id, effects);
            batch
        };
        self.maybe_spawn_batch_prober(&batch);
        Ok(())
    }

    /// 任务 `id` 在运行表里的登记还是 `guard` 的那一次（没被另一轮或下载顶掉）。
    pub(super) fn current(&self, id: TaskId, guard: &RunningGuard) -> bool {
        lock(&self.running)
            .get(&id)
            .is_some_and(|running| running.serial == guard.serial)
    }

    /// 这一轮走到了 `step`：记下并发 [`Event::Stage`]；已被顶掉的不记。在 `store` 锁内做：与顶掉它的那一轮发的
    /// 事件先后分明。
    pub(super) fn step(&self, flow: &Flow, step: Step) {
        let _store = lock(&self.store);
        self.step_in(flow, step);
    }

    /// 同 [`Shared::step`]，调用方已持着 `store` 锁。
    pub(super) fn step_in(&self, flow: &Flow, step: Step) {
        {
            let mut running = lock(&self.running);
            match running.get_mut(&flow.id) {
                Some(running) if running.serial == flow.guard.serial => {
                    if running.step.as_ref() == Some(&step) {
                        return;
                    }
                    running.step = Some(step.clone());
                }
                _ => return,
            }
        }
        self.events.send(Event::Stage {
            id: flow.id,
            stage: Some(Box::new(Stage::Working(step))),
        });
    }

    /// 调用方按来源整理标题。文件名保留扩展名，以便确认时按完整名称分类。
    fn rename(&self, flow: &Flow, task: &Task, cleaned: String) -> Result<(), Stop> {
        if cleaned.is_empty() {
            return Ok(());
        }
        let formatted = if task.batch_id.is_some()
            && let Some(rule) = self.batch_rule(flow.id).map_err(|error| Stop::of(&error))?
        {
            super::format_filename_with_rule(&cleaned, &task.spec.url, &rule)
        } else {
            cleaned
        };
        if formatted.is_empty() || formatted == task.spec.title {
            return Ok(());
        }
        self.retitle(flow, &formatted)
    }

    /// 读取批次子任务在 `prepare` 阶段的生效规则；非批次任务返回 `Ok(None)`。
    pub(super) fn batch_rule(&self, id: TaskId) -> Result<Option<crate::BatchTaskRule>, Error> {
        let mut store = lock(&self.store);
        let tx = store.transaction()?;
        crate::batch_store::task_rule(&tx, id)
    }

    pub(super) fn hls_next(
        &self,
        task: &Task,
        probe: Box<Probe>,
        origin: Option<Origin>,
        folder: PathBuf,
        settings: &Settings,
    ) -> Next {
        let suggested = self.ephemeral_filename(task.id);
        let rule = if task.batch_id.is_some() {
            self.batch_rule(task.id).ok().flatten()
        } else {
            None
        };
        let preset = self.redownload_preset(task.id);
        let force_confirm = preset.as_ref().is_some_and(|p| p.force_confirm);
        if force_confirm {
            let mut effective = settings.clone();
            effective.confirm_before_start = true;
            return hls_next_with_rule(
                task,
                probe,
                origin,
                folder,
                &effective,
                None,
                suggested.as_deref(),
            );
        }
        if rule.is_none()
            && !settings.confirm_before_start
            && !multiple_audio(&probe)
            && settings.required_audio_languages.is_empty()
            && settings.required_subtitle_languages.is_empty()
            && let Some((preset_output, preset_audio_only, preset_clip)) =
                preset.and_then(|p| p.hls_mode)
        {
            let several = probe
                .master
                .as_ref()
                .is_some_and(|master| master.variants.len() >= 2);
            let has_sized_variant = probe
                .master
                .as_ref()
                .is_some_and(|master| master.variants.iter().any(|v| v.resolution.is_some()));
            if !several || preset_audio_only || (settings.max_height.is_some() && has_sized_variant)
            {
                let preference = default_preference(&probe);
                let cat = if preset_audio_only {
                    crate::Category::Audio
                } else {
                    crate::Category::Video
                };
                let folder = categorized(task, folder, settings, cat);
                let out_kind = if preset_audio_only {
                    if preset_output == OutputKind::Matroska {
                        OutputKind::Matroska
                    } else {
                        OutputKind::Mp4
                    }
                } else {
                    preset_output
                };
                return Next::Settle(Box::new(hls_draft(
                    task,
                    &probe,
                    preference,
                    HlsDraftMode {
                        output: out_kind,
                        subtitles: crate::SubtitleDelivery::default(),
                        audio_only: preset_audio_only,
                        clip: if probe.live { None } else { preset_clip },
                        live_options: crate::LiveRecordOptions::default(),
                    },
                    folder,
                    origin.as_ref(),
                    suggested.as_deref(),
                )));
            }
        }
        hls_next_with_rule(
            task,
            probe,
            origin,
            folder,
            settings,
            rule.as_ref(),
            suggested.as_deref(),
        )
    }

    /// 把这一轮的任务的标题换成 `title`（已整理成文件主名），发 [`Event::Changed`]；这一轮已被取消或顶掉时不改，为
    /// [`Stop::Cancelled`]。
    pub(super) fn retitle(&self, flow: &Flow, title: &str) -> Result<(), Stop> {
        let id = flow.id;
        let mut store = lock(&self.store);
        self.live(flow)?;
        let task = self
            .write_in(&mut store, |tx| {
                store::set_pending_title(tx, id, title)?;
                store::get(tx, id)?.ok_or(Error::NotFound(id))
            })
            .map_err(|error| Stop::of(&error))?;
        self.events.send(Event::Changed {
            task: Box::new(task),
        });
        Ok(())
    }

    async fn walk(self: &Arc<Self>, flow: &Flow, entry: Entry) -> Result<Next, Stop> {
        match entry {
            Entry::Browser(videos) => self.browser_videos(flow, videos).await,
            Entry::Return(asked) => Ok(Next::Ask(asked)),
            Entry::FindPlugin => self.fresh(flow, true).await,
            Entry::Authorized(plugin) => {
                let (task, folder, settings) = self.unsettled(flow)?;
                match self.claim(&task.spec.url, &flow.cancel).await {
                    Claim::Plugin(current) if current == plugin => {
                        self.resolve(flow, &task, folder, &settings, plugin).await
                    }
                    Claim::Invariant(reason) => {
                        Err(Stop::failed(FailureKind::Unrecoverable, reason))
                    }
                    Claim::Unknown(reason) => Err(Stop::failed(FailureKind::Plugin, reason)),
                    _ => Err(Stop::failed(
                        FailureKind::Plugin,
                        "授权的插件已无法解析此网页",
                    )),
                }
            }
            Entry::PreferredPlugin(plugin) => {
                let (task, folder, settings) = self.unsettled(flow)?;
                if self.is_url_drm_refused(&task.spec.url, &flow.cancel).await {
                    return Err(Stop::Failed(Failure::with_detail(
                        FailureKind::Unsupported,
                        crate::FailureDetail::DrmProtected,
                    )));
                }
                if self
                    .plugin_claims_url_for_paste(&plugin, &task.spec.url, &flow.cancel)
                    .await
                {
                    self.resolve(flow, &task, folder, &settings, plugin).await
                } else {
                    Err(Stop::failed(
                        FailureKind::Plugin,
                        "所选插件未认领此网址或已被停用",
                    ))
                }
            }
            Entry::ContractResolved {
                source_plugin,
                allow_same_plugin_resolve,
            } => {
                let (mut task, folder, settings) = self.unsettled(flow)?;
                if self.is_url_drm_refused(&task.spec.url, &flow.cancel).await {
                    return Err(Stop::Failed(Failure::with_detail(
                        FailureKind::Unsupported,
                        crate::FailureDetail::DrmProtected,
                    )));
                }
                if allow_same_plugin_resolve
                    && let Some(src_pid) = source_plugin
                    && matches!(
                        self.claim(&task.spec.url, &flow.cancel).await,
                        Claim::Plugin(ref winner) if winner == &src_pid
                    )
                {
                    return self.resolve(flow, &task, folder, &settings, src_pid).await;
                }
                if task.plugin_account.take().is_some() {
                    lock(&self.pending_account_owners).remove(&flow.id);
                    self.write(|tx| store::set_task_plugin_account(tx, flow.id, None))
                        .map_err(|error| Stop::of(&error))?;
                }
                self.fresh(flow, false).await
            }
            Entry::Headers => unreachable!("更换请求头后从头准备"),
            Entry::Settle(draft) => Ok(Next::Settle(draft)),
            Entry::Stream(adopted) => {
                let (task, folder, settings) = self.unsettled(flow)?;
                let Adopted {
                    pair,
                    index: _,
                    mut media,
                    origin,
                    folder: manual,
                    name,
                } = *adopted;
                if let StreamMedia::Hls(probe) = &mut media
                    && probe.master.is_some()
                    && origin.quality != Some((settings.web_preference, settings.max_height))
                {
                    let mut source = Source::new(origin.url.clone());
                    source.preference = crate::preference::probe_preference(&settings);
                    source.http.headers.clone_from(&origin.headers);
                    source.http.proxy = settings.proxy.clone();
                    self.step(flow, Step::Probing);
                    let _permit = self
                        .prepare_permits
                        .acquire()
                        .await
                        .map_err(|_| Stop::Cancelled)?;
                    **probe = self
                        .engine
                        .probe(&source)
                        .await
                        .map_err(|error| Stop::Failed(Failure::of(&error)))?;
                }
                let mut next = if let Some((_, mut draft)) = pair {
                    let title = output::draft_base(&draft, None, None).map_err(|e| Stop::of(&e))?;
                    self.rename(flow, &task, title)?;
                    if settings.confirm_before_start {
                        let DraftKind::Web(web) = &draft.kind else {
                            unreachable!("分轨合并为网页视频")
                        };
                        let bytes = web
                            .video
                            .as_ref()
                            .and_then(|v| v.size)
                            .zip(web.audio.as_ref().and_then(|a| a.size))
                            .map(|(v, a)| v + a);
                        Next::ask(Asked {
                            pending_draft: Some(Box::new(draft)),
                            ..Asked::plain(Offer::Confirm(Recognized::Paired { bytes }))
                        })
                    } else {
                        draft.folder =
                            categorized(&task, folder, &settings, crate::Category::Video);
                        Next::Settle(Box::new(draft))
                    }
                } else {
                    self.adopt_stream(flow, &task, media, origin, folder, &settings)?
                };
                if let Next::Settle(draft) = &mut next {
                    if let Some(folder) = manual {
                        draft.folder = folder;
                    }
                    if let Some(name) = name {
                        output::set_name(draft, None, &name).map_err(|error| Stop::of(&error))?;
                    }
                }
                Ok(next)
            }
            Entry::Page => {
                let (task, folder, settings) = self.unsettled(flow)?;
                self.in_page(flow, &task, folder, &settings, not_media(), true)
                    .await
            }
            Entry::Found(asked) => {
                if let Some(mut previous) = self.saved_videos(flow.id) {
                    previous.append_videos(*asked)?;
                    return Ok(Next::ask(previous));
                }
                let (task, folder, settings) = self.unsettled(flow)?;
                self.adopt_or_ask(flow, &task, *asked, folder, &settings)
            }
            Entry::Install(offer) => {
                if !self.plugins.available() {
                    return Err(Stop::failed(FailureKind::Plugin, "此平台不支持插件"));
                }
                let repair = matches!(offer.state, OfferState::Broken(_));
                if repair {
                    let accept = Accept {
                        permissions: offer.permissions.clone(),
                        sites: BTreeMap::new(),
                    };
                    self.repair_plugin(&offer.id, accept)
                        .map_err(|error| Stop::of(&error))?;
                } else {
                    self.start_repo_install(
                        offer.repository.clone(),
                        &offer.id,
                        offer.permissions.clone(),
                    )
                    .map_err(|error| Stop::of(&error))?;
                }
                self.wait_plugin(flow, &offer.id).await;
                if self.plugins.runner(&offer.id).is_some() {
                    self.fresh(flow, true).await
                } else {
                    let updated = self.refresh_failed_offer(*offer);
                    Ok(Next::ask(Asked::plain(Offer::Components(updated))))
                }
            }
            Entry::Fresh | Entry::Unclaimed => {
                self.unsettled(flow)?;
                if let Some(previous) = self.saved_videos(flow.id) {
                    return Ok(Next::ask(previous));
                }
                self.fresh(flow, matches!(entry, Entry::Fresh)).await
            }
        }
    }

    /// 从头准备（次序见模块说明）：磁力链接、种子文件取种子信息；http(s) 的地址先查已装插件认领与插件仓库索引
    /// （`claiming` 为否时不查：用户选了不安装），再自己取一次。
    async fn fresh(self: &Arc<Self>, flow: &Flow, claiming: bool) -> Result<Next, Stop> {
        let (task, folder, settings) = self.unsettled(flow)?;
        if intake::torrent_source(&task.spec.url) {
            return self.torrent(flow, &task, folder, &settings).await;
        }
        if task.spec.url.scheme() == "ed2k" {
            let resolved = {
                let mut store = lock(&self.store);
                let tx = store
                    .transaction()
                    .map_err(|err| Stop::failed(FailureKind::Disk, err.to_string()))?;
                self.resolve_ready_cloud_plugin_in(&tx, None, None, solen_plugin::CloudScheme::Ed2k)
            };
            let (plugin_id, account_id) = match resolved {
                Ok(pair) => pair,
                Err(Error::NotLoggedIn) => {
                    return Err(Stop::failed(
                        FailureKind::CloudLogin,
                        "请先登录支持 eD2k 的云离线插件后再继续".to_owned(),
                    ));
                }
                Err(err) => {
                    return Err(Stop::failed(FailureKind::Unsupported, err.to_string()));
                }
            };
            let user = account_id
                .clone()
                .unwrap_or_else(|| format!("plugin:{plugin_id}"));
            let target_folder = categorized(&task, folder, &settings, crate::Category::Torrent);
            return Ok(Next::Settle(Box::new(Draft {
                url: task.spec.url.clone(),
                headers: Vec::new(),
                folder: target_folder,
                source_page: task.spec.source_page.clone(),
                source_browser: task.spec.source_browser,
                overwrite: false,
                auto_number: false,
                ask_duplicate: false,
                custom_name: None,
                plugin_account: account_id,
                kind: DraftKind::Cloud {
                    provider: CloudProvider::Plugin,
                    plugin: Some(plugin_id),
                    user,
                },
            })));
        }
        let mut unasked: Option<String> = None;
        if !claiming && self.is_url_drm_refused(&task.spec.url, &flow.cancel).await {
            return Err(Stop::Failed(Failure::with_detail(
                FailureKind::Unsupported,
                crate::FailureDetail::DrmProtected,
            )));
        }
        // 非无痕 HTTP(S) 任务若尚未携带显式 Cookie / 内存 Cookie 且本机扩展推送通道在线，准备/解析前静默预取普通窗口对应站点 Cookie
        if !self.is_ephemeral(task.id)
            && !self.has_scoped_cookies(task.id)
            && !self.has_extension_cookies(task.id)
            && !task
                .spec
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            && self.live_cookie_poller_count() > 0
        {
            self.prefetch_extension_cookies_for_task(
                task.id,
                &task.spec.url,
                task.spec.source_page.as_ref(),
                &flow.cancel,
            )
            .await;
            if flow.cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
        }
        if claiming {
            loop {
                self.step(flow, Step::Identifying);
                match self.claim(&task.spec.url, &flow.cancel).await {
                    Claim::Drm => {
                        return Err(Stop::Failed(Failure::with_detail(
                            FailureKind::Unsupported,
                            crate::FailureDetail::DrmProtected,
                        )));
                    }
                    Claim::Invariant(reason) => {
                        return Err(Stop::failed(FailureKind::Unrecoverable, reason));
                    }
                    Claim::Unusable { plugin, reason } => {
                        return Ok(Next::ask(Asked::plain(Offer::Components(
                            self.broken_offer(&plugin, reason),
                        ))));
                    }
                    Claim::Plugin(plugin) => {
                        return self.resolve(flow, &task, folder, &settings, plugin).await;
                    }
                    Claim::Unknown(reason) => {
                        unasked = Some(reason);
                        break;
                    }
                    Claim::Nobody if self.plugins.available() => {
                        match self.suggest(&task.spec.url, &flow.cancel).await {
                            Suggest::Drm => {
                                return Err(Stop::Failed(Failure::with_detail(
                                    FailureKind::Unsupported,
                                    crate::FailureDetail::DrmProtected,
                                )));
                            }
                            Suggest::Plugin(offer) => {
                                if task.spec.source_browser.is_some()
                                    && let Some(direct_next) = self
                                        .try_direct_browser_auth_fallback(
                                            flow,
                                            &task,
                                            folder.clone(),
                                            &settings,
                                        )
                                        .await?
                                {
                                    return Ok(direct_next);
                                }
                                if self.plugins.state(&offer.id).is_some_and(|s| s.busy()) {
                                    self.wait_plugin(flow, &offer.id).await;
                                    if self.plugins.runner(&offer.id).is_some() {
                                        continue;
                                    }
                                    let updated = self.refresh_failed_offer(offer);
                                    return Ok(Next::ask(Asked::plain(Offer::Components(updated))));
                                }
                                return Ok(Next::ask(Asked::plain(Offer::Components(offer))));
                            }
                            Suggest::Nobody => break,
                            Suggest::Unknown(reason) => {
                                if flow.cancel.is_cancelled() {
                                    return Err(Stop::Cancelled);
                                }
                                unasked = Some(reason);
                                break;
                            }
                        }
                    }
                    Claim::Nobody => break,
                }
            }
        }
        if self.saved_videos(flow.id).is_some() {
            return Err(Stop::failed(
                if unasked.is_some() {
                    FailureKind::Network
                } else {
                    FailureKind::Unsupported
                },
                unasked.unwrap_or_else(|| "没有支持此网页的插件".to_owned()),
            ));
        }
        self.step(flow, Step::Identifying);
        let noted = |mut failure: Failure| {
            if let Some(reason) = &unasked {
                failure.message = format!("{}（未能查询插件仓库：{reason}）", failure.message);
            }
            failure
        };
        let mut source = Source::new(task.spec.url.clone());
        source.preference = crate::preference::probe_preference(&settings);
        source.http.headers = self.effective_headers(task.id, &task.spec.url, &task.spec.headers);
        self.apply_task_cookies(task.id, &mut source);
        source.http.proxy = settings.proxy.clone();
        let identified = {
            let Some(Ok(_permit)) = flow
                .cancel
                .run_until_cancelled(self.prepare_permits.acquire())
                .await
            else {
                return Err(Stop::Cancelled);
            };
            self.engine.identify(&source).await
        };
        match identified {
            Ok(Resource::Playlist(probe)) => {
                Ok(self.hls_next(&task, probe, None, folder, &settings))
            }
            Ok(Resource::File(info)) => {
                self.file_or_torrent(flow, &task, info, None, folder, &settings)
                    .await
            }
            Ok(Resource::Page { .. }) => {
                let failure = noted(not_media());
                self.in_page(flow, &task, folder, &settings, failure, false)
                    .await
            }
            Err(error) if maybe_a_page(&error) => {
                let failure = noted(Failure::of(&error));
                self.in_page(flow, &task, folder, &settings, failure, false)
                    .await
            }
            Err(error) => {
                let direct = direct(&settings.proxy, &task.spec.url);
                Err(Stop::Failed(noted(Failure::of_identify(&error, direct))))
            }
        }
    }

    /// 等插件 `id` 不在安装或更新中，期间同步把步骤报为 [`Step::Installing`]。
    async fn wait_plugin(&self, flow: &Flow, id: &str) {
        let mut changes = self.plugins.changes();
        loop {
            changes.borrow_and_update();
            match self.plugins.state(id) {
                Some(PluginState::Installing(progress) | PluginState::Updating(progress)) => {
                    let (name, name_i18n) = self.plugins.name(id);
                    self.step(
                        flow,
                        Step::Installing {
                            plugin: id.to_owned(),
                            name,
                            name_i18n,
                            progress,
                        },
                    );
                }
                _ => return,
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// 认出文件 `info`（照 `source` 取的）之后：
    /// - 若为无固定长度的 HTTP-FLV 实时直播流，轻探测 `FLV\x01` 魔数后转入原生 HTTP-FLV 直播录制；
    /// - 可能是种子文件的（见 [`maybe_torrent`]）取回来，是种子就记下、转去取种子信息的那一路；
    /// - 其余按常规文件任务走。
    async fn file_or_torrent(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        info: FileInfo,
        origin: Option<Origin>,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        if crate::flv_live::is_http_flv_live_file(&info) {
            let target_url = origin
                .as_ref()
                .map_or_else(|| task.spec.url.clone(), |o| o.url.clone());
            let target_headers = match origin.as_ref() {
                Some(o) => self.effective_headers(task.id, &target_url, &o.headers),
                None => self.effective_headers(task.id, &target_url, &task.spec.headers),
            };
            let title = origin
                .as_ref()
                .and_then(|o| o.title.clone())
                .or_else(|| info.file_name.clone());
            self.step(flow, Step::Probing);
            match crate::flv_live::probe_http_flv(
                &target_url,
                &target_headers,
                &settings.proxy,
                title,
                &flow.cancel,
            )
            .await
            {
                Ok(probed) => {
                    return self.flv_live_next(flow, task, probed, origin, folder, settings);
                }
                Err(_) if flow.cancel.is_cancelled() => return Err(Stop::Cancelled),
                Err(_) => {
                    // 不是有效 FLV 流（如无 Content-Length 的普通文件），回退常规文件链路
                }
            }
        }
        if !maybe_torrent(&info) {
            return self.file_next(flow, task, info, origin, folder, settings);
        }
        let mut source = Source::new(
            origin
                .as_ref()
                .map_or_else(|| task.spec.url.clone(), |o| o.url.clone()),
        );
        source.http.headers = match origin.as_ref() {
            Some(o) => self.effective_headers(task.id, &source.url, &o.headers),
            None => self.effective_headers(task.id, &source.url, &task.spec.headers),
        };
        self.apply_task_cookies(task.id, &mut source);
        source.http.proxy = settings.proxy.clone();
        let fetched = match self.engine.fetch(&source, TORRENT_LIMIT).await {
            Ok(fetched) => fetched,
            Err(CoreError::ResponseTooLarge { .. }) => {
                return self.file_next(flow, task, info, origin, folder, settings);
            }
            Err(error) => return Err(Stop::Failed(Failure::of(&error))),
        };
        // 解析种子在阻塞线程上做（大种子有几 MB）
        let parsed = tokio::task::spawn_blocking(move || {
            let resume = torrent::torrent_from_file(&fetched.body)?;
            let hash = TorrentInfo::of(&resume)?.info_hash;
            Ok::<_, Error>((resume, hash))
        })
        .await
        .expect("读种子文件不会 panic，运行时关闭时本任务也一起丢弃");
        let Ok((resume, hash)) = parsed else {
            return self.file_next(flow, task, info, origin, folder, settings);
        };
        check_torrent_route(&task.proxy)?;
        let id = flow.id;
        {
            let mut store = lock(&self.store);
            self.live(flow)?;
            self.write_in(&mut store, |tx| {
                store::set_fetched_torrent(tx, id, &hash, &resume)
            })
            .map_err(|error| Stop::of(&error))?;
        }
        self.torrent(flow, task, folder, settings).await
    }

    /// 这一轮的任务（还没定下）、它的保存目录与此刻的设置（属于批次的子任务自动叠加批次偏好并免去开始前重复确认）。
    fn unsettled(&self, flow: &Flow) -> Result<(Task, PathBuf, Settings), Stop> {
        let task = self.get(flow.id).map_err(|error| Stop::of(&error))?;
        let folder = task
            .spec
            .pending()
            .expect("准备的只会是还没定下的任务")
            .folder
            .clone();
        let mut settings = self.settings().map_err(|error| Stop::of(&error))?;
        settings.proxy = task.proxy.effective(settings.proxy);
        if task.batch_id.is_some()
            && let Some(rule) = self.batch_rule(flow.id).map_err(|error| Stop::of(&error))?
        {
            settings.max_height = rule.max_height;
            settings.web_preference = rule.web_preference;
            settings.confirm_before_start = false;
        }
        Ok((task, folder, settings))
    }

    pub(super) fn adopt_or_ask(
        &self,
        flow: &Flow,
        task: &Task,
        mut choices: Asked,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        let Some((media, origin)) = choices.select_only_video() else {
            return Ok(Next::ask(choices));
        };
        let next =
            self.adopt_stream(flow, task, media.clone(), origin.clone(), folder, settings)?;
        let _store = lock(&self.store);
        self.live(flow)?;
        lock(&self.video_choices).insert(flow.id, choices);
        Ok(next)
    }

    /// 采用网页里找到的一条流：HLS 走 [`Shared::hls_next`]，直链视频文件走 [`Shared::file_next`] 并保留网页标题与请求头。
    pub(super) fn adopt_stream(
        &self,
        flow: &Flow,
        task: &Task,
        media: StreamMedia,
        origin: Origin,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        match media {
            StreamMedia::Web(resolved) => {
                self.rename(flow, task, naming::clean_title(&resolved.media.title))?;
                let mut resolved = (*resolved).clone();
                resolved.choices = crate::web::choices(&resolved.media, settings.web_preference);
                resolved.preferred =
                    crate::web::pick_preferred(&resolved.choices, settings.max_height);
                let mut next = self.web_next(task, folder, settings, resolved)?;
                match &mut next {
                    Next::Ask(asked) => asked.origin = Some(origin),
                    Next::Settle(draft) => draft.headers = origin.headers,
                    Next::ExpandToBatch(_) => unreachable!("web_next 不返回批量展开"),
                }
                Ok(next)
            }
            StreamMedia::Hls(probe) => {
                Ok(self.hls_next(task, probe, Some(origin), folder, settings))
            }
            StreamMedia::File(mut info) => {
                let mut origin = origin;
                if let Ok(tracks) = info.tracks {
                    let name = resolved_file_name(&info.info, Some(&origin), None);
                    let (stem, ext) = naming::split_extension(&name);
                    if tracks.audio_only() || !ext.is_some_and(naming::is_video_extension) {
                        let stem = if ext.is_some_and(|e| {
                            naming::is_video_extension(e) || e.eq_ignore_ascii_case("m4a")
                        }) {
                            stem
                        } else {
                            &name
                        };
                        let extension = if tracks.audio_only() { "m4a" } else { "mp4" };
                        info.info.file_name = Some(format!("{stem}.{extension}"));
                        origin.title = None;
                    }
                }
                self.file_next(flow, task, info.info, Some(origin), folder, settings)
            }
        }
    }

    /// 认出单个文件 `info`（请求头与可选网页标题照 `origin`，同 [`file_draft`]）之后：任务改叫文件名，设置了开始前确认
    /// 时停下确认，否则定下。
    pub(super) fn file_next(
        &self,
        flow: &Flow,
        task: &Task,
        info: FileInfo,
        origin: Option<Origin>,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        // 地址经过重定向时，最后的地址里才有真正的文件名；来自网页找流时保留网页标题；另存重下强制沿用原主名
        let suggested = self.ephemeral_filename(task.id);
        let preset = self.redownload_preset(task.id);
        let force_confirm = preset.as_ref().is_some_and(|p| p.force_confirm);
        let forced_name = preset.map(|p| p.custom_name);
        let name = forced_name
            .unwrap_or_else(|| resolved_file_name(&info, origin.as_ref(), suggested.as_deref()));
        let cat = settings.categories.classify_file(&name);
        self.rename(flow, task, name)?;
        Ok(if settings.confirm_before_start || force_confirm {
            Next::ask(Asked {
                origin,
                ..Asked::plain(Offer::Confirm(Recognized::File(Box::new(info))))
            })
        } else {
            let folder = categorized(task, folder, settings, cat);
            Next::Settle(Box::new(file_draft(
                task,
                &info,
                folder,
                origin.as_ref(),
                suggested.as_deref(),
            )))
        })
    }

    /// 认出 HTTP-FLV 实时直播流之后：开了开始前确认时停下让用户选容器/定时收尾，否则直接定稿开始录制。
    fn flv_live_next(
        &self,
        flow: &Flow,
        task: &Task,
        probed: crate::flv_live::FlvProbeInfo,
        origin: Option<Origin>,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        let title = origin
            .as_ref()
            .and_then(|o| o.title.as_deref())
            .or(probed.title.as_deref())
            .map(naming::clean_title)
            .filter(|s| !s.is_empty());
        if let Some(title) = title {
            self.rename(flow, task, title)?;
        }
        Ok(if settings.confirm_before_start {
            Next::ask(Asked {
                origin,
                ..Asked::plain(Offer::Confirm(Recognized::FlvLive(Box::new(probed))))
            })
        } else {
            let folder = categorized(task, folder, settings, crate::Category::Video);
            Next::Settle(Box::new(flv_live_draft(
                task,
                &probed,
                crate::FlvLiveContainer::Mp4,
                None,
                folder,
                origin.as_ref(),
            )))
        })
    }

    /// 当浏览器交接且自带鉴权凭据（Cookie / Authorization）的直接下载被 v3 插件匿名认领失败或建议装插件时，
    /// 尝试使用浏览器自带凭据直接识别并下载文件/流；识别不到具体文件或流时返回 `Ok(None)` 交回原插件流程。
    async fn try_direct_browser_auth_fallback(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Option<Next>, Stop> {
        if task.spec.source_browser.is_none() || self.saved_videos(flow.id).is_some() {
            return Ok(None);
        }
        let headers = self.effective_headers(task.id, &task.spec.url, &task.spec.headers);
        let has_auth = self.has_scoped_cookies(task.id)
            || self.has_extension_cookies(task.id)
            || headers.iter().any(|(name, value)| {
                (name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization"))
                    && !value.trim().is_empty()
            });
        if !has_auth {
            return Ok(None);
        }
        let mut source = Source::new(task.spec.url.clone());
        source.preference = crate::preference::probe_preference(settings);
        source.http.headers = headers;
        let scoped_cookies = self.apply_task_cookies(task.id, &mut source);
        source.http.proxy = settings.proxy.clone();
        let identified = {
            let Some(Ok(_permit)) = flow
                .cancel
                .run_until_cancelled(self.prepare_permits.acquire())
                .await
            else {
                return Err(Stop::Cancelled);
            };
            self.engine.identify(&source).await
        };
        match identified {
            Ok(Resource::File(info)) => {
                if crate::file::is_ambiguous_mime(info.content_type.as_deref()) {
                    match crate::file::sniff_ambiguous_html(
                        &source,
                        scoped_cookies.as_deref(),
                        &info,
                        &flow.cancel,
                    )
                    .await
                    {
                        Ok(true) => return Ok(None),
                        Ok(false) => {}
                        Err(_) if flow.cancel.is_cancelled() => return Err(Stop::Cancelled),
                        Err(_) => return Ok(None),
                    }
                }
                self.file_or_torrent(flow, task, info, None, folder, settings)
                    .await
                    .map(Some)
            }
            Ok(Resource::Playlist(probe)) => {
                Ok(Some(self.hls_next(task, probe, None, folder, settings)))
            }
            Ok(Resource::Page { .. }) => Ok(None),
            Err(_) if flow.cancel.is_cancelled() => Err(Stop::Cancelled),
            Err(_) => Ok(None),
        }
    }

    /// 交给插件 `plugin` 解析网页（各分支见模块说明）：插件在装或更新的等它完成，已损坏的停下等用户同意重装；给出
    /// 重定向的按 3.2 第 3 步处理；解析出格式后选画质（只有一档、又不要先确认时直接定下），是直播的见
    /// [`Shared::live_stream`]；要登录的开登录用的网页，登录好了带着新的 Cookie 再解析（见 [`Shared::login`]）；
    /// 插件不支持这个网址、给的是播放列表或没有能下的格式时转到网页里找流（[`Shared::in_page`]）。
    async fn resolve(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        folder: PathBuf,
        settings: &Settings,
        plugin: String,
    ) -> Result<Next, Stop> {
        let mut task = task.clone();
        let mut effective = self.effective_headers(task.id, &task.spec.url, &task.spec.headers);
        let mut tried_accounts: BTreeSet<String> = BTreeSet::new();
        let mut rejected_accounts: Vec<String> = Vec::new();
        let mut tried_anonymous = false;
        let mut fallback_to_other_active = false;
        let (output, resolved_account) = loop {
            if self.plugins.state(&plugin).is_some_and(|s| s.busy()) {
                self.wait_plugin(flow, &plugin).await;
            }
            if let Some(PluginState::Broken(reason)) = self.plugins.state(&plugin) {
                return Ok(Next::ask(Asked::plain(Offer::Components(
                    self.broken_offer(&plugin, reason),
                ))));
            }
            let Some(runner) = self.plugins.runner(&plugin) else {
                return Err(Stop::failed(
                    FailureKind::Plugin,
                    self.plugins.unavailable_reason(&plugin),
                ));
            };
            // 防跨插件账号上下文泄密：若未定稿任务预绑定了插件账号，核对其来源插件批次（或非批次单任务静态归属）是否仍与当前认领插件一致；
            // 一旦站点归属切换或原插件停用/卸载导致由另一插件接管，立即剥离原插件账号并清零落盘。
            if task.plugin_account.is_some() {
                let mismatched_source = if let Some(bid) = task.batch_id {
                    self.write(|tx| {
                        let mismatch = match crate::batch_store::get_batch(tx, bid)? {
                            Some(batch) => match &batch.source {
                                crate::BatchSource::Plugin { plugin_id, .. } => {
                                    plugin_id != &plugin
                                }
                                _ => true,
                            },
                            None => true,
                        };
                        if mismatch {
                            store::set_task_plugin_account(tx, flow.id, None)?;
                        }
                        Ok(mismatch)
                    })
                    .map_err(|error| Stop::of(&error))?
                } else {
                    let owner_matches = lock(&self.pending_account_owners)
                        .get(&flow.id)
                        .is_some_and(|owner| owner == &plugin)
                        || super::places::is_same_plugin_virtual_url(
                            Some(plugin.as_str()),
                            &task.spec.url,
                        );
                    if !owner_matches {
                        lock(&self.pending_account_owners).remove(&flow.id);
                        self.write(|tx| store::set_task_plugin_account(tx, flow.id, None))
                            .map_err(|error| Stop::of(&error))?;
                    }
                    !owner_matches
                };
                if mismatched_source {
                    task.plugin_account = None;
                }
            }
            let accounts = self
                .write(|tx| store::plugin_accounts(tx, &plugin))
                .map_err(|error| Stop::of(&error))?;
            if let Some(bound) = task.plugin_account.as_ref()
                && !accounts.iter().any(|a| &a.account_id == bound)
            {
                let wait = AccountWait {
                    plugin: plugin.clone(),
                    reason: solen_plugin::AccountReason::Expired,
                    target: AccountWaitTarget::Specific(bound.clone()),
                    message: String::new(),
                    prompt: Some(crate::AccountWaitPrompt::BoundAccountLoggedOut),
                };
                let offer = Offer::AccountRequired(self.build_account_offer(&wait, None));
                return Ok(Next::ask(Asked::account_required(offer, wait)));
            }
            let attempt_account = if let Some(bound) = task.plugin_account.as_ref()
                && !tried_accounts.contains(bound)
            {
                Some(bound.clone())
            } else {
                let default_active = accounts
                    .iter()
                    .find(|a| {
                        a.is_default
                            && a.state == PluginAccountState::Active
                            && !tried_accounts.contains(&a.account_id)
                    })
                    .map(|a| a.account_id.clone());
                if fallback_to_other_active {
                    default_active.or_else(|| {
                        accounts
                            .iter()
                            .find(|a| {
                                a.state == PluginAccountState::Active
                                    && !tried_accounts.contains(&a.account_id)
                            })
                            .map(|a| a.account_id.clone())
                    })
                } else {
                    // 5.4.2：新建未绑定任务首次解析仅使用当前 active 的默认账号；无有效默认账号时首轮先在匿名槽（None）尝试
                    default_active
                }
            };
            if attempt_account.is_none() && (!rejected_accounts.is_empty() || tried_anonymous) {
                let (reason, target, prompt) = if !rejected_accounts.is_empty() {
                    (
                        solen_plugin::AccountReason::Forbidden,
                        AccountWaitTarget::OtherAccount(rejected_accounts),
                        crate::AccountWaitPrompt::OtherAuthorizedAccountRequired,
                    )
                } else {
                    (
                        solen_plugin::AccountReason::Missing,
                        AccountWaitTarget::AnyAccount,
                        crate::AccountWaitPrompt::SignInRequired,
                    )
                };
                let wait = AccountWait {
                    plugin: plugin.clone(),
                    reason,
                    target,
                    message: String::new(),
                    prompt: Some(prompt),
                };
                let offer = Offer::AccountRequired(self.build_account_offer(&wait, None));
                return Ok(Next::ask(Asked::account_required(offer, wait)));
            }
            self.step(
                flow,
                Step::Resolving {
                    plugin: plugin.clone(),
                },
            );
            // 协议 3 声明了 claims.resolve_url 时优先走新契约：返回容器引用直接中止并引导走位置/浮层，
            // 绝不将容器链接误塞入下载队列或跌入内置网页变成「网页中未找到视频」假任务；
            // AccountRequired / Broken 等错误统一汇入下方原分支，保留多账号轮转与登录/损坏引导。
            let mut v3_outcome_override: Option<Result<PluginResolved, PluginError>> = None;
            if runner.plugin().manifest.protocol >= solen_plugin::PROTOCOL_V3
                && runner
                    .plugin()
                    .manifest
                    .ops
                    .contains(&solen_plugin::Op::ClaimsResolveUrl)
            {
                let route_proxy = task.proxy.effective(settings.proxy.clone());
                let proxy_url = super::resolve::proxy_url_for(&route_proxy, &task.spec.url)
                    .map_err(|error| Stop::Failed(Failure::of_plugin(&error)))?;
                let v3_outcome = {
                    let Some(Ok(_permit)) = flow
                        .cancel
                        .run_until_cancelled(self.prepare_permits.acquire())
                        .await
                    else {
                        return Err(Stop::Cancelled);
                    };
                    if let Err(err) = self.plugins.ensure_runtimes().await {
                        Err(err)
                    } else {
                        runner
                            .resolve_url(
                                &task.spec.url,
                                attempt_account.as_deref(),
                                proxy_url.as_ref(),
                                &flow.cancel,
                            )
                            .await
                    }
                };
                match v3_outcome {
                    Ok(solen_plugin::ResolveUrlOutput::Open(_)) => {
                        return Err(Stop::failed(
                            FailureKind::Unsupported,
                            "此链接指向目录、频道或合集容器，请通过搜索与粘贴浮层打开位置浏览并选择文件",
                        ));
                    }
                    Ok(solen_plugin::ResolveUrlOutput::Download(mut items)) => {
                        if items.len() == 1 {
                            let item = items.remove(0);
                            let (_, secret_headers) =
                                crate::browser::split_sensitive_headers(&item.headers);
                            if !secret_headers.is_empty() {
                                self.write(|tx| store::mark_private(tx, flow.id))
                                    .map_err(|error| Stop::of(&error))?;
                                // 仅做内存敏感标记占位，完整头交由 follow_plugin_redirect 在跨源合并后统一拆分入 ephemeral_headers，
                                // 避免提前剥离导致跨源重定向清空敏感头或未清理旧扩展 Cookie。
                                lock(&self.ephemeral_headers).entry(flow.id).or_default();
                            }
                            v3_outcome_override =
                                Some(Ok(PluginResolved::Redirect(solen_plugin::Redirect {
                                    url: item.url,
                                    headers: item.headers,
                                    expected_checksum: item.expected_checksum,
                                })));
                        } else {
                            let entries = items
                                .into_iter()
                                .map(|item| solen_plugin::Entry {
                                    url: Some(item.url),
                                    id: item.id,
                                    title: item.title,
                                    duration: item.duration,
                                    size: item.size,
                                    expected_checksum: item.expected_checksum,
                                })
                                .collect();
                            v3_outcome_override = Some(Ok(PluginResolved::Entries(entries)));
                        }
                    }
                    Err(PluginError::Unsupported(_))
                        if runner
                            .plugin()
                            .manifest
                            .ops
                            .contains(&solen_plugin::Op::Resolve) =>
                    {
                        // 仅当插件同时声明旧 resolve 时继续回退
                    }
                    Err(error) => {
                        v3_outcome_override = Some(Err(error));
                    }
                }
            }
            let used_v3_resolve_url = v3_outcome_override.is_some();
            let outcome = if let Some(v3_res) = v3_outcome_override {
                v3_res
            } else {
                let resolving = self
                    .resolving_with(
                        runner,
                        task.spec.url.clone(),
                        &effective,
                        flow.cancel.clone(),
                        super::resolve::ResolveOptions {
                            task_id: Some(task.id),
                            account_id: attempt_account.clone(),
                            preference: settings.web_preference,
                            max_height: settings.max_height,
                            route: task.proxy.clone(),
                        },
                    )
                    .map_err(|error| Stop::of(&error))?;
                let Some(Ok(_permit)) = flow
                    .cancel
                    .run_until_cancelled(self.prepare_permits.acquire())
                    .await
                else {
                    return Err(Stop::Cancelled);
                };
                resolving.await
            };
            match outcome {
                Ok(output) => break (output, attempt_account),
                Err(PluginError::Cancelled) => return Err(Stop::Cancelled),
                Err(PluginError::Unsupported(_)) => {
                    return self
                        .in_page(flow, &task, folder, settings, not_media(), false)
                        .await;
                }
                Err(PluginError::Broken(reason)) => {
                    return Ok(Next::ask(Asked::plain(Offer::Components(
                        self.broken_offer(&plugin, reason),
                    ))));
                }
                Err(PluginError::AccountRequired {
                    reason,
                    account_id: _,
                    message,
                }) => {
                    // 严格以宿主本轮实际传入的 attempt_account 为准，禁止不可信插件返回的 account_id 破坏轮转收敛性
                    let used = attempt_account;
                    let used_was_anonymous = used.is_none();
                    if used_was_anonymous {
                        tried_anonymous = true;
                    }
                    if let Some(ref acc) = used {
                        tried_accounts.insert(acc.clone());
                    }
                    let has_untried_active = || -> Result<bool, Stop> {
                        Ok(self
                            .write(|tx| store::plugin_accounts(tx, &plugin))
                            .map_err(|error| Stop::of(&error))?
                            .into_iter()
                            .any(|a| {
                                a.state == PluginAccountState::Active
                                    && !tried_accounts.contains(&a.account_id)
                            }))
                    };
                    let target = match reason {
                        solen_plugin::AccountReason::Missing => {
                            if let Some(ref acc) = used
                                && task.plugin_account.as_deref() == Some(acc.as_str())
                            {
                                AccountWaitTarget::Specific(acc.clone())
                            } else if used.is_none() && has_untried_active()? {
                                fallback_to_other_active = true;
                                continue;
                            } else {
                                AccountWaitTarget::AnyAccount
                            }
                        }
                        solen_plugin::AccountReason::Expired => {
                            if let Some(acc) = used {
                                self.write(|tx| {
                                    store::mark_plugin_account_expired(tx, &plugin, &acc)
                                })
                                .map_err(|error| Stop::of(&error))?;
                                self.plugin_changed(&plugin);
                                if task.plugin_account.as_deref() == Some(acc.as_str()) {
                                    AccountWaitTarget::Specific(acc)
                                } else if has_untried_active()? {
                                    fallback_to_other_active = true;
                                    continue;
                                } else {
                                    AccountWaitTarget::AnyAccount
                                }
                            } else if has_untried_active()? {
                                fallback_to_other_active = true;
                                continue;
                            } else {
                                AccountWaitTarget::AnyAccount
                            }
                        }
                        solen_plugin::AccountReason::Forbidden => {
                            if let Some(acc) = used
                                && !rejected_accounts.iter().any(|r| r == &acc)
                            {
                                rejected_accounts.push(acc);
                            }
                            if task.plugin_account.is_some() {
                                lock(&self.pending_account_owners).remove(&flow.id);
                                self.write(|tx| store::set_task_plugin_account(tx, flow.id, None))
                                    .map_err(|error| Stop::of(&error))?;
                                task.plugin_account = None;
                            }
                            // 5.5：若插件下还有尚未尝试过的 active 账号，自动继续轮询尝试；全部无权才停在 OtherAccount / AnyAccount
                            if has_untried_active()? {
                                fallback_to_other_active = true;
                                continue;
                            }
                            if rejected_accounts.is_empty() {
                                AccountWaitTarget::AnyAccount
                            } else {
                                AccountWaitTarget::OtherAccount(rejected_accounts)
                            }
                        }
                    };
                    let prompt = message.trim().is_empty().then_some(match &target {
                        AccountWaitTarget::OtherAccount(_) => {
                            crate::AccountWaitPrompt::OtherAuthorizedAccountRequired
                        }
                        AccountWaitTarget::AnyAccount | AccountWaitTarget::Specific(_) => {
                            crate::AccountWaitPrompt::SignInRequired
                        }
                    });
                    if used_v3_resolve_url
                        && used_was_anonymous
                        && let Some(direct_next) = self
                            .try_direct_browser_auth_fallback(flow, &task, folder.clone(), settings)
                            .await?
                    {
                        return Ok(direct_next);
                    }
                    let wait = AccountWait {
                        plugin: plugin.clone(),
                        reason,
                        target,
                        message,
                        prompt,
                    };
                    let offer = Offer::AccountRequired(self.build_account_offer(&wait, None));
                    return Ok(Next::ask(Asked::account_required(offer, wait)));
                }
                Err(error @ PluginError::Login(_)) => {
                    if used_v3_resolve_url
                        && attempt_account.is_none()
                        && let Some(direct_next) = self
                            .try_direct_browser_auth_fallback(flow, &task, folder.clone(), settings)
                            .await?
                    {
                        return Ok(direct_next);
                    }
                    let failure = Failure::of_plugin(&error);
                    (task, effective) = self.login(flow, &task, settings, failure, &plugin).await?;
                }
                Err(
                    error @ (PluginError::Drm(_)
                    | PluginError::Geo(_)
                    | PluginError::Blocked(_)
                    | PluginError::RateLimited(_)
                    | PluginError::Unavailable(_)),
                ) => {
                    return Err(Stop::Failed(Failure::of_plugin(&error)));
                }
                Err(error) => {
                    if used_v3_resolve_url
                        && attempt_account.is_none()
                        && let Some(direct_next) = self
                            .try_direct_browser_auth_fallback(flow, &task, folder.clone(), settings)
                            .await?
                    {
                        return Ok(direct_next);
                    }
                    return Err(Stop::Failed(Failure::of_plugin(&error)));
                }
            }
        };

        let resolved = match output {
            PluginResolved::Entries(entries) => {
                if task.batch_id.is_some() {
                    return Err(Stop::failed(
                        FailureKind::Unsupported,
                        "多条目合集请使用单条媒体地址",
                    ));
                }
                if self.saved_videos(flow.id).is_some() {
                    return Err(Stop::failed(
                        FailureKind::Unsupported,
                        "插件返回的是合集列表，而非单个视频",
                    ));
                }
                if entries.is_empty() {
                    return Err(Stop::failed(FailureKind::Unsupported, "未找到可下载的条目"));
                }
                let source_name = self.resolve_plugin_source_name(&plugin, "");
                let title = Some(task.spec.title.clone()).filter(|t| !t.trim().is_empty());
                let outcome = self
                    .verify_plugin_entries(
                        super::plugin_accounts::PluginEntriesMeta {
                            plugin_id: &plugin,
                            source_name: &source_name,
                            title,
                            account_id: resolved_account.as_deref(),
                            context: "resolve",
                        },
                        entries,
                        &flow.cancel,
                    )
                    .await
                    .map_err(|error| match error {
                        PluginError::Cancelled => Stop::Cancelled,
                        other => Stop::Failed(Failure::of_plugin(&other)),
                    })?;
                let source_page = task
                    .spec
                    .openable_source_page()
                    .or_else(|| {
                        matches!(task.spec.url.scheme(), "http" | "https").then_some(&task.spec.url)
                    })
                    .map(crate::task::strip_url_userinfo);
                let auto_categorize = task.spec.pending().is_some_and(|p| p.auto_categorize);
                let incognito = self.is_ephemeral(task.id);
                let draft = self
                    .plugin_batch_draft(
                        outcome,
                        super::batches::PluginBatchOrigin {
                            source_browser: task.spec.source_browser,
                            source_page,
                            folder: &folder,
                            auto_categorize,
                            incognito,
                            proxy: task.proxy.clone(),
                            created_at: super::unix_now(),
                        },
                    )
                    .map_err(|error| Stop::of(&error))?;
                return Ok(Next::ExpandToBatch(Box::new(draft)));
            }
            PluginResolved::Redirect(redirect) => {
                if let Some(previous) = self.saved_videos(flow.id) {
                    return self
                        .redirect_video(&task, settings, plugin, redirect, previous, &effective)
                        .await;
                }
                return self
                    .follow_plugin_redirect(flow, &task, redirect, folder, settings)
                    .await;
            }
            PluginResolved::Media(resolved) => *resolved,
        };

        if matches!(resolved.media.live, Live::Now | Live::Processing) {
            return self
                .live_stream(flow, &task, &resolved, folder, settings)
                .await;
        }
        if resolved.media.live == Live::Upcoming {
            return Err(Stop::failed(
                FailureKind::WebGone,
                "直播尚未开始，请开播后重试",
            ));
        }
        if resolved.choices.is_empty() {
            let failure = Failure {
                kind: FailureKind::Unsupported,
                message: format!(
                    "没有可下载的格式：{}",
                    no_choice_reason(&resolved.media, resolved.freshness.as_ref())
                ),
                detail: None,
            };
            return self
                .in_page(flow, &task, folder, settings, failure, false)
                .await;
        }
        if let Some(mut previous) = self.saved_videos(flow.id) {
            if !resolved
                .choices
                .iter()
                .any(|choice| choice.video.is_some() && !choice.is_generic_asset())
            {
                return Err(Stop::failed(FailureKind::Unsupported, "插件未提供视频"));
            }
            previous.append_videos(Asked::web_video(&task, Box::new(resolved), effective))?;
            return Ok(Next::ask(previous));
        }
        self.rename(flow, &task, naming::clean_title(&resolved.media.title))?;
        let task = if let Some(expected) = resolved
            .media
            .expected_checksum
            .as_deref()
            .and_then(solen_plugin::protocol::normalize_expected_checksum)
        {
            let (updated, changed) = {
                let mut store = lock(&self.store);
                self.live(flow)?;
                self.write_in(&mut store, |tx| {
                    let current = store::get(tx, flow.id)?.ok_or(Error::NotFound(flow.id))?;
                    if current.expected_checksum.is_none() {
                        store::set_expected_checksum(tx, flow.id, Some(&expected))?;
                        let next = store::get(tx, flow.id)?.ok_or(Error::NotFound(flow.id))?;
                        Ok((next, true))
                    } else {
                        Ok((current, false))
                    }
                })
                .map_err(|error| Stop::of(&error))?
            };
            if changed {
                self.events.send(Event::Changed {
                    task: Box::new(updated.clone()),
                });
            }
            updated
        } else {
            task
        };
        self.web_next(&task, folder, settings, resolved)
    }

    fn web_next(
        &self,
        task: &Task,
        folder: PathBuf,
        settings: &Settings,
        resolved: Resolved,
    ) -> Result<Next, Stop> {
        let batch_rule = if task.batch_id.is_some() {
            self.batch_rule(task.id).map_err(|e| Stop::of(&e))?
        } else {
            None
        };
        if let Some(rule) = &batch_rule {
            let chosen = if rule.audio_only {
                resolved
                    .choices
                    .iter()
                    .position(|c| c.video.is_none() && c.audio.is_some())
                    .unwrap_or(resolved.preferred)
            } else {
                resolved.preferred
            };
            let option = &resolved.choices[chosen];
            let cat = settings.categories.classify_web(option);
            let folder = categorized(task, folder, settings, cat);
            let mut draft = web_draft(task, &resolved, chosen, folder);
            let ui_lang = settings.language.unwrap_or_else(crate::Language::system);
            let sub_indices = default_web_subtitles(
                &resolved,
                chosen,
                ui_lang,
                &settings.required_subtitle_languages,
            );
            if !sub_indices.is_empty()
                && let Ok(specs) = web_subtitle_specs(&resolved, &sub_indices)
            {
                let _ =
                    apply_web_subtitles(&mut draft, specs, crate::SubtitleDelivery::Embed, true);
            }
            return Ok(Next::Settle(Box::new(draft)));
        }
        if let Some((want_audio_only, _)) = self.redownload_preset(task.id).and_then(|p| p.web_mode)
            && !settings.confirm_before_start
            && want_audio_only
            && let Some(audio_idx) = resolved
                .choices
                .iter()
                .position(|c| c.video.is_none() && c.audio.is_some())
        {
            let folder = categorized(task, folder, settings, crate::Category::Audio);
            return Ok(Next::Settle(Box::new(web_draft(
                task, &resolved, audio_idx, folder,
            ))));
        }
        // 仅有 1 档混流视频及由其合成的无损音频提取项时，未开开始前确认也视为单档直接开始
        let single_video_only = resolved.choices.len() == 1
            || (resolved.choices.len() == 2
                && resolved.choices[0].video.is_some()
                && resolved.choices[1].video.is_none()
                && resolved.choices[1]
                    .audio
                    .as_ref()
                    .is_some_and(|key| key.video.maybe()));
        let has_sized_video = resolved
            .choices
            .iter()
            .any(|c| c.video.is_some() && c.short_side().is_some());
        let req_check = resolve_required_web_tracks(
            &resolved,
            resolved.preferred,
            &settings.required_audio_languages,
            &settings.required_subtitle_languages,
        );
        let auto_pick = !settings.confirm_before_start
            && !req_check.has_missing()
            && (single_video_only || (settings.max_height.is_some() && has_sized_video));
        Ok(if auto_pick {
            let option = &resolved.choices[resolved.preferred];
            let cat = settings.categories.classify_web(option);
            let folder = categorized(task, folder, settings, cat);
            let mut draft = web_draft(task, &resolved, resolved.preferred, folder);
            let ui_lang = settings.language.unwrap_or_else(crate::Language::system);
            let sub_indices = default_web_subtitles(
                &resolved,
                resolved.preferred,
                ui_lang,
                &settings.required_subtitle_languages,
            );
            if !sub_indices.is_empty()
                && let Ok(specs) = web_subtitle_specs(&resolved, &sub_indices)
            {
                let _ =
                    apply_web_subtitles(&mut draft, specs, crate::SubtitleDelivery::Embed, true);
            }
            Next::Settle(Box::new(draft))
        } else {
            Next::ask(Asked::plain(Offer::WebQuality(Box::new(resolved))))
        })
    }

    /// 处理插件 `resolve` 返回的 `redirect`（仅放行 `http`、`https`、`magnet`，其余按插件故障报错）：
    /// 磁力链接更新任务地址与信息哈希后转入种子流程；`http(s)` 地址合并附加请求头后按第 3 步直接探测。
    async fn follow_plugin_redirect(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        redirect: Redirect,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        let target = Url::parse(&redirect.url).map_err(|error| {
            Stop::failed(
                FailureKind::Plugin,
                format!("插件返回的重定向地址无效（{}）：{error}", redirect.url),
            )
        })?;
        if !matches!(target.scheme(), "http" | "https" | "magnet") {
            return Err(Stop::failed(
                FailureKind::Plugin,
                format!("插件返回了不允许的重定向协议：{}", target.scheme()),
            ));
        }
        for (name, value) in &redirect.headers {
            check_option_header(name, value).map_err(|reason| {
                Stop::failed(
                    FailureKind::Plugin,
                    format!("插件返回的请求头无效（{name}）：{reason}"),
                )
            })?;
        }
        if target.scheme() == "magnet" {
            check_torrent_route(&task.proxy)?;
            let info_hash = solen_torrent::magnet_id(target.as_str()).map_err(|error| {
                Stop::failed(
                    FailureKind::Plugin,
                    format!("插件返回的磁力链接无效：{error}"),
                )
            })?;
            let id = flow.id;
            self.remove_extension_cookies(id);
            let updated = {
                let mut store = lock(&self.store);
                self.live(flow)?;
                self.write_in(&mut store, |tx| {
                    store::set_redirected_magnet(tx, id, &target, info_hash.as_str())?;
                    store::get(tx, id)?.ok_or(Error::NotFound(id))
                })
                .map_err(|error| Stop::of(&error))?
            };
            self.events.send(Event::Changed {
                task: Box::new(updated.clone()),
            });
            return self.torrent(flow, &updated, folder, settings).await;
        }

        let id = flow.id;
        let persistent_base = self.persistent_base_headers(id, &task.spec.headers);
        let persistent_merged =
            merge_redirect_headers(&task.spec.url, &target, &persistent_base, &redirect.headers);
        let is_ephemeral = self.is_ephemeral(id);
        let stored_merged = if is_ephemeral {
            let (safe, secret) = crate::browser::split_sensitive_headers(&persistent_merged);
            lock(&self.ephemeral_headers).insert(id, secret);
            safe
        } else {
            persistent_merged.clone()
        };
        if redirect
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        {
            self.remove_extension_cookies(id);
        } else {
            self.retain_extension_cookies_for_url(id, &target);
        }
        let request_merged = self.effective_headers(id, &target, &stored_merged);
        let updated = {
            let mut store = lock(&self.store);
            self.live(flow)?;
            self.write_in(&mut store, |tx| {
                store::set_redirected_url(tx, id, &target, &stored_merged)?;
                let current = store::get(tx, id)?.ok_or(Error::NotFound(id))?;
                if current.expected_checksum.is_none()
                    && let Some(expected) = redirect
                        .expected_checksum
                        .as_deref()
                        .and_then(solen_plugin::protocol::normalize_expected_checksum)
                {
                    store::set_expected_checksum(tx, id, Some(&expected))?;
                    return store::get(tx, id)?.ok_or(Error::NotFound(id));
                }
                Ok(current)
            })
            .map_err(|error| Stop::of(&error))?
        };
        self.events.send(Event::Changed {
            task: Box::new(updated.clone()),
        });
        self.step(flow, Step::Identifying);
        let mut source = Source::new(target.clone());
        source.preference = crate::preference::probe_preference(settings);
        source.http.headers = request_merged;
        self.apply_task_cookies(id, &mut source);
        source.http.proxy = settings.proxy.clone();
        match self.engine.identify(&source).await {
            Ok(Resource::Playlist(probe)) => {
                Ok(self.hls_next(&updated, probe, None, folder, settings))
            }
            Ok(Resource::File(info)) => {
                self.file_or_torrent(flow, &updated, info, None, folder, settings)
                    .await
            }
            Ok(Resource::Page { .. }) => {
                self.in_page(flow, &updated, folder, settings, not_media(), false)
                    .await
            }
            Err(error) if maybe_a_page(&error) => {
                self.in_page(flow, &updated, folder, settings, Failure::of(&error), false)
                    .await
            }
            Err(error) => {
                let is_direct = direct(&settings.proxy, &target);
                Err(Stop::Failed(Failure::of_identify(&error, is_direct)))
            }
        }
    }

    /// 按序探测直播清单候选，返回首个探测成功的流；
    /// `require_live` 为真时跳过非直播清单（`!probe.live`），避免静默选到垫片或触发 `KindMismatch`；
    /// 探测前校验插件给出的请求头合法性，且仅当候选未显式携带 `Cookie` 时补入与目标流匹配的扩展内存 Cookie。
    pub(super) async fn probe_live_candidates(
        &self,
        task_id: TaskId,
        formats: &[Format],
        proxy: &Proxy,
        settings: &Settings,
        require_live: bool,
        cancel: &CancellationToken,
    ) -> Result<ProbedLiveStream, LiveProbeError> {
        let candidates = live_candidates(formats, settings.max_height);
        if candidates.is_empty() {
            return Err(LiveProbeError::Empty);
        }
        let mut first_core_error: Option<CoreError> = None;
        let mut first_header_error: Option<String> = None;
        let mut saw_non_live = false;
        for format in candidates {
            let Ok(url) = Url::parse(&format.url) else {
                continue;
            };
            let mut headers = format.headers.clone();
            headers.extend(
                format
                    .cookie
                    .as_ref()
                    .map(|cookie| ("Cookie".to_owned(), cookie.clone())),
            );
            let bad_header = headers.iter().find_map(|(name, value)| {
                check_option_header(name, value)
                    .err()
                    .map(|reason| format!("插件返回的请求头无效（{name}）：{reason}"))
            });
            if let Some(reason) = bad_header {
                if first_header_error.is_none() {
                    first_header_error = Some(reason);
                }
                continue;
            }
            let probe_headers = if headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            {
                headers.clone()
            } else {
                self.with_extension_cookies_for_url(task_id, &url, &headers)
            };
            let mut source = Source::new(url.clone());
            source.preference = crate::preference::probe_preference(settings);
            source.http.headers = probe_headers;
            source.http.proxy = proxy.clone();
            let probed = cancel.run_until_cancelled(self.engine.probe(&source)).await;
            let Some(result) = probed else {
                return Err(LiveProbeError::Cancelled);
            };
            match result {
                Ok(probe) if require_live && !probe.live => {
                    saw_non_live = true;
                }
                Ok(probe) => {
                    return Ok(ProbedLiveStream {
                        url,
                        headers,
                        probe,
                    });
                }
                Err(error) => {
                    if first_core_error.is_none() {
                        first_core_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_core_error {
            Err(LiveProbeError::Core(error))
        } else if saw_non_live {
            Err(LiveProbeError::NotLive)
        } else if let Some(reason) = first_header_error {
            Err(LiveProbeError::InvalidHeaders(reason))
        } else {
            Err(LiveProbeError::Empty)
        }
    }

    /// 按序探测插件返回的 HTTP-FLV 直播流候选，返回首个探测成功并验证为合法 FLV 头的流。
    pub(super) async fn probe_flv_live_candidates(
        &self,
        task_id: TaskId,
        formats: &[Format],
        proxy: &Proxy,
        settings: &Settings,
        title: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(Url, Vec<(String, String)>, crate::flv_live::FlvProbeInfo), Failure> {
        let candidates = flv_live_candidates(formats, settings.max_height);
        let mut first_error: Option<Failure> = None;
        for format in candidates {
            let Ok(url) = Url::parse(&format.url) else {
                continue;
            };
            let mut headers = format.headers.clone();
            headers.extend(
                format
                    .cookie
                    .as_ref()
                    .map(|cookie| ("Cookie".to_owned(), cookie.clone())),
            );
            if headers
                .iter()
                .any(|(name, value)| check_option_header(name, value).is_err())
            {
                continue;
            }
            let probe_headers = if headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            {
                headers.clone()
            } else {
                self.with_extension_cookies_for_url(task_id, &url, &headers)
            };
            match crate::flv_live::probe_http_flv(
                &url,
                &probe_headers,
                proxy,
                title.map(str::to_owned),
                cancel,
            )
            .await
            {
                Ok(probed) => return Ok((url, headers, probed)),
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(err);
                    }
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
        Err(first_error.unwrap_or_else(|| Failure {
            kind: FailureKind::Unsupported,
            message: "直播没有可直接录制的 HLS、DASH 或 HTTP-FLV 流".to_owned(),
            detail: None,
        }))
    }

    /// 插件解析出的是直播（正在播，或回放还在处理）：
    /// 优先按画质偏好探测 HLS / DASH 直播清单；若无可用清单但存在 HTTP-FLV 直播候选，则无缝接管为原生 HTTP-FLV 直播录制；
    /// 仍无可用流时转交内置网页找流。
    async fn live_stream(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        resolved: &Resolved,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        let has_hls_or_dash =
            !live_candidates(&resolved.media.formats, settings.max_height).is_empty();
        let has_flv = !flv_live_candidates(&resolved.media.formats, settings.max_height).is_empty();
        if !has_hls_or_dash && !has_flv {
            let failure = Failure {
                kind: FailureKind::Unsupported,
                message: "直播没有可直接录制的 HLS、DASH 或 HTTP-FLV 流".to_owned(),
                detail: None,
            };
            return self
                .in_page(flow, task, folder, settings, failure, false)
                .await;
        }
        self.step(flow, Step::Probing);
        let proxy = task.proxy.effective(settings.proxy.clone());
        let require_live = resolved.media.live == Live::Now;
        let title = naming::clean_title(&resolved.media.title);

        if has_hls_or_dash {
            match self
                .probe_live_candidates(
                    task.id,
                    &resolved.media.formats,
                    &proxy,
                    settings,
                    require_live,
                    &flow.cancel,
                )
                .await
            {
                Ok(ProbedLiveStream {
                    url,
                    headers,
                    probe,
                }) => {
                    let origin = Origin {
                        url,
                        headers,
                        title: (!title.is_empty()).then_some(title.clone()),
                        quality: Some((settings.web_preference, settings.max_height)),
                    };
                    if let Some(previous) = self.saved_videos(flow.id) {
                        return previous.with_video(
                            StreamSource::Plugin(resolved.plugin.clone()),
                            origin,
                            Ok(StreamMedia::Hls(Box::new(probe))),
                        );
                    }
                    self.rename(flow, task, title)?;
                    return Ok(self.hls_next(
                        task,
                        Box::new(probe),
                        Some(origin),
                        folder,
                        settings,
                    ));
                }
                Err(LiveProbeError::Cancelled) => return Err(Stop::Cancelled),
                Err(_) if has_flv => {
                    // HLS/DASH 候选不可用时继续尝试 HTTP-FLV 直播候选
                }
                Err(LiveProbeError::Core(error)) if maybe_a_page(&error) => {
                    return self
                        .in_page(flow, task, folder, settings, Failure::of(&error), false)
                        .await;
                }
                Err(LiveProbeError::Core(error)) => {
                    return Err(Stop::Failed(Failure::of(&error)));
                }
                Err(LiveProbeError::InvalidHeaders(reason)) => {
                    return Err(Stop::failed(FailureKind::Plugin, reason));
                }
                Err(LiveProbeError::NotLive) => {
                    return Err(Stop::failed(
                        FailureKind::WebGone,
                        "主播当前未开播或直播已结束",
                    ));
                }
                Err(LiveProbeError::Empty) => {
                    let failure = Failure {
                        kind: FailureKind::Unsupported,
                        message: "直播没有可直接录制的 HLS、DASH 或 HTTP-FLV 流".to_owned(),
                        detail: None,
                    };
                    return self
                        .in_page(flow, task, folder, settings, failure, false)
                        .await;
                }
            }
        }

        // HTTP-FLV 直播流候选探测
        match self
            .probe_flv_live_candidates(
                task.id,
                &resolved.media.formats,
                &proxy,
                settings,
                (!title.is_empty()).then_some(title.as_str()),
                &flow.cancel,
            )
            .await
        {
            Ok((url, headers, probed)) => {
                let origin = Origin {
                    url,
                    headers,
                    title: (!title.is_empty()).then_some(title),
                    quality: Some((settings.web_preference, settings.max_height)),
                };
                self.flv_live_next(flow, task, probed, Some(origin), folder, settings)
            }
            Err(_) if flow.cancel.is_cancelled() => Err(Stop::Cancelled),
            Err(failure) => {
                self.in_page(flow, task, folder, settings, failure, false)
                    .await
            }
        }
    }

    /// 种子：续传数据已存着（种子文件转成的、从任务的地址取回的，或上次取到的）时用它，没有时磁力链接去取、取到即存下；有两个以上文件时
    /// 停下选文件，只有一个时直接定下（或先确认）。
    async fn torrent(
        self: &Arc<Self>,
        flow: &Flow,
        task: &Task,
        folder: PathBuf,
        settings: &Settings,
    ) -> Result<Next, Stop> {
        let id = flow.id;
        let stored = self
            .write(|tx| store::pending_torrent(tx, id))
            .map_err(|error| Stop::of(&error))?;
        let resume = match stored {
            Some(resume) => resume,
            None => {
                self.step(flow, Step::Metadata(MetadataProgress::default()));
                let mut fetch = self
                    .fetch_metadata(task.spec.url.to_string())
                    .map_err(|error| Stop::of(&error))?;
                let resume = loop {
                    tokio::select! {
                        fetched = &mut fetch.resume => break fetched,
                        Ok(()) = fetch.progress.changed() => {
                            let progress = fetch.progress.borrow_and_update().clone();
                            self.step(flow, Step::Metadata(progress));
                        }
                    }
                };
                let resume = resume
                    .expect("取种子信息不会 panic，运行时关闭时本任务也一起丢弃")
                    .map_err(|error| Stop::of(&error))?;
                self.write(|tx| store::set_pending_torrent(tx, id, &resume))
                    .map_err(|error| Stop::of(&error))?;
                resume
            }
        };
        // 解析整个续传数据（大种子有几 MB），在阻塞线程上做
        let parsed = resume.clone();
        let info = tokio::task::spawn_blocking(move || TorrentInfo::of(&parsed))
            .await
            .expect("读种子信息不会 panic，运行时关闭时本任务也一起丢弃")
            .map_err(|error| Stop::failed(FailureKind::Malformed, error.to_string()))?;
        self.rename(flow, task, naming::clean_title(&info.name))?;
        let in_batch = task.batch_id.is_some()
            && self
                .batch_rule(task.id)
                .map_err(|e| Stop::of(&e))?
                .is_some();
        if !in_batch && info.files.len() >= 2 {
            let pikpak = self
                .cloud_plugins()
                .iter()
                .any(|p| p.ready && p.schemes.contains(&solen_plugin::CloudScheme::Magnet));
            return Ok(Next::ask(Asked::plain(Offer::Files {
                info: Box::new(info),
                pikpak,
            })));
        }
        Ok(if settings.confirm_before_start {
            Next::ask(Asked::plain(Offer::Confirm(Recognized::Torrent(Box::new(
                info,
            )))))
        } else {
            let all = info.files.iter().map(|file| file.index).collect();
            let folder = categorized(task, folder, settings, crate::Category::Torrent);
            Next::Settle(Box::new(torrent_draft(task, resume, all, folder)))
        })
    }

    /// 都定了：照 `draft` 取名、定任务目录，把任务定下并开始（或进入排队）；命中重名询问时返回 `Ok(Some(Asked))`。
    async fn settle(
        self: &Arc<Self>,
        flow: &Flow,
        mut draft: Draft,
    ) -> Result<Option<Asked>, Stop> {
        self.step(flow, Step::Starting);
        if let Some(preset) = lock(&self.redownload_presets).remove(&flow.id) {
            apply_preset(&mut draft, preset);
        }
        let original = draft.clone();
        let batch_rule = if self.get(flow.id).is_ok_and(|t| t.batch_id.is_some()) {
            self.batch_rule(flow.id).map_err(|e| Stop::of(&e))?
        } else {
            None
        };
        let settled = self
            .establish(draft, batch_rule.as_ref(), |established| {
                self.settle_and_start(flow, established)
            })
            .await;
        match settled {
            Ok(super::EstablishOutcome::Settled) => Ok(None),
            Ok(super::EstablishOutcome::Duplicate(offer)) => Ok(Some(Asked {
                offer: Offer::Duplicate(offer),
                origin: None,
                streams: Vec::new(),
                frames: Vec::new(),
                login: None,
                pending_draft: Some(Box::new(original)),
                account_wait: None,
            })),
            Err(_) if flow.cancel.is_cancelled() => Err(Stop::Cancelled),
            Err(error) => Err(Stop::of(&error)),
        }
    }

    /// 把这一轮的任务定下为 `spec`（任务目录 `work_dir`、BT 的续传数据 `resume`）并开始或进入排队。
    fn settle_and_start(
        self: &Arc<Self>,
        flow: &Flow,
        established: super::Established<'_>,
    ) -> Result<Task, Error> {
        let super::Established {
            spec,
            work_dir,
            resume,
            overwrite,
            renamed_from,
            plugin_account,
        } = established;
        let id = flow.id;
        let mut store = lock(&self.store);
        if self.closed.load(Ordering::Relaxed)
            || flow.cancel.is_cancelled()
            || !self.current(id, &flow.guard)
        {
            return Err(Error::Closed);
        }
        let tx = store.transaction()?;
        let applied = self.apply_unsaved(&tx)?;
        let settings = store::settings(&tx)?;
        let needs_slot = super::spec_occupies_slot(spec, Run::Resume);
        let queued = needs_slot
            && self.active_slots()
                >= usize::from(super::effective_limits(&settings).max_concurrent);
        // 选片后以该候选的完整请求头为准。空凭据也要替换原网页的登录信息。
        let mut sanitized = spec.clone();
        let from_video_choices = lock(&self.video_choices).contains_key(&id);
        let private = if self.is_ephemeral(id) {
            let (safe, secret) = crate::browser::split_sensitive_headers(&spec.headers);
            sanitized.headers = safe;
            let changed = from_video_choices
                || (matches!(
                    spec.kind,
                    crate::Kind::Hls(_) | crate::Kind::FlvLive(_) | crate::Kind::File(_)
                ) && store::get(&tx, id)?.ok_or(Error::NotFound(id))?.spec.url != spec.url);
            (changed || !secret.is_empty()).then_some(secret)
        } else {
            if self.has_extension_cookies(id) {
                sanitized.headers.retain(|(name, _)| {
                    !name.eq_ignore_ascii_case("cookie") && !name.eq_ignore_ascii_case("cookie2")
                });
            }
            None
        };
        if from_video_choices {
            lock(&self.scoped_cookies).remove(&id);
        }
        self.retain_extension_cookies_for_url(id, &sanitized.url);
        let pair = if spec.web().is_some_and(crate::WebSpec::page_tracks) {
            Some(
                self.saved_videos(id)
                    .expect("合并前保留选片信息")
                    .selected_tracks()?,
            )
        } else {
            None
        };
        let incognito = self.is_ephemeral(id);
        if let Some(page) = lock(&self.video_choices)
            .get(&id)
            .and_then(Asked::selected_page)
            .filter(|_| !incognito)
            .cloned()
        {
            sanitized.source_page = Some(page);
        }
        let settled = |private, pair| {
            if let Some(secret) = private {
                lock(&self.ephemeral_headers).insert(id, secret);
            }
            lock(&self.video_choices).remove(&id);
            lock(&self.pending_entries).remove(&id);
            lock(&self.pending_account_owners).remove(&id);
            if incognito && let Some(pair) = pair {
                lock(&self.private_pairs).insert(id, pair);
            }
            lock(&self.private_videos).remove(&id);
        };
        store::settle_with(
            &tx,
            id,
            &sanitized,
            work_dir.as_deref(),
            resume.as_deref(),
            store::SettleOptions {
                queued,
                overwrite,
                renamed_from,
                plugin_account,
            },
        )?;
        if !incognito && let Some(tracks) = &pair {
            store::set_page_tracks(&tx, id, tracks)?;
        }
        let task = store::get(&tx, id)?.expect("同一事务里刚定下的行读得到");
        if queued {
            self.commit(tx, applied)?;
            settled(private, pair);
            // 仍在 store 锁内摘除本轮 Prepare 登记并清空准备阶段，避免与并发的 drain_queue / pause / start_now 竞态
            let retired = {
                let mut running = lock(&self.running);
                if running
                    .get(&id)
                    .is_some_and(|r| r.serial == flow.guard.serial)
                {
                    running.remove(&id)
                } else {
                    None
                }
            };
            drop(retired);
            self.events.send(Event::Stage { id, stage: None });
            self.events.send(Event::Changed {
                task: Box::new(task.clone()),
            });
            // 提交瞬间若被用户取消（暂停），在同一锁内立刻落为 Paused，防止暂停丢失
            if flow.cancel.is_cancelled() {
                let ending = Ending::of(Status::Paused);
                let saved = self.save_in(&mut store, id, &ending);
                self.announce_in(&mut store, id, ending, None, Vec::new(), saved);
            }
            return Ok(task);
        }
        let job = self.launch(&tx, &task, false, private.as_deref())?;
        if let Err(error) = self.commit(tx, applied) {
            drop(store);
            self.abandon(job, work_dir);
            return Err(error);
        }
        settled(private, pair);
        // 先发定下了，再登记下载：它的进度都在这之后
        self.events.send(Event::Changed {
            task: Box::new(task.clone()),
        });
        self.track(&task, job, Run::Resume, needs_slot);
        // 暂停不经 `store` 锁：换登记之前到的取消的是准备的这一轮，下载照样停下
        if flow.cancel.is_cancelled()
            && let Some(running) = lock(&self.running).get(&id)
        {
            running.control.cancel();
        }
        Ok(task)
    }

    /// 只读地核对本次选择，预览与提交都使用同一份草稿规则。
    fn output_draft(
        &self,
        tx: &Transaction<'_>,
        task: &Task,
        asked: &Asked,
        answer: Answer,
        name: Option<&str>,
    ) -> Result<Draft, Error> {
        let id = task.id;
        let origin = asked.origin.as_ref();
        let mut draft = match (&asked.offer, answer) {
            (
                Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)),
                Answer::Hls {
                    preference,
                    output,
                    subtitles,
                    audio_only,
                    clip,
                    live_options,
                    folder,
                },
            ) => {
                absolute(&folder)?;
                if let Some(range) = clip {
                    if probe.live {
                        return Err(Error::InvalidInput("直播流不支持时间段裁切".to_owned()));
                    }
                    if range.is_empty() {
                        return Err(Error::InvalidInput("裁切终点必须晚于起点".to_owned()));
                    }
                }
                if probe.live {
                    live_options.validate()?;
                } else if !live_options.is_default() {
                    return Err(Error::InvalidInput("点播任务不支持直播录制选项".to_owned()));
                }
                if !offered(probe, &preference) {
                    return Err(Error::InvalidInput(
                        "选的变体、音轨或字幕不在可选项里".to_owned(),
                    ));
                }
                if audio_only {
                    if !matches!(output, OutputKind::Mp4 | OutputKind::Matroska) {
                        return Err(Error::InvalidInput("仅音频任务不能输出本地 HLS".to_owned()));
                    }
                    if preference.audio == Renditions::None {
                        return Err(Error::InvalidInput("只要音频时不能去掉音轨".to_owned()));
                    }
                }
                if output == OutputKind::Hls
                    && preference.subtitles != Renditions::None
                    && subtitles != crate::SubtitleDelivery::Embed
                {
                    return Err(Error::InvalidInput(
                        "仅保存本地 HLS 时不支持另存外挂 .srt 字幕".to_owned(),
                    ));
                }
                let suggested = self.ephemeral_filename(id);
                hls_draft(
                    task,
                    probe,
                    preference,
                    HlsDraftMode {
                        output,
                        subtitles,
                        audio_only,
                        clip,
                        live_options,
                    },
                    folder,
                    origin,
                    suggested.as_deref(),
                )
            }
            (
                Offer::Confirm(Recognized::FlvLive(probed)),
                Answer::FlvLive {
                    container,
                    max_duration_secs,
                    folder,
                },
            ) => {
                absolute(&folder)?;
                if max_duration_secs == Some(0) {
                    return Err(Error::InvalidInput("最大录制时长必须大于 0 秒".to_owned()));
                }
                flv_live_draft(task, probed, container, max_duration_secs, folder, origin)
            }
            (
                Offer::WebQuality(resolved),
                Answer::Web {
                    choice,
                    container,
                    subtitles,
                    subtitle_delivery,
                    folder,
                },
            ) => {
                absolute(&folder)?;
                if choice >= resolved.choices.len() {
                    return Err(Error::InvalidInput(format!(
                        "没有第 {choice} 个画质：只有 {} 个",
                        resolved.choices.len()
                    )));
                }
                let option = &resolved.choices[choice];
                if !subtitles.is_empty() && (option.video.is_none() || option.is_generic_asset()) {
                    return Err(Error::InvalidInput(
                        "纯音频或通用文件不支持附加字幕".to_owned(),
                    ));
                }
                let mut draft = web_draft(task, resolved, choice, folder);
                if let Some(want) = container {
                    if !option.allowed_containers().contains(&want) {
                        let reason = option
                            .mp4_incompatible_reason()
                            .filter(|_| want == crate::web::Container::Mp4)
                            .unwrap_or("该画质不支持所选封装格式");
                        return Err(Error::InvalidInput(reason.to_owned()));
                    }
                    if let DraftKind::Web(web) = &mut draft.kind {
                        web.container = want;
                        web.ext = option.output_extension_for(want);
                    }
                }
                let sub_specs = web_subtitle_specs(resolved, &subtitles)?;
                apply_web_subtitles(&mut draft, sub_specs, subtitle_delivery, false)?;
                if let Some(origin) = origin {
                    draft.headers.clone_from(&origin.headers);
                }
                draft
            }
            (
                Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)),
                Answer::Files { wanted, folder },
            ) => {
                absolute(&folder)?;
                if wanted.is_empty() {
                    return Err(Error::InvalidInput("至少要选一个文件".to_owned()));
                }
                if let Some(index) = wanted
                    .iter()
                    .find(|index| !info.files.iter().any(|file| file.index == **index))
                {
                    return Err(Error::InvalidInput(format!(
                        "种子里没有序号为 {index} 的文件"
                    )));
                }
                let resume = store::pending_torrent(tx, id)?
                    .ok_or_else(|| Error::Corrupt(format!("{id}在等选文件却没有种子信息")))?;
                torrent_draft(task, resume, wanted, folder)
            }
            (Offer::Confirm(Recognized::Paired { .. }), Answer::Paired { container, folder }) => {
                absolute(&folder)?;
                if !matches!(
                    container,
                    crate::web::Container::Mp4 | crate::web::Container::Matroska
                ) {
                    return Err(Error::InvalidInput(
                        "配对合并任务仅支持封装为 MP4 或 MKV".to_owned(),
                    ));
                }
                let mut draft = asked
                    .pending_draft
                    .as_deref()
                    .expect("合并确认保留分轨草稿")
                    .clone();
                if let DraftKind::Web(web) = &mut draft.kind {
                    web.container = container;
                    web.ext = match container {
                        crate::web::Container::Matroska => "mkv".to_owned(),
                        crate::web::Container::Mp4 | crate::web::Container::Original => {
                            "mp4".to_owned()
                        }
                    };
                }
                draft.folder = folder;
                draft
            }
            (Offer::Confirm(Recognized::Paired { .. }), Answer::File { folder }) => {
                absolute(&folder)?;
                let mut draft = asked
                    .pending_draft
                    .as_deref()
                    .expect("合并确认保留分轨草稿")
                    .clone();
                draft.folder = folder;
                draft
            }
            (Offer::Confirm(Recognized::File(info)), Answer::File { folder }) => {
                absolute(&folder)?;
                let suggested = self.ephemeral_filename(id);
                file_draft(task, info, folder, origin, suggested.as_deref())
            }
            _ => {
                return Err(Error::InvalidInput(format!("这个选择与{id}在等的对不上")));
            }
        };
        if let Some(preset) = self.redownload_preset(id) {
            apply_preset(&mut draft, preset);
        }
        if let Some(name) = name {
            output::set_name(&mut draft, asked.offer.torrent_info(), name)?;
        }
        Ok(draft)
    }

    /// 用户对 `asked` 里的可选项的选择 `answer` 让任务 `task` 接着从哪里走：对不上、选的不在可选项里时报
    /// [`Error::InvalidInput`]。选择带来的请求头写进 `tx` 与 `task`（私密任务按内存边界脱敏）。
    fn entry_for(
        &self,
        tx: &Transaction<'_>,
        task: &mut Task,
        asked: &Asked,
        answer: Answer,
        name: Option<&str>,
    ) -> Result<Entry, Error> {
        let id = task.id;
        let draft = match (&asked.offer, answer) {
            (_, Answer::Headers(headers)) => {
                for (name, value) in &headers {
                    check_option_header(name, value).map_err(Error::InvalidInput)?;
                }
                if intake::torrent_source(&task.spec.url) {
                    return Err(Error::InvalidInput(format!("{id}没有请求头")));
                }
                if headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                {
                    self.remove_extension_cookies(id);
                } else {
                    lock(&self.scoped_cookies).remove(&id);
                }
                task.spec.headers = self.persist_headers_respecting_ephemeral(tx, id, headers)?;
                return Ok(Entry::Headers);
            }
            (Offer::AccountRequired(_), _) => {
                return Err(Error::InvalidInput(
                    "请通过插件原生登录入口完成账号授权".to_owned(),
                ));
            }
            (Offer::Components(offer), Answer::Install) => {
                return Ok(Entry::Install(Box::new(offer.clone())));
            }
            (Offer::Components(_), Answer::SkipInstall) => return Ok(Entry::Unclaimed),
            (Offer::Streams(options), answer @ (Answer::Stream(_) | Answer::Tracks { .. })) => {
                let (index, folder, name, audio) = match answer {
                    Answer::Tracks {
                        index,
                        audio,
                        folder,
                        name,
                    } => (index, folder, name, audio),
                    Answer::Stream(index) => (
                        index,
                        None,
                        None,
                        options.get(index).and_then(|o| o.paired_audio),
                    ),
                    _ => unreachable!("只接受选片回答"),
                };
                if let Some(folder) = &folder {
                    absolute(folder)?;
                }
                if let Some(name) = &name
                    && (name.is_empty() || naming::clean_title(name) != *name)
                {
                    return Err(Error::InvalidInput("文件名无效".to_owned()));
                }
                let picked = options
                    .get(index)
                    .zip(asked.streams.get(index))
                    .ok_or_else(|| {
                        Error::InvalidInput(format!(
                            "没有第 {index} 条流：只有 {} 条",
                            options.len()
                        ))
                    })?;
                let (
                    StreamOption {
                        probed: Ok(media), ..
                    },
                    Some(origin),
                ) = picked
                else {
                    return Err(Error::InvalidInput(format!(
                        "第 {index} 条流没探测成，不能用"
                    )));
                };
                let pair = audio
                    .map(|a| {
                        videos::pair_draft(
                            task,
                            options,
                            origin.title.as_deref(),
                            index,
                            a,
                            task.spec.pending().expect("正在选片").folder.clone(),
                        )
                        .map(|d| (a, d))
                    })
                    .transpose()?;
                return Ok(Entry::Stream(Box::new(Adopted {
                    index,
                    pair,
                    media: media.clone(),
                    origin: origin.clone(),
                    folder,
                    name,
                })));
            }
            (Offer::Streams(_) | Offer::WebQuality(_), Answer::OpenPage) => return Ok(Entry::Page),
            (Offer::Streams(_), Answer::FindPlugin) => return Ok(Entry::FindPlugin),
            (Offer::Browsing(options), Answer::Found) => {
                if options.iter().all(|option| option.probed.is_err()) {
                    return Err(Error::InvalidInput("还没有可用的视频流".to_owned()));
                }
                return Ok(Entry::Found(Box::new(Asked {
                    offer: Offer::Streams(options.clone()),
                    ..asked.clone()
                })));
            }
            (Offer::Duplicate(offer), Answer::Duplicate(choice)) => {
                let mut draft = asked
                    .pending_draft
                    .as_deref()
                    .cloned()
                    .ok_or_else(|| Error::InvalidInput(format!("{id}缺少待定下的重名草稿")))?;
                match choice {
                    DuplicateChoice::AutoNumber => {
                        draft.auto_number = true;
                        draft.overwrite = false;
                    }
                    DuplicateChoice::Overwrite => {
                        if !offer.can_overwrite {
                            return Err(Error::InvalidInput(
                                "此名称不可覆盖，请另存或改名".to_owned(),
                            ));
                        }
                        draft.overwrite = true;
                        draft.auto_number = false;
                    }
                    DuplicateChoice::Rename(name) => {
                        if matches!(draft.kind, DraftKind::Hls { .. }) {
                            output::set_name(&mut draft, None, &name)?;
                        } else {
                            let cleaned = naming::clean_file_name(&name);
                            if cleaned.is_empty() {
                                return Err(Error::InvalidInput("新文件名不能为空".to_owned()));
                            }
                            draft.custom_name = Some(cleaned);
                        }
                        draft.overwrite = false;
                        draft.auto_number = false;
                    }
                }
                draft
            }
            (_, answer) => self.output_draft(tx, task, asked, answer, name)?,
        };
        Ok(Entry::Settle(Box::new(draft)))
    }
}

/// 切到 BT 会启动独立网络会话，必须在写入种子或磁力地址前核对。
fn check_torrent_route(proxy: &crate::TaskProxy) -> Result<(), Stop> {
    if proxy.0.is_some() {
        return Err(Stop::failed(
            FailureKind::Network,
            "BT 使用独立的网络设置。如要继续，请将任务代理改为跟随全局",
        ));
    }
    Ok(())
}

/// 将插件重定向给出的请求头并入任务原有的请求头：原有的鉴权头仅在同源时保留，原有的 `Cookie` 仅在同站时保留，
/// 同名项不区分大小写替换为插件显式给出的新值。
pub(super) fn merge_redirect_headers(
    from: &Url,
    to: &Url,
    base: &[(String, String)],
    added: &[(String, String)],
) -> Vec<(String, String)> {
    let same_origin = from.origin() == to.origin();
    let is_same_site = crate::page::same_site(from, to);
    let https_downgrade = from.scheme() == "https" && to.scheme() != "https";
    let mut merged: Vec<(String, String)> = base
        .iter()
        .filter(|(name, _)| {
            if name.eq_ignore_ascii_case("cookie") {
                is_same_site && !https_downgrade
            } else {
                same_origin || !crate::browser::is_sensitive_header_name(name)
            }
        })
        .cloned()
        .collect();
    for (name, value) in added {
        if let Some((_, existing)) = merged
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            existing.clone_from(value);
        } else {
            merged.push((name.clone(), value.clone()));
        }
    }
    merged
}

impl Shared {
    fn probed_video_draft(
        &self,
        tx: &Transaction<'_>,
        preview: &PasteVideoPreview,
        answer: Answer,
        name: Option<&str>,
    ) -> Result<Draft, Error> {
        let folder = match &answer {
            Answer::Hls { folder, .. }
            | Answer::FlvLive { folder, .. }
            | Answer::Web { folder, .. }
            | Answer::Paired { folder, .. }
            | Answer::Files { folder, .. }
            | Answer::File { folder } => folder.clone(),
            _ => {
                return Err(Error::InvalidInput(
                    "粘贴视频选轨仅接受直接定稿的下载回答".to_owned(),
                ));
            }
        };
        let source_page = (preview.media_url != preview.url).then(|| preview.url.clone());
        let temp_task = Task {
            id: TaskId(0),
            spec: crate::TaskSpec {
                title: preview.title.clone(),
                url: preview.url.clone(),
                headers: preview.headers.clone(),
                source_page,
                source_browser: None,
                kind: crate::Kind::Pending(crate::PendingSpec {
                    folder,
                    auto_categorize: false,
                    torrent_info_hash: None,
                }),
            },
            status: Status::Waiting(preview.offer.ask()),
            work_dir: None,
            created_at: 0,
            total: None,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: std::time::Duration::ZERO,
            queue_pos: 0,
            proxy: Default::default(),
            speed_limit: None,
            overwrite: false,
            renamed_from: None,
            checksums: Default::default(),
            expected_checksum: preview.expected_checksum.clone(),
            batch_id: None,
            plugin_account: preview.account_id.clone(),
            account_wait: None,
            web_saved_bytes: 0,
            recording: Default::default(),
            scheduled_at: None,
            flv_segments: Vec::new(),
        };
        let origin = if preview.media_url != preview.url
            || !preview.headers.is_empty()
            || (!preview.title.is_empty()
                && matches!(
                    preview.offer,
                    Offer::Quality(_) | Offer::Confirm(Recognized::Hls(_) | Recognized::FlvLive(_))
                )) {
            Some(Origin {
                url: preview.media_url.clone(),
                headers: preview.headers.clone(),
                title: (!preview.title.is_empty()).then(|| preview.title.clone()),
                quality: None,
            })
        } else {
            None
        };
        let asked = Asked {
            origin,
            ..Asked::plain(preview.offer.clone())
        };
        let mut draft = self.output_draft(tx, &temp_task, &asked, answer, name)?;
        if let Some(ref acc) = preview.account_id {
            draft.plugin_account = Some(acc.clone());
        }
        Ok(draft)
    }

    async fn probe_paste_video(
        self: &Arc<Self>,
        raw_url: &str,
        preferred_plugin: Option<String>,
        cancel: CancellationToken,
    ) -> Result<PasteVideoProbe, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Core(CoreError::Cancelled));
        }
        let settings = self.settings()?;
        let lang = settings.language.unwrap_or_else(crate::Language::system);

        let url = Url::parse(raw_url).map_err(|e| {
            Error::InvalidInput(match lang {
                crate::Language::Hans => format!("无效的网址：{e}"),
                crate::Language::Hant => format!("無效的網址：{e}"),
                crate::Language::English => format!("Invalid URL: {e}"),
            })
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::InvalidInput(
                match lang {
                    crate::Language::Hans => "仅支持 http 或 https 网址",
                    crate::Language::Hant => "僅支援 http 或 https 網址",
                    crate::Language::English => "Only http or https URLs are supported",
                }
                .to_owned(),
            ));
        }
        if intake::torrent_source(&url) {
            return Ok(PasteVideoProbe::NeedsStage);
        }

        let (installed_drm, _) = self.check_installed_drm_or_claim(&url, &cancel).await;
        if cancel.is_cancelled() {
            return Err(Error::Core(CoreError::Cancelled));
        }
        if installed_drm {
            return Err(Error::InvalidInput(
                match lang {
                    crate::Language::Hans => "该网站的内容受 DRM 保护，无法下载",
                    crate::Language::Hant => "該網站的內容受 DRM 保護，無法下載",
                    crate::Language::English => {
                        "Content on this site is DRM-protected and cannot be downloaded"
                    }
                }
                .to_owned(),
            ));
        }

        let mut target_url = url.clone();
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut plugin_used: Option<String> = None;
        let mut resolved_account_id: Option<String> = None;
        let mut resolved_checksum: Option<String> = None;

        if let Some(pid) = preferred_plugin {
            if !self.plugin_claims_url_for_paste(&pid, &url, &cancel).await {
                return Err(Error::InvalidInput(
                    match lang {
                        crate::Language::Hans => "所选插件未认领此网址或已被停用",
                        crate::Language::Hant => "所選外掛未認領此網址或已被停用",
                        crate::Language::English => {
                            "The selected plugin does not support this URL or is disabled"
                        }
                    }
                    .to_owned(),
                ));
            }
            if self
                .plugins
                .state(&pid)
                .is_some_and(|s| s.busy() || matches!(s, PluginState::Broken(_)))
            {
                return Ok(PasteVideoProbe::NeedsStage);
            }
            let Some(runner) = self.plugins.runner(&pid) else {
                return Ok(PasteVideoProbe::NeedsStage);
            };
            let account_id = self.active_default_account_for(&pid)?;
            let resolving = self.resolving_with(
                runner,
                url.clone(),
                &[],
                cancel.clone(),
                super::resolve::ResolveOptions {
                    task_id: None,
                    account_id: account_id.clone(),
                    preference: settings.web_preference,
                    max_height: settings.max_height,
                    route: Default::default(),
                },
            )?;
            match resolving.await {
                Ok(PluginResolved::Media(resolved)) => {
                    if matches!(
                        resolved.media.live,
                        Live::Now | Live::Processing | Live::Upcoming
                    ) || resolved.choices.is_empty()
                    {
                        return Ok(PasteVideoProbe::NeedsStage);
                    }
                    let title = {
                        let cleaned = naming::clean_title(&resolved.media.title);
                        if cleaned.is_empty() {
                            pending_title(&url)
                        } else {
                            cleaned
                        }
                    };
                    let thumbnail = resolved
                        .media
                        .thumbnail
                        .clone()
                        .filter(|t| t.trim().starts_with("https://"));
                    let uploader = resolved
                        .media
                        .uploader
                        .clone()
                        .filter(|u| !u.trim().is_empty());
                    let expected_checksum = resolved
                        .media
                        .expected_checksum
                        .as_deref()
                        .and_then(solen_plugin::protocol::normalize_expected_checksum);
                    return Ok(PasteVideoProbe::Ready(Box::new(PasteVideoPreview {
                        url: url.clone(),
                        media_url: url,
                        headers: Vec::new(),
                        title,
                        thumbnail,
                        uploader,
                        plugin_id: Some(pid),
                        account_id,
                        expected_checksum,
                        offer: Offer::WebQuality(resolved),
                    })));
                }
                Ok(PluginResolved::Redirect(redirect)) => {
                    let Ok(redir_url) = Url::parse(&redirect.url) else {
                        return Ok(PasteVideoProbe::NeedsStage);
                    };
                    if !matches!(redir_url.scheme(), "http" | "https") {
                        return Ok(PasteVideoProbe::NeedsStage);
                    }
                    for (name, value) in &redirect.headers {
                        check_option_header(name, value).map_err(Error::InvalidInput)?;
                    }
                    headers = merge_redirect_headers(&url, &redir_url, &[], &redirect.headers);
                    target_url = redir_url;
                    plugin_used = Some(pid);
                    resolved_account_id = account_id;
                    resolved_checksum = redirect
                        .expected_checksum
                        .as_deref()
                        .and_then(solen_plugin::protocol::normalize_expected_checksum);
                }
                Ok(PluginResolved::Entries(_))
                | Err(PluginError::Login(_) | PluginError::AccountRequired { .. }) => {
                    return Ok(PasteVideoProbe::NeedsStage);
                }
                Err(PluginError::Cancelled) => {
                    return Err(Error::Core(CoreError::Cancelled));
                }
                Err(err) => {
                    return Err(Error::InvalidInput(Failure::of_plugin(&err).text(lang)));
                }
            }
        }

        let mut source = Source::new(target_url.clone());
        source.preference = crate::preference::probe_preference(&settings);
        source.http.headers.clone_from(&headers);
        source.http.proxy = settings.proxy.clone();
        let _permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::Core(CoreError::Cancelled)),
            acquired = self.prepare_permits.acquire() => acquired.map_err(|_| Error::Closed)?,
        };
        let identified = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::Core(CoreError::Cancelled)),
            res = self.engine.identify(&source) => res,
        };
        match identified {
            Ok(Resource::Playlist(probe)) => {
                let title = pending_title(&url);
                let offer = if probe.master.is_some() {
                    Offer::Quality(probe)
                } else {
                    Offer::Confirm(Recognized::Hls(probe))
                };
                Ok(PasteVideoProbe::Ready(Box::new(PasteVideoPreview {
                    url,
                    media_url: target_url,
                    headers,
                    title,
                    thumbnail: None,
                    uploader: None,
                    plugin_id: plugin_used,
                    account_id: resolved_account_id,
                    expected_checksum: resolved_checksum,
                    offer,
                })))
            }
            Ok(Resource::File(info)) => {
                if crate::flv_live::is_http_flv_live_file(&info) {
                    match crate::flv_live::probe_http_flv(
                        &target_url,
                        &headers,
                        &settings.proxy,
                        info.file_name.clone(),
                        &cancel,
                    )
                    .await
                    {
                        Ok(probed) => {
                            let title = probed
                                .title
                                .as_deref()
                                .map(naming::clean_title)
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| pending_title(&url));
                            return Ok(PasteVideoProbe::Ready(Box::new(PasteVideoPreview {
                                url,
                                media_url: target_url,
                                headers,
                                title,
                                thumbnail: None,
                                uploader: None,
                                plugin_id: plugin_used,
                                account_id: resolved_account_id,
                                expected_checksum: resolved_checksum,
                                offer: Offer::Confirm(Recognized::FlvLive(Box::new(probed))),
                            })));
                        }
                        Err(_) if cancel.is_cancelled() => {
                            return Err(Error::Core(CoreError::Cancelled));
                        }
                        Err(_) => {
                            // 非有效 HTTP-FLV 实时流，回退常规文件链路
                        }
                    }
                }
                if maybe_torrent(&info) {
                    return Ok(PasteVideoProbe::NeedsStage);
                }
                let title = resolved_file_name(&info, None, None);
                Ok(PasteVideoProbe::Ready(Box::new(PasteVideoPreview {
                    url,
                    media_url: target_url,
                    headers,
                    title,
                    thumbnail: None,
                    uploader: None,
                    plugin_id: plugin_used,
                    account_id: resolved_account_id,
                    expected_checksum: resolved_checksum,
                    offer: Offer::Confirm(Recognized::File(Box::new(info))),
                })))
            }
            Ok(Resource::Page { .. }) => Ok(PasteVideoProbe::NeedsStage),
            Err(error) if maybe_a_page(&error) => Ok(PasteVideoProbe::NeedsStage),
            Err(error) => Err(Error::Core(error)),
        }
    }

    async fn enqueue_probed_video(
        self: &Arc<Self>,
        preview: PasteVideoPreview,
        answer: Answer,
        name: Option<String>,
        created_at: i64,
    ) -> Result<Task, Error> {
        let draft = {
            let mut store = lock(&self.store);
            if self.closed.load(Ordering::Relaxed) {
                return Err(Error::Closed);
            }
            let tx = store.transaction()?;
            self.probed_video_draft(&tx, &preview, answer, name.as_deref())?
        };
        let folder = draft.folder.clone();
        let plugin_account = preview.plugin_id.clone().zip(preview.account_id.clone());
        let expected_checksum = preview.expected_checksum;
        let source_page = (preview.media_url != preview.url).then(|| preview.url.clone());
        let intake = Intake {
            url: preview.url,
            headers: Vec::new(),
            post_body: None,
            folder,
        };
        self.add_starting(
            intake,
            created_at,
            AddMeta {
                expires_at: None,
                auto_categorize: false,
                source_page,
                source_browser: None,
                suggested_filename: Some(preview.title),
                incognito: false,
                proxy: Default::default(),
                speed_limit: None,
                start_paused: false,
                plugin_account,
                expected_checksum,
                redownload_preset: None,
                postprocess: None,
                scoped_cookies: Vec::new(),
            },
            Entry::Settle(Box::new(draft)),
        )
        .await
    }
}

#[cfg(test)]
mod live_tests {
    use std::num::NonZeroU32;

    use hs_m3u8_core::{MasterInfo, Probe, Selected, VariantInfo};
    use solen_plugin::{DownloadBy, Format, Protocol, Track};

    use super::*;

    fn fmt(
        id: &str,
        url: &str,
        protocol: Protocol,
        height: Option<u32>,
        bitrate: Option<f64>,
    ) -> Format {
        Format {
            id: id.to_owned(),
            url: url.to_owned(),
            protocol,
            ext: Some("mp4".to_owned()),
            video: Track::Codec("h264".to_owned()),
            audio: Track::Unknown,
            width: None,
            height,
            fps: None,
            bitrate,
            size: None,
            note: None,
            language: None,
            language_preference: None,
            dynamic_range: None,
            headers: Vec::new(),
            cookie: None,
            manifest_url: None,
            manifest_cookie: None,
            chunk_size: None,
            available_at: None,
            download: DownloadBy::Auto,
            hooks: Vec::new(),
            segment_query: None,
            key_query: None,
        }
    }

    #[test]
    fn live_candidates_dedup_rank_and_accept_auto_dash() {
        let mut plugin_dash = fmt(
            "dash-plugin",
            "https://cdn.example/p.mpd",
            Protocol::Dash,
            Some(1080),
            Some(3000.0),
        );
        plugin_dash.download = DownloadBy::Plugin;
        let mut audio_only = fmt(
            "hls-audio",
            "https://cdn.example/a.m3u8",
            Protocol::Hls,
            None,
            Some(128.0),
        );
        audio_only.video = Track::Absent;
        let formats = vec![
            fmt(
                "flv-hd",
                "https://cdn.example/hd.flv",
                Protocol::Http,
                Some(1080),
                Some(2000.0),
            ),
            fmt(
                "hls-4k",
                "https://cdn.example/4k.m3u8",
                Protocol::Hls,
                Some(2160),
                Some(8000.0),
            ),
            fmt(
                "hls-hd-dup",
                "https://cdn.example/hd.m3u8",
                Protocol::Hls,
                Some(720),
                Some(1000.0),
            ),
            fmt(
                "hls-hd",
                "https://cdn.example/hd.m3u8",
                Protocol::Hls,
                Some(720),
                Some(1500.0),
            ),
            fmt(
                "dash-hd",
                "https://cdn.example/hd.mpd",
                Protocol::Dash,
                Some(720),
                Some(1500.0),
            ),
            plugin_dash,
            audio_only,
        ];
        // 上限 1080 时：720 HLS -> 720 DASH -> 2160 HLS（同 URL 已去重，FLV / plugin-only / 纯音频已排除）
        let picked = live_candidates(&formats, NonZeroU32::new(1080));
        let ids: Vec<&str> = picked.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["hls-hd", "dash-hd", "hls-4k"]);

        // 不设上限时最高清排第一
        let uncapped = live_candidates(&formats, None);
        let uncapped_ids: Vec<&str> = uncapped.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(uncapped_ids, vec!["hls-4k", "hls-hd", "dash-hd"]);
    }

    #[test]
    fn default_preference_uses_best_for_single_variant_master() {
        let variant = |index: usize, bandwidth: u64| VariantInfo {
            name: None,
            roles: Vec::new(),
            index,
            bandwidth: Some(bandwidth),
            resolution: None,
            frame_rate: None,
            codecs: Vec::new(),
            video_range: None,
            audio_group: None,
            subtitle_group: None,
            key: hs_m3u8_core::hls::VariantKey::Attributes {
                bandwidth: Some(bandwidth),
                resolution: None,
                codecs: Vec::new(),
                audio_group: None,
                occurrence: 0,
            },
        };
        let single_v = variant(0, 1_957_000);
        let single_probe = Probe {
            live: true,
            tracks: Vec::new(),
            master: Some(MasterInfo {
                periods: Vec::new(),
                variants: vec![single_v.clone()],
                audio: Vec::new(),
                subtitles: Vec::new(),
                selected: Selected {
                    variant: single_v,
                    muxed_audio: true,
                    audio: Vec::new(),
                    subtitles: Vec::new(),
                    skipped_subtitles: Vec::new(),
                },
                embedded_audio: Vec::new(),
            }),
        };
        assert_eq!(
            default_preference(&single_probe).variant,
            VariantChoice::Best
        );

        let v0 = variant(0, 1_000_000);
        let v1 = variant(1, 2_000_000);
        let multi_probe = Probe {
            live: true,
            tracks: Vec::new(),
            master: Some(MasterInfo {
                periods: Vec::new(),
                variants: vec![v0, v1.clone()],
                audio: Vec::new(),
                subtitles: Vec::new(),
                selected: Selected {
                    variant: v1.clone(),
                    muxed_audio: true,
                    audio: Vec::new(),
                    subtitles: Vec::new(),
                    skipped_subtitles: Vec::new(),
                },
                embedded_audio: Vec::new(),
            }),
        };
        assert_eq!(
            default_preference(&multi_probe).variant,
            VariantChoice::Matching(v1.key)
        );
    }

    #[test]
    fn hls_draft_inherits_suggested_title_and_strips_media_ext() {
        let task = Task {
            id: TaskId(7),
            spec: crate::TaskSpec {
                title: "演示剧集 - 第 1 集".into(),
                url: "https://cdn.example/aQilHr1V/index.m3u8".parse().unwrap(),
                headers: Vec::new(),
                source_page: None,
                source_browser: None,
                kind: crate::Kind::Pending(crate::PendingSpec {
                    folder: PathBuf::from("/tmp/dl"),
                    auto_categorize: true,
                    torrent_info_hash: None,
                }),
            },
            status: Status::Preparing,
            work_dir: None,
            created_at: 0,
            total: None,
            result: None,
            write_only: false,
            seeding: false,
            finished_at: None,
            active: std::time::Duration::ZERO,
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
        };
        let probe = Probe {
            live: false,
            tracks: Vec::new(),
            master: None,
        };
        let mk_mode = || HlsDraftMode {
            output: OutputKind::Mp4,
            subtitles: crate::SubtitleDelivery::default(),
            audio_only: false,
            clip: None,
            live_options: crate::LiveRecordOptions::default(),
        };

        let draft = hls_draft(
            &task,
            &probe,
            Preference::default(),
            mk_mode(),
            PathBuf::from("/tmp/dl"),
            None,
            Some("演示剧集 - 第 1 集"),
        );
        match draft.kind {
            DraftKind::Hls { title, .. } => {
                assert_eq!(title.as_deref(), Some("演示剧集 - 第 1 集"))
            }
            other => panic!("预期 HLS 草稿，得到 {other:?}"),
        }

        let stripped = hls_draft(
            &task,
            &probe,
            Preference::default(),
            mk_mode(),
            PathBuf::from("/tmp/dl"),
            None,
            Some("演示电影.mp4"),
        );
        match stripped.kind {
            DraftKind::Hls { title, .. } => assert_eq!(title.as_deref(), Some("演示电影")),
            other => panic!("预期 HLS 草稿，得到 {other:?}"),
        }
        assert_eq!(strip_hls_suggested_ext("S01E01.720p"), "S01E01.720p");
    }
}
