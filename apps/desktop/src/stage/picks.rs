//! 等用户的任务在舞台上的选择：选了哪一档、哪条音轨、哪种输出、哪些文件、哪条流、保存到哪。交给服务之前只在界面里，
//! 由主窗口按任务记着；「开始」时照它得出交给服务的 [`Answer`]。

use std::path::PathBuf;

use hs_m3u8_core::Probe;
use hs_m3u8_core::hls::Preference;
use solen_app::web::Container;
use solen_app::{
    Answer, FlvLiveContainer, LiveRecordOptions, LiveStartMode, Offer, OutputKind, Recognized,
    StreamOption, SubtitleDelivery,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSource {
    Default,
    /// 仅自动生成的分类子目录允许在父目录可用时新建。
    CategorySubdir,
    Manual,
}

/// 一个等用户的任务此刻的选择。
#[derive(Debug, Clone, PartialEq)]
pub struct Picks {
    /// 做这些选择时任务进入等用户的先后（[`crate::tasks::Row::since`]）：任务回到准备中再停下（换了请求头、选了流之后
    /// 再选画质）时可选项换了，这份选择随之作废
    pub since: u64,
    /// HLS：选中的变体在 `MasterInfo::variants` 里的下标；网页视频：选中的画质在可选项里的下标；网页里找到的流：第几条
    pub tier: usize,
    /// 选片时为独立音轨的下标，None 表示不合并。HLS：选中的音频在 `MasterInfo::audio` 里的下标；None 为来源的默认
    pub audio: Option<usize>,
    /// HLS：选中的字幕在 `MasterInfo::subtitles` 里的下标；None 为不下载字幕
    pub subtitle: Option<usize>,
    /// HLS：字幕输出方式（内封 / 外挂 `.srt` / 内封 + 外挂 `.srt`）
    pub subtitle_delivery: SubtitleDelivery,
    pub output: OutputKind,
    /// HLS / DASH：仅提取原音轨（`.m4a` 或 `.mka`）；为真时 `output` 为 [`OutputKind::Mp4`] 或 [`OutputKind::Matroska`]
    pub audio_only: bool,
    /// HLS / DASH：是否已展开除 MP4 / MKV 外的其他成品格式选项
    pub more_formats: bool,
    /// 网页视频 / 配对流：用户显式选择的封装格式覆盖（`None` 跟随所选画质默认容器）
    pub web_container: Option<Container>,
    /// 直播录制滑窗起点与定时收尾选项
    pub live_options: LiveRecordOptions,
    /// HTTP-FLV 直播输出容器（MP4 / MKV）
    pub flv_container: FlvLiveContainer,
    /// 种子：与 `TorrentInfo::files` 一一对应，要下
    pub wanted: Vec<bool>,
    /// 种子：交给 PikPak 云离线（整个种子），而不是本机 BT
    pub cloud: bool,
    /// 保存目录（绝对路径）
    pub folder: PathBuf,
    pub folder_source: FolderSource,
}

/// 用户在舞台上点的一下。
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    Tier(usize),
    Audio(usize),
    Subtitle(Option<usize>),
    SubtitleDelivery(SubtitleDelivery),
    Sound(Option<usize>),
    Output(OutputKind),
    AudioOnly(OutputKind),
    MoreFormats,
    WebContainer(Container),
    LiveStart(LiveStartMode),
    LiveMaxDuration(Option<u64>),
    LiveCurrentWindow(u64),
    FlvContainer(FlvLiveContainer),
    /// 勾上或去掉种子里第几个文件（在 `TorrentInfo::files` 里的位置）
    File(usize),
    /// 全选（true）或全不选
    AllFiles(bool),
    /// 仅选择视频文件
    OnlyVideos,
    /// 排除常见小杂项文件（广告/说明/封面小图/样本等，保留字幕）
    ExcludeSmallJunk,
    Cloud(bool),
    Folder(PathBuf),
    DefaultFolder,
}

