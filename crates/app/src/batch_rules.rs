//! 批量下载规则（按站点、文件类型或扩展名持久化）与提交前落盘路径/冲突预览。
//!
//! 生效优先级恒定：**单条手动覆盖 > 本批次显式选择 > 已保存规则 > 批次默认**。

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::batch::{
    Batch, BatchDuplicate, BatchItem, BatchItemId, BatchMediaKind, BatchPreferences,
    apply_naming_template,
};
use crate::category::Category;
use crate::naming::{self, clean_title};
use crate::web::Preference as WebPreference;
use crate::{Error, Settings, TaskId};

/// 存储里的批量规则编号，由 SQLite 分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatchRuleId(pub i64);

/// 记录当前批次中哪些偏好字段由用户在预览阶段显式修改过。
/// 显式修改过的字段优先于已保存的 [`BatchRule`]，但仍低于单条 [`crate::BatchItemOverride`]。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPreferenceMask {
    #[serde(default)]
    pub max_height: bool,
    #[serde(default)]
    pub web_preference: bool,
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    pub folder: bool,
    #[serde(default)]
    pub auto_categorize: bool,
    #[serde(default)]
    pub naming_template: bool,
}

impl BatchPreferenceMask {
    /// 比较旧偏好与新偏好，将本次发生变化的字段标为本批次显式选择。
    pub fn record_diff(&mut self, old: &BatchPreferences, new: &BatchPreferences) {
        if old.max_height != new.max_height {
            self.max_height = true;
        }
        if old.web_preference != new.web_preference {
            self.web_preference = true;
        }
        if old.audio_only != new.audio_only {
            self.audio_only = true;
        }
        if old.folder != new.folder {
            self.folder = true;
        }
        if old.auto_categorize != new.auto_categorize {
            self.auto_categorize = true;
        }
        if old.naming_template != new.naming_template {
            self.naming_template = true;
        }
    }
}

/// 按站点、文件类型或扩展名保存的可复用批量下载规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchRule {
    /// 新建时传 `BatchRuleId(0)`，保存后由 SQLite 分配正整数编号。
    #[serde(default = "zero_rule_id")]
    pub id: BatchRuleId,
    /// 展示名称（非空，最多 80 字符）。
    pub name: String,
    /// 匹配的站点域名（小写，不含协议与路径；匹配该域名及其子域，如 `github.com` 命中 `objects.github.com`）。
    #[serde(default)]
    pub host: Option<String>,
    /// 匹配的条目媒体类型。
    #[serde(default)]
    pub media_kind: Option<BatchMediaKind>,
    /// 匹配的扩展名（小写、不含前导点，如 `gguf`、`mp4`）。
    #[serde(default)]
    pub extension: Option<String>,
    /// `None` 表示规则不覆盖画质上限；`Some(None)` 表示显式不限；`Some(Some(h))` 表示指定短边上限。
    #[serde(
        default = "default_rule_height",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_height: Option<Option<NonZeroU32>>,
    #[serde(default)]
    pub web_preference: Option<WebPreference>,
    #[serde(default)]
    pub audio_only: Option<bool>,
    /// 位于批次保存目录下的相对子目录（如 `Releases` 或 `Courses/2026`），不允许绝对路径或 `..`。
    #[serde(default)]
    pub subfolder: Option<String>,
    #[serde(default)]
    pub auto_categorize: Option<bool>,
    /// 带序号命名模板（如 `{序号} {标题}`）。
    #[serde(default)]
    pub naming_template: Option<String>,
}

fn zero_rule_id() -> BatchRuleId {
    BatchRuleId(0)
}

fn default_rule_height() -> Option<Option<NonZeroU32>> {
    None
}

