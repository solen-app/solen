//! 网页视频（插件解析出的）的画质选项：每档清晰度挑一个视频、配一条音轨，另有只要音频的；每一路定下由谁下载。

use std::cmp::Ordering;
use std::num::NonZeroU32;

use hs_m3u8_core::Url;
use solen_plugin::{DownloadBy, Format, FormatKey, Media, Protocol, Size, Track};

/// 视频的编码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp9,
    Av1,
    /// 其余，插件给的写法
    Other(String),
    /// 网站没说
    Unknown,
}

impl VideoCodec {
    fn of(track: &Track) -> VideoCodec {
        let Track::Codec(codec) = track else {
            return VideoCodec::Unknown;
        };
        let lower = codec.to_ascii_lowercase();
        if lower.starts_with("avc") || lower == "h264" {
            VideoCodec::H264
        } else if lower.starts_with("hev") || lower.starts_with("hvc") || lower == "h265" {
            VideoCodec::Hevc
        } else if lower.starts_with("vp09") || lower == "vp9" {
            VideoCodec::Vp9
        } else if lower.starts_with("av01") || lower == "av1" {
            VideoCodec::Av1
        } else {
            VideoCodec::Other(codec.clone())
        }
    }
}

/// 音频的编码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Opus,
    Mp3,
    Ac3,
    Eac3,
    Flac,
    Alac,
    Vorbis,
    Other(String),
    Unknown,
}

impl AudioCodec {
    fn of(track: &Track) -> AudioCodec {
        let Track::Codec(codec) = track else {
            return AudioCodec::Unknown;
        };
        let lower = codec.to_ascii_lowercase();
        // mp4a.40.34 是 MP3 放进 MP4 的写法，先于别的 mp4a 判
        if lower == "mp3" || lower == "mp4a.40.34" {
            AudioCodec::Mp3
        } else if lower.starts_with("mp4a") || lower == "aac" {
            AudioCodec::Aac
        } else if lower == "opus" {
            AudioCodec::Opus
        } else if lower == "ac-3" || lower == "ac3" {
            AudioCodec::Ac3
        } else if lower == "ec-3" || lower == "eac3" {
            AudioCodec::Eac3
        } else if lower == "flac" {
            AudioCodec::Flac
        } else if lower == "alac" {
            AudioCodec::Alac
        } else if lower == "vorbis" {
            AudioCodec::Vorbis
        } else {
            AudioCodec::Other(codec.clone())
        }
    }
}

/// 一路由谁下载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// 自己的引擎：http(s) 文件走分段下载，HLS 走 HLS 引擎
    Own,
    /// 交回插件 `download` 操作下载：插件声明 `download: "plugin"` 的（如需要模拟浏览器 TLS 指纹、DASH 分片、内联密钥等）
    Plugin,
    /// 这一版下不了：原因
    Unsupported(&'static str),
}

/// 判断 `format` 是否为可由宿主 Rust `hs-m3u8` 引擎高速并发接管的非 DRM DASH 清单流，并返回其 `http(s)://` 清单地址。
///
/// 满足以下全部条件时返回清单地址：
/// - 协议为 [`Protocol::Dash`] 且无须回调插件的自定义钩子或分片附加参数；
/// - 非纯 WebM 容器、非 Vorbis 音频（`hs-m3u8-dash` 仅处理 fMP4/MP4 族分片，WebM 安全回退原链路）；
/// - 具备合法 `http(s)://` `manifest_url`（或 `download == DownloadBy::Auto` 时的 `format.url`）。
pub fn own_dash_manifest(format: &Format) -> Option<&str> {
    if format.protocol != Protocol::Dash {
        return None;
    }
    if !format.hooks.is_empty() || format.segment_query.is_some() || format.key_query.is_some() {
        return None;
    }
    if format
        .ext
        .as_deref()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("webm"))
        || AudioCodec::of(&format.audio) == AudioCodec::Vorbis
    {
        return None;
    }
    format
        .manifest_url
        .as_deref()
        .filter(|url| web_address(url))
        .or_else(|| {
            (format.download == DownloadBy::Auto && web_address(&format.url))
                .then_some(format.url.as_str())
        })
}

/// 格式 `format` 由谁下载（确定受 DRM 保护的格式插件已滤掉，不在这里）。
///
/// 具备合法非 DRM DASH 清单地址且容器兼容的格式优先由应用自身 `hs-m3u8` 引擎并发接管；其余显式标有
/// `download: "plugin"` 的交回插件 `download` 操作；`download: "auto"` 将地址为 `http(s)` 的 `http` 与 `hls`
/// 交由应用自身引擎（`hooks`、`segment_query`、`key_query` 仅对 `hls` 生效），未标 `"plugin"` 的其他协议一律视为不支持。
pub fn route(format: &Format) -> Route {
    if own_dash_manifest(format).is_some() {
        return Route::Own;
    }
    if format.download == DownloadBy::Plugin {
        return Route::Plugin;
    }
    if !web_address(&format.url) {
        return Route::Unsupported("下载地址不是 HTTP 或 HTTPS");
    }
    let has_hls_extras =
        !format.hooks.is_empty() || format.segment_query.is_some() || format.key_query.is_some();
    match &format.protocol {
        Protocol::Hls => Route::Own,
        Protocol::Http if has_hls_extras => Route::Unsupported("仅 HLS 格式支持回调或附加分片参数"),
        Protocol::Http => Route::Own,
        Protocol::Dash => Route::Unsupported("暂不支持直接下载该 DASH 格式"),
        Protocol::Other(protocol) if protocol.starts_with("rtmp") => {
            Route::Unsupported("暂不支持 RTMP")
        }
        Protocol::Other(_) => Route::Unsupported("暂不支持该传输协议"),
    }
}

