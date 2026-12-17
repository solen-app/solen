//! 按类型分目录：7 个固定文件类型、各自的扩展名匹配规则与保存目录覆盖。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Language, naming};

/// 分目录使用的 7 种任务/文件类型，顺序与设置页表格一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    Video,
    Audio,
    Archive,
    Document,
    Program,
    Torrent,
    Other,
}

impl Category {
    /// 全部类型，按界面展示顺序排列。
    pub const ALL: [Category; 7] = [
        Category::Video,
        Category::Audio,
        Category::Archive,
        Category::Document,
        Category::Program,
        Category::Torrent,
        Category::Other,
    ];

    /// 供存储与控制协议使用的稳定键名。
    pub fn code(self) -> &'static str {
        match self {
            Category::Video => "video",
            Category::Audio => "audio",
            Category::Archive => "archive",
            Category::Document => "document",
            Category::Program => "program",
            Category::Torrent => "torrent",
            Category::Other => "other",
        }
    }

    /// 反向解析 [`Category::code`]。
    pub fn parse(code: &str) -> Option<Category> {
        match code {
            "video" => Some(Category::Video),
            "audio" => Some(Category::Audio),
            "archive" => Some(Category::Archive),
            "document" => Some(Category::Document),
            "program" => Some(Category::Program),
            "torrent" => Some(Category::Torrent),
            "other" => Some(Category::Other),
            _ => None,
        }
    }

    /// 该类型是否按扩展名匹配文件（BT 与其他不按扩展名匹配）。
    pub fn has_extensions(self) -> bool {
        !matches!(self, Category::Torrent | Category::Other)
    }

    /// 默认匹配的扩展名列表（小写、不含点）。
    pub fn default_extensions(self) -> &'static [&'static str] {
        match self {
            Category::Video => &[
                "mp4", "mkv", "webm", "mov", "m4v", "flv", "avi", "ts", "m3u8", "mpd",
            ],
            Category::Audio => &["mp3", "m4a", "opus", "flac", "wav", "aac", "ogg", "wma"],
            Category::Archive => &["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst"],
            Category::Document => &[
                "pdf", "epub", "docx", "doc", "xlsx", "xls", "pptx", "ppt", "txt", "md", "csv",
            ],
            Category::Program => &[
                "dmg", "pkg", "exe", "msi", "iso", "appimage", "deb", "rpm", "apk",
            ],
            Category::Torrent | Category::Other => &[],
        }
    }

    /// 未自定义目录时，位于保存目录下的默认子目录名；`Other` 为 `None`（直接放在保存目录）。
    pub fn default_subdir(self, language: Language) -> Option<&'static str> {
        match (self, language) {
            (Category::Other, _) => None,
            (Category::Torrent, _) => Some("BT"),
            (Category::Video, Language::Hans) => Some("视频"),
            (Category::Video, Language::Hant) => Some("影片"),
            (Category::Video, Language::English) => Some("Videos"),
            (Category::Audio, Language::Hans) => Some("音频"),
            (Category::Audio, Language::Hant) => Some("音訊"),
            (Category::Audio, Language::English) => Some("Audio"),
            (Category::Archive, Language::Hans) => Some("压缩包"),
            (Category::Archive, Language::Hant) => Some("壓縮檔"),
            (Category::Archive, Language::English) => Some("Archives"),
            (Category::Document, Language::Hans) => Some("文档"),
            (Category::Document, Language::Hant) => Some("文件"),
            (Category::Document, Language::English) => Some("Documents"),
            (Category::Program, Language::Hans) => Some("程序"),
            (Category::Program, Language::Hant) => Some("程式"),
            (Category::Program, Language::English) => Some("Programs"),
        }
    }
}

/// 单个类型的分目录规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRule {
    /// 匹配的扩展名列表（小写、不含点、去重）；对 `Torrent` / `Other` 始终为空。
    #[serde(default)]
    pub extensions: Vec<String>,
    /// 自定义保存目录（绝对路径）；为 `None` 时跟随当前保存目录下的默认子目录。
    #[serde(default)]
    pub folder: Option<PathBuf>,
}

/// 全部 7 个类型的分目录规则集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRules {
    rules: BTreeMap<Category, CategoryRule>,
}

impl Default for CategoryRules {
    fn default() -> Self {
        let mut rules = BTreeMap::new();
        for category in Category::ALL {
            rules.insert(
                category,
                CategoryRule {
                    extensions: category
                        .default_extensions()
                        .iter()
                        .map(|ext| (*ext).to_owned())
                        .collect(),
                    folder: None,
                },
            );
        }
        Self { rules }
    }
}

impl CategoryRules {
    /// 读取指定类型的规则。
    pub fn get(&self, category: Category) -> &CategoryRule {
        self.rules
            .get(&category)
            .expect("CategoryRules 始终包含全部 7 个类型")
    }

    /// 修改指定类型的规则。
    pub fn set(&mut self, category: Category, mut rule: CategoryRule) {
        if !category.has_extensions() {
            rule.extensions.clear();
        } else {
            rule.extensions = normalize_extensions(rule.extensions.iter().map(String::as_str));
        }
        self.rules.insert(category, rule);
    }

    /// 迭代全部 7 条规则（按 [`Category::ALL`] 顺序）。
    pub fn iter(&self) -> impl Iterator<Item = (Category, &CategoryRule)> {
        Category::ALL.into_iter().map(|cat| (cat, self.get(cat)))
    }