impl BatchRule {
    /// 校验并规范化规则字段（去除首尾空白、统一小写域名与扩展名、拒绝空条件或越权子目录）。
    pub fn normalized(mut self) -> Result<Self, Error> {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() || self.name.chars().count() > 80 {
            return Err(Error::InvalidInput(
                "批量规则名称不能为空且不超过 80 个字符".to_owned(),
            ));
        }
        self.host = self
            .host
            .as_deref()
            .map(|h| h.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        if let Some(host) = &self.host
            && (host.contains('/')
                || host.contains('\\')
                || host.contains(char::is_whitespace)
                || host.chars().any(char::is_control))
        {
            return Err(Error::InvalidInput(format!(
                "批量规则站点域名格式无效：{host}"
            )));
        }
        self.extension = self
            .extension
            .as_deref()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty());
        if let Some(ext) = &self.extension
            && (ext.len() > 16 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(Error::InvalidInput(format!(
                "批量规则扩展名只能包含字母与数字：{ext}"
            )));
        }
        if self.host.is_none() && self.media_kind.is_none() && self.extension.is_none() {
            return Err(Error::InvalidInput(
                "批量规则至少需要指定站点、文件类型或扩展名之一".to_owned(),
            ));
        }
        self.subfolder = match self.subfolder.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(raw) => Some(validate_relative_subfolder(raw)?),
        };
        self.naming_template = self
            .naming_template
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Ok(self)
    }

    /// 计算该规则与条目匹配的特异性分值；不匹配返回 `None`。
    /// 命中维度越多分值越高；同维度数下优先级为：扩展名 > 站点 > 文件类型。
    pub fn match_score(&self, item: &BatchItem) -> Option<u32> {
        let mut dims = 0u32;
        let mut weight = 0u32;
        if let Some(rule_host) = &self.host {
            let item_host = item
                .url
                .as_ref()
                .and_then(|u| u.host_str())
                .map(str::to_ascii_lowercase)?;
            if !host_matches(&item_host, rule_host) {
                return None;
            }
            dims += 1;
            weight += 2;
        }
        if let Some(rule_kind) = self.media_kind {
            if item.media_kind != rule_kind {
                return None;
            }
            dims += 1;
            weight += 1;
        }
        if let Some(rule_ext) = &self.extension {
            let item_ext = item_effective_extension(item)?;
            if !item_ext.eq_ignore_ascii_case(rule_ext) {
                return None;
            }
            dims += 1;
            weight += 4;
        }
        (dims > 0).then_some(dims * 100 + weight)
    }
}

/// 校验相对子目录（允许使用 `/` 分隔多级子目录，禁止绝对路径、`..`、控制字符与非法文件名段）。
pub fn validate_relative_subfolder(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput("子目录不能为空".to_owned()));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(Error::InvalidInput("子目录不能包含控制字符".to_owned()));
    }
    let normalized_sep = trimmed.replace('\\', "/");
    let path = Path::new(&normalized_sep);
    if path.is_absolute() {
        return Err(Error::InvalidInput(format!(
            "子目录须为相对路径，不能是绝对路径：{trimmed}"
        )));
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                let cleaned = clean_title(&s);
                if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
                    return Err(Error::InvalidInput(format!("子目录段无效：{s}")));
                }
                parts.push(cleaned);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::InvalidInput(format!(
                    "子目录不能包含上级目录或盘符：{trimmed}"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::InvalidInput("子目录不能为空".to_owned()));
    }
    Ok(parts.join("/"))
}

fn host_matches(item_host: &str, rule_host: &str) -> bool {
    if item_host == rule_host {
        return true;
    }
    item_host
        .strip_suffix(rule_host)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

/// 提取条目当前已知的文件扩展名（优先取探测扩展名，其次标题或 URL 路径后缀）。
pub fn item_effective_extension(item: &BatchItem) -> Option<String> {
    if let Some(ext) = item
        .meta
        .extension
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        return Some(ext.to_ascii_lowercase());
    }
    if let Some(title) = item.meta.title.as_deref()
        && let Some(ext) = naming::split_extension(title.trim()).1
    {
        return Some(ext.to_ascii_lowercase());
    }
    if let Some(url) = &item.url
        && let Some(seg) = url
            .path_segments()
            .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
    {
        let decoded = percent_encoding::percent_decode_str(seg).decode_utf8_lossy();
        if let Some(ext) = naming::split_extension(decoded.trim()).1 {
            return Some(ext.to_ascii_lowercase());
        }
    }
    None
}

/// 在已保存规则中查找与条目匹配且特异性最高的一条规则（同分按规则编号升序稳定决胜）。
pub fn match_best_rule<'a>(item: &BatchItem, rules: &'a [BatchRule]) -> Option<&'a BatchRule> {
    let mut best: Option<(u32, &'a BatchRule)> = None;
    for rule in rules {
        let Some(score) = rule.match_score(item) else {
            continue;
        };
        match best {
            Some((best_score, best_rule))
                if score < best_score || (score == best_score && rule.id >= best_rule.id) => {}
            _ => best = Some((score, rule)),
        }
    }
    best.map(|(_, rule)| rule)
}

