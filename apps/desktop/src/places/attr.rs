//! 封闭词表（`AttrKey` / `AttrValue`）的三语列名、单位格式化与文件扩展名/时长辅助函数。

use gpui_kit::{Div, ParentElement as _, Styled as _, div, px};
use solen_app::plugin::{AttrKey, AttrValue, GenericAttrs, StorageRootKind};

use crate::{format, theme};

/// 封闭词表 15 个标准属性键的三语短列头。
pub fn attr_column_label(key: AttrKey) -> &'static str {
    match key {
        AttrKey::Size => tr!("大小", "大小", "Size"),
        AttrKey::Duration => tr!("时长", "時長", "Duration"),
        AttrKey::UpdatedAt => tr!("更新时间", "更新時間", "Updated"),
        AttrKey::Year => tr!("年份", "年份", "Year"),
        AttrKey::Episodes => tr!("集数", "集數", "Episodes"),
        AttrKey::Files => tr!("文件", "檔案", "Files"),
        AttrKey::Seeders => tr!("做种", "做種", "Seeders"),
        AttrKey::Leechers => tr!("下载节点", "下載節點", "Leechers"),
        AttrKey::Downloads => tr!("下载量", "下載量", "Downloads"),
        AttrKey::Likes => tr!("赞", "讚", "Likes"),
        AttrKey::Stars => tr!("星标", "星標", "Stars"),
        AttrKey::Resolution => tr!("画质", "畫質", "Quality"),
        AttrKey::Language => tr!("语言", "語言", "Language"),
        AttrKey::Region => tr!("地区", "地區", "Region"),
        AttrKey::License => tr!("许可证", "授權條款", "License"),
    }
}

/// 格式化封闭词表单个属性值（单位固定：`size` 字节、`duration` 秒、`updated_at` ISO 8601）。
pub fn format_attr_value(key: AttrKey, value: &AttrValue) -> String {
    match (key, value) {
        (AttrKey::Size, AttrValue::Int(bytes)) => format::bytes(*bytes),
        (AttrKey::Duration, AttrValue::Int(secs)) => format_duration_secs(*secs),
        (AttrKey::UpdatedAt, AttrValue::Text(iso)) => compact_date(iso),
        (AttrKey::Year, AttrValue::Int(year)) => year.to_string(),
        (AttrKey::Episodes, AttrValue::Int(n)) => tr_format!("{n} 集", "{n} 集", "{n} eps"),
        (AttrKey::Files | AttrKey::Seeders | AttrKey::Leechers, AttrValue::Int(n)) => {
            format_compact_count(*n)
        }
        (AttrKey::Downloads | AttrKey::Likes | AttrKey::Stars, AttrValue::Int(n)) => {
            format_compact_count(*n)
        }
        (_, AttrValue::Int(n)) => n.to_string(),
        (_, AttrValue::Text(text)) => text.clone(),
    }
}

/// 从 `GenericAttrs` 提取字节大小（若存在）。
pub fn extract_attr_size(attrs: &GenericAttrs) -> Option<u64> {
    match attrs.0.get(&AttrKey::Size) {
        Some(AttrValue::Int(bytes)) => Some(*bytes),
        _ => None,
    }
}

/// 生成头部卡片（`GenericHeader.attrs`）的可读摘要行（如 `MIT · 1,200 星标 · 2026-12-24`）。
pub fn summarize_header_attrs(attrs: &GenericAttrs) -> Option<String> {
    if attrs.is_empty() {
        return None;
    }
    let preferred_order = [
        AttrKey::Language,
        AttrKey::License,
        AttrKey::Stars,
        AttrKey::Likes,
        AttrKey::Downloads,
        AttrKey::Files,
        AttrKey::Size,
        AttrKey::Episodes,
        AttrKey::Resolution,
        AttrKey::Year,
        AttrKey::Region,
        AttrKey::UpdatedAt,
    ];
    let mut parts = Vec::new();
    for key in preferred_order {
        if let Some(val) = attrs.0.get(&key) {
            let formatted = format_attr_value(key, val);
            let piece = match key {
                AttrKey::Stars => {
                    tr_format!("{formatted} 星标", "{formatted} 星標", "★ {formatted}")
                }
                AttrKey::Likes => {
                    tr_format!("{formatted} 赞", "{formatted} 讚", "{formatted} likes")
                }
                AttrKey::Downloads => {
                    tr_format!(
                        "{formatted} 下载",
                        "{formatted} 下載",
                        "{formatted} downloads"
                    )
                }
                AttrKey::Files => {
                    tr_format!(
                        "{formatted} 个文件",
                        "{formatted} 個檔案",
                        "{formatted} files"
                    )
                }
                _ => formatted,
            };
            parts.push(piece);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// 格式化秒数为 `H:MM:SS` 或 `M:SS`。
pub fn format_duration_secs(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

/// 紧凑格式化整数计数（千分位或 `k` / `M`）。
pub fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else if n >= 1_000 {
        format!("{},{:03}", n / 1_000, n % 1_000)
    } else {
        n.to_string()
    }
}

/// 将 ISO 8601 时间戳（如 `2026-09-14T12:30:00Z`）规整为适合表格列宽的紧凑日期。
pub fn compact_date(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
        return trimmed[..10].to_owned();
    }
    trimmed.chars().take(16).collect()
}

/// 从文件名提取至多 4 个字符的大写扩展名短标（如 `Solen_0.7.10.dmg` -> `DMG`）。
pub fn file_ext_badge(name: &str) -> String {
    let trimmed = name.trim();
    if let Some((_, ext)) = trimmed.rsplit_once('.') {
        let clean: String = ext
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(4)
            .collect();
        if clean.len() >= 2 {
            return clean.to_ascii_uppercase();
        }
    }
    "FILE".to_owned()
}

/// 存储根节点类型的三语标签。
pub fn storage_root_kind_label(kind: StorageRootKind) -> &'static str {
    match kind {
        StorageRootKind::Folder => tr!("文件夹", "資料夾", "Folder"),
        StorageRootKind::Chat => tr!("频道", "頻道", "Channel"),
        StorageRootKind::Group => tr!("群组", "群組", "Group"),
        StorageRootKind::Topic => tr!("话题", "話題", "Topic"),
    }
}

/// 种子做种健康度微条（6 格对数指示，对齐设计稿 `.health`）。
pub fn render_seeders_health(seeders: u64) -> Div {
    let filled = if seeders == 0 {
        0usize
    } else {
        (((seeders as f64 + 1.0).log10() * 1.8).round() as usize).clamp(1, 6)
    };
    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .children((0..6).map(|idx| {
            div()
                .w(px(4.5))
                .h(px(11.))
                .rounded(px(1.5))
                .bg(if idx < filled {
                    theme::alpha(theme::accent(), 0.82)
                } else {
                    theme::rule()
                })
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_vocab_formatting_and_ext_badges_work() {
        assert_eq!(file_ext_badge("Solen_0.7.10_aarch64.dmg"), "DMG");
        assert_eq!(file_ext_badge("spring_2019_4k.mkv"), "MKV");
        assert_eq!(file_ext_badge("SHA256SUMS"), "FILE");
        assert_eq!(format_duration_secs(4064), "1:07:44");
        assert_eq!(format_duration_secs(238), "3:58");
        assert_eq!(compact_date("2026-12-24T00:09:12Z"), "2026-12-24");
        assert_eq!(
            format_attr_value(AttrKey::Year, &AttrValue::Int(2025)),
            "2025"
        );
    }
}