/// `url` 是不是 http(s) 地址：自己的两个引擎只认这两种。
fn web_address(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// 输出的容器：两路时合并成它，一路时转封装成它（交回插件下的 HLS 写出的是各分片接起来的）或保持原样。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    /// MP4 放不下的编码（Vorbis 等）
    Matroska,
    /// 只有一路、不转封装：保持原来的格式（扩展名见 [`Choice::ext`]）
    Original,
}

/// 一个画质选项。
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// 视频的格式；只要音频时为 None
    pub video: Option<FormatKey>,
    /// 另配的音频的格式（或只要音频时提取音频的格式）；视频本身带音频、或没有可配的音频时为 None
    pub audio: Option<FormatKey>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_codec: Option<VideoCodec>,
    pub audio_codec: Option<AudioCodec>,
    /// 各路大小之和；有一路不知道时为 None，有一路是估算的则整体是估算的
    pub size: Option<Size>,
    pub container: Container,
    /// 输出的扩展名
    pub ext: String,
    /// HDR 等，SDR 为 None
    pub dynamic_range: Option<String>,
}

impl Choice {
    /// 分辨率短边（像素；竖屏视频按短边比，仅有高度时取高度）。
    pub fn short_side(&self) -> Option<u32> {
        match (self.width, self.height) {
            (Some(width), Some(height)) => Some(width.min(height)),
            (_, height) => height,
        }
    }

    /// 是否为显式无音视频轨的单文件通用资产选项（`video: "none", audio: "none"`）。
    pub fn is_generic_asset(&self) -> bool {
        self.video_codec.is_none()
            && self.audio_codec.is_none()
            && self.video.as_ref().is_some_and(|key| {
                matches!(key.video, Track::Absent) && matches!(key.audio, Track::Absent)
            })
            && self.audio.is_none()
    }

    /// 是否为单路流（只含一路音视频或纯音频，不需要宿主双轨合并；可直接以原格式保存并保留源容器封面与章节）。
    pub fn is_single_lane(&self) -> bool {
        self.video.is_some() ^ self.audio.is_some()
    }

    /// 若所选编码明确不能装入 MP4，返回面向用户的说明原因。
    pub fn mp4_incompatible_reason(&self) -> Option<&'static str> {
        if self.audio_codec == Some(AudioCodec::Vorbis) {
            return Some("MP4 不支持 Vorbis 音频，请使用 MKV 或原格式");
        }
        None
    }

    /// 当前档位允许用户选择的输出容器列表（按 原格式 / MP4 / MKV 顺序）。
    pub fn allowed_containers(&self) -> Vec<Container> {
        if self.is_generic_asset() {
            return vec![Container::Original];
        }
        let mut out = Vec::with_capacity(3);
        if self.is_single_lane() {
            out.push(Container::Original);
        }
        if self.mp4_incompatible_reason().is_none() {
            out.push(Container::Mp4);
        }
        out.push(Container::Matroska);
        out
    }

    /// 按选定容器计算成品扩展名（不含点号）。
    pub fn output_extension_for(&self, container: Container) -> String {
        match container {
            Container::Original => self
                .video
                .as_ref()
                .or(self.audio.as_ref())
                .and_then(|key| key.ext.as_deref())
                .filter(|ext| !ext.is_empty())
                .unwrap_or(&self.ext)
                .to_owned(),
            Container::Mp4 => if self.video.is_none() { "m4a" } else { "mp4" }.to_owned(),
            Container::Matroska => if self.video.is_none() { "mka" } else { "mkv" }.to_owned(),
        }
    }
}

/// 按画质上限从 `choices`（已按清晰度降序排好，末尾可为只要音频）中选出默认推荐下标（规则同核心
/// `VariantPreference`）：
/// - 未设上限或没有标明分辨率的视频候选时取首项（`0`）；
/// - 存在短边 `<= max_height` 的视频候选时取其中短边最大的（同短边取下标更小者）；
/// - 标明分辨率的视频候选全部高于上限时，自动回退取短边最小的（最接近上限的最低档，同短边取下标更小者）。
pub fn pick_preferred(choices: &[Choice], max_height: Option<NonZeroU32>) -> usize {
    let Some(limit) = max_height.map(NonZeroU32::get) else {
        return 0;
    };
    let with_res: Vec<(usize, u32)> = choices
        .iter()
        .enumerate()
        .filter(|(_, choice)| choice.video.is_some())
        .filter_map(|(index, choice)| choice.short_side().map(|side| (index, side)))
        .collect();
    if with_res.is_empty() {
        return 0;
    }
    if let Some((index, _)) = with_res
        .iter()
        .copied()
        .filter(|&(_, side)| side <= limit)
        .max_by(|(i1, s1), (i2, s2)| s1.cmp(s2).then_with(|| i2.cmp(i1)))
    {
        return index;
    }
    with_res
        .into_iter()
        .min_by(|(i1, s1), (i2, s2)| s1.cmp(s2).then_with(|| i1.cmp(i2)))
        .map_or(0, |(index, _)| index)
}

/// 画质的取向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preference {
    /// 同一清晰度先选 H.264 + AAC、SDR：合出的 MP4 在各平台自带的播放器里都能放
    Compatible,
    /// 同一清晰度选码率最高的（多为 AV1 或 VP9 + Opus）
    Quality,
}