/// 某条批次条目综合「单条覆盖 > 本批次显式选择 > 已保存规则 > 批次默认」后的生效配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveItemConfig {
    pub matched_rule_id: Option<BatchRuleId>,
    pub matched_rule_name: Option<String>,
    pub max_height: Option<NonZeroU32>,
    pub web_preference: WebPreference,
    pub audio_only: bool,
    pub folder: PathBuf,
    pub auto_categorize: bool,
    pub naming_template: String,
    pub custom_name: Option<String>,
}

/// 按严格三层优先级（单条手动覆盖 > 本批次显式选择 > 已保存规则 > 批次默认）计算条目的生效配置。
pub fn resolve_item_effective(
    item: &BatchItem,
    prefs: &BatchPreferences,
    explicit: &BatchPreferenceMask,
    rules: &[BatchRule],
) -> EffectiveItemConfig {
    let matched = match_best_rule(item, rules);

    let max_height = if let Some(over) = item.overrides.max_height {
        over
    } else if explicit.max_height {
        prefs.max_height
    } else if let Some(rule_cap) = matched.and_then(|r| r.max_height) {
        rule_cap
    } else {
        prefs.max_height
    };

    let web_preference = if explicit.web_preference {
        prefs.web_preference
    } else if let Some(rule_pref) = matched.and_then(|r| r.web_preference) {
        rule_pref
    } else {
        prefs.web_preference
    };

    let audio_only = if let Some(over) = item.overrides.audio_only {
        over
    } else if explicit.audio_only {
        prefs.audio_only
    } else if let Some(rule_audio) = matched.and_then(|r| r.audio_only) {
        rule_audio
    } else {
        prefs.audio_only
    };

    let auto_categorize = if explicit.auto_categorize {
        prefs.auto_categorize
    } else if let Some(rule_cat) = matched.and_then(|r| r.auto_categorize) {
        rule_cat
    } else {
        prefs.auto_categorize
    };

    let naming_template = if explicit.naming_template {
        prefs.naming_template.clone()
    } else if let Some(rule_tpl) = matched.and_then(|r| r.naming_template.as_ref()) {
        rule_tpl.clone()
    } else {
        prefs.naming_template.clone()
    };

    let folder = if let Some(sub) = item
        .overrides
        .subfolder
        .as_deref()
        .and_then(|s| validate_relative_subfolder(s).ok())
    {
        join_relative(&prefs.folder, &sub)
    } else if !explicit.folder
        && let Some(sub) = matched
            .and_then(|r| r.subfolder.as_deref())
            .and_then(|s| validate_relative_subfolder(s).ok())
    {
        join_relative(&prefs.folder, &sub)
    } else {
        prefs.folder.clone()
    };

    EffectiveItemConfig {
        matched_rule_id: matched.map(|r| r.id),
        matched_rule_name: matched.map(|r| r.name.clone()),
        max_height,
        web_preference,
        audio_only,
        folder,
        auto_categorize,
        naming_template,
        custom_name: item.overrides.custom_name.clone(),
    }
}

fn join_relative(base: &Path, relative: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for seg in relative.split('/') {
        if !seg.is_empty() {
            out.push(seg);
        }
    }
    out
}

/// 提交前预览中条目被排除的原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchExcludeReason {
    /// 无法下载（无效链接、DRM 或 404/410）
    Unusable,
    /// BT 种子已在任务列表中锁定
    TorrentLocked { task_id: TaskId },
    /// 任务列表中已存在同内容/同请求任务且未勾选
    DuplicateExisting { task_id: TaskId },
    /// 用户取消勾选
    Unchecked,
}

/// 提交前预览检测到的目标路径同名冲突类型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchPathConflict {
    /// 与本批次内前序条目落盘路径完全相同
    InBatch { first_item_id: BatchItemId },
    /// 目标保存目录中已存在同名文件或目录
    OnDisk,
}

/// 提交前预览的单条结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPreviewEntry {
    pub item_id: BatchItemId,
    pub included: bool,
    pub excluded_reason: Option<BatchExcludeReason>,
    pub matched_rule_id: Option<BatchRuleId>,
    pub matched_rule_name: Option<String>,
    pub final_path: Option<PathBuf>,
    pub conflict: Option<BatchPathConflict>,
}

/// 整个批次的提交前预览汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchSubmissionPreview {
    pub included_count: usize,
    pub excluded_count: usize,
    pub conflict_count: usize,
    pub items: Vec<BatchPreviewEntry>,
}