impl Picks {
    /// 可选项 `offer` 的默认选择，存到 `folder`：HLS 为探测时按来源的偏好选中的那一档（最高画质）与来源默认的音频，
    /// 网页视频为排在第一的画质，流为第一条探测成功的，种子为全部文件。
    pub fn new(offer: &Offer, since: u64, folder: PathBuf) -> Picks {
        let tier = match offer {
            Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) => probe
                .master
                .as_ref()
                .map_or(0, |master| master.selected.variant.index),
            Offer::WebQuality(resolved) => resolved.preferred,
            Offer::Streams(streams) => streams
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| super::choose_stream::rank(s))
                .map_or(0, |(i, _)| i),
            Offer::Files { .. }
            | Offer::Confirm(_)
            | Offer::Components(_)
            | Offer::Duplicate(_)
            | Offer::AccountRequired(_)
            | Offer::Page(_)
            | Offer::Browsing(_) => 0,
        };
        let wanted = match offer {
            Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)) => {
                vec![true; info.files.len()]
            }
            _ => Vec::new(),
        };
        Picks {
            since,
            tier,
            audio: match offer {
                Offer::Streams(s) => s.get(tier).and_then(|v| v.paired_audio),
                _ => None,
            },
            subtitle: None,
            subtitle_delivery: SubtitleDelivery::default(),
            output: OutputKind::Mp4,
            audio_only: false,
            more_formats: false,
            web_container: match offer {
                Offer::Confirm(Recognized::Paired { .. }) => Some(Container::Mp4),
                _ => None,
            },
            live_options: LiveRecordOptions::default(),
            flv_container: FlvLiveContainer::Mp4,
            wanted,
            cloud: false,
            folder,
            folder_source: FolderSource::Default,
        }
    }

    /// 照 `pick` 改；对 `offer` 不适用的（下标越界、可选项里没有音轨）不改。
    pub fn apply(&mut self, pick: Pick, offer: &Offer) {
        match pick {
            Pick::Tier(tier) if tier < tiers(offer) => {
                if let Offer::Streams(streams) = offer
                    && self.tier != tier
                {
                    self.audio = streams[tier].paired_audio;
                }
                self.tier = tier;
                // 换了变体、音频组或字幕组跟着换了时回到默认
                if let Offer::Quality(probe) = offer
                    && let Some(master) = &probe.master
                {
                    if let Some(audio) = self.audio
                        && Some(&master.audio[audio].group)
                            != master.variants[tier].audio_group.as_ref()
                    {
                        self.audio = None;
                    }
                    if let Some(sub) = self.subtitle
                        && Some(&master.subtitles[sub].group)
                            != master.variants[tier].subtitle_group.as_ref()
                    {
                        self.subtitle = None;
                    }
                }
                if matches!(offer, Offer::WebQuality(_)) {
                    self.web_container = None;
                }
            }
            Pick::Sound(audio) => {
                if let Offer::Streams(s) = offer
                    && s.get(self.tier)
                        .and_then(StreamOption::tracks)
                        .is_some_and(|t| t.video_only())
                    && audio.is_none_or(|i| {
                        s.get(i)
                            .and_then(StreamOption::tracks)
                            .is_some_and(|t| t.audio_only())
                    })
                {
                    self.audio = audio;
                }
            }
            Pick::Audio(audio) => {
                if let Offer::Quality(probe) = offer
                    && let Some(master) = &probe.master
                    && audio < master.audio.len()
                {
                    self.audio = Some(audio);
                }
            }
            Pick::Subtitle(sub) => {
                if let Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) = offer {
                    match sub {
                        None => self.subtitle = None,
                        Some(index) => {
                            if let Some(master) = &probe.master
                                && master.subtitles.get(index).is_some_and(|s| {
                                    matches!(s.support, solen_app::SubtitleSupport::Supported)
                                })
                            {
                                self.subtitle = Some(index);
                            }
                        }
                    }
                }
            }
            Pick::SubtitleDelivery(delivery) => {
                self.subtitle_delivery = delivery;
            }
            Pick::Output(output) => {
                self.output = output;
                self.audio_only = false;
                if output == OutputKind::Hls {
                    self.subtitle_delivery = SubtitleDelivery::Embed;
                }
            }
            Pick::AudioOnly(container) => {
                self.output = if container == OutputKind::Matroska {
                    OutputKind::Matroska
                } else {
                    OutputKind::Mp4
                };
                self.audio_only = true;
                self.more_formats = true;
            }
            Pick::MoreFormats => {
                self.more_formats = !self.more_formats;
            }
            Pick::WebContainer(container) => {
                self.web_container = Some(container);
            }
            Pick::File(at) => {
                if let Some(wanted) = self.wanted.get_mut(at) {
                    *wanted = !*wanted;
                }
            }
            Pick::AllFiles(all) => self.wanted.fill(all),
            Pick::OnlyVideos => {
                if let Offer::Files { info, .. } = offer {
                    let mask = only_videos_mask(&info.files);
                    if mask.iter().any(|&wanted| wanted) {
                        self.wanted = mask;
                    }
                }
            }
            Pick::ExcludeSmallJunk => {
                if let Offer::Files { info, .. } = offer {
                    let mask = exclude_small_junk_mask(&info.files);
                    if mask.iter().any(|&wanted| wanted) {
                        self.wanted = mask;
                    }
                }
            }
            Pick::Cloud(cloud) => self.cloud = cloud,
            Pick::LiveStart(start) => {
                self.live_options.start = start;
            }
            Pick::LiveMaxDuration(max_secs) => {
                self.live_options.max_duration_secs = max_secs;
            }
            Pick::LiveCurrentWindow(window_secs) => {
                self.live_options = LiveRecordOptions {
                    start: LiveStartMode::WindowStart,
                    max_duration_secs: Some(window_secs.max(1)),
                };
            }
            Pick::FlvContainer(container) => self.flv_container = container,
            Pick::Folder(folder) => {
                self.folder = folder;
                self.folder_source = FolderSource::Manual;
            }
            Pick::DefaultFolder => self.folder_source = FolderSource::Default,
            Pick::Tier(_) => {}
        }
    }

    /// 网页里找到的流 `streams` 里选中的那条能不能用：没探测成的不能选。
    pub fn stream_usable_in(&self, streams: &[StreamOption]) -> bool {
        streams
            .get(self.tier)
            .is_some_and(|stream| stream.probed.is_ok())
    }

    /// 交给服务的回答；还不能开始时为原因（一个文件也没选、选的流没探测成）。交给 PikPak 云离线不经回答（见
    /// [`Picks::cloud`]），等用户在网页上的没有回答：调用方不对这两种调用。
    pub fn answer(&self, offer: &Offer) -> Result<Answer, &'static str> {
        let folder = self.folder.clone();
        Ok(match offer {
            Offer::Quality(probe) => Answer::Hls {
                preference: self.preference(probe)?,
                output: self.output,
                subtitles: if self.output == OutputKind::Hls {
                    SubtitleDelivery::Embed
                } else {
                    self.subtitle_delivery
                },
                audio_only: self.audio_only,
                clip: None,
                live_options: if probe.live {
                    self.live_options
                } else {
                    LiveRecordOptions::default()
                },
                folder,
            },
            Offer::WebQuality(_) => Answer::Web {
                choice: self.tier,
                container: self.web_container,
                folder,
            },
            Offer::Files { info, .. } | Offer::Confirm(Recognized::Torrent(info)) => {
                let wanted: Vec<i32> = info
                    .files
                    .iter()
                    .zip(&self.wanted)
                    .filter(|(_, wanted)| **wanted)
                    .map(|(file, _)| file.index)
                    .collect();
                if wanted.is_empty() {
                    return Err(tr!(
                        "至少选择一个文件",
                        "至少選擇一個檔案",
                        "Select at least one file"
                    ));
                }
                Answer::Files { wanted, folder }
            }
            Offer::Confirm(Recognized::File(_)) => Answer::File { folder },
            Offer::Confirm(Recognized::Paired { .. }) => Answer::Paired {
                container: self.web_container.unwrap_or(Container::Mp4),
                folder,
            },
            Offer::Confirm(Recognized::Hls(probe)) => Answer::Hls {
                preference: self.preference(probe)?,
                output: self.output,
                subtitles: if self.output == OutputKind::Hls {
                    SubtitleDelivery::Embed
                } else {
                    self.subtitle_delivery
                },
                audio_only: self.audio_only,
                clip: None,
                live_options: if probe.live {
                    self.live_options
                } else {
                    LiveRecordOptions::default()
                },
                folder,
            },
            Offer::Confirm(Recognized::FlvLive(_)) => Answer::FlvLive {
                container: self.flv_container,
                max_duration_secs: self.live_options.max_duration_secs,
                folder,
            },
            Offer::Streams(streams) if self.stream_usable_in(streams) => Answer::Tracks {
                index: self.tier,
                audio: self.audio,
                folder: None,
                name: None,
            },
            Offer::Streams(_) => {
                return Err(tr!(
                    "这条视频流无法使用",
                    "這條影音串流無法使用",
                    "This stream is unavailable"
                ));
            }
            Offer::Components(_) => Answer::Install,
            Offer::Duplicate(_)
            | Offer::AccountRequired(_)
            | Offer::Page(_)
            | Offer::Browsing(_) => {
                unreachable!(
                    "重名询问、原生插件登录和等用户在网页上动手的没有通用回答，舞台不给「开始」"
                )
            }
        })
    }

    /// HLS 的选轨：有主播放列表时按身份选中的变体、音频与可选字幕，否则来源本身。
    fn preference(&self, probe: &Probe) -> Result<Preference, &'static str> {
        solen_app::track_preference_with_subtitle(
            probe,
            probe.master.as_ref().map(|_| self.tier),
            self.audio,
            self.subtitle,
        )
    }
}