/// `media` 的画质选项：每档清晰度一个（高的在前），最后是只要音频的（有可单独下的音频时）。没有能下的格式时为空。
/// 要合并的视频编码须是合并认得的（见 [`VideoCodec`] 里有名字的）；独立音频排除明确不支持的编码（[`AudioCodec::Other`]），
/// 未标明编码（[`AudioCodec::Unknown`]，如 HLS `#EXT-X-MEDIA` 独立音轨）但容器可合并的音频仍参与配对。
pub fn choices(media: &Media, preference: Preference) -> Vec<Choice> {
    let usable: Vec<&Format> = media
        .formats
        .iter()
        .filter(|format| !matches!(route(format), Route::Unsupported(_)))
        .collect();
    let audio_only: Vec<&Format> = usable
        .iter()
        .copied()
        .filter(|format| !format.video.maybe() && format.audio.maybe())
        .collect();
    let with_video: Vec<&Format> = usable
        .iter()
        .copied()
        .filter(|format| {
            format.video.maybe()
                && (!matches!(format.audio, Track::Absent)
                    || (mergeable(format)
                        && !matches!(
                            VideoCodec::of(&format.video),
                            VideoCodec::Other(_) | VideoCodec::Unknown
                        )))
        })
        .collect();
    let pairable: Vec<&Format> = audio_only
        .iter()
        .copied()
        .filter(|format| {
            mergeable(format) && !matches!(AudioCodec::of(&format.audio), AudioCodec::Other(_))
        })
        .collect();
    let can_pair_audio = !pairable.is_empty();
    let mut heights: Vec<Option<u32>> = with_video.iter().map(|format| format.height).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    let mut found = Vec::new();
    for height in heights {
        let best = with_video
            .iter()
            .copied()
            .filter(|format| format.height == height)
            .max_by(|a, b| compare_video(a, b, preference, can_pair_audio))
            .expect("这一档至少有一个格式");
        let codec = VideoCodec::of(&best.video);
        // 视频本身就带音频（或没说）时不另配
        let paired = if matches!(best.audio, Track::Absent) {
            best_audio(&pairable, Some(&codec), preference)
        } else {
            None
        };
        found.push(choice_of(best, paired));
    }
    if let Some(audio) = best_audio(&audio_only, None, preference) {
        found.push(choice_of(audio, None));
    } else if let Some(extracted) = extractable_audio(&with_video, preference) {
        found.push(extracted);
    }
    for asset in usable.iter().copied().filter(|format| {
        matches!(format.video, Track::Absent) && matches!(format.audio, Track::Absent)
    }) {
        found.push(generic_asset_choice(asset));
    }
    found
}

/// 插件给出不全的媒体（[`Media::incomplete`]：网站改版、播放器的验证没过）、没有能下的格式时，换插件的新版为什么没
/// 换成。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Freshness {
    /// 在用的已是插件渠道上的最新版（查过，或刚换上最新的仍不全）：渠道名
    Latest(String),
    /// 渠道上最新的是用户换回上一版时换下的：自动更新不装它
    Skipped(String),
    /// 渠道上最新的多出了权限或新出现了重合主机：要用户确认后更新
    Confirm(String),
    /// 查不了或没换成：原因
    Unknown(String),
}

/// [`choices`] 为空时的原因：解不出挑战（`incomplete`）时按换新的结果 `freshness` 说怎么办；有的格式有 DRM 时说
/// DRM；有这一版下不了的协议时列出；都不是时说明返回的格式中没有视频或音频。带诊断警告时一并附上。
pub fn no_choice_reason(media: &Media, freshness: Option<&Freshness>) -> String {
    let warnings = |said: &str| {
        if media.warnings.is_empty() {
            said.to_owned()
        } else {
            format!("{said}。插件警告：{}", media.warnings.join("；"))
        }
    };
    if media.incomplete {
        let unsolved = "无法通过网站播放器的验证，未取得视频地址";
        return warnings(&match freshness {
            Some(Freshness::Latest(channel)) => format!(
                "{unsolved}；插件已是「{channel}」渠道上的最新版本，可切换到更新更快的渠道，或稍后重试"
            ),
            Some(Freshness::Skipped(version)) | Some(Freshness::Confirm(version)) => {
                format!("{unsolved}；请将插件更新到 {version} 后重试")
            }
            Some(Freshness::Unknown(why)) => {
                format!("{unsolved}；插件未能更新（{why}），请检查插件更新后重试")
            }
            None => format!("{unsolved}，请检查插件更新后重试"),
        });
    }
    if media.has_drm {
        return "部分格式有 DRM 保护，其余格式的协议不支持".to_owned();
    }
    let unsupported: std::collections::BTreeSet<&str> = media
        .formats
        .iter()
        .filter(|format| format.video.maybe() || format.audio.maybe())
        .filter_map(|format| match route(format) {
            Route::Unsupported(reason) => Some(reason),
            Route::Own | Route::Plugin => None,
        })
        .collect();
    if !unsupported.is_empty() {
        return unsupported.into_iter().collect::<Vec<_>>().join("；");
    }
    warnings("解析返回的格式中没有视频或音频")
}

/// 合并收不收 `format` 下到的文件：合并只收 MP4（含 M4A）、Matroska（含 WebM）、TS 与裸 AAC、MP3。HLS 与 DASH 下到的
/// 是 MP4、TS 或分片接起来的 MP4、WebM；别的按扩展名。
fn mergeable(format: &Format) -> bool {
    match format.protocol {
        Protocol::Hls | Protocol::Dash => true,
        Protocol::Http | Protocol::Other(_) => format.ext.as_deref().is_some_and(|ext| {
            [
                "mp4", "m4a", "m4v", "mkv", "mka", "webm", "ts", "aac", "mp3",
            ]
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
        }),
    }
}