/// 计算批次提交前的完整命中、排除原因、最终落盘路径与同名冲突预览。
/// `existing_paths` 为调用方传入的磁盘已存在路径（规范化路径键集合），便于纯函数单测与服务层按目录一次性扫描。
pub fn preview_batch_submission(
    batch: &Batch,
    rules: &[BatchRule],
    settings: &Settings,
    existing_disk_keys: &HashSet<String>,
) -> BatchSubmissionPreview {
    let included_total = batch
        .items
        .iter()
        .filter(|i| i.checked && i.can_check() && i.url.is_some())
        .count();

    let mut items = Vec::with_capacity(batch.items.len());
    let mut seen_paths: HashMap<String, BatchItemId> = HashMap::new();
    let mut included_count = 0usize;
    let mut excluded_count = 0usize;
    let mut conflict_count = 0usize;
    let mut seq = 0usize;

    for item in &batch.items {
        let eff = resolve_item_effective(item, &batch.preferences, &batch.explicit_prefs, rules);
        let excluded_reason = if !item.probe_state.checkable() || item.url.is_none() {
            Some(BatchExcludeReason::Unusable)
        } else if let BatchDuplicate::ExistingTask {
            task_id,
            torrent_locked: true,
        } = item.duplicate
        {
            Some(BatchExcludeReason::TorrentLocked { task_id })
        } else if !item.checked {
            match item.duplicate {
                BatchDuplicate::ExistingTask { task_id, .. } => {
                    Some(BatchExcludeReason::DuplicateExisting { task_id })
                }
                _ => Some(BatchExcludeReason::Unchecked),
            }
        } else {
            None
        };

        if let Some(reason) = excluded_reason {
            excluded_count += 1;
            items.push(BatchPreviewEntry {
                item_id: item.id,
                included: false,
                excluded_reason: Some(reason),
                matched_rule_id: eff.matched_rule_id,
                matched_rule_name: eff.matched_rule_name,
                final_path: None,
                conflict: None,
            });
            continue;
        }

        seq += 1;
        included_count += 1;
        let file_name = preview_item_file_name(item, &eff, seq, included_total.max(1));
        let category = preview_item_category(item, &eff, &file_name, settings);
        let final_dir = settings.resolve_folder(&eff.folder, eff.auto_categorize, category);
        let final_path = final_dir.join(&file_name);
        let path_key = naming::path_key(&final_path.to_string_lossy());

        let conflict = if let Some(&first_item_id) = seen_paths.get(&path_key) {
            conflict_count += 1;
            Some(BatchPathConflict::InBatch { first_item_id })
        } else {
            seen_paths.insert(path_key.clone(), item.id);
            if existing_disk_keys.contains(&path_key) {
                conflict_count += 1;
                Some(BatchPathConflict::OnDisk)
            } else {
                None
            }
        };

        items.push(BatchPreviewEntry {
            item_id: item.id,
            included: true,
            excluded_reason: None,
            matched_rule_id: eff.matched_rule_id,
            matched_rule_name: eff.matched_rule_name,
            final_path: Some(final_path),
            conflict,
        });
    }

    BatchSubmissionPreview {
        included_count,
        excluded_count,
        conflict_count,
        items,
    }
}

fn preview_item_file_name(
    item: &BatchItem,
    eff: &EffectiveItemConfig,
    seq: usize,
    total: usize,
) -> String {
    let custom_cleaned = eff
        .custom_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(clean_title)
        .filter(|s| !s.is_empty());
    let base_display = item.display_title();
    let host = item
        .url
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or_default();

    // 对普通文件，与 `service::format_filename_with_rule` 保持完全一致的 `split_output_name` 拆分与扩展名保留逻辑
    if item.media_kind == BatchMediaKind::File {
        let source_name = item
            .meta
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| item.url.as_ref().map(crate::batch::fallback_url_title))
            .unwrap_or_else(|| base_display.clone());
        let (stem, extension) = naming::split_output_name(&source_name);
        let fallback_ext = extension
            .filter(|ext| ext.len() <= 10 && ext.is_ascii())
            .map(str::to_owned)
            .or_else(|| {
                item.meta
                    .extension
                    .as_deref()
                    .filter(|e| !e.is_empty())
                    .map(str::to_owned)
            });
        let formatted = if let Some(custom) = custom_cleaned {
            custom
        } else if fallback_ext.is_some() {
            apply_naming_template(&eff.naming_template, seq, total, stem, host)
        } else {
            apply_naming_template(&eff.naming_template, seq, total, &source_name, host)
        };
        return match fallback_ext {
            Some(ext)
                if !formatted
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", ext.to_ascii_lowercase())) =>
            {
                format!("{formatted}.{ext}")
            }
            _ => formatted,
        };
    }

    let raw_title = if let Some(custom) = custom_cleaned {
        custom
    } else {
        apply_naming_template(&eff.naming_template, seq, total, &base_display, host)
    };
    let ext = if eff.audio_only && item.media_kind.uses_video_preferences() {
        Some("m4a".to_owned())
    } else if let Some(ext) = item.meta.extension.as_deref().filter(|e| !e.is_empty()) {
        Some(ext.to_owned())
    } else {
        match item.media_kind {
            BatchMediaKind::Hls | BatchMediaKind::Dash | BatchMediaKind::WebVideo => {
                Some("mp4".to_owned())
            }
            _ => None,
        }
    };
    match ext {
        Some(ext)
            if !raw_title
                .to_ascii_lowercase()
                .ends_with(&format!(".{}", ext.to_ascii_lowercase())) =>
        {
            format!("{raw_title}.{ext}")
        }
        _ => raw_title,
    }
}