/// `offer` 里可选的档数（[`Pick::Tier`] 的上限）。
fn tiers(offer: &Offer) -> usize {
    match offer {
        Offer::Quality(probe) => probe.master.as_ref().map_or(0, |m| m.variants.len()),
        Offer::WebQuality(resolved) => resolved.choices.len(),
        Offer::Streams(streams) => streams.len(),
        Offer::Files { .. }
        | Offer::Confirm(_)
        | Offer::Components(_)
        | Offer::Duplicate(_)
        | Offer::AccountRequired(_)
        | Offer::Page(_)
        | Offer::Browsing(_) => 0,
    }
}

/// 常见 BT 视频容器扩展名（小写、不含点）。
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "m4v", "flv", "avi", "ts", "m2ts", "wmv", "rmvb", "rm", "mpg",
    "mpeg", "vob", "3gp", "ogv", "asf", "divx", "f4v",
];

/// 常见字幕扩展名：排除小杂项时予以保留。
const SUBTITLE_EXTS: &[&str] = &["srt", "ass", "ssa", "sub", "idx", "vtt", "sup", "smi"];

/// 常见始终归为杂项的说明/链接/校验/广告扩展名。
const JUNK_EXTS: &[&str] = &[
    "txt", "nfo", "url", "lnk", "htm", "html", "mht", "mhtml", "sfv", "md5", "sha1", "sha256",
    "torrent", "exe", "bat", "cmd", "scr", "chm", "db", "ini", "ds_store",
];