/// 同一档清晰度里比较视频：最终有音频的优先于配不到音频的纯视频；自己下的先于交回插件的；兼容优先时 H.264、SDR 在前；
/// 帧率只分是否超过 30 fps（同核心 `VariantOrder` 规则，避免 30 fps 压过 29.97 fps 高码率），同类再比码率。
fn compare_video(a: &Format, b: &Format, preference: Preference, can_pair_audio: bool) -> Ordering {
    let key = |format: &Format| {
        let has_audio = !matches!(format.audio, Track::Absent) || can_pair_audio;
        let own = route(format) == Route::Own;
        let compatible = preference == Preference::Compatible;
        let h264 = compatible && VideoCodec::of(&format.video) == VideoCodec::H264;
        let sdr = compatible
            && format
                .dynamic_range
                .as_deref()
                .is_none_or(|range| range.eq_ignore_ascii_case("SDR"));
        let high_fps = format.fps.is_some_and(|fps| fps > 30.0);
        let bitrate = format.bitrate.unwrap_or(0.0);
        (has_audio, own, h264, sdr, high_fps, bitrate)
    };
    let (a_audio, a_own, a_h264, a_sdr, a_fps, a_br) = key(a);
    let (b_audio, b_own, b_h264, b_sdr, b_fps, b_br) = key(b);
    (a_audio, a_own, a_h264, a_sdr, a_fps)
        .cmp(&(b_audio, b_own, b_h264, b_sdr, b_fps))
        .then_with(|| a_br.total_cmp(&b_br))
}

/// 配给 `video` 编码的音频（`video` 为 None 时为只要音频的选项）：本来的语言在前；自己下的先于交回插件的；
/// 配 H.264、HEVC 时 AAC 在前，配 VP9、AV1 时 Opus 在前；只要音频时兼容优先选 AAC、画质优先不偏编码直接比码率。
fn best_audio<'a>(
    audio: &[&'a Format],
    video: Option<&VideoCodec>,
    preference: Preference,
) -> Option<&'a Format> {
    let preferred_codec = match (video, preference) {
        (Some(VideoCodec::Vp9 | VideoCodec::Av1), _) => Some(AudioCodec::Opus),
        (Some(_), _) | (None, Preference::Compatible) => Some(AudioCodec::Aac),
        (None, Preference::Quality) => None,
    };
    let rank = |format: &Format| {
        let language = format.language_preference.unwrap_or(-1).clamp(-100, 100);
        let own = route(format) == Route::Own;
        let codec = preferred_codec
            .as_ref()
            .is_some_and(|wanted| AudioCodec::of(&format.audio) == *wanted);
        let bitrate = format.bitrate.unwrap_or(0.0);
        (language, own, codec, bitrate)
    };
    audio.iter().copied().max_by(|a, b| {
        let (a_lang, a_own, a_codec, a_br) = rank(a);
        let (b_lang, b_own, b_codec, b_br) = rank(b);
        (a_lang, a_own, a_codec)
            .cmp(&(b_lang, b_own, b_codec))
            .then_with(|| a_br.total_cmp(&b_br))
    })
}

/// 来源没有独立纯音频格式时，从带音频且可无损提取原音轨的混流格式中合成「只要音频」选项（输出 `.m4a` 或 `.mka`）。
fn extractable_audio(with_video: &[&Format], preference: Preference) -> Option<Choice> {
    let candidates: Vec<&Format> = with_video
        .iter()
        .copied()
        .filter(|format| {
            format.audio.maybe()
                && mergeable(format)
                && !matches!(
                    AudioCodec::of(&format.audio),
                    AudioCodec::Other(_) | AudioCodec::Unknown
                )
        })
        .collect();
    let best = best_audio(&candidates, None, preference)?;
    let audio_codec = AudioCodec::of(&best.audio);
    let (container, ext) = if audio_codec == AudioCodec::Vorbis {
        (Container::Matroska, "mka".to_owned())
    } else {
        (Container::Mp4, "m4a".to_owned())
    };
    Some(Choice {
        video: None,
        audio: Some(best.key()),
        width: None,
        height: None,
        fps: None,
        video_codec: None,
        audio_codec: Some(audio_codec),
        size: best.size,
        container,
        ext,
        dynamic_range: None,
    })
}

/// 显式声明无音视频轨（`video: "none", audio: "none"`）的单文件通用资产选项：保持原始扩展名与 `Container::Original`。
fn generic_asset_choice(asset: &Format) -> Choice {
    Choice {
        video: Some(asset.key()),
        audio: None,
        width: None,
        height: None,
        fps: None,
        video_codec: None,
        audio_codec: None,
        size: asset.size,
        container: Container::Original,
        ext: asset.ext.clone().unwrap_or_else(|| "bin".to_owned()),
        dynamic_range: None,
    }
}