    /// 校验所有规则：自定义目录须为绝对路径，扩展名仅含 ASCII 字母与数字。
    pub fn check(&self) -> Result<(), Error> {
        for (category, rule) in self.iter() {
            if let Some(folder) = &rule.folder
                && !folder.is_absolute()
            {
                return Err(Error::RelativeFolder(folder.clone()));
            }
            if category.has_extensions() {
                for ext in &rule.extensions {
                    if ext.is_empty()
                        || ext.len() > 16
                        || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
                    {
                        return Err(Error::InvalidInput(format!(
                            "分目录扩展名只能是字母与数字：{ext:?}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// 插件声明无音视频轨的文件按扩展名归类，音视频按所选轨道归类。
    pub fn classify_web(&self, choice: &crate::web::Choice) -> Category {
        if choice.is_generic_asset() {
            self.classify_file(&format!("asset.{}", choice.ext))
        } else if choice.video.is_none() && choice.audio.is_some() {
            Category::Audio
        } else {
            Category::Video
        }
    }

    /// 按文件名推导所属类型（匹配不到时归入 [`Category::Other`]）。
    pub fn classify_file(&self, file_name: &str) -> Category {
        let Some(ext) = naming::split_extension(file_name.trim()).1 else {
            return Category::Other;
        };
        let ext = ext.to_ascii_lowercase();
        for category in Category::ALL {
            if !category.has_extensions() {
                continue;
            }
            if self
                .get(category)
                .extensions
                .iter()
                .any(|item| item.eq_ignore_ascii_case(&ext))
            {
                return category;
            }
        }
        Category::Other
    }

    /// 计算 `category` 在基础目录 `base` 和语言 `language` 下的实际保存目录。
    pub fn folder_for(&self, category: Category, base: &Path, language: Language) -> PathBuf {
        if let Some(custom) = &self.get(category).folder {
            return custom.clone();
        }
        match category.default_subdir(language) {
            Some(sub) => base.join(sub),
            None => base.to_path_buf(),
        }
    }

    /// 序列化为存入 SQLite 的 JSON 字符串。
    pub(crate) fn to_json(&self) -> String {
        let map: BTreeMap<&'static str, &CategoryRule> =
            self.iter().map(|(cat, rule)| (cat.code(), rule)).collect();
        serde_json::to_string(&map).expect("CategoryRules 序列化不会失败")
    }

    /// 从存储 JSON 字符串反序列化；缺失的类型补默认值。
    pub(crate) fn from_json(text: &str) -> Result<Self, Error> {
        let raw: BTreeMap<String, CategoryRule> = serde_json::from_str(text)
            .map_err(|_| Error::Corrupt("设置里的按类型分目录规则".to_owned()))?;
        let mut rules = Self::default();
        for (key, rule) in raw {
            let category = Category::parse(&key)
                .ok_or_else(|| Error::Corrupt(format!("未知的分目录类型：{key}")))?;
            if let Some(folder) = &rule.folder
                && !folder.is_absolute()
            {
                return Err(Error::Corrupt("设置里的分目录路径不是绝对路径".to_owned()));
            }
            rules.set(category, rule);
        }
        rules
            .check()
            .map_err(|_| Error::Corrupt("设置里的分目录扩展名".to_owned()))?;
        Ok(rules)
    }
}

/// 从空格/逗号分隔的扩展名字符串解析并规整（去前导点、转小写、去重保序）。
pub fn parse_extensions(text: &str) -> Vec<String> {
    normalize_extensions(
        text.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；')),
    )
}

fn normalize_extensions<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let cleaned = item.trim().trim_start_matches('.').to_ascii_lowercase();
        if cleaned.is_empty() {
            continue;
        }
        if !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_and_resolve_default_folders() {
        let rules = CategoryRules::default();
        assert_eq!(rules.classify_file("movie.MP4"), Category::Video);
        assert_eq!(rules.classify_file("track.opus"), Category::Audio);
        assert_eq!(rules.classify_file("archive.tar.zst"), Category::Archive);
        assert_eq!(rules.classify_file("paper.pdf"), Category::Document);
        assert_eq!(rules.classify_file("Ubuntu.iso"), Category::Program);
        assert_eq!(rules.classify_file("README"), Category::Other);
        assert_eq!(rules.classify_file("unknown.xyz"), Category::Other);

        let base = std::env::temp_dir().join("downloads");
        assert_eq!(
            rules.folder_for(Category::Video, &base, Language::Hans),
            base.join("视频")
        );
        assert_eq!(
            rules.folder_for(Category::Other, &base, Language::Hans),
            base
        );
        assert_eq!(
            rules.folder_for(Category::Video, &base, Language::English),
            base.join("Videos")
        );
    }

    #[test]
    fn json_round_trips_and_validates() {
        let mut rules = CategoryRules::default();
        let custom_dir = std::env::temp_dir().join("solen-media").join("Videos");
        rules.set(
            Category::Video,
            CategoryRule {
                extensions: parse_extensions(".mp4, mkv  webm"),
                folder: Some(custom_dir),
            },
        );
        let json = rules.to_json();
        let parsed = CategoryRules::from_json(&json).unwrap();
        assert_eq!(parsed, rules);
    }
}