/// 常见图片扩展名（小于 [`SMALL_IMAGE_LIMIT`] 时按广告/封面小杂项排除）。
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "bmp", "webp", "ico"];

const SMALL_IMAGE_LIMIT: u64 = 10 << 20;
const SAMPLE_VIDEO_LIMIT: u64 = 100 << 20;
const SMALL_MISC_LIMIT: u64 = 10 << 20;
const LARGE_TORRENT_THRESHOLD: u64 = 50 << 20;

fn file_name_and_ext(path: &str) -> (&str, Option<String>) {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = name
        .rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase());
    (name, ext)
}

/// 判定单个种子文件是否为视频文件。
pub fn is_video_file(file: &solen_app::TorrentFile) -> bool {
    file_name_and_ext(&file.path)
        .1
        .is_some_and(|ext| VIDEO_EXTS.contains(&ext.as_str()))
}

/// 判定路径或文件名是否包含独立的 `sample` 样本标记。
fn is_sample_path(path: &str) -> bool {
    path.split(['/', '\\', '.', '-', '_', ' ', '[', ']', '(', ')'])
        .any(|token| token.eq_ignore_ascii_case("sample"))
}

/// 生成「仅视频」选择掩码。
pub fn only_videos_mask(files: &[solen_app::TorrentFile]) -> Vec<bool> {
    files.iter().map(is_video_file).collect()
}

/// 生成「排除小杂项」选择掩码：排除广告/说明/封面小图/系统文件/小 sample，以及含大文件种子中的非字幕小文件。
pub fn exclude_small_junk_mask(files: &[solen_app::TorrentFile]) -> Vec<bool> {
    let has_large = files.iter().any(|f| f.size >= LARGE_TORRENT_THRESHOLD);
    files
        .iter()
        .map(|file| {
            let (name, ext) = file_name_and_ext(&file.path);
            let lower_name = name.to_ascii_lowercase();
            if matches!(
                lower_name.as_str(),
                ".ds_store" | "thumbs.db" | "desktop.ini"
            ) {
                return false;
            }
            if let Some(ext) = ext.as_deref() {
                if SUBTITLE_EXTS.contains(&ext) {
                    return true;
                }
                if JUNK_EXTS.contains(&ext) {
                    return false;
                }
                if IMAGE_EXTS.contains(&ext) && file.size < SMALL_IMAGE_LIMIT {
                    return false;
                }
            }
            if is_sample_path(&file.path) && file.size < SAMPLE_VIDEO_LIMIT {
                return false;
            }
            if has_large && file.size < SMALL_MISC_LIMIT {
                return false;
            }
            true
        })
        .collect()
}

/// 是否存在视频文件（「仅视频」快捷按钮可用条件）。
pub fn has_video_files(files: &[solen_app::TorrentFile]) -> bool {
    files.iter().any(is_video_file)
}