/// 由视频（或只要音频时的音频）`main` 与另配的音频 `audio` 组成的选项。
fn choice_of(main: &Format, audio: Option<&Format>) -> Choice {
    let has_video = main.video.maybe();
    let video_codec = has_video.then(|| VideoCodec::of(&main.video));
    let audio_codec = match audio {
        Some(audio) => Some(AudioCodec::of(&audio.audio)),
        None if main.audio.maybe() => Some(AudioCodec::of(&main.audio)),
        None => None,
    };
    let size = match audio {
        Some(audio) => main.size.zip(audio.size).map(|(a, b)| Size {
            bytes: a.bytes + b.bytes,
            exact: a.exact && b.exact,
        }),
        None => main.size,
    };
    let (container, ext) = match audio {
        // 合并：MP4 放不下的编码出 MKV；未声明音频编码但来源为 HLS 或 MP4/M4A/AAC/MP3 容器时仍出 MP4
        Some(audio_fmt) => {
            let unknown_audio_mp4 = audio_codec == Some(AudioCodec::Unknown)
                && (audio_fmt.protocol == Protocol::Hls
                    || audio_fmt.ext.as_deref().is_some_and(|ext| {
                        ["mp4", "m4a", "aac", "mp3"]
                            .iter()
                            .any(|known| ext.eq_ignore_ascii_case(known))
                    }));
            let mp4 = !matches!(
                (&video_codec, &audio_codec),
                (Some(VideoCodec::Other(_) | VideoCodec::Unknown), _)
                    | (_, Some(AudioCodec::Vorbis | AudioCodec::Other(_)))
            ) && (audio_codec != Some(AudioCodec::Unknown) || unknown_audio_mp4);
            if mp4 {
                (Container::Mp4, "mp4".to_owned())
            } else {
                (Container::Matroska, "mkv".to_owned())
            }
        }
        // 单路 HLS：纯音频出 M4A，视频出 MP4。插件可能返回拼接的 TS，扩展名可能是 `m3u8`。
        None if main.protocol == Protocol::Hls && !has_video => (Container::Mp4, "m4a".to_owned()),
        None if main.protocol == Protocol::Hls => (Container::Mp4, "mp4".to_owned()),
        // 单路纯音频 MP4 直接保存为 M4A（标准纯音频 MP4），其余纯音频（如 `.m4a`、`.opus`、`.webm`）保持原样。
        None if !has_video
            && main
                .ext
                .as_deref()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")) =>
        {
            (Container::Original, "m4a".to_owned())
        }
        None => (
            Container::Original,
            main.ext.clone().unwrap_or_else(|| "bin".to_owned()),
        ),
    };
    Choice {
        video: has_video.then(|| main.key()),
        audio: match audio {
            Some(audio) => Some(audio.key()),
            None if !has_video => Some(main.key()),
            None => None,
        },
        width: has_video.then_some(main.width).flatten(),
        height: has_video.then_some(main.height).flatten(),
        fps: has_video.then_some(main.fps).flatten(),
        video_codec,
        audio_codec,
        size,
        container,
        ext,
        dynamic_range: main
            .dynamic_range
            .clone()
            .filter(|range| !range.eq_ignore_ascii_case("SDR")),
    }
}

#[cfg(test)]
mod tests {
    use solen_plugin::Live;

    use super::*;

