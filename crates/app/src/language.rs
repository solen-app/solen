//! 系统首选语言与应用支持的语言。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Hans,
    Hant,
    English,
}

impl Language {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Hans => "zh-Hans",
            Self::Hant => "zh-Hant",
            Self::English => "en",
        }
    }

    /// 存储与控制协议只接受精确的语言标识。
    pub fn from_tag(tag: &str) -> Option<Self> {
        [Self::Hans, Self::Hant, Self::English]
            .into_iter()
            .find(|lang| lang.tag() == tag)
    }

    pub fn system() -> Self {
        preferred(sys_locale::get_locales())
    }
}

/// 显式文字系统优先于地区。跳过不支持的语言，整份列表都不匹配时用英语。
fn preferred(tags: impl IntoIterator<Item = impl AsRef<str>>) -> Language {
    tags.into_iter()
        .find_map(|tag| {
            let id = tag.as_ref().parse::<icu_locale_core::Locale>().ok()?.id;
            match id.language.as_str() {
                "en" => Some(Language::English),
                "zh" => Some(match id.script.as_ref().map(|s| s.as_str()) {
                    Some("Hant") => Language::Hant,
                    None if matches!(
                        id.region.as_ref().map(|r| r.as_str()),
                        Some("TW" | "HK" | "MO")
                    ) =>
                    {
                        Language::Hant
                    }
                    _ => Language::Hans,
                }),
                _ => None,
            }
        })
        .unwrap_or(Language::English)
}

/// 一次检测的同一组读数，切换语言后仍可显示，无须重新探测。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReportText {
    pub(crate) hans: String,
    pub(crate) hant: String,
    pub(crate) en: String,
}

impl ReportText {
    pub fn get(&self, language: Language) -> &str {
        match language {
            Language::Hans => &self.hans,
            Language::Hant => &self.hant,
            Language::English => &self.en,
        }
    }
}

macro_rules! diagnostic {
    ($($part:ident,)? $hans:literal, $hant:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        $crate::ReportText {
            hans: { $(let $part = &$part.hans;)? format!($hans $(, $arg)*) },
            hant: { $(let $part = &$part.hant;)? format!($hant $(, $arg)*) },
            en: { $(let $part = &$part.en;)? format!($en $(, $arg)*) },
        }
    };
}
pub(crate) use diagnostic;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_follow_preference_order_and_script_before_region() {
        for tag in [
            "zh-TW",
            "zh-hk",
            "ZH-mo",
            "zh-Hant-CN",
            "zh-Hant-u-nu-hanidec",
        ] {
            assert_eq!(preferred(["fr", tag, "en"]), Language::Hant);
        }
        for tag in ["zh", "zh-CN", "zh-Hans-TW", "zh-SG", "zh-x-hant"] {
            assert_eq!(preferred([tag]), Language::Hans);
        }
        assert_eq!(preferred(["en-GB", "zh"]), Language::English);
        assert_eq!(preferred(["zh--TW", "de"]), Language::English);
        assert_eq!(preferred([] as [&str; 0]), Language::English);
    }
}
