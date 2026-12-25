//! BCP 47 语言标签与容器 ISO 639-2 代码之间的规范映射。
//!
//! - MP4 / MOV（`mdhd`）使用 ISO 639-2/T（术语代码，如 `zho`、`fra`、`deu`、`jpn`）；
//! - Matroska（`Language`）传统字段使用 ISO 639-2/B（书目代码，如 `chi`、`fre`、`ger`、`jpn`），
//!   同时保留 BCP 47 到 `LanguageIETF`（或标准化展示）。

/// 常见语言映射表：(ISO 639-1, ISO 639-2/T, ISO 639-2/B)
const LANG_MAP: &[(&str, &str, &str)] = &[
    ("zh", "zho", "chi"),
    ("en", "eng", "eng"),
    ("ja", "jpn", "jpn"),
    ("ko", "kor", "kor"),
    ("fr", "fra", "fre"),
    ("de", "deu", "ger"),
    ("es", "spa", "spa"),
    ("pt", "por", "por"),
    ("ru", "rus", "rus"),
    ("it", "ita", "ita"),
    ("ar", "ara", "ara"),
    ("hi", "hin", "hin"),
    ("th", "tha", "tha"),
    ("vi", "vie", "vie"),
    ("id", "ind", "ind"),
    ("ms", "msa", "may"),
    ("nl", "nld", "dut"),
    ("pl", "pol", "pol"),
    ("tr", "tur", "tur"),
    ("uk", "ukr", "ukr"),
    ("sv", "swe", "swe"),
    ("no", "nor", "nor"),
    ("da", "dan", "dan"),
    ("fi", "fin", "fin"),
    ("cs", "ces", "cze"),
    ("el", "ell", "gre"),
    ("he", "heb", "heb"),
    ("hu", "hun", "hun"),
    ("ro", "ron", "rum"),
    ("sk", "slk", "slo"),
    ("bg", "bul", "bul"),
    ("fa", "fas", "per"),
    ("yue", "yue", "yue"),
    ("cmn", "cmn", "cmn"),
    ("und", "und", "und"),
];

/// 提取 BCP 47 标签的主语言子标签（小写 ASCII）。
fn primary_subtag(tag: &str) -> String {
    let trimmed = tag.trim();
    let first = trimmed.split(['-', '_']).next().unwrap_or(trimmed);
    first.to_ascii_lowercase()
}

/// 将任意 BCP 47 / ISO 639 标签转换为 MP4/MOV 使用的 3 字母 ISO 639-2/T 代码。
pub fn to_mp4_language(tag: &str) -> String {
    let primary = primary_subtag(tag);
    for &(iso1, iso2t, iso2b) in LANG_MAP {
        if primary == iso1 || primary == iso2t || primary == iso2b {
            return iso2t.to_owned();
        }
    }
    if primary.len() == 3 && primary.bytes().all(|b| b.is_ascii_lowercase()) {
        return primary;
    }
    "und".to_owned()
}

/// 将任意 BCP 47 / ISO 639 标签转换为 Matroska 使用的 3 字母 ISO 639-2/B 代码。
pub fn to_mkv_language(tag: &str) -> String {
    let primary = primary_subtag(tag);
    for &(iso1, iso2t, iso2b) in LANG_MAP {
        if primary == iso1 || primary == iso2t || primary == iso2b {
            return iso2b.to_owned();
        }
    }
    if primary.len() == 3 && primary.bytes().all(|b| b.is_ascii_lowercase()) {
        return primary;
    }
    "und".to_owned()
}

/// 将容器读出的语言代码规范化为展示和比较友好的 3 字母 ISO 639-2/T 代码（未定义返回 `None`）。
pub fn normalize_language(raw: &str) -> Option<String> {
    let primary = primary_subtag(raw);
    if primary.is_empty() || primary == "und" {
        return None;
    }
    for &(iso1, iso2t, iso2b) in LANG_MAP {
        if primary == iso1 || primary == iso2t || primary == iso2b {
            return Some(iso2t.to_owned());
        }
    }
    if primary.len() == 3 && primary.bytes().all(|b| b.is_ascii_lowercase()) {
        Some(primary)
    } else {
        None
    }
}

/// 判断两个语言标签是否表示同一种主语言（忽略 `zho`/`chi`/`zh`/`zh-Hans` 写法差异）。
pub fn same_language(a: Option<&str>, b: Option<&str>) -> bool {
    match (
        a.and_then(normalize_language),
        b.and_then(normalize_language),
    ) {
        (Some(x), Some(y)) => x == y,
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_bcp47_between_mp4_and_mkv() {
        assert_eq!(to_mp4_language("zh-Hans"), "zho");
        assert_eq!(to_mkv_language("zh-Hans"), "chi");
        assert_eq!(to_mp4_language("chi"), "zho");
        assert_eq!(to_mkv_language("zho"), "chi");
        assert_eq!(to_mp4_language("ja"), "jpn");
        assert_eq!(to_mkv_language("fr-FR"), "fre");
        assert_eq!(to_mp4_language("fre"), "fra");
        assert!(same_language(Some("chi"), Some("zho")));
        assert!(same_language(Some("zh-Hant"), Some("zho")));
        assert!(!same_language(Some("zho"), Some("eng")));
    }
}
