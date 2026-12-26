//! 等用户的任务在舞台上的选择：选了哪一档、哪条音轨、哪种输出、哪些文件、哪条流、保存到哪。交给服务之前只在界面里，
//! 由主窗口按任务记着；「开始」时照它得出交给服务的 [`Answer`]。

use std::path::PathBuf;

use hs_m3u8_core::Probe;
use hs_m3u8_core::hls::{Preference, Renditions};
use solen_app::web::Container;
use solen_app::{
    Answer, ClipRange, FlvLiveContainer, LiveRecordOptions, LiveStartMode, Offer, OutputKind,
    Recognized, RequiredTracksCheck, Settings, StreamOption, SubtitleDelivery, SubtitleSupport,
    resolve_required_hls_tracks, resolve_required_web_tracks,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSource {
    Default,
    /// 仅自动生成的分类子目录允许在父目录可用时新建。
    CategorySubdir,
    Manual,
}

/// 判断网页视频当前画质与目标容器是否支持内封文本软字幕（MP4 `mov_text` / MKV `subrip`·`ass`）。
pub(crate) fn web_choice_supports_embed(
    option: &solen_app::web::Choice,
    override_container: Option<Container>,
) -> bool {
    let effective = override_container
        .filter(|c| option.allowed_containers().contains(c))
        .unwrap_or(option.container);
    match effective {
        Container::Mp4 | Container::Matroska => true,
        Container::Original => matches!(
            option
                .output_extension_for(Container::Original)
                .to_ascii_lowercase()
                .as_str(),
            "mp4" | "m4v" | "mov" | "mkv"
        ),
    }
}

/// 一个等用户的任务此刻的选择。
#[derive(Debug, Clone, PartialEq)]
pub struct Picks {
    /// 做这些选择时任务进入等用户的先后（[`crate::tasks::Row::since`]）：任务回到准备中再停下（换了请求头、选了流之后
    /// 再选画质）时可选项换了，这份选择随之作废
    pub since: u64,
    /// HLS：选中的变体在 `MasterInfo::variants` 里的下标；网页视频：选中的画质在可选项里的下标；网页里找到的流：第几条
    pub tier: usize,
    /// 选流（[`Offer::Streams`]）时配对合并的独立音轨下标；`None` 表示不合并独立音轨
    pub paired_sound: Option<usize>,
    /// HLS / DASH：选中的一条或多条音轨在 `MasterInfo::audio` 里的下标；为空时按默认音轨（或 `muxed_all_audio`）
    pub audios: Vec<usize>,
    /// HLS / DASH：当所选变体不含 `audio_group`（内嵌复用流）时，是否保留全部内嵌音轨（`Renditions::All`）
    pub muxed_all_audio: bool,
    /// HLS / DASH：是否展开同语言低码率备选音轨（`AudioInfo::alternate`）
    pub show_alternate_audio: bool,
    /// HLS / DASH：选中的一条或多条字幕在 `MasterInfo::subtitles` 里的下标；为空表示不下载字幕
    pub subtitles: Vec<usize>,
    /// HLS / DASH：字幕输出方式（内封 / 外挂 `.srt` / 内封 + 外挂 `.srt`）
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
    /// 点播 HLS / DASH：是否展开/启用时间段裁切
    pub clip_enabled: bool,
    /// 点播裁切起始时刻输入（如 `00:00:03` 或 `00:00:03.200`，空串视为 `0`）
    pub clip_start_text: String,
    /// 点播裁切结束时刻输入（空串视为截取至结尾）
    pub clip_end_text: String,
    /// 种子：与 `TorrentInfo::files` 一一对应，要下
    pub wanted: Vec<bool>,
    /// 种子：交给 PikPak 云离线（整个种子），而不是本机 BT
    pub cloud: bool,
    /// 保存目录（绝对路径）
    pub folder: PathBuf,
    pub folder_source: FolderSource,
}

/// 用户在舞台或统一选轨组件上点的一下。
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    Tier(usize),
    /// 勾选或取消勾选一条音轨（`MasterInfo::audio` 下标）
    Audio(usize),
    /// 无 `audio_group` 的复用流切换默认首轨（`false`）与保留全部内嵌音轨（`true`）
    MuxedAudioAll(bool),
    /// 展开或收起同语言低码率备选音轨（`AudioInfo::alternate`）
    ToggleAlternateAudio,
    /// 清空全部字幕选择（「不下载字幕」）
    ClearSubtitles,
    /// 勾选或取消勾选一条字幕轨（`MasterInfo::subtitles` 下标）
    ToggleSubtitle(usize),
    /// 一键全选当前画质下全部受支持的字幕轨
    SelectAllSubtitles,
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
    /// 展开或关闭点播片段截取
    ToggleClip,
    /// 更新点播片段截取的起止时间输入
    ClipTimes {
        start: String,
        end: String,
    },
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
    /// 可选项 `offer` 的默认选择，存到 `folder`。
    #[cfg(test)]
    pub fn new(offer: &Offer, since: u64, folder: PathBuf) -> Picks {
        Self::new_with_settings(offer, since, folder, None)
    }

    /// 结合全局设置（如预设必选音轨/字幕语言）初始化默认选择；若预设必选语言缺失，绝不静默拿不匹配语言顶替。
    pub fn new_with_settings(
        offer: &Offer,
        since: u64,
        folder: PathBuf,
        settings: Option<&Settings>,
    ) -> Picks {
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

        let mut audios = Vec::new();
        let mut subtitles = Vec::new();
        let mut show_alternate_audio = false;

        if let Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) = offer {
            let (req_aud, req_sub) = settings
                .filter(|_| !probe.live)
                .map(|s| {
                    (
                        s.required_audio_languages.as_slice(),
                        s.required_subtitle_languages.as_slice(),
                    )
                })
                .unwrap_or((&[], &[]));

            if !req_aud.is_empty() || !req_sub.is_empty() {
                let checked = resolve_required_hls_tracks(probe, Some(tier), req_aud, req_sub);
                audios = checked.matched_audio_indices;
                subtitles = checked.matched_subtitle_indices;
                if let Some(master) = &probe.master
                    && audios
                        .iter()
                        .any(|&idx| master.audio.get(idx).is_some_and(|a| a.alternate))
                {
                    show_alternate_audio = true;
                }
            }
            if audios.is_empty() && req_aud.is_empty() {
                audios = default_variant_audios(probe, tier);
            }
        } else if let Offer::WebQuality(resolved) = offer {
            let ui_lang = settings
                .and_then(|s| s.language)
                .unwrap_or_else(solen_app::Language::system);
            let req_sub = settings
                .map(|s| s.required_subtitle_languages.as_slice())
                .unwrap_or(&[]);
            subtitles = solen_app::default_web_subtitles(resolved, tier, ui_lang, req_sub);
        }

        let subtitle_delivery = if let Offer::WebQuality(resolved) = offer
            && !subtitles.is_empty()
            && resolved
                .choices
                .get(tier)
                .is_some_and(|opt| !web_choice_supports_embed(opt, None))
        {
            SubtitleDelivery::SidecarSrt
        } else {
            SubtitleDelivery::default()
        };

        Picks {
            since,
            tier,
            paired_sound: match offer {
                Offer::Streams(s) => s.get(tier).and_then(|v| v.paired_audio),
                _ => None,
            },
            audios,
            muxed_all_audio: false,
            show_alternate_audio,
            subtitles,
            subtitle_delivery,
            output: OutputKind::Mp4,
            audio_only: false,
            more_formats: false,
            web_container: match offer {
                Offer::Confirm(Recognized::Paired { .. }) => Some(Container::Mp4),
                _ => None,
            },
            live_options: LiveRecordOptions::default(),
            flv_container: FlvLiveContainer::Mp4,
            clip_enabled: false,
            clip_start_text: String::new(),
            clip_end_text: String::new(),
            wanted,
            cloud: false,
            folder,
            folder_source: FolderSource::Default,
        }
    }

    /// 当前选定的 HLS/DASH 变体关联了可选独立音轨组、但因必选音轨语言缺失导致尚未勾选任何音轨（须由用户手动点选确认，绝不静默替换为默认轨）。
    pub fn requires_manual_audio_choice(&self, offer: &Offer) -> bool {
        if !self.audios.is_empty() {
            return false;
        }
        let probe = match offer {
            Offer::Quality(p) | Offer::Confirm(Recognized::Hls(p)) => p,
            _ => return false,
        };
        let Some(master) = &probe.master else {
            return false;
        };
        let selected = master
            .variants
            .get(self.tier)
            .unwrap_or(&master.selected.variant);
        let Some(group) = selected.audio_group.as_ref() else {
            return false;
        };
        master.audio.iter().any(|a| &a.group == group)
    }

    /// 检查当前选择下是否存在预设必选音轨或字幕语言在源流中缺失。
    pub fn missing_required_languages(
        &self,
        offer: &Offer,
        settings: Option<&Settings>,
    ) -> Option<RequiredTracksCheck> {
        let settings = settings?;
        if settings.required_audio_languages.is_empty()
            && settings.required_subtitle_languages.is_empty()
        {
            return None;
        }
        let check = match offer {
            Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) if !probe.live => {
                resolve_required_hls_tracks(
                    probe,
                    Some(self.tier),
                    &settings.required_audio_languages,
                    &settings.required_subtitle_languages,
                )
            }
            Offer::WebQuality(resolved) => resolve_required_web_tracks(
                resolved,
                self.tier,
                &settings.required_audio_languages,
                &settings.required_subtitle_languages,
            ),
            _ => return None,
        };
        check.has_missing().then_some(check)
    }

    /// 校验点播时间段裁切输入，返回解析后的 `Option<ClipRange>` 或面向用户的三语即时错误提示。
    pub fn clip_validation(&self, offer: &Offer) -> Result<Option<ClipRange>, String> {
        if !self.clip_enabled {
            return Ok(None);
        }
        let probe = match offer {
            Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) => probe.as_ref(),
            _ => return Ok(None),
        };
        if probe.live {
            return Err(tr!(
                "直播流不支持按时间段裁切",
                "直播串流不支援按時間段裁切",
                "Live streams do not support time-range clipping"
            )
            .to_owned());
        }
        let start_trimmed = self.clip_start_text.trim();
        let end_trimmed = self.clip_end_text.trim();
        if start_trimmed.is_empty() && end_trimmed.is_empty() {
            return Ok(None);
        }
        let start_ms = if start_trimmed.is_empty() {
            0
        } else {
            let us = solen_app::toolbox::parse_user_timestamp_us(start_trimmed).map_err(|_| {
                tr!(
                    "起始时间格式无效（示例：00:00:03 或 00:01:20.500）",
                    "起始時間格式無效（範例：00:00:03 或 00:01:20.500）",
                    "Invalid start timestamp (e.g. 00:00:03 or 00:01:20.500)"
                )
                .to_owned()
            })?;
            u64::try_from(us / 1000).unwrap_or(0)
        };
        let end_ms = if end_trimmed.is_empty() {
            None
        } else {
            let us = solen_app::toolbox::parse_user_timestamp_us(end_trimmed).map_err(|_| {
                tr!(
                    "结束时间格式无效（示例：00:00:07 或 00:02:00.000）",
                    "結束時間格式無效（範例：00:00:07 或 00:02:00.000）",
                    "Invalid end timestamp (e.g. 00:00:07 or 00:02:00.000)"
                )
                .to_owned()
            })?;
            Some(u64::try_from(us / 1000).unwrap_or(0))
        };
        if let Some(end) = end_ms
            && end <= start_ms
        {
            return Err(tr!(
                "结束时间必须晚于起始时间",
                "結束時間必須晚於起始時間",
                "End time must be later than start time"
            )
            .to_owned());
        }
        let duration = crate::format::probe_duration(probe);
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(0);
        if duration_ms > 0 && start_ms >= duration_ms {
            let total_text = crate::format::clock_ms(duration_ms);
            return Err(tr_format!(
                "起始时间超出视频总时长（{total_text}）",
                "起始時間超出影片總時長（{total_text}）",
                "Start time exceeds total duration ({total_text})"
            ));
        }
        ClipRange::from_millis(start_ms, end_ms)
            .map(Some)
            .map_err(|_| {
                tr!(
                    "结束时间必须晚于起始时间",
                    "結束時間必須晚於起始時間",
                    "End time must be later than start time"
                )
                .to_owned()
            })
    }

    /// 照 `pick` 改；对 `offer` 不适用的（下标越界、可选项里没有音轨）不改。
    pub fn apply(&mut self, pick: Pick, offer: &Offer) {
        match pick {
            Pick::Tier(tier) if tier < tiers(offer) => {
                if let Offer::Streams(streams) = offer
                    && self.tier != tier
                {
                    self.paired_sound = streams[tier].paired_audio;
                }
                let was_waiting_manual_audio = self.requires_manual_audio_choice(offer);
                self.tier = tier;
                // 换了变体、音频组或字幕组跟着换了时同步归属
                if let Offer::Quality(probe) = offer
                    && let Some(master) = &probe.master
                {
                    let target_audio_group = master.variants[tier].audio_group.as_ref();
                    self.audios.retain(|&idx| {
                        master
                            .audio
                            .get(idx)
                            .is_some_and(|a| Some(&a.group) == target_audio_group)
                    });
                    if self.audios.is_empty()
                        && target_audio_group.is_some()
                        && !was_waiting_manual_audio
                    {
                        self.audios = default_variant_audios(probe, tier);
                    }
                    let target_sub_group = master.variants[tier].subtitle_group.as_ref();
                    self.subtitles.retain(|&idx| {
                        master
                            .subtitles
                            .get(idx)
                            .is_some_and(|s| Some(&s.group) == target_sub_group)
                    });
                }
                if let Offer::WebQuality(resolved) = offer {
                    self.web_container = None;
                    if resolved
                        .choices
                        .get(tier)
                        .is_some_and(|opt| opt.video.is_none() || opt.is_generic_asset())
                    {
                        self.subtitles.clear();
                    } else if !self.subtitles.is_empty()
                        && resolved
                            .choices
                            .get(tier)
                            .is_some_and(|opt| !web_choice_supports_embed(opt, None))
                    {
                        self.subtitle_delivery = SubtitleDelivery::SidecarSrt;
                    }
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
                    self.paired_sound = audio;
                }
            }
            Pick::Audio(audio) => {
                if let Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) = offer
                    && let Some(master) = &probe.master
                    && let Some(info) = master.audio.get(audio)
                {
                    let selected_variant = master
                        .variants
                        .get(self.tier)
                        .unwrap_or(&master.selected.variant);
                    if selected_variant.audio_group.as_ref() == Some(&info.group) {
                        if let Some(pos) = self.audios.iter().position(|&x| x == audio) {
                            // 至少保留 1 条选中音轨，防止误点把视频静默变无声
                            if self.audios.len() > 1 {
                                self.audios.remove(pos);
                            }
                        } else {
                            self.audios.push(audio);
                            self.audios.sort_unstable();
                        }
                    }
                }
            }
            Pick::MuxedAudioAll(all) => {
                self.muxed_all_audio = all;
            }
            Pick::ToggleAlternateAudio => {
                self.show_alternate_audio = !self.show_alternate_audio;
            }
            Pick::ClearSubtitles => {
                self.subtitles.clear();
            }
            Pick::ToggleSubtitle(index) => {
                if let Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) = offer
                    && let Some(master) = &probe.master
                    && let Some(sub_info) = master.subtitles.get(index)
                {
                    let selected_variant = master
                        .variants
                        .get(self.tier)
                        .unwrap_or(&master.selected.variant);
                    if selected_variant.subtitle_group.as_ref() == Some(&sub_info.group)
                        && matches!(sub_info.support, SubtitleSupport::Supported)
                    {
                        if let Some(pos) = self.subtitles.iter().position(|&x| x == index) {
                            self.subtitles.remove(pos);
                        } else {
                            self.subtitles.push(index);
                            self.subtitles.sort_unstable();
                        }
                    }
                } else if let Offer::WebQuality(resolved) = offer
                    && index < resolved.media.subtitles.len()
                    && resolved
                        .choices
                        .get(self.tier)
                        .is_some_and(|opt| opt.video.is_some() && !opt.is_generic_asset())
                {
                    if let Some(pos) = self.subtitles.iter().position(|&x| x == index) {
                        self.subtitles.remove(pos);
                    } else {
                        self.subtitles.push(index);
                        self.subtitles.sort_unstable();
                    }
                    if !self.subtitles.is_empty()
                        && resolved
                            .choices
                            .get(self.tier)
                            .is_some_and(|opt| !web_choice_supports_embed(opt, self.web_container))
                    {
                        self.subtitle_delivery = SubtitleDelivery::SidecarSrt;
                    }
                }
            }
            Pick::SelectAllSubtitles => {
                if let Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) = offer
                    && let Some(master) = &probe.master
                {
                    let selected_variant = master
                        .variants
                        .get(self.tier)
                        .unwrap_or(&master.selected.variant);
                    if let Some(group) = selected_variant.subtitle_group.as_ref() {
                        self.subtitles = master
                            .subtitles
                            .iter()
                            .filter(|s| {
                                &s.group == group && matches!(s.support, SubtitleSupport::Supported)
                            })
                            .map(|s| s.index)
                            .collect();
                    }
                } else if let Offer::WebQuality(resolved) = offer
                    && resolved
                        .choices
                        .get(self.tier)
                        .is_some_and(|opt| opt.video.is_some() && !opt.is_generic_asset())
                {
                    self.subtitles = (0..resolved.media.subtitles.len()).collect();
                    if !self.subtitles.is_empty()
                        && resolved
                            .choices
                            .get(self.tier)
                            .is_some_and(|opt| !web_choice_supports_embed(opt, self.web_container))
                    {
                        self.subtitle_delivery = SubtitleDelivery::SidecarSrt;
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
                if let Offer::WebQuality(resolved) = offer
                    && !self.subtitles.is_empty()
                    && resolved
                        .choices
                        .get(self.tier)
                        .is_some_and(|opt| !web_choice_supports_embed(opt, Some(container)))
                {
                    self.subtitle_delivery = SubtitleDelivery::SidecarSrt;
                }
            }
            Pick::ToggleClip => {
                self.clip_enabled = !self.clip_enabled;
            }
            Pick::ClipTimes { start, end } => {
                self.clip_start_text = start;
                self.clip_end_text = end;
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

    /// 交给服务的回答（含动态三语校验消息，如截取时间段越界）。
    pub fn answer_checked(&self, offer: &Offer) -> Result<Answer, String> {
        let folder = self.folder.clone();
        Ok(match offer {
            Offer::Quality(probe) => {
                if self.requires_manual_audio_choice(offer) {
                    return Err(tr!(
                        "源流缺少预设必选音轨语言，请先手动选择至少一条音轨",
                        "來源串流缺少預設必選音軌語言，請先手動選擇至少一條音軌",
                        "Required audio language is missing; select at least one audio track"
                    )
                    .to_owned());
                }
                let clip = self.clip_validation(offer)?;
                Answer::Hls {
                    preference: self.preference(probe).map_err(str::to_owned)?,
                    output: self.output,
                    subtitles: if self.output == OutputKind::Hls {
                        SubtitleDelivery::Embed
                    } else {
                        self.subtitle_delivery
                    },
                    audio_only: self.audio_only,
                    clip,
                    live_options: if probe.live {
                        self.live_options
                    } else {
                        LiveRecordOptions::default()
                    },
                    folder,
                }
            }
            Offer::WebQuality(resolved) => {
                let can_sub = resolved
                    .choices
                    .get(self.tier)
                    .is_some_and(|opt| opt.video.is_some() && !opt.is_generic_asset());
                let subtitles = if can_sub {
                    self.subtitles
                        .iter()
                        .copied()
                        .filter(|&idx| idx < resolved.media.subtitles.len())
                        .collect()
                } else {
                    Vec::new()
                };
                let delivery = if !subtitles.is_empty()
                    && resolved
                        .choices
                        .get(self.tier)
                        .is_some_and(|opt| !web_choice_supports_embed(opt, self.web_container))
                {
                    SubtitleDelivery::SidecarSrt
                } else {
                    self.subtitle_delivery
                };
                Answer::Web {
                    choice: self.tier,
                    container: self.web_container,
                    subtitles,
                    subtitle_delivery: delivery,
                    folder,
                }
            }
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
                    )
                    .to_owned());
                }
                Answer::Files { wanted, folder }
            }
            Offer::Confirm(Recognized::File(_)) => Answer::File { folder },
            Offer::Confirm(Recognized::Paired { .. }) => Answer::Paired {
                container: self.web_container.unwrap_or(Container::Mp4),
                folder,
            },
            Offer::Confirm(Recognized::Hls(probe)) => {
                if self.requires_manual_audio_choice(offer) {
                    return Err(tr!(
                        "源流缺少预设必选音轨语言，请先手动选择至少一条音轨",
                        "來源串流缺少預設必選音軌語言，請先手動選擇至少一條音軌",
                        "Required audio language is missing; select at least one audio track"
                    )
                    .to_owned());
                }
                let clip = self.clip_validation(offer)?;
                Answer::Hls {
                    preference: self.preference(probe).map_err(str::to_owned)?,
                    output: self.output,
                    subtitles: if self.output == OutputKind::Hls {
                        SubtitleDelivery::Embed
                    } else {
                        self.subtitle_delivery
                    },
                    audio_only: self.audio_only,
                    clip,
                    live_options: if probe.live {
                        self.live_options
                    } else {
                        LiveRecordOptions::default()
                    },
                    folder,
                }
            }
            Offer::Confirm(Recognized::FlvLive(_)) => Answer::FlvLive {
                container: self.flv_container,
                max_duration_secs: self.live_options.max_duration_secs,
                folder,
            },
            Offer::Streams(streams) if self.stream_usable_in(streams) => Answer::Tracks {
                index: self.tier,
                audio: self.paired_sound,
                folder: None,
                name: None,
            },
            Offer::Streams(_) => {
                return Err(tr!(
                    "这条视频流无法使用",
                    "這條影音串流無法使用",
                    "This stream is unavailable"
                )
                .to_owned());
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

    /// 仅供只读输出文件名、扩展名与磁盘空间预览的回答：跳过必选音轨未选门禁与未完成的裁切时间框输入，避免将选轨待确认态误当作保存目录故障展开。
    pub fn preview_answer(&self, offer: &Offer) -> Result<Answer, String> {
        let folder = self.folder.clone();
        match offer {
            Offer::Quality(probe) | Offer::Confirm(Recognized::Hls(probe)) => Ok(Answer::Hls {
                preference: self.preference(probe).map_err(str::to_owned)?,
                output: self.output,
                subtitles: if self.output == OutputKind::Hls {
                    SubtitleDelivery::Embed
                } else {
                    self.subtitle_delivery
                },
                audio_only: self.audio_only,
                clip: self.clip_validation(offer).ok().flatten(),
                live_options: if probe.live {
                    self.live_options
                } else {
                    LiveRecordOptions::default()
                },
                folder,
            }),
            _ => self.answer_checked(offer),
        }
    }

    /// 兼容静态借用的回答入口（内部转发至 [`Self::answer_checked`]）。
    pub fn answer(&self, offer: &Offer) -> Result<Answer, String> {
        self.answer_checked(offer)
    }

    /// HLS / DASH 的多音轨、多字幕选轨偏好。
    fn preference(&self, probe: &Probe) -> Result<Preference, &'static str> {
        let variant = probe.master.as_ref().map(|_| self.tier);
        let audios = (!self.audios.is_empty()).then_some(self.audios.as_slice());
        let subs = (!self.subtitles.is_empty()).then_some(self.subtitles.as_slice());
        let mut pref = solen_app::track_preference_multi(probe, variant, audios, subs)?;
        if self.audios.is_empty() && self.muxed_all_audio {
            let no_audio_group = probe.master.as_ref().is_none_or(|m| {
                m.variants
                    .get(self.tier)
                    .unwrap_or(&m.selected.variant)
                    .audio_group
                    .is_none()
            });
            if no_audio_group {
                pref.audio = Renditions::All;
            }
        }
        Ok(pref)
    }
}

fn default_variant_audios(probe: &Probe, tier: usize) -> Vec<usize> {
    let Some(master) = &probe.master else {
        return Vec::new();
    };
    let Some(variant) = master.variants.get(tier) else {
        return Vec::new();
    };
    let Some(group) = variant.audio_group.as_ref() else {
        return Vec::new();
    };
    if variant.index == master.selected.variant.index {
        let from_selected: Vec<usize> = master
            .selected
            .audio
            .iter()
            .filter(|a| &a.group == group)
            .map(|a| a.index)
            .collect();
        if !from_selected.is_empty() {
            return from_selected;
        }
    }
    if let Some(def) = master
        .audio
        .iter()
        .find(|a| &a.group == group && !a.alternate && a.default)
        .or_else(|| {
            master
                .audio
                .iter()
                .find(|a| &a.group == group && !a.alternate)
        })
        .or_else(|| master.audio.iter().find(|a| &a.group == group))
    {
        vec![def.index]
    } else {
        Vec::new()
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