fn preview_item_category(
    item: &BatchItem,
    eff: &EffectiveItemConfig,
    file_name: &str,
    settings: &Settings,
) -> Category {
    match item.media_kind {
        BatchMediaKind::Torrent => Category::Torrent,
        BatchMediaKind::Hls | BatchMediaKind::Dash | BatchMediaKind::WebVideo if eff.audio_only => {
            Category::Audio
        }
        BatchMediaKind::Hls | BatchMediaKind::Dash | BatchMediaKind::WebVideo => Category::Video,
        _ => settings.categories.classify_file(file_name),
    }
}

/// 扫描一组目标目录里已有文件与子目录的规范化路径键集合，供 [`preview_batch_submission`] 检测磁盘同名冲突。
pub fn scan_existing_disk_keys(dirs: impl IntoIterator<Item = PathBuf>) -> HashSet<String> {
    let mut keys = HashSet::new();
    let mut visited = HashSet::new();
    for dir in dirs {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            keys.insert(naming::path_key(&path.to_string_lossy()));
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::{
        BatchId, BatchItemOverride, BatchPhase, BatchProbeMeta, BatchProbeState, BatchSource,
    };
    use hs_m3u8_core::Url;

    fn base_folder() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\dl" } else { "/dl" })
    }

    fn make_item(id: i64, url: &str, kind: BatchMediaKind, ext: Option<&str>) -> BatchItem {
        BatchItem {
            id: BatchItemId(id),
            batch_id: BatchId(1),
            ordinal: (id - 1) as usize,
            raw_text: url.to_owned(),
            merged_lines: vec![url.to_owned()],
            merged_basis: None,
            url: Url::parse(url).ok(),
            headers: Vec::new(),
            checked: true,
            user_toggled: false,
            media_kind: kind,
            probe_state: BatchProbeState::Ready,
            meta: BatchProbeMeta {
                title: Some(format!("item-{id}")),
                extension: ext.map(str::to_owned),
                ..BatchProbeMeta::default()
            },
            duplicate: BatchDuplicate::None,
            overrides: BatchItemOverride::default(),
            task_id: None,
        }
    }

    #[test]
    fn priority_order_is_item_override_then_batch_explicit_then_saved_rule() {
        let rule = BatchRule {
            id: BatchRuleId(1),
            name: "GitHub 发行版".to_owned(),
            host: Some("github.com".to_owned()),
            media_kind: Some(BatchMediaKind::File),
            extension: Some("dmg".to_owned()),
            max_height: Some(NonZeroU32::new(720)),
            web_preference: Some(WebPreference::Quality),
            audio_only: Some(true),
            subfolder: Some("Releases/Mac".to_owned()),
            auto_categorize: Some(false),
            naming_template: Some("{序号}-{标题}".to_owned()),
        }
        .normalized()
        .unwrap();

        let prefs = BatchPreferences {
            max_height: NonZeroU32::new(1080),
            web_preference: WebPreference::Compatible,
            audio_only: false,
            folder: base_folder(),
            auto_categorize: true,
            naming_template: String::new(),
        };

        let mut item = make_item(
            1,
            "https://objects.github.com/solen/app.dmg",
            BatchMediaKind::File,
            Some("dmg"),
        );

        // 1. 批次未显式改动、无单条覆盖 -> 命中已保存规则
        let eff1 = resolve_item_effective(
            &item,
            &prefs,
            &BatchPreferenceMask::default(),
            std::slice::from_ref(&rule),
        );
        assert_eq!(eff1.matched_rule_id, Some(BatchRuleId(1)));
        assert_eq!(eff1.max_height, NonZeroU32::new(720));
        assert!(eff1.audio_only);
        assert_eq!(eff1.naming_template, "{序号}-{标题}");
        assert_eq!(eff1.folder, base_folder().join("Releases").join("Mac"));
        assert!(!eff1.auto_categorize);

        // 2. 本批次显式改动命名模板与仅音频 -> 覆盖已保存规则，其余仍沿用规则
        let mask = BatchPreferenceMask {
            naming_template: true,
            audio_only: true,
            ..BatchPreferenceMask::default()
        };
        let eff2 = resolve_item_effective(&item, &prefs, &mask, std::slice::from_ref(&rule));
        assert!(!eff2.audio_only);
        assert_eq!(eff2.naming_template, "");
        assert_eq!(eff2.folder, base_folder().join("Releases").join("Mac"));

        // 3. 单条手动覆盖 -> 覆盖本批次显式选择与已保存规则
        item.overrides = BatchItemOverride {
            max_height: Some(NonZeroU32::new(2160)),
            audio_only: Some(true),
            custom_name: Some("自定义名".to_owned()),
            subfolder: Some("Custom".to_owned()),
        };
        let eff3 = resolve_item_effective(&item, &prefs, &mask, &[rule]);
        assert_eq!(eff3.max_height, NonZeroU32::new(2160));
        assert!(eff3.audio_only);
        assert_eq!(eff3.custom_name.as_deref(), Some("自定义名"));
        assert_eq!(eff3.folder, base_folder().join("Custom"));
    }

    #[test]
    fn preview_reports_exclusions_final_paths_and_conflicts() {
        let rule = BatchRule {
            id: BatchRuleId(2),
            name: "课程视频".to_owned(),
            host: Some("course.example".to_owned()),
            media_kind: None,
            extension: None,
            max_height: None,
            web_preference: None,
            audio_only: None,
            subfolder: Some("Course".to_owned()),
            auto_categorize: Some(false),
            naming_template: Some("{标题}".to_owned()),
        }
        .normalized()
        .unwrap();

        let mut i1 = make_item(
            1,
            "https://course.example/a.mp4",
            BatchMediaKind::WebVideo,
            Some("mp4"),
        );
        i1.meta.title = Some("same".to_owned());
        let mut i2 = make_item(
            2,
            "https://course.example/b.mp4",
            BatchMediaKind::WebVideo,
            Some("mp4"),
        );
        i2.meta.title = Some("same".to_owned());
        let mut i3 = make_item(
            3,
            "https://course.example/c.mp4",
            BatchMediaKind::WebVideo,
            Some("mp4"),
        );
        i3.meta.title = Some("exists-on-disk".to_owned());
        let mut i4 = make_item(
            4,
            "https://course.example/d.mp4",
            BatchMediaKind::WebVideo,
            Some("mp4"),
        );
        i4.checked = false;

        let batch = Batch {
            id: BatchId(1),
            title: "测试".to_owned(),
            source: BatchSource::Paste,
            phase: BatchPhase::Previewing,
            preferences: BatchPreferences {
                max_height: None,
                web_preference: WebPreference::Compatible,
                audio_only: false,
                folder: base_folder(),
                auto_categorize: false,
                naming_template: String::new(),
            },
            explicit_prefs: BatchPreferenceMask::default(),
            proxy: crate::TaskProxy::default(),
            original_count: 4,
            created_at: 1,
            started_at: None,
            items: vec![i1, i2, i3, i4],
        };

        let mut disk = HashSet::new();
        let on_disk_path = base_folder().join("Course").join("exists-on-disk.mp4");
        disk.insert(naming::path_key(&on_disk_path.to_string_lossy()));

        let preview = preview_batch_submission(&batch, &[rule], &Settings::default(), &disk);
        assert_eq!(preview.included_count, 3);
        assert_eq!(preview.excluded_count, 1);
        assert_eq!(preview.conflict_count, 2);
        assert_eq!(preview.items[0].conflict, None);
        assert_eq!(
            preview.items[1].conflict,
            Some(BatchPathConflict::InBatch {
                first_item_id: BatchItemId(1)
            })
        );
        assert_eq!(preview.items[2].conflict, Some(BatchPathConflict::OnDisk));
        assert_eq!(
            preview.items[3].excluded_reason,
            Some(BatchExcludeReason::Unchecked)
        );
    }
}