/// 排除小杂项后是否既排除了至少一项、又保留了至少一项（「排除小杂项」快捷按钮可用条件）。
pub fn has_excludable_junk(files: &[solen_app::TorrentFile]) -> bool {
    let mask = exclude_small_junk_mask(files);
    let kept = mask.iter().filter(|&&w| w).count();
    kept > 0 && kept < files.len()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use solen_app::{Answer, Offer, TorrentFile, TorrentInfo};

    use super::{Pick, Picks};

    /// 交给服务的是种子里的序号（不是在列表里的位置）；一个也没选时不能开始。
    #[test]
    fn wanted_files_answer_with_their_torrent_indices() {
        let file = |index, path: &str| TorrentFile {
            index,
            path: path.to_owned(),
            size: 10,
            done: 0,
            wanted: true,
            shares_previous_piece: false,
        };
        let offer = Offer::Files {
            info: Box::new(TorrentInfo {
                info_hash: "0".repeat(40),
                name: "pack".to_owned(),
                private: false,
                files: vec![
                    file(4, "pack/a.mkv"),
                    file(7, "pack/b.srt"),
                    file(9, "pack/c.txt"),
                ],
                done: 0,
                part_file: String::new(),
            }),
            pikpak: false,
        };
        let folder = PathBuf::from("/tmp/save");
        let mut picks = Picks::new(&offer, 1, folder.clone());
        picks.apply(Pick::File(1), &offer);
        assert_eq!(
            picks.answer(&offer),
            Ok(Answer::Files {
                wanted: vec![4, 9],
                folder: folder.clone()
            })
        );
        picks.apply(Pick::AllFiles(false), &offer);
        assert!(picks.answer(&offer).is_err());
        // 越界的点击不改选择
        picks.apply(Pick::File(3), &offer);
        assert_eq!(picks.wanted, [false, false, false]);
    }

    /// 选仅音频时输出切到 MP4 并标记 `audio_only`，改选其他输出时清除 `audio_only`。
    #[test]
    fn audio_only_pick_sets_mp4_and_resets_when_output_changes() {
        let probe = hs_m3u8_core::Probe {
            live: false,
            master: None,
            tracks: Vec::new(),
        };
        let offer = Offer::Confirm(solen_app::Recognized::Hls(Box::new(probe)));
        let folder = PathBuf::from("/tmp/save");
        let mut picks = Picks::new(&offer, 1, folder.clone());
        picks.apply(Pick::Output(solen_app::OutputKind::Hls), &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Hls);
        assert!(!picks.audio_only);

        picks.apply(Pick::AudioOnly(solen_app::OutputKind::Mp4), &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Mp4);
        assert!(picks.audio_only);
        assert!(matches!(
            picks.answer(&offer),
            Ok(Answer::Hls {
                output: solen_app::OutputKind::Mp4,
                audio_only: true,
                ..
            })
        ));

        picks.apply(Pick::AudioOnly(solen_app::OutputKind::Matroska), &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Matroska);
        assert!(picks.audio_only);

        picks.apply(Pick::Output(solen_app::OutputKind::Both), &offer);
        assert_eq!(picks.output, solen_app::OutputKind::Both);
        assert!(!picks.audio_only);
    }

    #[test]
    fn quick_filters_select_only_videos_or_exclude_small_junk() {
        let file = |index, path: &str, size| TorrentFile {
            index,
            path: path.to_owned(),
            size,
            done: 0,
            wanted: true,
            shares_previous_piece: false,
        };
        let offer = Offer::Files {
            info: Box::new(TorrentInfo {
                info_hash: "0".repeat(40),
                name: "movie".to_owned(),
                private: false,
                files: vec![
                    file(0, "movie/feature.mkv", 2 << 30),
                    file(1, "movie/feature.zh.srt", 120 << 10),
                    file(2, "movie/Sample/movie.sample.mkv", 25 << 20),
                    file(3, "movie/README.txt", 4 << 10),
                    file(4, "movie/poster.jpg", 800 << 10),
                    file(5, "movie/promo.url", 200),
                ],
                done: 0,
                part_file: String::new(),
            }),
            pikpak: false,
        };
        let mut picks = Picks::new(&offer, 1, PathBuf::from("/tmp/save"));
        picks.apply(Pick::OnlyVideos, &offer);
        assert_eq!(picks.wanted, [true, false, true, false, false, false]);
        picks.apply(Pick::ExcludeSmallJunk, &offer);
        // 保留正片与字幕，排除 sample、README.txt、小封面图、promo.url
        assert_eq!(picks.wanted, [true, true, false, false, false, false]);
    }
}