    fn format(
        id: &str,
        video: Option<&str>,
        audio: Option<&str>,
        height: Option<u32>,
        tbr: f64,
    ) -> Format {
        let track = |codec: Option<&str>| match codec {
            Some("none") => Track::Absent,
            Some(codec) => Track::Codec(codec.to_owned()),
            None => Track::Unknown,
        };
        Format {
            id: id.to_owned(),
            url: format!("https://v.example/{id}"),
            protocol: Protocol::Http,
            ext: Some(if audio == Some("opus") { "webm" } else { "mp4" }.to_owned()),
            video: track(video),
            audio: track(audio),
            width: None,
            height,
            fps: Some(30.0),
            bitrate: Some(tbr),
            size: Some(Size {
                bytes: 1000,
                exact: true,
            }),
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

    fn info(formats: Vec<Format>) -> Media {
        Media {
            source: "Youtube".to_owned(),
            id: "x".to_owned(),
            title: "t".to_owned(),
            page_url: None,
            duration: Some(60.0),
            thumbnail: None,
            live: Live::No,
            uploader: None,
            formats,
            subtitles: Vec::new(),
            has_drm: false,
            warnings: Vec::new(),
            incomplete: false,
            cookies: Vec::new(),
            expected_checksum: None,
        }
    }

    #[test]
    fn the_reason_for_no_choice_names_what_was_missing() {
        let mut storyboard = format("sb0", Some("none"), Some("none"), Some(45), 0.0);
        storyboard.protocol = Protocol::Other("mhtml".to_owned());
        storyboard.ext = Some("mhtml".to_owned());
        let mut images = info(vec![storyboard]);
        assert!(choices(&images, Preference::Compatible).is_empty());
        assert_eq!(
            no_choice_reason(&images, None),
            "解析返回的格式中没有视频或音频"
        );
        images.warnings = vec!["Only images are available for download".to_owned()];
        assert_eq!(
            no_choice_reason(&images, None),
            "解析返回的格式中没有视频或音频。插件警告：Only images are available for download"
        );

        let mut rtmp = format("r", Some("avc1"), Some("mp4a.40.2"), Some(720), 1.0);
        rtmp.protocol = Protocol::Other("rtmp".to_owned());
        let streamed = info(vec![rtmp]);
        assert!(choices(&streamed, Preference::Compatible).is_empty());
        assert_eq!(no_choice_reason(&streamed, None), "暂不支持 RTMP");

        let mut unsolved = info(Vec::new());
        unsolved.incomplete = true;
        unsolved.warnings = vec!["n challenge solving failed".to_owned()];
        let latest = no_choice_reason(&unsolved, Some(&Freshness::Latest("stable".to_owned())));
        assert!(latest.contains("「stable」渠道上的最新版本"), "{latest}");
        assert!(
            latest.ends_with("插件警告：n challenge solving failed"),
            "{latest}"
        );
        let skipped = no_choice_reason(
            &unsolved,
            Some(&Freshness::Skipped("2026.11.23".to_owned())),
        );
        assert!(skipped.contains("更新到 2026.11.23"), "{skipped}");
        let unknown = no_choice_reason(
            &unsolved,
            Some(&Freshness::Unknown("连不上 GitHub".to_owned())),
        );
        assert!(unknown.contains("（连不上 GitHub）"), "{unknown}");

        let mut locked = info(Vec::new());
        locked.has_drm = true;
        assert_eq!(
            no_choice_reason(&locked, None),
            "部分格式有 DRM 保护，其余格式的协议不支持"
        );
    }

    /// YouTube 式的格式：1080p 有 H.264 与码率更高的 VP9、AV1，音频有 AAC 与 Opus。
    fn youtube() -> Vec<Format> {
        vec![
            format("140", Some("none"), Some("mp4a.40.2"), None, 129.0),
            format("251", Some("none"), Some("opus"), None, 135.0),
            format("137", Some("avc1.640028"), Some("none"), Some(1080), 4000.0),
            format(
                "248",
                Some("vp09.00.40.08"),
                Some("none"),
                Some(1080),
                5000.0,
            ),
            format(
                "399",
                Some("av01.0.08M.08"),
                Some("none"),
                Some(1080),
                4500.0,
            ),
            format("136", Some("avc1.4d401f"), Some("none"), Some(720), 2000.0),
            format(
                "18",
                Some("avc1.42001E"),
                Some("mp4a.40.2"),
                Some(360),
                500.0,
            ),
        ]
    }

    /// 选项的清晰度、视频与音频的格式编号、容器。
    type Summary<'a> = (Option<u32>, Option<&'a str>, Option<&'a str>, Container);

    #[test]
    fn compatible_choices_pair_h264_with_aac_into_mp4() {
        let found = choices(&info(youtube()), Preference::Compatible);
        let summary: Vec<Summary<'_>> = found
            .iter()
            .map(|c| {
                (
                    c.height,
                    c.video.as_ref().map(|key| key.id.as_str()),
                    c.audio.as_ref().map(|key| key.id.as_str()),
                    c.container,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (Some(1080), Some("137"), Some("140"), Container::Mp4),
                (Some(720), Some("136"), Some("140"), Container::Mp4),
                // 自带音频的不另配
                (Some(360), Some("18"), None, Container::Original),
                // 只要音频：AAC
                (None, None, Some("140"), Container::Original),
            ]
        );
        assert_eq!(
            found[0].size,
            Some(Size {
                bytes: 2000,
                exact: true
            })
        );
    }

    #[test]
    fn quality_choices_take_the_highest_bitrate_and_pair_opus() {
        let found = choices(&info(youtube()), Preference::Quality);
        assert_eq!(
            found[0].video.as_ref().map(|key| key.id.as_str()),
            Some("248")
        );
        assert_eq!(found[0].video_codec, Some(VideoCodec::Vp9));
        assert_eq!(
            found[0].audio.as_ref().map(|key| key.id.as_str()),
            Some("251")
        );
        assert_eq!(found[0].container, Container::Mp4);
        assert_eq!(found[0].ext, "mp4");
    }

    #[test]
    fn the_original_language_wins_over_a_dub() {
        let mut formats = youtube();
        // 配音的 AAC 码率更高，原声的 AAC 标着本来的语言
        let mut dub = format("140-dub", Some("none"), Some("mp4a.40.2"), None, 192.0);
        dub.language_preference = Some(-10);
        formats.push(dub);
        formats[0].language_preference = Some(10);
        let found = choices(&info(formats), Preference::Compatible);
        assert_eq!(
            found[0].audio.as_ref().map(|key| key.id.as_str()),
            Some("140")
        );
    }

    #[test]
    fn routes_follow_protocol_download_by_hooks_and_queries() {
        let mut own = format("a", Some("avc1"), Some("none"), Some(720), 1.0);
        assert_eq!(route(&own), Route::Own);
        own.protocol = Protocol::Hls;
        assert_eq!(route(&own), Route::Own);
        // 单路 HLS 不管谁下都转封装：下载方式每次运行重新定
        assert_eq!(
            choices(&info(vec![own.clone()]), Preference::Compatible)[0].container,
            Container::Mp4
        );
        own.download = DownloadBy::Plugin;
        assert_eq!(route(&own), Route::Plugin);
        own.download = DownloadBy::Auto;
        own.segment_query = Some("token=1".to_owned());
        assert_eq!(route(&own), Route::Own);
        own.protocol = Protocol::Http;
        assert!(matches!(route(&own), Route::Unsupported(_)));
        own.protocol = Protocol::Hls;
        own.segment_query = None;
        own.url = "data:application/x-mpegurl;base64,I0VYVE0zVQ==".to_owned();
        assert!(matches!(route(&own), Route::Unsupported(_)));
        own.url = "https://e.test/v".to_owned();
        own.protocol = Protocol::Dash;
        assert_eq!(route(&own), Route::Own);
        own.ext = Some("webm".to_owned());
        assert!(matches!(route(&own), Route::Unsupported(_)));
        own.ext = Some("mp4".to_owned());
        own.protocol = Protocol::Other("rtmp".to_owned());
        assert!(matches!(route(&own), Route::Unsupported(_)));
        // 只有下不了的格式时没有选项
        assert_eq!(
            choices(&info(vec![own.clone()]), Preference::Compatible),
            []
        );
    }

    #[test]
    fn mp3_in_mp4_is_mp3_and_unknown_codecs_are_not_merged() {
        assert_eq!(
            AudioCodec::of(&Track::Codec("mp4a.40.34".into())),
            AudioCodec::Mp3
        );
        assert_eq!(
            AudioCodec::of(&Track::Codec("mp4a.40.2".into())),
            AudioCodec::Aac
        );
        // 只有视频、编码认不出的不出选项；认不出的音频不拿去配（只要音频的照样给）
        let odd_video = format("vp8", Some("vp8"), Some("none"), Some(720), 1.0);
        let h264 = format("avc", Some("avc1"), Some("none"), Some(480), 1.0);
        let odd_audio = format("dts", Some("none"), Some("dtsc"), None, 9.0);
        let found = choices(&info(vec![odd_video, h264, odd_audio]), Preference::Quality);
        let summary: Vec<_> = found
            .iter()
            .map(|c| {
                (
                    c.height,
                    c.video.as_ref().map(|key| key.id.as_str()),
                    c.audio.as_ref().map(|key| key.id.as_str()),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [(Some(480), Some("avc"), None), (None, None, Some("dts"))]
        );
    }

    #[test]
    fn a_vorbis_pairing_goes_into_matroska_and_own_routes_win() {
        let mut slow = format("dash", Some("avc1"), Some("none"), Some(480), 9000.0);
        slow.protocol = Protocol::Dash;
        slow.download = DownloadBy::Plugin;
        let fast = format("http", Some("avc1"), Some("none"), Some(480), 100.0);
        let vorbis = format("v", Some("none"), Some("vorbis"), None, 128.0);
        let found = choices(&info(vec![slow, fast, vorbis]), Preference::Quality);
        assert_eq!(
            found[0].video.as_ref().map(|key| key.id.as_str()),
            Some("http")
        );
        assert_eq!(found[0].container, Container::Matroska);
        assert_eq!(found[0].ext, "mkv");
    }

    /// 帧率只分是否超过 30 fps，同类比码率：29.97 fps 高码率优先于 30 fps 低码率；60 fps 优先于 30 fps。
    #[test]
    fn frame_rate_only_splits_above_30_fps_like_core() {
        let mut f2997 = format(
            "high-br",
            Some("avc1"),
            Some("mp4a.40.2"),
            Some(1080),
            6000.0,
        );
        f2997.fps = Some(29.97);
        let mut f30 = format(
            "low-br",
            Some("avc1"),
            Some("mp4a.40.2"),
            Some(1080),
            3000.0,
        );
        f30.fps = Some(30.0);
        let found = choices(&info(vec![f2997.clone(), f30.clone()]), Preference::Quality);
        assert_eq!(
            found[0].video.as_ref().map(|k| k.id.as_str()),
            Some("high-br")
        );

        let mut f60 = format("fps60", Some("avc1"), Some("mp4a.40.2"), Some(1080), 2500.0);
        f60.fps = Some(60.0);
        let found = choices(&info(vec![f2997, f30, f60]), Preference::Quality);
        assert_eq!(
            found[0].video.as_ref().map(|k| k.id.as_str()),
            Some("fps60")
        );
    }

    /// 画质上限按短边判断（含竖屏），超限时自动回退到最接近上限的最低档；无独立音频时从混流合成 M4A 音频提取选项。
    #[test]
    fn limit_uses_short_side_and_muxed_video_offers_lossless_audio_extraction() {
        let mut portrait = format("v1080", Some("avc1"), Some("mp4a.40.2"), Some(1920), 4000.0);
        portrait.width = Some(1080);
        let uhd = format("v2160", Some("avc1"), Some("mp4a.40.2"), Some(2160), 8000.0);
        let found = choices(&info(vec![uhd, portrait]), Preference::Compatible);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].short_side(), Some(2160));
        assert_eq!(found[1].short_side(), Some(1080));
        assert_eq!(found[2].video, None);
        assert_eq!(found[2].container, Container::Mp4);
        assert_eq!(found[2].ext, "m4a");
        assert_eq!(pick_preferred(&found, NonZeroU32::new(1080)), 1);
        // 全部超限时自动选短边最小的最低档（1080p，下标 1，而非 2160p）
        assert_eq!(pick_preferred(&found, NonZeroU32::new(720)), 1);
        // 混合竖屏（720×1280，短边 720）与未知宽 1080p 时，上限 1080 应选短边更大的 1080p 而非 720p
        let mut portrait_720 = format("p720", Some("avc1"), Some("mp4a.40.2"), Some(1280), 2000.0);
        portrait_720.width = Some(720);
        let unknown_w_1080 = format("h1080", Some("avc1"), Some("mp4a.40.2"), Some(1080), 3500.0);
        let mixed = choices(
            &info(vec![portrait_720, unknown_w_1080]),
            Preference::Compatible,
        );
        assert_eq!(pick_preferred(&mixed, NonZeroU32::new(1080)), 1);
        // 全部超限（上限 480）时选短边最小的 720p（下标 0）
        assert_eq!(pick_preferred(&mixed, NonZeroU32::new(480)), 0);
    }

    /// 画质优先下的纯音频选项优先高码率（如 Opus）；兼容优先选 AAC（M4A）。
    #[test]
    fn audio_only_choice_respects_preference_and_keeps_lossless_extension() {
        let mut opus = format("251", Some("none"), Some("opus"), None, 135.0);
        opus.ext = Some("opus".to_owned());
        let aac = format("140", Some("none"), Some("mp4a.40.2"), None, 129.0);
        let compat = choices(
            &info(vec![opus.clone(), aac.clone()]),
            Preference::Compatible,
        );
        assert_eq!(compat[0].audio.as_ref().map(|k| k.id.as_str()), Some("140"));
        assert_eq!(compat[0].ext, "m4a");
        let qual = choices(&info(vec![opus, aac]), Preference::Quality);
        assert_eq!(qual[0].audio.as_ref().map(|k| k.id.as_str()), Some("251"));
        assert_eq!(qual[0].ext, "opus");
    }

    /// 显式无音视频轨（`video: "none", audio: "none"`）的单文件通用资产生成 `Container::Original` 选项，无音频轨。
    #[test]
    fn explicit_trackless_single_file_assets_yield_original_choices() {
        let mut archive = format("rel-zip", Some("none"), Some("none"), None, 0.0);
        archive.ext = Some("zip".to_owned());
        archive.download = DownloadBy::Plugin;
        archive.size = Some(Size {
            bytes: 4096,
            exact: true,
        });
        let found = choices(&info(vec![archive]), Preference::Compatible);
        assert_eq!(found.len(), 1);
        assert!(found[0].is_generic_asset());
        assert_eq!(found[0].container, Container::Original);
        assert_eq!(found[0].ext, "zip");
        assert_eq!(found[0].video_codec, None);
        assert_eq!(found[0].audio_codec, None);
        assert_eq!(found[0].height, None);
        assert_eq!(found[0].audio, None);
        assert_eq!(
            found[0].video.as_ref().map(|k| k.id.as_str()),
            Some("rel-zip")
        );
    }

    /// HLS `#EXT-X-MEDIA` 独立音轨常未声明 `acodec`（`Track::Unknown`），应正常配给无音轨视频并输出 MP4；
    /// 若确实无任何可配音轨，则同档自带音画的格式优先于纯视频格式。
    #[test]
    fn hls_unknown_audio_pairs_with_video_and_muxed_beats_silent_when_unpairable() {
        let mut hls_audio_low = format("hls-audio-32000", Some("none"), None, None, 32.0);
        hls_audio_low.protocol = Protocol::Hls;
        let mut hls_audio_high = format("hls-audio-128000", Some("none"), None, None, 128.0);
        hls_audio_high.protocol = Protocol::Hls;
        let mut hls_video = format(
            "hls-4502",
            Some("avc1.640032"),
            Some("none"),
            Some(1200),
            4502.9,
        );
        hls_video.protocol = Protocol::Hls;
        let http_muxed = format("http-10368", None, None, Some(1200), 10368.0);

        let compat = choices(
            &info(vec![
                hls_audio_low.clone(),
                hls_audio_high.clone(),
                hls_video.clone(),
                http_muxed.clone(),
            ]),
            Preference::Compatible,
        );
        assert_eq!(
            compat[0].video.as_ref().map(|k| k.id.as_str()),
            Some("hls-4502")
        );
        assert_eq!(
            compat[0].audio.as_ref().map(|k| k.id.as_str()),
            Some("hls-audio-128000")
        );
        assert_eq!(compat[0].container, Container::Mp4);
        assert_eq!(compat[0].ext, "mp4");

        let qual = choices(
            &info(vec![
                hls_audio_low,
                hls_audio_high,
                hls_video.clone(),
                http_muxed.clone(),
            ]),
            Preference::Quality,
        );
        assert_eq!(
            qual[0].video.as_ref().map(|k| k.id.as_str()),
            Some("http-10368")
        );
        assert_eq!(qual[0].audio, None);
        assert_eq!(qual[0].container, Container::Original);

        // 无可配音轨时，自带音画的 http-10368 优先于无音轨的 hls-4502
        let without_audio = choices(
            &info(vec![hls_video.clone(), http_muxed]),
            Preference::Compatible,
        );
        assert_eq!(
            without_audio[0].video.as_ref().map(|k| k.id.as_str()),
            Some("http-10368")
        );

        // WebM 容器且音频编码未知时，合并仍保守输出 MKV
        let mut webm_unknown_audio = format("webm-a", Some("none"), None, None, 128.0);
        webm_unknown_audio.ext = Some("webm".to_owned());
        let mkv_paired = choices(
            &info(vec![hls_video, webm_unknown_audio]),
            Preference::Compatible,
        );
        assert_eq!(
            mkv_paired[0].audio.as_ref().map(|k| k.id.as_str()),
            Some("webm-a")
        );
        assert_eq!(mkv_paired[0].container, Container::Matroska);
        assert_eq!(mkv_paired[0].ext, "mkv");
    }

    #[test]
    fn dash_routing_takes_over_non_drm_and_falls_back_on_hooks_or_webm() {
        let mut dash = format(
            "dash-1080",
            Some("avc1.640028"),
            Some("none"),
            Some(1080),
            4000.0,
        );
        dash.protocol = Protocol::Dash;
        dash.ext = Some("mp4".to_owned());
        dash.download = DownloadBy::Plugin;
        dash.manifest_url = Some("https://cdn.example/live/manifest.mpd".to_owned());
        assert_eq!(route(&dash), Route::Own);
        assert_eq!(
            own_dash_manifest(&dash),
            Some("https://cdn.example/live/manifest.mpd")
        );

        // 缺 manifest_url 时安全回退插件
        let mut no_manifest = dash.clone();
        no_manifest.manifest_url = None;
        assert_eq!(route(&no_manifest), Route::Plugin);

        // 带插件钩子时不可自取，交给插件
        let mut hooked = dash.clone();
        hooked.hooks = vec![solen_plugin::HookKind::Segment];
        assert_eq!(route(&hooked), Route::Plugin);

        // WebM 容器与 Vorbis 音轨保守回退插件
        let mut webm_dash = dash.clone();
        webm_dash.ext = Some("webm".to_owned());
        assert_eq!(route(&webm_dash), Route::Plugin);

        let mut vorbis_dash = dash;
        vorbis_dash.audio = Track::Codec("vorbis".to_owned());
        assert_eq!(route(&vorbis_dash), Route::Plugin);
    }
}
