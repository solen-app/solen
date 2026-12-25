//! 选轨偏好在任务存储里的写法：核心的 [`Preference`] 没有序列化形式，这里是它的镜像。
//!
//! 只存跨次拉取仍有效的偏好：变体为最高画质或按身份（[`VariantKey`]），音频与字幕按默认、语言或身份选取。按下标选
//! （`Index`）只对同一份主播放列表有效，重开应用、续传时可能选到别的，不存。

use std::num::NonZeroU32;

use hs_m3u8_core::Probe;
use hs_m3u8_core::hls::{
    Preference, RenditionChoice, RenditionKey, Renditions, Resolution, VariantChoice, VariantKey,
    VariantOrder, VariantPreference,
};
use serde::{Deserialize, Serialize};

use crate::{Error, Settings};

/// [`Preference`] 的存储形式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredPreference {
    variant: StoredVariant,
    audio: StoredRendition,
    #[serde(default, skip_serializing_if = "StoredRendition::is_none")]
    subtitles: StoredRendition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum StoredVariant {
    Best,
    Stable {
        id: String,
        audio_group: Option<String>,
        occurrence: usize,
    },
    Attributes {
        bandwidth: Option<u64>,
        /// [宽, 高]
        resolution: Option<[u32; 2]>,
        codecs: Vec<String>,
        audio_group: Option<String>,
        occurrence: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum StoredRendition {
    #[default]
    None,
    Default,
    All,
    Muxed(usize),
    Language(String),
    Languages(Vec<String>),
    #[serde(rename = "first_language")]
    FirstLanguage(Vec<String>),
    Stable {
        id: String,
        occurrence: usize,
    },
    Attributes {
        group: String,
        name: Option<String>,
        language: Option<String>,
        occurrence: usize,
    },
    Many(Vec<StoredRenditionChoice>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum StoredRenditionChoice {
    Language(String),
    Stable {
        id: String,
        occurrence: usize,
    },
    Attributes {
        group: String,
        name: Option<String>,
        language: Option<String>,
        occurrence: usize,
    },
}

impl TryFrom<&Preference> for StoredPreference {
    type Error = Error;

    /// 按下标选的偏好报 [`Error::InvalidInput`]：界面按探测结果选轨时用身份（`VariantInfo::choice`）。
    fn try_from(preference: &Preference) -> Result<Self, Error> {
        let variant = match &preference.variant {
            VariantChoice::Best => StoredVariant::Best,
            VariantChoice::Preferred(_) => {
                return Err(Error::InvalidInput("请先选定画质".to_owned()));
            }
            VariantChoice::Index(_) => {
                return Err(Error::InvalidInput(
                    "按下标选的变体不能存：重开后可能选到别的".to_owned(),
                ));
            }
            VariantChoice::Matching(VariantKey::Stable {
                id,
                audio_group,
                occurrence,
            }) => StoredVariant::Stable {
                id: id.clone(),
                audio_group: audio_group.clone(),
                occurrence: *occurrence,
            },
            VariantChoice::Matching(VariantKey::Attributes {
                bandwidth,
                resolution,
                codecs,
                audio_group,
                occurrence,
            }) => StoredVariant::Attributes {
                bandwidth: *bandwidth,
                resolution: resolution.map(|r| [r.width, r.height]),
                codecs: codecs.clone(),
                audio_group: audio_group.clone(),
                occurrence: *occurrence,
            },
        };
        Ok(StoredPreference {
            variant,
            audio: StoredRendition::try_from(&preference.audio)?,
            subtitles: StoredRendition::try_from(&preference.subtitles)?,
        })
    }
}

impl StoredPreference {
    /// 是否选择了任意字幕轨。
    pub(crate) fn has_subtitles(&self) -> bool {
        !self.subtitles.is_none()
    }

    /// 显式选中的全部音频语言标签（按选择顺序）。
    pub(crate) fn audio_languages(&self) -> Vec<String> {
        self.audio.languages()
    }

    /// 显式选中的全部字幕语言标签（按选择顺序）。
    pub(crate) fn subtitle_languages(&self) -> Vec<String> {
        self.subtitles.languages()
    }

    /// 用于批量去重轨道比对的稳定变体标识键：单层播放列表或最高画质为 `"best"`，多变体主播放列表为 `StoredVariant` 的稳定 JSON。
    pub(crate) fn variant_track_key(&self) -> String {
        match &self.variant {
            StoredVariant::Best => "best".to_owned(),
            other => serde_json::to_string(other).expect("StoredVariant 序列化不会失败"),
        }
    }

    /// 由核心探测选中的变体身份 [`VariantKey`] 生成与 [`Self::variant_track_key`] 完全一致的标识键；无主播放列表传 `None`。
    pub(crate) fn variant_track_key_of(key: Option<&VariantKey>) -> String {
        match key {
            None => "best".to_owned(),
            Some(VariantKey::Stable {
                id,
                audio_group,
                occurrence,
            }) => serde_json::to_string(&StoredVariant::Stable {
                id: id.clone(),
                audio_group: audio_group.clone(),
                occurrence: *occurrence,
            })
            .expect("StoredVariant 序列化不会失败"),
            Some(VariantKey::Attributes {
                bandwidth,
                resolution,
                codecs,
                audio_group,
                occurrence,
            }) => serde_json::to_string(&StoredVariant::Attributes {
                bandwidth: *bandwidth,
                resolution: resolution.map(|r| [r.width, r.height]),
                codecs: codecs.clone(),
                audio_group: audio_group.clone(),
                occurrence: *occurrence,
            })
            .expect("StoredVariant 序列化不会失败"),
        }
    }
}

impl StoredRenditionChoice {
    fn language(&self) -> Option<String> {
        match self {
            StoredRenditionChoice::Language(lang) => Some(lang.clone()),
            StoredRenditionChoice::Attributes { language, .. } => language.clone(),
            StoredRenditionChoice::Stable { .. } => None,
        }
    }

    fn try_from_choice(choice: &RenditionChoice) -> Result<Self, Error> {
        Ok(match choice {
            RenditionChoice::Language(language) => {
                if language.contains(['\n', '\r']) {
                    return Err(Error::InvalidInput("语言标签不能包含换行符".to_owned()));
                }
                StoredRenditionChoice::Language(language.clone())
            }
            RenditionChoice::Index(_) => {
                return Err(Error::InvalidInput(
                    "无法按序号保存音轨或字幕，列表顺序可能变化".to_owned(),
                ));
            }
            RenditionChoice::Matching(RenditionKey::Stable { id, occurrence }) => {
                StoredRenditionChoice::Stable {
                    id: id.clone(),
                    occurrence: *occurrence,
                }
            }
            RenditionChoice::Matching(RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence,
            }) => StoredRenditionChoice::Attributes {
                group: group.clone(),
                name: name.clone(),
                language: language.clone(),
                occurrence: *occurrence,
            },
        })
    }

    fn to_rendition_choice(&self) -> RenditionChoice {
        match self {
            StoredRenditionChoice::Language(language) => {
                RenditionChoice::Language(language.clone())
            }
            StoredRenditionChoice::Stable { id, occurrence } => {
                RenditionChoice::Matching(RenditionKey::Stable {
                    id: id.clone(),
                    occurrence: *occurrence,
                })
            }
            StoredRenditionChoice::Attributes {
                group,
                name,
                language,
                occurrence,
            } => RenditionChoice::Matching(RenditionKey::Attributes {
                group: group.clone(),
                name: name.clone(),
                language: language.clone(),
                occurrence: *occurrence,
            }),
        }
    }
}

impl StoredRendition {
    fn languages(&self) -> Vec<String> {
        match self {
            StoredRendition::Language(lang) => vec![lang.clone()],
            StoredRendition::Languages(langs) | StoredRendition::FirstLanguage(langs) => {
                langs.clone()
            }
            StoredRendition::Attributes { language, .. } => language.clone().into_iter().collect(),
            StoredRendition::Many(items) => items
                .iter()
                .filter_map(StoredRenditionChoice::language)
                .collect(),
            StoredRendition::None
            | StoredRendition::Default
            | StoredRendition::All
            | StoredRendition::Muxed(_)
            | StoredRendition::Stable { .. } => Vec::new(),
        }
    }

    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

impl TryFrom<&Renditions> for StoredRendition {
    type Error = Error;

    fn try_from(selection: &Renditions) -> Result<Self, Error> {
        match selection {
            Renditions::None => Ok(Self::None),
            Renditions::Default => Ok(Self::Default),
            Renditions::All => Ok(Self::All),
            Renditions::Muxed(index) => Ok(Self::Muxed(*index)),
            Renditions::Languages(languages) => {
                if languages.is_empty() {
                    return Err(Error::InvalidInput(
                        "按语言选择轨道时至少需要一项语言".to_owned(),
                    ));
                }
                if languages.iter().any(|l| l.contains(['\n', '\r'])) {
                    return Err(Error::InvalidInput("语言标签不能包含换行符".to_owned()));
                }
                Ok(Self::Languages(languages.clone()))
            }
            Renditions::FirstLanguage(languages) => {
                if languages.is_empty() {
                    return Err(Error::InvalidInput(
                        "按优先语言选择轨道时至少需要一项语言".to_owned(),
                    ));
                }
                if languages.iter().any(|l| l.contains(['\n', '\r'])) {
                    return Err(Error::InvalidInput("语言标签不能包含换行符".to_owned()));
                }
                Ok(Self::FirstLanguage(languages.clone()))
            }
            Renditions::These(choices) => {
                if choices.is_empty() {
                    return Err(Error::InvalidInput(
                        "指定音轨或字幕时至少需要选一项".to_owned(),
                    ));
                }
                let converted: Vec<StoredRenditionChoice> = choices
                    .iter()
                    .map(StoredRenditionChoice::try_from_choice)
                    .collect::<Result<_, _>>()?;
                if converted.len() == 1 {
                    Ok(match converted.into_iter().next().expect("长度为 1") {
                        StoredRenditionChoice::Language(lang) => StoredRendition::Language(lang),
                        StoredRenditionChoice::Stable { id, occurrence } => {
                            StoredRendition::Stable { id, occurrence }
                        }
                        StoredRenditionChoice::Attributes {
                            group,
                            name,
                            language,
                            occurrence,
                        } => StoredRendition::Attributes {
                            group,
                            name,
                            language,
                            occurrence,
                        },
                    })
                } else {
                    Ok(StoredRendition::Many(converted))
                }
            }
        }
    }
}

impl From<&StoredPreference> for Preference {
    fn from(stored: &StoredPreference) -> Self {
        let variant = match &stored.variant {
            StoredVariant::Best => VariantChoice::Best,
            StoredVariant::Stable {
                id,
                audio_group,
                occurrence,
            } => VariantChoice::Matching(VariantKey::Stable {
                id: id.clone(),
                audio_group: audio_group.clone(),
                occurrence: *occurrence,
            }),
            StoredVariant::Attributes {
                bandwidth,
                resolution,
                codecs,
                audio_group,
                occurrence,
            } => VariantChoice::Matching(VariantKey::Attributes {
                bandwidth: *bandwidth,
                resolution: resolution.map(|[width, height]| Resolution { width, height }),
                codecs: codecs.clone(),
                audio_group: audio_group.clone(),
                occurrence: *occurrence,
            }),
        };
        Preference {
            variant,
            audio: Renditions::from(&stored.audio),
            subtitles: Renditions::from(&stored.subtitles),
        }
    }
}

impl From<&StoredRendition> for Renditions {
    fn from(stored: &StoredRendition) -> Self {
        match stored {
            StoredRendition::None => Self::None,
            StoredRendition::Default => Self::Default,
            StoredRendition::All => Self::All,
            StoredRendition::Muxed(index) => Self::Muxed(*index),
            StoredRendition::Language(language) => {
                Self::These(vec![RenditionChoice::Language(language.clone())])
            }
            StoredRendition::Languages(languages) => Self::Languages(languages.clone()),
            StoredRendition::FirstLanguage(languages) => Self::FirstLanguage(languages.clone()),
            StoredRendition::Stable { id, occurrence } => {
                Self::These(vec![RenditionChoice::Matching(RenditionKey::Stable {
                    id: id.clone(),
                    occurrence: *occurrence,
                })])
            }
            StoredRendition::Attributes {
                group,
                name,
                language,
                occurrence,
            } => Self::These(vec![RenditionChoice::Matching(RenditionKey::Attributes {
                group: group.clone(),
                name: name.clone(),
                language: language.clone(),
                occurrence: *occurrence,
            })]),
            StoredRendition::Many(items) => Self::These(
                items
                    .iter()
                    .map(StoredRenditionChoice::to_rendition_choice)
                    .collect(),
            ),
        }
    }
}

/// 应用画质取向对应的核心 [`VariantOrder`]。
pub(crate) fn variant_order(preference: crate::web::Preference) -> VariantOrder {
    match preference {
        crate::web::Preference::Compatible => VariantOrder::Compatibility,
        crate::web::Preference::Quality => VariantOrder::Quality,
    }
}

/// 探测直链播放列表（HLS / DASH）时给核心的选轨偏好：按设置中的画质上限与取向。
pub(crate) fn probe_preference(settings: &Settings) -> Preference {
    Preference {
        variant: VariantChoice::Preferred(VariantPreference {
            max_height: settings.max_height.map(NonZeroU32::get),
            order: variant_order(settings.web_preference),
        }),
        ..Preference::default()
    }
}

/// 将本次探测的序号转换成可续传的身份。未指定画质时锁定按偏好选中的变体（`master.selected.variant`）及其默认音轨。
pub fn track_preference(
    probe: &Probe,
    variant: Option<usize>,
    audio: Option<usize>,
) -> Result<Preference, &'static str> {
    track_preference_with_subtitle(probe, variant, audio, None)
}

/// 将本次探测的变体、音轨与可选单条字幕序号转换成可续传的身份。
pub fn track_preference_with_subtitle(
    probe: &Probe,
    variant: Option<usize>,
    audio: Option<usize>,
    subtitle: Option<usize>,
) -> Result<Preference, &'static str> {
    let audios = audio.map(|idx| vec![idx]);
    let subtitles = subtitle.map(|idx| vec![idx]);
    track_preference_multi(probe, variant, audios.as_deref(), subtitles.as_deref())
}

/// 将本次探测的变体、多音轨与多字幕序号转换成可续传的身份。
/// - `audios` 为 `None` 时沿用所选变体的默认音轨；为 `Some(&[])` 时表示不要音轨（`Renditions::None`）；
/// - `subtitles` 为 `None` 或 `Some(&[])` 时表示不要字幕（`Renditions::None`）；
/// - 指定多个音轨或字幕时严格校验每项属于所选变体组、无重复且字幕受支持，返回 `Renditions::These`。
pub fn track_preference_multi(
    probe: &Probe,
    variant: Option<usize>,
    audios: Option<&[usize]>,
    subtitles: Option<&[usize]>,
) -> Result<Preference, &'static str> {
    let Some(master) = &probe.master else {
        let no_audio = audios.is_none_or(<[usize]>::is_empty);
        let no_subs = subtitles.is_none_or(<[usize]>::is_empty);
        return if variant.is_none() && no_audio && no_subs {
            Ok(Preference::default())
        } else {
            Err("此来源没有可选轨道")
        };
    };
    let mut preference = Preference::default();
    let selected = if let Some(index) = variant {
        master.variants.get(index).ok_or("画质序号超出范围")?
    } else {
        &master.selected.variant
    };
    preference.variant = selected.choice();
    match audios {
        Some([]) => {
            preference.audio = Renditions::None;
        }
        Some(indices) => {
            let mut seen = Vec::with_capacity(indices.len());
            let mut choices = Vec::with_capacity(indices.len());
            for &index in indices {
                if seen.contains(&index) {
                    return Err("不能重复选择同一条音轨");
                }
                seen.push(index);
                let info = master.audio.get(index).ok_or("音轨序号超出范围")?;
                if selected.audio_group.as_ref() != Some(&info.group) {
                    return Err("该画质不包含所选音轨");
                }
                choices.push(info.choice());
            }
            preference.audio = Renditions::These(choices);
        }
        None => {
            if selected.index == master.selected.variant.index && !master.selected.audio.is_empty()
            {
                preference.audio =
                    Renditions::These(master.selected.audio.iter().map(|a| a.choice()).collect());
            }
        }
    }
    if let Some(indices) = subtitles
        && !indices.is_empty()
    {
        let mut seen = Vec::with_capacity(indices.len());
        let mut choices = Vec::with_capacity(indices.len());
        for &index in indices {
            if seen.contains(&index) {
                return Err("不能重复选择同一条字幕");
            }
            seen.push(index);
            let info = master.subtitles.get(index).ok_or("字幕序号超出范围")?;
            if selected.subtitle_group.as_ref() != Some(&info.group) {
                return Err("该画质不包含所选字幕");
            }
            if !matches!(info.support, hs_m3u8_core::SubtitleSupport::Supported) {
                return Err("所选字幕格式当前不支持");
            }
            choices.push(info.choice());
        }
        preference.subtitles = Renditions::These(choices);
    }
    Ok(preference)
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::{MasterInfo, VariantInfo};

    use super::*;

    #[test]
    fn legacy_audio_retains_its_selection_without_subtitles() {
        for (audio, expected) in [
            (r#""default""#, Renditions::Default),
            (
                r#"{"language":"zh"}"#,
                Renditions::These(vec![RenditionChoice::Language("zh".into())]),
            ),
            (
                r#"{"stable":{"id":"en","occurrence":1}}"#,
                Renditions::These(vec![RenditionChoice::Matching(RenditionKey::Stable {
                    id: "en".into(),
                    occurrence: 1,
                })]),
            ),
        ] {
            let json = format!(r#"{{"variant":"best","audio":{audio}}}"#);
            let stored: StoredPreference = serde_json::from_str(&json).unwrap();
            let preference = Preference::from(&stored);
            assert_eq!(preference.audio, expected);
            assert_eq!(preference.subtitles, Renditions::None);
            assert_eq!(
                serde_json::to_string(&StoredPreference::try_from(&preference).unwrap()).unwrap(),
                json
            );
        }
    }

    #[test]
    fn stored_preferences_round_trip_and_index_choices_are_rejected() {
        let preferences = [
            Preference::default(),
            Preference {
                variant: VariantChoice::Matching(VariantKey::Attributes {
                    bandwidth: Some(6_300_000),
                    resolution: Some(Resolution {
                        width: 1920,
                        height: 1080,
                    }),
                    codecs: vec!["avc1.640028".into()],
                    audio_group: Some("aud".into()),
                    occurrence: 1,
                }),
                audio: Renditions::These(vec![RenditionChoice::Matching(
                    RenditionKey::Attributes {
                        group: "aud".into(),
                        name: Some("English".into()),
                        language: Some("en".into()),
                        occurrence: 0,
                    },
                )]),
                subtitles: Renditions::Default,
            },
            Preference {
                variant: VariantChoice::Matching(VariantKey::Stable {
                    id: "v1".into(),
                    audio_group: None,
                    occurrence: 0,
                }),
                audio: Renditions::These(vec![RenditionChoice::Language("zh".into())]),
                ..Preference::default()
            },
        ];
        for preference in preferences {
            let stored = StoredPreference::try_from(&preference).unwrap();
            let json = serde_json::to_string(&stored).unwrap();
            let read: StoredPreference = serde_json::from_str(&json).unwrap();
            assert_eq!(Preference::from(&read), preference);
        }
        for rejected in [
            Preference {
                variant: VariantChoice::Index(0),
                ..Preference::default()
            },
            Preference {
                variant: VariantChoice::Best,
                audio: Renditions::These(vec![RenditionChoice::Index(0)]),
                ..Preference::default()
            },
            Preference {
                subtitles: Renditions::These(vec![]),
                ..Preference::default()
            },
        ] {
            assert!(matches!(
                StoredPreference::try_from(&rejected),
                Err(Error::InvalidInput(_))
            ));
        }
    }

    /// 省略 `variant` 但指定 `audio` 时仍锁定 `master.selected.variant`（不退回 `VariantChoice::Best`）。
    #[test]
    fn track_preference_locks_selected_variant_even_when_variant_omitted() {
        let make_variant = |index: usize, id: &str, group: &str| VariantInfo {
            name: None,
            roles: Vec::new(),
            index,
            bandwidth: Some(4_000_000),
            resolution: Some(Resolution {
                width: 1920,
                height: 1080,
            }),
            codecs: vec!["avc1.640028".to_owned()],
            frame_rate: None,
            video_range: None,
            audio_group: Some(group.to_owned()),
            subtitle_group: None,
            key: VariantKey::Stable {
                id: id.to_owned(),
                audio_group: Some(group.to_owned()),
                occurrence: 0,
            },
        };
        let v0 = make_variant(0, "av1", "g_av1");
        let v1 = make_variant(1, "avc", "g_avc");
        let a0 = hs_m3u8_core::AudioInfo {
            codecs: Vec::new(),
            roles: Vec::new(),
            index: 0,
            group: "g_av1".to_owned(),
            name: Some("EN".to_owned()),
            language: Some("en".to_owned()),
            default: true,
            channels: None,
            bandwidth: None,
            alternate: false,
            separate: true,
            key: RenditionKey::Stable {
                id: "a0".to_owned(),
                occurrence: 0,
            },
        };
        let a1 = hs_m3u8_core::AudioInfo {
            codecs: Vec::new(),
            roles: Vec::new(),
            index: 1,
            group: "g_avc".to_owned(),
            name: Some("JA".to_owned()),
            language: Some("ja".to_owned()),
            default: false,
            channels: None,
            bandwidth: None,
            alternate: false,
            separate: true,
            key: RenditionKey::Stable {
                id: "a1".to_owned(),
                occurrence: 0,
            },
        };
        let probe = Probe {
            live: false,
            tracks: Vec::new(),
            master: Some(MasterInfo {
                periods: Vec::new(),
                variants: vec![v0, v1.clone()],
                audio: vec![a0, a1.clone()],
                subtitles: Vec::new(),
                selected: hs_m3u8_core::Selected {
                    variant: v1.clone(),
                    muxed_audio: false,
                    audio: vec![a1.clone()],
                    subtitles: Vec::new(),
                    skipped_subtitles: Vec::new(),
                },
                embedded_audio: Vec::new(),
            }),
        };
        let pref = track_preference(&probe, None, Some(1)).unwrap();
        assert_eq!(pref.variant, v1.choice());
        assert_eq!(pref.audio, Renditions::These(vec![a1.choice()]));
        let default_pref = track_preference(&probe, None, None).unwrap();
        assert_eq!(default_pref.variant, v1.choice());
        assert_eq!(default_pref.audio, Renditions::These(vec![a1.choice()]));
    }

    #[test]
    fn multi_audio_and_subtitle_stored_preference_roundtrip_and_selection() {
        let make_audio = |index: usize, id: &str, lang: &str| hs_m3u8_core::AudioInfo {
            codecs: vec!["mp4a.40.2".to_owned()],
            roles: Vec::new(),
            index,
            group: "aud".to_owned(),
            name: Some(lang.to_owned()),
            language: Some(lang.to_owned()),
            default: index == 0,
            channels: Some("2".to_owned()),
            bandwidth: Some(128_000),
            alternate: false,
            separate: true,
            key: RenditionKey::Stable {
                id: id.to_owned(),
                occurrence: 0,
            },
        };
        let make_sub = |index: usize, id: &str, lang: &str| hs_m3u8_core::SubtitleInfo {
            index,
            group: "sub".to_owned(),
            name: Some(lang.to_owned()),
            language: Some(lang.to_owned()),
            codecs: Vec::new(),
            roles: Vec::new(),
            bandwidth: None,
            default: index == 0,
            autoselect: true,
            forced: false,
            support: hs_m3u8_core::SubtitleSupport::Supported,
            key: RenditionKey::Stable {
                id: id.to_owned(),
                occurrence: 0,
            },
        };
        let v0 = VariantInfo {
            name: None,
            roles: Vec::new(),
            index: 0,
            bandwidth: Some(2_000_000),
            resolution: Some(Resolution {
                width: 1280,
                height: 720,
            }),
            codecs: vec!["avc1.64001f".to_owned()],
            frame_rate: Some(25),
            video_range: None,
            audio_group: Some("aud".to_owned()),
            subtitle_group: Some("sub".to_owned()),
            key: VariantKey::Stable {
                id: "v0".to_owned(),
                audio_group: Some("aud".to_owned()),
                occurrence: 0,
            },
        };
        let a0 = make_audio(0, "a0", "zh");
        let a1 = make_audio(1, "a1", "en");
        let s0 = make_sub(0, "s0", "zh");
        let s1 = make_sub(1, "s1", "en");
        let probe = Probe {
            live: false,
            tracks: Vec::new(),
            master: Some(MasterInfo {
                periods: Vec::new(),
                variants: vec![v0.clone()],
                audio: vec![a0.clone(), a1.clone()],
                subtitles: vec![s0.clone(), s1.clone()],
                selected: hs_m3u8_core::Selected {
                    variant: v0.clone(),
                    muxed_audio: false,
                    audio: vec![a0.clone()],
                    subtitles: Vec::new(),
                    skipped_subtitles: Vec::new(),
                },
                embedded_audio: Vec::new(),
            }),
        };

        let multi = track_preference_multi(&probe, Some(0), Some(&[0, 1]), Some(&[0, 1])).unwrap();
        assert_eq!(
            multi.audio,
            Renditions::These(vec![a0.choice(), a1.choice()])
        );
        assert_eq!(
            multi.subtitles,
            Renditions::These(vec![s0.choice(), s1.choice()])
        );
        // 重复下标应拒绝
        assert!(track_preference_multi(&probe, Some(0), Some(&[0, 0]), None).is_err());
        assert!(track_preference_multi(&probe, Some(0), None, Some(&[1, 1])).is_err());

        // 各类新增 Renditions 变体往返 JSON 序列化/反序列化一致
        for pref in [
            multi,
            Preference {
                variant: VariantChoice::Best,
                audio: Renditions::All,
                subtitles: Renditions::Languages(vec!["zh".to_owned(), "en".to_owned()]),
            },
            Preference {
                variant: VariantChoice::Best,
                audio: Renditions::Muxed(1),
                subtitles: Renditions::FirstLanguage(vec!["zh-Hans".to_owned(), "en".to_owned()]),
            },
        ] {
            let stored = StoredPreference::try_from(&pref).unwrap();
            let json = serde_json::to_string(&stored).unwrap();
            let decoded: StoredPreference = serde_json::from_str(&json).unwrap();
            assert_eq!(Preference::from(&decoded), pref);
        }
    }
}
